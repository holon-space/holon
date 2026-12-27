//! In-memory OpenTelemetry span collection for integration tests.
//!
//! The tracing subscriber is global (per-process), initialized once via
//! `SpanCollector::global()`. What it COLLECTS is not global: captured
//! problems (ERROR events + panics), captured WARNINGS, and finished SPANS
//! are routed to the
//! [`TestScope`] that OWNS the emitting thread, so parallel tests in one
//! binary can neither be blamed for each other's failures nor charged for
//! each other's SQL. Each PBT transition calls `reset()` to clear its own
//! scope's problems and spans.
//!
//! Span names come from `#[tracing::instrument]` on SQL operations in
//! `turso.rs`:
//! - `"query"` — SQL SELECT
//! - `"execute"` — SQL INSERT/UPDATE/DELETE
//! - `"execute_ddl"` — DDL statements
//! - `"execute_ddl_with_deps"` — DDL with dependency tracking

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;

use opentelemetry::global;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::SpanData;

/// Handle to the per-[`TestScope`] span and problem windows.
///
/// It carries NO buffer of its own: every read and every `reset` addresses the
/// scope that owns the CALLING thread, so a clone handed to one test's SUT can
/// never reach another test's window.
#[derive(Clone)]
pub struct SpanCollector {
    _private: (),
}

/// A problem captured during a test run that would otherwise be SWALLOWED: an
/// ERROR-level tracing event, or a panic on ANY thread — including spawned
/// background tokio workers, whose panics kill only that task and never fail
/// the test thread (exactly how the advice `No id found` panic hid behind a
/// green deterministic test). Drained per-case by the observability invariant.
#[derive(Clone, Debug)]
pub struct CapturedProblem {
    pub kind: ProblemKind,
    pub target: String,
    pub message: String,
    pub location: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProblemKind {
    ErrorLog,
    Panic,
    /// A WARN-level event — a DISCLOSED degradation, not a failure. Routed to a
    /// separate window ([`SpanCollector::captured_warnings`]) so it is
    /// assertable on demand without ever reddening
    /// `inv-no-observed-errors`, which several legitimate warnings (profile
    /// DEGRADED, stale-home retire refusal) would otherwise break.
    WarnLog,
}

impl std::fmt::Display for CapturedProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.kind {
            ProblemKind::ErrorLog => "ERROR",
            ProblemKind::Panic => "PANIC",
            ProblemKind::WarnLog => "WARN",
        };
        let loc = self.location.as_deref().unwrap_or("?");
        write!(f, "[{kind}] {} ({loc}): {}", self.target, self.message)
    }
}

/// Captured problems, each with the transition it was captured in; the first
/// `judged` a judge has read.
#[derive(Default)]
struct ProblemWindow {
    problems: Vec<(u64, CapturedProblem)>,
    judged: usize,
    /// Counts [`SpanCollector::open_problem_window`]s.
    transition: u64,
}

impl ProblemWindow {
    fn problems(&self) -> Vec<CapturedProblem> {
        self.problems.iter().map(|(_, p)| p.clone()).collect()
    }
}

/// What [`SpanCollector::problems_for_judge`] returns.
pub struct ProblemsForJudge {
    /// Logged in an earlier transition, with that transition's number.
    pub carried: Vec<(u64, CapturedProblem)>,
    pub fresh: Vec<CapturedProblem>,
    /// The transition the read happens in.
    pub transition: u64,
}

/// Shared, resettable sink for captured problems.
type ProblemSink = Arc<Mutex<ProblemWindow>>;

/// Shared, resettable span window — one per [`TestScope`].
type SpanSink = Arc<Mutex<SpanWindow>>;

const SQL_SPAN_NAMES: [&str; 4] = ["query", "execute", "execute_ddl", "execute_ddl_with_deps"];
const HARNESS_PROBE_SPAN: &str = "pbt.harness_probe";

/// Spans that count in the window that ISSUED them. The SQL actor holds a
/// handle on its caller's span until after it answered, so these spans, and
/// the probe above them, can end after the caller opened its next window.
fn counts_when_issued(name: &str) -> bool {
    SQL_SPAN_NAMES.contains(&name) || name == HARNESS_PROBE_SPAN
}

#[derive(Default)]
struct SpanWindow {
    /// Every span that ended in this window, in that order.
    finished: Vec<SpanData>,
    /// Every [`counts_when_issued`] span that began in this window.
    issued: Vec<IssuedSpan>,
}

struct IssuedSpan {
    span: SpanData,
    ended: bool,
}

impl SpanWindow {
    fn clear(&mut self) {
        *self = Self::default();
    }

    /// The spans this window is charged for. One that still runs lasts until
    /// now.
    fn charged(&self) -> Vec<SpanData> {
        let now = std::time::SystemTime::now();
        let finished = self
            .finished
            .iter()
            .filter(|s| !counts_when_issued(&s.name))
            .cloned();
        let issued = self.issued.iter().map(|issued| {
            let mut span = issued.span.clone();
            if !issued.ended {
                span.end_time = now;
            }
            span
        });
        finished.chain(issued).collect()
    }
}

/// The window each running [`counts_when_issued`] span was issued in.
static RUNNING_ISSUED: std::sync::LazyLock<Mutex<HashMap<opentelemetry::trace::SpanId, SpanSink>>> =
    std::sync::LazyLock::new(Mutex::default);

/// A `tracing` layer that routes every ERROR- and WARN-level EVENT to the scope
/// owning the emitting thread. Events (not spans) are what `tracing::error!(…)`
/// emits; the OTel layer only captures spans, so a bare `error!` would
/// otherwise be invisible to assertions.
///
/// ERROR lands in the problem window (fails `inv-no-observed-errors`); WARN
/// lands in a separate warning window that is only read when a test asks — the
/// "falls back VISIBLY" tier of the error philosophy is observable, not fatal.
struct ProblemCaptureLayer;

#[derive(Default)]
struct MessageVisitor {
    message: String,
    extra: Vec<String>,
}

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.extra.push(format!("{}={value:?}", field.name()));
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ProblemCaptureLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let kind = match *event.metadata().level() {
            tracing::Level::ERROR => ProblemKind::ErrorLog,
            tracing::Level::WARN => ProblemKind::WarnLog,
            _ => return,
        };
        let mut v = MessageVisitor::default();
        event.record(&mut v);
        let meta = event.metadata();
        let message = if v.message.is_empty() {
            v.extra.join(" ")
        } else if v.extra.is_empty() {
            v.message
        } else {
            format!("{} ({})", v.message, v.extra.join(" "))
        };
        let location = match (meta.file(), meta.line()) {
            (Some(file), Some(line)) => Some(format!("{file}:{line}")),
            _ => None,
        };
        route_problem(CapturedProblem {
            kind,
            target: meta.target().to_string(),
            message,
            location,
        });
    }
}

static GLOBAL_COLLECTOR: OnceLock<SpanCollector> = OnceLock::new();

/// Identifies one test case's observability window. Allocated by
/// [`begin_test_scope`], carried by the owning driver thread and by every
/// worker thread that scope registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TestScope(u64);

/// How a thread relates to a scope, which decides where its problems go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThreadRole {
    /// The proptest/libtest thread running the harness. A panic on THIS thread
    /// is never "swallowed" — it unwinds straight into the test runner and
    /// fails the run loudly — so the panic hook must NOT capture it. Capturing
    /// it created a feedback loop during proptest shrinking: the harness's own
    /// divergence `assert!` panic (which Debug-embeds the failing invariant
    /// messages) was recorded, the next shrink iteration's
    /// `inv-no-observed-errors` embedded it (re-escaped) in a NEW divergence
    /// panic, and the message doubled every iteration — gigabytes of
    /// backslashes, runaway RSS, and a full disk (2026-07-11).
    Driver(TestScope),
    /// A background thread owned by a scope (tokio runtime workers, registered
    /// via [`attach_scope_to_runtime`]). Its panics and ERROR logs ARE
    /// swallowed by task isolation, so they are captured — into the OWNING
    /// scope's sink, never into a concurrently-running test's.
    Worker(TestScope),
}

#[derive(Default)]
struct ScopeRegistry {
    next_id: u64,
    sinks: HashMap<TestScope, ProblemSink>,
    /// WARN-level events, kept apart from `sinks` so reading one window can
    /// never be mistaken for reading the other.
    warns: HashMap<TestScope, ProblemSink>,
    spans: HashMap<TestScope, SpanSink>,
    threads: HashMap<std::thread::ThreadId, ThreadRole>,
}

impl ScopeRegistry {
    /// The window a problem of `kind` belongs in.
    fn window(&self, kind: ProblemKind) -> &HashMap<TestScope, ProblemSink> {
        match kind {
            ProblemKind::WarnLog => &self.warns,
            ProblemKind::ErrorLog | ProblemKind::Panic => &self.sinks,
        }
    }
}

static SCOPES: Mutex<Option<ScopeRegistry>> = Mutex::new(None);

/// Bumped on every change to the thread→scope map. [`route_span`] runs once per
/// finished span (tens of thousands per transition), so it caches its sink in a
/// thread-local and revalidates against this counter instead of taking the
/// registry lock each time.
static REGISTRY_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Finished spans that no scope could be charged for — see [`route_span`].
/// Reported by [`unattributed_span_count`] so under-measurement is disclosed
/// rather than silently shrinking a budget window.
static UNATTRIBUTED_SPANS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn with_registry<R>(f: impl FnOnce(&mut ScopeRegistry) -> R) -> R {
    let mut guard = SCOPES.lock().expect("SCOPES lock poisoned");
    f(guard.get_or_insert_with(ScopeRegistry::default))
}

/// Invalidate every thread's [`route_span`] sink cache.
fn bump_registry_generation() {
    REGISTRY_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Open a fresh observability scope owned by the calling thread, retiring any
/// scope this thread owned before (per-case isolation). The calling thread
/// becomes the scope's [`ThreadRole::Driver`]. Call at case init, BEFORE
/// building the SUT runtime, so [`attach_scope_to_runtime`] can bind its
/// workers to this scope.
pub fn begin_test_scope() -> TestScope {
    let me = std::thread::current().id();
    with_registry(|reg| {
        if let Some(ThreadRole::Driver(old)) = reg.threads.get(&me).copied() {
            reg.sinks.remove(&old);
            reg.warns.remove(&old);
            reg.spans.remove(&old);
            reg.threads.retain(|_, role| {
                !matches!(role, ThreadRole::Driver(s) | ThreadRole::Worker(s) if *s == old)
            });
        }
        reg.next_id += 1;
        let scope = TestScope(reg.next_id);
        reg.sinks.insert(scope, ProblemSink::default());
        reg.warns.insert(scope, ProblemSink::default());
        reg.spans.insert(scope, SpanSink::default());
        reg.threads.insert(me, ThreadRole::Driver(scope));
        bump_registry_generation();
        scope
    })
}

/// Open a scope on the calling thread unless it already owns one. Harness
/// entry points that may or may not sit under [`begin_test_scope`] (the
/// per-case metrics owner is constructed from several harnesses) use this so a
/// case always has a window, without retiring the scope — and with it the
/// registered runtime workers — of a harness that already opened one.
pub fn ensure_test_scope() -> TestScope {
    let me = std::thread::current().id();
    let existing = with_registry(|reg| reg.threads.get(&me).copied());
    match existing {
        Some(ThreadRole::Driver(scope) | ThreadRole::Worker(scope)) => scope,
        None => begin_test_scope(),
    }
}

/// The scope owning the calling thread, or `None` when it owns none. The
/// tolerant read: routing and the bridge-thread hook both have a defined
/// answer for an unowned thread, unlike [`current_scope`].
fn current_scope_opt() -> Option<TestScope> {
    let me = std::thread::current().id();
    with_registry(|reg| reg.threads.get(&me).copied()).map(|role| match role {
        ThreadRole::Driver(scope) | ThreadRole::Worker(scope) => scope,
    })
}

/// Teach `holon-frontend`'s bridge threads — fresh OS threads that exist only
/// to `block_on` outside a runtime and are joined immediately — to run under
/// their SPAWNER's scope. Without this every span such a bridge emits (the
/// whole `watch_query` compile+query subtree) belongs to no scope and silently
/// shrinks the window that actually drove it.
#[cfg(feature = "test-infra")]
fn install_bridge_thread_adoption() {
    holon_api::bridge_thread::install_bridge_thread_hook(
        holon_api::bridge_thread::BridgeThreadHook {
            current: || current_scope_opt().map(|TestScope(id)| id),
            enter: |id| register_worker_thread(TestScope(id)),
            leave: unregister_worker_thread,
        },
    );
}

/// No frontend in this build, so no bridge threads to adopt.
#[cfg(not(feature = "test-infra"))]
fn install_bridge_thread_adoption() {}

/// The scope owning the calling thread. Panics when the thread has none —
/// reading or resetting an observability window that was never opened is a
/// harness wiring bug, not a recoverable condition.
fn current_scope() -> TestScope {
    let me = std::thread::current().id();
    let role = with_registry(|reg| reg.threads.get(&me).copied());
    match role {
        Some(ThreadRole::Driver(scope) | ThreadRole::Worker(scope)) => scope,
        None => panic!(
            "thread {:?} ({}) has no test scope — call test_tracing::begin_test_scope() at case \
             init before reading or resetting captured problems",
            me,
            std::thread::current().name().unwrap_or("<unnamed>"),
        ),
    }
}

/// Bind every thread the runtime starts to `scope`, so a panic or `error!` on a
/// tokio worker is attributed to the test that owns the runtime. This is what
/// keeps CROSS-THREAD capture alive under a thread-keyed sink.
pub fn attach_scope_to_runtime(builder: &mut tokio::runtime::Builder, scope: TestScope) {
    builder.on_thread_start(move || register_worker_thread(scope));
    builder.on_thread_stop(unregister_worker_thread);
}

/// Register the calling thread as a background worker of `scope`.
pub fn register_worker_thread(scope: TestScope) {
    let me = std::thread::current().id();
    with_registry(|reg| reg.threads.insert(me, ThreadRole::Worker(scope)));
    bump_registry_generation();
}

/// Drop the calling thread's worker registration (thread ids are recycled by
/// the OS, so a stale entry would misattribute a later thread's problems).
pub fn unregister_worker_thread() {
    let me = std::thread::current().id();
    with_registry(|reg| reg.threads.remove(&me));
    bump_registry_generation();
}

/// Route a captured problem to the scope that owns the emitting thread —
/// driver and worker alike (an `error!` on the driver thread is still a
/// swallowed problem; only PANICS are loud there, and the panic hook filters
/// those out before calling this).
///
/// A thread owned by NO scope cannot be attributed; it is routed to the sole
/// active scope when there is exactly one (unambiguous), and otherwise reported
/// on stderr — disclosed, never silent, and never blamed on a bystander test.
///
/// Only an unattributable PROBLEM gets that stderr line. An unattributable WARN
/// is already on stderr verbatim from the fmt layer, and calling a disclosed
/// degradation a "problem" in the one place a human reads it contradicts the
/// ERROR-reds/WARN-observable split this module encodes.
fn unattributed_disclosure(
    problem: &CapturedProblem,
    active_scopes: usize,
    thread_name: &str,
) -> Option<String> {
    if problem.kind == ProblemKind::WarnLog {
        return None;
    }
    Some(format!(
        "[test_tracing] UNATTRIBUTED PROBLEM on thread {thread_name} — {active_scopes} test \
         scopes active, cannot blame one: {problem}"
    ))
}

fn route_problem(problem: CapturedProblem) {
    let me = std::thread::current().id();
    let kind = problem.kind;
    let sink = with_registry(|reg| match reg.threads.get(&me).copied() {
        Some(ThreadRole::Driver(scope) | ThreadRole::Worker(scope)) => Some(
            reg.window(kind)
                .get(&scope)
                .expect("owning scope's sink must exist while the thread is registered")
                .clone(),
        ),
        None => {
            if reg.window(kind).len() == 1 {
                reg.window(kind).values().next().cloned()
            } else {
                if let Some(line) = unattributed_disclosure(
                    &problem,
                    reg.window(kind).len(),
                    std::thread::current().name().unwrap_or("<unnamed>"),
                ) {
                    eprintln!("{line}");
                }
                None
            }
        }
    });
    if let Some(sink) = sink {
        let mut window = sink.lock().expect("problem sink lock poisoned");
        let transition = window.transition;
        window.problems.push((transition, problem));
    }
}

/// The sink of `scope`. The scope must still be open — a retired scope's
/// handle is a use-after-free of the observability window.
fn scope_sink(scope: TestScope) -> ProblemSink {
    with_registry(|reg| {
        reg.sinks
            .get(&scope)
            .unwrap_or_else(|| panic!("{scope:?} has been retired; no sink to read"))
            .clone()
    })
}

/// The WARN window of `scope`. Same use-after-free contract as [`scope_sink`].
fn scope_warns(scope: TestScope) -> ProblemSink {
    with_registry(|reg| {
        reg.warns
            .get(&scope)
            .unwrap_or_else(|| panic!("{scope:?} has been retired; no warning window to read"))
            .clone()
    })
}

/// The span window of `scope`. Same use-after-free contract as [`scope_sink`].
fn scope_spans(scope: TestScope) -> SpanSink {
    with_registry(|reg| {
        reg.spans
            .get(&scope)
            .unwrap_or_else(|| panic!("{scope:?} has been retired; no span window to read"))
            .clone()
    })
}

/// The span window the CALLING thread's spans belong in, or `None` when no
/// scope can be charged. Resolved exactly like [`route_problem`]: the owning
/// scope, else the sole open scope when there is one (unambiguous), else
/// nobody — a bystander test must never be charged for another's SQL.
fn resolve_span_sink() -> Option<SpanSink> {
    let me = std::thread::current().id();
    with_registry(|reg| match reg.threads.get(&me).copied() {
        Some(ThreadRole::Driver(scope) | ThreadRole::Worker(scope)) => Some(
            reg.spans
                .get(&scope)
                .expect("owning scope's span window must exist while the thread is registered")
                .clone(),
        ),
        None if reg.spans.len() == 1 => reg.spans.values().next().cloned(),
        None => None,
    })
}

thread_local! {
    /// `(generation, sink)` — see [`REGISTRY_GENERATION`].
    static SPAN_SINK_CACHE: RefCell<Option<(u64, Option<SpanSink>)>> = const { RefCell::new(None) };
}

fn span_sink() -> Option<SpanSink> {
    let generation = REGISTRY_GENERATION.load(std::sync::atomic::Ordering::Acquire);
    SPAN_SINK_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        match &*cache {
            Some((cached_gen, sink)) if *cached_gen == generation => sink.clone(),
            _ => {
                let sink = resolve_span_sink();
                *cache = Some((generation, sink.clone()));
                sink
            }
        }
    })
}

/// File a span that begins into the window of the scope owning the issuing
/// thread. Spans that belong to nobody are counted, not charged.
fn route_issued_span(span: SpanData) {
    let Some(sink) = span_sink() else {
        UNATTRIBUTED_SPANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return;
    };
    RUNNING_ISSUED
        .lock()
        .expect("running issued spans poisoned")
        .insert(span.span_context.span_id(), sink.clone());
    sink.lock()
        .expect("span window lock poisoned")
        .issued
        .push(IssuedSpan { span, ended: false });
}

/// File a finished span into the window of the scope owning the emitting
/// thread, and complete it in the window that issued it unless that window
/// was reset since. Spans that belong to nobody are counted, not charged.
fn route_span(span: SpanData) {
    let id = span.span_context.span_id();
    let issued_in = RUNNING_ISSUED
        .lock()
        .expect("running issued spans poisoned")
        .remove(&id);
    if let Some(window) = issued_in {
        let mut window = window.lock().expect("span window lock poisoned");
        let issued = window
            .issued
            .iter_mut()
            .rev()
            .find(|issued| issued.span.span_context.span_id() == id);
        if let Some(issued) = issued {
            *issued = IssuedSpan {
                span: span.clone(),
                ended: true,
            };
        }
    }
    match span_sink() {
        Some(sink) => sink
            .lock()
            .expect("span window lock poisoned")
            .finished
            .push(span),
        // An issued span was counted when it began.
        None if counts_when_issued(&span.name) => {}
        None => {
            UNATTRIBUTED_SPANS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Span names of the per-case timing tree of the hand-authored replay.
pub const CASE_SPAN_NAMES: [&str; 4] = ["hand_authored_case", "boot", "body", "check"];

/// Woken when a span of their name ends, for [`SpanCollector::wait_for_spans`].
static SPAN_WAITERS: Mutex<Vec<(&'static str, std::sync::Arc<tokio::sync::Notify>)>> =
    Mutex::new(Vec::new());

/// Every finished [`CASE_SPAN_NAMES`] span of the process, kept outside the
/// scope windows because the SUT resets those between transitions.
static CASE_SPANS: Mutex<Vec<SpanData>> = Mutex::new(Vec::new());

/// The spans of [`CASE_SPAN_NAMES`] finished so far in this process.
pub fn case_spans() -> Vec<SpanData> {
    CASE_SPANS.lock().expect("case span log poisoned").clone()
}

/// Spans this process could attribute to no test scope, cumulative. Non-zero
/// means some window measured LESS than the work it drove — disclosed by the
/// budget report so an under-measurement is never silent.
pub fn unattributed_span_count() -> usize {
    UNATTRIBUTED_SPANS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Routes every finished span to its owning [`TestScope`]'s window.
///
/// A [`SpanProcessor`](opentelemetry_sdk::trace::SpanProcessor) rather than a
/// [`SpanExporter`](opentelemetry_sdk::trace::SpanExporter): `on_end` is the
/// last hook the SDK still runs ON THE THREAD THAT ENDED THE SPAN, which is
/// what makes thread-keyed attribution possible at all.
#[derive(Debug)]
struct ScopeRoutingProcessor;

impl opentelemetry_sdk::trace::SpanProcessor for ScopeRoutingProcessor {
    /// Stamps every span a periodic task's pass — or a [`HarnessProbe`] —
    /// opened, so a window can leave it out of what it charges to its own work.
    fn on_start(&self, span: &mut opentelemetry_sdk::trace::Span, cx: &opentelemetry::Context) {
        use opentelemetry::trace::Span as _;
        if let Some(holon_api::periodic::PeriodicTask(task)) =
            cx.get::<holon_api::periodic::PeriodicTask>()
        {
            span.set_attribute(opentelemetry::KeyValue::new(
                holon_api::periodic::PERIODIC_TASK_ATTR,
                *task,
            ));
        }
        if let Some(HarnessProbe(probe)) = cx.get::<HarnessProbe>() {
            span.set_attribute(opentelemetry::KeyValue::new(HARNESS_PROBE_ATTR, *probe));
        }
        if let Some(issued) = span.exported_data().filter(|s| counts_when_issued(&s.name)) {
            route_issued_span(issued);
        }
    }

    fn on_end(&self, mut span: SpanData) {
        EndOrder::stamp(&mut span);
        if CASE_SPAN_NAMES.contains(&span.name.as_ref()) {
            CASE_SPANS
                .lock()
                .expect("case span log poisoned")
                .push(span.clone());
        }
        let ended = span.name.clone();
        route_span(span);
        for (name, notify) in SPAN_WAITERS.lock().expect("span waiters poisoned").iter() {
            if *name == ended.as_ref() {
                notify.notify_waiters();
            }
        }
    }

    fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _: Duration) -> opentelemetry_sdk::error::OTelSdkResult {
        Ok(())
    }
}

fn is_driver_thread() -> bool {
    let me = std::thread::current().id();
    with_registry(|reg| matches!(reg.threads.get(&me), Some(ThreadRole::Driver(_))))
}

/// Holds the `tracing-chrome` flush guard for the lifetime of the
/// process. Dropping it flushes the trace file. We park it in a static
/// so it lives until process exit — `_log_guard`-style stack guards
/// don't survive across `SpanCollector::global()`'s `OnceLock`.
///
/// `FlushGuard` isn't `Sync` (its inner `Cell<Option<JoinHandle>>`
/// blocks it), so we wrap it in a `Mutex` to make the static safe to
/// share. We never lock the mutex after init — the guard exists only
/// to be dropped at process exit.
#[cfg(feature = "chrome-trace")]
static CHROME_TRACE_GUARD: OnceLock<std::sync::Mutex<Option<tracing_chrome::FlushGuard>>> =
    OnceLock::new();

/// Flush the chrome trace file. Call before `std::process::exit` —
/// `OnceLock`-stored guards aren't dropped at process exit and the
/// chrome trace JSON is left truncated (no closing `]`).
///
/// No-op when the `chrome-trace` feature is disabled or no trace has
/// been started.
pub fn flush_chrome_trace() {
    #[cfg(feature = "chrome-trace")]
    if let Some(slot) = CHROME_TRACE_GUARD.get() {
        if let Ok(mut guard) = slot.lock() {
            if let Some(flush_guard) = guard.take() {
                drop(flush_guard);
                eprintln!("[test_tracing] Chrome trace flushed");
            }
        }
    }
}

impl SpanCollector {
    /// Get the global SpanCollector, initializing the tracing subscriber on
    /// first call.
    ///
    /// Uses `OnceLock` because proptest runs many cases sequentially in one
    /// process and `set_global_default` can only be called once.
    pub fn global() -> &'static SpanCollector {
        GLOBAL_COLLECTOR.get_or_init(|| {
            // Record panics from EVERY thread — including spawned background
            // tokio workers, whose panics kill only that task and never fail
            // the test thread (exactly how the advice `No id found` panic hid
            // behind a green test) — into the OWNING test scope's sink so
            // `inv-no-observed-errors` fails on a swallowed panic, and only for
            // the test that owns the thread. Then flush the chrome trace (the
            // intentionally-panicking PBT thread would otherwise leave it
            // truncated) and chain the previous hook.
            {
                let prev_hook = std::panic::take_hook();
                std::panic::set_hook(Box::new(move |info| {
                    // Driver-thread panics unwind into the test runner and fail
                    // the run loudly — not swallowed, not captured (see
                    // `ThreadRole::Driver`; capturing them recursed during
                    // shrinking).
                    if is_driver_thread() {
                        flush_chrome_trace();
                        prev_hook(info);
                        return;
                    }
                    let message = info
                        .payload()
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| info.payload().downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "<non-string panic payload>".to_string());
                    let location = info
                        .location()
                        .map(|l| format!("{}:{}", l.file(), l.line()));
                    let target = std::thread::current()
                        .name()
                        .unwrap_or("<unnamed>")
                        .to_string();
                    route_problem(CapturedProblem {
                        kind: ProblemKind::Panic,
                        target,
                        message,
                        location,
                    });
                    flush_chrome_trace();
                    prev_hook(info);
                }));
            }

            install_bridge_thread_adoption();

            let collector = SpanCollector { _private: () };

            let provider = SdkTracerProvider::builder()
                .with_span_processor(ScopeRoutingProcessor)
                .build();
            global::set_tracer_provider(provider);

            use tracing_subscriber::EnvFilter;
            use tracing_subscriber::Layer as _;
            use tracing_subscriber::layer::SubscriberExt;
            use tracing_subscriber::util::SubscriberInitExt;

            // PERF (2026-06-10): the OTel layer used to record EVERY span at
            // EVERY level (no filter). The render interpreter's recursive
            // DEBUG-level `interpret` span is emitted 100k+ times per run
            // (~93% of all spans) and is consumed by no invariant or budget —
            // recording it via the synchronous in-memory exporter dominated
            // wall time (filtering it cut per-transition `apply` 34–69% and
            // even sped up unrelated SQL 6× by relieving CPU/mutex pressure).
            //
            // Default `info` keeps every span the invariants/budgets read
            // (SQL `query`/`execute`/`execute_ddl`, `pbt.*`,
            // `queryable_cache.*` are all INFO) and drops the DEBUG render-tree
            // noise. Override with `HOLON_OTEL_FILTER` (any `EnvFilter` syntax)
            // to record the hot-path spans back, e.g. `HOLON_OTEL_FILTER=trace`
            // for a full chrome-trace render investigation.
            let otel_filter = EnvFilter::new(
                std::env::var("HOLON_OTEL_FILTER").unwrap_or_else(|_| "info".into()),
            );
            let otel_layer =
                tracing_opentelemetry::OpenTelemetryLayer::new(global::tracer("holon-pbt"))
                    .with_filter(otel_filter);

            // WARN-and-above filter: still below the OTel layer's `info`, so it
            // does NOT raise the registry's global max-level and cannot
            // resurrect the hot DEBUG `interpret`-span cost the OTel filter
            // above deliberately drops.
            let problem_capture =
                ProblemCaptureLayer.with_filter(tracing_subscriber::filter::LevelFilter::WARN);

            let registry = tracing_subscriber::registry()
                .with(otel_layer)
                .with(problem_capture)
                .with(
                    // STDERR, never stdout: a `harness = false` test binary's
                    // stdout carries libtest's machine-readable list protocol,
                    // and nextest aborts the whole run when a log line lands in
                    // it. nextest captures stderr per test, so nothing is lost.
                    tracing_subscriber::fmt::layer()
                        .with_writer(std::io::stderr)
                        .with_filter(
                            EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
                        ),
                );

            // Reseed-attribution observer (Inc 0). Pinned to the
            // `holon_latency` target only (via `Targets`). This DOES raise the
            // registry's `max_level_hint` to DEBUG; what keeps the hot DEBUG
            // render-tree spans out of this layer is per-layer interest caching
            // — the `Targets` filter reports interest for `holon_latency`
            // callsites ONLY, so every other DEBUG callsite is disabled for
            // this layer (same mechanism as `error_capture` above).
            #[cfg(feature = "pbt")]
            let registry = registry.with(
                crate::pbt::composed::reseed_observer::ReseedObserverLayer.with_filter(
                    tracing_subscriber::filter::Targets::new()
                        .with_target("holon_latency", tracing::Level::DEBUG),
                ),
            );

            // Latency-SLO probe: the `stage="e2e"` stream the gate rungs score.
            // Same `holon_latency` pin as the reseed observer above, and inert
            // (one atomic load per event) until a rung arms it.
            #[cfg(feature = "pbt")]
            let registry = registry.with(
                crate::pbt::composed::slo_probe::SloProbeLayer.with_filter(
                    tracing_subscriber::filter::Targets::new()
                        .with_target("holon_latency", tracing::Level::DEBUG),
                ),
            );

            #[cfg(feature = "pbt")]
            let registry = registry.with(
                crate::pbt::composed::boot_phases::BootPhaseLayer
                    .with_filter(tracing_subscriber::filter::LevelFilter::INFO),
            );

            // tokio-console async-wait profiler. `spawn()` starts the gRPC
            // aggregator on its own background thread+runtime (no ambient
            // runtime required) so the `tokio-console` TUI can attach. Only
            // collects task busy/idle data when the binary is built with
            // `RUSTFLAGS="--cfg tokio_unstable"` (and tokio's `tracing`
            // feature, pulled in by the `tokio-console` cargo feature).
            // Bind address overridable via `TOKIO_CONSOLE_BIND`.
            #[cfg(feature = "tokio-console")]
            let registry = registry.with(
                console_subscriber::ConsoleLayer::builder()
                    .with_default_env()
                    .spawn(),
            );

            #[cfg(feature = "chrome-trace")]
            {
                let file_path = std::env::var("CHROME_TRACE_FILE").unwrap_or_else(|_| {
                    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
                    format!("trace-{ts}.json")
                });
                // Recording every TRACE-level span produces an
                // unusably large file (>200 MB / 30 s) and slows the
                // app enough to miss its 120 s window-ready deadline.
                // Default to a curated filter that captures spans
                // relevant for click-to-render latency: PBT
                // transitions (info), GPUI render/reconcile (debug),
                // UiWatcher fan-out (debug), Turso queries (debug).
                // Anything else stays at WARN. Override with
                // `CHROME_TRACE_FILTER` (any `EnvFilter` syntax).
                let filter_spec = std::env::var("CHROME_TRACE_FILTER").unwrap_or_else(|_| {
                    [
                        "warn",
                        "holon=info",
                        "holon::api=debug",
                        "holon_frontend=debug",
                        "holon_gpui=debug",
                        "holon_integration_tests=info",
                        // The INFO `holon_latency` stage events are per-batch,
                        // not spans — hundreds of zero-width trace entries.
                        "holon_latency=warn",
                    ]
                    .join(",")
                });
                let chrome_filter = EnvFilter::new(&filter_spec);
                let (chrome_layer, chrome_guard) = tracing_chrome::ChromeLayerBuilder::new()
                    .file(file_path.clone())
                    .include_args(true)
                    .include_locations(false)
                    .trace_style(tracing_chrome::TraceStyle::Async)
                    .build();
                CHROME_TRACE_GUARD
                    .set(std::sync::Mutex::new(Some(chrome_guard)))
                    .map_err(|_| ())
                    .expect("CHROME_TRACE_GUARD must only be set once");
                eprintln!(
                    "[test_tracing] Recording Chrome trace to {file_path} (filter={filter_spec})"
                );
                CloseCalls(registry.with(chrome_layer.with_filter(chrome_filter))).init();
            }

            #[cfg(not(feature = "chrome-trace"))]
            CloseCalls(registry).init();

            collector
        })
    }

    /// Clear the CALLING THREAD's scope's spans and captured problems, read
    /// or not. A concurrently-running test's window is untouched.
    pub fn reset(&self) {
        let scope = current_scope();
        scope_spans(scope)
            .lock()
            .expect("span window lock poisoned")
            .clear();
        *scope_sink(scope)
            .lock()
            .expect("problem sink lock poisoned") = ProblemWindow::default();
        *scope_warns(scope)
            .lock()
            .expect("warning window lock poisoned") = ProblemWindow::default();
    }

    /// Starts the next transition's problem window, before any of its work (a
    /// reboot's shutdown included): the problems no
    /// [`Self::problems_for_judge`] read yet stay, so work that logs after its
    /// transition was judged is judged with a later one.
    pub fn open_problem_window(&self) {
        let sink = scope_sink(current_scope());
        let mut sink = sink.lock().expect("problem sink lock poisoned");
        let judged = std::mem::take(&mut sink.judged);
        sink.problems.drain(..judged);
        sink.transition += 1;
    }

    /// [`Self::reset`] of the span and warning windows for the start of a
    /// transition; the problem window is [`Self::open_problem_window`]'s.
    pub fn reset_transition(&self) {
        let scope = current_scope();
        scope_spans(scope)
            .lock()
            .expect("span window lock poisoned")
            .clear();
        *scope_warns(scope)
            .lock()
            .expect("warning window lock poisoned") = ProblemWindow::default();
    }

    /// Problems (ERROR-level tracing events + panics on this scope's threads)
    /// captured since the last [`SpanCollector::reset`], for the scope owning
    /// the calling thread. Read by the observability invariant so a SWALLOWED
    /// error/panic fails the run — the run that owns it, and no other.
    pub fn captured_problems(&self) -> Vec<CapturedProblem> {
        scope_sink(current_scope())
            .lock()
            .expect("problem sink lock poisoned")
            .problems()
    }

    /// [`Self::captured_problems`], read by a judge: the next
    /// [`Self::open_problem_window`] drops what this returns, and only that.
    pub fn problems_for_judge(&self) -> ProblemsForJudge {
        let sink = scope_sink(current_scope());
        let mut sink = sink.lock().expect("problem sink lock poisoned");
        sink.judged = sink.problems.len();
        let (carried, fresh): (Vec<_>, Vec<_>) = sink
            .problems
            .iter()
            .cloned()
            .partition(|(transition, _)| *transition < sink.transition);
        ProblemsForJudge {
            carried,
            fresh: fresh.into_iter().map(|(_, p)| p).collect(),
            transition: sink.transition,
        }
    }

    /// Remove the one captured panic whose payload is `message`: a panic the
    /// test raised on purpose and whose disclosure it asserts elsewhere.
    pub fn take_injected_panic(&self, message: &str) {
        let sink = scope_sink(current_scope());
        let mut sink = sink.lock().expect("problem sink lock poisoned");
        let matching: Vec<usize> = (0..sink.problems.len())
            .filter(|&i| {
                let p = &sink.problems[i].1;
                p.kind == ProblemKind::Panic && p.message == message
            })
            .collect();
        let [at] = matching[..] else {
            panic!(
                "expected exactly one captured panic {message:?}, found {}; problems: {:?}",
                matching.len(),
                sink.problems
            )
        };
        sink.problems.remove(at);
        if at < sink.judged {
            sink.judged -= 1;
        }
    }

    /// Count of problems captured since the last [`SpanCollector::reset`].
    pub fn problem_count(&self) -> usize {
        self.captured_problems().len()
    }

    /// WARN-level events captured since the last [`SpanCollector::reset`], for
    /// the scope owning the calling thread.
    ///
    /// Deliberately NOT read by `inv-no-observed-errors`: a WARN is the
    /// DISCLOSED-degradation tier of the error philosophy (profile DEGRADED,
    /// stale-home retire refusal), so it must be assertable without being
    /// fatal. A test that requires a degradation to be announced asserts a
    /// warning is HERE; a test that requires a clean path asserts a specific
    /// warning is ABSENT.
    pub fn captured_warnings(&self) -> Vec<CapturedProblem> {
        scope_warns(current_scope())
            .lock()
            .expect("warning window lock poisoned")
            .problems()
    }

    /// All spans the CALLING THREAD's scope collected since its last reset.
    pub fn finished_spans(&self) -> Vec<SpanData> {
        scope_spans(current_scope())
            .lock()
            .expect("span window lock poisoned")
            .finished
            .clone()
    }

    fn charged_spans(&self) -> Vec<SpanData> {
        scope_spans(current_scope())
            .lock()
            .expect("span window lock poisoned")
            .charged()
    }

    pub fn count_spans(&self, name: &str) -> usize {
        self.finished_spans()
            .iter()
            .filter(|s| s.name.as_ref() == name)
            .count()
    }

    /// Wait until the calling thread's scope holds `n` finished spans named
    /// `name`; it wakes on each such span's end, never on a clock.
    pub async fn wait_for_spans(&self, name: &'static str, n: usize) {
        let notify = std::sync::Arc::new(tokio::sync::Notify::new());
        SPAN_WAITERS
            .lock()
            .expect("span waiters poisoned")
            .push((name, notify.clone()));
        loop {
            let ended = notify.notified();
            if self.count_spans(name) >= n {
                break;
            }
            ended.await;
        }
        SPAN_WAITERS
            .lock()
            .expect("span waiters poisoned")
            .retain(|(_, waiter)| !std::sync::Arc::ptr_eq(waiter, &notify));
    }

    /// Get spans matching a name, sorted by start time.
    pub fn spans_named(&self, name: &str) -> Vec<SpanData> {
        let mut spans: Vec<_> = self
            .finished_spans()
            .into_iter()
            .filter(|s| s.name.as_ref() == name)
            .collect();
        spans.sort_by_key(|s| s.start_time);
        spans
    }

    /// Every `(entity, op)` the production dispatcher was asked to execute
    /// since the last [`SpanCollector::reset`], read off the
    /// `dispatcher.execute_operation` span every dispatch path opens.
    ///
    /// The span is opened BEFORE routing, so a refused or failing operation
    /// counts as fired: the net must describe what the system attempts, not
    /// only what succeeded.
    ///
    /// The entity is the one that ROUTED where the dispatcher recorded it — a
    /// caller may name a view and let the `id` param's scheme decide the real
    /// provider — falling back to the declared name for a dispatch that
    /// errored out before routing settled.
    pub fn dispatched_operations(&self) -> std::collections::BTreeSet<(String, String)> {
        self.dispatched_operations_since(std::time::SystemTime::UNIX_EPOCH)
    }

    /// [`Self::dispatched_operations`] restricted to dispatches that started
    /// at or after `opened`, whatever the window still holds from before it.
    pub fn dispatched_operations_since(
        &self,
        opened: std::time::SystemTime,
    ) -> std::collections::BTreeSet<(String, String)> {
        self.spans_named("dispatcher.execute_operation")
            .iter()
            .filter(|span| span.start_time >= opened)
            .filter_map(|span| {
                let entity = span_attr(span, "operation.resolved_entity")
                    .or_else(|| span_attr(span, "operation.entity"))?;
                Some((entity, span_attr(span, "operation.name")?))
            })
            .collect()
    }

    /// Maximum duration of any span matching the given name.
    /// Returns `Duration::ZERO` if no matching spans.
    pub fn max_duration_of(&self, name: &str) -> Duration {
        self.spans_named(name)
            .iter()
            .map(span_duration)
            .max()
            .unwrap_or(Duration::ZERO)
    }

    /// Structured snapshot of all collected spans for assertion + persistence.
    /// A SQL statement counts in the window that issued it, whenever it ends.
    ///
    /// Spans a periodic task's pass emitted are left out of every count: the
    /// window did not cause them (see [`holon_api::periodic`]). So are the
    /// spans of a [`harness_probe`]: the window did not cause those either —
    /// the harness opened them to watch it.
    pub fn snapshot(&self) -> TransitionMetrics {
        let (periodic, driven): (Vec<SpanData>, Vec<SpanData>) = self
            .charged_spans()
            .into_iter()
            .partition(|s| span_attr(s, holon_api::periodic::PERIODIC_TASK_ATTR).is_some());
        let (harness_probes, spans): (Vec<SpanData>, Vec<SpanData>) = driven
            .into_iter()
            .partition(|s| span_attr(s, HARNESS_PROBE_ATTR).is_some());

        let sql_read_count = spans.iter().filter(|s| s.name.as_ref() == "query").count();
        let is_hash_stamp = |s: &&SpanData| {
            sql_attr(s).is_some_and(|sql| sql.starts_with(holon_filesystem::RECORD_FILE_HASH_SQL))
        };
        // The `execute` span records the statement with its literals erased.
        let integration_status_sql = holon_turso::turso::redact_sql_for_logs(
            holon_app::integration_projection::SET_INTEGRATION_STATUS_SQL,
        );
        let is_integration_status =
            |s: &&SpanData| sql_attr(s).is_some_and(|sql| sql == integration_status_sql);
        let by_id = span_index(&spans);
        let writes = spans
            .iter()
            .filter(|s| s.name.as_ref() == "execute")
            .filter(|s| !is_hash_stamp(s) && !is_integration_status(s))
            .map(|s| SqlWrite {
                sql: sql_attr(s).expect("every `execute` span records its `sql` field"),
                origin: origin_chain(s, &by_id),
            })
            .collect();
        let hash_stamp_write_count = spans
            .iter()
            .filter(|s| s.name.as_ref() == "execute")
            .filter(is_hash_stamp)
            .count();
        let integration_status_write_count = spans
            .iter()
            .filter(|s| s.name.as_ref() == "execute")
            .filter(is_integration_status)
            .count();
        let sql_ddl_count = spans
            .iter()
            .filter(|s| {
                s.name.as_ref() == "execute_ddl" || s.name.as_ref() == "execute_ddl_with_deps"
            })
            .count();

        let sql_spans = spans
            .iter()
            .filter(|s| SQL_SPAN_NAMES.contains(&s.name.as_ref()));

        let max_query_duration = sql_spans
            .clone()
            .map(span_duration)
            .max()
            .unwrap_or(Duration::ZERO);

        let total_query_duration: Duration = sql_spans.clone().map(span_duration).sum();

        // Duplicate SQL detection: count identical SQL texts fired multiple
        // times. The `sql` attribute is set by turso.rs
        // #[tracing::instrument(fields(sql = ...))].
        let duplicate_sql = find_duplicate_sql(&spans, &SQL_SPAN_NAMES);
        // Reads only — the budget gate subtracts redundant *read* re-executions
        // from `sql_read_count`, so it must not see write/DDL duplicates.
        let duplicate_reads = find_duplicate_sql(&spans, &["query"]);

        // ── Render metrics ───────────────────────────────────────
        let render_spans: Vec<_> = spans
            .iter()
            .filter(|s| s.name.as_ref() == "frontend.render")
            .collect();
        let render_count = render_spans.len();
        let max_render_duration = render_spans
            .iter()
            .map(|s| span_duration(s))
            .max()
            .unwrap_or(Duration::ZERO);
        let total_render_duration: Duration = render_spans.iter().map(|s| span_duration(s)).sum();

        let mut component_counts: HashMap<String, usize> = HashMap::new();
        for span in &render_spans {
            let component = span_attr(span, "component").unwrap_or_else(|| "unknown".into());
            *component_counts.entry(component).or_default() += 1;
        }
        let mut render_by_component: Vec<_> = component_counts.into_iter().collect();
        render_by_component.sort_by_key(|e| std::cmp::Reverse(e.1));

        // ── CDC metrics ──────────────────────────────────────────
        let cdc_ingest_count = spans
            .iter()
            .filter(|s| s.name.as_ref() == "queryable_cache.ingest_batch")
            .count();
        let cdc_emission_count = spans
            .iter()
            .filter(|s| s.name.as_ref() == "queryable_cache.cdc_emission")
            .count();

        // ── PBT perf attribution (HOLON_PERF investigation) ──────
        let sum_span = |name: &str| -> Duration {
            spans
                .iter()
                .filter(|s| s.name.as_ref() == name)
                .map(span_duration)
                .sum()
        };
        let inv10_watch_drain = sum_span("pbt.inv10_watch_drain");
        let mark_processed_total = sum_span("events.mark_processed");
        let mark_processed_count = spans
            .iter()
            .filter(|s| s.name.as_ref() == "events.mark_processed")
            .count();
        let apply_transition_total = sum_span("pbt.apply_transition");
        let check_invariants_total = sum_span("pbt.check_invariants");
        let settle_total = sum_span("pbt.settle");
        let pre_inv16_settle_total = sum_span("pbt.pre_inv16_settle");
        let live_mirrors_total = sum_span("pbt.wait_for_live_data_mirrors");
        let assert_quiescent_total = sum_span("pbt.assert_cdc_quiescent");

        TransitionMetrics {
            sql_read_count,
            writes,
            hash_stamp_write_count,
            integration_status_write_count,
            sql_ddl_count,
            max_query_duration,
            total_query_duration,
            total_span_count: spans.len(),
            periodic_span_count: periodic.len(),
            harness_probe_span_count: harness_probes.len(),
            duplicate_sql,
            duplicate_reads,
            render_count,
            render_by_component,
            max_render_duration,
            total_render_duration,
            cdc_ingest_count,
            cdc_emission_count,
            inv10_watch_drain,
            mark_processed_total,
            mark_processed_count,
            apply_transition_total,
            check_invariants_total,
            settle_total,
            pre_inv16_settle_total,
            live_mirrors_total,
            assert_quiescent_total,
        }
    }
}

fn span_duration(span: &SpanData) -> Duration {
    span.end_time
        .duration_since(span.start_time)
        .unwrap_or(Duration::ZERO)
}

/// Extract a string attribute from a span's attributes by key.
fn span_attr(span: &SpanData, key: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| kv.value.to_string())
}

/// Extract the `sql` attribute from a span's attributes.
fn sql_attr(span: &SpanData) -> Option<String> {
    span_attr(span, "sql")
}

/// Work the HARNESS does to OBSERVE the system — never work the system did.
///
/// The keystone's landing polls re-ask one `block_raw` question every 10 ms
/// until a click shows up in the projection, so charging them to the
/// transition's SQL budgets measures the harness and not production. The
/// marker travels in the OpenTelemetry context exactly as
/// [`holon_api::periodic::PeriodicTask`] does, so every span under a probe is
/// recognizable however deep the read sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessProbe(pub &'static str);

/// The span attribute [`ScopeRoutingProcessor`] stamps on each span that
/// inherits a [`HarnessProbe`], carrying the probe's name.
pub const HARNESS_PROBE_ATTR: &str = "harness_probe";

/// Run `probe` as the harness observation `name`: every span it opens is
/// stamped with [`HARNESS_PROBE_ATTR`] and left out of every
/// [`TransitionMetrics`] count, [`TransitionMetrics::harness_probe_span_count`]
/// apart.
pub async fn harness_probe<T>(
    name: &'static str,
    probe: impl std::future::Future<Output = T>,
) -> T {
    use tracing::Instrument;
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    use tracing_opentelemetry::SetParentError;

    let span = tracing::info_span!(parent: None, HARNESS_PROBE_SPAN, probe = name);
    match span.set_parent(opentelemetry::Context::new().with_value(HarnessProbe(name))) {
        Ok(()) | Err(SetParentError::LayerNotFound | SetParentError::SpanDisabled) => {}
        Err(SetParentError::AlreadyStarted) => {
            panic!("harness probe '{name}': its span was entered before it was marked")
        }
    }
    probe.instrument(span).await
}

/// Span lookup by id, for walking `parent_span_id` chains.
fn span_index(spans: &[SpanData]) -> HashMap<opentelemetry::trace::SpanId, &SpanData> {
    spans
        .iter()
        .map(|s| (s.span_context.span_id(), s))
        .collect()
}

/// The caller chain that led to `span`, rendered `outermost ▸ … ▸ caller`.
///
/// The span's own name is excluded — every consumer already knows what kind of
/// span it is asking about. `<no-parent>` means the span fired with no
/// enclosing instrumented span at all (a background task started without
/// `.instrument(..)`); `<unknown-parent>` means the chain left this window.
fn origin_chain(
    span: &SpanData,
    by_id: &HashMap<opentelemetry::trace::SpanId, &SpanData>,
) -> String {
    use opentelemetry::trace::SpanId;

    let mut chain: Vec<&str> = Vec::new();
    let mut current = span;
    while current.parent_span_id != SpanId::INVALID {
        match by_id.get(&current.parent_span_id) {
            Some(parent) => {
                chain.push(parent.name.as_ref());
                current = parent;
            }
            None => {
                chain.push("<unknown-parent>");
                break;
            }
        }
    }
    if chain.is_empty() {
        return "<no-parent>".to_string();
    }
    chain.reverse();
    chain.join(" ▸ ")
}

/// One SQL text fired more than once in a transition window.
///
/// `distinct_bindings` (from the `params_fp` span attribute) separates the
/// two very different smells that share a SQL text:
/// - `distinct_bindings == 1`: the same statement + bindings ran twice —
///   definitely redundant work.
/// - `distinct_bindings > 1`: a parameterized statement fanned out over
///   different bindings (e.g. one render per sidebar) — possibly a real N+1,
///   possibly legitimate; judge by the count.
///
/// `max_repeat_per_binding` is the adjudicator `distinct_bindings` alone cannot
/// be: it is the largest number of times any ONE binding-set re-ran. At 1 the
/// fan is fully legitimate (every execution served a distinct consumer); above
/// 1 that many executions were the same consumer asking the same question, and
/// the excess is redundant work a coalescing fix would remove.
#[derive(Debug, Clone)]
pub struct DuplicateSql {
    pub sql: String,
    pub count: usize,
    pub distinct_bindings: usize,
    pub max_repeat_per_binding: usize,
    /// Which callers issued these executions: `(ancestor chain, subcount)`,
    /// descending by subcount then chain. The chain is the same
    /// `outermost ▸ … ▸ caller` string [`QueryOriginRow`] uses, so a row's
    /// redundancy is attributed DIRECTLY instead of being inferred by
    /// co-occurrence with a separate origin table. A statement issued from
    /// several subsystems keeps them split — that split is what says whether
    /// the excess belongs to the op path or to a CDC/projection fold.
    pub by_origin: Vec<(String, usize)>,
}

/// Find SQL texts that appear more than once (potential N+1 pattern),
/// sorted by count descending.
///
/// `all_spans` is the whole window (not just the SQL spans) because origin
/// attribution walks `parent_span_id` through non-SQL ancestors.
fn find_duplicate_sql(all_spans: &[SpanData], names: &[&str]) -> Vec<DuplicateSql> {
    #[derive(Default)]
    struct Acc {
        count: usize,
        bindings: HashMap<String, usize>,
        origins: HashMap<String, usize>,
    }

    let by_id = span_index(all_spans);
    let mut counts: HashMap<String, Acc> = HashMap::new();
    for span in all_spans
        .iter()
        .filter(|s| names.contains(&s.name.as_ref()))
    {
        if let Some(sql) = sql_attr(span) {
            let entry = counts.entry(sql).or_default();
            entry.count += 1;
            // DDL spans don't carry params_fp; treat them as one binding.
            let fp = span_attr(span, "params_fp").unwrap_or_else(|| "-".into());
            *entry.bindings.entry(fp).or_default() += 1;
            *entry.origins.entry(origin_chain(span, &by_id)).or_default() += 1;
        }
    }
    let mut duplicates: Vec<DuplicateSql> = counts
        .into_iter()
        .filter(|(_, acc)| acc.count > 1)
        .map(|(sql, acc)| {
            let mut by_origin: Vec<(String, usize)> = acc.origins.into_iter().collect();
            by_origin.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            DuplicateSql {
                sql,
                count: acc.count,
                distinct_bindings: acc.bindings.len(),
                max_repeat_per_binding: acc.bindings.values().copied().max().unwrap_or(0),
                by_origin,
            }
        })
        .collect();
    duplicates.sort_by_key(|d| std::cmp::Reverse(d.count));
    duplicates
}

/// One `"execute"` span of a transition window: the statement and the caller
/// chain [`origin_chain`] renders for it.
#[derive(Debug, Clone)]
pub struct SqlWrite {
    pub sql: String,
    pub origin: String,
}

/// Structured metrics from a single transition's span collection.
#[derive(Debug, Clone)]
pub struct TransitionMetrics {
    /// SQL SELECT queries (`"query"` spans from turso.rs)
    pub sql_read_count: usize,
    /// SQL INSERT/UPDATE/DELETE (`"execute"` spans from turso.rs), without
    /// [`Self::hash_stamp_write_count`] and
    /// [`Self::integration_status_write_count`]
    pub writes: Vec<SqlWrite>,
    /// Writes of [`holon_filesystem::RECORD_FILE_HASH_SQL`]: the org sync
    /// records the hashes of earlier write-backs when it is idle, so these
    /// belong to no interaction in the window.
    pub hash_stamp_write_count: usize,
    /// Writes of `SET_INTEGRATION_STATUS_SQL`: an integration's connect and
    /// sync-health tasks record its status whenever they finish, so these
    /// belong to no interaction in the window.
    pub integration_status_write_count: usize,
    /// DDL statements (`"execute_ddl"` + `"execute_ddl_with_deps"`)
    pub sql_ddl_count: usize,
    /// Spans a periodic background task emitted in this window, excluded
    /// from every other metric here.
    pub periodic_span_count: usize,
    /// Spans a [`harness_probe`] emitted in this window — the harness's own
    /// observation reads — excluded from every other metric here.
    pub harness_probe_span_count: usize,
    /// Slowest individual SQL operation
    pub max_query_duration: Duration,
    /// Sum of all SQL operation durations
    pub total_query_duration: Duration,
    /// Total OTel spans emitted (all types)
    pub total_span_count: usize,
    /// SQL texts fired more than once. Potential N+1 patterns — see
    /// [`DuplicateSql`] for how `distinct_bindings` separates redundant
    /// re-execution from parameterized fan-out.
    pub duplicate_sql: Vec<DuplicateSql>,
    /// [`Self::duplicate_sql`] restricted to `"query"` spans — the input to
    /// the budget gate's dedup arithmetic and to the redundancy ratchet.
    pub duplicate_reads: Vec<DuplicateSql>,

    // ── Render metrics (from "frontend.render" spans) ────────────
    /// Total frontend render spans
    pub render_count: usize,
    /// Per-component render counts: (component_name, count), sorted by count
    /// descending
    pub render_by_component: Vec<(String, usize)>,
    /// Slowest individual render span
    pub max_render_duration: Duration,
    /// Sum of all render span durations
    pub total_render_duration: Duration,

    // ── CDC metrics (from existing queryable_cache spans) ────────
    /// CDC batch ingestion spans ("queryable_cache.ingest_batch")
    pub cdc_ingest_count: usize,
    /// CDC emission spans ("queryable_cache.cdc_emission")
    pub cdc_emission_count: usize,

    // ── PBT perf attribution (HOLON_PERF investigation) ──────────
    /// Time spent inside the inv-viewmodel-snapshot reactive.watch + drain
    /// block (sut.rs:2820).
    pub inv10_watch_drain: Duration,
    /// Cumulative time inside `events.mark_processed` (the suspected N+1
    /// update).
    pub mark_processed_total: Duration,
    /// Number of `events.mark_processed` calls in this transition.
    pub mark_processed_count: usize,
    /// Total time inside `apply_transition_async` (the SUT-side of a
    /// transition).
    pub apply_transition_total: Duration,
    /// Total time inside `run_invariant_registry` (post-transition assertions).
    pub check_invariants_total: Duration,
    /// Time inside `settle_before_invariants` — the Loro→SQL convergence poll
    /// (`pbt.settle` span). Budgeted as the `settle_ms` NFR metric.
    pub settle_total: Duration,
    /// Time inside the `pbt.pre_inv16_settle` block in `apply_transition_async`
    /// (loro/cdc quiescence + mirror drain). The bulk of `apply` for non-file
    /// txns.
    pub pre_inv16_settle_total: Duration,
    /// Time inside `wait_for_live_data_mirrors` (drains the SUT block+focus
    /// mirrors; child of `pre_inv16_settle`). Two mirrors at 50ms quiet each.
    pub live_mirrors_total: Duration,
    /// Time inside `assert_cdc_quiescent` (post-settle no-churn guard).
    pub assert_quiescent_total: Duration,
}

impl TransitionMetrics {
    /// Total SQL operations (reads + writes + DDL).
    pub fn sql_total(&self) -> usize {
        self.sql_read_count + self.sql_write_count() + self.sql_ddl_count
    }

    pub fn sql_write_count(&self) -> usize {
        self.writes.len()
    }

    /// Read executions that re-asked a question already asked in this window:
    /// per statement, everything beyond one execution per distinct binding-set.
    ///
    /// One execution per binding is what a correct consumer needs, so this is
    /// exactly the work a coalescing fix would remove.
    pub fn redundant_read_excess(&self) -> usize {
        self.duplicate_reads
            .iter()
            .map(|d| d.count.saturating_sub(d.distinct_bindings))
            .sum()
    }

    /// `sql_read_count` with [`Self::redundant_read_excess`] removed — the
    /// number the per-transition budgets are derived against, so a budget
    /// models the reads the transition legitimately needs rather than the
    /// re-execution defect layered on top (ruling (c), 2026-08-06).
    pub fn dedup_read_count(&self) -> usize {
        let excess = self.redundant_read_excess();
        self.sql_read_count.checked_sub(excess).unwrap_or_else(|| {
            panic!(
                "redundant read excess {excess} exceeds the {} reads it was derived from — \
                 `duplicate_reads` must be built from the SAME \"query\" span set as \
                 `sql_read_count`",
                self.sql_read_count,
            )
        })
    }

    /// The worst read re-execution in this window: `(fingerprint, repeats)` for
    /// the statement whose single binding-set re-ran the most times. Drives the
    /// redundancy ratchet; `None` when every read binding ran exactly once.
    pub fn worst_read_repeat(&self) -> Option<(&str, usize)> {
        self.duplicate_reads
            .iter()
            .filter(|d| d.max_repeat_per_binding > 1)
            .max_by_key(|d| d.max_repeat_per_binding)
            .map(|d| (d.sql.as_str(), d.max_repeat_per_binding))
    }
}

/// Detailed per-category SQL breakdown for a transition.
/// Groups SQL statements by span type and deduplicates.
#[derive(Debug)]
pub struct SqlBreakdown {
    /// (sql_text_truncated, count) for "query" spans
    pub reads: Vec<(String, usize)>,
    /// (sql_text_truncated, count) for "execute" spans
    pub writes: Vec<(String, usize)>,
    /// (sql_text_truncated, count) for "execute_ddl"/"execute_ddl_with_deps"
    /// spans
    pub ddl: Vec<(String, usize)>,
}

impl SpanCollector {
    /// Detailed SQL breakdown grouped by type, with deduplication.
    pub fn sql_breakdown(&self) -> SqlBreakdown {
        let spans = self.charged_spans();

        fn group(spans: &[SpanData], names: &[&str]) -> Vec<(String, usize)> {
            let mut counts: HashMap<String, usize> = HashMap::new();
            for span in spans.iter().filter(|s| names.contains(&s.name.as_ref())) {
                let sql = sql_attr(span).unwrap_or_else(|| "<no sql attr>".into());
                *counts.entry(sql).or_default() += 1;
            }
            let mut items: Vec<_> = counts.into_iter().collect();
            items.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            items
        }

        SqlBreakdown {
            reads: group(&spans, &["query"]),
            writes: group(&spans, &["execute"]),
            ddl: group(&spans, &["execute_ddl", "execute_ddl_with_deps"]),
        }
    }
}

/// One entry in a `QueryOriginBreakdown`: a caller chain (rendered
/// `outermost ▸ … ▸ caller` by [`origin_chain`], the same string
/// [`DuplicateSql::by_origin`] keys by) and the number of `query` spans that
/// took it, plus their cumulative wall-clock cost.
#[derive(Debug, Clone)]
pub struct QueryOriginRow {
    pub chain: String,
    pub count: usize,
    pub total_duration: Duration,
}

/// Per-origin breakdown of `query` spans. Each row groups queries by their
/// full ancestor chain so it's obvious which subsystem entered the SQL path.
///
/// `unparented` is the count of `query` spans whose `parent_span_id ==
/// SpanId::INVALID` *and* are not themselves named differently — i.e.
/// fired from a context with no enclosing instrumented span. That bucket is
/// the prime suspect for the "1600 mystery queries" investigation: any
/// background task started without `.instrument(..)` lands here.
#[derive(Debug, Clone)]
pub struct QueryOriginBreakdown {
    pub rows: Vec<QueryOriginRow>,
    pub total_queries: usize,
    pub total_duration: Duration,
}

impl SpanCollector {
    /// Group `query` spans by their full ancestor chain.
    ///
    /// For every span named `"query"`, walk `parent_span_id` upward until the
    /// chain terminates (root span or unknown parent), build the
    /// outermost-first chain of span names, and bucket the (count, duration)
    /// pair under that chain. Rows are sorted by descending total duration —
    /// the top entries are the highest-leverage targets for follow-up 5.
    pub fn queries_by_origin(&self) -> QueryOriginBreakdown {
        let spans = self.charged_spans();
        let by_id = span_index(&spans);

        let mut buckets: HashMap<String, (usize, Duration)> = HashMap::new();
        let mut total_queries = 0usize;
        let mut total_duration = Duration::ZERO;

        for span in spans.iter().filter(|s| s.name.as_ref() == "query") {
            let chain = origin_chain(span, &by_id);
            let duration = span_duration(span);
            total_queries += 1;
            total_duration += duration;
            let entry = buckets.entry(chain).or_insert((0, Duration::ZERO));
            entry.0 += 1;
            entry.1 += duration;
        }

        let mut rows: Vec<QueryOriginRow> = buckets
            .into_iter()
            .map(|(chain, (count, total_duration))| QueryOriginRow {
                chain,
                count,
                total_duration,
            })
            .collect();
        rows.sort_by(|a, b| {
            b.total_duration
                .cmp(&a.total_duration)
                .then(b.count.cmp(&a.count))
        });

        QueryOriginBreakdown {
            rows,
            total_queries,
            total_duration,
        }
    }
}

impl std::fmt::Display for QueryOriginBreakdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "  QUERIES BY ORIGIN ({} chains, {} total queries, {:.2?} total):",
            self.rows.len(),
            self.total_queries,
            self.total_duration
        )?;
        for row in &self.rows {
            writeln!(
                f,
                "    {count:>4}× ({dur:>9.2?})  {chain}",
                count = row.count,
                dur = row.total_duration,
                chain = row.chain,
            )?;
        }
        Ok(())
    }
}

impl std::fmt::Display for SqlBreakdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.reads.is_empty() {
            writeln!(
                f,
                "  READS ({} unique, {} total):",
                self.reads.len(),
                self.reads.iter().map(|r| r.1).sum::<usize>()
            )?;
            for (sql, count) in &self.reads {
                writeln!(f, "    {count:>3}x {sql}")?;
            }
        }
        if !self.writes.is_empty() {
            writeln!(
                f,
                "  WRITES ({} unique, {} total):",
                self.writes.len(),
                self.writes.iter().map(|r| r.1).sum::<usize>()
            )?;
            for (sql, count) in &self.writes {
                writeln!(f, "    {count:>3}x {sql}")?;
            }
        }
        if !self.ddl.is_empty() {
            writeln!(
                f,
                "  DDL ({} unique, {} total):",
                self.ddl.len(),
                self.ddl.iter().map(|r| r.1).sum::<usize>()
            )?;
            for (sql, count) in &self.ddl {
                writeln!(f, "    {count:>3}x {sql}")?;
            }
        }
        Ok(())
    }
}

/// Read current RSS (Resident Set Size) in bytes. Returns 0 if unavailable.
pub fn current_rss_bytes() -> usize {
    memory_stats::memory_stats()
        .map(|s| s.physical_mem)
        .unwrap_or(0)
}

// ── Folded-stack flamegraph generation ────────────────────────────

/// Write collected spans as folded stacks (compatible with flamegraph.pl /
/// inferno).
///
/// Each line: `ancestor;parent;span_name duration_us`
/// Open the output with `inferno-flamegraph` or `speedscope` for visualization.
///
/// `all_spans` is the whole window while `names` selects which spans get a
/// line: ancestry walks `parent_span_id` through the spans that are not
/// emitted, so a stack keeps its real path instead of ending at the first
/// unselected ancestor.
///
/// Returns the number of folded lines written.
pub fn write_folded_stacks(
    all_spans: &[SpanData],
    names: &[&str],
    path: &std::path::Path,
) -> usize {
    use std::io::Write;

    use opentelemetry::trace::SpanId;

    let by_id: HashMap<SpanId, &SpanData> = all_spans
        .iter()
        .map(|s| (s.span_context.span_id(), s))
        .collect();

    let mut lines: Vec<String> = Vec::new();

    for span in all_spans
        .iter()
        .filter(|s| names.contains(&s.name.as_ref()))
    {
        // Build the stack from leaf to root
        let mut stack = vec![span.name.as_ref().to_string()];
        let mut current = span;
        while current.parent_span_id != SpanId::INVALID {
            if let Some(parent) = by_id.get(&current.parent_span_id) {
                stack.push(parent.name.as_ref().to_string());
                current = parent;
            } else {
                break;
            }
        }
        stack.reverse();
        let duration_us = span_duration(span).as_micros();
        if duration_us > 0 {
            lines.push(format!("{} {duration_us}", stack.join(";")));
        }
    }

    let mut file = std::fs::File::create(path)
        .unwrap_or_else(|e| panic!("failed to create flamegraph file {}: {e}", path.display()));
    for line in &lines {
        writeln!(file, "{line}").expect("failed to write flamegraph line");
    }
    lines.len()
}

/// File name for one folded-stacks write:
/// `{seq}-{pid}-{transition_key}.folded`.
///
/// A transition key repeats many times per run and test binaries may share one
/// output directory, so the write counter and the pid are what keep each write
/// its own file; `seq` also orders the files by when they were written.
fn folded_file_name(transition_key: &str) -> String {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{seq:04}-{}-{transition_key}.folded", std::process::id())
}

/// Generate a folded stacks file for the spans currently in the collector.
/// Call after a transition completes.
///
/// Only writes if `HOLON_PERF_FLAMEGRAPH` env var is set (to a directory path).
pub fn maybe_write_flamegraph(collector: &SpanCollector, transition_key: &str) {
    write_flamegraph_where_asked(|name| std::env::var(name).ok(), collector, transition_key);
}

fn write_flamegraph_where_asked(
    env: impl Fn(&str) -> Option<String>,
    collector: &SpanCollector,
    transition_key: &str,
) {
    if let Some(dir) = env("HOLON_PERF_FLAMEGRAPH").filter(|d| !d.is_empty()) {
        write_flamegraph(collector, transition_key, Path::new(&dir));
    }
}

/// Writes a folded stacks file for the spans currently in the collector into
/// `dir`.
fn write_flamegraph(collector: &SpanCollector, transition_key: &str, dir: &Path) {
    std::fs::create_dir_all(dir).expect("failed to create flamegraph output dir");

    let spans = collector.finished_spans();
    if spans.is_empty() {
        return;
    }

    let path = dir.join(folded_file_name(transition_key));
    let written = write_folded_stacks(&spans, PERF_SPAN_NAMES, &path);
    eprintln!(
        "[flamegraph] Written {written} stacks to {}",
        path.display()
    );
}

/// SQL + render + CDC spans — the ones that get their own folded line, for a
/// complete performance picture. Everything else in the window still carries
/// ancestry for them.
const PERF_SPAN_NAMES: &[&str] = &[
    "query",
    "execute",
    "execute_ddl",
    "execute_ddl_with_deps",
    "compile_to_sql",
    "execute_query",
    "query_and_watch",
    "frontend.render",
    "queryable_cache.ingest_batch",
    "queryable_cache.cdc_emission",
];

#[cfg(test)]
mod folded_stacks_tests {
    use super::*;

    /// Two writes for the SAME transition key must leave two files: a run
    /// visits a key many times and the later visits must not erase the earlier.
    #[test]
    fn repeated_writes_for_one_key_keep_both_files() {
        let dir = tempfile::tempdir().expect("tempdir");

        let collector = SpanCollector::global();
        begin_test_scope();
        tracing::info_span!("query").in_scope(|| {});

        write_flamegraph(collector, "ApplyTransition", dir.path());
        write_flamegraph(collector, "ApplyTransition", dir.path());

        let written = std::fs::read_dir(dir.path()).expect("read dir").count();
        assert_eq!(written, 2, "both writes must survive");
    }

    /// A folded stack is only readable as a flamegraph if it carries the whole
    /// path down to the leaf. Ancestors that are not themselves perf spans
    /// (here `resolve_doc`) still have to appear, otherwise every `query` lands
    /// on the root and the graph attributes nothing.
    #[test]
    fn folded_stacks_keep_ancestors_that_are_not_perf_spans() {
        let dir = tempfile::tempdir().expect("tempdir");

        let collector = SpanCollector::global();
        begin_test_scope();
        tracing::info_span!("frontend.render").in_scope(|| {
            tracing::info_span!("resolve_doc").in_scope(|| {
                tracing::info_span!("query")
                    .in_scope(|| std::thread::sleep(Duration::from_millis(1)));
            });
        });

        write_flamegraph(collector, "ApplyTransition", dir.path());

        let file = std::fs::read_dir(dir.path())
            .expect("read dir")
            .next()
            .expect("one folded file")
            .expect("dir entry");
        let folded = std::fs::read_to_string(file.path()).expect("read folded file");
        assert!(
            folded
                .lines()
                .any(|line| line.starts_with("frontend.render;resolve_doc;query ")),
            "folded output must carry the full ancestry, got:\n{folded}"
        );
    }

    #[test]
    fn the_harness_writes_into_the_dir_the_env_names_and_nowhere_when_it_names_none() {
        let root = tempfile::tempdir().expect("tempdir");
        let named = root.path().join("named");
        let collector = SpanCollector::global();
        begin_test_scope();
        tracing::info_span!("query").in_scope(|| {});

        for unset_or_empty in [None, Some(String::new())] {
            write_flamegraph_where_asked(|_| unset_or_empty.clone(), collector, "HarnessNoDir");
        }
        let stray: Vec<_> = std::fs::read_dir(".")
            .expect("read the working dir")
            .map(|e| e.expect("dir entry").file_name())
            .filter(|n| n.to_string_lossy().ends_with("-HarnessNoDir.folded"))
            .collect();
        assert!(
            stray.is_empty(),
            "an unset or empty env must write nothing: {stray:?}"
        );

        write_flamegraph_where_asked(
            |name| (name == "HOLON_PERF_FLAMEGRAPH").then(|| named.display().to_string()),
            collector,
            "HarnessDir",
        );
        let written = std::fs::read_dir(&named)
            .expect("the named dir exists")
            .count();
        assert_eq!(written, 1, "the env's dir must hold the folded file");
    }
}

#[cfg(test)]
mod duplicate_sql_origin_tests {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::InMemorySpanExporter;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    /// Run `f` under a THREAD-LOCAL subscriber with its own OTel exporter, so
    /// the synthesized spans never mix with a concurrent test's or with the
    /// process-global collector.
    fn collect(f: impl FnOnce()) -> Vec<SpanData> {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry().with(
            tracing_opentelemetry::OpenTelemetryLayer::new(provider.tracer("dup-origin-test")),
        );
        tracing::subscriber::with_default(subscriber, f);
        provider.force_flush().expect("flush the test provider");
        exporter.get_finished_spans().expect("finished spans")
    }

    fn emit_query(sql: &str, params_fp: &str) {
        let span = tracing::info_span!("query", sql = sql, params_fp = params_fp);
        let _entered = span.enter();
    }

    /// The same statement issued from two different subsystems must report
    /// per-origin subcounts, not one collapsed row — a collapsed row is exactly
    /// what forced redundancy attribution to be inferred by co-occurrence
    /// against a separate `queries_by_origin` table.
    #[test]
    fn duplicate_sql_reports_per_origin_subcounts() {
        let spans = collect(|| {
            {
                let outer = tracing::info_span!("home.locate");
                let _o = outer.enter();
                let inner = tracing::info_span!("resolve_doc");
                let _i = inner.enter();
                emit_query("SELECT * FROM blocks", "aa");
                emit_query("SELECT * FROM blocks", "bb");
                emit_query("SELECT * FROM blocks", "cc");
            }
            {
                let outer = tracing::info_span!("org.on_block_feed");
                let _o = outer.enter();
                let inner = tracing::info_span!("on_block_changed");
                let _i = inner.enter();
                emit_query("SELECT * FROM blocks", "dd");
            }
            // No enclosing instrumented span at all.
            emit_query("SELECT * FROM blocks", "ee");
        });

        let dups = find_duplicate_sql(&spans, &["query"]);
        assert_eq!(dups.len(), 1, "one statement text; got {dups:?}");
        let dup = &dups[0];
        assert_eq!(dup.count, 5);
        assert_eq!(
            dup.by_origin,
            vec![
                ("home.locate ▸ resolve_doc".to_string(), 3),
                ("<no-parent>".to_string(), 1),
                ("org.on_block_feed ▸ on_block_changed".to_string(), 1),
            ],
            "per-origin subcounts, descending by count then chain"
        );
    }

    /// Two distinct statements from the same origin stay separate rows, each
    /// carrying that single origin.
    #[test]
    fn a_single_origin_statement_reports_exactly_one_origin() {
        let spans = collect(|| {
            let outer = tracing::info_span!("org.on_block_feed");
            let _o = outer.enter();
            emit_query("SELECT a", "aa");
            emit_query("SELECT a", "aa");
        });
        let dups = find_duplicate_sql(&spans, &["query"]);
        assert_eq!(dups.len(), 1);
        assert_eq!(
            dups[0].by_origin,
            vec![("org.on_block_feed".to_string(), 2)]
        );
        assert_eq!(dups[0].max_repeat_per_binding, 2);
    }
}

#[cfg(test)]
mod capture_tests {
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    /// A problem no scope can be charged is disclosed on stderr — but a WARN is
    /// NOT, because the fmt layer already printed it verbatim and calling a
    /// disclosed degradation a "PROBLEM" is the mislabelling this split exists
    /// to prevent.
    #[test]
    fn only_unattributable_problems_get_the_stderr_disclosure() {
        let make = |kind| CapturedProblem {
            kind,
            target: "t".into(),
            message: "m".into(),
            location: None,
        };

        let err = unattributed_disclosure(&make(ProblemKind::ErrorLog), 2, "worker")
            .expect("an unattributable ERROR must be disclosed");
        assert!(err.contains("UNATTRIBUTED PROBLEM"), "{err}");
        assert!(
            unattributed_disclosure(&make(ProblemKind::Panic), 2, "worker").is_some(),
            "an unattributable PANIC must be disclosed"
        );
        assert_eq!(
            unattributed_disclosure(&make(ProblemKind::WarnLog), 2, "worker"),
            None,
            "a WARN is disclosed by the fmt layer, never relabelled a PROBLEM"
        );
    }

    /// The capture layer separates the two tiers of the error philosophy: an
    /// ERROR is a problem (reddens `inv-no-observed-errors`), a WARN is a
    /// disclosed degradation that lands in its own window, and INFO and below
    /// are ignored. Verified against a THREAD-LOCAL subscriber whose layer
    /// routes into this test's OWN scope, so it never lands in another test's
    /// sink.
    #[test]
    fn capture_layer_splits_errors_from_warnings() {
        let collector = SpanCollector::global();
        begin_test_scope();
        let subscriber = tracing_subscriber::registry()
            .with(ProblemCaptureLayer.with_filter(tracing_subscriber::filter::LevelFilter::WARN));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("ignored info");
            tracing::warn!("disclosed degradation");
            tracing::error!("captured boom");
        });
        let got = collector.captured_problems();
        assert_eq!(
            got.len(),
            1,
            "only the ERROR event is a problem; got {got:?}"
        );
        assert_eq!(got[0].kind, ProblemKind::ErrorLog);
        assert!(
            got[0].message.contains("captured boom"),
            "message captured: {:?}",
            got[0].message
        );
        let warnings = collector.captured_warnings();
        assert_eq!(
            warnings.len(),
            1,
            "the WARN lands in the warning window, not the problem window; got {warnings:?}"
        );
        assert_eq!(warnings[0].kind, ProblemKind::WarnLog);
        assert!(
            warnings[0].message.contains("disclosed degradation"),
            "warning message captured: {:?}",
            warnings[0].message
        );
    }

    /// Driver-thread panics are LOUD (they unwind into the test runner), so the
    /// panic hook must not record them as swallowed problems — capturing them
    /// recursed during proptest shrinking (each iteration's divergence panic
    /// re-entered the next iteration's `inv-no-observed-errors` message,
    /// doubling the escaped text every round). Panics on a WORKER thread this
    /// scope owns stay captured — that is the invariant's whole point — and
    /// they land in THIS scope's sink, not a concurrent test's.
    #[test]
    fn driver_panics_are_not_captured_but_owned_worker_panics_are() {
        let collector = SpanCollector::global();
        let scope = begin_test_scope();

        // Worker thread owned by this scope: its panic IS captured, here.
        let bg = std::thread::Builder::new()
            .name("bg-panic-probe".into())
            .spawn(move || {
                register_worker_thread(scope);
                panic!("bg-swallowed-marker-7f3a")
            })
            .expect("spawn");
        assert!(bg.join().is_err());

        // Driver-thread panic (this thread) is NOT captured.
        let caught = std::panic::catch_unwind(|| panic!("driver-loud-marker-7f3a"));
        assert!(caught.is_err());

        let problems = collector.captured_problems();
        assert!(
            problems
                .iter()
                .any(|p| p.message.contains("bg-swallowed-marker-7f3a")),
            "owned worker panic must be captured; got {problems:?}"
        );
        assert!(
            !problems
                .iter()
                .any(|p| p.message.contains("driver-loud-marker-7f3a")),
            "driver-thread panic must NOT be captured; got {problems:?}"
        );
    }

    /// A worker panic is attributed to the scope that OWNS the worker, and is
    /// invisible to a CONCURRENT scope — the misattribution that made the whole
    /// `--lib` suite untrustworthy (parallel tests inheriting each other's
    /// panics through one process-global sink).
    #[test]
    fn worker_panic_is_invisible_to_a_concurrent_scope() {
        let collector = SpanCollector::global();
        let bystander = begin_test_scope();

        let victim = std::thread::Builder::new()
            .name("other-test-driver".into())
            .spawn(|| {
                let owner = begin_test_scope();
                let worker = std::thread::Builder::new()
                    .name("owned-worker".into())
                    .spawn(move || {
                        register_worker_thread(owner);
                        panic!("owner-only-marker-91c2")
                    })
                    .expect("spawn worker");
                assert!(worker.join().is_err());
                SpanCollector::global().captured_problems()
            })
            .expect("spawn other driver");
        let owner_problems = victim.join().expect("other driver joins");

        assert!(
            owner_problems
                .iter()
                .any(|p| p.message.contains("owner-only-marker-91c2")),
            "owning scope must see its worker's panic; got {owner_problems:?}"
        );
        assert!(
            !collector
                .captured_problems()
                .iter()
                .any(|p| p.message.contains("owner-only-marker-91c2")),
            "bystander scope {bystander:?} must NOT inherit another test's panic"
        );
    }

    /// SQL a concurrent test drives is invisible to this test's metrics
    /// window — the contamination that charged
    /// `echo_loop_block_to_page_child_render_leak_parked`'s
    /// `CreateBlockUnderFocus` budget with the hand-authored corpus's 34 env
    /// boots (54 DDL against a ceiling of 42) whenever the two overlapped, and
    /// let it pass in isolation.
    ///
    /// Both windows are opened BEFORE either emits, and the bystander reads
    /// only after the other scope is done, so the assertion is about
    /// attribution and not about timing.
    #[test]
    fn spans_from_a_concurrent_scope_are_invisible_to_this_metrics_window() {
        let collector = SpanCollector::global();
        let bystander = begin_test_scope();
        collector.reset();

        let other = std::thread::Builder::new()
            .name("concurrent-metrics-driver".into())
            .spawn(|| {
                let owner = begin_test_scope();
                let collector = SpanCollector::global();
                collector.reset();
                for i in 0..7 {
                    let span = tracing::info_span!("concurrent_scope_marker_4d81", i = i);
                    let _entered = span.enter();
                }
                (owner, collector.count_spans("concurrent_scope_marker_4d81"))
            })
            .expect("spawn concurrent driver");
        let (owner, owner_seen) = other.join().expect("concurrent driver joins");

        assert_eq!(
            owner_seen, 7,
            "the scope that DROVE the spans must see all of them, else this test is vacuous"
        );
        assert_eq!(
            collector.count_spans("concurrent_scope_marker_4d81"),
            0,
            "bystander scope {bystander:?} must NOT be charged for {owner:?}'s spans"
        );
    }

    /// A concurrent test's per-transition `reset` must not wipe this window —
    /// the other half of a shared collector: overlapping runs both LOSE spans
    /// they drove and GAIN spans they did not.
    #[test]
    fn a_concurrent_scopes_reset_does_not_wipe_this_window() {
        let collector = SpanCollector::global();
        begin_test_scope();
        collector.reset();
        {
            let span = tracing::info_span!("survives_foreign_reset_9ab3");
            let _entered = span.enter();
        }

        std::thread::Builder::new()
            .name("resetting-driver".into())
            .spawn(|| {
                begin_test_scope();
                SpanCollector::global().reset();
            })
            .expect("spawn resetting driver")
            .join()
            .expect("resetting driver joins");

        assert_eq!(
            collector.count_spans("survives_foreign_reset_9ab3"),
            1,
            "another test's transition reset must not clear this test's span window"
        );
    }
}

#[cfg(test)]
mod root_release_order_pbt;

#[cfg(test)]
mod background_write_tests {
    use super::*;

    /// An integration's status is written by its connect and sync-health tasks,
    /// whenever they finish, so it belongs to no transition's window.
    #[test]
    fn an_integration_status_write_is_not_the_windows_write() {
        let collector = SpanCollector::global();
        begin_test_scope();
        tracing::info_span!(
            "execute",
            sql = %holon_turso::turso::redact_sql_for_logs(
                holon_app::integration_projection::SET_INTEGRATION_STATUS_SQL
            )
        )
        .in_scope(|| {});
        tracing::info_span!("execute", sql = "UPDATE block SET content = ? WHERE id = ?")
            .in_scope(|| {});

        let metrics = collector.snapshot();

        let writes: Vec<&str> = metrics.writes.iter().map(|w| w.sql.as_str()).collect();
        assert_eq!(writes, ["UPDATE block SET content = ? WHERE id = ?"]);
        assert_eq!(metrics.integration_status_write_count, 1);
    }
}

/// The stages that hold an interaction root while they run; no other span
/// under the root may outlive its release. Limit: a stray clone of the root
/// dropped before its dispatch task ends is not seen, as the task holds it.
pub const ROOT_HOLDERS: [&str; 6] = [
    // The pass writes the rows that release the root.
    "loro.projection_pass",
    // The dispatch task moves focus to the new block after its operation.
    "interaction.focus_new_block",
    // The editor holds the keystroke root until the next frame starts.
    "editor.local_echo_frame",
    // The operation's synchronous commit runs the pass that releases the root.
    "interaction.dispatch",
    // The same commit stack, one frame below the dispatch.
    "backend.execute_operation",
    // The dispatch task's mark; the task holds its root until it ends.
    "interaction.dispatch_task",
];

/// Asserts that every finished `interaction.dispatch` span has one
/// `interaction.dispatch_task` child, the mark through which its dispatch task
/// holds it, and that the task holds the mark until it ends: no span runs
/// under the mark, and the mark ends on the thread of each
/// `interaction.focus_new_block` of the root, after it. A child ends before
/// its parent, so any read of `spans` decides it. Returns the number of focus
/// moves checked.
pub fn check_dispatches_marked(spans: &[SpanData]) -> usize {
    const MARK: &str = "interaction.dispatch_task";
    const FOCUS: &str = "interaction.focus_new_block";
    let mut checked = 0;
    for dispatch in spans.iter().filter(|s| s.name == "interaction.dispatch") {
        let id = dispatch.span_context.span_id();
        let marks: Vec<&SpanData> = spans
            .iter()
            .filter(|s| s.name == MARK && s.parent_span_id == id)
            .collect();
        let [mark] = marks[..] else {
            panic!(
                "`interaction.dispatch` {id:016x} ({:?}) has {} `{MARK}` children, not one: \
                 the task that runs it holds the root without a mark",
                span_attr(dispatch, "operation.name"),
                marks.len(),
            );
        };
        let under_mark: Vec<&str> = spans
            .iter()
            .filter(|s| s.parent_span_id == mark.span_context.span_id())
            .map(|s| s.name.as_ref())
            .collect();
        assert!(
            under_mark.is_empty(),
            "the `{MARK}` of `interaction.dispatch` {id:016x} ({:?}) has children {under_mark:?}: \
             the task runs under its mark, so its root outlives the mark",
            span_attr(dispatch, "operation.name"),
        );
        let busy = match mark
            .attributes
            .iter()
            .find(|kv| kv.key.as_str() == "busy_ns")
        {
            Some(opentelemetry::KeyValue {
                value: opentelemetry::Value::I64(v),
                ..
            }) => *v,
            other => panic!("`{MARK}` carries no busy_ns: {other:?}"),
        };
        assert!(
            busy > 0,
            "the `{MARK}` of `interaction.dispatch` {id:016x} ({:?}) was never entered: \
             the task future is not instrumented with its mark, so the task's own root \
             handle outlives the mark",
            span_attr(dispatch, "operation.name"),
        );
        let mark_end = EndOrder::of(mark);
        for focus in spans
            .iter()
            .filter(|s| s.name == FOCUS && s.parent_span_id == id)
        {
            let focus_end = EndOrder::of(focus);
            assert!(
                mark_end.thread == focus_end.thread && mark_end.nth > focus_end.nth,
                "the `{MARK}` of `interaction.dispatch` {id:016x} ({:?}) did not end after its \
                 task's `{FOCUS}` on the task's thread (mark {mark_end:?}, focus {focus_end:?}): \
                 the task does not hold its mark",
                span_attr(dispatch, "operation.name"),
            );
            checked += 1;
        }
    }
    checked
}

thread_local! {
    static CLOSE_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static CLOSE_CALL: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Numbers each outermost `try_close` of a thread, so that [`EndOrder`] can
/// tell a span that ended in the cascade of its child's close (same call) from
/// one whose own last handle was dropped (a call of its own).
struct CloseCalls<S>(S);

impl<S: tracing::Subscriber> tracing::Subscriber for CloseCalls<S> {
    fn on_register_dispatch(&self, subscriber: &tracing::Dispatch) {
        self.0.on_register_dispatch(subscriber)
    }
    fn register_callsite(
        &self,
        metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        self.0.register_callsite(metadata)
    }
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        self.0.enabled(metadata)
    }
    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        self.0.max_level_hint()
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        self.0.new_span(span)
    }
    fn record(&self, span: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        self.0.record(span, values)
    }
    fn record_follows_from(&self, span: &tracing::span::Id, follows: &tracing::span::Id) {
        self.0.record_follows_from(span, follows)
    }
    fn event_enabled(&self, event: &tracing::Event<'_>) -> bool {
        self.0.event_enabled(event)
    }
    fn event(&self, event: &tracing::Event<'_>) {
        self.0.event(event)
    }
    fn enter(&self, span: &tracing::span::Id) {
        self.0.enter(span)
    }
    fn exit(&self, span: &tracing::span::Id) {
        self.0.exit(span)
    }
    fn clone_span(&self, id: &tracing::span::Id) -> tracing::span::Id {
        self.0.clone_span(id)
    }
    fn try_close(&self, id: tracing::span::Id) -> bool {
        let depth = CLOSE_DEPTH.with(|d| d.replace(d.get() + 1));
        if depth == 0 {
            CLOSE_CALL.with(|c| c.set(c.get() + 1));
        }
        let closed = self.0.try_close(id);
        CLOSE_DEPTH.with(|d| d.set(depth));
        closed
    }
    fn current_span(&self) -> tracing_core::span::Current {
        self.0.current_span()
    }
    unsafe fn downcast_raw(&self, id: std::any::TypeId) -> Option<*const ()> {
        if id == std::any::TypeId::of::<Self>() {
            return Some(self as *const Self as *const ());
        }
        // SAFETY: forwards the inner subscriber's own contract.
        unsafe { self.0.downcast_raw(id) }
    }
}

/// When a span ended, stamped by [`ScopeRoutingProcessor::on_end`] on the
/// thread that dropped its last handle: `seq` orders every span end of the
/// process, `nth` orders the ends of one `thread`, and `call` numbers the
/// outermost close (see [`CloseCalls`]) the span ended in on that thread.
#[derive(Clone, Copy, Debug)]
struct EndOrder {
    seq: i64,
    thread: i64,
    nth: i64,
    call: i64,
}

impl EndOrder {
    const SEQ: &'static str = "test_tracing.end_seq";
    const THREAD: &'static str = "test_tracing.end_thread";
    const NTH: &'static str = "test_tracing.end_nth";
    const CALL: &'static str = "test_tracing.end_call";

    fn stamp(span: &mut SpanData) {
        use std::sync::atomic::AtomicI64;
        use std::sync::atomic::Ordering;
        static ENDS: AtomicI64 = AtomicI64::new(0);
        static THREADS: AtomicI64 = AtomicI64::new(0);
        thread_local! {
            static THREAD: i64 = THREADS.fetch_add(1, Ordering::Relaxed);
            static NTH: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
        }
        let nth = NTH.with(|n| n.replace(n.get() + 1));
        let order = [
            (Self::SEQ, ENDS.fetch_add(1, Ordering::Relaxed)),
            (Self::THREAD, THREAD.with(|t| *t)),
            (Self::NTH, nth),
            (Self::CALL, CLOSE_CALL.with(|c| c.get())),
        ];
        span.attributes
            .extend(order.map(|(k, v)| opentelemetry::KeyValue::new(k, v)));
    }

    fn of(span: &SpanData) -> EndOrder {
        let get = |key: &str| -> i64 {
            match span.attributes.iter().find(|kv| kv.key.as_str() == key) {
                Some(opentelemetry::KeyValue {
                    value: opentelemetry::Value::I64(v),
                    ..
                }) => *v,
                other => panic!("{} carries no end order {key}: {other:?}", span.name),
            }
        };
        EndOrder {
            seq: get(Self::SEQ),
            thread: get(Self::THREAD),
            nth: get(Self::NTH),
            call: get(Self::CALL),
        }
    }
}

/// Asserts that no handle holds an interaction root past its release: each of
/// `roots` (all finished) ended when the last span under it or the latency
/// registry let it go. `Err` names a superseded root whose superseding close
/// has not finished yet: read the spans again.
///
/// A released root ends in the close of its last child, right after that
/// child: a [`ROOT_HOLDERS`] stage or its own `interaction.visible` /
/// `interaction.retired` close span, which the registry builds before it drops
/// its handle. A root that ends in a close call of its own was held by a stray
/// handle. A superseded root instead ends before the
/// `interaction.visible` close of a later root of the same name on its block.
/// The check reads the order of span ends (see [`EndOrder`]), never when a read
/// of the collector first saw a span.
pub fn check_roots_released(spans: &[SpanData], roots: &[&SpanData]) -> Result<(), String> {
    const VISIBLE: &str = "interaction.visible";
    const RETIRED: &str = "interaction.retired";
    let by_end: HashMap<(i64, i64), &SpanData> = spans
        .iter()
        .map(|s| {
            let end = EndOrder::of(s);
            ((end.thread, end.nth), s)
        })
        .collect();
    let children = |root: &SpanData| -> Vec<&SpanData> {
        spans
            .iter()
            .filter(|s| s.parent_span_id == root.span_context.span_id())
            .collect()
    };
    let ends_under = |root: &SpanData| -> Vec<(String, String, i64)> {
        let mut ids = vec![root.span_context.span_id()];
        let mut out = vec![];
        while let Some(id) = ids.pop() {
            for s in spans.iter().filter(|s| s.parent_span_id == id) {
                ids.push(s.span_context.span_id());
                let parent = spans
                    .iter()
                    .find(|p| p.span_context.span_id() == id)
                    .map_or(root.name.to_string(), |p| p.name.to_string());
                out.push((parent, s.name.to_string(), EndOrder::of(s).seq));
            }
        }
        out.push((String::new(), root.name.to_string(), EndOrder::of(root).seq));
        out.sort_by_key(|e| e.2);
        out
    };
    for root in roots {
        let end = EndOrder::of(root);
        let before = by_end.get(&(end.thread, end.nth - 1)).copied();
        if before.is_some_and(|s| {
            EndOrder::of(s).call == end.call
                && (ROOT_HOLDERS.contains(&s.name.as_ref())
                    || [VISIBLE, RETIRED].contains(&s.name.as_ref()))
        }) {
            continue;
        }
        if !children(root)
            .iter()
            .any(|s| [VISIBLE, RETIRED].contains(&s.name.as_ref()))
        {
            let superseded_by = roots
                .iter()
                .filter(|later| {
                    later.name == root.name
                        && later.start_time > root.start_time
                        && span_attr(later, "block") == span_attr(root, "block")
                })
                .flat_map(|later| children(later))
                .filter(|s| s.name == VISIBLE)
                .map(|s| EndOrder::of(s).seq)
                .min()
                .ok_or_else(|| {
                    format!(
                        "{} on {:?} has no close, no retire, and no finished later root that supersedes it; ends under it: {:?}",
                        root.name,
                        span_attr(root, "block"),
                        ends_under(root)
                    )
                })?;
            if end.seq < superseded_by {
                continue;
            }
        }
        panic!(
            "{} on {:?} ended after its release and the end of every span under it, on its thread after {:?}: a handle holds it past its close; span ends under it (name, seq): {:?}",
            root.name,
            span_attr(root, "block"),
            before.map(|s| s.name.to_string()),
            ends_under(root)
        );
    }
    Ok(())
}
