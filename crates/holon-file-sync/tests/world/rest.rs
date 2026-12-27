//! The rest of a case: the world settles, and the oracle checks O1-O4, O6,
//! O7 and that an edit of one side arrives.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use holon_api::Block;
use holon_api::EntityUri;
use holon_api::RenderLoss;
use holon_api::Value;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::record::Base;
use holon_file_sync::record::Overruled;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;

use super::calls::Kind;
use super::case::BUFFERS;
use super::case::Case;
use super::case::Expect;
use super::case::FILE;
use super::case::NO_BASE;
use super::case::OLD_MARK;
use super::case::SAVE_UNDER_WRITE;
use super::case::bare_is_checked;
use super::case::page_id;
use super::disk::SimDisk;
use super::editors::page_lines;
use super::files::names_value;
use super::format::CATEGORY;
use super::format::OutlineLine;
use super::format::SHOWN;
use super::format::STATE;
use super::format::Unshown;
use super::format::category_of;
use super::format::left_out;
use super::format::marks_of;
use super::format::page_plain;
use super::format::read_outline;
use super::format::shown_part;
use super::kept_told;
use super::notices::gone_with_news;
use super::oracle::Line;
use super::oracle::Side;
use super::oracle::Why;
use super::oracle::block_words;
use super::oracle::check_agree;
use super::oracle::check_hidden_kept;
use super::oracle::check_plain_kept;
use super::oracle::copied_words;
use super::oracle::hidden_values;
use super::oracle::hidden_with_its_line;
use super::oracle::store_full;
use super::oracle::store_full_without;
use super::oracle::store_lines;
use super::oracle::store_word_list;
use super::oracle::store_words;
use super::oracle::words_for_safety;
use super::oracle::words_in;
use super::overs::OverSlot;
use super::places::Places;
use super::quality::Quality;
use super::sides::Rows;
use super::sides::Sides;
use super::unknown_end::PASTED_ABOVE_UNKNOWN;

/// Text and fields at a rest after a restart against what each side typed.
pub const SIDES_AFTER_A_RESTART: &str = "sides: rests judged line by line after a restart";
/// The core cannot know which side changed a line since a sync that no record
/// has.
pub const SIDES_WITHOUT_RECORDS: &str =
    "sides: rests not judged, the records lost their last commits";
/// A rest whose bound of time begins after the listing that finds the change.
pub const SLOW_IN_TIME: &str = "a rest after a lost event or a late call is in time";
/// Without a fault both sides agree after this time.
const REST_IN: Duration = Duration::from_secs(15);
/// The time to the next listing for a page without a file whose first write
/// could not be made.
const HOMELESS_TRY: Duration = Duration::from_secs(60);
/// The wait before the next try of a call that failed.
const RETRY: Duration = Duration::from_secs(5);
/// After this time without a change the files that came off are gone, and a
/// slow listing has run.
const SLOTS_END: Duration = Duration::from_secs(11 * 60);

/// The one line `line` without an id in the file `text` has another parent in
/// `store`, or another nearest line before it that both sides have.
fn has_another_place(text: &str, store: &[StoredBlock], line: &str) -> bool {
    let Ok(outline) = read_outline(text) else {
        return false;
    };
    let page = page_id();
    // A line without an id is the one of the store with its text.
    let same = |l: &OutlineLine| match &l.id {
        Some(id) => Some(EntityUri::block(id)),
        None => {
            let mut found = store
                .iter()
                .filter(|s| super::format::shown_text(&s.block) == l.text);
            found
                .next()
                .filter(|_| found.next().is_none())
                .map(|s| s.block.id.clone())
        }
    };
    let ids: Vec<_> = outline.lines.iter().map(same).collect();
    let mut here = outline.lines.iter().enumerate();
    let Some((at, there)) = here
        .find(|(_, l)| l.id.is_none() && l.text == line)
        .and_then(|(i, _)| {
            Some((
                i,
                store
                    .iter()
                    .position(|s| Some(&s.block.id) == ids[i].as_ref())?,
            ))
        })
    else {
        return false;
    };
    let depth = outline.lines[at].depth;
    let above = (0..at).rev().find(|&i| outline.lines[i].depth < depth);
    let parent = above.map_or(Some(page), |i| ids[i].clone());
    let in_store = |id: &EntityUri| store.iter().any(|s| s.block.id == *id);
    let before = (above.map_or(0, |i| i + 1)..at)
        .rev()
        .filter(|&i| outline.lines[i].depth == depth)
        .find_map(|i| ids[i].clone().filter(in_store));
    let place = &store[there].place;
    let before_there = store[..there]
        .iter()
        .rev()
        .find(|s| s.place.parent == place.parent && ids.contains(&Some(s.block.id.clone())))
        .map(|s| s.block.id.clone());
    parent.as_ref() != Some(&place.parent) || before != before_there
}

/// The lines without an id in the file `text` that have another place in
/// `store`, and that Holon moved (`moved`) or gave a value that the file does
/// not show.
fn lines_not_matched(
    text: &str,
    store: &[StoredBlock],
    moved: &BTreeSet<String>,
) -> BTreeSet<String> {
    let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
    let other_value = |line: &OutlineLine| {
        let mut same = (store.iter().map(|s| &s.block))
            .filter(|block| super::format::shown_text(block) == line.text);
        same.any(|block| {
            let value = block.properties.get(SHOWN).and_then(shown_part);
            value.is_some() && value != line.shown
        })
    };
    lines
        .into_iter()
        .filter(|l| l.id.is_none() && (moved.contains(&l.text) || other_value(l)))
        .map(|l| l.text)
        .filter(|line| has_another_place(text, store, line))
        .collect()
}

pub const CHANGED_TWICE: &str =
    "a line without an id that a program changed stands beside its old text";

/// The texts of the store that the file `text` lacks, by id and by text, when
/// the file has a line without an id whose text the store lacks: a program
/// changed that line, and without a base nothing pairs the two.
fn lines_changed_without_id(text: &str, store: &[StoredBlock]) -> BTreeSet<String> {
    let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
    let texts: Vec<String> = store
        .iter()
        .map(|s| super::format::shown_text(&s.block))
        .collect();
    if !lines
        .iter()
        .any(|l| l.id.is_none() && !texts.contains(&l.text))
    {
        return BTreeSet::new();
    }
    let in_file = |s: &StoredBlock, text: &String| {
        let id = s.block.id.id();
        lines
            .iter()
            .any(|l| l.id.as_deref() == Some(id) || &l.text == text)
    };
    store
        .iter()
        .zip(texts.iter())
        .filter(|(s, text)| !in_file(s, text))
        .map(|(_, text)| text.clone())
        .collect()
}

/// The changed line has an id or not, its text is changed or not, and the
/// store line has an id that the file has or not; the excuse then permits one
/// more copy of the old words, and a third copy stays red.
#[test]
fn a_changed_line_without_an_id_excuses_one_copy_of_its_old_text() {
    let block = |id: &str, text: &str, after: Option<&str>| StoredBlock {
        block: Block::new_text(EntityUri::block(id), page_id(), text),
        place: Place {
            parent: page_id(),
            after: after.map(EntityUri::block),
        },
    };
    let store = vec![block("l1", "w1", None), block("l3", "w3", Some("l1"))];
    for form in 0..8 {
        let [named, changed, has_l3] = [1, 2, 4].map(|bit| form & bit != 0);
        let line = match (changed, named, has_l3) {
            (false, _, true) => "w3 <<l3>>".to_string(),
            (false, false, false) => "w3".to_string(),
            (false, true, false) => "w3 <<l9>>".to_string(),
            (true, false, _) => "w3 w4".to_string(),
            (true, true, _) => "w3 w4 <<l9>>".to_string(),
        };
        let other = if has_l3 && changed {
            "- w5 <<l3>>\n"
        } else {
            ""
        };
        let text = format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n- {line}\n{other}");
        let want = changed && !named && !has_l3;
        let want = BTreeSet::from_iter(want.then(|| "w3".to_string()));
        assert_eq!(
            lines_changed_without_id(&text, &store),
            want,
            "form {form}: {text}"
        );
    }
    let mut ledger = super::oracle::Ledger::default();
    ledger.copies.insert("w3".into(), 1);
    let words = |n: usize| vec!["w3".to_string(); n];
    assert!(ledger.check_copies("file", &words(2), "").is_ok());
    assert!(ledger.check_copies("file", &words(3), "").is_err());
}

#[test]
fn a_line_is_not_matched_only_at_another_place_with_its_move_or_a_value() {
    let block = |id: &str, text: &str, after: Option<&str>| StoredBlock {
        block: Block::new_text(EntityUri::block(id), page_id(), text),
        place: Place {
            parent: page_id(),
            after: after.map(EntityUri::block),
        },
    };
    for form in 0..16 {
        let [named, first, moved, shown] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        for value in [
            None,
            Some(Value::String("w5".into())),
            Some(Value::String("w6".into())),
            Some(Value::Integer(7)),
        ] {
            let line = match (named, shown) {
                (false, false) => "- w3",
                (false, true) => "- w3 :p=w5:",
                (true, false) => "- w3 <<l3>>",
                (true, true) => "- w3 :p=w5: <<l3>>",
            };
            let text = format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{line}\n");
            let mut store = match first {
                true => vec![block("l3", "w3", None), block("l1", "w1", Some("l3"))],
                false => vec![block("l1", "w1", None), block("l3", "w3", Some("l1"))],
            };
            let l3 = store.iter_mut().find(|s| s.block.content == "w3").unwrap();
            if let Some(value) = &value {
                l3.block.properties.insert(SHOWN.into(), value.clone());
            }
            let moved = BTreeSet::from_iter(moved.then(|| "w3".to_string()));
            let other = match &value {
                Some(Value::String(v)) => !shown || v != "w5",
                _ => false,
            };
            let want = !named && first && (!moved.is_empty() || other);
            let want = BTreeSet::from_iter(want.then(|| "w3".to_string()));
            let lines = lines_not_matched(&text, &store, &moved);
            assert_eq!(lines, want, "form {form}, value {value:?}");
        }
    }
}

/// Excuses for the last of two saves, and for a value beside an old buffer.
pub const UNDONE_WORD: &str = "a typed word stands over a word that its program took back";
pub const IN_A_NEW_LINE: &str = "a word of a line without its id stands in a new line";
pub const BESIDE_REFUSED: &str =
    "the later slot text is in a copy, the page of Holon has a refused text";
pub const ANSWERS_WAIT: &str = "a rest has one job more for each answer that waits";
pub const TYPED_WORD_LAST: &str =
    "the last typed word stands, not the word that another program saved again later";
pub const SAVED_AGAIN_OVER_IN_STEP: &str =
    "a word that was saved again went from the page before, under a program that never read it";
/// The files show the same as when a person takes a word back there.
pub const COPY_OF_UNCHANGED_SAVE: &str =
    "a kept copy has a page that a program saved as it had read it";
/// Limit #2082: a person saved the page since the old text came off.
pub const OLD_BUFFER_NO_COPY: &str =
    "a word of Holon went under a save of a program that never read it, and no copy has it";
pub const WORD_SAVED_AGAIN: &str =
    "a word that its program saved again without a change stands, not the last typed one";
/// Limit #2082.
pub const BARE_OVER: &str =
    "a word of a line without an id goes from the page under a program that never read it (#2082)";
pub const TYPED_OVER_IN_A_NEW_LINE: &str =
    "Holon types over the word of a line without its id, which it took in with a new line";
pub const OLD_WINDOW_NAMED: &str =
    "O4 excused: an old window saved a word that Holon had typed over (OLDWINDOWWORD1987)";
/// NEWSORCOPY1987.
pub const WENT_WITH_UNSHOWN: &str =
    "O4 excused: the page went with its file, and its copy names what no file could show";
pub const OLD_WINDOW_NO_ID: &str = "an old window without the id of a line saves over a word that Holon had taken in (OLDWINDOWNOID1987)";
pub const NO_TITLE_LINE: &str =
    "a program takes the title line away, the page has no title of its own";
/// Holon changed the typed text after the store had it.
pub const TYPED_THEN_HOLON: &str =
    "a line typed over in a slot, brought back in Holon; Holon edits after the typing arrived";
pub const TYPED_IN_COPY: &str = "a line typed over in a slot, brought back in Holon; another typing took the line, a kept copy has this one";
pub const OLDER_RECORD_IN_COPY: &str = "a line keeps the text of the store that the lost records had, and the typed text is in a kept copy";
const KEPT_BESIDE_OLD_RECORDS: &str =
    "the records lost their last commits, and an edit in the file is in a kept copy";
const ORDER_BESIDE_OLD_RECORDS: &str = "the records lost their last commits, and the order of an old window does not go over the last rest";
const SLOT_WORD_UNDER_THE_PAGE: &str =
    "a page save puts a line back over the word of a slot that the page showed";

/// For the core with older records only Holon changed the order. The person
/// typed no order (`typed`: what the program read and what it saved), each line
/// has the value of the file, and all stand as at the last rest (`as_at_rest`).
fn only_the_order_of_a_window<'a>(
    expect: &[Line],
    now: &[Line],
    mut typed: impl Iterator<Item = [&'a str; 2]>,
    as_at_rest: bool,
) -> bool {
    let sorted = |lines: &[Line]| {
        let mut lines = lines.to_vec();
        lines.sort();
        lines
    };
    let layout =
        |text| Rows::of_text(text, &page_id()).map(|rows| super::places::Layout::of(&rows));
    planted_faults::fault!(
        "holon-file-sync::judge-an-old-window-orders-lines-beside-older-records",
        as_at_rest
            && sorted(expect) == sorted(now)
            && typed.all(|[read, saved]| layout(read).is_some_and(|l| Some(l) == layout(saved))),
        false
    )
}

/// The rows: a word that is missing, an order that the person typed, and lines
/// that stand elsewhere than at the last rest stay red.
#[test]
fn an_order_goes_beside_older_records_only_when_nobody_typed_it() {
    let line = |text: &str| (0, text.to_string(), None);
    let page = |lines: [&str; 2]| {
        let line = |id: &str| format!("- {id} <<{id}>>\n");
        format!("#+ID: p1\n#+TITLE: page\n{}", lines.map(line).concat())
    };
    let (ab, ba) = (page(["a", "b"]), page(["b", "a"]));
    for (word, read, rest, permitted) in [
        ("b", &ba, true, true),
        ("c", &ba, true, false),
        ("b", &ab, true, false),
        ("b", &ba, false, false),
    ] {
        let (expect, now) = ([line("b"), line("a")], [line("a"), line(word)]);
        let typed = [[read.as_str(), ba.as_str()]].into_iter();
        let judged = only_the_order_of_a_window(&expect, &now, typed, rest);
        assert_eq!(
            judged, permitted,
            "{word}, read {read:?}, as at rest {rest}"
        );
    }
}

/// The older records lack the later words of the store, so for the core both
/// sides changed the line: each word of the file that does not stand is in a
/// told kept copy.
fn kept_beside_older_records(
    expect: &[Line],
    now: &[Line],
    ahead: &BTreeSet<String>,
    copied: &BTreeSet<String>,
) -> bool {
    let kept = |(old, new): (&Line, &Line)| {
        let (file, store) = (words_in(&old.1), words_in(&new.1));
        let mut gone = file.difference(&store).peekable();
        let mut later = store.difference(&file).peekable();
        (old.0, &old.2) == (new.0, &new.2)
            && gone.peek().is_some()
            && later.peek().is_some()
            && gone.all(|w| copied.contains(w))
            && later.all(|w| ahead.contains(w))
    };
    planted_faults::fault!(
        "holon-file-sync::judge-an-edit-beside-older-records-stands-in-the-page",
        expect.len() == now.len()
            && expect
                .iter()
                .zip(now)
                .all(|both| both.0 == both.1 || kept(both)),
        false
    )
}

/// In the red of an edit that did not arrive: the page is as before the move,
/// and the records had gone back at a crash.
pub const MOVE_UNDONE: &str = "only a move in Holon is undone, after a crash with old records";

/// Both have the same lines, texts and values, in another order or at other
/// depths.
pub fn only_moved(one: &[(Line, Option<String>)], other: &[(Line, Option<String>)]) -> bool {
    let sorted = |of: &[(Line, Option<String>)]| {
        let lines = of.iter().cloned();
        let mut of = Vec::from_iter(lines.map(|((_, text, shown), hidden)| (text, shown, hidden)));
        of.sort();
        of
    };
    one != other && sorted(one) == sorted(other)
}

#[test]
fn a_move_leaves_the_same_lines() {
    let page = |lines: [(usize, &str); 3]| lines.map(|(at, w)| ((at, w.to_string(), None), None));
    let one = page([(0, "a"), (0, "b"), (0, "b")]);
    for (other, moved) in [
        ([(0, "b"), (0, "a"), (0, "b")], true),
        ([(0, "a"), (1, "b"), (0, "b")], true),
        ([(0, "a"), (0, "b"), (0, "b")], false),
        ([(0, "b"), (0, "a"), (0, "a")], false),
    ] {
        assert_eq!(only_moved(&one, &page(other)), moved, "{other:?}");
    }
}

#[test]
fn an_edit_beside_older_records_goes_only_into_a_told_copy_under_a_later_word() {
    let line = |text: &str| (0, text.to_string(), None);
    let set = |some: bool, word: &str| BTreeSet::from_iter(some.then(|| word.to_string()));
    for form in 0..4 {
        let [ahead, copied] = [1, 2].map(|bit| form & bit != 0);
        let (later, told) = (set(ahead, "w10"), set(copied, "w15"));
        let judge = |now: &[Line]| {
            kept_beside_older_records(&[line("w1"), line("w15")], now, &later, &told)
        };
        assert_eq!(judge(&[line("w1"), line("w10")]), form == 3, "form {form}");
        assert!(!judge(&[line("w1")]), "a line is missing, form {form}");
        assert!(
            !judge(&[line("w1"), line("")]),
            "an empty line, form {form}"
        );
    }
}

pub const OLDER_VALUE: &str = "a line keeps the shown value of an older store";

pub const NOTED_THEN_DELETED: &str =
    "O4 excused: Holon deletes a line after the note about its new line";
pub const VALUE_IN_CLOSED: &str =
    "the user closed the notice whose list has a value that Holon lost";
pub const TOLD_THEN_DELETED: &str =
    "a notice said that a line stands, and the user deleted the line after it";

pub const NOTED_THEN_DELETED_AGAIN: &str =
    "O4 excused: Holon deletes a line again after the note that it came back";
pub const NOTED_BEFORE: &str =
    "O4 excused: a saved note about an older store is there again after a crash";
/// Known limit.
pub const HIDDEN_NOT_BACK_PAGE: &str = "a program makes the file of a page again that the user deleted in Holon, and a line of it has no hidden value";
pub const HIDDEN_NOT_BACK: &str = "a line that the user deleted in Holon comes back from a file without its hidden value, and a notice names it";

pub const NOTED_BACK: &str =
    "a file brings back a line that the user deleted in Holon, and a notice names it";

/// The line in the store is the saved one, or it has beside it only the shown
/// value `older` of the older store.
fn is_older_value(saved: &Line, now: &Line, older: Option<&String>) -> bool {
    saved == now
        || (saved.0, &saved.1) == (now.0, &now.1)
            && saved.2.is_none()
            && now.2.is_some()
            && now.2.as_ref() == older
}

/// Without the lines that the saved base has.
pub fn not_in_base<T>(older: &mut BTreeMap<EntityUri, T>, base: &Rows) {
    older.retain(|id, _| !base.has(id));
}

pub const BACK_WITHOUT_BASE: &str =
    "lines that a file without a base lacked are back, and one LinesStay names them";

/// `lacks`: the lines of the store that `saved`, a text without a base, lacks.
/// They stand at rest only with one LinesStay that names all of them, and it
/// names no line that the text has or that did not come back. `true`: there are
/// such lines.
fn told_without_base(
    lacks: &BTreeSet<EntityUri>,
    saved: &Rows,
    at_rest: &Rows,
    deleted: impl Fn(&EntityUri) -> bool,
    notices: &[Notice],
) -> Result<bool, String> {
    let told = Vec::from_iter(
        (notices.iter())
            .filter(|n| n.about == About::Line(page_id()))
            .filter_map(super::notices::lines_stay),
    );
    if let Some(id) = (told.iter().copied().flatten())
        .find(|id| saved.has(id) || !at_rest.has(id) && !deleted(id))
    {
        return Err(format!(
            "without a base: a notice names {id}, which did not come back: {notices:?}"
        ));
    }
    let back = BTreeSet::from_iter(lacks.iter().filter(|id| at_rest.has(id)).cloned());
    if !back.is_empty() && !told.iter().any(|lines| back.is_subset(lines)) {
        return Err(format!(
            "without a base: the lines {back:?} are back, and no one notice names them all: {notices:?}"
        ));
    }
    Ok(!back.is_empty())
}

// All cases, not drawn ones: each set of lines that the text lacks against each
// set of lines that the notice names.
#[test]
fn a_line_is_back_without_a_base_only_with_one_notice_that_names_it() {
    let ids = ["l1", "l2", "l3"].map(EntityUri::block);
    let some = |bits: usize| -> BTreeSet<EntityUri> {
        let picked = ids.iter().enumerate().filter(|(i, _)| bits >> i & 1 == 1);
        picked.map(|(_, id)| id.clone()).collect()
    };
    let rows = |has: &BTreeSet<EntityUri>| {
        let lines = has.iter().map(|id| format!("- w{0} <<{0}>>\n", id.id()));
        let text = format!("#+ID: p1\n#+TITLE: page\n{}", String::from_iter(lines));
        Rows::of_text(&text, &page_id()).unwrap()
    };
    let stay = |lines: BTreeSet<EntityUri>| Notice {
        about: About::Line(page_id()),
        what: What::LinesStay(lines),
        question: None,
    };
    let all = rows(&some(7));
    for lacks in 0..8 {
        let saved = rows(&some(7 & !lacks));
        let judge = |at_rest: &Rows, told: &[Notice]| {
            told_without_base(&some(lacks), &saved, at_rest, |_| false, told)
        };
        assert_eq!(judge(&all, &[]).is_ok(), lacks == 0, "{lacks}, no notice");
        for named in 1..8 {
            let end = judge(&all, &[stay(some(named))]);
            assert_eq!(
                end.is_ok(),
                named == lacks,
                "{lacks}, named {named}: {end:?}"
            );
        }
        if lacks != 0 {
            assert!(
                judge(&saved, &[stay(some(lacks))]).is_err(),
                "{lacks} is not back"
            );
        }
    }
    let one_each = [stay(some(1)), stay(some(2))];
    assert!(told_without_base(&some(3), &rows(&some(4)), &all, |_| false, &one_each).is_err());
}

#[test]
fn a_line_of_an_older_store_is_open_until_the_saved_base_has_it() {
    let base = Rows::of_text("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n", &page_id()).unwrap();
    let ids = |older: &BTreeMap<EntityUri, ()>| older.keys().cloned().collect::<Vec<_>>();
    let (l1, l3) = (EntityUri::block("l1"), EntityUri::block("l3"));
    let mut older = BTreeMap::from([(l1.clone(), ()), (l3.clone(), ())]);
    not_in_base(&mut older, &Rows::default());
    assert_eq!(ids(&older), [l1, l3.clone()]);
    not_in_base(&mut older, &base);
    assert_eq!(ids(&older), [l3]);
}

#[test]
fn only_a_value_that_the_older_store_had_may_stay() {
    let line = |text: &str, value: Option<&str>| (0, text.to_string(), value.map(str::to_string));
    let saved = line("w1", None);
    let w4 = "w4".to_string();
    assert!(is_older_value(&saved, &line("w1", Some("w4")), Some(&w4)));
    // The older store had no value, or another one.
    assert!(!is_older_value(&saved, &line("w1", Some("w4")), None));
    assert!(!is_older_value(&saved, &line("w1", Some("w5")), Some(&w4)));
    // The text differs too, or the file has a value.
    assert!(!is_older_value(&saved, &line("w2", Some("w4")), Some(&w4)));
    assert!(!is_older_value(
        &line("w1", Some("w5")),
        &line("w1", Some("w4")),
        Some(&w4)
    ));
}

/// What an org page keeps beside its file ([`Case::plain`]).
pub const PLAIN_KEPT: [&str; 2] = [
    "org: a plain value of the page stands after a restart",
    "org: a plain value of the page stands after an edit of its file",
];

/// The file of a page that Holon deleted brings it back: told, not judged.
pub const PLAIN_OF_DELETED: [&str; 2] = [
    "org: a deleted page came back by its file without its plain values",
    "org: a deleted page came back by its file with its plain values",
];

const ROWS_WENT: &str = "the rows of a take-in went with a later text before a follow took them";
const DOUBT_REMOVED: &str = "a person accepts the removal of a line after a stop in a take-in";

/// The file at rest declares rows, so somebody must have taken them.
fn declares_rows(file: &FileKey, text: &str) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-file-without-rows-owes-the-rows-of-an-older-text",
        super::property::format().follows(file, text).rows,
        true
    )
}

/// One text of each kind and format: the whole input space.
#[test]
fn only_a_file_that_declares_rows_owes_them() {
    let file = FileKey::parse(super::case::FILE).unwrap();
    for (org, text, owes) in [
        (false, "- w1 :p=w2: <<l1>>\n", true),
        (false, "- w1 <<l1>>\n", false),
        (true, "* w1\n:PROPERTIES:\n:p: w2\n:END:\n", true),
        (true, "* w1\n", false),
    ] {
        super::format::use_org(org);
        assert_eq!(declares_rows(&file, text), owes, "{text}");
    }
    super::format::use_org(false);
}

impl Case<'_> {
    pub fn plain_of_page(&self) -> BTreeMap<String, Value> {
        let store = &self.world.store;
        match store.mem.is_live(&page_id()) {
            true => page_plain(&store.mem.subtree(&page_id())[0].block),
            false => BTreeMap::new(),
        }
    }

    fn plain_kept_over(&self) -> impl Iterator<Item = &'static str> + use<> {
        let some = !self.plain.is_empty();
        let over = [some && self.restarted, some && self.typed_file];
        PLAIN_KEPT
            .into_iter()
            .zip(over)
            .filter(|(_, o)| *o)
            .map(|(name, _)| name)
    }

    /// The store differs from the saved text only in shown values that the
    /// file lacks and that the older store had at its start, and in
    /// the lines `without`.
    fn older_value_stays(&self, saved: &[Line], without: &BTreeSet<EntityUri>) -> bool {
        let mut lines = page_lines(&self.world.store, &page_id());
        lines.retain(|l| !without.contains(&l.block.id));
        let now = store_full_without(&self.world.store, &page_id(), without);
        saved.len() == now.len()
            && lines
                .iter()
                .zip(saved.iter().zip(&now))
                .all(|(line, (saved, (now, _)))| {
                    let older = self.older_values.get(&line.block.id);
                    is_older_value(saved, now, older.and_then(|(_, value)| value.as_ref()))
                })
    }

    /// The clock goes on after a rest: the slots go, and nothing else changes.
    pub fn slots_end(&mut self) -> Result<(), String> {
        // A look that hangs holds its own slot back.
        self.world.end_hung();
        self.settle()?;
        let before = (self.file_text(), store_full(&self.world.store, &page_id()));
        if self.world.counts.get("LookAtSlot Hang") + self.world.counts.get("LookAtSlot Late") > 0 {
            // The time of a slot starts again after a look that hung.
            self.world.pass(SLOTS_END);
        }
        self.world.count_jobs_from_here();
        let count =
            |case: &Self| ["List None", "Follow None"].map(|what| case.world.counts.get(what));
        let [lists, follows] = count(self);
        self.world.pass(SLOTS_END);
        let now = count(self);
        if self.world.jobs > 0 || now[0] > lists + 4 || now[1] > follows {
            return Err(format!(
                "work after the rest with nobody typing: {} jobs, {} listings, {} follows\n",
                self.world.jobs,
                now[0] - lists,
                now[1] - follows
            ));
        }
        self.settle()?;
        let after = (self.file_text(), store_full(&self.world.store, &page_id()));
        if before != after {
            return Err(format!(
                "a change after the rest with nobody typing\nbefore {before:?}\nafter  {after:?}"
            ));
        }
        // Nothing may remove a file of the slot folder that no row names.
        let mut slots = self.world.disk.slots();
        slots.retain(|slot| !self.world.row_is_lost(slot) && !self.world.disk.is_planted(slot));
        if !slots.is_empty() {
            return Err(format!("files that came off stay for ever: {slots:?}"));
        }
        Ok(())
    }

    /// A line without an id, in a file without a base, that the first take-in
    /// did not match after a move in Holon: it can stand two times from then on
    ///.
    fn moved_lines_twice(&mut self, file: &str) {
        if self.no_base_yet == Some(NO_BASE) {
            let early = self.world.early.iter();
            let changed: BTreeSet<String> = early
                .flat_map(|(text, store)| lines_changed_without_id(text, store))
                .collect();
            for line in changed {
                for word in words_in(&line).intersection(&words_in(file)) {
                    let copies = self.ledger.copies.entry(word.clone()).or_default();
                    *copies = (*copies).max(1);
                }
                self.world.counts.add(CHANGED_TWICE);
            }
        }
        if self.moved_early.is_empty() {
            return;
        }
        let mut times: BTreeMap<String, usize> = BTreeMap::new();
        for (_, text, _) in store_lines(&self.world.store, &page_id()) {
            *times.entry(text).or_default() += 1;
        }
        let early = self.world.early.iter();
        let lines: BTreeSet<String> = early
            .flat_map(|(text, store)| lines_not_matched(text, store, &self.moved_early))
            .collect();
        for line in lines.iter().filter(|line| times.get(*line) == Some(&2)) {
            for word in words_in(line).intersection(&words_in(file)) {
                *self.ledger.copies.entry(word.clone()).or_default() += 1;
            }
            self.world
                .counts
                .add("a moved line without an id stands two times");
        }
    }

    /// The store has `expect`, and beside it once each old text of a line
    /// without an id that a program changed before the first take-in.
    fn old_line_beside(&self, expect: &[Line], now: &[Line]) -> bool {
        if self.no_base_yet != Some(NO_BASE) {
            return false;
        }
        let early = self.world.early.iter();
        let changed: BTreeSet<String> = early
            .flat_map(|(text, store)| lines_changed_without_id(text, store))
            .collect();
        let mut now = now.to_vec();
        for text in &changed {
            if let Some(at) = now.iter().rposition(|(_, t, _)| t == text) {
                now.remove(at);
            }
        }
        now == expect
    }

    /// A person typed over a line in a file that came off; then Holon deleted
    /// the line and brought the same text back before the core took that file
    /// in: the typing stands. `copied`: the words in the copies that a notice
    /// names.
    fn typed_over_in_slot(&mut self, copied: &BTreeSet<String>) -> Result<(), String> {
        let now = Rows::of_store(&self.world.store, &page_id());
        let judged = self.faults == 0 && !self.restarted && self.sides.not_judged.is_none();
        let in_slot = std::mem::take(&mut self.overs.slot)
            .into_iter()
            .map(|over| (over, true));
        let in_page = std::mem::take(&mut self.overs.page)
            .into_iter()
            .map(|over| (over, false));
        for ((id, over), slot) in in_slot.chain(in_page) {
            let judged = judged && (slot || !self.late_in_slot);
            if !over.back || !now.has(&id) {
                continue;
            }
            if let Some(gone) = super::excused::typed_over_stands(&over, now.text_of(&id)) {
                if !slot {
                    self.ledger.excuse(gone, Why::Removed);
                }
                self.world.counts.add(match slot {
                    _ if over.arrived => TYPED_THEN_HOLON,
                    true => "a line typed over in a slot, deleted and brought back in Holon",
                    false => "a line typed over in the page, deleted and brought back in Holon",
                });
            } else if typed_in_copy(&over, now.text_of(&id), copied) {
                self.world.counts.add(TYPED_IN_COPY);
            } else if judged {
                return Err(format!(
                    "{id} was typed over in the page or in a file that came off, at rest it is {:?}: {over:?}",
                    now.text_of(&id)
                ));
            }
        }
        Ok(())
    }

    /// The user deletes a line that Holon changed, and the same save brings its
    /// words back in another line: the notice of the line that was put back
    /// tells of the two.
    fn put_back_twice(&mut self, notices: &[Notice]) {
        let lines: Vec<(EntityUri, Vec<String>)> = page_lines(&self.world.store, &page_id())
            .into_iter()
            .map(|l| (l.block.id.clone(), block_words(&l.block)))
            .collect();
        for n in notices.iter().filter(|n| !self.notices_at_rest.contains(n)) {
            let (What::PutBack, About::Line(line)) = (&n.what, &n.about) else {
                continue;
            };
            let Some((_, words)) = lines.iter().find(|(id, _)| id == line) else {
                continue;
            };
            for word in words {
                let holds = |l: &&(EntityUri, Vec<String>)| l.1.contains(word);
                let copies = self.ledger.copies.entry(word.clone()).or_default();
                if *copies == 0 && lines.iter().filter(holds).count() == 2 {
                    *copies = 1;
                    self.world
                        .counts
                        .add("a line that was put back stands beside its copy");
                }
            }
        }
    }

    /// The lines that the file deleted against another value of an older store,
    /// with the deleted lines above them.
    pub fn older_put_back(&self) -> BTreeSet<EntityUri> {
        let now = Rows::of_store(&self.world.store, &page_id());
        let gone = &self.sides.file.gone;
        let edits = self.older_edits.iter().filter(|id| gone.contains(id));
        edits
            .flat_map(|id| now.up_from(id))
            .filter(|id| gone.contains(id))
            .cloned()
            .collect()
    }

    /// Without the lines of `back` the page is as the file, and each edit of
    /// the older store that came back is told.
    fn only_put_back(
        &self,
        back: &BTreeSet<EntityUri>,
        expect: &[Line],
        notices: &[Notice],
    ) -> bool {
        let rest = store_full_without(&self.world.store, &page_id(), back);
        self.put_back_told(back, notices) && rest.iter().map(|(line, _)| line).eq(expect)
    }

    fn put_back_told(&self, back: &BTreeSet<EntityUri>, notices: &[Notice]) -> bool {
        let told = |id: &EntityUri| {
            notices
                .iter()
                .any(|n| n.what == What::PutBack && n.about == About::Line(id.clone()))
        };
        !back.is_empty()
            && back
                .iter()
                .filter(|id| self.older_edits.contains(id))
                .all(told)
    }

    pub fn settle(&mut self) -> Result<(), String> {
        for buffer in 0..BUFFERS {
            self.finish(buffer);
        }
        if self.world.store.damage.is_some() {
            self.world.set_damage(None);
        }
        let disk = &mut self.world.disk;
        disk.folder_gone = false;
        self.world.back_unlisted = false;
        let disk = &mut self.world.disk;
        (disk.not_still, disk.part_unreadable, disk.page_unreadable) = (false, false, false);
        while !self.world.settle() {
            // An even call ends late, an odd one hangs until the process ends.
            if self.world.hung[0].0 % 2 == 0 {
                self.world.end_hung();
            } else {
                self.world.counts.add("restart because a call hangs");
                self.crash(0);
            }
        }
        let notices = self.world.core.as_ref().unwrap().notices();
        if notices.iter().any(|n| n.what == What::VaultNotThere) {
            return Err("the vault is there, and at rest a notice says that it is not".into());
        }
        if let Some(v) = self.world.violations.first() {
            return Err(v.clone());
        }
        if super::format::is_org() {
            let lines = page_lines(&self.world.store, &page_id());
            super::org::check_categories("", lines.iter().map(|l| &l.block))?;
            let text = self.world.disk.text(FILE);
            if let Some(text) = text.filter(|_| !lines.is_empty()) {
                super::org::check_todo_stays(text, &mut self.todo_line_gone)?;
            }
        }
        for line in page_lines(&self.world.store, &page_id())
            .iter()
            .filter(|_| !super::format::is_org())
        {
            let block = &line.block;
            if block.marks != marks_of(&block.content) {
                return Err(format!(
                    "the text and the marks of {} come from two sides: {block:?}",
                    block.id
                ));
            }
            let value = |key| block.properties.get(key).cloned();
            let category = match value(STATE) {
                Some(Value::String(state)) => Some(Value::String(category_of(&state).into())),
                _ => None,
            };
            if value(CATEGORY) != category {
                return Err(format!(
                    "the keyword and the category of {} come from two sides: {block:?}",
                    block.id
                ));
            }
        }
        if self.world.max_stale_run > 3 {
            return Err(format!(
                "{} Stale ends of apply in a row: after three the change is decided under the lock",
                self.world.max_stale_run
            ));
        }
        Ok(())
    }

    fn true_notice(&self, n: &Notice, now: &Rows, sides: &Sides, page: &PageId) -> bool {
        let copy = match &n.what {
            What::KeptCopy { at, .. } => self.world.disk.text(at.as_str()),
            _ => None,
        };
        let deleted = (&self.world.holon_deleted, &self.file_deleted);
        let in_store = super::oracle::store_words(&self.world.store, page);
        notice_is_true(n, now, copy, &in_store, deleted, sides, page)
    }

    /// The question about a page without its file stands, which only an
    /// unwritten change of Holon allows.
    pub fn asked_with_news(&mut self, notices: &[Notice]) -> Result<bool, String> {
        if !notices.iter().any(gone_with_news) {
            return Ok(false);
        }
        let now = Rows::of_store(&self.world.store, &page_id());
        let new_lines = now.new_to(&self.common);
        let new_order = now.other_order(&self.common);
        let new_heads = now.other_heads(&self.common_heads);
        let behind = self.world.removal.store_behind;
        if !super::no_file::has_a_reason_to_ask(behind, new_lines, new_order, new_heads) {
            let caused = planted_faults::fault!(
                "holon-file-sync::world-a-question-goes-with-its-news",
                self.world.came.asked_with_its_cause,
                false
            );
            if caused {
                self.world.counts.add(QUESTION_OUTLIVES_NEWS);
                return Ok(true);
            }
            return Err(format!(
                "O4: a question about a page without an unwritten change of Holon: {now:?}, {notices:?}"
            ));
        }
        Ok(true)
    }

    fn asked_after_lost_records(&mut self, notices: &[Notice]) -> Result<bool, String> {
        let disk = &self.world.disk;
        let slots = disk.slots();
        let slots: Vec<&str> = slots.iter().filter_map(|slot| disk.text(&slot.0)).collect();
        let lost = planted_faults::fault!(
            "holon-file-sync::judge-nobody-is-asked-after-lost-records",
            super::no_file::lost_record_asks(
                self.taken_off_unrecorded.as_deref(),
                &slots,
                disk.text(FILE)
            ),
            false
        );
        if !lost || !self.world.store.mem.is_live(&page_id()) || !self.asked_with_news(notices)? {
            return Ok(false);
        }
        self.world.counts.add(super::no_file::LOST_RECORD_ASKS);
        Ok(true)
    }

    /// A person deleted the file. The page went: so did the words that they saw
    /// in the file, and no others; not a page that Holon brought back after the
    /// core saw its deletion. The page stays: `true` while the question about
    /// it stands.
    fn asked_about_the_deleted_file(&mut self, notices: &[Notice]) -> Result<bool, String> {
        if self.world.disk.text(FILE).is_some() {
            self.person_deleted = None;
            self.taken_off_unrecorded = None;
        }
        let Some(words) = &self.person_deleted else {
            return self.asked_after_lost_records(notices);
        };
        let live = self.world.store.mem.is_live(&page_id());
        if !live && !super::excused::went_with_deleted_file(live, self.back_seen) {
            return Ok(false);
        }
        if !live {
            self.ledger.excuse(words.iter().cloned(), Why::Removed);
            self.world
                .counts
                .add("the page goes with the file that a person deleted");
            return Ok(false);
        }
        if !self.asked_with_news(notices)? {
            return Ok(false);
        }
        self.world
            .counts
            .add("a page stays without the file that a person deleted, with its question");
        Ok(true)
    }

    /// Lets the world come to rest, then checks O3, O1, O2, O4, O7 and that
    /// an edit of one side arrives.
    pub fn rest(&mut self) -> Result<(), String> {
        let sides = u64::from(self.typed_holon) + u64::from(self.typed_file);
        let was_restarted = self.restarted;
        let answers = self.world.answers_waiting.len() as u64;
        if answers > 0 {
            self.world.counts.add(ANSWERS_WAIT);
        }
        let unsaved = std::mem::take(&mut self.world.saves_without_folder);
        if unsaved > 0 {
            self.faults += unsaved;
            self.failed.insert(Kind::SaveRecords);
        }
        self.world.count_jobs_from_here();
        let from = self.world.now.awake;
        let homeless =
            self.world.store.mem.is_live(&page_id()) && self.world.disk.inode_of(FILE).is_none();
        self.settle()?;
        if self.world.new_empty_page {
            return Ok(());
        }
        let slow = self.slow || self.missed;
        let mut from = from;
        if slow {
            // Only the slow listing and the looks at the slots find it.
            self.world.pass(SLOTS_END);
            from = self.world.now.awake;
            self.settle()?;
            if self.world.new_empty_page {
                return Ok(());
            }
        }
        let took = self.world.now.awake.saturating_sub(from);
        let homeless = if homeless {
            HOMELESS_TRY
        } else {
            Duration::ZERO
        };
        let most = REST_IN + RETRY * self.faults as u32 + homeless;
        if took > most {
            return Err(format!("the way to a rest took {took:?}, at most {most:?}"));
        }
        if slow {
            self.world.counts.add(SLOW_IN_TIME);
        }
        if self.faults == 0 && !self.world.hung.is_empty() {
            // A notice about a call stands as long as it hangs.
            self.world.end_hung();
            self.world.pass(SLOTS_END);
            self.settle()?;
            self.world
                .counts
                .add("a call that hung since an earlier rest ends");
        }
        let changed = if was_restarted { 2 } else { sides };
        let hang_restart = u64::from(self.restarted && !was_restarted);
        // O3: one read, one write and one more read for each changed side,
        // one more job for each call that failed, and all of a start again
        // for a restart inside this rest.
        // Each different answer that waits has one job.
        // The repair of a damaged page is one more changed side.
        let repaired = u64::from(std::mem::take(&mut self.page_was_damaged));
        if repaired == 1 {
            self.world
                .counts
                .add("a rest after a damaged page has the jobs of one more changed side");
        }
        let mut bound = 3 * (changed + repaired) + 2 + self.faults + 8 * hang_restart + answers;
        bound += self.page_without_file()?;
        if self.bad_line().is_some() {
            let notices = self.world.core.as_ref().unwrap().notices();
            let asked = |n: &Notice| matches!(n.what, What::NoFile(_)) && n.question.is_some();
            let there = self.world.disk.text(FILE).is_some();
            if super::no_file::bad_line_needs_no_refusal(there, notices.iter().any(asked)) {
                self.world
                    .counts
                    .add(super::page_deleted::BAD_LINE_WITHOUT_FILE);
                // The repaired line is news for the open question: it is
                // asked again and looked at once more.
                bound += 2;
            } else if !notices.iter().any(|n| matches!(n.what, What::Refused(_))) {
                return Err(
                    "the page holds a line the format cannot write, and no notice says so".into(),
                );
            }
            self.check_unwritable()?;
            self.world.counts.add("page the format cannot write");
            self.fix_bad();
            self.settle()?;
        }
        bound += 4 * self.help()?;
        if self.world.jobs > bound {
            return Err(format!(
                "O3: {} jobs to rest, bound {bound}",
                self.world.jobs
            ));
        }
        self.trace_texts();
        if self.world.disk.planted.is_some() {
            let in_store = store_word_list(&self.world.store, &page_id());
            if !self.world.disk.planted_is_alone()
                || in_store.iter().any(|word| word == super::disk::PLANTED)
            {
                return Err("the file of another program left its slot".into());
            }
            self.world.counts.add("a planted file stays in its slot");
        }
        let text = self.see_file();
        let notices = self.world.core.as_ref().unwrap().notices();
        let page = page_id();
        let here = store_words(&self.world.store, &page);
        self.excuse_cut_off();
        let given_up = std::mem::take(&mut self.given_up);
        self.ledger.excuse(
            given_up
                .into_iter()
                .filter(|w| !here.contains(w) && !words_in(&text).contains(w)),
            Why::Removed,
        );
        if self.world.rows_owed.is_some() && !declares_rows(&self.world.file, &text) {
            self.world.rows_owed = None;
            self.world.counts.add(ROWS_WENT);
        }
        if self.faults == 0
            && !was_restarted
            && let Some((_, owed)) = &self.world.rows_owed
        {
            // A follow that failed takes the text of now at its next try.
            return Err(format!(
                "the rows of a take-in were not taken: last {:?}\ntaken in\n{owed}",
                self.world.followed
            ));
        }
        for save in &self.page_saves {
            let gone = hidden_with_its_line(&save.allows.hidden_over, |id| {
                self.world.store.mem.is_live(id)
            });
            self.ledger.excuse(gone, Why::OldBuffer);
        }
        let hidden = self.sides.hidden_gone(
            &self.hidden_before,
            &Rows::of_store(&self.world.store, &page),
        );
        let accepted = self.world.since_rest.hidden_accepted.values();
        self.ledger.excuse(
            hidden.iter().chain(accepted).flat_map(|v| words_in(v)),
            Why::Removed,
        );
        self.typed_over_in_slot(&copied_words(&self.world.disk, &notices, &self.told_copies))?;
        self.moved_lines_twice(&text);
        self.put_back_twice(&notices);
        for (line, _) in std::mem::take(&mut self.world.deleted_again) {
            let live = self.world.store.mem.is_live(&line);
            if super::excused::deleted_again(live, super::format::has_id(&text, line.id())) {
                let words = block_words(&self.world.store.mem.deleted[&line].block);
                self.ledger.excuse(words, Why::Removed);
                self.world
                    .counts
                    .add("a line that Holon brought back is deleted again");
            }
        }
        let pasted_over = self.world.after_apply.permitted(
            &store_word_list(&self.world.store, &page),
            &self.world.disk,
            &notices,
            &self.told_copies,
        );
        for word in &pasted_over {
            *self.ledger.copies.entry(word.clone()).or_default() += 1;
        }
        if !pasted_over.is_empty() {
            self.world.counts.add(PASTED_ABOVE_UNKNOWN);
        }
        self.synced_ended();
        let asked = self.asked_about_the_deleted_file(&notices)?;
        self.last_sync_stays_deleted();
        let rows = self.world.records.disk.no_file.iter();
        let bases = rows.filter(|row| asked && row.page == page);
        self.ledger.in_question = bases
            .filter_map(|row| match &row.base {
                Base::Known { text, .. } => Some(words_in(text)),
                Base::NotKnown(_) | Base::None => None,
            })
            .flatten()
            .collect();
        let new_page = planted_faults::fault!(
            "holon-file-sync::judge-a-new-file-at-a-removed-path-is-of-the-old-page",
            super::no_file::new_page_at_removed_path(&text, |of| self.world.store.mem.is_live(of)),
            None
        );
        let page = new_page.clone().unwrap_or(page);
        let closed = Vec::from_iter(self.closed_copies.values().map(|c| c.notice.clone()));
        self.ledger.closed_for_safety = words_for_safety(&self.world.disk, &closed);
        let twice = self.ledger.check_no_loss(
            &self.world.store,
            &page,
            (!asked).then_some(text.as_str()),
            &self.world.disk,
            &notices,
            &self.told_copies,
        )?;
        self.quality.extend(twice);
        for word in &pasted_over {
            *self.ledger.copies.get_mut(word).unwrap() -= 1;
        }
        if !asked && check_agree(&self.world.store, &page, &text, self.title_line_gone)? {
            self.world.counts.add(NO_TITLE_LINE);
        }
        if new_page.is_some() {
            let of_old = About::Page(page_id());
            if let Some(notice) = notices.iter().find(|n| n.about == of_old) {
                return Err(format!(
                    "a notice about the old page beside a new file at its path: {notice:?}"
                ));
            }
            self.world.new_empty_page = true;
            self.world
                .counts
                .add(super::no_file::NEW_FILE_AT_REMOVED_PATH);
            return Ok(());
        }
        self.check_deleted_page(&notices)?;
        if self
            .world
            .disk
            .waiting_words(&notices)
            .iter()
            .any(|w| !here.contains(w))
        {
            self.world
                .counts
                .add("a word waits in a slot that a notice names");
        }
        let copied = copied_words(&self.world.disk, &notices, &self.told_copies);
        let gone_unread = self.ledger.words.iter().any(|(word, w)| {
            w.side == Side::Holon
                && w.excused == Some(Why::OldBuffer)
                && !copied.contains(word)
                && !here.contains(word)
        });
        if gone_unread {
            self.world.counts.add(OLD_BUFFER_NO_COPY);
        }
        let files = self.world.disk.vault_files();
        let kept = files.iter().filter(|at| at.contains(".kept-"));
        let closed = |at: &str| self.world.disk.is_closed(at);
        let new = notices.iter().filter(|n| !self.notices_at_rest.contains(n));
        let new = Vec::from_iter(new);
        for notice in &new {
            let why = kept_told::only_the_name_differs(notice, &self.world.store, &self.world.disk);
            if let Some(why) = why {
                self.world.counts.add(why);
            }
        }
        let deleted_since = |n: &Notice| {
            let deleted = &self.world.since_rest.told_then_deleted;
            deleted
                .iter()
                .any(|line| super::driver::tells_the_line_stands(n, line))
        };
        let wrong = new.into_iter().filter_map(|n| {
            let (store, disk) = (&self.world.store, &self.world.disk);
            let why = kept_told::wrong_side(n, store, disk, |word| {
                self.ledger.a_person_took_out(word)
                    || kept_told::told_elsewhere(word, n, &notices, |at| disk.text(at))
            });
            Some((deleted_since(n), why?))
        });
        let (deleted, wrong): (Vec<_>, Vec<_>) = wrong.partition(|(deleted, _)| *deleted);
        if !deleted.is_empty() {
            self.world.counts.add(TOLD_THEN_DELETED);
        }
        let wrong = wrong.into_iter().next().map(|(_, why)| why);
        let dismissed = kept_told::dismissed(&mut self.closed_copies, &self.world, &notices);
        if let Some(why) = dismissed.wrong.first() {
            return Err(format!("{why}: {notices:?}"));
        }
        let kept = kept.filter(|at| !dismissed.copies.contains(*at));
        let not_told = kept_told::not_told_once(kept, &notices, closed);
        if let Some(why) = not_told.into_iter().next() {
            return Err(format!("{why}: {notices:?}"));
        }
        if let (None, Some(why)) = (&self.wrong_notice, wrong) {
            self.wrong_notice = Some(format!("{why}: {notices:?}"));
        }
        if notices
            .iter()
            .any(|n| matches!(n.what, What::KeptCopy { .. } | What::GoneAtStart { .. }))
        {
            self.world
                .counts
                .add("each kept copy at rest has its notice");
        }
        for word in std::mem::take(&mut self.copy_needed) {
            if !copied.contains(&word) && !here.contains(&word) {
                return Err(format!(
                    "{word} was only in the open write of the record, and no kept copy has it: {notices:?}"
                ));
            }
            self.world
                .counts
                .add("a word that only the open write had is kept");
        }
        for title in std::mem::take(&mut self.title_copies) {
            if let Some(word) = words_in(&title)
                .into_iter()
                .find(|w| !copied.contains(w) && !here.contains(w))
            {
                return Err(format!(
                    "{word} of a title in a slot is in no kept copy: {notices:?}"
                ));
            }
            self.world
                .counts
                .add("a title of a slot beside another one of Holon is kept");
        }
        for word in std::mem::take(&mut self.discarded_again) {
            if !copied.contains(&word) && !here.contains(&word) {
                return Err(format!(
                    "{word} of a text that an answer put aside is in no kept copy: {notices:?}"
                ));
            }
            if copied.contains(&word) {
                self.world
                    .counts
                    .add("a typed word of a text that an answer put aside is kept");
            }
        }
        let one_side = !((self.typed_holon || self.sides.holon_waits()) && self.typed_file);
        let older_back = self.older_put_back();
        let world = &mut self.world;
        let doubt = world.in_doubt.take();
        let two_ended = std::mem::take(&mut world.two_in_doubt);
        let one_known = match &doubt {
            Some(doubt) => *doubt != super::driver::Doubt::NotKnown,
            None => !two_ended,
        };
        let doubt = std::mem::take(&mut world.doubt_used)
            || doubt.is_some_and(|d| d.of_another(world.taken_in.as_ref()));
        if doubt {
            self.world
                .counts
                .add("another text after a take-in in doubt");
        }
        let under = (self.world.save_under_write.take()).filter(|save| save.came_off);
        if under.is_some() && !self.sides.sure_gone.is_empty() {
            self.sides.sure_gone.clear();
            self.world.counts.add("a deletion came off into a slot");
        }
        let went_with_older_records = self.world.records.went_back
            && !self.world.store.mem.is_live(&page)
            && (notices.iter()).any(|n| matches!(n.what, What::GoneAtStart { .. }));
        let copies = super::quality::noticed_copies(&self.world.disk, &notices);
        let copies = copies.iter().filter_map(|text| Rows::of_text(text, &page));
        self.sides.places.told_copies = (copies.clone())
            .map(|copy| super::places::Layout::of(&copy))
            .collect();
        if !self.world.store.mem.is_live(&page) {
            self.sides.places.in_copy_of_deleted = copies
                .flat_map(|c| Vec::from_iter(c.ids().cloned()))
                .collect();
        }
        let places = &self.sides.places;
        let unknown = places
            .not_judged
            .or(self.sides.not_judged)
            .or(self.no_old_text)
            .or(doubt.then_some("a take-in in doubt"))
            .or(under.is_some().then_some("a save under a write"))
            .or(went_with_older_records.then_some("the page went at a start with older records"));
        let now = Rows::of_store(&self.world.store, &page);
        match unknown {
            Some(why) => self.world.counts.add(format!("places not judged: {why}")),
            None => {
                let less = (self.life_told)
                    .then(|| places.without_unwritten(&now, &page))
                    .flatten();
                let judged = match (places.check(&now, &page), less) {
                    (Err(_), Some(less)) => less.check(&now, &page).map(|mut counts| {
                        counts.insert(super::page_deleted::PLACES_OF_DELETED, 1);
                        counts
                    }),
                    (judged, _) => judged,
                };
                let judged =
                    judged.map_err(|wrong| format!("PLACES: {wrong}\nfile\n{text}\n{places:?}"))?;
                let after = if self.restarted {
                    "judged after a restart"
                } else {
                    "judged"
                };
                self.world.counts.add(format!("places: rests {after}"));
                for (what, n) in judged {
                    *self.world.counts.0.entry(what.into()).or_default() += n;
                }
            }
        }
        let not_in_old_base = planted_faults::fault!(
            "holon-file-sync::world-an-older-last-sync-has-the-lost-write",
            std::mem::take(&mut self.not_in_old_base),
            BTreeSet::new()
        );
        match self
            .expect
            .take()
            .filter(|e| one_side && !(doubt && matches!(e, Expect::File(_))))
        {
            Some(Expect::Holon(expect)) => {
                let now = store_full(&self.world.store, &page);
                let told = notices
                    .iter()
                    .any(|n| n.what == What::Overruled(Overruled::Life));
                if told && only_older_base_brings_back(&now, &expect, &not_in_old_base) {
                    self.world.counts.add(OLDER_BASE_BRINGS_BACK);
                } else if now != expect {
                    let order = Rows::of_store(&self.world.store, &page);
                    let undone = self.records_went_back
                        && (self.before_move.as_ref()).is_some_and(|was| was.same_places(&order))
                        && only_moved(&expect, &now);
                    let undone = if undone {
                        format!("\n{MOVE_UNDONE}")
                    } else {
                        String::new()
                    };
                    return Err(format!(
                        "an edit in Holon did not arrive{}\nexpected {expect:?}\nat rest  {now:?}{undone}",
                        told_edit(
                            &format!("{expect:?}"),
                            &format!("{now:?}"),
                            &copied,
                            &notices
                        )
                    ));
                }
            }
            Some(Expect::File(_)) if let Some(save) = &under => {
                self.older_extra.clear();
                self.world.counts.add(SAVE_UNDER_WRITE);
                let mut lacks = save.lacks.iter();
                if let Some(gone) = lacks.find(|id| !self.world.store.mem.is_live(id)) {
                    return Err(format!(
                        "the file of a save came off by a write that was open, and the line {gone} that it lacks is deleted"
                    ));
                }
            }
            Some(Expect::File(expect)) => {
                let now = store_lines(&self.world.store, &page);
                let extra = std::mem::take(&mut self.older_extra);
                if let Some(saved) = self.saved_without_base.take() {
                    let lacks = extra.keys().filter(|id| !self.stay_closed.contains(*id));
                    let saved = Rows::of_text(&saved, &page).unwrap_or_default();
                    let at_rest = Rows::of_store(&self.world.store, &page);
                    let deleted = |id: &EntityUri| self.world.store.mem.deleted.contains_key(id);
                    let lacks = lacks.cloned().collect();
                    if told_without_base(&lacks, &saved, &at_rest, deleted, &notices)? {
                        self.world.counts.add(BACK_WITHOUT_BASE);
                    }
                }
                if !extra.is_empty() {
                    let there = Rows::of_store(&self.world.store, &page).values();
                    let lost = extra
                        .iter()
                        .find(|(id, value)| there.get(id) != Some(value));
                    let mut back = older_back.clone();
                    back.extend(extra.keys().cloned());
                    let exact = self.only_put_back(&back, &expect, &notices);
                    let older_value = !exact
                        && self.put_back_told(&back, &notices)
                        && self.older_value_stays(&expect, &back);
                    if older_value {
                        self.world.counts.add(OLDER_VALUE);
                    }
                    if lost.is_some() || !exact && !older_value {
                        return Err(format!(
                            "an older store: the file and the lines that only the store has are expected\nfile {expect:?}\nonly the store {extra:?}\nat rest {now:?}"
                        ));
                    }
                    self.world
                        .counts
                        .add("lines that only an older store has are back");
                }
                let now = match extra.is_empty() {
                    true => now,
                    false => expect.clone(),
                };
                if now != expect && self.only_put_back(&older_back, &expect, &notices) {
                    self.world
                        .counts
                        .add("a deleted line of an older store is put back");
                } else if now != expect && self.older_value_stays(&expect, &BTreeSet::new()) {
                    self.world.counts.add(OLDER_VALUE);
                } else if now != expect
                    && self.world.records.went_back
                    && only_typed_words_in_copy(
                        &expect,
                        &now,
                        &(&copied | &words_for_safety(&self.world.disk, &notices)),
                    )
                {
                    self.world.counts.add(OLDER_RECORD_IN_COPY);
                } else if now != expect && self.old_line_beside(&expect, &now) {
                    self.world.counts.add(CHANGED_TWICE);
                } else if now != expect && {
                    let rows = Rows::of_store(&self.world.store, &page);
                    let words = |id: &EntityUri| (id.clone(), words_in(rows.text_of(id)));
                    let store: Vec<_> = rows.ids().map(words).collect();
                    (self.ledger).only_overrules_a_window(&expect, &now, &store, &notices)
                } {
                    self.world.counts.add(super::oracle::OLD_WINDOW);
                } else if now != expect
                    && kept_beside_older_records(
                        &expect,
                        &now,
                        &self.ahead_of_records,
                        &copied_words(&self.world.disk, &notices, &self.told_copies),
                    )
                {
                    self.world.counts.add(KEPT_BESIDE_OLD_RECORDS);
                } else if now != expect
                    && self.world.records.went_back
                    && only_the_order_of_a_window(
                        &expect,
                        &now,
                        (self.page_saves.iter()).map(|s| [&*s.texts[1], &*s.texts[2]]),
                        (self.sides.places)
                            .stands_as_at_rest(&Rows::of_store(&self.world.store, &page)),
                    )
                {
                    self.world.counts.add(ORDER_BESIDE_OLD_RECORDS);
                } else if now != expect {
                    return Err(format!(
                        "an edit in the file did not arrive{}\nexpected {expect:?}\nat rest  {now:?}\ndeleted against an edit of an older store {older_back:?}, notices {notices:?}",
                        told_edit(
                            &format!("{expect:?}"),
                            &format!("{now:?}"),
                            &copied,
                            &notices
                        )
                    ));
                }
            }
            None => {}
        }
        if !self.typed_holon && !self.restarted {
            let accepted = self.world.since_rest.hidden_accepted.keys().cloned();
            let mut gone: BTreeSet<EntityUri> =
                self.dropped.iter().cloned().chain(accepted).collect();
            let now_hidden = hidden_values(&self.world.store, &page);
            for id in &self.made_again {
                if self.hidden_before.contains_key(id)
                    && now.has(id)
                    && !now_hidden.contains_key(id)
                    && !self.world.hidden_away.contains_key(id)
                {
                    let life = |n: &&Notice| n.what == What::Overruled(Overruled::Life);
                    let named =
                        |n: &Notice| matches!(&n.about, About::Line(l) if [id, &page].contains(&l));
                    let told = notices.iter().filter(life).any(named);
                    if !told && !self.page_lives_by_save {
                        return Err(format!(
                            "{id} that the user deleted in Holon came back without its hidden value, and no notice says so: {notices:?}"
                        ));
                    }
                    self.world.counts.add(match told {
                        true => HIDDEN_NOT_BACK,
                        false => HIDDEN_NOT_BACK_PAGE,
                    });
                    gone.insert(id.clone());
                }
            }
            check_hidden_kept(&self.hidden_before, &self.world.store, &page, &gone)?;
        }
        if self.world.store.mem.is_live(&page) {
            if std::mem::take(&mut self.plain_gone) {
                let back = self.plain_of_page() == self.plain;
                self.world.counts.add(PLAIN_OF_DELETED[usize::from(back)]);
            } else {
                check_plain_kept(&self.plain, &self.world.store, &page)?;
                for when in self.plain_kept_over() {
                    self.world.counts.add(when);
                }
            }
            self.plain = self.plain_of_page();
        } else {
            self.plain_gone = !self.plain.is_empty();
        }
        let mut made_again = std::mem::take(&mut self.made_again);
        made_again.retain(|id| self.world.holon_deleted.contains(id));
        // A line that is gone can come back, and its hidden value with it.
        self.hidden_before
            .retain(|id, _| !self.world.store.mem.is_live(id));
        self.hidden_before
            .extend(hidden_values(&self.world.store, &page));
        if self.world.store.saved != self.world.store.mem {
            return Err(format!(
                "at rest a change of the store is not saved: the store has {:?}, the saved store {:?}",
                self.world.store.mem.version, self.world.store.saved.version
            ));
        }
        let refused = notices.iter().any(|n| matches!(n.what, What::Refused(_)));
        if self.faults == 0
            && !refused
            && self
                .world
                .records
                .disk
                .files
                .iter()
                .any(|r| r.being_taken_in.is_some())
        {
            return Err("a record says at rest that its file is being taken in".into());
        }
        if self.faults == 0
            && !refused
            && let Some(record) =
                (self.world.records.disk.files.iter()).find(|r| r.file == self.world.file)
            && let Base::Known { text: base, .. } = &record.base
        {
            if **base != *text {
                return Err(format!(
                    "BASE: at rest the saved record has another base than the file\nbase\n{base}\nfile\n{text}"
                ));
            }
            self.world
                .counts
                .add("at rest the saved base is the text of the file");
        }
        let untouched = !self.typed_holon && !self.typed_file;
        if let Some((text, inode)) = self.quiet.take().filter(|_| untouched) {
            if self.file_text() != text || self.world.disk.inode_of(FILE) != Some(inode) {
                return Err(format!(
                    "a start after the update changed the file:\n{}",
                    self.file_text()
                ));
            }
            if let Some(copy) = self
                .world
                .disk
                .vault_files()
                .iter()
                .find(|f| f.contains(".kept-"))
            {
                return Err(format!("a start after the update made the copy {copy}"));
            }
        }
        // A record without a mark ended the doubt before the core read the
        // save: it is judged as each other save.
        let mut after_doubt = (self.doubt.take().filter(|_| doubt)).map(|d| d.at_rest(one_known));
        if let Some(doubt) = &mut after_doubt
            && doubt.removal_accepted(&self.world.since_rest.removal_accepted) > 0
        {
            self.world.counts.add(DOUBT_REMOVED);
        }
        if let Some(doubt) = after_doubt.as_ref().filter(|_| one_side) {
            let lines = Rows::of_store(&self.world.store, &page);
            let judged = doubt.check(
                &lines,
                &copied_words(&self.world.disk, &notices, &self.told_copies),
            )?;
            self.world.counts.add(judged);
            if doubt.stays_in_silence(&lines, &notices, &self.world)? {
                self.world.counts.add(MADE_BEFORE_THE_START);
            }
        }
        let mut places = Places::at_rest(&now);
        if self.world.disk.text(FILE).is_none() && self.world.store.mem.is_live(&page_id()) {
            places = places.without_file(&self.sides.places, &now, &page_id());
        }
        let mut next = Sides::at_rest(places);
        let no_file = self.world.store.mem.is_live(&page) && self.world.disk.text(FILE).is_none();
        if planted_faults::fault!(
            "holon-file-sync::world-a-page-without-a-file-has-no-edit-that-waits",
            no_file,
            false
        ) && let (Some(Base::Known { text, .. }), _) =
            super::case::base_of_page(&self.world.records.disk, &self.world.file)
            && let Some(synced) = Rows::of_text(text, &page)
        {
            next = next.without_file(now.clone(), synced);
        }
        let mut sides = std::mem::replace(&mut self.sides, next);
        sides.page_deleted = self.world.page_is_deleted();
        self.file_deleted.extend(sides.file.gone.iter().cloned());
        if sides.twice_deletes > 0 {
            self.world
                .counts
                .add("a text with an id two times deletes a line");
        }
        let not_judged = sides
            .not_judged
            .or(self.no_old_text)
            .or(doubt.then_some("a take-in in doubt"))
            .or((self.world.records.went_back).then_some("the records lost their last commits"));
        self.world.counts.add(match not_judged {
            None if self.restarted => SIDES_AFTER_A_RESTART.to_string(),
            None => "sides: rests judged line by line".to_string(),
            Some(why) => format!("sides: rests not judged, {why}"),
        });
        let last_saves = std::mem::take(&mut self.last_saves);
        let edited = last_saves.deleted_and_edited();
        let typed_over = self.ledger.typed_over_in_holon();
        let mut beside_bare = BTreeSet::new();
        // The user read a notice that they closed.
        let closed = self
            .closed_copies
            .values()
            .map(|closed| closed.notice.clone());
        let told = Vec::from_iter(notices.iter().cloned().chain(closed));
        if bare_is_checked(sides.not_judged) {
            let (store, disk) = (&self.world.store, &self.world.disk);
            let (over_new, old_window, in_holon);
            (beside_bare, [over_new, old_window, in_holon]) =
                last_saves.check_bare(&sides.holon.lines, &typed_over, store, disk, &told)?;
            if in_holon > 0 {
                self.world.counts.add(TYPED_OVER_IN_A_NEW_LINE);
            }
            if old_window > 0 {
                self.world.counts.add(OLD_WINDOW_NO_ID);
            }
            if over_new > 0 {
                self.world.counts.add(BARE_OVER);
            }
        }
        if not_judged.is_none() {
            let (store, disk) = (&self.world.store, &self.world.disk);
            let (judged, over_holon, over_new, used) = last_saves.check(
                &sides.holon.lines,
                &typed_over,
                store,
                disk,
                &told,
                &self.world.kept_beside_bad,
            )?;
            for (used, what) in [
                (used.undone, UNDONE_WORD),
                (used.under_the_page, SLOT_WORD_UNDER_THE_PAGE),
                (used.refused, BESIDE_REFUSED),
                (used.new_line, IN_A_NEW_LINE),
                (used.typed_over, TYPED_OVER_IN_A_NEW_LINE),
                (used.typed_last, TYPED_WORD_LAST),
                (used.written_last, WORD_SAVED_AGAIN),
                (used.over_in_step, SAVED_AGAIN_OVER_IN_STEP),
            ] {
                if used > 0 {
                    self.world.counts.add(what);
                    self.copy_allowed = Some("two programs saved one line");
                }
            }
            if !used.quality.is_empty() {
                self.copy_allowed = Some("two programs saved one line");
            }
            self.quality.extend(used.quality);
            if over_new > 0 {
                self.world.counts.add(
                    "a program saves its last text over a word in the page that it never read",
                );
            }
            if over_holon > 0 {
                self.world.counts.add(
                    "two saves of a line that Holon changed after the last program opened the page",
                );
            }
            if judged > 0 {
                self.world.counts.add("the last of two saves judged");
                self.copy_allowed = Some("two programs saved one line");
            }
        }
        let overlap = self.old_buffer_conflict
            || self.page_saves.iter().any(|s| s.allows.old_buffer)
            || self.typed_holon && self.typed_file && (not_judged.is_some() || sides.shared());
        if not_judged.is_none() {
            if sides.leave_out_taken(&Rows::of_store(&self.world.store, &page)) > 0 {
                self.world.counts.add(super::case::TAKEN_OUT_UNSEEN);
            }
            let copies = super::quality::noticed_copies(&self.world.disk, &told);
            let copy_rows: Vec<Rows> = copies
                .iter()
                .filter_map(|c| Rows::of_text(c, &page))
                .collect();
            let hung: Vec<Rows> = self
                .world
                .disk
                .texts_behind_a_hang(&notices)
                .into_iter()
                .filter_map(|t| Rows::of_text(t, &page))
                .collect();
            let mut excused = Vec::new();
            let judged = sides
                .check(
                    &Rows::of_store(&self.world.store, &page),
                    &copy_rows,
                    &hung,
                    &mut self.quality,
                    &mut excused,
                )
                .map_err(|e| {
                    format!("{e}\n{sides:?}\nfile\n{text}\ncopies {copies:?}\nnotices {notices:?}")
                })?;
            for what in excused {
                self.world.counts.add(what);
            }
            if judged > 0 {
                self.world.counts.add("values of one side judged");
                if self.typed_holon && self.typed_file {
                    self.world.counts.add("values of one side beside the other");
                }
            }
        }
        let notes_lost =
            |n: &Notice| n.about == About::Vault && matches!(n.what, What::CannotRead(_));
        if std::mem::take(&mut self.notes_lost) {
            if !notices.iter().any(notes_lost) {
                return Err(format!(
                    "the saved notes were damaged, and no vault notice says so: {notices:?}"
                ));
            }
            self.world.counts.add("notes lost shown");
        }
        let row = |n: &Notice| match (&n.about, &n.what) {
            (About::Vault, What::CannotRead(why)) => {
                Some(why.0.to_string()).filter(|why| why.starts_with("the row"))
            }
            _ => None,
        };
        let mut shown: Vec<String> = notices.iter().filter_map(row).collect();
        let mut damaged: Vec<String> = self
            .world
            .records
            .damaged_at_start
            .iter()
            .map(|r| r.0.to_string())
            .collect();
        shown.sort();
        damaged.sort();
        if shown != damaged {
            return Err(format!(
                "the start found the damaged rows {damaged:?}, the notices tell {shown:?}"
            ));
        }
        if !damaged.is_empty() {
            self.world.counts.add("damaged rows shown");
        }
        if self.faults == 0 {
            if let Some(n) = self.fault_notices.iter().find(|n| notices.contains(n)) {
                return Err(format!(
                    "O6: a notice that a fault caused is still shown at a rest without a fault: {n:?}"
                ));
            }
            self.fault_notices.clear();
            if let Some(n) = notices.iter().find(|n| {
                matches!(
                    n.what,
                    What::CannotRead(_)
                        | What::WriteWaits(_)
                        | What::VaultNotThere
                        | What::RecordNotSaved(_)
                        | What::TextWaitsInSlot(_)
                ) && !notes_lost(n)
                    && !matches!(&n.what, What::TextWaitsInSlot(slot) if self.world.row_is_lost(slot))
            }) {
                return Err(format!(
                    "O6: a notice of a trouble that is over, at a rest without a fault: {n:?}"
                ));
            }
        }
        let mut pasted_back = BTreeSet::new();
        for (line, _) in std::mem::take(&mut self.world.pasted_deleted) {
            if self.world.store.mem.is_live(&line) {
                let told = |n: &Notice| {
                    n.what == What::Overruled(Overruled::Life)
                        && n.about == About::Line(line.clone())
                        || super::page_deleted::tells_life_by_save(n, self.page_lives_by_save)
                };
                if !notices.iter().any(told) {
                    return Err(format!(
                        "{line} is live again after Holon deleted it, and no notice says so: {notices:?}"
                    ));
                }
                pasted_back.insert(line);
                self.world
                    .counts
                    .add("a pasted line that Holon deleted is live again");
            }
        }
        let old_mark = self.no_old_text == Some(OLD_MARK);
        let back = |id: &EntityUri| old_mark && sides.holon.gone.contains(id);
        let now = Rows::of_store(&self.world.store, &page);
        let file = Rows::of_text(&self.file_text(), &page).unwrap_or_default();
        for _ in 0..sides.check_sure_gone(&now, &file, &notices)? {
            self.world
                .counts
                .add("a sure deletion of a program is judged at rest");
        }
        let named = |id: &EntityUri| {
            (notices.iter()).any(|n| super::notices::lines_stay(n).is_some_and(|l| l.contains(id)))
        };
        if (sides.sure_gone.keys()).any(|id| now.has(id) && file.has(id) && named(id)) {
            self.world.counts.add(CUT_LINE_NAMED);
        }
        // Nobody deleted these lines: the store did not change after the
        // record.
        let surely_new: BTreeSet<EntityUri> = now
            .ids()
            .filter(|id| {
                !self.world.store.mem.deleted.contains_key(*id)
                    && self.world.new_in_marked(id, now.text_of(id)) == Some(false)
            })
            .cloned()
            .collect();
        if sides.holon.gone.iter().any(|id| back(id) && now.has(id)) {
            self.world.counts.add("a deleted line is live again");
        }
        let named_as_gone: BTreeSet<_> = (self.notices_at_rest.iter())
            .filter_map(|n| match &n.what {
                What::GoneAtStart { copies } => Some(copies.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        let mut holds_value = BTreeSet::new();
        for (id, value) in std::mem::take(&mut self.over_shown) {
            let mem = &self.world.store.mem;
            let line = mem.blocks.get(&id).filter(|_| now.has(&id));
            if line.is_none()
                && value_goes_with_a_line(sides.holon.gone.contains(&id), mem.is_live(&page))
            {
                self.world.counts.add(VALUE_LINE_WENT);
                continue;
            }
            if line.is_none()
                && value_goes_by_an_answer(&self.world.since_rest.removal_accepted, &id)
            {
                self.world.counts.add(VALUE_REMOVAL_ACCEPTED);
                continue;
            }
            if line.is_some_and(|line| line.properties.get(SHOWN) == Some(&value)) {
                continue;
            }
            if went_with_its_line(&id, &self.deleted_over, &notices) {
                self.world.counts.add(DELETED_VALUE_BACK);
                continue;
            }
            let told: Vec<_> = notices
                .iter()
                .filter_map(|n| match &n.what {
                    What::KeptCopy { at, lost, .. } => {
                        Some((at.clone(), self.world.disk.text(at.as_str())?, lost))
                    }
                    _ => None,
                })
                .collect();
            let with: Vec<_> = (told.iter())
                .filter(|(_, text, lost)| shows(text, &value) || names(lost, &id, &value))
                .map(|(at, ..)| at.clone())
                .collect();
            // No file can show such a value.
            let life = self.life_told;
            if with.is_empty()
                && super::page_deleted::went_with_its_page(life, &self.deleted_over, &id)
            {
                self.world.counts.add(super::page_deleted::VALUE_OF_DELETED);
                continue;
            }
            // Only the row knew the value, and no other part of Holon can tell
            // it.
            let lost_row = (told.iter()).find(|(at, ..)| {
                let lost = &self.world.records.lost_kept;
                (lost.iter()).any(|row| row.at == *at && names(&row.lost, &id, &value))
            });
            if let (true, Some((at, ..))) = (with.is_empty(), lost_row) {
                self.world.counts.add(VALUE_ROW_LOST);
                holds_value.insert(at.clone());
                continue;
            }
            let closed = self.closed_copies.values().any(|closed| {
                matches!(&closed.notice.what, What::KeptCopy { lost, .. } if names(lost, &id, &value))
            });
            if with.is_empty() && closed {
                self.world.counts.add(VALUE_IN_CLOSED);
                continue;
            }
            if with.is_empty() {
                return Err(format!(
                    "the value {value:?} of Holon at {id} is not in the store and in no told copy or its list: {told:?}"
                ));
            }
            if !told.iter().any(|(_, text, _)| shows(text, &value)) {
                self.world.counts.add(VALUE_IN_LIST);
            }
            holds_value.extend(with);
        }
        let went = self.went_before_rest(&notices)?;
        let file_text = self.file_text();
        let deleted = Vec::from_iter(self.world.store.mem.deleted.keys().cloned());
        let of_page = |id: &EntityUri| {
            *id == page
                || now.has(id)
                || deleted.contains(id)
                || super::format::has_id(&file_text, id.id())
        };
        let new = (notices.iter().chain(&went))
            .filter(|n| !self.notices_at_rest.contains(n) && !notes_lost(n));
        let of_goings = copies_of_goings(
            std::mem::take(&mut self.world.since_rest.went_unshown),
            new.clone(),
        );
        for n in new {
            match self.failed.iter().find_map(|&kind| {
                super::notices::fault_allows(kind, n, &self.world.file, &page, of_page)
            }) {
                Some(why) => {
                    self.world.counts.add(format!("O4 excused: {why}"));
                    // A kept copy stays until the user reads it.
                    if !matches!(n.what, What::KeptCopy { .. }) {
                        self.fault_notices.push(n.clone());
                    }
                }
                // Two sides explain only what a conflict leaves.
                None if overlap
                    && !(n.what == What::Overruled(Overruled::Life)
                        && matches!(&n.about, About::Line(id) if surely_new.contains(id)))
                    && matches!(
                        n.what,
                        What::PutBack | What::Overruled(_) | What::KeptCopy { .. }
                    ) => {}
                None if super::notices::lines_stay(n).is_some_and(|lines| {
                    !lines.is_empty()
                        && (lines.iter())
                            .all(|id| now.has(id) || self.world.store.mem.deleted.contains_key(id))
                }) =>
                {
                    self.world
                        .counts
                        .add("a saved text lacks lines, and they stay");
                }
                None if n.what == What::PutBack
                    && matches!(&n.about, About::Line(id) if older_back.contains(id)) => {}
                None if n.what == What::PutBack
                    && matches!(&n.about, About::Line(id) if self.noted_put_back.contains(id)) =>
                {
                    self.world.counts.add(NOTED_BEFORE);
                }
                None if n.what == What::Overruled(Overruled::Life)
                    && matches!(&n.about, About::Line(id) if back(id) || pasted_back.contains(id)) =>
                    {}
                None if n.what == What::Overruled(Overruled::Life)
                    && matches!(&n.about, About::Line(id) if made_again.contains(id)) =>
                {
                    self.world.counts.add(NOTED_BACK);
                }
                None if n.what == What::Overruled(Overruled::Life)
                    && matches!(&n.about, About::Line(id) if self.world.failed_back.contains(id)) =>
                {
                    self.world
                        .counts
                        .add("O4 excused: a deleted line in a text whose Apply had no known end");
                }
                None if n.what == What::Overruled(Overruled::Life)
                    && matches!(&n.about, About::Line(id) if now.has(id)
                        && !self.world.store.mem.deleted.contains_key(id)
                        && (self.world.failed_new_ids.contains(id)
                            || self.world.new_in_failed(id, now.text_of(id)))) =>
                {
                    self.world
                        .counts
                        .add("O4 excused: a new line in a text whose Apply had no known end");
                }
                None if matches!(&n.about, About::Line(id)
                    if now.has(id) && self.ledger.names_an_old_window(n, words_in(now.text_of(id)), &words_in(&file_text))) =>
                {
                    self.world.counts.add(OLD_WINDOW_NAMED);
                }
                None if n.what == What::Overruled(Overruled::Life)
                    && matches!(&n.about, About::Line(id) if now.has(id)
                        && self.world.unsaved.again.contains(id)) =>
                {
                    self.world.counts.add(
                        "O4 excused: a line comes in again, the record of its take-in was not saved",
                    );
                }
                None if n.what == What::Overruled(Overruled::Life)
                    && matches!(&n.about, About::Line(id) if now.has(id)
                        && !self.world.store.mem.deleted.contains_key(id)
                        && self.world.new_in_marked(id, now.text_of(id)) == Some(true)) =>
                {
                    self.world
                        .counts
                        .add("O4 excused: a new line in a text whose mark was saved");
                }
                None if n.what == What::Overruled(Overruled::Life)
                    && matches!(&n.about, About::Line(id) if self.world.since_rest.noted_then_deleted.contains(id)) =>
                {
                    self.world.counts.add(NOTED_THEN_DELETED);
                }
                None if n.what == What::Overruled(Overruled::Life)
                    && matches!(&n.about, About::Line(id) if !now.has(id)
                        && self.world.since_rest.noted_then_deleted_again.contains(id)) =>
                {
                    self.world.counts.add(NOTED_THEN_DELETED_AGAIN);
                }
                None if planted_faults::fault!(
                    "holon-file-sync::judge-a-start-makes-the-deleted-file-of-an-open-write-again",
                    super::excused::made_again_at_a_start(
                        n,
                        self.deleted_beside_write && self.world.disk.text(FILE).is_some(),
                        self.old_file_in_slot,
                        self.restarted,
                    ),
                    false
                ) =>
                {
                    self.world.counts.add(super::excused::MADE_AGAIN_AT_A_START);
                }
                None if planted_faults::fault!(
                    "holon-file-sync::judge-a-page-came-back-before-the-end-of-the-process",
                    super::page_deleted::tells_life_by_save(n, self.return_saved),
                    false
                ) =>
                {
                    self.world
                        .counts
                        .add(super::page_deleted::BACK_BEFORE_THE_END);
                }
                None if super::page_deleted::tells_life_by_save(n, self.page_lives_by_save) => {
                    self.world.counts.add(
                        "O4 excused: a deleted page lives by a save that the record did not know",
                    );
                }
                None if n.what == What::PutBack
                    && matches!(&n.about, About::Line(id) if edited.contains_key(id)) =>
                {
                    self.world
                        .counts
                        .add("O4 excused: a slot edits a deleted line");
                }
                None if n.what == What::PutBack
                    && matches!(&n.about, About::Line(id) if last_saves.deleted_before_shown(&now).contains(id)) =>
                {
                    self.world.counts.add(
                        "O4 excused: a program deletes a line before the page shows the word of a slot",
                    );
                }
                None if n.what == What::PutBack
                    && matches!(&n.about, About::Line(id) if sides.file.gone.contains(id)
                        && edited.keys().any(|below| now.up_from(below).any(|up| up == id))) =>
                {
                    self.world
                        .counts
                        .add("O4 excused: a slot edits a line under a deleted one");
                }
                None if matches!(&n.what, What::TextWaitsInSlot(slot) if self.world.row_is_lost(slot)) =>
                {
                    self.world
                        .counts
                        .add("O4 excused: a text waits in a slot whose row is lost");
                }
                None if matches!(&n.what, What::KeptCopy { at, .. } if holds_value.contains(at)) => {
                }
                None if matches!(&n.what, What::GoneAtStart { .. })
                    && self.world.loaded_records
                    && !self.world.store.mem.is_live(&page) =>
                {
                    self.world
                        .counts
                        .add("O4 excused: the page went at a start");
                }
                None if matches!(&n.what, What::KeptCopy { at, .. } if named_as_gone.contains(at)) =>
                {
                    self.world
                        .counts
                        .add("O4 excused: an earlier start named the copy of the page");
                }
                None if matches!(&n.what, What::KeptCopy { at, .. }
                    if self.world.disk.text(at.as_str()).is_some_and(|text| !words_in(text).is_disjoint(&beside_bare))) =>
                {
                    self.world.counts.add(
                        "O4 excused: two programs saved one line, and one shows it without an id",
                    );
                }
                None if matches!(&n.what, What::KeptCopy { at, .. }
                    if self.world.disk.text(at.as_str()).is_some_and(|text| self.world.disk.came_off_cut(text))) =>
                {
                    self.world.counts.add(CUT_COPY);
                }
                None if matches!(&n.what, What::KeptCopy { at, .. }
                    if super::excused::start_decided(&self.start_decided, self.world.disk.text(at.as_str()))) =>
                {
                    let why = super::page_deleted::BACK_AFTER_START;
                    self.world.counts.add(format!("O4 excused: {why}"));
                }
                None if matches!(&n.what, What::KeptCopy { at, .. }
                if super::excused::copy_at_a_start(
                    self.restarted,
                    self.page_saves.iter().map(|s| &*s.texts[2]),
                    self.world.disk.text(at.as_str()),
                    &self.file_text(),
                )) =>
                {
                    self.world.counts.add(super::excused::COPY_AT_A_START);
                }
                None if matches!(n.what, What::KeptCopy { .. })
                    && let Some(why) = self
                        .copy_allowed
                        .or(self.page_saves.iter().find_map(|s| s.allows.copy))
                        .or(super::case::start_keeps_a_copy(
                            self.no_old_text,
                            self.older_differs,
                            self.typed_holon || self.typed_file,
                        )) =>
                {
                    self.world.counts.add(format!("O4 excused: {why}"));
                }
                None if matches!((&n.what, &n.about), (What::Overruled(Overruled::Place), About::Line(id))
                    if sides.slot_place_gave_way(id, &now, &page)) =>
                {
                    self.world.counts.add(super::sides::SLOT_PLACE_GAVE_WAY);
                }
                None if matches!(&n.what, What::KeptCopy { at, .. } if of_goings.contains(at)) => {
                    self.world.counts.add(WENT_WITH_UNSHOWN);
                }
                None if asked && gone_with_news(n) => {}
                None if went.contains(n) && super::came::told_again(n, &notices) => {
                    self.world.counts.add(super::came::TOLD_AGAIN);
                }
                None if matches!(&n.what, What::Refused(holon_file_sync::record::Cause::SecondNameOfSlot { slot })
                    if self.world.disk.is_planted(slot)) =>
                {
                    self.world
                        .counts
                        .add("O4 excused: another program put a file into the slot");
                }
                None if !went.contains(n) && self.true_notice(n, &now, &sides, &page) => {
                    let of_unchanged_save = |at: &FileKey| {
                        let text = self.world.disk.text(at.as_str());
                        (self.page_saves.iter())
                            .any(|s| s.texts[1] == s.texts[2] && text == Some(&*s.texts[2]))
                    };
                    if matches!(&n.what, What::KeptCopy { at, .. } if of_unchanged_save(at)) {
                        self.world.counts.add(COPY_OF_UNCHANGED_SAVE);
                    }
                    self.quality.push((
                        Quality::NeedlessNotice,
                        format!("O4: a true notice that no reason asks for: {n:?}"),
                    ));
                }
                None => {
                    let copy = match &n.what {
                        What::KeptCopy { at, .. } => self.world.disk.text(at.as_str()),
                        _ => None,
                    };
                    return Err(format!(
                        "O4: a notice{} without two sides or a fault that allows it (failed: {:?}): {n:?} {copy:?}",
                        if went.contains(n) {
                            " that went before the rest,"
                        } else {
                            ""
                        },
                        self.failed
                    ));
                }
            }
        }
        self.notices_at_rest = notices;
        self.world.records.went_back = false;
        (self.typed_holon, self.typed_file, self.restarted) = (false, false, false);
        (self.faults, self.missed, self.slow) = (0, false, false);
        self.failed.clear();
        self.late_in_slot = false;
        (self.deleted_beside_write, self.return_saved) = (false, false);
        (self.slot_beside_deleted, self.old_file_in_slot) = (None, false);
        self.overs = Default::default();
        self.over_shown.clear();
        self.deleted_over.clear();
        self.page_saves.clear();
        self.made_page.clear();
        self.copy_allowed = None;
        self.start_decided.clear();
        (self.no_old_text, self.no_base_yet) = (None, None);
        self.saved_without_base = None;
        self.stay_closed.clear();
        self.moved_early.clear();
        self.world.early.clear();
        self.old_buffer_conflict = false;
        (self.never, self.refuses) = (false, false);
        (self.answered, self.answer_waits) = (None, false);
        self.answer_beside_edit = false;
        self.noted_put_back.clear();
        self.marked_back.clear();
        self.world.marked_new.clear();
        self.world.failed_back.clear();
        self.world.failed_new.clear();
        self.world.unsaved.again.clear();
        self.world.failed_twice.clear();
        self.world.failed_new_ids.clear();
        self.world.failed_lines.clear();
        self.discarded = None;
        self.only_slot.clear();
        self.slot_saves.clear();
        self.ahead_of_records.clear();
        self.ledger.old_base.clear();
        self.world.slot_reads.clear();
        self.world.since_rest = Default::default();
        self.world.kept_beside_bad.clear();
        self.asked_before.clear();
        self.at_answer = None;
        if self.world.first_taken {
            self.older_edits.clear();
            self.older_only.clear();
            self.older_values.clear();
        }
        // From now on a text without such a line deletes it.
        let base = self.saved_base();
        not_in_base(&mut self.older_only, &base);
        not_in_base(&mut self.older_values, &base);
        Ok(())
    }

    /// The lines of the last text that both sides had, as the saved record of
    /// the page has them.
    pub fn saved_base(&self) -> Rows {
        Rows::of_text(&self.saved_text(), &page_id()).unwrap_or_default()
    }

    /// Empty when the saved record has no such text.
    pub fn saved_text(&self) -> String {
        let mut files = self.world.records.disk.files.iter();
        match files.find(|r| r.file == self.world.file).map(|r| &r.base) {
            Some(Base::Known { text, .. }) => text.to_string(),
            _ => String::new(),
        }
    }
}

pub const MADE_BEFORE_THE_START: &str =
    "a line that only a stopped take-in made stays, and nobody can know it";
pub const CUT_LINE_NAMED: &str = "a line that a program cut stays, and a notice names it";
/// The core cannot parse such a text, so it keeps each one.
pub const CUT_COPY: &str = "O4 excused: the copy has a text that ended in a letter";

/// Known limit.
pub const DELETED_VALUE_BACK: &str =
    "a value of a line that Holon deleted goes when a program brings the line back";

pub const VALUE_LINE_WENT: &str =
    "a value that no file shows went with its line or page, which Holon deleted or which is gone";

/// Known limit (HIDDENGONE1987).
pub const VALUE_REMOVAL_ACCEPTED: &str =
    "a value that no file shows went with its line, whose removal the person accepted";

fn value_goes_by_an_answer(accepted: &BTreeSet<EntityUri>, id: &EntityUri) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-value-stays-when-the-removal-of-its-line-is-accepted",
        accepted.contains(id),
        false
    )
}

#[test]
fn a_value_goes_by_an_answer_only_with_a_line_of_the_accepted_removal() {
    let [l1, l2] = ["l1", "l2"].map(EntityUri::block);
    let accepted = BTreeSet::from([l1.clone()]);
    let goes = [l1, l2].map(|id| value_goes_by_an_answer(&accepted, &id));
    assert_eq!(goes, [true, false]);
}

/// A person who deletes a line in the file did not see such a value.
fn value_goes_with_a_line(deleted_in_holon: bool, page_lives: bool) -> bool {
    planted_faults::fault!(
        "holon-file-sync::world-a-value-of-holon-goes-with-each-line",
        deleted_in_holon || !page_lives,
        true
    )
}

#[test]
fn a_value_that_no_file_shows_goes_only_with_a_line_of_holon_or_with_its_page() {
    let goes = [(false, true), (true, true), (false, false), (true, false)]
        .map(|(deleted, lives)| value_goes_with_a_line(deleted, lives));
    assert_eq!(goes, [false, true, true, true]);
}

pub const VALUE_IN_LIST: &str =
    "a value that the file does not show, set after the save, is in the list of a told copy";

/// Known limit.
pub const VALUE_ROW_LOST: &str =
    "a value that the file does not show went with the lost commit that named it for a copy";

/// NEWSORCOPY1987: "What the file could never hold: the page goes, a kept copy
/// and its notice." Each time that a page went gives a reason for one copy, and
/// this copy names only values that no file showed.
fn copies_of_goings<'n>(
    mut goings: Vec<BTreeSet<Unshown>>,
    new: impl Iterator<Item = &'n Notice>,
) -> BTreeSet<FileKey> {
    let names_only = |lost: &[RenderLoss], went: &BTreeSet<Unshown>| {
        let unshown = |loss| {
            went.iter()
                .any(|v| names_value(std::slice::from_ref(loss), v))
        };
        planted_faults::fault!(
            "holon-file-sync::judge-a-copy-of-a-page-that-went-names-any-value",
            !lost.is_empty() && lost.iter().all(unshown),
            true
        )
    };
    new.filter_map(|n| {
        let What::KeptCopy { at, lost, .. } = &n.what else {
            return None;
        };
        let of = goings.iter().position(|went| names_only(lost, went))?;
        if planted_faults::fault!(
            "holon-file-sync::judge-a-page-that-went-one-time-has-two-copies",
            true,
            false
        ) {
            goings.remove(of);
        }
        Some(at.clone())
    })
    .collect()
}

/// Example, not a PBT: each row lacks one fact of the first one, and no run of
/// the core makes such copies.
#[test]
fn a_page_that_went_has_a_reason_for_one_copy_that_names_only_what_no_file_showed() {
    let page = |value: Option<&str>| {
        let mut page =
            holon_api::Block::new_text(EntityUri::block("p1"), super::format::root(), "page");
        page.properties
            .insert(SHOWN.into(), Value::String("w1".into()));
        let value = value.map(|v| (super::format::hidden().into(), Value::String(v.into())));
        page.properties.extend(value);
        BTreeSet::from_iter(super::format::unshown_values(&page, &page.id))
    };
    let loss = |key: &str, value: &str| {
        left_out(&EntityUri::block("p1"), key, &Value::String(value.into()))
    };
    let hidden = || loss(super::format::hidden(), "w4");
    let copy = |at: &str, lost: Vec<RenderLoss>| {
        let at = FileKey::parse(at).unwrap();
        let what = What::KeptCopy {
            at: at.clone(),
            lost,
            page: None,
            saved: None,
        };
        Notice {
            about: About::File(at),
            what,
            question: None,
        }
    };
    let (one, two) = ("page.kept-1.outline", "page.kept-2.outline");
    let went = || page(Some("w4"));
    for (why, goings, copies, wanted) in [
        (
            "the hidden value",
            vec![went()],
            vec![copy(one, vec![hidden()])],
            vec![one],
        ),
        (
            "two goings",
            vec![went(), went()],
            vec![copy(one, vec![hidden()]), copy(two, vec![hidden()])],
            vec![one, two],
        ),
        (
            "a value that the file shows",
            vec![went()],
            vec![copy(one, vec![loss(SHOWN, "w1")])],
            vec![],
        ),
        (
            "such a value beside the hidden one",
            vec![went()],
            vec![copy(one, vec![hidden(), loss(SHOWN, "w1")])],
            vec![],
        ),
        (
            "an older value",
            vec![went()],
            vec![copy(one, vec![loss(super::format::hidden(), "w3")])],
            vec![],
        ),
        ("no value", vec![went()], vec![copy(one, vec![])], vec![]),
        (
            "a second copy",
            vec![went()],
            vec![copy(one, vec![hidden()]), copy(two, vec![hidden()])],
            vec![one],
        ),
        (
            "a page without hidden values",
            vec![page(None)],
            vec![copy(one, vec![])],
            vec![],
        ),
        (
            "the page did not go",
            vec![],
            vec![copy(one, vec![hidden()])],
            vec![],
        ),
    ] {
        let wanted = BTreeSet::from_iter(wanted.into_iter().map(|at| FileKey::parse(at).unwrap()));
        assert_eq!(copies_of_goings(goings, copies.iter()), wanted, "{why}");
    }
}

/// The text of a copy has the whole value.
fn shows(copy: &str, value: &Value) -> bool {
    let value = match value {
        Value::String(v) => v.clone(),
        Value::Integer(n) => n.to_string(),
        other => panic!("Holon sets no such value: {other:?}"),
    };
    copy.split(|c: char| !c.is_alphanumeric() && c != '~')
        .any(|part| part == value)
}

/// The notice of a copy says that its text lacks this value of this line.
fn names(lost: &[RenderLoss], id: &EntityUri, value: &Value) -> bool {
    let text = value.to_display_string();
    lost.iter()
        .any(|l| l.block == *id && l.field == SHOWN && l.value == text)
}

/// The rows are the whole input space of the check.
#[test]
fn a_list_names_a_value_only_with_its_own_line_and_its_newest_value() {
    let (l1, l2) = (EntityUri::block("l1"), EntityUri::block("l2"));
    let now = Value::Integer(7);
    for line in [&l1, &l2] {
        for (field, value) in [(SHOWN, 7), (SHOWN, 6), ("q", 7)] {
            let lost = [left_out(line, field, &Value::Integer(value))];
            let wanted = line == &l2 && field == SHOWN && value == 7;
            assert_eq!(names(&lost, &l2, &now), wanted, "{lost:?}");
        }
    }
    assert!(!names(&[], &l2, &now));
}

/// Holon deleted the line after it set the value, and the line is live again
/// because a program changed it: the value went with the deletion.
fn went_with_its_line(id: &EntityUri, deleted: &BTreeSet<EntityUri>, notices: &[Notice]) -> bool {
    deleted.contains(id)
        && notices.iter().any(|n| {
            n.what == What::Overruled(Overruled::Life) && n.about == About::Line(id.clone())
        })
}

#[test]
fn a_value_goes_with_its_line_only_after_holon_deleted_it_and_a_notice_says_it_is_back() {
    let l2 = EntityUri::block("l2");
    let notice = |id: &EntityUri| Notice {
        about: About::Line(id.clone()),
        what: What::Overruled(Overruled::Life),
        question: None,
    };
    let life = notice(&l2);
    let deleted = BTreeSet::from([l2.clone()]);
    assert!(went_with_its_line(
        &l2,
        &deleted,
        std::slice::from_ref(&life)
    ));
    assert!(!went_with_its_line(
        &l2,
        &BTreeSet::new(),
        std::slice::from_ref(&life)
    ));
    assert!(!went_with_its_line(&l2, &deleted, &[]));
    let of_other = notice(&EntityUri::block("l1"));
    assert!(!went_with_its_line(&l2, &deleted, &[of_other]));
}

/// A kept copy that is there and has something that the page lacks; a line
/// that lives on after Holon or a program deleted it, or that stands after a
/// program deleted it; a line that both sides moved. `deleted`: the lines that
/// Holon and that a program deleted.
fn notice_is_true(
    n: &Notice,
    now: &Rows,
    copy: Option<&str>,
    in_store: &BTreeSet<String>,
    deleted: (&BTreeSet<EntityUri>, &BTreeSet<EntityUri>),
    sides: &Sides,
    page: &PageId,
) -> bool {
    match (&n.what, &n.about) {
        (What::KeptCopy { .. }, _) => copy.is_some_and(|copy| {
            let rows = Rows::of_text(copy, page).unwrap_or_default().values();
            let stored = now.values();
            !words_in(copy).is_subset(in_store)
                || rows.iter().any(|(id, v)| stored.get(id) != Some(v))
        }),
        (What::Overruled(Overruled::Life), About::Line(id)) => {
            now.has(id) && (deleted.0.contains(id) || deleted.1.contains(id))
        }
        (What::Overruled(Overruled::Place), About::Line(id)) => sides.both_moved(id, now, page),
        _ => false,
    }
}

#[test]
fn a_notice_is_true_only_when_its_line_or_copy_bears_it_out() {
    let page = page_id();
    let text = "#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n";
    let now = Rows::of_text(text, &page).unwrap();
    let in_store = BTreeSet::from(["w1".to_string()]);
    let sides = Sides::default();
    for form in 0..16 {
        let [stands, by_holon, by_file, new_word] = [0, 1, 2, 3].map(|b| form >> b & 1 == 1);
        let id = EntityUri::block(if stands { "l1" } else { "l2" });
        let holon = BTreeSet::from_iter(by_holon.then(|| id.clone()));
        let file = BTreeSet::from_iter(by_file.then(|| id.clone()));
        let notice = |what| Notice {
            about: About::Line(id.clone()),
            what,
            question: None,
        };
        let is_true = |n: &Notice, copy| {
            notice_is_true(n, &now, copy, &in_store, (&holon, &file), &sides, &page)
        };
        let case = format!("stands {stands}, by Holon {by_holon}, by a program {by_file}");
        let life = notice(What::Overruled(Overruled::Life));
        assert_eq!(
            is_true(&life, None),
            stands && (by_holon || by_file),
            "{case}"
        );
        assert!(!is_true(&notice(What::PutBack), None), "{case}");
        let vault = Notice {
            about: About::Vault,
            what: What::PutBack,
            question: None,
        };
        assert!(!is_true(&vault, None), "{case}");
        let at = FileKey::parse("page.kept-1.outline").unwrap();
        let kept = notice(What::KeptCopy {
            at,
            lost: Vec::new(),
            page: None,
            saved: None,
        });
        let copy = if new_word {
            "#+ID: p1\n#+TITLE: page\n- w5 <<l1>>\n"
        } else {
            text
        };
        assert_eq!(is_true(&kept, Some(copy)), new_word, "{case}");
        assert!(!is_true(&kept, None), "{case}");
    }
}

/// Another typing took the line, and the words that this one typed are all in
/// `copied`.
fn typed_in_copy(over: &OverSlot, now: &str, copied: &BTreeSet<String>) -> bool {
    let old = words_in(&over.old);
    let typed: BTreeSet<String> = words_in(&over.typed).difference(&old).cloned().collect();
    now != over.old && !typed.is_empty() && typed.is_subset(copied)
}

/// The rows are the whole input space of the check.
#[test]
fn a_typed_text_is_kept_only_in_a_copy_that_a_notice_names() {
    let at = "page.kept-1.outline";
    for bits in 0..16 {
        let [in_copy, noticed, told_before, other_took_it] = [1, 2, 4, 8].map(|b| bits & b != 0);
        for typed in ["w8", "w2 w8", "w2"] {
            let mut disk = SimDisk::default();
            disk.create(
                at,
                if in_copy {
                    "- w8 <<l2>>\n"
                } else {
                    "- w2 <<l2>>\n"
                },
            );
            let notice = Notice {
                about: About::File(FileKey::parse(at).unwrap()),
                what: What::KeptCopy {
                    at: FileKey::parse(at).unwrap(),
                    lost: Vec::new(),
                    page: None,
                    saved: None,
                },
                question: None,
            };
            let notices: Vec<_> = noticed.then_some(notice).into_iter().collect();
            let told = told_before.then(|| at.to_string()).into_iter().collect();
            let over = OverSlot {
                old: "w2".into(),
                typed: typed.into(),
                back: true,
                arrived: false,
            };
            let now = if other_took_it { "w7" } else { "w2" };
            let kept = typed_in_copy(&over, now, &copied_words(&disk, &notices, &told));
            let wanted = in_copy && (noticed || told_before) && other_took_it && typed != "w2";
            assert_eq!(kept, wanted, "{bits:04b} {typed}");
        }
    }
}

/// Ends the red of an edit that did not arrive when the person is told: each
/// word that the rest lacks is in a kept copy with a notice, or only more lines
/// stand and a notice says so.
fn told_edit(
    expect: &str,
    now: &str,
    copied: &BTreeSet<String>,
    notices: &[Notice],
) -> &'static str {
    let (expect, now) = (words_in(expect), words_in(now));
    let says = |n: &Notice| {
        super::notices::lines_stay(n).is_some() || n.what == What::Overruled(Overruled::Life)
    };
    let mut lacks = expect.difference(&now).peekable();
    let told = match lacks.peek() {
        Some(_) => lacks.all(|word| copied.contains(word)),
        None => !now.is_subset(&expect) && notices.iter().any(says),
    };
    if told { ", and a notice tells it" } else { "" }
}

#[test]
fn an_edit_is_told_only_by_a_copy_of_each_word_or_by_a_notice_about_more_lines() {
    let copied = BTreeSet::from(["w3".to_string()]);
    let life = [Notice {
        about: About::Page(page_id()),
        what: What::Overruled(Overruled::Life),
        question: None,
    }];
    for (expect, now, notices, told) in [
        ("w1 w3", "w1 w2", &[][..], true),
        ("w1 w3 w4", "w1 w2", &life[..], false),
        ("w1", "w1 w2", &life[..], true),
        ("w1", "w1 w2", &[][..], false),
        ("w1", "w1", &life[..], false),
    ] {
        let end = told_edit(expect, now, &copied, notices);
        assert_eq!(!end.is_empty(), told, "{expect}, {now}");
    }
}

/// Older records make two sides of the store and the file: each line that keeps
/// the text of the store has all its typed words in `copied`.
fn only_typed_words_in_copy(saved: &[Line], now: &[Line], copied: &BTreeSet<String>) -> bool {
    let kept = |((depth, old, field), (depth_now, new, field_now)): (&Line, &Line)| {
        let new = words_in(new);
        let mut typed = words_in(old)
            .into_iter()
            .filter(|w| !new.contains(w))
            .peekable();
        (depth, field) == (depth_now, field_now)
            && typed.peek().is_some()
            && typed.all(|w| copied.contains(&w))
    };
    planted_faults::fault!(
        "holon-file-sync::judge-older-records-make-two-sides",
        saved.len() == now.len()
            && saved
                .iter()
                .zip(now)
                .all(|both| both.0 == both.1 || kept(both)),
        false
    )
}

#[test]
fn a_typed_word_beside_older_records_needs_its_copy() {
    let line = |depth, word: &str| vec![(depth, word.to_string(), None)];
    let copied = BTreeSet::from(["w3".to_string()]);
    for (saved, now, ok) in [
        (line(0, "w3"), line(0, "w2"), true),
        (line(0, "w4"), line(0, "w2"), false),
        (line(1, "w3"), line(0, "w2"), false),
        (line(0, "w3"), Vec::new(), false),
    ] {
        assert_eq!(
            only_typed_words_in_copy(&saved, &now, &copied),
            ok,
            "{saved:?} {now:?}"
        );
    }
}

/// The older last sync has a line that Holon deleted in another form than the
/// file, so the core sees an edit of the file against the deletion.
fn only_older_base_brings_back(
    now: &[(Line, Option<String>)],
    expect: &[(Line, Option<String>)],
    not_in_old_base: &BTreeSet<String>,
) -> bool {
    let mut less = now.to_vec();
    less.retain(|line| expect.contains(line) || !not_in_old_base.contains(&line.0.1));
    now != expect && less == expect
}

/// The records of a start are older or not, and the line of an edit that the
/// file never had comes back too or not.
#[test]
fn a_deleted_line_comes_back_only_by_an_older_last_sync() {
    let page = page_id();
    let rows = |word: &str| {
        let text = format!("#+ID: p1\n#+TITLE: page\n- {word} <<l1>>\n- w3 <<l2>>\n");
        Rows::of_text(&text, &page).unwrap()
    };
    let line = |word: &str| ((0, word.to_string(), None), None);
    let expect = [line("w3")];
    for (older, another) in [(true, false), (true, true), (false, false), (false, true)] {
        let base = rows(if older { "w1" } else { "w4" });
        let newer = super::case::in_another_form(&base, &rows("w4"));
        let mut now = vec![line("w4"), line("w3")];
        if another {
            now.push(line("w9"));
        }
        let good = only_older_base_brings_back(&now, &expect, &newer);
        assert_eq!(good, older && !another, "older {older} another {another}");
    }
}

pub const QUESTION_OUTLIVES_NEWS: &str =
    "a question about a page without a file stays after Holon took its news back";
pub const OLDER_BASE_BRINGS_BACK: &str =
    "a line that Holon deleted comes back: the records lost the write of its text";
