//! What each phase of a start costs: CPU of the whole process, wall time, and
//! the spans (SQL statements, file ingests, projection passes) it opened.
//!
//! A phase is a span named in [`PHASES`]. Every moment belongs to the phase
//! that started last and is still open, so the shares of one start add up to
//! the whole. CPU that a background task uses goes to the phase that runs at
//! that moment, not to the phase that spawned the task.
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

/// `boot.*` is work of the harness, `di.*` is work of the product.
pub const PHASES: [&str; 22] = [
    "boot.rest",
    "boot.session",
    "boot.layout_seed",
    "boot.converge",
    "boot.wait_backlog",
    "boot.compose",
    "boot.finish",
    "boot.align_focus",
    "boot.observe",
    "di.open_and_register_core",
    "di.setup",
    "di.resolve_engine",
    "di.schema_module",
    "di.create_initialized_engine",
    "di.preload_startup_views",
    "di.factory.FrontendSession",
    "di.factory.FrontendSession.resolve_engine",
    "di.factory.FrontendSession.start_integration_supervisor",
    "di.factory.FrontendSession.transition_to_ready",
    "di.factory.FrontendSession.redeclare_stored_types",
    "di.factory.FrontendSession.project_integration_state",
    "di.factory.FrontendSession.post_ready",
];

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
}

impl PhaseCosts {
    /// One tab-separated line for each phase and each kind of span.
    pub fn lines(&self, start: &str) -> String {
        let phases = self.phases.iter().map(|(phase, cost)| {
            format!(
                "[boot phases]\tcost\t{start}\t{phase}\t{}\t{}\n",
                cost.cpu_us, cost.wall_us
            )
        });
        let spans = self.spans.iter().map(|((phase, span), n)| {
            format!("[boot phases]\tspan\t{start}\t{phase}\t{span}\t{n}\n")
        });
        phases.chain(spans).collect()
    }
}

#[derive(Debug, Default)]
struct Ledger {
    open: Vec<(u64, &'static str)>,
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
        self.open.last().map_or(UNATTRIBUTED, |(_, phase)| phase)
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

    fn started(&mut self, span: u64, phase: &'static str, now: Cost) {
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
        self.costs
    }
}

static ARMED: AtomicBool = AtomicBool::new(false);
static LEDGER: Mutex<Option<(Instant, Ledger)>> = Mutex::new(None);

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

fn with_ledger<T>(act: impl FnOnce(&mut Ledger, Cost) -> T) -> Option<T> {
    let mut ledger = LEDGER.lock().expect("boot phase ledger poisoned");
    ledger.as_mut().map(|(began, ledger)| {
        // Read under the lock: the ledger takes its times in order.
        let now = now(*began);
        act(ledger, now)
    })
}

/// Blocks inside [`measure`] until no query has started for `quiet`, so that
/// the costs hold the background work of the start. The quiet time itself is
/// part of the wall time of `boot.rest`.
pub fn wait_for_rest(quiet: Duration) {
    let _rest = tracing::info_span!("boot.rest").entered();
    let began = Instant::now();
    loop {
        let since_query = with_ledger(|ledger, now| now.wall_us - ledger.last_query_us)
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

/// Runs `start` and returns what its phases cost. The costs are of the whole
/// process, so nothing else may run in it.
pub fn measure<T>(start: impl FnOnce() -> T) -> (T, PhaseCosts) {
    let began = Instant::now();
    let before = LEDGER
        .lock()
        .expect("boot phase ledger poisoned")
        .replace((began, Ledger::new(now(began))));
    assert!(before.is_none(), "two starts are measured at once");
    ARMED.store(true, Ordering::Release);
    let out = start();
    ARMED.store(false, Ordering::Release);
    let (began, ledger) = LEDGER
        .lock()
        .expect("boot phase ledger poisoned")
        .take()
        .expect("the ledger of this start");
    (out, ledger.finish(now(began)))
}

/// The kind of a span: its name, and the first words of its statement or the
/// mode of its projection pass.
struct Kind(String);

impl Visit for Kind {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let text = format!("{value:?}");
        match field.name() {
            "sql" => {
                let words: Vec<&str> = text
                    .trim_start_matches('"')
                    .split_whitespace()
                    .take(3)
                    .collect();
                self.0 = format!("{} {}", self.0, words.join(" "));
            }
            "mode" => self.0 = format!("{} {text}", self.0),
            _ => {}
        }
    }
}

pub struct BootPhaseLayer;

impl<S: Subscriber + for<'a> LookupSpan<'a>> tracing_subscriber::Layer<S> for BootPhaseLayer {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, _ctx: Context<'_, S>) {
        if !ARMED.load(Ordering::Acquire) {
            return;
        }
        let name = attrs.metadata().name();
        if let Some(phase) = PHASES.iter().find(|phase| **phase == name) {
            with_ledger(|ledger, now| ledger.started(id.into_u64(), phase, now));
            return;
        }
        let mut kind = Kind(name.to_string());
        attrs.record(&mut kind);
        with_ledger(|ledger, now| {
            if name == "query" {
                ledger.last_query_us = now.wall_us;
            }
            ledger.opened_span(kind.0);
        });
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if !ARMED.load(Ordering::Acquire) {
            return;
        }
        let name = ctx.span(&id).expect("a closing span is registered").name();
        if PHASES.contains(&name) {
            with_ledger(|ledger, now| ledger.closed(id.into_u64(), now));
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

    proptest! {
        /// The model gives each piece of work, when it happens, to the open
        /// phase with the highest start number.
        #[test]
        fn each_piece_of_work_goes_to_the_open_phase_that_started_last(
            steps in proptest::collection::vec(step(), 0..60),
        ) {
            let mut now = Cost { cpu_us: 7, wall_us: 3 };
            let mut ledger = Ledger::new(now);
            let mut open: BTreeMap<u64, &'static str> = BTreeMap::new();
            let mut costs: BTreeMap<&'static str, Cost> = BTreeMap::new();
            let mut spans: BTreeMap<(&'static str, String), u64> = BTreeMap::new();
            for (number, step) in steps.into_iter().enumerate() {
                let current = open.last_key_value().map_or(UNATTRIBUTED, |(_, phase)| *phase);
                match step {
                    Step::Start(phase) => {
                        ledger.started(number as u64, PHASES[phase], now);
                        open.insert(number as u64, PHASES[phase]);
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
            prop_assert_eq!(found, PhaseCosts { phases: costs, spans });
        }
    }
}
