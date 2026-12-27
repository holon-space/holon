//! OPSTABLE1987: each operation of Holon on a line or a page against each act
//! of a person in its file, at each turn of the write between the two.

use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Red;
use super::check::Stats;
use super::*;

const A: &str = "a.outline";
const C: &str = "c.outline";
const NEW_NAME: Step = Rename(A, C);
/// More turns than a write has.
const TURNS: usize = 200;
/// So many turns without work end a write: its own times are 10 seconds at
/// most, and the listing of each 5 minutes is not a part of it.
const QUIET: usize = 100;

/// Line l1 has l2 below it, l3 stands alone.
const OF_L1: [(&str, Step); 3] = [
    ("a word in the line", Edit(A, Op::Append, 0)),
    ("a word in a child line", Edit(A, Op::Append, 1)),
    ("the line is deleted", Edit(A, Op::Delete, 0)),
];

const OF_L3: [(&str, Step); 2] = [
    ("a word in the line", Edit(A, Op::Append, 2)),
    ("the line is deleted", Edit(A, Op::Delete, 2)),
];

const OF_P1: [(&str, Step); 3] = [
    ("a word in the line", Title(A, "a typed")),
    ("a word in a child line", Edit(A, Op::Append, 0)),
    ("the line is deleted", DeleteFile(A)),
];

const MOVE_L1: Step = Move {
    page: "p1",
    at: 0,
    to: "p2",
    to_at: 0,
};

/// Each table is two tests: one alone needs most of the time limit of a job.
#[derive(PartialEq)]
enum Begins {
    Holon,
    Person,
}

struct Cell {
    begins: Begins,
    name: String,
    first: Vec<Step>,
    then: Vec<Step>,
    deletes: bool,
}

/// Each act before and after the operation. With a new name of the file, the
/// operation also comes between the word and the name.
fn cells(operation: Step, acts: &[(&str, Step)]) -> Vec<Cell> {
    let word = acts[0].1;
    let acts = acts.iter().map(|(name, act)| (*name, vec![*act]));
    let acts = acts.chain([
        ("a new name", vec![NEW_NAME]),
        ("a word and a new name", vec![word, NEW_NAME]),
    ]);
    let mut out = Vec::new();
    for (name, act) in acts {
        let deletes = matches!(act[0], Edit(_, Op::Delete, _) | DeleteFile(_));
        let cell = |begins, name, first: &[Step], then: &[Step]| Cell {
            begins,
            name,
            first: first.to_vec(),
            then: then.to_vec(),
            deletes,
        };
        let [last, first] = [format!("{name}, then Holon"), format!("Holon, then {name}")];
        out.push(cell(Begins::Person, last, &act, &[operation]));
        out.push(cell(Begins::Holon, first, &[operation], &act));
    }
    out.push(Cell {
        begins: Begins::Person,
        name: "a word, then Holon, then a new name".into(),
        first: vec![word, operation],
        then: vec![NEW_NAME],
        deletes: false,
    });
    out
}

/// The line or the file of the step is there. The lines of p1 are l1, l2, l3.
fn is_there(files: &Files, step: Step) -> bool {
    let is = |id: Option<&str>, at: usize| id == Some(&format!("l{}", at + 1));
    match step {
        Edit(name, _, at) => (files.outline(name))
            .is_some_and(|o| o.lines.get(at).is_some_and(|l| is(l.id.as_deref(), at))),
        Rename(name, _) | DeleteFile(name) | Title(name, _) => files.outline(name).is_some(),
        ToPage(id, _) | ToLine(id, ..) | TurnToPage(id, ..) => {
            files.store.mem.blocks.contains_key(&EntityUri::block(id))
        }
        Move { page, at, .. } => (files.store_view().get(page))
            .is_some_and(|lines| lines.get(at).is_some_and(|l| is(l.id.as_deref(), at))),
        step => unreachable!("{step:?} is in no cell"),
    }
}

/// For each turn from the first steps until both sides are the same and nothing
/// waits: the next step has its line or file.
fn turns(cell: &Cell, org: bool, order: &[usize]) -> Vec<bool> {
    let mut files = Files::new(org, order);
    files.merges(true);
    let mut there = Vec::new();
    let mut last = 0;
    // The judged run of the same steps reports a panic.
    let end = check::silent(|| {
        files.start();
        files.rest().expect("the first rest is green");
        for step in &cell.first {
            files.step(*step);
        }
        for turn in 0..TURNS {
            there.push(is_there(&files, cell.then[0]));
            let waits = !files.free_calls().is_empty()
                || !files.touched.is_empty()
                || !files.told.is_empty();
            if waits || files.files_view() != files.store_view() {
                last = turn + 1;
            } else if turn > last + QUIET {
                break;
            }
            files.do_go(1);
        }
    });
    if end.is_ok() {
        assert!(
            last < TURNS,
            "{} {:?} {order:?}: the write never ends",
            cell.name,
            cell.first
        );
        there.truncate(last + 1);
    }
    there
}

/// What the judge does not compare: the operation stands or a notice tells of
/// it, and a word of a title is somewhere.
fn end_of(cell: &Cell, seen: &Seen) -> Result<(), String> {
    let steps = || cell.first.iter().chain(&cell.then);
    let has = |page: &str, id: &str| {
        let lines = seen.store.get(page).into_iter().flatten();
        lines.into_iter().any(|l| l.id.as_deref() == Some(id))
    };
    let stands = steps().all(|step| match step {
        ToPage(id, _) => seen.store.contains_key(*id),
        // The first page that Holon makes in a cell.
        TurnToPage(..) => seen.store.contains_key("p3"),
        ToLine(page, to, _) => has(to, page),
        Move { to, .. } => has(to, "l1"),
        _ => true,
    });
    if !stands && !cell.deletes && seen.notices.is_empty() {
        return Err("the operation of Holon is gone without a notice".into());
    }
    let all = format!("{seen:?}");
    match steps().find_map(|step| match step {
        Title(_, title) => title.split(' ').next_back(),
        _ => None,
    }) {
        Some(word) if !all.contains(word) => Err(format!("the word {word} of the title is lost")),
        _ => Ok(()),
    }
}

fn table(operation: Step, acts: &[(&str, Step)], begins: Begins) {
    let mut reds = Vec::new();
    let mut other_folders = 0;
    let makes_a_page = matches!(operation, ToPage(..) | TurnToPage(..));
    let person_first = begins == Begins::Person;
    let cells = cells(operation, acts);
    for (n, cell) in cells
        .iter()
        .enumerate()
        .filter(|(_, cell)| cell.begins == begins)
    {
        let mut stats = Stats::default();
        let mut longest = 0;
        let mut both = 0;
        let mut folders = 0;
        for org in [false, true] {
            let orders: Vec<_> = ORDERS.iter().cycle().skip(n).take(3).collect();
            let there: Vec<_> = orders.iter().map(|o| turns(cell, org, o)).collect();
            let most = there.iter().map(Vec::len).max().unwrap();
            longest = longest.max(most - 1);
            for go in 0..most {
                let mut steps = cell.first.clone();
                steps.extend((go > 0).then_some(Go(go)));
                steps.extend(&cell.then);
                let orders = orders
                    .iter()
                    .zip(&there)
                    .cycle()
                    .skip(go)
                    .take(orders.len());
                let orders = orders.filter(|(_, there)| there.get(go) == Some(&true));
                // Two orders at each third turn compare the ends (rule 8).
                let orders = orders.take(if go % 3 == 0 { 2 } else { 1 });
                let case = Case {
                    org,
                    merges: true,
                    orders: orders.map(|(order, _)| order.to_vec()).collect(),
                    steps,
                };
                both += usize::from(case.orders.len() == 2);
                folders += in_each_order(cell, &case, &mut stats);
            }
        }
        assert!(stats.runs > 0, "{} has no case", cell.name);
        other_folders += folders;
        let classes: Vec<_> = (stats.reds.iter())
            .map(|(class, (count, ..))| format!("{class} {count}"))
            .collect();
        println!(
            "CELL | {operation:?} | {} | {} runs | {} green | {longest} turns, {both} with two orders, {folders} with another folder | {}",
            cell.name,
            stats.runs,
            stats.green,
            classes.join(", ")
        );
        for (class, (_, case, red)) in &stats.reds {
            println!("SMALLEST {class}: {case:?}\n  {}", red.why);
            println!("    {}", red.trace.join("\n    "));
            reds.push(format!("{}: {class}", cell.name));
        }
    }
    assert!(reds.is_empty(), "{reds:#?}");
    assert!(
        other_folders == 0 || !(makes_a_page && person_first),
        "two orders put the new page into other folders"
    );
}

/// How many ends differ from the first one only in the folder of a new page.
fn in_each_order(cell: &Cell, case: &Case, stats: &mut Stats) -> usize {
    let mut first: Option<Seen> = None;
    let mut folders = 0;
    for order in &case.orders {
        let end = stats.run(case, order).and_then(|seen| {
            let red = |class: &str| {
                let class = class.to_string();
                move |why| Red {
                    class,
                    why,
                    trace: Vec::new(),
                }
            };
            end_of(cell, &seen).map_err(red("THE OPERATION OR THE TITLE"))?;
            if let Some(first) = &first {
                let same = judge::same_end(first, &seen).map_err(red("RULES {8}"))?;
                let folder = [
                    judge::Same::But(judge::MADE_IN_A_RENAME),
                    judge::EITHER_FOLDER,
                ];
                folders += usize::from(folder.contains(&same));
            }
            Ok(seen)
        });
        match end {
            Ok(seen) => _ = first.get_or_insert(seen),
            Err(red) => {
                println!(
                    "REDCASE {} {order:?}: {case:?} WHY {:?}",
                    red.class, red.why
                );
                let one = Case {
                    orders: vec![order.clone()],
                    ..case.clone()
                };
                stats.red(1, one, red);
            }
        }
    }
    folders
}

#[test]
fn files_ops_table_a_line_with_a_child_becomes_a_page_then_a_person_acts() {
    table(ToPage("l1", 0), &OF_L1, Begins::Holon);
}

#[test]
fn files_ops_table_a_line_with_a_child_becomes_a_page_after_a_person_acts() {
    table(ToPage("l1", 0), &OF_L1, Begins::Person);
}

#[test]
fn files_ops_table_a_line_turns_into_a_new_page_then_a_person_acts() {
    table(TurnToPage("l1", 0, 1), &OF_L1, Begins::Holon);
}

#[test]
fn files_ops_table_a_line_turns_into_a_new_page_after_a_person_acts() {
    table(TurnToPage("l1", 0, 1), &OF_L1, Begins::Person);
}

#[test]
fn files_ops_table_a_line_alone_becomes_a_page_then_a_person_acts() {
    table(ToPage("l3", 0), &OF_L3, Begins::Holon);
}

#[test]
fn files_ops_table_a_line_alone_becomes_a_page_after_a_person_acts() {
    table(ToPage("l3", 0), &OF_L3, Begins::Person);
}

#[test]
fn files_ops_table_a_page_becomes_a_line_then_a_person_acts() {
    table(ToLine("p1", "p2", 1), &OF_P1, Begins::Holon);
}

#[test]
fn files_ops_table_a_page_becomes_a_line_after_a_person_acts() {
    table(ToLine("p1", "p2", 1), &OF_P1, Begins::Person);
}

#[test]
fn files_ops_table_a_line_goes_to_another_page_then_a_person_acts() {
    table(MOVE_L1, &OF_L1, Begins::Holon);
}

#[test]
fn files_ops_table_a_line_goes_to_another_page_after_a_person_acts() {
    table(MOVE_L1, &OF_L1, Begins::Person);
}

/// Holon moves l3 or makes a page of it. A notice tells that it lives when a
/// person deleted it in the old file, also when that file goes off the path in
/// the same moment. What Holon itself takes out of that file has no notice.
#[test]
fn files_ops_table_a_line_that_holon_moved_is_told_only_when_a_person_deleted_it() {
    let moves = Move {
        page: "p1",
        at: 0,
        to: "p2",
        to_at: 0,
    };
    for operation in [ToPage("l1", 0), ToPage("l3", 0), moves] {
        let at = if operation == ToPage("l3", 0) { 2 } else { 0 };
        for order in ORDERS {
            let mut told = 0;
            for go in 1..40 {
                for deletes in [true, false] {
                    let cell = Cell {
                        name: String::new(),
                        first: vec![operation, Go(go)],
                        then: vec![Edit(A, Op::Delete, at)],
                        deletes,
                        begins: Begins::Holon,
                    };
                    let there = turns(&cell, false, order)[0];
                    if deletes && !there {
                        continue;
                    }
                    let then = cell.then.iter().filter(|_| deletes);
                    let steps = Vec::from_iter(cell.first.iter().chain(then).copied());
                    let seen = (Files::new(false, order).run(&steps))
                        .unwrap_or_else(|red| panic!("{steps:?} {order:?}: {red:?}"));
                    let put_back = seen.notices.iter().any(|n| n.what == What::PutBack);
                    assert!(
                        deletes || !put_back,
                        "{steps:?} {order:?}: {:?}",
                        seen.notices
                    );
                    told += u32::from(put_back);
                }
            }
            assert!(told > 0, "{operation:?} {order:?}: no deletion was told");
        }
    }
}
