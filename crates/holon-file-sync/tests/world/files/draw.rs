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
use super::check::Red;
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
pub const THREADS: usize = 4;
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
        1 => Just(CarryWhat::CutLastChildBeside),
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
        2 => (name(), free(), prop_oneof![Just(Op::Append), Just(Op::Replace)], 0..8_usize)
            .prop_map(|(from, to, op, at)| Step::SaveAs { from, to, op, at, between: NameGap::None }),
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
        2 => (page(), page(), 0..8_usize).prop_map(|(p, to, at)| Step::ToLine(p, to, at)),
        2 => (page(), 0..8_usize).prop_map(|(p, at)| Step::ToPage(p, at)),
        3 => (0..8_usize, 0..4_usize).prop_map(|(at, between)| Step::TurnToPage("@0", at, between)),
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

pub fn case() -> impl Strategy<Value = Case> {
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
                        // Then the later steps meet a vault with one known file.
                        Step::BringBack if later % 4 == 0 => {
                            let gap = [Step::Go(later), Step::Rest][usize::from(rest)];
                            steps.extend([Step::Rest, Step::AllGo, gap, step]);
                        }
                        Step::BringBack => {
                            let gap = [Step::Go(later), Step::Rest][usize::from(rest)];
                            steps.extend([Step::DeleteFile("#0"), gap, step]);
                        }
                        Step::SaveAs { .. } => {
                            let words = [Again::Newer, Again::FromBefore][later % 2];
                            let go = if rest { 14 } else { later };
                            steps.extend([step, Step::SaveAgain { words, go }]);
                        }
                        // The write of Holon puts the old file of the program aside.
                        Step::SaveLate(at) => {
                            let write = Step::Holon("@0", Op::Replace, at);
                            steps.extend([write, Step::Rest, step]);
                        }
                        // A person changes the lines while they go, or takes it back.
                        Step::TurnToPage(_, at, between) => {
                            steps.push(step);
                            steps.push(if rest { Step::Rest } else { Step::Go(later) });
                            steps.push(match (at + later) % 4 {
                                0 => Step::Edit("#0", Op::Append, at + 1),
                                1 => Step::Edit("#0", Op::Delete, at),
                                2 => Step::Holon("@0", Op::Append, at + later),
                                _ => Step::UndoTurn(between),
                            });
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

/// Takes steps out as long as the case has the `same` red, until `end`.
pub fn smaller(
    mut case: Case,
    mut red: Red,
    end: Instant,
    same: impl Fn(&Red) -> bool,
) -> (Case, Red) {
    let mut tries = 0;
    let mut at = 0;
    while at < case.steps.len() && tries < TRIES && Instant::now() < end {
        let mut less = case.clone();
        less.steps.remove(at);
        tries += 1;
        match Stats::default().try_case(&less) {
            Err(now) if same(&now) => (case, red) = (less, now),
            _ => at += 1,
        }
    }
    (case, red)
}

/// Each of these must come up in a run of the whole number of cases.
const MUST_COME: [&str; 65] = [
    "AllGo",
    "END notice GoneTogether",
    "SaveAs",
    "SaveAgain",
    NEWER_AGAIN,
    BEFORE_AGAIN,
    "SaveLate",
    "ToLine",
    "ToPage",
    "TurnToPage",
    "TurnToPage of a line with two below it",
    "TurnToPage beside an open edit",
    "typed while a line turns into a page",
    "UndoTurn",
    "ToLine beside an open edit",
    "Edit in the old file of a line",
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
    "END notice Refused(SecondFile",
    "END notice Refused(PathTaken",
    "END notice Refused(Emptied)",
];

/// The cases that the next property found.
#[test]
fn files_a_start_that_the_draw_found_is_silent() {
    let path_taken = Case {
        org: true,
        merges: true,
        orders: vec![vec![7, 6, 5, 4, 99], vec![6, 7, 2, 2]],
        steps: vec![
            Step::Name("@1", "a"),
            Step::ToPage("@1", 3),
            Step::Rest,
            Step::Edit("#0", Op::Append, 0),
            Step::NewFile("+1", None),
            Step::ToPage("@2", 1),
            Step::Rest,
            Step::Carry(Carried {
                from: "#2",
                at: 2,
                to: "*1",
                to_at: 5,
                what: CarryWhat::CutAlone,
                paste_first: true,
                between: 0,
                typed: None,
            }),
            Step::Exchange("#1", "*0"),
        ],
    };
    let emptied_beside_a_copy = Case {
        org: true,
        merges: true,
        orders: vec![vec![0, 1, 6, 1, 5], vec![99, 4, 5, 3, 99, 5]],
        steps: vec![
            Step::NoSwap,
            Step::EmptyPage("c"),
            Step::Placeholder("#1", true),
            Step::Holon("@0", Op::Add, 7),
            Step::Move {
                page: "@0",
                at: 7,
                to: "@0",
                to_at: 7,
            },
            Step::CopyFile("#0", "+2"),
            Step::Readable("#2", false),
            Step::Rest,
            Step::NewPage("x/n"),
            Step::Readable("!0", true),
            Step::TurnToPage("@0", 4, 3),
            Step::Rest,
            Step::Edit("#0", Op::Delete, 4),
        ],
    };
    starts_are_silent([path_taken, emptied_beside_a_copy]);
}

/// A file waits for the name of another one. Its one notice names the page that
/// has the name now, also after two files changed places, before and after a stop.
#[test]
fn files_a_taken_name_is_told_with_the_page_that_has_it_now() {
    let (mut stats, exchange) = (Stats::default(), Step::Exchange("a.outline", "c.outline"));
    let rests = [Step::Rest, Step::Crash(0), Step::Rest, Step::Crash(0)];
    for org in [false, true] {
        for exchanged in [false, true] {
            for ends in 0..=rests.len() {
                let mut steps = vec![
                    Step::NewPage("c"),
                    Step::Rest,
                    Step::Name("p2", "a"),
                    Step::Rest,
                ];
                steps.extend(exchanged.then_some(exchange));
                steps.extend(&rests[..ends]);
                let case = Case {
                    org,
                    merges: true,
                    orders: vec![vec![0]],
                    steps,
                };
                let seen = (stats.run(&case, &case.orders[0]))
                    .unwrap_or_else(|red| panic!("{case:?}\n{}\n{}", red.why, red.trace.join("\n")));
                let told = (seen.notices.iter()).filter_map(|n| match (&n.about, &n.what) {
                    (About::File(at), What::Refused(Cause::PathTaken { by })) => {
                        Some((at.as_str(), by.id()))
                    }
                    _ => None,
                });
                let by = if exchanged { "p3" } else { "p1" };
                assert_eq!(told.collect::<Vec<_>>(), [("b.outline", by)], "{case:?}");
            }
        }
    }
}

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
    let drawn = (0..Config::default().cases.max(16))
        .map(|_| case().new_tree(&mut runner).unwrap().current());
    starts_are_silent(drawn);
}

fn starts_are_silent(cases: impl IntoIterator<Item = Case>) {
    let (mut judged, mut long, mut red) = (0, 0, Vec::new());
    for mut drawn in cases {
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
                        let why = format!("{again:?}\n  {notices:?}\n  {kept:?}");
                        red.push((why, stats.last_trace.join("\n")));
                    }
                }
                Err(why) => {
                    red.push((format!("{again:?}\n  {}", why.why), why.trace.join("\n")));
                }
            }
        }
    }
    red.sort_by_key(|(why, _)| why.len());
    println!(
        "{judged} starts judged, {long} after five steps or more, {} red",
        red.len()
    );
    assert!(
        2 * long >= judged,
        "{long} of {judged} starts came after five steps"
    );
    if let Some((_, trace)) = red.first() {
        let whys: Vec<_> = red.iter().take(5).map(|(why, _)| why.as_str()).collect();
        panic!("{}\nTRACE of the first\n{trace}", whys.join("\n"));
    }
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
    let must_come = [&MUST_COME[..], &super::together::TOGETHER].concat();
    random(|| case().boxed(), &must_come);
}

fn random(drawn: fn() -> BoxedStrategy<Case>, must_come: &[&str]) {
    random_of(1, drawn, must_come);
}

fn cases_of(part: u32) -> u32 {
    (Config::default().cases / part).max(1)
}

/// `one` for one of `part` cases of the draw, in some threads.
pub fn each_drawn(
    part: u32,
    drawn: fn() -> BoxedStrategy<Case>,
    one: &(dyn Fn(&mut Stats, &Case) + Sync),
) -> Stats {
    let seed = random_seed();
    let cases = cases_of(part);
    println!(
        "SEEDS {seed} to {}: RANDOM_SEED={seed} gives these again",
        seed + RUNNERS as u64 - 1
    );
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
                let case = drawn().new_tree(&mut runner).unwrap().current();
                running
                    .lock()
                    .unwrap()
                    .insert(at, (Instant::now(), case.clone()));
                one(&mut stats, &case);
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
    stats
}

/// One of `part` cases of the draw.
fn random_of(part: u32, drawn: fn() -> BoxedStrategy<Case>, must_come: &[&str]) {
    let begin = Instant::now();
    let cases = cases_of(part);
    let mut stats = each_drawn(part, drawn, &Stats::case);
    println!("the draw took {:.1} s", begin.elapsed().as_secs_f64());
    for (class, (_, case, red)) in &mut stats.reds {
        if !class.starts_with(WAITS) {
            let same = |red: &Red| red.class == *class;
            (*case, *red) = smaller(case.clone(), red.clone(), begin + LIMIT, same);
        }
    }
    println!(
        "with the smaller cases {:.1} s",
        begin.elapsed().as_secs_f64()
    );
    let never = |what: &&str| !stats.done.contains_key(*what);
    let never: Vec<_> = must_come.iter().copied().filter(never).collect();
    println!("never came: {never:?}");
    let idle = |(step, count): (&String, &u64)| {
        let step = step.strip_suffix(" did nothing")?;
        (stats.done.get(step).unwrap_or(&0) < count).then(|| step.to_string())
    };
    let idle: Vec<_> = stats.done.iter().filter_map(idle).collect();
    println!("mostly nothing to do: {idle:?}");
    stats.report();
    if cases * part >= 256 {
        assert!(never.is_empty(), "never came: {never:?}");
        assert!(idle.is_empty(), "mostly nothing to do: {idle:?}");
        let (cases, full) = stats.at_once;
        assert!(3 * full >= cases, "{full} of {cases} at once are compared");
        let compared = &stats.compared;
        assert!(compared.seldom_excused(), "{compared:?}");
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
    let compared = &stats.compared;
    assert!(compared.seldom_excused(), "{compared:?}");
}

/// A name in both Unicode forms, one in another letter case, one that begins
/// with a dot, and one that is too long for a disk.
fn special() -> impl Strategy<Value = Step> {
    let file = prop::sample::select(&names::FILES[..]);
    let titles: Vec<_> = names::FILES.iter().map(|file| judge::stem(file)).collect();
    let title = prop::sample::select([&titles[..], &[names::DOT, names::TOO_LONG]].concat());
    prop_oneof![
        3 => (name(), file).prop_map(|(from, to)| Step::Rename(from, to)),
        1 => prop::sample::select(&names::FILES[..]).prop_map(|to| Step::CopyFile("#0", to)),
        3 => (page(), title).prop_map(|(page, title)| Step::Name(page, title)),
    ]
}

pub fn case_with_names() -> impl Strategy<Value = Case> {
    let more = prop::collection::vec((special(), any::<prop::sample::Index>()), 2..=4);
    (case(), more, any::<bool>()).prop_map(|(mut case, more, folds)| {
        for (step, place) in more {
            let place = place.index(case.steps.len() + 1);
            case.steps.insert(place, step);
        }
        case.steps.splice(0..0, folds.then_some(Step::Folds));
        case
    })
}

/// The names of files and pages differ in the letter case or the Unicode form
/// alone, on a disk that keeps them apart and on one that does not.
#[test]
fn files_random_steps_with_special_names_keep_the_rules() {
    random(
        || case_with_names().boxed(),
        &[&MUST_COME[..], &["Folds", names::RESPELLED]].concat(),
    );
}

/// Each place in a case counts from the whole page.
pub fn case_with_a_long_page() -> impl Strategy<Value = Case> {
    let more = prop::collection::vec(
        (name(), op(), 0..300_usize, any::<prop::sample::Index>()),
        2..=4,
    );
    (case(), 100..=300_usize, more).prop_map(|(mut case, count, more)| {
        for (name, op, at, place) in more {
            let place = place.index(case.steps.len() + 1);
            case.steps.insert(place, Step::Edit(name, op, at));
        }
        let first = [Step::AddMany("#0", count), Step::Rest];
        case.steps.splice(0..0, first);
        case.orders.truncate(1);
        case
    })
}

/// A case with a long page takes much longer.
pub const LONG_PART: u32 = 16;

#[test]
fn files_random_steps_on_a_long_page_keep_the_rules() {
    random_of(LONG_PART, || case_with_a_long_page().boxed(), &["AddMany"]);
}
