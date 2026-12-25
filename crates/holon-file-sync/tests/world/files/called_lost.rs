use super::Step::*;
use super::check::Case;
use super::check::Stats;
use super::*;

/// Static examples of the big draw: the judge called words lost that a person
/// or the deletion of their page took away.
#[test]
fn files_words_that_the_big_draw_called_lost() {
    let mut stats = Stats::default();
    for (name, mut case) in cases() {
        // In this order the copy comes back before Holon saw its path empty.
        if name == "195" {
            case.orders.push(vec![7, 3, LAST]);
        }
        stats.case(&case);
    }
    stats.report();
}

#[rustfmt::skip]
fn cases() -> Vec<(&'static str, Case)> { vec![
    ("262200", Case { org: false, merges: false, orders: vec![vec![1], vec![5, 6, 3, 5, 4]], steps: vec![Name("@2", "c more"), Placeholder("#2", true), Placeholder("", false), Edit("#0", Op::Replace, 2), DeleteFile("#0"), Rest, BringBack] }),
    ("u2691-1", Case { org: true, merges: true, orders: vec![vec![2, 6, 99]], steps: vec![Move { page: "@1", at: 5, to: "@2", to_at: 4 }, Open("#0"), SaveOpen(Op::Replace, 0), DeleteFile("#0"), Rest, BringBack] }),
    ("u3166-193", Case { org: true, merges: true, orders: vec![vec![2, 6, 99]], steps: vec![Name("@2", "b"), Edit("#2", Op::Delete, 6), DeleteFile("#0"), Rest, BringBack, Rest] }),
("189", Case { org: true, merges: true, orders: vec![vec![6, 6, LAST], vec![LAST, 2, 1, 6, 7]], steps: vec![NoSwap, Edit("#1", Op::Replace, 6), Carry(Carried { from: "#0", at: 6, to: "#0", to_at: 7, what: CarryWhat::CutAlone, paste_first: false, between: 0, typed: Some(Typed::BeforeTheSaves(8)) }), Name("@1", "x/n"), CopyFile("#2", "+3"), Move { page: "@1", at: 6, to: "@0", to_at: 7 }, Rename("#0", "f/d.outline"), Rest, RenameFolder("f", "g")] }),
("195", Case { org: true, merges: false, orders: vec![vec![1, 4, LAST], vec![LAST, 4, 3, 6, 3, 1, LAST]], steps: vec![Name("@1", "c"), Wait(0), Exchange("#1", "*0"), DeletePage("@1"), Go(11), Checkout(true), Go(4), CopyFile("#0", "+3"), Wait(8), Rest, Under("@1", "@2"), DeleteFile("#0"), Go(12), BringBack, Holon("@1", Op::Add, 5), Go(2), Rest] }),
("258", Case { org: true, merges: true, orders: vec![vec![7, 0, LAST, 0], vec![0, 0, 7, 0, 4, 1, 0]], steps: vec![Conflict("#0", true), Carry(Carried { from: "#2", at: 6, to: "#2", to_at: 0, what: CarryWhat::Copy, paste_first: false, between: 6, typed: None }), Edit("#0", Op::Delete, 7), Under("@0", "@2"), Carry(Carried { from: "#2", at: 3, to: "*1", to_at: 3, what: CarryWhat::CutAlone, paste_first: true, between: 0, typed: Some(Typed::BetweenTheSaves(12)) }), Rest, Conflict("", false), Carry(Carried { from: "#1", at: 6, to: "*0", to_at: 0, what: CarryWhat::CutWithAllBelow, paste_first: true, between: 0, typed: None }), Edit("#0", Op::Replace, 4), Move { page: "@2", at: 5, to: "@1", to_at: 7 }, Carry(Carried { from: "#1", at: 5, to: "#1", to_at: 3, what: CarryWhat::Copy, paste_first: true, between: 8, typed: None }), Rest, Edit("#2", Op::AddBelow, 6), Rename("#0", "+3")] }),
("u2535:700", Case { org: true, merges: false, orders: vec![vec![LAST, 3], vec![5, LAST, 1]], steps: vec![Rename("#0", "f/d.outline"), Rest, Closed("f", true), Edit("#2", Op::Add, 0), Closed("f", false), Edit("#0", Op::Replace, 1), ShiftHolon("@1", Shift { at: 0, count: 2, to: 3 }), Holon("@1", Op::Add, 5), Rest, DeletePage("@2"), Checkout(true), ShiftHolon("@0", Shift { at: 6, count: 2, to: 0 }), CopyFile("#1", "+2"), DeleteFile("#0"), Rest, Rename("#0", "+0"), Rest] }),
]}
