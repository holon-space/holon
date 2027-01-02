use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;

use async_trait::async_trait;
use futures::future::FutureExt;
use serde_json;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;
pub use turso_core::ConnectOpts;
use turso_core::Database;
use turso_core::OpenFlags;
use turso_core::types::RelationChangeEvent;
use turso_sdk_kit::rsapi::DatabaseChangeType;
use turso_sdk_kit::rsapi::TursoConnection;
use turso_sdk_kit::rsapi::TursoDatabaseConfig;

/// Host-IO seam for wasm32: browser workers register their `turso_core::IO`
/// implementation (e.g. an OPFS shim) here before opening a file-backed
/// database. Insert-only — a second registration is a wiring bug.
#[cfg(all(not(target_family = "unix"), target_family = "wasm"))]
pub mod wasm_io {
    use std::cell::RefCell;
    use std::sync::Arc;

    // thread_local because host IO shims (e.g. the browser worker's OPFS
    // shim) are deliberately not Send/Sync; the engine and its Turso actor
    // all run on the worker's single napi thread.
    thread_local! {
        static IO: RefCell<Option<Arc<dyn turso_core::IO>>> = const { RefCell::new(None) };
    }

    pub fn register(io: Arc<dyn turso_core::IO>) {
        IO.with(|slot| {
            let mut slot = slot.borrow_mut();
            assert!(
                slot.is_none(),
                "wasm IO already registered — register must be called exactly once per thread"
            );
            *slot = Some(io);
        });
    }

    pub fn registered() -> Option<Arc<dyn turso_core::IO>> {
        IO.with(|slot| slot.borrow().clone())
    }
}

use holon_api::Batch;
use holon_api::BatchMetadata;
use holon_api::BatchTraceContext;
use holon_api::BatchWithMetadata;
use holon_api::CHANGE_ORIGIN_COLUMN;
use holon_api::Change;
use holon_api::ChangeOrigin;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use holon_api::ClockExt as _;
use holon_api::FieldFormat;
use holon_api::FormatError;
use holon_api::Mono;
use holon_api::NotJson;
use holon_api::QuantityCell;
use holon_api::Value;
use holon_core::storage::Filter;
use holon_core::storage::Resource;
use holon_core::storage::Result;
use holon_core::storage::StorageBackend;
use holon_core::storage::StorageEntity;
use holon_core::storage::StorageError;

use crate::actor_watch::ActorSender;
use crate::actor_watch::ActorWatch;
use crate::actor_watch::Envelope;
use crate::commit_event::CommitEvent;
use crate::matview_lease::KEPT_IDLE_VIEWS;
use crate::matview_lease::LeaseGrant;
use crate::matview_lease::MatviewStats;
use crate::matview_lease::ViewLease;
use crate::matview_lease::ViewState;
use crate::matview_lease::ViewWaiter;
use crate::schema_catalog::CatalogColumn;
use crate::schema_catalog::SchemaCatalog;
use crate::sql_parser::extract_created_tables;
use crate::sql_parser::extract_table_refs;
use crate::sql_parser::parse_sql;
use crate::sql_utils::rewrite_named_params;
use crate::watch_view_rebuild::Listened;
use crate::watch_view_rebuild::ListenedTo;
use crate::watch_view_rebuild::ViewRebuild;

// ============================================================================
// Types moved from turso_actor.rs
// ============================================================================

/// Database operation phase for observability and debugging
///
/// Note: DDL is allowed in ALL phases because MatViews are created dynamically
/// when users navigate to blocks with PRQL queries. The actor's value is
/// SERIALIZATION, not phase-based blocking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DatabasePhase {
    /// Startup phase - schema initialization in progress
    #[default]
    SchemaInit,
    /// Normal operation - all DDL complete, application running
    Ready,
    /// Shutting down - rejecting new commands
    ShuttingDown,
}

/// Priority levels for different operation types.
pub mod priority {
    /// Core schema DDL (blocks, commands, etc.)
    pub const DDL_CORE: u32 = 100;
    /// Module-specific DDL (todoist tables, etc.)
    pub const DDL_MODULE: u32 = 90;
    /// Materialized views
    pub const DDL_MATVIEW: u32 = 50;
    /// Data manipulation operations
    pub const DML: u32 = 0;
}

/// Unique identifier for a pending DDL operation.
pub type OperationId = u64;

/// A pending DDL operation with dependency information.
struct PendingDdl {
    id: OperationId,
    sql: String,
    provides: Vec<Resource>,
    requires: Vec<Resource>,
    priority: u32,
    completion: DdlCompletion,
}

/// Who is waiting on a DDL operation's result.
enum DdlCompletion {
    /// The caller that submitted the DDL.
    Caller(oneshot::Sender<Result<()>>),
    /// A `CREATE MATERIALIZED VIEW` issued to satisfy a view lease: on success
    /// the view flips to `Live` and every parked waiter is granted.
    ViewCreate { view_name: String },
}

/// The body of one transaction of the actor.
enum TxWork {
    Fixed(Vec<(String, Vec<turso::Value>)>),
    Decided {
        reads: Vec<(String, Vec<turso::Value>)>,
        decide: TxDecide,
        max_rounds: usize,
    },
}

/// The answer of a [`TxDecide`] to the rows of one round of reads.
#[derive(Debug, Clone)]
pub enum TxNext {
    Nothing,
    Write(Vec<(String, Vec<turso::Value>)>),
    /// Run these reads too, in the same transaction, and call again with the
    /// rows of these reads only.
    Read(Vec<(String, Vec<turso::Value>)>),
}

/// Gets the rows of each read of a round, in order, while the transaction is
/// open. It runs on the actor, so every other command of the store waits for
/// it: it must not wait for anything.
pub type TxDecide = Box<dyn FnMut(Vec<Vec<StorageEntity>>) -> TxNext + Send>;

/// The rounds of reads that one [`DbHandle::transaction_decided`] can have.
pub const TX_READ_ROUNDS: usize = 4;

/// A read that writes would keep its write whenever the transaction commits.
fn assert_select(sql: &str, i: usize) {
    assert!(
        sql.trim_start()
            .get(..6)
            .is_some_and(|word| word.eq_ignore_ascii_case("SELECT")),
        "read {i} is not a SELECT: {}",
        redact_sql_for_logs(sql)
    );
}

/// Commands that can be sent to the database actor
pub enum DbCommand {
    /// Execute a query (SELECT) with named parameters and return results
    Query {
        sql: String,
        params: HashMap<String, Value>,
        response: oneshot::Sender<Result<Vec<StorageEntity>>>,
    },

    /// Execute a query (SELECT) with positional parameters and return results
    QueryPositional {
        sql: String,
        params: Vec<turso::Value>,
        response: oneshot::Sender<Result<Vec<StorageEntity>>>,
    },

    /// Execute a statement (INSERT, UPDATE, DELETE) and return affected row
    /// count
    Execute {
        sql: String,
        params: Vec<turso::Value>,
        response: oneshot::Sender<Result<u64>>,
    },

    /// Execute a statement WITHOUT the REPLACE screening point.
    ///
    /// EXISTS ONLY so tests can still drive the engine defects the guard exists
    /// for. Reachable solely through `DbHandle::execute_unguarded`, which is
    /// gated behind `cfg(test)` / the `unguarded-writes` feature.
    ExecuteUnscreened {
        sql: String,
        params: Vec<turso::Value>,
        response: oneshot::Sender<Result<u64>>,
    },

    /// Execute DDL WITHOUT the `ON CONFLICT REPLACE` screen. Test-only door,
    /// reachable solely through `DbHandle::execute_ddl_unguarded`.
    ExecuteDdlUnscreened {
        sql: String,
        response: oneshot::Sender<Result<()>>,
    },

    /// Execute DDL (CREATE TABLE, CREATE VIEW, etc.) immediately
    ExecuteDdl {
        sql: String,
        response: oneshot::Sender<Result<()>>,
    },

    /// Execute DDL with explicit dependency tracking
    ExecuteDdlWithDeps {
        sql: String,
        provides: Vec<Resource>,
        requires: Vec<Resource>,
        priority: u32,
        response: oneshot::Sender<Result<()>>,
    },

    /// Mark resources as available (for bootstrapping existing schemas)
    MarkAvailable { resources: Vec<Resource> },

    /// Check if a resource is currently available
    ResourceExists {
        resource: Resource,
        response: oneshot::Sender<bool>,
    },

    /// Execute multiple statements in a transaction; the reply carries the
    /// total number of rows the statements changed.
    Transaction {
        statements: Vec<(String, Vec<turso::Value>)>,
        response: oneshot::Sender<Result<u64>>,
    },

    /// BEGIN, `reads`, `decide`, its statements, COMMIT; see
    /// [`DbHandle::transaction_decided`].
    TransactionDecided {
        reads: Vec<(String, Vec<turso::Value>)>,
        decide: TxDecide,
        max_rounds: usize,
        response: oneshot::Sender<Result<Option<u64>>>,
    },

    /// Subscribe to CDC events for a specific relation
    SubscribeCdc {
        relation: String,
        response: oneshot::Sender<Result<broadcast::Receiver<BatchWithMetadata<RowChange>>>>,
    },

    /// Register `on_event` for every relation's commits, then run
    /// `snapshot_sql` and hand its rows to `on_snapshot`. No commit of this
    /// actor falls between the two.
    ListenFromSnapshot {
        snapshot_sql: String,
        on_event: Box<dyn Fn(CommitEvent<'_>) + Send + Sync>,
        on_snapshot: Box<dyn FnOnce(Vec<StorageEntity>) + Send>,
        response: oneshot::Sender<Result<turso::CallbackId>>,
    },

    /// Stop calling the listener `ListenFromSnapshot` registered as `id`.
    StopListening {
        id: turso::CallbackId,
        response: oneshot::Sender<Result<()>>,
    },

    /// Transition to Ready phase (called after all startup DDL is complete)
    TransitionToReady {
        response: oneshot::Sender<Result<()>>,
    },

    /// Get current database phase
    GetPhase {
        response: oneshot::Sender<DatabasePhase>,
    },

    /// Register a foreign data wrapper as a virtual table
    RegisterForeignTable {
        name: String,
        fdw: std::sync::Arc<dyn turso_core::foreign::ForeignDataWrapper>,
        response: oneshot::Sender<Result<()>>,
    },

    /// Take a lease on a `watch_view_*` materialized view, creating it if the
    /// actor does not already own it. `requires` is parsed by the caller so a
    /// malformed SELECT fails there instead of stalling the DDL queue.
    AcquireViewLease {
        view_name: String,
        select_sql: String,
        requires: Vec<Resource>,
        response: oneshot::Sender<Result<LeaseGrant>>,
    },

    /// Give back a lease. One-way: there is nothing for the releaser to wait
    /// on.
    ReleaseViewLease {
        view_name: String,
        lease_id: u64,
        generation: u64,
    },

    /// Create a view if absent and hold it open for the life of the process,
    /// through any number of later lease cycles.
    EnsurePinnedView {
        view_name: String,
        select_sql: String,
        requires: Vec<Resource>,
        response: oneshot::Sender<Result<()>>,
    },

    /// Drop every `watch_view_%` in the database, forget all view state, and
    /// start a new lease generation. Answers with the number of views dropped.
    ResetWatchViews {
        response: oneshot::Sender<Result<usize>>,
    },

    /// Drop one watch view and recreate it if it is listened to — see
    /// `DbHandle::rebuild_watch_view`.
    RebuildWatchView {
        view_name: String,
        listened: ListenedTo,
        cdc_seq: Arc<CdcSeq>,
        response: oneshot::Sender<Result<ViewRebuild>>,
    },

    /// Drop the oldest idle watch view. The actor gives this to itself when its
    /// queue is empty and no write came for a while.
    DropIdleView,

    /// See [`DbHandle::fail_next_ends`].
    #[cfg(any(test, feature = "unguarded-writes"))]
    FailNextEnds {
        commits: u32,
        rollbacks: u32,
        response: oneshot::Sender<()>,
    },

    /// Graceful shutdown
    Shutdown { response: oneshot::Sender<()> },
}

impl DbCommand {
    /// True for a command that can write to the file. The clean-up of idle
    /// views gives way to these.
    fn writes(&self) -> bool {
        match self {
            Self::Execute { .. }
            | Self::ExecuteUnscreened { .. }
            | Self::ExecuteDdlUnscreened { .. }
            | Self::ExecuteDdl { .. }
            | Self::ExecuteDdlWithDeps { .. }
            | Self::MarkAvailable { .. }
            | Self::Transaction { .. }
            | Self::TransactionDecided { .. }
            | Self::TransitionToReady { .. }
            | Self::RegisterForeignTable { .. }
            | Self::AcquireViewLease { .. }
            | Self::EnsurePinnedView { .. }
            | Self::ResetWatchViews { .. }
            | Self::RebuildWatchView { .. } => true,
            Self::Query { .. }
            | Self::QueryPositional { .. }
            | Self::ResourceExists { .. }
            | Self::SubscribeCdc { .. }
            | Self::ListenFromSnapshot { .. }
            | Self::StopListening { .. }
            | Self::GetPhase { .. }
            | Self::ReleaseViewLease { .. }
            | Self::DropIdleView
            | Self::Shutdown { .. } => false,
            #[cfg(any(test, feature = "unguarded-writes"))]
            Self::FailNextEnds { .. } => false,
        }
    }

    /// Answers with `cause` in place of running. Gives the command back when
    /// its answer cannot carry an error.
    fn refuse(self, cause: &str) -> Option<Self> {
        fn no<T>(response: oneshot::Sender<Result<T>>, cause: &str) {
            let _ = response.send(Err(StorageError::DatabaseError(cause.to_string())));
        }
        match self {
            Self::Query { response, .. } | Self::QueryPositional { response, .. } => {
                no(response, cause)
            }
            Self::Execute { response, .. }
            | Self::ExecuteUnscreened { response, .. }
            | Self::Transaction { response, .. } => no(response, cause),
            Self::ExecuteDdlUnscreened { response, .. }
            | Self::ExecuteDdl { response, .. }
            | Self::ExecuteDdlWithDeps { response, .. }
            | Self::StopListening { response, .. }
            | Self::TransitionToReady { response }
            | Self::RegisterForeignTable { response, .. }
            | Self::EnsurePinnedView { response, .. } => no(response, cause),
            Self::TransactionDecided { response, .. } => no(response, cause),
            Self::SubscribeCdc { response, .. } => no(response, cause),
            Self::ListenFromSnapshot { response, .. } => no(response, cause),
            Self::AcquireViewLease { response, .. } => no(response, cause),
            Self::ResetWatchViews { response } => no(response, cause),
            Self::RebuildWatchView { response, .. } => no(response, cause),
            Self::DropIdleView => {}
            Self::MarkAvailable { .. }
            | Self::ReleaseViewLease { .. }
            | Self::ResourceExists { .. }
            | Self::GetPhase { .. }
            | Self::Shutdown { .. } => return Some(self),
            #[cfg(any(test, feature = "unguarded-writes"))]
            Self::FailNextEnds { .. } => return Some(self),
        }
        None
    }
}

/// COMMITs and ROLLBACKs of the actor that give an error in place of running.
#[cfg(any(test, feature = "unguarded-writes"))]
#[derive(Default)]
struct FailEnds {
    commits: u32,
    rollbacks: u32,
}

/// State the actor owns for the whole of its life, mutated only while a
/// command is being processed.
struct ActorState {
    phase: DatabasePhase,
    pending_ddl: VecDeque<PendingDdl>,
    available_resources: HashSet<Resource>,
    next_op_id: OperationId,
    /// Lifetime of every `watch_view_*` the actor owns.
    views: HashMap<String, ViewState>,
    /// The `Live` views without a lease and without a pin, oldest first.
    idle: Vec<String>,
    /// Views the engine refused to drop: told once, never idle again in this
    /// session.
    refused: HashSet<String>,
    /// False once a look found nothing to drop, until the views change.
    look_for_idle: bool,
    /// The end of the last command that could write.
    last_write: Mono,
    /// The generation of the next view that is made. Above that of each lease
    /// whose view was dropped, so those leases are inert.
    generation: u64,
    next_lease_id: u64,
    matview_stats: Arc<MatviewStats>,
    /// What every relation created through this actor declares. Recorded from
    /// the DDL itself, so a column question never has to consult a list.
    schema_catalog: Arc<SchemaCatalog>,
    watch: Arc<ActorWatch>,
    /// A failed transaction is still open. A statement run now would be told
    /// as done and go with its ROLLBACK.
    transaction_left_open: bool,
    /// Commands without an answer that came while a transaction was left open.
    held: VecDeque<DbCommand>,
    #[cfg(any(test, feature = "unguarded-writes"))]
    fail_ends: FailEnds,
}

impl ActorState {
    fn new(
        matview_stats: Arc<MatviewStats>,
        schema_catalog: Arc<SchemaCatalog>,
        watch: Arc<ActorWatch>,
        last_write: Mono,
    ) -> Self {
        Self {
            phase: DatabasePhase::SchemaInit,
            pending_ddl: VecDeque::new(),
            available_resources: HashSet::new(),
            next_op_id: 1,
            views: HashMap::new(),
            idle: Vec::new(),
            refused: HashSet::new(),
            look_for_idle: false,
            last_write,
            generation: 0,
            next_lease_id: 1,
            matview_stats,
            schema_catalog,
            watch,
            transaction_left_open: false,
            held: VecDeque::new(),
            #[cfg(any(test, feature = "unguarded-writes"))]
            fail_ends: FailEnds::default(),
        }
    }

    fn next_op_id(&mut self) -> OperationId {
        let id = self.next_op_id;
        self.next_op_id += 1;
        id
    }

    fn next_lease_id(&mut self) -> u64 {
        let id = self.next_lease_id;
        self.next_lease_id += 1;
        id
    }

    /// Runs before the answer to the caller whose command changed the views:
    /// the caller reads the counters as soon as it has the answer.
    fn publish_matview_stats(&self) {
        self.matview_stats.publish(&self.views);
    }

    /// Put `view_name` where its leases and its pin say it belongs. An idle
    /// view keeps its place in the order.
    fn sort_idle(&mut self, view_name: &str) {
        let Some(ViewState::Live { leases, pinned, .. }) = self.views.get(view_name) else {
            unreachable!("only a live view is in use or idle, not '{view_name}'");
        };
        let at = self.idle.iter().position(|name| name == view_name);
        let leased = planted_faults::fault!(
            "holon-turso::the-clean-up-ignores-leases",
            *leases > 0,
            false
        );
        match (leased || *pinned, at) {
            (true, Some(at)) => {
                self.idle.remove(at);
            }
            (false, None) if !self.refused.contains(view_name) => {
                self.idle.push(view_name.to_string());
                self.look_for_idle = true;
            }
            _ => {}
        }
    }

    /// The engine dropped `view_name`, so the next caller makes it again,
    /// whatever held it.
    fn forget_dropped(&mut self, view_name: &str) {
        let Some(ViewState::Live { leases, pinned, .. }) = self.views.get(view_name) else {
            return;
        };
        let leased = *leases > 0;
        if planted_faults::fault!(
            "holon-turso::a-dropped-view-in-use-still-counts",
            false,
            leased || *pinned
        ) {
            return;
        }
        self.generation += u64::from(leased);
        self.views.remove(view_name);
        self.idle.retain(|name| name != view_name);
        self.available_resources
            .remove(&Resource::schema(view_name.to_string()));
        self.publish_matview_stats();
    }

    /// When the next idle view may go, if one may.
    fn drop_due(&self, idle_view_quiet: std::time::Duration) -> Option<Mono> {
        let may_drop =
            self.look_for_idle && self.idle.len() > KEPT_IDLE_VIEWS && !self.transaction_left_open;
        may_drop.then(|| {
            planted_faults::fault!(
                "holon-turso::a-drop-does-not-wait-for-quiet",
                self.last_write + idle_view_quiet,
                self.last_write
            )
        })
    }
}

/// Stable short fingerprint of one execution's binding, recorded on `query`
/// spans as `params_fp`. The PBT N+1 reporter groups duplicate SQL texts by
/// this, so a statement fired for N *different* bindings (fan-out — possibly a
/// real N+1, judge by count) is distinguishable from the same statement +
/// bindings executed twice (definitely redundant work).
///
/// A binding is the bound parameters AND the raw statement text: a value a
/// caller inlined into the text is blanked out of the `sql` attribute, so
/// only the raw text tells two such executions apart. Both are digested with
/// the keyed [`params_hasher`], never logged, so row content stays out of
/// traces.
fn named_params_fingerprint(sql: &str, params: &HashMap<String, Value>) -> String {
    use std::hash::Hash;
    use std::hash::Hasher;
    let mut entries: Vec<(&str, String)> = params
        .iter()
        .map(|(k, v)| (k.as_str(), format!("{v:?}")))
        .collect();
    entries.sort();
    let mut hasher = params_hasher();
    sql.hash(&mut hasher);
    entries.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// The hasher both parameter fingerprints digest with: ONE key, drawn at
/// random the first time it is asked for, for the whole process (D60.a).
///
/// A parameter fingerprint is a digest OF USER DATA that is written to the log,
/// so an unkeyed hash is a confirmation oracle: anyone holding the log can
/// digest a guessed value and compare. The key removes that without taking the
/// field's purpose away, which is telling one binding from another inside one
/// run. Digests therefore do NOT match across runs — accepted, because nothing
/// correlates them across runs.
fn params_hasher() -> std::collections::hash_map::DefaultHasher {
    use std::hash::BuildHasher;
    // `RandomState::new` draws a fresh key per call, so the state is shared:
    // two keys in one process would make two bindings of the same values look
    // different.
    static KEYED: std::sync::OnceLock<std::collections::hash_map::RandomState> =
        std::sync::OnceLock::new();
    KEYED
        .get_or_init(std::collections::hash_map::RandomState::new)
        .build_hasher()
}

/// The `sql` span attribute: the identity every SQL-metrics consumer buckets
/// by. Head AND tail, because a head-only prefix cannot separate Holon's block
/// queries — the full-table hydrating scan, the doc-scoped CTE and the
/// single-block point read share ~900 characters of column list and differ only
/// in the trailing FROM/WHERE, so prefix-bucketing merged three consumers into
/// one and misattributed which of them was re-querying.
///
/// Head+tail alone still MERGES statements that differ only in the elided
/// middle (the recursive-descendants family: bare parent-chain vs full
/// descendants row). Merging always LOOSENS the dedup gate — two statements in
/// one bucket over-subtract their combined excess — so a truncated fingerprint
/// carries a hash of the FULL text, making it injective in the SQL while the
/// readable head/tail survives for the reader.
/// Split SQL into identifier-ish tokens. A double-quoted identifier keeps its
/// quotes and stays ONE token even when it abuts the previous word
/// (`INSERT INTO"t"`); every other punctuation character is a separator.
///
/// Deliberately not a SQL parser — just enough to find the token sitting in a
/// write statement's TABLE position.
fn identifier_tokens(sql: &str) -> Vec<&str> {
    // char_indices, never raw byte indexing: SQL carries arbitrary text in its
    // literals (an em dash in a block's content is enough), and slicing on a
    // byte offset inside a multi-byte character panics.
    let mut out = Vec::new();
    let mut it = sql.char_indices().peekable();
    while let Some(&(idx, c)) = it.peek() {
        if c == '"' {
            it.next();
            let mut end = sql.len();
            while let Some((j, d)) = it.next() {
                if d == '"' {
                    // `""` is an escaped quote INSIDE the identifier.
                    if it.peek().map(|&(_, e)| e) == Some('"') {
                        it.next();
                        continue;
                    }
                    end = j + d.len_utf8();
                    break;
                }
            }
            out.push(&sql[idx..end]);
        } else if c.is_alphanumeric() || c == '_' {
            let mut end = sql.len();
            while let Some(&(j, d)) = it.peek() {
                if d.is_alphanumeric() || d == '_' {
                    it.next();
                } else {
                    end = j;
                    break;
                }
            }
            out.push(&sql[idx..end]);
        } else {
            it.next();
        }
    }
    out
}

/// Does `haystack` contain `needle` (lowercase ASCII), ignoring case, without
/// allocating? `str::to_lowercase` on every statement would allocate on the
/// read path, which is what this exists to avoid.
fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    if n.is_empty() || h.len() < n.len() {
        return n.is_empty();
    }
    h.windows(n.len())
        .any(|w| w.iter().zip(n).all(|(a, b)| a.eq_ignore_ascii_case(b)))
}

/// What a double-quoted or backticked span is taken to be, which the two
/// callers of [`blank_comments_and_string_literals`] need to answer
/// differently.
enum QuotedSpans {
    /// The write guards read a target identifier back out of the blanked text,
    /// so a quoted table name must survive.
    Identifiers,
    /// SQLite ALSO accepts `"…"` as a string literal — when the text inside
    /// resolves to no column it is read as a value. A log must therefore treat
    /// every quoted span as a value it cannot keep.
    Values,
}

/// `sql` with comment text AND string-literal text blanked out, so only SQL
/// *code* remains readable.
///
/// Both erasures are load-bearing for the guard:
/// - Comments: production SQL files lead with a comment block
///   (`crates/holon/sql/navigation/set_cursor_to_history.sql` opens with five
///   `--` lines), and a tokenizer that sees comment words reads the first of
///   them as the statement's verb, silently disarming the guard.
/// - String literals: a literal is DATA, never the target. One containing
///   `INTO` ahead of the real target aims the guard at the wrong identifier (`…
///   (SELECT 'INTO decoy') INSERT OR REPLACE INTO q2 …` resolved to `decoy`),
///   and one containing the verb can turn the guard on for a statement that
///   writes nothing.
///
/// Text is replaced by spaces rather than removed so byte offsets are preserved
/// for anything reading positions out of the result.
fn blank_comments_and_string_literals(sql: &str, quoted: QuotedSpans) -> String {
    /// Blank one quoted span's contents, delimiter included in the scan. An
    /// unterminated span runs to the end of the input, which is what makes a
    /// stray quote blank the rest of the statement instead of exposing it.
    fn blank_span(bytes: &[u8], out: &mut [u8], i: &mut usize) {
        let quote = bytes[*i];
        *i += 1;
        while *i < bytes.len() {
            if bytes[*i] == quote {
                // A doubled quote is an escape, not the end.
                if bytes.get(*i + 1) == Some(&quote) {
                    out[*i] = b' ';
                    out[*i + 1] = b' ';
                    *i += 2;
                    continue;
                }
                break;
            }
            if bytes[*i] != b'\n' {
                out[*i] = b' ';
            }
            *i += 1;
        }
        *i += 1;
    }

    /// Step over a quoted identifier without touching it. An unterminated one
    /// leaves the rest of the input intact, which keeps a stray quote from
    /// blinding a token-scanning guard to the verbs behind it.
    fn skip_span(bytes: &[u8], i: &mut usize) {
        let quote = bytes[*i];
        *i += 1;
        while *i < bytes.len() {
            if bytes[*i] == quote {
                if bytes.get(*i + 1) == Some(&quote) {
                    *i += 2;
                    continue;
                }
                break;
            }
            *i += 1;
        }
        *i += 1;
    }

    let bytes = sql.as_bytes();
    let mut out: Vec<u8> = bytes.to_vec();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            // Single quotes delimit a string LITERAL: blank its contents.
            b'\'' => blank_span(bytes, &mut out, &mut i),
            b'"' | b'`' => match quoted {
                QuotedSpans::Identifiers => skip_span(bytes, &mut i),
                QuotedSpans::Values => blank_span(bytes, &mut out, &mut i),
            },
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = sql[i..].find("*/").map_or(bytes.len(), |o| i + o + 2);
                for slot in out.iter_mut().take(end).skip(i) {
                    // Keep newlines so line numbers survive.
                    if *slot != b'\n' {
                        *slot = b' ';
                    }
                }
                i = end;
            }
            _ => i += 1,
        }
    }
    // Only whole ASCII bytes were overwritten with spaces, so this stays valid
    // UTF-8: multi-byte characters live inside literals or are skipped intact.
    String::from_utf8(out).expect("blanking ASCII comment bytes preserves UTF-8")
}

/// The bare table name from a possibly schema-qualified, possibly quoted
/// identifier: `main.sq` and `"main"."sq"` both yield `sq`.
///
/// Taking the token after `INTO` verbatim would yield `main` for a qualified
/// target, which matches no table and turns the guard off.
fn bare_table_name(identifier: &str) -> &str {
    identifier
        .rsplit('.')
        .next()
        .unwrap_or(identifier)
        .trim_matches('"')
        .trim_matches('`')
}

/// The table a REPLACE-flavoured write targets: `REPLACE INTO t` or
/// `INSERT OR REPLACE INTO t`, including behind a `WITH` clause, behind leading
/// comments, and through a schema qualifier.
///
/// `INSERT OR IGNORE` / `INSERT OR ABORT` and friends are NOT REPLACE and
/// return `None` — only the conflict action that DELETES the old row reaches
/// the defective engine path.
fn replace_write_target(sql: &str) -> Option<String> {
    // Fast path, and the reason this guard is affordable on the READ path: a
    // statement that does not contain the word "replace" at all cannot be a
    // REPLACE, and every SELECT takes this branch without allocating. Only
    // candidates pay for comment-stripping and tokenizing.
    if !contains_ascii_case_insensitive(sql, "replace") {
        return None;
    }
    let sql = blank_comments_and_string_literals(sql, QuotedSpans::Identifiers);
    let tokens = identifier_tokens(&sql);
    let verb_at = if tokens.first()?.eq_ignore_ascii_case("WITH") {
        tokens.iter().position(|t| {
            ["INSERT", "REPLACE"]
                .iter()
                .any(|v| t.eq_ignore_ascii_case(v))
        })?
    } else {
        0
    };
    let rest = &tokens[verb_at..];
    match rest.first()?.to_ascii_uppercase().as_str() {
        "REPLACE" => {}
        // Only `INSERT OR REPLACE`, never the other OR-actions.
        "INSERT" => {
            if !(rest.get(1).is_some_and(|t| t.eq_ignore_ascii_case("OR"))
                && rest
                    .get(2)
                    .is_some_and(|t| t.eq_ignore_ascii_case("REPLACE")))
            {
                return None;
            }
        }
        _ => return None,
    }
    // The target is read from the TEXT, not from `rest`: `identifier_tokens`
    // drops the `.` separator, so a qualified `main.navigation_cursor` arrives
    // as two tokens and taking the one after `INTO` yields the SCHEMA (`main`)
    // — a name that matches no table, which turns the guard off.
    target_after_into(&sql)
}

/// The table named after the `INTO` keyword, as a bare name.
///
/// Reads the identifier chain (`a`, `a.b`, `"a"."b"`) out of the text and keeps
/// the LAST segment, which is the table.
fn target_after_into(sql: &str) -> Option<String> {
    let upper = sql.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut at = 0usize;
    let after_into = loop {
        let found = upper[at..].find("INTO")? + at;
        let before_ok = found == 0 || !is_ident(bytes[found - 1]);
        let after = found + 4;
        let after_ok = after >= bytes.len() || !is_ident(bytes[after]);
        if before_ok && after_ok {
            break after;
        }
        at = found + 4;
    };

    let raw = sql.as_bytes();
    let mut i = after_into;
    let mut last = String::new();
    loop {
        while i < raw.len() && (raw[i] as char).is_whitespace() {
            i += 1;
        }
        if i >= raw.len() {
            break;
        }
        let segment_start = i;
        if raw[i] == b'"' || raw[i] == b'`' {
            let quote = raw[i];
            i += 1;
            while i < raw.len() {
                if raw[i] == quote {
                    if raw.get(i + 1) == Some(&quote) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
        } else {
            while i < raw.len() && is_ident(raw[i]) {
                i += 1;
            }
        }
        if i == segment_start {
            break;
        }
        last = sql[segment_start..i]
            .trim_matches('"')
            .trim_matches('`')
            .to_string();
        // Another segment follows only across a `.`.
        let mut probe = i;
        while probe < raw.len() && (raw[probe] as char).is_whitespace() {
            probe += 1;
        }
        if probe < raw.len() && raw[probe] == b'.' {
            i = probe + 1;
            continue;
        }
        break;
    }
    (!last.is_empty()).then_some(last)
}

/// Is this table a rowid alias, judged from `PRAGMA table_info` rows?
///
/// `rows` are `(name, declared_type, is_pk)` straight from the pragma. A table
/// is a rowid alias when EXACTLY ONE column is the primary key and its declared
/// type is exactly `INTEGER` — which is true of both spellings SQLite accepts:
/// the column constraint `id INTEGER PRIMARY KEY` and the single-column table
/// constraint `id INTEGER, … , PRIMARY KEY (id)`.
///
/// Reading the DDL string instead misses the table-constraint spelling
/// entirely, which is under-approximation — the unsafe direction for a guard.
/// `INT PRIMARY KEY` does not alias (SQLite requires the exact word `INTEGER`),
/// and a composite `PRIMARY KEY (a, b)` never does.
fn is_rowid_alias_from_pragma(rows: &[(String, String, bool)]) -> bool {
    let pks: Vec<&(String, String, bool)> = rows.iter().filter(|(_, _, pk)| *pk).collect();
    match pks.as_slice() {
        [(_, declared_type, _)] => declared_type.trim().eq_ignore_ascii_case("INTEGER"),
        _ => false,
    }
}

/// Does this DDL declare `ON CONFLICT REPLACE`?
///
/// SQLite lets a table declare the conflict action in its schema — on a column
/// constraint (`id INTEGER PRIMARY KEY ON CONFLICT REPLACE`) or a table
/// constraint (`UNIQUE(val) ON CONFLICT REPLACE`). Every later plain `INSERT`
/// then carries REPLACE semantics, so the corrupting write contains no
/// "replace" text at all and NO amount of statement inspection can see it.
///
/// Comments and string literals are blanked first: the phrase inside a column
/// DEFAULT is data, not a conflict clause.
pub(crate) fn declares_on_conflict_replace(ddl: &str) -> bool {
    if !contains_ascii_case_insensitive(ddl, "conflict") {
        return false;
    }
    let code = blank_comments_and_string_literals(ddl, QuotedSpans::Identifiers);
    let tokens = identifier_tokens(&code);
    tokens.windows(3).any(|w| {
        w[0].eq_ignore_ascii_case("ON")
            && w[1].eq_ignore_ascii_case("CONFLICT")
            && w[2].eq_ignore_ascii_case("REPLACE")
    })
}

/// The loud rejection for schema-declared REPLACE semantics.
fn reject_on_conflict_replace(what: &str, sql: &str) -> StorageError {
    let sql = redact_sql_for_logs(sql);
    StorageError::DatabaseError(format!(
        "refusing {what}: it declares ON CONFLICT REPLACE. A table with that clause gives every \
         later PLAIN INSERT full REPLACE semantics — the corrupting write then contains no \
         \"replace\" text at all, so no statement-level check can catch it, which is why this is \
         refused at the schema seam instead. On our Turso fork a REPLACE against a rowid-alias \
         matview base silently drops rows from every view over the table (see \
         crates/holon-turso/tests/replace_into_matview_base.rs; engine fix: fork bookmark \
         `ivm-replace-double-old-row-capture`, PR #8463). Nothing in production declares this \
         clause. Use a statement-level `INSERT ... ON CONFLICT(key) DO UPDATE SET ...` instead, \
         which is measured correct on this shape. Statement: {sql}"
    ))
}

/// The loud rejection for a REPLACE aimed at a rowid-alias matview base.
fn reject_replace_into_rowid_matview_base(
    sql: &str,
    table: &str,
    views: &[String],
    position: Option<usize>,
) -> StorageError {
    let where_ = match position {
        Some(i) => format!(" (statement {i} of the transaction batch)"),
        None => String::new(),
    };
    let sql = redact_sql_for_logs(sql);
    StorageError::DatabaseError(format!(
        "refusing a REPLACE into `{table}`{where_}: it is a rowid-alias table (a lone INTEGER \
         PRIMARY KEY, either spelling) AND the base of materialized view(s) {views:?}. On our \
         Turso fork that conjunction corrupts IVM: the REPLACE path captures the old row TWICE \
         (Insn::Delete plus the Insn::Insert REQUIRE_SEEK branch), the row's weight falls to -1 \
         and it SILENTLY DISAPPEARS from the view — the read does not even error. An UNCHANGED \
         value corrupts EVERY view shape (projection, filter, aggregate, INNER and LEFT JOIN); a \
         CHANGED value additionally corrupts AGGREGATE views as soon as it moves the row back \
         into a group that existed before. Measured in \
         crates/holon-turso/tests/replace_into_matview_base.rs. Engine fix: fork \
         bookmark `ivm-replace-double-old-row-capture` (PR #8463) — this guard stays after it \
         lands, to keep the pattern out of the tree. Use `INSERT ... ON CONFLICT(key) DO UPDATE \
         SET ...`, which is measured correct on this exact shape. Statement: {sql}"
    ))
}

pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

/// The only form of a statement that may reach a log, a span field or an error
/// message: its code, with every value blanked, truncated to a readable
/// head+tail with an identity hash in between.
///
/// Values are blanked because they are user content. A statement reaches the
/// database with its values inline whenever the caller built the text rather
/// than binding parameters, which `BackendEngine::inline_parameters` does for
/// every watched query — so a note's body, a property value or a search term
/// lands in the statement text. The span fields are exported (stdout, the
/// `HOLON_LOG` file, the OTLP span exporter), so an unredacted field carries
/// that content off the machine.
///
/// The hash inside the fingerprint is taken over the BLANKED text, never the
/// original: a hash of the original would be a crackable oracle over the
/// blanked value for anyone who holds the log and knows the statement
/// template.
pub fn redact_sql_for_logs(sql: &str) -> String {
    sql_fingerprint(&blank_numeric_literals(
        &blank_comments_and_string_literals(sql, QuotedSpans::Values),
    ))
}

/// `sql` with every numeric literal blanked, for [`redact_sql_for_logs`].
///
/// Numbers are values like strings are: `value_to_sql_literal` inlines
/// `Value::Integer`/`Value::Float` property values verbatim, so an amount, a
/// weight or an epoch out of a user's block becomes a bare numeral in the text.
/// Blanking them costs no shape — a numeral says nothing a reader of the
/// surrounding code does not already know — while identifiers that merely
/// contain digits (`block_v2`, `mv_8f3a`) and parameter indices (`?1`, `$2`)
/// keep theirs.
///
/// Expects every comment and every quoted span to be blanked already
/// ([`QuotedSpans::Values`]), so the only digits left are bare numerals in the
/// code.
fn blank_numeric_literals(sql: &str) -> String {
    /// Could this byte be part of an identifier, so a digit after it is not a
    /// literal? Includes the sigils that introduce a parameter index.
    fn glues_to_a_digit(b: u8) -> bool {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'?' | b'$' | b':' | b'@' | b'#')
    }

    let bytes = sql.as_bytes();
    let mut out: Vec<u8> = bytes.to_vec();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'0'..=b'9' if i == 0 || !glues_to_a_digit(bytes[i - 1]) => {
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric()
                        || bytes[i] == b'.'
                        || (matches!(bytes[i], b'+' | b'-') && matches!(bytes[i - 1], b'e' | b'E')))
                {
                    out[i] = b' ';
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    // Only whole ASCII bytes were overwritten: a numeric literal is ASCII, and
    // every multi-byte character is skipped by the catch-all arm.
    String::from_utf8(out).expect("blanking ASCII numeral bytes preserves UTF-8")
}

/// Private on purpose: outside this module the only statement form allowed
/// into a log is [`redact_sql_for_logs`], which blanks the values first.
fn sql_fingerprint(sql: &str) -> String {
    use std::hash::Hash;
    use std::hash::Hasher;

    const HEAD: usize = 200;
    // The block queries' last edge subquery alone is ~150 characters, so a
    // shorter tail stops before the FROM/WHERE that tells them apart.
    const TAIL: usize = 240;
    let chars: Vec<char> = sql.chars().collect();
    if chars.len() <= HEAD + TAIL {
        return sql.to_string();
    }
    let head: String = chars[..HEAD].iter().collect();
    let tail: String = chars[chars.len() - TAIL..].iter().collect();
    // Unkeyed on purpose, unlike `params_hasher`: this digests CODE whose
    // values are already blanked, and a reader correlates one statement's
    // bucket across runs by it.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    sql.hash(&mut hasher);
    format!("{head} …#{:016x}… {tail}", hasher.finish())
}

/// Positional-parameter sibling of [`named_params_fingerprint`], for
/// `execute` spans.
fn positional_params_fingerprint(sql: &str, params: &[turso::Value]) -> String {
    use std::hash::Hash;
    use std::hash::Hasher;
    let mut hasher = params_hasher();
    sql.hash(&mut hasher);
    for v in params {
        format!("{v:?}").hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

/// The seq of the last emitted CDC batch, and the engine progress the demux
/// moves once it routed the batch: a waiter cannot settle before that.
#[derive(Default)]
pub struct CdcSeq {
    seq: AtomicU64,
    progress: holon_api::query_engine::EngineProgress,
}

impl CdcSeq {
    /// The seq of a batch about to be broadcast.
    fn next(&self) -> u64 {
        self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }
}

/// The reply to one `AcquireViewLease`. Its caller can go away after the actor
/// granted the lease and before it read the grant; the drop gives that lease
/// back.
struct LeaseReply<'a> {
    db: &'a DbHandle,
    view_name: &'a str,
    response_rx: oneshot::Receiver<Result<LeaseGrant>>,
}

impl Drop for LeaseReply<'_> {
    fn drop(&mut self) {
        let planted = planted_faults::fault!(
            "holon-turso::a-grant-sent-during-the-drop-of-its-caller-is-lost",
            false,
            true
        );
        if !planted {
            self.response_rx.close();
        }
        if let Ok(Ok(grant)) = self.response_rx.try_recv()
            && !planted_faults::fault!(
                "holon-turso::an-untaken-answer-keeps-its-lease",
                false,
                true
            )
        {
            self.db.release_view_lease(self.view_name, grant);
        }
        if planted {
            // ALLOW(physical_time): holds the window of the planted fault open.
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }
}

/// Handle for sending commands to the database actor
///
/// This is the public API for database operations. Clone freely - all clones
/// share the same underlying actor and CDC broadcast channel.
#[derive(Clone)]
/// @c4 code
pub struct DbHandle {
    tx: ActorSender,
    watch: Arc<ActorWatch>,
    cdc_broadcast: broadcast::Sender<BatchWithMetadata<RowChange>>,
    /// Monotonic counter assigned to each non-empty CDC batch immediately
    /// before broadcast. Cloned `DbHandle`s share it, so any handle reads the
    /// same global emission watermark.
    cdc_seq: Arc<CdcSeq>,
    /// Matview lease counters, republished by the actor after every lease
    /// mutation so a reader never has to queue behind the command stream.
    matview_stats: Arc<MatviewStats>,
    /// The column vocabulary of every relation this handle's actor created.
    /// Shared with the actor, which records each executed DDL into it.
    schema_catalog: Arc<SchemaCatalog>,
    /// See [`holon_api::Timings::ddl_dependency_wait`].
    ddl_dependency_wait: std::time::Duration,
}

impl DbHandle {
    /// Raise [`holon_conditions::ConditionKind::DatabaseStuck`] on `bus` while
    /// a command keeps this handle's actor busy past the hang bound.
    pub fn disclose_stuck_commands_on(&self, bus: Arc<holon_conditions::ConditionBus>) {
        self.watch.disclose_on(bus);
    }

    /// What the relations in this database declare — the authority a SQL
    /// rewriter asks instead of assuming a table's columns.
    pub fn schema_catalog(&self) -> Arc<SchemaCatalog> {
        self.schema_catalog.clone()
    }

    /// Execute a query (SELECT) with named parameters and return results
    // 120 chars is NOT enough to tell Holon's block queries apart: the
    // full-table hydrating scan, the doc-scoped CTE and the single-block point
    // read share a longer prefix than that, so a shorter fingerprint merges
    // three different consumers into one bucket and misattributes redundancy.
    #[tracing::instrument(skip(self, params), fields(sql = %redact_sql_for_logs(sql), params_fp = %named_params_fingerprint(sql, &params)))]
    pub async fn query(
        &self,
        sql: &str,
        params: HashMap<String, Value>,
    ) -> Result<Vec<StorageEntity>> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::Query {
                sql: sql.to_string(),
                params,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "Query".to_string(),
            })?
    }

    /// Execute a query (SELECT) with positional parameters and return results
    pub async fn query_positional(
        &self,
        sql: &str,
        params: Vec<turso::Value>,
    ) -> Result<Vec<StorageEntity>> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::QueryPositional {
                sql: sql.to_string(),
                params,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "QueryPositional".to_string(),
            })?
    }

    /// Execute a statement (INSERT, UPDATE, DELETE) with positional
    /// `holon_api::Value` parameters. Storage-agnostic callers (e.g.
    /// holon-orgmode) use this so they never name `turso::Value` directly;
    /// same actor path (and CDC emission) as [`execute`](Self::execute).
    pub async fn execute_values(&self, sql: &str, params: Vec<Value>) -> Result<u64> {
        let params = positional_turso_params(&params)?;
        self.execute(sql, params).await
    }

    /// Execute a statement (INSERT, UPDATE, DELETE) and return affected row
    /// count
    #[tracing::instrument(skip(self, params), fields(sql = %redact_sql_for_logs(sql), params_fp = %positional_params_fingerprint(sql, &params)))]
    pub async fn execute(&self, sql: &str, params: Vec<turso::Value>) -> Result<u64> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::Execute {
                sql: sql.to_string(),
                params,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "Execute".to_string(),
            })?
    }

    /// Execute DDL WITHOUT the `ON CONFLICT REPLACE` screen.
    ///
    /// EXISTS ONLY so tests can BUILD the pre-existing-table case the
    /// registration check defends against, and drive the engine defect that
    /// clause reaches. Same contract as [`Self::execute_unguarded`]: delete it
    /// with the guards when the fork ships the REPLACE fix.
    #[cfg(any(test, feature = "unguarded-writes"))]
    pub async fn execute_ddl_unguarded(&self, sql: &str) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::ExecuteDdlUnscreened {
                sql: sql.to_string(),
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;
        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "ExecuteDdlUnscreened".to_string(),
            })?
    }

    /// The next `commits` COMMITs and `rollbacks` ROLLBACKs of the actor's own
    /// transactions give an error and do not run. For tests only.
    #[cfg(any(test, feature = "unguarded-writes"))]
    pub async fn fail_next_ends(&self, commits: u32, rollbacks: u32) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::FailNextEnds {
                commits,
                rollbacks,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;
        response_rx.await.map_err(|_| StorageError::OutcomeUnknown {
            request: "FailNextEnds".to_string(),
        })
    }

    /// Execute DDL (CREATE TABLE, CREATE VIEW, etc.)
    #[tracing::instrument(skip(self), fields(sql = %redact_sql_for_logs(sql)))]
    pub async fn execute_ddl(&self, sql: &str) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::ExecuteDdl {
                sql: sql.to_string(),
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "ExecuteDdl".to_string(),
            })?
    }

    /// Register a foreign data wrapper as a virtual table.
    ///
    /// The table becomes immediately queryable via SQL.
    pub async fn register_foreign_table(
        &self,
        name: &str,
        fdw: std::sync::Arc<dyn turso_core::foreign::ForeignDataWrapper>,
    ) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::RegisterForeignTable {
                name: name.to_string(),
                fdw,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "RegisterForeignTable".to_string(),
            })?
    }

    /// Execute a write WITHOUT the REPLACE screen.
    ///
    /// EXISTS ONLY to keep the engine defect the guard exists for
    /// demonstrable. With the guard armed, nothing in the suite can reach the
    /// broken engine path any more, so a fork that fixed it — or a careless
    /// removal of the guard — would go unnoticed. The rowid-alias REPLACE
    /// witnesses in `tests/replace_into_matview_base.rs` drive their A/B legs
    /// through here.
    ///
    /// DELETE THIS, with the guard and the witnesses, when the fork ships the
    /// REPLACE double-capture fix (`ivm-replace-double-old-row-capture`,
    /// PR #8463).
    #[cfg(any(test, feature = "unguarded-writes"))]
    pub async fn execute_unguarded(&self, sql: &str, params: Vec<holon_api::Value>) -> Result<u64> {
        let params = positional_turso_params(&params)?;
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::ExecuteUnscreened {
                sql: sql.to_string(),
                params,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;
        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "ExecuteUnscreened".to_string(),
            })?
    }

    /// Execute multiple statements in a transaction.
    ///
    /// This is the highest-volume write path — the change-stream writer submits
    /// here rather than through [`execute`](Self::execute).
    pub async fn transaction(&self, statements: Vec<(String, Vec<turso::Value>)>) -> Result<()> {
        self.transaction_changes(statements).await.map(|_| ())
    }

    /// Like [`transaction`](Self::transaction), but returns the total rows the
    /// statements changed — ONE sum across all of them, not a count per
    /// statement, so a caller that must attribute the change to a particular
    /// statement submits it alone.
    ///
    /// A caller that must prove its UPDATE actually hit a row — SQL grants an
    /// UPDATE against a missing row silently — reads the count here instead of
    /// paying a second SELECT for the same question.
    pub async fn transaction_changes(
        &self,
        statements: Vec<(String, Vec<turso::Value>)>,
    ) -> Result<u64> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::Transaction {
                statements,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "Transaction".to_string(),
            })?
    }

    /// Runs BEGIN, the `reads`, `decide` (with more rounds of reads when it
    /// asks for them, at most [`TX_READ_ROUNDS`] in all) and the statements it
    /// gives, then COMMIT, as one command of the actor, so no other write of
    /// this store comes between a read and the writes decided on it. Gives the
    /// rows changed; `None`: `decide` gave no statements, and nothing was
    /// written.
    pub async fn transaction_decided(
        &self,
        reads: Vec<(String, Vec<turso::Value>)>,
        decide: TxDecide,
    ) -> Result<Option<u64>> {
        self.transaction_decided_in_rounds(reads, decide, TX_READ_ROUNDS)
            .await
    }

    pub(crate) async fn transaction_decided_in_rounds(
        &self,
        reads: Vec<(String, Vec<turso::Value>)>,
        decide: TxDecide,
        max_rounds: usize,
    ) -> Result<Option<u64>> {
        for (i, (sql, _)) in reads.iter().enumerate() {
            assert_select(sql, i);
        }
        if planted_faults::fault!("holon-turso::decided-reads-before-begin", false, true) {
            return self.decided_before_begin(reads, decide).await;
        }
        if planted_faults::fault!("holon-turso::decided-later-reads-outside", false, true) {
            return self.decided_round_by_round(reads, decide).await;
        }
        let written = self.send_decided(reads, decide, max_rounds).await?;
        if written.is_some()
            && planted_faults::fault!("holon-turso::answer-before-the-commit", false, true)
        {
            self.cdc_seq.next();
        }
        Ok(written)
    }

    async fn send_decided(
        &self,
        reads: Vec<(String, Vec<turso::Value>)>,
        decide: TxDecide,
        max_rounds: usize,
    ) -> Result<Option<u64>> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::TransactionDecided {
                reads,
                decide,
                max_rounds,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "TransactionDecided".to_string(),
            })?
    }

    /// Planted fault: every read is a command of its own.
    async fn decided_before_begin(
        &self,
        mut reads: Vec<(String, Vec<turso::Value>)>,
        mut decide: TxDecide,
    ) -> Result<Option<u64>> {
        for round in 1.. {
            let mut rows = Vec::with_capacity(reads.len());
            for (i, (sql, params)) in reads.into_iter().enumerate() {
                rows.push(self.query_positional(&sql, params).await.map_err(|e| {
                    StorageError::QueryError(format!("round {round}: read {i} did not run: {e}"))
                })?);
            }
            match decide(rows) {
                TxNext::Write(statements) => {
                    return self.transaction_changes(statements).await.map(Some);
                }
                TxNext::Nothing => return Ok(None),
                TxNext::Read(more) => reads = more,
            }
        }
        unreachable!("the rounds have no end")
    }

    /// Planted fault: every round is a transaction of its own.
    async fn decided_round_by_round(
        &self,
        mut reads: Vec<(String, Vec<turso::Value>)>,
        decide: TxDecide,
    ) -> Result<Option<u64>> {
        let decide = Arc::new(std::sync::Mutex::new(decide));
        loop {
            let (more_tx, more_rx) = std::sync::mpsc::channel();
            let decide = decide.clone();
            let end = self
                .send_decided(
                    reads,
                    Box::new(move |rows| {
                        let next = (decide.lock().expect("planted fault"))(rows);
                        if let TxNext::Read(more) = next {
                            more_tx.send(more).expect("planted fault");
                            return TxNext::Nothing;
                        }
                        next
                    }),
                    TX_READ_ROUNDS,
                )
                .await?;
            match more_rx.try_recv() {
                Ok(more) => reads = more,
                Err(_) => return Ok(end),
            }
        }
    }

    /// Subscribe to CDC events for a specific relation
    pub async fn subscribe_cdc(
        &self,
        relation: &str,
    ) -> Result<broadcast::Receiver<BatchWithMetadata<RowChange>>> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::SubscribeCdc {
                relation: relation.to_string(),
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "SubscribeCdc".to_string(),
            })?
    }

    /// Calls `on_event` with every relation's events of every later commit,
    /// and `on_snapshot` with the rows of `snapshot_sql` as of the last commit
    /// before the first of them. The id stops the listener
    /// ([`Self::stop_listening`]).
    pub async fn listen_from_snapshot(
        &self,
        snapshot_sql: &str,
        on_event: impl Fn(CommitEvent<'_>) + Send + Sync + 'static,
        on_snapshot: impl FnOnce(Vec<StorageEntity>) + Send + 'static,
    ) -> Result<turso::CallbackId> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::ListenFromSnapshot {
                snapshot_sql: snapshot_sql.to_string(),
                on_event: Box::new(on_event),
                on_snapshot: Box::new(on_snapshot),
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "ListenFromSnapshot".to_string(),
            })?
    }

    /// No commit after this returns reaches the listener `id`.
    pub async fn stop_listening(&self, id: turso::CallbackId) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::StopListening {
                id,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "StopListening".to_string(),
            })?
    }

    /// Transition to Ready phase
    ///
    /// Call this after all startup DDL is complete. This signals to the system
    /// that the database schema is stable and background tasks can begin.
    pub async fn transition_to_ready(&self) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::TransitionToReady {
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "TransitionToReady".to_string(),
            })?
    }

    /// Get current database phase
    pub async fn get_phase(&self) -> Result<DatabasePhase> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::GetPhase {
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx.await.map_err(|_| StorageError::OutcomeUnknown {
            request: "GetPhase".to_string(),
        })
    }

    /// Stops the actor. When this answers, the actor holds the database no
    /// longer: with the [`TursoBackend`] dropped too, the file is free.
    pub async fn shutdown(&self) -> Result<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::Shutdown {
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "Shutdown".to_string(),
            })?;
        Ok(())
    }

    /// Until the actor is gone. A stream of changes does not end with it.
    pub async fn closed(&self) {
        self.tx.closed().await
    }

    /// Execute DDL with explicit dependency tracking.
    ///
    /// The actor ensures dependencies are satisfied before execution.
    /// Operations are queued until their required resources are available.
    ///
    /// # Arguments
    /// * `sql` - The DDL SQL to execute
    /// * `provides` - Resources this operation creates
    /// * `requires` - Resources this operation depends on
    /// * `priority` - Execution priority (higher = sooner among ready
    ///   operations)
    #[tracing::instrument(skip(self, provides, requires), fields(sql = %redact_sql_for_logs(sql)))]
    pub async fn execute_ddl_with_deps(
        &self,
        sql: &str,
        provides: Vec<Resource>,
        requires: Vec<Resource>,
        priority: u32,
    ) -> Result<()> {
        let needed = requires.clone();
        let sql_preview: String = redact_sql_for_logs(sql).chars().take(80).collect();

        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::ExecuteDdlWithDeps {
                sql: sql.to_string(),
                provides,
                requires,
                priority,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        self.await_ddl_response(
            response_rx,
            format!("ExecuteDdlWithDeps `{sql_preview}`"),
            &needed,
        )
        .await
    }

    /// Mark resources as available (for bootstrapping existing schemas).
    ///
    /// Call this during startup to register tables that already exist.
    pub async fn mark_available(&self, resources: Vec<Resource>) -> Result<()> {
        self.tx
            .send(DbCommand::MarkAvailable { resources })
            .await
            .map_err(|_| StorageError::ActorGone)
    }

    /// Check if a resource is currently available.
    ///
    /// Returns true if the resource has been marked as available (either by DDL
    /// execution or by explicit `mark_available()` call).
    pub async fn resource_exists(&self, resource: &Resource) -> Result<bool> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::ResourceExists {
                resource: resource.clone(),
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;

        response_rx.await.map_err(|_| StorageError::OutcomeUnknown {
            request: "ResourceExists".to_string(),
        })
    }

    // --- Matview leases ---

    /// Take a lease on the `watch_view_*` matview built from `select_sql`,
    /// creating it if the actor does not already own it. The view is in use
    /// until the returned grant (and every other outstanding one) is released.
    pub async fn acquire_view_lease(
        &self,
        view_name: &str,
        select_sql: &str,
    ) -> Result<LeaseGrant> {
        let requires = Self::view_dependencies(view_name, select_sql)?;
        let needed = requires.clone();
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::AcquireViewLease {
                view_name: view_name.to_string(),
                select_sql: select_sql.to_string(),
                requires,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;
        let mut reply = LeaseReply {
            db: self,
            view_name,
            response_rx,
        };
        self.await_ddl_response(
            &mut reply.response_rx,
            format!("acquire_view_lease('{view_name}')"),
            &needed,
        )
        .await
    }

    /// [`Self::acquire_view_lease`] with a lease that gives itself back.
    pub(crate) async fn lease_view(&self, view_name: &str, select_sql: &str) -> Result<ViewLease> {
        let asked_at = self.drop_log_len();
        let grant = self.acquire_view_lease(view_name, select_sql).await?;
        if planted_faults::fault!(
            "holon-turso::a-view-asked-for-is-idle-until-it-has-a-listener",
            false,
            true
        ) {
            self.release_view_lease(view_name, grant);
        }
        Ok(ViewLease {
            view_name: view_name.to_string(),
            grant,
            actor: self.tx.downgrade(),
            stats: self.matview_stats.clone(),
            asked_at,
        })
    }

    /// Create the view if absent and hold it open for the life of the process.
    /// A pin is never released, so the view is never idle.
    pub async fn ensure_pinned_view(&self, view_name: &str, select_sql: &str) -> Result<()> {
        let requires = Self::view_dependencies(view_name, select_sql)?;
        let needed = requires.clone();
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::EnsurePinnedView {
                view_name: view_name.to_string(),
                select_sql: select_sql.to_string(),
                requires,
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;
        self.await_ddl_response(
            response_rx,
            format!("ensure_pinned_view('{view_name}')"),
            &needed,
        )
        .await
    }

    /// Give back a lease. Fire-and-forget by design: a releasing `Drop` never
    /// blocks and never needs a runtime, also when the actor's queue is full.
    pub fn release_view_lease(&self, view_name: &str, grant: LeaseGrant) {
        crate::matview_lease::release(&self.tx, &self.matview_stats, view_name, grant);
    }

    /// Drop every `watch_view_%` in the database and start a new lease
    /// generation. Returns how many views were dropped.
    pub async fn reset_watch_views(&self) -> Result<usize> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::ResetWatchViews {
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;
        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "ResetWatchViews".to_string(),
            })?
    }

    /// Drop `view_name` and, if `listened` says a subscriber listens to it,
    /// recreate it from its SQL and send its subscribers the changes that take
    /// the old view's rows to the new one's.
    ///
    /// One actor turn, so no write lands between the snapshot and the drop or
    /// between the recreation and the correction; other commands run between
    /// two views' turns.
    #[tracing::instrument(skip(self, listened))]
    pub async fn rebuild_watch_view(
        &self,
        view_name: &str,
        listened: ListenedTo,
    ) -> Result<ViewRebuild> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(DbCommand::RebuildWatchView {
                view_name: view_name.to_string(),
                listened,
                cdc_seq: self.cdc_seq.clone(),
                response: response_tx,
            })
            .await
            .map_err(|_| StorageError::ActorGone)?;
        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown {
                request: "RebuildWatchView".to_string(),
            })?
    }

    /// Current matview lease counters. They hold every lease, pin and reset
    /// whose answer the caller has; a release, which has no answer, shows with
    /// the answer to the next command.
    pub fn matview_stats(&self) -> crate::matview_lease::MatviewStatsSnapshot {
        self.matview_stats.snapshot()
    }

    /// How many views were made because somebody asked for them.
    pub fn views_made(&self) -> u64 {
        self.matview_stats.made()
    }

    /// Table dependencies of a view's SELECT, parsed caller-side.
    ///
    /// Fail loud: a swallowed parse error becomes "no dependencies", which
    /// mis-orders the CREATE and shows up as a boot hang ("waiting for
    /// dependencies") rather than an error.
    fn view_dependencies(view_name: &str, select_sql: &str) -> Result<Vec<Resource>> {
        parse_sql(select_sql)
            .map(|stmts| extract_table_refs(&stmts))
            .map_err(|e| {
                StorageError::DatabaseError(format!(
                    "matview '{view_name}': failed to parse its SELECT while extracting table \
                     dependencies; a mis-ordered CREATE would hang waiting for dependencies \
                     instead of failing. SQL: {}. Parse error: {e}",
                    redact_sql_for_logs(select_sql)
                ))
            })
    }

    /// Await the reply to a statement that the actor parks until it has
    /// `needed`. Only the time in which the actor had nothing to do counts
    /// against the limit: a long statement, this one or one in front of it,
    /// holds back the reply and those who create `needed` alike.
    async fn await_ddl_response<T>(
        &self,
        response_rx: impl Future<Output = std::result::Result<Result<T>, oneshot::error::RecvError>>,
        request: String,
        needed: &[Resource],
    ) -> Result<T> {
        let mut response_rx = std::pin::pin!(response_rx);
        // wasm32-unknown-unknown has no tokio timer.
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            let limit = self.ddl_dependency_wait;
            let idle_before = self.watch.idle();
            let mut waited = std::time::Duration::ZERO;
            loop {
                if let Ok(reply) = self
                    .watch
                    .clock()
                    .timeout(limit - waited, &mut response_rx)
                    .await
                {
                    return reply.map_err(|_| StorageError::OutcomeUnknown { request })?;
                }
                // The actor answers in order, so this ends after the work that
                // is in front of it.
                let missing = self.missing(needed).await?;
                if missing.is_empty() {
                    break;
                }
                waited = self.watch.idle() - idle_before;
                if waited >= limit {
                    return Err(StorageError::DatabaseError(format!(
                        "{request}: {missing:?} did not come within {limit:?} in which the \
                         database had nothing to do. Call mark_available() for resources created \
                         outside the actor."
                    )));
                }
            }
        }
        response_rx
            .await
            .map_err(|_| StorageError::OutcomeUnknown { request })?
    }

    /// The names of those of `resources` that are not available now.
    async fn missing(&self, resources: &[Resource]) -> Result<Vec<String>> {
        let mut missing = Vec::new();
        for resource in resources {
            if !self.resource_exists(resource).await? {
                missing.push(resource.name().to_string());
            }
        }
        Ok(missing)
    }

    /// Get a reference to the CDC broadcast sender.
    pub fn cdc_broadcast(&self) -> &broadcast::Sender<BatchWithMetadata<RowChange>> {
        &self.cdc_broadcast
    }

    /// See `MatviewStats::drop_log_len`.
    pub(crate) fn drop_log_len(&self) -> usize {
        self.matview_stats.drop_log_len()
    }

    /// See `MatviewStats::drops_since`.
    pub(crate) fn drops_since(&self, from: usize) -> (Vec<String>, usize) {
        self.matview_stats.drops_since(from)
    }

    /// A witness for "which database is this?", shared by every clone of this
    /// handle and distinct between databases. `Weak` so a registry keyed by it
    /// can tell a live database from a dead one whose allocation was reused.
    pub(crate) fn database_witness(&self) -> std::sync::Weak<CdcSeq> {
        Arc::downgrade(&self.cdc_seq)
    }

    /// Subscribe to the CDC broadcast channel for raw row-level change events.
    pub fn subscribe_row_changes(&self) -> broadcast::Receiver<BatchWithMetadata<RowChange>> {
        self.cdc_broadcast.subscribe()
    }

    /// Highest CDC batch sequence number broadcast since process start.
    ///
    /// Tests and drivers can sample this immediately after a write completes
    /// (Turso's IVM is synchronous in the commit path, so any matview deltas
    /// have already been pushed onto the broadcast channel by the time
    /// `execute(..).await` returns) and then wait until every relevant
    /// subscriber's consumed seq is at least this high — replacing the
    /// fixed `tokio::time::sleep(50ms)` "let CDC settle" pattern.
    ///
    /// `0` means "no batch has been emitted yet".
    pub fn cdc_emitted_watermark(&self) -> u64 {
        self.cdc_seq.seq.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Moves after each emitted batch; the routers and the admission overlay
    /// of an engine on this database move it too.
    pub fn progress(&self) -> holon_api::query_engine::EngineProgress {
        self.cdc_seq.progress.clone()
    }

    /// Subscribe to CDC events as a stream.
    ///
    /// Converts the broadcast receiver into an mpsc-based `ReceiverStream`
    /// so callers get a `Stream` interface with backpressure.
    pub fn row_changes(&self) -> RowChangeStream {
        let mut broadcast_rx = self.cdc_broadcast.subscribe();
        let (tx, rx) = mpsc::channel(1024);
        crate::util::spawn_actor(async move {
            loop {
                match broadcast_rx.recv().await {
                    Ok(batch) => {
                        if tx.send(batch).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("[DbHandle] CDC subscriber lagged by {} messages", n);
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        RowChangeStream::new(rx)
    }
}

// ============================================================================
// Helper functions moved from turso_actor.rs
// ============================================================================

/// Every row of `view` in the shape a watch's snapshot reads it.
fn view_rows_sql(view: &str) -> String {
    format!("SELECT *, rowid AS _rowid FROM {view}")
}

/// Take the routing column off a shared view's row: captured so the demux can
/// route the change, removed so it never reaches a consumer as if it were part
/// of the query's result.
pub(crate) fn take_watch_key(data: &mut StorageEntity) -> Option<String> {
    match data.remove(WATCH_KEY_COLUMN) {
        Some(Value::String(s)) => Some(s),
        _ => None,
    }
}

/// Extract ChangeOrigin from row data's _change_origin column
pub(crate) fn extract_change_origin_from_data(data: &StorageEntity) -> ChangeOrigin {
    data.get(CHANGE_ORIGIN_COLUMN)
        .and_then(|v| match v {
            Value::String(json) => ChangeOrigin::from_json(json),
            _ => None,
        })
        .unwrap_or(ChangeOrigin::Remote {
            operation_id: None,
            trace_id: None,
        })
}

/// Convert holon_api::Value to turso::Value for parameter binding
pub(crate) fn value_to_turso_param(value: &Value) -> std::result::Result<turso::Value, NotJson> {
    Ok(match value {
        Value::String(s) => turso::Value::Text(s.clone()),
        Value::Integer(i) => turso::Value::Integer(*i),
        Value::Float(f) => turso::Value::Real(NotJson::finite(*f)?),
        Value::Boolean(b) => turso::Value::Integer(if *b { 1 } else { 0 }),
        Value::DateTime(s) => turso::Value::Text(s.clone()),
        Value::Json(s) => turso::Value::Text(s.clone()),
        Value::Quantity(cell) => turso::Value::Text(cell.original().to_string()),
        Value::Array(_) | Value::Object(_) => turso::Value::Text(value.to_json_string()?),
        Value::Null => turso::Value::Null,
        // Binding a removal as a parameter would write the deletion INTENT into
        // a column. The sentinel is consumed by the property merge, never
        // bound.
        Value::Removed(_) => panic!(
            "value_to_turso_param: Value::REMOVED is a write-leg removal instruction, not a \
             bindable value"
        ),
    })
}

/// A refusal names the parameter by its placeholder number (`?1` first).
fn positional_turso_params(params: &[Value]) -> std::result::Result<Vec<turso::Value>, NotJson> {
    params
        .iter()
        .enumerate()
        .map(|(i, v)| value_to_turso_param(v).map_err(|e| e.under(&format!("?{}", i + 1))))
        .collect()
}

/// Bind named parameters (`$name`, `:name`, `@name`) to positional
/// placeholders (`?`).
///
/// A placeholder with no bound value is an error, never a pass-through: SQLite
/// happily accepts the unbound name and evaluates it as NULL, so the statement
/// succeeds and quietly matches nothing.
pub(crate) fn bind_parameters(
    sql: &str,
    params: &HashMap<String, Value>,
) -> Result<(String, Vec<turso::Value>)> {
    let mut param_values = Vec::new();
    let mut unbound: Vec<String> = Vec::new();

    let result_sql = rewrite_named_params(sql, &mut |name| match params.get(name) {
        Some(value) => {
            param_values.push((name.to_string(), value));
            Some("?".to_string())
        }
        None => {
            unbound.push(name.to_string());
            None
        }
    });

    if !unbound.is_empty() {
        return Err(StorageError::QueryError(format!(
            "Parameters {unbound:?} appear in the query but have no bound value; an unbound \
             placeholder evaluates to NULL and would silently match nothing. Query: {sql}"
        )));
    }

    let param_values = param_values
        .into_iter()
        .map(|(name, value)| value_to_turso_param(value).map_err(|e| e.under(&name)))
        .collect::<std::result::Result<_, _>>()?;
    Ok((result_sql, param_values))
}

/// Convert turso_core::Value to holon_api::Value.
///
/// TEXT comes back verbatim as `Value::String` — JSON parsing is driven by
/// KNOWN JSON columns (see [`normalize_known_json_columns`]), never by
/// content sniffing. Sniffing reshaped user text like `"[1, 2, 3]"` into
/// `Value::Array` on the query path while the CDC path kept it a String,
/// so consumers diffing initial rows against CDC updates saw a spurious
/// type change.
///
/// A REAL that SQL computed as NaN or infinity, and a BLOB, are refused: no
/// `Value` carries one.
fn turso_value_to_value(value: turso_core::Value) -> std::result::Result<Value, NotJson> {
    Ok(match value {
        turso_core::Value::Null => Value::Null,
        turso_core::Value::Numeric(turso_core::Numeric::Integer(i)) => Value::Integer(i),
        turso_core::Value::Numeric(turso_core::Numeric::Float(f)) => {
            Value::Float(NotJson::finite(f.into())?)
        }
        turso_core::Value::Text(s) => Value::String(s.to_string()),
        turso_core::Value::Blob(b) => {
            return Err(NotJson::Blob {
                path: String::new(),
                len: b.len(),
            });
        }
    })
}

/// Live databases' schema catalogs. Every backend on one database shares
/// its catalog, because turso hands each commit's change events to every
/// backend on the database, also for relations another backend created.
static SCHEMA_CATALOGS: std::sync::Mutex<Vec<(std::sync::Weak<Database>, Arc<SchemaCatalog>)>> =
    std::sync::Mutex::new(Vec::new());

fn schema_catalog_of(db: &Arc<Database>) -> Arc<SchemaCatalog> {
    let mut catalogs = SCHEMA_CATALOGS
        .lock()
        .expect("schema catalog registry poisoned");
    // A dead database can leave its address to a new one.
    catalogs.retain(|(known, _)| known.strong_count() > 0);
    if let Some((_, catalog)) = catalogs
        .iter()
        .find(|(known, _)| std::ptr::eq(known.as_ptr(), Arc::as_ptr(db)))
    {
        return catalog.clone();
    }
    let catalog = Arc::new(SchemaCatalog::new());
    catalogs.push((Arc::downgrade(db), catalog.clone()));
    catalog
}

/// The format of each column of a row, by position: `Some` where the
/// column's declared type names one ([`FieldFormat::of_declared_type`]).
/// The declared type survives tables, `SELECT *`, aliases, joins, UNION,
/// and matviews (also over a CTE). It is lost through a plain view, a CTE or
/// derived subquery in the query, and `json_object` flattening: those cells
/// read as plain strings.
pub(crate) fn column_formats<'a>(
    columns: &[Arc<str>],
    declared_types: impl IntoIterator<Item = Option<&'a str>>,
) -> Result<Vec<Option<FieldFormat>>> {
    columns
        .iter()
        .zip(declared_types)
        .map(|(column, declared)| {
            declared
                .map(FieldFormat::of_declared_type)
                .transpose()
                .map(Option::flatten)
                .map_err(|e| {
                    StorageError::QueryError(format!(
                        "column '{column}' is declared `{}`: {e}",
                        declared.unwrap_or_default()
                    ))
                })
        })
        .collect()
}

/// A cell as its column holds it: the text of a formatted column is a
/// [`Value::Quantity`].
fn typed_cell(
    value: Value,
    format: Option<&FieldFormat>,
) -> std::result::Result<Value, FormatError> {
    match (format, value) {
        (None, value) => Ok(value),
        (Some(_), Value::Null) => Ok(Value::Null),
        (Some(format), Value::String(text)) => {
            QuantityCell::parse(format.clone(), text).map(Value::Quantity)
        }
        (Some(format), other) => Err(FormatError::NoMatch {
            format: format.format().name().to_string(),
            detail: format!("a TEXT-affinity column returned the non-text value {other:?}"),
        }),
    }
}

/// Parse a Value that may be JSON object text or already an Object into a
/// HashMap.
fn parse_json_object(value: Value) -> Option<HashMap<String, Value>> {
    match value {
        Value::Object(obj) => Some(obj),
        Value::String(s) => serde_json::from_str::<serde_json::Value>(&s)
            .ok() // ALLOW(ok): non-JSON values become Null
            .and_then(|v| {
                if let serde_json::Value::Object(map) = v {
                    Some(map.into_iter().map(|(k, v)| (k, Value::from(v))).collect())
                } else {
                    None
                }
            }),
        _ => None,
    }
}

/// Normalize the KNOWN JSON columns of a row, applied identically on the
/// query path (`handle_query`/`handle_query_positional`) and the CDC path
/// (`parse_row_values_with_schema`) so both paths produce the same
/// representation for the same row:
///
/// - `data`: synthesized by the UNION-query rewriter (`json_object(*) AS data`,
///   see sql_parser.rs) — parsed and flattened into top-level fields.
/// - `properties`: the JSON object column on `block_raw` — parsed into
///   `Value::Object` (Null / non-object becomes an empty Object), then re-typed
///   by the row's `property_kinds` so `DateTime` and `Json` values come back at
///   the kind they were written at rather than at the kind JSON kept. A row
///   whose SELECT omits `property_kinds` reads at the JSON-evident kinds.
///
/// Everything else stays exactly as stored (parse-don't-validate: the JSON
/// column set comes from what our schema/rewriter declare, not from content
/// shape). In particular the `json_group_array` projection columns
/// (`tags`/`requires`) remain JSON TEXT; their consumers (`Block::try_from`
/// via `require_string_array`, the PBT row parsers) strictly parse that JSON
/// at their own boundary and already accepted TEXT because the CDC path
/// never sniffed.
fn normalize_known_json_columns(
    entity: &mut StorageEntity,
) -> std::result::Result<(), holon_api::PropertyKindsError> {
    if let Some(data_value) = entity.remove("data")
        && let Some(obj) = parse_json_object(data_value)
    {
        for (key, value) in obj {
            entity.entry(key.into()).or_insert(value);
        }
    }

    if let Some(props) = entity.remove("properties") {
        let bag = parse_json_object(props).unwrap_or_default();
        let kinds = holon_api::PropertyKinds::parse_column(entity.get("property_kinds"))?;
        entity.insert("properties".into(), Value::Object(kinds.retype(bag)?));
    }
    Ok(())
}

// ============================================================================
// Original turso.rs types
// ============================================================================

/// The SDK config for wrapping a core connection in a `TursoConnection`.
pub fn sdk_config() -> TursoDatabaseConfig {
    TursoDatabaseConfig {
        path: String::new(),
        experimental_features: None,
        // TODO(async_io): switch to `true` to match the public Builder
        // default and stop blocking tokio worker threads inside SQL IO.
        // The pre-fix matview-cursor-first-open bug used to fire on the
        // IO yield boundary, which made `false` defensible; nightscape@holon
        // 290fbb4ff fixed that, so the rationale is gone. Needs a workspace
        // test+PBT pass and live MCP/TUI/GPUI smoke before flipping — see
        // resolution devlog 2026-05-08-mcp-first-query-empty-matview.
        async_io: false,
        encryption: None,
        vfs: turso_sdk_kit::IoBackend::Default,
        io: None,
        db_file: None,
        page_codec: None,
        open_flags: OpenFlags::default(),
        scalar_functions: crate::scalar_fns::sdk_functions(),
    }
}

/// A change notification from a materialized view
///
/// Note: The row_changes() method automatically coalesces DELETE+INSERT pairs
/// into UPDATE events to prevent UI flicker when materialized views are
/// updated.
///
/// **IMPORTANT - UI Keying Requirements**:
///
/// The `id` field of `Updated` and `Deleted` is the entity id (the row's `id`
/// column). The SQLite ROWID is only in `data["_rowid"]`; it is unique per
/// view and can be reused after a DELETE.
///
/// **UI MUST KEY BY ENTITY ID, NOT BY ROWID**
///
/// Example (illustrative — `change` is a `RowChange` you received):
/// ```rust,ignore
/// match change.change {
///     ChangeData::Created { data, .. } => {
///         let entity_id = data.get("id").unwrap(); // Use this for widget key
///         // Don't use ROWID (from `data.get("_rowid")`) as widget key!
///     }
///     ChangeData::Updated { id: entity_id, data, .. } => {
///         // Use entity_id directly - it's extracted from the updated row data
///     }
///     ChangeData::Deleted { id: entity_id, .. } => {
///         // Use entity_id directly - it's extracted from the deleted row data
///     }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct RowChange {
    pub relation_name: String,
    pub change: ChangeData,
    /// Which watch this row belongs to, for a SHAPE-KEYED shared view — one
    /// matview serving every watch of the same query shape, with the subtree
    /// root joined in as data rather than baked into the view's SQL.
    ///
    /// It has to be captured here rather than read off the row downstream:
    /// `ChangeData::Deleted` carries only an id, so by the time a delete
    /// reaches a subscriber the column it would be filtered on is gone.
    /// `None` for an ordinary view, which routes by relation name alone.
    pub watch_key: Option<String>,
}

/// The column a shape-keyed shared view projects to say which watch a row
/// belongs to. Stripped from every row before delivery: it is routing
/// metadata, not part of the watched query's result.
pub const WATCH_KEY_COLUMN: &str = "watch_key";

/// The type of change and associated data
///
/// **Note**: For `Created` and `Updated` variants, the ROWID is stored in
/// `data["_rowid"]`. For `Deleted`, the `id` field is the entity ID (extracted
/// from the deleted row data). See `RowChange` documentation for UI keying
/// requirements.
pub type ChangeData = Change<StorageEntity>;

/// Strip the Turso-side `relation_name` wrapper: consumers downstream of the
/// demux (e.g. `LiveData`) operate on the neutral `Change<StorageEntity>`.
impl From<RowChange> for ChangeData {
    fn from(rc: RowChange) -> Self {
        rc.change
    }
}

/// Stream of batched view changes with metadata
pub struct RowChangeStream {
    rx: ReceiverStream<BatchWithMetadata<RowChange>>,
    /// Dropped after `rx`, so nobody listens to a view without a lease.
    _lease: Option<ViewLease>,
}

impl RowChangeStream {
    /// A stream that holds no view itself.
    pub fn new(rx: mpsc::Receiver<BatchWithMetadata<RowChange>>) -> Self {
        Self {
            rx: ReceiverStream::new(rx),
            _lease: None,
        }
    }

    /// A stream that keeps its view in the file.
    pub(crate) fn leased(
        rx: mpsc::Receiver<BatchWithMetadata<RowChange>>,
        lease: ViewLease,
    ) -> Self {
        Self {
            rx: ReceiverStream::new(rx),
            _lease: planted_faults::fault!(
                "holon-turso::a-stream-does-not-carry-its-lease",
                Some(lease),
                None
            ),
        }
    }
}

impl tokio_stream::Stream for RowChangeStream {
    type Item = BatchWithMetadata<RowChange>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.rx).poll_next(cx)
    }
}

/// Coalesce CDC row changes within a batch to prevent UI flicker.
///
/// - DELETE + INSERT for the same (relation, entity_id) → UPDATE
/// - INSERT + DELETE for the same (relation, entity_id) → no-op (both dropped)
/// - All other changes pass through unchanged
///
/// This is a pure function suitable for both synchronous use in
/// `process_cdc_event()` and as the `merge` function for
/// `holon_api::reactive::coalesce()`.
pub(crate) fn coalesce_row_changes(changes: Vec<RowChange>) -> Vec<RowChange> {
    let mut slots: Vec<Option<RowChange>> = changes.into_iter().map(Some).collect();
    // Keyed by the WATCH too, not only the relation and the row: a shape-keyed
    // shared view is one relation that many watches read, and the same row can
    // be in two of their subtrees. Coalescing across watches would let one
    // watch's insert cancel another's delete.
    let mut pending_deletes: HashMap<(String, Option<String>, String), usize> = HashMap::new();
    let mut pending_inserts: HashMap<(String, Option<String>, String), usize> = HashMap::new();

    for idx in 0..slots.len() {
        let Some(change) = slots[idx].clone() else {
            continue;
        };

        let entity_id = match &change.change {
            ChangeData::Deleted { id, .. } => id.clone(),
            ChangeData::Created { data, .. } => data
                .get("id")
                .and_then(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                })
                .or_else(|| {
                    data.get("_rowid").and_then(|v| match v {
                        Value::String(s) => Some(s.clone()),
                        _ => None,
                    })
                })
                .unwrap_or_default(),
            ChangeData::Updated { id, .. } => id.clone(),
            ChangeData::FieldsChanged { entity_id, .. } => entity_id.clone(),
        };
        let key = (
            change.relation_name.clone(),
            change.watch_key.clone(),
            entity_id,
        );

        match &change.change {
            ChangeData::Deleted { .. } => {
                if let Some(insert_idx) = pending_inserts.remove(&key) {
                    // INSERT then DELETE → no-op
                    slots[insert_idx] = None;
                    slots[idx] = None;
                } else {
                    pending_deletes.insert(key, idx);
                }
            }
            ChangeData::Created { data, origin } => {
                let rowid = data
                    .get("_rowid")
                    .and_then(|v| match v {
                        Value::String(s) => Some(s.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();

                if let Some(delete_idx) = pending_deletes.remove(&key) {
                    // DELETE then INSERT → UPDATE (use entity ID, not ROWID)
                    slots[delete_idx] = None;
                    let entity_id = data
                        .get("id")
                        .and_then(|v| match v {
                            Value::String(s) => Some(s.clone()),
                            _ => None,
                        })
                        .unwrap_or(rowid);
                    slots[idx] = Some(RowChange {
                        relation_name: change.relation_name.clone(),
                        change: ChangeData::Updated {
                            id: entity_id,
                            data: data.clone(),
                            origin: origin.clone(),
                        },
                        watch_key: change.watch_key.clone(),
                    });
                } else {
                    pending_inserts.insert(key, idx);
                }
            }
            ChangeData::Updated { .. } | ChangeData::FieldsChanged { .. } => {}
        }
    }

    slots.into_iter().flatten().collect()
}

// Removed in favour of `coalesce_row_changes` alone, after the Turso pin
// 290fbb4ff fixed the recursive-CTE matview UPDATE → INSERT-then-DELETE
// surface (it now arrives as a single `Update` or DELETE-then-INSERT pair,
// both of which `coalesce_row_changes` already handles). The
// `collapse_insert_delete_pairs` + `data_equal_ignoring_metadata` helpers
// and their unit tests went with it. Verified by re-running
// `turso_ivm_split_block_cdc_drop_repro` — all 6 characterisation tests
// pass without the pre-pass.

// ============================================================================
// SQL tracing
// ============================================================================

fn full_sql_tracing() -> bool {
    static FULL: OnceLock<bool> = OnceLock::new();
    *FULL.get_or_init(|| std::env::var("HOLON_TRACE_SQL").is_ok())
}

/// The object name a DDL statement targets (the matview/table/index name),
/// for the `holon_latency` `matview_ddl` stage. Best-effort token scan: the
/// name follows the `VIEW`/`TABLE`/`INDEX` keyword, past any `IF NOT EXISTS`.
fn ddl_target_name(sql: &str) -> &str {
    let mut tokens = sql.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok.eq_ignore_ascii_case("view")
            || tok.eq_ignore_ascii_case("table")
            || tok.eq_ignore_ascii_case("index")
        {
            for name in tokens.by_ref() {
                if name.eq_ignore_ascii_case("if")
                    || name.eq_ignore_ascii_case("not")
                    || name.eq_ignore_ascii_case("exists")
                {
                    continue;
                }
                return name.trim_matches(|c: char| c == '"' || c == '`' || c == '(');
            }
        }
    }
    "ddl"
}

/// The view a `DROP VIEW [IF EXISTS] <name>` statement drops; `None` for any
/// other statement. Turso spells a materialized view's removal the same way.
fn dropped_view_name(sql: &str) -> Option<&str> {
    let mut tokens = sql.split_whitespace();
    if !tokens.next()?.eq_ignore_ascii_case("drop") || !tokens.next()?.eq_ignore_ascii_case("view")
    {
        return None;
    }
    let mut name = tokens.next()?;
    if name.eq_ignore_ascii_case("if") {
        tokens.next()?;
        name = tokens.next()?;
    }
    Some(name.trim_end_matches(';').trim_matches('"'))
}

/// `HOLON_TRACE_SQL` is the one place a statement is logged with its values
/// intact: `turso-sql-replay` consumes this exact format and cannot replay a
/// redacted statement. Turning it on therefore writes user content to the log
/// by design. Without it, only the redacted code is traced.
fn trace_sql(tag: &str, sql: &str) {
    if full_sql_tracing() {
        // In release builds, workspace-hack's `release_max_level_info` compiles
        // `trace!`/`debug!` out, so we mirror to stderr in a format
        // `turso-sql-replay` can parse. Debug builds get the trace! macro live
        // and the eprintln is pure overhead (each call formats a fresh
        // timestamp into an stderr that is typically discarded by the parent
        // process — measured to ~2x startup time on org-pkm initial scan).
        #[cfg(not(debug_assertions))]
        {
            let ts = chrono::DateTime::from_timestamp_millis(holon_api::clock::now_millis())
                .expect("now within range")
                .format("%Y-%m-%dT%H:%M:%S%.6f");
            eprintln!("{ts}Z TRACE holon::storage::turso: [TursoBackend] {tag}: {sql}");
        }
        tracing::trace!("[TursoBackend] {tag}: {sql}");
    } else {
        tracing::trace!("[TursoBackend] {tag}: {}", redact_sql_for_logs(sql));
    }
}

fn trace_sql_positional(tag: &str, sql: &str, params: &[turso::Value]) {
    if full_sql_tracing() && !params.is_empty() {
        #[cfg(not(debug_assertions))]
        {
            let ts = chrono::DateTime::from_timestamp_millis(holon_api::clock::now_millis())
                .expect("now within range")
                .format("%Y-%m-%dT%H:%M:%S%.6f");
            eprintln!(
                "{ts}Z TRACE holon::storage::turso: [TursoBackend] {tag}: {sql} -- params: \
                 {params:?}"
            );
        }
        tracing::trace!("[TursoBackend] {tag}: {sql} -- params: {params:?}");
    } else {
        trace_sql(tag, sql);
    }
}

/// Named-parameter variant. Emits a stable `key=Value(...)` form so
/// `inline_named_params` in turso-sql-replay can substitute back.
fn trace_sql_named(tag: &str, sql: &str, params: &HashMap<String, Value>) {
    if !full_sql_tracing() {
        trace_sql(tag, sql);
        return;
    }
    if params.is_empty() {
        trace_sql(tag, sql);
        return;
    }
    let mut parts: Vec<String> = params.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
    parts.sort();
    let params_str = parts.join(", ");
    #[cfg(not(debug_assertions))]
    {
        let ts = chrono::DateTime::from_timestamp_millis(holon_api::clock::now_millis())
            .expect("now within range")
            .format("%Y-%m-%dT%H:%M:%S%.6f");
        eprintln!(
            "{ts}Z TRACE holon::storage::turso: [TursoBackend] {tag}: {sql} -- params: \
             {params_str}"
        );
    }
    tracing::trace!("[TursoBackend] {tag}: {sql} -- params: {params_str}");
}

// ============================================================================
// TursoBackend with merged actor logic
// ============================================================================

/// @c4 code
/// @c4 uses DbHandle "actor handle" "call"
pub struct TursoBackend {
    db: Arc<Database>,
    /// Broadcast channel for CDC events - all subscribers share this channel.
    cdc_broadcast: broadcast::Sender<BatchWithMetadata<RowChange>>,
    /// Command channel sender for creating DbHandles
    tx: ActorSender,
    watch: Arc<ActorWatch>,
    /// Monotonic per-process counter assigned to each CDC batch as it is
    /// broadcast. Cloned `DbHandle`s share it so any reader observes the same
    /// emission watermark.
    cdc_seq: Arc<CdcSeq>,
    /// Matview lease counters, written by the actor and read via `DbHandle`.
    matview_stats: Arc<MatviewStats>,
    /// What every relation created through this backend declares, handed to
    /// each `DbHandle` so a SQL rewriter can ask the schema.
    schema_catalog: Arc<SchemaCatalog>,
    /// See [`holon_api::Timings::ddl_dependency_wait`].
    ddl_dependency_wait: std::time::Duration,
}

impl std::fmt::Debug for TursoBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TursoBackend")
            .field("db", &"Arc<Database>")
            .field(
                "cdc_broadcast",
                &format!(
                    "broadcast::Sender(receivers={})",
                    self.cdc_broadcast.receiver_count()
                ),
            )
            .field("tx", &"ActorSender")
            .finish()
    }
}

/// Turso-based storage backend
/// Note that this is the Turso Database, not Turso libsql.
///
/// From the docs:
/// How is Turso Database different from Turso's libSQL?
/// Turso Database is a project to build the next evolution of SQLite in Rust,
/// with a strong open contribution focus and features like native async
/// support, vector search, and more. The libSQL project is also an attempt to
/// evolve SQLite in a similar direction, but through a fork rather than a
/// rewrite. Rewriting SQLite in Rust started as an unassuming experiment, and
/// due to its incredible success, replaces libSQL as our intended direction.
impl TursoBackend {
    /// Open a Turso database file (or `:memory:`) and return the Database
    /// handle. Every Holon open goes through here, so every database gets the
    /// same [`crate::scalar_fns::ALL`]. See [`crate::db_open`] for what an open
    /// does to a file this binary cannot use as it is.
    pub fn open_database<P: AsRef<Path>>(db_path: P) -> Result<Arc<Database>> {
        Ok(Self::open_database_reporting_outcome(db_path)?.0)
    }

    /// [`Self::open_database`], plus what the open did to the file, for a boot
    /// that discloses it to the user.
    pub fn open_database_reporting_outcome<P: AsRef<Path>>(
        db_path: P,
    ) -> std::result::Result<(Arc<Database>, crate::db_open::OpenOutcome), crate::db_open::OpenFailed>
    {
        Self::open_database_reporting_outcome_when_held(
            db_path,
            crate::db_open::WhenHeld::Wait,
            &mut |_, _| (),
        )
    }

    /// [`Self::open_database_reporting_outcome`], with what the open does when
    /// another process holds the file. `progress` gets the lines done and all
    /// lines while the open copies them into a new file.
    pub fn open_database_reporting_outcome_when_held<P: AsRef<Path>>(
        db_path: P,
        when_held: crate::db_open::WhenHeld,
        progress: &mut dyn FnMut(u64, u64),
    ) -> std::result::Result<(Arc<Database>, crate::db_open::OpenOutcome), crate::db_open::OpenFailed>
    {
        let opened = crate::db_open::open(
            db_path.as_ref(),
            crate::scalar_fns::ALL,
            when_held,
            progress,
        )?;
        tracing::info!("Turso database opened at: {}", db_path.as_ref().display());
        Ok(opened)
    }

    /// Create a new TursoBackend, spawning an internal actor for database
    /// operations.
    ///
    /// This creates a single connection that is owned by the actor and
    /// processes all commands sequentially, eliminating race conditions.
    ///
    /// Returns `(Self, DbHandle)` - the backend and a handle for sending
    /// commands.
    pub fn new(
        db: Arc<Database>,
        cdc_broadcast: broadcast::Sender<BatchWithMetadata<RowChange>>,
    ) -> Result<(Self, DbHandle)> {
        Self::new_with_timings(
            db,
            cdc_broadcast,
            &holon_api::Timings::default(),
            Arc::new(holon_api::SystemClock),
        )
    }

    /// [`Self::new`] with `timings`, whose waits `clock` measures.
    pub fn new_with_timings(
        db: Arc<Database>,
        cdc_broadcast: broadcast::Sender<BatchWithMetadata<RowChange>>,
        timings: &holon_api::Timings,
        clock: Arc<dyn holon_api::Clock>,
    ) -> Result<(Self, DbHandle)> {
        // Create connection for actor
        let (conn, core_conn) = Self::create_connection_internal(&db)?;

        // Process-monotonic CDC sequence shared with every cloned `DbHandle`.
        // Stamped onto the batch metadata before broadcast so subscribers can
        // implement "wait until consumed_seq >= cdc_emitted_watermark()".
        let cdc_seq = Arc::new(CdcSeq::default());

        // Set up CDC callback to broadcast to all subscribers
        if full_sql_tracing() {
            let ts = chrono::DateTime::from_timestamp_millis(holon_api::clock::now_millis())
                .expect("now within range")
                .format("%Y-%m-%dT%H:%M:%S%.6f");
            eprintln!(
                "{ts}Z TRACE holon::storage::turso: [TursoBackend] set_change_callback: \
                 registering CDC callback"
            );
        }
        tracing::trace!("[TursoBackend] set_change_callback: registering CDC callback");
        let cdc_tx_for_callback = cdc_broadcast.clone();
        let cdc_seq_for_callback = cdc_seq.clone();
        let actor_stats: Option<Arc<crate::turso_actor_stats::ActorStats>> =
            crate::turso_actor_stats::enabled_interval()
                .map(|_| crate::turso_actor_stats::ActorStats::new());
        let cdc_stats_for_callback = actor_stats.clone();
        let schema_catalog = schema_catalog_of(&db);
        let schema_catalog_for_callback = schema_catalog.clone();
        conn.set_change_callback(move |event: &RelationChangeEvent| {
            tracing::trace!(
                "[TursoBackend CDC] relation='{}' raw_changes={}",
                event.relation_name,
                event.changes.len()
            );
            let raw_count = event.changes.len() as u64;
            let mut batch = Self::process_cdc_event(event, &schema_catalog_for_callback);
            tracing::trace!(
                "[TursoBackend CDC] relation='{}' after_coalesce={}",
                event.relation_name,
                batch.inner.items.len()
            );
            if let Some(stats) = &cdc_stats_for_callback {
                stats.record_cdc(
                    &event.relation_name,
                    raw_count,
                    batch.inner.items.len() as u64,
                );
            }
            // A batch that carries only a degraded disclosure still has to go
            // out: every one of its changes failed to parse, which is exactly
            // when consumers most need to be told.
            if !batch.inner.items.is_empty() || batch.metadata.degraded.is_some() {
                let next = cdc_seq_for_callback.next();
                batch.metadata.seq = next;
                let _ = cdc_tx_for_callback.send(batch);
            }
        })
        .map_err(|e| StorageError::DatabaseError(format!("Failed to set CDC callback: {}", e)))?;

        let (tx, rx) = ActorSender::channel(256);
        let watch = ActorWatch::start(&tx, timings, clock);

        // Spawn actor loop. On wasm32 tokio's single-threaded runtime is
        // not actually polled (Dioxus-web drives futures via
        // wasm_bindgen_futures), so we route the actor through
        // wasm_bindgen_futures::spawn_local instead.
        let cdc_broadcast_for_actor = cdc_broadcast.clone();
        let actor_stats_for_actor = actor_stats.clone();
        let matview_stats = Arc::new(MatviewStats::default());
        let matview_stats_for_actor = matview_stats.clone();
        let schema_catalog_for_actor = schema_catalog.clone();
        if let (Some(stats), Some(interval)) = (
            actor_stats.clone(),
            crate::turso_actor_stats::enabled_interval(),
        ) {
            tracing::info!(
                "[TursoBackend] HOLON_ACTOR_STATS enabled, logging every {:?}",
                interval
            );
            crate::turso_actor_stats::spawn_logger(stats, interval);
        }
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        tokio::spawn(Self::run_actor(
            rx,
            (conn, core_conn),
            cdc_broadcast_for_actor,
            actor_stats_for_actor,
            matview_stats_for_actor,
            schema_catalog_for_actor,
            watch.clone(),
            timings.idle_view_quiet,
        ));
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        wasm_bindgen_futures::spawn_local(Self::run_actor(
            rx,
            (conn, core_conn),
            cdc_broadcast_for_actor,
            actor_stats_for_actor,
            matview_stats_for_actor,
            schema_catalog_for_actor,
            watch.clone(),
            timings.idle_view_quiet,
        ));

        tracing::info!(
            "[TursoBackend] Created - all database operations will be serialized through internal \
             actor"
        );

        let backend = Self {
            db,
            cdc_broadcast: cdc_broadcast.clone(),
            tx: tx.clone(),
            watch: watch.clone(),
            cdc_seq: cdc_seq.clone(),
            matview_stats: matview_stats.clone(),
            schema_catalog: schema_catalog.clone(),
            ddl_dependency_wait: timings.ddl_dependency_wait,
        };
        let handle = DbHandle {
            tx,
            watch,
            cdc_broadcast,
            cdc_seq,
            matview_stats,
            schema_catalog,
            ddl_dependency_wait: timings.ddl_dependency_wait,
        };

        Ok((backend, handle))
    }

    /// Create a new TursoBackend with an in-memory database.
    ///
    /// Used by tests and by the wasm32 browser demo.
    pub async fn new_in_memory() -> Result<(Self, DbHandle)> {
        let db = Self::open_database(":memory:")?;
        let (cdc_tx, _cdc_rx) = broadcast::channel(1024);
        Self::new(db, cdc_tx)
    }

    /// An in-memory database that registers `fns` in place of
    /// [`crate::scalar_fns::ALL`]. For tests that need a function the product
    /// does not ship.
    #[cfg(any(test, feature = "unguarded-writes"))]
    pub async fn new_in_memory_with_scalar_fns(
        fns: &[crate::scalar_fns::ScalarFn],
        timings: &holon_api::Timings,
    ) -> Result<(Self, DbHandle)> {
        let (db, _) = crate::db_open::open(
            Path::new(":memory:"),
            fns,
            crate::db_open::WhenHeld::Wait,
            &mut |_, _| (),
        )?;
        let (cdc_tx, _cdc_rx) = broadcast::channel(1024);
        Self::new_with_timings(db, cdc_tx, timings, Arc::new(holon_api::SystemClock))
    }

    /// Get a handle to send commands to the database actor.
    pub fn handle(&self) -> DbHandle {
        DbHandle {
            tx: self.tx.clone(),
            watch: self.watch.clone(),
            cdc_broadcast: self.cdc_broadcast.clone(),
            cdc_seq: self.cdc_seq.clone(),
            matview_stats: self.matview_stats.clone(),
            schema_catalog: self.schema_catalog.clone(),
            ddl_dependency_wait: self.ddl_dependency_wait,
        }
    }

    /// Get a reference to the CDC broadcast channel.
    pub fn cdc_broadcast(&self) -> &broadcast::Sender<BatchWithMetadata<RowChange>> {
        &self.cdc_broadcast
    }

    /// Create a connection from database (internal helper).
    /// The binding connection, and the engine connection beneath it for what
    /// the binding does not offer.
    fn create_connection_internal(
        db: &Arc<Database>,
    ) -> Result<(turso::Connection, Arc<turso_core::Connection>)> {
        use std::sync::atomic::Ordering;
        static CONNECTION_COUNTER: AtomicU64 = AtomicU64::new(0);
        let conn_id = CONNECTION_COUNTER.fetch_add(1, Ordering::SeqCst);

        tracing::debug!("[CONN-{}] Creating new raw database connection...", conn_id);

        let conn_core = db.connect(turso_core::ConnectOpts::new()).map_err(|e| {
            tracing::error!("[CONN-{}] Failed to create connection: {}", conn_id, e);
            StorageError::DatabaseError(e.to_string())
        })?;

        // Enforce foreign keys DB-wide: FK checking is per-connection in the
        // fork, so every connection minted here opts in. This is the single
        // place that makes the block_raw parent FK (roots → sentinel:no_parent)
        // actually enforced on writes.
        conn_core.set_foreign_keys_enabled(true);

        let turso_conn = TursoConnection::new(&sdk_config(), conn_core.clone());
        let conn = turso::Connection::create(turso_conn, None);

        // Set busy timeout to prevent indefinite hangs on lock contention
        const BUSY_TIMEOUT_SECS: u64 = 30;
        if let Err(e) = conn.busy_timeout(std::time::Duration::from_secs(BUSY_TIMEOUT_SECS)) {
            tracing::warn!(
                "[CONN-{}] Failed to set busy_timeout on raw connection: {}",
                conn_id,
                e
            );
        }

        let autocommit = conn.is_autocommit().unwrap_or(true);
        tracing::debug!(
            "[CONN-{}] Raw connection created with busy_timeout={}s. Autocommit: {}",
            conn_id,
            BUSY_TIMEOUT_SECS,
            autocommit
        );

        Ok((conn, conn_core))
    }

    /// Get a new connection to the database for direct SQL access.
    ///
    /// This creates a fresh connection without CDC callbacks. Use this for:
    /// - Test code that needs direct SQL access
    /// - Read-only queries that don't need CDC
    /// - Debugging and inspection
    ///
    /// For writes that should trigger CDC, use `handle()` methods instead.
    pub fn get_connection(&self) -> Result<turso::Connection> {
        Self::create_connection_internal(&self.db).map(|(conn, _)| conn)
    }

    /// Parse a row of turso_core::Value into our Entity type. `formats` is
    /// aligned with `columns` ([`column_formats`]).
    pub fn parse_row_values_with_schema(
        values: &[turso_core::Value],
        columns: &[Arc<str>],
        formats: &[Option<FieldFormat>],
    ) -> Result<StorageEntity> {
        assert_eq!(
            formats.len(),
            columns.len(),
            "one format slot per column: {} formats for {} columns",
            formats.len(),
            columns.len()
        );
        let mut entity = StorageEntity::with_capacity(values.len());

        for (idx, value) in values.iter().enumerate() {
            // Clone the shared column-name Arc; only the out-of-schema case
            // allocates
            let column_name = columns.get(idx).map(Arc::clone).unwrap_or_else(|| {
                tracing::debug!(
                    "Warning: Column index {} exceeds schema length {}",
                    idx,
                    columns.len()
                );
                Arc::from("unknown")
            });

            let our_value =
                turso_value_to_value(value.clone()).map_err(|e| e.under(&column_name))?;
            let our_value = typed_cell(our_value, formats[idx].as_ref())
                .map_err(|e| StorageError::QueryError(format!("column '{column_name}': {e}")))?;
            entity.insert(column_name, our_value);
        }

        normalize_known_json_columns(&mut entity).map_err(|e| {
            StorageError::QueryError(format!("stored property kinds are corrupt: {e}"))
        })?;

        Ok(entity)
    }

    pub fn value_to_sql_param(&self, value: &Value) -> std::result::Result<String, NotJson> {
        super::sql_utils::value_to_sql_literal(value)
    }

    fn build_where_clause(
        &self,
        filter: &Filter,
        params: &mut Vec<turso::Value>,
    ) -> Result<String> {
        Ok(match filter {
            Filter::Eq(field, value) => {
                params.push(value_to_turso_param(value).map_err(|e| e.under(field))?);
                format!("{} = ?", field)
            }
            Filter::In(field, values) => {
                let placeholders = values
                    .iter()
                    .map(|v| {
                        params.push(value_to_turso_param(v).map_err(|e| e.under(field))?);
                        Ok("?")
                    })
                    .collect::<Result<Vec<_>>>()?
                    .join(", ");
                format!("{} IN ({})", field, placeholders)
            }
            Filter::And(filters) => {
                let clauses = filters
                    .iter()
                    .map(|f| self.build_where_clause(f, params))
                    .collect::<Result<Vec<_>>>()?
                    .join(" AND ");
                format!("({})", clauses)
            }
            Filter::Or(filters) => {
                let clauses = filters
                    .iter()
                    .map(|f| self.build_where_clause(f, params))
                    .collect::<Result<Vec<_>>>()?
                    .join(" OR ");
                format!("({})", clauses)
            }
            Filter::IsNull(field) => format!("{} IS NULL", field),
            Filter::IsNotNull(field) => format!("{} IS NOT NULL", field),
        })
    }

    // ========================================================================
    // Actor loop and internal handlers
    // ========================================================================

    fn parse_cdc_row(
        values: &[turso_core::Value],
        columns: &[Arc<str>],
        formats: &Result<Vec<Option<FieldFormat>>>,
    ) -> Result<StorageEntity> {
        match formats {
            Ok(formats) => Self::parse_row_values_with_schema(values, columns, formats),
            Err(e) => Err(StorageError::QueryError(e.to_string())),
        }
    }

    /// Process a CDC event into a BatchWithMetadata<RowChange>
    fn process_cdc_event(
        event: &RelationChangeEvent,
        catalog: &SchemaCatalog,
    ) -> BatchWithMetadata<RowChange> {
        let mut raw_changes = Vec::new();

        // Convert column names to Arc<str> once per event; rows below only
        // Arc::clone
        let columns: Vec<Arc<str>> = event
            .columns
            .iter()
            .map(|c| Arc::from(c.as_str()))
            .collect();

        let declared = catalog.declared_types(&event.relation_name, &columns);
        let formats = column_formats(&columns, declared.iter().map(Option::as_deref));

        // A change whose record does not parse is a row this batch cannot
        // carry. Silently dropping it desynchronises every consumer from the
        // relation, so each failure is named here and disclosed on the batch.
        let mut parse_failures: Vec<String> = Vec::new();
        // What an unparseable change costs depends on its kind, and the
        // disclosure has to say which: an Insert/Update row cannot be built at
        // all, while a Delete still ships keyed by rowid.
        fn note_parse_failure(
            failures: &mut Vec<String>,
            relation: &str,
            kind: &str,
            rowid: i64,
            columns: usize,
            consequence: &str,
            cause: &dyn std::fmt::Display,
        ) {
            tracing::error!(
                relation = %relation,
                rowid = rowid,
                change_kind = kind,
                columns = columns,
                consequence = consequence,
                cause = %cause,
                "CDC change record failed to decode, so consumers of this relation are now out \
                 of sync with it. DISCLOSED on the batch's `degraded` field."
            );
            failures.push(format!(
                "{kind} on '{relation}' rowid={rowid} ({columns}-column schema): {consequence} \
                 [decode error: {cause}]"
            ));
        }

        // Without the relation's declared types no cell can be typed, and
        // reading them all as plain text would hide that.
        let decodable = if catalog.knows(&event.relation_name) {
            event.changes.len()
        } else {
            tracing::error!(
                relation = %event.relation_name,
                changes = event.changes.len(),
                "CDC event for a relation the schema catalog does not know; its changes are \
                 not decoded. DISCLOSED on the batch's `degraded` field."
            );
            parse_failures.push(format!(
                "relation '{}' is unknown to the schema catalog (created outside the DDL \
                 funnel?): its {} change record(s) were not decoded",
                event.relation_name,
                event.changes.len()
            ));
            0
        };

        for change in event.changes.iter().take(decodable) {
            let mut row_watch_key: Option<String> = None;
            let change_data = match &change.change {
                DatabaseChangeType::Insert { .. } => match change.parse_record() {
                    Ok(values) => {
                        let mut data = match Self::parse_cdc_row(&values, &columns, &formats) {
                            Ok(data) => data,
                            Err(e) => {
                                note_parse_failure(
                                    &mut parse_failures,
                                    &event.relation_name,
                                    "Insert",
                                    change.id,
                                    columns.len(),
                                    "row omitted from this batch entirely",
                                    &e,
                                );
                                continue;
                            }
                        };
                        data.insert("_rowid".into(), Value::String(change.id.to_string()));
                        row_watch_key = take_watch_key(&mut data);
                        let origin = extract_change_origin_from_data(&data);
                        ChangeData::Created { data, origin }
                    }
                    Err(e) => {
                        note_parse_failure(
                            &mut parse_failures,
                            &event.relation_name,
                            "Insert",
                            change.id,
                            columns.len(),
                            "row omitted from this batch entirely",
                            &e,
                        );
                        continue;
                    }
                },
                DatabaseChangeType::Update { .. } => match change.parse_record() {
                    Ok(values) => {
                        let mut data = match Self::parse_cdc_row(&values, &columns, &formats) {
                            Ok(data) => data,
                            Err(e) => {
                                note_parse_failure(
                                    &mut parse_failures,
                                    &event.relation_name,
                                    "Update",
                                    change.id,
                                    columns.len(),
                                    "row omitted from this batch entirely",
                                    &e,
                                );
                                continue;
                            }
                        };
                        data.insert("_rowid".into(), Value::String(change.id.to_string()));
                        row_watch_key = take_watch_key(&mut data);
                        let origin = extract_change_origin_from_data(&data);
                        let entity_id = data
                            .get("id")
                            .and_then(|v| match v {
                                Value::String(s) => Some(s.clone()),
                                _ => None,
                            })
                            .unwrap_or_else(|| change.id.to_string());
                        ChangeData::Updated {
                            id: entity_id,
                            data,
                            origin,
                        }
                    }
                    Err(e) => {
                        note_parse_failure(
                            &mut parse_failures,
                            &event.relation_name,
                            "Update",
                            change.id,
                            columns.len(),
                            "row omitted from this batch entirely",
                            &e,
                        );
                        continue;
                    }
                },
                DatabaseChangeType::Delete { .. } => match change.parse_record() {
                    Ok(values) => {
                        let mut data = match Self::parse_cdc_row(&values, &columns, &formats) {
                            Ok(data) => data,
                            Err(e) => {
                                note_parse_failure(
                                    &mut parse_failures,
                                    &event.relation_name,
                                    "Delete",
                                    change.id,
                                    columns.len(),
                                    "row omitted from this batch entirely",
                                    &e,
                                );
                                continue;
                            }
                        };
                        data.insert("_rowid".into(), Value::String(change.id.to_string()));
                        row_watch_key = take_watch_key(&mut data);
                        let entity_id = data
                            .get("id")
                            .and_then(|v| match v {
                                Value::String(s) => Some(s.clone()),
                                _ => None,
                            })
                            .unwrap_or_else(|| change.id.to_string());
                        let origin = extract_change_origin_from_data(&data);
                        ChangeData::Deleted {
                            id: entity_id,
                            origin,
                        }
                    }
                    Err(e) => {
                        // The delete still has to go out — withholding it
                        // leaves a deleted row on screen — but keyed by rowid
                        // it matches no widget, so the batch is disclosed as
                        // degraded.
                        note_parse_failure(
                            &mut parse_failures,
                            &event.relation_name,
                            "Delete",
                            change.id,
                            columns.len(),
                            "delete IS in this batch but keyed by rowid, which matches no \
                             widget — the row stays on screen",
                            &e,
                        );
                        ChangeData::Deleted {
                            id: change.id.to_string(),
                            origin: ChangeOrigin::Remote {
                                operation_id: None,
                                trace_id: None,
                            },
                        }
                    }
                },
            };

            raw_changes.push(RowChange {
                relation_name: event.relation_name.clone(),
                change: change_data,
                watch_key: row_watch_key,
            });
        }

        let coalesced_changes = coalesce_row_changes(raw_changes);
        // First-seen order, deduplicated: the batch is attributed to the first
        // writer and linked to the rest. Read after coalescing:
        // a DELETE-then-INSERT update carries the old row's origin on its
        // delete, which names the previous writer, not this one.
        let mut origins: Vec<BatchTraceContext> = Vec::new();
        for change in &coalesced_changes {
            let origin = match &change.change {
                ChangeData::Created { origin, .. }
                | ChangeData::Updated { origin, .. }
                | ChangeData::Deleted { origin, .. }
                | ChangeData::FieldsChanged { origin, .. } => origin,
            };
            if let Some(ctx) = origin.to_batch_trace_context()
                && !origins.contains(&ctx)
            {
                origins.push(ctx);
            }
        }
        let batch = Batch {
            items: coalesced_changes,
        };
        let metadata = BatchMetadata {
            relation_name: event.relation_name.clone(),
            trace_context: origins.first().cloned(),
            linked_contexts: origins.into_iter().skip(1).collect(),
            sync_token: None,
            // Filled in by `set_change_callback` in `new_with_options` after
            // `process_cdc_event` returns — process-wide monotonic counter.
            seq: 0,
            degraded: (!parse_failures.is_empty()).then(|| {
                format!(
                    "{} CDC change record(s) failed to parse; per-change consequence follows: {}",
                    parse_failures.len(),
                    parse_failures.join("; ")
                )
            }),
        };

        BatchWithMetadata {
            inner: batch,
            metadata,
        }
    }

    /// Internal actor loop - runs in spawned task
    async fn run_actor(
        mut rx: mpsc::Receiver<Envelope>,
        (conn, core_conn): (turso::Connection, Arc<turso_core::Connection>),
        cdc_broadcast: broadcast::Sender<BatchWithMetadata<RowChange>>,
        actor_stats: Option<Arc<crate::turso_actor_stats::ActorStats>>,
        matview_stats: Arc<MatviewStats>,
        schema_catalog: Arc<SchemaCatalog>,
        watch: Arc<ActorWatch>,
        idle_view_quiet: std::time::Duration,
    ) {
        tracing::info!("[TursoBackend::Actor] Starting actor loop");

        let started = watch.clock().now();
        let mut state = ActorState::new(matview_stats, schema_catalog, watch.clone(), started);

        // A database that already holds its schema runs no CREATE on this boot
        // — `CREATE TABLE IF NOT EXISTS` is a no-op and the view reconciler
        // skips an unchanged matview outright — so the catalog starts from what
        // the engine already reports. Every later DDL keeps it current.
        Self::resync_whole_catalog(&conn, &state.schema_catalog).await;
        Self::take_over_views(&conn, &mut state).await;

        let mut shutdown = None;
        while let Some(envelope) =
            Self::next_command(&mut rx, &watch, state.drop_due(idle_view_quiet)).await
        {
            let writes = envelope.cmd.writes();
            let stats_meta = actor_stats.as_ref().map(|_| {
                let (variant, sql) = crate::turso_actor_stats::cmd_fingerprint(&envelope.cmd);
                (
                    variant,
                    sql.map(crate::turso_actor_stats::fingerprint_sql),
                    std::time::Instant::now(),
                )
            });

            // Wrap command processing in catch_unwind to prevent panics
            // (e.g., from tracing-subscriber span lifecycle bugs or a poisoned
            // watch) from killing the actor.
            let watch = &watch;
            let processed: std::result::Result<_, Box<dyn std::any::Any + Send>> =
                AssertUnwindSafe(async {
                    let _watching = watch.watching(&envelope);
                    for (view_name, grant) in state.matview_stats.take_overflowed_releases() {
                        let release = DbCommand::ReleaseViewLease {
                            view_name,
                            lease_id: grant.lease_id,
                            generation: grant.generation,
                        };
                        Self::process_on_clean_connection(
                            release,
                            &conn,
                            &core_conn,
                            &mut state,
                            &cdc_broadcast,
                        )
                        .await;
                    }
                    Self::process_on_clean_connection(
                        envelope.cmd,
                        &conn,
                        &core_conn,
                        &mut state,
                        &cdc_broadcast,
                    )
                    .await
                })
                .catch_unwind()
                .await;

            if writes {
                state.last_write = watch.clock().now();
            }

            if let (Some(stats), Some((variant, sql_key, t0))) = (&actor_stats, stats_meta) {
                stats.record_command(variant, sql_key, t0.elapsed());
            }

            match processed {
                Ok(Some(response)) => {
                    shutdown = Some(response);
                    break;
                }
                Ok(None) => {}
                Err(panic_info) => {
                    tracing::error!(
                        "[TursoBackend::Actor] Caught panic during command processing: {}. Actor \
                         continues.",
                        panic_message(&*panic_info)
                    );
                    // An open transaction also silences the CDC callbacks.
                    if !matches!(conn.is_autocommit(), Ok(true)) {
                        // Logged there; a transaction that stays open stops
                        // the later commands.
                        let _ = Self::leave_transaction(&conn, &mut state, "ROLLBACK").await;
                    }
                }
            }
        }

        tracing::info!("[TursoBackend::Actor] Actor loop ended");
        // The engine hands an open of the same file the database that a
        // connection still holds.
        drop((conn, core_conn));
        if let Some(response) = shutdown {
            let _ = response.send(());
        }
    }

    /// The next command of the queue, or the drop of an idle view when one is
    /// due and the queue is empty.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    async fn next_command(
        rx: &mut mpsc::Receiver<Envelope>,
        watch: &ActorWatch,
        drop_due: Option<Mono>,
    ) -> Option<Envelope> {
        let Some(due) = drop_due else {
            return rx.recv().await;
        };
        tokio::select! {
            biased;
            envelope = rx.recv() => envelope,
            () = watch.clock().sleep_until(due) => {
                Some(ActorSender::envelope(DbCommand::DropIdleView))
            }
        }
    }

    /// shortcut: a browser has no timer, so its idle views stay until the page
    /// is closed; drop them when it gets a `Clock` of its own.
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    async fn next_command(
        rx: &mut mpsc::Receiver<Envelope>,
        _watch: &ActorWatch,
        _drop_due: Option<Mono>,
    ) -> Option<Envelope> {
        rx.recv().await
    }

    /// The watch views of earlier sessions have no lease yet, so they are idle.
    async fn take_over_views(conn: &turso::Connection, state: &mut ActorState) {
        let names = match crate::matview_manager::watch_views_on_conn(conn).await {
            Ok(names) => names,
            Err(e) => {
                tracing::error!(
                    "[TursoBackend::Actor] cannot list the watch views of earlier sessions, so \
                     they stay and keep costing every commit: {e}"
                );
                return;
            }
        };
        for name in names {
            state.views.insert(
                name.clone(),
                ViewState::Live {
                    leases: 0,
                    pinned: false,
                    generation: state.generation,
                },
            );
            state
                .available_resources
                .insert(Resource::schema(name.clone()));
            state.sort_idle(&name);
        }
    }

    /// Processes `cmd` when no failed transaction is open. Else tries to end
    /// that transaction first; while this fails, `cmd` gets the error.
    async fn process_on_clean_connection(
        cmd: DbCommand,
        conn: &turso::Connection,
        core_conn: &Arc<turso_core::Connection>,
        state: &mut ActorState,
        cdc_broadcast: &broadcast::Sender<BatchWithMetadata<RowChange>>,
    ) -> Option<oneshot::Sender<()>> {
        let mut cmd = cmd;
        if planted_faults::fault!(
            "holon-turso::commands-in-a-left-open-transaction",
            state.transaction_left_open,
            false
        ) && let Err(e) = Self::leave_transaction(conn, state, "ROLLBACK").await
        {
            cmd = cmd.refuse(&format!("not run: {e}"))?;
            if matches!(
                cmd,
                DbCommand::MarkAvailable { .. } | DbCommand::ReleaseViewLease { .. }
            ) {
                state.held.push_back(cmd);
                return None;
            }
        } else {
            while let Some(held) = state.held.pop_front() {
                Self::process_actor_command(held, conn, core_conn, state, cdc_broadcast).await;
            }
        }
        Self::process_actor_command(cmd, conn, core_conn, state, cdc_broadcast).await
    }

    /// Process a single actor command. A shutdown returns its answer channel:
    /// the actor ends, and answers when its connections are closed.
    async fn process_actor_command(
        cmd: DbCommand,
        conn: &turso::Connection,
        core_conn: &Arc<turso_core::Connection>,
        state: &mut ActorState,
        cdc_broadcast: &broadcast::Sender<BatchWithMetadata<RowChange>>,
    ) -> Option<oneshot::Sender<()>> {
        match cmd {
            DbCommand::Query {
                sql,
                params,
                response,
            } => {
                trace_sql_named("actor_query", &sql, &params);
                let result = match Self::screen_replace_statement(conn, &sql, None).await {
                    Ok(()) => Self::handle_query(conn, &state.schema_catalog, &sql, params).await,
                    Err(e) => Err(e),
                };
                let _ = response.send(result);
            }

            DbCommand::QueryPositional {
                sql,
                params,
                response,
            } => {
                trace_sql_positional("actor_query", &sql, &params);
                let result = match Self::screen_replace_statement(conn, &sql, None).await {
                    Ok(()) => {
                        Self::handle_query_positional(conn, &state.schema_catalog, &sql, params)
                            .await
                    }
                    Err(e) => Err(e),
                };
                let _ = response.send(result);
            }

            DbCommand::Execute {
                sql,
                params,
                response,
            } => {
                trace_sql_positional("actor_exec", &sql, &params);
                let result = match Self::screen_replace_statement(conn, &sql, None).await {
                    Ok(()) => Self::handle_execute(conn, &state.schema_catalog, &sql, params).await,
                    Err(e) => Err(e),
                };
                let _ = response.send(result);
            }

            DbCommand::ExecuteUnscreened {
                sql,
                params,
                response,
            } => {
                trace_sql_positional("actor_exec_unscreened", &sql, &params);
                let result = Self::handle_execute(conn, &state.schema_catalog, &sql, params).await;
                let _ = response.send(result);
            }

            DbCommand::ExecuteDdlUnscreened { sql, response } => {
                let result = Self::handle_ddl(conn, state, &sql).await;
                let _ = response.send(result);
            }

            DbCommand::ExecuteDdl { sql, response } => {
                // Every drop issued from OUTSIDE the actor arrives here — the
                // base-view rebuild cascade, advice synthesis, the MCP sidecar.
                // The actor's own drops are noted where they run.
                let result = match Self::screen_conflict_replace_ddl(&sql) {
                    Ok(()) => match Self::note_view_drop(conn, &state.matview_stats, &sql).await {
                        Ok(()) => Self::handle_ddl(conn, state, &sql).await,
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                };
                if result.is_ok()
                    && let Ok(stmts) = parse_sql(&sql)
                {
                    let provides = extract_created_tables(&stmts);
                    Self::mark_resources_available(&mut state.available_resources, &provides);
                    if !provides.is_empty() {
                        Self::process_pending_ddl(conn, state).await;
                    }
                }
                let _ = response.send(result);
            }

            DbCommand::ExecuteDdlWithDeps {
                sql,
                provides,
                requires,
                priority,
                response,
            } => {
                Self::handle_ddl_with_deps_internal(
                    conn,
                    state,
                    sql,
                    provides,
                    requires,
                    priority,
                    DdlCompletion::Caller(response),
                )
                .await;
            }

            DbCommand::MarkAvailable { resources } => {
                Self::mark_resources_available(&mut state.available_resources, &resources);
                Self::process_pending_ddl(conn, state).await;
            }

            DbCommand::ResourceExists { resource, response } => {
                let exists = state.available_resources.contains(&resource);
                let _ = response.send(exists);
            }

            DbCommand::Transaction {
                statements,
                response,
            } => {
                let mut screened = Ok(());
                for (i, (stmt_sql, _)) in statements.iter().enumerate() {
                    // Screen EVERY statement before ANY of them runs, so one
                    // offender rejects the whole batch rather than letting a
                    // prefix through.
                    if let Err(e) = Self::screen_replace_statement(conn, stmt_sql, Some(i)).await {
                        screened = Err(e);
                        break;
                    }
                }
                let result = match screened {
                    Ok(()) => Self::handle_transaction(conn, state, TxWork::Fixed(statements))
                        .await
                        .map(|end| end.expect("a transaction without `decide` always writes")),
                    Err(e) => Err(e),
                };
                let _ = response.send(result);
            }

            DbCommand::TransactionDecided {
                reads,
                decide,
                max_rounds,
                response,
            } => {
                let work = TxWork::Decided {
                    reads,
                    decide,
                    max_rounds,
                };
                let result = Self::handle_transaction(conn, state, work).await;
                let _ = response.send(result);
            }

            DbCommand::SubscribeCdc { relation, response } => {
                let rx = cdc_broadcast.subscribe();
                let _ = response.send(Ok(rx));
                tracing::debug!(
                    "[TursoBackend::Actor] CDC subscription created for relation: {}",
                    relation
                );
            }

            DbCommand::ListenFromSnapshot {
                snapshot_sql,
                on_event,
                on_snapshot,
                response,
            } => {
                let catalog = state.schema_catalog.clone();
                let result = async {
                    let id = conn
                        .set_change_callback(move |event: &RelationChangeEvent| {
                            on_event(CommitEvent::new(event, &catalog))
                        })
                        .map_err(|e| {
                            StorageError::DatabaseError(format!("register a commit listener: {e}"))
                        })?;
                    let rows = Self::handle_query(
                        conn,
                        &state.schema_catalog,
                        &snapshot_sql,
                        HashMap::new(),
                    )
                    .await?;
                    on_snapshot(rows);
                    Ok(id)
                }
                .await;
                let _ = response.send(result);
            }

            DbCommand::StopListening { id, response } => {
                let result = conn.clear_change_callback(id).map_err(|e| {
                    StorageError::DatabaseError(format!("stop the commit listener {id:?}: {e}"))
                });
                let _ = response.send(result);
            }

            DbCommand::TransitionToReady { response } => {
                // Ready first: parking is legitimate while SchemaInit is open,
                // so the sweep is a no-op until the phase has flipped.
                state.phase = DatabasePhase::Ready;
                Self::sweep_unpromised_pending_ddl(state);
                tracing::info!("[TursoBackend::Actor] Transitioned to Ready phase");
                let _ = response.send(Ok(()));
            }

            DbCommand::GetPhase { response } => {
                let _ = response.send(state.phase);
            }

            DbCommand::RegisterForeignTable {
                name,
                fdw,
                response,
            } => {
                let result = core_conn.register_foreign_table(&name, fdw).map_err(|e| {
                    StorageError::DatabaseError(format!(
                        "Failed to register foreign table '{name}': {e}"
                    ))
                });
                if result.is_ok() {
                    tracing::info!("[TursoBackend::Actor] Registered foreign table '{name}'");
                    // A foreign table is a real dependency target: without this
                    // the availability registry would call it unregistered and
                    // fail every watch over it.
                    Self::mark_resources_available(
                        &mut state.available_resources,
                        &[Resource::schema(name)],
                    );
                    Self::process_pending_ddl(conn, state).await;
                }
                let _ = response.send(result);
            }

            DbCommand::AcquireViewLease {
                view_name,
                select_sql,
                requires,
                response,
            } => {
                Self::handle_view_waiter(
                    conn,
                    state,
                    view_name,
                    select_sql,
                    requires,
                    ViewWaiter::Lease(response),
                )
                .await;
            }

            DbCommand::EnsurePinnedView {
                view_name,
                select_sql,
                requires,
                response,
            } => {
                Self::handle_view_waiter(
                    conn,
                    state,
                    view_name,
                    select_sql,
                    requires,
                    ViewWaiter::Pin(response),
                )
                .await;
            }

            DbCommand::ReleaseViewLease {
                view_name,
                lease_id,
                generation,
            } => {
                Self::handle_release_view_lease(state, &view_name, lease_id, generation);
            }

            DbCommand::DropIdleView => Self::reap_view(conn, state).await,

            DbCommand::ResetWatchViews { response } => {
                let result = Self::handle_reset_watch_views(conn, state).await;
                let _ = response.send(result);
            }

            DbCommand::RebuildWatchView {
                view_name,
                listened,
                cdc_seq,
                response,
            } => {
                let result = Self::handle_rebuild_watch_view(
                    conn,
                    state,
                    cdc_broadcast,
                    &cdc_seq,
                    &view_name,
                    &listened,
                )
                .await;
                let _ = response.send(result);
            }

            #[cfg(any(test, feature = "unguarded-writes"))]
            DbCommand::FailNextEnds {
                commits,
                rollbacks,
                response,
            } => {
                state.fail_ends = FailEnds { commits, rollbacks };
                let _ = response.send(());
            }

            DbCommand::Shutdown { response } => {
                state.phase = DatabasePhase::ShuttingDown;
                tracing::info!("[TursoBackend::Actor] Shutting down");
                return Some(response);
            }
        }
        None
    }

    /// Handle a query command
    /// Run one statement for a caller and note what it did to the schema
    /// before that caller is answered.
    pub(crate) async fn handle_query(
        conn: &turso::Connection,
        catalog: &SchemaCatalog,
        sql: &str,
        params: HashMap<String, Value>,
    ) -> Result<Vec<StorageEntity>> {
        let rows = Self::query_rows(conn, sql, params).await?;
        Self::note_statement(conn, catalog, sql).await;
        Ok(rows)
    }

    /// Read rows without touching the catalog. The actor's own bookkeeping
    /// reads go here, so noting a statement can never recurse into itself.
    pub(crate) async fn query_rows(
        conn: &turso::Connection,
        sql: &str,
        params: HashMap<String, Value>,
    ) -> Result<Vec<StorageEntity>> {
        // Bind named parameters to positional placeholders
        let (sql_with_placeholders, param_values) = bind_parameters(sql, &params)?;

        let mut stmt = conn
            .prepare(&sql_with_placeholders)
            .await
            .map_err(|e| StorageError::DatabaseError(format!("Failed to prepare query: {}", e)))?;

        let results = Self::read_rows(&mut stmt, param_values, sql).await?;

        Ok(results)
    }

    /// Run a prepared statement and read its rows. `sql` names the statement
    /// in errors.
    async fn read_rows(
        stmt: &mut turso::Statement,
        params: Vec<turso::Value>,
        sql: &str,
    ) -> Result<Vec<StorageEntity>> {
        let columns = stmt.columns();
        // Arc<str> once per statement; rows below only Arc::clone
        let col_names: Vec<Arc<str>> = columns.iter().map(|c| Arc::from(c.name())).collect();
        let formats =
            column_formats(&col_names, columns.iter().map(|c| c.decl_type())).map_err(|e| {
                StorageError::QueryError(format!("{e} [query: {}]", redact_sql_for_logs(sql)))
            })?;

        let mut rows = stmt
            .query(params)
            .await
            .map_err(|e| StorageError::QueryError(format!("Failed to execute query: {}", e)))?;

        let mut results = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|e| StorageError::QueryError(format!("Failed to fetch row: {}", e)))?
        {
            let mut entity = StorageEntity::with_capacity(col_names.len());

            for (idx, col_name) in col_names.iter().enumerate() {
                let value = row.get_value(idx).map_err(|e| {
                    StorageError::QueryError(format!("Failed to get column value: {}", e))
                })?;

                let value = turso_value_to_value(value.into()).map_err(|e| {
                    StorageError::QueryError(format!(
                        "{} [query: {}]",
                        e.under(col_name),
                        redact_sql_for_logs(sql)
                    ))
                })?;
                let value = typed_cell(value, formats[idx].as_ref()).map_err(|e| {
                    StorageError::QueryError(format!(
                        "column '{col_name}': {e} [query: {}]",
                        redact_sql_for_logs(sql)
                    ))
                })?;
                entity.insert(Arc::clone(col_name), value);
            }

            normalize_known_json_columns(&mut entity).map_err(|e| {
                StorageError::QueryError(format!("stored property kinds are corrupt: {e}"))
            })?;

            results.push(entity);
        }
        Ok(results)
    }

    /// Handle a query command with positional parameters
    async fn handle_query_positional(
        conn: &turso::Connection,
        catalog: &SchemaCatalog,
        sql: &str,
        params: Vec<turso::Value>,
    ) -> Result<Vec<StorageEntity>> {
        let mut stmt = conn
            .prepare(sql)
            .await
            .map_err(|e| StorageError::DatabaseError(format!("Failed to prepare query: {}", e)))?;

        let results = Self::read_rows(&mut stmt, params, sql).await?;

        Self::note_statement(conn, catalog, sql).await;
        Ok(results)
    }

    /// Handle an execute command
    async fn handle_execute(
        conn: &turso::Connection,
        catalog: &SchemaCatalog,
        sql: &str,
        params: Vec<turso::Value>,
    ) -> Result<u64> {
        let mut stmt = conn.prepare(sql).await.map_err(|e| {
            StorageError::DatabaseError(format!("Failed to prepare statement: {}", e))
        })?;

        let rows_affected = stmt.execute(params).await.map_err(|e| {
            StorageError::DatabaseError(format!("Failed to execute statement: {}", e))
        })?;

        Self::note_statement(conn, catalog, sql).await;
        Ok(rows_affected)
    }

    /// THE screening point. Every statement the actor is about to run passes
    /// through here, whatever DbHandle method submitted it.
    ///
    /// It lives in the actor rather than on the DbHandle methods for one
    /// reason: `query` and `query_positional` are write-capable, and every
    /// production REPLACE in the tree is written through `query()` (the four
    /// navigation call sites in `crates/holon/src/navigation/provider.rs`).
    /// A guard installed on `execute`/`transaction` alone is inert against
    /// exactly the statements it exists to stop.
    ///
    /// Rejects a REPLACE aimed at a rowid-alias table that some materialized
    /// view is built on — see [`reject_replace_into_rowid_matview_base`] for
    /// why that conjunction and no other.
    ///
    /// Cost: the schema lookups run ONLY once `replace_write_target` says the
    /// statement is a REPLACE. No production statement is, so the steady-state
    /// price is one comment strip plus one token scan per statement.
    async fn screen_replace_statement(
        conn: &turso::Connection,
        sql: &str,
        position: Option<usize>,
    ) -> Result<()> {
        let Some(target) = replace_write_target(sql) else {
            return Ok(());
        };

        // `PRAGMA table_info` is the authority on the key shape — the DDL
        // string cannot distinguish the two spellings of a rowid alias.
        let mut pragma = conn
            .prepare(&format!("PRAGMA table_info({target})"))
            .await
            .map_err(|e| {
                StorageError::DatabaseError(format!("guard: PRAGMA table_info({target}): {e}"))
            })?;
        let mut rows = pragma.query(()).await.map_err(|e| {
            StorageError::DatabaseError(format!("guard: PRAGMA table_info({target}): {e}"))
        })?;
        let mut columns: Vec<(String, String, bool)> = Vec::new();
        while let Some(row) = rows.next().await.map_err(|e| {
            StorageError::DatabaseError(format!("guard: reading table_info({target}): {e}"))
        })? {
            let text = |i: usize| match row.get_value(i) {
                Ok(turso::Value::Text(s)) => s,
                _ => String::new(),
            };
            let pk = matches!(row.get_value(5), Ok(turso::Value::Integer(n)) if n != 0);
            columns.push((text(1), text(2), pk));
        }
        // Unknown table (or a virtual/foreign table with no pragma rows): there
        // is nothing to corrupt yet, and refusing would break table creation
        // order. The engine reports a genuinely missing table itself.
        if columns.is_empty() || !is_rowid_alias_from_pragma(&columns) {
            return Ok(());
        }

        let mut views_stmt = conn
            .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'view'")
            .await
            .map_err(|e| StorageError::DatabaseError(format!("guard: listing views: {e}")))?;
        let mut view_rows = views_stmt
            .query(())
            .await
            .map_err(|e| StorageError::DatabaseError(format!("guard: listing views: {e}")))?;
        let mut dependent = Vec::new();
        while let Some(row) = view_rows
            .next()
            .await
            .map_err(|e| StorageError::DatabaseError(format!("guard: reading views: {e}")))?
        {
            let text = |i: usize| match row.get_value(i) {
                Ok(turso::Value::Text(s)) => s,
                _ => String::new(),
            };
            let (name, view_sql) = (text(0), text(1));
            if !view_sql
                .trim_start()
                .to_ascii_uppercase()
                .starts_with("CREATE MATERIALIZED VIEW")
            {
                continue;
            }
            // Token scan rather than a parse: it over-approximates toward
            // REJECTING, the safe direction for a guard.
            if identifier_tokens(&blank_comments_and_string_literals(
                &view_sql,
                QuotedSpans::Identifiers,
            ))
            .iter()
            .any(|t| bare_table_name(t).eq_ignore_ascii_case(&target))
            {
                dependent.push(name);
            }
        }

        if dependent.is_empty() {
            return Ok(());
        }
        Err(reject_replace_into_rowid_matview_base(
            sql, &target, &dependent, position,
        ))
    }

    /// The DDL half of the guard: refuse schema-declared REPLACE semantics.
    ///
    /// Statement screening cannot cover this class — see
    /// [`reject_on_conflict_replace`] — so the clause is refused where it is
    /// declared. Fail-closed: nothing in production declares it (measured), so
    /// the rejection costs nothing today and keeps the trap out of the tree.
    fn screen_conflict_replace_ddl(sql: &str) -> Result<()> {
        if declares_on_conflict_replace(sql) {
            return Err(reject_on_conflict_replace("this DDL", sql));
        }
        Ok(())
    }

    /// Handle a DDL command
    /// Note what one executed statement did to the schema.
    ///
    /// THE catalog funnel: every statement the actor runs passes through one of
    /// its execution primitives, and each calls this before its caller is
    /// answered — so a DDL's effect is in the catalog by the time the submitter
    /// can read it. Keyed on statement kind, not on which `DbHandle` method
    /// submitted it: the agent-facing `create_table` / `drop_table` helpers
    /// send their DDL down the query path.
    async fn note_statement(conn: &turso::Connection, catalog: &SchemaCatalog, sql: &str) {
        if !crate::sql_parser::is_ddl_statement(sql) {
            return;
        }
        match crate::sql_parser::ddl_touched_relations(sql) {
            Some(names) => {
                for name in &names {
                    Self::refresh_relation(conn, catalog, name).await;
                }
            }
            // The statement's footprint cannot be read, so nothing may be
            // assumed to have survived it.
            None => Self::resync_whole_catalog(conn, catalog).await,
        }
    }

    /// Re-derive one relation's columns from the engine.
    ///
    /// `PRAGMA table_info` answers for tables, views and materialized views
    /// alike on this fork, so there is one mechanism and no relation kind it
    /// cannot see. No rows means the engine does not have the relation — which
    /// a name RENAMEd by the statement just executed also reports, because this
    /// build does not resolve the new name until the next statement. The
    /// direction is safe (the relation stays unknown, so nothing is projected
    /// for it) and no production DDL renames a relation.
    async fn refresh_relation(conn: &turso::Connection, catalog: &SchemaCatalog, relation: &str) {
        match Self::columns_of(conn, relation).await {
            Ok(columns) if columns.is_empty() => catalog.forget(relation),
            Ok(columns) => catalog.set_columns(relation, columns),
            Err(e) => {
                catalog.forget(relation);
                tracing::warn!(
                    relation = %relation,
                    "[SchemaCatalog] the engine would not describe this relation, so every \
                     column question about it now answers `no`: {e}"
                );
            }
        }
    }

    /// Re-derive every relation the engine holds, dropping the ones it no
    /// longer has.
    async fn resync_whole_catalog(conn: &turso::Connection, catalog: &SchemaCatalog) {
        let names = match Self::query_rows(
            conn,
            "SELECT name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            HashMap::new(),
        )
        .await
        {
            Ok(rows) => rows
                .iter()
                .filter_map(|row| match row.get("name") {
                    Some(Value::String(name)) => Some(name.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            Err(e) => {
                tracing::error!(
                    "[SchemaCatalog] cannot list sqlite_master; the catalog keeps the schema it \
                     last derived and may now be stale: {e}"
                );
                return;
            }
        };

        let mut fresh = Vec::with_capacity(names.len());
        for name in &names {
            match Self::columns_of(conn, name).await {
                Ok(columns) if columns.is_empty() => {}
                Ok(columns) => fresh.push((name.clone(), columns)),
                Err(e) => tracing::warn!(
                    relation = %name,
                    "[SchemaCatalog] the engine would not describe this relation during a full \
                     resync; it is left out of the catalog: {e}"
                ),
            }
        }
        catalog.replace_all(fresh);
    }

    /// The columns the engine reports for one relation.
    async fn columns_of(conn: &turso::Connection, relation: &str) -> Result<Vec<CatalogColumn>> {
        let bare = crate::sql_parser::normalize_table_name(relation);
        let rows =
            Self::query_rows(conn, &format!("PRAGMA table_info({bare})"), HashMap::new()).await?;
        rows.iter()
            .map(|row| match (row.get("name"), row.get("type")) {
                (Some(Value::String(name)), Some(Value::String(declared_type))) => {
                    Ok(CatalogColumn {
                        name: name.clone(),
                        declared_type: declared_type.clone(),
                    })
                }
                other => Err(StorageError::QueryError(format!(
                    "PRAGMA table_info({bare}) returned a row without a textual name and type: \
                     {other:?}"
                ))),
            })
            .collect()
    }

    /// `&mut` although it only reads: `ActorState` is not `Sync`, so a shared
    /// one over an await makes the actor not `Send`.
    async fn handle_ddl(conn: &turso::Connection, state: &mut ActorState, sql: &str) -> Result<()> {
        trace_sql("actor_ddl", sql);
        // Latency stage (matview/read-path maintenance): a `CREATE MATERIALIZED
        // VIEW watch_view_*` cold-materializes here on page navigation and can
        // take seconds (recursive IVM warm-up). This is the choke point every
        // watch-view maintenance passes through — one greppable line per DDL,
        // so a 12s cold materialization is visible in a log. Greppable via
        // target="holon_latency".
        let t_ddl = std::time::Instant::now();

        // Without a limit: a view over a big table is built for minutes. The
        // actor's watch discloses a statement that runs past its bound.
        state.watch.building(Some(sql));
        let executed = conn.execute(sql, ()).await;
        state.watch.building(None);
        executed.map_err(|e| StorageError::DatabaseError(format!("Failed to execute DDL: {e}")))?;

        tracing::info!(
            target: "holon_latency",
            stage = "matview_ddl",
            view = ddl_target_name(sql),
            ms = t_ddl.elapsed().as_millis() as u64,
            "holon_latency",
        );
        tracing::debug!("[TursoBackend::Actor] DDL completed successfully");
        Self::note_statement(conn, &state.schema_catalog, sql).await;
        state.look_for_idle = true;
        if let Some(name) = dropped_view_name(sql) {
            state.forget_dropped(name);
        }

        // A clock grain ticks while `clock_reader` names a view that reads it;
        // a dropped view must stop that, whoever dropped it.
        if dropped_view_name(sql).is_some()
            && state.schema_catalog.declares_column("clock_reader", "view")
        {
            let prune = "DELETE FROM clock_reader WHERE view NOT IN (SELECT name FROM \
                         sqlite_schema WHERE type = 'view')";
            conn.execute(prune, ()).await.map_err(|e| {
                StorageError::DatabaseError(format!(
                    "prune clock_reader after `{sql}`: {prune}: {e}"
                ))
            })?;
        }

        Ok(())
    }

    /// Runs `end`, the COMMIT or ROLLBACK of a transaction of the actor.
    async fn end_transaction(
        conn: &turso::Connection,
        #[cfg_attr(not(any(test, feature = "unguarded-writes")), allow(unused_variables))]
        state: &mut ActorState,
        end: &'static str,
    ) -> Result<()> {
        #[cfg(any(test, feature = "unguarded-writes"))]
        {
            let left = if end == "COMMIT" {
                &mut state.fail_ends.commits
            } else {
                &mut state.fail_ends.rollbacks
            };
            if *left > 0 {
                *left -= 1;
                return Err(StorageError::DatabaseError(format!("planned: {end}")));
            }
        }
        conn.execute(end, ())
            .await
            .map(|_| ())
            .map_err(|e| StorageError::DatabaseError(e.to_string()))
    }

    /// Ends the open transaction with `end`. When it stays open, or its state
    /// is not known, no later command runs before a new try has ended it.
    async fn leave_transaction(
        conn: &turso::Connection,
        state: &mut ActorState,
        end: &'static str,
    ) -> Result<()> {
        let ended = Self::end_transaction(conn, state, end).await;
        let autocommit = conn.is_autocommit();
        state.transaction_left_open = !matches!(autocommit, Ok(true));
        if !state.transaction_left_open {
            if let Err(e) = ended {
                tracing::warn!("[TursoBackend::Actor] {end}: {e}; no transaction is open");
            }
            return Ok(());
        }
        let error = StorageError::DatabaseError(format!(
            "a failed transaction is still open, {end} gave {ended:?}, autocommit is \
             {autocommit:?}"
        ));
        tracing::error!("[TursoBackend::Actor] {error}");
        Err(error)
    }

    /// Handle a transaction command
    async fn handle_transaction(
        conn: &turso::Connection,
        state: &mut ActorState,
        work: TxWork,
    ) -> Result<Option<u64>> {
        tracing::trace!("[TursoBackend] actor_tx_begin: BEGIN TRANSACTION");
        if let Err(e) = conn.execute("BEGIN TRANSACTION", ()).await {
            if matches!(conn.is_autocommit(), Ok(true)) {
                return Err(StorageError::DatabaseError(format!(
                    "Failed to begin transaction: {}",
                    e
                )));
            }
            tracing::warn!(
                "[TursoBackend::Actor] BEGIN failed with stale transaction, rolling back and \
                 retrying: {}",
                e
            );
            // The planted fault commits late, it loses nothing.
            let end_stale = planted_faults::fault!(
                "holon-turso::answer-before-the-commit",
                "ROLLBACK",
                "COMMIT"
            );
            Self::leave_transaction(conn, state, end_stale).await?;
            conn.execute("BEGIN TRANSACTION", ()).await.map_err(|e| {
                StorageError::DatabaseError(format!(
                    "Failed to begin transaction after rollback: {}",
                    e
                ))
            })?;
        }

        let result = match work {
            TxWork::Fixed(statements) => {
                Self::execute_statements_in_transaction(conn, &state.schema_catalog, statements)
                    .await
                    .map(Some)
            }
            TxWork::Decided {
                reads,
                decide,
                max_rounds,
            } => {
                Self::read_decide_write(conn, &state.schema_catalog, reads, decide, max_rounds)
                    .await
            }
        };

        if !matches!(result, Ok(Some(_))) {
            // The caller gets the first error; a transaction that stays open
            // is logged there and stops the later commands.
            let _ = Self::leave_transaction(conn, state, "ROLLBACK").await;
            return result;
        }

        if planted_faults::fault!("holon-turso::answer-before-the-commit", false, true) {
            return result;
        }

        // Commit transaction
        tracing::trace!("[TursoBackend] actor_tx_commit: COMMIT");
        if let Err(e) = Self::end_transaction(conn, state, "COMMIT").await {
            tracing::error!("[TursoBackend::Actor] Commit failed, rolling back: {}", e);
            let _ = Self::leave_transaction(conn, state, "ROLLBACK").await;
            return Err(StorageError::DatabaseError(format!(
                "Failed to commit transaction: {}",
                e
            )));
        }

        result
    }

    /// The reads, then `decide`, round by round, then its statements; all are
    /// screened like the statements of a `Transaction`.
    async fn read_decide_write(
        conn: &turso::Connection,
        catalog: &SchemaCatalog,
        mut reads: Vec<(String, Vec<turso::Value>)>,
        mut decide: TxDecide,
        max_rounds: usize,
    ) -> Result<Option<u64>> {
        let mut round = 1;
        let statements = loop {
            for (i, (sql, _)) in reads.iter().enumerate() {
                assert_select(sql, i);
                Self::screen_replace_statement(conn, sql, None).await?;
            }
            let mut rows = Vec::with_capacity(reads.len());
            for (i, (sql, params)) in reads.into_iter().enumerate() {
                rows.push(
                    Self::handle_query_positional(conn, catalog, &sql, params)
                        .await
                        .map_err(|e| {
                            StorageError::QueryError(format!(
                                "round {round}: read {i} did not run: {e}"
                            ))
                        })?,
                );
            }
            match decide(rows) {
                TxNext::Nothing => return Ok(None),
                TxNext::Write(statements) => break statements,
                TxNext::Read(_) if round == max_rounds => {
                    return Err(StorageError::QueryError(format!(
                        "a decided transaction asked for more than {max_rounds} rounds of reads"
                    )));
                }
                TxNext::Read(more) => reads = more,
            }
            round += 1;
        };
        for (i, (sql, _)) in statements.iter().enumerate() {
            Self::screen_replace_statement(conn, sql, Some(i)).await?;
        }
        Self::execute_statements_in_transaction(conn, catalog, statements)
            .await
            .map(Some)
    }

    /// Execute statements within a transaction (helper for proper error
    /// handling); returns the total rows they changed.
    async fn execute_statements_in_transaction(
        conn: &turso::Connection,
        catalog: &SchemaCatalog,
        statements: Vec<(String, Vec<turso::Value>)>,
    ) -> Result<u64> {
        let mut changed = 0u64;
        for (i, (sql, params)) in statements.into_iter().enumerate() {
            trace_sql_positional("transaction_stmt", &sql, &params);
            let mut stmt = conn.prepare(&sql).await.map_err(|e| {
                StorageError::DatabaseError(format!("Failed to prepare statement {i}: {e}"))
            })?;

            changed += stmt.execute(params).await.map_err(|e| {
                StorageError::DatabaseError(format!("Failed to execute statement {i}: {e}"))
            })?;

            Self::note_statement(conn, catalog, &sql).await;
        }
        Ok(changed)
    }

    // --- Dependency tracking methods ---

    /// Mark resources as available and log them
    fn mark_resources_available(
        available_resources: &mut HashSet<Resource>,
        resources: &[Resource],
    ) {
        for resource in resources {
            available_resources.insert(resource.clone());
        }
        if !resources.is_empty() {
            tracing::debug!(
                "[TursoBackend::Actor] Marked {} resources as available: {:?}",
                resources.len(),
                resources.iter().map(|r| r.name()).collect::<Vec<_>>()
            );
        }
    }

    /// Check if all required resources are available
    fn can_execute_ddl(available_resources: &HashSet<Resource>, op: &PendingDdl) -> bool {
        op.requires.iter().all(|r| available_resources.contains(r))
    }

    /// Requirements of a not-yet-runnable `op` that nobody will ever satisfy,
    /// or `None` when parking is legitimate.
    ///
    /// Parking is legitimate while `SchemaInit` is open — DI resolves schema
    /// providers in parallel, so a base table can arrive after the matview that
    /// selects from it was submitted. Once `Ready`, registration is closed: the
    /// only outstanding promises are the `provides` of DDL already queued.
    fn unpromised_requirements(state: &ActorState, op: &PendingDdl) -> Option<Vec<String>> {
        if state.phase == DatabasePhase::SchemaInit {
            return None;
        }
        let unpromised: Vec<String> = op
            .requires
            .iter()
            .filter(|r| !state.available_resources.contains(r))
            .filter(|r| {
                !state
                    .pending_ddl
                    .iter()
                    .any(|queued| queued.provides.contains(r))
            })
            .map(|r| r.name().to_string())
            .collect();
        (!unpromised.is_empty()).then_some(unpromised)
    }

    /// Answer `op`'s waiter with `MissingDependencies` instead of letting it
    /// wait out the dependency timeout.
    fn fail_unpromised_ddl(state: &mut ActorState, op: PendingDdl, unpromised: Vec<String>) {
        let sql_preview: String = redact_sql_for_logs(&op.sql);
        tracing::warn!(
            missing = ?unpromised,
            sql = %sql_preview,
            "[TursoBackend::Actor] DDL requires resources no schema provider registers — failing \
             it instead of waiting"
        );
        let err = StorageError::MissingDependencies {
            sql_preview,
            missing: unpromised,
        };
        match op.completion {
            DdlCompletion::Caller(response) => {
                let _ = response.send(Err(err));
            }
            DdlCompletion::ViewCreate { view_name } => {
                Self::fail_view_creation(state, &view_name, err);
            }
        }
    }

    /// Fail every parked op whose requirements nobody will ever satisfy.
    ///
    /// Called once registration has closed. Failing one op can strip the last
    /// promise from another, so this runs to a fixpoint.
    fn sweep_unpromised_pending_ddl(state: &mut ActorState) {
        while let Some(index) = state
            .pending_ddl
            .iter()
            .position(|op| Self::unpromised_requirements(state, op).is_some())
        {
            let op = state.pending_ddl.remove(index).expect("index just found");
            let unpromised =
                Self::unpromised_requirements(state, &op).expect("op selected as unpromised");
            Self::fail_unpromised_ddl(state, op, unpromised);
        }
    }

    /// Handle DDL with dependency tracking
    async fn handle_ddl_with_deps_internal(
        conn: &turso::Connection,
        state: &mut ActorState,
        sql: String,
        provides: Vec<Resource>,
        requires: Vec<Resource>,
        priority: u32,
        completion: DdlCompletion,
    ) {
        let op_id = state.next_op_id();

        let op = PendingDdl {
            id: op_id,
            sql,
            provides,
            requires,
            priority,
            completion,
        };

        // Check if we can execute immediately
        if Self::can_execute_ddl(&state.available_resources, &op) {
            let had_provides = !op.provides.is_empty();
            Self::execute_pending_ddl(conn, state, op).await;
            // Resources this DDL provided may unblock already-queued ops.
            if had_provides {
                Self::process_pending_ddl(conn, state).await;
            }
        } else if let Some(unpromised) = Self::unpromised_requirements(state, &op) {
            Self::fail_unpromised_ddl(state, op, unpromised);
        } else {
            tracing::debug!(
                "[TursoBackend::Actor] DDL op {} queued, waiting for: {:?}",
                op_id,
                op.requires
                    .iter()
                    .filter(|r| !state.available_resources.contains(r))
                    .map(|r| r.name())
                    .collect::<Vec<_>>()
            );
            state.pending_ddl.push_back(op);
        }
    }

    /// Execute a pending DDL operation
    async fn execute_pending_ddl(conn: &turso::Connection, state: &mut ActorState, op: PendingDdl) {
        tracing::debug!("[TursoBackend::Actor] Executing DDL op {}", op.id);

        let PendingDdl {
            sql,
            provides,
            completion,
            ..
        } = op;
        let result = Self::handle_ddl(conn, state, &sql).await;

        if result.is_ok() {
            // Mark provided resources as available
            Self::mark_resources_available(&mut state.available_resources, &provides);
        }

        match completion {
            DdlCompletion::Caller(response) => {
                let _ = response.send(result);
            }
            DdlCompletion::ViewCreate { view_name } => match result {
                Ok(()) => Self::finish_view_creation(state, &view_name),
                Err(e) => Self::fail_view_creation(state, &view_name, e),
            },
        }
    }

    /// Process pending DDL operations that may now be ready
    async fn process_pending_ddl(conn: &turso::Connection, state: &mut ActorState) {
        // Collect ready operations
        let mut ready = Vec::new();
        let mut still_pending = VecDeque::new();

        while let Some(op) = state.pending_ddl.pop_front() {
            if Self::can_execute_ddl(&state.available_resources, &op) {
                ready.push(op);
            } else {
                still_pending.push_back(op);
            }
        }

        state.pending_ddl = still_pending;

        // Sort by priority (highest first)
        ready.sort_by_key(|op| std::cmp::Reverse(op.priority));

        // Execute ready operations
        for op in ready {
            Self::execute_pending_ddl(conn, state, op).await;
            // After each execution, more ops may become ready
            // Recursively process (this is safe since we drain the queue)
        }

        // Recursively check if new ops are now ready
        if state
            .pending_ddl
            .iter()
            .any(|op| Self::can_execute_ddl(&state.available_resources, op))
        {
            Box::pin(Self::process_pending_ddl(conn, state)).await;
        }
    }

    // ========================================================================
    // Matview lease lifecycle
    // ========================================================================

    /// Serve one `AcquireViewLease`/`EnsurePinnedView`: grant against a `Live`
    /// view, park behind an in-flight `CREATE`, or start the `CREATE`.
    async fn handle_view_waiter(
        conn: &turso::Connection,
        state: &mut ActorState,
        view_name: String,
        select_sql: String,
        requires: Vec<Resource>,
        waiter: ViewWaiter,
    ) {
        match state.views.get_mut(&view_name) {
            Some(ViewState::Creating { waiters }) => {
                waiters.push(waiter);
                return;
            }
            Some(ViewState::Live { .. }) => {
                Self::serve_waiters(state, &view_name, vec![waiter]);
                return;
            }
            None => {}
        }

        state.views.insert(
            view_name.clone(),
            ViewState::Creating {
                waiters: vec![waiter],
            },
        );
        state.publish_matview_stats();

        if let Err(e) =
            crate::matview_manager::cleanup_orphaned_dbsp_state_on_conn(conn, &view_name).await
        {
            Self::fail_view_creation(
                state,
                &view_name,
                StorageError::DatabaseError(format!(
                    "matview '{view_name}': could not inspect residual DBSP state before its \
                     CREATE: {e}"
                )),
            );
            return;
        }

        let create_sql =
            format!("CREATE MATERIALIZED VIEW IF NOT EXISTS {view_name} AS {select_sql}");
        let provides = vec![Resource::schema(view_name.clone())];
        Self::handle_ddl_with_deps_internal(
            conn,
            state,
            create_sql,
            provides,
            requires,
            priority::DDL_MATVIEW,
            DdlCompletion::ViewCreate { view_name },
        )
        .await;
    }

    /// The callers parked on a view whose `CREATE` just ended.
    fn take_creating(state: &mut ActorState, view_name: &str) -> Option<Vec<ViewWaiter>> {
        let Some(ViewState::Creating { waiters }) = state.views.remove(view_name) else {
            tracing::error!(
                view = %view_name,
                "[TursoBackend::Actor] matview CREATE completed for a view that is not in the \
                 Creating state — lease bookkeeping bug; its waiters will never be answered"
            );
            return None;
        };
        Some(waiters)
    }

    /// Answer everyone parked on a view whose `CREATE` succeeded.
    fn finish_view_creation(state: &mut ActorState, view_name: &str) {
        let Some(waiters) = Self::take_creating(state, view_name) else {
            return;
        };
        state.matview_stats.note_made();
        state.views.insert(
            view_name.to_string(),
            ViewState::Live {
                leases: 0,
                pinned: false,
                generation: state.generation,
            },
        );
        Self::serve_waiters(state, view_name, waiters);
    }

    /// Answer everyone parked on a view whose `CREATE` failed or never ran.
    fn fail_view_creation(state: &mut ActorState, view_name: &str, error: StorageError) {
        let Some(waiters) = Self::take_creating(state, view_name) else {
            return;
        };
        let message = format!("matview '{view_name}' could not be created: {error}");
        tracing::warn!("[TursoBackend::Actor] {message}");
        // The view that it reads may be idle now.
        state.look_for_idle = true;
        state.publish_matview_stats();
        for waiter in waiters {
            waiter.fail(&error, &message);
        }
    }

    /// Count each waiter on a `Live` view, then answer it. The lease of a
    /// caller that is gone has no other holder, so it ends here.
    fn serve_waiters(state: &mut ActorState, view_name: &str, waiters: Vec<ViewWaiter>) {
        for waiter in waiters {
            let lease_id = state.next_lease_id();
            let Some(ViewState::Live {
                leases,
                pinned,
                generation,
            }) = state.views.get_mut(view_name)
            else {
                unreachable!("matview '{view_name}' is Live while its waiters are served");
            };
            let grant = LeaseGrant {
                lease_id,
                generation: *generation,
            };
            match waiter {
                ViewWaiter::Lease(response) => {
                    *leases += 1;
                    state.publish_matview_stats();
                    if response.send(Ok(grant)).is_err()
                        && let Some(ViewState::Live { leases, .. }) = state.views.get_mut(view_name)
                    {
                        *leases -= 1;
                    }
                }
                ViewWaiter::Pin(response) => {
                    *pinned = true;
                    state.publish_matview_stats();
                    let _ = response.send(Ok(()));
                }
            }
        }
        state.sort_idle(view_name);
        state.publish_matview_stats();
    }

    /// Give back one lease. The view without a lease and without a pin is idle.
    fn handle_release_view_lease(
        state: &mut ActorState,
        view_name: &str,
        lease_id: u64,
        generation: u64,
    ) {
        let current = match state.views.get(view_name) {
            Some(ViewState::Live { generation, .. }) => *generation,
            Some(ViewState::Creating { .. }) | None => state.generation,
        };
        if planted_faults::fault!(
            "holon-turso::a-release-of-an-older-epoch-counts",
            generation != current,
            false
        ) {
            tracing::debug!(
                view = %view_name,
                lease_id,
                grant_generation = generation,
                current_generation = current,
                "[TursoBackend::Actor] discarding a matview lease release from a bygone \
                 generation — its view was already dropped"
            );
            return;
        }

        match state.views.get_mut(view_name) {
            Some(ViewState::Live { leases, .. }) => {
                if *leases == 0 {
                    tracing::error!(
                        view = %view_name,
                        lease_id,
                        "[TursoBackend::Actor] matview lease released twice — lease bookkeeping \
                         bug; ignoring so the count cannot underflow"
                    );
                    return;
                }
                *leases -= 1;
            }
            Some(ViewState::Creating { .. }) => {
                tracing::error!(
                    view = %view_name,
                    lease_id,
                    "[TursoBackend::Actor] matview lease released while its view is still being \
                     created — no grant can exist yet, so this is a lease bookkeeping bug"
                );
                return;
            }
            None => {
                tracing::error!(
                    view = %view_name,
                    lease_id,
                    "[TursoBackend::Actor] matview lease released for a view the actor does not \
                     own — lease bookkeeping bug"
                );
                return;
            }
        }

        state.sort_idle(view_name);
        state.publish_matview_stats();
    }

    /// Note the view `sql` drops, with every view depending on it, before the
    /// drop runs. A no-op for any statement that is not a `DROP VIEW`.
    async fn note_view_drop(
        conn: &turso::Connection,
        matview_stats: &MatviewStats,
        sql: &str,
    ) -> Result<()> {
        let Some(name) = dropped_view_name(sql) else {
            return Ok(());
        };
        let mut closure = crate::matview_manager::dependent_views_on_conn(conn, name)
            .await
            .map_err(|e| {
                StorageError::DatabaseError(format!(
                    "enumerating the views that depend on '{name}' before dropping it: {e}"
                ))
            })?;
        closure.push(name.to_string());
        matview_stats.note_dropped(closure);
        Ok(())
    }

    /// Drop the oldest idle view when more than [`KEPT_IDLE_VIEWS`] are idle. A
    /// view that another one reads is in use, whoever made the reader.
    async fn reap_view(conn: &turso::Connection, state: &mut ActorState) {
        state.look_for_idle = false;
        let mut read = match crate::matview_manager::views_read_by_views_on_conn(conn).await {
            Ok(read) => read,
            Err(e) => {
                tracing::error!(
                    "[TursoBackend::Actor] cannot tell which views others read, so no idle view \
                     is dropped now: {e}"
                );
                return;
            }
        };
        let parked = state.pending_ddl.iter().flat_map(|op| &op.requires);
        read.extend(planted_faults::fault!(
            "holon-turso::a-waiting-view-does-not-hold-the-view-it-reads",
            parked
                .map(|r| r.name().to_ascii_lowercase())
                .collect::<Vec<_>>(),
            Vec::new()
        ));
        if planted_faults::fault!(
            "holon-turso::the-clean-up-drops-a-view-others-read",
            false,
            true
        ) {
            read.clear();
        }
        let idle: Vec<&String> = state
            .idle
            .iter()
            .filter(|name| !read.contains(&name.to_ascii_lowercase()))
            .collect();
        if idle.len() <= KEPT_IDLE_VIEWS {
            return;
        }
        let name = planted_faults::fault!(
            "holon-turso::the-clean-up-drops-the-newest-view",
            idle[0],
            idle[idle.len() - 1]
        )
        .clone();

        state.matview_stats.note_dropped([name.clone()]);
        if let Err(e) = Self::handle_ddl(conn, state, &format!("DROP VIEW IF EXISTS {name}")).await
        {
            tracing::error!(
                view = %name,
                "[TursoBackend::Actor] the database refused to drop an idle view; it stays until \
                 the next start and keeps costing every commit: {e}"
            );
            if !planted_faults::fault!("holon-turso::a-refused-drop-is-tried-again", false, true) {
                state.idle.retain(|idle| *idle != name);
                state.refused.insert(name);
            }
            state.look_for_idle = !planted_faults::fault!(
                "holon-turso::a-refused-drop-ends-the-clean-up",
                false,
                true
            );
            return;
        }
        tracing::debug!(view = %name, "[TursoBackend::Actor] dropped an idle view");
    }

    async fn handle_rebuild_watch_view(
        conn: &turso::Connection,
        state: &mut ActorState,
        cdc_broadcast: &broadcast::Sender<BatchWithMetadata<RowChange>>,
        cdc_seq: &CdcSeq,
        name: &str,
        listened: &ListenedTo,
    ) -> Result<ViewRebuild> {
        let fail = |what: &str, e: &dyn std::fmt::Display| {
            StorageError::DatabaseError(format!("{what}: {e}"))
        };
        let listened_before = listened(name);
        let held = match listened_before {
            Listened::Unlistened => None,
            Listened::Listened { .. } => Some(
                Self::query_rows(conn, &view_rows_sql(name), HashMap::new())
                    .await
                    .map_err(|e| {
                        fail("reading the rows its subscribers hold, before any drop", &e)
                    })?,
            ),
        };

        let held_by = match state.views.get(name) {
            Some(ViewState::Live {
                leases,
                pinned,
                generation,
            }) => Some((*leases, *pinned, *generation)),
            Some(ViewState::Creating { .. }) | None => None,
        };
        let drop_sql = format!("DROP VIEW IF EXISTS {name}");
        Self::note_view_drop(conn, &state.matview_stats, &drop_sql)
            .await
            .map_err(|e| fail("noting its drop", &e))?;
        Self::handle_ddl(conn, state, &drop_sql)
            .await
            .map_err(|e| fail("dropping it", &e))?;
        let rebuilt: Result<ViewRebuild> = async {
            crate::matview_manager::cleanup_orphaned_dbsp_state_on_conn(conn, name)
                .await
                .map_err(|e| fail("checking for DBSP residue after its drop", &e))?;

            // Asked again after the drop is noted: a subscriber that registers
            // later reads the drop log afterwards, so recreates its own view.
            let sql = match (listened(name), listened_before) {
                (Listened::Listened { sql: Some(sql) }, _)
                | (Listened::Unlistened, Listened::Listened { sql: Some(sql) }) => sql,
                (Listened::Unlistened, Listened::Unlistened) => {
                    return Ok(ViewRebuild::Dropped {
                        preloaded: held_by.is_some_and(|(_, pinned, _)| pinned),
                    });
                }
                _ => {
                    return Err(StorageError::DatabaseError(
                        "dropped, but it has live subscribers and no recorded SQL to recreate it \
                         from, so their streams are silent"
                            .into(),
                    ));
                }
            };
            let create_sql = format!(
                "CREATE MATERIALIZED VIEW IF NOT EXISTS {name} AS {}",
                crate::util::strip_order_by(&sql)
            );
            Self::handle_ddl(conn, state, &create_sql)
                .await
                .map_err(|e| {
                    fail(
                        "dropped, then recreating it failed, so its subscribers are silent",
                        &e,
                    )
                })?;
            if let Some((leases, pinned, generation)) = planted_faults::fault!(
                "holon-turso::a-view-made-again-loses-its-leases",
                held_by,
                None
            ) {
                state.views.insert(
                    name.to_string(),
                    ViewState::Live {
                        leases,
                        pinned,
                        generation,
                    },
                );
                state
                    .available_resources
                    .insert(Resource::schema(name.to_string()));
                state.sort_idle(name);
                state.publish_matview_stats();
            }

            let Some(before) = held else {
                return Ok(ViewRebuild::Recreated { sql });
            };
            let after = Self::query_rows(conn, &view_rows_sql(name), HashMap::new())
                .await
                .map_err(|e| {
                    fail(
                        "recreated, but reading it to correct its subscribers failed",
                        &e,
                    )
                })?;
            let items = crate::watch_view_rebuild::resync_changes(name, before, after)
                .map_err(|e| fail("recreated, but its subscribers cannot be corrected", &e))?;
            if !items.is_empty() {
                Self::send_to_view_subscribers(cdc_broadcast, cdc_seq, name, items, None);
            }
            Ok(ViewRebuild::Recreated { sql })
        }
        .await;
        if let Err(e) = &rebuilt
            && matches!(listened(name), Listened::Listened { .. })
        {
            Self::send_to_view_subscribers(
                cdc_broadcast,
                cdc_seq,
                name,
                Vec::new(),
                Some(format!(
                    "rebuild_views dropped the view {name} behind this list and could not \
                     restore it ({e}); the list may be stale and may no longer update"
                )),
            );
        }
        rebuilt
    }

    fn send_to_view_subscribers(
        cdc_broadcast: &broadcast::Sender<BatchWithMetadata<RowChange>>,
        cdc_seq: &CdcSeq,
        view: &str,
        items: Vec<RowChange>,
        degraded: Option<String>,
    ) {
        let seq = cdc_seq.next();
        // No receiver means no subscriber is left to tell.
        let _ = cdc_broadcast.send(BatchWithMetadata {
            inner: Batch { items },
            metadata: BatchMetadata {
                relation_name: view.to_string(),
                trace_context: None,
                linked_contexts: Vec::new(),
                sync_token: None,
                seq,
                degraded,
            },
        });
    }

    /// Drop every `watch_view_%` and start a new lease generation.
    async fn handle_reset_watch_views(
        conn: &turso::Connection,
        state: &mut ActorState,
    ) -> Result<usize> {
        let rows = Self::handle_query(
            conn,
            &state.schema_catalog,
            &format!(
                "SELECT name FROM sqlite_master WHERE type='view' AND name LIKE '{}%' ORDER BY \
                 rowid DESC",
                crate::matview_manager::WATCH_VIEW_PREFIX
            ),
            HashMap::new(),
        )
        .await?;

        let mut dropped = 0usize;
        for row in &rows {
            let Some(Value::String(name)) = row.get("name") else {
                continue;
            };
            let drop_sql = format!("DROP VIEW IF EXISTS {name}");
            Self::note_view_drop(conn, &state.matview_stats, &drop_sql).await?;
            Self::handle_ddl(conn, state, &drop_sql).await?;
            crate::matview_manager::cleanup_orphaned_dbsp_state_on_conn(conn, name)
                .await
                .map_err(|e| {
                    StorageError::DatabaseError(format!(
                        "reset_watch_views: DBSP residue check for '{name}' failed: {e}"
                    ))
                })?;
            state
                .available_resources
                .remove(&Resource::schema(name.clone()));
            dropped += 1;
        }

        // A queued `CREATE` for this epoch would materialize a view nobody can
        // ever be told about, so drop those ops with their views.
        state
            .pending_ddl
            .retain(|op| !matches!(op.completion, DdlCompletion::ViewCreate { .. }));

        // Everything parked belongs to the epoch we are ending; a waiter left
        // hanging would block its caller for the full dependency timeout.
        let ended = std::mem::take(&mut state.views);
        state.idle.clear();
        state.generation += 1;
        state.publish_matview_stats();
        for (name, view_state) in ended {
            if let ViewState::Creating { waiters, .. } = view_state {
                let message =
                    format!("matview '{name}': its CREATE was abandoned by a watch-view reset");
                for waiter in waiters {
                    waiter.fail(&StorageError::DatabaseError(message.clone()), &message);
                }
            }
        }

        if dropped > 0 {
            tracing::info!(
                "[TursoBackend::Actor] reset dropped {dropped} watch views; lease generation is \
                 now {}",
                state.generation
            );
        }
        Ok(dropped)
    }
}

#[async_trait]
impl StorageBackend for TursoBackend {
    async fn create_entity(&self, type_def: &holon_api::TypeDefinition) -> Result<()> {
        let create_sql = type_def.to_create_table_sql();
        self.handle().execute_ddl(&create_sql).await?;

        for index_sql in type_def.to_index_sql() {
            self.handle().execute_ddl(&index_sql).await?;
        }

        Ok(())
    }

    async fn get(&self, entity: &str, id: &str) -> Result<Option<StorageEntity>> {
        let query_str = format!("SELECT * FROM {} WHERE id = $id", entity);
        let mut params = HashMap::new();
        params.insert("id".to_string(), Value::String(id.to_string()));
        let results = self.handle().query(&query_str, params).await?;
        Ok(results.into_iter().next())
    }

    async fn query(&self, entity: &str, filter: Filter) -> Result<Vec<StorageEntity>> {
        let mut params = Vec::new();
        let where_clause = self.build_where_clause(&filter, &mut params)?;
        let query_str = format!("SELECT * FROM {} WHERE {}", entity, where_clause);
        self.handle().query_positional(&query_str, params).await
    }

    async fn insert(&self, schema: &holon_api::TypeDefinition, data: StorageEntity) -> Result<()> {
        let fields: Vec<_> = data.keys().collect();
        let placeholders: Vec<String> = fields
            .iter()
            .map(|f| {
                if schema.field_is_jsonb(f) {
                    "jsonb(?)".to_string()
                } else {
                    "?".to_string()
                }
            })
            .collect();

        let insert_sql = format!(
            "INSERT INTO {} ({}) VALUES ({})",
            schema.name,
            fields
                .iter()
                .map(|f| f.as_ref())
                .collect::<Vec<_>>()
                .join(", "),
            placeholders.join(", ")
        );

        let params: Vec<turso::Value> = data
            .iter()
            .map(|(k, v)| value_to_turso_param(v).map_err(|e| e.under(k)))
            .collect::<std::result::Result<_, _>>()?;

        self.handle().execute(&insert_sql, params).await?;
        Ok(())
    }

    async fn update(
        &self,
        schema: &holon_api::TypeDefinition,
        id: &str,
        data: StorageEntity,
    ) -> Result<()> {
        let filtered_data: Vec<_> = data.iter().filter(|(k, _)| &***k != "id").collect();

        let set_clauses: Vec<String> = filtered_data
            .iter()
            .map(|(k, _)| {
                if schema.field_is_jsonb(k) {
                    format!("{} = jsonb(?)", k)
                } else {
                    format!("{} = ?", k)
                }
            })
            .collect();

        let update_sql = format!(
            "UPDATE {} SET {} WHERE id = ?",
            schema.name,
            set_clauses.join(", ")
        );

        let mut params: Vec<turso::Value> = filtered_data
            .iter()
            .map(|(k, v)| value_to_turso_param(v).map_err(|e| e.under(k)))
            .collect::<std::result::Result<_, _>>()?;
        params.push(turso::Value::Text(id.to_string()));

        self.handle().execute(&update_sql, params).await?;
        Ok(())
    }

    async fn delete(&self, entity: &str, id: &str) -> Result<()> {
        let delete_sql = format!("DELETE FROM {} WHERE id = ?", entity);
        let params = vec![turso::Value::Text(id.to_string())];
        self.handle().execute(&delete_sql, params).await?;
        Ok(())
    }

    async fn get_children(
        &self,
        entity: &str,
        parent_field: &str,
        parent_id: &str,
    ) -> Result<Vec<StorageEntity>> {
        let filter = Filter::Eq(
            parent_field.to_string(),
            Value::String(parent_id.to_string()),
        );
        self.query(entity, filter).await
    }

    async fn get_related(
        &self,
        entity: &str,
        foreign_key: &str,
        related_id: &str,
    ) -> Result<Vec<StorageEntity>> {
        let filter = Filter::Eq(
            foreign_key.to_string(),
            Value::String(related_id.to_string()),
        );
        self.query(entity, filter).await
    }
}

// ============================================================================
// Tests
// ============================================================================

// NOTE: the heavier engine test suites (turso_tests, turso_pbt_tests,
// turso_matview_test, turso_ivm_join_test) live in the `holon` crate's
// `storage` module and exercise this engine through `holon::storage::turso`
// (re-export), because they pull in holon-side proptest fixtures and helpers.

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_poisoned_actor_watch_fails_each_command_and_the_actor_lives_on() {
        let (_backend, handle) = TursoBackend::new_in_memory().await.expect("in-memory db");
        let bus = Arc::new(holon_conditions::ConditionBus::new());
        handle.disclose_stuck_commands_on(bus.clone());
        handle.watch.poison();

        for attempt in 0..3 {
            // A dead actor's queue closes only after the failed command's
            // reply.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let err = handle
                .query("SELECT 1 AS one", HashMap::new())
                .await
                .expect_err("a poisoned watch fails the command");
            assert!(
                !matches!(err, StorageError::ActorGone),
                "attempt {attempt}: the actor died: {err}"
            );
        }
        assert!(
            bus.current().iter().any(|c| matches!(
                c.reason,
                holon_conditions::ConditionKind::DatabaseWatchFailed { .. }
            )),
            "the failing commands are not disclosed: {:#?}",
            bus.current()
        );
    }

    #[test]
    fn test_database_phase_default() {
        let phase = DatabasePhase::default();
        assert_eq!(phase, DatabasePhase::SchemaInit);
    }

    /// Both halves of the guard's predicate, each pinned in BOTH directions so
    /// flipping either one reds this test.
    #[test]
    fn replace_write_target_flags_only_the_replace_conflict_action() {
        for sql in [
            "REPLACE INTO navigation_history (id) VALUES (1)",
            "INSERT OR REPLACE INTO navigation_history (id) VALUES (1)",
            "insert or replace into navigation_history (id) values (1)",
            "INSERT OR REPLACE INTO\"navigation_history\"(id) VALUES (1)",
            "WITH src AS (SELECT 1) INSERT OR REPLACE INTO navigation_history (id) VALUES (1)",
        ] {
            assert!(
                replace_write_target(sql)
                    .is_some_and(|t| t.trim_matches('"') == "navigation_history"),
                "must flag the REPLACE target in: {sql}"
            );
        }

        for sql in [
            // Other conflict actions never delete the old row.
            "INSERT OR IGNORE INTO navigation_history (id) VALUES (1)",
            "INSERT OR ABORT INTO navigation_history (id) VALUES (1)",
            "INSERT OR ROLLBACK INTO navigation_history (id) VALUES (1)",
            // The safe upsert this guard steers callers toward.
            "INSERT INTO navigation_history (id) VALUES (1) ON CONFLICT(id) DO UPDATE SET id = \
             excluded.id",
            "INSERT INTO navigation_history (id) VALUES (1)",
            // `UPDATE OR REPLACE` is an UPDATE, not the INSERT-side REPLACE
            // path.
            "UPDATE OR REPLACE navigation_history SET region = 'main'",
            "DELETE FROM navigation_history WHERE id = 1",
            "SELECT * FROM navigation_history",
        ] {
            assert_eq!(replace_write_target(sql), None, "must not flag: {sql}");
        }
    }

    /// `PRAGMA table_info` rows as `(name, declared_type, is_pk)`.
    fn pragma(rows: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
        rows.iter()
            .map(|(n, t, pk)| (n.to_string(), t.to_string(), *pk))
            .collect()
    }

    #[test]
    fn rowid_alias_detection_covers_both_spellings_sqlite_accepts() {
        // Column-constraint spelling: `id INTEGER PRIMARY KEY`.
        assert!(is_rowid_alias_from_pragma(&pragma(&[
            ("id", "INTEGER", true),
            ("val", "TEXT", false),
        ])));
        // Table-constraint spelling: `id INTEGER, ..., PRIMARY KEY (id)`.
        // Identical pragma output, and it IS a rowid alias — reading the DDL
        // string instead misses this one, which is the unsafe direction.
        assert!(is_rowid_alias_from_pragma(&pragma(&[
            ("val", "TEXT", false),
            ("id", "INTEGER", true),
        ])));
        // Case and padding come from whatever the author typed.
        assert!(is_rowid_alias_from_pragma(&pragma(&[(
            "id",
            " integer ",
            true
        )])));

        // TEXT keys — what every exposed holon table actually uses.
        assert!(!is_rowid_alias_from_pragma(&pragma(&[
            ("region", "TEXT", true),
            ("history_id", "INTEGER", false),
        ])));
        // `INT` is not `INTEGER`; SQLite does not alias the rowid for it.
        assert!(!is_rowid_alias_from_pragma(&pragma(&[("id", "INT", true)])));
        // A composite key never aliases the rowid, even with an INTEGER member.
        assert!(!is_rowid_alias_from_pragma(&pragma(&[
            ("a", "TEXT", true),
            ("b", "INTEGER", true),
        ])));
        // No primary key at all.
        assert!(!is_rowid_alias_from_pragma(&pragma(&[
            ("id", "INTEGER", false),
            ("name", "TEXT", false),
        ])));
    }

    /// Comments must never be tokenized as SQL. A production file opens with a
    /// five-line comment block above its `INSERT OR REPLACE`.
    #[test]
    fn replace_write_target_sees_through_comments_and_schema_qualifiers() {
        for sql in [
            "-- upsert the cursor row\nINSERT OR REPLACE INTO navigation_cursor (region) VALUES \
             ('main')",
            "-- one\n-- two\n-- three\nREPLACE INTO navigation_cursor (region) VALUES ('main')",
            "/* block\n   comment */ INSERT OR REPLACE INTO navigation_cursor (region) VALUES ('m')",
            "INSERT OR REPLACE INTO main.navigation_cursor (region) VALUES ('main')",
            "INSERT OR REPLACE INTO \"main\".\"navigation_cursor\" (region) VALUES ('main')",
            "INSERT OR REPLACE INTO \"navigation_cursor\" (region) VALUES ('main')",
        ] {
            assert_eq!(
                replace_write_target(sql).as_deref(),
                Some("navigation_cursor"),
                "must resolve the real target in: {sql}"
            );
        }

        // A `--` INSIDE a string literal is data, not a comment: blanking it
        // would corrupt the statement and could hide the verb.
        assert_eq!(
            replace_write_target(
                "INSERT OR REPLACE INTO navigation_cursor (region) VALUES ('a -- b')"
            )
            .as_deref(),
            Some("navigation_cursor")
        );
        // A comment must not manufacture a REPLACE that is not there.
        assert_eq!(
            replace_write_target("-- INSERT OR REPLACE INTO t\nSELECT 1"),
            None
        );
    }

    /// A string LITERAL containing `INTO` (or the REPLACE verb) must not aim
    /// the guard at the wrong identifier — or turn it on when there is no
    /// REPLACE at all. Literals are data; only code names the target.
    #[test]
    fn a_string_literal_cannot_misaim_the_target() {
        // The verifier's case: a CTE whose literal carries `INTO` ahead of the
        // real target. Scanning for the first `INTO` finds the one in the
        // literal and reads `decoy` as the table.
        assert_eq!(
            replace_write_target(
                "WITH s AS (SELECT 'INTO decoy' AS c) INSERT OR REPLACE INTO q2 (id) VALUES (1)"
            )
            .as_deref(),
            Some("q2"),
            "a literal containing INTO must not steal the target"
        );
        // Same shape, literal placed inside the VALUES list.
        assert_eq!(
            replace_write_target("INSERT OR REPLACE INTO q3 (id, note) VALUES (1, 'INTO other')")
                .as_deref(),
            Some("q3")
        );
        // A literal carrying the VERB must not manufacture a REPLACE.
        assert_eq!(
            replace_write_target(
                "WITH s AS (SELECT 'INSERT OR REPLACE INTO victim' AS c) SELECT 1"
            ),
            None,
            "a literal containing the verb must not turn the guard on"
        );
        // Escaped quotes inside a literal must not end it early.
        assert_eq!(
            replace_write_target(
                "INSERT OR REPLACE INTO q4 (id, note) VALUES (1, 'it''s INTO decoy')"
            )
            .as_deref(),
            Some("q4")
        );
    }

    /// The PRODUCTION file that D3 showed the first guard was inert on.
    #[test]
    fn the_production_cursor_statements_are_seen_as_replaces() {
        let dir = std::path::PathBuf::from(
            std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time"),
        )
        .join("../holon/sql/navigation");
        for file in ["set_cursor_to_history.sql", "upsert_cursor.sql"] {
            let sql = std::fs::read_to_string(dir.join(file))
                .unwrap_or_else(|e| panic!("read production SQL {file}: {e}"));
            assert_eq!(
                replace_write_target(&sql).as_deref(),
                Some("navigation_cursor"),
                "the guard must see the REPLACE in the production file {file}"
            );
        }
    }

    #[test]
    fn named_params_fingerprint_discriminates_params_and_inlined_values() {
        let sql = "SELECT v FROM t WHERE id = $k";
        let mut a = HashMap::new();
        a.insert("k".to_string(), Value::Integer(1));
        let mut b = HashMap::new();
        b.insert("k".to_string(), Value::Integer(2));
        assert_ne!(
            named_params_fingerprint(sql, &a),
            named_params_fingerprint(sql, &b)
        );
        assert_eq!(
            named_params_fingerprint(sql, &a),
            named_params_fingerprint(sql, &a.clone())
        );
        let none = HashMap::new();
        let x = "SELECT v FROM t WHERE id = 'x'";
        let y = "SELECT v FROM t WHERE id = 'y'";
        assert_eq!(redact_sql_for_logs(x), redact_sql_for_logs(y));
        assert_ne!(
            named_params_fingerprint(x, &none),
            named_params_fingerprint(y, &none),
            "two ids the redacted text blanks alike are two bindings"
        );
        assert_eq!(
            named_params_fingerprint(x, &none),
            named_params_fingerprint(x, &none)
        );
    }

    // Head+tail truncation MERGES: two statements sharing a long prefix and a
    // long suffix but differing only in the middle collapsed into one bucket,
    // and the dedup gate then over-subtracted their combined excess. The
    // identity suffix makes the fingerprint injective in the SQL text, so
    // distinct statements can never share a bucket.
    #[test]
    fn sql_fingerprint_splits_statements_that_share_head_and_tail() {
        let head = format!(
            "WITH RECURSIVE d(id, parent_id, depth) AS ({})",
            "x".repeat(300)
        );
        let tail = format!("{} ORDER BY depth, sort_key", "y".repeat(300));
        let bare = format!("{head} SELECT id, parent_id FROM blocks {tail}");
        let full = format!("{head} SELECT id, parent_id, content, refs FROM blocks {tail}");

        assert_ne!(bare, full);
        assert_ne!(
            sql_fingerprint(&bare),
            sql_fingerprint(&full),
            "statements differing only in the truncated middle must not share a bucket"
        );
        assert_eq!(
            sql_fingerprint(&bare),
            sql_fingerprint(&bare.clone()),
            "the fingerprint is stable for one text"
        );
        assert!(
            sql_fingerprint(&bare).contains("WITH RECURSIVE"),
            "the readable head survives: {}",
            sql_fingerprint(&bare)
        );
    }

    // Same length, same head, same tail — only the middle bytes differ. A
    // length-only discriminator would still merge these.
    #[test]
    fn sql_fingerprint_splits_equal_length_statements() {
        let head = format!("SELECT {}", "a".repeat(300));
        let tail = "z".repeat(300);
        let left = format!("{head} FROM lhs_table_name {tail}");
        let right = format!("{head} FROM rhs_table_name {tail}");
        assert_eq!(left.len(), right.len());
        assert_ne!(sql_fingerprint(&left), sql_fingerprint(&right));
    }

    #[test]
    fn redact_sql_for_logs_erases_every_value_and_keeps_the_code() {
        let redacted = redact_sql_for_logs(
            "-- seed the inbox\nINSERT INTO note (id, body, amount, ratio) VALUES ('n1', \
             'buy 40 litres of milk', 991337, 1.75e-3)",
        );
        for value in [
            "buy", "litres", "milk", "n1", "991337", "1.75e-3", "40", "seed", "inbox",
        ] {
            assert!(
                !redacted.contains(value),
                "{value} survived redaction: {redacted}"
            );
        }
        assert!(
            redacted.contains("INSERT INTO note (id, body, amount, ratio) VALUES"),
            "the code must stay readable: {redacted}"
        );
    }

    #[test]
    fn redaction_keeps_identifiers_that_contain_digits_and_parameter_indices() {
        let redacted =
            redact_sql_for_logs("SELECT b.col2 FROM block_v2 b WHERE b.id = ?1 AND b.rank > $2");
        assert_eq!(
            redacted, "SELECT b.col2 FROM block_v2 b WHERE b.id = ?1 AND b.rank > $2",
            "only numeric LITERALS are values; a digit inside an identifier or a parameter index \
             is code"
        );
    }

    // SQLite reads `"x"` as an identifier only when `x` resolves to one; when
    // it does not, the SAME spelling is a string LITERAL. A log cannot tell the
    // two apart without the schema, so it must keep neither.
    #[test]
    fn redaction_blanks_a_quoted_span_because_sqlite_may_read_it_as_a_value() {
        assert_eq!(
            redact_sql_for_logs("SELECT \"2024\" FROM `t7` WHERE x = 2024"),
            "SELECT \"    \" FROM `  ` WHERE x =     ",
        );
    }

    // An unterminated quote must blank the REST of the statement: the opposite
    // reading — treat the quote as a stray character and carry on — leaves
    // every value behind it in the log, and one unbalanced quote is all a value
    // needs to contain to arrange that.
    #[test]
    fn an_unterminated_quote_blanks_the_rest_of_the_statement() {
        for opener in ['\'', '"', '`'] {
            // No second quote of any kind: one more would CLOSE this span and
            // the text behind it would be code, not a value.
            let redacted = redact_sql_for_logs(&format!(
                "SELECT a FROM t WHERE x = {opener}oops AND amount = 991337"
            ));
            for value in ["oops", "991337"] {
                assert!(
                    !redacted.contains(value),
                    "{value} survived an unterminated {opener}: {redacted}"
                );
            }
            assert!(
                redacted.starts_with("SELECT a FROM t WHERE x = "),
                "the code before the stray quote must stay readable: {redacted}"
            );
        }
    }

    // The identity hash must not become an oracle. It is taken over the blanked
    // text, so two statements differing only in a value of the same width land
    // on one string and a guessed value cannot be confirmed against the hash.
    // The blanks keep the value's WIDTH — that much is disclosed, and is the
    // price of preserving byte offsets for the REPLACE guard.
    #[test]
    fn redaction_is_not_an_oracle_over_the_blanked_value() {
        let stmt = |secret: &str| {
            format!(
                "UPDATE note SET body = '{secret}' WHERE id = 'n1' AND {}",
                "parent_id IS NOT NULL AND ".repeat(30)
            )
        };
        assert_eq!(
            redact_sql_for_logs(&stmt("hunter2")),
            redact_sql_for_logs(&stmt("sesame7")),
        );
    }

    #[test]
    fn positional_params_fingerprint_discriminates_params_and_inlined_values() {
        let sql = "UPDATE t SET v = ?";
        let a = [value_to_turso_param(&Value::Integer(1)).unwrap()];
        let b = [value_to_turso_param(&Value::Integer(2)).unwrap()];
        assert_ne!(
            positional_params_fingerprint(sql, &a),
            positional_params_fingerprint(sql, &b)
        );
        let x = "UPDATE t SET v = 1 WHERE id = 'x'";
        let y = "UPDATE t SET v = 1 WHERE id = 'y'";
        assert_eq!(redact_sql_for_logs(x), redact_sql_for_logs(y));
        assert_ne!(
            positional_params_fingerprint(x, &[]),
            positional_params_fingerprint(y, &[])
        );
    }

    // `$name` binding is injection-adjacent: the name-char predicate decides
    // where a placeholder ends. Underscore must be part of the name (kills the
    // `|| next == '_'` -> `&&` / `== '_'` -> `!= '_'` mutants on both the peek
    // and the inner scan), and a `$` not followed by a name char stays literal.
    #[test]
    fn bind_parameters_treats_underscore_as_name_char() {
        let mut params = HashMap::new();
        params.insert("foo_bar".to_string(), Value::Integer(7));
        let (sql, vals) = bind_parameters("SELECT $foo_bar", &params).expect("bind");
        assert_eq!(sql, "SELECT ?");
        assert_eq!(vals.len(), 1);
    }

    #[test]
    fn bind_parameters_leading_underscore_name() {
        let mut params = HashMap::new();
        params.insert("_priv".to_string(), Value::Integer(1));
        let (sql, _) = bind_parameters("SELECT $_priv", &params).expect("bind");
        assert_eq!(sql, "SELECT ?");
    }

    #[test]
    fn bind_parameters_bare_dollar_is_literal() {
        let (sql, vals) = bind_parameters("cost $ 5", &HashMap::new()).expect("bind");
        assert_eq!(sql, "cost $ 5");
        assert!(vals.is_empty());
    }

    // `:name` is the style an agent (and the MCP `params` map) writes. Leaving
    // it unbound is not inert: SQLite reads the unbound placeholder as NULL, so
    // the query succeeds and returns nothing.
    #[test]
    fn bind_parameters_binds_colon_and_at_styles() {
        for sigil in [':', '@'] {
            let mut params = HashMap::new();
            params.insert("pid".to_string(), Value::String("block:1820f890".into()));
            let (sql, vals) = bind_parameters(
                &format!("SELECT * FROM block WHERE parent_id = {sigil}pid"),
                &params,
            )
            .expect("bind");
            assert_eq!(
                sql, "SELECT * FROM block WHERE parent_id = ?",
                "sigil {sigil}"
            );
            assert!(
                matches!(vals.as_slice(), [turso::Value::Text(t)] if t == "block:1820f890"),
                "sigil {sigil} bound {vals:?}"
            );
        }
    }

    #[test]
    fn bind_parameters_unbound_colon_param_is_an_error_not_an_empty_result() {
        let err = bind_parameters(
            "SELECT * FROM block WHERE parent_id = :pid",
            &HashMap::new(),
        )
        .expect_err("an unbound placeholder must fail loud");
        let msg = format!("{err}");
        assert!(msg.contains("pid"), "error must name the parameter: {msg}");
    }

    // Schemed ids are colon-bearing, so the literal form of the very query the
    // named form failed on must keep working — and bind nothing.
    #[test]
    fn bind_parameters_schemed_id_literal_is_not_a_placeholder() {
        let sql = "SELECT * FROM block WHERE parent_id = 'block:1820f890-aaaa'";
        let (out, vals) = bind_parameters(sql, &HashMap::new()).expect("bind");
        assert_eq!(out, sql);
        assert!(vals.is_empty());
    }

    #[test]
    fn test_parse_json_object_object() {
        let mut obj = HashMap::new();
        obj.insert("key1".to_string(), Value::String("value1".to_string()));
        obj.insert("key2".to_string(), Value::Integer(42));

        let result = parse_json_object(Value::Object(obj.clone()));
        assert!(result.is_some());
        let parsed = result.unwrap();
        assert_eq!(
            parsed.get("key1"),
            Some(&Value::String("value1".to_string()))
        );
        assert_eq!(parsed.get("key2"), Some(&Value::Integer(42)));
    }

    #[test]
    fn test_parse_json_object_json_string() {
        let json_str = r#"{"key1": "value1", "key2": 42}"#;
        let result = parse_json_object(Value::String(json_str.to_string()));
        assert!(result.is_some());
        let parsed = result.unwrap();
        assert_eq!(
            parsed.get("key1"),
            Some(&Value::String("value1".to_string()))
        );
    }

    #[test]
    fn test_parse_json_object_non_json() {
        let result = parse_json_object(Value::String("not json".to_string()));
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_json_object_null() {
        let result = parse_json_object(Value::Null);
        assert!(result.is_none());
    }

    #[test]
    fn test_turso_value_to_value_conversions() {
        assert_eq!(
            turso_value_to_value(turso_core::Value::Null).unwrap(),
            Value::Null
        );
        assert_eq!(
            turso_value_to_value(turso_core::Value::from_i64(42)).unwrap(),
            Value::Integer(42)
        );
        assert_eq!(
            turso_value_to_value(turso_core::Value::from_f64(2.5)).unwrap(),
            Value::Float(2.5)
        );

        // Plain string
        let text_val = turso_value_to_value(turso_core::Value::Text("hello".into())).unwrap();
        assert_eq!(text_val, Value::String("hello".to_string()));

        // User text that merely LOOKS like JSON stays a String — no content
        // sniffing (the CDC path never parsed it, so parsing here made the
        // two paths disagree about the same row).
        let arr_val = turso_value_to_value(turso_core::Value::Text("[1, 2, 3]".into())).unwrap();
        assert_eq!(arr_val, Value::String("[1, 2, 3]".to_string()));
        let obj_val = turso_value_to_value(turso_core::Value::Text("{\"a\": 1}".into())).unwrap();
        assert_eq!(obj_val, Value::String("{\"a\": 1}".to_string()));
    }

    #[test]
    fn a_blob_is_refused_not_read_as_null() {
        let refused =
            turso_value_to_value(turso_core::Value::from_slice(&[0xde, 0xad]).expect("blob"))
                .expect_err("no Value carries a BLOB; reading one as Null loses it silently");
        assert!(
            refused.to_string().contains("BLOB"),
            "the refusal must name the BLOB: {refused}"
        );
    }

    /// Both row-parsing paths must agree: JSON-shaped user TEXT stays a
    /// String, while the known JSON columns (`data`, `properties`) come back
    /// structured. The query-path half of this lives in
    /// `integration_tests::test_json_shaped_text_round_trips_as_string`.
    #[test]
    fn test_cdc_path_keeps_json_shaped_text_as_string() {
        let values = vec![
            turso_core::Value::Text("b1".into()),
            turso_core::Value::Text("[1, 2, 3]".into()),
            turso_core::Value::Text(r#"{"k": "v"}"#.into()),
        ];
        let columns: Vec<Arc<str>> = vec![
            Arc::from("id"),
            Arc::from("content"),
            Arc::from("properties"),
        ];

        let entity =
            TursoBackend::parse_row_values_with_schema(&values, &columns, &[None, None, None])
                .expect("the fixture row carries no property kinds");

        assert_eq!(
            entity.get("content"),
            Some(&Value::String("[1, 2, 3]".to_string()))
        );
        let Some(Value::Object(props)) = entity.get("properties") else {
            panic!(
                "properties must be parsed to an Object, got {:?}",
                entity.get("properties")
            );
        };
        assert_eq!(props.get("k"), Some(&Value::String("v".to_string())));
    }
}

#[cfg(test)]
mod cdc_coalescer_tests {
    use super::*;

    fn make_insert(view: &str, id: &str, value: &str) -> RowChange {
        let mut data = StorageEntity::new();
        data.insert("id".into(), Value::String(id.to_string()));
        data.insert("value".into(), Value::String(value.to_string()));
        data.insert("_rowid".into(), Value::String(id.to_string()));
        RowChange {
            relation_name: view.to_string(),
            change: ChangeData::Created {
                data,
                origin: ChangeOrigin::Remote {
                    operation_id: None,
                    trace_id: None,
                },
            },
            watch_key: None,
        }
    }

    fn make_delete(view: &str, id: &str) -> RowChange {
        RowChange {
            relation_name: view.to_string(),
            change: ChangeData::Deleted {
                id: id.to_string(),
                origin: ChangeOrigin::Remote {
                    operation_id: None,
                    trace_id: None,
                },
            },
            watch_key: None,
        }
    }

    fn make_update(view: &str, id: &str, value: &str) -> RowChange {
        let mut data = StorageEntity::new();
        data.insert("id".into(), Value::String(id.to_string()));
        data.insert("value".into(), Value::String(value.to_string()));
        data.insert("_rowid".into(), Value::String(id.to_string()));
        RowChange {
            relation_name: view.to_string(),
            change: ChangeData::Updated {
                id: id.to_string(),
                data,
                origin: ChangeOrigin::Remote {
                    operation_id: None,
                    trace_id: None,
                },
            },
            watch_key: None,
        }
    }

    #[test]
    fn test_coalesce_delete_insert_becomes_update() {
        let result = coalesce_row_changes(vec![
            make_delete("view1", "id1"),
            make_insert("view1", "id1", "new_value"),
        ]);
        assert_eq!(result.len(), 1);
        match &result[0].change {
            ChangeData::Updated { id, data, .. } => {
                assert_eq!(id, "id1");
                assert_eq!(
                    data.get("value").unwrap(),
                    &Value::String("new_value".to_string())
                );
            }
            _ => panic!("Expected Update, got {:?}", result[0].change),
        }
    }

    #[test]
    fn test_coalesce_standalone_delete_unchanged() {
        let result = coalesce_row_changes(vec![make_delete("view1", "id1")]);
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0].change, ChangeData::Deleted { .. }));
    }

    #[test]
    fn test_coalesce_standalone_insert_unchanged() {
        let result = coalesce_row_changes(vec![make_insert("view1", "id1", "value1")]);
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0].change, ChangeData::Created { .. }));
    }

    #[test]
    fn test_coalesce_update_unchanged() {
        let result = coalesce_row_changes(vec![make_update("view1", "id1", "value1")]);
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0].change, ChangeData::Updated { .. }));
    }

    #[test]
    fn test_coalesce_multiple_different_ids() {
        let result = coalesce_row_changes(vec![
            make_delete("view1", "id1"),
            make_insert("view1", "id1", "new1"),
            make_delete("view1", "id2"),
            make_insert("view1", "id2", "new2"),
        ]);
        assert_eq!(result.len(), 2);
        for change in &result {
            assert!(matches!(change.change, ChangeData::Updated { .. }));
        }
    }

    #[test]
    fn test_coalesce_different_views_not_coalesced() {
        let result = coalesce_row_changes(vec![
            make_delete("view1", "id1"),
            make_insert("view2", "id1", "value1"),
        ]);
        assert_eq!(result.len(), 2);
        assert!(matches!(result[0].change, ChangeData::Deleted { .. }));
        assert!(matches!(result[1].change, ChangeData::Created { .. }));
    }

    #[test]
    fn test_coalesce_insert_delete_different_id() {
        let result = coalesce_row_changes(vec![
            make_delete("view1", "id1"),
            make_insert("view1", "id2", "value"),
        ]);
        assert_eq!(result.len(), 2);
    }

    fn keyed(mut change: RowChange, watch_key: &str) -> RowChange {
        change.watch_key = Some(watch_key.to_string());
        change
    }

    /// One row leaving watch A's subtree and entering watch B's is TWO facts,
    /// one per watch, and a shared view carries both in one batch.
    ///
    /// They collide on `(relation, entity_id)`: the shared parameterized view
    /// is one relation, and the row is one block. Only the routing key tells
    /// them apart, so coalescing that ignores it turns A's "the row left" and
    /// B's "the row arrived" into a single fact — and whichever watch does not
    /// own the survivor is never told.
    #[test]
    fn coalesce_keeps_both_watches_facts_when_a_row_moves_between_their_subtrees() {
        let result = coalesce_row_changes(vec![
            keyed(make_insert("shared", "block:x", "v"), "root:B"),
            keyed(make_delete("shared", "block:x"), "root:A"),
        ]);

        assert_eq!(
            result.len(),
            2,
            "a move between two watches must not cancel out: {result:?}"
        );
        let for_a = result
            .iter()
            .find(|c| c.watch_key.as_deref() == Some("root:A"))
            .expect("watch A must still be told the row left its subtree");
        assert!(
            matches!(for_a.change, ChangeData::Deleted { .. }),
            "watch A's fact is a delete, got {:?}",
            for_a.change
        );
        let for_b = result
            .iter()
            .find(|c| c.watch_key.as_deref() == Some("root:B"))
            .expect("watch B must still be told the row arrived");
        assert!(
            matches!(for_b.change, ChangeData::Created { .. }),
            "watch B's fact is an insert, got {:?}",
            for_b.change
        );
    }

    /// The same move in the other order must not become one `Updated` carrying
    /// the arriving watch's key: that silently drops the leaving watch's
    /// delete, so it keeps rendering a row that is no longer in its subtree.
    #[test]
    fn coalesce_does_not_merge_one_watchs_delete_with_anothers_insert() {
        let result = coalesce_row_changes(vec![
            keyed(make_delete("shared", "block:x"), "root:A"),
            keyed(make_insert("shared", "block:x", "v"), "root:B"),
        ]);

        assert_eq!(
            result.len(),
            2,
            "a delete for one watch and an insert for another are not one update: {result:?}"
        );
        let for_a = result
            .iter()
            .find(|c| c.watch_key.as_deref() == Some("root:A"))
            .expect("watch A must still be told the row left its subtree");
        assert!(
            matches!(for_a.change, ChangeData::Deleted { .. }),
            "watch A's fact is a delete, got {:?}",
            for_a.change
        );
    }

    /// Within ONE watch the delete/insert pair still collapses — the fix is
    /// per-key coalescing, not no coalescing.
    #[test]
    fn coalesce_still_collapses_a_delete_insert_pair_inside_one_watch() {
        let result = coalesce_row_changes(vec![
            keyed(make_delete("shared", "block:x"), "root:A"),
            keyed(make_insert("shared", "block:x", "v"), "root:A"),
        ]);
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0].change, ChangeData::Updated { .. }));
        assert_eq!(result[0].watch_key.as_deref(), Some("root:A"));
    }

    #[test]
    fn test_coalesce_insert_delete_becomes_noop() {
        let result = coalesce_row_changes(vec![
            make_insert("view1", "id1", "value1"),
            make_delete("view1", "id1"),
        ]);
        assert_eq!(result.len(), 0, "INSERT then DELETE should result in no-op");
    }

    #[test]
    fn test_coalesce_insert_delete_insert_becomes_update() {
        let result = coalesce_row_changes(vec![
            make_insert("view1", "id1", "value1"),
            make_delete("view1", "id1"),
            make_insert("view1", "id1", "value2"),
        ]);
        assert_eq!(result.len(), 1);
        match &result[0].change {
            ChangeData::Created { data, .. } => {
                assert_eq!(
                    data.get("value").unwrap(),
                    &Value::String("value2".to_string())
                );
            }
            _ => panic!("Expected Created, got {:?}", result[0].change),
        }
    }

    #[test]
    fn coalesce_handles_split_block_shape() {
        // The actual production shape from a recursive matview UPDATE,
        // post-Turso-fix (290fbb4ff) — surfaces as DELETE-then-INSERT,
        // which `coalesce_row_changes` folds to `Updated` directly.
        let raw = vec![
            make_insert("view1", "child_1_split", "two three"), // new sibling
            make_delete("view1", "child_1"),                    // old      -
            make_insert("view1", "child_1", "one"),             // truncated +
        ];
        let final_changes = coalesce_row_changes(raw);
        assert_eq!(final_changes.len(), 2);
        let kinds: Vec<&'static str> = final_changes
            .iter()
            .map(|c| match &c.change {
                ChangeData::Created { .. } => "Created",
                ChangeData::Updated { .. } => "Updated",
                ChangeData::Deleted { .. } => "Deleted",
                ChangeData::FieldsChanged { .. } => "FieldsChanged",
            })
            .collect();
        assert!(kinds.contains(&"Created"), "expected new sibling Insert");
        assert!(kinds.contains(&"Updated"), "expected truncated row Update");
    }
}

/// Integration tests that require a real database
/// These tests verify the backend's core functionality:
/// - Serialization of concurrent operations
/// - DDL works in all phases
/// - CDC subscriptions work correctly
#[cfg(test)]
mod integration_tests {
    use std::sync::Arc;

    use tempfile::tempdir;
    use tokio::sync::RwLock;

    use super::*;

    /// Helper to create a test backend
    async fn create_test_backend() -> Result<(Arc<RwLock<TursoBackend>>, DbHandle)> {
        let temp_dir = tempdir().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test_actor.db");

        // Open database
        let db = TursoBackend::open_database(&db_path)?;

        // Create CDC broadcast channel
        let (cdc_tx, _) = broadcast::channel(1024);

        // Create backend (which internally spawns the actor)
        let (backend, handle) = TursoBackend::new(db, cdc_tx)?;

        // Keep the temp dir alive
        std::mem::forget(temp_dir);

        Ok((Arc::new(RwLock::new(backend)), handle))
    }

    /// The live defect, end to end: the same filter written as a `:name`
    /// parameter and as an inline literal must select the same rows. Before the
    /// fix the parameterised form returned zero rows and no error, because
    /// `:pid` reached SQLite unbound and compared as NULL.
    #[tokio::test]
    async fn colon_named_parameter_selects_the_same_rows_as_the_literal() {
        let (_backend, handle) = create_test_backend().await.unwrap();
        handle
            .execute_ddl("CREATE TABLE b (id TEXT PRIMARY KEY, parent_id TEXT)")
            .await
            .unwrap();

        const PARENT: &str = "block:1820f890-aaaa-bbbb-cccc-ddddeeeeffff";
        for i in 0..5 {
            handle
                .execute(
                    "INSERT INTO b (id, parent_id) VALUES (?, ?)",
                    vec![
                        turso::Value::Text(format!("block:child-{i}")),
                        turso::Value::Text(PARENT.to_string()),
                    ],
                )
                .await
                .unwrap();
        }
        handle
            .execute(
                "INSERT INTO b (id, parent_id) VALUES (?, ?)",
                vec![
                    turso::Value::Text("block:elsewhere".to_string()),
                    turso::Value::Text("block:other-parent".to_string()),
                ],
            )
            .await
            .unwrap();

        let literal = handle
            .query(
                &format!("SELECT * FROM b WHERE parent_id = '{PARENT}'"),
                HashMap::new(),
            )
            .await
            .expect("literal query");
        assert_eq!(literal.len(), 5, "fixture: the literal form selects 5 rows");

        let mut params = HashMap::new();
        params.insert("pid".to_string(), Value::String(PARENT.to_string()));
        let bound = handle
            .query("SELECT * FROM b WHERE parent_id = :pid", params)
            .await
            .expect("named-parameter query");
        assert_eq!(
            bound.len(),
            literal.len(),
            "`:pid` must select what the literal selects, not silently nothing"
        );

        handle.shutdown().await.unwrap();
    }

    /// SQLite stores a bound NaN REAL as NULL.
    #[tokio::test]
    async fn a_bound_non_finite_float_is_refused_not_stored_as_null() {
        let (_backend, handle) = create_test_backend().await.unwrap();
        handle
            .execute_ddl("CREATE TABLE f (id INTEGER PRIMARY KEY, x REAL)")
            .await
            .unwrap();

        for (i, x) in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY]
            .into_iter()
            .enumerate()
        {
            let outcome = handle
                .execute_values(
                    "INSERT INTO f (id, x) VALUES (?, ?)",
                    vec![Value::Integer(i as i64), Value::Float(x)],
                )
                .await;
            let stored = handle
                .query("SELECT x FROM f", HashMap::new())
                .await
                .unwrap();
            assert!(
                outcome.is_err() && stored.is_empty(),
                "binding {x} must be refused, got {outcome:?} and stored {stored:?}"
            );
            let err = outcome.unwrap_err().to_string();
            assert!(err.contains("'?2' is the non-finite float"), "{err}");
        }

        let mut params = HashMap::new();
        params.insert("x".to_string(), Value::Float(f64::NAN));
        let err = handle
            .query("SELECT 1 WHERE :x IS NULL", params)
            .await
            .expect_err("a NaN filter parameter compares as NULL; it must be refused")
            .to_string();
        assert!(
            err.contains("'x'") && err.contains("non-finite float"),
            "{err}"
        );

        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_filter_value_names_its_field() {
        let (backend, handle) = create_test_backend().await.unwrap();
        handle
            .execute_ddl("CREATE TABLE f (id INTEGER PRIMARY KEY, x REAL)")
            .await
            .unwrap();
        let backend = backend.read().await;

        for filter in [
            Filter::Eq("x".into(), Value::Float(f64::NAN)),
            Filter::In(
                "x".into(),
                vec![Value::Float(1.0), Value::Float(f64::INFINITY)],
            ),
        ] {
            let err = backend
                .query("f", filter)
                .await
                .expect_err("a non-finite filter value must be refused")
                .to_string();
            assert!(err.contains("'x' is the non-finite float"), "{err}");
        }

        handle.shutdown().await.unwrap();
    }

    /// Test that DDL operations work and are properly serialized
    #[tokio::test]
    async fn test_ddl_operations() {
        let (_backend, handle) = create_test_backend().await.unwrap();

        // Create a table
        handle
            .execute_ddl("CREATE TABLE test_ddl (id TEXT PRIMARY KEY, value TEXT)")
            .await
            .expect("DDL should succeed");

        // Create an index
        handle
            .execute_ddl("CREATE INDEX idx_test_ddl_value ON test_ddl(value)")
            .await
            .expect("DDL for index should succeed");

        // Verify table exists by inserting data
        let insert_result = handle
            .execute(
                "INSERT INTO test_ddl (id, value) VALUES (?, ?)",
                vec![
                    turso::Value::Text("id1".to_string()),
                    turso::Value::Text("value1".to_string()),
                ],
            )
            .await;
        assert!(insert_result.is_ok(), "Insert after DDL should succeed");

        // Shutdown
        handle.shutdown().await.unwrap();
    }

    /// Test that DDL is allowed in Ready phase (for dynamic MatView creation)
    #[tokio::test]
    async fn test_ddl_allowed_in_ready_phase() {
        let (_backend, handle) = create_test_backend().await.unwrap();

        // Create initial table
        handle
            .execute_ddl("CREATE TABLE test_ready (id TEXT PRIMARY KEY, value INTEGER)")
            .await
            .unwrap();

        // Transition to Ready phase
        handle.transition_to_ready().await.unwrap();

        // Verify we're in Ready phase
        let phase = handle.get_phase().await.unwrap();
        assert_eq!(phase, DatabasePhase::Ready);

        // DDL should STILL work in Ready phase (for dynamic MatView creation)
        let ddl_result = handle
            .execute_ddl("CREATE TABLE another_table (id TEXT PRIMARY KEY)")
            .await;
        assert!(ddl_result.is_ok(), "DDL should work in Ready phase");

        // Create a view in Ready phase (simulates PRQL block MatView creation)
        let view_result = handle
            .execute_ddl("CREATE VIEW test_view AS SELECT * FROM test_ready WHERE value > 0")
            .await;
        assert!(
            view_result.is_ok(),
            "View creation should work in Ready phase"
        );

        handle.shutdown().await.unwrap();
    }

    /// Test that concurrent queries are serialized (no "database locked"
    /// errors)
    #[tokio::test]
    async fn test_query_serialization() {
        let (_backend, handle) = create_test_backend().await.unwrap();

        // Create table
        handle
            .execute_ddl("CREATE TABLE test_serial (id INTEGER PRIMARY KEY, value INTEGER)")
            .await
            .unwrap();

        // Insert some data
        for i in 0..10 {
            handle
                .execute(
                    "INSERT INTO test_serial (id, value) VALUES (?, ?)",
                    vec![turso::Value::Integer(i), turso::Value::Integer(i * 10)],
                )
                .await
                .unwrap();
        }

        handle.transition_to_ready().await.unwrap();

        // Spawn 100 concurrent queries
        let mut query_handles = Vec::new();
        for _ in 0..100 {
            let h = handle.clone();
            query_handles.push(tokio::spawn(async move {
                h.query("SELECT * FROM test_serial", HashMap::new()).await
            }));
        }

        // All queries should succeed (serialized by actor, no "database
        // locked")
        let mut success_count = 0;
        for query_handle in query_handles {
            match query_handle.await {
                Ok(Ok(results)) => {
                    assert_eq!(results.len(), 10, "Each query should return 10 rows");
                    success_count += 1;
                }
                Ok(Err(e)) => {
                    panic!("Query failed with error: {:?}", e);
                }
                Err(e) => {
                    panic!("Task panicked: {:?}", e);
                }
            }
        }
        assert_eq!(
            success_count, 100,
            "All 100 concurrent queries should succeed"
        );

        handle.shutdown().await.unwrap();
    }

    /// Query path: user TEXT that merely looks like JSON must round-trip as
    /// a String (matching the CDC path), while the known JSON columns
    /// (`properties`; `data` via the UNION rewriter) come back structured.
    #[tokio::test]
    async fn test_json_shaped_text_round_trips_as_string() {
        let (_backend, handle) = create_test_backend().await.unwrap();

        handle
            .execute_ddl(
                "CREATE TABLE sniff_test (id TEXT PRIMARY KEY, content TEXT, properties TEXT)",
            )
            .await
            .unwrap();
        handle
            .execute(
                "INSERT INTO sniff_test (id, content, properties) VALUES (?, ?, ?)",
                vec![
                    turso::Value::Text("b1".into()),
                    turso::Value::Text("[1, 2, 3]".into()),
                    turso::Value::Text(r#"{"k": "v"}"#.into()),
                ],
            )
            .await
            .unwrap();
        handle.transition_to_ready().await.unwrap();

        // Named-params path (handle_query)
        let rows = handle
            .query("SELECT * FROM sniff_test", HashMap::new())
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("content"),
            Some(&Value::String("[1, 2, 3]".to_string())),
            "JSON-shaped user text must stay a String on the query path"
        );
        let Some(Value::Object(props)) = rows[0].get("properties") else {
            panic!(
                "properties must be parsed to an Object on the query path, got {:?}",
                rows[0].get("properties")
            );
        };
        assert_eq!(props.get("k"), Some(&Value::String("v".to_string())));

        // Positional-params path (handle_query_positional)
        let rows = handle
            .query_positional(
                "SELECT * FROM sniff_test WHERE id = ?",
                vec![turso::Value::Text("b1".into())],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("content"),
            Some(&Value::String("[1, 2, 3]".to_string()))
        );
        assert!(matches!(rows[0].get("properties"), Some(Value::Object(_))));

        // json_group_array projection columns stay JSON TEXT (their consumers
        // parse strictly at their own boundary) — same as the CDC path.
        let rows = handle
            .query(
                "SELECT id, COALESCE(json_group_array(content) FILTER (WHERE content IS NOT \
                 NULL), '[]') AS tags FROM sniff_test GROUP BY id",
                HashMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("tags"),
            Some(&Value::String(r#"["[1, 2, 3]"]"#.to_string())),
            "aggregate JSON columns come back as JSON TEXT, not sniffed into Arrays"
        );

        // The UNION rewriter's synthesized `data` column still flattens.
        let rows = handle
            .query(
                r#"SELECT json_object('id', id, 'flat', 7) AS data FROM sniff_test"#,
                HashMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("flat"), Some(&Value::Integer(7)));
        assert_eq!(rows[0].get("id"), Some(&Value::String("b1".to_string())));

        handle.shutdown().await.unwrap();
    }

    /// Test that interleaved DDL and DML operations are serialized correctly
    #[tokio::test]
    async fn test_ddl_dml_interleaved() {
        let (_backend, handle) = create_test_backend().await.unwrap();

        // Create initial table
        handle
            .execute_ddl("CREATE TABLE test_interleave (id TEXT PRIMARY KEY, value TEXT)")
            .await
            .unwrap();

        handle.transition_to_ready().await.unwrap();

        // Spawn interleaved DDL and DML operations
        let mut dml_handles = Vec::new();
        let mut ddl_handles = Vec::new();

        // DML operations (inserts)
        for i in 0..20 {
            let h = handle.clone();
            dml_handles.push(tokio::spawn(async move {
                h.execute(
                    "INSERT INTO test_interleave (id, value) VALUES (?, ?)",
                    vec![
                        turso::Value::Text(format!("id_{}", i)),
                        turso::Value::Text(format!("value_{}", i)),
                    ],
                )
                .await
            }));
        }

        // DDL operations (create views) - simulates PRQL block navigation
        for i in 0..5 {
            let h = handle.clone();
            ddl_handles.push(tokio::spawn(async move {
                h.execute_ddl(&format!(
                    "CREATE VIEW IF NOT EXISTS view_{} AS SELECT * FROM test_interleave WHERE id \
                     LIKE 'id_%'",
                    i
                ))
                .await
            }));
        }

        // All operations should succeed without "Database schema changed"
        // errors
        let mut errors = Vec::new();
        for join_handle in dml_handles {
            match join_handle.await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => errors.push(format!("{:?}", e)),
                Err(e) => errors.push(format!("Task panicked: {:?}", e)),
            }
        }
        for join_handle in ddl_handles {
            match join_handle.await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => errors.push(format!("{:?}", e)),
                Err(e) => errors.push(format!("Task panicked: {:?}", e)),
            }
        }

        assert!(
            errors.is_empty(),
            "No errors expected from interleaved DDL/DML, got: {:?}",
            errors
        );

        handle.shutdown().await.unwrap();
    }

    /// Test phase transitions
    #[tokio::test]
    async fn test_phase_transitions() {
        let (_backend, handle) = create_test_backend().await.unwrap();

        // Initially in SchemaInit phase
        let phase = handle.get_phase().await.unwrap();
        assert_eq!(phase, DatabasePhase::SchemaInit);

        // Transition to Ready
        handle.transition_to_ready().await.unwrap();
        let phase = handle.get_phase().await.unwrap();
        assert_eq!(phase, DatabasePhase::Ready);

        // Shutdown transitions to ShuttingDown (implicitly during shutdown)
        handle.shutdown().await.unwrap();
    }

    /// Test transaction support
    #[tokio::test]
    async fn test_transactions() {
        let (_backend, handle) = create_test_backend().await.unwrap();

        // Create table
        handle
            .execute_ddl("CREATE TABLE test_tx (id INTEGER PRIMARY KEY, value TEXT)")
            .await
            .unwrap();

        // Execute multiple statements in a transaction
        let statements = vec![
            (
                "INSERT INTO test_tx (id, value) VALUES (1, 'first')".to_string(),
                vec![],
            ),
            (
                "INSERT INTO test_tx (id, value) VALUES (2, 'second')".to_string(),
                vec![],
            ),
            (
                "UPDATE test_tx SET value = 'updated' WHERE id = 1".to_string(),
                vec![],
            ),
        ];

        handle.transaction(statements).await.unwrap();

        // Verify transaction results
        let results = handle
            .query("SELECT * FROM test_tx ORDER BY id", HashMap::new())
            .await
            .unwrap();
        assert_eq!(results.len(), 2, "Should have 2 rows after transaction");

        handle.shutdown().await.unwrap();
    }
}

#[cfg(test)]
mod guard_cost_tests {
    use super::*;

    /// The read path must not pay for the guard: a statement with no "replace"
    /// anywhere exits before any allocation.
    ///
    /// Asserted behaviourally, not by wall clock — a timing assertion in the
    /// gate is flaky on a loaded machine. The cost was MEASURED once at 80
    /// ns/statement for a realistic block SELECT (200k iterations, release);
    /// what this test protects is the property that makes it cheap, plus the
    /// correctness the fast path must not trade away.
    #[test]
    fn the_screening_fast_path_is_correct_on_read_and_write_statements() {
        // No "replace" anywhere: the fast path, and by far the common case.
        for sql in [
            "SELECT b.id, b.content FROM widget_row b WHERE b.parent_id = 'w:root'",
            "INSERT INTO widget_row (id) VALUES ('w:a')",
            "UPDATE widget_row SET content = 'x' WHERE id = 'w:a'",
            "DELETE FROM widget_row WHERE id = 'w:a'",
        ] {
            assert_eq!(replace_write_target(sql), None, "must not flag: {sql}");
        }

        // Contains "replace" but is NOT a REPLACE statement — the fast path
        // lets these through to the real parse, which must still say no.
        for sql in [
            "SELECT 'replace me' FROM widget_row",
            "SELECT replace(content, 'a', 'b') FROM widget_row",
            "UPDATE OR REPLACE widget_row SET content = 'x'",
            "-- INSERT OR REPLACE INTO widget_row (id) VALUES (1)\nSELECT 1",
        ] {
            assert_eq!(
                replace_write_target(sql),
                None,
                "the word 'replace' alone must not trip the guard: {sql}"
            );
        }

        // And the real thing still resolves.
        assert_eq!(
            replace_write_target("INSERT OR REPLACE INTO t (id) VALUES (1)").as_deref(),
            Some("t")
        );
    }

    /// `contains_ascii_case_insensitive` is the fast path's gate, so a bug in
    /// it silently disarms the whole guard.
    #[test]
    fn case_insensitive_contains_matches_every_casing() {
        for h in [
            "INSERT OR REPLACE INTO t",
            "insert or replace into t",
            "InSeRt Or RePlAcE iNtO t",
        ] {
            assert!(contains_ascii_case_insensitive(h, "replace"), "{h}");
        }
        assert!(!contains_ascii_case_insensitive(
            "SELECT 1 FROM t",
            "replace"
        ));
        // Needle longer than the haystack must not panic on the window.
        assert!(!contains_ascii_case_insensitive("ab", "replace"));
    }
}
