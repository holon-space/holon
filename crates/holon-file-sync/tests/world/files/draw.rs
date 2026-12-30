//! Random cases of several files.

use std::collections::BTreeSet;
use std::ops::Range;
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

/// The file of a folder, which can be there already, or a file below a page.
fn of_a_folder() -> impl Strategy<Value = &'static str> {
    prop::sample::select(&["f.outline", "g.outline", "a/d.outline"][..])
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
        3 => (name(), prop_oneof![3 => free(), 1 => another(), 1 => of_a_folder()])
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
        2 => (page(), page()).prop_map(|(p, to)| Step::Under(p, to)),
        1 => page().prop_map(Step::PageLast),
        1 => page().prop_map(Step::GivesHidden),
        2 => (page(), page(), 0..8_usize).prop_map(|(p, to, at)| Step::ToLine(p, to, at)),
        2 => (page(), 0..8_usize).prop_map(|(p, at)| Step::ToPage(p, at)),
        3 => (0..8_usize, 0..4_usize).prop_map(|(at, between)| Step::TurnToPage("@0", at, between)),
        1 => Just(Step::BringBack),
        1 => (0..8_usize).prop_map(Step::SaveLate),
        1 => Just(Step::Checkout(true)),
        1 => title().prop_map(Step::NewPage),
        2 => (title(), 0..8_usize).prop_map(|(t, at)| Step::NewPageBelow("@0", t, at)),
        2 => (prop_oneof![3 => free(), 1 => of_a_folder()], prop::option::weighted(0.4, Just("n1")))
            .prop_map(|(name, page)| Step::NewFile(name, page)),
        2 => Just(Step::Switch),
        1 => Just(Step::Vault(false)),
        1 => title().prop_map(Step::EmptyPage),
    ]
}

/// A program opens a file, Holon writes its page 0 to 3 times, and the program
/// saves its old text with an edit, up to 15 minutes later and after a start
/// in some cases (#2082).
fn window() -> impl Strategy<Value = Vec<Step>> {
    let gap = prop_oneof![Just(Step::Rest), (0..12_usize).prop_map(Step::Go)];
    let write = (op(), 0..8_usize, gap);
    let wait = prop_oneof![
        2 => Just(0_u64),
        2 => 1..=900_000_u64,
        1 => 595_000..=605_000_u64,
    ];
    (
        name(),
        prop::collection::vec(write, 0..=3),
        wait,
        prop::bool::weighted(0.25),
        op(),
        0..8_usize,
    )
        .prop_map(|(file, writes, wait, start, op, at)| {
            let mut steps = vec![Step::Open(file)];
            for (op, at, gap) in writes {
                steps.extend([Step::Holon(WINDOW_PAGE, op, at), gap]);
            }
            steps.extend(start.then_some(Step::Crash(0)));
            steps.extend([Step::Wait(wait), Step::SaveOpen(op, at)]);
            steps
        })
}

/// A few drawn steps, then [`window`]. Apart from [`case`], so that the
/// known red cases of its draws stay the same.
fn window_case() -> impl Strategy<Value = Case> {
    let place = prop_oneof![1 => Just(LAST), 3 => 0..8_usize];
    let order = prop::collection::vec(place, 1..8);
    let before = prop::collection::vec((persons_step(), any::<bool>()), 0..4);
    (
        any::<bool>(),
        prop::bool::weighted(0.7),
        prop::collection::vec(order, 2),
        before,
        window(),
    )
        .prop_map(|(org, merges, orders, before, window)| {
            let mut steps = Vec::new();
            for (step, rest) in before {
                steps.push(step);
                steps.extend(rest.then_some(Step::Rest));
            }
            steps.extend(window);
            Case {
                org,
                merges,
                orders,
                steps,
            }
        })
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
                        // Without a change before it both branches are the
                        // same.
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
                        // Then the later steps meet a vault with one known
                        // file.
                        Step::BringBack if later % 4 == 0 => {
                            let gap = [Step::Go(later), Step::Rest][usize::from(rest)];
                            steps.extend([Step::Rest, Step::AllGo, gap, step]);
                        }
                        Step::BringBack => {
                            let gap = [Step::Go(later), Step::Rest][usize::from(rest)];
                            steps.extend([Step::DeleteFile("#0"), gap, step]);
                        }
                        // The file goes before or after it has the last words
                        // of Holon.
                        Step::DeleteFile(_) if later % 3 > 0 => {
                            let typed = Step::Holon("@0", [Op::Append, Op::Add][later % 2], later);
                            steps.extend([typed, Step::Go(later % 5), Step::DeleteFile("#0")]);
                        }
                        // The folder has a page before its file comes.
                        Step::NewFile("f.outline", None) => {
                            let gap = [Step::Go(later), Step::Rest][usize::from(rest)];
                            steps.extend([Step::NewFile("f/e.outline", None), gap, step]);
                        }
                        Step::SaveAs { .. } => {
                            let words = [Again::Newer, Again::FromBefore][later % 2];
                            let go = if rest { 14 } else { later };
                            steps.extend([step, Step::SaveAgain { words, go }]);
                        }
                        // The write of Holon puts the old file of the program
                        // aside.
                        Step::SaveLate(at) => {
                            let write = Step::Holon("@0", Op::Replace, at);
                            steps.extend([write, Step::Rest, step]);
                        }
                        // A person changes the lines while they go, or takes it
                        // back.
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
                        // The person deletes or cuts the line above the new
                        // page.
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
const MUST_COME: [&str; 71] = [
    super::between::LINES_MOVED,
    super::GOES_WITH_NEWS,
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
    "PageLast",
    "GivesHidden",
    folders::INTO_A_FOLDER,
    folders::NEW_IN_A_FOLDER,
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

/// A kept copy lies in a folder that nobody can read after the start.
#[test]
fn files_a_start_that_the_draw_found_is_silent_in_a_closed_folder() {
    starts_are_silent([Case {
        org: false,
        merges: true,
        orders: vec![vec![2, 3, 7, 99, 5, 7], vec![5, 1, 4, 6, 5]],
        steps: vec![
            Step::Rename("#1", "+3"),
            Step::Rest,
            Step::Carry(Carried {
                from: "#1",
                at: 3,
                to: "*0",
                to_at: 4,
                what: CarryWhat::CutAlone,
                paste_first: true,
                between: 3,
                typed: Some(Typed::BeforeTheSaves(6)),
            }),
            Step::Edit("#0", Op::Replace, 2),
            Step::ToPage("@0", 6),
            Step::Move {
                page: "@1",
                at: 3,
                to: "@1",
                to_at: 2,
            },
            Step::Rename("#0", "f/d.outline"),
            Step::Rest,
            Step::Closed("f", true),
            Step::ShiftIn(
                "#0",
                Shift {
                    at: 4,
                    count: 1,
                    to: 0,
                },
            ),
            Step::Rename("#2", "*1"),
            Step::Holon("@1", Op::Append, 4),
        ],
    }]);
}

/// The old file of a page that is a line now names a line of a page whose file
/// went.
#[test]
fn files_a_start_that_the_draw_found_is_silent_beside_the_old_file_of_a_line() {
    starts_are_silent([Case {
        org: false,
        merges: false,
        orders: vec![vec![5, 4, 99, 1], vec![99, 5]],
        steps: vec![
            Step::DeleteFile("#0"),
            Step::Go(5),
            Step::BringBack,
            Step::Go(11),
            Step::Edit("#2", Op::Add, 5),
            Step::Rest,
            Step::ToLine("@1", "@0", 2),
            Step::Go(2),
            Step::Lose,
            Step::NewPageBelow("@0", "d", 3),
            Step::Carry(Carried {
                from: "#0",
                at: 3,
                to: "*0",
                to_at: 5,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 5,
                typed: None,
            }),
            Step::Go(11),
            Step::TurnToPage("@0", 7, 2),
            Step::Go(5),
            Step::Edit("#0", Op::Append, 8),
            Step::Go(6),
            Step::Edit("#1", Op::Append, 1),
            Step::Wait(17),
            Step::Move {
                page: "@2",
                at: 4,
                to: "@1",
                to_at: 5,
            },
            Step::DeleteFile("#0"),
            Step::TurnToPage("@0", 7, 2),
            Step::Rest,
            Step::Edit("#0", Op::Append, 8),
            Step::Go(5),
            Step::Rest,
        ],
    }]);
}

/// A line that Holon put back is told again by the next start.
#[test]
fn files_a_start_that_the_draw_found_is_silent_with_a_line_put_back() {
    starts_are_silent([a_line_goes_to_another_page_before_a_start(vec![5, 1, 7, 7])]);
}

/// No text is lost: a start soon after a paste tells `PutBack` for the pasted
/// line, though nothing changed.
#[test]
#[ignore = "known red: Make each notice true"]
fn files_known_red_a_start_after_a_paste_tells_that_a_line_is_back() {
    starts_are_silent([a_line_goes_to_another_page_before_a_start(vec![
        5, 99, 5, 99, 4,
    ])]);
}

fn a_line_goes_to_another_page_before_a_start(order: Vec<usize>) -> Case {
    Case {
        org: false,
        merges: true,
        orders: vec![order],
        steps: vec![
            Step::Rename("#2", "+2"),
            Step::Wait(14),
            Step::Rest,
            Step::Edit("#0", Op::Append, 3),
            Step::Rest,
            Step::Switch,
            Step::Go(3),
            Step::Switch,
            Step::Wait(0),
            Step::CopyFile("#1", "+1"),
            Step::Wait(6),
            Step::Carry(Carried {
                from: "#1",
                at: 6,
                to: "#1",
                to_at: 0,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 0,
                typed: Some(Typed::BetweenTheSaves(9)),
            }),
            Step::Rest,
            Step::Holon("@0", Op::Replace, 0),
            Step::Rest,
            Step::SaveLate(0),
            Step::Carry(Carried {
                from: "#1",
                at: 1,
                to: "*0",
                to_at: 5,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 4,
                typed: None,
            }),
            Step::Go(5),
            Step::CrashOldRecords(3),
            Step::NewPage("a"),
            Step::Go(2),
            Step::Carry(Carried {
                from: "#2",
                at: 6,
                to: "*1",
                to_at: 3,
                what: CarryWhat::Copy,
                paste_first: false,
                between: 0,
                typed: Some(Typed::BeforeTheSaves(7)),
            }),
            Step::Go(4),
            Step::Edit("#1", Op::Delete, 6),
            Step::Go(4),
            Step::Holon("@0", Op::Delete, 4),
            Step::Wait(11),
        ],
    }
}

/// The copy of a start with older records is told again by the next start.
#[test]
fn files_a_start_that_the_draw_found_is_silent_after_a_start_with_older_records() {
    starts_are_silent([Case {
        org: true,
        merges: false,
        orders: vec![vec![5], vec![7, 4, 1, 99, 99]],
        steps: vec![
            Step::ToPage("@1", 4),
            Step::Name("@1", "x/n"),
            Step::Rest,
            Step::TurnToPage("@0", 6, 2),
            Step::Go(1),
            Step::UndoTurn(2),
            Step::TurnToPage("@0", 6, 0),
            Step::Go(1),
            Step::UndoTurn(0),
            Step::Crash(2),
            Step::Exchange("#2", "*1"),
            Step::SaveAs {
                from: "#0",
                to: "+2",
                op: Op::Replace,
                at: 5,
                between: NameGap::None,
            },
            Step::SaveAgain {
                words: Again::FromBefore,
                go: 14,
            },
        ],
    }]);
}

/// The copy is told again when its folder can be read again.
#[test]
fn files_a_kept_copy_in_a_closed_folder_is_told_when_the_folder_opens() {
    let case = Case {
        org: false,
        merges: true,
        orders: vec![vec![2, 3, 7, 99, 5, 7], vec![5, 1, 4, 6, 5]],
        steps: vec![
            Step::Rename("#1", "+3"),
            Step::Rest,
            Step::Carry(Carried {
                from: "#1",
                at: 3,
                to: "*0",
                to_at: 4,
                what: CarryWhat::CutAlone,
                paste_first: true,
                between: 3,
                typed: Some(Typed::BeforeTheSaves(6)),
            }),
            Step::Edit("#0", Op::Replace, 2),
            Step::ToPage("@0", 6),
            Step::Move {
                page: "@1",
                at: 3,
                to: "@1",
                to_at: 2,
            },
            Step::Rename("#0", "f/d.outline"),
            Step::Rest,
            Step::Closed("f", true),
            Step::ShiftIn(
                "#0",
                Shift {
                    at: 4,
                    count: 1,
                    to: 0,
                },
            ),
            Step::Rename("#2", "*1"),
            Step::Holon("@1", Op::Append, 4),
            Step::Rest,
            Step::Crash(0),
            Step::Rest,
            Step::Closed("f", false),
            Step::Rest,
        ],
    };
    for order in &case.orders {
        let seen = (Stats::default().run(&case, order))
            .unwrap_or_else(|red| panic!("{case:?}\n{}\n{}", red.why, red.trace.join("\n")));
        let copies = seen
            .notices
            .iter()
            .filter(|n| matches!(n.what, What::KeptCopy { .. }));
        assert_eq!(copies.count(), 1, "{case:?} {order:?} {:?}", seen.notices);
    }
}

/// Nobody can read a file that Holon knew, and its page has another title, is a
/// line, or went. That file is no place for the page that has no file. In the
/// first case no file that can be read is left, so the one notice is that of
/// ALLREADABLE1987: "Every page stays, with the one question."
#[test]
fn files_a_page_without_a_file_is_told_beside_a_known_file_that_nobody_can_read() {
    let cases = [
        Case {
            org: false,
            merges: true,
            orders: vec![vec![7, 99, 0, 4], vec![2, 99, 99, 0, 99, 3, 2]],
            steps: vec![
                Step::DeleteFile("#0"),
                Step::Name("@0", ".a"),
                Step::Readable("#1", false),
                Step::Rest,
                Step::ToLine("@1", "@2", 0),
            ],
        },
        Case {
            org: false,
            merges: false,
            orders: vec![vec![3, 2, 2, 5, 3, 6], vec![99, 1, 4, 99, 99]],
            steps: vec![
                Step::Rename("#1", "*1"),
                Step::NewFile("+2", Some("n1")),
                Step::Rest,
                Step::Name("@0", ".a"),
                Step::Readable("#1", false),
                Step::Rest,
            ],
        },
        Case {
            org: true,
            merges: false,
            orders: vec![vec![3, 2, 2, 2, 6], vec![3, 99, 4, 2]],
            steps: vec![
                Step::Edit("#0", Op::Append, 8),
                Step::Rest,
                Step::Switch,
                Step::Rest,
                Step::Placeholder("#2", true),
                Step::Rename("#2", "+2"),
                Step::Rest,
                Step::TurnToPage("@0", 0, 3),
                Step::Go(8),
                Step::TurnToPage("@0", 7, 3),
                Step::UndoTurn(3),
                Step::Rest,
                Step::Name(
                    "@1",
                    "üüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüü",
                ),
                Step::Readable("#1", false),
                Step::Name("@0", "B"),
                Step::Placeholder("", false),
                Step::Checkout(true),
                Step::Rest,
                Step::Rename("#2", "B.outline"),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![5, 4, 99, 99, 1, 1], vec![3]],
            steps: vec![
                Step::Folds,
                Step::Name("@2", "A"),
                Step::NewFile("+0", None),
                Step::DeletePage("@1"),
                Step::Rename("#2", "U\u{308}ber.outline"),
                Step::Rest,
                Step::NewPageBelow("@0", "n", 5),
                Step::Rest,
                Step::Placeholder("a/n.outline", true),
                Step::DeletePage("@1"),
                Step::Rename("U\u{308}ber.outline", "A.outline"),
                Step::Rest,
            ],
        },
    ];
    for (nr, case) in cases.into_iter().enumerate() {
        for order in &case.orders {
            let seen = (Stats::default().run(&case, order))
                .unwrap_or_else(|red| panic!("{case:?}\n{}\n{}", red.why, red.trace.join("\n")));
            let told = seen.notices.iter().filter(|n| {
                matches!((&n.about, &n.what), (About::Page(p), What::NoFile(_)) if p.id() == "p1")
            });
            let together = seen.notices.iter().filter(|n| {
                matches!(&n.what, What::GoneTogether { files, none_left: true } if files.iter().map(|f| f.as_str()).eq(["a.outline"]))
            });
            let wanted = if nr == 0 { (0, 1) } else { (1, 0) };
            let counts = (told.count(), together.count());
            assert_eq!(counts, wanted, "{case:?} {order:?} {:?}", seen.notices);
            assert!(seen.store.contains_key("p1"), "{case:?} {order:?}");
        }
    }
}

/// Holon puts a page into the folder of a page whose last line a person cut
/// into it.
#[test]
fn files_drawn_a_page_goes_into_a_folder_with_a_line_of_the_page_above() {
    let case = Case {
        org: false,
        merges: true,
        orders: vec![vec![99, 4, 0]],
        steps: vec![
            Step::SaveAs {
                from: "#0",
                to: "+0",
                op: Op::Replace,
                at: 3,
                between: NameGap::None,
            },
            Step::Carry(Carried {
                from: "#0",
                at: 6,
                to: "*0",
                to_at: 5,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 1,
                typed: Some(Typed::BeforeTheSaves(4)),
            }),
            Step::Carry(Carried {
                from: "#0",
                at: 0,
                to: "*0",
                to_at: 3,
                what: CarryWhat::CutAlone,
                paste_first: true,
                between: 7,
                typed: None,
            }),
            Step::Under("@2", "@1"),
            Step::Rest,
            Step::Switch,
            Step::Rest,
            Step::Switch,
        ],
    };
    if let Err(red) = Stats::default().run(&case, &case.orders[0]) {
        panic!("{case:?}\n{}\n{}", red.why, red.trace.join("\n"));
    }
}

/// The next start finds the store from before the order of the file, and Holon
/// had moved the lines back to that older order: the file gives the order.
#[test]
fn files_an_older_store_has_the_order_that_holon_moved_back_to() {
    let case = Case {
        org: true,
        merges: false,
        orders: vec![vec![99, 7, 3, 0, 4], vec![7, 99, 3]],
        steps: vec![
            Step::ShiftIn(
                "#1",
                Shift {
                    at: 6,
                    count: 2,
                    to: 0,
                },
            ),
            Step::Rest,
            Step::ShiftHolon(
                "@1",
                Shift {
                    at: 6,
                    count: 1,
                    to: 4,
                },
            ),
            Step::Crash(2),
            Step::Rest,
        ],
    };
    for order in &case.orders {
        let seen = (Stats::default().run(&case, order))
            .unwrap_or_else(|red| panic!("{case:?}\n{}\n{}", red.why, red.trace.join("\n")));
        let ids = Vec::from_iter(
            seen.store["p2"]
                .iter()
                .filter_map(|line| line.id.as_deref()),
        );
        assert_eq!(ids, ["l6", "l4", "l5"], "{order:?}");
    }
}

/// A file waits for the name of another one. Its one notice names the page that
/// has the name now, also after two files changed places, before and after a
/// stop.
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
                let seen = (stats.run(&case, &case.orders[0])).unwrap_or_else(|red| {
                    panic!("{case:?}\n{}\n{}", red.why, red.trace.join("\n"))
                });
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

/// The page n1 took the path of p2, and then nobody can read the file there. A
/// red case of the draw below.
#[test]
fn files_a_start_beside_an_unreadable_file_at_a_taken_path_is_silent() {
    let typed = Some(Typed::BetweenTheSaves(4));
    let steps = vec![
        Step::ShiftHolon(
            "@0",
            Shift {
                at: 3,
                count: 1,
                to: 2,
            },
        ),
        Step::Go(9),
        Step::NewFile("+2", Some("n1")),
        Step::Wait(4),
        Step::Rest,
        Step::ShiftHolon(
            "@2",
            Shift {
                at: 7,
                count: 1,
                to: 2,
            },
        ),
        Step::Go(7),
        Step::Rest,
        Step::Carry(Carried {
            from: "#0",
            at: 0,
            to: "*0",
            to_at: 1,
            what: CarryWhat::CutAlone,
            paste_first: false,
            between: 1,
            typed,
        }),
        Step::Go(9),
        Step::Rename("#2", "*1"),
        Step::Go(6),
        Step::Rest,
        Step::Readable("#1", false),
        Step::Wait(11),
        Step::Rest,
    ];
    starts_are_silent([Case {
        org: true,
        merges: true,
        orders: vec![vec![6], vec![5, 2, 5, 99, 4]],
        steps,
    }]);
}

/// The person gives the file of p2 another name, and the user gives one to the
/// page.
fn renamed_and_named() -> Vec<Step> {
    use Step::*;
    vec![
        Holon("@2", Op::Add, 4),
        Wait(8),
        Edit("#0", Op::Append, 13),
        Rest,
        Switch,
        Go(13),
        Switch,
        Go(3),
        Rename("#2", "+1"),
        Go(1),
        Rest,
        Rename("#2", "+0"),
        Name("@1", "n"),
        Go(9),
        ToPage("@2", 1),
        Wait(10),
        Edit("#0", Op::Add, 1),
        Go(4),
        Rest,
    ]
}

/// The opposite: the copy has other words than the one that was judged before
/// the start, so its notice is judged by what stands now.
#[test]
fn files_a_start_tells_a_copy_with_other_words_and_its_notice_is_judged_again() {
    let mut files = Files::new(true, &[0, 3, 5, 6]);
    files.merges(true);
    (files.run(&renamed_and_named())).unwrap_or_else(|red| panic!("{red:?}"));
    assert!(!files.sides_judged.is_empty());
    for (_, text) in &mut files.sides_judged {
        text.push_str(" other");
    }
    files.step(Step::Crash(0));
    let red = files
        .rest()
        .expect_err("the file has the name of the page now");
    let why = format!("{red:?}");
    assert!(
        why.contains("and the notice says that they differ"),
        "{why}"
    );
}

/// The copy of the last sync has a word that stands on no page, so the copy
/// beside it does not say that both stand.
// Not drawn: a red case of the draw with special names.
#[test]
fn files_a_copy_beside_one_of_the_last_sync_does_not_say_that_both_stand() {
    use Step::*;
    let steps = vec![
        NoHidden,
        Folds,
        Placeholder("#0", true),
        SaveAs {
            from: "#2",
            to: "+0",
            op: Op::Append,
            at: 6,
            between: NameGap::None,
        },
        SaveAgain {
            words: Again::Newer,
            go: 0,
        },
        Name("@1", "U\u{308}ber"),
        Crash(0),
        Name("@1", "B"),
        Placeholder("", false),
        ShiftIn(
            "#0",
            Shift {
                at: 5,
                count: 2,
                to: 4,
            },
        ),
        Go(5),
        Rest,
        DeleteFile("#2"),
        SaveAs {
            from: "#0",
            to: "+3",
            op: Op::Replace,
            at: 5,
            between: NameGap::None,
        },
        SaveAgain {
            words: Again::Newer,
            go: 0,
        },
        TurnToPage("@0", 7, 0),
        Rest,
        UndoTurn(0),
        Wait(14),
        Rest,
        Rename("#0", "A.outline"),
        CopyFile("#2", "+1"),
        Go(3),
        Move {
            page: "@0",
            at: 3,
            to: "@0",
            to_at: 2,
        },
        Wait(12),
        Name("@1", "x/n"),
        Rest,
        Edit("#1", Op::Add, 3),
        Go(2),
        Edit("#1", Op::Delete, 7),
        Go(6),
        Rest,
    ];
    let orders = vec![vec![1, 4, 1, 7, 99, 0, 99], vec![3, 99, 6, 7, 2, 5]];
    let case = Case {
        org: false,
        merges: true,
        orders,
        steps,
    };
    for order in &case.orders {
        // The copy is needless too, which the draw with special names shows.
        let why = Stats::default()
            .run(&case, order)
            .err()
            .map_or(String::new(), |red| red.why);
        assert!(
            !why.contains("the notice says that both stand"),
            "{order:?}: {why}"
        );
    }
}

/// The person renamed the file and Holon the page, so the notice says that they
/// differ. The start tells it again, when the file has the name of Holon. A red
/// case of the draw below.
#[test]
fn files_a_start_tells_a_copy_of_a_file_with_another_name_again() {
    use Step::*;
    let steps = renamed_and_named();
    let renamed = Case {
        org: true,
        merges: true,
        orders: vec![vec![0, 3, 5, 6], vec![7, 5, 5]],
        steps,
    };
    // Both sides typed in the line, and a rest came before the start.
    let steps = vec![
        SaveAs {
            from: "#2",
            to: "+1",
            op: Op::Replace,
            at: 3,
            between: NameGap::None,
        },
        SaveAgain {
            words: Again::Newer,
            go: 10,
        },
        EmptyPage("c more"),
        Holon("@0", Op::Append, 10),
        Go(0),
        DeleteFile("#0"),
        Holon("@0", Op::Replace, 6),
        Rest,
        SaveLate(6),
        EmptyPage("a"),
        Edit("#0", Op::AddBelow, 4),
        Rest,
    ];
    let typed = Case {
        org: false,
        merges: false,
        orders: vec![vec![99, 0, 2], vec![99, 4, 3, 99, 4, 99]],
        steps,
    };
    starts_are_silent([renamed, typed]);
}

/// A start after a rest brings no new notice and no new kept copy, whatever the
/// steps before it were. Each test judges its share of the cases of one draw.
macro_rules! starts_without_a_change {
    ($($name:ident: $share:literal,)*) => {
        const SHARES: usize = [$($share),*].len();
        $(#[test]
        fn $name() {
            starts_of_the_draw_are_silent($share);
        })*
    };
}

starts_without_a_change! {
    files_a_start_without_a_change_is_silent_0: 0,
    files_a_start_without_a_change_is_silent_1: 1,
    files_a_start_without_a_change_is_silent_2: 2,
    files_a_start_without_a_change_is_silent_3: 3,
    files_a_start_without_a_change_is_silent_4: 4,
    files_a_start_without_a_change_is_silent_5: 5,
    files_a_start_without_a_change_is_silent_6: 6,
    files_a_start_without_a_change_is_silent_7: 7,
    files_a_start_without_a_change_is_silent_8: 8,
    files_a_start_without_a_change_is_silent_9: 9,
}

fn starts_of_the_draw_are_silent(share: usize) {
    let seed = random_seed();
    println!("SEED {seed}: RANDOM_SEED={seed} gives it again");
    let mut runner = TestRunner::new(Config {
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    });
    let count = Config::default().cases.max(16);
    let drawn = (0..count).map(|n| (n, case().new_tree(&mut runner).unwrap().current()));
    let known = KnownRedCases::of("quiet", |at, n| at == share && n.is_none_or(|n| n < count));
    starts_judged(drawn.skip(share).step_by(SHARES), share, &known);
    known.all_came();
}

fn starts_are_silent(cases: impl IntoIterator<Item = Case>) {
    let known = KnownRedCases::of("written", |_, _| true);
    starts_judged(cases.into_iter().map(|case| (0, case)), 0, &known);
}

/// Each case with its number in the draw.
fn starts_judged(
    cases: impl IntoIterator<Item = (u32, Case)>,
    share: usize,
    known: &KnownRedCases,
) {
    let (mut judged, mut long, mut red) = (0, 0, Vec::new());
    for (n, mut drawn) in cases {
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
                    let kinds = notices.iter().map(|notice| {
                        let what = format!("{:?}", notice.what);
                        what.split([' ', '{']).next().unwrap().to_string()
                    });
                    let class = format!("NEWS {}", Vec::from_iter(kinds).join(", "));
                    if (!notices.is_empty() || *kept != before.kept)
                        && !known.has(share, Some(n), &class)
                    {
                        let why = format!("{again:?}\n  {notices:?}\n  {kept:?}");
                        red.push((why, stats.last_trace.join("\n")));
                    }
                }
                Err(why) => {
                    if !known.has(share, Some(n), &why.class) {
                        red.push((format!("{again:?}\n  {}", why.why), why.trace.join("\n")));
                    }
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
    red.dedup_by(|(why, _), (before, _)| why == before);
    if !red.is_empty() {
        let whys = red
            .iter()
            .map(|(why, trace)| format!("{why}\nTRACE\n{trace}"));
        panic!("{}", Vec::from_iter(whys).join("\n"));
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

/// The red drawn cases whose faults have a card. A line names the draw, the
/// runner or share, the number in its draw and the class of the red, so it
/// excuses one case only. `-` as the number is a weak draw, not a red case: one
/// line for each step that is mostly idle, or the count of compared cases.
const KNOWN_RED_CASES: &str = include_str!("../../known_red_cases.tsv");

struct KnownRedCases {
    draw: &'static str,
    lines: BTreeSet<String>,
    came: Mutex<BTreeSet<String>>,
}

impl KnownRedCases {
    /// The lines that this run of the draw reaches. Another seed draws other
    /// cases, so none is known.
    fn of(draw: &'static str, reached: impl Fn(usize, Option<u32>) -> bool) -> KnownRedCases {
        let known = |line: &str| {
            let (key, _card) = line.rsplit_once('\t').expect(line);
            let [of, at, n, _class] = Vec::from_iter(key.split('\t'))[..] else {
                panic!("not a line of known_red_cases.tsv: {line}");
            };
            let n = (n != "-").then(|| n.parse().expect(line));
            (of == draw && reached(at.parse().expect(line), n)).then(|| key.to_string())
        };
        let text = |line: &&str| !line.starts_with('#');
        let lines = KNOWN_RED_CASES.lines().filter(text).skip(1);
        KnownRedCases {
            draw,
            lines: lines
                .filter(|_| random_seed() == 1)
                .filter_map(known)
                .collect(),
            came: Mutex::default(),
        }
    }

    fn has(&self, at: usize, n: Option<u32>, class: &str) -> bool {
        let n = n.map_or("-".to_string(), |n| n.to_string());
        // The place of a panic moves with each edit of its file.
        let class = match class.starts_with("PANIC") {
            true => class.replace(|c: char| c.is_ascii_digit(), ""),
            false => class.to_string(),
        };
        let line = format!("{}\t{at}\t{n}\t{class}", self.draw);
        // Quoted: nextest takes tabs out of the output.
        println!("RED LINE {line:?}");
        let known = self.lines.contains(&line);
        if known {
            self.came.lock().unwrap().insert(line);
        }
        known
    }

    /// The listed count is a lower bound: fewer compared cases are a new red.
    fn few_compared(&self, at: usize, full: u64, at_once: u64) -> bool {
        let start = format!("{}\t{at}\t-\tfew cases at once are compared: ", self.draw);
        println!("RED LINE {:?}", format!("{start}{full} of {at_once}"));
        let Some(line) = self.lines.iter().find(|line| line.starts_with(&start)) else {
            return false;
        };
        self.came.lock().unwrap().insert(line.clone());
        let least = line[start.len()..].split(' ').next().unwrap();
        full >= least.parse::<u64>().expect(line)
    }

    /// Red when a case of the list is green now, so the list only shrinks.
    fn all_came(self) {
        let came = self.came.into_inner().unwrap();
        let green = Vec::from_iter(self.lines.difference(&came));
        assert!(
            green.is_empty(),
            "take these lines out of tests/known_red_cases.tsv: {green:#?}"
        );
    }
}

/// Assures the nine rules over several files for orders and steps that nobody
/// wrote down.
#[test]
fn files_random_steps_keep_the_nine_rules() {
    let must_come = [&MUST_COME[..], &super::together::TOGETHER].concat();
    random("nine rules", || case().boxed(), &must_come);
}

/// Assures that an old window that saves over the writes of Holon takes no
/// word of Holon in silence within 10 minutes, and that after them its save
/// stands (#2082).
#[test]
fn files_random_old_windows_keep_the_words_of_holon() {
    let must_come = [OPEN_OVER_SYNCED, OPEN_OVER_LANDED, OPEN_OVER_AFTER_KEPT];
    random("old window", || window_case().boxed(), &must_come);
}

fn random(name: &'static str, drawn: fn() -> BoxedStrategy<Case>, must_come: &[&str]) {
    random_of(name, 1, 0..RUNNERS, drawn, must_come);
}

fn cases_of(part: u32) -> u32 {
    (Config::default().cases / part).max(1)
}

/// Each second case has a vault without the values that no file can hold: only
/// there a page can go without a kept copy. The draw itself stays the same.
fn half_without_hidden(n: u32, case: &mut Case) {
    if n % 2 == 1 {
        case.steps.insert(0, Step::NoHidden);
    }
}

/// `one` for one of `part` cases of the draw, in some threads.
pub fn each_drawn(
    part: u32,
    drawn: fn() -> BoxedStrategy<Case>,
    one: &(dyn Fn(&mut Stats, &Case) + Sync),
) -> Stats {
    drawn_by(0..RUNNERS, part, drawn, &|stats, _, _, case| {
        one(stats, case);
    })
}

/// Only the cases of these runners: each one has its own seed.
fn drawn_by(
    runners: Range<usize>,
    part: u32,
    drawn: fn() -> BoxedStrategy<Case>,
    one: &(dyn Fn(&mut Stats, usize, u32, &Case) + Sync),
) -> Stats {
    let seed = random_seed();
    let cases = cases_of(part);
    println!(
        "SEEDS {} to {}: RANDOM_SEED={seed} gives these again",
        seed + runners.start as u64,
        seed + runners.end as u64 - 1
    );
    let next = AtomicUsize::new(runners.start);
    let running = Mutex::new(std::collections::BTreeMap::new());
    let work = || {
        let mut stats = Stats::default();
        loop {
            let at = next.fetch_add(1, Ordering::Relaxed);
            if at >= runners.end {
                return stats;
            }
            let mut runner = TestRunner::new(Config {
                failure_persistence: None,
                rng_seed: RngSeed::Fixed(seed + at as u64),
                ..Config::default()
            });
            for n in 0..cases.div_ceil(16) {
                let mut case = drawn().new_tree(&mut runner).unwrap().current();
                half_without_hidden(n, &mut case);
                running
                    .lock()
                    .unwrap()
                    .insert(at, (Instant::now(), case.clone()));
                one(&mut stats, at, n, &case);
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
fn random_of(
    name: &'static str,
    part: u32,
    runners: Range<usize>,
    drawn: fn() -> BoxedStrategy<Case>,
    must_come: &[&str],
) {
    let begin = Instant::now();
    let cases = cases_of(part);
    let first = runners.start;
    let known = KnownRedCases::of(name, |at, n| {
        runners.contains(&at) && n.map_or(cases * part == 256, |n| n < cases.div_ceil(16))
    });
    let mut stats = drawn_by(runners.clone(), part, drawn, &|stats, at, n, case| {
        if let Err(red) = stats.try_case(case)
            && !known.has(at, Some(n), &red.class)
        {
            stats.red_case(case, red);
        }
    });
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
    let mut idle: Vec<_> = stats.done.iter().filter_map(idle).collect();
    println!("mostly nothing to do: {idle:?}");
    idle.retain(|step| !known.has(first, None, &format!("mostly nothing to do: {step}")));
    let (at_once, full) = stats.at_once;
    let compared = 3 * full >= at_once || known.few_compared(first, full, at_once);
    stats.report();
    known.all_came();
    if cases * part >= 256 {
        assert!(never.is_empty(), "never came: {never:?}");
        assert!(idle.is_empty(), "mostly nothing to do: {idle:?}");
        assert!(compared, "{full} of {at_once} at once are compared");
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
    for n in 0..Config::default().cases.div_ceil(4) {
        let case = beside_a_line_without_words().new_tree(&mut runner);
        let mut case = case.unwrap().current();
        half_without_hidden(n, &mut case);
        stats.case(&case);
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

/// A person damages a file, also one that has just come to the path of another
/// page, and repairs it. Holon can change a page meanwhile, and the disk can
/// refuse its writes.
pub fn case_with_a_repair() -> impl Strategy<Value = Case> {
    let comes = prop_oneof![
        1 => Just(None),
        2 => another().prop_map(|to| Some(Step::Rename("#0", to))),
        1 => another().prop_map(|to| Some(Step::CopyFile("#0", to))),
    ];
    let gap = || prop_oneof![(0..14_usize).prop_map(Step::Go), Just(Step::Rest)];
    let holon = prop::option::of((page(), op(), 0..8_usize));
    let stop = prop::option::weighted(0.3, (0..3_usize).prop_map(Step::Crash));
    let locked = prop::bool::weighted(0.3);
    let place = any::<prop::sample::Index>();
    let refused_before = (prop::bool::weighted(0.3), gap());
    (
        case(),
        (refused_before, comes),
        name(),
        gap(),
        stop,
        holon,
        gap(),
        locked,
        place,
    )
        .prop_map(
            |(
                mut case,
                ((before, rest), comes),
                file,
                first,
                stop,
                holon,
                second,
                locked,
                place,
            )| {
                let holon = holon.map(|(page, op, at)| Step::Holon(page, op, at));
                let steps = [
                    before.then_some(Step::Unparsable("#0", true)),
                    before.then_some(rest),
                    comes,
                    stop,
                    Some(Step::Unparsable(file, true)),
                    Some(first),
                    holon,
                    locked.then_some(Step::ReadOnly("", true)),
                    Some(Step::Unparsable("!0", false)),
                    Some(second),
                    locked.then_some(Step::Rest),
                    locked.then_some(Step::ReadOnly("", false)),
                ];
                let place = place.index(case.steps.len() + 1);
                case.steps.splice(place..place, steps.into_iter().flatten());
                case
            },
        )
}

/// Assures that a refused file syncs again after its repair in all states that
/// the other draws reach, or that a notice names it. Four tests, each with a
/// quarter of the seeds: one test takes longer than its limit.
fn a_repaired_file_keeps_the_rules(quarter: usize) {
    const EACH: usize = RUNNERS / 4;
    random_of(
        "repaired file",
        1,
        quarter * EACH..(quarter + 1) * EACH,
        || case_with_a_repair().boxed(),
        &[&MUST_COME[..], &["Unparsable", "ReadOnly"]].concat(),
    );
}

#[test]
fn files_random_steps_with_a_repaired_file_keep_the_rules_1() {
    a_repaired_file_keeps_the_rules(0);
}

#[test]
fn files_random_steps_with_a_repaired_file_keep_the_rules_2() {
    a_repaired_file_keeps_the_rules(1);
}

#[test]
fn files_random_steps_with_a_repaired_file_keep_the_rules_3() {
    a_repaired_file_keeps_the_rules(2);
}

#[test]
fn files_random_steps_with_a_repaired_file_keep_the_rules_4() {
    a_repaired_file_keeps_the_rules(3);
}

/// The names of files and pages differ in the letter case or the Unicode form
/// alone, on a disk that keeps them apart and on one that does not.
#[test]
fn files_random_steps_with_special_names_keep_the_rules() {
    random(
        "special names",
        || case_with_names().boxed(),
        &[&MUST_COME[..], &["Folds", names::RESPELLED]].concat(),
    );
}

/// A long draw has few cases, so a rare step comes with what it needs, and
/// before the others can take its pages away.
fn with_its_need(step: Step) -> Vec<Step> {
    let other = |page, to| match (page, to) {
        ("@0", "@0") => "@1",
        (page, to) if page == to => "@0",
        _ => to,
    };
    match step {
        Step::Lose => vec![Step::Edit("#0", Op::Append, 0), step],
        Step::SaveLate(_) => {
            vec![
                Step::Rest,
                Step::Holon("@0", Op::Append, 0),
                Step::Rest,
                step,
            ]
        }
        Step::Under(page, to) => vec![Step::Under(page, other(page, to))],
        Step::ToLine(page, to, at) => vec![Step::ToLine(page, other(page, to), at)],
        _ => vec![step],
    }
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
        let steps = std::mem::take(&mut case.steps);
        let (rare, others): (Vec<_>, Vec<_>) = steps.into_iter().partition(|step| {
            matches!(
                step,
                Step::Lose | Step::SaveLate(_) | Step::Under(..) | Step::ToLine(..)
            )
        });
        case.steps.extend([Step::AddMany("#0", count), Step::Rest]);
        case.steps.extend(rare.into_iter().flat_map(with_its_need));
        case.steps.extend(others);
        case.orders.truncate(1);
        case
    })
}

/// A case with a long page takes much longer.
pub const LONG_PART: u32 = 16;

#[test]
fn files_random_steps_on_a_long_page_keep_the_rules() {
    random_of(
        "long page",
        LONG_PART,
        0..RUNNERS,
        || case_with_a_long_page().boxed(),
        &["AddMany"],
    );
}
