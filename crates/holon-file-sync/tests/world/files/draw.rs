//! Random cases of several files.

use std::sync::Mutex;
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
use super::super::records::MOST_LOST;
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
/// A case takes milliseconds: one that runs longer never ends.
const CASE_LIMIT: Duration = Duration::from_secs(60);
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
/// The last part of a title names the file.
fn title() -> impl Strategy<Value = &'static str> {
    prop::sample::select(&["a", "b", "c", "c more", "d", "n", "x/n"][..])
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
    let typed = prop_oneof![
        3 => Just(None),
        1 => (0..14_usize).prop_map(|go| Some(Typed::BeforeTheSaves(go))),
        1 => (0..14_usize).prop_map(|go| Some(Typed::BetweenTheSaves(go))),
        1 => (0..14_usize).prop_map(|go| Some(Typed::AfterTheSaves(go))),
    ];
    // Without another name it is a place of the same file.
    let to = prop::option::weighted(0.8, another());
    (
        name(),
        0..8_usize,
        to,
        0..8_usize,
        what,
        any::<bool>(),
        between,
        typed,
    )
        .prop_map(|(from, at, to, to_at, what, paste_first, between, typed)| {
            Step::Carry(Carried {
                from,
                at,
                to: to.unwrap_or(from),
                to_at,
                what,
                paste_first,
                between,
                typed,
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
        3 => (page(), title()).prop_map(|(p, title)| Step::Name(p, title)),
        1 => (page(), page()).prop_map(|(p, to)| Step::Under(p, to)),
        1 => Just(Step::BringBack),
        1 => (0..8_usize).prop_map(Step::SaveLate),
        1 => Just(Step::Checkout(true)),
        1 => title().prop_map(Step::NewPage),
        2 => (title(), 0..8_usize).prop_map(|(t, at)| Step::NewPageBelow("@0", t, at)),
        2 => (free(), prop::option::weighted(0.4, Just("n1")))
            .prop_map(|(name, page)| Step::NewFile(name, page)),
        2 => Just(Step::Switch),
        1 => Just(Step::Vault(false)),
        1 => title().prop_map(Step::EmptyPage),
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
        (1..=MOST_LOST).prop_map(Step::CrashOldRecords),
    ];
    let gap = prop_oneof![
        1 => Just(None),
        2 => (1..12_usize).prop_map(|n| Some(Step::Go(n))),
        1 => (0..=20_u64).prop_map(|ms| Some(Step::Wait(ms))),
    ];
    let step = (persons_step(), gap, prop::bool::weighted(0.3));
    (
        any::<bool>(),
        prop::bool::weighted(0.7),
        prop::collection::vec(order, 2),
        prop::bool::weighted(0.6),
        prop::option::weighted(0.25, (machine, 0..14_usize)),
        prop::collection::vec(step, 6..=10),
        0..14_usize,
        prop::bool::weighted(0.25),
        not_read(),
    )
        .prop_map(
            |(org, merges, orders, at_once, machine, drawn, later, no_swap, not_read)| {
                let mut steps = Vec::from_iter(no_swap.then_some(Step::NoSwap));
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
                        // Without a change before it both branches are the same.
                        Step::Switch => {
                            let first = Step::Edit("#0", Op::Append, later);
                            let gap = [Step::Go(later), Step::Rest][usize::from(rest)];
                            steps.extend([first, Step::Rest, step, gap, step]);
                        }
                        Step::Vault(_) => {
                            let gap = [Step::Go(later), Step::Rest][usize::from(rest)];
                            let typed = Step::Holon("@0", Op::Append, later);
                            steps.extend([step, typed, gap, Step::Vault(true)]);
                        }
                        Step::BringBack => {
                            let gap = [Step::Go(later), Step::Rest][usize::from(rest)];
                            steps.extend([Step::DeleteFile("#0"), gap, step]);
                        }
                        // The write of Holon puts the old file of the program aside.
                        Step::SaveLate(at) => {
                            let write = Step::Holon("@0", Op::Replace, at);
                            steps.extend([write, Step::Rest, step]);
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
                                    typed: None,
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
                Case {
                    org,
                    merges,
                    orders,
                    steps,
                }
            },
        )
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
const MUST_COME: [&str; 47] = [
    "SaveLate",
    "Under",
    "Conflict",
    "Placeholder",
    "Closed",
    "END notice SyncConflictFile",
    "END notice NotOnThisDisk",
    "REST beside a folder that nobody can list",
    "NewPageBelow",
    LEFT,
    "Typed",
    "Typed beside an open call",
    "Name",
    "Holon renamed a file",
    "a file is there twice",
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
    "CrashOldRecords",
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

/// A start after a rest brings no new notice and no new kept copy, whatever the
/// steps before it were.
#[test]
fn files_a_start_without_a_change_is_silent() {
    let seed = random_seed();
    println!("SEED {seed}: RANDOM_SEED={seed} gives it again");
    let mut runner = TestRunner::new(Config {
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    });
    let (mut judged, mut long, mut red) = (0, 0, Vec::new());
    for _ in 0..Config::default().cases.max(16) {
        let mut drawn = case().new_tree(&mut runner).unwrap().current();
        // A call that hung can end after the start.
        drawn.steps.retain(|step| *step != Step::Hang);
        let mut stats = Stats::default();
        for order in &drawn.orders {
            // The other property judges the steps that a rule stops.
            let mut case = drawn.clone();
            let before = loop {
                match stats.run(&case, order) {
                    Ok(seen) => break seen,
                    Err(red) => _ = case.steps.pop().expect(&red.why),
                }
            };
            long += usize::from(case.steps.len() >= 5);
            let mut again = case.clone();
            again.steps.extend([Step::Rest, Step::Crash(0)]);
            judged += 1;
            match stats.run(&again, order) {
                Ok(after) => {
                    let (notices, kept) = (news(&before, &after), &after.kept);
                    if !notices.is_empty() || *kept != before.kept {
                        red.push(format!("{again:?}\n  {notices:?}\n  {kept:?}"));
                    }
                }
                Err(why) => red.push(format!("{again:?}\n  {}", why.why)),
            }
        }
    }
    red.sort_by_key(String::len);
    println!(
        "{judged} starts judged, {long} after five steps or more, {} red",
        red.len()
    );
    assert!(
        2 * long >= judged,
        "{long} of {judged} starts came after five steps"
    );
    assert!(red.is_empty(), "{}", red[..red.len().min(5)].join("\n"));
}

/// The notices of `after` that tell something which none of `before` told. The
/// copies of an earlier start are told as copies.
fn news<'a>(before: &Seen, after: &'a Seen) -> Vec<&'a Notice> {
    let named = |at: &FileKey| {
        (before.notices.iter())
            .any(|n| matches!(&n.what, What::GoneAtStart { copies } if copies.contains(at)))
    };
    let new = |n: &&Notice| {
        !before.notices.contains(n) && !matches!(&n.what, What::KeptCopy { at, .. } if named(at))
    };
    after.notices.iter().filter(new).collect()
}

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
    let running = Mutex::new(std::collections::BTreeMap::new());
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
                let case = case().new_tree(&mut runner).unwrap().current();
                running
                    .lock()
                    .unwrap()
                    .insert(at, (Instant::now(), case.clone()));
                stats.case(&case);
                running.lock().unwrap().remove(&at);
            }
        }
    };
    let mut stats = Stats::default();
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS).map(|_| scope.spawn(work)).collect();
        while threads.iter().any(|thread| !thread.is_finished()) {
            std::thread::sleep(Duration::from_millis(50));
            for (at, (start, case)) in running.lock().unwrap().iter() {
                if start.elapsed() > CASE_LIMIT {
                    eprintln!("NEVER ENDS, seed {}: {case:?}", seed + *at as u64);
                    std::process::exit(101);
                }
            }
        }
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
    let never: Vec<_> = MUST_COME.into_iter().chain(super::together::TOGETHER).filter(never).collect();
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

/// One side takes all words of the first line of a page and the other one
/// changes it, among edits of the other lines and with looks between.
fn beside_a_line_without_words() -> impl Strategy<Value = Case> {
    let order = prop::collection::vec(prop_oneof![1 => Just(LAST), 3 => 0..8_usize], 1..8);
    let change = || prop::sample::select(vec![Op::Append, Op::Replace]);
    let more = (any::<bool>(), any::<bool>(), change(), 1..3_usize).prop_map(
        |(in_file, first, op, at)| match (in_file, first) {
            (true, true) => Step::Edit("a.outline", op, at),
            (true, false) => Step::Edit("b.outline", op, at),
            (false, true) => Step::Holon("p1", op, at),
            (false, false) => Step::Holon("p2", op, at),
        },
    );
    let gap = || prop_oneof![1 => Just(0), 2 => 1..14_usize];
    let more = || prop::collection::vec((more.clone(), gap()), 0..3);
    (
        any::<bool>(),
        prop::collection::vec(order, 2),
        [any::<bool>(), any::<bool>(), any::<bool>()],
        change(),
        (more(), more(), more()),
        gap(),
    )
        .prop_map(
            |(org, orders, [file_cuts, file_first, longer], op, (a, b, c), go)| {
                let steps = |of: Vec<(Step, usize)>| {
                    of.into_iter().flat_map(|(step, go)| [step, Step::Go(go)])
                };
                let [in_file, in_holon] = match file_cuts {
                    true => [Op::CutWords, op],
                    false => [op, Op::CutWords],
                };
                let mut pair = [
                    Step::Edit("a.outline", in_file, 0),
                    Step::Holon("p1", in_holon, 0),
                ];
                if !file_first {
                    pair.reverse();
                }
                let longer = longer.then_some([Step::Holon("p1", Op::Append, 0), Step::Rest]);
                let steps = (longer.into_iter().flatten())
                    .chain(steps(a))
                    .chain([pair[0], Step::Go(go)])
                    .chain(steps(b))
                    .chain([pair[1]])
                    .chain(steps(c))
                    .collect();
                Case {
                    org,
                    merges: true,
                    orders,
                    steps,
                }
            },
        )
}

/// Assures the rules, and that a text beside a line without words is whole,
/// where other lines change at the same time.
#[test]
fn files_random_steps_beside_a_line_without_words() {
    let seed = random_seed().wrapping_add(RUNNERS as u64);
    println!("the seed of the cases: {seed}");
    let mut runner = TestRunner::new(Config {
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    });
    let mut stats = Stats::default();
    for _ in 0..Config::default().cases.div_ceil(4) {
        let case = beside_a_line_without_words().new_tree(&mut runner);
        stats.case(&case.unwrap().current());
    }
    stats.report();
}
