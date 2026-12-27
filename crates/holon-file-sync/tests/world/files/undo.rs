//! A person types a word into a line, and the user of Holon deletes this line
//! and undoes it (UNDOBESIDETYPED1987).

use super::super::oracle::words_in;
use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Stats;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
const DELETE: Step = Holon("p1", Op::Delete, 0);
const UNDO: Step = Holon("p1", Op::BringBack, 0);

/// What becomes of the file that has the word.
const ENDS: [&[Step]; 5] = [
    &[],
    &[DeleteFile(A)],
    &[DeleteFile(A), Go(0), BringBack],
    &[Rename(B, A)],
    &[Holon("p1", Op::Append, 1), DeleteFile(A)],
];

/// How often a word was read and not yet stored as its file went, and how
/// often no read had ended with it.
#[derive(Debug, Default)]
struct Met {
    read: u32,
    unread: u32,
    /// The word lives only in the page that went with its file.
    thrown_away: u32,
    /// See [`UNDONE_IN_A_FILE_BACK`].
    undone_in_a_file_back: u64,
    /// What went wrong, and the first trace of it.
    red: Vec<String>,
}

impl Met {
    fn green(&self) {
        let Some(first) = self.red.first() else {
            return;
        };
        let all = Vec::from_iter(self.red.iter().map(|red| {
            let line = red.lines().next().unwrap();
            line.split(" is lost: Seen").next().unwrap()
        }));
        let count = all.len();
        panic!("{count} red runs: {}\nthe first: {first}", all.join("\n"));
    }
}

/// `edit` is a step of `steps`; none: no word of the person.
fn runs(steps: &[Step], edit: Option<Step>, met: &mut Met) {
    for (org, order, go, end) in [false, true].into_iter().flat_map(|org| {
        ORDERS[..3].iter().flat_map(move |order| {
            (0..=14).flat_map(move |go| ENDS.map(|end| (org, *order, go, end)))
        })
    }) {
        let case = format!("org {org}, {order:?}, {steps:?}, go {go}, then {end:?}");
        let mut files = Files::new(org, order);
        files.start();
        files.rest().expect("the start is at rest");
        let mut word = None;
        for step in steps {
            let before = words_in(files.disk.text(A).unwrap());
            files.step(*step);
            if Some(*step) == edit {
                let after = words_in(files.disk.text(A).unwrap());
                word = after.difference(&before).next().cloned();
            }
        }
        assert_eq!(word.is_some(), edit.is_some(), "{case}");
        files.step(Go(go));
        let seen = files.seen();
        let stored = |seen: &Seen| {
            let mut lines = seen.store.values().flatten();
            word.as_ref()
                .is_none_or(|word| lines.any(|l| words_in(&l.text).contains(word)))
        };
        let read = (word.as_ref()).is_none_or(|word| words_in(&seen.known[A]).contains(word));
        if !end.is_empty() && !stored(&seen) {
            *(if read { &mut met.read } else { &mut met.unread }) += 1;
        }
        for step in end {
            files.step(*step);
        }
        let ended = files.rest();
        met.undone_in_a_file_back += files.excused.get(UNDONE_IN_A_FILE_BACK).unwrap_or(&0);
        let seen = match ended {
            Ok(seen) => seen,
            Err(broken) => {
                let trace = files.trace.join("\n    ");
                met.red.push(format!("{case}: {broken:?}\n    {trace}"));
                continue;
            }
        };
        let kept = || {
            let mut texts = seen.files.values();
            texts.any(|f| words_in(&f.text).contains(word.as_ref().unwrap()))
        };
        // READISKEPT1987: the file went after the take-in, so its page went
        // with the word.
        let thrown_away = || {
            let gone = files.store.mem.deletions.get(&EntityUri::block("p1"));
            // The first one is the page itself.
            let mut lines = gone.into_iter().flat_map(|gone| &gone[1..]);
            lines.any(|l| words_in(&shown_text(&l.block)).contains(word.as_ref().unwrap()))
        };
        if (read || end.is_empty()) && !stored(&seen) && !kept() {
            if thrown_away() {
                met.thrown_away += 1;
            } else {
                let trace = files.trace.join("\n    ");
                met.red
                    .push(format!("{case}: {word:?} is lost: {seen:?}\n    {trace}"));
            }
        }
    }
}

/// Assures that the word lives in Holon, in a copy or in the page that went
/// with its file, also when the file goes after a read of it and before its
/// take-in.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_an_undo_beside_a_typed_word_keeps_the_word() {
    for edit in [
        Edit(A, Op::Replace, 0),
        Edit(A, Op::Append, 0),
        Edit(A, Op::Append, 1),
    ] {
        let mut met = Met::default();
        for go in [0, 6].map(Go) {
            runs(&[edit, DELETE, go, UNDO], Some(edit), &mut met);
            runs(&[DELETE, go, edit, UNDO], Some(edit), &mut met);
        }
        met.green();
        assert!(met.read > 0 && met.unread > 0, "{edit:?}: {met:?}");
    }
}

/// The opposite cases: no undo, and no word of the person.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_a_deletion_with_no_undo_or_no_word_ends_well() {
    let edit = Edit(A, Op::Append, 0);
    let mut met = Met::default();
    runs(&[edit, DELETE], Some(edit), &mut met);
    runs(&[DELETE, Go(2), UNDO], None, &mut met);
    met.green();
    assert!(met.read > 0 && met.unread > 0, "{met:?}");
}

/// A word of Holon that no file had yet is no old text: the undo brings it
/// back, and it stays beside the word that replaced the old text in the file.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_an_undo_keeps_a_word_of_holon_that_no_file_had() {
    let edit = Edit(A, Op::Replace, 0);
    let mut met = Met::default();
    for go in [0, 1, 2, 3].map(Go) {
        let steps = [Holon("p1", Op::Append, 0), DELETE, go, edit, UNDO];
        runs(&steps, Some(edit), &mut met);
    }
    met.green();
    assert!(met.undone_in_a_file_back > 0, "{met:?}");
}

fn count_of(stats: &Stats, excuse: &str) -> u64 {
    stats.excused.get(excuse).copied().unwrap_or_default()
}

/// OLDCOPY1987, rule (b): the word that Holon wrote over the one of the copy is
/// in a kept copy.
#[test]
fn files_an_older_copy_that_becomes_the_file_keeps_the_later_word() {
    const C: &str = "g/d.outline";
    let mut stats = Stats::default();
    for org in [false, true] {
        for order in ORDERS {
            for go in [0, 1, 4, 8] {
                let steps = vec![
                    CopyFile(A, C),
                    Rest,
                    Edit(C, Op::Append, 0),
                    DeleteFile(A),
                    Go(go),
                    Holon("p1", Op::Replace, 2),
                ];
                stats.case(&Case {
                    org,
                    merges: true,
                    orders: vec![order.to_vec()],
                    steps,
                });
            }
        }
    }
    stats.report();
    assert!(count_of(&stats, judge::COPY_STANDS) > 0, "{stats:?}");
}

/// A stop ends the call that hangs: then Holon has what the file has.
#[test]
#[ignore = "known red: Keep each text when copies of one line stand in several files"]
fn files_a_block_pasted_beside_a_hanging_read_comes_in_after_a_stop() {
    let mut stats = Stats::default();
    let paste = PastedBlock {
        from: A,
        at: 2,
        to: B,
        below_new: false,
        edited: true,
        how: PasteHow::CutFirst,
        between: 6,
    };
    for order in [&[0, 1, 4, 7], &[7, 7, 4, 7]] {
        stats.case(&Case {
            org: true,
            merges: true,
            orders: vec![order.to_vec()],
            steps: vec![
                PutBlock(A, 2, BlockKind::Image),
                Edit(A, Op::Add, 2),
                DeletePage("p1"),
                Rest,
                HolonBlock("p2", 1, false, BlockKind::SourceOfItsPlace),
                Hang,
                PasteBlock(paste),
                DeleteFile(A),
                Rest,
                BringBack,
                Crash(0),
                Rest,
            ],
        });
    }
    stats.report();
}

/// Another job reads the file while a call of the write hangs. The line was cut
/// from its old file, so only the file that hangs has it, and it stays in the
/// store until the call ends.
#[test]
#[ignore = "known red: Keep each text when copies of one line stand in several files"]
fn files_a_line_stands_in_a_file_that_a_later_call_read_beside_a_hanging_one() {
    let mut stats = Stats::default();
    let paste = PastedBlock {
        from: A,
        at: 2,
        to: B,
        below_new: false,
        edited: true,
        how: PasteHow::CutFirst,
        between: 6,
    };
    for order in [&[0, 1, 4, 7], &[7, 7, 4, 7]] {
        stats.case(&Case {
            org: true,
            merges: true,
            orders: vec![order.to_vec()],
            steps: vec![
                PutBlock(A, 2, BlockKind::Image),
                Edit(A, Op::Add, 2),
                DeletePage("p1"),
                Rest,
                HolonBlock("p2", 1, false, BlockKind::SourceOfItsPlace),
                Hang,
                PasteBlock(paste),
                DeleteFile(A),
                Rest,
                BringBack,
            ],
        });
    }
    stats.report();
    let met = count_of(&stats, judge::PASTED_BESIDE_A_HANG);
    assert!(met > 0, "{stats:?}");
}
