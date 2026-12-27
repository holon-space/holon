//! The everyday cut and paste between two editor windows: the text with the
//! pasted and changed line is saved first, the text without the old line later.

use holon_file_sync::record::Overruled;

use super::Step::*;
use super::cases::ORDERS;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Cut {
    Headline,
    Block,
}

/// What else makes Holon write file b between the two saves, or changes the
/// line before them.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Beside {
    Nothing,
    /// A new line of the same save.
    NewLine,
    HolonTypesThere,
    /// Holon changed the cut line and wrote it out, long enough before.
    TypedBefore,
    /// Holon wrote a word into the file, and the pasted text is from a window
    /// without it.
    OldWindow,
    /// Holon changes the original after the paste.
    HolonTypesIntoIt,
}

const fn copy(below_new: bool) -> Step {
    PasteBlock(PastedBlock {
        from: A,
        at: 2,
        to: B,
        below_new,
        edited: true,
        how: PasteHow::Copy,
        between: 0,
    })
}

fn steps(cut: Cut, beside: Beside, seconds: u64) -> Vec<Step> {
    let line = 2 + usize::from(cut == Cut::Block);
    let mut steps = match cut {
        Cut::Headline => vec![],
        Cut::Block => vec![PutBlock(A, 2, BlockKind::Source), Rest],
    };
    if beside == Beside::TypedBefore {
        steps.extend([Holon("p1", Op::Append, line), Rest]);
    }
    match cut {
        Cut::Headline => steps.extend([
            Carry(Carried {
                from: A,
                at: 2,
                to: B,
                to_at: 2,
                what: CarryWhat::Copy,
                paste_first: false,
                typed: (beside == Beside::OldWindow).then_some(Typed::BeforeTheSaves(16)),
                between: 0,
            }),
            Edit(B, Op::Append, 3),
        ]),
        Cut::Block => steps.push(copy(beside == Beside::NewLine)),
    }
    if beside == Beside::NewLine {
        steps.push(Edit(B, Op::Add, 0));
    }
    let wait = seconds * 1_000;
    let then = match beside {
        Beside::HolonTypesThere => Some(Holon("p2", Op::Append, 0)),
        Beside::HolonTypesIntoIt => Some(Holon("p1", Op::Append, line)),
        _ => None,
    };
    match then {
        Some(step) => steps.extend([Wait(500), step, Wait(wait - 500)]),
        None => steps.push(Wait(wait)),
    }
    steps.push(Edit(A, Op::Delete, 2));
    steps
}

/// The lines with the text that was cut, as `place: text`, and what is told.
fn end(cut: Cut, seen: &Seen) -> String {
    let of_it = |l: &&Line| match cut {
        Cut::Headline => word_list(&l.text).contains(&"w3".into()),
        Cut::Block => is_block_text(&l.text),
    };
    let store = seen.store.iter();
    let files = (seen.files.iter()).filter_map(|(path, f)| Some((path, &f.page.as_ref()?.1)));
    let stands: Vec<String> = (store.chain(files))
        .flat_map(|(at, lines)| {
            let lines = lines.iter().filter(of_it);
            lines.map(move |l| format!("{at}: {}", word_list(&l.text).join(" ")))
        })
        .collect();
    let told: Vec<_> = seen.notices.iter().map(|n| (&n.about, &n.what)).collect();
    format!("{stands:?} kept {:?} told {told:?}", seen.kept.values())
}

/// Assures that the changed text stands alone, on the page of the paste and in
/// its file, without a notice, however late the other window is saved.
#[test]
fn files_a_line_is_pasted_with_a_new_word_and_cut_from_its_old_file_later() {
    let mut wrong = Vec::new();
    for cut in [Cut::Headline, Cut::Block] {
        for beside in [
            Beside::Nothing,
            Beside::NewLine,
            Beside::HolonTypesThere,
            Beside::TypedBefore,
        ] {
            for seconds in [1, 5, 20, 40] {
                for org in [false, true] {
                    let mut ends: BTreeMap<String, usize> = BTreeMap::new();
                    for order in ORDERS {
                        let mut files = Files::new(org, order);
                        let steps = steps(cut, beside, seconds);
                        let end = match files.run(&steps) {
                            Ok(seen) => {
                                let new = words_of_paste(cut, beside);
                                let good = [format!("p2: {new}"), format!("{B}: {new}")];
                                let good = format!("{good:?} kept [] told []");
                                let end = end(cut, &seen);
                                if end == good { "GOOD".into() } else { end }
                            }
                            Err(broken) => format!("RED {broken:?}"),
                        };
                        let idle = files.done.keys().find(|k| k.ends_with("nothing"));
                        assert_eq!(idle, None, "{steps:?}");
                        *ends.entry(end).or_default() += 1;
                    }
                    println!("ROW {cut:?} {beside:?} {seconds} s org {org}: {ends:?}");
                    if ends.keys().any(|end| end != "GOOD") {
                        wrong.push((cut, beside, seconds, org));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} rows: {wrong:?}", wrong.len());
}

/// Assures that a change of the line that the pasted text does not have stands
/// at the place of the paste, and that the pasted text is in one kept copy with
/// one notice, which nobody calls an older text.
#[test]
fn files_an_edited_paste_goes_over_no_word_that_it_does_not_have() {
    let cases = [
        (Cut::Headline, Beside::OldWindow, "w3 w7", "w8"),
        (Cut::Headline, Beside::HolonTypesIntoIt, "w3 w8", "w7"),
        (Cut::Block, Beside::HolonTypesIntoIt, "w7 w8 w11", "w10"),
    ];
    let mut wrong = Vec::new();
    for (cut, beside, stands, kept) in cases {
        for seconds in [5, 20] {
            for org in [false, true] {
                for order in ORDERS {
                    let steps = steps(cut, beside, seconds);
                    let mut files = Files::new(org, order);
                    let seen = (files.run(&steps))
                        .unwrap_or_else(|broken| panic!("{steps:?} org {org}: {broken:?}"));
                    let idle = files.done.keys().find(|k| k.ends_with("nothing"));
                    assert_eq!(idle, None, "{steps:?}");
                    let lines = |lines: &[Line]| -> Vec<String> {
                        let texts = lines.iter().map(|l| word_list(&l.text).join(" "));
                        texts.collect()
                    };
                    let on_page = lines(&seen.store["p2"]);
                    let in_file = seen.files[B].page.as_ref().map(|page| lines(&page.1));
                    let has = |lines: &[String]| {
                        lines.iter().filter(|l| *l == stands).count() == 1
                            && !lines.iter().any(|l| l.split(' ').any(|w| w == kept))
                    };
                    let copies = Vec::from_iter(
                        (seen.kept.iter())
                            .filter(|(_, text)| text.split_whitespace().any(|word| word == kept)),
                    );
                    let is_told = |name: &str| {
                        let of = |n: &&Notice| matches!(&n.what, What::KeptCopy { at, .. } if at.as_str() == name);
                        seen.notices.iter().filter(of).count() == 1
                    };
                    let one_told = matches!(&copies[..], [(name, _)] if is_told(name));
                    let old_text = What::Overruled(Overruled::OldText);
                    let called_old = seen.notices.iter().any(|n| n.what == old_text);
                    let stands = has(&on_page) && in_file.is_some_and(|l| has(&l));
                    if !(stands && one_told && !called_old) {
                        println!(
                            "WRONG {cut:?} {beside:?} {seconds} s org {org}: {}",
                            end(cut, &seen)
                        );
                        wrong.push((cut, beside, seconds, org));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} runs: {wrong:?}", wrong.len());
}

/// The words of the changed line, as [`Ledger::new_word`] numbers them.
const fn words_of_paste(cut: Cut, beside: Beside) -> &'static str {
    match (cut, beside) {
        (Cut::Headline, Beside::TypedBefore) => "w3 w7 w8",
        (Cut::Headline, _) => "w3 w7",
        (Cut::Block, Beside::TypedBefore) => "w7 w8 w9 w11",
        (Cut::Block, _) => "w7 w8 w10",
    }
}
