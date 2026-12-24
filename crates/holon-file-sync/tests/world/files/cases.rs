//! The fixed cases, each in both formats and in several orders of the looks.

use super::super::records::MOST_LOST;
use super::Step::*;
use super::check::Case;
use super::check::Stats;
use super::*;

const ORDERS: [&[usize]; 6] = [
    &[0],
    &[LAST],
    &[0, LAST],
    &[1, 0, 2],
    &[LAST, 1, 1, 0],
    &[2, 5, 1, 7, 3],
];

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";
const D: &str = "d.outline";

/// Each case in both formats and in all orders.
fn all(cases: impl IntoIterator<Item = Vec<Step>>) {
    in_orders(cases, ORDERS.len());
}

/// The next case takes the next orders.
fn in_orders(cases: impl IntoIterator<Item = Vec<Step>>, orders: usize) {
    stats_of(cases, orders).report();
}

fn stats_of(cases: impl IntoIterator<Item = Vec<Step>>, orders: usize) -> Stats {
    let mut stats = Stats::default();
    for (n, steps) in cases.into_iter().enumerate() {
        for org in [false, true] {
            let orders = ORDERS.iter().cycle().skip(n).take(orders);
            stats.case(&Case {
                org,
                orders: orders.map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            });
        }
    }
    stats
}

const fn carry(from: &'static str, at: usize, to: &'static str, what: CarryWhat) -> Carried {
    Carried {
        from,
        at,
        to,
        to_at: 2,
        what,
        paste_first: false,
        between: 0,
    }
}

const CUTS: [CarryWhat; 2] = [CarryWhat::CutAlone, CarryWhat::CutWithAllBelow];

#[test]
fn files_edits_in_two_files_and_in_holon() {
    all([vec![
        Edit(A, Op::Append, 0),
        Edit(B, Op::Add, 2),
        Holon("p1", Op::Add, 2),
        Holon("p2", Op::Replace, 0),
        Rest,
        Edit(A, Op::Delete, 0),
        Holon("p2", Op::Delete, 0),
    ]]);
}

#[test]
fn files_a_line_is_cut_and_pasted_into_another_file() {
    let mut cases = Vec::new();
    for what in CUTS {
        for paste_first in [false, true] {
            for between in [0, 1, 6] {
                cases.push(vec![Carry(Carried {
                    paste_first,
                    between,
                    ..carry(A, 0, B, what)
                })]);
            }
        }
    }
    all(cases);
}

#[test]
fn files_a_stop_between_the_two_reads_of_a_cut_and_paste() {
    let mut cases = Vec::new();
    for paste_first in [false, true] {
        for go in 0..16 {
            let carry = Carried {
                paste_first,
                ..carry(A, 0, B, CUTS[go % 2])
            };
            cases.push(vec![Carry(carry), Go(go), Crash(go / 2 % 3)]);
        }
    }
    in_orders(cases, 3);
}

/// Page p3 stands below the first line of page p1.
const BELOW: Step = NewPageBelow("p1", "c", 0);

/// The page lives on with its text, and its file stays.
#[test]
fn files_a_line_goes_and_the_page_below_it_stays() {
    let mut cases = Vec::new();
    for rest in [&[Rest][..], &[]] {
        let delete = Edit(A, Op::Delete, 0);
        cases.push([&[BELOW], rest, &[delete]].concat());
        cases.push([&[BELOW], rest, &[delete, Holon("p3", Op::Append, 0)]].concat());
        cases.push([&[BELOW, NewPageBelow("p1", "d", 1)], rest, &[delete]].concat());
    }
    all(cases);
}

#[test]
fn files_a_line_is_cut_and_the_page_below_it_stays() {
    let mut cases = Vec::new();
    for rest in [&[Rest][..], &[]] {
        for (n, what) in CUTS.into_iter().enumerate() {
            let carry = Carried {
                paste_first: n == 0,
                between: 6 * n,
                ..carry(A, 0, B, what)
            };
            cases.push([&[BELOW], rest, &[Carry(carry)]].concat());
        }
    }
    all(cases);
}

fn stops_while_a_page_leaves(step: Step) {
    let cases = (0..16).map(|go| vec![BELOW, Rest, step, Go(go), Crash(go % 3)]);
    in_orders(cases, 3);
}

#[test]
fn files_a_stop_while_a_page_leaves_a_deleted_line() {
    stops_while_a_page_leaves(Edit(A, Op::Delete, 0));
}

#[test]
fn files_a_stop_while_a_page_leaves_a_cut_line() {
    stops_while_a_page_leaves(Carry(carry(A, 0, B, CarryWhat::CutWithAllBelow)));
}

/// The lower line still waits for its paste when the person deletes the line
/// above it.
#[test]
fn files_the_line_above_a_line_that_waits_goes() {
    let mut cases = Vec::new();
    for wait in [0, 20, 500, 3_000] {
        for below in [None, Some(BELOW)] {
            let mut steps = Vec::from_iter(below);
            steps.extend([
                Rest,
                Edit(A, Op::Delete, 1),
                Wait(wait),
                Edit(A, Op::Delete, 0),
            ]);
            cases.push(steps);
        }
    }
    all(cases);
}

#[test]
fn files_a_line_is_copied_into_another_file() {
    all([vec![Carry(carry(A, 2, B, CarryWhat::Copy))]]);
}

#[test]
fn files_holon_moves_a_line_to_another_page() {
    let moves = Move {
        page: "p1",
        at: 0,
        to: "p2",
        to_at: 2,
    };
    all([vec![moves], vec![moves, Edit(B, Op::Append, 0)]]);
}

#[test]
fn files_a_file_gets_a_free_name() {
    all([
        vec![Rename(A, C)],
        vec![Rename(A, C), Lose],
        vec![Rename(A, "f/d.outline"), Holon("p1", Op::Replace, 0)],
        vec![Rename(A, "f/d.outline"), Rest, Holon("p1", Op::Replace, 0)],
        vec![Rename(A, "f/d.outline"), DeletePage("p1")],
        vec![Holon("p1", Op::Replace, 0), Rename(A, "f/d.outline")],
        vec![DeletePage("p1"), Rename(A, "f/d.outline")],
    ]);
}

/// TYPEDRENAME: a changed and a new line of Holon, and a program that saves the
/// file and renames it, at each point of the open write.
#[test]
fn files_typed_rename() {
    let mut cases = Vec::new();
    for go in 0..14 {
        for line in [0, 2] {
            cases.push(vec![
                Holon("p1", Op::Append, 0),
                Holon("p1", Op::Add, 2),
                Go(go),
                Edit(A, Op::Append, line),
                Rename(A, C),
            ]);
        }
    }
    in_orders(cases, 3);
}

/// OPENGONE: with an open write of Holon, the rename comes 0, 1 or 2 ms after
/// the save, and a read can find no file at the old path.
#[test]
fn files_open_gone() {
    let mut cases = Vec::new();
    for ms in 0..3 {
        for (go, later) in [
            (0, 0),
            (0, 1),
            (3, 0),
            (3, 2),
            (6, 0),
            (6, 1),
            (9, 0),
            (12, 0),
        ] {
            cases.push(vec![
                Holon("p1", Op::Append, 0),
                Go(go),
                Edit(A, Op::Append, 2),
                Go(later),
                Wait(ms),
                Rename(A, C),
            ]);
        }
    }
    in_orders(cases, 3);
}

/// RENAMECHAIN, and the exchange of two names.
#[test]
fn files_rename_chain() {
    let chain = |between| vec![Rename(B, C), Go(between), Rename(A, B)];
    all([
        chain(0),
        chain(1),
        chain(4),
        vec![Rename(B, C), Rename(A, B), Lose],
        vec![
            Holon("p1", Op::Append, 0),
            Holon("p2", Op::Append, 0),
            Rename(B, C),
            Rename(A, B),
        ],
        vec![Exchange(A, B)],
        vec![Exchange(A, B), Holon("p1", Op::AddBelow, 0)],
        vec![Exchange(A, B), Holon("p2", Op::AddBelow, 0)],
        vec![Holon("p1", Op::Replace, 0), Exchange(A, B)],
        vec![Rename(A, B)],
    ]);
}

/// UNREADABLE: a page file goes, or gets a new name, while a file cannot be
/// read.
#[test]
fn files_unreadable() {
    all([
        vec![Readable(B, false), Rest, Readable(B, true)],
        vec![Readable(B, false), DeleteFile(A)],
        vec![
            Readable(B, false),
            Rest,
            DeleteFile(A),
            Rest,
            Readable(B, true),
        ],
        vec![Rename(A, C), Readable(C, false), Go(9), Readable(C, true)],
        vec![Rename(A, C), Readable(C, false), Rest, Readable(C, true)],
        vec![Readable(A, false), NewPage("a"), Rest, Rename(A, C)],
        // The notice of the page that waits ends when it gets the path.
        vec![
            Readable(A, false),
            NewPage("a"),
            Rest,
            Rename(A, C),
            Rest,
            Readable(C, true),
            Rest,
        ],
        vec![Readable(A, false), NewPage("a"), Rest, DeleteFile(A)],
        vec![Readable(A, false), Rest, NewPage("a"), Readable(A, true)],
    ]);
}

/// A conflict file of a program that syncs folders: before the start of the
/// next process or while Holon runs, with and without the page.
#[test]
fn files_a_conflict_file() {
    all([
        vec![Conflict(A, true), Rest, Conflict("", false)],
        vec![Conflict(A, true), Conflict("", false)],
        vec![Conflict(A, true), Crash(0), Rest, Conflict("", false)],
        vec![Conflict(A, true), Lose, Rest, Conflict("", false), Lose],
        vec![Conflict(A, true), DeleteFile(A), Rest],
        vec![Conflict(A, true), Rest, DeleteFile(A)],
        vec![DeleteFile(A), Conflict(B, true), Go(9), Rename(B, C)],
        vec![Conflict(A, true), Rest, DeletePage("p1")],
        vec![Conflict(A, true), Edit(A, Op::Append, 1), Go(9)],
        vec![CopyFile(A, C), Rest, Conflict(A, true), Rest],
    ]);
}

/// The placeholder of a cloud drive: the page is never gone.
#[test]
fn files_a_placeholder() {
    all([
        vec![Placeholder(A, true), Rest, Placeholder("", false)],
        vec![Placeholder(A, true), Placeholder("", false)],
        vec![Placeholder(A, true), Crash(0), Rest, Placeholder("", false)],
        vec![Placeholder(A, true), Lose, Rest, Placeholder("", false)],
        vec![
            Placeholder(A, true),
            Rest,
            Holon("p1", Op::Append, 1),
            Rest,
            Placeholder("", false),
        ],
        vec![Placeholder(A, true), Holon("p1", Op::Append, 1), Go(9)],
        vec![Edit(A, Op::Append, 1), Go(3), Placeholder(A, true)],
        vec![
            Placeholder(B, true),
            DeleteFile(A),
            Rest,
            Placeholder("", false),
        ],
        vec![
            Placeholder(A, true),
            Rest,
            Rename(A, C),
            Placeholder("", false),
        ],
    ]);
}

/// A folder that nobody can list: no page in it is gone.
#[test]
fn files_a_closed_folder() {
    let inside = |steps: &[Step]| [&[Rename(A, "f/d.outline"), Rest][..], steps].concat();
    all([
        inside(&[Closed("f", true), Rest, Closed("f", false)]),
        inside(&[Closed("f", true), Closed("f", false)]),
        inside(&[Closed("f", true), Crash(0), Rest, Closed("f", false)]),
        inside(&[
            Closed("f", true),
            Holon("p1", Op::Append, 1),
            Rest,
            Closed("f", false),
        ]),
        inside(&[Closed("f", true), DeleteFile(B), Rest, Closed("f", false)]),
        inside(&[Conflict("f/d.outline", true), Closed("f", true), Rest]),
        inside(&[Conflict("f/d.outline", true), Rest, Closed("f", true), Rest]),
        inside(&[Closed("f", true), Rename(B, "f/d.outline"), Rest]),
    ]);
}

/// OLDCOPY: the copy is seen first, last, alone, and without a line that Holon
/// changes.
#[test]
fn files_old_copy() {
    all([
        vec![CopyFile(A, C)],
        vec![CopyFile(A, C), Rename(A, D)],
        vec![CopyFile(A, C), Rest, Rename(A, D)],
        vec![CopyFile(A, C), Rest, Rename(A, D), Lose],
        vec![Rename(A, D), CopyFile(D, A)],
        vec![CopyFile(A, C), Edit(A, Op::Append, 0), DeleteFile(A)],
        vec![CopyFile(A, C), Holon("p1", Op::Delete, 1), Rename(A, D)],
        vec![CopyFile(A, C), Rest, DeleteFile(A)],
        vec![CopyFile(A, C), Rest, Rename(C, D), NewFile(C, None)],
        vec![CopyFile(A, C), Rest, DeleteFile(C), NewFile(C, None)],
        vec![CopyFile(A, C), Rest, DeleteFile(C), Rest, NewFile(C, None)],
        vec![
            CopyFile(A, C),
            Edit(C, Op::Delete, 2),
            Rest,
            Holon("p1", Op::Append, 2),
            DeleteFile(A),
        ],
    ]);
}

#[test]
fn files_a_folder_gets_another_name() {
    let folder = |mut then: Vec<Step>| {
        let mut steps = vec![Rename(A, "f/a.outline"), Rename(B, "f/b.outline"), Rest];
        steps.append(&mut then);
        steps
    };
    all([
        folder(vec![RenameFolder("f", "g")]),
        folder(vec![RenameFolder("f", "g"), Lose]),
        folder(vec![
            Holon("p1", Op::Append, 0),
            Go(4),
            RenameFolder("f", "g"),
        ]),
    ]);
}

#[test]
fn files_a_file_is_deleted() {
    all([
        vec![DeleteFile(A)],
        vec![Holon("p1", Op::Append, 0), DeleteFile(A)],
        vec![Holon("p1", Op::Append, 0), Go(5), DeleteFile(A)],
        vec![
            Move {
                page: "p2",
                at: 1,
                to: "p1",
                to_at: 0,
            },
            DeletePage("p1"),
            Rest,
            Edit(B, Op::AddBelow, 2),
            Crash(2),
        ],
    ]);
}

/// GOINGNOTICE1987: a person deletes the file, and a placeholder keeps the page
/// in the store, with a stop between the two or without one. The notice stands
/// until the placeholder is gone.
#[test]
fn files_a_page_cannot_leave_the_store_after_its_file_went() {
    let mut cases = Vec::new();
    for go in 0..14 {
        let gone = [DeleteFile(A), Go(go)];
        let held = [Placeholder(B, true), Rest, Placeholder("", false)];
        cases.push([&gone[..], &held].concat());
        cases.push([&gone[..], &[Crash(0)], &held].concat());
    }
    let stats = stats_of(cases, 3);
    let told = stats.times_excused(super::judge::CANNOT_GO);
    stats.report();
    assert!(told > 0, "no page had to wait");
}

#[test]
fn files_holon_deletes_a_page() {
    all([
        vec![DeletePage("p1")],
        vec![DeletePage("p1"), Edit(A, Op::Append, 0)],
    ]);
}

#[test]
fn files_a_new_page_in_holon() {
    all([
        vec![NewPage("c")],
        vec![NewPage("c"), NewPage("c more")],
        vec![NewPage("a")],
        vec![
            NewPage("c"),
            Go(5),
            Edit(A, Op::Append, 0),
            Rest,
            NewPage("d"),
        ],
        vec![NewPage("c"), Rest, Edit(C, Op::Append, 0)],
        vec![NewPage("c"), Go(3), DeletePage("p3")],
        vec![NewPage("c"), NewFile(C, None)],
        vec![NewPage("c"), Rename(A, C)],
        vec![NewPage("c"), Go(6), Crash(1)],
    ]);
}

/// A new file: alone, at the path of a deleted one, two with one page, and
/// with a line of an old page.
#[test]
fn files_a_new_file() {
    let line = |what| Carry(carry(A, 0, C, what));
    all([
        vec![NewFile(C, None)],
        vec![NewFile(C, Some("n1"))],
        vec![NewFile(C, None), NewFile(D, None)],
        vec![NewFile(C, Some("n1")), NewFile(D, Some("n1"))],
        vec![NewFile(C, None), DeleteFile(A)],
        vec![DeleteFile(A), NewFile(A, None)],
        vec![DeleteFile(A), Go(4), NewFile(A, Some("n1"))],
        vec![DeleteFile(A), Rest, NewFile(A, None)],
        vec![NewFile(C, None), Go(3), Edit(C, Op::Append, 0)],
        vec![NewFile(C, None), Go(5), Rename(C, D)],
        vec![NewFile(C, None), Go(7), DeleteFile(C)],
        vec![NewFile(C, None), line(CarryWhat::CutAlone)],
        vec![NewFile(C, None), Go(6), Crash(1)],
        vec![NewFile(C, None), Lose],
        vec![Rename(B, D), NewFile(B, None), DeleteFile(D)],
        vec![
            NewFile(C, None),
            Carry(carry(C, 0, B, CarryWhat::CutWithAllBelow)),
            Rename(C, A),
        ],
    ]);
}

/// A line goes out of a new file at each point of its take-in and of the write
/// of the new ids.
#[test]
fn files_a_line_goes_out_of_a_new_file() {
    let mut cases = Vec::new();
    for go in 0..16 {
        for (n, what) in CUTS.into_iter().enumerate() {
            let carry = Carried {
                paste_first: (go + n) % 2 == 0,
                ..carry(C, 0, A, what)
            };
            cases.push(vec![NewFile(C, Some("n1")), Go(go), Carry(carry)]);
        }
    }
    in_orders(cases, 2);
}

/// A name in Holon alone, with a word more, the one of another page, and
/// against a new name of the file.
#[test]
fn files_a_page_gets_another_name() {
    all([
        vec![Name("p1", "a more")],
        vec![Name("p1", "d")],
        vec![Name("p1", "d"), Rest, Edit(A, Op::Append, 0)],
        vec![Name("p1", "b")],
        vec![Name("p1", "d"), Rename(A, C)],
        vec![Rename(A, C), Rest, Name("p1", "d")],
        vec![Name("p1", "a more"), Go(5), Crash(0)],
    ]);
}

/// A file that was deleted comes back as it was, before and after its page
/// went, and after a change in Holon.
#[test]
fn files_a_deleted_file_comes_back() {
    all([
        vec![DeleteFile(A), BringBack],
        vec![DeleteFile(A), Go(4), BringBack],
        vec![DeleteFile(A), Go(12), BringBack],
        vec![DeleteFile(A), Rest, BringBack],
        vec![DeleteFile(A), Holon("p1", Op::Append, 0), Rest, BringBack],
        vec![Holon("p1", Op::Append, 0), DeleteFile(A), BringBack],
        vec![DeleteFile(A), Rest, BringBack, Rest, DeleteFile(A)],
        vec![Holon("p1", Op::Delete, 0), DeleteFile(A), BringBack],
        vec![Holon("p1", Op::Replace, 1), DeleteFile(A), BringBack],
        vec![
            Edit(A, Op::Append, 0),
            Holon("p1", Op::Delete, 0),
            DeleteFile(A),
            BringBack,
        ],
        vec![Edit(A, Op::Append, 0), Holon("p1", Op::Delete, 0)],
        vec![
            Edit(A, Op::Append, 1),
            Holon("p1", Op::Replace, 1),
            DeleteFile(A),
            BringBack,
        ],
        vec![Holon("p1", Op::Delete, 0), DeleteFile(A), Go(15), BringBack],
        vec![DeletePage("p1"), DeleteFile(A), BringBack],
        vec![
            Edit(A, Op::Append, 0),
            DeletePage("p1"),
            DeleteFile(A),
            BringBack,
        ],
        vec![DeletePage("p1"), DeleteFile(A), Rest, BringBack],
        vec![DeleteFile(A), Rest, BringBack, Hang],
        vec![
            DeleteFile(A),
            Go(11),
            BringBack,
            Holon("p1", Op::Replace, 0),
        ],
        vec![DeleteFile(A), Go(13), BringBack, Readable(A, false)],
    ]);
}

/// Six files come, go and come again, each time at one moment.
#[test]
fn files_many_files_at_one_moment() {
    all([
        vec![Checkout(true)],
        vec![Checkout(true), Rest, Checkout(false)],
        vec![Checkout(true), Rest, Checkout(false), Rest, Checkout(true)],
        vec![Checkout(true), Rest, Checkout(false), Go(9), Checkout(true)],
        vec![Checkout(true), Go(9), Checkout(false)],
        vec![Checkout(true), Rest, Checkout(false), DeleteFile(A), Lose],
        vec![
            Checkout(true),
            Rest,
            Checkout(false),
            Edit(A, Op::Append, 0),
            NewFile(C, None),
        ],
    ]);
}

#[test]
fn files_a_file_gets_another_name_beside_the_deletion_of_its_page() {
    const E: &str = "f/d.outline";
    let rename = [Rename(A, E), DeletePage("p1")];
    let edit = Edit(A, Op::Append, 0);
    let mut cases = vec![
        rename.to_vec(),
        vec![DeletePage("p1"), Rename(A, E)],
        vec![rename[0], Lose, rename[1]],
        vec![edit, rename[0], rename[1]],
        vec![edit, DeletePage("p1"), Rename(A, E)],
        vec![rename[0], Edit(E, Op::Append, 0), rename[1]],
        vec![rename[0], rename[1], Edit(E, Op::Append, 0)],
        vec![rename[0], rename[1], Crash(0)],
        vec![rename[0], rename[1], Go(6), Crash(0)],
        vec![DeletePage("p1"), DeleteFile(A)],
        vec![CopyFile(A, E), Rest, DeletePage("p1"), DeleteFile(A)],
        vec![CopyFile(A, E), Rest, DeleteFile(A), DeletePage("p1")],
        vec![CopyFile(A, E), Rest, DeletePage("p1")],
        vec![CopyFile(A, E), DeletePage("p1")],
        vec![
            CopyFile(A, E),
            Edit(E, Op::Append, 0),
            Rest,
            DeletePage("p1"),
        ],
        vec![CopyFile(A, E), Edit(E, Op::Append, 0), DeletePage("p1")],
        vec![
            CopyFile(A, E),
            Rest,
            DeletePage("p1"),
            Edit(E, Op::Append, 0),
        ],
        vec![CopyFile(A, E), Rest, DeletePage("p1"), Go(6), Crash(0)],
        vec![CopyFile(A, E), Rest, DeletePage("p1"), Crash(0)],
        vec![
            CopyFile(A, E),
            Edit(E, Op::Append, 0),
            Rest,
            DeletePage("p1"),
            Crash(0),
        ],
        vec![CopyFile(A, E), Rest, edit, DeletePage("p1"), DeleteFile(A)],
        vec![
            CopyFile(A, E),
            Edit(E, Op::Append, 0),
            Rest,
            DeletePage("p1"),
            DeleteFile(A),
        ],
        vec![
            CopyFile(A, E),
            Edit(E, Op::Append, 0),
            Rest,
            Lose,
            DeleteFile(A),
        ],
    ];
    cases.extend((1..8).map(|go| vec![DeletePage("p1"), Go(go), Rename(A, E)]));
    all(cases);
}

/// Five lines below page p1, four of them side by side.
fn more_lines() -> Vec<Step> {
    vec![Edit(A, Op::Add, 2), Edit(A, Op::Add, 2), Rest]
}

fn each_shift() -> impl Iterator<Item = Shift> {
    let places = (0..4).flat_map(|to| [(0, to), (2, to), (3, to), (4, to)]);
    places.flat_map(|(at, to)| (1..=3).map(move |count| Shift { at, count, to }))
}

/// BLOCKORDER1987: one side moves one, two or three neighbours up or down.
#[test]
fn files_neighbours_move_in_a_file() {
    let cases = each_shift().map(|shift| [more_lines(), vec![ShiftIn(A, shift)]].concat());
    in_orders(cases, 1);
}

#[test]
fn files_neighbours_move_in_holon() {
    let cases = each_shift().map(|shift| [more_lines(), vec![ShiftHolon("p1", shift)]].concat());
    in_orders(cases, 1);
}

#[test]
fn files_neighbours_move_on_both_sides() {
    let cases = each_shift().step_by(5).flat_map(|shift| {
        let other = Shift {
            at: 3,
            count: 2,
            to: 0,
        };
        let both = vec![ShiftIn(A, shift), ShiftHolon("p1", other)];
        let beside = vec![ShiftIn(A, shift), Holon("p1", Op::Append, 3)];
        [both, beside].map(|steps| [more_lines(), steps].concat())
    });
    in_orders(cases, 2);
}

#[test]
fn files_a_renamed_file_names_its_page() {
    all([
        vec![Rename(A, C), Rest, Called("p1", "c")],
        vec![Rename(A, C), Lose, Rest, Called("p1", "c")],
        vec![
            Edit(A, Op::Append, 0),
            Rename(A, C),
            Rest,
            Called("p1", "c"),
        ],
        vec![Rename(A, C), Rest, Rename(C, A), Rest, Called("p1", "a")],
        vec![Rename(A, C), Crash(0), Rest, Called("p1", "c")],
    ]);
}

#[test]
fn files_a_page_with_a_new_title_names_its_file() {
    let mut cases = vec![
        vec![Name("p1", "c"), Rest, Called("p1", "c")],
        vec![
            Name("p1", "c"),
            Holon("p1", Op::Add, 2),
            Rest,
            Called("p1", "c"),
        ],
        vec![
            Edit(A, Op::Append, 0),
            Name("p1", "c"),
            Rest,
            Called("p1", "c"),
        ],
        vec![
            Name("p1", "c"),
            Rest,
            Name("p1", "a"),
            Rest,
            Called("p1", "a"),
        ],
    ];
    for between in 0..=12 {
        cases.push(vec![
            Name("p1", "c"),
            Go(between),
            Crash(0),
            Rest,
            Called("p1", "c"),
        ]);
        cases.push(vec![
            Name("p1", "c"),
            Go(between),
            Edit(A, Op::Append, 0),
            Rest,
            Called("p1", "c"),
        ]);
    }
    in_orders(cases, 3);
}

/// The path is free again when the page there goes or gets another name.
#[test]
fn files_a_page_waits_for_the_name_of_another_one() {
    let waits = |more: Vec<Step>| [vec![Name("p1", "b"), Rest], more].concat();
    all([
        waits(vec![DeletePage("p2"), Rest, Called("p1", "b")]),
        waits(vec![
            Rename(B, D),
            Rest,
            Called("p1", "b"),
            Called("p2", "d"),
        ]),
        waits(vec![
            Name("p2", "c"),
            Rest,
            Called("p1", "b"),
            Called("p2", "c"),
        ]),
        waits(vec![Name("p1", "a"), Rest, Called("p1", "a")]),
        waits(vec![
            Edit(A, Op::Append, 0),
            Rest,
            Rename(B, D),
            Rest,
            Called("p1", "b"),
        ]),
        waits(vec![Crash(0), Rest, Rename(B, D), Rest, Called("p1", "b")]),
        waits(vec![Rename(A, C), Rest]),
        vec![Name("p1", "b"), Name("p2", "a"), Rest, Rename(B, D), Rest],
        vec![Name("p1", "c"), Name("p2", "c"), Rest],
        vec![Exchange(A, B), Rest, Called("p1", "b"), Called("p2", "a")],
    ]);
}

#[test]
fn files_both_sides_give_a_page_a_name() {
    let mut cases = vec![
        vec![Name("p1", "c"), Rename(A, D), Rest],
        vec![Rename(A, D), Name("p1", "c"), Rest],
        vec![Name("p1", "c"), Rename(A, C), Rest, Called("p1", "c")],
        vec![Name("p1", "c"), Edit(A, Op::Append, 0), Rename(A, D), Rest],
        vec![Name("p1", "a more"), Rename(A, D), Rest],
        vec![Rename(A, D), Name("p1", "a more"), Rest],
        vec![Name("p1", "a more"), Rest, Rename(A, D), Rest],
        vec![
            Name("p1", "a more"),
            Rename(A, D),
            Rest,
            Edit(D, Op::Append, 0),
            Rename(D, C),
            Rest,
        ],
        vec![Name("p1", "c"), Rename(A, D), Rest, Crash(0), Rest],
    ];
    for between in 0..=12 {
        let stop = [Go(between), Crash(0), Rest];
        cases.push([&[Name("p1", "c"), Rename(A, D)], &stop[..]].concat());
        cases.push([&[Name("p1", "c"), Rename(A, C)], &stop[..]].concat());
        cases.push([&[Name("p1", "a more"), Rename(A, D)], &stop[..]].concat());
        cases.push(vec![
            Name("p1", "a more"),
            Rename(A, D),
            Go(between),
            Hang,
            Rest,
        ]);
    }
    for between in 1..=12 {
        cases.push(vec![Name("p1", "c"), Go(between), Rename("#0", D), Rest]);
        cases.push(vec![Rename(A, D), Go(between), Name("p1", "c"), Rest]);
    }
    in_orders(cases, 2);
}

/// PATHTAKEN1987: a new file without an id goes over the file of a page, before
/// and after Holon made a page of it; the next one names a page of its own.
#[test]
fn files_a_new_file_goes_over_the_file_of_a_page() {
    let mut cases = Vec::new();
    for between in 0..=14 {
        for page in [None, Some("n1")] {
            cases.push(vec![NewFile(C, page), Go(between), Rename(C, A), Rest]);
        }
    }
    in_orders(cases, 2);
}

/// SLOTOFOTHERPAGE1987: the file of one page goes over the one of another page,
/// into which Holon writes at that moment.
#[test]
fn files_a_file_goes_over_one_that_holon_writes() {
    let mut cases = Vec::new();
    let new = || NewFile(C, Some("n1"));
    for between in 0..=12 {
        let title = [Name("n1", "c more"), Go(between)];
        for start in [vec![new(), CopyFile(A, D), Rest], vec![new(), Rest]] {
            cases.push([&start[..], &title, &[Rename(A, C), Rest]].concat());
        }
        // The text that comes off is of the same page.
        let edit = [Edit(C, Op::Append, 0), Rest];
        cases.push([&[new(), Rest], &title[..], &edit].concat());
    }
    in_orders(cases, 2);
}

/// A disk without a rename that never replaces a file: after a stop between
/// the two steps the page has two files, and one of them is refused.
#[test]
fn files_a_rename_in_two_steps_loses_no_file() {
    let mut cases = vec![vec![NoSwap, Name("p1", "c"), Rest, Called("p1", "c")]];
    for between in 0..=14 {
        let start = [NoSwap, Name("p1", "c"), Go(between)];
        cases.push(
            [
                &start[..],
                &[Edit(A, Op::Append, 0), Rest, Called("p1", "c")],
            ]
            .concat(),
        );
        cases.push([&start[..], &[Crash(0), Rest]].concat());
    }
    in_orders(cases, 3);
}

/// The last part of a title names the file, and the file does not change the
/// title back.
#[test]
fn files_a_title_that_no_path_can_hold_stays() {
    all([
        vec![
            Name("p1", "x/c"),
            Rest,
            Called("p1", "x/c"),
            Edit("c.outline", Op::Append, 0),
            Rest,
            Called("p1", "x/c"),
        ],
        vec![Name("p1", "x/c"), Rest, Rename(C, "f/c.outline"), Rest],
        vec![Name("p1", "x/c"), Rest, Crash(0), Rest, Called("p1", "x/c")],
        vec![
            Name("p1", "x/c"),
            Rest,
            Name("p1", "y/c"),
            Rest,
            Called("p1", "y/c"),
        ],
    ]);
}

#[test]
fn files_the_pages_below_go_with_the_name_of_their_page() {
    let below = "a/b.outline";
    all([
        vec![
            Rename(B, below),
            Rest,
            Name("p1", "c"),
            Rest,
            Called("p1", "c"),
            Called("p2", "c/b"),
        ],
        vec![
            NoSwap,
            Rename(B, below),
            Rest,
            Name("p1", "c"),
            Rest,
            Called("p1", "c"),
            Called("p2", "c/b"),
        ],
        vec![
            Rename(B, below),
            Rest,
            Name("p1", "c"),
            Go(3),
            Edit(below, Op::Append, 0),
            Rest,
            Called("p1", "c"),
        ],
    ]);
}

#[test]
fn files_a_new_name_that_nobody_can_read_waits() {
    all([
        vec![
            Rename(A, C),
            Readable(C, false),
            Rest,
            Readable(C, true),
            Rest,
            Called("p1", "c"),
        ],
        vec![
            Readable(A, false),
            Name("p1", "c"),
            Rest,
            Readable(A, true),
            Rest,
            Called("p1", "c"),
        ],
        vec![
            Readable(B, false),
            Name("p1", "b"),
            Rest,
            Readable(B, true),
            Rest,
            Rename(B, D),
            Rest,
            Called("p1", "b"),
        ],
    ]);
}

/// The store can lose both the page and its deletion: then only the records
/// have the hidden values.
#[test]
fn files_a_new_page_goes_with_its_file_and_a_stop_loses_both() {
    let file = "a/w1/c.outline";
    let mut cases = Vec::new();
    for older in 0..4 {
        cases.push(vec![
            BELOW,
            Rest,
            DeleteFile(file),
            Rest,
            Crash(older),
            BringBack,
        ]);
        for go in [4, 8, 12, 16] {
            cases.push(vec![
                BELOW,
                Rest,
                DeleteFile(file),
                Wait(1000),
                Go(go),
                Crash(older),
                BringBack,
            ]);
        }
    }
    in_orders(cases, 3);
}

/// The page of the file at the path goes too, so no name of a page waits.
#[test]
fn files_a_file_comes_to_the_path_of_a_page_that_holon_changes() {
    let mut cases = Vec::new();
    for step in [DeletePage("p1"), Holon("p1", Op::Append, 0)] {
        let came = |go| vec![step, Go(go), Rename(B, A), Wait(1), DeletePage("p2")];
        cases.extend((0..14).map(came));
    }
    let stats = stats_of(cases, 3);
    stats.report();
    assert!(stats.compared.times(super::judge::DELETED_COPY) > 0);
}

/// Holon takes the file of the deleted page off, and it is the file of p2.
/// The judge finds the words in a told copy too, so the page has its own check.
#[test]
fn files_a_live_page_comes_to_the_path_of_a_page_that_holon_deletes() {
    let came = |go| vec![DeletePage("p1"), Go(go), Rename(B, A)];
    let mut went = Vec::new();
    for go in 0..14 {
        for org in [false, true] {
            for order in ORDERS {
                let mut files = Files::new(org, order);
                let lives = |seen: Seen| seen.store.contains_key("p2");
                if !files.run(&came(go)).is_ok_and(lives) {
                    went.push((org, order, go));
                }
            }
        }
    }
    println!(
        "p2 does not live after {} of 168 runs: {went:?}",
        went.len()
    );
    in_orders((0..14).map(came), 3);
    assert!(went.is_empty(), "the user renamed p2, and Holon deleted it");
}

/// The only file with a new word comes off as the one of another page, both
/// pages were deleted, and Holon stops before or after it decided that.
#[test]
fn files_a_typed_word_comes_off_with_a_deleted_page_and_holon_stops() {
    let mut cases = Vec::new();
    for typed in [0, 4, 8, 16] {
        for stop in [2, 4, 8] {
            cases.push(vec![
                Edit(B, Op::Append, 0),
                Go(typed),
                DeletePage("p1"),
                Go(2),
                Rename(B, A),
                Wait(1),
                DeletePage("p2"),
                Go(stop),
                Crash(0),
            ]);
        }
    }
    in_orders(cases, 3);
}

/// Cases that the draw found, each with its orders of the looks.
#[test]
fn files_cases_that_the_draw_found() {
    let d = "f/d.outline";
    let g = "g/d.outline";
    let up = Shift {
        at: 6,
        count: 1,
        to: 3,
    };
    let cases: [(&[&[usize]], Vec<Step>); 19] = [
        (
            &[&[1, 7, LAST, 6, 2, 5, LAST], &[3, 5, 0, LAST, 5]],
            vec![ShiftIn(A, up), Hang, Rest, Exchange(B, A)],
        ),
        (
            &[&[1, 7, LAST, 6, 2, 5, LAST], &[3, 5, 0, LAST, 5]],
            vec![ShiftIn(B, up), Hang, Rest, DeleteFile(A)],
        ),
        (
            &[&[6, 2, LAST, 3], &[LAST, 3]],
            vec![
                ShiftIn(A, Shift { at: 1, ..up }),
                Edit(A, Op::Add, 5),
                CopyFile(A, C),
                Holon("p1", Op::Delete, 4),
                Rename(A, g),
                Edit(C, Op::Append, 1),
            ],
        ),
        (
            &[&[0], &[7, LAST, LAST, 4]],
            vec![
                CopyFile(A, g),
                Carry(Carried {
                    between: 9,
                    ..carry(B, 0, A, CarryWhat::CutWithAllBelow)
                }),
                DeleteFile(A),
            ],
        ),
        (
            &[&[6, LAST, 7, 7], &[5, 3, 7, 1, 6, LAST]],
            vec![
                DeletePage("p1"),
                Go(7),
                Rename(B, A),
                Wait(1),
                DeletePage("p2"),
            ],
        ),
        (
            &[&[0, 3, 6, LAST, 5, 3], &[6, LAST, 6, LAST, 3, LAST]],
            vec![Edit(A, Op::Delete, 2), Rest, Crash(1)],
        ),
        (
            &[&[LAST, 6, LAST, 6, LAST, 3, LAST], &[LAST, LAST, 0, 1, 5]],
            vec![CopyFile(B, "f/e.outline"), Rename(B, C)],
        ),
        (
            &[&[1, LAST], &[2, 0]],
            vec![NewPage("c"), Go(11), Rename(C, d), Wait(20)],
        ),
        (
            &[&[3], &[LAST, 0]],
            vec![Exchange(A, B), Holon("p1", Op::AddBelow, 5)],
        ),
        (
            &[&[LAST], &[6, 6, 2, LAST]],
            vec![Rename(A, B), Holon("p1", Op::Add, 6)],
        ),
        (
            &[&[0, 3, 6, LAST, 5, 3], &[6, LAST, 6, LAST, 3, LAST]],
            vec![
                Edit(A, Op::Delete, 2),
                Rest,
                Edit(A, Op::Append, 3),
                Crash(1),
            ],
        ),
        (
            &[&[7, 5, 0, 4, 0, 2], &[1, 7, LAST, LAST, LAST, 7, LAST]],
            vec![NewFile(g, None), Exchange(g, A)],
        ),
        (
            &[&[4, 7, 3, 6, 6, LAST, 0], &[6]],
            vec![CopyFile(A, g), Exchange(A, g)],
        ),
        (
            &[&[6, 2, 5, 2], &[6]],
            vec![Exchange(A, B), Readable(B, false), Rest, Readable(B, true)],
        ),
        (
            &[&[LAST, LAST, 3, LAST, 1], &[LAST, 3, 1, LAST, 5, 5, 6]],
            vec![
                Holon("p1", Op::Delete, 1),
                Holon("p2", Op::Replace, 0),
                DeleteFile(A),
                Go(12),
                BringBack,
                DeleteFile(B),
                BringBack,
            ],
        ),
        (
            &[&[0, 4, 5, 6, 2, 0], &[0, 5, 2, 6, 1, 5]],
            vec![
                Checkout(true),
                Go(2),
                Carry(Carried {
                    paste_first: true,
                    between: 2,
                    ..carry("m/m1.outline", 0, "m/m2.outline", CarryWhat::CutAlone)
                }),
                Edit("m/m1.outline", Op::Delete, 0),
                Go(3),
                Rename("m/m1.outline", d),
            ],
        ),
        (
            &[&[4, 4, LAST, 5], &[5, 1, 0]],
            vec![DeleteFile(B), Lose, Rest],
        ),
        (
            &[&[1, 3], &[5, 4, 7]],
            vec![Readable(A, false), NewPage("a"), Rest, Readable(A, true)],
        ),
        (
            &[&[3, LAST, 7], &[LAST, 5]],
            vec![
                Readable(A, false),
                Wait(5),
                NewFile("f/e.outline", Some("n1")),
                Readable(A, true),
                Go(10),
                Carry(Carried {
                    paste_first: true,
                    between: 7,
                    ..carry("f/e.outline", 0, A, CarryWhat::CutAlone)
                }),
                Wait(20),
            ],
        ),
    ];
    let mut stats = Stats::default();
    for (orders, steps) in cases {
        for org in [false, true] {
            stats.case(&Case {
                org,
                orders: orders.iter().map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            });
        }
    }
    stats.report();
}

/// A person deletes files while Holon is off: their pages go at the start, each
/// in its own kept copy, and one notice names all of them.
#[test]
fn files_a_file_goes_while_holon_is_off() {
    for org in [false, true] {
        for order in ORDERS {
            for (paths, pages) in [(vec![A], vec!["p1"]), (vec![A, B], vec!["p1", "p2"])] {
                let mut steps: Vec<_> = paths.into_iter().map(DeleteFile).collect();
                steps.push(Crash(0));
                let seen = Files::new(org, order).run(&steps).expect("the rules hold");
                let gone = |n: &Notice| match &n.what {
                    What::GoneAtStart { copies } => Some(copies.len()),
                    _ => None,
                };
                let told: Vec<_> = seen.notices.iter().map(gone).collect();
                assert_eq!(told, [Some(pages.len())], "{:?}", seen.notices);
                assert_eq!(seen.kept.len(), pages.len());
                for page in pages {
                    assert!(!seen.store.contains_key(page), "{page} stands");
                    let copies = seen.kept.values().filter(|text| text.contains(page));
                    assert_eq!(copies.count(), 1, "{page}: {:?}", seen.kept);
                }
            }
        }
    }
}

/// The file of a page that went at a start is there again: the page lives, so
/// only its kept copy is told.
#[test]
fn files_a_file_comes_back_after_its_page_went_at_a_start() {
    for org in [false, true] {
        for order in ORDERS {
            let steps = [DeleteFile(A), Crash(0), Rest, BringBack, Rest];
            let seen = Files::new(org, order).run(&steps).expect("the rules hold");
            assert!(seen.store.contains_key("p1"), "p1 is gone");
            let whats: Vec<_> = seen.notices.iter().map(|n| &n.what).collect();
            let gone = |w: &&What| matches!(w, What::GoneAtStart { .. });
            assert!(!whats.iter().any(gone), "{whats:?}");
            let copies = whats.iter().filter(|w| matches!(w, What::KeptCopy { .. }));
            assert_eq!((copies.count(), seen.kept.len()), (1, 1), "{whats:?}");
        }
    }
}

/// A page goes at a start while the copy of another page stands since an
/// earlier start: the notice of that copy stands all the time.
#[test]
fn files_the_notice_of_an_old_copy_comes_once_in_a_start() {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            files
                .run(&[DeleteFile(A), Crash(0), Rest])
                .expect("the rules hold");
            let came = |files: &Files| files.done.get("CAME KeptCopy").copied().unwrap_or(0);
            let before = came(&files);
            files.step(DeleteFile(B));
            files.step(Crash(0));
            let seen = files.rest().expect("the rules hold");
            assert_eq!(seen.kept.len(), 2, "{order:?}");
            assert_eq!(came(&files) - before, 1, "{order:?}");
        }
    }
}

/// The value of a line of a deleted page is only in a row of the records. The
/// loss of a saved row is the only excuse: without a loss the value is back,
/// and a row that Holon never wrote excuses nothing.
#[test]
fn files_only_a_lost_row_excuses_a_hidden_value_of_a_deleted_page() {
    for (last, written, excused) in [
        (Crash(0), true, false),
        (CrashOldRecords(3), true, true),
        (CrashOldRecords(3), false, false),
    ] {
        let mut files = Files::new(false, &[0]);
        files.run(&[DeleteFile(A)]).expect("the rules hold");
        assert!(files.hidden_rows().contains_key("l1"), "no row of l1");
        if !written {
            files.records.disk.hidden.clear();
        }
        files.step(BringBack);
        files.step(last);
        let end = files.rest();
        let form = format!("{last:?}, written {written}");
        match written {
            true => assert_eq!(end.unwrap().hidden.contains_key("l1"), !excused, "{form}"),
            false => assert!(
                end.unwrap_err().iter().any(|(rule, _)| *rule == 5),
                "{form}"
            ),
        }
        let counted = files.excused.get(super::HIDDEN_LOST_WITH_RECORDS);
        assert_eq!(counted.is_some_and(|n| *n > 0), excused, "{form}");
        let page = "only the lost records knew that the page went with its file";
        assert_eq!(files.excused.contains_key(page), excused, "{form}");
    }
}

/// RECORDBACK1987: the last commits of the records are gone at a start, and
/// the files and the store stay.
#[test]
fn files_the_records_go_back() {
    let made = || vec![NewPage("c"), Rest];
    let read = || vec![NewFile(C, None), Rest];
    let then = |mut first: Vec<Step>, more: Vec<Step>| {
        first.extend(more);
        first
    };
    let before = [
        vec![],
        vec![Edit(A, Op::Append, 0), Rest],
        vec![Holon("p1", Op::Append, 0), Rest],
        made(),
        read(),
        // Both sides change, and the file has no record.
        then(
            made(),
            vec![Holon("p3", Op::Append, 0), Edit(C, Op::Add, 0)],
        ),
        then(made(), vec![Edit(C, Op::Append, 0), Edit(A, Op::Append, 0)]),
        then(
            read(),
            vec![Edit(C, Op::Append, 0), Holon("p1", Op::Append, 0)],
        ),
        then(made(), vec![DeleteFile(C)]),
        then(read(), vec![DeleteFile(C)]),
        then(made(), vec![Rename(C, D)]),
        then(made(), vec![Name("p3", "d")]),
        then(made(), vec![Rename(C, D), Name("p3", "e")]),
        then(made(), vec![DeletePage("p3")]),
        then(made(), vec![DeletePage("p3"), Rest]),
        vec![DeletePage("p1"), Rest],
        vec![DeleteFile(A), Rest],
        vec![DeleteFile(A), Rest, BringBack],
        vec![DeleteFile(A), Rest, BringBack, Rest],
        vec![Rename(A, C), Rest],
        vec![Rename(A, C), Rest, Holon("p1", Op::Append, 0)],
        vec![Name("p1", "d"), Rest],
        vec![Exchange(A, B), Rest],
        vec![Carry(carry(A, 0, B, CarryWhat::CutWithAllBelow)), Rest],
        vec![CopyFile(A, C), Rest],
    ];
    let mut cases = Vec::new();
    for steps in before {
        for commits in 1..=MOST_LOST {
            cases.push(then(steps.clone(), vec![CrashOldRecords(commits)]));
        }
    }
    in_orders(cases, 2);
}

/// OLDFILEBACK1987: a file that goes and comes back before Holon looks changes
/// nothing of what Holon and the person did to its lines.
#[test]
fn files_a_file_that_is_back_ends_as_one_that_never_went() {
    for (steps, l1, l2) in [
        (vec![Holon("p1", Op::Delete, 0)], false, false),
        (vec![Holon("p1", Op::Replace, 1)], true, true),
        (
            vec![Edit(A, Op::Append, 1), Holon("p1", Op::Replace, 1)],
            true,
            true,
        ),
        (
            vec![Edit(A, Op::Append, 0), Holon("p1", Op::Delete, 0)],
            true,
            false,
        ),
    ] {
        for org in [false, true] {
            for order in ORDERS {
                let end = |more: &[Step]| {
                    let mut files = Files::new(org, order);
                    let seen = files.run(&[&steps[..], more].concat());
                    seen.expect("no rule breaks").store["p1"].clone()
                };
                let stayed = end(&[]);
                let has = |id: &str| stayed.iter().any(|l| l.id.as_deref() == Some(id));
                let form = format!("{steps:?} {org} {order:?}");
                assert_eq!((has("l1"), has("l2")), (l1, l2), "{form}");
                assert_eq!(end(&[DeleteFile(A), BringBack]), stayed, "{form}");
            }
        }
    }
}

/// Two pages change their names while a copy of one of them stands below a
/// third name.
#[test]
fn files_two_names_change_while_a_copy_stands() {
    let mut stats = Stats::default();
    for org in [false, true] {
        stats.case(&Case {
            org,
            orders: vec![vec![LAST, 5, 4, 5, 1, 5, 7], vec![4, 3, LAST, 5]],
            steps: vec![
                Rename("#1", "+1"),
                CopyFile("#2", "+3"),
                Wait(18),
                Exchange("#2", "*1"),
            ],
        });
    }
    stats.report();
}

/// Another page comes to a path between the look and the job of the file there.
#[test]
fn files_another_page_comes_between_the_look_and_the_job() {
    let edit = |n| {
        vec![
            Edit(B, Op::Append, 1),
            Go(n),
            Holon("p1", Op::Append, 1),
            Exchange(A, B),
        ]
    };
    in_orders((0..14).map(edit), 3);
}

/// New files without an id, one after the other at the same path: each one is
/// a page of its own, also when Holon stops while it takes one in.
#[test]
fn files_a_new_file_at_the_path_of_a_renamed_one() {
    let stops = [None, Some(0), Some(4), Some(8), Some(12)];
    all(stops.map(|stop| {
        let mut steps = vec![NewFile(C, None), Rest, Rename(C, D), Rest];
        steps.push(NewFile(C, None));
        steps.extend(stop.into_iter().flat_map(|go| [Go(go), Crash(1)]));
        steps.extend([Rest, Rename(C, "e.outline"), Rest]);
        steps.extend([NewFile(C, None), Rest, Holon("p1", Op::Append, 0)]);
        steps
    }));
}

/// A person deletes a line, and the page of the file goes to another path
/// before, while or after Holon takes the deletion in.
#[test]
fn files_a_line_goes_and_its_page_gets_another_path() {
    let delete = |file| Edit(file, Op::Delete, 1);
    let mut cases = Vec::new();
    for n in 0..16 {
        cases.push(vec![delete(B), Go(n), Exchange(A, B)]);
        cases.push(vec![delete(B), Go(n), Rename(B, C), Rename(A, B)]);
        cases.push(vec![Exchange(A, B), Go(n), delete(A)]);
        cases.push(vec![delete(B), Go(n), Exchange(A, B), Go(4), Crash(0)]);
    }
    in_orders(cases, 3);
}

/// A new file without an id comes at the path of a renamed file, before Holon
/// saw the rename.
#[test]
fn files_a_new_file_comes_beside_the_rename_of_the_old_one() {
    let mut cases = Vec::new();
    for n in 0..8 {
        let steps = vec![Rename(A, C), Go(n), NewFile(A, None)];
        let and = |step| Vec::from_iter(steps.iter().copied().chain([step]));
        cases.extend([
            and(Lose),
            and(Holon("p1", Op::Append, 0)),
            and(Edit(C, Op::Append, 1)),
            and(Crash(0)),
            steps.clone(),
        ]);
    }
    in_orders(cases, 3);
}

/// The same between the read and the exchange of a write: the new text comes
/// into a slot of the page.
#[test]
fn files_a_new_file_comes_beside_the_rename_while_holon_writes() {
    let mut cases = Vec::new();
    for n in 0..20 {
        let steps = vec![
            Holon("p1", Op::Append, 0),
            Go(n),
            Rename(A, C),
            NewFile(A, None),
        ];
        cases.push([&steps[..], &[Go(n % 5), Crash(0)]].concat());
        cases.push(steps);
    }
    in_orders(cases, 3);
}

/// Two files change their names, and Holon deletes one of the pages before a
/// look at its new file.
#[test]
fn files_two_names_change_and_holon_deletes_a_page() {
    let edit = Edit(B, Op::Append, 0);
    let cut = Carry(carry(B, 0, A, CarryWhat::CutWithAllBelow));
    let swap = Exchange(A, B);
    all([
        vec![swap, DeletePage("p1")],
        vec![DeletePage("p1"), swap],
        vec![swap, edit, DeletePage("p1")],
        vec![swap, DeletePage("p1"), edit],
        vec![swap, DeletePage("p1"), Crash(0)],
        vec![swap, cut, Holon("p1", Op::Append, 6), DeletePage("p1")],
    ]);
    let mut stats = Stats::default();
    stats.case(&Case {
        org: true,
        orders: vec![vec![7, LAST, 3], vec![LAST, 4]],
        steps: vec![
            Exchange("#2", "*1"),
            Carry(Carried {
                to_at: 4,
                ..carry("#1", 0, "*0", CarryWhat::CutWithAllBelow)
            }),
            Holon("@2", Op::Append, 6),
            DeletePage("@2"),
        ],
    });
    stats.report();
}

/// The mark of a new file is saved, but the save ends with a failure. When the
/// file goes before its page lands, neither a page nor a record is left.
/// Fixed: the draw of the files has no failed calls.
#[test]
fn files_a_new_file_whose_mark_failed_goes_before_its_page_lands() {
    let marked = Fails(Kind::SaveRecords, Fault::After);
    let not_landed = Fails(Kind::Apply, Fault::Before);
    for before in [
        vec![marked],
        vec![marked, not_landed],
        vec![marked, Crash(0)],
        vec![marked, not_landed, Crash(0)],
    ] {
        for goes in [true, false] {
            for org in [false, true] {
                for order in ORDERS {
                    let mut steps = vec![NewFile(C, None)];
                    steps.extend(&before);
                    steps.extend(goes.then_some(DeleteFile(C)));
                    let form = format!("{steps:?} {org} {order:?}");
                    let mut files = Files::new(org, order);
                    let seen = (files.run(&steps))
                        .unwrap_or_else(|e| panic!("{form}: {e:?}\n{}", files.trace.join("\n")));
                    let trace = files.trace.join("\n");
                    let idle = files.done.keys().find(|name| name.ends_with("did nothing"));
                    assert_eq!(idle, None, "{form}\n{trace}");
                    let told = files.done.contains_key("CAME WriteWaits");
                    assert!(told, "{form}: no notice of the failure\n{trace}");
                    let records = files.records.disk.files.iter();
                    let records: Vec<_> = records.map(|r| r.file.as_str()).collect();
                    let there = 2 + usize::from(!goes);
                    assert_eq!(records.len(), there, "{form}: {records:?}\n{trace}");
                    assert_eq!(seen.store.len(), there, "{form}\n{trace}");
                    assert!(files.waits.is_empty(), "{form}: {:?}\n{trace}", files.waits);
                }
            }
        }
    }
}
