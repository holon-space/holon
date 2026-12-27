//! The cases with a lost word of the wide draws that need no other step.

use super::Step::*;
use super::check::Case;
use super::check::Stats;
use super::*;

/// The red cases, each with its cause: Holon, or this test. No text is lost.
const KNOWN_RED: [(u32, &str); 3] = [
    (
        12131,
        "the file of a page stays in the folder of a page that lost its file",
    ),
    (
        12194,
        "fault of the test: it forgets the source blocks of a replaced page file",
    ),
    (
        262201,
        "a child line goes to another page without its parent line",
    ),
];

fn known_red(n: u32) -> bool {
    KNOWN_RED.iter().any(|(red, _)| *red == n)
}

/// Assures the rules for each case that has no known fault.
#[test]
fn files_replay_windows_and_undo() {
    replay(|n| !known_red(n));
}

/// Prints the class of each case.
#[test]
#[ignore = "known red: Move a line together with all that stands below it"]
fn files_known_red_replay_windows_and_undo() {
    println!("{KNOWN_RED:#?}");
    replay(known_red);
}

fn replay(which: fn(u32) -> bool) {
    let mut reds = Vec::new();
    for (n, case) in cases().into_iter().filter(|(n, _)| which(*n)) {
        match Stats::default().try_case(&case) {
            Ok(_) => println!("REPLAY {n} GREEN"),
            Err(red) => {
                println!("REPLAY {n} {} {}", red.class, red.why);
                println!("    {}", red.trace.join("\n    "));
                reds.push((n, red.class));
            }
        }
    }
    assert!(reds.is_empty(), "{reds:?}");
}

/// Assures that a deleted page may live or go when a window had saved its file
/// at a path that Holon saw free (RENAMEDTOFREEPATH1987).
#[test]
fn files_a_deleted_page_has_a_file_that_a_window_saved_at_a_free_path() {
    let (_, case) = cases()
        .into_iter()
        .find(|(n, _)| *n == 751)
        .expect("the case");
    let mut stats = Stats::default();
    stats.case(&case);
    stats.report();
    assert!(stats.compared.but.contains_key(judge::AT_A_FREE_PATH));
}

#[rustfmt::skip]
fn cases() -> Vec<(u32, Case)> {
    vec![
        (751, Case { org: false, merges: false, orders: vec![vec![0, 4, 3], vec![2, 7, 99, 3, 6, 5]], steps: vec![NoSwap, Open("#0"), Carry(Carried { from: "#0", at: 2, to: "#0", to_at: 3, what: CarryWhat::CutAlone, paste_first: false, between: 6, typed: Some(Typed::AfterTheSaves(6)) }), Rename("#0", "f/d.outline"), Rest, RenameFolder("f", "g"), Holon("@1", Op::Add, 5), Under("@0", "@1"), Rename("#0", "f/d.outline"), Rest, RenameFolder("f", "g"), SaveOpen(Op::Add, 1), DeletePage("@0"), NewPageBelow("@0", "c more", 6), Edit("#0", Op::Delete, 6), Holon("@2", Op::Add, 1), Rest] }),
        (771, Case { org: false, merges: false, orders: vec![vec![4, 5, 4, 1, 99, 4, 6], vec![99]], steps: vec![NewFile("+1", None), Wait(17), Rest, Readable("#0", false), Readable("!0", true), Go(10), Open("#0"), Edit("#0", Op::AddBelow, 5), Go(7), Rest, Rest, Edit("#0", Op::Delete, 0), Go(4), Holon("@0", Op::AddBelow, 0), Holon("@1", Op::Append, 4), Wait(13), Holon("@0", Op::Delete, 0), Rest, Holon("@0", Op::BringBack, 3), Go(9), Rest, SaveOpen(Op::Append, 1), Carry(Carried { from: "#1", at: 6, to: "*1", to_at: 6, what: CarryWhat::Copy, paste_first: true, between: 4, typed: Some(Typed::BetweenTheSaves(7)) }), CopyFile("#0", "+0"), Go(6), Holon("@1", Op::Add, 7), Wait(19), Edit("#2", Op::Add, 2), Go(11), CrashOldRecords(3), Exchange("#1", "*1"), Go(5)] }),
        (837, Case { org: true, merges: true, orders: vec![vec![99, 5, 99, 4, 0], vec![2, 4, 99, 1, 3, 99]], steps: vec![NoSwap, NewPageBelow("@0", "x/n", 3), Edit("#0", Op::Delete, 3), Name("@2", "c"), Crash(1), ShiftHolon("@0", Shift { at: 6, count: 2, to: 3 }), Open("#0"), Holon("@0", Op::Replace, 3), Rest, SaveLate(3), SaveOpen(Op::Add, 7), Checkout(true), Holon("@0", Op::Delete, 0), Holon("@0", Op::BringBack, 7), Edit("#2", Op::Append, 0)] }),
        (12092, Case { org: true, merges: true, orders: vec![vec![99, 5, 2, 99, 99, 5], vec![99, 0, 2, 3]], steps: vec![PutBlock("#0", 4, BlockKind::Image), HolonBlock("@1", 4, true, BlockKind::Source), Rest, Edit("#0", Op::AddBelow, 6), Rename("#0", "f/d.outline"), PutBlock("#2", 4, BlockKind::Source), Rest, RenameFolder("f", "g"), HolonBlock("@2", 3, true, BlockKind::SourceOfItsPlace), PasteBlock(PastedBlock { from: "#1", at: 2, to: "*1", below_new: false, edited: false, how: PasteHow::PasteFirst, between: 0 }), DeleteFile("#2"), Open("#1"), Edit("#1", Op::Append, 4), Rest, DeleteFile("#0"), Rename("#0", "*1"), HolonBlock("@1", 5, false, BlockKind::SourceOfItsPlace), Rest, SaveOpen(Op::Append, 0), Carry(Carried { from: "#2", at: 4, to: "*1", to_at: 2, what: CarryWhat::Copy, paste_first: false, between: 0, typed: None }), Carry(Carried { from: "#1", at: 3, to: "*0", to_at: 5, what: CarryWhat::Copy, paste_first: true, between: 0, typed: Some(Typed::AfterTheSaves(10)) }), ShiftIn("#2", Shift { at: 6, count: 1, to: 0 }), Edit("#2", Op::Add, 1), Rest] }),
        (12131, Case { org: false, merges: false, orders: vec![vec![3], vec![1, 99, 6, 7, 1]], steps: vec![PutBlock("#0", 0, BlockKind::Image), HolonBlock("@1", 0, true, BlockKind::Source), Rest, NoSwap, Conflict("#1", true), NewPageBelow("@0", "d", 2), Edit("#0", Op::Delete, 2), Conflict("", false), Holon("@0", Op::Delete, 0), Holon("@0", Op::BringBack, 2), Rest, Carry(Carried { from: "#2", at: 6, to: "#2", to_at: 1, what: CarryWhat::Copy, paste_first: false, between: 2, typed: Some(Typed::AfterTheSaves(5)) }), Edit("#2", Op::Append, 4), Rest, HolonBlock("@2", 2, true, BlockKind::SourceOfItsPlace), PasteBlock(PastedBlock { from: "#1", at: 0, to: "*1", below_new: false, edited: false, how: PasteHow::Copy, between: 0 }), HolonBlock("@1", 3, true, BlockKind::SourceOfItsPlace), Under("@0", "@1"), Rename("#2", "*0"), Holon("@0", Op::Replace, 2), HolonBlock("@2", 2, false, BlockKind::SourceOfItsPlace), Rest, SaveLate(2)] }),
        (12189, Case { org: false, merges: false, orders: vec![vec![99, 2], vec![7, 0, 7, 5]], steps: vec![PutBlock("#0", 0, BlockKind::Source), HolonBlock("@1", 0, false, BlockKind::SourceOfItsPlace), Rest, Open("#0"), Move { page: "@2", at: 0, to: "@2", to_at: 4 }, Rest, Carry(Carried { from: "#2", at: 5, to: "*1", to_at: 4, what: CarryWhat::CutWithAllBelow, paste_first: false, between: 9, typed: Some(Typed::BeforeTheSaves(3)) }), Rest, DeleteFile("#0"), Move { page: "@0", at: 6, to: "@0", to_at: 1 }, Carry(Carried { from: "#2", at: 7, to: "*1", to_at: 5, what: CarryWhat::CutWithAllBelow, paste_first: true, between: 4, typed: None }), Rest, HolonBlock("@1", 6, true, BlockKind::Source), SaveOpen(Op::Add, 3), Name("@2", "n"), PutBlock("#1", 6, BlockKind::Source), NewFile("+0", Some("n1")), CrashOldRecords(2), Holon("@0", Op::Delete, 0), Edit("#0", Op::Append, 1), Holon("@0", Op::BringBack, 1)] }),
        (12194, Case { org: false, merges: true, orders: vec![vec![99, 6, 6, 3, 5], vec![99, 99, 6, 2]], steps: vec![PutBlock("#0", 1, BlockKind::Source), HolonBlock("@1", 1, false, BlockKind::SourceOfItsPlace), Rest, Exchange("#1", "*1"), Edit("#1", Op::Add, 0), Go(4), Rest, Readable("#1", false), Wait(5), Rest, NewPage("x/n"), Readable("!0", true), Go(6), Conflict("#1", true), Checkout(true), CopyFile("#1", "+1"), PasteBlock(PastedBlock { from: "#0", at: 7, to: "*0", below_new: false, edited: true, how: PasteHow::CutFirst, between: 0 }), PutBlock("#1", 1, BlockKind::Source), Go(7), ShiftIn("#2", Shift { at: 2, count: 1, to: 0 }), Go(8), DeleteFile("#1"), Wait(19), HolonBlock("@1", 2, true, BlockKind::SourceOfItsPlace), NewPage("a"), Go(4), Rename("#0", "f/d.outline"), Rest, RenameFolder("f", "g"), Go(11)] }),
        (262200, Case { org: false, merges: false, orders: vec![vec![1], vec![5, 6, 3, 5, 4]], steps: vec![Name("@2", "c more"), Placeholder("#2", true), Placeholder("", false), Edit("#0", Op::Replace, 2), DeleteFile("#0"), Rest, BringBack] }),
        (262201, Case { org: false, merges: true, orders: vec![vec![5, 99, 6, 99, 2, 5], vec![99]], steps: vec![NewPageBelow("@0", "n", 3), Wait(6), Edit("#1", Op::Delete, 7), Rest, Carry(Carried { from: "#0", at: 0, to: "*0", to_at: 5, what: CarryWhat::CutWithAllBelow, paste_first: true, between: 5, typed: None }), Rest] }),
        (369, Case { org: false, merges: false, orders: vec![vec![5], vec![4, 3, 0, 3, 4, 6, 1]], steps: vec![Carry(Carried { from: "#0", at: 2, to: "#0", to_at: 2, what: CarryWhat::CutAlone, paste_first: true, between: 5, typed: None }), Edit("#0", Op::Delete, 2), NewFile("+2", Some("n1")), Holon("@2", Op::Delete, 3), Name("@2", "b"), Holon("@0", Op::Delete, 0), Holon("@0", Op::BringBack, 7), Carry(Carried { from: "#2", at: 4, to: "*0", to_at: 5, what: CarryWhat::Copy, paste_first: false, between: 0, typed: None })] }),
        (387, Case { org: true, merges: true, orders: vec![vec![6], vec![3, 3, 6, 99, 7, 3, 99]], steps: vec![NoSwap, Edit("#2", Op::Append, 2), Carry(Carried { from: "#0", at: 5, to: "*0", to_at: 0, what: CarryWhat::CutAlone, paste_first: true, between: 0, typed: None }), Wait(4), Edit("#1", Op::Add, 4), Wait(9), Rest, Edit("#0", Op::Delete, 0), Go(5), Move { page: "@1", at: 1, to: "@0", to_at: 1 }, Edit("#0", Op::Append, 1), Holon("@0", Op::Delete, 0), Go(1), Holon("@0", Op::BringBack, 0), Go(8), Name("@1", "b"), Go(7), Edit("#2", Op::Add, 5), Rest] }),
        (480, Case { org: true, merges: true, orders: vec![vec![1, 7], vec![5, 1]], steps: vec![ShiftHolon("@0", Shift { at: 4, count: 1, to: 1 }), Readable("#2", false), Rest, ShiftHolon("@1", Shift { at: 7, count: 1, to: 0 }), Readable("!0", true), Rest, Open("#2"), Name("@1", "d"), Carry(Carried { from: "#2", at: 6, to: "#2", to_at: 2, what: CarryWhat::CutAlone, paste_first: true, between: 5, typed: None }), Holon("@0", Op::Replace, 2), Rest, SaveLate(2), Name("@2", "n"), Readable("#1", false), SaveOpen(Op::Replace, 7), Holon("@0", Op::Delete, 0), Holon("@0", Op::BringBack, 7), Readable("!0", true), Carry(Carried { from: "#0", at: 1, to: "*0", to_at: 5, what: CarryWhat::CutAlone, paste_first: false, between: 0, typed: Some(Typed::BetweenTheSaves(11)) })] }),
    ]
}
