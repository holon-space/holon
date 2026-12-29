//! What each phase of a start costs: CPU of the whole process, wall time, and
//! the spans (SQL statements, file ingests, projection passes) it opened.
//!
//! A phase is a span named in [`PHASES`]. Every moment belongs to the phase
//! that started last and is still open; when that phase only waits, to the
//! background phase that started last, if one is open. CPU that a task uses
//! outside of its own phase goes to the phase that has that moment. So the CPU
//! of a waiting row is work of the product that has no phase of its own.
//!
//! Disarmed, the layer costs one atomic load per span.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use tracing::Subscriber;
use tracing::field::Field;
use tracing::field::Visit;
use tracing::span::Attributes;
use tracing::span::Id;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Work,
    /// Waits for work that runs in other tasks.
    Waits,
    /// Work in a task of its own, beside the start.
    Background,
}

/// `boot.*` is the harness, everything else is the product.
pub const PHASES: [(&str, Class); 39] = [
    ("boot.session", Class::Work),
    ("boot.compose", Class::Work),
    ("boot.finish", Class::Work),
    ("boot.align_focus", Class::Work),
    ("boot.observe", Class::Work),
    ("di.open_and_register_core", Class::Work),
    ("di.setup", Class::Work),
    ("di.resolve_engine", Class::Work),
    ("di.schema_module", Class::Work),
    ("di.create_initialized_engine", Class::Work),
    ("di.preload_startup_views", Class::Work),
    ("di.factory.FrontendSession", Class::Work),
    ("di.factory.FrontendSession.resolve_engine", Class::Work),
    (
        "di.factory.FrontendSession.start_integration_supervisor",
        Class::Work,
    ),
    (
        "di.factory.FrontendSession.transition_to_ready",
        Class::Work,
    ),
    (
        "di.factory.FrontendSession.redeclare_stored_types",
        Class::Work,
    ),
    (
        "di.factory.FrontendSession.project_integration_state",
        Class::Work,
    ),
    (
        "di.factory.FrontendSession.start_action_watchers",
        Class::Work,
    ),
    ("boot.rest", Class::Waits),
    ("boot.layout_seed", Class::Waits),
    ("boot.converge", Class::Waits),
    ("boot.wait_backlog", Class::Waits),
    (
        "di.factory.FrontendSession.seed_default_layout",
        Class::Waits,
    ),
    ("di.factory.FrontendSession.post_ready", Class::Waits),
    ("seed_default_layout", Class::Background),
    ("vault.startup.file_watcher_new_unarmed", Class::Background),
    ("org.startup.controller_initialize", Class::Background),
    ("org.initial_scan.parallel_read", Class::Background),
    ("org.initial_scan.ingest", Class::Background),
    ("FileSyncController.ingest_backlog_file", Class::Background),
    ("org.ingest_file", Class::Background),
    ("org.on_block_feed", Class::Background),
    ("org.on_block_changed", Class::Background),
    ("org.poll_external_changes", Class::Background),
    ("org.poll_tracked_files", Class::Background),
    ("org.poll_new_files", Class::Background),
    ("provider.orgmode.sync_changes", Class::Background),
    ("loro.projection_pass", Class::Background),
    ("share_rehydration", Class::Background),
];

fn phase_named(name: &str) -> Option<(&'static str, Class)> {
    PHASES.into_iter().find(|(phase, _)| *phase == name)
}

fn label(phase: &str) -> &'static str {
    match (phase.starts_with("boot."), phase_named(phase)) {
        (_, None) => "outside of every phase",
        (true, Some((_, Class::Waits))) => "harness waits, CPU is product work without a phase",
        (true, Some(_)) => "harness",
        (false, Some((_, Class::Waits))) => "product waits, CPU is product work without a phase",
        (false, Some(_)) => "product",
    }
}

/// The time outside of every phase.
pub const UNATTRIBUTED: &str = "unattributed";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cost {
    pub cpu_us: u64,
    pub wall_us: u64,
}

impl Cost {
    fn add_since(&mut self, from: Cost, to: Cost) {
        self.cpu_us += to.cpu_us - from.cpu_us;
        self.wall_us += to.wall_us - from.wall_us;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhaseCosts {
    pub phases: BTreeMap<&'static str, Cost>,
    /// How many spans of each kind started in each phase.
    pub spans: BTreeMap<(&'static str, String), u64>,
    /// The phases that did not close before the end.
    pub open_at_end: Vec<&'static str>,
}

impl PhaseCosts {
    /// Tab-separated lines: the whole start on its own clocks, then one line
    /// for each phase, each kind of span and each phase that is still open.
    pub fn lines(&self, start: &str, whole: Cost) -> String {
        let profile = if cfg!(debug_assertions) {
            "test, debug assertions on"
        } else {
            "optimized, debug assertions off"
        };
        let whole = format!(
            "[boot phases]\tprofile\t{start}\t{profile}\n[boot phases]\twhole\t{start}\t{}\t{}\n",
            whole.cpu_us, whole.wall_us
        );
        let phases = self.phases.iter().map(|(phase, cost)| {
            format!(
                "[boot phases]\tcost\t{start}\t{phase}\t{}\t{}\t{}\n",
                cost.cpu_us,
                cost.wall_us,
                label(phase)
            )
        });
        let spans = self.spans.iter().map(|((phase, span), n)| {
            format!("[boot phases]\tspan\t{start}\t{phase}\t{span}\t{n}\n")
        });
        let open = self
            .open_at_end
            .iter()
            .map(|phase| format!("[boot phases]\topen at end\t{start}\t{phase}\n"));
        std::iter::once(whole)
            .chain(phases)
            .chain(spans)
            .chain(open)
            .collect()
    }
}

#[derive(Debug, Default)]
struct Ledger {
    open: Vec<(u64, (&'static str, Class))>,
    last: Cost,
    last_query_us: u64,
    costs: PhaseCosts,
}

impl Ledger {
    fn new(now: Cost) -> Self {
        Self {
            last: now,
            last_query_us: now.wall_us,
            ..Self::default()
        }
    }

    fn current(&self) -> &'static str {
        let newest = self.open.iter().rev().map(|(_, phase)| *phase);
        let owner = match newest.clone().next() {
            Some((_, Class::Waits)) => newest
                .clone()
                .find(|(_, class)| *class == Class::Background)
                .or(newest.clone().next()),
            other => other,
        };
        owner.map_or(UNATTRIBUTED, |(phase, _)| phase)
    }

    fn charge(&mut self, now: Cost) {
        let phase = self.current();
        self.costs
            .phases
            .entry(phase)
            .or_default()
            .add_since(self.last, now);
        self.last = now;
    }

    fn started(&mut self, span: u64, phase: (&'static str, Class), now: Cost) {
        self.charge(now);
        self.open.push((span, phase));
    }

    /// Also takes the close of a span that started before the ledger did.
    fn closed(&mut self, span: u64, now: Cost) {
        if let Some(at) = self.open.iter().position(|(id, _)| *id == span) {
            self.charge(now);
            self.open.remove(at);
        }
    }

    fn opened_span(&mut self, kind: String) {
        *self.costs.spans.entry((self.current(), kind)).or_default() += 1;
    }

    fn finish(mut self, now: Cost) -> PhaseCosts {
        self.charge(now);
        self.costs.open_at_end = self.open.iter().map(|(_, (phase, _))| *phase).collect();
        self.costs
    }
}

/// Where the layer writes and [`measure`] reads.
#[derive(Debug)]
pub struct Meter {
    armed: AtomicBool,
    ledger: Mutex<Option<(Instant, Ledger)>>,
}

/// The meter of the layer that `test_tracing` installs.
pub static METER: Meter = Meter::new();

fn process_cpu_us() -> u64 {
    // SAFETY: `getrusage` fills the struct it is given; all-zero is valid.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, &mut usage), 0);
        usage
    };
    [usage.ru_utime, usage.ru_stime]
        .iter()
        .map(|t| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64)
        .sum()
}

fn now(began: Instant) -> Cost {
    Cost {
        cpu_us: process_cpu_us(),
        wall_us: began.elapsed().as_micros() as u64,
    }
}

impl Meter {
    const fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            ledger: Mutex::new(None),
        }
    }

    fn with_ledger<T>(&self, act: impl FnOnce(&mut Ledger, Cost) -> T) -> Option<T> {
        let mut ledger = self.ledger.lock().expect("boot phase ledger poisoned");
        ledger.as_mut().map(|(began, ledger)| {
            // Read under the lock: the ledger takes its times in order.
            let now = now(*began);
            act(ledger, now)
        })
    }

    fn measure<T>(&self, start: impl FnOnce() -> T) -> (T, PhaseCosts) {
        let began = Instant::now();
        let before = self
            .ledger
            .lock()
            .expect("boot phase ledger poisoned")
            .replace((began, Ledger::new(now(began))));
        assert!(before.is_none(), "two starts are measured at once");
        self.armed.store(true, Ordering::Release);
        let out = start();
        self.armed.store(false, Ordering::Release);
        let (began, ledger) = self
            .ledger
            .lock()
            .expect("boot phase ledger poisoned")
            .take()
            .expect("the ledger of this start");
        (out, ledger.finish(now(began)))
    }
}

/// Blocks inside [`print_costs`] until no query has started for `quiet`, so
/// that the costs hold the background work of the start. The quiet time itself
/// is part of the wall time of `boot.rest`.
pub fn wait_for_rest(quiet: Duration) {
    let _rest = tracing::info_span!("boot.rest").entered();
    let began = Instant::now();
    loop {
        let since_query = METER
            .with_ledger(|ledger, now| now.wall_us - ledger.last_query_us)
            .expect("a start is measured");
        if since_query >= quiet.as_micros() as u64 {
            return;
        }
        assert!(
            began.elapsed() < Duration::from_secs(120),
            "the start still sends queries after 120 s"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs `start` and prints what its phases cost. The costs are of the whole
/// process, so nothing else may run in it. The whole is taken apart from the
/// ledger, so that the sum of the phases can be checked against it.
pub fn print_costs<T>(name: &str, start: impl FnOnce() -> T) -> T {
    let began = Instant::now();
    let cpu_before = process_cpu_us();
    let (out, costs) = METER.measure(start);
    let whole = Cost {
        cpu_us: process_cpu_us() - cpu_before,
        wall_us: began.elapsed().as_micros() as u64,
    };
    eprint!("{}", costs.lines(name, whole));
    out
}

/// The kind of a span: its name, and the first words of its statement or the
/// mode of its projection pass.
struct Kind(String);

impl Visit for Kind {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let text = format!("{value:?}");
        match field.name() {
            "sql" => {
                let words: Vec<&str> = text.trim_matches('"').split_whitespace().take(3).collect();
                self.0 = format!("{} {}", self.0, words.join(" "));
            }
            "mode" => self.0 = format!("{} {text}", self.0),
            _ => {}
        }
    }
}

pub struct BootPhaseLayer(pub &'static Meter);

impl<S: Subscriber + for<'a> LookupSpan<'a>> tracing_subscriber::Layer<S> for BootPhaseLayer {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, _ctx: Context<'_, S>) {
        if !self.0.armed.load(Ordering::Acquire) {
            return;
        }
        let name = attrs.metadata().name();
        if let Some(phase) = phase_named(name) {
            self.0
                .with_ledger(|ledger, now| ledger.started(id.into_u64(), phase, now));
            return;
        }
        let mut kind = Kind(name.to_string());
        attrs.record(&mut kind);
        self.0.with_ledger(|ledger, now| {
            if name == "query" {
                ledger.last_query_us = now.wall_us;
            }
            ledger.opened_span(kind.0);
        });
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if !self.0.armed.load(Ordering::Acquire) {
            return;
        }
        let name = ctx.span(&id).expect("a closing span is registered").name();
        if phase_named(name).is_some() {
            self.0
                .with_ledger(|ledger, now| ledger.closed(id.into_u64(), now));
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[derive(Debug, Clone)]
    enum Step {
        Start(usize),
        /// Closes the open phase at this place, counted round.
        Close(usize),
        Span,
        Work(Cost),
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            (0..PHASES.len()).prop_map(Step::Start),
            any::<usize>().prop_map(Step::Close),
            Just(Step::Span),
            (0..1000u64, 0..1000u64)
                .prop_map(|(cpu_us, wall_us)| Step::Work(Cost { cpu_us, wall_us })),
        ]
    }

    /// The row that has the moment while the phases `open` (start number to
    /// place in [`PHASES`]) are open.
    fn owner(open: &BTreeMap<u64, usize>) -> &'static str {
        let newest_of = |class: Option<Class>| {
            open.iter()
                .filter(|(_, phase)| class.is_none_or(|class| PHASES[**phase].1 == class))
                .max_by_key(|(number, _)| **number)
                .map(|(_, phase)| PHASES[*phase])
        };
        match (newest_of(None), newest_of(Some(Class::Background))) {
            (None, _) => UNATTRIBUTED,
            (Some((_, Class::Waits)), Some((background, _))) => background,
            (Some((newest, _)), _) => newest,
        }
    }

    fn names(open: &BTreeMap<u64, usize>) -> Vec<&'static str> {
        open.values().map(|phase| PHASES[*phase].0).collect()
    }

    /// Opens a phase of the product or the harness by its place in this list.
    fn open_phase(at: usize, parent: Option<Id>) -> (usize, tracing::Span) {
        macro_rules! phases {
            ($($name:literal),*) => {{
                let open: Vec<(&str, fn(Option<Id>) -> tracing::Span)> =
                    vec![$(($name, |parent| tracing::info_span!(parent: parent, $name))),*];
                let (name, open) = open[at % open.len()];
                let place = PHASES.iter().position(|(phase, _)| *phase == name);
                (place.expect("a phase of the table"), open(parent))
            }};
        }
        phases!(
            "boot.session",
            "boot.layout_seed",
            "boot.converge",
            "di.factory.FrontendSession",
            "org.ingest_file",
            "seed_default_layout"
        )
    }

    #[derive(Debug, Clone)]
    enum SpanStep {
        /// `under` picks the parent from the spans that are held.
        Open {
            phase: usize,
            under: Option<usize>,
            other_thread: bool,
        },
        LetGo {
            at: usize,
            other_thread: bool,
        },
        Query {
            under: Option<usize>,
            other_thread: bool,
        },
    }

    fn span_step() -> impl Strategy<Value = SpanStep> {
        let under = || proptest::option::of(any::<usize>());
        prop_oneof![
            3 => (any::<usize>(), under(), any::<bool>()).prop_map(|(phase, under, other_thread)| {
                SpanStep::Open { phase, under, other_thread }
            }),
            2 => (any::<usize>(), any::<bool>())
                .prop_map(|(at, other_thread)| SpanStep::LetGo { at, other_thread }),
            3 => (under(), any::<bool>())
                .prop_map(|(under, other_thread)| SpanStep::Query { under, other_thread }),
        ]
    }

    /// Runs `act` with the same subscriber, on a new thread if asked.
    fn on_thread<T: Send>(other: bool, act: impl FnOnce() -> T + Send) -> T {
        if !other {
            return act();
        }
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        std::thread::scope(|scope| {
            scope
                .spawn(|| tracing::dispatcher::with_default(&dispatch, act))
                .join()
                .expect("the other thread")
        })
    }

    /// A span that is held, or that only its open children keep open.
    struct Held {
        phase: usize,
        parent: Option<u64>,
        span: Option<tracing::Span>,
    }

    /// Removes each span that nobody holds and that has no open child, as the
    /// registry does.
    fn close_unheld(open: &mut BTreeMap<u64, Held>) {
        while let Some(done) = open
            .iter()
            .find(|(number, held)| {
                held.span.is_none() && !open.values().any(|other| other.parent == Some(**number))
            })
            .map(|(number, _)| *number)
        {
            open.remove(&done);
        }
    }

    proptest! {
        /// Real spans, nested and on other threads, reach the row that the
        /// model names. The rule for costs is the one of the ledger, so this
        /// compares where the queries go and what is open at the end.
        #[test]
        fn real_spans_reach_the_row_of_the_model(
            steps in proptest::collection::vec(span_step(), 0..40),
        ) {
            use tracing_subscriber::layer::SubscriberExt as _;
            let meter: &'static Meter = Box::leak(Box::new(Meter::new()));
            let subscriber = tracing_subscriber::registry().with(BootPhaseLayer(meter));
            let mut open: BTreeMap<u64, Held> = BTreeMap::new();
            let mut spans: BTreeMap<(&'static str, String), u64> = BTreeMap::new();
            let phases = |open: &BTreeMap<u64, Held>| -> BTreeMap<u64, usize> {
                open.iter().map(|(number, held)| (*number, held.phase)).collect()
            };
            let ((), found) = tracing::subscriber::with_default(subscriber, || {
                meter.measure(|| {
                    for (number, step) in steps.into_iter().enumerate() {
                        let held: Vec<u64> = open
                            .iter()
                            .filter(|(_, held)| held.span.is_some())
                            .map(|(number, _)| *number)
                            .collect();
                        let pick = |at: usize| at.checked_rem(held.len()).map(|at| held[at]);
                        let id = |parent: Option<u64>| {
                            parent.and_then(|parent| open[&parent].span.as_ref().unwrap().id())
                        };
                        match step {
                            SpanStep::Open { phase, under, other_thread } => {
                                let parent = under.and_then(pick);
                                let parent_id = id(parent);
                                let (phase, span) =
                                    on_thread(other_thread, || open_phase(phase, parent_id));
                                open.insert(number as u64, Held { phase, parent, span: Some(span) });
                            }
                            SpanStep::LetGo { at, other_thread } => {
                                if let Some(number) = pick(at) {
                                    let span = open.get_mut(&number).unwrap().span.take();
                                    on_thread(other_thread, || drop(span));
                                    close_unheld(&mut open);
                                }
                            }
                            SpanStep::Query { under, other_thread } => {
                                let parent_id = id(under.and_then(pick));
                                on_thread(other_thread, || {
                                    drop(tracing::info_span!(parent: parent_id, "query", sql = "SELECT 1"))
                                });
                                let row = owner(&phases(&open));
                                *spans.entry((row, "query SELECT 1".into())).or_default() += 1;
                            }
                        }
                    }
                })
            });
            prop_assert_eq!(found.spans, spans);
            prop_assert_eq!(found.open_at_end, names(&phases(&open)));
        }
    }

    proptest! {
        /// The model gives each piece of work, when it happens, to one of the
        /// open phases by their start numbers.
        #[test]
        fn each_piece_of_work_goes_to_the_open_phase_that_started_last(
            steps in proptest::collection::vec(step(), 0..60),
        ) {
            let mut now = Cost { cpu_us: 7, wall_us: 3 };
            let mut ledger = Ledger::new(now);
            let mut open: BTreeMap<u64, usize> = BTreeMap::new();
            let mut costs: BTreeMap<&'static str, Cost> = BTreeMap::new();
            let mut spans: BTreeMap<(&'static str, String), u64> = BTreeMap::new();
            for (number, step) in steps.into_iter().enumerate() {
                let current = owner(&open);
                match step {
                    Step::Start(phase) => {
                        ledger.started(number as u64, PHASES[phase], now);
                        open.insert(number as u64, phase);
                    }
                    Step::Close(at) => {
                        if let Some(at) = at.checked_rem(open.len()) {
                            let id = *open.keys().nth(at).unwrap();
                            open.remove(&id);
                            ledger.closed(id, now);
                        }
                    }
                    Step::Span => {
                        ledger.opened_span("query SELECT".into());
                        *spans.entry((current, "query SELECT".into())).or_default() += 1;
                    }
                    Step::Work(work) => {
                        now.cpu_us += work.cpu_us;
                        now.wall_us += work.wall_us;
                        let cost = costs.entry(current).or_default();
                        cost.cpu_us += work.cpu_us;
                        cost.wall_us += work.wall_us;
                    }
                }
            }
            let mut found = ledger.finish(now);
            found.phases.retain(|_, cost| *cost != Cost::default());
            costs.retain(|_, cost| *cost != Cost::default());
            prop_assert_eq!(found, PhaseCosts { phases: costs, spans, open_at_end: names(&open) });
        }
    }
}
