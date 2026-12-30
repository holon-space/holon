//! A change of Holon and a step of a person at one moment: a new name of the
//! file, a read of a save, a paste beside a parent, a save while the page is a
//! line. Each case names its card and the moment that it needs; a run counts
//! only when its trace shows that moment, and a card with no such run is red.

use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Red;
use super::check::Stats;
use super::fields::Field;
use super::judge::Seen;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";

/// The words of the six lines at the start.
const START: [&str; 6] = ["w1", "w2", "w3", "w4", "w5", "w6"];

/// Where a run must have been, between the STEP lines of two steps of its case.
#[derive(Debug, Clone, Copy)]
enum Moment {
    /// No write of the file is done between the two steps.
    Unwritten(&'static str, usize, usize),
    /// A write of the file is done between the two steps.
    Written(&'static str, usize, usize),
    /// The file is read between the two steps.
    Read(&'static str, usize, usize),
    /// The file is read after the first step, and the change of Holon at the
    /// second step comes before any change of the store that follows the read.
    ReadBeside(&'static str, usize, usize),
}

/// The trace line of each step of the case, in order. `run` writes no STEP line
/// for Rest, NoHidden and Share: such a step gets the line after the step
/// before.
fn step_lines(trace: &[String], steps: &[Step]) -> Vec<usize> {
    let mut from = 0;
    let at = |step: &Step, from: &mut usize| {
        if matches!(step, Rest | NoHidden | Share(_)) {
            return *from;
        }
        let mark = format!(" STEP {step:?}");
        let found = trace[*from..].iter().position(|l| l.ends_with(&mark));
        let found = *from
            + found.unwrap_or_else(|| {
                panic!(
                    "MOMENT1987: {mark:?} is not in the last {} lines of the trace",
                    trace.len()
                )
            });
        *from = found + 1;
        found
    };
    steps.iter().map(|step| at(step, &mut from)).collect()
}

impl Moment {
    fn reached(self, trace: &[String], steps: &[Step]) -> bool {
        let at = step_lines(trace, steps);
        let write = |file: &str| format!(" Change of FileKey({file:?}) ");
        match self {
            Moment::Unwritten(file, from, to) => !trace[at[from]..at[to]]
                .iter()
                .any(|l| l.contains(&write(file))),
            Moment::Written(file, from, to) => trace[at[from]..at[to]]
                .iter()
                .any(|l| l.contains(&write(file))),
            Moment::Read(file, from, to) => {
                let read = format!(" Read of FileKey({file:?}) ");
                trace[at[from]..at[to]].iter().any(|l| l.contains(&read))
            }
            Moment::ReadBeside(file, save, change) => {
                let read = format!(" Read of FileKey({file:?}) ");
                let between = &trace[at[save]..at[change]];
                let Some(last) = between.iter().rposition(|l| l.contains(&read)) else {
                    return false;
                };
                let applies =
                    |l: &&String| l.contains(" Apply hangs:") || l.contains(" ApplyDecided hangs:");
                !between[last..].iter().any(|l| applies(&l))
            }
        }
    }
}

struct Old {
    name: &'static str,
    steps: Vec<Step>,
    /// The words that the case types, beside those of the start.
    typed: &'static [&'static str],
    end: fn(&Seen) -> bool,
    moments: Vec<Moment>,
}

fn is(line: &ledger::Line, id: &str) -> bool {
    line.id.as_deref() == Some(id)
}

fn places(seen: &Seen, id: &str) -> Vec<(String, usize)> {
    let of = |(page, lines): (&String, &Vec<ledger::Line>)| {
        let here = lines.iter().filter(|l| is(l, id));
        Vec::from_iter(here.map(|l| (page.clone(), l.depth)))
    };
    seen.store.iter().flat_map(of).collect()
}

fn only_on(seen: &Seen, id: &str, page: &str) -> bool {
    matches!(&places(seen, id)[..], [(at, _)] if at == page)
}

fn count<'a>(lines: impl IntoIterator<Item = &'a ledger::Line>, word: &str) -> usize {
    let words = lines.into_iter().flat_map(|l| word_list(&l.text));
    words.filter(|w| w == word).count()
}

/// The lines of all page files, without the kept copies.
fn file_lines(seen: &Seen) -> Vec<&ledger::Line> {
    let page_files = seen
        .files
        .iter()
        .filter(|(name, _)| !seen.kept.contains_key(*name) && !name.starts_with(KEPT_FOLDER));
    let lines = page_files.flat_map(|(_, file)| file.page.iter().flat_map(|(_, lines)| lines));
    lines.collect()
}

/// A notice names the page of a kept copy, and this copy holds the word.
fn kept_and_told(seen: &Seen, word: &str) -> bool {
    seen.notices.iter().any(|n| match &n.what {
        What::KeptCopy { at, page, .. } => {
            let holds = seen.kept.get(at.as_str());
            page.is_some() && holds.is_some_and(|text| word_list(text).iter().any(|w| w == word))
        }
        _ => false,
    })
}

/// Each word of the start and each typed word stands once in the store, or a
/// told copy holds it; the page files hold each word as often as the store.
fn whole(seen: &Seen, typed: &[&str]) -> Result<(), String> {
    let files = file_lines(seen);
    let store = Vec::from_iter(seen.store.values().flatten());
    let mut wrong = Vec::new();
    for word in START.iter().chain(typed) {
        let mut both = [
            count(store.iter().copied(), word),
            count(files.iter().copied(), word),
        ];
        if both == [0, 0] {
            // A line that became a page has its text in the title.
            both = [0, 1].map(|side| {
                let titles = seen.titles.values().flat_map(|t| word_list(&t[side]));
                titles.filter(|w| w == word).count()
            });
        }
        let [in_store, in_files] = both;
        let kept = in_store == 0 && kept_and_told(seen, word);
        if !(in_store == 1 || kept) || in_store != in_files {
            wrong.push(format!(
                "{word}: store {in_store}, files {in_files}, told copy {kept}"
            ));
        }
    }
    match wrong.is_empty() {
        true => Ok(()),
        false => Err(wrong.join("; ")),
    }
}

fn all_lines_stand(seen: &Seen) -> bool {
    ["l1", "l2", "l3"].iter().all(|id| only_on(seen, id, "p1"))
}

/// The state that Holon gave l1 stands on l1 in the store and in the file.
fn state_stands(seen: &Seen) -> bool {
    let state = if is_org() { "DOING" } else { "w7" };
    let has = |line: &ledger::Line| is(line, "l1") && line.text.contains(state);
    let in_store = seen
        .store
        .get("p1")
        .is_some_and(|lines| lines.iter().any(has));
    all_lines_stand(seen) && in_store && file_lines(seen).into_iter().any(has)
}

fn first_line_moved(seen: &Seen) -> bool {
    only_on(seen, "l1", "p2")
}

fn third_line_is_a_child(seen: &Seen) -> bool {
    places(seen, "l3") == [("p1".to_string(), 1)]
}

fn third_line_is_first(seen: &Seen) -> bool {
    seen.store.get("p1").is_some_and(|l| is(&l[0], "l3"))
}

const TO_P2: Step = Move {
    page: "p1",
    at: 0,
    to: "p2",
    to_at: 2,
};
const BELOW_THE_FIRST: Step = Move {
    page: "p1",
    at: 2,
    to: "p1",
    to_at: 1,
};
const TO_THE_TOP: Step = ShiftHolon(
    "p1",
    Shift {
        at: 2,
        count: 1,
        to: 0,
    },
);
const ADDED_BELOW: Step = Holon("p1", Op::AddBelow, 0);
const STATE: Step = Holon("p1", Op::Field(Field::Keyword), 0);
/// l2, the child of l1, goes to p2.
const SECOND_TO_P2: Step = Move {
    page: "p1",
    at: 1,
    to: "p2",
    to_at: 2,
};

/// The moves of Holon in p1, and what each leaves.
#[expect(clippy::type_complexity, reason = "the columns of one table")]
const MOVES: [(Step, fn(&Seen) -> bool); 3] = [
    (TO_P2, first_line_moved),
    (BELOW_THE_FIRST, third_line_is_a_child),
    (TO_THE_TOP, third_line_is_first),
];

/// #2243: text, state, move and new line of Holon, each directly before the
/// file gets a new name, while no write of it is done; and Holon's own new
/// name after a title change, while the person goes on typing.
fn new_name_after_a_change() -> Vec<Old> {
    const NONE: &[&str] = &[];
    const W7: &[&str] = &["w7"];
    let mut changes: Vec<(Step, &'static [&'static str], fn(&Seen) -> bool)> = MOVES
        .iter()
        .map(|(step, end)| (*step, NONE, *end))
        .collect();
    changes.push((Holon("p1", Op::Append, 0), W7, all_lines_stand));
    changes.push((ADDED_BELOW, W7, all_lines_stand));
    changes.push((STATE, NONE, state_stands));
    let mut cases = Vec::new();
    for (change, typed, end) in changes {
        for go in [0, 1, 2, 3, 5, 7, 9, 11, 13] {
            let steps = vec![change, Go(go), Rename(A, C), Rest];
            cases.push(Old {
                name: "2243 a change in Holon, then the file gets a new name",
                steps,
                typed,
                end,
                moments: vec![Moment::Unwritten(A, 0, 2)],
            });
        }
    }
    for go in [0, 1, 2, 4, 9] {
        cases.push(Old {
            name: "2243 the title changes in Holon, and the person goes on typing",
            steps: vec![
                Name("p1", "c"),
                Go(go),
                Holon("p1", Op::Append, 0),
                Go(1),
                Holon("p1", Op::Append, 1),
                Rest,
            ],
            typed: &["w7", "w8"],
            end: all_lines_stand,
            moments: vec![Moment::Unwritten(A, 0, 2)],
        });
    }
    cases
}

/// The moved line stands in no page of its old parent and below it nowhere.
fn second_line_stays_away(seen: &Seen) -> bool {
    let in_old = |page: &str| {
        seen.store
            .get(page)
            .is_some_and(|ls| ls.iter().any(|l| is(l, "l2")))
    };
    let below_l1 = seen.store.values().any(|lines| {
        let Some(at) = lines.iter().position(|l| is(l, "l1")) else {
            return false;
        };
        let mut below = lines[at + 1..]
            .iter()
            .take_while(|l| l.depth > lines[at].depth);
        below.any(|l| is(l, "l2"))
    });
    !in_old("p1") && !in_old("l1") && !below_l1
}

/// #2257: a save of a.outline is read, and before the store takes it Holon
/// moves a line; then the moved line or its old parent becomes a page, or the
/// old page becomes a line.
fn read_beside_a_move() -> Vec<Old> {
    let mut cases = Vec::new();
    for go in 0..=16 {
        for (change, end) in MOVES {
            cases.push(Old {
                name: "2257 a line moves in Holon while a save of its file is read",
                steps: vec![Edit(A, Op::Append, 0), Go(go), change, Rest],
                typed: &["w7"],
                end,
                moments: vec![Moment::ReadBeside(A, 0, 2)],
            });
        }
    }
    for go in 0..=10 {
        for later in [0, 3, 8] {
            for (name, then) in [
                ("2257 the moved line becomes a page", ToPage("l2", 0)),
                (
                    "2257 the old parent of the moved line becomes a page",
                    ToPage("l1", 0),
                ),
                (
                    "2257 the old page of the moved line becomes a line",
                    ToLine("p1", "p2", 0),
                ),
            ] {
                cases.push(Old {
                    name,
                    steps: vec![
                        Edit(A, Op::Append, 0),
                        Go(go),
                        SECOND_TO_P2,
                        Go(later),
                        then,
                        Rest,
                    ],
                    typed: &["w7"],
                    end: second_line_stays_away,
                    moments: vec![Moment::ReadBeside(A, 0, 2)],
                });
            }
        }
    }
    cases
}

fn carry(what: CarryWhat, paste_first: bool, between: usize) -> Step {
    Carry(Carried {
        from: A,
        at: 0,
        to: B,
        to_at: 2,
        what,
        paste_first,
        between,
        typed: None,
    })
}

fn depth_in(seen: &Seen, page: &str, word: &str) -> Vec<usize> {
    let lines = seen.store.get(page).into_iter().flatten();
    let has = lines.filter(|l| word_list(&l.text).iter().any(|w| w == word));
    has.map(|l| l.depth).collect()
}

/// The new line of Holon was the last child of l1: it stands beside l1 in p2,
/// and l2 stays its child.
fn new_line_beside(seen: &Seen) -> bool {
    places(seen, "l1") == [("p2".to_string(), 0)]
        && places(seen, "l2") == [("p2".to_string(), 1)]
        && depth_in(seen, "p2", "w7") == [0]
}

/// The new line of Holon was the first child of l1: l2 stands beside l1, the
/// new line stays its child.
fn old_line_beside(seen: &Seen) -> bool {
    places(seen, "l1") == [("p2".to_string(), 0)]
        && places(seen, "l2") == [("p2".to_string(), 0)]
        && depth_in(seen, "p2", "w7") == [1]
}

/// The new line of Holon moved into p2 and stays there.
fn new_line_in_p2(seen: &Seen) -> bool {
    depth_in(seen, "p2", "w7").len() == 1 && depth_in(seen, "p1", "w7").is_empty()
}

/// The new line of Holon moved behind l2 and stays there.
fn new_line_behind_l2(seen: &Seen) -> bool {
    let Some(lines) = seen.store.get("p1") else {
        return false;
    };
    let new = lines
        .iter()
        .position(|l| word_list(&l.text).iter().any(|w| w == "w7"));
    let second = lines.iter().position(|l| is(l, "l2"));
    matches!((new, second), (Some(new), Some(second)) if new > second)
}

/// #2199: a line new in Holon below l1 is in a.outline; the person cuts l1
/// with its children into b.outline, with the last child beside l1; the saves
/// in both orders and so many calls apart; also with a stop. The F1 addition:
/// a new line of Holon that no file has yet moves while a save of its file is
/// read.
fn pasted_beside_its_parent() -> Vec<Old> {
    let mut cases = Vec::new();
    for paste_first in [false, true] {
        for between in [0, 1, 3, 6, 9, 12, 20] {
            let beside = carry(CarryWhat::CutLastChildBeside, paste_first, between);
            for (name, add, end) in [
                (
                    "2199 the new line of Holon is the last child and goes beside its parent",
                    Holon("p1", Op::Add, 1),
                    new_line_beside as fn(&Seen) -> bool,
                ),
                (
                    "2199 the new line of Holon is the first child and stays below",
                    ADDED_BELOW,
                    old_line_beside,
                ),
            ] {
                for stop in [false, true] {
                    let mut steps = vec![add, Rest, beside, Rest];
                    steps.extend(if stop { vec![Crash(0), Rest] } else { vec![] });
                    cases.push(Old {
                        name,
                        steps,
                        typed: &["w7"],
                        end,
                        moments: vec![Moment::Written(A, 0, 2)],
                    });
                }
            }
        }
    }
    for go in 0..=12 {
        for (name, to) in [
            (
                "2199 F1 a new line of Holon moves below another line while its file is read",
                Move {
                    page: "p1",
                    at: 1,
                    to: "p1",
                    to_at: 2,
                },
            ),
            (
                "2199 F1 a new line of Holon moves into another page while its file is read",
                Move {
                    page: "p1",
                    at: 1,
                    to: "p2",
                    to_at: 2,
                },
            ),
        ] {
            cases.push(Old {
                name,
                steps: vec![ADDED_BELOW, Edit(A, Op::Append, 2), Go(go), to, Rest],
                typed: &["w7", "w8"],
                end: if name.contains("another page") {
                    new_line_in_p2
                } else {
                    new_line_behind_l2
                },
                moments: vec![Moment::Unwritten(A, 0, 3), Moment::ReadBeside(A, 1, 3)],
            });
        }
    }
    cases
}

/// The cases of one half: every second case, so that each half holds each
/// kind of case.
fn half(cases: Vec<Old>, half: usize) -> Vec<Old> {
    let mine = cases.into_iter().enumerate().filter(|(i, _)| i % 2 == half);
    mine.map(|(_, case)| case).collect()
}

/// Each case in one format and with or without a store that merges, in each
/// order of the looks.
fn holds(cases: Vec<Old>, merges: bool, org: bool) {
    let mut stats = Stats::default();
    let mut reached: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    for Old {
        name,
        steps,
        typed,
        end,
        moments,
    } in cases
    {
        let case = Case {
            org,
            merges,
            orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
            steps: steps.clone(),
        };
        for order in &case.orders {
            let result = stats.run(&case, order);
            let at = reached.entry(name).or_default();
            at.1 += 1;
            let here = moments.iter().all(|m| m.reached(&stats.last_trace, &steps));
            at.0 += u64::from(here);
            let red = match result {
                Ok(seen) => match whole(&seen, typed) {
                    Ok(()) if end(&seen) => continue,
                    Ok(()) => Red {
                        class: format!("END {name}"),
                        why: format!("{:?}\n  {:?}", seen.store, seen.notices),
                        trace: stats.last_trace.clone(),
                    },
                    Err(why) => Red {
                        class: format!("WHOLE {name}"),
                        why: format!("{why}\n  {:?}\n  {:?}", seen.store, seen.notices),
                        trace: stats.last_trace.clone(),
                    },
                },
                Err(red) => red,
            };
            println!(
                "REDCASE {}: {name}: moment {here}: {case:?} {order:?}",
                red.class
            );
            stats.red(1, case.clone(), red);
        }
    }
    for (name, (hit, all)) in &reached {
        println!("REACHED {hit} of {all}: {name}");
    }
    let never = Vec::from_iter(
        reached
            .iter()
            .filter(|(_, (hit, _))| *hit == 0)
            .map(|(name, _)| *name),
    );
    stats.report();
    assert_eq!(
        never,
        Vec::<&str>::new(),
        "MOMENT1987: no run reached the moment"
    );
}

/// One test per format, store and half, so that nextest runs the parts side
/// by side; each part counts its own moments.
macro_rules! parts {
    ($($name:ident: $cases:expr, $merges:expr, $org:expr;)*) => {
        $(
            #[test]
            fn $name() {
                holds($cases, $merges, $org);
            }
        )*
    };
}

parts! {
    moves_at_one_moment_a_file_gets_a_new_name_after_a_change_in_holon_line_files: new_name_after_a_change(), false, false;
    moves_at_one_moment_a_file_gets_a_new_name_after_a_change_in_holon_org_files: new_name_after_a_change(), false, true;
    moves_at_one_moment_a_file_gets_a_new_name_after_a_change_in_holon_merging_line_files: new_name_after_a_change(), true, false;
    moves_at_one_moment_a_file_gets_a_new_name_after_a_change_in_holon_merging_org_files: new_name_after_a_change(), true, true;
    moves_at_one_moment_a_line_moves_while_a_save_is_read_line_files_1: half(read_beside_a_move(), 0), false, false;
    moves_at_one_moment_a_line_moves_while_a_save_is_read_line_files_2: half(read_beside_a_move(), 1), false, false;
    moves_at_one_moment_a_line_moves_while_a_save_is_read_org_files_1: half(read_beside_a_move(), 0), false, true;
    moves_at_one_moment_a_line_moves_while_a_save_is_read_org_files_2: half(read_beside_a_move(), 1), false, true;
    moves_at_one_moment_a_line_moves_while_a_save_is_read_merging_line_files_1: half(read_beside_a_move(), 0), true, false;
    moves_at_one_moment_a_line_moves_while_a_save_is_read_merging_line_files_2: half(read_beside_a_move(), 1), true, false;
    moves_at_one_moment_a_line_moves_while_a_save_is_read_merging_org_files_1: half(read_beside_a_move(), 0), true, true;
    moves_at_one_moment_a_line_moves_while_a_save_is_read_merging_org_files_2: half(read_beside_a_move(), 1), true, true;
    moves_at_one_moment_a_child_is_pasted_beside_its_parent_line_files_1: half(pasted_beside_its_parent(), 0), false, false;
    moves_at_one_moment_a_child_is_pasted_beside_its_parent_line_files_2: half(pasted_beside_its_parent(), 1), false, false;
    moves_at_one_moment_a_child_is_pasted_beside_its_parent_org_files_1: half(pasted_beside_its_parent(), 0), false, true;
    moves_at_one_moment_a_child_is_pasted_beside_its_parent_org_files_2: half(pasted_beside_its_parent(), 1), false, true;
    moves_at_one_moment_a_child_is_pasted_beside_its_parent_merging_line_files_1: half(pasted_beside_its_parent(), 0), true, false;
    moves_at_one_moment_a_child_is_pasted_beside_its_parent_merging_line_files_2: half(pasted_beside_its_parent(), 1), true, false;
    moves_at_one_moment_a_child_is_pasted_beside_its_parent_merging_org_files_1: half(pasted_beside_its_parent(), 0), true, true;
    moves_at_one_moment_a_child_is_pasted_beside_its_parent_merging_org_files_2: half(pasted_beside_its_parent(), 1), true, true;
}

/// Page p3 has the file c.outline with the lines w7, w8 below it and w9.
const PAGE_C: [Step; 5] = [
    NewPage("c"),
    Rest,
    Edit(C, Op::AddBelow, 0),
    Edit(C, Op::Add, 1),
    Rest,
];

/// #2095 point 1: p3 is a line of p2, a save of c.outline without w8 is read
/// then, and p3 becomes a page again. At rest file and store agree on w8, and a
/// stop changes nothing of it. One half of the waits, in one format and store.
fn a_deletion_comes(merges: bool, org: bool, half: usize) {
    let mut reached = 0;
    let mut runs = 0;
    let mut red = Vec::new();
    for go in (0..=8).filter(|go| go % 2 == half) {
        for later in [0, 2, 6] {
            let mut steps = PAGE_C.to_vec();
            steps.extend([
                ToLine("p3", "p2", 0),
                Go(go),
                Edit(C, Op::Delete, 1),
                Go(later),
                ToPage("p3", 0),
                Rest,
            ]);
            let edit = PAGE_C.len() + 2;
            let moment = Moment::Read(C, edit, edit + 2);
            for order in ORDERS {
                let mut kept = Vec::new();
                for stop in [false, true] {
                    let mut steps = steps.clone();
                    steps.extend(if stop { vec![Crash(0), Rest] } else { vec![] });
                    let mut files = Files::new(org, order);
                    files.merges(merges);
                    let end = files.run(&steps);
                    runs += 1;
                    let here = moment.reached(&files.trace, &steps);
                    reached += u64::from(here);
                    let seen = match end {
                        Ok(seen) => seen,
                        Err(broken) => {
                            red.push(format!(
                                "RULE {broken:?}: {steps:?} {org} {merges} {order:?}"
                            ));
                            continue;
                        }
                    };
                    let store = count(seen.store.values().flatten(), "w8");
                    let in_files = count(file_lines(&seen), "w8");
                    if store != in_files || store > 1 {
                        red.push(format!(
                            "W8 store {store}, files {in_files}, stop {stop}: {steps:?} {org} {merges} {order:?}"
                        ));
                    }
                    for word in ["w7", "w9"] {
                        if count(seen.store.values().flatten(), word) != 1 {
                            red.push(format!(
                                "{word} lost, stop {stop}: {steps:?} {org} {merges} {order:?}"
                            ));
                        }
                    }
                    kept.push(store);
                }
                if let &[before, after] = kept.as_slice()
                    && before != after
                {
                    red.push(format!(
                        "W8 RESTART {before} before, {after} after: {steps:?} {org} {merges} {order:?}"
                    ));
                }
            }
        }
    }
    for line in &red {
        println!("REDCASE {line}");
    }
    println!("REACHED {reached} of {runs}: 2095 a deletion while the page is a line");
    assert!(
        reached > 0,
        "MOMENT1987: no run read the save while p3 was a line"
    );
    assert_eq!(red, Vec::<String>::new());
}

macro_rules! deletion_parts {
    ($($name:ident: $merges:expr, $org:expr, $half:expr;)*) => {
        $(
            #[test]
            fn $name() {
                a_deletion_comes($merges, $org, $half);
            }
        )*
    };
}

deletion_parts! {
    moves_at_one_moment_a_deletion_comes_while_the_page_is_a_line_line_files_1: false, false, 0;
    moves_at_one_moment_a_deletion_comes_while_the_page_is_a_line_line_files_2: false, false, 1;
    moves_at_one_moment_a_deletion_comes_while_the_page_is_a_line_org_files_1: false, true, 0;
    moves_at_one_moment_a_deletion_comes_while_the_page_is_a_line_org_files_2: false, true, 1;
    moves_at_one_moment_a_deletion_comes_while_the_page_is_a_line_merging_line_files_1: true, false, 0;
    moves_at_one_moment_a_deletion_comes_while_the_page_is_a_line_merging_line_files_2: true, false, 1;
    moves_at_one_moment_a_deletion_comes_while_the_page_is_a_line_merging_org_files_1: true, true, 0;
    moves_at_one_moment_a_deletion_comes_while_the_page_is_a_line_merging_org_files_2: true, true, 1;
}

const KINDS: [&str; 14] = [
    "Read",
    "List",
    "Change",
    "FreeSlot",
    "LookAtSlot",
    "ReadSlot",
    "RemoveSlot",
    "Keep",
    "View",
    "Apply",
    "ApplyDecided",
    "Save",
    "SaveRecords",
    "Follow",
];

/// The calls of each kind in 15 minutes of a paused clock, which hold more than
/// one slow scan, after the vault with so
/// many new files came to rest.
fn calls_at_rest(org: bool, new_files: usize) -> BTreeMap<String, usize> {
    let names = (0..new_files).map(|n| &*Box::leak(format!("n{n}.outline").into_boxed_str()));
    let mut steps = Vec::from_iter(names.map(|name| NewFile(name, None)));
    steps.push(Rest);
    let mut world = Files::new(org, ORDERS[0]);
    let end = world.run(&steps);
    assert!(end.is_ok(), "{new_files} files: {:?}", end.err());
    let mark = world.trace.len();
    world.step(Wait(900_000));
    let mut calls = BTreeMap::new();
    for line in &world.trace[mark..] {
        let Some((call, _)) = line.split_once(" hangs: ") else {
            continue;
        };
        let call = call.split(" of ").next().expect("a call");
        let kind = call.rsplit(' ').next().expect("a kind");
        if KINDS.contains(&kind) {
            *calls.entry(kind.to_string()).or_default() += 1;
        }
    }
    calls
}

/// #2091: at rest a fixed time costs as many calls with 4n files as with n.
#[test]
fn moves_at_one_moment_calls_at_rest_do_not_grow_with_the_vault() {
    for org in [false, true] {
        let [few, many] = [4, 16].map(|n| calls_at_rest(org, n));
        println!("CALLS AT REST org {org}: 4 new files {few:?}, 16 new files {many:?}");
        assert!(
            few.contains_key("List"),
            "MOMENT1987: org {org}: no scan came in this time"
        );
        assert_eq!(
            few, many,
            "org {org}: the calls at rest grow with the vault"
        );
    }
}
