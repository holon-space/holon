//! A pasted copy of a line does not hide that its first line lost a word.

use std::collections::BTreeSet;

use holon_file_sync::file_port::SlotName;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::types::FileKey;

use super::case::Action;
use super::case::SaveHow;
use super::case::page_id;
use super::disk::SimDisk;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::editors::edit_text;
use super::fault_cases::Extra;
use super::last_save::store_of_lines;
use super::oracle::Ledger;
use super::oracle::Saver;
use super::oracle::Side;
use super::oracle::forget_copies;
use super::oracle::words_in;
use super::property::Start;
use super::property::Want;
use super::property::run_case;

/// The words that a rest calls lost, of a page with this title and these lines
/// in the store and in the file.
struct Page {
    ledger: Ledger,
    disk: SimDisk,
    notices: Vec<Notice>,
}

impl Page {
    /// `copies`: which line is pasted again, each with a new word.
    fn new(words: usize, copies: &[(TextOp, usize)]) -> (Self, String) {
        forget_copies();
        let mut ledger = Ledger::default();
        for _ in 0..words {
            let word = ledger.type_word(Side::Editor, false);
            ledger.entered([&word]);
        }
        let mut text = "- w1 <<l1>>\n- w2 <<l2>>\n".to_string();
        for (n, (op, at)) in copies.iter().enumerate() {
            text = edit_text(&text, *op, *at, *at, &format!("w{}", n + 3)).unwrap();
        }
        let page = Page {
            ledger,
            disk: SimDisk::default(),
            notices: Vec::new(),
        };
        (page, text)
    }

    fn lost(&mut self, title: &str, lines: &[&str]) -> Option<String> {
        let lines_of = |l: &&str| format!("- {l}\n");
        let text: String = lines.iter().map(lines_of).collect();
        let text = format!("#+ID: p1\n#+TITLE: {title}\n{text}");
        let store = store_of_lines(title, lines);
        let (disk, none) = (&self.disk, BTreeSet::new());
        let end = (self.ledger).check_no_loss(
            &store,
            &page_id(),
            Some(&text),
            disk,
            &self.notices,
            &none,
        );
        let red = end.err()?;
        let word = red.strip_prefix("O1: ").unwrap_or_else(|| panic!("{red}"));
        Some(word.split(' ').next().unwrap().to_string())
    }
}

/// Each row pairs a page in which a word is lost with one in which all stand.
#[test]
fn a_copied_word_stands_only_on_a_line_that_is_no_copy_of_it() {
    use TextOp::PasteMore;
    let one = [(PasteMore, 0)];
    let two = [(PasteMore, 0), (PasteMore, 1)];
    type Row<'a> = (
        &'a str,
        usize,
        &'a [(TextOp, usize)],
        &'a [&'a str],
        Option<&'a str>,
    );
    let rows: [Row; 15] = [
        ("no paste", 2, &[], &["w1", "w2"], None),
        ("no paste", 2, &[], &["x", "w2"], Some("w1")),
        ("a paste", 3, &one, &["w1", "w1 w3", "w2"], None),
        ("a paste", 3, &one, &["x", "w1 w3", "w2"], Some("w1")),
        ("the copy", 3, &one, &["w1", "x", "w2"], Some("w3")),
        (
            "the text of the copy",
            3,
            &one,
            &["w1", "w3", "w2"],
            Some("w1"),
        ),
        (
            "a paste of a paste",
            4,
            &two,
            &["w1", "w1 w3", "w1 w3 w4", "w2"],
            None,
        ),
        (
            "its source",
            4,
            &two,
            &["w1", "x", "w1 w3 w4", "w2"],
            Some("w3"),
        ),
        (
            "its first line",
            4,
            &two,
            &["x", "w1 w3", "w1 w3 w4", "w2"],
            Some("w1"),
        ),
        (
            "the text of the second copy",
            4,
            &two,
            &["w1", "w1 w3", "w3 w4", "w2"],
            Some("w1"),
        ),
        (
            "a word joined into the copy",
            4,
            &one,
            &["w1", "w1 w4 w3", "w2"],
            None,
        ),
        ("it is gone", 4, &one, &["w1", "w1 w3", "w2"], Some("w4")),
        (
            "the two lines joined",
            3,
            &one,
            &["w1 w3", "w1", "w2"],
            None,
        ),
        ("nothing beside them", 3, &one, &["w1 w3", "w2"], Some("w1")),
        (
            "the marker typed over",
            4,
            &one,
            &["x", "w4", "w2"],
            Some("w1"),
        ),
    ];
    for (what, words, copies, lines, want) in rows {
        let (mut page, _) = Page::new(words, copies);
        let lost = page.lost("page", lines);
        assert_eq!(lost.as_deref(), want, "{what}: {lines:?}");
    }
    // The title is no line that a paste copies.
    for (title, want) in [("page w4", None), ("page", Some("w4"))] {
        let (mut page, _) = Page::new(4, &one);
        let lost = page.lost(title, &["w1", "w1 w3", "w2"]);
        assert_eq!(lost.as_deref(), want, "{title}");
    }
}

/// A kept copy and a waiting slot are whole texts: a word stands in them on the
/// same terms as in the page.
#[test]
fn a_kept_text_holds_a_word_only_on_a_line_that_is_no_copy_of_it() {
    for slot in [false, true] {
        for (kept, want) in [("w1", None), ("w1 w3", Some("w1"))] {
            let (mut page, _) = Page::new(3, &[(TextOp::PasteMore, 0)]);
            let at = "page.kept-1.outline";
            page.disk.create(at, &format!("- {kept}\n"));
            page.notices.push(Notice {
                about: About::File(FileKey::parse(at).unwrap()),
                what: if slot {
                    What::TextWaitsInSlot(SlotName(at.into()))
                } else {
                    What::KeptCopy {
                        at: FileKey::parse(at).unwrap(),
                        lost: Vec::new(),
                        page: None,
                        saved: None,
                    }
                },
                question: None,
            });
            let lost = page.lost("page", &["x", "w1 w3", "w2"]);
            assert_eq!(lost.as_deref(), want, "slot {slot}, kept {kept}");
        }
    }
}

/// The copy that stays gives no word back to the ledger: the reason why the
/// first line is gone is noted, and the copy itself is still judged.
#[test]
fn a_first_line_that_a_person_removes_leaves_only_its_copy_to_be_judged() {
    for removed in [false, true] {
        for (left, copy_red) in [("w1 w3", None), ("w3", Some("w1")), ("x", Some("w3"))] {
            let (mut page, _) = Page::new(3, &[(TextOp::PasteMore, 0)]);
            if removed {
                let (old, new) = ("- w1\n- w1 w3\n- w2\n", "- w1 w3\n- w2\n");
                let nobody = Saver::nobody();
                (page.ledger).editor_saves(old, old, old, new, &BTreeSet::new(), &nobody);
            }
            let want = if removed { copy_red } else { Some("w1") };
            let lost = page.lost("page", &[left, "w2"]);
            assert_eq!(lost.as_deref(), want, "removed {removed}, {left}");
        }
    }
}

/// A pasted copy keeps the field of its line, also when a person types a new
/// text over the copy.
#[test]
fn a_copied_field_stands_only_on_its_first_line() {
    for op in [TextOp::Paste, TextOp::PasteMore] {
        for typed_over in [None, Some(TextOp::Edit), Some(TextOp::EditBold)] {
            forget_copies();
            let mut text = "- w1 :p=w5: <<l1>>\n".to_string();
            text = edit_text(&text, op, 0, 0, "w6").unwrap();
            if let Some(over) = typed_over {
                text = edit_text(&text, over, 1, 0, "w7").unwrap();
            }
            assert_eq!(text.matches("w5").count(), 2, "{text}");
            assert!(words_in(&text).contains("w5"), "{text}");
            let gone = text.replacen(":p=w5:", "", 1);
            assert!(
                !words_in(&gone).contains("w5"),
                "{op:?} {typed_over:?} {gone}"
            );
        }
    }
}

/// The world loses the text of the first line in the store and in the file, and
/// no person did it. Only a removal by a person explains it.
#[test]
fn a_lost_first_line_is_red_beside_its_pasted_copy() {
    let typed = |op, at| Action::Type {
        buffer: 0,
        op,
        at,
        other: 0,
    };
    let save = || Action::Save {
        buffer: 0,
        how: SaveHow::InPlace,
    };
    let edit = Action::Holon {
        op: HolonOp::Edit,
        at: 0,
        other: 0,
    };
    let lose = || Action::Extra(Extra::TextLost { at: 0 });
    // Below w1 and w2.
    let copy = 2;
    let paste = || typed(TextOp::PasteMore, 0);
    let with_id = vec![paste()];
    let without_id = vec![paste(), typed(TextOp::StripId, copy)];
    // The org reader refuses a file with an id two times as a whole.
    for (org, pasted) in [(false, &with_id), (false, &without_id), (true, &without_id)] {
        for (what, pasted, end, red) in [
            ("lost without a copy", &vec![], vec![lose()], true),
            ("lost beside its copy", pasted, vec![lose()], true),
            ("Holon types over it", pasted, vec![edit.clone()], false),
            (
                "a program types over it",
                pasted,
                vec![typed(TextOp::Edit, 0), save()],
                false,
            ),
        ] {
            let mut steps = vec![Action::Open { buffer: 0 }];
            steps.extend(pasted.iter().cloned());
            steps.extend([save(), Action::Rest]);
            steps.extend(end);
            steps.push(Action::Rest);
            let end = run_case(org, Start::Both, false, &steps, Want::Nothing, false);
            let end = end.map(|_| ());
            match red {
                true => {
                    let e = end.expect_err(what);
                    assert!(
                        e.contains("O1: w1 (Editor) is lost"),
                        "{what}, org {org}, {pasted:?}: {e}"
                    );
                }
                false => assert_eq!(end, Ok(()), "{what}, org {org}, {pasted:?}"),
            }
        }
    }
}
