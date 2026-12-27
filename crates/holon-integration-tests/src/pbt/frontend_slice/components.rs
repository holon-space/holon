//! The SUT component of the frontend slice: a [`CapProvider`] wrapping a
//! **real** headless frontend stack — the production `FrontendSession` +
//! `ReactiveEngine` over a Turso `BackendEngine`, built through the exact DI
//! path the GPUI/CLI frontends use ([`holon_app::new_from_config_with_di`]) —
//! but **windowless**: no GPUI, no geometry, no display link. This is the
//! ViewModel/Renderer slice of the future `E2ESut` replacement.
//!
//! @pbt kind sut-arm
//! @pbt covers frontend-slice — real headless `FrontendSession` +
//! `ReactiveEngine`   over Turso via the production DI path, windowless.
//! Provides `SutRenderer`   over the real CDC→watch→interpret path plus
//! `SutBackend`/nav/editor caps.
//!
//! It provides [`SutRenderer`] over the same headless interpret pipeline
//! `E2ESut` uses for its render invariants: `ReactiveEngine::ensure_watching` →
//! `ReactiveRenderedRows::snapshot` → `holon_frontend::interpret_pure` against
//! a `HeadlessBuilderServices`, then the shared `view_model_to_snapshot`. So
//! the catalog's renderer invariants run over the **real** CDC→watch→render
//! path, not a re-implementation.
//!
//! It also provides [`SutBackend`] over `block_raw` (so the block-tree catalog
//! runs over this realization too, §6) and hosts the sync owned-return
//! [`RefViewSelection`] cap (folded in here so it is never dead code, §F4).

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon::api::BackendEngine;
use holon_api::Block;
use holon_api::EntityUri;
use holon_api::QueryLanguage;
use holon_api::block_read_model::BlockDeltaSource;
use holon_app::HeadlessBuilderServices;
use holon_frontend::FrontendSession;
use holon_frontend::ReactiveEngineDriver;
use holon_frontend::StateToggleVerb;
use holon_frontend::UserDriver;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::reactive::ReactiveRenderedRows;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::IntegrationConnectTiming;
use holon_pbt_core::capabilities::SutAdviceMatview;
use holon_pbt_core::capabilities::SutAppLifecycle;
use holon_pbt_core::capabilities::SutBackend;
use holon_pbt_core::capabilities::SutBlockCreate;
use holon_pbt_core::capabilities::SutBlockTreeWrite;
use holon_pbt_core::capabilities::SutClockAdvance;
use holon_pbt_core::capabilities::SutDispatchHold;
use holon_pbt_core::capabilities::SutEditorMirrorRead;
use holon_pbt_core::capabilities::SutEditorMirrorWrite;
use holon_pbt_core::capabilities::SutEngineViews;
use holon_pbt_core::capabilities::SutEntityTypeRegister;
use holon_pbt_core::capabilities::SutErrorLog;
use holon_pbt_core::capabilities::SutExpandedRender;
use holon_pbt_core::capabilities::SutFocus;
use holon_pbt_core::capabilities::SutFocusWrite;
use holon_pbt_core::capabilities::SutFsWrites;
use holon_pbt_core::capabilities::SutHistory;
use holon_pbt_core::capabilities::SutHistoryWrite;
use holon_pbt_core::capabilities::SutHomeProfile;
use holon_pbt_core::capabilities::SutMatviews;
use holon_pbt_core::capabilities::SutMcpEmit;
use holon_pbt_core::capabilities::SutMutate;
use holon_pbt_core::capabilities::SutNavHistoryDrive;
use holon_pbt_core::capabilities::SutNavHistoryWrite;
use holon_pbt_core::capabilities::SutOrderKeys;
use holon_pbt_core::capabilities::SutOrgRead;
use holon_pbt_core::capabilities::SutOrgRender;
use holon_pbt_core::capabilities::SutQueryResults;
use holon_pbt_core::capabilities::SutReadModel;
use holon_pbt_core::capabilities::SutRebuildViews;
use holon_pbt_core::capabilities::SutRenderer;
use holon_pbt_core::capabilities::SutSeamMutate;
use holon_pbt_core::capabilities::SutSqlProjection;
use holon_pbt_core::capabilities::SutViewControl;
use holon_pbt_core::capabilities::SutViewSelection;
use holon_pbt_core::capabilities::SutWatch;
use holon_pbt_core::capabilities::SutWatchRegister;
use holon_pbt_core::capabilities::WatchRow;
use holon_pbt_core::capabilities::WidgetSnapshot;
use holon_pbt_core::composition::CapMap;
use holon_pbt_core::composition::CapProvider;
use holon_pbt_core::types::CycleTarget;
use holon_pbt_core::types::Mutation;
use holon_pbt_core::types::MutationEvent;
use tempfile::TempDir;

use crate::pbt::query::TestQuery;
use crate::pbt::sut_row_parsing::BLOCK_MATVIEW_SNAPSHOT_SQL;
use crate::pbt::sut_row_parsing::BLOCK_RAW_SNAPSHOT_SQL;
use crate::pbt::sut_row_parsing::parse_block_rows;
use crate::pbt::transitions::toggle_state::cycle_click_count;
use crate::pbt::types::MutationApply;
use crate::pbt::vm_snapshot::view_model_to_snapshot;
use crate::test_tracing::harness_probe;
use crate::vault_files::VaultFiles;

/// How long the headless component's FIRST layout render may take.
///
/// This is a cold-boot cost, not an interaction: the root slot query, the three
/// region `live_block`s, the sidebar's own SQL, and its first CDC batch all
/// happen on the first `snapshot_resolved`. Measured at ~0.5-0.8s idle
/// (`tests/sidebar_bind_latency_probe.rs`); the budget is set well above that
/// because the machine running the corpus is routinely building four crates at
/// once, and this phase must NOT be the thing that fails under load. It is
/// separate from — never added to — the 5s budget for one row's wiring.
const LAYOUT_BOOT_BUDGET: Duration = Duration::from_secs(30);

/// The longest rest of the file sync: between two listings of the vault, and
/// between two tries of a write that the disk refused.
const LISTING_EVERY: Duration = Duration::from_secs(300);

/// Raise a fixed test deadline to the scale-soak settle budget
/// (`HOLON_SOAK_SETTLE_MS`) when the soak is on. The frontend component's
/// settle/bind/postcondition deadlines (3-10s) are tuned for the keystone's
/// 3-block doc; at a 5-10k-block soak vault the sidebar/CDC streams
/// legitimately take longer, and a too-small deadline turns honest lag into a
/// false fail-loud. No-op (the fixed default) when the env var is unset.
fn soak_deadline(default: Duration) -> Duration {
    match std::env::var("HOLON_SOAK_SETTLE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
    {
        Some(ms) => default.max(Duration::from_millis(ms)),
        None => default,
    }
}

/// The fixed wall-clock instant every composed keystone frontend boot injects
/// as its `TestClock`, so "today" — and therefore the boot auto-create rule's
/// journal date and its deterministic id — is identical across runs and host
/// timezones. Paired with `KEYSTONE_CLOCK_UTC_OFFSET_SECONDS`, which states the
/// zone rather than inheriting one; the resulting boot day is 2026-01-16.
pub fn keystone_boot_ms() -> i64 {
    chrono::NaiveDate::from_ymd_opt(2026, 1, 15)
        .expect("valid keystone boot date")
        .and_hms_opt(12, 0, 0)
        .expect("valid keystone boot time")
        .and_utc()
        .timestamp_millis()
}

/// A fresh [`holon_api::TestClock`] pinned at [`keystone_boot_ms`] — the clock
/// the composed frontend boot injects so the production `ClockScheduler` seeds
/// the `clock` day row at a deterministic date.
pub fn keystone_boot_clock() -> Arc<holon_api::TestClock> {
    Arc::new(holon_api::TestClock::with_utc_offset(
        keystone_boot_ms(),
        crate::pbt::clock_state::KEYSTONE_CLOCK_UTC_OFFSET_SECONDS,
    ))
}

/// The keystone's settle waits for its targets, so the product watchdogs must
/// not fire first on a loaded host.
pub fn keystone_boot_timings() -> Arc<holon_api::Timings> {
    Arc::new(holon_api::Timings {
        actor_hang: Duration::from_secs(600),
        boot_gate_watchdog: Duration::from_secs(3600),
        ..Default::default()
    })
}

/// The civil date (`YYYY-MM-DD`) the keystone boot clock reports as "today" —
/// the `content` of the journal day-block the boot rule creates.
pub fn keystone_boot_journal_date() -> String {
    holon_api::CalendarDate::from_clock(keystone_boot_clock().as_ref()).ymd()
}

/// The deterministic id of the journal day-PAGE the boot auto-create rule fires
/// for [`keystone_boot_journal_date`]. Per the LogSeq-parity daily-note ruling
/// (2026-07-19) the rule emits `place: page(journals)`, so the day is a `Page`
/// whose id is the CANONICAL page identity
/// `PageId::for_path("Journals/{date}")` — a name-based UUIDv5 of the
/// name-chain, IDENTICAL to what org-ingest / `convert_block_to_page` /
/// wiki-link resolution assign to a page nested under the `journals`
/// folder-page (content "Journals"). Mirrors `fire_emit`'s page branch exactly,
/// so the reference model places the block in the SUT id space.
pub fn keystone_boot_journal_id() -> EntityUri {
    holon_api::link_parser::PageId::for_path(&format!("Journals/{}", keystone_boot_journal_date()))
        .expect("keystone journal page path is well-formed")
        .into_entity_uri()
}

/// The on-disk vault a boot runs over: the Turso file (`<temp>/test.db`), the
/// org root, and the org files in it. Outlives any single
/// boot, so a reboot re-opens the SAME store rather than a fresh one — that
/// difference is the whole point of `SutAppLifecycle::reboot`. A restore
/// builds one from a clone of a [`StoreSnapshot`]: a store a first boot
/// filled and shut down.
pub struct HeadlessStore {
    temp: TempDir,
    /// Apart from the config and the database.
    vault_root: PathBuf,
    org_fs: Arc<VaultFiles>,
    org_emitted: crate::pbt::convergence::EmittedChanges,
    org_root: PathBuf,
    /// Tracked user-doc org files. `soak-*` load files are deliberately absent
    /// (see `new_impl`).
    org_paths: Vec<PathBuf>,
}

impl HeadlessStore {
    pub(crate) fn org_root(&self) -> &PathBuf {
        &self.org_root
    }

    pub(crate) fn db_path(&self) -> PathBuf {
        self.temp.path().join("test.db")
    }

    pub(crate) fn config_dir(&self) -> PathBuf {
        self.temp.path().to_path_buf()
    }
}

/// The vault dir under the temp dir, named as the mobile entries name it.
const VAULT_DIR: &str = "holon-pkm";

/// A [`HeadlessStore`] after a clean shutdown, which any number of
/// components boot over copies of. Its own files are never booted.
pub struct StoreSnapshot {
    dir: TempDir,
    org_fs: VaultFiles,
    org_root: PathBuf,
    /// Relative to `org_root`.
    org_paths: Vec<PathBuf>,
}

impl StoreSnapshot {
    /// The directory that a restore clones.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// The files under [`Self::org_root`].
    pub fn org_fs(&self) -> &VaultFiles {
        &self.org_fs
    }

    pub fn org_root(&self) -> &Path {
        &self.org_root
    }
}

/// Clones every file of `from` into the existing directory `to` as APFS
/// copy-on-write clones.
fn clone_dir(from: &Path, to: &Path) {
    let status = std::process::Command::new("cp")
        .arg("-c")
        .arg("-R")
        .arg(from.join("."))
        .arg(to)
        .status()
        .unwrap_or_else(|e| panic!("[snapshot boot] run cp -c: {e}"));
    assert!(
        status.success(),
        "[snapshot boot] cp -c -R {} {} failed: {status}",
        from.display(),
        to.display()
    );
}

/// Everything one boot owns. A reboot drops this whole value and builds a
/// replacement over the same [`HeadlessStore`]; nothing here may be cached by a
/// cap across that swap, which is why the composed harness rebuilds its
/// `CapMap` instead of holding these `Arc`s (see `composed::harness::apply`).
struct BootedSession {
    engine: Arc<BackendEngine>,
    reactive: Arc<ReactiveEngine>,
    live_queries: super::live_query_rows::LiveQueryRows,
    driver: Arc<ReactiveEngineDriver>,
    session: Arc<FrontendSession>,
    injector: fluxdi::Injector,
    org_scanned_through: u64,
}

impl Drop for BootedSession {
    fn drop(&mut self) {
        crate::test_environment::end_dropped_session(
            &self
                .injector
                .resolve::<holon_api::lifecycle::SessionShutdown>(),
        );
    }
}

/// The boot inputs a reboot must reproduce exactly. Held so the second boot
/// differs from the first ONLY in the store already being populated.
#[derive(Clone)]
struct BootParams {
    settle: Duration,
    loro_enabled: bool,
    editor_leg: holon_pbt_core::EditorLeg,
    clock: Option<Arc<holon_api::TestClock>>,
    peer_id: Option<u64>,
    sidecar_yaml: Option<String>,
    timings: Arc<holon_api::Timings>,
    /// The store the session is bound to instead of a fresh in-memory one.
    secret_store: Option<Arc<dyn holon_secrets::KeychainStore>>,
}

/// What stays when a process ends where it stands: the files, and what the next
/// boot needs to open them.
pub struct AfterStop {
    store: Arc<HeadlessStore>,
    boot_params: BootParams,
    database: holon::di::session_database::SessionDatabase,
    connect: Option<IntegrationConnectTiming>,
}

impl AfterStop {
    /// The runtime of the session that stopped must be gone.
    pub async fn boot(&self) -> HeadlessFrontendComponent {
        self.database
            .freed(holon::di::session_database::FREE_WITHIN)
            .await
            .unwrap_or_else(|e| panic!("[boot after a stop] {e:#}"));
        let (store, params) = (self.store.clone(), self.boot_params.clone());
        HeadlessFrontendComponent::boot_over(store, params, self.connect).await
    }
}

/// What a reboot does while the vault is free: after the old session shut
/// down and before the new one boots.
#[derive(Clone, Debug)]
pub enum RebootGap {
    Nothing,
    /// The store of another device waits here, so the boot adds its blocks.
    JoinReady,
    /// Boot with the consolidator flipped; it must fail with invariant 10.
    EpochFlipRejected,
    /// An external editor cuts `block_id`'s section out of `doc`'s org file.
    DeleteHeadline {
        block_id: EntityUri,
        doc: EntityUri,
    },
    /// Every `.cook` read is held from the shutdown on (D108.a).
    BacklogHeld,
    /// Another process holds the database file from the shutdown on.
    DatabaseHeld,
    /// The other process lets go of the database before the shutdown.
    DatabaseReleased,
    /// The database records another scalar-function set, as one an older
    /// binary built does.
    FunctionSetChanged,
    /// The app dies while `doc`'s file churns: the store holds every edit,
    /// the file what the last landed write left, and the churn ends with the
    /// process. What the next boot meets is the whole point — when `owed`, a
    /// file behind its store.
    ///
    /// The death is `holon_app::kill_session`: it waits for nothing and saves
    /// nothing, so the step ends when the tasks have stopped and the locks are
    /// free. Just before it, the live write-back must owe `doc` exactly when
    /// the model says `owed`.
    Crashed {
        doc: EntityUri,
        retitle: Option<holon_pbt_core::types::RetitleWhileDown>,
        owed: bool,
    },
}

/// Make `db_path` record a scalar-function set no binary registers.
fn record_foreign_function_set(db_path: &std::path::Path) {
    let db = holon::storage::turso::TursoBackend::open_database(db_path)
        .unwrap_or_else(|e| panic!("[reboot] open {} between boots: {e}", db_path.display()));
    let conn = db
        .connect(holon::storage::turso::ConnectOpts::new())
        .unwrap_or_else(|e| panic!("[reboot] connect: {e}"));
    for sql in [
        "CREATE TABLE IF NOT EXISTS holon_db_fn_set (signature TEXT NOT NULL)",
        "DELETE FROM holon_db_fn_set",
        format!(
            "INSERT INTO holon_db_fn_set (signature) VALUES ('older_binary_fn/1/v1;{}')",
            holon::storage::db_open::VIEW_FORMAT
        )
        .as_str(),
    ] {
        conn.execute(sql)
            .unwrap_or_else(|e| panic!("[reboot] {sql}: {e}"));
    }
}

/// A composition component wrapping a real headless frontend stack. Owns the
/// `HeadlessStore` and the current `BootedSession` so background tasks and
/// the on-disk (in-memory FS) org root stay alive for the component's lifetime.
pub struct HeadlessFrontendComponent {
    /// The current boot. Swapped wholesale by [`Self::reboot`]; every read goes
    /// through an accessor so no call site can hold a handle across a reboot.
    /// `None` only INSIDE [`Self::reboot`], between taking the old boot out and
    /// installing the replacement — the window in which the component must hold
    /// no clone of the dead boot for the assert there to mean anything.
    boot: std::sync::RwLock<Option<Arc<BootedSession>>>,
    /// The vault both boots run over.
    store: Arc<HeadlessStore>,
    /// Replayed verbatim by [`Self::reboot`].
    boot_params: BootParams,
    /// `query_id → query:<hash>` registry-key mapping for the watches this
    /// component has registered (E1: `SutWatch` over the PRODUCTION reactive
    /// watch surface). Production keys query watches by content hash, so the
    /// component tracks the test's `query_id` against the engine key it got
    /// back from [`ReactiveEngine::watch_query_live`], plus the
    /// `WatchGuard` that keeps the query watcher alive (dropping the entry
    /// releases it).
    watches: Mutex<Vec<(String, EntityUri, holon_frontend::WatchGuard)>>,
    /// `(resolved doc-block id, file path)` per tracked org file, cached from a
    /// clean boot parse — the disk-independent doc mapping `SutOrgRender`
    /// renders by. Tracked user-doc org files (doc page id → path).
    /// Interior-mutable: seeded at boot AND appended by `create_document`
    /// so a mid-run `CreateDocument` doc becomes a valid target for
    /// `BulkExternalAdd`/External `ApplyMutation` (which look up the file).
    documents: Mutex<Vec<(EntityUri, PathBuf)>>,
    /// The active view/mode name (`SutViewControl::switch_view` writes it,
    /// `SutViewSelection::current_view` reads it). Honest tracked state
    /// replacing the former hardcoded `"all"` stub — a faithful port of
    /// `TestEnvironment`'s `current_view` (default `"all"`). Drives the
    /// `SwitchView` PBT transition's effect so the view-selection oracle
    /// observes it on the composed path.
    current_view: Mutex<String>,
    /// What the user read in each standing question about an emptied file, by
    /// the subject of its condition. The answer carries this text.
    questions_read: Mutex<HashMap<String, String>>,
    /// The watcher loses the event of the next external write.
    next_event_lost: std::sync::atomic::AtomicBool,
    /// Shared oracle-synthetic → SUT-real id map (the same [`IdResolver`] the
    /// composed [`OpDispatchWriter`] accumulates split reconciliations into).
    /// Set by the composed builder so the id-taking nav/focus caps
    /// (`pin_block`/`apply_navigate_focus`/`apply_focus_editable_text`)
    /// translate an oracle id (e.g. a synthetic `block::split-N` the
    /// generator drew from the oracle's descendants) to the real minted id
    /// before dispatching — exactly as the block-tree writer already does.
    /// Unset (`OnceLock` empty) ⇒ identity resolution (the fixed-id slices,
    /// where oracle id == store id).
    resolver: std::sync::OnceLock<crate::pbt::op_write_cap::IdResolver>,
    /// Per-tick memo of the headless `widget_tree_snapshot` (the expensive
    /// recursive `interpret_pure` + resample pass). ~12 ViewModel/render
    /// invariants read the SAME root tree each check tick; without sharing,
    /// each recomputes the full snapshot — measured at ~96% of per-tick wall
    /// (median ~1.9s/tick) on the composed keystone. Populated on the first
    /// snapshot read of a check, served to the rest, and cleared before every
    /// mutation and at the start of every check
    /// (`ComposedSlice::invalidate_render_caches`).
    ///
    /// Only consulted/populated when `render_cache_enabled` is set (armed by
    /// the composed builder, whose harness guarantees the before-mutation
    /// invalidation contract). OFF for every other consumer of this component
    /// (e.g. the frontend structural slice), which recomputes each snapshot as
    /// before — so no consumer can accidentally observe a stale memo.
    render_snapshot_cache: Mutex<Option<WidgetSnapshot>>,
    /// Arms `render_snapshot_cache`. OFF by default; the composed builder turns
    /// it on via `enable_render_cache` after boot.
    render_cache_enabled: std::sync::atomic::AtomicBool,
    /// `(block id, content)` for every block the production
    /// [`holon_core::WriteTierAuthority`] classifies as read-only-homed, taken
    /// once after the boot ingest. `None` until the composed builder calls
    /// [`Self::snapshot_read_only_ingest`]; the invariant reads it as the
    /// baseline the file — not the store — authored.
    read_only_ingest: Mutex<Option<Vec<(String, String)>>>,
    /// The ids Holon wrote for the lines of every pasted copy, in file order.
    ids_of_pasted_lines: Mutex<Vec<EntityUri>>,
    /// `(writes aimed at a read-only-homed block, writes the dispatcher
    /// refused)` since the current boot. Counted separately so a run that
    /// attempted nothing is distinguishable from a run whose refusals all
    /// fired.
    read_only_attempts: Mutex<(usize, usize)>,
    /// The other process's hold on `test.db`, from a held reboot to its
    /// release.
    database_hold: Mutex<Option<holon_turso::db_open::held_lock_seam::AnotherProcessHolds>>,
    /// `(attempts, refusals)` for the ingest-origin compound rung — the
    /// constituent-provenance half of the same gate.
    read_only_ingest_compound: Mutex<(usize, usize)>,
    /// The outcome of every `EditDecisionSubtree`, in dispatch order.
    shape_edit_outcomes: Mutex<Vec<Result<(), String>>>,
    /// Per followed entity (a type declared through
    /// [`SutTypedEntity::declare_typed_schema`], or one the integration
    /// mirrors), the operation names a row of it resolved with on the profile
    /// signal's latest value: what an open view renders.
    rerendered_operations: Arc<Mutex<HashMap<String, BTreeSet<String>>>>,
    /// The external MCP server every boot of this component connects to.
    /// `None` for the boots that install no integration.
    integration_peer: Option<crate::fake_mcp_module::FakeMcpPeer>,
    /// The list app every boot's remote-list round talks to; it keeps its list
    /// across Holon's restarts.
    remote_list_app: Arc<crate::pbt::remote_list_fixture::FakeListApp>,
}

/// Does this defining SELECT carry a real BIND PLACEHOLDER (so
/// `inv-matview-consistent-with-recompute` cannot recompute it)?
///
/// A SUBSTRING test is wrong in both directions, which is why this is a
/// scanner: `trust_proposals`' SELECT is fully static but its `json_extract`
/// JSON paths hold `$` inside string LITERALS (skipped every run — the view was
/// never recomputed), while `:name` / `@name` placeholders are real and a
/// `?`/`$` search misses them entirely (recomputed with an unbound parameter).
///
/// So: scan outside single-quoted literals (`''` escapes), double-quoted
/// identifiers, `--` line comments and `/* */` block comments, and report
/// SQLite's four placeholder forms — `?`, `?NNN`, `$name`, `:name`, `@name`.
/// A hand scanner rather than a SQL parser dependency; the cases are pinned by
/// `placeholder_scan_tests`.
fn has_bind_placeholder(select_sql: &str) -> bool {
    let b = select_sql.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'\'' => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\'' {
                        // `''` is an escaped quote, not the end of the literal.
                        if i + 1 < b.len() && b[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += 1;
                }
                i += 1;
            }
            b'-' if i + 1 < b.len() && b[i + 1] == b'-' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            // `?` alone or `?NNN` is always a placeholder.
            b'?' => return true,
            // `$name` / `:name` / `@name` only when a name actually follows —
            // a bare sigil is not a bind parameter.
            b'$' | b':' | b'@' => {
                let next = b.get(i + 1).copied().unwrap_or(b' ');
                if next.is_ascii_alphanumeric() || next == b'_' {
                    return true;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    false
}

#[cfg(test)]
mod placeholder_scan_tests {
    use super::has_bind_placeholder;

    /// The defining SELECT of `trust_proposals_matview.sql`, verbatim: a fully
    /// STATIC select whose only `$`s live inside single-quoted JSON-path
    /// literals. `inv-matview-consistent-with-recompute` must RECOMPUTE it; the
    /// substring predicate skipped it on every run, so any IVM defect on that
    /// view was invisible to the keystone.
    const TRUST_PROPOSALS_SELECT: &str = "SELECT\n    id,\n    json_extract(properties, \
        '$._proposal.status') AS status,\n    json_extract(properties, '$._proposal.entity') AS \
        entity,\n    content\nFROM block_raw\nWHERE json_extract(properties, '$._proposal') IS \
        NOT NULL";

    #[test]
    fn static_json_path_select_is_not_a_placeholder() {
        assert!(
            !has_bind_placeholder(TRUST_PROPOSALS_SELECT),
            "trust_proposals' SELECT is static — its `$`s are inside string literals, so the \
             recompute oracle must not skip it"
        );
    }

    #[test]
    fn real_placeholders_are_detected() {
        assert!(has_bind_placeholder("SELECT * FROM t WHERE id = ?"));
        assert!(has_bind_placeholder("SELECT * FROM t WHERE id = ?1"));
        assert!(has_bind_placeholder("SELECT * FROM t WHERE id = $id"));
        assert!(has_bind_placeholder("SELECT * FROM t WHERE id = :id"));
        assert!(has_bind_placeholder("SELECT * FROM t WHERE id = @id"));
    }

    #[test]
    fn placeholder_characters_inside_literals_and_comments_are_not_placeholders() {
        assert!(!has_bind_placeholder("SELECT '$x' AS a"));
        assert!(!has_bind_placeholder("SELECT '?' AS a"));
        assert!(!has_bind_placeholder("SELECT ':name' AS a"));
        // An escaped quote ('') keeps the scanner inside the literal.
        assert!(!has_bind_placeholder("SELECT 'it''s $x' AS a"));
        assert!(!has_bind_placeholder("SELECT 1 -- what? $x\n"));
        assert!(!has_bind_placeholder("SELECT 1 /* what? $x */"));
        // A literal that CLOSES still exposes a later real placeholder.
        assert!(has_bind_placeholder("SELECT '$lit' AS a WHERE b = ?"));
    }
}

impl HeadlessFrontendComponent {
    /// Stand up a windowless frontend session over the given org files (written
    /// to an in-memory FS before the engine boots, exactly as a real frontend
    /// finds files already on disk), then settle briefly for the initial CDC
    /// sync. `org_files` is `(filename, content)`. Loro is OFF (Turso-only
    /// storage) — the navigation/structural slices don't need the CRDT layer.
    pub async fn new(org_files: &[(&str, &str)], settle: Duration) -> Self {
        Self::new_with_loro(org_files, settle, false).await
    }

    /// Fork B — disk-truth enumeration of the `#+ID:` header of every `.org`
    /// file currently on disk in the watched vault root, via the production
    /// `scan_directory` port (NOT the boot-time tracked `documents` list).
    ///
    /// A file MATERIALIZED after boot — e.g. B2's fileless-page sweep writes a
    /// fresh `<page>.org` for a page that owned no file — is invisible to
    /// `snapshot_org_render_pairs`, which iterates only files tracked at boot.
    /// A test asserting that materialization actually landed on disk must
    /// read the disk directly. Returns each org file's bare `#+ID:` value;
    /// files with no `#+ID:` line are skipped.
    pub async fn disk_org_file_ids(&self) -> Vec<String> {
        self.disk_org_files()
            .await
            .into_iter()
            .filter_map(|(_, id)| id)
            .collect()
    }

    /// Fork B — every `.org` file on disk in the watched root, except a
    /// conflict copy, paired with its
    /// bare `#+ID:` header value (absolute path, `None` id if the file has
    /// no `#+ID:`). The path is where B2 actually materialized a page —
    /// which for a fileless child of a companion is NESTED
    /// (`<companion>/<child>.org`, e.g. `my-notes/child-note.org`), not a
    /// flat top-level file — so a test must DISCOVER the path by id rather
    /// than assume it.
    pub async fn disk_org_files(&self) -> Vec<(PathBuf, Option<String>)> {
        use holon_filesystem::FileSystem;
        let scanned = FileSystem::scan_directory(self.org_fs().as_ref(), self.org_root())
            .await
            .expect("Fork B disk_org_files: scan_directory failed");
        let mut out = Vec::new();
        for path in scanned.files {
            if path.extension().and_then(|e| e.to_str()) != Some("org")
                || holon_core::conflict_copy::is_conflict_copy(&path)
            {
                continue;
            }
            let content = FileSystem::read_to_string(self.org_fs().as_ref(), &path)
                .await
                .expect("Fork B disk_org_files: read org file");
            let id = content
                .lines()
                .find_map(|l| l.trim().strip_prefix("#+ID:").map(|v| v.trim().to_string()));
            out.push((path, id));
        }
        out
    }

    /// Every `.org` file on disk paired with its full text. The disk-truth
    /// observable for content-loss oracles: a body that exists in no file's
    /// text is gone from the user's vault, whatever the store still holds.
    pub async fn disk_org_contents(&self) -> Vec<(PathBuf, String)> {
        use holon_filesystem::FileSystem;
        let scanned = FileSystem::scan_directory(self.org_fs().as_ref(), self.org_root())
            .await
            .expect("disk_org_contents: scan_directory failed");
        let mut out = Vec::new();
        for path in scanned.files {
            if path.extension().and_then(|e| e.to_str()) != Some("org") {
                continue;
            }
            let content = FileSystem::read_to_string(self.org_fs().as_ref(), &path)
                .await
                .expect("disk_org_contents: read org file");
            out.push((path, content));
        }
        out
    }

    /// Every file under the vault root paired with its full text.
    pub async fn vault_file_contents(&self) -> Vec<(PathBuf, String)> {
        use holon_filesystem::FileSystem;
        let scanned = FileSystem::scan_directory(self.org_fs().as_ref(), self.org_root())
            .await
            .expect("vault_file_contents: scan_directory failed");
        let mut out = Vec::new();
        for path in scanned.files {
            let content = FileSystem::read_to_string(self.org_fs().as_ref(), &path)
                .await
                .unwrap_or_else(|e| panic!("vault_file_contents: read {}: {e}", path.display()));
            out.push((path, content));
        }
        out
    }

    /// Each page and the file that holds it now, by the `#+ID:` in the file:
    /// the tracked documents first, then the pages that write-back gave a file
    /// after boot. A document without a file, or a page with two, panics.
    ///
    /// A tracked file whose `#+ID:` line is gone counts at its tracked path,
    /// so that its damaged text is compared. `index.org` is left out: the
    /// reference models the layout as blocks, not as an org file.
    pub(crate) async fn page_files(&self) -> Vec<(EntityUri, PathBuf)> {
        let default_doc = holon_api::default_doc_block_uri();
        let disk = self.disk_org_files().await;
        let mut homes: Vec<(EntityUri, Vec<PathBuf>)> = self
            .documents
            .lock()
            .expect("documents lock")
            .iter()
            .map(|(id, _)| (id.clone(), Vec::new()))
            .collect();
        for (path, id) in &disk {
            let Some(bare) = id else { continue };
            let id = EntityUri::from_raw(&format!("block:{bare}"));
            if id == default_doc {
                continue;
            }
            match homes.iter_mut().find(|(home, _)| *home == id) {
                Some((_, files)) => files.push(path.clone()),
                None => homes.push((id, vec![path.clone()])),
            }
        }
        let mut wrong = Vec::new();
        let mut found = Vec::new();
        {
            let mut documents = self.documents.lock().expect("documents lock");
            for (id, files) in homes {
                let tracked = documents.iter_mut().find(|(doc, _)| *doc == id);
                match (files.as_slice(), tracked) {
                    ([file], tracked) => {
                        if let Some((_, path)) = tracked {
                            path.clone_from(file);
                        }
                        found.push((id, file.clone()));
                    }
                    ([], Some((_, path))) if disk.contains(&(path.clone(), None)) => {
                        found.push((id, path.clone()));
                    }
                    _ => wrong.push((id, files)),
                }
            }
        }
        if !wrong.is_empty() {
            let blocks = self.all_blocks().await;
            let wrong: Vec<String> = wrong
                .iter()
                .map(|(id, files)| {
                    let title = blocks.iter().find(|b| b.id == *id).map(|b| b.title());
                    format!(
                        "page {id}, title {title:?}, is in {} files {files:?}",
                        files.len()
                    )
                })
                .collect();
            panic!("a page must be in exactly one org file: {wrong:#?}; files on disk: {disk:#?}");
        }
        found
    }

    /// The org file that holds the page `doc_uri` now.
    pub(crate) async fn resolve_doc_file_path(&self, doc_uri: &EntityUri) -> Option<PathBuf> {
        self.page_files()
            .await
            .into_iter()
            .find(|(id, _)| id == doc_uri)
            .map(|(_, path)| path)
    }

    /// Fork B echo-test helper — re-trigger the production `FileSyncController`
    /// watcher over an absolute on-disk path (tracked or freshly materialized),
    /// by the same touch-then-restore dance `simulate_restart` uses for
    /// tracked files: append a space, await the ingest, restore, then settle
    /// the projections. Used to prove that re-ingesting a
    /// B2-materialized page file is idempotent (the echo's hash equals the
    /// file's write-back `Base` — no re-mint, no re-write).
    pub async fn pump_watcher_over_disk_path(&self, path: &Path) {
        use holon_filesystem::FileSystem;
        let content = FileSystem::read_to_string(self.org_fs().as_ref(), path)
            .await
            .unwrap_or_else(|e| {
                panic!("[pump_watcher_over_disk_path] read {path:?} failed: {e:#}")
            });
        FileSystem::write(
            self.org_fs().as_ref(),
            path,
            format!("{content} ").as_bytes(),
        )
        .await
        .unwrap_or_else(|e| panic!("[pump_watcher_over_disk_path] touch {path:?} failed: {e:#}"));
        self.await_ingest(path, "pump_watcher_over_disk_path").await;
        FileSystem::write(self.org_fs().as_ref(), path, content.as_bytes())
            .await
            .unwrap_or_else(|e| {
                panic!("[pump_watcher_over_disk_path] restore {path:?} failed: {e:#}")
            });
        self.settle_projections("pump_watcher_over_disk_path").await;
    }

    /// Fork B echo-test helper — the current `block_raw` id-set. Set equality
    /// before/after a watcher pump proves no page was re-minted under a new id.
    pub async fn store_block_ids(&self) -> std::collections::BTreeSet<String> {
        self.all_blocks()
            .await
            .into_iter()
            .map(|b| b.id.to_string())
            .collect()
    }

    /// Like [`Self::new_with_loro`] but injects a controllable [`TestClock`]
    /// into the engine's DI as `InjectedClock`, so the production
    /// `ClockScheduler` ticks on it. The keystone `AdvanceDay` transition
    /// (ADR 0024 §6) then advances this clock through `SutClockAdvance`,
    /// driving day-rollover re-fires of the journal rule down the real
    /// reactive path.
    pub async fn new_with_clock(
        org_files: &[(&str, &str)],
        settle: Duration,
        loro_enabled: bool,
        clock: Arc<holon_api::TestClock>,
    ) -> Self {
        Self::new_impl(org_files, settle, loro_enabled, Some(clock), None, None).await
    }

    /// [`Self::new_with_clock`] with an MCP sidecar's entities registered
    /// BEFORE the boot org scan, so `[[<entity>:<id>]]` targets in `org_files`
    /// classify against them on FIRST ingest — the order a vault whose
    /// integration is already installed actually boots in.
    ///
    /// Needed because every built-in entity is single-word: the registry is
    /// keyed by SQL table name (underscored) and a scheme is hyphenated, so
    /// only a multi-word entity can tell a working scheme/table-name join from
    /// a broken one, and no built-in supplies that.
    ///
    /// WARNING: this registers the sidecar's scheme into the SUT only. If the
    /// reference lens's `normalize_content_for_org_roundtrip_with` classifier
    /// isn't ALSO given the scheme, mirror-class divergences will show up and
    /// get misattributed to prod instead of the test oracle.
    pub async fn new_with_clock_and_sidecar(
        org_files: &[(&str, &str)],
        settle: Duration,
        loro_enabled: bool,
        clock: Arc<holon_api::TestClock>,
        sidecar_yaml: &str,
    ) -> Self {
        Self::new_impl(
            org_files,
            settle,
            loro_enabled,
            Some(clock),
            None,
            Some(sidecar_yaml),
        )
        .await
    }

    /// [`Self::new_with_clock`] with the session's Loro peer id pinned.
    /// Required when two components live in ONE process (the two-instance
    /// sharing slice): `HOLON_LORO_PEER_ID` is process-global, so both
    /// would author under the same peer id and never converge.
    pub async fn new_with_clock_and_peer_id(
        org_files: &[(&str, &str)],
        settle: Duration,
        loro_enabled: bool,
        clock: Arc<holon_api::TestClock>,
        peer_id: u64,
    ) -> Self {
        Self::new_impl(
            org_files,
            settle,
            loro_enabled,
            Some(clock),
            Some(peer_id),
            None,
        )
        .await
    }

    /// The composed keystone's boot: the drawn editor leg decides whether the
    /// cell registry is installed, independently of `loro_enabled`.
    #[allow(clippy::too_many_arguments)] // one arg per wired component axis
    pub async fn new_for_wiring(
        org_files: &[(&str, &str)],
        settle: Duration,
        loro_enabled: bool,
        editor_leg: holon_pbt_core::EditorLeg,
        clock: Arc<holon_api::TestClock>,
        peer_id: Option<u64>,
        connect: IntegrationConnectTiming,
        boot_fault: &holon_pbt_core::BootFault,
        secret_store: Option<Arc<dyn holon_secrets::KeychainStore>>,
    ) -> Self {
        Self::new_impl_with_leg(
            org_files,
            settle,
            loro_enabled,
            editor_leg,
            Some(clock),
            peer_id,
            None,
            Some(connect),
            boot_fault,
            keystone_boot_timings(),
            secret_store,
        )
        .await
    }

    /// The `DebugServices` the session's MCP server reads, filled at boot by
    /// the same populator the app runs.
    pub fn mcp_debug_services(&self) -> Arc<holon_mcp::server::DebugServices> {
        self.injector()
            .resolve::<holon_mcp::server::DebugServices>()
    }

    /// The container's live entity registry — the ONE the link classifier
    /// reads, so registering an entity here flips its `[[scheme:id]]` links to
    /// resolved exactly as installing an integration does at runtime.
    pub async fn type_registry(&self) -> Arc<holon_profiles::TypeRegistry> {
        self.injector()
            .resolve_async::<holon_profiles::TypeRegistry>()
            .await
    }

    /// Like [`Self::new`] but with the Loro CRDT layer ENABLED — the production
    /// bootstrap then registers `LoroModule` (the `BlockCellRegistry` backing
    /// `MutableText`) and ingests the org tree through Loro storage, so the
    /// editor caps (`SutEditorMirrorWrite`) can resolve a block's
    /// `content_raw` cell and type into it. Required for any config that
    /// drives `TypeChars`/`DeleteBackward` (the editor primitives are
    /// no-ops without a `MutableText`, exactly why
    /// `general_e2e_pbt_sql_only` can't run them).
    pub async fn new_with_loro(
        org_files: &[(&str, &str)],
        settle: Duration,
        loro_enabled: bool,
    ) -> Self {
        Self::new_impl(org_files, settle, loro_enabled, None, None, None).await
    }

    async fn new_impl(
        org_files: &[(&str, &str)],
        settle: Duration,
        loro_enabled: bool,
        clock: Option<Arc<holon_api::TestClock>>,
        peer_id: Option<u64>,
        sidecar_yaml: Option<&str>,
    ) -> Self {
        let editor_leg = if loro_enabled {
            holon_pbt_core::EditorLeg::Cell
        } else {
            holon_pbt_core::EditorLeg::Dispatch
        };
        Self::new_impl_with_leg(
            org_files,
            settle,
            loro_enabled,
            editor_leg,
            clock,
            peer_id,
            sidecar_yaml,
            None,
            &holon_pbt_core::BootFault::None,
            Default::default(),
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)] // one arg per wired component axis
    async fn new_impl_with_leg(
        org_files: &[(&str, &str)],
        settle: Duration,
        loro_enabled: bool,
        editor_leg: holon_pbt_core::EditorLeg,
        clock: Option<Arc<holon_api::TestClock>>,
        peer_id: Option<u64>,
        sidecar_yaml: Option<&str>,
        connect: Option<IntegrationConnectTiming>,
        boot_fault: &holon_pbt_core::BootFault,
        timings: Arc<holon_api::Timings>,
        secret_store: Option<Arc<dyn holon_secrets::KeychainStore>>,
    ) -> Self {
        assert!(
            loro_enabled || editor_leg == holon_pbt_core::EditorLeg::Dispatch,
            "EditorLeg::Cell needs Loro: the cell is a Loro text, so a SqlOnly boot can only \
             commit through the dispatcher"
        );
        let temp = TempDir::new().expect("temp dir");
        let canonical_temp = std::fs::canonicalize(temp.path()).expect("canonicalize temp dir");
        let missing_vault = *boot_fault == holon_pbt_core::BootFault::MissingVaultDir;
        let vault_root = temp.path().join(VAULT_DIR);
        let org_root = canonical_temp.join(VAULT_DIR);
        let org_fs = Arc::new(VaultFiles::default());
        if missing_vault {
            // Only an existing folder holds the seed files, so the app's own
            // vault step comes before them.
            assert!(
                !vault_root.exists(),
                "a missing-vault boot starts without its vault"
            );
            holon_app::vault_lock::ensure_vault_dir(&vault_root)
                .unwrap_or_else(|e| panic!("the mobile entry's vault step failed: {e:#}"));
        } else {
            org_fs.mkdir_all(&org_root);
        }
        let in_vault: Vec<_> = std::fs::read_dir(&vault_root)
            .expect("list the vault before the start")
            .map(|entry| entry.expect("a vault entry").file_name())
            .collect();
        eprintln!("[vault before the start] fault {boot_fault:?}, files {in_vault:?}");

        let mut org_paths: Vec<PathBuf> = Vec::new();
        for (filename, content) in org_files {
            let file_path = org_root.join(filename);
            if let Some(parent) = file_path.parent() {
                org_fs.mkdir_all(parent);
            }
            holon_filesystem::FileSystem::write(org_fs.as_ref(), &file_path, content.as_bytes())
                .await
                .expect("write seed org file");
            // Scale-soak vault docs (`soak-*.org`) are background LOAD: written
            // to disk (so the session's file-sync ingests them into the store —
            // the whole point) but NOT tracked in `org_paths`. Tracking them
            // would drag thousands of oracle-unknown blocks into the org
            // readers (`SutOrgRead` / `SutOrgRender` / the external-mutation
            // doc rewriter) and false-RED `inv-blocks-match-ref/org`. The org
            // invariants keep the keystone-sized comparison surface; the soak
            // load is exercised via store/CDC/Loro. A non-org seed file (the
            // read-only `.cook` recipe) is written to the vault so the
            // file-sync controller ingests it, but never tracked: the org
            // readers (`SutOrgRead` / `SutOrgRender`) parse what they are
            // handed AS org, and a cooklang file parsed as org is a divergence
            // the fixture invented.
            if !filename.starts_with("soak-") && filename.ends_with(".org") {
                org_paths.push(file_path);
            }
        }

        let store = Arc::new(HeadlessStore {
            temp,
            vault_root,
            org_emitted: crate::pbt::convergence::EmittedChanges::watch(
                org_fs.as_ref(),
                org_fs.last_change_seq(),
            ),
            org_fs,
            org_root,
            org_paths,
        });
        if let holon_pbt_core::BootFault::PriorCrash(prior) = boot_fault {
            holon_frontend::panic_record::PanicRecord {
                message: prior.message.clone(),
                location: prior.location.clone(),
                thread: prior.thread.clone(),
            }
            .write_to(&store.config_dir())
            .expect("seed the prior run's panic record");
        }
        let boot_params = BootParams {
            settle,
            loro_enabled,
            editor_leg,
            clock,
            peer_id,
            sidecar_yaml: sidecar_yaml.map(str::to_string),
            timings,
            secret_store,
        };
        Self::boot_over(store, boot_params, connect).await
    }

    /// Boots a session over `store` and builds the component around it.
    async fn boot_over(
        store: Arc<HeadlessStore>,
        boot_params: BootParams,
        connect: Option<IntegrationConnectTiming>,
    ) -> Self {
        let integration_peer = match connect {
            Some(timing) => {
                let peer = crate::fake_mcp_module::FakeMcpPeer::start(timing).await;
                peer.install(store.temp.path());
                Some(peer)
            }
            None => None,
        };
        let booted = Self::boot_session(&store, &boot_params).await;
        let documents = Self::cache_doc_ids(&store).await;

        let component = Self {
            boot: std::sync::RwLock::new(Some(Arc::new(booted))),
            store,
            boot_params,
            watches: Mutex::new(Vec::new()),
            documents: Mutex::new(documents),
            current_view: Mutex::new("all".to_string()),
            questions_read: Mutex::default(),
            next_event_lost: Default::default(),
            resolver: std::sync::OnceLock::new(),
            render_snapshot_cache: Mutex::new(None),
            render_cache_enabled: std::sync::atomic::AtomicBool::new(false),
            read_only_ingest: Mutex::new(None),
            ids_of_pasted_lines: Mutex::new(Vec::new()),
            read_only_attempts: Mutex::new((0, 0)),
            database_hold: Mutex::new(None),
            shape_edit_outcomes: Mutex::new(Vec::new()),
            rerendered_operations: Arc::new(Mutex::new(HashMap::new())),
            read_only_ingest_compound: Mutex::new((0, 0)),
            integration_peer,
            remote_list_app: crate::pbt::remote_list_fixture::FakeListApp::seeded(
                crate::pbt::remote_list_fixture::AppList::default(),
            ),
        };
        if connect.is_some() {
            for entity in crate::fake_mcp_module::ENTITIES {
                component.follow_rerendered_operations(entity).await;
            }
        }
        component
    }

    /// Shuts the session down cleanly and copies its store. The component must
    /// be the last holder of itself; it is gone afterwards.
    pub async fn shut_down_to_snapshot(self: Arc<Self>) -> StoreSnapshot {
        let component = Arc::into_inner(self).unwrap_or_else(|| {
            panic!("[snapshot boot] the component is still shared at its shutdown")
        });
        component.watches.lock().expect("watches lock").clear();
        let booted = component
            .boot
            .write()
            .expect("boot cell poisoned")
            .take()
            .expect("[snapshot boot] the template has no boot to shut down");
        booted.live_queries.close();
        let database = holon_app::session_database(&booted.injector)
            .expect("[snapshot boot] a Turso session has a database");
        holon_app::shutdown_session(&booted.injector)
            .await
            .unwrap_or_else(|e| panic!("[snapshot boot] the template's shutdown failed: {e:#}"));
        let dead = Arc::downgrade(&booted);
        drop(booted);
        assert!(
            dead.upgrade().is_none(),
            "[snapshot boot] the template's session outlives its shutdown"
        );
        let store = &component.store;
        holon_app::vault_lock::VaultLock::acquire(&store.vault_root)
            .and_then(|lock| lock.release())
            .unwrap_or_else(|e| {
                panic!("[snapshot boot] the vault lock is held after the shutdown: {e:#}")
            });
        database
            .freed(holon::di::session_database::FREE_WITHIN)
            .await
            .unwrap_or_else(|e| panic!("[snapshot boot] {e:#}"));

        let dir = TempDir::new().expect("snapshot temp dir");
        clone_dir(store.temp.path(), dir.path());
        let org_root = std::fs::canonicalize(dir.path())
            .expect("canonicalize snapshot dir")
            .join(VAULT_DIR);
        StoreSnapshot {
            org_fs: store.org_fs.for_a_copy(),
            org_paths: store
                .org_paths
                .iter()
                .map(|path| {
                    path.strip_prefix(&store.org_root)
                        .expect("an org path lies under the org root")
                        .to_path_buf()
                })
                .collect(),
            org_root,
            dir,
        }
    }

    /// A component booted over a copy of `snapshot`. Panics when the boot
    /// writes into the vault: a restored store must already hold every file.
    pub async fn new_from_snapshot(
        snapshot: &StoreSnapshot,
        settle: Duration,
        loro_enabled: bool,
        editor_leg: holon_pbt_core::EditorLeg,
        clock: Arc<holon_api::TestClock>,
        peer_id: Option<u64>,
        connect: IntegrationConnectTiming,
    ) -> Self {
        let temp = TempDir::new().expect("temp dir");
        clone_dir(snapshot.dir.path(), temp.path());
        let org_root = std::fs::canonicalize(temp.path())
            .expect("canonicalize temp dir")
            .join(VAULT_DIR);
        let org_fs = Arc::new(snapshot.org_fs.for_a_copy());
        let store = Arc::new(HeadlessStore {
            vault_root: temp.path().join(VAULT_DIR),
            temp,
            org_emitted: crate::pbt::convergence::EmittedChanges::watch(
                org_fs.as_ref(),
                org_fs.last_change_seq(),
            ),
            org_fs,
            org_paths: snapshot
                .org_paths
                .iter()
                .map(|p| org_root.join(p))
                .collect(),
            org_root,
        });
        let boot_params = BootParams {
            settle,
            loro_enabled,
            editor_leg,
            clock: Some(clock),
            peer_id,
            sidecar_yaml: None,
            timings: keystone_boot_timings(),
            secret_store: None,
        };
        Self::boot_over(store, boot_params, Some(connect)).await
    }

    /// Panics naming every vault file a restored boot wrote. A directory it
    /// creates holds no content, so it is no write, and the text that the sync
    /// saw last is its own record.
    pub fn assert_restore_wrote_nothing(&self) {
        let fs = &self.store.org_fs;
        let state = holon_filesystem::state_dir::VAULT_STATE_DIR;
        let last_seen = self.store.org_root.join(state).join("bases");
        let written: Vec<PathBuf> = fs
            .write_targets()
            .into_iter()
            .filter(|path| !fs.is_dir(path) && !path.starts_with(&last_seen))
            .collect();
        assert!(
            written.is_empty(),
            "[snapshot boot] the restore ingested {written:?}: a restored store must already \
             hold every file"
        );
    }

    /// Boot a frontend stack over `store`. Called once by `new_impl`, again
    /// by [`Self::reboot`], and once by [`Self::new_from_snapshot`] — the last
    /// two find the Turso file, the Loro files and the org files already
    /// populated, which is exactly the production cold-boot shape (persisted
    /// matview/DBSP state, `:ID:` drawers already on disk).
    #[tracing::instrument(skip_all, name = "boot.session")]
    async fn boot_session(store: &HeadlessStore, params: &BootParams) -> BootedSession {
        use holon_frontend::HolonConfig;
        use holon_frontend::SessionConfig;

        let org_fs = &store.org_fs;
        let org_scanned_through = org_fs.last_change_seq();
        let loro_enabled = params.loro_enabled;
        let settle = params.settle;

        let holon_config = HolonConfig {
            db_path: Some(store.db_path()),
            vault: holon_frontend::config::VaultConfig {
                root: Some(store.vault_root.clone()),
            },
            crdt: holon_frontend::config::CrdtPreferences {
                enabled: Some(loro_enabled),
                ..Default::default()
            },
            ..Default::default()
        };
        let config_dir = store.config_dir();
        // As every entry point does before its boot: the core bus, with the
        // previous run's panic disclosed on it and this process's panics
        // routed to it.
        let conditions = holon_frontend::panic_record::install(&config_dir);
        let clock: Arc<dyn holon_api::Clock> = match &params.clock {
            Some(clock) => clock.clone(),
            None => Arc::new(holon_api::SystemClock),
        };
        let mut session_config =
            SessionConfig::new(holon_api::UiInfo::permissive(), clock).without_wait();
        session_config.loro_peer_id = params.peer_id;
        session_config.timings = params.timings.clone();
        let org_fs_for_di = org_fs.clone();
        let secret_namespace = config_dir.clone();
        // Capture the DI injector (for `SutOrgRender`'s `QueryableCache<Block>`
        // → `CacheBlockReader`, the production ordered doc-scoped read).
        let injector_slot: Arc<std::sync::OnceLock<fluxdi::Injector>> =
            Arc::new(std::sync::OnceLock::new());
        let injector_slot_c = injector_slot.clone();
        let sidecar_for_di = params.sidecar_yaml.clone();

        let (session, engine, reactive) = holon_app::new_from_config_with_di(
            holon_config,
            session_config,
            config_dir,
            std::collections::HashSet::new(),
            conditions,
            move |injector| {
                holon::testing::database_stuck_guard::report_database_stuck_in(injector);
                crate::test_environment::install_headless_render_interpreter(
                    injector,
                    Some(&org_fs_for_di),
                    &secret_namespace,
                    false,
                );
                holon_mcp::di::register_debug_services(injector);
                // Image bytes for every image block, so the write-back's
                // `materialize_images` actually reaches disk — the seat that
                // turns an image block's content into a filesystem path.
                injector.provide::<dyn holon_filesystem::ImageDataProvider>(
                    fluxdi::Provider::root(move |_| {
                        Arc::new(
                            crate::pbt::frontend_slice::peer_image_data::PeerImageData::default(),
                        ) as Arc<dyn holon_filesystem::ImageDataProvider>
                    }),
                );
                // Install the sidecar's entities on the SAME registry the link
                // classifier reads, BEFORE the org scan — a link ingested while
                // its entity is unregistered would be a permanent
                // unknown-scheme, so this must not be racy or silent.
                if let Some(yaml) = &sidecar_for_di {
                    let sidecar = holon_mcp_client::mcp_sidecar::McpSidecar::from_yaml(yaml)
                        .expect("sidecar YAML parses");
                    let registry = injector
                        .try_resolve::<holon_profiles::TypeRegistry>()
                        .expect("TypeRegistry must be provided before the test DI hook runs");
                    holon_mcp_client::register_sidecar_entity_types(
                        &sidecar,
                        "frontend-slice",
                        &registry,
                    )
                    .expect("sidecar entities register");
                }
                Ok(())
            },
            move |injector| {
                let engine = crate::test_environment::publish_reactive_builder_services(injector);
                injector_slot_c.set(injector.clone()).ok(); // ALLOW(ok): OnceLock set
                engine
            },
        )
        .await
        .expect("build headless frontend session");

        holon_mcp::di::populate_debug_services(
            injector_slot
                .get()
                .expect("DI injector captured during build"),
            Some(reactive.clone()),
        )
        .await;

        // Every session this crate boots gets an in-memory secret store and
        // forbids the OS-keychain fallback, so no test can reach the machine's
        // real keychain — see `test_environment::bind_test_secret_store`.
        crate::test_environment::bind_test_secret_store(&session, params.secret_store.clone());

        // The cell leg wires the Loro-backed `BlockCellRegistry` into the
        // reactive engine, as the frontends' own `on_start` would; the dispatch
        // leg leaves it out, as GPUI does (frontends/gpui/src/di.rs), so every
        // keystroke commits through a `set_field` intent.
        holon_app::loro_seams::install_block_cell_registry(
            injector_slot
                .get()
                .expect("DI injector captured during build"),
            &reactive,
            params.editor_leg == holon_pbt_core::EditorLeg::Cell,
        )
        .await
        .expect("installing the editor-cell registry for the cell leg");
        assert_eq!(
            reactive.cell_registry_wired(),
            params.editor_leg == holon_pbt_core::EditorLeg::Cell,
            "the booted engine does not run the drawn editor leg {:?} (loro_enabled={loro_enabled})",
            params.editor_leg
        );
        holon::testing::database_stuck_guard::assert_guarded_in(
            injector_slot
                .get()
                .expect("DI injector captured during build"),
        );
        holon::testing::clock_guard::assert_clock_running_in(
            injector_slot
                .get()
                .expect("DI injector captured during build"),
        );

        Self::await_layout_seed(&engine).await;

        if settle > Duration::ZERO {
            // Boot settle: tolerate non-convergence (the result is dropped) —
            // the sync controller / idle signal resolve on a spawned
            // `post_ready_work` task, so a not-yet-wired signal at boot is
            // expected, not a race. The per-transition composed settle, and
            // `reboot`'s own convergence, are the ones that fail loud.
            let _boot_converged = Self::converge_boot(
                &engine,
                injector_slot
                    .get()
                    .expect("DI injector captured during build"),
                crate::pbt::convergence::OrgFiles {
                    emitted: &store.org_emitted,
                    scanned_through: org_scanned_through,
                },
                settle,
            )
            .await;
        }

        let driver = Arc::new(ReactiveEngineDriver::new(reactive.clone()));

        BootedSession {
            org_scanned_through,
            engine,
            live_queries: super::live_query_rows::LiveQueryRows::new(reactive.clone()),
            reactive,
            driver,
            session,
            injector: injector_slot
                .get()
                .expect("DI injector captured during build")
                .clone(),
        }
    }

    /// Block until the boot seed of the default layout has ended (succeeded,
    /// failed or been skipped).
    ///
    /// The headless build boots `without_wait()`, so the seed runs on a spawned
    /// `post_ready_work` task that the flat boot settle only races. The seed's
    /// last act is `navigation::focus(Main, block:journals)` — the region's
    /// FIRST `navigation_history` row — and a probe that navigates before it
    /// lands reads an EMPTY history, where `go_home` cannot tell "no history"
    /// from "already home" and writes nothing (holon-work#163). The engine's
    /// `LayoutSeed` is `Pending` from inside the session factory, so this
    /// cannot observe the pre-`begin` `Settled`.
    #[tracing::instrument(skip_all, name = "boot.layout_seed")]
    async fn await_layout_seed(engine: &Arc<BackendEngine>) {
        use holon::api::layout_seed::LayoutSeedPhase;

        let mut phase = engine.layout_seed().subscribe();
        tokio::time::timeout(
            Duration::from_secs(120),
            phase.wait_for(|p| *p == LayoutSeedPhase::Settled),
        )
        .await
        .expect("headless boot: the default-layout seed did not end within 120s")
        .expect("headless boot: the layout-seed phase sender was dropped");
    }

    /// Converge a freshly-booted session's three projection signals
    /// (`convergence::converge_signals`) within `budget`, reporting whether the
    /// fixed point was reached. The doc-id caching a boot does next reads the
    /// session-persisted `:ID:` drawers from disk, so the file sync must be at
    /// rest first.
    #[tracing::instrument(skip_all, name = "boot.converge")]
    async fn converge_boot(
        engine: &Arc<BackendEngine>,
        injector: &fluxdi::Injector,
        org_files: crate::pbt::convergence::OrgFiles<'_>,
        budget: Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + budget;
        let file_sync =
            holon_core::resolve_if_bound_async::<holon_app::file_sync::FileSyncStarted>(
                injector,
                "[converge_boot] file sync",
            )
            .await;
        let sync = injector
            .try_resolve::<holon_loro::LoroSyncControllerHandle>()
            .ok(); // ALLOW(ok): optional DI service — absent when Loro/sync is off
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        crate::pbt::convergence::converge_signals(
            crate::pbt::convergence::Signals {
                engine: Some(engine),
                sync,
                shares: None,
                org_files: Some(org_files),
                file_sync,
                database_follows: true,
                block_feed: injector
                    .try_resolve::<holon_api::live_data::BlockFeed>()
                    .ok() // ALLOW(ok): optional DI service — absent without a block matview
                    .map(|bf| bf.0.clone()),
            },
            crate::pbt::convergence::Patience::Budget(remaining),
        )
        .await
        .is_ok()
    }

    /// Cache each tracked file's resolved doc-block id from a CLEAN parse at
    /// boot (disk now carries the session-persisted `:ID:` drawer == the
    /// block_raw doc row). `SutOrgRender` uses this disk-INDEPENDENT
    /// mapping so a later disk divergence is detected, not silently skipped
    /// (deriving the doc id from a corrupted disk would miss the block_raw
    /// row and vacuously pass).
    async fn cache_doc_ids(store: &HeadlessStore) -> Vec<(EntityUri, PathBuf)> {
        let mut documents: Vec<(EntityUri, PathBuf)> = Vec::new();
        for path in &store.org_paths {
            let raw = holon_filesystem::FileSystem::read_to_string(store.org_fs.as_ref(), path)
                .await
                .expect("cache doc ids: read org file");
            let parsed = holon_orgmode::parser::parse_org_file(
                path,
                &raw,
                &EntityUri::no_parent(),
                &store.org_root,
            )
            .expect("cache doc ids: parse org file");
            // Register the file's tracked doc id. A file WITH headline blocks
            // takes the doc id from the first block's `parent_id` (the doc root
            // the parser reconstructs from `#+ID:`). A file with ZERO headline
            // blocks — a bare page-file like `<page>.org` = `#+ID: <page>\n`,
            // the on-disk form of a page that owns its own file — must STILL be
            // tracked: its doc root is `parsed.document.id`, and `SutOrgRender`
            // has to surface it so the writeback oracles can observe that the
            // page has its own file and that a folder companion de-inlined it
            // (Fork B). Skipping zero-block files (the old behavior) made every
            // page-file invisible to the org readers, so a companion could
            // silently keep or drop it with no oracle able to see either.
            let doc_id = parsed
                .blocks
                .first()
                .map(|b| b.parent_id.clone())
                .unwrap_or_else(|| parsed.document.id.clone());
            documents.push((doc_id, path.clone()));
        }
        documents
    }

    /// Taken before the stop, because the session dies with its runtime.
    pub fn after_stop(&self) -> AfterStop {
        AfterStop {
            store: self.store.clone(),
            boot_params: self.boot_params.clone(),
            database: holon_app::session_database(&self.booted().injector)
                .expect("a Turso session has a database"),
            connect: self
                .integration_peer
                .as_ref()
                .map(|_| IntegrationConnectTiming::Instant),
        }
    }

    /// Shut this boot down and start a new one over the SAME store — the
    /// composed keystone's only true `persist → drop the engine → boot again`
    /// step (`SimulateRestart` merely touches files; see its type doc).
    ///
    /// Two things make it a reboot rather than a re-ingest: the session is torn
    /// down through the PRODUCTION `holon_app::shutdown_session`, so the second
    /// boot re-opens `test.db` and re-runs `ensure_schema` over PERSISTED
    /// matview/DBSP state; and every boot-scoped handle is replaced, so a stale
    /// `ReactiveEngine`/editor mirror cannot serve post-reboot reads. The store
    /// — org files included — is untouched, so no content is re-seeded and the
    /// block set must survive unchanged.
    pub(crate) async fn reboot(&self) {
        self.reboot_through(RebootGap::Nothing).await;
    }

    /// Ends the other process's hold and waits until the session discloses
    /// the database as free, which its probe finds within a second.
    async fn release_database_hold(&self) {
        let held = self
            .database_hold
            .lock()
            .expect("database_hold poisoned")
            .take()
            .expect("[release database] no held reboot came before");
        drop(held);
        let bus = self
            .degraded_bus()
            .expect("[release database] a held boot runs with Loro, which owns the bus");
        let released = |bus: &holon_conditions::ConditionBus| {
            bus.current().into_iter().any(|c| {
                matches!(
                    c.reason,
                    holon_conditions::ConditionKind::DatabaseHeld {
                        hold: holon_conditions::DatabaseHold::Released,
                        ..
                    }
                )
            })
        };
        // A quarter of the wedge, so a hold that outlives its release fails
        // here, naming the conditions, rather than as a wedged reboot.
        let within = crate::pbt::invariants::bodies::settle_budget::wedge_deadline() / 4;
        let mut wake = crate::polling::bus_wake(&bus);
        tokio::time::timeout(within, async {
            loop {
                let woken = wake();
                if released(&bus) {
                    break;
                }
                woken.await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "[release database] the session did not say the database is free within \
                 {within:?}; conditions: {:?}",
                bus.current()
            )
        });
    }

    /// [`Self::reboot`], running `between` while no session holds the vault.
    pub(crate) async fn reboot_through(&self, between: RebootGap) {
        let before = self.store_block_ids().await;
        let loro_enabled = self.loro_doc_store().is_some();
        // Resolved while the session is up: the file and the store are only
        // readable through it.
        let headline_cut = match &between {
            RebootGap::DeleteHeadline { block_id, doc } => {
                Some(self.cut_headline_from_file(block_id, doc).await)
            }
            RebootGap::Nothing
            | RebootGap::JoinReady
            | RebootGap::EpochFlipRejected
            | RebootGap::BacklogHeld
            | RebootGap::FunctionSetChanged
            | RebootGap::DatabaseHeld
            | RebootGap::DatabaseReleased
            | RebootGap::Crashed { .. } => None,
        };
        // Same reason: the doc's file path is only resolvable while a session
        // holds the store, and the churn is disarmed after the crash.
        let crashed_file = match &between {
            RebootGap::Crashed { doc, .. } => Some(self.doc_file(doc, "reboot/crashed").await),
            _ => None,
        };
        if matches!(between, RebootGap::DatabaseReleased) {
            self.release_database_hold().await;
        }

        // Drop CDC consumers before the actor goes away (mirrors
        // `TestEnvironment::stop_app`, which this is the composed analogue of).
        self.watches.lock().expect("watches lock").clear();
        self.invalidate_render_cache();

        // TAKE the boot out rather than cloning it: the replacement must be
        // built while this component holds NO handle on the dead one, or the
        // old ReactiveEngine / FrontendSession / file-sync tasks run against a
        // shut-down `db_handle` for the whole second boot. The caller's own
        // clones (cap map, slice handle) are released before this is reached —
        // `composed::wide_e2e::reboot_wide` asserts that.
        let old = self
            .boot
            .write()
            .expect("boot cell poisoned")
            .take()
            .expect("[reboot] no boot installed — reboot is only reachable from a booted session");
        old.live_queries.close();
        let database = holon_app::session_database(&old.injector)
            .expect("[reboot] a Turso session has a database");
        // The production teardown: the session's watchers stop, THEN the store
        // closes. Calling it here is what makes this transition a reboot rather
        // than a store yanked out from under a live session.
        let crashed = matches!(between, RebootGap::Crashed { .. });
        if let RebootGap::Crashed { doc, owed, .. } = &between {
            {
                let sync = holon_core::resolve_if_bound::<holon_app::file_sync::FileSyncStarted>(
                    &old.injector,
                    "[reboot] file sync",
                )
                .expect("[reboot] a crash needs the file sync, whose write it interrupts");
                let state = sync.handle.state().borrow().clone();
                assert_eq!(state.stage, holon_app::file_sync::Stage::Ready);
                assert_eq!(
                    !state.not_at_rest.is_empty(),
                    *owed,
                    "[reboot] crash of {doc}: the model says owed={owed}, the file sync says \
                     {state:?}"
                );
            }
            holon_app::kill_session(&old.injector)
                .await
                .unwrap_or_else(|e| panic!("[reboot] the crash left the session running: {e:#}"));
        } else {
            holon_app::shutdown_session(&old.injector)
                .await
                .unwrap_or_else(|e| panic!("[reboot] session shutdown failed: {e:#}"));
        }
        let dead = Arc::downgrade(&old);
        drop(old);
        assert!(
            dead.upgrade().is_none(),
            "[reboot] {} clone(s) of the pre-reboot session are still alive as the second boot \
             starts — its ReactiveEngine / file-sync / clock tasks would keep running against the \
             shut-down Turso actor. Every holder must release the old boot BEFORE this point.",
            dead.strong_count()
        );
        #[cfg(test)]
        super::restart_reads_file::between_sessions();
        database
            .freed(holon::di::session_database::FREE_WITHIN)
            .await
            .unwrap_or_else(|e| panic!("[reboot] {e:#}"));
        let backlog_held = matches!(between, RebootGap::BacklogHeld);
        let joined = matches!(between, RebootGap::JoinReady);
        match between {
            RebootGap::Nothing | RebootGap::JoinReady | RebootGap::DatabaseReleased => {}
            RebootGap::DatabaseHeld => {
                let held = holon_turso::db_open::held_lock_seam::hold(&self.store.db_path());
                let earlier = self
                    .database_hold
                    .lock()
                    .expect("database_hold poisoned")
                    .replace(held);
                assert!(earlier.is_none(), "[reboot] the database is already held");
            }
            RebootGap::BacklogHeld => self.store.org_fs.hold_reads_with_extension("cook"),
            RebootGap::FunctionSetChanged => record_foreign_function_set(&self.store.db_path()),
            RebootGap::EpochFlipRejected => {
                crate::test_environment::run_epoch_flip_rejection_check(
                    self.store.temp.path(),
                    &self.store.vault_root,
                    loro_enabled,
                )
                .await;
            }
            RebootGap::Crashed { ref retitle, .. } => {
                const SEAM: &str = "reboot/crashed";
                let path = crashed_file.as_ref().expect("resolved before shutdown");
                // The process that churned the file, and the disk that
                // refused the write, died with the app.
                self.store.org_fs.clear_write_faults(path);
                if let Some(retitle) = retitle {
                    let disk = self.read_vault_file(path, SEAM).await;
                    let edited = headline_retitled(
                        &disk,
                        &self.resolve_id(&retitle.block),
                        &retitle.disk_text,
                        &retitle.text,
                    );
                    self.write_org_file(path, &edited, SEAM).await;
                }
            }
            RebootGap::DeleteHeadline { .. } => {
                let cut = headline_cut.as_ref().expect("resolved before shutdown");
                self.write_org_file(&cut.path, &cut.without, "reboot/delete_headline")
                    .await;
            }
        }

        let booted = Self::boot_session(&self.store, &self.boot_params).await;
        *self.boot.write().expect("boot cell poisoned") = Some(Arc::new(booted));
        // Each follower holds the dead boot's resolver; its last value must
        // not stand in for the new boot's.
        let followed: Vec<String> = self
            .rerendered_operations
            .lock()
            .expect("rerendered_operations poisoned")
            .drain()
            .map(|(entity, _)| entity)
            .collect();
        for entity in followed {
            self.follow_rerendered_operations(&entity).await;
        }
        // The refusals' disclosure lived on the dead process's bus.
        *self
            .read_only_attempts
            .lock()
            .expect("read_only_attempts poisoned") = (0, 0);

        // The boot settle is a tolerant 300ms (see `boot_session`) — enough for
        // the first boot, whose caller then converges fail-loud, but on its own
        // it would let the identity assert below pass VACUOUSLY: a re-seed that
        // lands after the window leaves `after == before`. So converge for real
        // first, on the wedge budget the per-transition settle uses, and fail
        // loud rather than tolerate.
        let wedge = crate::pbt::invariants::bodies::settle_budget::wedge_deadline();
        let booted = self.booted();
        if backlog_held {
            let sync = self
                .file_sync()
                .expect("[reboot] held reads need the file sync");
            tokio::time::timeout(
                wedge,
                sync.handle
                    .state()
                    .wait_for(|state| state.stage == holon_app::file_sync::Stage::Ready),
            )
            .await
            .unwrap_or_else(|_| panic!("[reboot] no first look at each file within {wedge:?}"))
            .expect("[reboot] the file sync ended");
        }
        // A held file is owed until `release_backlog`, which settles.
        let converged = backlog_held
            || Self::converge_boot(&booted.engine, &booted.injector, self.org_files(), wedge).await;
        drop(booted);
        assert!(
            converged,
            "[reboot] the second boot's projections did not reach a fixed point within {wedge:?} \
             (HOLON_PBT_LATENCY_WEDGE_MS) — a reboot that never settles cannot be judged, and its \
             re-seed teeth below would read a half-projected store"
        );

        // A reboot must RE-OPEN the store, never re-seed it. If the second boot
        // re-ingested the seed tree or re-minted pages, the block set would
        // grow and every post-reboot oracle would be comparing against a
        // doubled vault while still passing its own shape checks. Assert the
        // identity here, where the two sets are both in hand.
        //
        // A crash restart is the exception: the boot legitimately re-ingests a
        // file that is behind its store, so what the block set becomes is the
        // CATALOG's question (`inv-blocks-match-ref` against the model), not a
        // harness assert that would mask the answer.
        if crashed {
            return;
        }
        let removed: std::collections::BTreeSet<String> = match &headline_cut {
            None => Default::default(),
            Some(cut) => {
                let disk = self
                    .read_vault_file(&cut.path, "reboot/delete_headline")
                    .await;
                let written_back: Vec<&EntityUri> = cut
                    .removed
                    .iter()
                    .filter(|id| holon_orgmode::subtree::cut_subtree(&disk, id.id()).is_some())
                    .collect();
                assert!(
                    written_back.is_empty(),
                    "[reboot] {written_back:?} were cut from {:?} while the app was off, and the \
                     boot wrote them back:\n{disk}",
                    cut.path
                );
                cut.removed.iter().map(|id| id.to_string()).collect()
            }
        };
        let mut expected: std::collections::BTreeSet<String> =
            before.difference(&removed).cloned().collect();
        let after = self.store_block_ids().await;
        if joined {
            expected.extend(after.iter().cloned());
        }
        assert_eq!(
            expected,
            after,
            "[reboot] the block set after the reboot is not the one before it minus the blocks \
             cut from their file while the app was off ({removed:?}) — a reboot re-opens the \
             store, it does not re-seed it. Gained {:?}, lost {:?}",
            after.difference(&expected).collect::<Vec<_>>(),
            expected.difference(&after).collect::<Vec<_>>()
        );
    }

    /// `block_id`'s section cut out of `doc`'s file as an editor saves it, and
    /// the subtree that leaves the store with it.
    async fn cut_headline_from_file(&self, block_id: &EntityUri, doc: &EntityUri) -> HeadlineCut {
        const SEAM: &str = "reboot/delete_headline";
        let block_id = self.resolve_id(block_id);
        let path = self.doc_file(doc, SEAM).await;
        let disk = self.read_vault_file(&path, SEAM).await;
        let (without, _) = holon_orgmode::subtree::cut_subtree(&disk, block_id.id())
            .unwrap_or_else(|| panic!("[{SEAM}] {path:?} does not hold {block_id}:\n{disk}"));
        let blocks = self.all_blocks().await;
        let mut removed = std::collections::BTreeSet::from([block_id]);
        loop {
            let grown: Vec<EntityUri> = blocks
                .iter()
                .filter(|b| removed.contains(&b.parent_id) && !removed.contains(&b.id))
                .map(|b| b.id.clone())
                .collect();
            if grown.is_empty() {
                break;
            }
            removed.extend(grown);
        }
        HeadlineCut {
            path,
            without,
            removed,
        }
    }

    /// The production `BackendEngine` backing this session — shared (`Arc`) so
    /// a composed structural SUT (`frontend_slice::structural_pbt`) can
    /// build the resolver-sharing [`OpDispatchWriter`] over it and seed the
    /// working tree via the production create op
    /// (`crate::pbt::sql_slice::SqlProjectionComponent`).
    pub(crate) fn engine(&self) -> Arc<BackendEngine> {
        self.booted().engine.clone()
    }

    /// Wakes on each change of what this session's engine reports.
    pub(crate) fn store_wake(&self) -> crate::polling::Wake {
        use holon_api::QueryEngine as _;
        crate::polling::engine_wake(self.engine().progress())
    }

    /// Wakes on each change of this session's applied UI state.
    pub(crate) fn ui_wake(&self) -> crate::polling::Wake {
        crate::polling::ui_wake(self.reactive().ui_watermark().clone())
    }

    /// Waits until every projection of this session reached the target of the
    /// writes made so far; panics naming the stuck stage when one never does.
    #[cfg(test)]
    pub(crate) async fn settle(self: &Arc<Self>) {
        let handle = crate::pbt::composed::wide_e2e::WideHandle::of_frontend(self.clone());
        crate::pbt::composed::wide_e2e::converge_handle(
            &handle,
            crate::pbt::composed::wide_e2e::SETTLE,
        )
        .await;
    }

    /// The live boot. Every handle read goes through here, so a `reboot` swap
    /// is observed by the next call rather than by whoever happened to
    /// clone first.
    fn booted(&self) -> Arc<BootedSession> {
        self.boot
            .read()
            .expect("boot cell poisoned")
            .clone()
            .expect("[booted] read while no boot is installed — only `reboot` empties the cell")
    }

    pub fn org_fs(&self) -> &Arc<VaultFiles> {
        &self.store.org_fs
    }

    pub(crate) fn org_files(&self) -> crate::pbt::convergence::OrgFiles<'_> {
        crate::pbt::convergence::OrgFiles {
            emitted: &self.store.org_emitted,
            scanned_through: self.booted().org_scanned_through,
        }
    }

    pub fn org_root(&self) -> &PathBuf {
        self.store.org_root()
    }

    pub fn org_paths(&self) -> &[PathBuf] {
        &self.store.org_paths
    }

    pub(crate) fn injector(&self) -> fluxdi::Injector {
        self.booted().injector.clone()
    }

    pub(crate) fn remote_list_app(&self) -> Arc<crate::pbt::remote_list_fixture::FakeListApp> {
        self.remote_list_app.clone()
    }

    /// The production windowless `FrontendSession` this component booted.
    /// Handed to a gpui window (`launch_holon_window_rebindable`) so the
    /// window RENDERS the same reactive tree the composed backend/storage
    /// caps read — the windowed repoint reuses this headless boot and
    /// attaches the window as a pure renderer (§ Round 5).
    pub fn session(&self) -> Arc<FrontendSession> {
        self.booted().session.clone()
    }

    /// Drop the `widget_tree_snapshot` memo
    /// (`ComposedSlice::invalidate_render_caches`).
    pub(crate) fn invalidate_render_cache(&self) {
        *self
            .render_snapshot_cache
            .lock()
            .expect("render cache lock") = None;
    }

    /// Arm the per-tick `widget_tree_snapshot` memo. Called by the composed
    /// builder after boot; the composed harness then invalidates the memo
    /// before every mutation, so an armed memo only ever caches settled state.
    /// Left OFF for standalone consumers of this component.
    pub(crate) fn enable_render_cache(&self) {
        // Escape hatch / A-B toggle: `HOLON_PBT_RENDER_CACHE=0` keeps the memo
        // OFF so a run recomputes every snapshot exactly as it did before the
        // memo existed (used to prove the memo is behaviour-preserving).
        if std::env::var("HOLON_PBT_RENDER_CACHE").as_deref() == Ok("0") {
            return;
        }
        self.render_cache_enabled
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// The production `ReactiveEngine` (the `BuilderServices` host). The wide
    /// PBT's resolver-sharing [`OpDispatchWriter`] uses it as a focus sink
    /// so `split_block`/ `join_block` dispatch through the frontend's
    /// `dispatch_intent_sync` and the new/ merged block becomes the focused
    /// block (the frontend split focus-handoff).
    pub(crate) fn reactive(&self) -> Arc<ReactiveEngine> {
        self.booted().reactive.clone()
    }

    /// Converge the focused editor's cell-free VM buffer against the settled
    /// SQL authority (Inc 4). Delegates to the concrete
    /// `ReactiveEngineDriver` (its `HeadlessEditorMirror`), NOT the `dyn
    /// UserDriver` accessor — the converge entry is inherent to the
    /// concrete driver. Called from the composed settle
    /// (`converge_projections`) after the projection fixed point.
    pub(crate) async fn converge_active_editors(&self) {
        self.booted()
            .driver
            .converge_editors()
            .await
            .expect("[converge_active_editors] editor data-sync converge failed");
    }

    /// The production headless [`UserDriver`] (`ReactiveEngineDriver`) — the
    /// SAME instance the editor/focus caps drive through, so it hosts the
    /// one live `HeadlessEditorMirror`. Handed to the headless
    /// driver-backed input component
    /// (`DriverInputComponent::with_input_headless`) so the composed `CapMap`'s
    /// gesture caps (`SutBlockInteract`/`SutArrowNavigate`/`SutDriver`)
    /// drive the UI-adjacent logic layer over ONE driver (the VM rung,
    /// §8.11). MUST be this instance, not a
    /// fresh `ReactiveEngineDriver::new` — a second one would carry a separate
    /// editor mirror and desync caret/text from the editor-write caps.
    pub(crate) fn driver(&self) -> Arc<dyn UserDriver> {
        self.booted().driver.clone()
    }

    /// The same live driver as [`Self::driver`], but CONCRETE — for the entries
    /// inherent to `ReactiveEngineDriver` (`seed_focused_editor`,
    /// `editor_live_text`, `slash_menu_labels`, `click_entity_with_modifiers`,
    /// `converge_editors`) that the `dyn UserDriver` view does not carry.
    pub(crate) fn driver_concrete(&self) -> Arc<ReactiveEngineDriver> {
        self.booted().driver.clone()
    }

    /// Build a `KeystrokeBlockTreeWriter` backed by `driver` (§8.12 C-3
    /// mechanism 1): the SAME production keystroke sequences the base
    /// install uses, but over the given driver — so the windowed overlay
    /// can rebind `SutBlockTreeWrite` onto the window's `GpuiUserDriver`/
    /// `SimUserDriver`. Reuses the component's own `reactive` (live
    /// editor content reads + the chord-binding registry) and the shared
    /// `resolver` (oracle→minted id remap). The whole structural family —
    /// including `move_up`/ `move_down` (C-3 mechanism 3, chord-resolved
    /// via `send_key_chord`) — now rides `driver`; nothing is left on raw
    /// op dispatch. Fail-loud if the resolver was never set (only the
    /// composed builder wires it; a caller without it drove nothing).
    pub(crate) fn keystroke_writer_with(
        &self,
        driver: Arc<dyn UserDriver>,
    ) -> crate::pbt::op_write_cap::KeystrokeBlockTreeWriter {
        use crate::pbt::op_write_cap::KeystrokeBlockTreeWriter;
        let resolver = self
            .resolver
            .get()
            .expect("keystroke_writer_with: resolver must be set by the composed builder")
            .clone();
        KeystrokeBlockTreeWriter::new(driver, self.reactive(), resolver)
    }

    /// The frontend's `LoroDocumentStore` — the authority store the production
    /// op pipeline writes (`LoroBlockOperations`) and `block_raw` projects
    /// from. `None` when Loro is disabled on this build (`new_with_loro(..,
    /// false)` → no `LoroModule` registered). The composed builder's Loro
    /// arm reads its `SutLoroTaskState`/`SutLoroLog` caps over THIS store's
    /// global doc (not a separate one) so a write through the frontend is
    /// visible to the Loro read caps — the read-doc unification (task #4).
    /// The clone shares the underlying
    /// `Arc<RwLock<Option<Arc<LoroDocument>>>>`, so it observes the SAME live
    /// doc.
    /// The frontend's registry of loaded shared subtree docs — what the
    /// production Loro authority follows a mount into. `None` when the share
    /// machinery is not wired on this build.
    pub fn shared_tree_store(&self) -> Option<Arc<dyn holon_loro::shared_tree::SharedTreeStore>> {
        use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
        self.injector()
            .try_resolve::<Arc<SharedTreeSyncManager>>()
            .ok() // ALLOW(ok): optional DI service — absent when sharing is not wired
            .map(|manager| (*manager).clone() as Arc<dyn holon_loro::shared_tree::SharedTreeStore>)
    }

    /// The frontend's share backend. `None` when the share machinery is not
    /// wired on this build.
    pub async fn share_backend(
        &self,
    ) -> Option<Arc<holon_loro::loro_share_backend::LoroShareBackend>> {
        self.injector()
            .optional_resolve_async::<Arc<holon_loro::loro_share_backend::LoroShareBackend>>()
            .await
            .map(|backend| (*backend).clone())
    }

    pub fn loro_enabled(&self) -> bool {
        self.boot_params.loro_enabled
    }

    pub fn loro_doc_store(&self) -> Option<holon_loro::LoroDocumentStore> {
        self.injector()
            .try_resolve::<holon_loro::LoroDocumentStore>()
            .ok() // ALLOW(ok): optional DI service — absent when Loro is disabled
            .map(|store| (*store).clone())
    }

    /// The frontend session's `LoroSyncController` handle — the controller that
    /// watches the authority doc (`subscribe_root`) and projects imported peer
    /// deltas into the Turso `block_raw` the block invariants read. The
    /// composed builder's Loro arm hands this to `LoroSut` in full mode so
    /// a `MergeFromPeer` can `wait_for_quiescence` on it before the merged
    /// block is read back (the projection is async —
    /// `loro_sync_controller.rs` runs it on a spawned loop).
    /// Mirrors E2ESut's `ctx.loro_sync_handle()` (`sut_handle.rs:197`).
    ///
    /// Resolution is RACE-prone: the headless build uses `without_wait()`, so
    /// the controller is started on a spawned `post_ready_work` task and is
    /// NOT awaited at boot (`wiring.rs:360`). Callers that need it present
    /// must poll until the boot settle completes (see the A0 readiness
    /// probe). `None` when Loro/sync is disabled OR the spawned start task
    /// has not yet resolved the handle.
    /// The bus this session's production writers raise degraded conditions on.
    /// A windowed harness launches its window with THIS bus, or the overlay it
    /// paints is fed by a bus nothing production writes to.
    pub fn degraded_bus(&self) -> Option<Arc<holon_conditions::ConditionBus>> {
        self.injector()
            .try_resolve::<Arc<holon_conditions::ConditionBus>>()
            .ok() // ALLOW(ok): optional DI service — absent when Loro is disabled
            .map(|bus| (*bus).clone())
    }

    /// The `DevicePairing` the `device.*` operations dispatch to, over this
    /// session's own store — the instance a window's retry button reaches.
    pub fn device_pairing(&self) -> Option<Arc<holon_loro::device_pairing_op::DevicePairing>> {
        self.injector()
            .try_resolve::<Arc<holon_loro::device_pairing_op::DevicePairing>>()
            .ok() // ALLOW(ok): optional DI service — absent when Loro is disabled
            .map(|pairing| (*pairing).clone())
    }

    pub(crate) fn loro_sync_handle(&self) -> Option<Arc<holon_loro::LoroSyncControllerHandle>> {
        self.injector()
            .try_resolve::<holon_loro::LoroSyncControllerHandle>()
            .ok() // ALLOW(ok): optional DI service — absent when Loro/sync is disabled
    }

    /// The file sync of the session, `None` when the container binds none.
    pub fn file_sync(&self) -> Option<Arc<holon_app::file_sync::FileSyncStarted>> {
        holon_core::resolve_if_bound(&self.injector(), "[frontend slice] file sync")
    }

    /// The shared `block` matview mirror the org write-back feed reads.
    ///
    /// Its `consumed_seq` pairs with `DbHandle::cdc_emitted_watermark` to say
    /// whether the mirror has caught the CDC a write already emitted — the one
    /// hop between "SQL landed" and "the write-back loop has work queued",
    /// which no other settle signal can observe. `None` when no block feed is
    /// wired (a Loro-only / no-Turso draw).
    pub(crate) fn block_feed(
        &self,
    ) -> Option<Arc<holon_api::live_data::LiveData<holon_api::Block>>> {
        self.injector()
            .try_resolve::<holon_api::live_data::BlockFeed>()
            .ok() // ALLOW(ok): optional DI service — absent without a block matview
            .map(|bf| bf.0.clone())
    }

    /// Share the composed runner's [`IdResolver`] so the id-taking nav/focus
    /// caps translate oracle ids to SUT-real ids (see the `resolver`
    /// field). Called once by the composed builder; the
    /// storage-only/fixed-id slices leave it unset (identity resolution).
    pub(crate) fn set_resolver(&self, resolver: crate::pbt::op_write_cap::IdResolver) {
        self.resolver
            .set(resolver)
            .map_err(|_| "HeadlessFrontendComponent resolver already set")
            .expect("set resolver once");
    }

    /// A reboot re-composes over the SAME component, which already holds the
    /// run's resolver — and [`Self::set_resolver`] is once-only. Assert the
    /// rebuild brought that same map rather than re-setting it: a different
    /// resolver would translate the oracle's synthetic ids against a stale
    /// table and diverge silently.
    pub(crate) fn assert_resolver_is(&self, resolver: &crate::pbt::op_write_cap::IdResolver) {
        let held = self
            .resolver
            .get()
            .expect("[reboot] the adopted component holds no resolver — it was never composed");
        assert!(
            Arc::ptr_eq(held, resolver),
            "[reboot] the rebuild passed a different IdResolver than the boot did"
        );
    }

    /// The injected clock every write of this session stamps.
    pub(crate) fn clock(&self) -> &Arc<holon_api::TestClock> {
        self.boot_params
            .clock
            .as_ref()
            .expect("the session booted without an injected TestClock")
    }

    /// Resolve an oracle-space id to its SUT-space id (identity if the resolver
    /// is unset or the id is unmapped) — the component-side analog of
    /// [`OpDispatchWriter::resolve`].
    pub(crate) fn resolve_id(&self, id: &EntityUri) -> EntityUri {
        match self.resolver.get() {
            Some(r) => r
                .lock()
                .expect("resolver lock")
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.clone()),
            None => id.clone(),
        }
    }

    /// A planned shape op names blocks in oracle space; the SUT knows a split
    /// block only by the id it minted.
    fn resolve_op_ids(&self, mut op: holon_api::Operation) -> holon_api::Operation {
        for key in ["id", "parent_id", "after_block_id"] {
            if let Some(holon_api::Value::String(raw)) = op.params.get(key) {
                let id = EntityUri::parse(raw)
                    .unwrap_or_else(|e| panic!("planned {} param {key}={raw}: {e:#}", op.op_name));
                let resolved = match self.resolver.get() {
                    Some(r) => holon_pbt_core::types::resolve_sut_id(r, &id),
                    None => {
                        assert!(
                            !crate::pbt::is_synthetic_ref_id(&id),
                            "planned {} names oracle-only id {id}, but no IdResolver is wired",
                            op.op_name
                        );
                        id
                    }
                };
                op.params.insert(
                    key.to_string(),
                    holon_api::Value::String(resolved.to_string()),
                );
            }
        }
        op
    }

    /// Register a watched query through the **production** reactive watch
    /// surface ([`ReactiveEngine::watch_query_live`] →
    /// `ensure_query_watching` → the real `registry`/`watchers` + CDC pump
    /// into [`ReactiveRenderedRows`]), and record the `query_id →
    /// query:<hash>` key mapping. This is the production analogue of
    /// the E2ESut harness's hand-rolled `setup_watch`/`ui_model` — the same
    /// `TestQuery::compile_for` source the wide PBT uses, but driven through
    /// the reactive engine the headless frontend actually runs, not a
    /// bespoke `CdcAccumulator`.
    pub fn register_query_watch(&self, query_id: &str, query: &TestQuery, lang: QueryLanguage) {
        let (source, lang) = query.compile_for(lang);
        self.register_watch_compiled(query_id, source, lang);
    }

    /// Shared core: register a watch from an already-compiled `(source, lang)`
    /// through the production reactive watch surface. Used by both the test
    /// helper [`Self::register_query_watch`] and the `SutWatchRegister` cap
    /// (the decomposed `SetupWatch` drive path — INC 3), which receives the
    /// query pre-compiled at the transition boundary.
    fn register_watch_compiled(&self, query_id: &str, source: String, lang: QueryLanguage) {
        let services: Arc<dyn BuilderServices> = self.reactive();
        // A `table` with no `item_template`: this seat keeps the watch guard
        // and drops the tree, and the invariants over these watches read ROWS
        // from the registry. Declaring `render_entity()` here would bind every
        // generated projection to the block profile's full requirement
        // manifest, so a deliberately narrow generated SELECT would report a
        // gap no render can suffer.
        let data_watch = holon_api::render_types::RenderExpr::FunctionCall {
            name: "table".to_string(),
            args: Vec::new(),
        };
        let (key, mut live) = self
            .reactive()
            .watch_query_live(source, lang, data_watch, None, services);
        let guard = live
            .watch_guard
            .take()
            .expect("watch_query_live must return a WatchGuard");
        self.watches
            .lock()
            .expect("watches lock")
            .push((query_id.to_string(), key, guard));
    }

    /// Resolve a ready (non-loading) reactive watch for `uri`, polling the
    /// headless engine until its first results load (background tasks fill it
    /// on the shared runtime). Mirrors `E2ESut::resolve_watch`'s
    /// no-frontend-engine branch.
    async fn resolve_watch(&self, uri: &EntityUri) -> Option<Arc<ReactiveRenderedRows>> {
        let deadline = tokio::time::Instant::now() + soak_deadline(Duration::from_secs(3));
        loop {
            let rqr = self.reactive().ensure_watching(uri);
            if !rqr.is_loading() {
                return Some(rqr);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn services(&self) -> Arc<dyn BuilderServices> {
        use holon_frontend::reactive::BuilderServices as _;
        let declared = self
            .injector()
            .resolve::<holon_frontend::reactive::ReactiveEngine>()
            .row_sources();
        Arc::new(HeadlessBuilderServices::new(self.engine()).with_row_sources(declared))
    }

    /// The memo-free recompute behind `widget_tree_snapshot` /
    /// `widget_tree_snapshot_fresh`: resolve the FULL tree via the engine's
    /// RECURSIVE `snapshot` (NOT the shallow `interpret_pure`, whose
    /// `live_block` regions stay placeholders). `ReactiveEngine::snapshot`
    /// resolves each `live_block` via `ensure_watching` but stops at the first
    /// still-loading child, so a single call only warms one level deep.
    /// Headlessly there is no frontend event-loop populating nested watches, so
    /// we re-snapshot after a CDC settle until the resolved tree reaches a
    /// fixed point — the headless analogue of the windowed slice's
    /// pump-settle. Each resample also re-drives `ensure_watching`, giving
    /// async CDC deltas (e.g. a `focus_descendants` prune) a chance to
    /// land, which is exactly what the bounded-wait `_fresh` caller depends
    /// on.
    async fn recompute_widget_snapshot(&self) -> WidgetSnapshot {
        let empty = || WidgetSnapshot {
            kind: "empty".into(),
            entity_id: None,
            props: Default::default(),
            operations: Vec::new(),
            children: Vec::new(),
        };
        let root_uri = holon_api::root_layout_block_uri();
        if self.resolve_watch(&root_uri).await.is_none() {
            return empty();
        }
        let deadline = tokio::time::Instant::now() + soak_deadline(Duration::from_secs(5));
        let mut snap = view_model_to_snapshot(&self.reactive().snapshot(&root_uri));
        let mut last: Option<WidgetSnapshot> = None;
        let mut stable = 0u32;
        loop {
            let pending = snap
                .walk()
                .filter(|n| n.kind == "loading" || n.kind == "unknown")
                .count();
            if last.as_ref() == Some(&snap) {
                stable += 1;
                // FULLY-RESOLVED fixed point (no loading/unknown placeholders):
                // one confirming resample suffices — the composed harness has
                // already converged CDC+Loro+org+reactive-consumer before any
                // check (`settle_after_apply` → `converge_projections`, which
                // now also waits the reactive apply-epoch quiet), so nothing
                // async is still due. The former unconditional 4×120 ms
                // resample predates that settle and was measured at ~83% of
                // keystone wall time. A tree still holding placeholders keeps
                // the cautious exit (4 stable samples at 120 ms) so slow
                // watch delivery isn't cut short.
                if pending == 0 || stable >= 4 {
                    return inject_display_placed(snap);
                }
            } else {
                stable = 0;
                last = Some(snap.clone());
            }
            if tokio::time::Instant::now() >= deadline {
                return inject_display_placed(snap);
            }
            // Keep the proven 120 ms cadence: each resample drives
            // `ensure_watching` (watch views + SQL), and sampling faster was
            // measured to churn CDC enough to inflate the NEXT transition's
            // quiet-floor settle (p50 5 ms → 70 ms) — the early exit above is
            // the win, not a tighter poll.
            tokio::time::sleep(Duration::from_millis(120)).await;
            snap = view_model_to_snapshot(&self.reactive().snapshot(&root_uri));
        }
    }

    /// Graft a block into the headless backend (used to attach a fixed-id
    /// subtree under the Main focus root so `inv-displayed-text` has known
    /// content to compare). Mirrors the windowed slice's
    /// `graft_displayed_text_tree`, but via the `BackendEngine` directly
    /// (no `TestEnvironment`).
    pub async fn create_block(&self, id: &str, parent_id: &str, content: &str) {
        use holon_api::EntityName;
        use holon_api::StorageEntity;
        use holon_api::Value;
        use holon_api::types::ContentType;
        let mut params: StorageEntity = std::collections::HashMap::new();
        params.insert(
            "id".into(),
            Value::String(EntityUri::from_raw(id).to_string()),
        );
        params.insert(
            "parent_id".into(),
            Value::String(EntityUri::from_raw(parent_id).to_string()),
        );
        params.insert("content".into(), Value::String(content.to_string()));
        params.insert("content_type".into(), ContentType::Text.into());
        self.engine()
            .execute_operation(
                &EntityName::new("block"),
                "create",
                params,
                holon_api::OpOrigin::User,
            )
            .await
            .expect("headless create_block");
    }

    /// Create a query-source block through the production `create` operation,
    /// the way an MCP client adds a live query to a running app.
    pub async fn create_source_block(
        &self,
        id: &str,
        parent_id: &str,
        language: holon_api::QueryLanguage,
        source: &str,
    ) {
        use holon_api::EntityName;
        use holon_api::StorageEntity;
        use holon_api::Value;
        use holon_api::types::ContentType;
        let mut params: StorageEntity = std::collections::HashMap::new();
        params.insert(
            "id".into(),
            Value::String(EntityUri::from_raw(id).to_string()),
        );
        params.insert(
            "parent_id".into(),
            Value::String(EntityUri::from_raw(parent_id).to_string()),
        );
        params.insert("content".into(), Value::String(source.to_string()));
        params.insert("content_type".into(), ContentType::Source.into());
        params.insert(
            "source_language".into(),
            Value::String(language.to_string()),
        );
        self.engine()
            .execute_operation(
                &EntityName::new("block"),
                "create",
                params,
                holon_api::OpOrigin::User,
            )
            .await
            .expect("headless create_source_block");
    }

    /// Re-parent a block through the production `move_block` operation.
    pub async fn move_block(&self, id: &str, parent_id: &str) {
        use holon_api::Value;
        let mut params: holon_api::StorageEntity = std::collections::HashMap::new();
        params.insert(
            "id".into(),
            Value::String(EntityUri::from_raw(id).to_string()),
        );
        params.insert(
            "parent_id".into(),
            Value::String(EntityUri::from_raw(parent_id).to_string()),
        );
        self.engine()
            .execute_operation(
                &holon_api::EntityName::new("block"),
                "move_block",
                params,
                holon_api::OpOrigin::User,
            )
            .await
            .expect("headless move_block");
    }

    /// Create a `Page`-tagged block. A plain page renders its descendants as an
    /// outline, which is what a graft root has to do: `block:journals` — the
    /// boot Main focus root — renders `SELECT * FROM journal_feed`
    /// (the shipped `Journals.org` asset), whose rows are only its
    /// `Page`-tagged children, so plain rows grafted there never reach the
    /// ViewModel. Same root the windowed slice's `focused_graft_root` creates.
    pub async fn create_page_block(&self, id: &str, parent_id: &str, content: &str) {
        use holon_api::EntityName;
        use holon_api::StorageEntity;
        use holon_api::Value;
        use holon_api::types::ContentType;
        let mut params: StorageEntity = std::collections::HashMap::new();
        params.insert(
            "id".into(),
            Value::String(EntityUri::from_raw(id).to_string()),
        );
        params.insert(
            "parent_id".into(),
            Value::String(EntityUri::from_raw(parent_id).to_string()),
        );
        params.insert("content".into(), Value::String(content.to_string()));
        params.insert("content_type".into(), ContentType::Text.into());
        params.insert(
            "tags".into(),
            Value::Array(vec![Value::String(holon_api::PAGE_TAG.to_string())]),
        );
        self.engine()
            .execute_operation(
                &EntityName::new("block"),
                "create",
                params,
                holon_api::OpOrigin::User,
            )
            .await
            .expect("headless create_page_block");
    }

    async fn all_blocks(&self) -> Vec<Block> {
        let rows = self
            .engine()
            .db_handle()
            .query(
                BLOCK_RAW_SNAPSHOT_SQL.as_str(),
                std::collections::HashMap::new(),
            )
            .await
            .expect("block_raw query");
        parse_block_rows(&rows)
    }

    /// Settle so a watcher re-ingest driven by an external file move has
    /// fully projected before the invariants run. Fail loud when the fixed
    /// point is never reached -- a never-settling ingest means the cascade
    /// regressed.
    async fn settle_block_id_set(&self, label: &str) {
        self.converge(Duration::from_secs(5), label).await;
    }

    /// Run a read-only SQL statement against the headless engine and return the
    /// raw rows (the `SutSqlProjection` read surface — mirrors the sql_slice's
    /// `query`). Fail-loud on error.
    ///
    /// Every read here is the HARNESS asking what the system holds, so it runs
    /// under a [`harness_probe`] and is left out of the per-transition SQL
    /// budgets: a landing poll that re-asks one question every 10 ms would
    /// otherwise trip the redundancy ratchet that exists to catch PRODUCTION
    /// re-execution growth.
    pub(crate) async fn sql_query(&self, sql: &str) -> Vec<holon_api::StorageEntity> {
        harness_probe("HeadlessFrontendComponent::sql_query", async {
            self.engine()
                .db_handle()
                .query(sql, std::collections::HashMap::new())
                .await
                .unwrap_or_else(|e| {
                    panic!("HeadlessFrontendComponent sql_query failed ({sql}): {e}")
                })
        })
        .await
    }

    fn cell(row: &holon_api::StorageEntity, col: &str) -> Option<String> {
        row.get(col).and_then(|v| v.as_string()).map(str::to_string)
    }

    /// Canonicalize raw SQL rows into a sorted multiset for order-insensitive
    /// diffing. Each row's cells become `"{key}={value:?}"` over ALL columns,
    /// sorted; rows are then sorted; duplicate rows are KEPT (the matview-DUP
    /// bug class hinges on multiset, not set, semantics). Inc-0 recon confirmed
    /// no `rowid`/`_rowid` column is injected, so no key is dropped.
    fn canonicalize_rows(rows: Vec<holon_api::StorageEntity>) -> Vec<Vec<String>> {
        let mut out: Vec<Vec<String>> = rows
            .into_iter()
            .map(|row| {
                let mut cells: Vec<String> = row
                    .iter()
                    .map(|(k, v)| format!("{k}={}", Self::canonical_value(v)))
                    .collect();
                cells.sort();
                cells
            })
            .collect();
        out.sort();
        out
    }

    /// Deterministic stringification of a storage [`Value`] with nested JSON
    /// **object keys sorted recursively**. A plain `{v:?}` renders
    /// `Value::Object(HashMap<..>)` in HashMap-iteration order, which is
    /// randomized per deserialization — so the matview read and the recompute
    /// read of the SAME stored `properties` blob (e.g. `_provenance`) render
    /// the identical logical object in DIFFERENT key orders and false-diverge.
    /// JSON objects are unordered by spec, so sorting keys is the correct
    /// canonical form; arrays stay in order (they are ordered).
    fn canonical_value(v: &holon_api::Value) -> String {
        use holon_api::Value;
        match v {
            Value::Object(map) => {
                let mut kvs: Vec<(&String, &Value)> = map.iter().collect();
                kvs.sort_by(|a, b| a.0.cmp(b.0));
                let inner: Vec<String> = kvs
                    .iter()
                    .map(|(k, val)| format!("{k:?}: {}", Self::canonical_value(val)))
                    .collect();
                format!("Object({{{}}})", inner.join(", "))
            }
            Value::Array(arr) => {
                let inner: Vec<String> = arr.iter().map(Self::canonical_value).collect();
                format!("Array([{}])", inner.join(", "))
            }
            other => format!("{other:?}"),
        }
    }

    fn sorted_fields(row: holon_api::StorageEntity) -> Vec<String> {
        let mut fields: Vec<String> = row
            .into_values()
            .map(|v| v.as_string().unwrap_or_default().to_string())
            .collect();
        fields.sort();
        fields
    }

    /// Settle the navigation matviews (`current_focus` / `focus_roots`) to a
    /// fixed point after a `navigation.focus` write, so the focus
    /// invariants read a converged projection. A query watch / op clears
    /// `is_loading` before its CDC pump delivers, so wait for the CDC fixed
    /// point. Reaching it is what makes the `focus_roots` teeth
    /// produce a real `Fail` (not a CDC-lag `Skipped`, V4).
    /// Returns the settled `focus_roots` rows. Callers that need to assert on
    /// the settled state read them from here rather than issuing their own
    /// SELECT, so the read stays inside the pinned `PinBlock` read budget
    /// (`PIN_BLOCK_CLICK_RESOLVE_READS`), which gates RAW reads.
    async fn settle_focus_matviews(&self) -> Vec<holon_api::StorageEntity> {
        self.converge(
            soak_deadline(Duration::from_secs(3)),
            "settle_focus_matviews",
        )
        .await;
        self.sql_query("SELECT region, root_id FROM focus_roots")
            .await
    }

    /// Wait until the LeftSidebar has bound a clickable `navigation.focus`
    /// intent for `id` before a sidebar-nav click is issued. The sidebar
    /// page list is a nested `live_block` watch that streams its rows AND
    /// their bound `selectable` intents in asynchronously after boot/seed;
    /// a click that outruns it makes the production `click_entity` fall
    /// through to an in-memory `set_focus` (which
    /// writes NO `navigation_history` row — see the doc on
    /// `ReactiveEngine::set_focus`) so the `current_focus` matview stays on
    /// the boot-default `journals`. Poll the resolved layout for the exact
    /// predicate `click_entity` dispatches on
    /// (`find_click_intent_in_region`), and fail loud if the entry never binds
    /// rather than let the click silently fake focus.
    async fn await_sidebar_nav_intent(&self, id: &EntityUri) {
        self.await_sidebar_intent(id, holon_api::ClickModifiers::none())
            .await
    }

    /// Wait for the LAYOUT to exist before waiting for one row's wiring.
    ///
    /// The headless component never subscribes to the root layout, so the very
    /// first `snapshot_resolved` — which happens inside the sidebar barrier —
    /// cold-boots the entire chain there: the root slot query, the three region
    /// `live_block`s, the sidebar's own SQL, and its first CDC batch. Charging
    /// that to the barrier made a 5s "did this row bind its selectable?" budget
    /// pay for "has the UI booted at all?", and it is the whole reason that
    /// barrier is load-sensitive. This phase gets its OWN budget and its own
    /// message so the two failures never wear each other's signature.
    ///
    /// Starting the watchers here rather than at boot is deliberate: the
    /// barrier started them anyway on its first poll, so no watcher exists
    /// that did not exist before and no per-transition SQL read budget
    /// moves.
    async fn await_layout_rendered(&self, region: &str) {
        let root_uri = holon_api::root_layout_block_uri();
        let sidebar = EntityUri::parse("block:default-left-sidebar")
            .expect("static sidebar key is a valid EntityUri");
        let started = tokio::time::Instant::now();
        let deadline = started + soak_deadline(LAYOUT_BOOT_BUDGET);
        let mut wake = self.ui_wake();
        loop {
            let woken = wake();
            let resolved = self.reactive().snapshot_resolved(&root_uri);
            let panel_up = holon_frontend::focus_path::region_panel_present(&resolved, region);
            // The panel node appears as soon as the ROOT slot query delivers,
            // but the sidebar's own SQL and its first CDC batch are the slow
            // half — waiting only for the panel leaves most of the cold boot
            // still charged to the per-row budget. Demanding a non-empty row
            // set is sound because this barrier only ever runs when the caller
            // is about to click a sidebar row, so at least one must exist.
            let rows_up = !self
                .reactive()
                .ensure_watching(&sidebar)
                .snapshot()
                .1
                .is_empty();
            if panel_up && rows_up {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "[await_layout_rendered] after {LAYOUT_BOOT_BUDGET:?} the layout still is not up \
                 (region {region} panel rendered: {panel_up}; sidebar page list streamed rows: \
                 {rows_up}) — the UI itself never came up, so no sidebar row could bind \
                 anything. This is a layout/boot failure, NOT a missing `selectable` on the \
                 target row.\n  SIDEBAR ROW SET: {}\n  {}",
                self.sidebar_row_ids_debug().await,
                holon_frontend::reactive::generation_drops::report(),
            );
            let _ = tokio::time::timeout_at(deadline, woken).await;
        }
    }

    /// The ids the sidebar's own watch currently holds, next to the ids its own
    /// SQL returns right now. Separating the two is what tells a missing
    /// sidebar row apart as a PROJECTION miss (the page is not `Page`-tagged /
    /// not in the query result) from a DELIVERY miss (the query returns it, the
    /// watch's row set never received it).
    async fn sidebar_row_ids_debug(&self) -> String {
        let sidebar = EntityUri::parse("block:default-left-sidebar")
            .expect("static sidebar key is a valid EntityUri");
        let (_, rows) = self.reactive().ensure_watching(&sidebar).snapshot();
        let mut watched: Vec<String> = rows
            .iter()
            .filter_map(|r| r.get("id").and_then(|v| v.as_string()).map(str::to_string))
            .collect();
        watched.sort();
        let mut queried: Vec<String> = self
            .sql_query(
                "SELECT b.id FROM block b JOIN block_tags bt ON bt.block_id = b.id \
                 WHERE bt.tag = 'Page' AND b.id != 'block:__default__' ORDER BY b.content ASC",
            )
            .await
            .iter()
            .filter_map(|r| Self::cell(r, "id"))
            .collect();
        queried.sort();
        format!(
            "watch holds {} row(s) {watched:?}; the sidebar's own SQL returns {} row(s) \
             {queried:?}",
            watched.len(),
            queried.len(),
        )
    }

    /// Why a Main-panel modifier click bound no intent for `id`. Diagnosis
    /// only, for a click that already failed to land: it snapshots the resolved
    /// tree, so it must never run on the green path — the resolved-tree
    /// SELECTs it issues are the ones `PIN_BLOCK_CLICK_RESOLVE_READS` pins.
    fn main_click_miss_reason(
        &self,
        id: &EntityUri,
        modifiers: holon_api::ClickModifiers,
    ) -> String {
        let resolved = self
            .reactive()
            .snapshot_resolved(&holon_api::root_layout_block_uri());
        format!(
            "{}\n  {}",
            holon_frontend::focus_path::click_intent_miss_reason(&resolved, id, "main", modifiers),
            holon_frontend::reactive::generation_drops::report(),
        )
    }

    /// Hold until the Main panel binds a shift-click intent for `id` — the
    /// precondition [`SutNavHistoryDrive::pin_block`] needs and deliberately
    /// does not pay for itself (its resolved-tree reads are budgeted).
    ///
    /// The panel's nested `live_block` watch streams a newly-focused root's
    /// bullets in asynchronously, so a shift+click issued straight after the
    /// focus finds no `shift_action`, degrades to a bare focus, and pins
    /// nothing. Callers that navigate before pinning wait here.
    // Used only from `#[cfg(test)]` modules, so the plain lib build sees it dead.
    #[allow(dead_code)]
    pub(crate) async fn await_main_pin_intent(&self, id: &EntityUri) {
        let root_uri = holon_api::root_layout_block_uri();
        let modifiers = holon_api::ClickModifiers::shift();
        let deadline = tokio::time::Instant::now() + soak_deadline(Duration::from_secs(10));
        let mut wake = self.ui_wake();
        loop {
            let woken = wake();
            let resolved = self.reactive().snapshot_resolved(&root_uri);
            if holon_frontend::focus_path::find_click_intent_in_region(
                &resolved, id, "main", modifiers,
            )
            .is_some()
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "[await_main_pin_intent] the Main panel never bound a shift-click intent for \
                 {id}; a pin from here would silently degrade to a bare focus.\n  MISS REASON: \
                 {}",
                self.main_click_miss_reason(id, modifiers),
            );
            let _ = tokio::time::timeout_at(deadline, woken).await;
        }
    }

    /// Modifier-parameterised form of [`Self::await_sidebar_nav_intent`]. The
    /// primary click resolves `navigation.focus`, cmd/ctrl resolve
    /// `navigation.open_tab`; both stream in on the same nested `live_block`
    /// watch, so both need the same barrier.
    async fn await_sidebar_intent(&self, id: &EntityUri, modifiers: holon_api::ClickModifiers) {
        // Two waits, two budgets: first that the UI exists at all, then that
        // THIS row bound its wiring. Folding them into one 5s budget is what
        // made this barrier fire under load (`sidebar-focus-bind`).
        self.await_layout_rendered("left_sidebar").await;
        let root_uri = holon_api::root_layout_block_uri();
        let deadline = tokio::time::Instant::now() + soak_deadline(Duration::from_secs(5));
        let mut wake = self.ui_wake();
        loop {
            let woken = wake();
            let resolved = self.reactive().snapshot_resolved(&root_uri);
            if holon_frontend::focus_path::find_click_intent_in_region(
                &resolved,
                id,
                "left_sidebar",
                modifiers,
            )
            .is_some()
            {
                return;
            }
            // Name the wiring actually awaited: a primary click resolves the
            // row's `action:` (navigation.focus), cmd/ctrl its `cmd_action:` /
            // `ctrl_action:` (navigation.open_tab). A message naming the wrong
            // one sends the reader to the wrong template arg.
            let awaited = if modifiers == holon_api::ClickModifiers::none() {
                "navigation.focus (the row's `action:`)"
            } else {
                "navigation.open_tab (the row's `cmd_action:` / `ctrl_action:`)"
            };
            assert!(
                tokio::time::Instant::now() < deadline,
                "[await_sidebar_intent] LeftSidebar never bound a {awaited} click-intent for \
                 {id} with modifiers {modifiers:?} within 5s — either the sidebar page list \
                 (nested live_block watch) did not stream the target's selectable, or that \
                 template arg resolves to None (check `is_template_arg`). A click would then \
                 fall through to an in-memory set_focus, writing NO navigation_history row.\n  \
                 MISS REASON: {}\n  SIDEBAR ROW SET: {}\n  {}",
                holon_frontend::focus_path::click_intent_miss_reason(
                    &resolved,
                    id,
                    "left_sidebar",
                    modifiers,
                ),
                self.sidebar_row_ids_debug().await,
                holon_frontend::reactive::generation_drops::report(),
            );
            let _ = tokio::time::timeout_at(deadline, woken).await;
        }
    }

    /// The `main` region's current navigation target, as the `current_focus`
    /// view reports it — `None` before the first navigation, and the same read
    /// [`Self::assert_navigate_focus_landed`] checks after a click.
    async fn current_main_focus(&self) -> Option<String> {
        self.sql_query("SELECT block_id FROM current_focus WHERE region = 'main'")
            .await
            .first()
            .and_then(|r| Self::cell(r, "block_id"))
    }

    /// Loud postcondition for a sidebar-nav click: `current_focus(main)` must
    /// reflect `id` once CDC settles. If it does not, the click dispatched no
    /// `navigation.focus` SQL write (silent set_focus fallthrough) or the
    /// matview lagged past `settle_focus_matviews` — either way, never fake
    /// focus: fail loud.
    async fn assert_navigate_focus_landed(&self, id: &EntityUri) {
        let deadline = tokio::time::Instant::now() + soak_deadline(Duration::from_secs(3));
        let mut wake = self.ui_wake();
        loop {
            let woken = wake();
            let focus = self.current_main_focus().await;
            if focus.as_deref() == Some(id.as_str()) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "[SutFocusWrite::apply_navigate_focus] after clicking the LeftSidebar entry for \
                 {id} and settling, current_focus(main) is {focus:?} — the navigation.focus SQL \
                 write did not land (click fell through to an in-memory set_focus, or the matview \
                 lagged). Never fake focus: failing loud."
            );
            let _ = tokio::time::timeout_at(deadline, woken).await;
        }
    }

    /// Assert the PRODUCTION caret landed inside `root` after a navigation
    /// into main (D97.a): on `expected_first_child` when the reference says
    /// the root has one, else on the root's `:__virtual:` creation affordance.
    ///
    /// This is the headless slice's ONLY observation of the seat.
    /// `inv-focus-matches-ref` — the invariant that otherwise compares these
    /// two carets — needs `SutDriver` and deselects here, so without this
    /// assertion a jump that left the caret on the root would pass.
    ///
    /// Polled, because `spawn_caret_seat` resolves the first child through a
    /// query on the runtime: the caret is one round trip behind the dispatch.
    async fn assert_caret_seated_in(
        &self,
        root: &EntityUri,
        expected_first_child: Option<&EntityUri>,
    ) {
        let expected = match expected_first_child {
            Some(child) => self.resolve_id(child),
            // ALLOW(entity_uri_from_raw): the root's creation-affordance id,
            // built by the same production helper the engine seats.
            None => EntityUri::from_raw(
                &holon_frontend::row_origin::RowOrigin::creation_placeholder_id(root),
            ),
        };
        let deadline = tokio::time::Instant::now() + soak_deadline(Duration::from_secs(3));
        let mut wake = self.ui_wake();
        loop {
            let woken = wake();
            let caret = self.reactive().focused_block();
            if caret.as_ref() == Some(&expected) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "[JumpToSearchHit] after navigating main to {root}, the engine caret is {caret:?} \
                 but must be {expected} — the destination itself renders through the editor-less \
                 page_title variant, so a caret left on it is the dead keyboard D97.a fixed."
            );
            let _ = tokio::time::timeout_at(deadline, woken).await;
        }
    }

    /// Settle `block_raw.content` after a keystroke edit: the per-keystroke
    /// pipeline syncs the editor's Loro text cell to `block_raw` through CDC,
    /// after the keystroke returns.
    async fn settle_block_content(&self) {
        self.settle_projections("settle_block_content").await;
    }

    /// Dispatch a `navigation` provider op through the windowless
    /// `FrontendSession` (the headless analogue of `E2ESut`'s driver
    /// `synthetic_dispatch` / leader chords), then settle the focus
    /// matviews. `block_id`/`history_id` are passed only for the ops that
    /// take them (`focus_pin` / `close`); `close` ignores the
    /// region. Drives `SutNavHistoryDrive`.
    pub(crate) async fn dispatch_navigation(
        &self,
        op: &str,
        region: holon_api::Region,
        block_id: Option<String>,
        history_id: Option<i64>,
    ) {
        use holon_api::EntityName;
        use holon_api::Value;
        let mut params = std::collections::HashMap::new();
        params.insert(
            "region".to_string(),
            Value::String(region.as_str().to_string()),
        );
        if let Some(block_id) = block_id {
            params.insert("block_id".to_string(), Value::String(block_id));
        }
        if let Some(history_id) = history_id {
            params.insert("history_id".to_string(), Value::Integer(history_id));
        }
        self.session()
            .execute_operation(&EntityName::new("navigation"), op, params)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "[SutNavHistoryDrive::dispatch_navigation] navigation.{op}(region={region:?}) \
                     through the headless session failed: {e:#}"
                )
            });
        self.settle_focus_matviews().await;
    }
}

/// Env-var gate for the Phase 1a display-placed injection seam. When set, every
/// [`widget_tree_snapshot`] appends a `DisplayPlaced` `live_block` node for
/// `block:parent` under the main-panel container, so invariants that walk
/// entity ids encounter a ref-known display-only row. The new
/// `inv-display-placement-canonical-inert` proves the canonical projection is
/// bit-identical; the origin-aware invariants
/// (`inv-main-panel-rows-match-focus`,
/// `inv-viewmodel-decompiled-rows-match-query`) skip rows marked
/// `DisplayPlaced`.
pub const ENV_DISPLAY_PLACED: &str = "HOLON_PBT_DISPLAY_PLACED";

/// Whether the Phase 1a display-placement injection is active for this process.
fn display_placed_active() -> bool {
    std::env::var(ENV_DISPLAY_PLACED).is_ok()
}

/// Inject a display-placed `live_block` node for `block:parent` into the widget
/// tree as a child of the main-panel container. No-op when the env var
/// `HOLON_PBT_DISPLAY_PLACED` is unset.
///
/// The injected node is structurally inert: it carries the canonical entity id
/// and a `props["occurrence"]` marker (matching the production
/// `view_model_to_snapshot` encoding for `Occurrence::Placed`), is a leaf
/// (`live_block` without resolved children), and produces zero writes — the
/// node is added post-snapshot, so no write path is touched.
fn inject_display_placed(mut snap: WidgetSnapshot) -> WidgetSnapshot {
    if !display_placed_active() {
        return snap;
    }
    // The canonical block to display-place — always exists in the keystone
    // seed.
    let canonical_id = "block:parent";
    let anchor_id = "block:default-main-panel";
    let occ = holon_api::OccurrenceId::for_placement(
        &EntityUri::block("parent"),
        &EntityUri::parse(anchor_id).expect("static id"),
    );
    let placed_node = WidgetSnapshot {
        kind: "live_block".into(),
        entity_id: Some(canonical_id.to_string()),
        props: std::collections::BTreeMap::from([("occurrence".into(), occ.key_suffix())]),
        operations: Vec::new(),
        children: Vec::new(),
    };
    // Pre-order mutable walk to find and append to the main-panel node.
    let injected = inject_into_widget(&mut snap, anchor_id, placed_node);
    if injected {
        eprintln!(
            "[HOLON_PBT_DISPLAY_PLACED] injected DisplayPlaced {canonical_id} occurrence={} under \
             {anchor_id}",
            occ.key_suffix(),
        );
    }
    snap
}

/// Pre-order mutable traversal: if `node`'s entity_id matches `target_id`,
/// append `to_append` to its children and return true. Otherwise recurse into
/// children.
fn inject_into_widget(
    node: &mut WidgetSnapshot,
    target_id: &str,
    to_append: WidgetSnapshot,
) -> bool {
    if node.entity_id.as_deref() == Some(target_id) {
        node.children.push(to_append);
        return true;
    }
    for child in &mut node.children {
        if inject_into_widget(child, target_id, to_append.clone()) {
            return true;
        }
    }
    false
}

#[async_trait::async_trait(?Send)]
impl SutExpandedRender for HeadlessFrontendComponent {
    async fn expanded_widget_tree(&self) -> WidgetSnapshot {
        view_model_to_snapshot(&self.booted().live_queries.root_view_model().await)
    }
}

#[async_trait::async_trait(?Send)]
impl SutRenderer for HeadlessFrontendComponent {
    async fn render_tree_of(&self, id: &EntityUri) -> Option<String> {
        let rqr = self.resolve_watch(id).await?;
        let (render_expr, data_rows) = rqr.snapshot();
        let services = self.services();
        let vm = holon_frontend::interpret_pure(&render_expr, &data_rows, &*services).snapshot();
        Some(vm.pretty_print(0))
    }

    async fn widget_tree_snapshot(&self) -> WidgetSnapshot {
        // Per-tick memo (see `render_snapshot_cache` docs): when ARMED on the
        // composed path, all snapshot-reading invariants in one check tick
        // share ONE recompute. OFF by default, so every other consumer
        // recomputes the snapshot exactly as before — no stale-frame risk. The
        // composed harness clears the memo before each mutation and at the
        // start of each check.
        let armed = self
            .render_cache_enabled
            .load(std::sync::atomic::Ordering::Acquire);
        if armed
            && let Some(cached) = self
                .render_snapshot_cache
                .lock()
                .expect("render cache lock")
                .clone()
        {
            return cached;
        }
        let out = self.recompute_widget_snapshot().await;
        if armed {
            *self
                .render_snapshot_cache
                .lock()
                .expect("render cache lock") = Some(out.clone());
        }
        out
    }

    /// Non-cached companion — bypasses the armed `render_snapshot_cache` so a
    /// bounded-wait invariant re-sampling within ONE check tick observes a
    /// self-healing transient (the `focus_descendants` recursive-CTE prune
    /// delta that lands a frame after a STRICT one-shot BlockToPage snapshot).
    /// Recomputes unconditionally and refreshes the memo, so a same-tick
    /// consumer that runs later sees the newest frame. Mirrors
    /// `SutLayout::rendered_elements_fresh`.
    async fn widget_tree_snapshot_fresh(&self) -> WidgetSnapshot {
        let out = self.recompute_widget_snapshot().await;
        if self
            .render_cache_enabled
            .load(std::sync::atomic::Ordering::Acquire)
        {
            *self
                .render_snapshot_cache
                .lock()
                .expect("render cache lock") = Some(out.clone());
        }
        out
    }

    /// Non-creating read of the live registry — deliberately NOT via
    /// `resolve_watch`, which calls `ensure_watching` and would mint the
    /// entry it is meant to observe.
    async fn collection_row_ids(
        &self,
        block_id: &EntityUri,
    ) -> Option<std::collections::BTreeSet<EntityUri>> {
        self.reactive().registry_row_ids(block_id)
    }

    async fn root_data_row_ids(&self) -> std::collections::BTreeSet<EntityUri> {
        let root_uri = holon_api::root_layout_block_uri();
        let Some(rqr) = self.resolve_watch(&root_uri).await else {
            return std::collections::BTreeSet::new();
        };
        let (_, data_rows) = rqr.snapshot();
        data_rows
            .iter()
            .filter_map(|r| {
                r.get("id")
                    .and_then(|v| v.as_string())
                    .and_then(|s| EntityUri::parse(s).ok())
            })
            .collect()
    }

    async fn widget_tree_for(&self, block_id: &EntityUri) -> Option<WidgetSnapshot> {
        let rqr = self.resolve_watch(block_id).await?;
        let (render_expr, data_rows) = rqr.snapshot();
        let services = self.services();
        let vm = holon_frontend::interpret_pure(&render_expr, &data_rows, &*services).snapshot();
        Some(view_model_to_snapshot(&vm))
    }

    async fn root_content_comparison(
        &self,
        visible_columns: &[String],
    ) -> Option<(Vec<String>, Vec<String>)> {
        let root_uri = holon_api::root_layout_block_uri();
        let rqr = self.resolve_watch(&root_uri).await?;
        let (render_expr, data_rows) = rqr.snapshot();
        let services = self.services();
        let display_tree =
            holon_frontend::interpret_pure(&render_expr, &data_rows, &*services).snapshot();
        let rendered_rows = crate::display_assertions::extract_rendered_rows(&display_tree);
        if rendered_rows.is_empty() || visible_columns.is_empty() || data_rows.is_empty() {
            return None;
        }
        let data_content: Vec<String> = data_rows
            .iter()
            .map(|r| {
                r.iter()
                    .filter(|(k, _)| visible_columns.contains(k))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<std::collections::HashMap<String, holon_api::Value>>()
            })
            .filter_map(|r| {
                r.get("content")
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
            })
            .collect();
        let rendered_content: Vec<String> = rendered_rows
            .iter()
            .filter_map(|r| {
                r.get("content")
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
            })
            .collect();
        Some((rendered_content, data_content))
    }

    async fn root_render_ready(&self) -> bool {
        let root_uri = holon_api::root_layout_block_uri();
        let Some(rqr) = self.resolve_watch(&root_uri).await else {
            return false;
        };
        let (render_expr, data_rows) = rqr.snapshot();
        let placeholder = matches!(
            &render_expr,
            holon_api::RenderExpr::FunctionCall { name, .. } if name == "loading" || name == "spacer"
        );
        if placeholder {
            return false;
        }
        let services = self.services();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            holon_frontend::interpret_pure(&render_expr, &data_rows, &*services).snapshot();
        }))
        .is_ok()
    }

    async fn root_render_kind(&self) -> Option<String> {
        let root_uri = holon_api::root_layout_block_uri();
        let rqr = self.resolve_watch(&root_uri).await?;
        match rqr.snapshot().0 {
            holon_api::RenderExpr::FunctionCall { name, .. }
                if name != "loading" && name != "spacer" =>
            {
                Some(name)
            }
            _ => None,
        }
    }
}

#[async_trait::async_trait(?Send)]
impl SutQueryResults for HeadlessFrontendComponent {
    async fn root_query_row_count(&self) -> Option<usize> {
        let root_uri = holon_api::root_layout_block_uri();
        let rqr = self.resolve_watch(&root_uri).await?;
        Some(rqr.snapshot().1.len())
    }
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutSearch for HeadlessFrontendComponent {
    fn resolve_block_id(&self, id: &holon_api::EntityUri) -> holon_api::EntityUri {
        self.resolve_id(id)
    }

    async fn quick_open_search(
        &self,
        query: &str,
    ) -> Result<Vec<holon_pbt_core::capabilities::SearchHit>, String> {
        use holon_api::query_engine::QueryEngine;
        let results = self
            .engine()
            .quick_open_search(query)
            .await
            .map_err(|e| format!("{e:#}"))?;
        let hit = |h: holon_api::SearchHit, is_page_section: bool| {
            holon_pbt_core::capabilities::SearchHit {
                id: h.id,
                label: h.label,
                snippet: h.snippet,
                is_page_section,
            }
        };
        Ok(results
            .pages
            .into_iter()
            .map(|c| hit(c, true))
            .chain(results.content.into_iter().map(|c| hit(c, false)))
            .collect())
    }

    async fn jump_to_search_hit(
        &self,
        query: &str,
        hit: &holon_api::EntityUri,
        expected_first_child: Option<&holon_api::EntityUri>,
    ) {
        let id = self.resolve_id(hit);
        let hits = self
            .quick_open_search(query)
            .await
            .unwrap_or_else(|e| panic!("quick_open_search({query:?}) must not error: {e:#}"));
        // The user can only press Enter on a row the overlay actually showed.
        // A search that stopped offering the destination reds HERE, before the
        // navigation, naming the search rather than the caret as the culprit.
        assert!(
            hits.iter().any(|h| h.id == id),
            "quick_open_search({query:?}) did not offer {id}, so no Enter could land on it; it \
             returned {:?}",
            hits.iter().map(|h| &h.id).collect::<Vec<_>>()
        );
        let mut params = std::collections::HashMap::new();
        params.insert(
            "region".to_string(),
            holon_api::Value::String("main".to_string()),
        );
        params.insert(
            "block_id".to_string(),
            holon_api::Value::String(id.to_string()),
        );
        // `synthetic_dispatch` is `engine.dispatch_intent_sync` — the same door
        // the overlay's Enter goes through, so the caret seat rides along.
        self.driver_concrete()
            .synthetic_dispatch("navigation", "focus", params)
            .await
            .unwrap_or_else(|e| {
                panic!("[JumpToSearchHit] navigation.focus({id}) from the overlay failed: {e:#}")
            });
        self.settle_focus_matviews().await;
        self.assert_navigate_focus_landed(&id).await;
        self.assert_caret_seated_in(&id, expected_first_child).await;
    }
}

#[async_trait::async_trait(?Send)]
impl SutBackend for HeadlessFrontendComponent {
    async fn live_block_snapshot(&self) -> Vec<Block> {
        // The `inv-blocks-match-ref/matview` reader reads the `block` MATVIEW,
        // which carries the `tags`/`requires` edge fields as `json_group_array`
        // columns — NOT the base `block_raw` table (`all_blocks`), which has no
        // `tags` column and would parse junction-only edge fields (e.g. a
        // CreateDocument `Page` tag) as empty and falsely diverge from the
        // reference.
        let rows = self
            .engine()
            .db_handle()
            .query(
                BLOCK_MATVIEW_SNAPSHOT_SQL.as_str(),
                std::collections::HashMap::new(),
            )
            .await
            .expect("block matview query");
        parse_block_rows(&rows)
    }
    async fn block_raw_snapshot(&self) -> Vec<Block> {
        self.all_blocks().await
    }
    /// The CDC-driven focus-root mirror `inv-focus-roots` reads. Headlessly
    /// there is no separate `LiveData<FocusRoot>` mirror, so this reads the
    /// same `focus_roots` matview as
    /// [`SutSqlProjection::focus_roots_rows`]. Reading one source for both
    /// means the invariant's mirror==matview check never triggers
    /// the CDC-lag → `Skipped` downgrade — so the navigation slice's teeth
    /// produce a real `Fail` (not `Skipped`) on divergence (V4).
    async fn live_focus_root_rows(&self) -> Vec<(String, String)> {
        self.focus_roots_rows().await
    }
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutWatchContext for HeadlessFrontendComponent {
    async fn unowned_watch_context_rows(&self) -> Vec<String> {
        self.engine()
            .unowned_watch_context_rows()
            .await
            .expect("reading watch_context for the ownership oracle")
    }

    async fn watch_context_opens(&self) -> u64 {
        self.engine().watch_context_opens()
    }

    async fn watched_places(&self) -> Vec<String> {
        self.engine().watched_places()
    }
}

#[async_trait::async_trait(?Send)]
impl crate::pbt::net_cap::SutDerivedNet for HeadlessFrontendComponent {
    async fn derived_net(&self) -> holon_net::CompiledNet {
        crate::pbt::net_cap::derived_net_of(&self.engine())
    }

    async fn fired_operations(&self) -> std::collections::BTreeSet<(String, String)> {
        crate::pbt::net_cap::fired_operations_from_spans()
    }
}

#[async_trait::async_trait(?Send)]
impl SutOrderKeys for HeadlessFrontendComponent {
    /// The `sort_key` column of the SAME `block` matview
    /// [`SutBackend::live_block_snapshot`] reads, so the birth contract judges
    /// the position of exactly the rows an observer sees.
    async fn live_block_order_keys(&self) -> Vec<(EntityUri, String)> {
        let rows = self
            .engine()
            .db_handle()
            .query(
                "SELECT id, sort_key FROM block",
                std::collections::HashMap::new(),
            )
            .await
            .expect("block matview order-key query");
        rows.iter()
            .map(|row| {
                let id = Self::cell(row, "id").expect("block matview row without an id");
                let sort_key =
                    Self::cell(row, "sort_key").expect("block matview row without a sort_key");
                (
                    EntityUri::parse(&id).expect("block id from SQL must be a valid EntityUri"),
                    sort_key,
                )
            })
            .collect()
    }
}

#[async_trait::async_trait(?Send)]
impl SutViewSelection for HeadlessFrontendComponent {
    /// Snapshot the headless engine's rendered ViewModel tree and count `Error`
    /// widgets — the **real** `inv-viewmodel-no-error-widgets` path (faithful
    /// port of `E2ESut::headless_error_node_count`). `None` when the root isn't
    /// watchable / still loading / a placeholder / interpretation panics.
    async fn headless_error_node_count(&self) -> Option<usize> {
        let root_id = holon_api::root_layout_block_uri();
        let results = self.reactive().ensure_watching(&root_id);
        if results.is_loading() {
            return None;
        }
        let (render_expr, data_rows) = results.snapshot();
        if matches!(&render_expr, holon_api::RenderExpr::FunctionCall { name, .. } if name == "loading" || name == "spacer")
        {
            return None;
        }
        let services = self.services();
        let tree = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            holon_frontend::interpret_pure(&render_expr, &data_rows, &*services).snapshot()
        }))
        .ok()?;
        Some(holon_layout_testing::display_assertions::count_error_nodes(
            &tree,
        ))
    }

    // This slice has a headless `ReactiveEngine` but no window, so it does NOT
    // register the windowed `SutFrontendEngine` / `SutFrontendEmissions` caps
    // (C-5 split, 2026-07-02) — the root-VM / emission invariants honestly
    // DESELECT here instead of running vacuously against honest-empty shadows.
    // `current_view` is real tracked state; `drain_vm_emissions` dies with
    // `CachingProxy`. Only `headless_error_node_count` carries real teeth
    // today.
    async fn drain_vm_emissions(&mut self) -> Vec<String> {
        Vec::new()
    }
    async fn current_view(&self) -> String {
        self.current_view.lock().expect("current_view lock").clone()
    }
}

/// `SutWatch` over the **production** reactive watch surface (E1 relocation;
/// the redesign away from E2ESut's bespoke `ui_model`). `watch_query_ids` /
/// `watch_rows` read the live `ReactiveRenderedRows` the engine's CDC pump
/// fills; the two `block_raw` truth reads (used by the invariant's CDC-lag
/// classifier) go straight to the write-side base table via the
/// `BackendEngine`.
#[async_trait::async_trait(?Send)]
impl SutWatch for HeadlessFrontendComponent {
    async fn watch_query_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .watches
            .lock()
            .expect("watches lock")
            .iter()
            .map(|(qid, _, _)| qid.clone())
            .collect();
        ids.sort();
        ids
    }

    async fn watch_rows(&self, query_id: &str) -> Vec<WatchRow> {
        let key = self
            .watches
            .lock()
            .expect("watches lock")
            .iter()
            .find(|(qid, _, _)| qid == query_id)
            .map(|(_, key, _)| key.clone());
        let Some(key) = key else {
            return Vec::new();
        };
        // Settle to a stable row count. A query watch clears `is_loading` (it
        // has a render expr) BEFORE its spawned CDC pump task delivers the
        // initial result batch from `session.watch_query`, so a single
        // `!is_loading` read races to empty. Poll the snapshot to a fixed point
        // instead (count unchanged for a few reads) — converges fast for an
        // empty watch (0,0,0) and a populated one (…,N,N,N alike).
        let rqr = self.reactive().ensure_watching(&key);
        let deadline = tokio::time::Instant::now() + soak_deadline(Duration::from_secs(3));
        let mut last = usize::MAX;
        let mut stable = 0u32;
        loop {
            let count = rqr.snapshot().1.len();
            if count == last {
                stable += 1;
                if stable >= 3 {
                    break;
                }
            } else {
                stable = 0;
            }
            last = count;
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (_expr, rows) = rqr.snapshot();
        rows.into_iter()
            .map(|row| {
                row.iter()
                    .map(|(k, v)| (k.clone(), v.as_string().map(str::to_string)))
                    .collect()
            })
            .collect()
    }

    async fn block_raw_query_ids(&self, sql: &str) -> BTreeSet<EntityUri> {
        let rows = self
            .engine()
            .db_handle()
            .query(sql, std::collections::HashMap::new())
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "[inv-watch-rows-match-ref truth check] block_raw query failed\nsql: {sql}\n \
                     error: {e}"
                )
            });
        rows.into_iter()
            .filter_map(|r| {
                r.get("id")
                    .and_then(|v| v.as_string())
                    .map(|s| EntityUri::parse(s).expect("invalid entity URI in block_raw row"))
            })
            .collect()
    }
}

/// `SutOrgRead` over the **production** org parser (E1 org block-equivalence):
/// parse the on-disk org files back into blocks via
/// `holon_orgmode::parser::parse_org_file` — the same parser
/// `TestContext::parse_org_file_blocks` runs, no
/// `TestContext`/`FileSyncController` coupling. Binds
/// `inv-blocks-match-ref/org` (org-parsed blocks vs the ref's org view).
#[async_trait::async_trait(?Send)]
impl SutOrgRead for HeadlessFrontendComponent {
    async fn org_block_snapshot(
        &self,
        copies: &holon_pbt_core::capabilities::CopiesByFile,
        held: &holon_pbt_core::capabilities::WriteHeld,
    ) -> Vec<Block> {
        use holon_api::types::ContentType;
        use holon_filesystem::FileSystem;
        use holon_orgmode::parser::parse_org_file;

        // An image line holds no id in the file: the store gives it one.
        let mut images: Vec<(String, String, String)> = self
            .engine()
            .db_handle()
            .query(
                "SELECT id, parent_id, content FROM block_raw WHERE content_type = 'image' \
                 ORDER BY sort_key, id",
                std::collections::HashMap::new(),
            )
            .await
            .expect("SutOrgRead: image rows")
            .iter()
            .map(|row| {
                let text = |column: &str| {
                    let value = row.get(column).and_then(|value| value.as_string());
                    value.expect("SutOrgRead: image column").to_string()
                };
                (text("id"), text("parent_id"), text("content"))
            })
            .collect();
        let mut all_blocks = Vec::new();
        for (_, path) in &self.page_files().await {
            if held.holds(path) {
                continue;
            }
            let raw = FileSystem::read_to_string(self.org_fs().as_ref(), path)
                .await
                .expect("SutOrgRead: read org file");
            let mut result = parse_org_file(path, &raw, &EntityUri::no_parent(), self.org_root())
                .expect("SutOrgRead: parse org file");
            let lines = result.blocks.iter_mut();
            for line in lines.filter(|block| block.content_type == ContentType::Image) {
                let stored = images.iter().position(|(_, parent, content)| {
                    *parent == line.parent_id.as_str() && *content == line.content
                });
                if let Some(at) = stored {
                    line.id = EntityUri::parse(&images.remove(at).0).expect("a stored id");
                }
            }
            all_blocks.extend(crate::pbt::copies_model::without_copy_blocks(
                path,
                result.blocks,
                copies,
            ));
        }
        all_blocks
    }
}

/// `SutOrgRender` over the **production** render path (E1): render each tracked
/// org file from the current SQL state through the same `CacheBlockReader`
/// (doc-scoped recursive CTE ordered by `sort_key, id`) + `OrgRenderer::
/// render_document` the `FileSyncController` uses, and pair it with the on-disk
/// bytes. Marks go in VERBATIM, exactly as `WritebackRenderer` renders them —
/// write-back emits authored link bytes, so no junction lookup belongs on
/// either side of this comparison. Binds `inv-org-render-fixed-point` (disk ==
/// rendered). Mirrors `TestContext::snapshot_org_render_pairs` but over the
/// component's own injector + org_fs. The doc-block id per file is the parent
/// the production parser reconstructs from the file's persisted `:ID:` drawer
/// (== the block_raw doc row).
#[async_trait::async_trait(?Send)]
impl SutFsWrites for HeadlessFrontendComponent {
    async fn vault_write_targets(&self) -> (String, Vec<String>) {
        (
            self.org_root().to_string_lossy().to_string(),
            self.org_fs()
                .write_targets()
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
        )
    }
}

/// The home-profile binding, read through PRODUCTION's resolver.
///
/// The capability deliberately reports what `profile_for` says, NOT what this
/// harness believes: the invariant's job is to catch the resolver disagreeing
/// with the reference, and a capability that computed the answer itself would
/// be asserting the harness against the harness.
#[async_trait::async_trait(?Send)]
impl SutHomeProfile for HeadlessFrontendComponent {
    async fn home_profiles(&self) -> Vec<(String, String)> {
        use holon_api::live_data::home_by::Home;
        use holon_app::turso_seams::CacheBlockReader;
        use holon_capability::profile_for;
        use holon_filesystem::BlockReader;

        let block_cache = self
            .injector()
            .resolve_async::<holon::core::queryable_cache::QueryableCache<Block>>()
            .await;
        let reader = CacheBlockReader::new(block_cache);

        // Which blocks live under a document with a file, and where that file
        // is.
        let mut file_home: std::collections::HashMap<String, PathBuf> =
            std::collections::HashMap::new();
        for (doc_id, path) in &self.page_files().await {
            file_home.insert(doc_id.to_string(), path.clone());
            for block in reader
                .get_blocks(doc_id)
                .await
                .expect("SutHomeProfile: get_blocks failed")
            {
                file_home.insert(block.id.to_string(), path.clone());
            }
        }

        let rows = self
            .engine()
            .db_handle()
            .query("SELECT id FROM block_raw", std::collections::HashMap::new())
            .await
            .expect("SutHomeProfile: block id query failed");
        rows.into_iter()
            .map(|row| {
                row.get("id")
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        panic!("SutHomeProfile: a block_raw row carries no readable id: {row:?}")
                    })
            })
            .map(|id| {
                // `K = Option<PathBuf>`: a block under a tracked file has a
                // file home, one that is not has none. The resolver decides
                // what each MEANS — that is the binding under test.
                let home = Home {
                    doc: file_home.get(&id).cloned(),
                    prev: None,
                };
                let profile = profile_for(&home).unwrap_or_else(|e| {
                    panic!("SutHomeProfile: block `{id}` has no home profile: {e:#}")
                });
                (id, profile.to_string())
            })
            .collect()
    }
}

#[async_trait::async_trait(?Send)]
impl SutOrgRender for HeadlessFrontendComponent {
    async fn vault_root(&self) -> PathBuf {
        self.org_root().clone()
    }

    async fn snapshot_org_render_pairs(
        &self,
        copies: &holon_pbt_core::capabilities::CopiesByFile,
    ) -> Vec<(String, String, String)> {
        use holon_app::turso_seams::CacheBlockReader;
        use holon_filesystem::BlockReader;
        use holon_filesystem::FileSystem;
        use holon_orgmode::org_renderer::OrgRenderer;

        let block_cache = self
            .injector()
            .resolve_async::<holon::core::queryable_cache::QueryableCache<Block>>()
            .await;
        let reader = CacheBlockReader::new(block_cache);

        // All block_raw rows by id — to resolve each file's doc (header) block.
        let header_sql = "SELECT b.id, b.parent_id, b.sort_key, b.content, b.content_type, \
             b.source_language, b.source_name, b.properties, b.marks, b.collapsed, b.widget_only, \
             b.block_type, b.created_at, b.updated_at, COALESCE((SELECT json_group_array(tag) \
             FROM block_tags WHERE block_id = b.id), '[]') AS tags, COALESCE((SELECT \
             json_group_array(required_id) FROM block_requires WHERE block_id = b.id), '[]') AS \
             requires, COALESCE((SELECT json_group_array(lesson_id) FROM advice_suppressed WHERE \
             anchor_id = b.id), '[]') AS advice_suppressed, COALESCE((SELECT \
             json_group_array(target_id) FROM block_contributes_to WHERE block_id = b.id), '[]') \
             AS contributes_to FROM block_raw b";
        let rows = self
            .engine()
            .db_handle()
            .query(header_sql, std::collections::HashMap::new())
            .await
            .expect("SutOrgRender: block_raw header query failed");
        let doc_blocks: std::collections::HashMap<String, Block> = rows
            .into_iter()
            .map(|row| Block::try_from(row).expect("SutOrgRender: Block::try_from failed"))
            .map(|b| (b.id.to_string(), b))
            .collect();

        let mut out = Vec::new();
        let mut emitted_paths: std::collections::HashSet<PathBuf> =
            std::collections::HashSet::new();
        for (doc_id, path) in &self.page_files().await {
            let Some(doc_block) = doc_blocks.get(doc_id.as_str()) else {
                continue;
            };
            let descendants = reader
                .get_blocks(doc_id)
                .await
                .expect("SutOrgRender: get_blocks failed");
            let disk = FileSystem::read_to_string(self.org_fs().as_ref(), path)
                .await
                .expect("SutOrgRender: read org file");
            let disk = crate::pbt::copies_model::without_copy_sections(path, &disk, copies);
            let rendered =
                OrgRenderer::render_document(doc_block, &descendants, path, &doc_block.id)
                    .expect("org render")
                    .text;
            emitted_paths.insert(path.clone());
            out.push((path.to_string_lossy().to_string(), disk, rendered));
        }

        // A file that roots no block the store holds (an emptied file, or one
        // whose page is deleted) renders as its own bytes.
        let default_doc_bare = holon_api::default_doc_block_uri().id().to_string();
        for (path, id) in self.disk_org_files().await {
            if emitted_paths.contains(&path) || id.as_deref() == Some(default_doc_bare.as_str()) {
                continue;
            }
            let disk = FileSystem::read_to_string(self.org_fs().as_ref(), &path)
                .await
                .expect("SutOrgRender: read unrooted org file");
            out.push((path.to_string_lossy().to_string(), disk.clone(), disk));
        }
        out
    }
}

/// `SutFocusWrite` over the **production** navigation op (SutHandle
/// decomposition — NavigateFocus onto SutFocusWrite): drive
/// `navigation.focus(region, block_id)` through the windowless
/// `FrontendSession` (the same op the GPUI/CLI sidebar click dispatches), then
/// settle CDC to the focus-matview fixed point. The `NavigateFocus`
/// transition's `apply_to_sut(&mut CapMap)` reaches this through
/// the `#[capmap_adapter]`-generated `impl SutFocusWrite for CapMap`.
impl HeadlessFrontendComponent {
    /// `NavigateFocus` driven through an explicit `driver` (§8.12 C-3 mechanism
    /// 2). The sidebar click + intent-await + focus-matview settle +
    /// landing assert are driver-invariant; parameterizing the driver is
    /// what lets the windowed sibling (`window_slice::WindowFrontendWrite`)
    /// rebind the click onto the window's `GpuiUserDriver`/`SimUserDriver`
    /// (the HIGHEST-available rung when a window exists) while the headless
    /// base keeps its VM-rung `ReactiveEngineDriver`.
    pub(crate) async fn apply_navigate_focus_via(&self, driver: &dyn UserDriver, id: &EntityUri) {
        // Focus is set by CLICKING the LeftSidebar entry through `driver` — the
        // SAME way a real user (and E2ESut, and the sibling
        // `apply_focus_editable_text_via`) does it, NOT a synthesized
        // `navigation.focus` dispatch that skips the UI. The click-intent
        // resolver dispatches the entry's bound
        // `navigation.focus(region:"main")` action (find_click_intent ->
        // apply_intent -> dispatch_intent), which mirrors focus into
        // `engine.focused_block()` AND writes the SQL nav tables — so both the
        // headless keystone (focus read deselected) and the WINDOWED SUT
        // (window `SutDriver` reads `engine.focused_block()`) see a faithful,
        // consistent focus. The generator restricts `NavigateFocus` to
        // `Region::Main` on sidebar-listed pages, so the click always targets
        // the `left_sidebar` entry.
        let id = self.resolve_id(id);
        // prod's `navigation.focus` is idempotent on the region's current
        // target: `NavigationProvider::focus` returns before writing anything,
        // so the click produces no CDC emission for the driver's barrier to
        // observe. Skip both — the reference model skips the same case in
        // `NavigateFocus::apply_to_ref`, so the no-op is recorded on both
        // sides.
        if self.current_main_focus().await.as_deref() == Some(id.as_str()) {
            tracing::debug!(
                block_id = %id,
                "[apply_navigate_focus] main already sits on the target — no click to drive"
            );
            return;
        }
        // Do not let the click outrun the async sidebar render: wait until the
        // target's `navigation.focus` intent is actually bound, so
        // `click_entity` dispatches the nav SQL write instead of silently
        // falling through to an in-memory `set_focus`.
        self.await_sidebar_nav_intent(&id).await;
        driver
            .click_entity(&id, "left_sidebar")
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "[SutFocusWrite::apply_navigate_focus] sidebar click_entity(left_sidebar, \
                     {id}) failed: {e:#}"
                )
            });
        self.settle_focus_matviews().await;
        self.assert_navigate_focus_landed(&id).await;
    }

    /// `FocusEditableText` driven through an explicit `driver` (§8.12 C-3
    /// mechanism 2). Open an editor on `id` the production way: a
    /// main-panel `click_entity`. For an `editable_text` block the click
    /// binds no intent, so it falls through to `engine.set_focus(id)` (ADR
    /// 0010: focus is pure in-memory state). The windowed sibling passes
    /// the window driver so the click is a real geometry hit-test.
    pub(crate) async fn apply_focus_editable_text_via(
        &self,
        driver: &dyn UserDriver,
        id: &EntityUri,
    ) {
        let id = &self.resolve_id(id);
        driver.click_entity(id, "main").await.unwrap_or_else(|e| {
            panic!(
                "[SutFocusWrite::apply_focus_editable_text] click_entity(main, {id}) failed: {e:#}"
            )
        });
        // Inc 4: open the editor's VM seeded from authority even when the block
        // was ALREADY focused (so `click_entity` skipped `seed_for_click`),
        // e.g. a freshly-created block. Without this the VM is created lazily
        // only on the first keystroke, and a focused-but-untyped editor falls
        // back to the cell read — the VM read+converge path would be type-only.
        // Seeds via the SAME concrete headless driver whose mirror
        // `SutEditorMirrorRead` reads (self.driver()), not the passed `driver`
        // (which may be a window driver in the windowed overlay, where the
        // editor lives elsewhere).
        self.driver_concrete().seed_focused_editor(id).await.unwrap_or_else(|e| {
            panic!("[SutFocusWrite::apply_focus_editable_text] seed editor VM for {id} failed: {e:#}")
        });
    }
}

/// The keystroke-driven editor write caps over the PRODUCTION headless editor
/// pipeline (`ReactiveEngineDriver` → `HeadlessEditorMirror` → `MutableText`),
/// the headless analogue of `E2ESut`'s `send_raw_keystroke`-based
/// `SutEditorMirrorWrite` — no GPUI window, no `InMemEditorComponent` stand-in.
/// Each `apply_*` settles the focused block's `block_raw.content` to a fixed
/// point so committed-content parity with the reference's eager
/// `commit_active_editor_if_changed` holds for
/// `inv-blocks-match-ref/block_raw`.
impl HeadlessFrontendComponent {
    /// `TypeChars` driven through an explicit `driver` (§8.12 C-3 mechanism 1,
    /// editor family). Each char rides `send_raw_keystroke` —
    /// driver-parameterized so the windowed sibling routes keystrokes
    /// through the window's real `InputState` (`GpuiUserDriver`/
    /// `SimUserDriver`) while headless keeps the `HeadlessEditorMirror`.
    pub(crate) async fn apply_type_chars_via(&self, driver: &dyn UserDriver, text: &str) {
        for ch in text.chars() {
            driver
                .send_raw_keystroke(&ch.to_string(), &[])
                .await
                .unwrap_or_else(|e| {
                    panic!(
                        "[SutEditorMirrorWrite::apply_type_chars] send_raw_keystroke({ch:?}) \
                         failed: {e:#}"
                    )
                });
            crate::pbt::composed::schedule_point::schedule_point().await;
        }
        self.settle_block_content().await;
    }

    /// `DeleteBackward` driven through an explicit `driver` (§8.12 C-3
    /// mechanism 1).
    pub(crate) async fn apply_delete_backward_via(&self, driver: &dyn UserDriver, count: usize) {
        for _ in 0..count {
            driver
                .send_raw_keystroke("backspace", &[])
                .await
                .unwrap_or_else(|e| {
                    panic!("[SutEditorMirrorWrite::apply_delete_backward] backspace failed: {e:#}")
                });
            crate::pbt::composed::schedule_point::schedule_point().await;
        }
        self.settle_block_content().await;
    }

    /// `MoveCursor` driven through an explicit `driver` (§8.12 C-3 mechanism
    /// 1). Convert the byte offset to `home` + N `right` keystrokes against
    /// the focused block's live editor text, exactly as
    /// `E2ESut::apply_move_cursor` does (each `right` advances one
    /// char). No content settle — MoveCursor doesn't write block content
    /// (mirrors the ref).
    pub(crate) async fn apply_move_cursor_via(
        &self,
        driver: &dyn UserDriver,
        byte_position: usize,
    ) {
        let block = self
            .reactive()
            .focused_block()
            .expect("[apply_move_cursor] no focused block — FocusEditableText must run first");
        // Same precedence `HeadlessEditorMirror::handle_keystroke` walks: the
        // block's editor VM buffer is the authority, and it is the ONLY source
        // in SqlOnly mode (no Loro cell, so `editable_text` is `Err` there and
        // a blanket `unwrap_or_default` would convert every position against
        // `""`).
        let text = self
            .driver_concrete()
            .editor_live_text(&block)
            .unwrap_or_else(|| {
                let reactive = self.reactive();
                let services: &dyn BuilderServices = reactive.as_ref();
                services
                    .editable_text(&block, "content")
                    .map(|c| c.current())
                    .unwrap_or_default()
            });
        assert!(
            text.is_char_boundary(byte_position),
            "[apply_move_cursor] byte_position {byte_position} not a char boundary of {text:?}"
        );
        let right_presses = text[..byte_position].chars().count();
        driver
            .send_raw_keystroke("home", &[])
            .await
            .unwrap_or_else(|e| panic!("[apply_move_cursor] home failed: {e:#}"));
        for _ in 0..right_presses {
            driver
                .send_raw_keystroke("right", &[])
                .await
                .unwrap_or_else(|e| panic!("[apply_move_cursor] right failed: {e:#}"));
        }
    }
}

/// Editor-mirror reads: caret from the driver's `HeadlessEditorMirror` (same
/// map the keystrokes advance), live text from the block's `MutableText` cell
/// (the pre-commit value, same source `E2ESut::editor_live_text` reads).
impl SutEditorMirrorRead for HeadlessFrontendComponent {
    fn editor_caret_byte(&self, block_id: &EntityUri) -> Result<Option<usize>, String> {
        self.driver().editor_cursor_byte(block_id)
    }

    fn editor_live_text(&self, block_id: &EntityUri) -> Result<String, String> {
        // Inc 4: the authority is the block's cell-free editor VM buffer owned
        // by the driver's `HeadlessEditorMirror` (the pre-commit value
        // keystrokes mutate, which after an own trailing-whitespace echo can
        // legitimately diverge from the SQL-trimmed `block.content`). Fall back
        // to the Loro MutableText for a focused-but-not-yet-opened editor (no
        // VM yet).
        if let Some(text) = self.driver_concrete().editor_live_text(block_id) {
            return Ok(text);
        }
        let reactive = self.reactive();
        let services: &dyn BuilderServices = reactive.as_ref();
        services
            .editable_text(block_id, "content")
            .map(|cell| cell.current())
            .map_err(|e| {
                format!("[editor_live_text] no editor VM and no MutableText for {block_id}: {e:#}")
            })
    }

    fn editor_slash_menu_labels(
        &self,
        block_id: &EntityUri,
    ) -> Result<Option<Vec<String>>, String> {
        Ok(self.driver_concrete().slash_menu_labels(block_id))
    }
}

/// `SutNavHistoryWrite` over the **production** `navigation.go_home` op
/// (SutHandle decomposition increment 2): drive `navigation.go_home(region)`
/// through the windowless `FrontendSession` (the same op the GPUI/CLI
/// leader-`h` chord dispatches — `set_focus(None)` + close the region's open
/// pins), then settle CDC to the focus-matview fixed point. The `NavigateHome`
/// transition's `apply_to_sut(&mut CapMap)` reaches this through the
/// `#[capmap_adapter]`-generated `impl SutNavHistoryWrite for CapMap`.
#[async_trait::async_trait(?Send)]
impl SutNavHistoryWrite for HeadlessFrontendComponent {
    async fn apply_navigate_home(&self, region: CapRegion) {
        use holon_api::EntityName;
        use holon_api::Value;
        let region_str = match region {
            CapRegion::Main | CapRegion::Single => "main",
            CapRegion::Sidebar => "left_sidebar",
        };
        let mut params = std::collections::HashMap::new();
        params.insert("region".to_string(), Value::String(region_str.to_string()));
        self.session()
            .execute_operation(&EntityName::new("navigation"), "go_home", params)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "[SutNavHistoryWrite::apply_navigate_home] \
                     navigation.go_home(region={region_str}) through the headless session failed: \
                     {e:#}"
                )
            });
        self.settle_focus_matviews().await;
    }

    async fn apply_set_home(&self, home: Option<&str>) {
        use holon_api::EntityName;
        use holon_api::Value;
        let panel = holon_api::EntityUri::block(crate::pbt::ref_caps::nav::MAIN_PANEL_ID);
        let mut params = std::collections::HashMap::new();
        params.insert("id".to_string(), Value::String(panel.to_string()));
        params.insert("field".to_string(), Value::String("home".to_string()));
        params.insert(
            "value".to_string(),
            home.map_or(Value::REMOVED, |raw| Value::String(raw.to_string())),
        );
        self.session()
            .execute_operation(&EntityName::new("block"), "set_field", params)
            .await
            .unwrap_or_else(|e| {
                panic!("[SutNavHistoryWrite::apply_set_home] block.set_field({panel}, home={home:?}) failed: {e:#}")
            });
        self.settle_projections("apply_set_home").await;
    }
}

/// `SutSqlProjection` over the headless engine's matviews/base tables. The
/// focus rows (`current_focus_rows` / `focus_roots_rows` /
/// `nav_history_open_rows`) read the live navigation matviews navigation wrote
/// to; the block rows mirror the sql_slice's projection (real
/// `block`/`block_raw` reads). Wired only into the navigation slice's CapMap
/// (not the general `register`), so existing frontend slices keep their current
/// selection.
#[async_trait::async_trait(?Send)]
impl SutSqlProjection for HeadlessFrontendComponent {
    async fn block_row(&self, id: &EntityUri) -> Option<Vec<String>> {
        let escaped = id.as_str().replace('\'', "''");
        let rows = self
            .sql_query(&format!("SELECT * FROM block WHERE id = '{escaped}'"))
            .await;
        rows.into_iter().next().map(Self::sorted_fields)
    }

    async fn all_block_ids(&self) -> BTreeSet<EntityUri> {
        self.sql_query("SELECT id FROM block_raw")
            .await
            .iter()
            .filter_map(|r| {
                Self::cell(r, "id").map(|s| {
                    EntityUri::parse(&s).expect("block id from SQL must be a valid EntityUri")
                })
            })
            .collect()
    }

    async fn sorted_children(&self, parent: &EntityUri) -> Vec<EntityUri> {
        let escaped = parent.as_str().replace('\'', "''");
        self.sql_query(&format!(
            "SELECT id FROM block_raw WHERE parent_id = '{escaped}' ORDER BY sort_key, id"
        ))
        .await
        .iter()
        .filter_map(|r| {
            Self::cell(r, "id")
                .map(|s| EntityUri::parse(&s).expect("block id from SQL must be a valid EntityUri"))
        })
        .collect()
    }

    /// No `SutSqlProjection`-tracked CDC watch-count surface here (the watch
    /// set is `SutWatch`' concern); honest `None`.
    async fn watch_row_count(&self, _: &str) -> Option<usize> {
        None
    }

    async fn block_raw_row(&self, id: &EntityUri) -> Option<Vec<String>> {
        let escaped = id.as_str().replace('\'', "''");
        let rows = self
            .sql_query(&format!("SELECT * FROM block_raw WHERE id = '{escaped}'"))
            .await;
        rows.into_iter().next().map(Self::sorted_fields)
    }

    async fn block_tag_block_ids(&self) -> BTreeSet<EntityUri> {
        self.sql_query("SELECT DISTINCT block_id FROM block_tags")
            .await
            .iter()
            .filter_map(|r| {
                Self::cell(r, "block_id").map(|s| {
                    EntityUri::parse(&s).expect("block_tags.block_id must be a valid EntityUri")
                })
            })
            .collect()
    }

    async fn block_task_state(&self, id: &EntityUri) -> Option<String> {
        let escaped = id.as_str().replace('\'', "''");
        let rows = self
            .sql_query(&format!(
                "SELECT json_extract(properties, '$.task_state') AS task_state FROM block_raw \
                 WHERE id = '{escaped}'"
            ))
            .await;
        rows.into_iter()
            .next()
            .and_then(|r| Self::cell(&r, "task_state"))
    }

    async fn block_content(&self, id: &EntityUri) -> Option<String> {
        let escaped = id.as_str().replace('\'', "''");
        let rows = self
            .sql_query(&format!(
                "SELECT content FROM block_raw WHERE id = '{escaped}'"
            ))
            .await;
        rows.into_iter()
            .next()
            .and_then(|r| Self::cell(&r, "content"))
    }

    async fn block_link_targets(&self, source: &EntityUri) -> Vec<(String, Option<EntityUri>)> {
        let escaped = source.as_str().replace('\'', "''");
        self.sql_query(&format!(
            "SELECT target, resolved_id FROM block_links WHERE source_block_id = '{escaped}'"
        ))
        .await
        .into_iter()
        .map(|r| {
            let target = Self::cell(&r, "target").unwrap_or_else(|| {
                panic!("block_links row for {source} has no `target` — the column is NOT NULL")
            });
            let resolved = Self::cell(&r, "resolved_id").map(|s| EntityUri::from_raw(&s));
            (target, resolved)
        })
        .collect()
    }
}

/// `SutAdviceMatview` over the live Turso projection — the SQL-level twin
/// `inv-advice-matview-matches-ref` reads this. Discovers the `advice_rule_%`
/// materialized views from `sqlite_master` (same `sql_query` plumbing every
/// other SUT SQL read uses) and reads each one's full row set. Pre-step-6 there
/// is no such matview, so this returns empty (observed-absent).
#[async_trait::async_trait(?Send)]
impl SutAdviceMatview for HeadlessFrontendComponent {
    async fn advice_matviews(&self) -> Vec<(String, Vec<(String, String, u32)>)> {
        let names: Vec<String> = self
            .sql_query("SELECT name FROM sqlite_master WHERE name LIKE 'advice_rule_%'")
            .await
            .iter()
            .filter_map(|r| Self::cell(r, "name"))
            .collect();
        let mut out = Vec::new();
        for name in names {
            // `name` came verbatim from sqlite_master, so it is a live
            // identifier; interpolating it is sound (no user-controlled string
            // reaches here).
            let rows = self
                .sql_query(&format!(
                    "SELECT anchor_id, lesson_id, shared_tag_count FROM {name}"
                ))
                .await
                .iter()
                .map(|r| {
                    let anchor = Self::cell(r, "anchor_id")
                        .expect("advice matview row must carry anchor_id");
                    let lesson = Self::cell(r, "lesson_id")
                        .expect("advice matview row must carry lesson_id");
                    let count = r
                        .get("shared_tag_count")
                        .and_then(|v| v.as_i64())
                        .expect("advice matview row must carry integer shared_tag_count")
                        as u32;
                    (anchor, lesson, count)
                })
                .collect();
            out.push((name, rows));
        }
        out
    }
}

/// `SutMatviews` over the live Turso projection — the differential teeth for
/// `inv-matview-consistent-with-recompute`. Enumerates every
/// `CREATE MATERIALIZED VIEW` from `sqlite_master` (same `sql_query` plumbing
/// every other SUT SQL read uses), reads each matview's contents AND
/// re-executes its defining SELECT, and returns both as canonically-sorted
/// multisets. Inc-0 recon pinned the contract: all views are materialized, no
/// `rowid`/`_rowid` column is injected, every defining SELECT direct-executes
/// cleanly — so a direct-exec error is UNEXPECTED and fail-louds via
/// `sql_query`. Views whose stored SELECT still carries a `?`/`$` placeholder
/// (context-param, Inc 4) are skipped WITH DISCLOSURE, never faked.
#[async_trait::async_trait(?Send)]
impl SutMatviews for HeadlessFrontendComponent {
    async fn matview_recompute_snapshot(
        &self,
    ) -> Vec<(String, Vec<Vec<String>>, Vec<Vec<String>>)> {
        let views = self
            .sql_query("SELECT name, sql FROM sqlite_master WHERE type='view'")
            .await;
        // RED-vector-B fault seam (composed keystone proof, plan §3 option 1).
        // DEFAULT OFF: unless `HOLON_PBT_MATVIEW_STALE=<view>` is set this is a
        // no-op with zero prod/test impact. When set, it serves a PERSISTENTLY
        // stale snapshot of the named view: a ghost row is injected into the
        // matview side that the recompute (fresh defining SELECT) never
        // produces — modeling the IVM antijoin/consolidation "ghost row"
        // drift the invariant exists to catch. Every re-snapshot within the
        // body's 5s bounded-wait re-applies it, so the divergence never
        // stabilizes and the invariant Fails END-TO-END naming the view. The
        // CDC-apply path lives inside the vendored Turso IVM engine (only
        // `subscribe_cdc` is exposed here) and `turso_seams.rs` is app-level
        // reader plumbing unrelated to matview maintenance, so a real per-view
        // CDC skip is a deep engine change; the sanctioned "serve a stale
        // snapshot" seam at this read layer is the smallest honest analogue.
        let stale_view = std::env::var("HOLON_PBT_MATVIEW_STALE").ok();
        let mut stale_view_hit = false;
        let mut out = Vec::new();
        for row in &views {
            let name = Self::cell(row, "name").expect("sqlite_master view row must carry a name");
            let sql =
                Self::cell(row, "sql").expect("sqlite_master view row must carry defining sql");
            // Keep only materialized views; drop plain `CREATE VIEW`.
            if !sql
                .trim_start()
                .to_uppercase()
                .starts_with("CREATE MATERIALIZED VIEW")
            {
                continue;
            }
            // Strip the `CREATE MATERIALIZED VIEW <name> AS ` prefix via the
            // first case-insensitive ` AS ` — fail loud if the DDL shape is
            // unexpected.
            let as_at = sql
                .to_lowercase()
                .find(" as ")
                .expect("materialized view DDL must contain ' AS '");
            let select_sql = sql[as_at + 4..].to_string();
            // Context-param / placeholder views are out of scope for Inc 1:
            // skip WITH DISCLOSURE rather than mis-recompute (plan §1).
            if has_bind_placeholder(&select_sql) {
                eprintln!(
                    "[inv-matview-consistent-with-recompute] SKIP view {name}: \
                     defining SELECT carries a ?/$ placeholder (context-param, Inc 4)"
                );
                continue;
            }
            let mut matview_rows =
                Self::canonicalize_rows(self.sql_query(&format!("SELECT * FROM {name}")).await);
            let recompute_rows = Self::canonicalize_rows(self.sql_query(&select_sql).await);
            if stale_view.as_deref() == Some(name.as_str()) {
                stale_view_hit = true;
                matview_rows.push(vec![
                    "__holon_pbt_matview_stale__=\"ghost row (recompute never produces this)\""
                        .to_string(),
                ]);
                matview_rows.sort();
            }
            out.push((name, matview_rows, recompute_rows));
        }
        // Fail loud if the seam was armed but never fired — a typo'd view name
        // would otherwise silently leave the keystone GREEN and masquerade as
        // "the invariant cannot go red", the exact false victory the
        // pbt-model-first-red-green LAW forbids.
        if let Some(v) = stale_view.as_deref() {
            assert!(
                stale_view_hit,
                "HOLON_PBT_MATVIEW_STALE={v:?} named no MATERIALIZED view in \
                 sqlite_master (enumerated: {:?}) — arm it with a real view name",
                out.iter().map(|(n, ..)| n.as_str()).collect::<Vec<_>>()
            );
        }
        out
    }
}

/// Registered with `SutReadModel`: the Loro projection that publishes the read
/// model is the one that feeds the view engine.
#[async_trait::async_trait(?Send)]
impl SutEngineViews for HeadlessFrontendComponent {
    async fn engine_views(&self) -> holon_pbt_core::capabilities::EngineViewsObservation {
        let engine = self
            .injector()
            .try_resolve::<holon_views::engine::ViewEngine>()
            .expect("this component booted with Loro on, so its projection feeds a view engine");
        let store = self
            .loro_doc_store()
            .expect("this component booted with Loro on, so it has a Loro doc store");
        let mut blocks = Vec::new();
        for scope in [holon_loro::DocScope::Global, holon_loro::DocScope::Layout] {
            let doc = store
                .get_doc(scope)
                .await
                .unwrap_or_else(|e| panic!("the {scope:?} Loro doc: {e}"));
            let snapshot = doc
                .with_read(|doc| Ok(holon_loro::snapshot_blocks_from_doc(doc)))
                .unwrap_or_else(|e| panic!("reading the {scope:?} Loro doc: {e}"));
            blocks.extend(snapshot.into_values());
        }
        let focus_roots: Vec<_> = self
            .sql_query("SELECT history_id, region, root_id FROM focus_roots")
            .await
            .iter()
            .map(|row| {
                holon_loro_wiring::focus_roots_feed::focus_root(row)
                    .unwrap_or_else(|e| panic!("a focus_roots row: {e}"))
            })
            .collect();
        let authority = crate::pbt::engine_views::recompute(&blocks, &focus_roots)
            .expect("every block in a Loro doc encodes as a view row");
        holon_pbt_core::capabilities::EngineViewsObservation {
            engine: crate::pbt::engine_views::FoldedViews::subscribe(&engine)
                .map(|folded| crate::pbt::engine_views::view_rows(&folded.states))
                .map_err(|e| e.to_string()),
            authority: crate::pbt::engine_views::view_rows(&authority),
        }
    }
}

/// `SutReadModel` — the three-way read for
/// `inv-view-model-matches-store-at-quiescence` (D172.a). Reads all three
/// statements of the block set that the CRDT write path produces: the read
/// model published at the Loro commit, the projection's private diff base
/// `live`, and the SQL index. `None` when no Loro projection is wired (SqlOnly
/// slices), so the body deselects honestly instead of comparing empties.
#[async_trait::async_trait(?Send)]
impl SutReadModel for HeadlessFrontendComponent {
    async fn read_model_triple(&self) -> holon_pbt_core::capabilities::ReadModelObservation {
        // Unconditional: `register_non_gesture` only hands out `SutReadModel`
        // when this resolves, so an absent projection here is a wiring bug, not
        // a slice without one.
        let projection = self.resolve_read_model_projection();

        let mut model: Vec<Vec<String>> = projection
            .read_model()
            .blocks()
            .read()
            .values()
            .map(|s| snapshot_row(s))
            .collect();

        // RED-vector fault seam, mirroring `HOLON_PBT_MATVIEW_STALE`. DEFAULT
        // OFF: unset, this is a no-op with zero prod/test impact. Armed, it
        // withholds rows from the read model on EVERY read, so the divergence
        // never stabilizes inside the body's bounded wait and the invariant
        // fails end-to-end naming the rows.
        //
        // `all` is the deliberately STATELESS STRAWMAN — a read model that
        // publishes nothing. An oracle that passes against it is vacuous, so
        // this is the value the red-for-the-right-reason log is taken with.
        // `one` withholds a single (lexicographically first) row: block ids
        // are minted at run time, so unlike the matview seam's static view
        // names there is nothing stable to name. A literal `block:…` id still
        // works for a targeted repro.
        if let Ok(arm) = std::env::var("HOLON_PBT_VIEWMODEL_STALE") {
            let before = model.len();
            model.sort();
            match arm.as_str() {
                "all" => model.clear(),
                "one" => {
                    model.remove(0);
                }
                id => model.retain(|row| row.first().map(String::as_str) != Some(id)),
            }
            assert!(
                model.len() < before,
                "HOLON_PBT_VIEWMODEL_STALE={arm:?} withheld nothing from a read model of \
                 {before} rows — arm it with `all`, `one`, or a real block id"
            );
        }

        let mut live: Vec<Vec<String>> = projection
            .live_snapshot()
            .values()
            .map(snapshot_row)
            .collect();

        // A share's rows are written by that share's own projection from its
        // own doc, never through the global projection this read model is
        // published by — the read model does not carry shared content yet
        // (Overlay proposal §5: one stitching emitter feeding both is the
        // target). Judging them here would compare two writers' outputs;
        // `inv-share-mount-carries-page-identity` judges them instead.
        let mut sql: Vec<Vec<String>> = self
            .sql_query(
                "SELECT id, parent_id, sort_key, content FROM block_raw WHERE \
                 json_extract(properties, '$.\"shared-tree-id\"') IS NULL",
            )
            .await
            .iter()
            .filter(|r| {
                // The self-parented FK sentinel is a schema row, not a block;
                // Loro never holds it, so comparing it would fail every run.
                Self::cell(r, "id").is_some_and(|id| id.starts_with("block:"))
            })
            .filter_map(|r| {
                Some(read_model_row(
                    &Self::cell(r, "id")?,
                    &Self::cell(r, "parent_id")?,
                    &Self::cell(r, "sort_key")?,
                    &Self::cell(r, "content").unwrap_or_default(),
                ))
            })
            .collect();

        model.sort();
        live.sort();
        sql.sort();

        // DIAGNOSTICS for every SQL row the diff base lacks — never a
        // filter. Asking the LORO TREE (live / tombstoned / never) is what
        // separates "the authority never knew this block" from "the
        // authority deleted it and the index kept the row", and the armed
        // flag says whether the DELETE pass was even running. A red then
        // arrives with its cause attached.
        let live_ids: std::collections::HashSet<&String> =
            live.iter().filter_map(|r| r.first()).collect();
        let registry = self
            .injector()
            .try_resolve::<holon_loro::block_cell_registry::BlockCellRegistry>()
            .expect(
                "this component booted with Loro on, so a BlockCellRegistry must be wired — \
                 without it a disagreement cannot be attributed",
            );
        let armed = projection.is_armed();
        let mut sql_only_diagnostics = Vec::new();
        for row in &sql {
            let Some(id) = row.first() else { continue };
            if live_ids.contains(id) {
                continue;
            }
            // ALLOW(entity_uri_from_raw): a `block_raw.id` SQL row value
            let uri = EntityUri::from_raw(id);
            let state = registry
                .loro_node_state(&uri)
                .await
                .unwrap_or_else(|e| panic!("loro_node_state({id}): {e:#}"));
            sql_only_diagnostics.push(format!(
                "{id}: loro_node={state:?} projection_armed={armed}"
            ));
        }
        sql_only_diagnostics.sort();

        holon_pbt_core::capabilities::ReadModelObservation {
            model,
            live,
            sql,
            sql_only_diagnostics,
        }
    }
}

impl HeadlessFrontendComponent {
    /// Whether this component publishes a read model — the BOOT decision,
    /// knowable at registration time.
    ///
    /// Registration runs moments after the boot, before the projection is
    /// resolvable from the injector, so asking the injector there deselects
    /// the invariant on exactly the arms that do have a read model. The boot
    /// flag has no such race.
    pub(crate) fn publishes_a_read_model(&self) -> bool {
        self.boot_params.loro_enabled
    }

    /// The Loro projection that publishes the read model. Reached only from
    /// the `SutReadModel` body, i.e. only where registration already decided
    /// this component has one — so an unresolvable projection is a wiring bug
    /// and fails loudly rather than reporting "nothing to compare".
    pub(crate) fn resolve_read_model_projection(
        &self,
    ) -> Arc<holon_loro::loro_sync_controller::LoroProjection> {
        self.injector()
            .try_resolve::<holon_loro::loro_sync_controller::LoroProjection>()
            .expect(
                "this component booted with Loro on, so a LoroProjection must be wired — without \
                 it the read model has no producer",
            )
    }
}

/// The canonical row shape all three layers reduce to. One constructor so the
/// three readers cannot disagree about field order.
fn read_model_row(id: &str, parent_id: &str, sort_key: &str, content: &str) -> Vec<String> {
    vec![
        id.to_string(),
        parent_id.to_string(),
        sort_key.to_string(),
        content.to_string(),
    ]
}

/// A Loro-side `SnapshotBlock` as a comparison row.
///
/// `content` goes through the store's OWN canonicalization
/// (`holon_api::content_canonical`, the single definition the SQL write path
/// and the editor's echo rule also call). The store trims trailing whitespace
/// — and the first line of a text block — when it writes, so the authority and
/// the index legitimately differ by exactly that transform. Comparing the raw
/// strings would make every block with trailing whitespace a permanent false
/// divergence; hard-coding a trim here instead of calling the shared function
/// would let the two drift. Anything the store does NOT canonicalize away is
/// still a real divergence and still fails.
fn snapshot_row(s: &holon_api::block::SnapshotBlock) -> Vec<String> {
    let is_source = s.block.content_type == holon_api::ContentType::Source;
    read_model_row(
        &s.block.id.to_string(),
        &s.block.parent_id.to_string(),
        &s.sort_key,
        &holon_api::content_canonical::canonicalize_stored_content(&s.block.content, is_source),
    )
}

/// `SutFocus` over the live Turso navigation projection — the real
/// teeth for `inv-navigation-focus` / `inv-focus-roots`. Split off
/// `SutSqlProjection` (C-5, 2026-07-02) so a storage-only slice that drives no
/// navigation does not register it and those invariants deselect honestly
/// there.
#[async_trait::async_trait(?Send)]
impl SutFocus for HeadlessFrontendComponent {
    async fn current_focus_rows(&self) -> Vec<(String, Option<String>)> {
        self.sql_query("SELECT region, block_id FROM current_focus")
            .await
            .iter()
            .filter_map(|r| {
                Self::cell(r, "region").map(|region| (region, Self::cell(r, "block_id")))
            })
            .collect()
    }

    async fn focus_roots_rows(&self) -> Vec<(String, String)> {
        self.sql_query("SELECT region, root_id FROM focus_roots")
            .await
            .iter()
            .filter_map(|r| {
                let region = Self::cell(r, "region")?;
                let root_id = Self::cell(r, "root_id")?;
                Some((region, root_id))
            })
            .collect()
    }

    async fn nav_history_open_rows(&self) -> Vec<(String, String)> {
        self.sql_query(
            "SELECT region, block_id FROM navigation_history WHERE closed_at IS NULL AND block_id \
             IS NOT NULL",
        )
        .await
        .iter()
        .map(|r| {
            // Fail loud: the SELECT already filters `block_id IS NOT NULL`, so a
            // missing cell here is a schema/decode defect, not data. Dropping
            // such a row (the previous `filter_map`) silently shrank the
            // reference-integrity oracles that read this surface
            // (`inv-focus-roots`, `inv-undo-redo-reference-heal`) — a swallowed
            // error that makes them pass by seeing less.
            let region = Self::cell(r, "region").unwrap_or_else(|| {
                panic!("navigation_history row has no `region` cell: {r:?}")
            });
            let block_id = Self::cell(r, "block_id").unwrap_or_else(|| {
                panic!("navigation_history row has no `block_id` cell (the SELECT filters IS NOT NULL): {r:?}")
            });
            (region, block_id)
        })
        .collect()
    }
}

/// `SutWatchRegister` over the **production** reactive watch surface (SutHandle
/// decomposition INC 3) — the write cap the decomposed `SetupWatch` transition
/// binds. Shares the `register_watch_compiled` core with the
/// `register_query_watch` test helper, so a composed `CapMap` registers a watch
/// through the SAME `ReactiveEngine::watch_query_live` path the existing B5
/// teeth already prove deliver headlessly. The transition compiles `TestQuery →
/// (source, lang)` at the boundary; this takes the compiled form.
#[async_trait::async_trait(?Send)]
impl SutWatchRegister for HeadlessFrontendComponent {
    async fn register_watch(&self, query_id: &str, source: &str, lang: QueryLanguage) {
        self.register_watch_compiled(query_id, source.to_string(), lang);
    }

    async fn unregister_watch(&self, query_id: &str) {
        // Drop the tracked watch entry; dropping its `WatchGuard` releases
        // the underlying query watcher when this was the last consumer.
        self.watches
            .lock()
            .expect("watches lock")
            .retain(|(id, _, _)| id != query_id);
    }
}

/// `SutViewControl` (the `SwitchView` transition): set the active view name.
/// Faithful port of `E2ESut`/`TestEnvironment::switch_view` — a pure
/// interior-mut write the `SutViewSelection::current_view` oracle reads back.
#[async_trait::async_trait(?Send)]
impl SutViewControl for HeadlessFrontendComponent {
    async fn switch_view(&self, view_name: &str) {
        *self.current_view.lock().expect("current_view lock") = view_name.to_string();
    }
}

/// `SutMcpEmit` (the `EmitMcpData` transition): emit the current state over the
/// MCP integration. The windowless headless stack has no `PbtMcpIntegration`
/// attached (just as `E2ESut::emit_mcp_data` is a no-op when its `pbt_mcp` slot
/// is empty), so this is a faithful no-op — no invariant observes an MCP
/// emission on this path.
#[async_trait::async_trait(?Send)]
impl SutMcpEmit for HeadlessFrontendComponent {
    async fn emit_mcp_data(&self) {
        tracing::trace!("[apply] EmitMcpData (headless frontend slice: no MCP integration, no-op)");
    }
}

/// `SutEntityTypeRegister` (the `RegisterEntityScheme` transition): mint an
/// entity type at runtime by CALLING the `create_entity_type` MCP tool over a
/// real rmcp transport, against a server sharing THIS component's engine and
/// `TypeRegistry` — the same container the link classifier reads.
///
/// The server is built per call rather than kept: it holds no state of its own
/// (engine, registry and debug services are all shared `Arc`s), so a fresh one
/// is the same server an integration would reconnect to.
#[async_trait::async_trait(?Send)]
impl SutEntityTypeRegister for HeadlessFrontendComponent {
    async fn register_entity_type(&self, entity_name: &str) {
        self.call_mcp_tool(
            "create_entity_type",
            serde_json::json!({
                "type_definition": {
                    "name": entity_name,
                    "fields": [
                        { "name": "id", "sql_type": "TEXT", "primary_key": true },
                        { "name": "title", "sql_type": "TEXT", "nullable": true },
                    ],
                }
            }),
        )
        .await;
    }
}

/// `SutRebuildViews` (the `RebuildViews` transition): `*::rebuild_views`
/// through the MCP `execute_operation` tool.
#[async_trait::async_trait(?Send)]
impl SutRebuildViews for HeadlessFrontendComponent {
    async fn rebuild_views(&self) {
        self.call_mcp_tool(
            "execute_operation",
            serde_json::json!({ "entity_name": "*", "operation": "rebuild_views", "params": {} }),
        )
        .await;
    }
}

impl HeadlessFrontendComponent {
    /// Call one MCP tool over a real rmcp transport, against a server sharing
    /// THIS component's engine and `TypeRegistry`, and panic on any error.
    async fn call_mcp_tool(&self, tool: &str, arguments: serde_json::Value) {
        let result = self
            .call_mcp_tool_outcome(tool, arguments.clone())
            .await
            .unwrap_or_else(|e| panic!("{tool}({arguments}) failed over MCP: {e}"));
        assert!(
            result.is_error != Some(true),
            "{tool}({arguments}) reported a tool error: {:?}",
            result.content
        );
    }

    /// Call one MCP tool that must fail with a protocol error, and return
    /// that error's message.
    pub(crate) async fn call_mcp_tool_expecting_error(
        &self,
        tool: &str,
        arguments: serde_json::Value,
    ) -> Result<String, String> {
        match self.call_mcp_tool_outcome(tool, arguments.clone()).await {
            Ok(result) => Err(format!(
                "{tool}({arguments}) was ACCEPTED over MCP (is_error {:?}): {:?}",
                result.is_error, result.content
            )),
            Err(rmcp::ServiceError::McpError(e)) => Ok(e.message.to_string()),
            Err(e) => panic!("{tool}({arguments}) failed over MCP outside the tool: {e}"),
        }
    }

    /// The server is built per call rather than kept: it holds no state of its
    /// own (engine, registry and debug services are all shared `Arc`s), so a
    /// fresh one is the same server an integration would reconnect to.
    pub(crate) async fn call_mcp_tool_outcome(
        &self,
        tool: &str,
        arguments: serde_json::Value,
    ) -> Result<rmcp::model::CallToolResult, rmcp::ServiceError> {
        use rmcp::ServiceExt;

        let server = holon_mcp::server::HolonMcpServer::with_type_registry(
            Some(self.engine()),
            Some(self.type_registry().await),
            self.mcp_debug_services(),
            None,
        );
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        // Both sides handshake concurrently — `serve` blocks until the peer's
        // `initialize` arrives.
        let (server_running, client_running) = tokio::try_join!(
            async {
                server
                    .serve(server_transport)
                    .await
                    .map_err(anyhow::Error::from)
            },
            async { ().serve(client_transport).await.map_err(anyhow::Error::from) },
        )
        .unwrap_or_else(|e| panic!("in-process MCP handshake for {tool}: {e}"));
        let outcome = client_running
            .peer()
            .call_tool(rmcp::model::CallToolRequestParam {
                name: tool.to_string().into(),
                arguments: arguments.as_object().cloned(),
            })
            .await;
        client_running
            .cancel()
            .await
            .expect("MCP client loop shuts down");
        server_running
            .cancel()
            .await
            .expect("MCP server loop shuts down");
        outcome
    }
}

/// Await `write`, and exit the process with 101 when it has not returned
/// within 60 s: a stored parent cycle spins the Turso actor inside COMMIT, so
/// the write that stored it never returns.
async fn within_cycle_watchdog<T>(what: String, write: impl std::future::Future<Output = T>) -> T {
    let (done, watched) = std::sync::mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            watched.recv_timeout(std::time::Duration::from_secs(60))
        {
            eprintln!(
                "[cycle watchdog] {what} did not return within 60s: the store accepted a parent \
                 cycle and the Turso IVM commit is spinning."
            );
            std::process::exit(101);
        }
    });
    let outcome = write.await;
    done.send(())
        .expect("watchdog thread is alive until it hears from us");
    watchdog.join().expect("watchdog thread panicked");
    outcome
}

/// `SutClockAdvance` (the `AdvanceDay` transition, ADR 0024 §6): advance the
/// injected fake clock and re-run the scheduler's OWN reconcile so a
/// day-rollover CDC re-fires the journal rule — the prod-faithful path (WP1),
/// never a raw `clock`-relation UPDATE. `days == 0` re-ticks the same day
/// (idempotence probe: `reconcile_clock` sees `Unchanged`, no CDC, no re-fire).
/// Hosted only on a clock-injected boot; a `None`-clock component would fail
/// loud rather than silently no-op.
#[async_trait::async_trait(?Send)]
impl SutClockAdvance for HeadlessFrontendComponent {
    async fn advance_clock_days(&self, days: i64) -> String {
        let clock = self
            .boot_params
            .clock
            .as_ref()
            .expect("SutClockAdvance requires an injected TestClock (new_with_clock boot)");
        const MS_PER_DAY: i64 = 86_400_000;
        clock.advance(days * MS_PER_DAY);
        holon::sync::clock_scheduler::reconcile_clock(self.engine().db_handle(), clock.as_ref())
            .await
            .expect("reconcile_clock after advancing the injected clock");
        // The journal auto-create action fires REACTIVELY off the
        // clock-relation CDC (action_watcher → `block.create`), so the new
        // day-block lands AFTER `reconcile_clock` returns. Settle the
        // projections here, so (a) the block exists before this tick's
        // invariants read it, and (b) the per-tick `converge_projections` that
        // follows (which waits on the org-writeback idle signal) actually
        // MATERIALIZES the new journal's `Journals/{date}.org` file — otherwise
        // a rollover as the LAST transition races the writeback and
        // `inv-every-page-has-its-own-file` reads a still-fileless page. A
        // same-day re-tick (`days == 0`) is a no-op create, so this returns
        // immediately.
        self.settle_projections("advance_clock_days").await;
        holon_api::CalendarDate::from_clock(clock.as_ref()).ymd()
    }
}

/// `SutHistory` (C2 provenance oracle read cap): read the `block_history`
/// relation this component's engine records into. Backs the phantom-history
/// subset check (`history_block_ids`) and the missed-history op-group floor
/// (`history_op_group_count`).
#[async_trait::async_trait(?Send)]
impl SutHistory for HeadlessFrontendComponent {
    async fn history_block_ids(&self) -> BTreeSet<EntityUri> {
        self.sql_query("SELECT DISTINCT block_id FROM block_history")
            .await
            .iter()
            .map(
                |row| match row.get("block_id").and_then(|v| v.as_string()) {
                    Some(s) => EntityUri::from_raw(s),
                    None => panic!("block_history.block_id: expected TEXT, got {row:?}"),
                },
            )
            .collect()
    }

    async fn history_op_group_count(&self) -> usize {
        let rows = self
            .sql_query("SELECT COUNT(DISTINCT op_group) AS n FROM block_history")
            .await;
        match rows.first().and_then(|r| r.get("n")) {
            Some(holon_api::Value::Integer(i)) => *i as usize,
            other => panic!("count(distinct op_group): expected INTEGER, got {other:?}"),
        }
    }
}

fn assert_history_step(
    label: &str,
    result: &anyhow::Result<holon_api::UndoOutcome>,
    refused: bool,
) {
    static REFUSED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let as_expected = match result {
        Ok(holon_api::UndoOutcome::Applied) => !refused,
        Ok(holon_api::UndoOutcome::StaleDropped { reason }) => {
            refused && reason.starts_with("state changed under undo: ")
        }
        _ => false,
    };
    assert!(
        as_expected,
        "{label} failed: {result:?} (the model expects a refusal: {refused})"
    );
    if refused {
        let count = REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        eprintln!("[reach] refused-history-step: {count} in this run, now {label}");
    }
}

/// `SutHistoryWrite` (the `UndoLastMutation` / `Redo` transitions): undo/redo
/// the last committed mutation through the production `BackendEngine` undo
/// stack.
#[async_trait::async_trait(?Send)]
impl SutHistoryWrite for HeadlessFrontendComponent {
    async fn undo_last_mutation(&self, refused: bool) {
        tracing::trace!("[apply] UndoLastMutation");
        let result = self.engine().undo().await;
        assert_history_step("undo", &result, refused);
    }

    async fn redo(&self, refused: bool) {
        tracing::trace!("[apply] Redo");
        let result = self.engine().redo().await;
        assert_history_step("redo", &result, refused);
    }
}

/// `SutNavHistoryDrive` (the
/// `NavigateBack`/`NavigateForward`/`PinBlock`/`UnpinBlock` transitions) over
/// the **production** navigation provider ops, dispatched through
/// the windowless `FrontendSession` — the same `execute_operation("navigation",
/// …)` path `SutFocusWrite` (focus) and `SutNavHistoryWrite` (go_home) already
/// drive. `E2ESut` reaches these ops via the GPUI driver's `synthetic_dispatch`
/// / leader-chords; headlessly there is no driver, but every op (`go_back`,
/// `go_forward`, `focus_pin`, `close`) is a `navigation` provider op
/// (`holon/src/navigation/provider.rs`), so the session dispatches them
/// directly. Note: this realizes the *drive* path (op reachable + applied);
/// whether the headless reactive engine mirrors back/forward history
/// *semantics* into the nav matviews to oracle parity is a Phase-B concern,
/// probed separately.
#[async_trait::async_trait(?Send)]
impl SutNavHistoryDrive for HeadlessFrontendComponent {
    async fn navigate_back(&self, region: holon_api::Region) {
        self.dispatch_navigation("go_back", region, None, None)
            .await;
    }

    async fn navigate_forward(&self, region: holon_api::Region) {
        self.dispatch_navigation("go_forward", region, None, None)
            .await;
    }

    /// Shift+click on the block's bullet — the production gesture, not a
    /// synthetic `focus_pin` dispatch. The bullet's `selectable` declares
    /// `shift_action: focus_pin(#{region: ..., block_id: col("id")})`
    /// (`assets/default/types/block_profile.yaml`), so the destination region
    /// and the block id both come from the rendered template; `region` here is
    /// only the destination the transition predicts, asserted against the one
    /// the shipped bullet can produce.
    ///
    /// This is the only keystone path that exercises a modifier-carrying click
    /// end to end: YAML `shift_action` → `is_template_arg` → `selectable`
    /// wiring → modifier-keyed intent lookup → dispatch → `focus_roots`.
    async fn pin_block(&self, region: holon_api::Region, block_id: &holon_api::EntityUri) {
        assert_eq!(
            region,
            holon_api::Region::RightSidebar,
            "the block bullet's shift_action pins into the right sidebar only"
        );
        // Resolve the oracle id → SUT-real id: the production `PinBlock`
        // generator draws its target from the oracle's editable descendants,
        // which after a `SplitBlock` include the synthetic `block::split-N`.
        // Clicking a synthetic id would pin a GHOST (the matview's
        // `focus_roots` would then hold the synthetic while the resolved oracle
        // holds the real id → divergence).
        let resolved = self.resolve_id(block_id);
        self.driver_concrete()
            .click_entity_with_modifiers(
                &resolved,
                holon_api::Region::Main.as_str(),
                holon_api::ClickModifiers::shift(),
            )
            .await
            .unwrap_or_else(|e| {
                panic!("[PinBlock] shift+click on the {resolved} bullet failed: {e:#}")
            });
        // Loud POSTcondition, read from the rows the settle already fetched so
        // it costs no budgeted read. A shift+click on a bullet the Main panel
        // never rendered binds no intent and degrades to a bare focus — GPUI
        // does the same, so the driver is right to allow it, but for a drive
        // path it means the pin silently did not happen. Asserting here names
        // that at the click instead of leaving an empty `focus_roots` to look
        // like a broken matview.
        let roots = self.settle_focus_matviews().await;
        let pinned = roots.iter().any(|r| {
            r.get("root_id").and_then(|v| v.as_string()) == Some(resolved.as_str())
                && r.get("region").and_then(|v| v.as_string()) == Some("right_sidebar")
        });
        assert!(
            pinned,
            "[PinBlock] shift+click on {resolved} did not pin it into the right sidebar — \
             focus_roots holds {roots:?}. The bullet bound no shift-intent and the click \
             degraded to a bare focus; {resolved} is most likely not a descendant of \
             focus_roots(main), so the Main panel never rendered its bullet.\n  MISS REASON: {}",
            self.main_click_miss_reason(&resolved, holon_api::ClickModifiers::shift()),
        );
    }

    /// Cmd/ctrl+click a left-sidebar row — the production open-in-tab gesture.
    /// Nothing about `open_tab` is hardcoded here: the op name, its region and
    /// its block id come from the sidebar `item_template`'s `cmd_action` /
    /// `ctrl_action`.
    async fn open_tab_via_modifier_click(&self, block_id: &holon_api::EntityUri, use_ctrl: bool) {
        let modifiers = if use_ctrl {
            holon_api::ClickModifiers::ctrl()
        } else {
            holon_api::ClickModifiers::cmd()
        };
        let resolved = self.resolve_id(block_id);
        self.await_sidebar_intent(&resolved, modifiers).await;
        self.driver_concrete()
            .click_entity_with_modifiers(
                &resolved,
                holon_api::Region::LeftSidebar.as_str(),
                modifiers,
            )
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "[OpenTabViaModifierClick] {modifiers:?} click on sidebar row {resolved} \
                     failed: {e:#}"
                )
            });
        self.settle_focus_matviews().await;
    }

    async fn unpin_block(&self, history_id: i64) {
        // `close` takes only `history_id` (no region — provider handles it
        // before region extraction). Pass `Main` as a placeholder; it is
        // ignored.
        self.dispatch_navigation("close", holon_api::Region::Main, None, Some(history_id))
            .await;
    }
}

/// `SutMutate` over the headless engine. Only `toggle_state` does real work —
/// and FAITHFULLY: it dispatches the production `block`/`cycle_task_state` op
/// (the one Cmd+Enter / the `state_toggle` widget fires) `click_count` times,
/// computed from the current `task_state` exactly like E2ESut's
/// `apply_toggle_state_to_sut`. This
/// drives `LoroBlockOperations::cycle_task_state` → the Loro authority doc →
/// the `block_raw` projection, rather than a `set_field` shortcut that bypasses
/// the real cycle. Combined with the read-doc unification (`compose_sut` builds
/// the Loro read cap over the frontend's authority doc),
/// `inv-task-state-storage-coherence` and `inv-blocks-match-ref` stay in
/// lockstep with `ToggleState::apply_to_ref`. `apply_mutation`/
/// `bulk_external_add` are faithful `&self` no-ops, EXACTLY as on
/// `E2ESut`: their real, `ref_state`-dependent dispatch lives in the
/// `block_tree_post_action` seam, which the composed harness does not yet
/// rebuild — so those transitions stay out of the composed alphabet (driving
/// them would diverge), while `ToggleState` drives faithfully.
impl HeadlessFrontendComponent {
    /// Shared `ToggleState` click-count math: how many `state_toggle` clicks
    /// advance the cycle from the pre-mutation state to `new_state`. Read
    /// `current` from the settled projection (== the Loro doc at a settled
    /// point). Fail loud on a no-op toggle (the generator excludes them).
    async fn toggle_click_count(&self, id: &EntityUri, new_state: CycleTarget) -> u8 {
        let current = self.block_task_state(id).await.unwrap_or_default();
        let click_count = cycle_click_count(&current, new_state);
        assert!(
            click_count > 0,
            "[toggle_state] click_count=0 ({current:?} == {new_state:?}) — the generator should \
             exclude no-op toggles"
        );
        click_count
    }

    /// `ToggleState` driven through an explicit `driver` (§8.12 C-3 mechanism
    /// 2). CLICK the `state_toggle` widget `click_count` times — the
    /// faithful user gesture the generic `apply_toggle_state_to_sut` runs —
    /// so the windowed sibling drives the real window `state_toggle` while
    /// headless keeps the direct-dispatch path below. Each click's bound
    /// `cycle_task_state` reads the current state off the Loro backend and
    /// advances by one, so the up-front `click_count` is stable across the
    /// loop.
    pub(crate) async fn toggle_state_via(
        &self,
        driver: &dyn UserDriver,
        block_id: &EntityUri,
        new_state: CycleTarget,
    ) {
        let id = self.resolve_id(block_id);
        let click_count = self.toggle_click_count(&id, new_state).await;
        let mut current = self.block_task_state(&id).await.unwrap_or_default();
        for n in 0..click_count {
            // Click the `state_toggle` GLYPH (not a plain row click, which
            // would just focus): `cycle_state_toggle` targets the widget's own
            // `set_field` cycle dispatch — geometry hit-test on a window
            // driver, resolved-tree intent on the headless driver, the
            // `cycle_task_state` chord on the TUI.
            let verb = driver
                .cycle_state_toggle(&id, "main")
                .await
                .unwrap_or_else(|e| {
                    panic!("[toggle_state] click #{} failed for {id}: {e:#}", n + 1)
                });
            self.await_toggle_landed(driver, &id, &mut current, n, verb)
                .await;
        }
    }

    /// Wait until the projection shows the click above landed, re-issuing the
    /// verb while it does not — and only where [`StateToggleVerb`] permits it.
    /// The generator excludes no-op toggles, so every landed click changes
    /// `task_state`.
    async fn await_toggle_landed(
        &self,
        driver: &dyn UserDriver,
        id: &EntityUri,
        current: &mut String,
        n: u8,
        verb: StateToggleVerb,
    ) {
        let overall = tokio::time::Instant::now() + soak_deadline(Duration::from_secs(10));
        loop {
            let attempt_deadline =
                (tokio::time::Instant::now() + Duration::from_millis(500)).min(overall);
            let mut wake = self.store_wake();
            while tokio::time::Instant::now() < attempt_deadline {
                let woken = wake();
                let now_state = self.block_task_state(id).await.unwrap_or_default();
                if now_state != *current {
                    *current = now_state;
                    return;
                }
                // The end of an attempt window is a re-click, not a failure.
                let _ = tokio::time::timeout_at(attempt_deadline, woken).await;
            }
            assert!(
                tokio::time::Instant::now() < overall,
                "[toggle_state] click #{} never landed for {id} (task_state still {current:?} \
                 after 10s)",
                n + 1
            );
            match verb {
                StateToggleVerb::Idempotent => {
                    driver
                        .cycle_state_toggle(id, "main")
                        .await
                        .unwrap_or_else(|e| {
                            panic!("[toggle_state] re-click #{} failed for {id}: {e:#}", n + 1)
                        });
                }
                StateToggleVerb::Advancing => {}
            }
        }
    }
}

impl HeadlessFrontendComponent {
    /// Waits until every dispatched intent landed and every projection reached
    /// the target of the writes made so far, the org ingest of a seam's file
    /// writes included; panics naming the stage short of its target when one
    /// hangs.
    async fn settle_projections(&self, seam: &str) {
        let engine = self.engine();
        crate::pbt::composed::wide_e2e::drain_engine_dispatches(
            &self.reactive(),
            &engine,
            crate::pbt::invariants::bodies::settle_budget::wedge_deadline(),
        )
        .await;
        self.converge_until(
            crate::pbt::convergence::Patience::Budget(
                crate::pbt::invariants::bodies::settle_budget::wedge_deadline(),
            ),
            seam,
        )
        .await;
    }

    /// Wait for the composed settle's fixed point: every CDC batch up to the
    /// emitted watermark applied, Loro synced, org ingest and write-back caught
    /// up with every file change already broadcast. Anchored on writes that
    /// already happened, so it returns as soon as they landed instead of after
    /// a quiet period.
    pub(crate) async fn converge(&self, budget: Duration, site: &str) {
        self.converge_until(
            crate::pbt::convergence::Patience::Budget(
                budget.max(crate::pbt::composed::wide_e2e::CONVERGE_BUDGET),
            ),
            site,
        )
        .await;
    }

    async fn converge_until(&self, patience: crate::pbt::convergence::Patience, site: &str) {
        let engine = self.engine();
        let signals = crate::pbt::convergence::Signals {
            engine: Some(&engine),
            sync: self.loro_sync_handle(),
            shares: None,
            org_files: Some(self.org_files()),
            file_sync: self.file_sync(),
            database_follows: true,
            block_feed: self.block_feed(),
        };
        if let Err(gave_up) = crate::pbt::convergence::converge_signals(signals, patience).await {
            panic!("[{site}] projections did not reach a fixed point {gave_up}");
        }
    }

    /// Settle barrier for a seam org write whose expected new ids are KNOWN:
    /// wait until every `expected` id reaches `block_raw`, then for the
    /// projections' fixed point.
    ///
    /// The expected ids make the post-state an explicit precondition: a write
    /// that never ingests fails here, named, instead of in a later invariant.
    async fn settle_until_ids_present(
        &self,
        expected: &[EntityUri],
        timeout: Duration,
        seam: &str,
    ) {
        crate::polling::wait_woken(
            &format!(
                "[{seam}] org write ingests {} ids into block_raw",
                expected.len()
            ),
            timeout,
            self.store_wake(),
            || async {
                let present: BTreeSet<EntityUri> =
                    self.all_blocks().await.into_iter().map(|b| b.id).collect();
                let missing: Vec<&str> = expected
                    .iter()
                    .filter(|id| !present.contains(*id))
                    .map(|id| id.as_str())
                    .collect();
                if missing.is_empty() {
                    crate::polling::Probe::Reached(())
                } else {
                    crate::polling::Probe::NotYet(format!("missing {missing:?}"))
                }
            },
        )
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
        self.settle_projections(seam).await;
    }

    /// Preserve the SUT's real sibling order across a seam org rewrite.
    /// `block_raw.sort_key` is the order authority (ADR 0005), but the matview
    /// snapshot drops it and leaves every sibling tied at `sequence()==0`, so
    /// `serialize_blocks_to_org_with_doc`'s `(group, sequence, id)` sort would
    /// collapse to id-order — scrambling the on-disk order (a split-minted
    /// block's random UUID lands wherever its hex sorts), which the live
    /// `FileSyncController` re-ingest then faithfully applies to SQL AND Loro.
    /// Stamp each block's `sequence` from its per-parent `sort_key` rank so the
    /// re-serialized file reproduces the order a faithful external rewrite
    /// sees.
    async fn stamp_sequence_from_sort_key(&self, blocks: &mut [Block]) {
        use holon_orgmode::models::OrgBlockExt;
        let order_rows = self
            .sql_query("SELECT id, parent_id, sort_key FROM block_raw ORDER BY sort_key, id")
            .await;
        let mut rank_per_parent: HashMap<String, i64> = HashMap::new();
        let mut seq_by_id: HashMap<String, i64> = HashMap::new();
        for row in &order_rows {
            let id = Self::cell(row, "id").expect("block_raw row missing id");
            let parent = Self::cell(row, "parent_id").unwrap_or_default();
            let rank = rank_per_parent.entry(parent).or_insert(0);
            seq_by_id.insert(id, *rank);
            *rank += 1;
        }
        for b in blocks.iter_mut() {
            if let Some(&seq) = seq_by_id.get(b.id.as_str()) {
                b.set_sequence(seq);
            }
        }
    }
}

/// Resolve a mutation's *referenced* ids (oracle synthetic → SUT real) via
/// `resolve`, so `Mutation::apply_to` matches the live `block_raw` rows. A
/// `Create`'s NEW id is left as-is (born-equal: the org write carries it in an
/// `:ID:` drawer and both sides agree).
fn resolve_mutation_ids(
    mutation: &Mutation,
    resolve: &dyn Fn(&EntityUri) -> EntityUri,
) -> Mutation {
    let mut m = mutation.clone();
    match &mut m {
        Mutation::Create { parent_id, .. } => *parent_id = resolve(parent_id),
        Mutation::Update { id, .. } => *id = resolve(id),
        Mutation::Delete { id, .. } => *id = resolve(id),
        Mutation::Move {
            id, new_parent_id, ..
        } => {
            *id = resolve(id);
            *new_parent_id = resolve(new_parent_id);
        }
        Mutation::RestartApp => {}
    }
    m
}

/// A document's own blocks within a `blocks_by_document` grouping.
///
/// A MISS is not "no blocks". `blocks_by_document` emits an entry for every
/// page, so a genuinely childless doc still yields an entry with an empty vec;
/// `None` means `doc_uri` is absent from — or not a page in — the snapshot the
/// caller grouped. Every caller writes this result straight to the doc's org
/// file, where an empty group erases the file and the live `FileSyncController`
/// re-ingest then deletes the doc's whole subtree. Fail loud instead.
fn doc_blocks_of<'a>(
    grouped: &'a [(EntityUri, Vec<Block>)],
    doc_uri: &EntityUri,
    seam: &str,
) -> Vec<&'a Block> {
    grouped
        .iter()
        .find(|(u, _)| u == doc_uri)
        .map(|(_, b)| b.iter().collect())
        .unwrap_or_else(|| {
            let grouped_docs: Vec<&str> = grouped.iter().map(|(u, _)| u.as_str()).collect();
            panic!(
                "[{seam}] doc {doc_uri} is not a page in the block snapshot — serializing an \
                 empty group would erase its org file and the re-ingest would delete its \
                 subtree. Grouped docs: {grouped_docs:?}"
            )
        })
}

/// `SutSeamMutate` over the headless component — the real composed equivalent
/// of the `E2ESut` `block_tree_post_action` seam (which is `ref_state`-driven).
/// Both methods rewrite the seeded USER docs' org files and let the live
/// `FileSyncController` re-ingest — `documents` excludes the layout
/// `index.org`, so a full rewrite is safe. `ref_state`-free: the post-state is
/// reconstructed from the live `block` matview snapshot plus the typed
/// transition args, not the oracle. Hosting this un-narrows `ApplyMutation`'s
/// External arm AND `BulkExternalAdd` onto the composed alphabet. (The
/// `BulkExternalAdd` Flutter-startup concurrent-watch race the `E2ESut` seam
/// adds is NOT replicated here — it is a startup-scheduler probe already gated
/// by `phantom_loro_exists_repro`; the composed catalog verifies the blocks
/// landed every tick.)
#[async_trait::async_trait(?Send)]
impl SutSeamMutate for HeadlessFrontendComponent {
    async fn apply_mutation(&self, event: MutationEvent) {
        use holon_filesystem::FileSystem;
        let resolved = resolve_mutation_ids(&event.mutation, &|id| self.resolve_id(id));
        // Source from the `block` MATVIEW (`live_block_snapshot`), NOT the base
        // `block_raw` table (`all_blocks`): block_raw has no `tags` column, so
        // the doc block's `Page` tag is lost and `blocks_by_document` finds no
        // page → it would serialize an EMPTY org file and the live re-ingest
        // would WIPE the whole tree. The matview carries tags/requires, so
        // page-ness (and any other edge fields) round-trip faithfully.
        let mut current = self.live_block_snapshot().await;
        // Stamp real sibling order BEFORE applying the mutation: a `Create`'s
        // canonical slot is `max_sibling_seq + 1` (lands last, matching the
        // oracle's `Mutation::apply_to`), which is only meaningful over the
        // real per-parent ranks — over the matview's all-tied `sequence()==0`
        // the whole file would collapse to id-order on rewrite (the
        // SplitBlock+External-Create sibling-order scramble).
        self.stamp_sequence_from_sort_key(&mut current).await;
        resolved.apply_to(&mut current);
        let grouped = holon_api::blocks_by_document(&current);
        for (doc_uri, file_path) in &self.page_files().await {
            // A doc file on disk whose page is NOT in the snapshot is a stale
            // artifact (e.g. a `DeleteDocument`ed page whose file lingers).
            // Rewriting it from an empty group would erase whatever it still
            // holds and let the re-ingest delete that subtree, so leave it
            // alone — disclosed, never silent.
            let Some(doc_blocks) = grouped
                .iter()
                .find(|(u, _)| u == doc_uri)
                .map(|(_, b)| b.iter().collect::<Vec<&Block>>())
            else {
                eprintln!(
                    "[apply_mutation/External] SKIP rewrite of {file_path:?}: doc {doc_uri} is \
                     not a page in the block snapshot (stale on-disk file) — not erasing it"
                );
                continue;
            };
            let doc_block = current.iter().find(|b| b.id == *doc_uri && b.is_page());
            let org = crate::serialize_blocks_to_org_with_doc(&doc_blocks, doc_uri, doc_block);
            FileSystem::write(self.org_fs().as_ref(), file_path, org.as_bytes())
                .await
                .unwrap_or_else(|e| {
                    panic!("[apply_mutation/External] write {file_path:?} failed: {e:#}")
                });
        }
        self.settle_projections("apply_mutation").await;
    }

    async fn bulk_external_add(&self, doc_uri: &EntityUri, blocks: &[Block]) {
        use holon_filesystem::FileSystem;
        let resolved_doc = self.resolve_id(doc_uri);
        let file_path = self
            .resolve_doc_file_path(&resolved_doc)
            .await
            .unwrap_or_else(|| {
                panic!("[bulk_external_add] no file for doc {doc_uri} (resolved {resolved_doc})")
            });
        // New blocks are born with their oracle ids (`block:bulk-N-i`) → write
        // verbatim (matched born-equal). Only resolve parent refs to
        // pre-existing entities (the doc); refs to sibling bulk-N-k stay (born
        // too, present in `current` after this loop). Matview snapshot (not
        // `all_blocks`) so the doc block's `Page` tag survives — see
        // `apply_mutation` above for why block_raw's missing tags would wipe
        // the tree.
        let mut current = self.live_block_snapshot().await;
        // Stamp real sibling order first (see `stamp_sequence_from_sort_key`);
        // the new bulk blocks below keep `sequence()==0` (front), matching the
        // oracle's canonical assignment.
        self.stamp_sequence_from_sort_key(&mut current).await;
        for b in blocks {
            let mut nb = b.clone();
            nb.parent_id = self.resolve_id(&nb.parent_id);
            current.push(nb);
        }
        let grouped = holon_api::blocks_by_document(&current);
        let doc_blocks: Vec<&Block> = doc_blocks_of(&grouped, &resolved_doc, "bulk_external_add");
        let doc_block = current.iter().find(|b| b.id == resolved_doc && b.is_page());
        let org = crate::serialize_blocks_to_org_with_doc(&doc_blocks, &resolved_doc, doc_block);
        FileSystem::write(self.org_fs().as_ref(), &file_path, org.as_bytes())
            .await
            .unwrap_or_else(|e| panic!("[bulk_external_add] write {file_path:?} failed: {e:#}"));
        // Every bulk block is written WITH its oracle id in the `:ID:` drawer,
        // so the ingest must surface all of them under exactly those ids.
        let expected: Vec<EntityUri> = blocks.iter().map(|b| b.id.clone()).collect();
        self.settle_until_ids_present(&expected, Duration::from_secs(5), "bulk_external_add")
            .await;
    }

    async fn stale_external_rewrite(&self, doc_uri: &EntityUri) {
        use holon_filesystem::FileSystem;
        let resolved_doc = self.resolve_id(doc_uri);
        let file_path = self
            .resolve_doc_file_path(&resolved_doc)
            .await
            .unwrap_or_else(|| {
                panic!(
                    "[stale_external_rewrite] no file for doc {doc_uri} (resolved {resolved_doc})"
                )
            });
        // Render the doc's CURRENT content (matview snapshot, so the Page tag
        // survives), then STRIP every `:ID:` drawer -- the bytes a stale
        // external editor holds, from before Holon's writeback minted ids.
        let mut current = self.live_block_snapshot().await;
        self.stamp_sequence_from_sort_key(&mut current).await;
        let grouped = holon_api::blocks_by_document(&current);
        let doc_blocks: Vec<&Block> =
            doc_blocks_of(&grouped, &resolved_doc, "stale_external_rewrite");
        let doc_block = current.iter().find(|b| b.id == resolved_doc && b.is_page());
        let org = crate::serialize_blocks_to_org_with_doc(&doc_blocks, &resolved_doc, doc_block);
        let stale = strip_org_block_ids(&org);
        FileSystem::write(self.org_fs().as_ref(), &file_path, stale.as_bytes())
            .await
            .unwrap_or_else(|e| {
                panic!("[stale_external_rewrite] write {file_path:?} failed: {e:#}")
            });
        self.settle_projections("stale_external_rewrite").await;
    }

    async fn move_block_between_files(
        &self,
        block_id: &EntityUri,
        source_doc: &EntityUri,
        target_doc: &EntityUri,
        order: holon_pbt_core::types::CutPasteSaveOrder,
    ) {
        use holon_pbt_core::types::CutPasteSaveOrder;
        const SEAM: &str = "move_block_between_files";
        let cut = self.cut_paste(block_id, source_doc, target_doc, SEAM).await;
        match order {
            CutPasteSaveOrder::SourceFirst => {
                self.write_org_file_and_await_ingest(&cut.source_path, &cut.source_without, SEAM)
                    .await;
                self.write_org_file_and_await_ingest(&cut.target_path, &cut.target_with, SEAM)
                    .await;
            }
            CutPasteSaveOrder::TargetFirst => {
                self.write_org_file(&cut.target_path, &cut.target_with, SEAM)
                    .await;
                self.write_org_file_and_await_ingest(&cut.source_path, &cut.source_without, SEAM)
                    .await;
            }
        }
        self.settle_projections("move_block_between_files").await;
        if order == CutPasteSaveOrder::TargetFirst {
            let bare = self.resolve_id(block_id).id().to_string();
            let back = holon_orgmode::subtree::cut_subtree(
                &self.read_vault_file(&cut.source_path, SEAM).await,
                &bare,
            )
            .is_some();
            eprintln!(
                "[copies-reach] {bare}: {}",
                if back {
                    "kept by its owner"
                } else {
                    "adopted by its copy"
                }
            );
        }
    }

    async fn paste_block_copy(
        &self,
        block_id: &EntityUri,
        source_doc: &EntityUri,
        target_doc: &EntityUri,
    ) {
        const SEAM: &str = "paste_block_copy";
        let block_id = self.resolve_id(block_id);
        let bare = block_id.id().to_string();
        let source_path = self.doc_file(source_doc, SEAM).await;
        let target_path = self.doc_file(target_doc, SEAM).await;
        // What the editor copies: the block as its owner's file holds it, or,
        // when Holon has not written it there, as the store renders it (a
        // template or a synced file carrying the id).
        let section = match holon_orgmode::subtree::cut_subtree(
            &self.read_vault_file(&source_path, SEAM).await,
            &bare,
        ) {
            Some((_, section)) => section,
            None => {
                let rendered = self.render_doc_from_store(source_doc, SEAM).await;
                holon_orgmode::subtree::cut_subtree(&rendered, &bare)
                    .unwrap_or_else(|| {
                        panic!(
                            "[{SEAM}] {block_id} is neither in {source_path:?} nor in its render"
                        )
                    })
                    .1
            }
        };
        let section = holon_orgmode::subtree::relevel(&section, 1);
        let target = self.read_vault_file(&target_path, SEAM).await;
        let pasted = holon_orgmode::subtree::prepend_subtree(&target, &section);
        self.write_org_file_and_await_ingest(&target_path, &pasted, SEAM)
            .await;
        let new_ids = self
            .await_ids_of_paste(&target_path, &section, &pasted, SEAM)
            .await;
        self.settle_projections("paste_block_copy").await;

        let mut on_disk = self.read_vault_file(&target_path, SEAM).await;
        for (new, old) in new_ids.iter().zip(ids_in(&section)) {
            on_disk = on_disk.replacen(&format!(":ID: {new}"), &format!(":ID: {old}"), 1);
        }
        assert_eq!(
            on_disk, pasted,
            "[{SEAM}] {target_path:?} differs in more than the new ids from what the editor wrote"
        );
    }

    async fn edit_block_copy(
        &self,
        block_id: &EntityUri,
        copy_doc: &EntityUri,
        state: holon_pbt_core::types::CycleTarget,
    ) {
        const SEAM: &str = "edit_block_copy";
        let bare = self.resolve_id(block_id).id().to_string();
        let path = self.doc_file(copy_doc, SEAM).await;
        let disk = self.read_vault_file(&path, SEAM).await;
        // The editor replaces whichever keyword the FILE's vocabulary admits,
        // not only the three this transition can set: a headline headed by any
        // other default keyword (CANCELLED, LATER, …) would otherwise keep it,
        // folded into the title, and every further edit folds one more (issue
        // #186). `candidates` only offers copies in a page that declares no
        // `#+TODO:`, so the defaults ARE that vocabulary.
        let vocabulary = crate::pbt::generators::model_default_vocabulary().all_keywords();
        let keywords: Vec<&str> = vocabulary
            .iter()
            .map(String::as_str)
            .filter(|k| !k.is_empty())
            .collect();
        let edited =
            holon_orgmode::subtree::set_headline_keyword(&disk, &bare, state.keyword(), &keywords)
                .unwrap_or_else(|| panic!("[{SEAM}] {path:?} does not hold {bare}:\n{disk}"));
        self.write_org_file_and_await_ingest(&path, &edited, SEAM)
            .await;
        self.settle_projections("edit_block_copy").await;
    }

    async fn ids_of_pasted_lines(&self) -> Vec<EntityUri> {
        self.ids_of_pasted_lines
            .lock()
            .expect("ids_of_pasted_lines lock")
            .clone()
    }

    async fn delete_line_from_file(&self, block_id: &EntityUri, doc: &EntityUri) {
        const SEAM: &str = "delete_line_from_file";
        let bare = self.resolve_id(block_id).id().to_string();
        let path = self.doc_file(doc, SEAM).await;
        let disk = self.read_vault_file(&path, SEAM).await;
        let (without, _) = holon_orgmode::subtree::cut_subtree(&disk, &bare)
            .unwrap_or_else(|| panic!("[{SEAM}] {path:?} does not hold {bare}:\n{disk}"));
        self.write_org_file_and_await_ingest(&path, &without, SEAM)
            .await;
        self.settle_projections("delete_line_from_file").await;
    }

    async fn save_vault_file(&self, name: &str, content: &str) {
        let path = self.org_root().join(name);
        self.write_org_file_and_await_ingest(&path, content, "save_vault_file")
            .await;
    }

    async fn delete_vault_file(&self, name: &str) {
        const SEAM: &str = "delete_vault_file";
        let path = self.org_root().join(name);
        self.org_fs()
            .remove_file(&path)
            .unwrap_or_else(|e| panic!("[{SEAM}] remove {path:?}: {e}"));
        self.await_ingest(&path, SEAM).await;
    }

    async fn rename_vault_file(&self, from: &str, to: &str) {
        const SEAM: &str = "rename_vault_file";
        let to_path = self.org_root().join(to);
        self.org_fs()
            .rename_file(&self.org_root().join(from), &to_path)
            .unwrap_or_else(|e| panic!("[{SEAM}] rename {from} -> {to}: {e}"));
        self.await_ingest(&to_path, SEAM).await;
    }
}

/// An editor's deletion of a headline from its file: the file as saved, and
/// the blocks it removes.
struct HeadlineCut {
    path: PathBuf,
    without: String,
    removed: std::collections::BTreeSet<EntityUri>,
}

/// The two files of an external cut & paste of a block, rendered from the
/// store: each with the block's subtree and without it.
struct CutPaste {
    source_path: PathBuf,
    target_path: PathBuf,
    source_without: String,
    target_with: String,
}

impl HeadlessFrontendComponent {
    /// Waits until each line of `section`, pasted into the file at `path` with
    /// the text `pasted`, has an id of its own there, and returns these ids in
    /// file order.
    async fn await_ids_of_paste(
        &self,
        path: &Path,
        section: &str,
        pasted: &str,
        seam: &str,
    ) -> Vec<String> {
        self.clock().jump(Duration::from_secs(30));
        let pasted_ids = ids_in(section);
        let known = ids_in(pasted);
        let new_ids = crate::polling::wait_until(
            &format!("[{seam}] {path:?} has new ids for {pasted_ids:?}"),
            soak_deadline(Duration::from_secs(10)),
            || async {
                let disk = self.read_vault_file(path, seam).await;
                let ids = ids_in(&disk);
                let new: Vec<String> = ids
                    .iter()
                    .filter(|id| !known.contains(id))
                    .cloned()
                    .collect();
                if new.len() == pasted_ids.len() && !pasted_ids.iter().any(|id| ids.contains(id)) {
                    crate::polling::Probe::Reached(new)
                } else {
                    crate::polling::Probe::NotYet(disk)
                }
            },
        )
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
        self.ids_of_pasted_lines
            .lock()
            .expect("ids_of_pasted_lines lock")
            .extend(new_ids.iter().map(|id| EntityUri::block(id)));
        new_ids
    }

    async fn doc_file(&self, doc: &EntityUri, seam: &str) -> PathBuf {
        let doc = self.resolve_id(doc);
        self.resolve_doc_file_path(&doc)
            .await
            .unwrap_or_else(|| panic!("[{seam}] no file for doc {doc}"))
    }

    async fn read_vault_file(&self, path: &Path, seam: &str) -> String {
        use holon_filesystem::FileSystem;
        FileSystem::read_to_string(self.org_fs().as_ref(), path)
            .await
            .unwrap_or_else(|e| panic!("[{seam}] read {path:?}: {e}"))
    }

    /// `doc`'s file as the store renders it.
    async fn render_doc_from_store(&self, doc: &EntityUri, seam: &str) -> String {
        let doc = self.resolve_id(doc);
        let mut stored = self.live_block_snapshot().await;
        self.stamp_sequence_from_sort_key(&mut stored).await;
        let grouped = holon_api::blocks_by_document(&stored);
        let doc_blocks = doc_blocks_of(&grouped, &doc, seam);
        let doc_block = stored.iter().find(|b| b.id == doc && b.is_page());
        crate::serialize_blocks_to_org_with_doc(&doc_blocks, &doc, doc_block)
    }

    /// Render `source_doc`'s and `target_doc`'s files as an editor would save
    /// them around a cut & paste of `block_id` to the end of the target. The
    /// store must still hold the block under `source_doc`.
    async fn cut_paste(
        &self,
        block_id: &EntityUri,
        source_doc: &EntityUri,
        target_doc: &EntityUri,
        seam: &str,
    ) -> CutPaste {
        use holon_orgmode::models::OrgBlockExt;
        let block_id = self.resolve_id(block_id);
        let source_doc = self.resolve_id(source_doc);
        let target_doc = self.resolve_id(target_doc);
        let source_path = self.doc_file(&source_doc, seam).await;
        let target_path = self.doc_file(&target_doc, seam).await;

        let mut moved = self.live_block_snapshot().await;
        self.stamp_sequence_from_sort_key(&mut moved).await;
        let render = |blocks: &[Block], doc: &EntityUri| {
            let grouped = holon_api::blocks_by_document(blocks);
            let doc_blocks = doc_blocks_of(&grouped, doc, seam);
            let doc_block = blocks.iter().find(|b| b.id == *doc && b.is_page());
            crate::serialize_blocks_to_org_with_doc(&doc_blocks, doc, doc_block)
        };
        let last = moved
            .iter()
            .filter(|b| b.parent_id == target_doc)
            .map(|b| b.sequence())
            .max()
            .map_or(0, |s| s + 1);
        let block = moved
            .iter_mut()
            .find(|b| b.id == block_id)
            .unwrap_or_else(|| panic!("[{seam}] {block_id} is not in the block snapshot"));
        block.parent_id = target_doc.clone();
        block.set_sequence(last);
        CutPaste {
            source_without: render(&moved, &source_doc),
            target_with: render(&moved, &target_doc),
            source_path,
            target_path,
        }
    }

    async fn write_org_file(&self, path: &Path, org: &str, seam: &str) {
        use holon_filesystem::FileSystem;
        FileSystem::write(self.org_fs().as_ref(), path, org.as_bytes())
            .await
            .unwrap_or_else(|e| panic!("[{seam}] write {path:?} failed: {e:#}"));
    }

    /// Write, then wait until the file-sync controller has processed every
    /// change up to this write — the ingest ran to completion, write-back
    /// included.
    async fn write_org_file_and_await_ingest(&self, path: &Path, org: &str, seam: &str) {
        self.write_org_file(path, org, seam).await;
        if self
            .next_event_lost
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            self.clock().jump(LISTING_EVERY);
        }
        self.await_ingest(path, seam).await;
    }

    /// The standing questions about an emptied file: subject and `saw`.
    fn emptied_questions(&self) -> HashMap<String, String> {
        self.degraded_bus()
            .into_iter()
            .flat_map(|bus| bus.current())
            .filter_map(|c| match c.reason {
                holon_conditions::ConditionKind::FileSync(holon_conditions::FileSyncNotice {
                    question: Some(question),
                    ..
                }) if question
                    .choices
                    .contains(&holon_conditions::FileSyncChoice::AcceptRemoval) =>
                {
                    Some((c.subject, question.saw))
                }
                _ => None,
            })
            .collect()
    }

    /// The user reads each new question; one that changed later stays unread.
    fn read_new_questions(&self) {
        let standing = self.emptied_questions();
        let mut read = self.questions_read.lock().expect("questions_read poisoned");
        read.retain(|subject, _| standing.contains_key(subject));
        for (subject, saw) in standing {
            read.entry(subject).or_insert(saw);
        }
    }

    /// Dispatches `op` for `doc` as the user, with the question as the user
    /// read it, and settles. Holon refuses the answer when the question changed
    /// since then; the user reads it again.
    async fn fire_file_remedy(
        &self,
        doc: &EntityUri,
        op: holon_conditions::condition_profile::OpId,
    ) {
        let seam = op.op();
        let path = self.doc_file(doc, seam).await;
        let subject = path
            .strip_prefix(self.org_root())
            .unwrap_or_else(|e| panic!("[{seam}] {path:?} is not in the vault: {e}"))
            .to_string_lossy()
            .into_owned();
        let standing = self.emptied_questions();
        let now = standing
            .get(&subject)
            .unwrap_or_else(|| panic!("[{seam}] no question about {subject}: {standing:?}"));
        let read = self
            .questions_read
            .lock()
            .expect("questions_read poisoned")
            .remove(&subject)
            .unwrap_or_else(|| panic!("[{seam}] the user read no question about {subject}"));
        let changed = read != *now;
        let result = self
            .engine()
            .execute_operation(
                &holon_api::EntityName::new(op.entity()),
                op.op(),
                HashMap::from([
                    ("subject".into(), holon_api::Value::String(subject.clone())),
                    ("saw".into(), holon_api::Value::String(read.clone())),
                ]),
                holon_api::OpOrigin::User,
            )
            .await;
        eprintln!("[{seam}] {doc}: question changed since read: {changed}, answer: {result:?}");
        assert_eq!(
            result.is_err(),
            changed,
            "[{seam}] {doc}: Holon takes an answer exactly when its question is the one that was read"
        );
        if result.is_ok() {
            // The file sync says "at rest" until its loop takes the answer.
            crate::polling::wait_until(
                &format!("[{seam}] {doc}: the answered question about {subject} is gone"),
                soak_deadline(Duration::from_secs(20)),
                || async {
                    let standing = self.emptied_questions();
                    if standing.get(&subject) == Some(&read) {
                        crate::polling::Probe::NotYet(format!("the questions are {standing:?}"))
                    } else {
                        crate::polling::Probe::Reached(())
                    }
                },
            )
            .await
            .unwrap_or_else(|hung| panic!("{hung}"));
        }
        self.converge(Duration::from_secs(10), seam).await;
        for told in self
            .degraded_bus()
            .into_iter()
            .flat_map(|bus| bus.current())
        {
            eprintln!("[{seam}] {doc}: told {}: {:?}", told.subject, told.reason);
        }
        if let Err(refused) = result {
            let told = format!("{refused:#}");
            assert!(
                told.contains(&format!(
                    "the notice about {subject} changed or ended after you read it"
                )),
                "[{seam}] the refusal does not tell the user why: {told}"
            );
            assert_eq!(
                self.emptied_questions().get(&subject),
                Some(now),
                "[{seam}] a refused answer leaves the changed question about {subject}"
            );
        }
        self.read_new_questions();
    }

    /// Wait until `id`'s stored headline (first line) is `text`, then for the
    /// projections' fixed point: an ingest can land after the projections
    /// already look settled. The other lines are the invariants' to judge.
    async fn await_block_headline(&self, id: &EntityUri, text: &str, seam: &str) {
        let timeout = soak_deadline(Duration::from_secs(5));
        crate::polling::wait_woken(
            &format!("[{seam}] {id} takes the edited headline {text:?}"),
            timeout,
            self.store_wake(),
            || async {
                let content = self
                    .all_blocks()
                    .await
                    .into_iter()
                    .find(|b| &b.id == id)
                    .map(|b| b.content);
                if content.as_deref().and_then(|c| c.lines().next()) == Some(text) {
                    crate::polling::Probe::Reached(())
                } else {
                    crate::polling::Probe::NotYet(format!("block_raw holds {content:?}"))
                }
            },
        )
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
        self.converge(timeout, seam).await;
    }

    /// Waits until `path` has the headline of each stored block of `doc`, then
    /// for the projections' fixed point.
    async fn await_store_text_in_file(&self, doc: &EntityUri, path: &Path, seam: &str) {
        let timeout = soak_deadline(Duration::from_secs(10));
        let doc = self.resolve_id(doc);
        crate::polling::wait_until(
            &format!("[{seam}] {path:?} has the text of the store"),
            timeout,
            || async {
                let stored = self.live_block_snapshot().await;
                let grouped = holon_api::blocks_by_document(&stored);
                let disk = self.read_vault_file(path, seam).await;
                let missing: Vec<&str> = doc_blocks_of(&grouped, &doc, seam)
                    .into_iter()
                    .filter_map(|b| b.content.lines().next())
                    .filter(|line| !disk.contains(line))
                    .collect();
                if missing.is_empty() {
                    crate::polling::Probe::Reached(())
                } else {
                    crate::polling::Probe::NotYet(format!("{missing:?} not in {disk}"))
                }
            },
        )
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
        self.converge(timeout, seam).await;
    }

    /// Settles after a change of `path` by another program.
    async fn await_ingest(&self, path: &Path, seam: &str) {
        self.converge(
            Duration::from_secs(10),
            &format!("{seam}: the take-in of {path:?}"),
        )
        .await;
        self.read_new_questions();
    }
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutWriteFaults for HeadlessFrontendComponent {
    async fn arm_write_churn(&self, doc: &EntityUri) {
        let path = self.doc_file(doc, "arm_write_churn").await;
        self.org_fs().arm_write_churn(&path);
    }

    async fn arm_write_failure(&self, doc: &EntityUri) {
        let path = self.doc_file(doc, "arm_write_failure").await;
        self.org_fs().arm_write_failure(&path);
    }

    async fn disarm_write_churn(&self, doc: &EntityUri) {
        let path = self.doc_file(doc, "disarm_write_churn").await;
        self.org_fs().clear_write_faults(&path);
        self.converge(Duration::from_secs(10), "disarm_write_churn")
            .await;
        // A refused write comes again after a rest, at most as long as this.
        self.clock().jump(LISTING_EVERY);
        self.await_store_text_in_file(doc, &path, "disarm_write_churn")
            .await;
    }

    async fn touch_file(&self, doc: &EntityUri) {
        const SEAM: &str = "touch_file";
        let path = self.doc_file(doc, SEAM).await;
        self.org_fs()
            .touch_file(&path)
            .unwrap_or_else(|e| panic!("[{SEAM}] touch {path:?}: {e}"));
        self.await_ingest(&path, SEAM).await;
    }

    async fn accept_removal(&self, doc: &EntityUri, keeps_edit: bool) {
        self.fire_file_remedy(
            doc,
            holon_conditions::condition_profile::OpId::AcceptRemoval,
        )
        .await;
        if !keeps_edit {
            return;
        }
        // The file sync says "at rest" until its loop takes the answer.
        crate::polling::wait_until(
            &format!("[accept_removal] {doc}: a notice tells that a line edited in Holon stays"),
            soak_deadline(Duration::from_secs(10)),
            || async {
                let told: Vec<_> = self
                    .degraded_bus()
                    .into_iter()
                    .flat_map(|bus| bus.current())
                    .map(|c| c.reason)
                    .collect();
                let put_back = told.iter().any(|reason| {
                    matches!(
                        reason,
                        holon_conditions::ConditionKind::FileSync(
                            holon_conditions::FileSyncNotice {
                                kind: holon_conditions::FileSyncKind::PutBack,
                                ..
                            }
                        )
                    )
                });
                if put_back {
                    crate::polling::Probe::Reached(())
                } else {
                    crate::polling::Probe::NotYet(format!("the notices are {told:?}"))
                }
            },
        )
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
    }

    async fn rewrite_from_store(&self, doc: &EntityUri) {
        self.fire_file_remedy(
            doc,
            holon_conditions::condition_profile::OpId::RewriteFromStore,
        )
        .await;
    }

    async fn drop_next_watcher_event(&self, doc: &EntityUri) {
        let path = self.doc_file(doc, "drop_next_watcher_event").await;
        self.org_fs().lose_next_change(&path);
        self.next_event_lost
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    async fn external_file_edit(
        &self,
        doc: &EntityUri,
        edit: &holon_pbt_core::types::ExternalFileEdit,
    ) {
        use holon_pbt_core::types::ExternalFileEdit;
        const SEAM: &str = "external_file_edit";
        let path = self.doc_file(doc, SEAM).await;
        let disk = self.read_vault_file(&path, SEAM).await;
        if let ExternalFileEdit::EditLine {
            block,
            disk_text,
            text,
        } = edit
        {
            let id = self.resolve_id(block);
            let edited = headline_retitled(&disk, &id, disk_text, text);
            self.write_org_file_and_await_ingest(&path, &edited, SEAM)
                .await;
            self.settle_projections("external_file_edit").await;
            // The file converges without its watcher event, but after the
            // projections already look settled.
            self.await_block_headline(&id, text, SEAM).await;
            return;
        }
        if let ExternalFileEdit::Empty { whitespace } = edit {
            self.write_org_file_and_await_ingest(
                &path,
                ExternalFileEdit::emptied_text(*whitespace),
                SEAM,
            )
            .await;
            return;
        }
        if let ExternalFileEdit::AddIdlessHeadline { title } = edit {
            let mut edited = disk.clone();
            if !edited.is_empty() && !edited.ends_with('\n') {
                edited.push('\n');
            }
            edited.push_str(&format!("* {title}\n"));
            self.write_org_file_and_await_ingest(&path, &edited, SEAM)
                .await;
            self.settle_projections("external_file_edit").await;
            return;
        }
        let mut lines: Vec<&str> = disk.lines().collect();
        match edit {
            ExternalFileEdit::EditLine { .. }
            | ExternalFileEdit::Empty { .. }
            | ExternalFileEdit::AddIdlessHeadline { .. } => unreachable!("handled above"),
            ExternalFileEdit::DeleteLine { block, disk_text } => {
                let at = headline_of(&lines, &self.resolve_id(block), disk_text, &disk);
                let level = headline_level(lines[at]);
                let end = (at + 1..lines.len())
                    .find(|&i| is_headline(lines[i]) && headline_level(lines[i]) <= level)
                    .unwrap_or(lines.len());
                lines.drain(at..end);
            }
            ExternalFileEdit::StripDocId => {
                let head = lines
                    .iter()
                    .position(|l| is_headline(l))
                    .unwrap_or(lines.len());
                let ids: Vec<usize> = (0..head)
                    .filter(|&i| {
                        let l = lines[i].trim_start();
                        l.starts_with(":ID:") || l.to_ascii_uppercase().starts_with("#+ID:")
                    })
                    .collect();
                assert_eq!(
                    ids.len(),
                    1,
                    "[{SEAM}] {path:?} has no single document id:\n{disk}"
                );
                let at = ids[0];
                lines.remove(at);
                if at > 0
                    && lines[at - 1].trim() == ":PROPERTIES:"
                    && lines.get(at).is_some_and(|l| l.trim() == ":END:")
                {
                    lines.drain(at - 1..=at);
                }
            }
        }
        let mut edited = lines.join("\n");
        if disk.ends_with('\n') {
            edited.push('\n');
        }
        if matches!(edit, ExternalFileEdit::StripDocId) {
            self.write_org_file(&path, &edited, SEAM).await;
            return;
        }
        self.write_org_file_and_await_ingest(&path, &edited, SEAM)
            .await;
        self.settle_projections("external_file_edit").await;
    }
}

impl HeadlessFrontendComponent {
    /// Runs `end`, the end of the share of `page`, with the page's file in the
    /// state `file`, and looks at the page all the while: at each look the file
    /// has the bytes of the editor and every row of the page is in the store.
    /// Afterwards the owner has the text of the editor, each line once.
    pub async fn end_share_of_file(
        &self,
        page: &EntityUri,
        file: &holon_pbt_core::types::FileAtShareEnd,
        end: impl std::future::Future<Output = ()>,
    ) {
        use holon_pbt_core::types::EditAtShareEnd;
        use holon_pbt_core::types::FileAtShareEnd;
        const SEAM: &str = "end_share_of_file";
        let path = self.doc_file(page, SEAM).await;
        let disk = self.read_vault_file(&path, SEAM).await;
        let blocks = self.all_blocks().await;
        let rows = subtree_ids(&blocks, &self.resolve_id(page));
        let mut end = std::pin::pin!(end);
        // The bytes in the file while the share ends, the text that the editor
        // leaves at last, and the subtree that it pasted.
        let (bytes, want, section) = match file {
            FileAtShareEnd::InStep => (disk.clone().into_bytes(), disk, None),
            FileAtShareEnd::Edited {
                block,
                disk_text,
                text,
                when,
            } => {
                let block = self.resolve_id(block);
                let edited = headline_retitled(&disk, &block, disk_text, text);
                let mut bytes = edited.clone().into_bytes();
                let mut gap = None;
                match when {
                    EditAtShareEnd::Seen => {}
                    EditAtShareEnd::Unseen => self.org_fs().lose_next_change(&path),
                    EditAtShareEnd::Unreadable => bytes.insert(0, 0xff),
                    EditAtShareEnd::DuringEnd => {
                        gap = Some(self.poll_end_until_lines_are_home(page, end.as_mut()).await);
                    }
                }
                self.write_vault_bytes(&path, &bytes, SEAM).await;
                if *when == EditAtShareEnd::Unreadable {
                    self.await_unreadable(&path, SEAM).await;
                }
                if let Some((share, backend)) = gap {
                    // The end waits here, so the file sync can take the edit in
                    // before the share is deleted. It need not.
                    let takes_in = async {
                        while !self.all_blocks().await.iter().any(|b| {
                            b.id == block && b.content.lines().next() == Some(text.as_str())
                        }) {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    };
                    let taken = tokio::time::timeout(Duration::from_secs(2), takes_in).await;
                    eprintln!("[{SEAM}] taken in during the end: {}", taken.is_ok());
                    assert!(
                        backend.snapshot_store().exists(&share),
                        "[{SEAM}] the share of {page} was deleted before the edit"
                    );
                }
                (bytes, edited, None)
            }
            FileAtShareEnd::Pasted { foreign, cut } => {
                let foreign = self.resolve_id(foreign);
                // `blocks` has no tags, so it does not know which row is a
                // page.
                let tagged = self.live_block_snapshot().await;
                let source = tagged
                    .iter()
                    .find(|b| b.id == foreign)
                    .unwrap_or_else(|| panic!("[{SEAM}] no row {foreign}"));
                let mut page_of = source;
                while !page_of.is_page() {
                    page_of = tagged
                        .iter()
                        .find(|b| b.id == page_of.parent_id)
                        .unwrap_or_else(|| panic!("[{SEAM}] {foreign} is on no page"));
                }
                let source_path = self.doc_file(&page_of.id, SEAM).await;
                let (rest, section) = holon_orgmode::subtree::cut_subtree(
                    &self.read_vault_file(&source_path, SEAM).await,
                    foreign.id(),
                )
                .unwrap_or_else(|| panic!("[{SEAM}] {foreign} is not in {source_path:?}"));
                let section = holon_orgmode::subtree::relevel(&section, 1);
                let pasted = holon_orgmode::subtree::prepend_subtree(&disk, &section);
                if *cut {
                    self.org_fs().lose_next_change(&source_path);
                    self.write_org_file(&source_path, &rest, SEAM).await;
                }
                self.org_fs().lose_next_change(&path);
                self.write_org_file(&path, &pasted, SEAM).await;
                (pasted.clone().into_bytes(), pasted, Some(section))
            }
        };

        let look = || async {
            use holon_filesystem::FileSystem;
            let now = FileSystem::read(self.org_fs().as_ref(), &path)
                .await
                .unwrap_or_else(|e| panic!("[{SEAM}] read {path:?}: {e}"));
            assert_eq!(
                String::from_utf8_lossy(&now),
                String::from_utf8_lossy(&bytes),
                "[{SEAM}] {path:?} changed while the share of {page} ended"
            );
            let held = self.all_blocks().await;
            let gone: Vec<_> = rows
                .iter()
                .filter(|id| !held.iter().any(|b| &b.id == *id))
                .collect();
            assert!(
                gone.is_empty(),
                "[{SEAM}] the store lost {gone:?} while the share of {page} ended"
            );
        };
        let mut looks = 0;
        loop {
            tokio::select! {
                () = &mut end => break,
                () = async {
                    look().await;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                } => looks += 1,
            }
        }
        look().await;
        eprintln!("[{SEAM}] {looks} look(s) while the share of {page} ended, file {file:?}");

        if let FileAtShareEnd::Edited {
            when: EditAtShareEnd::Unreadable,
            ..
        } = file
        {
            self.await_unreadable(&path, SEAM).await;
            self.write_org_file(&path, &want, SEAM).await;
        }
        if let FileAtShareEnd::Pasted { .. }
        | FileAtShareEnd::Edited {
            when: EditAtShareEnd::Unseen,
            ..
        } = file
        {
            // A change without an event is found by the next listing.
            self.clock().jump(LISTING_EVERY);
        }
        self.await_ingest(&path, SEAM).await;
        self.settle_projections(SEAM).await;
        match file {
            FileAtShareEnd::InStep => {}
            FileAtShareEnd::Edited { block, text, .. } => {
                self.await_block_headline(&self.resolve_id(block), text, SEAM)
                    .await;
            }
            FileAtShareEnd::Pasted { foreign, cut } => {
                let foreign = self.resolve_id(foreign);
                let copied = section.expect("a pasted line has a section");
                if !cut {
                    self.await_ids_of_paste(&path, &copied, &want, SEAM).await;
                    self.settle_projections(SEAM).await;
                }
                let text = |blocks: &[Block]| {
                    let line = blocks.iter().find(|b| b.id == foreign);
                    line.unwrap_or_else(|| panic!("[{SEAM}] no row {foreign}"))
                        .content
                        .clone()
                };
                let title = text(&blocks);
                let now = self.all_blocks().await;
                let times = |blocks: &[Block]| blocks.iter().filter(|b| b.content == title).count();
                assert_eq!(
                    times(&now),
                    times(&blocks) + usize::from(!cut),
                    "[{SEAM}] rows with the text {title:?} after a paste, cut: {cut}"
                );
                let page = self.resolve_id(page);
                let in_page = |b: &&Block| b.parent_id == page && !rows.contains(&b.id);
                let new: Vec<_> = now.iter().filter(in_page).collect();
                assert!(
                    matches!(new[..], [line] if line.content == title && (line.id == foreign) == *cut),
                    "[{SEAM}] the new lines of {page} after a paste of {foreign}, cut: {cut}: {new:?}"
                );
            }
        }
        let now = self.read_vault_file(&path, SEAM).await;
        if let FileAtShareEnd::Pasted { cut: false, .. } = file {
            // The pasted line got an id of its own, at its place.
            let texts = |org: &str| -> Vec<String> {
                org.lines()
                    .filter(|line| !line.starts_with(":ID:"))
                    .map(str::to_string)
                    .collect()
            };
            assert_eq!(texts(&now), texts(&want), "[{SEAM}] {path:?} at last");
            assert_eq!(
                ids_in(&now)[1..],
                ids_in(&want)[1..],
                "[{SEAM}] {path:?} at last"
            );
        } else {
            assert_eq!(now, want, "[{SEAM}] {path:?} at last");
        }
    }

    async fn write_vault_bytes(&self, path: &Path, bytes: &[u8], seam: &str) {
        use holon_filesystem::FileSystem;
        FileSystem::write(self.org_fs().as_ref(), path, bytes)
            .await
            .unwrap_or_else(|e| panic!("[{seam}] write {path:?} failed: {e:#}"));
    }

    /// Until a notice says that Holon cannot read the file at `path`.
    async fn await_unreadable(&self, path: &Path, seam: &str) {
        let bus = self
            .degraded_bus()
            .unwrap_or_else(|| panic!("[{seam}] a session that shares pages has a condition bus"));
        let name = path.file_name().expect("a file").to_string_lossy();
        crate::polling::wait_until(
            &format!("[{seam}] a notice that {name} cannot be read"),
            soak_deadline(Duration::from_secs(10)),
            || async {
                let told = bus.current();
                let unreadable = told.iter().any(|c| {
                    matches!(
                        &c.reason,
                        holon_conditions::ConditionKind::FileSync(notice)
                            if notice.kind == holon_conditions::FileSyncKind::CannotRead
                    ) && format!("{c:?}").contains(&*name)
                });
                if unreadable {
                    crate::polling::Probe::Reached(())
                } else {
                    crate::polling::Probe::NotYet(format!("{told:?}"))
                }
            },
        )
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
    }

    /// The id of the share of `page`, and the backend that ends it.
    async fn share_of(
        &self,
        page: &EntityUri,
    ) -> (
        holon_loro::shared_tree::SharedTreeId,
        Arc<holon_loro::loro_share_backend::LoroShareBackend>,
    ) {
        let page = self.resolve_id(page);
        let blocks = self.all_blocks().await;
        let row = blocks
            .iter()
            .find(|b| b.id == page)
            .unwrap_or_else(|| panic!("no row {page}"));
        let share = row
            .get_property_str(holon_api::share_props::SHARED_TREE_ID_PROPERTY)
            .unwrap_or_else(|| panic!("{page} has no share: {row:?}"));
        let backend = self.share_backend().await.expect("the share machinery");
        let share = holon_loro::shared_tree::SharedTreeId::try_from(share)
            .unwrap_or_else(|e| panic!("the share of {page}: {e:#}"));
        (share, backend)
    }

    /// Polls `end` until the lines of `page` are in the main document again,
    /// and answers the share. `end` goes on only when it is polled,
    /// so it stands between that step and the delete of what the device holds
    /// of the share.
    async fn poll_end_until_lines_are_home(
        &self,
        page: &EntityUri,
        mut end: std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
    ) -> (
        holon_loro::shared_tree::SharedTreeId,
        Arc<holon_loro::loro_share_backend::LoroShareBackend>,
    ) {
        let (share, backend) = self.share_of(page).await;
        let shares = backend.manager_for_test();
        assert!(shares.get_doc(&share).is_some(), "{page} is not shared");
        loop {
            let ended =
                std::future::poll_fn(|cx| std::task::Poll::Ready(end.as_mut().poll(cx).is_ready()))
                    .await;
            assert!(!ended, "the end of the share of {page} left no gap");
            if shares.get_doc(&share).is_none() {
                return (share, backend);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

/// `root` and every block below it in `blocks`.
fn subtree_ids(blocks: &[Block], root: &EntityUri) -> std::collections::BTreeSet<EntityUri> {
    let mut ids = std::collections::BTreeSet::from([root.clone()]);
    let mut frontier = vec![root.clone()];
    while let Some(parent) = frontier.pop() {
        for child in blocks.iter().filter(|b| b.parent_id == parent) {
            if ids.insert(child.id.clone()) {
                frontier.push(child.id.clone());
            }
        }
    }
    ids
}

/// `disk`, with the headline of `block` (its `:ID:` drawer, or the title
/// `disk_text` in a file without ids) retitled to `text`.
fn headline_retitled(disk: &str, block: &EntityUri, disk_text: &str, text: &str) -> String {
    let mut lines: Vec<&str> = disk.lines().collect();
    let at = headline_of(&lines, block, disk_text, disk);
    let replaced = format!("{} {text}", "*".repeat(headline_level(lines[at])));
    lines[at] = &replaced;
    let mut edited = lines.join("\n");
    if disk.ends_with('\n') {
        edited.push('\n');
    }
    edited
}

/// The ids of the lines of an org text, in order.
fn ids_in(org: &str) -> Vec<String> {
    org.lines()
        .filter_map(|line| line.trim().strip_prefix(":ID:"))
        .map(|id| id.trim().to_string())
        .collect()
}

fn is_headline(line: &str) -> bool {
    let rest = line.trim_start_matches('*');
    rest.len() < line.len() && rest.starts_with(' ')
}

fn headline_level(line: &str) -> usize {
    line.len() - line.trim_start_matches('*').len()
}

/// The headline of `block`: the one its `:ID:` drawer sits under, or, in a
/// file without that id, the one titled `disk_text`.
fn headline_of(lines: &[&str], block: &EntityUri, disk_text: &str, disk: &str) -> usize {
    let id_line = format!(":ID: {}", block.id());
    if let Some(at) = lines.iter().position(|l| l.trim() == id_line) {
        return (0..at)
            .rev()
            .find(|&i| is_headline(lines[i]))
            .unwrap_or_else(|| panic!("{id_line} sits under no headline:\n{disk}"));
    }
    let titled: Vec<usize> = (0..lines.len())
        .filter(|&i| is_headline(lines[i]) && lines[i].trim_start_matches('*').trim() == disk_text)
        .collect();
    assert_eq!(
        titled.len(),
        1,
        "{block} has no id on disk and {} headlines are titled {disk_text:?}:\n{disk}",
        titled.len()
    );
    titled[0]
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutEditorSaves for HeadlessFrontendComponent {
    async fn on_disk(&self, doc: &EntityUri) -> Option<String> {
        use holon_filesystem::FileSystem;
        let path = self.doc_file(doc, "SutEditorSaves").await;
        match FileSystem::read_to_string(self.org_fs().as_ref(), &path).await {
            Ok(content) => Some(content),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("SutEditorSaves: read {path:?}: {e}"),
        }
    }

    async fn conflict_copies(&self) -> Vec<(String, String)> {
        crate::kept_copies::kept_copies(self.org_root())
            .into_iter()
            .map(|(path, text)| {
                let name = path
                    .file_name()
                    .unwrap_or_else(|| panic!("conflict copy {path:?} has no file name"))
                    .to_string_lossy()
                    .into_owned();
                (name, text)
            })
            .collect()
    }
}

/// Strip every block `:ID:` drawer entry (and `:id X` src-header arg) from
/// rendered org text, modeling a stale external editor that never saw the ids
/// Holon minted on writeback. A `:PROPERTIES:`/`:END:` drawer holding nothing
/// but the removed `:ID:` line is dropped whole, so the parser sees a clean
/// id-less headline (the exact shape that duplicated pre-PR-#81).
fn strip_org_block_ids(org: &str) -> String {
    let lines: Vec<&str> = org.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed == ":PROPERTIES:" {
            let mut j = i + 1;
            let mut body: Vec<&str> = Vec::new();
            while j < lines.len() && lines[j].trim() != ":END:" {
                body.push(lines[j]);
                j += 1;
            }
            let kept: Vec<&str> = body
                .iter()
                .copied()
                .filter(|l| !l.trim().starts_with(":ID:"))
                .collect();
            if !kept.is_empty() {
                out.push(line.to_string());
                for l in kept {
                    out.push(l.to_string());
                }
                if j < lines.len() {
                    out.push(lines[j].to_string());
                }
            }
            i = if j < lines.len() { j + 1 } else { j };
            continue;
        }
        if trimmed.starts_with("#+BEGIN_SRC") {
            let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
            let mut kept_toks: Vec<&str> = Vec::new();
            let mut toks = line.split_whitespace();
            while let Some(t) = toks.next() {
                if t == ":id" {
                    toks.next();
                    continue;
                }
                kept_toks.push(t);
            }
            out.push(format!("{indent}{}", kept_toks.join(" ")));
            i += 1;
            continue;
        }
        out.push(line.to_string());
        i += 1;
    }
    let mut result = out.join("\n");
    if org.ends_with('\n') {
        result.push('\n');
    }
    result
}

/// `SutBlockCreate` over the headless component — the composed home for the
/// `CreateBlockUnderFocus` transition. Delegates to the PRODUCTION
/// creation-slot commit seam on this component's own `ReactiveEngineDriver`
/// (`commit_creation_slot` → `ViewEventHandler::handle_text_sync` →
/// `block.create`), so the "type here to create" gesture materializes a block
/// under the query's focus root exactly as GPUI's on-blur does — the parent is
/// read from the live `:__virtual:<parent>` slot id WP-E resolved, never
/// re-derived here. The one minted block pairs 1:1 with the oracle's synthetic
/// `block::create-N` via the harness's generic per-tick id reconcile. Fails
/// loud (never a silent no-op) if no slot renders or the commit yields no
/// intent.
#[async_trait::async_trait(?Send)]
impl SutBlockCreate for HeadlessFrontendComponent {
    async fn apply_create_under_focus(
        &self,
        parent: &EntityUri,
        content: &str,
        id: Option<&EntityUri>,
    ) {
        match id {
            // Explicit id (born-equal): no slot gesture exists, so the op-floor
            // dispatches `block.create{id, parent_id, content}` DIRECTLY under
            // `parent`. `parent` is the ORACLE focus root, so it must first be
            // resolved into SUT id space — a CreateDocument-minted
            // `block:ref-doc-N` doc page lives under a freshly-minted uuid (the
            // empty doc file's watcher mint), never under the synthetic id.
            // This mirrors `apply_navigate_focus_via`'s `self.resolve_id(id)`;
            // without it the create dispatches under a non-existent
            // `block:ref-doc-N` parent and the SUT rejects it ("parent block
            // not found"). The `None` slot path below re-resolves the parent
            // from its own live SUT rows, so it never hit this gap.
            Some(uri) => {
                let parent = self.resolve_id(parent);
                // Remap totality (fail-loud, not best-effort): dispatch a
                // born-equal create only under a parent the SUT REALLY holds.
                // Verify EXISTENCE in `block_raw` rather than rejecting an id
                // SCHEME — a `block:ref-doc-N` resolved parent is legitimate
                // whenever the SUT ingested the doc page BORN-EQUAL: a
                // `WriteOrgFile`-seeded doc pins `#+ID: ref-doc-N` into
                // the file (see `write_org_file.rs`), so production's
                // FileSyncController mints the page under that EXACT id and the
                // per-tick reconcile self-maps `ref-doc-N -> ref-doc-N`
                // (`harness.rs` born-equal arm). The SUT then genuinely owns
                // `block:ref-doc-N`, and the create must dispatch. It is a bug
                // only when the resolved id is an UNMAPPED identity fallthrough
                // — a fresh-uuid `CreateDocument` doc whose real id
                // was never reconciled — for which no such SUT row exists.
                // Checking the row's existence admits the born-equal doc page
                // (a real parent) and still refuses the genuinely-absent one,
                // loud and named.
                let parent_exists = self.all_blocks().await.iter().any(|b| b.id == parent);
                assert!(
                    parent_exists,
                    "[SutBlockCreate::apply_create_under_focus] remap-totality violation: \
                     focus-root parent {parent} has no `block_raw` row — an unmapped \
                     synthetic doc id whose real SUT id was never reconciled; refusing to \
                     dispatch block.create under a non-existent parent"
                );
                self.driver_concrete()
                    .create_block_with_id(&parent, content, uri)
                    .await
                    .unwrap_or_else(|e| panic!("[SutBlockCreate::apply_create_under_focus] {e:#}"))
            }
            // No id: drive the PRODUCTION creation-slot gesture EXACTLY as
            // today — it re-resolves the parent from its own live rendered
            // rowset (WP-E focus-root cross-check preserved) and mints via
            // `block.create`.
            None => {
                self.driver_concrete()
                    .commit_creation_slot(content)
                    .await
                    .unwrap_or_else(|e| panic!("[SutBlockCreate::apply_create_under_focus] {e:#}"));
            }
        }
        self.settle_projections("apply_create_under_focus").await;
    }
}

/// `SutDispatchHold` over the live session's engine. A parked run is often a
/// task the gesture spawned rather than awaited, so the release waits for it
/// to arrive instead of racing it.
#[async_trait::async_trait(?Send)]
impl SutDispatchHold for HeadlessFrontendComponent {
    fn hold_next_dispatch(&self, entity: &str, op: &str) {
        self.engine().dispatch_hold().hold_next(entity, op);
    }

    fn fail_next_dispatch(&self, entity: &str, op: &str) {
        self.engine().dispatch_hold().fail_next(entity, op);
    }

    fn delay_next_admissions(&self, entity: &str, op: &str, delays_ms: &[u64]) {
        self.engine().dispatch_hold().delay_next_admissions(
            entity,
            op,
            delays_ms
                .iter()
                .copied()
                .map(Duration::from_millis)
                .collect(),
        );
    }

    async fn release_held_dispatches(&self, expect_parked: usize) {
        self.engine()
            .dispatch_hold()
            .release(expect_parked, Duration::from_secs(10))
            .await
            .unwrap_or_else(|e| panic!("[SutDispatchHold::release_held_dispatches] {e:#}"));
        let parked = self.parked_dispatch_names();
        assert!(
            parked.is_empty(),
            "[SutDispatchHold::release_held_dispatches] runs parked after the release: {parked:?}"
        );
    }

    fn unconfirmed_typed_texts(&self) -> Vec<String> {
        let unconfirmed = self.reactive().session().unconfirmed_typed_text();
        unconfirmed.into_iter().map(|text| text.value).collect()
    }

    fn parked_dispatches(&self, entity: &str, op: &str) -> usize {
        self.engine().dispatch_hold().parked_runs(entity, op)
    }

    fn parked_dispatch_names(&self) -> Vec<String> {
        self.engine().dispatch_hold().parked_names()
    }

    fn take_failed_dispatches(&self, entity: &str, op: &str) -> usize {
        self.engine().dispatch_hold().take_failed(entity, op)
    }
}

/// `SutAppLifecycle` over the headless component — the seam-rebuild entry
/// point. Only `create_document` is realized so far: it writes an empty org
/// file into the session's watched `org_root` (the production
/// `FileSyncController` watcher then ingests it and mints the page block in
/// `block_raw`), the headless analogue of `TestContext::create_document`. No
/// `ref_state` is read — the synthetic→real doc-uri reconcile is the composed
/// harness's generic per-tick id reconcile (the minted page is one new
/// `block_raw` id paired 1:1 with the oracle's one new synthetic `block:
/// ref-doc-N`). The action only WAITS until that page actually lands so the
/// harness's post-apply id snapshot observes it (mirrors `TestContext`'s
/// `resolve_page_uri_by_name` poll). `simulate_restart` and
/// `concurrent_schema_init` ARE dispatched by the composed alphabet (both
/// ported); `start_app` is not part of any composed alphabet yet
/// (lifecycle/deferred-boot is a later increment) — it fails loud if ever
/// dispatched.
#[async_trait::async_trait(?Send)]
impl SutAppLifecycle for HeadlessFrontendComponent {
    async fn start_app(&self, _: EntityUri, _: bool, _: bool, _: bool, _: bool) {
        unimplemented!(
            "[SutAppLifecycle::start_app] not yet ported to HeadlessFrontendComponent — lifecycle \
             (deferred-boot) is a later seam-rebuild increment; StartApp is not in any composed \
             alphabet"
        );
    }

    async fn reboot(&self) {
        HeadlessFrontendComponent::reboot(self).await;
    }

    async fn reboot_after_deleting_headline(&self, block_id: &EntityUri, doc: &EntityUri) {
        self.reboot_through(RebootGap::DeleteHeadline {
            block_id: block_id.clone(),
            doc: doc.clone(),
        })
        .await;
    }

    async fn simulate_restart(&self) {
        use holon_filesystem::FileSystem;
        // A file touch, not a true reboot: touch-writing each tracked org file
        // makes the `FileSyncController` re-parse it. The `:ID:` drawers on
        // disk keep the re-parse id-stable, so `SimulateRestart::apply_to_ref`
        // is a no-op.
        // The pages of the boot files come first in the list.
        let boot_files = self.org_paths().len();
        for (_, path) in self.page_files().await.iter().take(boot_files) {
            let content = FileSystem::read_to_string(self.org_fs().as_ref(), path)
                .await
                .unwrap_or_else(|e| panic!("[simulate_restart] read {path:?} failed: {e:#}"));
            FileSystem::write(
                self.org_fs().as_ref(),
                path,
                format!("{content} ").as_bytes(),
            )
            .await
            .unwrap_or_else(|e| panic!("[simulate_restart] touch {path:?} failed: {e:#}"));
            self.await_ingest(path, "simulate_restart").await;
            FileSystem::write(self.org_fs().as_ref(), path, content.as_bytes())
                .await
                .unwrap_or_else(|e| panic!("[simulate_restart] restore {path:?} failed: {e:#}"));
        }
        self.settle_projections("simulate_restart").await;
    }

    async fn create_document(&self, file_name: &str) {
        use holon_filesystem::FileSystem;
        let file_path = self.org_root().join(file_name);
        // The pages of the other tracked files, which ingesting this new file
        // must leave at their ids with their titles.
        let tracked_before: Vec<(EntityUri, PathBuf, Option<String>)> = {
            let docs = self.documents.lock().expect("documents lock").clone();
            let blocks = self.all_blocks().await;
            docs.into_iter()
                .filter(|(_, path)| *path != file_path)
                .map(|(id, path)| {
                    let title = blocks.iter().find(|b| b.id == id).map(|b| b.title());
                    (id, path, title)
                })
                .collect()
        };
        let assert_not_taken_over = |new_id: &EntityUri, blocks: &[Block]| {
            for (id, path, title) in &tracked_before {
                assert!(
                    id != new_id,
                    "[SutAppLifecycle::create_document] {file_name} took the page {id} of the \
                     tracked file {path:?}: a new file must become a new page \
                     (docs/Plans/PageIdentityDeterminism.md §5.3)"
                );
                let now = blocks.iter().find(|b| &b.id == id).map(|b| b.title());
                assert_eq!(
                    &now, title,
                    "[SutAppLifecycle::create_document] ingesting {file_name} changed the page {id} \
                     of the tracked file {path:?}"
                );
            }
        };
        FileSystem::write(self.org_fs().as_ref(), &file_path, b"")
            .await
            .unwrap_or_else(|e| {
                panic!("[SutAppLifecycle::create_document] write {file_name} failed: {e:#}")
            });

        // Wait for the production `FileSyncController` watcher to ingest the
        // new file and mint the doc block in `block_raw` (the convergence
        // `TestContext::create_document` polls for via
        // `resolve_page_uri_by_name`). The doc block's title is the file stem —
        // exactly what `CreateDocument::apply_to_ref` sets the oracle page's
        // content to — so poll the `block_raw` snapshot for a block with that
        // title. (NB: `is_page()` is false on these projected rows — page-ness
        // is a `block_tags` Page tag, not a `Block` field post-projection — so
        // match on title alone.) Self-contained: no `ref_state`, no resolver;
        // the harness reconcile maps the minted id afterwards.
        let stem = std::path::Path::new(file_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(file_name)
            .to_string();
        let timeout = Duration::from_secs(5);
        let start = std::time::Instant::now();
        let doc_id = loop {
            let blocks = self.all_blocks().await;
            // Ingest writes the page id back as the file's `#+ID:` header.
            let header_id = FileSystem::read(self.org_fs().as_ref(), &file_path)
                .await
                .ok()
                .and_then(|bytes| {
                    String::from_utf8_lossy(&bytes).lines().find_map(|l| {
                        l.trim()
                            .strip_prefix("#+ID:")
                            .map(|v| EntityUri::block(v.trim()))
                    })
                });
            if let Some(id) = &header_id {
                assert_not_taken_over(id, &blocks);
            }
            if let Some(b) = blocks.iter().find(|b| b.title() == stem) {
                assert_not_taken_over(&b.id, &blocks);
                break b.id.clone();
            }
            assert!(
                start.elapsed() < timeout,
                "[SutAppLifecycle::create_document] timeout waiting for the doc block (title \
                 {stem:?}) to land in block_raw after writing {file_name}"
            );
            self.converge(timeout, "SutAppLifecycle::create_document")
                .await;
        };
        // Track the new doc so a later `BulkExternalAdd` / External
        // `ApplyMutation` targeting it resolves a file path. `doc_id` is the
        // minted doc-page block (title == file stem) — the SAME real id the
        // harness reconcile maps the oracle's `block:ref-doc-N` to (the single
        // block minted by this ingest), so the seam lookup keyed on
        // `resolve_id(...)` hits. Idempotent: skip if already tracked
        // (re-create of the same file).
        {
            let mut docs = self.documents.lock().expect("documents lock");
            if !docs.iter().any(|(u, _)| *u == doc_id) {
                docs.push((doc_id, file_path.clone()));
            }
        }
    }

    async fn delete_document(&self, file_name: &str) {
        use holon_filesystem::FileSystem;
        let file_path = self.org_root().join(file_name);
        FileSystem::remove(self.org_fs().as_ref(), &file_path)
            .await
            .unwrap_or_else(|e| {
                panic!("[SutAppLifecycle::delete_document] remove {file_name} failed: {e:#}")
            });

        // Inverse of `create_document`'s poll: wait for the page block whose
        // title is the file stem to VANISH from `block_raw`. The removal went
        // through the bare fs port — the harness analog of the user deleting
        // the file OUTSIDE Holon (the scenario the prod bug was observed in) —
        // and the in-memory fs emitted a `Remove` change, so the production
        // file sync takes the blocks of the vanished path out of the store.
        // Fail loud on timeout — it means that this regressed and
        // blocks linger after an external deletion.
        let stem = std::path::Path::new(file_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(file_name)
            .to_string();
        let timeout = Duration::from_secs(5);
        let start = std::time::Instant::now();
        loop {
            if !self
                .all_blocks()
                .await
                .into_iter()
                .any(|b| b.title() == stem)
            {
                break;
            }
            assert!(
                start.elapsed() < timeout,
                "[SutAppLifecycle::delete_document] timeout: the doc block (title {stem:?}) is \
                 still in the block set 5s after removing {file_name} — prod is not deleting \
                 blocks when an org file is deleted outside Holon (regression of \
                 the file sync)"
            );
            self.converge(timeout, "SutAppLifecycle::delete_document")
                .await;
        }

        assert!(
            !FileSystem::exists(self.org_fs().as_ref(), &file_path),
            "[SutAppLifecycle::delete_document] {file_name} exists again after its blocks \
             vanished — a projection writer recreated a file the user deleted"
        );

        // Untrack the doc so later file-seam lookups don't resolve a dead path.
        self.documents
            .lock()
            .expect("documents lock")
            .retain(|(_, p)| *p != file_path);
    }

    async fn rename_document(&self, old_file_name: &str, new_file_name: &str) {
        use holon_filesystem::FileSystem;
        // A user renames `A.org` -> `B.org`. The `FileChange` port now carries
        // an ATOMIC `Rename { from }` kind (`change_source.rs`), and the
        // in-memory fs's `rename` emits exactly that single event on `B`
        // carrying `A` as `from`. The org sync loop routes it to
        // `FileSyncController::on_file_renamed`, which re-homes the doc WITHOUT
        // a delete-then-create window: the doc keeps its `#+ID:`, its file
        // record / alias moves to `B`, and its page retitles to the new file
        // stem (the file-move spec). No Remove(A) half fires, so the old
        // `on_file_deleted` cascade-over-delete never triggers and the doc is
        // never double-homed — the atomic path both the reference and the SUT
        // now share, which un-parks the `doc-file-rename` keystone case.
        let old_path = self.org_root().join(old_file_name);
        let new_path = self.org_root().join(new_file_name);
        if let Some(parent) = new_path.parent() {
            self.org_fs().mkdir_all(parent);
        }
        FileSystem::rename(self.org_fs().as_ref(), &old_path, &new_path)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "[SutAppLifecycle::rename_document] rename {old_file_name} ->                      {new_file_name} failed: {e:#}"
                )
            });
        self.settle_block_id_set("rename_document(atomic-rename)")
            .await;
        // Track the doc's new home so later file-seam lookups resolve it.
        {
            let mut docs = self.documents.lock().expect("documents lock");
            for entry in docs.iter_mut() {
                if entry.1 == old_path {
                    entry.1 = new_path.clone();
                }
            }
        }
    }

    async fn concurrent_schema_init(&self) {
        // Ported from the E2ESut/`SutHandle` impl: the regression this guards
        // is the double-`ensure_navigation_schema` "database is locked" bug —
        // sequential schema ops (each `query_and_watch` creates a matview) must
        // NOT lock the DB. The test's only ASSERTION is the absence of a
        // "database is locked" error; other errors (e.g. transient "Database
        // schema changed" from concurrent IVM) are tolerated. `apply_to_ref` is
        // a no-op, so this must not perturb the compared projections — the
        // watches created here are anonymous (`None` query id), not the named
        // watches `SutWatchRegister`/`inv-active-watches-match-ref` track.
        let engine = self.engine();
        for i in 0..3 {
            let prql =
                format!("from block_raw | select {{id, content}} | filter id != \"dummy-{i}\" ");
            let sql = engine
                .compile_to_sql(&prql, QueryLanguage::HolonPrql)
                .expect("ConcurrentSchemaInit: PRQL compilation should succeed");
            if let Err(e) = engine
                .query_and_watch(sql, std::collections::HashMap::new(), None)
                .await
            {
                let error_str = format!("{e:?}");
                assert!(
                    !error_str.contains("database is locked"),
                    "DATABASE LOCK BUG: sequential query_and_watch {i} hit 'database is locked' — \
                     ensure_navigation_schema is being called concurrently again: {error_str}"
                );
            }
        }
        for _ in 0..2 {
            if let Err(e) = engine
                .execute_query(
                    "SELECT id FROM block_raw LIMIT 1".to_string(),
                    std::collections::HashMap::new(),
                    None,
                )
                .await
            {
                let error_str = format!("{e:?}");
                assert!(
                    !error_str.contains("database is locked"),
                    "DATABASE LOCK BUG: sequential simple query hit 'database is locked': \
                     {error_str}"
                );
            }
        }
    }

    async fn reboot_with_backlog_held(&self) {
        self.reboot_through(RebootGap::BacklogHeld).await;
    }

    async fn crash_restart(
        &self,
        doc: &EntityUri,
        retitle_while_down: Option<&holon_pbt_core::types::RetitleWhileDown>,
    ) {
        unreachable!(
            "the composed harness applies a crash of {doc} (retitle {retitle_while_down:?}) as a \
             reboot, with the model's owed write-back"
        )
    }

    async fn reboot_after_upgrade(&self) {
        self.reboot_through(RebootGap::FunctionSetChanged).await;
    }

    async fn reboot_while_database_held(&self) {
        self.reboot_through(RebootGap::DatabaseHeld).await;
    }

    async fn release_database_and_restart(&self) {
        self.reboot_through(RebootGap::DatabaseReleased).await;
    }

    async fn release_backlog(&self) {
        self.org_fs().release_reads_with_extension("cook");
        let wedge = crate::pbt::invariants::bodies::settle_budget::wedge_deadline();
        self.converge(wedge, "release_backlog").await;
    }

    async fn assert_epoch_flip_rejected(&self) {
        self.reboot_through(RebootGap::EpochFlipRejected).await;
    }

    async fn assert_second_writer_refused(&self) {
        crate::test_environment::run_second_writer_refusal_check(
            self.store.temp.path(),
            &self.store.vault_root,
        )
        .await;
    }
}

/// `SutFixtureFs` over the headless component — the org-file fixture rung.
/// Only `write_org_file` is realized: it writes rendered org into the session's
/// watched `org_root` (the production `FileSyncController` watcher ingests it,
/// the same path `create_document` exercises), which is what makes
/// `WriteOrgFile` — and with it the advice-rule minting arm (ADR 0022 step 4) —
/// reachable in the composed keystone at all. The other four fixture ops
/// (`create_directory`, `git_init`, `jj_git_init`, `create_stale_loro`) back
/// transitions that are all gated on `!app_started`; the composed keystone's
/// oracle boots pre-started (`build_started_ref`), so they can never be
/// dispatched here — fail loud if that ever changes (same convention as
/// `start_app` above).
#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutFixtureFs for HeadlessFrontendComponent {
    async fn write_org_file(&self, filename: &str, content: &str) {
        use holon_filesystem::FileSystem;
        let file_path = self.org_root().join(filename);
        if let Some(parent) = file_path.parent() {
            self.org_fs().mkdir_all(parent);
        }
        FileSystem::write(self.org_fs().as_ref(), &file_path, content.as_bytes())
            .await
            .unwrap_or_else(|e| {
                panic!("[SutFixtureFs::write_org_file] write {filename} failed: {e:#}")
            });

        // Wait for the watcher ingest to mint the doc-page block (title == file
        // stem — `WriteOrgFile::apply_to_ref` gives the oracle page the same
        // content), mirroring `SutAppLifecycle::create_document`'s poll; then
        // settle the full block id-set so the content blocks landed too.
        let stem = std::path::Path::new(filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(filename)
            .to_string();
        let timeout = Duration::from_secs(5);
        // The ingest of one file grows with its size and marks the file's
        // change processed only once the whole file landed.
        self.converge_until(
            crate::pbt::convergence::Patience::WhileProgressing {
                stall: crate::pbt::composed::wide_e2e::BULK_SETTLE_STALL,
                ceiling: crate::pbt::composed::wide_e2e::BULK_SETTLE_CEILING,
            },
            "SutFixtureFs::write_org_file",
        )
        .await;
        let doc_id = crate::polling::wait_woken(
            &format!(
                "[SutFixtureFs::write_org_file] the doc block (title {stem:?}) lands in \
                 block_raw after writing {filename}"
            ),
            timeout,
            self.store_wake(),
            || async {
                match self
                    .all_blocks()
                    .await
                    .into_iter()
                    .find(|b| b.title() == stem)
                {
                    Some(b) => crate::polling::Probe::Reached(b.id),
                    None => crate::polling::Probe::NotYet("no block with that title".into()),
                }
            },
        )
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
        self.settle_projections("write_org_file").await;

        // Track the doc for later file-seam lookups (BulkExternalAdd / External
        // ApplyMutation) — idempotent for a same-file rewrite.
        let mut docs = self.documents.lock().expect("documents lock");
        if !docs.iter().any(|(u, _)| *u == doc_id) {
            docs.push((doc_id, file_path));
        }
    }

    async fn create_directory(&self, path: &str) {
        unimplemented!(
            "[SutFixtureFs::create_directory] CreateDirectory is `!app_started`-gated and the \
             composed oracle boots pre-started — unreachable until a deferred-boot increment \
             lands (path: {path})"
        );
    }

    async fn git_init(&self) {
        unimplemented!(
            "[SutFixtureFs::git_init] GitInit is `!app_started`-gated and the composed oracle \
             boots pre-started — unreachable until a deferred-boot increment lands"
        );
    }

    async fn jj_git_init(&self) {
        unimplemented!(
            "[SutFixtureFs::jj_git_init] JjGitInit is `!app_started`-gated and the composed \
             oracle boots pre-started — unreachable until a deferred-boot increment lands"
        );
    }

    async fn create_stale_loro(
        &self,
        org_filename: &str,
        _: holon_pbt_core::types::LoroCorruptionType,
    ) {
        unimplemented!(
            "[SutFixtureFs::create_stale_loro] CreateStaleLoro is `!app_started`-gated and the \
             composed oracle boots pre-started — unreachable until a deferred-boot increment \
             lands (file: {org_filename})"
        );
    }
}

#[async_trait::async_trait(?Send)]
impl SutErrorLog for HeadlessFrontendComponent {
    /// Failed op dispatches on the SAME production `FrontendSession`
    /// publish-error tracker `E2ESut` read.
    async fn app_error_count(&self) -> usize {
        self.session().app_error_count()
    }

    /// The documents resolved at boot — context for the failure message.
    async fn app_error_context(&self) -> Vec<String> {
        self.documents
            .lock()
            .expect("documents lock")
            .iter()
            .map(|(uri, _)| uri.to_string())
            .collect()
    }
}

// Direct gesture-write trait impls over the component's OWN headless driver —
// thin wrappers on the `*_via` bodies. Registered CapMaps route these caps
// through `DriverBoundFrontendWrite` (`register_gesture_writes`); these direct
// impls exist for the make-or-break PROBE tests (and the `assert_cap_union`
// compile check) that exercise the component directly rather than through a
// composed `CapMap`. Same bodies, bound to `self.driver()`, so the gesture
// still has ONE implementation — the `*_via` body — whichever way it is
// reached.
#[async_trait::async_trait(?Send)]
impl SutFocusWrite for HeadlessFrontendComponent {
    // ALLOW(unused_param): region is fixed to main by the click-driven focus
    // path
    async fn apply_navigate_focus(&self, _region: CapRegion, id: &EntityUri) {
        self.apply_navigate_focus_via(self.driver().as_ref(), id)
            .await;
    }

    async fn apply_focus_editable_text(&self, id: &EntityUri) {
        self.apply_focus_editable_text_via(self.driver().as_ref(), id)
            .await;
    }
}

#[async_trait::async_trait(?Send)]
impl SutMutate for HeadlessFrontendComponent {
    async fn toggle_state(&self, block_id: &EntityUri, new_state: CycleTarget) {
        self.toggle_state_via(self.driver().as_ref(), block_id, new_state)
            .await;
    }
}

#[async_trait::async_trait(?Send)]
impl SutEditorMirrorWrite for HeadlessFrontendComponent {
    async fn apply_type_chars(&self, text: &str) {
        self.apply_type_chars_via(self.driver().as_ref(), text)
            .await;
    }

    async fn apply_delete_backward(&self, count: usize) {
        self.apply_delete_backward_via(self.driver().as_ref(), count)
            .await;
    }

    async fn apply_move_cursor(&self, byte_position: usize) {
        self.apply_move_cursor_via(self.driver().as_ref(), byte_position)
            .await;
    }
}

impl CapProvider for HeadlessFrontendComponent {
    /// Backward-compatible entry: the non-gesture caps PLUS the gesture-write
    /// caps bound to this component's OWN headless driver. Direct callers
    /// (lib slices that build a CapMap via `Config`/`register` and never
    /// attach a window) get the full set. The composed builder instead
    /// calls [`Self::register_non_gesture`] +
    /// [`GestureWriteSource::register_gesture_writes`] separately so the
    /// windowed `DriverPlacement::Deferred` base can withhold the gesture
    /// rung until a window exists (§8.12 insert-only overlay).
    fn register(self: Arc<Self>, caps: &mut CapMap) {
        let driver = self.driver();
        self.clone().register_non_gesture(caps);
        self.register_gesture_writes(caps, driver);
    }
}

impl HeadlessFrontendComponent {
    /// Every cap this component provides EXCEPT the driver-bound gesture-write
    /// family (`SutBlockTreeWrite`/`SutFocusWrite`/`SutEditorMirrorWrite`/
    /// `SutMutate`), which is enumerated once in
    /// [`GestureWriteSource::register_gesture_writes`]. Split out
    /// so `DriverPlacement` can gate the gesture rung (the windowed base
    /// registers the reads/projections here and inserts the gesture writes
    /// only once a window exists).
    pub(crate) fn register_non_gesture(self: Arc<Self>, caps: &mut CapMap) {
        caps.insert(self.clone() as Arc<dyn SutErrorLog>);
        caps.insert(self.clone() as Arc<dyn SutRenderer>);
        caps.insert(self.clone() as Arc<dyn SutExpandedRender>);
        caps.insert(self.clone() as Arc<dyn SutViewSelection>);
        caps.insert(self.clone() as Arc<dyn SutBackend>);
        caps.insert(self.clone() as Arc<dyn SutOrderKeys>);
        // The engine behind this component is the one that opens keyed
        // watches, so it is the one that can say which membership rows no
        // live watch owns.
        caps.insert(self.clone() as Arc<dyn holon_pbt_core::capabilities::SutWatchContext>);
        // ADR 0032 net totality: this component owns the production dispatcher,
        // so it is the one that can answer both "what does the net describe"
        // and "what did this run fire".
        caps.insert(self.clone() as Arc<dyn crate::pbt::net_cap::SutDerivedNet>);
        caps.insert(self.clone() as Arc<dyn SutWatch>);
        caps.insert(self.clone() as Arc<dyn SutOrgRead>);
        // `SutAdviceMatview` — the SQL-level advice twin's SUT read. Selecting
        // `inv-advice-matview-matches-ref` here is intended (unlike
        // `SutSqlProjection` below): the twin must run wherever the block
        // matviews do so the driver-ladder localization (matview twin green vs
        // weave red) holds. Pre-step-6 it observes no `advice_rule_%` matview.
        caps.insert(self.clone() as Arc<dyn SutAdviceMatview>);
        // `SutNavHistoryWrite` (go_home) — selection-neutral write cap (no
        // invariant `Needs` it), it just lets the `NavigateHome` transition
        // drive this component through `apply_to_sut(&mut CapMap)`.
        // `SutSqlProjection` is deliberately NOT registered here (it would
        // newly select `block_content_sql`); the navigation slice adds it on
        // its own CapMap.
        caps.insert(self.clone() as Arc<dyn SutNavHistoryWrite>);
        // `SutWatchRegister` (setup_watch) — same selection-neutral rationale:
        // no invariant `Needs` a write cap; it lets the `SetupWatch` transition
        // drive this component's production reactive watch surface through
        // `apply_to_sut(&mut CapMap)` (SutHandle decomposition INC 3). The
        // watch *read* cap (`SutWatch`) is already registered above, so a slice
        // that also supplies `RefWatch` makes the B5 watch invariants bite over
        // a composed-driven watch.
        caps.insert(self.clone() as Arc<dyn SutWatchRegister>);
        // A1 drive caps (E3 provider-gap port): `SutViewControl` (SwitchView),
        // `SutMcpEmit` (EmitMcpData), `SutHistoryWrite` (Undo/Redo). All
        // selection-neutral write caps — no invariant `Needs` them; they let
        // the corresponding transitions drive this component through
        // `apply_to_sut(&mut CapMap)` on the path to retiring `E2ESut` as the
        // SUT.
        caps.insert(self.clone() as Arc<dyn SutViewControl>);
        caps.insert(self.clone() as Arc<dyn SutMcpEmit>);
        caps.insert(self.clone() as Arc<dyn SutHistoryWrite>);
        // A2 nav-history drive cap (NavigateBack/Forward, PinBlock, UnpinBlock)
        // over the production navigation provider ops via the headless session
        // — same selection-neutral rationale (no invariant `Needs` it).
        caps.insert(self.clone() as Arc<dyn SutNavHistoryDrive>);
        // `SutSeamMutate` over the live `FileSyncController`: the real composed
        // home for `ApplyMutation`'s External (org) arm and `BulkExternalAdd`,
        // un-narrowing both onto any frontend CapMap. A write cap (no invariant
        // `Needs` it), safe here.
        caps.insert(self.clone() as Arc<dyn SutSeamMutate>);
        caps.insert(self.clone() as Arc<dyn holon_pbt_core::capabilities::SutWriteFaults>);
        // `SutBlockCreate` (CreateBlockUnderFocus) — creation-slot gesture over
        // this component's own `ReactiveEngineDriver` commit seam. A write cap
        // (no invariant `Needs` it); its presence makes the WP-E creation-slot
        // create cap-feasible on any frontend CapMap, so the transition
        // auto-narrows to configs whose default layout renders the
        // `creation_slot: true` collection.
        caps.insert(self.clone() as Arc<dyn SutBlockCreate>);
        // `SutAppLifecycle` (CreateDocument) — selection-neutral lifecycle cap
        // (no invariant `Needs` it); lets the `CreateDocument` transition mint
        // a doc through `apply_to_sut(&mut CapMap)`. Only `create_document` is
        // realized; the other lifecycle methods fail loud (not in any composed
        // alphabet yet). This is the seam-rebuild entry point — the
        // synthetic→real doc-uri mapping is the harness's generic per-tick
        // reconcile, not E2ESut's `block_tree_post_action`.
        caps.insert(self.clone() as Arc<dyn SutAppLifecycle>);
        // `SutDispatchHold` — a write cap no invariant `Needs`; its transitions
        // are hand-authored only.
        caps.insert(self.clone() as Arc<dyn SutDispatchHold>);
        // `SutMatviews` — the IVM-vs-recompute differential read for
        // `inv-matview-consistent-with-recompute`. Registered wherever the
        // block matviews live (this component's real Turso projection) so the
        // differential runs on the same slice that maintains them.
        caps.insert(self.clone() as Arc<dyn SutMatviews>);
        // `SutReadModel` — the read-model/live/SQL three-way for
        // `inv-view-model-matches-store-at-quiescence`. Present EXACTLY when a
        // Loro projection exists to publish a read model: a frontend booted
        // with Loro off has nothing to compare, and registering the cap there
        // made the invariant report "engaged and Ok" against an empty triple —
        // agreement and vacuity are indistinguishable in the summary.
        if self.publishes_a_read_model() {
            caps.insert(self.clone() as Arc<dyn SutReadModel>);
            caps.insert(self.clone() as Arc<dyn SutEngineViews>);
        } else {
            // An ARMED red-vector seam with no read model to break would sail
            // through as a deselect. That is the failure mode the seam exists
            // to expose, so refuse the run instead.
            assert!(
                std::env::var("HOLON_PBT_VIEWMODEL_STALE").is_err(),
                "HOLON_PBT_VIEWMODEL_STALE is armed but this slice booted no Loro projection, so \
                 there is no read model for the seam to withhold rows from and \
                 inv-view-model-matches-store-at-quiescence would DESELECT — a green run that \
                 proves nothing. Draw a slice that boots Loro, or unset the seam."
            );
        }
        caps.insert(self.clone() as Arc<dyn SutFsWrites>);
        caps.insert(self.clone() as Arc<dyn SutOrgRender>);
        // The home-profile binding, read through production's resolver.
        caps.insert(self as Arc<dyn SutHomeProfile>);
    }
}

impl HeadlessFrontendComponent {
    /// The driver-parameterized registration of the gesture-write cap family —
    /// the ONE place that enumerates which caps are gesture writes. Given a
    /// `UserDriver`, it binds all of them to that driver: the headless base
    /// passes its own `ReactiveEngineDriver` (§8.11 VM rung); the windowed
    /// overlay passes the live window's `GpuiUserDriver`/`SimUserDriver`
    /// (§8.11 highest-available). Both go through the SAME production
    /// keystroke/click/toggle bodies via [`DriverBoundFrontendWrite`] — only
    /// the driver changes. This is the insert-only realization the §8.12
    /// C-3 windowed repoint wants: the deferred base registers none of
    /// these, the overlay `insert`s them once.
    pub(crate) fn register_gesture_writes(
        self: Arc<Self>,
        caps: &mut CapMap,
        driver: Arc<dyn UserDriver>,
    ) {
        use crate::pbt::op_write_cap::OpDispatchWriter;
        // `SutBlockTreeWrite`: the production keystroke pipeline over `driver`
        // when a reconcile resolver is wired (the composed/windowed builder
        // shares one so a split-minted id maps oracle→real). When no resolver
        // is set — the fixed-id lib slices that build via `register` and never
        // mint — fall back to the plain `OpDispatchWriter` dispatch floor
        // (behaviour-identical to the former default), so
        // `keystroke_writer_with`'s fail-loud resolver assert never trips here.
        //
        // `KeystrokeBlockTreeWriter::apply_split_block` converts its byte
        // position to `right` presses against the block's editable
        // `MutableText`, resolved through the `BlockCellRegistry` — which only
        // the cell editor leg installs. So the dispatch leg (SqlOnly, and Loro
        // under GPUI's no-cell wiring) takes the dispatch floor; advertising
        // the keystroke writer there would fail mid-run with "no editable
        // content cell".
        let cells_wired = self.reactive().cell_registry_wired();
        let block_tree: Arc<dyn SutBlockTreeWrite> = match self.resolver.get() {
            Some(_) if cells_wired => Arc::new(self.keystroke_writer_with(driver.clone())),
            // The dispatch floor still has to share the runner's id map: a
            // `split_block` op mints a NEW id, and the per-tick reconcile pairs
            // the oracle's synthetic id to it through exactly this resolver.
            // The dispatch floor rides the FRONTEND seam, not the bare op
            // engine: `dispatch_intent_sync` is what applies `split_block`'s
            // focus response, so the SUT's focused block follows the split the
            // way the desktop app's does — and the way the oracle's
            // `set_focus` + `open_active_editor` already model.
            Some(resolver) => Arc::new(OpDispatchWriter::with_frontend(
                self.reactive(),
                driver.clone(),
                resolver.clone(),
            )),
            None => Arc::new(OpDispatchWriter::new(self.engine())),
        };
        caps.insert(block_tree);
        // `SutFocusWrite`/`SutEditorMirrorWrite`/`SutMutate`: the driver-bound
        // shim that delegates to the component's `*_via` bodies (sidebar-click
        // focus, editor keystrokes, `state_toggle` clicks) so the whole family
        // rides ONE driver. `SutEditorMirrorWrite` is hosted in BOTH storage
        // modes: a keystroke routes through `HeadlessEditorMirror`'s cell-free
        // `EditorViewModel` → `vm_commit_edit` → `set_field("content")`, which
        // is exactly the sink production GPUI uses when no Loro cell is
        // attached (`crdt.enabled = false`, the SqlOnly opt-out). Withholding
        // it here left that mode's typing path with zero keystone coverage
        // (tasks #20/#52).
        let shim = Arc::new(DriverBoundFrontendWrite::new(self.clone(), driver));
        caps.insert(shim.clone() as Arc<dyn SutFocusWrite>);
        caps.insert(shim.clone() as Arc<dyn SutEditorMirrorWrite>);
        caps.insert(shim as Arc<dyn SutMutate>);
    }
}

/// Rebinds the frontend's gesture-write caps ([`SutFocusWrite`],
/// [`SutEditorMirrorWrite`], [`SutMutate`]) onto a chosen [`UserDriver`] by
/// delegating every method to the base [`HeadlessFrontendComponent`]'s
/// driver-parameterized `*_via` bodies — the sidebar-click / editor-keystroke /
/// `state_toggle`-click logic is driver-invariant, so no logic is
/// re-implemented, only the driver is swapped. Used for BOTH the headless base
/// (driver = the component's own `ReactiveEngineDriver`) and the
/// windowed overlay (driver = the window's `GpuiUserDriver`/`SimUserDriver`),
/// §8.12 C-3.
///
/// [`SutMutate`]: holon_pbt_core::capabilities::SutMutate
pub(crate) struct DriverBoundFrontendWrite {
    base: Arc<HeadlessFrontendComponent>,
    driver: Arc<dyn UserDriver>,
}

impl DriverBoundFrontendWrite {
    pub(crate) fn new(base: Arc<HeadlessFrontendComponent>, driver: Arc<dyn UserDriver>) -> Self {
        Self { base, driver }
    }
}

#[async_trait::async_trait(?Send)]
impl SutFocusWrite for DriverBoundFrontendWrite {
    // ALLOW(unused_param): region is fixed to main by the click-driven focus
    // path
    async fn apply_navigate_focus(&self, _region: CapRegion, id: &EntityUri) {
        self.base
            .apply_navigate_focus_via(self.driver.as_ref(), id)
            .await;
    }

    async fn apply_focus_editable_text(&self, id: &EntityUri) {
        self.base
            .apply_focus_editable_text_via(self.driver.as_ref(), id)
            .await;
    }
}

#[async_trait::async_trait(?Send)]
impl SutEditorMirrorWrite for DriverBoundFrontendWrite {
    async fn apply_type_chars(&self, text: &str) {
        self.base
            .apply_type_chars_via(self.driver.as_ref(), text)
            .await;
    }

    async fn apply_delete_backward(&self, count: usize) {
        self.base
            .apply_delete_backward_via(self.driver.as_ref(), count)
            .await;
    }

    async fn apply_move_cursor(&self, byte_position: usize) {
        self.base
            .apply_move_cursor_via(self.driver.as_ref(), byte_position)
            .await;
    }
}

#[async_trait::async_trait(?Send)]
impl SutMutate for DriverBoundFrontendWrite {
    async fn toggle_state(&self, block_id: &EntityUri, new_state: CycleTarget) {
        self.base
            .toggle_state_via(self.driver.as_ref(), block_id, new_state)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use holon_api::EntityName;
    use holon_api::Value;
    use holon_loro::DocScope;

    use super::*;

    /// A0 make-or-break PROBE (full-mode peer mesh): when the headless frontend
    /// boots with Loro ON (the `full_headless` shape), does its DI injector
    /// eventually resolve a `LoroSyncControllerHandle`, and is the controller
    /// watching the SAME global doc the builder's Loro arm reads? Resolution is
    /// RACE-prone (`without_wait()` → spawned `post_ready_work`,
    /// `wiring.rs:360`), so this POLLS for readiness rather than
    /// snapshotting — a flaky one-shot `assert Ok` would be the wrong
    /// probe. If the handle never resolves headless, full-mode peer
    /// projection has no controller and Part A must fall back to an
    /// explicit `project()` drive (don't fake it — surface the absence).
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_loro_sync_controller_resolves_after_boot() {
        const TREE_ORG: &str = "#+ID: structural-page\n* parent\n:PROPERTIES:\n:ID: \
                                parent\n:END:\n* c1\n:PROPERTIES:\n:ID: c1\n:END:\n";
        let comp = HeadlessFrontendComponent::new_with_loro(
            &[("structural-page.org", TREE_ORG)],
            Duration::from_millis(300),
            true, // Loro ON — full_headless shape
        )
        .await;

        // Readiness wait: the spawned start task first awaits `ready_signal`,
        // then resolves the handle (`wiring.rs:350-362`). Poll up to ~2s.
        let mut handle = None;
        for _ in 0..40 {
            if let Some(h) = comp.loro_sync_handle() {
                handle = Some(h);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            handle.is_some(),
            "[A0-probe] LoroSyncControllerHandle never resolved headless within 2s — full-mode \
             peer projection has no controller; fall back to explicit project()"
        );
        eprintln!("[A0-probe] sync controller handle resolved headless ✓");

        // The Loro authority store the controller watches must be the
        // cached/shared global doc (so a peer import into it wakes the
        // controller). Two reads of `get_doc(Global)()` must return the SAME
        // doc (not a fresh one each call).
        let store = comp
            .loro_doc_store()
            .expect("[A0-probe] loro_doc_store present when Loro on");
        let doc_a = store
            .get_doc(DocScope::Global)
            .await
            .expect("[A0-probe] global doc #1");
        let doc_b = store
            .get_doc(DocScope::Global)
            .await
            .expect("[A0-probe] global doc #2");
        assert!(
            Arc::ptr_eq(&doc_a, &doc_b),
            "[A0-probe] get_doc(Global)() must return the cached doc (same Arc), else a peer \
             import would not wake the controller"
        );
        eprintln!("[A0-probe] global doc is cached/shared ✓");
    }

    // ── ADR 0024 §6 capstone: the AdvanceDay property as a directed test
    // ──────
    //
    // Boots the real headless frontend over the FULL journal rule (trigger
    // joins the `clock` relation, action is `holon_rule`) with an INJECTED fake
    // clock, then drives day-rollover through `SutClockAdvance` and asserts the
    // §6 invariant directly: N advances spanning D distinct days ⇒ exactly D
    // journal day-blocks (one per day, deterministic id), re-ticking the same
    // day adds nothing, and each journal block is ordinary content (not
    // program-marked). This exercises the whole prod path — injected clock →
    // scheduler reconcile → clock CDC → journal trigger matview → action
    // watcher → `block.create` with a WP2 deterministic id — so the composed
    // generator rolling few AdvanceDay steps never leaves the property
    // un-driven.

    /// A fixed local-noon millis for `y-m-d`, timezone-robust (noon UTC lands
    /// on the same civil date from UTC-12..+12), so the boot day is
    /// deterministic regardless of the test host's TZ.
    fn noon_millis(y: i32, m: u32, d: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
    }

    /// The journal DAY children under `block:journals`: `(id, name)` pairs
    /// whose `name` parses as a `YYYY-MM-DD` date. Excludes the rule's
    /// source blocks and the `Journal Auto-Create` heading (also children
    /// of `block:journals`, but not date-named).
    async fn journal_day_children(comp: &HeadlessFrontendComponent) -> Vec<(String, String)> {
        // ORG/RENDER truth: a heading's text IS its `content` — the date the
        // action creates lands in the block's top-level `content` column (not a
        // `name` property), so it renders as a non-empty row and
        // org-round-trips to a `* <date>` headline (Bug-3 ORACLE fix). Read
        // `content` here.
        let rows = comp
            .engine()
            .db_handle()
            .query(
                "SELECT id, content FROM block_raw WHERE parent_id = 'block:journals'",
                std::collections::HashMap::new(),
            )
            .await
            .expect("journal children query");
        rows.iter()
            .filter_map(|r| {
                let id = r.get("id").and_then(|v| v.as_string())?.to_string();
                let content = r.get("content").and_then(|v| v.as_string())?.to_string();
                holon_api::CalendarDate::parse(&content)
                    .ok()
                    .map(|_| (id, content))
            })
            .collect()
    }

    /// Poll until the journal day-block count reaches `expected` (the rule
    /// fires asynchronously off the CDC path), failing loud on timeout with
    /// the current rows so a divergence is legible.
    async fn wait_for_journal_days(
        comp: &HeadlessFrontendComponent,
        expected: usize,
        timeout: Duration,
    ) -> Vec<(String, String)> {
        crate::polling::wait_woken(
            &format!("{expected} journal day-blocks"),
            timeout,
            comp.store_wake(),
            || async {
                let days = journal_day_children(comp).await;
                if days.len() == expected {
                    crate::polling::Probe::Reached(days)
                } else {
                    crate::polling::Probe::NotYet(format!("{} days: {days:?}", days.len()))
                }
            },
        )
        .await
        .unwrap_or_else(|hung| panic!("{hung}"))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn advance_day_fires_one_journal_per_distinct_day_idempotently() {
        use holon_pbt_core::capabilities::SutClockAdvance;

        let boot_ms = noon_millis(2026, 1, 15);
        let clock = Arc::new(holon_api::TestClock::new(boot_ms));
        let boot_date = holon_api::CalendarDate::from_clock(clock.as_ref()).ymd();

        // The journal auto-create RULE (trigger + action) is now seeded on
        // every boot by prod's `build_default_layout_blocks` (dogfood #4 fix),
        // so this test boots on a BARE `Journals.org` shell and exercises the
        // SHIPPED programmatic rule — no disk rule org (which would double-seed
        // the same `block:journals::{trigger,action}::0` ids under a second
        // heading).
        let comp = HeadlessFrontendComponent::new_with_clock(
            &[("Journals.org", "#+ID: journals\n")],
            Duration::from_millis(500),
            false, // SqlOnly-shaped: no Loro. The rule path is storage-agnostic.
            clock.clone(),
        )
        .await;

        // Boot fired the rule once for the boot day.
        let boot_days = wait_for_journal_days(&comp, 1, Duration::from_secs(10)).await;
        assert_eq!(boot_days[0].1, boot_date, "boot journal is the boot day");
        eprintln!("[advance-day] boot day journal: {boot_days:?}");

        // ORACLE (Bug-3): the created journal block carries the date in
        // `content` — org/render truth, a heading's text IS its content — so it
        // renders as a NON-EMPTY row and org-round-trips to `* <date>`, with NO
        // stray `name` property. `journal_day_children` already read `content`;
        // assert the storage shape directly, then assert the production org
        // render.
        let boot_id = boot_days[0].0.clone();
        let shape = comp
            .engine()
            .db_handle()
            .query(
                &format!(
                    "SELECT content, properties FROM block_raw WHERE id = '{}'",
                    boot_id.replace('\'', "''")
                ),
                std::collections::HashMap::new(),
            )
            .await
            .expect("boot journal shape query");
        let shape_row = shape.first().expect("boot journal row present");
        assert_eq!(
            shape_row.get("content").and_then(|v| v.as_string()),
            Some(boot_date.as_str()),
            "journal date must live in `content` (renders as a non-empty row), not empty"
        );
        let has_name_prop = match shape_row.get("properties") {
            Some(Value::Object(m)) => m.contains_key("name"),
            Some(other) => other
                .as_json_value()
                .and_then(|j| j.get("name").cloned())
                .is_some(),
            None => false,
        };
        assert!(
            !has_name_prop,
            "journal block must NOT carry a `name` property — Bug-3: the date belongs in content"
        );

        // LogSeq-parity daily-note ruling (2026-07-19): the day-block is
        // emitted as a PAGE-file child of the journals shell (`place:
        // page(journals)`), so it is `Page`-tagged and DE-INLINED from the
        // `Journals.org` companion (the `get_blocks` CTE excludes `Page`-tagged
        // children). Assert the store tag + the companion de-inline. (Own-file
        // materialization into `Journals/{date}.org` is asserted at the
        // composed-keystone layer where the full writeback stack runs; this
        // headless component exercises the store + companion-render facet.)
        {
            use holon_pbt_core::capabilities::SutOrgRender;
            let tag_rows = comp
                .engine()
                .db_handle()
                .query(
                    &format!(
                        "SELECT tag FROM block_tags WHERE block_id = '{}'",
                        boot_id.replace('\'', "''")
                    ),
                    std::collections::HashMap::new(),
                )
                .await
                .expect("boot journal tag query");
            assert!(
                tag_rows
                    .iter()
                    .any(|r| r.get("tag").and_then(|v| v.as_string()) == Some("Page")),
                "boot journal must be Page-tagged (place: page(journals)); tags={tag_rows:?}"
            );
            let pairs = comp.snapshot_org_render_pairs(&Default::default()).await;
            let (_, _, journals_render) = pairs
                .iter()
                .find(|(path, _, _)| path.ends_with("Journals.org"))
                .expect("Journals.org is a tracked org doc");
            assert!(
                !journals_render.contains(&format!("* {boot_date}")),
                "day page must be DE-INLINED from the Journals.org companion (it owns its own \
                 page-file), got:\n{journals_render}"
            );
            assert!(
                !journals_render.contains(":name:"),
                "journal block must not org-render a `:name:` property drawer:\n{journals_render}"
            );
        }

        // WP2 / Fork A (LogSeq-parity daily-note ruling 2026-07-19): the day is
        // a `Page` emitted via `place: page(journals)`, so its id is the
        // CANONICAL page identity `PageId::for_path("Journals/<date>")` — a
        // name-based UUIDv5 of the name-chain, IDENTICAL to what org-ingest /
        // `convert_block_to_page` / wiki-link resolution assign to a page
        // nested under `journals`. So `[[Journals/<date>]]` resolves to the
        // very page the rule mints. Reproduce it and assert it matches — the
        // convergence-by-naming property (and the link-target-identity
        // property) the whole capstone now rests on.
        let expect_id_for = |date: &str| -> String {
            holon_api::link_parser::PageId::for_path(&format!("Journals/{date}"))
                .expect("journal page path is well-formed")
                .as_str()
                .to_string()
        };
        assert_eq!(
            boot_days[0].0,
            expect_id_for(&boot_date),
            "boot journal page carries the canonical PageId::for_path(\"Journals/<date>\") id"
        );

        // Journal day-blocks are ORDINARY content (WP3): not source/program
        // blocks. The asset's display query and render legitimately live as
        // source children of the page — exclude those ids; anything ELSE
        // source-typed under journals is a rule output gone wrong.
        let display = crate::pbt::journals_asset::display_ids()
            .iter()
            .map(|id| format!("'{}'", id.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        let program_rows = comp
            .engine()
            .db_handle()
            .query(
                &format!(
                    "SELECT id FROM block_raw WHERE parent_id = 'block:journals' AND content_type \
                     = 'source' AND id NOT IN ({display})"
                ),
                std::collections::HashMap::new(),
            )
            .await
            .expect("program-child query");
        assert!(
            program_rows.is_empty(),
            "journal day-blocks must be ordinary content, none program/source-marked"
        );

        // (The boot day's id was already proven to equal the canonical
        // `PageId::for_path("Journals/<date>")` above — the deterministic,
        // name-based, replica-convergent identity, NOT a random v4. Fork A:
        // page ids are path-hashes, so the earlier UUIDv5-version-nibble proxy
        // no longer applies; the `expect_id_for` equality is the direct
        // convergence proof.)

        // Advance one day: exactly one NEW journal appears, carrying the
        // canonical `PageId::for_path("Journals/<next-date>")` id
        // (deterministic by naming).
        let d1 = comp.advance_clock_days(1).await;
        let after1 = wait_for_journal_days(&comp, 2, Duration::from_secs(10)).await;
        let d1_block = after1
            .iter()
            .find(|(_, n)| n == &d1)
            .expect("day+1 journal created");
        assert_eq!(
            d1_block.0,
            expect_id_for(&d1),
            "day+1 journal page carries the canonical PageId::for_path id"
        );

        // Re-tick the SAME day: idempotent — no new block (deterministic-id
        // upsert).
        let d1_again = comp.advance_clock_days(0).await;
        assert_eq!(d1_again, d1, "re-tick stays on the same day");
        // Give any (erroneous) re-fire a chance to land, then assert nothing
        // grew.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after_retick = journal_day_children(&comp).await;
        assert_eq!(
            after_retick.len(),
            2,
            "re-ticking the same day adds nothing: {after_retick:?}"
        );

        // Advance a second distinct day: a third journal.
        let d2 = comp.advance_clock_days(1).await;
        let after2 = wait_for_journal_days(&comp, 3, Duration::from_secs(10)).await;
        assert!(
            after2.iter().any(|(_, n)| n == &d2),
            "day+2 journal created"
        );

        // Exactly D=3 distinct days ⇒ 3 blocks, one per day.
        let distinct_days: std::collections::BTreeSet<&String> =
            after2.iter().map(|(_, n)| n).collect();
        assert_eq!(distinct_days.len(), 3, "one journal per distinct day");
        eprintln!("[advance-day] final journals: {after2:?} ✓");
    }

    /// Red 2 (D4): the journal auto-create rule autonomously RE-MINTS today's
    /// journal id and CLOBBERS a page that merely renamed itself.
    ///
    /// `#[ignore]`d red-for-the-right-reason detection artifact (the
    /// parked-case convention: an always-red witness stays out of the
    /// default suite; run it explicitly with `--ignored` to capture the
    /// red). NOT a composed keystone.jsonl case: `SutClockAdvance` is
    /// intentionally UNREGISTERED in every composed wiring (`builder.rs`:
    /// "AdvanceDay stays dormant"), so a hand-authored keystone replay of
    /// RenamePage+AdvanceDay panics ("capability SutClockAdvance ... absent
    /// from the CapMap") before it can tick the clock. This directed
    /// harness -- the ADR 0024 6 AdvanceDay capstone's own -- is the only
    /// place that registers the clock cap, so it is where the clobber is
    /// deterministically reachable. See the report's prod/E2E similarity
    /// gap for how to lift it into the keystone.
    ///
    /// Mechanism: `block_exists("Journals/{today}")` compiles to a NAME match
    /// (`pattern.rs::block_exists_sql` joins on `name_column`), so renaming the
    /// boot journal frees the boot day's name. Rolling the clock forward a
    /// day and back re-evaluates the rule for that day, whose name no
    /// longer resolves, so the action re-creates a page under that name.
    /// Its deterministic id `PageId::for_path("Journals/{boot day}")` is
    /// the SAME id the renamed page still holds, so `block.create` lands on
    /// `INSERT ... ON CONFLICT(id) DO UPDATE SET <every non-id column>` and
    /// overwrites the renamed title back to the date (and drops the Page tag).
    #[tokio::test(flavor = "multi_thread")]
    async fn journal_autocreate_reraise_clobbers_renamed_journal_page() {
        use holon_pbt_core::capabilities::SutClockAdvance;

        let boot_ms = noon_millis(2026, 1, 15);
        let clock = Arc::new(holon_api::TestClock::new(boot_ms));
        let boot_date = holon_api::CalendarDate::from_clock(clock.as_ref()).ymd();
        let comp = HeadlessFrontendComponent::new_with_clock(
            &[("Journals.org", "#+ID: journals\n")],
            Duration::from_millis(500),
            false,
            clock.clone(),
        )
        .await;
        let comp = Arc::new(comp);

        // Boot fired today's journal page (Page-tagged, name = the boot date).
        let boot_days = wait_for_journal_days(&comp, 1, Duration::from_secs(10)).await;
        let journal_id = boot_days[0].0.clone();
        assert_eq!(boot_days[0].1, boot_date, "boot journal is the boot day");
        assert_eq!(
            journal_id,
            super::keystone_boot_journal_id().to_string(),
            "boot journal id is the canonical PageId::for_path(Journals/<date>)"
        );

        let read_title = || async {
            let rows = comp
                .engine()
                .db_handle()
                .query(
                    &format!(
                        "SELECT content FROM block_raw WHERE id = '{}'",
                        journal_id.replace('\'', "''")
                    ),
                    std::collections::HashMap::new(),
                )
                .await
                .expect("journal title query");
            rows.first()
                .and_then(|r| r.get("content").and_then(|v| v.as_string()))
                .map(str::to_string)
        };
        let read_page_tag = || async {
            let rows = comp
                .engine()
                .db_handle()
                .query(
                    &format!(
                        "SELECT 1 AS present FROM block_tags WHERE block_id = '{}' AND tag = \
                         'Page' LIMIT 1",
                        journal_id.replace('\'', "''")
                    ),
                    std::collections::HashMap::new(),
                )
                .await
                .expect("journal page-tag query");
            !rows.is_empty()
        };

        // Rename the journal page through the production
        // `block.set_field(content)` op -- the exact op `RenamePage` drives.
        let mut params: holon_api::StorageEntity = std::collections::HashMap::new();
        params.insert("id".into(), Value::String(journal_id.clone()));
        params.insert("field".into(), Value::String("content".to_string()));
        params.insert("value".into(), Value::String("Renamed".to_string()));
        comp.engine()
            .execute_operation(
                &EntityName::new("block"),
                "set_field",
                params,
                holon_api::OpOrigin::User,
            )
            .await
            .expect("rename journal via block.set_field(content)");
        comp.settle().await;
        assert_eq!(
            read_title().await.as_deref(),
            Some("Renamed"),
            "precondition: the rename applied"
        );
        assert!(
            read_page_tag().await,
            "precondition: the renamed page is still Page-tagged"
        );
        eprintln!(
            "[journal-clobber] after rename: title={:?} page_tag={}",
            read_title().await,
            read_page_tag().await
        );

        // Re-fire TODAY's journal rule: roll the clock forward one day (creates
        // that day's journal) and back to the boot day. The return CDC
        // re-evaluates `not block_exists("Journals/{boot day}")` -- now TRUE,
        // the name was renamed away -- so the action re-creates that name at
        // the SAME deterministic id the renamed page holds.
        let d1 = comp.advance_clock_days(1).await;
        eprintln!("[journal-clobber] rolled forward to {d1}");
        let d0 = comp.advance_clock_days(-1).await;
        eprintln!("[journal-clobber] rolled back to {d0}");
        assert_eq!(d0, boot_date, "clock returned to the boot day");
        tokio::time::sleep(Duration::from_millis(500)).await;

        let title_after = read_title().await;
        let page_tag_after = read_page_tag().await;
        eprintln!(
            "[journal-clobber] after re-tick: title={title_after:?} page_tag={page_tag_after}"
        );

        // Observed (2026-07-26): the ON CONFLICT DO UPDATE overwrites the TITLE
        // back to the date but PRESERVES the Page tag -- the re-mint re-creates
        // the row `place: page(journals)`, so it re-pages the id rather than
        // dropping the tag. The clobber is therefore title-only; the page-tag
        // half of the originally-hypothesised signature does NOT reproduce.
        assert!(
            page_tag_after,
            "sanity: the re-minted row is still Page-tagged (the clobber is title-only)"
        );
        // SPEC: the rule is idempotent-by-name; re-firing it must NOT overwrite
        // a page that merely CHANGED ITS NAME. GREEN under the interim identity
        // collision guard (plan §5): the re-fired `create` hits the derived id
        // still held by the renamed page, is REFUSED fail-loud
        // (`IdentityCollision`), and the rule watcher treats the refusal as a
        // benign skip (RuleStatus::Skipped, no ExecError storm) — so the title
        // survives. Previously RED: prod's `ON CONFLICT(id) DO UPDATE`
        // clobbered the renamed title back to the date.
        assert_eq!(
            title_after.as_deref(),
            Some("Renamed"),
            "interim collision guard must refuse the journal re-mint so the renamed title \
             survives; a clobber back to the date means the guard did not fire"
        );
    }

    /// LORO-AUTHORITY twin of the clobber test above (Inc 2 topology finding).
    /// Identical scenario, but boots with Loro CRDT ON (`loro_enabled = true`),
    /// which is what the composed keystone's failing draw (`projections={..,
    /// EditorState}`) selects. Under Loro authority, block CRUD
    /// (`create`/`set_field`) is served by `LoroBlockOperations` — the create
    /// lands in the Loro doc and is PROJECTED to `block_raw`, so it NEVER
    /// traverses `SqlOperationProvider::execute_operation` where Inc 1 placed
    /// its collision guard. The SqlOnly twin above is green (the guard fires);
    /// this one is RED until the recognition seam refuses the re-mint at a
    /// mode-independent chokepoint (Inc 2 Option B). Red for the right reason:
    /// the renamed title is clobbered back to the date because the derived-id
    /// collision is invisible to the content-based `already_present` inhibitor
    /// and to a guard that only runs on the SQL write path.
    #[tokio::test(flavor = "multi_thread")]
    async fn journal_autocreate_reraise_clobbers_renamed_journal_page_loro_authority() {
        use holon_pbt_core::capabilities::SutClockAdvance;

        let boot_ms = noon_millis(2026, 1, 15);
        let clock = Arc::new(holon_api::TestClock::new(boot_ms));
        let boot_date = holon_api::CalendarDate::from_clock(clock.as_ref()).ymd();
        let comp = HeadlessFrontendComponent::new_with_clock(
            &[("Journals.org", "#+ID: journals\n")],
            Duration::from_millis(500),
            true, // Loro authority ON — block CRUD lands in the Loro doc.
            clock.clone(),
        )
        .await;
        let comp = Arc::new(comp);

        // Boot fired today's journal page (Page-tagged, name = the boot date).
        let boot_days = wait_for_journal_days(&comp, 1, Duration::from_secs(10)).await;
        let journal_id = boot_days[0].0.clone();
        assert_eq!(boot_days[0].1, boot_date, "boot journal is the boot day");
        assert_eq!(
            journal_id,
            super::keystone_boot_journal_id().to_string(),
            "boot journal id is the canonical PageId::for_path(Journals/<date>)"
        );

        let read_title = || async {
            let rows = comp
                .engine()
                .db_handle()
                .query(
                    &format!(
                        "SELECT content FROM block_raw WHERE id = '{}'",
                        journal_id.replace('\'', "''")
                    ),
                    std::collections::HashMap::new(),
                )
                .await
                .expect("journal title query");
            rows.first()
                .and_then(|r| r.get("content").and_then(|v| v.as_string()))
                .map(str::to_string)
        };
        let read_page_tag = || async {
            let rows = comp
                .engine()
                .db_handle()
                .query(
                    &format!(
                        "SELECT 1 AS present FROM block_tags WHERE block_id = '{}' AND tag = \
                         'Page' LIMIT 1",
                        journal_id.replace('\'', "''")
                    ),
                    std::collections::HashMap::new(),
                )
                .await
                .expect("journal page-tag query");
            !rows.is_empty()
        };

        // Rename the journal page through the production
        // `block.set_field(content)` op -- the exact op `RenamePage` drives.
        // Under Loro authority this lands in the Loro doc and projects to
        // `block_raw`.
        let mut params: holon_api::StorageEntity = std::collections::HashMap::new();
        params.insert("id".into(), Value::String(journal_id.clone()));
        params.insert("field".into(), Value::String("content".to_string()));
        params.insert("value".into(), Value::String("Renamed".to_string()));
        comp.engine()
            .execute_operation(
                &EntityName::new("block"),
                "set_field",
                params,
                holon_api::OpOrigin::User,
            )
            .await
            .expect("rename journal via block.set_field(content)");
        comp.settle().await;
        assert_eq!(
            read_title().await.as_deref(),
            Some("Renamed"),
            "precondition: the rename applied"
        );
        assert!(
            read_page_tag().await,
            "precondition: the renamed page is still Page-tagged"
        );
        eprintln!(
            "[journal-clobber-loro] after rename: title={:?} page_tag={}",
            read_title().await,
            read_page_tag().await
        );

        // Re-fire TODAY's journal rule: roll the clock forward one day and back
        // to the boot day. The return CDC re-evaluates `not block_exists(
        // "Journals/{boot day}")` -- now TRUE, the name was renamed away -- so
        // the action re-creates that name at the SAME deterministic id the
        // renamed page holds.
        let d1 = comp.advance_clock_days(1).await;
        eprintln!("[journal-clobber-loro] rolled forward to {d1}");
        let d0 = comp.advance_clock_days(-1).await;
        eprintln!("[journal-clobber-loro] rolled back to {d0}");
        assert_eq!(d0, boot_date, "clock returned to the boot day");
        tokio::time::sleep(Duration::from_millis(600)).await;

        let title_after = read_title().await;
        let page_tag_after = read_page_tag().await;
        eprintln!(
            "[journal-clobber-loro] after re-tick: title={title_after:?} \
             page_tag={page_tag_after}"
        );

        // SPEC: the rule is idempotent-by-name; re-firing it must NOT overwrite
        // a page that merely CHANGED ITS NAME. GREEN once the recognition seam
        // refuses the re-mint at a mode-independent chokepoint (the derived id
        // is still held by the renamed page, a DIFFERENT normalized title) and
        // the rule watcher takes the existing `IdentityCollision`->Skipped
        // path. RED today under Loro authority: the create lands in the Loro
        // doc, bypassing the SqlOperationProvider guard, and clobbers the
        // renamed title back to the date.
        assert_eq!(
            title_after.as_deref(),
            Some("Renamed"),
            "recognition seam must refuse the journal re-mint under Loro authority so the \
             renamed title survives; a clobber back to the date means recognition did not fire"
        );
    }

    /// Fork B data-persistence gate (verifier half 2): a bullet added UNDER a
    /// runtime-materialized journal date page — via the REACTIVE store path (a
    /// `block.create`, the way the user typing a bullet reaches the store), NOT
    /// an external file rewrite — must PERSIST into that page's OWN
    /// `Journals/{date}.org` on disk. Else the bullet lives only in the store
    /// and VANISHES on any store-rebuild-from-disk (the row-137 loss class,
    /// now for runtime-minted pages). Reads the ACTUAL on-disk bytes.
    #[tokio::test(flavor = "multi_thread")]
    async fn child_added_to_runtime_journal_page_persists_into_its_own_file() {
        use holon_pbt_core::capabilities::SutOrgRender;

        let boot_ms = noon_millis(2026, 1, 15);
        let clock = Arc::new(holon_api::TestClock::new(boot_ms));
        let boot_date = holon_api::CalendarDate::from_clock(clock.as_ref()).ymd();
        let comp = HeadlessFrontendComponent::new_with_clock(
            &[("Journals.org", "#+ID: journals\n")],
            Duration::from_millis(500),
            false,
            clock.clone(),
        )
        .await;
        let comp = Arc::new(comp);

        // The boot journal DATE PAGE (own `Journals/{boot day}.org`
        // materialized).
        let boot_days = wait_for_journal_days(&comp, 1, Duration::from_secs(10)).await;
        let page_id = boot_days[0].0.clone();
        assert_eq!(boot_days[0].1, boot_date);

        // A bullet typed under the date page → the reactive store create path.
        let child_content = "a bullet typed under today's date page";
        comp.create_block("block:jday-child-1", &page_id, child_content)
            .await;

        // Let the reactive writeback route + persist the child.
        comp.settle().await;

        // DISK TRUTH: the child must be in the date page's OWN file, and the
        // `Journals.org` companion must NOT swallow it (it is a child of a
        // Page).
        let pairs = comp.snapshot_org_render_pairs(&Default::default()).await;
        let (day_path, day_disk, _) = pairs
            .iter()
            .find(|(p, _, _)| p.ends_with(&format!("{boot_date}.org")))
            .unwrap_or_else(|| {
                panic!(
                    "date page must own Journals/{boot_date}.org; tracked docs: {:?}",
                    pairs.iter().map(|(p, _, _)| p).collect::<Vec<_>>()
                )
            });
        assert!(
            day_disk.contains(child_content),
            "a bullet added under the runtime-materialized date page MUST persist into ITS OWN \
             file {day_path} (else data loss on store-rebuild); on-disk content:\n{day_disk}"
        );
        if let Some((_, journals_disk, _)) =
            pairs.iter().find(|(p, _, _)| p.ends_with("Journals.org"))
        {
            assert!(
                !journals_disk.contains(child_content),
                "the date page's child must live in the date file, NOT the Journals.org companion:\
                 \n{journals_disk}"
            );
        }

        // The `/org` reader (binds `inv-blocks-match-ref/org`) must ALSO see
        // the date page's CHILD — parsed from the materialized
        // `Journals/{date}.org` with `parent_id = <date page id>`, matching the
        // store/ref. This is the oracle-asymmetry half the verifier flagged:
        // without the materialized-file union the child is invisible to `/org`
        // and false-diverges. (The date page doc-ROOT is not in
        // `parse_org_file`'s `result.blocks` — only its children — so it is not
        // compared here.)
        use holon_pbt_core::capabilities::SutOrgRead;
        let org_blocks = comp
            .org_block_snapshot(&Default::default(), &Default::default())
            .await;
        let child = org_blocks
            .iter()
            .find(|b| b.content == child_content)
            .unwrap_or_else(|| {
                panic!(
                    "the child bullet must be visible to org_block_snapshot (parsed from the date \
                     file); got ids: {:?}",
                    org_blocks
                        .iter()
                        .map(|b| b.id.to_string())
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(
            child.parent_id.as_str(),
            page_id,
            "the child parses UNDER the date page (its file_id), matching the store/ref"
        );
        // The `__default__` layout file must NOT leak into `/org` (it is
        // excluded).
        assert!(
            !org_blocks
                .iter()
                .any(|b| b.id.as_str() == "block:root-layout"),
            "the __default__ layout subtree must stay excluded from /org, not pulled in by the \
             materialized-file scan"
        );
        eprintln!("[journal-child] child persisted into {day_path} + visible to /org ✓");
    }

    /// Org-file-boundary regression (verifier green9 root cause): a bullet
    /// whose content is literally the drawer keyword `:PROPERTIES:` (a
    /// trailing `:tag:` group — deliberate extended-gen stressor) is org
    /// TAG syntax on the headline line. When it crosses the org-FILE
    /// boundary (an External write + re-ingest,
    /// via `serialize_blocks_to_org_with_doc`/`OrgRenderer` → `parse_org_file`)
    /// it re-parses into `block.tags` with EMPTY content — org has no
    /// escape for it. This pins the SUT round-trip behavior the reference
    /// now mirrors for `External` mutations via
    /// `apply_org_headline_tag_split` (before the fix the ref kept raw
    /// `:PROPERTIES:` content → `inv-blocks-match-ref/*` divergence
    /// on any page hosting such a child, including a journal date page).
    #[test]
    fn properties_keyword_content_tag_splits_across_the_org_file_boundary() {
        use holon_orgmode::parser::parse_org_file;
        let page_id = EntityUri::block("dp");
        let mut page = Block::new_text(page_id.clone(), EntityUri::block("journals"), "2026-01-15");
        page.set_page(true);
        let child = Block::new_text(EntityUri::block("block-3"), page_id.clone(), ":PROPERTIES:");
        let root = std::path::Path::new("/tmp/jdp_diag");
        let path = root.join("Journals").join("2026-01-15.org");

        // Both the TEST serializer and the PRODUCTION OrgRenderer agree — this
        // is real org semantics, not a serializer bug.
        for (label, org) in [
            (
                "test",
                crate::serialize_blocks_to_org_with_doc(&[&page, &child], &page_id, Some(&page)),
            ),
            (
                "prod",
                holon_orgmode::org_renderer::OrgRenderer::render_document(
                    &page,
                    std::slice::from_ref(&child),
                    &path,
                    &page_id,
                )
                .expect("org render")
                .text,
            ),
        ] {
            let res = parse_org_file(&path, &org, &EntityUri::no_parent(), root).unwrap();
            let parsed = res
                .blocks
                .iter()
                .find(|b| b.id.as_str() == "block:block-3")
                .unwrap_or_else(|| panic!("[{label}] child parsed\n{org}"));
            assert_eq!(
                parsed.content, "",
                "[{label}] `:PROPERTIES:` content re-parses to EMPTY across the file boundary\n{org}"
            );
            assert!(
                parsed.tags.contains("PROPERTIES"),
                "[{label}] `:PROPERTIES:` re-parses into a tag, not content\n{org}"
            );
        }

        // The reference lens mirrors exactly this: apply it to a raw block and
        // it must reach the same (empty content, tag) state the file round-trip
        // does.
        let mut ref_block =
            Block::new_text(EntityUri::block("block-3"), page_id.clone(), ":PROPERTIES:");
        crate::pbt::types::apply_org_headline_tag_split(&mut ref_block);
        assert_eq!(
            ref_block.content, "",
            "ref lens drops the tag-group content"
        );
        assert!(
            ref_block.tags.contains("PROPERTIES"),
            "ref lens re-homes `:PROPERTIES:` into tags"
        );
    }

    /// C-revised ruling (WP3) loud-guard: a rule's trigger is program machinery
    /// evaluated SOLELY by the action watcher, so it must never reach
    /// display-query evaluation. `block_domain::render_entity` on the
    /// rule-machinery heading (whose only query-source child is the
    /// `holon_sql` trigger) must FAIL LOUD — surfaced as a visible error
    /// node by UiWatcher — rather than compiling the tableless, no-`id`
    /// trigger query into a display matview (the boot-critical
    /// panic the journal rule was once deferred behind). The action watcher
    /// itself still fires (proven by the day-block created on boot), so the
    /// rule stays live while its content is never display-evaluated.
    #[tokio::test(flavor = "multi_thread")]
    async fn rule_trigger_never_reaches_display_evaluation() {
        let boot_ms = noon_millis(2026, 1, 15);
        let clock = Arc::new(holon_api::TestClock::new(boot_ms));

        // Bare shell: the rule (trigger + action) is seeded programmatically by
        // prod's `build_default_layout_blocks` (dogfood #4 fix).
        let comp = HeadlessFrontendComponent::new_with_clock(
            &[("Journals.org", "#+ID: journals\n")],
            Duration::from_millis(500),
            false,
            clock.clone(),
        )
        .await;

        // The rule fired on boot — the holon_rule_watcher IS the evaluator
        // (rule live).
        wait_for_journal_days(&comp, 1, Duration::from_secs(10)).await;

        // Discover the single-block holon_rule (program machinery) and its
        // parent = the `Journal Auto-Create` heading. The heading owns the rule
        // block, so it is the block that would wrongly resolve a display query
        // if the program machinery leaked onto the display path.
        let trigger_rows = comp
            .engine()
            .db_handle()
            .query(
                "SELECT id, parent_id FROM block_raw WHERE source_language = 'holon_rule'",
                std::collections::HashMap::new(),
            )
            .await
            .expect("holon_rule-block query");
        let heading_id = trigger_rows
            .first()
            .and_then(|r| {
                r.get("parent_id")
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
            })
            .expect("the holon_rule block has a parent heading");
        let heading_uri = EntityUri::parse(&heading_id).expect("heading id parses");

        // render_entity on the rule-machinery heading must NOT panic or fail:
        // the single-block `holon_rule` is not a query language, so — unlike
        // the retired `holon_sql` trigger — it can never be compiled into a
        // display matview (the boot-critical `SELECT today` / id-less-row panic
        // class, BugFunnel row 62). The rule stays live (the boot day-block
        // above proves the holon_rule_watcher is the evaluator); its heading
        // renders normally, the `holon_rule` source child excluded from the
        // display collection like any source block.
        let result = comp
            .engine()
            .blocks()
            .render_entity(&heading_uri, &None)
            .await;
        assert!(
            result.is_ok(),
            "render_entity on a single-block holon_rule heading must render (the rule is not a \
             query, so there is no trigger to leak onto the display path), got: {:#}",
            result.err().map(|e| format!("{e:#}")).unwrap_or_default()
        );
        eprintln!("[rule-guard] render_entity({heading_id}) rendered without a display-query leak");
    }

    /// Step 0 make-or-break PROBE (SutHandle decomposition / NavigateFocus):
    /// does driving the production `navigation.focus` op through the
    /// **windowless** `FrontendSession` actually update the `current_focus`
    /// / `focus_roots` matviews — with no GPUI window, no driver, no
    /// geometry pump? If yes, the `NavigateFocus` transition can rebind
    /// onto `SutFocusWrite` realized on this component. If the headless
    /// session has no operation engine, or the matviews need a window/
    /// driver pump, this STOPS the increment (don't fake the read,
    /// don't swallow the `execute_operation` error).
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_navigate_focus_updates_matview() {
        // Two pinned-id page docs (`#+ID: <bare-id>`): production's parser adds
        // the `block:` scheme at the boundary, so the doc blocks land at the
        // exact ids the reference would mint — no doc-id remapping for this
        // slice.
        let doc0 = "#+ID: ref-doc-0\n* Doc zero heading\n";
        let doc1 = "#+ID: ref-doc-1\n* Doc one heading\n";
        let comp = HeadlessFrontendComponent::new(
            &[("doc0.org", doc0), ("doc1.org", doc1)],
            Duration::from_millis(300),
        )
        .await;
        let comp = Arc::new(comp);

        // Discover the actual doc-block id for doc1 from `block_raw` (robust to
        // the scheme the parser assigns) — this is the id we navigate focus to.
        let rows = comp
            .engine()
            .db_handle()
            .query("SELECT id FROM block_raw", std::collections::HashMap::new())
            .await
            .expect("[nav-probe] block_raw query");
        let all_ids: Vec<String> = rows
            .iter()
            .filter_map(|r| r.get("id").and_then(|v| v.as_string()).map(str::to_string))
            .collect();
        eprintln!("[nav-probe] block_raw ids: {all_ids:?}");
        let target = all_ids
            .iter()
            .find(|id| id.contains("ref-doc-1"))
            .unwrap_or_else(|| {
                panic!(
                    "[nav-probe] no doc block carrying 'ref-doc-1' in block_raw; ids={all_ids:?}"
                )
            })
            .clone();

        // Drive the REAL navigation op through the windowless session. This is
        // fallible (`require_operation_engine`): assert the `Ok` explicitly —
        // an operation-engine-less session firing here IS the make-or-break.
        let mut params = std::collections::HashMap::new();
        params.insert("region".to_string(), Value::String("main".to_string()));
        params.insert("block_id".to_string(), Value::String(target.clone()));
        let result = comp
            .session()
            .execute_operation(&EntityName::new("navigation"), "focus", params)
            .await;
        assert!(
            result.is_ok(),
            "[nav-probe] navigation.focus through the headless session failed — the windowless \
             session has no operation engine (make-or-break): {:?}",
            result.err()
        );

        comp.settle().await;

        let focus_rows = comp
            .engine()
            .db_handle()
            .query(
                "SELECT region, block_id FROM current_focus WHERE region = 'main'",
                std::collections::HashMap::new(),
            )
            .await
            .expect("[nav-probe] current_focus query (matview must exist headlessly)");
        let focused = focus_rows
            .first()
            .and_then(|r| r.get("block_id"))
            .and_then(|v| v.as_string())
            .map(str::to_string);
        eprintln!("[nav-probe] current_focus(main) = {focused:?}");
        assert_eq!(
            focused.as_deref(),
            Some(target.as_str()),
            "[nav-probe] headless navigation.focus must move current_focus(main) to {target} — \
             matview did not update without a window"
        );

        let root_rows = comp
            .engine()
            .db_handle()
            .query(
                "SELECT region, root_id FROM focus_roots WHERE region = 'main'",
                std::collections::HashMap::new(),
            )
            .await
            .expect("[nav-probe] focus_roots query (matview must exist headlessly)");
        eprintln!("[nav-probe] focus_roots(main) rows = {}", root_rows.len());
        assert!(
            !root_rows.is_empty(),
            "[nav-probe] focus_roots(main) must be non-empty after navigating focus to a block"
        );
    }

    /// Editor-keystone make-or-break PROBE (`SutEditorMirrorWrite` over the
    /// production `HeadlessEditorMirror`): does opening an editor headlessly
    /// (`apply_focus_editable_text` = `click_entity`) + typing a char
    /// (`apply_type_chars` = `send_raw_keystroke`) actually land the typed text
    /// in `block_raw.content` — the projection
    /// `inv-blocks-match-ref/block_raw` reads? The reference commits typed
    /// text into block content on every TypeChars
    /// (`commit_active_editor_if_changed`), so committed-content parity
    /// requires the SUT's MutableText edit to sync through to `block_raw`.
    /// If the headless pipeline never propagates the edit (no automatic
    /// Loro→Turso sync without a window), this STOPS the keystone — don't
    /// fake the commit, surface it.
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_type_chars_commits_to_block_raw() {
        // The wide PBT's working tree: a seed page with three text-leaf
        // children.
        const TREE_ORG: &str = "#+ID: structural-page\n* parent\n:PROPERTIES:\n:ID: \
                                parent\n:END:\n* c1\n:PROPERTIES:\n:ID: c1\n:END:\n* \
                                c2\n:PROPERTIES:\n:ID: c2\n:END:\n";
        let comp = HeadlessFrontendComponent::new_with_loro(
            &[("structural-page.org", TREE_ORG)],
            Duration::from_millis(300),
            true,
        )
        .await;

        // Focus the page root so its children render in the main panel (so
        // `click_entity` can resolve the leaf there).
        let page = EntityUri::block("structural-page");
        comp.apply_navigate_focus(CapRegion::Main, &page).await;

        let c1 = EntityUri::block("c1");
        let c1_sql = format!(
            "SELECT content FROM block_raw WHERE id = '{}'",
            c1.as_str().replace('\'', "''")
        );
        let before = comp
            .sql_query(&c1_sql)
            .await
            .into_iter()
            .next()
            .and_then(|r| HeadlessFrontendComponent::cell(&r, "content"));
        eprintln!("[editor-probe] c1 content before = {before:?}");
        assert_eq!(
            before.as_deref(),
            Some("c1"),
            "[editor-probe] seed content for c1 must be the heading text"
        );

        // Open an editor on c1 (production click → focus), then type one char.
        comp.apply_focus_editable_text(&c1).await;
        assert_eq!(
            comp.reactive().focused_block().as_ref(),
            Some(&c1),
            "[editor-probe] apply_focus_editable_text must focus c1"
        );
        comp.apply_type_chars("X").await;

        let after = comp
            .sql_query(&c1_sql)
            .await
            .into_iter()
            .next()
            .and_then(|r| HeadlessFrontendComponent::cell(&r, "content"));
        eprintln!("[editor-probe] c1 content after typing 'X' = {after:?}");
        assert_eq!(
            after.as_deref(),
            Some("c1X"),
            "[editor-probe] typing 'X' at end-of-text must commit 'c1X' to block_raw.content — \
             the headless editor edit did not sync to the block projection the invariant reads"
        );
    }

    /// SPIKE (Phase 1b) END-TO-END: with focus on a DISPLAY occurrence
    /// (`focused_occurrence = Some(1)`), a typed char must STILL commit to the
    /// block's CANONICAL `block_raw.content`. Proves
    /// `editable_text(&block_uri)` resolves by the canonical id regardless
    /// of occurrence (write → canonical home) — the runtime companion to
    /// the mirror unit test `occurrence_keyed_cursors_are_independent`,
    /// which covers caret isolation.
    #[tokio::test(flavor = "multi_thread")]
    async fn spike_display_occurrence_write_routes_to_canonical() {
        const TREE_ORG: &str = "#+ID: structural-page\n* parent\n:PROPERTIES:\n:ID: \
                                parent\n:END:\n* c1\n:PROPERTIES:\n:ID: c1\n:END:\n";
        let comp = HeadlessFrontendComponent::new_with_loro(
            &[("structural-page.org", TREE_ORG)],
            Duration::from_millis(300),
            true,
        )
        .await;

        let page = EntityUri::block("structural-page");
        comp.apply_navigate_focus(CapRegion::Main, &page).await;

        let c1 = EntityUri::block("c1");
        let c1_sql = format!(
            "SELECT content FROM block_raw WHERE id = '{}'",
            c1.as_str().replace('\'', "''")
        );

        // 1) Canonical occurrence (None): open the editor and type 'A' → "c1A".
        comp.apply_focus_editable_text(&c1).await;
        assert_eq!(
            comp.reactive().focused_occurrence(),
            None,
            "[spike-1b] focus starts at the canonical occurrence"
        );
        comp.apply_type_chars("A").await;

        // 2) Switch focus to a DISPLAY occurrence and re-open the editor there.
        //    `set_focus_occurrence` is additive — it does NOT touch
        //    `focused_block`, and the production focus path leaves it intact.
        comp.reactive().set_focus_occurrence(Some(1));
        comp.apply_focus_editable_text(&c1).await;
        assert_eq!(
            comp.reactive().focused_block().as_ref(),
            Some(&c1),
            "[spike-1b] block still focused"
        );
        assert_eq!(
            comp.reactive().focused_occurrence(),
            Some(1),
            "[spike-1b] occurrence persists across the production focus path"
        );
        comp.apply_type_chars("B").await;

        // Both writes landed on the CANONICAL block, despite focus being on the
        // display occurrence — editable_text resolves by block id, not
        // occurrence.
        let after = comp
            .sql_query(&c1_sql)
            .await
            .into_iter()
            .next()
            .and_then(|r| HeadlessFrontendComponent::cell(&r, "content"));
        assert_eq!(
            after.as_deref(),
            Some("c1AB"),
            "[spike-1b] typing at display occurrence Some(1) must commit to CANONICAL c1 content \
             (write → canonical home); got {after:?}"
        );
    }

    /// A2 make-or-break PROBE (`SutNavHistoryDrive`): can the **windowless**
    /// `FrontendSession` drive the nav-history ops (`focus_pin`, `go_back`,
    /// `go_forward`) the way `E2ESut` drives them through the GPUI driver's
    /// `synthetic_dispatch` / leader chords? The memory flagged back/forward as
    /// historically "driver-realized only — the headless slice does not drive
    /// these". This asserts: `focus_pin` reaches the matviews (observable
    /// effect), and `go_back`/`go_forward` dispatch headlessly without
    /// error (reachability — their full history *semantics* are a Phase-B
    /// oracle-parity concern). If the session has no operation engine for
    /// these ops, this STOPS A2 (don't fake it).
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_nav_history_ops_dispatch() {
        let doc0 = "#+ID: ref-doc-0\n* Doc zero heading\n";
        let doc1 = "#+ID: ref-doc-1\n* Doc one heading\n:PROPERTIES:\n:ID: ref-block-1\n:END:\n";
        let comp = HeadlessFrontendComponent::new(
            &[("doc0.org", doc0), ("doc1.org", doc1)],
            Duration::from_millis(300),
        )
        .await;

        let target_id = "block:ref-block-1".to_string();
        let target = EntityUri::parse(&target_id).expect("[nav-history-probe] target id parses");

        // Focus Main on the containing doc: `pin_block` is the production
        // shift+click on the bullet, and Main renders only the descendants of
        // `focus_roots(main)`, so the bullet must be on screen to carry its
        // `shift_action`.
        comp.dispatch_navigation(
            "focus",
            holon_api::Region::Main,
            Some("block:ref-doc-1".to_string()),
            None,
        )
        .await;
        comp.await_main_pin_intent(&target).await;

        // `focus_pin` (shift+click in production) — reachable headlessly with
        // an observable matview effect. The bullet's `shift_action` pins into
        // the RIGHT sidebar, so that is where the effect shows up.
        SutNavHistoryDrive::pin_block(&comp, holon_api::Region::RightSidebar, &target).await;
        let root_rows = comp
            .sql_query("SELECT region, root_id FROM focus_roots WHERE region = 'right_sidebar'")
            .await;
        let roots: Vec<String> = root_rows
            .iter()
            .filter_map(|r| {
                r.get("root_id")
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
            })
            .collect();
        eprintln!("[nav-history-probe] focus_roots(right_sidebar) = {roots:?}");
        assert!(
            roots.contains(&target_id),
            "[nav-history-probe] focus_pin through the headless session must populate \
             focus_roots(right_sidebar) — the nav matview did not update without a window; got \
             {roots:?}"
        );

        // `go_back` / `go_forward` — the historically-doubted ops. Assert they
        // dispatch headlessly without error (the cap `unwrap`s the op result,
        // so a failure panics here). History *semantics* parity is deferred to
        // Phase B.
        SutNavHistoryDrive::navigate_back(&comp, holon_api::Region::Main).await;
        SutNavHistoryDrive::navigate_forward(&comp, holon_api::Region::Main).await;
        eprintln!("[nav-history-probe] go_back / go_forward dispatched headlessly without error");
    }

    /// C1 PinBlock make-or-break PROBE (diagnostic — prints, asserts only the
    /// dispatch). Two unknowns gate adding `PinBlock` to the composed nav
    /// alphabet: (a) does the seed contain a pinnable `ContentType::Text`,
    /// non-page block under Main? (b) does headless
    /// `focus_pin(RightSidebar, block)` populate
    /// `focus_roots(right_sidebar)` (which inv-focus-roots reads) with NO
    /// window? Uses an enriched seed (a paragraph under a heading = a Text
    /// child block).
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_pin_block_right_sidebar_probe() {
        let doc0 = "#+ID: ref-doc-0\n* Heading zero\n:PROPERTIES:\n:ID: ref-block-0\n:END:\nFirst \
                    pinnable paragraph\n";
        let comp =
            HeadlessFrontendComponent::new(&[("doc0.org", doc0)], Duration::from_millis(300)).await;

        // Dump block_raw with content_type + parent so we can see what is
        // pinnable.
        let rows = comp
            .engine()
            .db_handle()
            .query(
                // Exclude the `sentinel:no_parent` FK-anchor row
                // (CoreSchemaModule seeds it for the parent FK; it is not a
                // real block, and production's `block` matview drops it the
                // same way).
                "SELECT id, parent_id, content_type, content FROM block_raw WHERE id != \
                 'sentinel:no_parent'",
                std::collections::HashMap::new(),
            )
            .await
            .expect("[pin-probe] block_raw query");
        eprintln!("[pin-probe] block_raw has {} rows:", rows.len());
        for r in &rows {
            let id = r.get("id").and_then(|v| v.as_string()).unwrap_or("?");
            let parent = r
                .get("parent_id")
                .and_then(|v| v.as_string())
                .unwrap_or("?");
            let ct = r
                .get("content_type")
                .and_then(|v| v.as_string())
                .unwrap_or("?");
            let content = r.get("content").and_then(|v| v.as_string()).unwrap_or("");
            eprintln!(
                "[pin-probe]   id={id} parent={parent} content_type={ct} content={content:?}"
            );
        }

        // The block that the seeded heading became.
        let pinnable: Option<String> = rows
            .iter()
            .filter(|r| {
                r.get("content_type")
                    .and_then(|v| v.as_string())
                    .map(|ct| ct.eq_ignore_ascii_case("text"))
                    .unwrap_or(false)
            })
            .filter(|r| {
                r.get("content")
                    .and_then(|v| v.as_string())
                    .is_some_and(|content| content.starts_with("Heading zero"))
            })
            .find_map(|r| r.get("id").and_then(|v| v.as_string()).map(str::to_string));
        eprintln!("[pin-probe] chosen pinnable id = {pinnable:?}");

        let pin_id = pinnable.expect(
            "[pin-probe] no pinnable Text block in the enriched seed — the `:ID:` content block \
             did not parse as a Text descendant of Main (PinBlock would hit NoPinCandidates)",
        );
        assert_eq!(
            pin_id, "block:ref-block-0",
            "[pin-probe] the `:PROPERTIES: :ID: ref-block-0` drawer must give the content block a \
             stable id (so the nav slice can name it by constant), got {pin_id}"
        );
        let pin_uri = EntityUri::parse(&pin_id).expect("[pin-probe] pin id parses");

        // Focus Main on the containing doc first: `pin_block` shift+clicks the
        // bullet in the Main panel, and Main renders only the descendants of
        // `focus_roots(main)`. Without this the bullet carries no
        // `shift_action` and the click degrades to bare focus, exactly as it
        // would in GPUI.
        comp.dispatch_navigation(
            "focus",
            holon_api::Region::Main,
            Some("block:ref-doc-0".to_string()),
            None,
        )
        .await;
        comp.await_main_pin_intent(&pin_uri).await;

        // Dispatch focus_pin into the RIGHT sidebar (PinBlock's region) and
        // assert it populates `focus_roots(right_sidebar)` headlessly — the
        // make-or-break: inv-focus-roots reads this matview, and without a
        // window it might never update.
        SutNavHistoryDrive::pin_block(&comp, holon_api::Region::RightSidebar, &pin_uri).await;

        let mut params = std::collections::HashMap::new();
        params.insert("r".to_string(), Value::String("right_sidebar".to_string()));
        let fr = comp
            .engine()
            .db_handle()
            .query(
                "SELECT region, root_id FROM focus_roots WHERE region = $r",
                params,
            )
            .await
            .expect("[pin-probe] focus_roots query");
        let roots: Vec<String> = fr
            .iter()
            .filter_map(|r| {
                r.get("root_id")
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
            })
            .collect();
        eprintln!("[pin-probe] focus_roots(right_sidebar) = {roots:?}");
        assert!(
            roots.contains(&pin_id),
            "[pin-probe] headless focus_pin(right_sidebar, {pin_id}) must populate \
             focus_roots(right_sidebar) — the matview did not update without a window; got \
             {roots:?}"
        );
    }

    /// Read `current_focus(main)`'s block_id from the matview (None when
    /// empty).
    async fn current_focus_main(comp: &HeadlessFrontendComponent) -> Option<String> {
        let rows = comp
            .engine()
            .db_handle()
            .query(
                "SELECT block_id FROM current_focus WHERE region = 'main'",
                std::collections::HashMap::new(),
            )
            .await
            .expect("[back-fwd-probe] current_focus query");
        rows.first()
            .and_then(|r| r.get("block_id"))
            .and_then(|v| v.as_string())
            .map(str::to_string)
    }

    /// C1 back/forward make-or-break PROBE: the historically-doubted question —
    /// does headless `go_back`/`go_forward` move the `current_focus(main)`
    /// matview the way the ref's `navigation_history.cursor` moves (so
    /// inv-navigation-focus would stay green), with NO window? Build
    /// history journals(boot)→d0→d1, then `go_back` must return focus to d0
    /// and `go_forward` back to d1. If focus does NOT track the cursor,
    /// NavigateBack/Forward must NOT join the composed alphabet (they stay
    /// E4/windowed) — this probe is the gate.
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_back_forward_focus_parity_probe() {
        let doc0 = "#+ID: ref-doc-0\n* Doc zero\n";
        let doc1 = "#+ID: ref-doc-1\n* Doc one\n";
        let comp = HeadlessFrontendComponent::new(
            &[("doc0.org", doc0), ("doc1.org", doc1)],
            Duration::from_millis(300),
        )
        .await;
        let d0 = EntityUri::parse("block:ref-doc-0").expect("d0");
        let d1 = EntityUri::parse("block:ref-doc-1").expect("d1");

        // Build nav history: boot focus (journals) → d0 → d1.
        SutFocusWrite::apply_navigate_focus(&comp, CapRegion::Main, &d0).await;
        SutFocusWrite::apply_navigate_focus(&comp, CapRegion::Main, &d1).await;
        assert_eq!(
            current_focus_main(&comp).await.as_deref(),
            Some("block:ref-doc-1"),
            "[back-fwd-probe] precondition: after focusing d0 then d1, current_focus(main)=d1"
        );

        SutNavHistoryDrive::navigate_back(&comp, holon_api::Region::Main).await;
        let after_back = current_focus_main(&comp).await;
        eprintln!("[back-fwd-probe] current_focus(main) after go_back = {after_back:?}");

        SutNavHistoryDrive::navigate_forward(&comp, holon_api::Region::Main).await;
        let after_fwd = current_focus_main(&comp).await;
        eprintln!("[back-fwd-probe] current_focus(main) after go_forward = {after_fwd:?}");

        // The verdict. If these fail, headless back/forward do NOT mirror
        // history semantics → keep NavigateBack/Forward out of the composed
        // alphabet (E4).
        assert_eq!(
            after_back.as_deref(),
            Some("block:ref-doc-0"),
            "[back-fwd-probe] go_back must move current_focus(main) to the previous block (d0)"
        );
        assert_eq!(
            after_fwd.as_deref(),
            Some("block:ref-doc-1"),
            "[back-fwd-probe] go_forward must return current_focus(main) to d1"
        );
    }

    /// `go_forward` must be able to LEAVE home.
    ///
    /// `go_back` past the first history row nullifies the cursor
    /// (`nullify_cursor`), which `get_current_history_id` reads as
    /// `HOME_HISTORY_ID` — a position before row 1, not a row id. Only that
    /// sentinel lets `get_next_entry.sql`'s `id > $current_id` find row 1, so
    /// a NULL cursor that resolved to anything else (or failed loud) would
    /// strand the region at home.
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_go_forward_leaves_home_probe() {
        let doc0 = "#+ID: ref-doc-0\n* Doc zero\n";
        let comp =
            HeadlessFrontendComponent::new(&[("doc0.org", doc0)], Duration::from_millis(300)).await;
        let d0 = EntityUri::parse("block:ref-doc-0").expect("d0");

        // History: row 1 = the boot focus (journals), row 2 = d0.
        SutFocusWrite::apply_navigate_focus(&comp, CapRegion::Main, &d0).await;

        // Back to row 1, then back off the front of the history → NULL cursor.
        SutNavHistoryDrive::navigate_back(&comp, holon_api::Region::Main).await;
        SutNavHistoryDrive::navigate_back(&comp, holon_api::Region::Main).await;
        let at_home = current_focus_main(&comp).await;
        eprintln!("[fwd-home-probe] current_focus(main) at home = {at_home:?}");
        assert_eq!(
            at_home, None,
            "[fwd-home-probe] precondition: go_back off the front of the history leaves the \
             region at home (no current_focus row)"
        );

        SutNavHistoryDrive::navigate_forward(&comp, holon_api::Region::Main).await;
        let after_fwd = current_focus_main(&comp).await;
        eprintln!(
            "[fwd-home-probe] current_focus(main) after go_forward from home = {after_fwd:?}"
        );
        assert_eq!(
            after_fwd.as_deref(),
            Some("block:journals"),
            "[fwd-home-probe] go_forward from home must reach history row 1 (the boot focus)"
        );
    }

    /// C1 UnpinBlock make-or-break PROBE: (a) what `history_id` does the
    /// headless SUT assign to a right-sidebar pin (the
    /// `navigation_history.id` AUTOINCREMENT), and
    /// (b) does `close(history_id)` actually remove the pin (clear
    /// `focus_roots(right_sidebar)`) headlessly? `UnpinBlock`'s generator draws
    /// the `history_id` from the ref's `open_pins` — so the ref's predicted
    /// id must equal the SUT's real row id (the "risk C" alignment). This
    /// probe establishes the SUT side: pin, read the assigned id, unpin it,
    /// confirm the pin is gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_unpin_block_probe() {
        let doc0 = "#+ID: ref-doc-0\n* Heading zero\n:PROPERTIES:\n:ID: ref-block-0\n:END:\nFirst \
                    pinnable paragraph\n";
        let comp =
            HeadlessFrontendComponent::new(&[("doc0.org", doc0)], Duration::from_millis(300)).await;
        let pin_uri = EntityUri::parse("block:ref-block-0").expect("pin id");

        // Main renders only the descendants of `focus_roots(main)`, and the pin
        // is the production shift+click on the bullet — so focus the containing
        // doc and let its bullets stream in before clicking one.
        comp.dispatch_navigation(
            "focus",
            holon_api::Region::Main,
            Some("block:ref-doc-0".to_string()),
            None,
        )
        .await;
        comp.await_main_pin_intent(&pin_uri).await;

        SutNavHistoryDrive::pin_block(&comp, holon_api::Region::RightSidebar, &pin_uri).await;

        // Dump navigation_history to find the pin row's `id` (the SUT-assigned
        // history_id).
        let rows = comp
            .engine()
            .db_handle()
            .query(
                "SELECT id, region, block_id FROM navigation_history",
                std::collections::HashMap::new(),
            )
            .await
            .expect("[unpin-probe] navigation_history query");
        eprintln!("[unpin-probe] navigation_history has {} rows:", rows.len());
        for r in &rows {
            let id = r.get("id").map(|v| format!("{v:?}")).unwrap_or_default();
            let region = r.get("region").and_then(|v| v.as_string()).unwrap_or("?");
            let block = r.get("block_id").and_then(|v| v.as_string()).unwrap_or("?");
            eprintln!("[unpin-probe]   id={id} region={region} block_id={block}");
        }
        // The right-sidebar pin row's id.
        let pin_hid: i64 = rows
            .iter()
            .find(|r| {
                r.get("block_id")
                    .and_then(|v| v.as_string())
                    .map(|b| b == "block:ref-block-0")
                    .unwrap_or(false)
                    && r.get("region")
                        .and_then(|v| v.as_string())
                        .map(|reg| reg.contains("right"))
                        .unwrap_or(false)
            })
            .and_then(|r| r.get("id"))
            .and_then(|v| v.as_i64())
            .expect("[unpin-probe] no right-sidebar pin row for ref-block-0 in navigation_history");
        eprintln!("[unpin-probe] SUT-assigned pin history_id = {pin_hid}");

        // Unpin it via the cap (close(history_id)) and confirm focus_roots
        // clears.
        SutNavHistoryDrive::unpin_block(&comp, pin_hid).await;

        let mut params = std::collections::HashMap::new();
        params.insert("r".to_string(), Value::String("right_sidebar".to_string()));
        let fr = comp
            .engine()
            .db_handle()
            .query(
                "SELECT region, root_id FROM focus_roots WHERE region = $r",
                params,
            )
            .await
            .expect("[unpin-probe] focus_roots query");
        let roots: Vec<String> = fr
            .iter()
            .filter_map(|r| {
                r.get("root_id")
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
            })
            .collect();
        eprintln!("[unpin-probe] focus_roots(right_sidebar) after unpin = {roots:?}");
        assert!(
            !roots.iter().any(|i| i == "block:ref-block-0"),
            "[unpin-probe] close(history_id={pin_hid}) must remove the pin from \
             focus_roots(right_sidebar); still present: {roots:?}"
        );
    }

    /// PROBE — is headless `go_home` IDEMPOTENT when already home? The boot
    /// focuses Home, so `go_home`×3 must add no `navigation_history` row and
    /// leave none NULL: `focus` keeps one row per same target.
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_go_home_idempotency_probe() {
        let comp = HeadlessFrontendComponent::new(
            &[("doc0.org", "#+ID: ref-doc-0\n* Doc zero\n")],
            Duration::from_millis(300),
        )
        .await;
        let main_rows = || async {
            comp.engine()
                .db_handle()
                .query(
                    "SELECT id, block_id FROM navigation_history WHERE region = 'main'",
                    std::collections::HashMap::new(),
                )
                .await
                .expect("[gohome-probe] navigation_history query")
        };

        let before = main_rows().await;
        for _ in 0..3 {
            SutNavHistoryWrite::apply_navigate_home(&comp, CapRegion::Main).await;
        }
        let after = main_rows().await;

        assert_eq!(
            after, before,
            "[gohome-probe] go_home when already home must add no history row"
        );
        assert!(
            after
                .iter()
                .all(|r| r.get("block_id").and_then(|v| v.as_string()).is_some()),
            "[gohome-probe] every Main history row must name a block: {after:?}"
        );
    }

    /// PROBE (nav-history fold into the wide PBT): two questions, answered
    /// empirically. (1) What `navigation_history.id`s does the WIDE boot
    /// assign (boot focus + the driven `NavigateFocus(page_root)`)? These
    /// set the exact `next_history_id` / `open_pins.history_id` constants
    /// the wide oracle must mirror to fold Pin/Unpin.
    /// (2) Do `FocusEditableText` / `create_document` — already in the wide
    /// alphabet — write SUT `navigation_history` rows the oracle wouldn't
    /// mirror? If so, they silently advance the AUTOINCREMENT and would
    /// desync Pin/Unpin id alignment + Back/Forward stack depth. The counts
    /// after each step decide the fold scope.
    #[tokio::test(flavor = "multi_thread")]
    async fn wide_boot_navigation_history_id_probe() {
        const TREE_ORG: &str = "#+ID: structural-page\n* parent\n:PROPERTIES:\n:ID: \
                                parent\n:END:\n* c1\n:PROPERTIES:\n:ID: c1\n:END:\n* \
                                c2\n:PROPERTIES:\n:ID: c2\n:END:\n";
        let comp = HeadlessFrontendComponent::new_with_loro(
            &[("structural-page.org", TREE_ORG)],
            Duration::from_millis(300),
            true,
        )
        .await;
        let comp = Arc::new(comp);

        async fn nav_rows(comp: &HeadlessFrontendComponent) -> Vec<(i64, String, String)> {
            let rows = comp
                .engine()
                .db_handle()
                .query(
                    "SELECT id, region, block_id FROM navigation_history ORDER BY id",
                    std::collections::HashMap::new(),
                )
                .await
                .expect("[navid-probe] navigation_history query");
            rows.iter()
                .map(|r| {
                    (
                        r.get("id").and_then(|v| v.as_i64()).unwrap_or(-1),
                        r.get("region")
                            .and_then(|v| v.as_string())
                            .unwrap_or("?")
                            .to_string(),
                        r.get("block_id")
                            .and_then(|v| v.as_string())
                            .unwrap_or("<NULL>")
                            .to_string(),
                    )
                })
                .collect()
        }

        let boot = nav_rows(&comp).await;
        eprintln!("[navid-probe/boot] {boot:?}");

        SutFocusWrite::apply_navigate_focus(
            &*comp,
            CapRegion::Main,
            &EntityUri::parse("block:structural-page").unwrap(),
        )
        .await;
        comp.settle().await;
        let after_nav = nav_rows(&comp).await;
        eprintln!("[navid-probe/after-nav-page] {after_nav:?}");

        SutFocusWrite::apply_focus_editable_text(&*comp, &EntityUri::parse("block:c1").unwrap())
            .await;
        comp.settle().await;
        let after_editor = nav_rows(&comp).await;
        eprintln!("[navid-probe/after-focus-editable] {after_editor:?}");

        SutAppLifecycle::create_document(&*comp, "probe-doc.org").await;
        comp.settle().await;
        let after_doc = nav_rows(&comp).await;
        eprintln!("[navid-probe/after-create-doc] {after_doc:?}");

        eprintln!(
            "[navid-probe] SUMMARY rows: boot={} after_nav={} after_editor={} after_doc={} \
             (FocusEditableText/create_document MUST NOT add nav rows to be foldable safely)",
            boot.len(),
            after_nav.len(),
            after_editor.len(),
            after_doc.len()
        );
    }

    /// **C2.0 make-or-break PROBE — does the real headless component's
    /// `block_raw` reduce to the spike's fixed `parent/c1/c2` tree after a
    /// production-create seed, so the structural reconcile loop can run
    /// over it?** The spike proves reconcile over a *bare*
    /// `new_sql_engine_with_structural_ops` (no boot bootstrap).
    /// `HeadlessFrontendComponent` runs the FULL production boot — which
    /// may create journals/default pages (the nav slice's `block:journals` came
    /// from here). If boot leaves extra blocks,
    /// `inv-blocks-match-ref/block_raw` (a full-set compare) would
    /// false-RED against `build_started_ref`'s parent/c1/c2. This probe
    /// DUMPS the booted block_raw, seeds the tree via the SAME production
    /// create op the spike uses, dumps again, then runs split→reconcile→catalog
    /// so the seed/oracle alignment is decided EMPIRICALLY before the SUT
    /// is built.
    #[tokio::test(flavor = "multi_thread")]
    async fn headless_structural_seed_and_reconcile_probe() {
        use std::collections::BTreeSet;

        use holon_api::EntityUri;
        use holon_pbt_core::TransitionRef;
        use holon_pbt_core::capabilities::SutBackend;
        use holon_pbt_core::capabilities::SutBlockTreeWrite;

        use crate::pbt::composed::seed_primitives::C1;
        use crate::pbt::composed::seed_primitives::C2;
        use crate::pbt::composed::seed_primitives::PARENT;
        use crate::pbt::composed::seed_primitives::fixed_ids;
        use crate::pbt::composed::subsystem_seed::build_started_ref;
        use crate::pbt::composed::subsystem_seed::run_with_seeded_ref;
        use crate::pbt::is_synthetic_ref_id;
        use crate::pbt::op_write_cap::IdResolver;
        use crate::pbt::op_write_cap::OpDispatchWriter;
        use crate::pbt::sql_slice::SqlProjectionComponent;

        async fn dump(comp: &HeadlessFrontendComponent, tag: &str) {
            let rows = comp
                .engine()
                .db_handle()
                .query(
                    "SELECT id, parent_id, content FROM block_raw ORDER BY id",
                    std::collections::HashMap::new(),
                )
                .await
                .expect("block_raw dump");
            eprintln!("[struct-probe] {tag}: {} block_raw rows", rows.len());
            for r in &rows {
                let id = r.get("id").and_then(|v| v.as_string()).unwrap_or("?");
                let parent = r
                    .get("parent_id")
                    .and_then(|v| v.as_string())
                    .unwrap_or("<none>");
                let content = r.get("content").and_then(|v| v.as_string()).unwrap_or("");
                eprintln!("[struct-probe]   id={id} parent={parent} content={content:?}");
            }
        }

        // Boot with a SINGLE minimal org page so we see the pure production
        // bootstrap, then the seed delta.
        let comp = HeadlessFrontendComponent::new(
            &[("doc0.org", "#+ID: ref-doc-0\n* Doc zero\n")],
            Duration::from_millis(300),
        )
        .await;
        let comp = Arc::new(comp);
        dump(&comp, "after-boot").await;

        // Capture the booted scaffold ids (everything present BEFORE we seed
        // the working tree) — these become the oracle's seed set so they filter
        // out of the SUT-side id comparison.
        let booted: BTreeSet<EntityUri> = comp
            .engine()
            .db_handle()
            .query("SELECT id FROM block_raw", std::collections::HashMap::new())
            .await
            .expect("booted id query")
            .iter()
            .map(|r| {
                let s = r
                    .get("id")
                    .and_then(|v| v.as_string())
                    .expect("booted id is a string");
                EntityUri::parse(s).expect("parse booted id")
            })
            .collect();

        // Seed the fixed parent/c1/c2 tree via the production create op —
        // EXACTLY `spike::seed_sql` but over the headless component's real
        // engine.
        let ids = fixed_ids();
        let seeder = SqlProjectionComponent::new(comp.engine().clone());
        seeder
            .create_block(&ids.parent, &EntityUri::no_parent(), PARENT)
            .await;
        seeder.create_block(&ids.c1, &ids.parent, C1).await;
        seeder.create_block(&ids.c2, &ids.parent, C2).await;
        comp.settle().await;
        dump(&comp, "after-seed").await;

        // Build a MINIMAL structural capmap: the component as `SutBackend` +
        // the resolver-sharing writer (so split-minted real ids reconcile).
        // Mirror of `sql_structural_wide`, sourced from the headless component.
        let resolver: IdResolver =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
        let mut caps = CapMap::new();
        caps.insert(comp.clone() as Arc<dyn SutBackend>);
        caps.insert(Arc::new(OpDispatchWriter::with_resolver(
            comp.engine().clone(),
            resolver.clone(),
        )) as Arc<dyn SutBlockTreeWrite>);

        async fn sut_ids(caps: &CapMap) -> BTreeSet<EntityUri> {
            caps.expect::<dyn SutBackend>()
                .block_raw_snapshot()
                .await
                .into_iter()
                .map(|b| b.id.clone())
                .collect()
        }

        // The oracle: `build_started_ref` seeds parent/c1/c2 as NON-seed (no
        // `block_documents` entry → compared every tick). Inject each booted
        // scaffold id as `block_documents[id]=no_parent` so it joins
        // `seed_block_ids()` and is filtered from the SUT-side id-set-exact
        // `compare_block_subset`, reducing the comparison to
        // {parent,c1,c2}(+split) on both sides. (Headless analog of E1
        // `SutOrgRead` seeding the oracle from booted blocks — the spike's bare
        // engine has no scaffold to filter.)
        let scaffold_ids: BTreeSet<EntityUri> = booted
            .iter()
            .filter(|id| !is_synthetic_ref_id(id))
            .cloned()
            .collect();
        let inject_seed = |oracle: &mut crate::pbt::reference_state::ReferenceState| {
            for id in &scaffold_ids {
                oracle
                    .domain
                    .block_state
                    .block_documents
                    .insert(id.clone(), EntityUri::no_parent());
            }
        };

        // (1) Catalog must be green on the SEEDED state (no split yet).
        {
            let mut oracle = build_started_ref(&BTreeSet::new());
            inject_seed(&mut oracle);
            let report = crate::pbt::invariants::fixed_point::with_owed_probe(
                crate::pbt::composed::wide_e2e::frontend_owed(&comp),
                run_with_seeded_ref(
                    &crate::pbt::composed::composed_invariant_catalog(),
                    &caps,
                    crate::pbt::reference_state::Resolved::identity(oracle),
                ),
            )
            .await;
            assert!(
                report.failures().is_empty(),
                "[struct-probe] seeded (pre-split) catalog must be green over the headless \
                 component: {:?}",
                report.failures()
            );
            assert!(
                report.ran_ids().contains(&"inv-blocks-match-ref/block_raw"),
                "[struct-probe] non-vacuity: inv-blocks-match-ref/block_raw must RUN (ran: {:?})",
                report.ran_ids()
            );
        }

        // (2) Drive a split through the CapMap (real uuid minted), reconcile
        // the oracle's synthetic `block::split-N` against it, re-run the
        // catalog.
        use holon_pbt_core::TransitionImpl;

        use crate::pbt::transitions::SplitBlock;
        let mut oracle = build_started_ref(&BTreeSet::new());
        inject_seed(&mut oracle);
        let before = sut_ids(&caps).await;
        let split = SplitBlock {
            block_id: ids.c1.clone(),
            position: 1,
        };
        split.apply_to_ref(&mut oracle); // oracle mints synthetic block::split-N
        TransitionImpl::apply_to_sut(&split, &oracle, &mut caps).await; // SUT mints uuid
        comp.settle().await;
        let after = sut_ids(&caps).await;

        let synthetic: Vec<EntityUri> = oracle
            .domain
            .block_state
            .blocks
            .keys()
            .filter(|id| is_synthetic_ref_id(id))
            .cloned()
            .collect();
        let real_new: Vec<EntityUri> = after.difference(&before).cloned().collect();
        eprintln!(
            "[struct-probe] split: {} synthetic {synthetic:?} ↔ {} real {real_new:?}",
            synthetic.len(),
            real_new.len()
        );
        assert_eq!(
            synthetic.len(),
            1,
            "[struct-probe] one synthetic oracle split id"
        );
        assert_eq!(
            real_new.len(),
            1,
            "[struct-probe] one real minted id (before={before:?}, after={after:?})"
        );
        let mut map = std::collections::BTreeMap::new();
        map.insert(synthetic[0].clone(), real_new[0].clone());
        let resolved = oracle.with_resolved_doc_uris(&map);
        std::thread::spawn(move || drop(oracle))
            .join()
            .expect("drop oracle off the async executor");

        let report = crate::pbt::invariants::fixed_point::with_owed_probe(
            crate::pbt::composed::wide_e2e::frontend_owed(&comp),
            run_with_seeded_ref(
                &crate::pbt::composed::composed_invariant_catalog(),
                &caps,
                resolved,
            ),
        )
        .await;
        assert!(
            report.failures().is_empty(),
            "[struct-probe] reconciled (post-split) catalog must be green over the headless \
             component: {:?}",
            report.failures()
        );
        assert!(
            report.ran_ids().contains(&"inv-blocks-match-ref/block_raw"),
            "[struct-probe] non-vacuity (post-split): inv-blocks-match-ref/block_raw must RUN \
             (ran: {:?})",
            report.ran_ids()
        );
        eprintln!(
            "[struct-probe] OK — reconciled structural catalog green over \
             HeadlessFrontendComponent"
        );
    }
}

// ─── Datatype axis (BG-1): free-standing typed entities ───────────────
//
// `SutTypedEntity` over this frontend's real `BackendEngine`: declarations and
// reads of the generated read matview (`<type>`). Writes are
// `typed_entity_sut::TypedEntityWriter`'s, over the same engine.
#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutTypedEntity for HeadlessFrontendComponent {
    async fn declare_typed_schema(
        &self,
        type_name: &str,
        value_columns: Vec<String>,
        computed: Vec<(String, String)>,
        searchable: bool,
    ) {
        let mut fields = vec![holon_api::FieldSchema::new("id", "TEXT").primary_key()];
        // The overflow pair, on every drawn type: the engine stamps
        // `_provenance` onto each create, so a type without it cannot be
        // declared at all. Production yaml carries it for the same reason.
        fields.extend(holon_api::FieldSchema::overflow_pair());
        fields.extend(
            value_columns
                .iter()
                .map(|c| holon_api::FieldSchema::new(c, "TEXT").nullable()),
        );
        let mut type_def = holon_api::TypeDefinition::new(type_name, fields);
        // A drawn type is free-standing, so its home is Holon's own storage.
        // Stated rather than left absent: the admission seat refuses a
        // `computed_persisted` field whose home nobody named.
        type_def.home = Some(
            holon_api::HomeProfileId::parse("holon-native").expect("a well-formed profile id"),
        );
        if searchable {
            let field = |c: &String| {
                holon_api::computation::FieldIdent::try_from(c.clone())
                    .unwrap_or_else(|e| panic!("drawn column {c:?} is not a field name: {e}"))
            };
            type_def.services = Some(holon_api::TypeServices {
                title: field(&value_columns[0]),
                searchable: value_columns.iter().map(field).collect(),
                linkable: false,
                embeddable: false,
                dense_view: None,
                hierarchy: None,
                rich_text: Vec::new(),
            });
        }

        // The computed fields are parsed against the stored columns' declared
        // types, exactly as `TypeRegistry::add_computed_fields` parses a YAML
        // declaration — `ComputedSpec::parse` is the one door, and it refuses a
        // persisted-tier field that does not lower to SQL.
        let engine = holon_api::bounded_engine();
        let declared = type_def.field_types();
        for (name, source) in computed {
            let spec = holon_api::ComputedSpec::parse(
                &name,
                &source,
                holon_api::ComputedTier::ComputedPersisted,
                &declared,
                &engine,
            )
            .unwrap_or_else(|e| {
                panic!(
                    "declare_typed_schema('{type_name}'): computed field '{name}' = {source:?}: {e}"
                )
            });
            type_def.fields.push(holon_api::FieldSchema {
                name,
                sql_type: "TEXT".to_string(),
                lifetime: holon_api::FieldLifetime::Computed {
                    spec: Box::new(spec),
                },
                ..Default::default()
            });
        }
        self.follow_rerendered_operations(type_name).await;
        let registry = self.injector().resolve::<holon_profiles::TypeRegistry>();
        // Through the ADMISSION SEAT, not `declare_type` directly: production
        // declares types here, and a keystone that reached around the seat
        // would be a documented bypass of the CV-E check.
        let profiles = holon_capability::registry::shipped_profiles()
            .expect("the shipped capability profiles must parse");
        let authority = self
            .injector()
            .resolve_async::<dyn holon_core::TypeWriteAuthority>()
            .await;
        holon_app::type_admission::declare_type_admitted(
            &profiles,
            &type_def,
            authority.as_ref(),
            self.engine().db_handle(),
            &registry,
            &self.engine().get_dispatcher(),
        )
        .await
        .unwrap_or_else(|e| {
            panic!("SutTypedEntity::declare_typed_schema('{type_name}') failed: {e}")
        });
    }

    async fn typed_entity_rows(&self, type_name: &str, columns: Vec<String>) -> Vec<Vec<String>> {
        let sql = format!("SELECT {} FROM \"{type_name}\"", columns.join(", "));
        let rows = self.sql_query(&sql).await;
        let mut out: Vec<Vec<String>> = rows
            .iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|c| Self::cell(row, c).unwrap_or_default())
                    .collect()
            })
            .collect();
        out.sort();
        out
    }

    async fn block_raw_ids(&self) -> std::collections::BTreeSet<String> {
        let rows = self.sql_query("SELECT id FROM block_raw").await;
        rows.iter().filter_map(|r| Self::cell(r, "id")).collect()
    }

    async fn typed_entity_operation_surfaces(
        &self,
        type_name: &str,
    ) -> holon_pbt_core::capabilities::OperationSurfaces {
        self.operation_surfaces(type_name)
    }
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutIntegrationConnect for HeadlessFrontendComponent {
    async fn release_integration_peer(&self) {
        self.integration_peer().release();
    }

    async fn integration_operation_surfaces(
        &self,
        entity: &str,
    ) -> holon_pbt_core::capabilities::OperationSurfaces {
        self.operation_surfaces(entity)
    }

    async fn dispatch_integration_op(&self, entity: &str, op: &str) -> Result<(), String> {
        self.engine()
            .execute_operation(
                &holon_api::EntityName::new(entity),
                op,
                HashMap::new(),
                holon_api::OpOrigin::User,
            )
            .await
            .map(|_| ())
            .map_err(|e| format!("{e:#}"))
    }
}

impl HeadlessFrontendComponent {
    fn integration_peer(&self) -> &crate::fake_mcp_module::FakeMcpPeer {
        self.integration_peer
            .as_ref()
            .expect("only a component booted with an integration timing hosts a fake MCP peer")
    }

    /// The operation names `entity` gets from the dispatcher, from the profile
    /// resolver, and from the last re-render followed for it.
    fn operation_surfaces(&self, entity: &str) -> holon_pbt_core::capabilities::OperationSurfaces {
        use holon_core::OperationProvider;
        let entity_name = holon_api::EntityName::new(entity);
        let dispatcher = self
            .engine()
            .get_dispatcher()
            .operations()
            .into_iter()
            .filter(|op| op.entity_name == entity_name)
            .map(|op| op.name)
            .collect();
        let profile = self
            .engine()
            .profile_resolver()
            .operations_for(entity)
            .into_iter()
            .map(|op| op.name)
            .collect();
        let rerendered = self
            .rerendered_operations
            .lock()
            .expect("rerendered_operations poisoned")
            .get(entity)
            .cloned();
        holon_pbt_core::capabilities::OperationSurfaces {
            dispatcher,
            profile,
            rerendered,
        }
    }
}

impl HeadlessFrontendComponent {
    /// Resolve a row of `type_name` on the profile signal's current value and
    /// on every later emission, as `UiWatcher` renders and re-renders, into
    /// `rerendered_operations`. Returns once the current value is recorded, so
    /// a profile change before the call is already in it.
    async fn follow_rerendered_operations(&self, type_name: &str) {
        use futures::StreamExt;
        use futures_signals::signal::SignalExt;
        fn operations_on(
            resolver: &dyn holon::entity_profile::ProfileResolving,
            row: &HashMap<String, holon_api::Value>,
        ) -> BTreeSet<String> {
            resolver
                .resolve(row)
                .operations
                .iter()
                .map(|op| op.name.clone())
                .collect()
        }
        let engine = self.engine();
        let resolver = engine.profile_resolver();
        let mut emissions = resolver.profile_signal().signal_cloned().to_stream();
        emissions
            .next()
            .await
            .expect("a signal yields its current value first");
        let row = HashMap::from([(
            "id".to_string(),
            holon_api::Value::String(
                EntityUri::new(holon_api::EntityName::new(type_name).as_str(), "probe").to_string(),
            ),
        )]);
        let rerendered = Arc::clone(&self.rerendered_operations);
        let type_name = type_name.to_string();
        rerendered
            .lock()
            .expect("rerendered_operations poisoned")
            .insert(type_name.clone(), operations_on(resolver.as_ref(), &row));
        let resolver = Arc::downgrade(resolver);
        tokio::spawn(async move {
            while emissions.next().await.is_some() {
                let Some(resolver) = resolver.upgrade() else {
                    return;
                };
                let operations = operations_on(resolver.as_ref(), &row);
                rerendered
                    .lock()
                    .expect("rerendered_operations poisoned")
                    .insert(type_name.clone(), operations);
            }
        });
    }
}

// ─── Read-only homes (`inv-read-only-home-refuses-writes`) ───────────────
//
// The vault's read-only set is not re-derived here: it is asked of the
// PRODUCTION `WriteTierAuthority` — the same object the dispatcher consults —
// so the invariant measures the decision the app actually makes rather than a
// second rule that could agree while production's diverges.

impl HeadlessFrontendComponent {
    /// The production authority every writer in this session consults — the
    /// same object the operation dispatcher, the content cell and the pairing
    /// re-import hold. Public so a two-instance oracle can ask the RECEIVING
    /// device for its own verdict rather than re-deriving one.
    pub async fn write_tier_authority(&self) -> Option<Arc<dyn holon_core::WriteTierAuthority>> {
        self.injector()
            .optional_resolve_async::<dyn holon_core::WriteTierAuthority>()
            .await
    }

    /// `(id, content)` for every `block_raw` row the production authority
    /// refuses writes to, sorted. Empty — after ONE atomic read — for a vault
    /// with no read-only-format document, which is every org-only draw.
    async fn read_only_rows(&self) -> Vec<(String, String)> {
        let Some(authority) = self.write_tier_authority().await else {
            return Vec::new();
        };
        if !authority.any_read_only_documents() {
            return Vec::new();
        }
        let mut rows = Vec::new();
        for row in self.sql_query("SELECT id, content FROM block_raw").await {
            let (Some(id), Some(content)) = (Self::cell(&row, "id"), Self::cell(&row, "content"))
            else {
                continue;
            };
            let refused = authority
                .refusal_for(&id)
                .unwrap_or_else(|e| panic!("[read-only homes] authority failed for {id}: {e}"))
                .is_some();
            if refused {
                rows.push((id, content));
            }
        }
        rows.sort();
        rows
    }

    /// Take the post-ingest baseline. Called by the composed builder once the
    /// boot ingest has settled and before the first transition, so what it
    /// captures is what the FILE said.
    pub(crate) async fn snapshot_read_only_ingest(&self) {
        let rows = self.read_only_rows().await;
        *self
            .read_only_ingest
            .lock()
            .expect("read_only_ingest poisoned") = Some(rows);
    }
}

/// The files that a notice about texts that are no page names, and how many it
/// counts. `None` for each other notice.
fn files_that_are_no_page(notice: &holon_conditions::FileSyncNotice) -> Option<(Vec<&str>, usize)> {
    let headline = &notice.detail.headline;
    let no_page = headline
        .split_once("cannot read the text of ")
        .and_then(|(_, of)| of.split_once(" as a page"));
    let unreadable = || {
        let (_, of) = headline.split_once("Holon cannot read ")?;
        of.split_once(". All other pages go on")
    };
    let (first, _) = no_page.or_else(unreadable)?;
    let body = &notice.detail.body;
    assert!(!body[0].trim().is_empty(), "no reason in {notice:?}");
    let Some((at, count)) = body.iter().enumerate().find_map(|(at, line)| {
        let count = line.strip_suffix(" notices of this kind stand:")?;
        Some((at, count.parse().expect("the notice counts its files")))
    }) else {
        return Some((vec![first], 1));
    };
    let named = body[at + 1..]
        .iter()
        .filter_map(|line| line.split_once(": "));
    Some((named.map(|(file, _)| file).collect(), count))
}

/// The final path components of the files `kind` names, in its order.
fn named_file_names(kind: &holon_conditions::ConditionKind) -> Vec<String> {
    let name = |path: &str| {
        Path::new(path)
            .file_name()
            .unwrap_or_else(|| panic!("condition names a file with no name: {path}"))
            .to_string_lossy()
            .into_owned()
    };
    match kind {
        holon_conditions::ConditionKind::BlockInTwoFiles {
            owner_file,
            copy_files,
        }
        | holon_conditions::ConditionKind::BlockEditedInTwoFiles {
            owner_file,
            copy_files,
        } => std::iter::once(owner_file)
            .chain(copy_files)
            .map(|f| name(f))
            .collect(),
        holon_conditions::ConditionKind::DeletedBlockKeptInFile { file }
        | holon_conditions::ConditionKind::DeletionEndedByEdit { file }
        | holon_conditions::ConditionKind::DeletedBlockChangedInHolon { file }
        | holon_conditions::ConditionKind::FileEditOverruled { file, .. }
        | holon_conditions::ConditionKind::HolonEditOverruled { file, .. } => vec![name(file)],
        holon_conditions::ConditionKind::FileSync(notice) => files_that_are_no_page(notice)
            .map_or_else(Vec::new, |(files, _)| {
                files.into_iter().map(&name).collect()
            }),
        holon_conditions::ConditionKind::VaultIngestFailed(refusals) => refusals
            .examples()
            .iter()
            .map(|file| name(&file.path))
            .collect(),
        holon_conditions::ConditionKind::DeletionUndoneBlockInOtherFile { file, copy_files } => {
            std::iter::once(file)
                .chain(copy_files)
                .map(|f| name(f))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The conditions this session's production writers have actually raised.
///
/// Reads `ConditionBus::current()` — the very object the frontends subscribe
/// to — rather than re-deriving degradation from the store, so a bus nothing
/// raises on shows up as a missing disclosure instead of a quiet pass.
#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutConditions for HeadlessFrontendComponent {
    async fn conditions_now(&self) -> Vec<holon_pbt_core::capabilities::RaisedCondition> {
        let Some(bus) = self.degraded_bus() else {
            return Vec::new();
        };
        bus.current()
            .into_iter()
            .map(|c| holon_pbt_core::capabilities::RaisedCondition {
                kind: c.reason.condition_kind().to_string(),
                files: named_file_names(&c.reason),
                count: match &c.reason {
                    holon_conditions::ConditionKind::VaultIngestFailed(refusals) => {
                        Some(refusals.count().get())
                    }
                    holon_conditions::ConditionKind::FileSync(notice) => {
                        files_that_are_no_page(notice).map(|(_, count)| count)
                    }
                    _ => None,
                },
                message: match &c.reason {
                    holon_conditions::ConditionKind::PreviousRunPanicked { message, .. }
                    | holon_conditions::ConditionKind::TaskPanicked { message, .. } => {
                        Some(message.clone())
                    }
                    holon_conditions::ConditionKind::VaultFileEmptied { seen } => {
                        Some(seen.clone())
                    }
                    holon_conditions::ConditionKind::DatabaseHeld { hold, .. } => {
                        Some(crate::pbt::transitions::database_hold_message(*hold))
                    }
                    _ => None,
                },
                subject: c.subject,
            })
            .collect()
    }
}

/// The bytes of every file the panic records live in, by path.
fn panic_record_files(config_dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    use holon_frontend::panic_record::RECORD_FILE;
    use holon_frontend::panic_record::SEEN_DIR;
    use holon_frontend::panic_record::UNSHOWN_DIR;
    let list = |dir: &Path| -> Vec<PathBuf> {
        match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .map(|e| e.expect("[crash history] a record dir entry").path())
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("[crash history] list {}: {e}", dir.display()),
        }
    };
    let mut paths: Vec<PathBuf> = list(config_dir)
        .into_iter()
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n == RECORD_FILE || (n.contains("dropped-panics") && n.ends_with(".json"))
            })
        })
        .collect();
    paths.extend(list(&config_dir.join(UNSHOWN_DIR)));
    paths.extend(list(&config_dir.join(SEEN_DIR)));
    paths
        .into_iter()
        .map(|p| {
            let bytes = std::fs::read(&p)
                .unwrap_or_else(|e| panic!("[crash history] read {}: {e}", p.display()));
            (p, bytes)
        })
        .collect()
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutCrashHistory for HeadlessFrontendComponent {
    async fn crash_history_now(&self) -> holon_pbt_core::capabilities::CrashHistoryRead {
        let dir = self.store.config_dir();
        let before = panic_record_files(&dir);
        let history = holon_frontend::crash_history::CrashHistory::read(&dir);
        let after = panic_record_files(&dir);
        let changed_by_reading = before
            .keys()
            .chain(after.keys())
            .filter(|p| before.get(*p) != after.get(*p))
            .map(|p| p.display().to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        holon_pbt_core::capabilities::CrashHistoryRead {
            records: history
                .records
                .iter()
                .map(|e| holon_pbt_core::capabilities::ShownCrash {
                    kept: e.kept.label().to_string(),
                    location: e.record.location.clone(),
                    message: e.record.message.clone(),
                })
                .collect(),
            other_entries: history.other_headlines(),
            changed_by_reading,
        }
    }
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutReadOnlyHomes for HeadlessFrontendComponent {
    async fn read_only_blocks_at_ingest(&self) -> Vec<(String, String)> {
        self.read_only_ingest
            .lock()
            .expect("read_only_ingest poisoned")
            .clone()
            .expect(
                "[read-only homes] the ingest baseline was never taken — the composed builder \
                 must call `snapshot_read_only_ingest` after boot, or the invariant would compare \
                 the store against itself",
            )
    }

    async fn read_only_blocks_now(&self) -> Vec<(String, String)> {
        self.read_only_rows().await
    }

    async fn read_only_undeclared_children(&self) -> Vec<(String, String)> {
        let Some(authority) = self.write_tier_authority().await else {
            return Vec::new();
        };
        if !authority.any_read_only_documents() {
            return Vec::new();
        }
        let mut children = Vec::new();
        for row in self.sql_query("SELECT id, parent_id FROM block_raw").await {
            let (Some(id), Some(parent)) = (Self::cell(&row, "id"), Self::cell(&row, "parent_id"))
            else {
                continue;
            };
            let refused = |r: holon_core::Result<Option<holon_core::EditRefused>>, of: &str| {
                r.unwrap_or_else(|e| panic!("[read-only homes] authority failed for {of}: {e}"))
                    .is_some()
            };
            if refused(authority.refusal_for(&parent), &parent)
                && !refused(authority.refusal_for(&id), &id)
            {
                children.push((id, parent));
            }
        }
        children.sort();
        children
    }

    async fn offered_ops_refused_by_write_tier(&self, block_id: &str) -> Vec<(String, String)> {
        let reactive = self.reactive();
        let uri = holon_api::EntityUri::parse(block_id).expect("a block id is an entity uri");
        let offered = holon_frontend::value_fns::ops_of::ops_rows_for_uri(
            &uri,
            &*reactive,
            &holon_api::widget_spec::DataRow::new(),
        );
        let dispatcher = self.engine().get_dispatcher();
        let mut subject: holon_api::StorageEntity = std::collections::HashMap::new();
        subject.insert("id".into(), holon_api::Value::String(block_id.to_string()));
        let refusal_of = |entity_name: &str| {
            dispatcher
                .write_tier_refusal(entity_name, &subject, &holon_api::OpOrigin::User)
                .unwrap_or_else(|e| {
                    panic!("[read-only homes] write tier failed on {block_id}: {e}")
                })
                .map(|refusal| refusal.to_string())
        };
        // A widget binds its own operations from the row rather than from
        // `ops_of` (`state_toggle`'s cycle, `editable_text`'s `set_field`, the
        // block chords `render_entity` unions on), so each bound op is an offer
        // of its own — in EVERY region, not only Main.
        // `describe_ui` and the slice's trees are built through the headless
        // services, which judge the write tier on their own.
        let offered_headless = holon_frontend::value_fns::ops_of::ops_rows_for_uri(
            &uri,
            &*self.services(),
            &holon_api::widget_spec::DataRow::new(),
        );
        let resolved = reactive.snapshot_resolved(&holon_api::root_layout_block_uri());
        let bound = holon_frontend::focus_path::bound_operations_on(&resolved, &uri)
            .into_iter()
            .filter_map(|(label, entity_name)| {
                refusal_of(&entity_name).map(|refusal| (label, refusal))
            })
            .collect::<Vec<_>>();
        offered
            .iter()
            .chain(offered_headless.iter())
            .filter_map(|row| {
                let field = |key: &str| {
                    row.get(key)
                        .and_then(|v| v.as_string())
                        .unwrap_or_else(|| panic!("an ops_of row carries `{key}`: {row:?}"))
                        .to_string()
                };
                let name = field("name");
                refusal_of(&field("entity_name")).map(|refusal| (name, refusal))
            })
            .chain(bound)
            .collect()
    }

    async fn read_only_write_attempts(&self) -> (usize, usize) {
        *self
            .read_only_attempts
            .lock()
            .expect("read_only_attempts poisoned")
    }

    async fn read_only_ingest_compound_attempts(&self) -> (usize, usize) {
        *self
            .read_only_ingest_compound
            .lock()
            .expect("read_only_ingest_compound poisoned")
    }

    async fn raised_degraded_conditions(&self) -> Vec<String> {
        let Some(bus) = self
            .injector()
            .optional_resolve_async::<Arc<holon_conditions::ConditionBus>>()
            .await
        else {
            return Vec::new();
        };
        bus.subscribe()
            .current
            .iter()
            .map(|c| c.reason.condition_kind().to_string())
            .collect()
    }
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutUnschemedIdDispatch for HeadlessFrontendComponent {
    async fn assert_unschemed_block_id_refused(&self, bare_id: &str) {
        let mut params: holon_api::StorageEntity = std::collections::HashMap::new();
        params.insert("id".into(), holon_api::Value::String(bare_id.to_string()));
        params.insert("field".into(), holon_api::Value::String("content".into()));
        params.insert("value".into(), holon_api::Value::String("edited".into()));
        let outcome = self
            .engine()
            .execute_operation(
                &holon_api::EntityName::from("block".to_string()),
                "set_field",
                params,
                holon_api::OpOrigin::User,
            )
            .await;
        let message = match outcome {
            Ok(_) => panic!(
                "[unschemed id] block/set_field on {bare_id:?} was ACCEPTED; the operation \
                 boundary must refuse an entity reference that carries no scheme"
            ),
            Err(e) => format!("{e:#}"),
        };
        let expected = holon_api::UnschemedEntityReference {
            param: "id".to_string(),
            operation: "block/set_field".to_string(),
            value: bare_id.to_string(),
            expected_scheme: "block".to_string(),
        }
        .to_string();
        assert!(
            message.contains(&expected),
            "[unschemed id] block/set_field on {bare_id:?} was refused for the wrong reason.\n \
             expected the boundary refusal: {expected}\n got: {message}"
        );
    }
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutCyclicPlaceAttempt for HeadlessFrontendComponent {
    async fn attempt_place_under_own_descendant(
        &self,
        id: &holon_api::EntityUri,
        descendant: &holon_api::EntityUri,
    ) {
        // Both ends may be oracle synthetics (`block::create-N` from a slot
        // birth); production only knows the minted ids.
        let id = self.resolve_id(id);
        let descendant = self.resolve_id(descendant);
        let mut params: holon_api::StorageEntity = std::collections::HashMap::new();
        params.insert("id".into(), holon_api::Value::String(id.to_string()));
        params.insert(
            "parent_id".into(),
            holon_api::Value::String(descendant.to_string()),
        );
        let outcome = within_cycle_watchdog(
            format!("move_block({id} under its descendant {descendant})"),
            self.engine().execute_operation(
                &holon_api::EntityName::from("block".to_string()),
                "move_block",
                params,
                holon_api::OpOrigin::User,
            ),
        )
        .await;
        let expected = holon_api::ApiError::CyclicMove {
            id: id.to_string(),
            target_parent: descendant.to_string(),
        }
        .to_string();
        let message = match outcome {
            Ok(_) => panic!(
                "[cyclic place] move_block({id} under its descendant {descendant}) was ACCEPTED; \
                 the store now holds a parent cycle.\n expected the refusal: {expected}"
            ),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            message.contains(&expected),
            "[cyclic place] move_block({id} under its descendant {descendant}) was refused \
             for the wrong reason.\n expected: {expected}\n got: {message}"
        );
    }
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutPrivateFieldWriteAttempt for HeadlessFrontendComponent {
    async fn attempt_private_field_write(
        &self,
        id: &holon_api::EntityUri,
        field: holon_pbt_core::capabilities::PrivateFieldName,
        via: holon_pbt_core::capabilities::GenericWrite,
        value: &str,
    ) {
        use holon_pbt_core::capabilities::GenericWrite;
        let column = field.column();
        let set_field =
            serde_json::json!({ "id": id.to_string(), "field": column, "value": value });
        let update = serde_json::json!({ "id": id.to_string(), column: value });
        let what = format!("{via:?} of {column} = {value:?} on {id}");
        let dispatch = |op: &'static str, params: serde_json::Value| async move {
            let params: holon_api::StorageEntity = params
                .as_object()
                .expect("params are a JSON object")
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().into(),
                        holon_api::Value::String(v.as_str().expect("string param").to_string()),
                    )
                })
                .collect();
            match self
                .engine()
                .execute_operation(
                    &holon_api::EntityName::from("block".to_string()),
                    op,
                    params,
                    holon_api::OpOrigin::User,
                )
                .await
            {
                Ok(_) => Err(format!("{op} was ACCEPTED")),
                Err(e) => Ok(format!("{e:#}")),
            }
        };
        let mcp = |op: &'static str, params: serde_json::Value| {
            self.call_mcp_tool_expecting_error(
                "execute_operation",
                serde_json::json!({ "entity_name": "block", "operation": op, "params": params }),
            )
        };
        let outcome = within_cycle_watchdog(what.clone(), async {
            match via {
                GenericWrite::SetField => dispatch("set_field", set_field).await,
                GenericWrite::Update => dispatch("update", update).await,
                GenericWrite::McpSetField => mcp("set_field", set_field).await,
                GenericWrite::McpUpdate => mcp("update", update).await,
            }
        })
        .await;
        let route = match holon_api::schema::BLOCK.field(column).map(|f| f.intent) {
            Some(holon_api::schema::FieldIntent::Private(private)) => private.route,
            other => panic!("block.{column} is not declared private: {other:?}"),
        };
        let expected = holon_api::BlockWriteFieldError::Private {
            field: column.to_string(),
            route,
        }
        .to_string();
        let message = outcome.unwrap_or_else(|accepted| {
            panic!(
                "[private field] {what}: {accepted}; only {route} may write {column}.\n \
                 expected: {expected}"
            )
        });
        assert!(
            message.contains(&expected),
            "[private field] {what} was refused for the wrong reason.\n expected: \
             {expected}\n got: {message}"
        );
    }
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutShapeEdit for HeadlessFrontendComponent {
    async fn apply_shape_edit(
        &self,
        ops: Vec<holon_api::Operation>,
        origin: holon_api::OpOrigin,
    ) -> Result<(), String> {
        let compared_before = holon_core::shape_gate::ShapeAudit::global().log().compared;
        let ops = ops.into_iter().map(|op| self.resolve_op_ids(op)).collect();
        let outcome = self
            .engine()
            .execute_plan(ops, origin)
            .await
            .map_err(|e| format!("{e:#}"));
        crate::pbt::invariants::bodies::shape_sim_matches_authority::record_edit(
            outcome.is_ok(),
            holon_core::shape_gate::ShapeAudit::global().log().compared - compared_before,
        );
        self.shape_edit_outcomes
            .lock()
            .expect("shape_edit_outcomes poisoned")
            .push(outcome.clone());
        outcome
    }

    async fn apply_held_shape_pair(
        &self,
        first: (holon_api::Operation, holon_api::OpOrigin),
        second: (holon_api::Operation, holon_api::OpOrigin),
    ) {
        let engine = self.engine();
        let spawn = |(op, origin): (holon_api::Operation, holon_api::OpOrigin)| {
            let op = self.resolve_op_ids(op);
            let params: holon_api::StorageEntity = op
                .params
                .into_iter()
                .map(|(k, v)| (Arc::from(k.as_str()), v))
                .collect();
            tokio::spawn(engine.execute_operation(&op.entity_name, &op.op_name, params, origin))
        };
        let hold = engine.dispatch_hold();
        let held = first.0.op_name.clone();
        hold.hold_next_judged("block", &held);
        let first = spawn(first);
        tokio::time::timeout(Duration::from_secs(10), async {
            while hold.parked_runs("block", &held) != 1 {
                assert!(
                    !first.is_finished(),
                    "[SutShapeEdit::apply_held_shape_pair] the first write finished without \
                     parking after its judgement"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("[SutShapeEdit::apply_held_shape_pair] the first write never parked");
        let waiting_before = engine.admission().census().waiting;
        let mut second = spawn(second);
        let second_joined = tokio::time::timeout(
            Duration::from_secs(10),
            crate::polling::until_woken_or_joined(&mut self.store_wake(), &mut second, || {
                engine.admission().census().waiting != waiting_before
            }),
        )
        .await
        .unwrap_or_else(|_| {
            let census = engine.admission().census();
            panic!(
                "[SutShapeEdit::apply_held_shape_pair] the second write neither waited nor \
                 finished: census waiting {} (before {waiting_before}), released {}; parked \
                 runs {:?}",
                census.waiting,
                census.released,
                hold.parked_names()
            )
        });
        hold.release(1, Duration::from_secs(10))
            .await
            .unwrap_or_else(|e| panic!("[SutShapeEdit::apply_held_shape_pair] {e:#}"));
        let joined = |write| async move {
            tokio::time::timeout(Duration::from_secs(30), write)
                .await
                .expect("[SutShapeEdit::apply_held_shape_pair] a write never finished")
        };
        let first = joined(first).await;
        let second = match second_joined {
            Some(second) => second,
            None => joined(second).await,
        };
        for outcome in [first, second] {
            let outcome = outcome
                .expect("[SutShapeEdit::apply_held_shape_pair] a write's task panicked")
                .map(|_| ())
                .map_err(|e| format!("{e:#}"));
            self.shape_edit_outcomes
                .lock()
                .expect("shape_edit_outcomes poisoned")
                .push(outcome);
        }
    }

    async fn shape_audit(&self) -> (usize, Vec<String>) {
        let log = holon_core::shape_gate::ShapeAudit::global().log();
        (log.compared, log.divergences)
    }

    async fn shape_edit_outcomes(&self) -> Vec<Result<(), String>> {
        self.shape_edit_outcomes
            .lock()
            .expect("shape_edit_outcomes poisoned")
            .clone()
    }
}

#[async_trait::async_trait(?Send)]
impl holon_pbt_core::capabilities::SutReadOnlyEditAttempt for HeadlessFrontendComponent {
    async fn attempt_read_only_edit(&self, block_id: &str, content: &str) -> Result<(), String> {
        let mut params: holon_api::StorageEntity = std::collections::HashMap::new();
        params.insert("id".into(), holon_api::Value::String(block_id.to_string()));
        params.insert("field".into(), holon_api::Value::String("content".into()));
        params.insert(
            "value".into(),
            holon_api::Value::String(content.to_string()),
        );
        let outcome = self
            .engine()
            .execute_operation(
                &holon_api::EntityName::from("block".to_string()),
                "set_field",
                params,
                holon_api::OpOrigin::User,
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string());
        let mut counts = self
            .read_only_attempts
            .lock()
            .expect("read_only_attempts poisoned");
        counts.0 += 1;
        if outcome.is_err() {
            counts.1 += 1;
        }
        outcome
    }

    async fn attempt_ingest_compound(&self, block_id: &str) -> Result<(), String> {
        // The block's OWN stored source, so an accepted compound writes back
        // what the file already said: the verdict is what this measures, and
        // the store is left exactly as the ingest left it.
        let source = self
            .sql_query(&format!(
                "SELECT content FROM block_raw WHERE id = '{block_id}'"
            ))
            .await
            .first()
            .and_then(|row| Self::cell(row, "content"))
            .unwrap_or_else(|| {
                panic!(
                    "[read-only homes] {block_id} is declared read-only-homed but has no \
                     block_raw row to re-write"
                )
            });
        let mut params: holon_api::StorageEntity = std::collections::HashMap::new();
        params.insert("id".into(), holon_api::Value::String(block_id.to_string()));
        params.insert(
            "field".into(),
            holon_api::Value::String(holon_api::SOURCE_TEXT_FIELD.into()),
        );
        params.insert("value".into(), holon_api::Value::String(source));
        let outcome = self
            .engine()
            .execute_operation(
                &holon_api::EntityName::from("block".to_string()),
                "set_field",
                params,
                holon_api::OpOrigin::Ingest,
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string());
        let mut counts = self
            .read_only_ingest_compound
            .lock()
            .expect("read_only_ingest_compound poisoned");
        counts.0 += 1;
        if outcome.is_err() {
            counts.1 += 1;
        }
        outcome
    }
}
