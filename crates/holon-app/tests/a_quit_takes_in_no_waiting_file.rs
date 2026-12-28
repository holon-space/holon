//! A quit begins while files wait for their take-in: none of them is taken in
//! any more, and the next start takes in each of them once.
//!
//! @pbt kind property
//! @pbt covers quit-seals-the-take-ins — from the begin of `shutdown_session`
//! no waiting file is taken in, an edit from before the quit is in its file
//! after it, and one from during the quit after the next start, also when the
//! file of its page changed outside in the same time
//! @pbt overlaps shutdown_writes_back_every_edit — kept: no file waits there

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use holon_api::streaming::Batch;
use holon_api::streaming::BatchMetadata;
use holon_api::streaming::BatchWithMetadata;
use holon_app::file_sync::FileSyncStarted;
use holon_app::file_sync::Stage;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::DecideUnderLock;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::OldLine;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::Reason;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_file_sync_ports::sql_store::SqlStore;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::sync::watch;

use crate::shutdown_writes_back_every_edit::Booted;
use crate::shutdown_writes_back_every_edit::VAULT_ORG;
use crate::shutdown_writes_back_every_edit::boot_over;
use crate::shutdown_writes_back_every_edit::create_block;
use crate::shutdown_writes_back_every_edit::create_block_under;
use crate::shutdown_writes_back_every_edit::org_files;
use crate::shutdown_writes_back_every_edit::page_file;

const HANGS_AFTER: Duration = Duration::from_secs(60);
/// With the work after it, shorter than the 10 s after which a quit gives up to
/// hear the edits, and the sync a take-in.
const SEAL_IS_HEARD: Duration = Duration::from_secs(4);
/// Longer than the work of the test during a quit. The hold must end by
/// itself: the quit waits for this lock, and the test for the end of the quit.
const HELD: Duration = Duration::from_secs(8);
/// How often a case runs whose hold ended by itself.
const TRIES: usize = 3;
/// Both orders of the look at an outside change and an edit are allowed.
const LOOK_COMES: Duration = Duration::from_secs(1);

const OTHER_PAGE: &str = "* Other page\n:PROPERTIES:\n:ID: other-page\n:END:\n";
const OUTSIDE: &str = "** Outside line\n:PROPERTIES:\n:ID: outside-line\n:END:\n";

#[derive(Debug, Clone)]
struct Quit {
    loro: bool,
    /// Files that are taken in before the quit. The next one is on its way.
    taken_in: usize,
    /// Files that wait behind it.
    waiting: usize,
    /// During the quit another program writes into the file of the page that is
    /// edited in Holon.
    outside: bool,
}

fn line_of(file: usize) -> String {
    format!("waits-{file:02}")
}

/// Holds each take-in after so many of them, until it is let go.
struct Gate {
    limit: watch::Sender<usize>,
    held: watch::Sender<usize>,
    /// The lines of the waiting files that a take-in made.
    made: Mutex<Vec<String>>,
}

impl Gate {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: watch::Sender::new(limit),
            held: watch::Sender::new(0),
            made: Mutex::default(),
        })
    }

    fn made(&self) -> Vec<String> {
        self.made.lock().unwrap().clone()
    }

    async fn pass(&self) {
        let mut limit = self.limit.subscribe();
        if self.made().len() >= *limit.borrow_and_update() {
            self.held.send_modify(|held| *held += 1);
        }
        let opens = limit.wait_for(|limit| self.made().len() < *limit);
        opens.await.expect("the gate stays");
    }

    fn note(&self, made: Vec<String>) {
        self.made.lock().unwrap().extend(made);
    }
}

fn waiting_lines(change: &StoreChange) -> Vec<String> {
    let made = change.writes.iter().filter_map(|write| match write {
        BlockWrite::Create { block, .. } => Some(block.block.id.id().to_string()),
        _ => None,
    });
    made.filter(|id| id.starts_with("waits-")).collect()
}

struct GatedStore {
    inner: Arc<dyn StorePort>,
    gate: Arc<Gate>,
}

#[async_trait]
impl StorePort for GatedStore {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        self.inner.view(wants).await
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        self.gate.pass().await;
        let made = waiting_lines(&change);
        let applied = self.inner.apply(change).await;
        if matches!(applied, Ok(Applied::Done(_))) {
            self.gate.note(made);
        }
        applied
    }

    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        self.gate.pass().await;
        let made = Arc::new(Mutex::new(Vec::new()));
        let decided = made.clone();
        let decide = move |view: &StoreView| {
            decide(view).inspect(|change| *decided.lock().unwrap() = waiting_lines(change))
        };
        let applied = self.inner.apply_decided(wants, Box::new(decide)).await;
        if matches!(applied, Ok(Some(Applied::Done(_)))) {
            self.gate.note(std::mem::take(&mut *made.lock().unwrap()));
        }
        applied
    }

    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason> {
        self.inner.save(doc).await
    }

    async fn old_lines(&self, moved: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        self.inner.old_lines(moved).await
    }
}

async fn start(vault: &Path, state: &Path, loro: bool, gate: Arc<Gate>) -> Booted {
    let config = HolonConfig {
        crdt: CrdtPreferences {
            enabled: Some(loro),
            ..Default::default()
        },
        ..Default::default()
    };
    boot_over(vault, state, config, move |injector| {
        injector.override_provider::<dyn StorePort>(fluxdi::Provider::root_async(move |r| {
            let gate = gate.clone();
            async move {
                let inner: Arc<dyn StorePort> = if loro {
                    r.resolve_async::<LoroStore>().await
                } else {
                    r.resolve_async::<SqlStore>().await
                };
                Arc::new(GatedStore { inner, gate }) as Arc<dyn StorePort>
            }
        }));
    })
    .await
}

async fn file_sync(app: &Booted) -> Arc<FileSyncStarted> {
    app.injector.resolve_async::<FileSyncStarted>().await
}

async fn rests(app: &Booted) {
    let sync = file_sync(app).await;
    let rests = tokio::time::timeout(HANGS_AFTER, sync.handle.wait_at_rest()).await;
    rests.expect("it comes to rest").expect("the sync runs");
}

async fn hears_all(app: &Booted, loro: bool) {
    if loro {
        let projection = app
            .injector
            .resolve_async::<holon_loro::LoroSyncControllerHandle>()
            .await;
        projection.wait_settled().await.expect("the projection");
    }
    let emitted = app.engine.db_handle().cdc_emitted_watermark();
    let sync = file_sync(app).await;
    let heard = sync.hear_through(app.engine.matview_manager(), emitted);
    heard.await.expect("the sync hears the store");
}

/// The router of the store changes waits for a lock after its next batch, until
/// the result is dropped, or for [`HELD`].
fn hold_router(app: &Booted) -> std::sync::mpsc::Sender<()> {
    let delivered = app.engine.matview_manager().delivery_changed();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (locks, locked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _lock = delivered.borrow();
        locks.send(()).expect("the test waits");
        let _let_go = released.recv_timeout(HELD);
    });
    locked.recv().expect("the lock");
    let batch = BatchWithMetadata {
        inner: Batch { items: Vec::new() },
        metadata: BatchMetadata {
            relation_name: "nobody".to_string(),
            seq: app.engine.db_handle().cdc_emitted_watermark(),
            ..BatchMetadata::default()
        },
    };
    let sent = app.engine.cdc_broadcast().send(batch);
    sent.expect("the router listens");
    release
}

/// The text of the other page on the disk, and what Holon set aside of it.
fn texts_of_the_vault(folder: &Path) -> String {
    let entries = std::fs::read_dir(folder).expect("read the folder");
    let texts = entries.map(|entry| {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            return texts_of_the_vault(&path);
        }
        String::from_utf8_lossy(&std::fs::read(&path).expect("read a file")).into_owned()
    });
    texts.collect()
}

/// A hold that ended by itself says nothing of the quit: a thread that waits
/// for the lock can keep the loop of the sync from hearing the seal.
async fn check(quit: Quit) -> Result<(), TestCaseError> {
    for _ in 1..TRIES {
        match check_once(&quit, false).await {
            Err(TestCaseError::Reject(why)) => eprintln!("== {quit:?} runs once more: {why}"),
            judged => return judged,
        }
    }
    check_once(&quit, true).await
}

async fn check_once(quit: &Quit, last: bool) -> Result<(), TestCaseError> {
    let vault = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let (vault, state) = (vault.path(), state.path());
    std::fs::write(vault.join("page.org"), VAULT_ORG).unwrap();
    let other = vault.join("other.org");
    std::fs::write(&other, OTHER_PAGE).unwrap();
    let gate = Gate::new(usize::MAX);
    let app = start(vault, state, quit.loro, gate.clone()).await;
    rests(&app).await;

    // A start ends only after its first take-ins, so the files come later.
    gate.limit.send_replace(quit.taken_in);
    let files = quit.taken_in + 1 + quit.waiting;
    for file in 0..files {
        let line = line_of(file);
        let text = format!("* {line}\n:PROPERTIES:\n:ID: {line}\n:END:\n");
        std::fs::write(vault.join(format!("{line}.org")), text).unwrap();
    }
    let handle = file_sync(&app).await.handle.clone();
    let waits = |owed: &[String]| owed.iter().any(|o| o.ends_with("is not taken in yet"));
    let mut held = gate.held.subscribe();
    let backlog = async {
        held.wait_for(|held| *held > 0).await.expect("the gate");
        let mut sync = handle.state();
        let seen = sync.wait_for(|s| waits(&s.not_at_rest)).await;
        seen.expect("the sync runs");
    };
    let backlog = tokio::time::timeout(HANGS_AFTER, backlog).await;
    backlog.expect("a take-in is on its way and others wait");
    hears_all(&app, quit.loro).await;
    let on_its_way = *gate.held.borrow();
    prop_assert_eq!((gate.made().len(), on_its_way), (quit.taken_in, 1));

    // The quit waits for this edit as long as the router is held.
    let router = hold_router(&app);
    create_block(&app.engine, "before-the-quit").await;
    let (engine, all) = (app.engine.clone(), gate.clone());
    let (sync_again, other_file, acts) = (handle.clone(), other.clone(), quit.clone());
    let meanwhile = tokio::spawn(async move {
        let quit = acts;
        let mut sync = handle.state();
        let sealed = sync.wait_for(|s| !waits(&s.not_at_rest));
        let sealed = tokio::time::timeout(SEAL_IS_HEARD, sealed).await.is_ok();
        sync_again.seal();
        if quit.outside {
            let text = std::fs::read_to_string(&other_file).expect("read the other page");
            std::fs::write(&other_file, text + OUTSIDE).expect("write beside Holon");
            let read = sync.wait_for(|s| s.texts_waiting.iter().any(|f| f.as_str() == "other.org"));
            let read = tokio::time::timeout(LOOK_COMES, read).await.is_ok();
            eprintln!("== {quit:?}: the outside text was read before the edit: {read}");
        }
        create_block_under(&engine, "other-page", "during-the-quit").await;
        all.limit.send_replace(usize::MAX);
        if !sealed {
            let ended = || matches!(sync.borrow().stage, Stage::Stopped | Stage::Broken(_));
            while all.made().len() < files && !ended() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        router.send(()).is_ok()
    });
    let stopped = holon_app::shutdown_session(&app.injector).await;
    let held = meanwhile.await.expect("the acts during the quit");
    if !held && !last {
        return Err(TestCaseError::reject("the hold ended by itself"));
    }
    prop_assert!(stopped.is_ok(), "{quit:?}: {stopped:?}");
    let before = gate.made();
    prop_assert!(
        before.len() <= quit.taken_in + 1,
        "{quit:?}: the quit took in files that waited: {before:?}"
    );
    let page = page_file(vault);
    prop_assert!(
        page.contains(":ID: before-the-quit"),
        "{quit:?}: the edit from before the quit is not in its file:\n{page}"
    );
    prop_assert!(
        !quit.outside
            || std::fs::read_to_string(&other).unwrap().contains(OUTSIDE)
            || texts_of_the_vault(&vault.join(".holon")).contains(OUTSIDE),
        "{quit:?}: the quit wrote over the outside text"
    );
    drop(app);

    let gate = Gate::new(usize::MAX);
    let next = start(vault, state, quit.loro, gate.clone()).await;
    rests(&next).await;
    hears_all(&next, quit.loro).await;
    rests(&next).await;
    let stopped = holon_app::shutdown_session(&next.injector).await;
    prop_assert!(stopped.is_ok(), "{quit:?}: {stopped:?}");
    let mut made = [before, gate.made()].concat();
    made.sort();
    let each_once: Vec<_> = (0..files).map(line_of).collect();
    prop_assert_eq!(made, each_once, "{:?}: the take-ins", quit);
    let page = page_file(vault);
    let other = std::fs::read_to_string(&other).unwrap();
    prop_assert!(
        page.contains(":ID: before-the-quit")
            && other.contains(":ID: during-the-quit")
            && other.contains(":ID: outside-line") == quit.outside,
        "{quit:?}: an edit is not in its file after the next start:\n{page}\n{other}"
    );
    for file in 0..files {
        let id = format!(":ID: {}\n", line_of(file));
        let all = org_files(vault);
        let with = all.iter().filter(|(_, text)| text.contains(&id)).count();
        prop_assert_eq!(with, 1, "{:?}: files with {}", quit, id);
    }
    Ok(())
}

#[test]
fn a_quit_takes_in_no_file_that_waits_and_the_next_start_takes_in_each_once() {
    // A held router blocks each thread that asks how far it is.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()
        .expect("a runtime");
    let fixed = [true, false].map(|loro| Quit {
        loro,
        taken_in: 0,
        waiting: 4,
        outside: true,
    });
    let judged = fixed.map(|quit| rt.block_on(check(quit)).map_err(|e| e.to_string()));
    let red: Vec<_> = judged.into_iter().filter_map(Result::err).collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
    let drawn = (any::<bool>(), 0..=4usize, 1..=8usize, any::<bool>());
    let drawn = drawn.prop_map(|(loro, taken_in, waiting, outside)| Quit {
        loro,
        taken_in,
        waiting,
        outside,
    });
    let config = Config {
        // A case has two starts.
        cases: 4,
        max_shrink_iters: 8,
        failure_persistence: None,
        ..Config::default()
    };
    let judged = TestRunner::new(config).run(&drawn, |quit| rt.block_on(check(quit)));
    judged.unwrap_or_else(|e| panic!("{e}"));
}
