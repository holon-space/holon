//! A person kills Holon while the quit of a first start still compares pages
//! with their files: the next start has each edit from before the quit in the
//! store and in its file, or in a copy beside it.
//!
//! @pbt kind property
//! @pbt covers a-kill-during-a-quit-loses-no-word — an edit before the quit,
//! a kill after a drawn number of the quit's looks at the store, a new start:
//! the word is in the store and in an org file of the vault, on Loro and SQL
//! @pbt overlaps a_quit_takes_in_no_waiting_file — kept: that quit ends, this
//! one is killed

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use holon_app::file_sync::FileSyncStarted;
use holon_file_sync::store_port::Applied;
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
use holon_loro::LoroSyncControllerHandle;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::sync::watch;

use crate::shutdown_writes_back_every_edit::Booted;
use crate::shutdown_writes_back_every_edit::VAULT_ORG;
use crate::shutdown_writes_back_every_edit::boot_over;
use crate::shutdown_writes_back_every_edit::create_block;
use crate::shutdown_writes_back_every_edit::org_files;

const HANGS_AFTER: Duration = Duration::from_secs(60);
/// Time for the quit to reach the sync before the looks go on.
const QUIT_IS_HEARD: Duration = Duration::from_millis(500);
const WORD: &str = "typed-before-the-quit";

#[derive(Debug, Clone)]
struct Kill {
    loro: bool,
    /// Files that the first start takes in, each a page that its quit checks.
    files: usize,
    /// Looks at the store that the quit makes before the kill.
    looks: usize,
}

/// Holds each look at the store after so many of them.
struct Gate {
    limit: watch::Sender<usize>,
    looks: watch::Sender<usize>,
    held: watch::Sender<usize>,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            limit: watch::Sender::new(usize::MAX),
            looks: watch::Sender::new(0),
            held: watch::Sender::new(0),
        })
    }

    async fn pass(&self) {
        let mut limit = self.limit.subscribe();
        if *self.looks.borrow() >= *limit.borrow_and_update() {
            self.held.send_modify(|held| *held += 1);
        }
        let opens = limit.wait_for(|limit| *self.looks.borrow() < *limit);
        opens.await.expect("the gate stays");
        self.looks.send_modify(|looks| *looks += 1);
    }
}

struct GatedStore {
    inner: Arc<dyn StorePort>,
    gate: Arc<Gate>,
}

#[async_trait]
impl StorePort for GatedStore {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        self.gate.pass().await;
        self.inner.view(wants).await
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        self.inner.apply(change).await
    }

    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        self.gate.pass().await;
        self.inner.apply_decided(wants, decide).await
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

async fn rests(app: &Booted) {
    let sync = app.injector.resolve_async::<FileSyncStarted>().await;
    let rests = tokio::time::timeout(HANGS_AFTER, sync.handle.wait_at_rest()).await;
    rests.expect("it comes to rest").expect("the sync runs");
}

async fn stored(app: &Booted) -> bool {
    let sql = format!("SELECT id FROM block_raw WHERE id = 'block:{WORD}'");
    let rows = app.engine.db_handle().query(&sql, Default::default()).await;
    !rows.expect("read the word").is_empty()
}

fn in_a_file(vault: &Path) -> bool {
    let id = format!(":ID: {WORD}\n");
    org_files(vault).iter().any(|(_, text)| text.contains(&id))
}

/// `Ok(false)`: the quit ended before the kill.
async fn check(kill: &Kill) -> Result<bool, TestCaseError> {
    let vault = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let (vault, state) = (vault.path(), state.path());
    std::fs::write(vault.join("page.org"), VAULT_ORG).unwrap();
    for file in 0..kill.files {
        let line = format!("taken-in-{file:02}");
        let text = format!("* {line}\n:PROPERTIES:\n:ID: {line}\n:END:\n");
        std::fs::write(vault.join(format!("{line}.org")), text).unwrap();
    }
    let gate = Gate::new();
    let app = start(vault, state, kill.loro, gate.clone()).await;
    gate.limit.send_replace(*gate.looks.borrow());
    create_block(&app.engine, WORD).await;
    if kill.loro {
        // The document has the edit at once, the database after the projection.
        let projection = app.injector.resolve_async::<LoroSyncControllerHandle>();
        projection.await.wait_settled().await.expect("it projects");
    }
    prop_assert!(
        stored(&app).await,
        "{:?}: the edit is not in the store",
        kill
    );

    // The sync's stop is the long part of a quit; a whole quit and a kill would
    // both end the share workers.
    let sync = app.injector.resolve_async::<FileSyncStarted>().await;
    let quit = tokio::spawn(async move { sync.handle.stop(HANGS_AFTER).await });
    tokio::time::sleep(QUIT_IS_HEARD).await;
    let held = *gate.held.borrow();
    gate.limit.send_modify(|limit| *limit += kill.looks);
    let mut holds = gate.held.subscribe();
    let mut quit = quit;
    let quit_ended = kill.looks > 0
        && tokio::select! {
            seen = holds.wait_for(|now| *now > held) => {
                seen.expect("the gate stays");
                false
            }
            _ = &mut quit => true,
            _ = tokio::time::sleep(HANGS_AFTER) => panic!("{kill:?}: the quit neither ends nor looks"),
        };
    let quit_ended = quit_ended || quit.is_finished();
    holon_app::kill_session(&app.injector)
        .await
        .expect("the kill stops every task of the session");
    quit.abort();
    let written_before = in_a_file(vault);
    drop(app);
    if quit_ended {
        return Ok(false);
    }

    let next = start(vault, state, kill.loro, Gate::new()).await;
    rests(&next).await;
    prop_assert!(stored(&next).await, "{:?}: the store lost the edit", kill);
    holon_app::shutdown_session(&next.injector)
        .await
        .expect("the next start quits");
    prop_assert!(
        in_a_file(vault),
        "{:?}: no file has the edit after the next start (written before the kill: {})",
        kill,
        written_before
    );
    Ok(!written_before)
}

#[test]
fn a_kill_during_the_quit_of_a_first_start_loses_no_word() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()
        .expect("a runtime");
    // Both stores run before the verdict, so a red names each store that fails.
    let fixed: Vec<String> = [true, false]
        .into_iter()
        .filter_map(|loro| {
            let kill = Kill {
                loro,
                files: 6,
                looks: 0,
            };
            match rt.block_on(check(&kill)) {
                Ok(true) => None,
                Ok(false) => Some(format!(
                    "{kill:?}: the kill came after the quit or after the write of the edit, so it proves nothing"
                )),
                Err(e) => Some(e.to_string()),
            }
        })
        .collect();
    assert!(fixed.is_empty(), "{}", fixed.join("\n"));
    let drawn = (any::<bool>(), 1..=12usize, 0..=6usize);
    let drawn = drawn.prop_map(|(loro, files, looks)| Kill { loro, files, looks });
    let config = Config {
        // A case has two starts.
        cases: 6,
        max_shrink_iters: 8,
        failure_persistence: None,
        ..Config::default()
    };
    let judged = TestRunner::new(config).run(&drawn, |kill| rt.block_on(check(&kill)).map(drop));
    judged.unwrap_or_else(|e| panic!("{e}"));
}
