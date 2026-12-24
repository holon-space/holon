//! Random cases of several files.

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::Config;
use proptest::test_runner::RngSeed;
use proptest::test_runner::TestRunner;

use super::super::property::random_seed;
use super::check::Case;
use super::check::Stats;
use super::check::WAITS;
use super::*;

/// The names of page files.
pub const NAMES: [&str; 6] = [
    "a.outline",
    "b.outline",
    "c.outline",
    "f/d.outline",
    "f/e.outline",
    "g/d.outline",
];
const RUNNERS: usize = 32;
const THREADS: usize = 4;
/// So many tries make the smallest case of a class smaller.
const TRIES: usize = 60;
/// No smaller case is looked for after this time of the test.
const LIMIT: Duration = Duration::from_secs(45);

/// See [`Files::name`].
fn name() -> impl Strategy<Value = &'static str> {
    prop::sample::select(&["#0", "#1", "#2"][..])
}

fn another() -> impl Strategy<Value = &'static str> {
    prop::sample::select(&["*0", "*1"][..])
}

fn free() -> impl Strategy<Value = &'static str> {
    prop::sample::select(&["+0", "+1", "+2", "+3"][..])
}

fn page() -> impl Strategy<Value = &'static str> {
    prop::sample::select(&["@0", "@1", "@2"][..])
}

/// One of an old file, two that are free, and one with two words.
fn title() -> impl Strategy<Value = &'static str> {
    prop::sample::select(&["a", "c", "d", "c more"][..])
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => Just(Op::Append),
        1 => Just(Op::Replace),
        3 => Just(Op::Add),
        1 => Just(Op::AddBelow),
        1 => Just(Op::Delete),
    ]
}

fn shift() -> impl Strategy<Value = Shift> {
    (0..8_usize, 1..=3_usize, 0..5_usize).prop_map(|(at, count, to)| Shift { at, count, to })
}

fn carried() -> impl Strategy<Value = Step> {
    let what = prop_oneof![
        2 => Just(CarryWhat::CutAlone),
        2 => Just(CarryWhat::CutWithAllBelow),
        1 => Just(CarryWhat::Copy),
    ];
    let between = prop_oneof![Just(0), 1..10_usize];
    (
        name(),
        0..8_usize,
        another(),
        0..8_usize,
        what,
        any::<bool>(),
        between,
    )
        .prop_map(|(from, at, to, to_at, what, paste_first, between)| {
            Step::Carry(Carried {
                from,
                at,
                to,
                to_at,
                what,
                paste_first,
                between,
            })
        })
}

fn persons_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        5 => (name(), op(), 0..8_usize).prop_map(|(n, op, at)| Step::Edit(n, op, at)),
        5 => carried(),
        2 => (name(), shift()).prop_map(|(n, s)| Step::ShiftIn(n, s)),
        3 => (name(), prop_oneof![3 => free(), 1 => another()])
            .prop_map(|(a, b)| Step::Rename(a, b)),
        1 => (name(), another()).prop_map(|(a, b)| Step::Exchange(a, b)),
        1 => (name(), free()).prop_map(|(a, b)| Step::CopyFile(a, b)),
        1 => name().prop_map(Step::DeleteFile),
        1 => Just(Step::RenameFolder("f", "g")),
        1 => name().prop_map(|n| Step::Readable(n, false)),
        5 => (page(), op(), 0..8_usize).prop_map(|(p, op, at)| Step::Holon(p, op, at)),
        2 => (page(), shift()).prop_map(|(p, s)| Step::ShiftHolon(p, s)),
        3 => (page(), 0..8_usize, page(), 0..8_usize)
            .prop_map(|(page, at, to, to_at)| Step::Move { page, at, to, to_at }),
        1 => page().prop_map(Step::DeletePage),
        1 => (page(), title()).prop_map(|(p, t)| Step::Name(p, t)),
        1 => Just(Step::BringBack),
        1 => Just(Step::Checkout(true)),
        1 => title().prop_map(Step::NewPage),
        2 => (title(), 0..8_usize).prop_map(|(t, at)| Step::NewPageBelow("@0", t, at)),
        2 => (free(), prop::option::weighted(0.4, Just("n1")))
            .prop_map(|(name, page)| Step::NewFile(name, page)),
    ]
}

/// What Holon does not read in comes before this step and goes before that one.
fn not_read() -> impl Strategy<Value = Option<(Step, usize, usize)>> {
    let what = prop_oneof![
        2 => name().prop_map(|n| Step::Conflict(n, true)),
        2 => name().prop_map(|n| Step::Placeholder(n, true)),
        1 => Just(Step::Closed("f", true)),
    ];
    prop::option::weighted(0.35, (what, 0..8_usize, 1..14_usize))
}

fn case() -> impl Strategy<Value = Case> {
    let place = prop_oneof![1 => Just(LAST), 3 => 0..8_usize];
    let order = prop::collection::vec(place, 1..8);
    let machine = prop_oneof![
        Just(Step::Lose),
        Just(Step::Hang),
        (0..3_usize).prop_map(Step::Crash),
    ];
    let gap = prop_oneof![
        1 => Just(None),
        2 => (1..12_usize).prop_map(|n| Some(Step::Go(n))),
        1 => (0..=20_u64).prop_map(|ms| Some(Step::Wait(ms))),
    ];
    let step = (persons_step(), gap, prop::bool::weighted(0.3));
    (
        any::<bool>(),
        prop::collection::vec(order, 2),
        prop::bool::weighted(0.6),
        prop::option::weighted(0.25, (machine, 0..14_usize)),
        prop::collection::vec(step, 6..=10),
        0..14_usize,
        not_read(),
    )
        .prop_map(|(org, orders, at_once, machine, drawn, later, not_read)| {
            let mut steps = Vec::new();
            let mut readable = None;
            let mut out = false;
            for (n, (step, gap, rest)) in drawn.into_iter().enumerate() {
                if let Some((what, from, more)) = not_read {
                    if from == n {
                        if let Step::Closed(..) = what {
                            steps.extend([Step::Rename("#0", "f/d.outline"), Step::Rest]);
                        }
                        steps.push(what);
                    } else if from + more == n {
                        steps.push(match what {
                            Step::Conflict(..) => Step::Conflict("", false),
                            Step::Placeholder(..) => Step::Placeholder("", false),
                            _ => Step::Closed("f", false),
                        });
                    }
                }
                if let Step::RenameFolder(folder, _) = step {
                    let into = if folder == "f" {
                        "f/d.outline"
                    } else {
                        "g/d.outline"
                    };
                    steps.extend([Step::Rename("#0", into), Step::Rest]);
                }
                match step {
                    Step::Checkout(_) => {
                        out = !out;
                        steps.push(Step::Checkout(out));
                    }
                    Step::BringBack => {
                        let gap = [Step::Go(later), Step::Rest][usize::from(rest)];
                        steps.extend([Step::DeleteFile("#0"), gap, step]);
                    }
                    // The person deletes or cuts the line above the new page.
                    Step::NewPageBelow(_, _, at) => {
                        steps.push(step);
                        steps.extend(rest.then_some(Step::Rest));
                        steps.push(match later % 2 {
                            0 => Step::Edit("#0", Op::Delete, at),
                            _ => Step::Carry(Carried {
                                from: "#0",
                                at,
                                to: "*0",
                                to_at: later,
                                what: CarryWhat::CutWithAllBelow,
                                paste_first: at % 2 == 0,
                                between: later,
                            }),
                        });
                    }
                    step => steps.push(step),
                }
                if matches!(step, Step::Readable(..)) {
                    readable = Some(n + later % 6);
                }
                if readable.is_some_and(|at| at <= n) {
                    readable = None;
                    steps.push(Step::Readable("!0", true));
                }
                steps.extend(gap.filter(|_| !at_once));
                steps.extend(machine.filter(|(_, at)| *at == n).map(|(step, _)| step));
                steps.extend(rest.then_some(Step::Rest));
            }
            Case { org, orders, steps }
        })
}

/// Takes steps out as long as the case has a red of the same class.
fn smaller(mut case: Case, class: &str, begin: Instant) -> Case {
    let mut tries = 0;
    let mut at = 0;
    while at < case.steps.len() && tries < TRIES && begin.elapsed() < LIMIT {
        let mut less = case.clone();
        less.steps.remove(at);
        tries += 1;
        match Stats::default().try_case(&less) {
            Err(red) if red.class == class => case = less,
            _ => at += 1,
        }
    }
    case
}

/// Each of these must come up in a run of the whole number of cases.
const MUST_COME: [&str; 40] = [
    "Conflict",
    "Placeholder",
    "Closed",
    "END notice SyncConflictFile",
    "END notice NotOnThisDisk",
    "REST beside a folder that nobody can list",
    "NewPageBelow",
    LEFT,
    "Name",
    "BringBack",
    "Checkout",
    "NewFile",
    "NewPage",
    "END a page is new in Holon",
    "END a new file has a page",
    "Edit",
    "Carry",
    "Rename",
    "Exchange",
    "CopyFile",
    "DeleteFile",
    "RenameFolder",
    "Readable",
    "ShiftIn",
    "ShiftHolon",
    "Holon",
    "Move",
    "DeletePage",
    "Lose",
    "Hang",
    "Crash",
    "Go",
    "Wait",
    "a read found no file",
    "END a page went",
    "END a line is on another page",
    "END a file has another name",
    "END notice KeptCopy",
    "REST beside a file that nobody can read",
    "REST beside a call that hangs",
];

/// Assures the nine rules over several files for orders and steps that nobody
/// wrote down.
#[test]
fn files_random_steps_keep_the_nine_rules() {
    let seed = random_seed();
    let cases = Config::default().cases;
    println!(
        "SEEDS {seed} to {}: RANDOM_SEED={seed} gives these again",
        seed + RUNNERS as u64 - 1
    );
    let begin = Instant::now();
    let next = AtomicUsize::new(0);
    let work = || {
        let mut stats = Stats::default();
        loop {
            let at = next.fetch_add(1, Ordering::Relaxed);
            if at >= RUNNERS {
                return stats;
            }
            let mut runner = TestRunner::new(Config {
                failure_persistence: None,
                rng_seed: RngSeed::Fixed(seed + at as u64),
                ..Config::default()
            });
            for _ in 0..cases.div_ceil(16) {
                stats.case(&case().new_tree(&mut runner).unwrap().current());
            }
        }
    };
    let mut stats = Stats::default();
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS).map(|_| scope.spawn(work)).collect();
        for thread in threads {
            stats.merge(thread.join().unwrap());
        }
    });
    println!("the draw took {:.1} s", begin.elapsed().as_secs_f64());
    for (class, (_, case, red)) in &mut stats.reds {
        if !class.starts_with(WAITS) {
            *case = smaller(case.clone(), class, begin);
            *red = Stats::default().try_case(case).unwrap_err();
        }
    }
    println!(
        "with the smaller cases {:.1} s",
        begin.elapsed().as_secs_f64()
    );
    let never = |what: &&str| !stats.done.contains_key(*what);
    let never: Vec<_> = MUST_COME.into_iter().filter(never).collect();
    println!("never came: {never:?}");
    let idle = |(step, count): (&String, &u64)| {
        let step = step.strip_suffix(" did nothing")?;
        (stats.done.get(step).unwrap_or(&0) < count).then(|| step.to_string())
    };
    let idle: Vec<_> = stats.done.iter().filter_map(idle).collect();
    println!("mostly nothing to do: {idle:?}");
    stats.report();
    if cases >= 256 {
        assert!(never.is_empty(), "never came: {never:?}");
        assert!(idle.is_empty(), "mostly nothing to do: {idle:?}");
        let (cases, full) = stats.at_once;
        assert!(3 * full >= cases, "{full} of {cases} at once are compared");
    }
}
