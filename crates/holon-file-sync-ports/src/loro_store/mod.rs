//! The store port over the Loro documents: the global document, the layout
//! document and the document of each shared page.
//!
//! Lock order: global, layout, then the shares by id. A call holds the lock of
//! every document it reads or writes until its one commit.

mod batch;
mod fields;
mod old_lines;
mod proof;
mod reader;
mod rows;
mod version;
mod view;

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use holon_api::Clock;
use holon_api::EntityUri;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::DecideUnderLock;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::OldLine;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::Reason;
use holon_loro::DocScope;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::WriteOrigin;
use holon_loro::loro_share_backend::LoroShareBackend;
use holon_loro::loro_share_backend::SettleScope;
use holon_loro::shared_tree::ExitRoot;
use holon_loro::shared_tree::SharedTreeId;
use loro::LoroDoc;
use reader::MountOf;
use reader::Mounts;
use reader::Name;
use reader::Reader;
pub use rows::ProjectedRows;
use rows::created;
use rows::not_left_yet;
use rows::one_was_deleted;
use tokio::sync::RwLock;

/// Runs inside the write lock after write `n` of a batch, for each `n` from 1
/// below the number of writes: a test holds a change open here.
#[cfg(feature = "test-helpers")]
pub type Hold = Arc<dyn Fn(usize) + Send + Sync>;

/// How long a change waits for the projection of a share to take away the row
/// of a line that was cut there.
const ROW_LEAVES: Duration = Duration::from_secs(1);

pub struct LoroStore {
    documents: Arc<RwLock<LoroDocumentStore>>,
    shares: Arc<LoroShareBackend>,
    rows: Arc<dyn ProjectedRows>,
    clock: Arc<dyn Clock>,
    mounts: Mounts,
    /// The highest number that each share had in a call of this store.
    numbers: Mutex<HashMap<String, ChangeNo>>,
    blocks_read: AtomicUsize,
    lists_read: AtomicUsize,
    blocks_proved: AtomicUsize,
    #[cfg(feature = "test-helpers")]
    hold: Option<Hold>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lock {
    Read,
    Write,
}

/// How many changes a loaded document holds now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocNow {
    pub doc: StoreDoc,
    pub no: ChangeNo,
    /// The part of `no` that this run of the program made. When `no` grew and
    /// this did not, the news came from another device.
    pub own: ChangeNo,
}

fn change_no(doc: &LoroDoc) -> ChangeNo {
    ChangeNo(doc.len_ops() as u64)
}

type Docs = Vec<(StoreDoc, Arc<LoroDocument>)>;

impl LoroStore {
    pub fn new(
        documents: Arc<RwLock<LoroDocumentStore>>,
        shares: Arc<LoroShareBackend>,
        rows: Arc<dyn ProjectedRows>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            documents,
            shares,
            rows,
            clock,
            mounts: Mounts::default(),
            numbers: Mutex::default(),
            blocks_read: AtomicUsize::new(0),
            lists_read: AtomicUsize::new(0),
            blocks_proved: AtomicUsize::new(0),
            #[cfg(feature = "test-helpers")]
            hold: None,
        }
    }

    #[cfg(feature = "test-helpers")]
    pub fn with_hold(self, hold: Hold) -> Self {
        Self {
            hold: Some(hold),
            ..self
        }
    }

    /// Every loaded document, each read under its own lock.
    pub async fn docs_now(&self) -> anyhow::Result<Vec<DocNow>> {
        self.all()
            .await?
            .into_iter()
            .map(|(doc, loaded)| {
                loaded.with_read(|d| {
                    let own = d.oplog_vv().get(&d.peer_id()).copied().unwrap_or(0);
                    self.number(&doc, d);
                    Ok(DocNow {
                        doc,
                        no: change_no(d),
                        own: ChangeNo(u64::try_from(own)?),
                    })
                })
            })
            .collect()
    }

    /// The highest number of the document in any call. A share that comes back
    /// can hold fewer changes than the one that left.
    fn number(&self, doc: &StoreDoc, raw: &LoroDoc) -> ChangeNo {
        let now = change_no(raw);
        let StoreDoc::Share(id) = doc else {
            return now;
        };
        let mut numbers = self.numbers.lock().expect("no panic holds it");
        let highest = numbers.entry(id.clone()).or_insert(now);
        *highest = now.max(*highest);
        *highest
    }

    /// The last number of a share that left this store: nothing of it is left
    /// to save. `None`: it did not leave.
    async fn number_of_one_that_left(&self, doc: &StoreDoc) -> anyhow::Result<Option<ChangeNo>> {
        let StoreDoc::Share(id) = doc else {
            return Ok(None);
        };
        let left = planted_faults::fault!(
            "holon-file-sync-ports::a-share-that-left-is-saved-for-ever",
            self.global(|g| Ok(matches!(g.mount_of(id)?, MountOf::NotLive)))
                .await?,
            false
        );
        let numbers = self.numbers.lock().expect("no panic holds it");
        Ok(numbers.get(id).copied().filter(|_| left))
    }

    /// Whether the store contains each of `versions`.
    pub async fn holds(&self, versions: &HashSet<StoreVersion>) -> anyhow::Result<bool> {
        let docs = self.all().await?;
        self.locked(
            &docs,
            |_| Lock::Read,
            |readers| {
                let shares = view::global(readers).live_shares()?;
                let loaded = |key: &str| {
                    let reader = readers.iter().find(|r| version::doc_key(&r.name) == key);
                    reader.map(|r| r.raw())
                };
                let held = |v| version::held(v, &shares, loaded).is_some();
                Ok(versions.iter().all(held))
            },
        )
    }

    /// The blocks that the port has read since it was made, and the nodes that
    /// it has looked at to find one.
    pub fn blocks_read(&self) -> usize {
        self.blocks_read.load(Ordering::Relaxed)
    }

    /// The lists of children that the port has read since it was made.
    pub fn lists_read(&self) -> usize {
        self.lists_read.load(Ordering::Relaxed)
    }

    /// The blocks that needed a proof before a change since the port was made.
    pub fn blocks_proved(&self) -> usize {
        self.blocks_proved.load(Ordering::Relaxed)
    }

    fn hold(&self) -> Option<&(dyn Fn(usize) + Send + Sync)> {
        #[cfg(feature = "test-helpers")]
        return self.hold.as_deref();
        #[cfg(not(feature = "test-helpers"))]
        None
    }

    async fn scope(&self, scope: DocScope) -> anyhow::Result<Arc<LoroDocument>> {
        self.documents.read().await.get_doc(scope).await
    }

    fn share(&self, id: &str) -> Option<Arc<LoroDocument>> {
        self.shares
            .shared_doc(id)
            .map(|doc| Arc::new(LoroDocument::from_existing(doc, id)))
    }

    /// Every loaded document, in lock order.
    async fn all(&self) -> anyhow::Result<Docs> {
        let mut docs = vec![
            (StoreDoc::Global, self.scope(DocScope::Global).await?),
            (StoreDoc::Layout, self.scope(DocScope::Layout).await?),
        ];
        let mut ids = self.shares.shared_doc_ids();
        ids.sort();
        for id in ids {
            // A share unloaded since the listing is not loaded.
            if let Some(doc) = self.share(&id) {
                docs.push((StoreDoc::Share(id), doc));
            }
        }
        Ok(docs)
    }

    /// The shares of which this device has any file: a lost snapshot leaves the
    /// roster and the peers.
    fn shares_here(&self) -> anyhow::Result<BTreeSet<String>> {
        let dir = self.shares.snapshot_store().shares_dir();
        if !dir.try_exists()? {
            return Ok(BTreeSet::new());
        }
        let mut shares = BTreeSet::new();
        for file in std::fs::read_dir(dir)? {
            let name = file?.file_name();
            // An id has no dot.
            let id = name.to_string_lossy().split('.').next().map(String::from);
            shares.extend(id);
        }
        Ok(shares)
    }

    async fn one(&self, doc: &StoreDoc) -> anyhow::Result<Option<Arc<LoroDocument>>> {
        Ok(match doc {
            StoreDoc::Global => Some(self.scope(DocScope::Global).await?),
            StoreDoc::Layout => Some(self.scope(DocScope::Layout).await?),
            StoreDoc::Share(id) => self.share(id),
        })
    }

    /// The share whose document is `loaded` is still that one.
    fn still_loaded(&self, doc: &StoreDoc, loaded: &LoroDocument) -> bool {
        match doc {
            StoreDoc::Global | StoreDoc::Layout => true,
            StoreDoc::Share(id) => self
                .shares
                .shared_doc(id)
                // ALLOW(loro_doc_escape): only the address is compared.
                .is_some_and(|now| Arc::ptr_eq(&now, &loaded.doc())),
        }
    }

    /// Those of `ids` that have a row of a share. When a share deleted one of
    /// them, this waits for its projection first, at most [`ROW_LEAVES`]. No
    /// document is locked here: the projection needs their locks.
    async fn share_rows(&self, ids: &[EntityUri]) -> anyhow::Result<HashSet<EntityUri>> {
        let asked = planted_faults::fault!(
            "holon-file-sync-ports::a-line-comes-before-its-old-row-left",
            true,
            false
        );
        if !asked || ids.is_empty() {
            return Ok(HashSet::new());
        }
        let rows = self.rows.of_shares(ids).await?;
        if rows.is_empty() {
            return Ok(rows);
        }
        let docs = self.all().await?;
        if !self.locked(&docs, |_| Lock::Read, |r| one_was_deleted(r, &rows))? {
            return Ok(rows);
        }
        // Edits of other shares can use up the time while the row leaves, so
        // the rows are read again also then.
        let idle = self.shares.wait_for_workers_idle(SettleScope::LocalWrites);
        // ALLOW(physical_time): waits for real tasks; a test clock may stand
        // still
        if tokio::time::timeout(ROW_LEAVES, idle).await.is_err() {
            tracing::info!("the shares are still projecting after {ROW_LEAVES:?}");
        }
        self.rows.of_shares(ids).await
    }

    async fn global<R>(&self, f: impl FnOnce(&Reader) -> anyhow::Result<R>) -> anyhow::Result<R> {
        let global = [(StoreDoc::Global, self.scope(DocScope::Global).await?)];
        self.locked(&global, |_| Lock::Read, |g| f(&g[0]))
    }

    /// Reads again after the change of a share: a text in a share that is no
    /// page of this store any more is not safe.
    async fn landed(
        &self,
        applied: Applied,
        doc: &StoreDoc,
        loaded: &LoroDocument,
    ) -> anyhow::Result<Applied> {
        if let (Applied::Done(_), StoreDoc::Share(id)) = (&applied, doc) {
            let still_mounted = planted_faults::fault!(
                "holon-file-sync-ports::mount-not-read-after-the-write",
                self.global(|g| mounted(g, doc)).await?,
                true
            );
            let still_loaded = planted_faults::fault!(
                "holon-file-sync-ports::document-not-read-after-the-write",
                self.still_loaded(doc, loaded),
                true
            );
            anyhow::ensure!(
                still_mounted && still_loaded,
                "the share {id} went from this store during the change"
            );
        }
        Ok(applied)
    }

    /// The page goes from this device and stays with all others who have the
    /// share. No document is locked here: the end of a share needs their locks.
    async fn leave(
        &self,
        share: &str,
        page: &EntityUri,
        change: &StoreChange,
    ) -> anyhow::Result<Applied> {
        self.shares
            .exit_share(share, ExitRoot::WithSubtree)
            .await
            .map_err(|e| anyhow::anyhow!("leave the share {share}: {e}"))?;
        let folders = planted_faults::fault!(
            "holon-file-sync-ports::the-empty-folder-of-a-shared-page-stays",
            empty_folders(change, page),
            None
        );
        if let Some(folders) = folders {
            let applied = self.apply(folders).await?;
            anyhow::ensure!(
                !matches!(applied, Applied::Never(_)),
                "the folder of the shared page {page} cannot go: {applied:?}"
            );
            self.save(&StoreDoc::Global)
                .await
                .map_err(|e| anyhow::anyhow!("{}", e.0))?;
        }
        // The exit saved the store, and no save of the share can follow.
        Ok(Applied::Done(ChangeNo(0)))
    }

    /// Runs `f` with a reader of each of `docs`, while each is locked.
    fn locked<R>(
        &self,
        docs: &[(StoreDoc, Arc<LoroDocument>)],
        lock: impl Fn(&StoreDoc) -> Lock,
        f: impl FnOnce(&mut [Reader]) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        type OnLocked<'a, R> = Box<dyn FnOnce(&[&LoroDoc]) -> anyhow::Result<R> + 'a>;

        fn nest<R>(
            docs: &[(StoreDoc, Arc<LoroDocument>)],
            lock: &dyn Fn(&StoreDoc) -> Lock,
            held: Vec<&LoroDoc>,
            f: OnLocked<'_, R>,
        ) -> anyhow::Result<R> {
            let Some(((name, doc), rest)) = docs.split_first() else {
                return f(&held);
            };
            let next = |raw: &LoroDoc| {
                let mut held = held;
                held.push(raw);
                nest(rest, lock, held, f)
            };
            match lock(name) {
                Lock::Read => doc.with_read(next),
                // The commit runs when the scope ends, still inside the lock.
                Lock::Write => doc.with_write(WriteOrigin::BlockOps, |txn| next(txn.doc())),
            }
        }
        nest(
            docs,
            &lock,
            Vec::new(),
            Box::new(|raws: &[&LoroDoc]| {
                let mut readers: Vec<Reader> = docs
                    .iter()
                    .zip(raws)
                    .map(|((name, doc), raw)| {
                        let mounts = (*name == StoreDoc::Global).then_some(&self.mounts);
                        Reader::new(
                            name.clone(),
                            doc,
                            raw,
                            mounts,
                            &self.blocks_read,
                            &self.lists_read,
                            &self.blocks_proved,
                        )
                    })
                    .collect();
                // The global document is the first one in lock order.
                if let Some((first, others)) = readers.split_first_mut()
                    && first.name == StoreDoc::Global
                {
                    for r in others {
                        r.set_container(first.container_of(&r.name)?);
                    }
                }
                let end = f(&mut readers);
                // Still locked: no answer has a number that is not kept here.
                for r in &readers {
                    self.number(&r.name, r.raw());
                }
                end
            }),
        )
    }
}

/// `doc` is a page of the store that `global` belongs to.
fn mounted(global: &Reader, doc: &StoreDoc) -> anyhow::Result<bool> {
    Ok(match doc {
        StoreDoc::Global | StoreDoc::Layout => true,
        StoreDoc::Share(id) => matches!(global.mount_of(id)?, MountOf::Live(_)),
    })
}

/// The part of `change` that deletes the pages of the folders that are empty
/// without the shared `page`. They stand in the global document.
fn empty_folders(change: &StoreChange, page: &EntityUri) -> Option<StoreChange> {
    let mut folders = StoreChange {
        doc: StoreDoc::Global,
        expects: Vec::new(),
        writes: Vec::new(),
    };
    for (doc, expect) in &change.expects {
        if let (StoreDoc::Global, Expect::Subtree { blocks, pages }) = (doc, expect) {
            let delete = BlockWrite::Delete(blocks[0].block.id.clone());
            if change.writes.contains(&delete) {
                let mut pages = pages.clone();
                pages.retain(|below| below.page != *page);
                let blocks = blocks.clone();
                (folders.expects).push((StoreDoc::Global, Expect::Subtree { blocks, pages }));
                folders.writes.push(delete);
            }
        }
    }
    (!folders.writes.is_empty()).then_some(folders)
}

/// The share that `change` takes away, with its page: the change deletes the
/// page that the share places here, or the page of a shared block.
fn share_that_goes(
    global: &Reader,
    change: &StoreChange,
) -> anyhow::Result<Option<(String, EntityUri)>> {
    let StoreDoc::Share(id) = &change.doc else {
        return Ok(None);
    };
    let MountOf::Live(mount) = global.mount_of(id)? else {
        return Ok(None);
    };
    let (Name::MountedPage(page) | Name::BlockMount(page)) = global.name_of(mount)? else {
        return Ok(None);
    };
    let goes = planted_faults::fault!(
        "holon-file-sync-ports::a-shared-page-goes-without-leaving-its-share",
        change.writes.contains(&BlockWrite::Delete(page.clone())),
        false
    );
    Ok(goes.then(|| (id.clone(), page)))
}

/// The answer to a change of a share that is no page of this store any more:
/// look again.
fn share_is_gone(change: &StoreChange) -> Applied {
    let mut blocks: Vec<EntityUri> = change
        .writes
        .iter()
        .map(|w| match w {
            BlockWrite::Create { block, .. } => block.block.id.clone(),
            BlockWrite::SetField { block, .. }
            | BlockWrite::Move { block, .. }
            | BlockWrite::Delete(block) => block.clone(),
        })
        .collect();
    blocks.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    blocks.dedup();
    Applied::Stale(blocks)
}

/// The `parent_id` that [`StorePort::old_lines`] gives a deleted line whose
/// old place the store no longer knows. No block has it.
pub fn lost_parent() -> EntityUri {
    EntityUri::new("place-lost", "deleted")
}

fn end(e: anyhow::Error) -> EndNotKnown {
    EndNotKnown(format!("{e:#}"))
}

#[async_trait]
impl StorePort for LoroStore {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        let docs = self.all().await.map_err(end)?;
        self.locked(
            &docs,
            |_| Lock::Read,
            |readers| view::view(readers, wants, || self.shares_here()),
        )
        .map_err(end)
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        let mut names: Vec<&StoreDoc> = change.expects.iter().map(|(doc, _)| doc).collect();
        names.push(&change.doc);
        names.sort();
        names.dedup();
        let mut docs = Vec::new();
        for name in names {
            match self.one(name).await.map_err(end)? {
                Some(doc) => docs.push((name.clone(), doc)),
                None => return Ok(Applied::Never(StoreRefusal::NoSuchDocument(name.clone()))),
            }
        }
        let goes = self.global(|g| share_that_goes(g, &change)).await;
        if let Some((share, page)) = goes.map_err(end)? {
            // The global document names the page of a shared block.
            let all = self.all().await.map_err(end)?;
            let stale = self
                .locked(&all, |_| Lock::Read, |r| batch::stale(r, &change))
                .map_err(end)?;
            return match stale {
                Some(stale) => Ok(stale),
                None => self.leave(&share, &page, &change).await.map_err(end),
            };
        }
        let share_rows = self.share_rows(&created(&change)).await.map_err(end)?;
        if !share_rows.is_empty() {
            let all = self.all().await.map_err(end)?;
            let waiting = self
                .locked(
                    &all,
                    |_| Lock::Read,
                    |r| not_left_yet(r, &change, &share_rows),
                )
                .map_err(end)?;
            if !waiting.is_empty() {
                return Ok(Applied::Stale(waiting));
            }
        }
        let lock = |d: &StoreDoc| {
            if *d == change.doc {
                Lock::Write
            } else {
                Lock::Read
            }
        };
        // Read before the change, so that a change of a share does not hold the
        // global document.
        let before = if docs[0].0 == StoreDoc::Global {
            None
        } else {
            let read = self.global(|g| {
                let containers = docs
                    .iter()
                    .map(|(d, _)| g.container_of(d))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                Ok((containers, mounted(g, &change.doc)?))
            });
            Some(read.await.map_err(end)?)
        };
        let loaded = &docs
            .iter()
            .find(|(name, _)| *name == change.doc)
            .expect("the document of the change is one of them")
            .1;
        let applied = self
            .locked(&docs, lock, |readers| {
                let is_mounted = match before {
                    None => mounted(&readers[0], &change.doc)?,
                    Some((containers, is_mounted)) => {
                        for (r, container) in readers.iter_mut().zip(containers) {
                            r.set_container(container);
                        }
                        is_mounted
                    }
                };
                let is_mounted = planted_faults::fault!(
                    "holon-file-sync-ports::write-into-a-share-without-mount",
                    is_mounted,
                    true
                );
                let is_loaded = planted_faults::fault!(
                    "holon-file-sync-ports::write-into-an-unloaded-document",
                    self.still_loaded(&change.doc, loaded),
                    true
                );
                if !is_mounted || !is_loaded {
                    return Ok(share_is_gone(&change));
                }
                batch::batch(readers, &change, self.clock.now_millis(), self.hold())
            })
            .map_err(end)?;
        self.landed(applied, &change.doc, loaded).await.map_err(end)
    }

    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        // The core asks for each page and line whose id it keeps.
        let lines = wants.lines.iter().map(|l| &l.line);
        let asked: Vec<EntityUri> = wants.pages.iter().chain(lines).cloned().collect();
        let share_rows = self.share_rows(&asked).await.map_err(end)?;
        let docs = self.all().await.map_err(end)?;
        let mut goes = None;
        let decided = self
            .locked(
                &docs,
                |_| Lock::Write,
                |readers| {
                    let seen = view::view(readers, wants, || self.shares_here())?;
                    let Some(change) = decide(&seen) else {
                        return Ok(None);
                    };
                    let named = change.expects.iter().map(|(doc, _)| doc);
                    let missing = named
                        .chain([&change.doc])
                        .find(|doc| !readers.iter().any(|r| r.name == **doc));
                    let applied = if let Some(doc) = missing {
                        Applied::Never(StoreRefusal::NoSuchDocument(doc.clone()))
                    } else if let Some((share, page)) = share_that_goes(&readers[0], &change)? {
                        match batch::stale(readers, &change)? {
                            Some(stale) => stale,
                            None => {
                                goes = Some((share, page, change));
                                return Ok(None);
                            }
                        }
                    } else if !planted_faults::fault!(
                        "holon-file-sync-ports::decided-write-into-a-share-without-mount",
                        mounted(&readers[0], &change.doc)?,
                        true
                    ) || !planted_faults::fault!(
                        "holon-file-sync-ports::decided-write-into-an-unloaded-document",
                        docs.iter()
                            .any(|(d, loaded)| *d == change.doc && self.still_loaded(d, loaded)),
                        true
                    ) {
                        share_is_gone(&change)
                    } else {
                        let waiting = not_left_yet(readers, &change, &share_rows)?;
                        if waiting.is_empty() {
                            batch::batch(readers, &change, self.clock.now_millis(), self.hold())?
                        } else {
                            Applied::Stale(waiting)
                        }
                    };
                    Ok(Some((applied, change.doc)))
                },
            )
            .map_err(end)?;
        if let Some((share, page, change)) = goes {
            let left = self.leave(&share, &page, &change).await;
            return left.map(Some).map_err(end);
        }
        let Some((applied, name)) = decided else {
            return Ok(None);
        };
        let Some((_, loaded)) = docs.iter().find(|(doc, _)| *doc == name) else {
            return Ok(Some(applied));
        };
        self.landed(applied, &name, loaded)
            .await
            .map(Some)
            .map_err(end)
    }

    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason> {
        let reason = |e: anyhow::Error| Reason(format!("the save of {doc:?} failed: {e:#}"));
        let Some(loaded) = self.one(doc).await.map_err(reason)? else {
            let left = self.number_of_one_that_left(doc).await.map_err(reason)?;
            return left.ok_or_else(|| Reason(format!("the document {doc:?} is not loaded")));
        };
        // Read before the save: the save holds at least this change.
        let saved = loaded
            .with_read(|d| Ok(self.number(doc, d)))
            .map_err(reason)?;
        match doc {
            StoreDoc::Global | StoreDoc::Layout => planted_faults::fault!(
                "holon-file-sync-ports::global-save-skipped",
                self.documents.read().await.save_all().await,
                Ok(())
            ),
            StoreDoc::Share(id) => planted_faults::fault!(
                "holon-file-sync-ports::share-save-skipped",
                SharedTreeId::try_from(id.clone())
                    .map_err(anyhow::Error::from)
                    .and_then(|id| self
                        .shares
                        .save_share(&id)
                        .map_err(|e| anyhow::anyhow!("{e}"))),
                Ok(())
            ),
        }
        .map_err(reason)?;
        Ok(saved)
    }

    async fn old_lines(&self, moved: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        let mut out = Vec::new();
        for m in moved {
            let Some(doc) = self.one(&m.doc).await.map_err(end)? else {
                out.push(OldLine {
                    old: m.old.clone(),
                    line: None,
                    below: Vec::new(),
                    alive: false,
                });
                continue;
            };
            let docs = [(m.doc.clone(), doc)];
            out.push(
                self.locked(
                    &docs,
                    |_| Lock::Read,
                    |r| old_lines::old_line(&r[0], &m.old),
                )
                .map_err(end)?,
            );
        }
        Ok(out)
    }
}
