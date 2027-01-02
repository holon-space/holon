//! What a session does beside a change of a file or of a record.

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use holon_api::EntityUri;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_core::FormatRegistry;
use holon_core::ReadOnlyDocuments;
use holon_core::file_format::WriteTier;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::Failure;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::FilePort;
use holon_file_sync::file_port::KeptCopy;
use holon_file_sync::file_port::ListError;
use holon_file_sync::file_port::Listing;
use holon_file_sync::file_port::Scope;
use holon_file_sync::file_port::SlotEnd;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::SlotSeen;
use holon_file_sync::file_port::WithoutAnswer;
use holon_file_sync::format::Format;
use holon_file_sync::listing::Known;
use holon_file_sync::record::Base;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::Loaded;
use holon_file_sync::record::RecordChange;
use holon_file_sync::record::RecordError;
use holon_file_sync::record::RecordPort;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::DecideUnderLock;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::OldLine;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_file_sync_ports::adapters::org::ShippedPages;
use holon_file_sync_ports::adapters::vault_format::VaultFormat;
use holon_filesystem::AliasRegistrar;
use holon_filesystem::File;
use holon_orgmode::AssetSeedGate;
use holon_turso::turso::DbHandle;

use super::post_write_command::PostWriteCommand;

/// Runs the user's command after each change of a file of the vault, and tells
/// the format which files are gone.
pub(super) struct HookedFiles {
    pub format: &'static VaultFormat,
    pub files: Arc<dyn FilePort>,
    pub command: Option<PostWriteCommand>,
    pub root: PathBuf,
}

impl HookedFiles {
    fn wrote(&self, file: &FileKey) {
        if let Some(command) = &self.command {
            command.wanted(&self.root.join(file.as_str()));
        }
    }
}

#[async_trait]
impl FilePort for HookedFiles {
    async fn read(&self, file: &FileKey) -> DiskSeen {
        let seen = self.files.read(file).await;
        if matches!(seen, DiskSeen::Gone(_)) {
            self.format.forget(file);
        }
        seen
    }

    async fn list(&self, scope: &Scope, known: Option<Known>) -> Result<Listing, ListError> {
        self.files.list(scope, known).await
    }

    async fn change(&self, change: &FileChange, slot: &SlotName) -> FileEnd {
        let end = self.files.change(change, slot).await;
        if matches!(end, FileEnd::Changed { .. }) {
            self.wrote(change.path());
            if let FileChange::Move { to, .. } = change {
                self.wrote(to);
            }
        }
        end
    }

    async fn free_slot(&self, file: &FileKey) -> Result<SlotName, Failure> {
        self.files.free_slot(file).await
    }

    async fn look_at_slot(&self, slot: &SlotName) -> SlotSeen {
        self.files.look_at_slot(slot).await
    }

    async fn read_slot(&self, slot: &SlotName) -> DiskSeen {
        self.files.read_slot(slot).await
    }

    async fn remove_slot(
        &self,
        slot: &SlotName,
        decided: &(Stamp, TextHash),
        without_answer: WithoutAnswer,
    ) -> SlotEnd {
        self.files.remove_slot(slot, decided, without_answer).await
    }

    async fn keep(&self, copy: &KeptCopy, at: WallTime) -> Result<FileKey, Reason> {
        self.files.keep(copy, at).await
    }
}

/// Fills `shipped` for `pages`: until the boot seed ends, one without a file is
/// as Holon ships it, whatever its text is. The seed renews an older layout
/// only in part, so its text is not that of the asset.
pub(super) struct SeededStore {
    pub store: Arc<dyn StorePort>,
    pub files: Arc<dyn FilePort>,
    pub format: &'static dyn Format,
    /// The seeded pages that no bundled file holds.
    pub pages: Vec<PageId>,
    pub shipped: ShippedPages,
    /// False from the end of the seed on.
    pub learns: tokio::sync::Mutex<bool>,
}

impl SeededStore {
    /// Runs the boot seed. No view shows a seeded page while it is half done.
    pub async fn seed<T>(&self, seed: impl Future<Output = T>) -> Result<T, EndNotKnown> {
        let mut learns = self.learns.lock().await;
        let end = seed.await;
        let wants = Wants {
            pages: self.pages.clone(),
            ..Wants::default()
        };
        self.learn(&wants, &self.store.view(&wants).await?).await;
        *learns = false;
        Ok(end)
    }

    async fn learn(&self, wants: &Wants, view: &StoreView) {
        for (page, seen) in wants.pages.iter().zip(&view.pages) {
            if !self.pages.contains(page) {
                continue;
            }
            let text = self.without_file(seen).await;
            let mut shipped = self.shipped.write().expect("no panic holds it");
            match text {
                Some(text) => shipped.insert(page.clone(), text),
                None => shipped.remove(page),
            };
        }
    }

    /// The text for the file of the page, when there is no such file.
    async fn without_file(&self, seen: &PageView) -> Option<Arc<str>> {
        let PageView::Loaded { above, blocks, .. } = seen else {
            return None;
        };
        let page = blocks.first().map(|b| &b.block);
        let titles: Vec<String> = above.iter().chain(page).map(|b| b.title()).collect();
        let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
        let rendered = self.format.page_file(&titles).and_then(|file| {
            let rendered = self.format.render(&file, blocks)?;
            Ok((file, rendered.text))
        });
        match rendered {
            Ok((file, text)) => {
                let gone = matches!(self.files.read(&file).await, DiskSeen::Gone(_));
                gone.then(|| text.into())
            }
            Err(why) => {
                tracing::error!(
                    "the text of the seeded page {titles:?} is not known: {}",
                    why.0
                );
                None
            }
        }
    }
}

#[cfg(feature = "crash-injection")]
const INJECTED: &str = "[crash-injection] the store does not take the change";

/// Whether a test lets the changes of one of the written blocks fail.
#[cfg(feature = "crash-injection")]
fn injected_failure(change: &StoreChange) -> bool {
    use holon_file_sync::store_port::BlockWrite;
    change.writes.iter().any(|write| {
        let block = match write {
            BlockWrite::Create { block, .. } => &block.block.id,
            BlockWrite::SetField { block, .. } | BlockWrite::Move { block, .. } => block,
            BlockWrite::Delete(block) => block,
        };
        holon_filesystem::crash_injection::change_fails(block.as_str())
    })
}

#[async_trait]
impl StorePort for SeededStore {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        if wants.pages.iter().any(|page| self.pages.contains(page)) {
            let learns = self.learns.lock().await;
            if *learns {
                let view = self.store.view(wants).await?;
                self.learn(wants, &view).await;
                return Ok(view);
            }
        }
        self.store.view(wants).await
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        #[cfg(feature = "crash-injection")]
        if injected_failure(&change) {
            return Err(EndNotKnown(INJECTED.into()));
        }
        self.store.apply(change).await
    }

    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        #[cfg(feature = "crash-injection")]
        {
            use std::sync::atomic::AtomicBool;
            use std::sync::atomic::Ordering;
            let failed = Arc::new(AtomicBool::new(false));
            let fails = failed.clone();
            let decide: DecideUnderLock = Box::new(move |view| {
                let change = decide(view)?;
                let fail = injected_failure(&change);
                fails.store(fail, Ordering::SeqCst);
                (!fail).then_some(change)
            });
            let applied = self.store.apply_decided(wants, decide).await;
            if failed.load(Ordering::SeqCst) {
                return Err(EndNotKnown(INJECTED.into()));
            }
            applied
        }
        #[cfg(not(feature = "crash-injection"))]
        self.store.apply_decided(wants, decide).await
    }

    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason> {
        self.store.save(doc).await
    }

    async fn old_lines(&self, moved: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        self.store.old_lines(moved).await
    }
}

/// One notice per vault: a later step that fails takes the place of the first.
pub(super) fn tell_start_incomplete(bus: &ConditionBus, root: &Path, step: &str, cause: String) {
    bus.emit(Condition {
        subject: root.display().to_string(),
        reason: ConditionKind::VaultStartIncomplete {
            step: step.to_string(),
            cause,
        },
    });
}

/// The dispatcher refuses an edit of `page` and of each line of `file`. The
/// lines have the ids of `old_file` until a take-in has seen the new name.
fn record_read_only(
    documents: &ReadOnlyDocuments,
    page: &PageId,
    format: &str,
    root: &Path,
    file: &FileKey,
    old_file: Option<&FileKey>,
) {
    let old_file = planted_faults::fault!(
        "holon-app::a-line-of-a-renamed-recipe-can-be-edited",
        old_file,
        None
    );
    // The form of the ids that a plugin gives, see `Format::gives_id`.
    let id_of = |file: &FileKey| {
        let segments = Vec::from_iter(file.as_str().split('/'));
        EntityUri::from_segments::<_, &str>("block", &segments, &[])
    };
    let ids = Vec::from_iter([file].into_iter().chain(old_file).map(id_of));
    documents.record_file(page, format, &root.join(file.as_str()), &ids);
}

/// A session takes edits before its records are loaded, so the read-only files
/// are told to the dispatcher from the table `file` first.
pub(super) async fn publish_read_only_files(
    db: &DbHandle,
    root: &Path,
    formats: &FormatRegistry,
    documents: &ReadOnlyDocuments,
) -> anyhow::Result<()> {
    // An empty hash: the file is a second one of the page, or had no sync yet.
    // The load tells a damaged record.
    let sql = "SELECT f.name, f.parent_id, f.document_id, CASE WHEN json_valid(s.record) \
               THEN json_extract(s.record, '$.row.Record.base_file') END AS old_file \
               FROM file f LEFT JOIN file_sync s ON s.id = f.id \
               WHERE f.document_id IS NOT NULL AND f.base_hash <> ''";
    let rows = db.query(sql, Default::default()).await;
    let rows = rows.map_err(|e| anyhow::anyhow!("read the table file: {e}"))?;
    let rows = planted_faults::fault!(
        "holon-app::an-edit-of-a-recipe-is-taken-before-the-records-are-loaded",
        rows,
        Vec::new()
    );
    for row in rows {
        let text = |column: &str| {
            let value = row.get(column).and_then(|v| v.as_string());
            value.ok_or_else(|| anyhow::anyhow!("a row of the table file has no {column}: {row:?}"))
        };
        let path = Path::new(text("parent_id")?).join(text("name")?);
        // The load of the records tells a file that no format reads.
        let Some(format) = formats.adapter_for(&path) else {
            continue;
        };
        if format.write_tier() == WriteTier::ReadWrite {
            continue;
        }
        let path = path.strip_prefix(".").unwrap_or(&path);
        let path = path.to_str().expect("made of two texts");
        let page = File::parse_document_id(text("document_id")?)?;
        let file = FileKey::parse(path)?;
        let old = row.get("old_file").and_then(|v| v.as_string());
        let old = old.map(FileKey::parse).transpose()?;
        let format = format.format_name();
        record_read_only(documents, &page, format, root, &file, old.as_ref());
    }
    Ok(())
}

/// Loads the records only after the bundled pages are in the vault. Tells the
/// dispatcher which blocks stand in a file that Holon never writes, and the
/// agent tools which file each page has.
pub(super) struct SessionRecords<R> {
    pub records: R,
    pub seeded: Option<AssetSeedGate>,
    pub bus: Arc<ConditionBus>,
    pub read_only: Option<Arc<ReadOnlyDocuments>>,
    pub aliases: Option<Arc<dyn AliasRegistrar>>,
    pub formats: Arc<FormatRegistry>,
    pub format: &'static VaultFormat,
    pub root: PathBuf,
}

impl<R> SessionRecords<R> {
    fn publish(&self, record: &FileRecord) -> anyhow::Result<()> {
        let Some(documents) = &self.read_only else {
            return Ok(());
        };
        let path = self.root.join(record.file.as_str());
        let format = self.formats.require(&path)?;
        // The file is a second one of the page, or had no sync yet.
        if matches!(record.base, Base::None) {
            return Ok(());
        }
        if format.write_tier() == WriteTier::ReadWrite {
            // The page can come from a file that is read-only.
            documents.forget(&record.page);
            return Ok(());
        }
        let (page, file, old) = (&record.page, &record.file, record.base_file.as_ref());
        let format = format.format_name();
        record_read_only(documents, page, format, &self.root, file, old);
        Ok(())
    }

    /// `is_first`: no page had this file in the session, so no alias to it
    /// ends.
    async fn name_file(&self, record: &FileRecord, is_first: bool) {
        let Some(aliases) = &self.aliases else {
            return;
        };
        // The file is a second one of the page, or had no sync yet.
        if matches!(record.base, Base::None) {
            return;
        }
        let path = self.root.join(record.file.as_str());
        if !is_first {
            aliases.forget_aliases_to(&path).await;
        }
        aliases.register_alias(&record.page, &path).await;
    }

    async fn forget_file(&self, file: &FileKey, page: &PageId) {
        self.format.forget(file);
        let Some(aliases) = &self.aliases else {
            return;
        };
        // The page can have another file by now.
        let ended = self.root.join(file.as_str());
        if aliases.resolve_alias_to_path(page).await == Some(ended.clone()) {
            aliases.forget_aliases_to(&ended).await;
        }
    }
}

fn told(file: &FileKey, e: &anyhow::Error) -> RecordError {
    RecordError(Reason(format!("the blocks of {}: {e:#}", file.as_str())))
}

#[async_trait]
impl<R: RecordPort> RecordPort for SessionRecords<R> {
    async fn load(&self) -> Result<Loaded, RecordError> {
        if let Some(seeded) = &self.seeded {
            if let Err(e) = seeded.wait().await {
                tracing::error!("the bundled pages are not in the vault: {e}");
                let step = "writing the default pages into the vault";
                tell_start_incomplete(&self.bus, &self.root, step, e);
            }
        }
        let loaded = self.records.load().await?;
        for record in &loaded.files {
            self.publish(record).map_err(|e| told(&record.file, &e))?;
            self.name_file(record, true).await;
        }
        Ok(loaded)
    }

    async fn save(&self, changes: &[RecordChange]) -> Result<(), RecordError> {
        for change in changes {
            if let RecordChange::Record(record) = change {
                self.publish(record).map_err(|e| told(&record.file, &e))?;
            }
        }
        self.records.save(changes).await?;
        for change in changes {
            match change {
                RecordChange::Record(record) => self.name_file(record, false).await,
                RecordChange::End { file, page } => self.forget_file(file, page).await,
                _ => {}
            }
        }
        if let Some(documents) = &self.read_only {
            for change in changes {
                let RecordChange::End { file, page } = change else {
                    continue;
                };
                // The page can have another file by now.
                let ended = self.root.join(file.as_str());
                if documents.home(page).is_some_and(|home| home.path == ended) {
                    documents.forget(page);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
