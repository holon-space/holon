//! All cases of a change that one side makes beside news that the other side
//! did not read yet. The moments and the changes are few, so none is drawn.

use super::Step::*;
use super::cases::ORDERS;
use super::cases::carry;
use super::cases::in_orders;
use super::check::Case;
use super::check::Stats;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";
const TO_P2: Step = Move {
    page: "p1",
    at: 0,
    to: "p2",
    to_at: 1,
};

/// Assures that no save goes and no change of Holon goes when Holon changes the
/// page at each point of the read of that save, also when nobody told of the
/// save, and when the store did not take it.
#[test]
fn files_holon_changes_a_page_whose_save_is_not_read() {
    let mut cases = Vec::new();
    for holon in [
        Name("p1", "d"),
        DeletePage("p1"),
        Under("p1", "p2"),
        TO_P2,
        Holon("p1", Op::Append, 0),
        Holon("p1", Op::AddBelow, 0),
    ] {
        for op in [Op::Append, Op::Delete] {
            let edit = Edit(A, op, 0);
            cases.extend((0..12).map(|go| vec![edit, Go(go), holon]));
            cases.push(vec![edit, Lose, holon]);
            let fails = Fails(Kind::Apply, Fault::Before);
            cases.extend([2, 6, 10].map(|go| vec![fails, edit, Go(go), holon]));
        }
    }
    in_orders(cases, 1);
}

/// Assures that a word typed in Holon stays when a person deletes both the line
/// and its copy in another file at each point beside the typing.
#[test]
fn files_a_line_with_a_copy_is_deleted_while_holon_types_into_it() {
    let mut cases = Vec::new();
    for (page, at) in [("p1", 0), ("p2", 3)] {
        for op in [Op::Append, Op::AddBelow] {
            for go in 0..12 {
                let copy = Carry(carry(A, 0, B, CarryWhat::Copy));
                let own_goes = Edit(A, Op::Delete, 0);
                let typed = Holon(page, op, at);
                let copy_goes = Edit(B, Op::Delete, 3);
                cases.push(vec![copy, Rest, own_goes, Rest, copy_goes, Go(go), typed]);
                cases.push(vec![copy, Rest, own_goes, Go(go), typed, copy_goes]);
            }
        }
    }
    in_orders(cases, 1);
}

/// Assures that a change in Holon that the feed of the store lost is in the
/// files after the feed starts again, though no more edits come.
#[test]
fn files_a_lost_row_of_the_store_feed_comes_with_the_restart_of_the_feed() {
    let mut lost = 0;
    let mut reds = Vec::new();
    for holon in [
        Holon("p1", Op::Append, 0),
        Holon("p1", Op::Add, 0),
        Holon("p1", Op::Delete, 0),
        TO_P2,
        Name("p1", "d"),
        DeletePage("p1"),
        NewPage("c"),
    ] {
        for org in [false, true] {
            for go in 0..6 {
                for order in &ORDERS[..2] {
                    let mut files = Files::new(org, order);
                    files.run(&[Rest]).expect("the rules hold");
                    files.step(holon);
                    files.step(Go(go));
                    lost += files.told.len() + files.store.told.len();
                    files.told.clear();
                    files.store.told.clear();
                    let pages = files.store.mem.pages();
                    files.tell(Event::FeedRestarted { pages });
                    if let Err(red) = files.rest() {
                        let trace = files.trace.join("\n");
                        reds.push(format!("{holon:?} {org} {go}: {red:?}\n{trace}"));
                    }
                }
            }
        }
    }
    println!("done: {lost} rows of the store feed are lost");
    assert!(lost > 0, "no row was lost");
    assert!(reds.is_empty(), "{} reds, first:\n{}", reds.len(), reds[0]);
}

fn new_files_beside_typing(in_file: bool, go: usize) -> Vec<Step> {
    let typing = Types(Typing {
        page: "p1",
        at: 0,
        in_file,
        go,
        beside: Beside::Change(Op::Append, 1),
    });
    vec![Checkout(true), typing, Rest, Holon("m1", Op::Replace, 0)]
}

/// Assures that the pages of six new files come while a person types into
/// another page, in its file or in Holon, and no word of the typing goes.
#[test]
fn files_new_files_get_their_pages_while_a_person_types() {
    let cases = [(true, 3), (false, 3), (false, 13)];
    let cases = cases.map(|(in_file, go)| new_files_beside_typing(in_file, go));
    in_orders(cases, ORDERS.len());
}

/// No text is lost: a needless kept copy names only the values that no file
/// shows.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_known_red_new_files_get_their_pages_while_a_person_types_into_its_file() {
    in_orders([new_files_beside_typing(true, 13)], ORDERS.len());
}

/// Assures that a deletion counts at each moment of a write of Holon, in the
/// old file and in one that was saved under a new name: the line goes and
/// nothing is told, or it stays with its notice (DELETEDINAWRITE1987).
#[test]
fn files_a_line_is_deleted_beside_a_write_of_holon_in_a_file_with_an_old_or_new_name() {
    let mut stats = Stats::default();
    let mut went = 0;
    for (go, new_name) in (0..=20).flat_map(|go| [(go, false), (go, true)]) {
        let mut steps = vec![Holon("p1", Op::Append, 2), Go(go), Edit(A, Op::Delete, 0)];
        steps.extend(new_name.then_some(SaveAs {
            from: A,
            to: C,
            op: Op::Append,
            at: 0,
            between: NameGap::None,
        }));
        let first = vec![2, 99, 99, 2, 2, 6, 99];
        stats.case(&Case {
            org: false,
            merges: true,
            orders: vec![first.clone(), vec![99, 99, 2, 99, 99, 7, 3]],
            steps: steps.clone(),
        });
        let mut files = Files::new(false, &first);
        files.merges(true);
        if let Ok(seen) = files.run(&steps) {
            let stands = (seen.store["p1"].iter()).any(|l| l.id.as_deref() == Some("l1"));
            let told = seen.notices.iter().any(|n| match &n.what {
                What::LinesStay(lines) => lines.iter().any(|l| l.id() == "l1"),
                _ => matches!(&n.about, About::Line(l) if l.id() == "l1"),
            });
            assert_eq!(
                stands, told,
                "{steps:?} {:?} {:?}",
                seen.store["p1"], seen.notices
            );
            went += usize::from(!stands);
        }
    }
    stats.report();
    assert!(went > 0, "no deletion counted");
}

/// Assures that a cut line which stays above a page counts as cut until its
/// file shows it again: pasted late, after another edit, it stands once.
#[test]
fn files_a_cut_line_that_stays_is_pasted_after_the_next_edit() {
    const BELOW: &str = "a/w1/c.outline";
    let mut reds = Vec::new();
    let mut pastes = 0;
    for (to, order) in [BELOW, A]
        .into_iter()
        .flat_map(|to| ORDERS.map(|order| (to, order)))
    {
        for (first, second) in (0..=16).flat_map(|f| [0, 1, 2, 4, 7, 12].map(|s| (f, s))) {
            let mut files = Files::new(false, order);
            files.merges(true);
            files
                .run(&[NewPageBelow("p1", "c", 0)])
                .expect("the rules hold");
            let line = files.outline(A).expect("a file").lines[0].clone();
            files.cut(A, std::slice::from_ref(&line));
            files.step(Go(first));
            files.step(Edit(A, Op::Append, 1));
            files.step(Go(second));
            let Some(there) = files.outline(to) else {
                continue;
            };
            // Holon wrote it back already, and no text has an id two times.
            if find(&files.outline(A).expect("a file").lines, &line).is_some() {
                continue;
            }
            pastes += 1;
            let mut pasted = line.clone();
            if to == A {
                pasted.text.push_str(" typed");
            }
            files.paste(to, there.lines.last(), std::slice::from_ref(&pasted));
            let end = files.rest();
            let right = end.as_ref().is_ok_and(|seen| {
                let lines = seen.store.values().flatten();
                let of_it = lines.filter(|l| word_list(&l.text).iter().any(|w| w == "w1"));
                Vec::from_iter(of_it.map(|l| l.text.as_str())) == [pasted.text.as_str()]
            });
            if !right {
                let trace = files.trace.join("\n");
                reds.push(format!("{to} {order:?} {first} {second}: {end:?}\n{trace}"));
            }
        }
    }
    println!("done: {pastes} late pastes");
    assert!(pastes > 0, "no paste came before the write");
    assert!(reds.is_empty(), "{} reds, first:\n{}", reds.len(), reds[0]);
}

/// Holon ends so many moments after the last of these steps.
fn holon_ends(cases: impl IntoIterator<Item = (Vec<Step>, usize)>, then: &[Step]) {
    let cases = cases.into_iter().map(|(mut steps, go)| {
        steps.extend([Go(go), Crash(0)]);
        steps.extend(then);
        steps
    });
    in_orders(cases, 3);
}

/// Assures that a pasted line and the word typed after it stand when Holon ends
/// at each moment of the take-in.
#[test]
fn files_holon_ends_after_a_paste_and_one_more_word() {
    let cases = (5..=31).flat_map(|go| {
        [(A, B), (B, A)].map(|(from, to)| {
            let paste = Carried {
                to_at: 1,
                ..carry(from, 3, to, CarryWhat::CutAlone)
            };
            (vec![Carry(paste), Lose, Edit(to, Op::Append, 2)], go)
        })
    });
    holon_ends(cases, &[Rest, AllStand(&["w7"])]);
}

/// Assures that a cut line which a write brought back is no copy after an end
/// of Holon: a new word of Holon in it wins over the text that Holon wrote.
#[test]
fn files_holon_ends_after_it_typed_into_a_line_that_a_person_cut() {
    let cases = (0..24).flat_map(|go| {
        [0, 2].map(|typed| {
            let cut = [NewPageBelow("p1", "c", 0), Rest, Edit(A, Op::Delete, 0)];
            let word = [Go(go), Holon("p1", Op::Replace, 0)];
            ([&cut[..], &word].concat(), typed)
        })
    });
    holon_ends(cases, &[]);
}

/// Assures that a word of Holon stays when git shows an older text of its file
/// and Holon ends at each step of the take-in of that text.
#[test]
fn files_holon_ends_in_the_take_in_of_an_older_text_beside_a_word_of_holon() {
    let word = Holon("p1", Op::Append, 1);
    let cases = (0..=30).flat_map(|go| {
        [[word, Switch], [Switch, word]].map(|both| {
            let steps = [&[Edit(A, Op::Append, 3), Rest][..], &both].concat();
            (steps, go)
        })
    });
    holon_ends(cases, &[]);
}
