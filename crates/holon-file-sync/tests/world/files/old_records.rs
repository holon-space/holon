//! The first start on the records of the program before this sync, which know
//! no time of a file. A person edits the pages before the first looks at their
//! files.

use holon_file_sync::record::Owed;
use proptest::prelude::*;

use super::cases::ORDERS;
use super::*;

const PAGES: [(&str, &str); 3] = [
    ("p1", "a.outline"),
    ("p2", "b.outline"),
    ("p9", "c.outline"),
];

const OPS: [HolonOp; 9] = [
    HolonOp::Edit,
    HolonOp::Append,
    HolonOp::Middle,
    HolonOp::CutLast,
    HolonOp::AddAfter,
    HolonOp::AddChild,
    HolonOp::Move,
    HolonOp::SetShown,
    HolonOp::SetTask,
];

#[derive(Debug, Clone, Copy)]
struct Early {
    op: HolonOp,
    at: usize,
    other: usize,
    /// Holon changed the page before the update, and no file has it.
    before_the_stop: bool,
    /// A person gave the same line another text in the file while Holon was
    /// off.
    saved: bool,
    /// The old program did not take in this part of the line in the file.
    unread: Option<Unread>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Unread {
    Value,
    /// `_{}`: a mark over no character.
    Braces,
    /// The same, and the store has other braces of the line.
    SomeBraces,
}

fn early() -> impl Strategy<Value = Early> {
    let bools = (any::<bool>(), prop::bool::weighted(0.2));
    let unread = [Unread::Value, Unread::Braces, Unread::SomeBraces];
    let unread = prop::sample::select(unread.to_vec());
    let unread = prop::option::weighted(0.2, unread);
    let op = prop::sample::select(&OPS[..]);
    (op, 0..4_usize, 0..4_usize, bools, unread).prop_map(
        |(op, at, other, (before_the_stop, saved), unread)| Early {
            op,
            at,
            other,
            before_the_stop,
            saved,
            unread,
        },
    )
}

/// What `older_version` of the ports makes of the row of the old program.
fn as_the_old_program_left(row: &mut FileRecord) {
    let Base::Known { stamp, .. } = &mut row.base else {
        panic!("no last sync: {row:?}");
    };
    *stamp = None;
    *row = FileRecord {
        base_young: true,
        folder: None,
        store: None,
        stored: None,
        paired: false,
        format: None,
        saved: None,
        being_taken_in: Some(TakenText::NotKnown),
        owes: BTreeSet::from([Owed::Rows, Owed::Images]),
        ..row.clone()
    };
}

fn texts(lines: &[Line]) -> Vec<(usize, String)> {
    let text = |line: &Line| (line.depth, line.text.clone());
    lines.iter().map(text).collect()
}

fn edit(files: &mut Files, page: &str, early: Early) {
    let word = files.ledger.new_word();
    let page = EntityUri::block(page);
    let writes = |op| holon_writes(&files.store, &page, op, early.at, early.other, &word);
    let sets_the_name = |write: &BlockWrite| matches!(write, BlockWrite::SetField { field, .. } if field.as_str() == SHOWN);
    let mut edit = writes(early.op);
    // A value that a person sets under the name of the unread one is an edit of
    // it, whatever the act.
    if early.unread == Some(Unread::Value) && edit.iter().flatten().any(sets_the_name) {
        edit = writes(HolonOp::Edit);
    }
    if let Some(edit) = edit {
        files.holon(&edit).expect("the store takes the edit");
    }
}

/// The start keeps no copy and tells nothing of a file with the text of its old
/// record. A text that somebody saved since, and a value that the old program
/// did not take in, is in the vault, the store or a told copy.
fn check(org: bool, order: &'static [usize], edits: [Early; 3]) -> Result<(), TestCaseError> {
    let mut files = Files::new(org, order);
    files.start();
    files
        .new_file("c.outline", Some("p9"))
        .expect("a free path");
    files.touched.push(path("c.outline"));
    files.pass(REST);
    prop_assert_eq!(files.records.disk.files.len(), 3);
    // The outline has no marks, so there the store shows code as typed.
    let read_braces = if org { "_{}" } else { "=_{}=" };
    files
        .records
        .disk
        .files
        .iter_mut()
        .for_each(as_the_old_program_left);

    let mut saved = Vec::new();
    for (n, ((page, name), early)) in PAGES.into_iter().zip(edits).enumerate() {
        let mut outline = files.outline(name).unwrap();
        let at = early.at % outline.lines.len();
        let line = &mut outline.lines[at];
        let word = match early.unread {
            Some(Unread::Value) if line.shown.is_none() => {
                let word = format!("unread{n}");
                line.shown = Some(word.clone());
                Some(word)
            }
            Some(part @ (Unread::Braces | Unread::SomeBraces)) => {
                let word = format!("unread{n}_{{}}");
                line.text = with_word(&line.text, &word);
                if part == Unread::SomeBraces {
                    line.text = with_word(&line.text, &format!("and {read_braces}"));
                    let page = EntityUri::block(page);
                    let op = HolonOp::Append;
                    if let Some(writes) = holon_writes(&files.store, &page, op, at, 0, read_braces)
                    {
                        files.holon(&writes).expect("the store takes the braces");
                    }
                }
                Some(word)
            }
            _ => None,
        };
        if let Some(word) = word {
            let new = text_with(files.disk.text(name).unwrap(), &outline);
            files.disk.write_in_place(name, &new);
            let of_page = files
                .records
                .disk
                .files
                .iter_mut()
                .find(|row| row.file.as_str() == name);
            let Base::Known { text, .. } = &mut of_page.expect("a record of each page").base else {
                panic!("no last sync of {name}");
            };
            *text = new.into();
            saved.push(word);
        }
    }
    for ((page, _), early) in PAGES.into_iter().zip(edits) {
        if early.before_the_stop {
            edit(&mut files, page, early);
        }
    }
    files.store.saved = files.store.mem.clone();
    for (n, ((_, name), early)) in PAGES.into_iter().zip(edits).enumerate() {
        if early.saved {
            let text = files.disk.text(name).unwrap().to_string();
            let mut outline = files.outline(name).unwrap();
            let at = early.at % outline.lines.len();
            let word = format!("later{n}");
            outline.lines[at].text = with_word(&outline.lines[at].text, &word);
            files.disk.write_in_place(name, &text_with(&text, &outline));
            saved.push(word);
        }
    }
    files.crash(0);
    for ((page, _), early) in PAGES.into_iter().zip(edits) {
        if !early.before_the_stop {
            edit(&mut files, page, early);
        }
    }
    let want = files.store_view();
    files.pass(REST);

    let seen = files.seen();
    let trace = files.trace.join("\n");
    let now = files.store_view();
    for ((page, name), early) in PAGES.into_iter().zip(edits) {
        let file = texts(&view_of_text(&files.outline(name).unwrap()));
        prop_assert_eq!(&file, &texts(&now[page]), "{} {}", name, trace);
        if !early.saved && early.unread.is_none() {
            prop_assert_eq!(&file, &texts(&want[page]), "{} {}", name, trace);
        }
    }
    let is_new = |text: &String| saved.iter().any(|word| text.contains(word.as_str()));
    for (at, text) in &seen.kept {
        prop_assert!(is_new(text), "needless copy {at}: {text}\n{trace}");
        let tells =
            |n: &Notice| matches!(&n.what, What::KeptCopy { at: told, .. } if told.as_str() == at);
        prop_assert!(seen.notices.iter().any(tells), "{at} is not told\n{trace}");
    }
    if saved.is_empty() {
        prop_assert_eq!(&seen.notices, &[], "{}", trace);
    }
    for word in &saved {
        let in_store = now
            .values()
            .flatten()
            .any(|line| line.text.contains(word.as_str()));
        let in_copy = seen.kept.values().any(|text| text.contains(word.as_str()));
        prop_assert!(in_store || in_copy, "{word} is lost\n{trace}");
    }
    Ok(())
}

/// Fixed case of the property below: the early edit is on the page, and on the
/// line, of the part that the old program did not take in.
fn an_early_edit_beside(part: Unread) {
    let edit = |unread| Early {
        op: HolonOp::Edit,
        at: 0,
        other: 0,
        before_the_stop: false,
        saved: false,
        unread,
    };
    for org in [false, true] {
        for order in ORDERS {
            check(org, order, [Some(part), None, Some(part)].map(edit)).unwrap();
        }
    }
}

#[test]
fn files_an_early_edit_beside_a_value_that_no_program_read_keeps_a_copy() {
    an_early_edit_beside(Unread::Value);
}

#[test]
fn files_an_early_edit_beside_empty_braces_keeps_a_copy() {
    an_early_edit_beside(Unread::Braces);
}

/// `a_{} and =_{}=`: the store has the second braces only.
#[test]
fn files_an_early_edit_beside_braces_that_the_store_has_in_part_keeps_a_copy() {
    an_early_edit_beside(Unread::SomeBraces);
}

proptest! {
    #[test]
    fn files_an_early_edit_after_an_update_keeps_a_copy_only_of_a_new_text(
        org in any::<bool>(),
        order in prop::sample::select(&ORDERS[..]),
        edits in prop::array::uniform3(early()),
    ) {
        check(org, order, edits)?;
    }
}
