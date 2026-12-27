//! What a check of a page without its file excuses, and the rows just outside.

use std::collections::BTreeSet;
use std::time::Duration;

use holon_api::EntityUri;

use super::calls::Kind;
use super::case::Action;
use super::case::TAKEN_OUT_THEN_DELETED;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::fault_cases::Extra;
use super::fault_cases::open;
use super::fault_cases::save;
use super::format::read_outline;
use super::page_deleted::LINE_GOES_WITH_FILE;
use super::property::Start;
use super::property::Want;
use super::property::last_count;
use super::property::run_case;
use super::sides::Rows;

/// The words that a person takes out with the file: those that it shows, and
/// those of the last sync under a save that Holon did not read.
pub fn words_that_go(
    shown: BTreeSet<String>,
    synced: impl Iterator<Item = String>,
    unread_save: bool,
) -> BTreeSet<String> {
    let mut words = shown;
    if unread_save {
        words.extend(synced);
    }
    words
}

/// A crash takes back that a job saw the deletion of a page: no record had the
/// removal, and the page is live again.
pub fn sight_is_forgotten(removal_saved: bool, is_back: bool, seen: Option<bool>) -> bool {
    !removal_saved && (is_back || seen == Some(true))
}

/// At a stop only a file that a person deleted may be missing.
pub fn may_be_missing_at_stop(deleted: bool, file: Option<&str>) -> bool {
    deleted && file.is_none()
}

/// A stop beside a file that a person deleted `age` before it: an edit in Holon
/// is in no file only beside the question, or while Holon cannot ask yet. It
/// waits a second for a program that saves by a delete and a create, and a
/// second more for the listing that proves the page gone.
pub fn may_miss_an_edit_at_stop(age: Option<Duration>, asked: bool, file: Option<&str>) -> bool {
    file.is_none() && age.is_some_and(|age| asked || age <= Duration::from_millis(2_001))
}

/// The user is asked about a page without a file for a change that no file
/// has, or because the core cannot tell what is new in an older store.
pub fn has_a_reason_to_ask(
    store_behind: bool,
    new_lines: bool,
    new_order: bool,
    new_heads: bool,
) -> bool {
    let new_order = planted_faults::fault!(
        "holon-file-sync::judge-an-order-that-no-file-showed-is-no-reason-to-ask",
        new_order,
        false
    );
    store_behind || new_lines || new_order || new_heads
}

/// The question about a page without a file, at the moment when it comes.
pub fn question_has_its_cause(
    file_there: bool,
    store_behind: bool,
    store: &Rows,
    synced: &Rows,
) -> bool {
    let (lines, heads) = (store.new_to(synced), store.other_heads(synced.heads()));
    let order = store.other_order(synced);
    !file_there && has_a_reason_to_ask(store_behind, lines, order, heads)
}

/// The words of a text put aside that a kept copy still must have after a
/// person deleted the file that shows `shown`.
pub fn put_aside_and_not_in(
    words: &BTreeSet<String>,
    shown: &BTreeSet<String>,
) -> BTreeSet<String> {
    words.difference(shown).cloned().collect()
}

/// A line that the format cannot write needs no refusal when there is no file
/// to write and the user is asked about it.
pub fn bad_line_needs_no_refusal(file_there: bool, asked: bool) -> bool {
    !file_there && asked
}

pub const NEW_FILE_AT_REMOVED_PATH: &str = "a new file without an id at the path of a page that Holon deleted is a new page, the case ends (NEWFILEATREMOVEDPATH1987)";

/// NEWFILEATREMOVEDPATH1987: the page that the file names, when Holon deleted
/// the page of this world and has the other one.
pub fn new_page_at_removed_path(
    text: &str,
    live: impl Fn(&EntityUri) -> bool,
) -> Option<EntityUri> {
    let own = super::case::page_id();
    let named = EntityUri::block(&read_outline(text).ok()?.page?);
    (named != own && !live(&own) && live(&named)).then_some(named)
}

#[test]
fn a_file_is_of_a_new_page_only_when_the_old_page_is_deleted() {
    let (old, new) = (super::case::page_id(), EntityUri::block("p2"));
    for (file, live, is_new) in [
        ("p2", vec![&new], true),
        ("p2", vec![&old, &new], false),
        ("p2", vec![], false),
        ("p1", vec![&new], false),
    ] {
        let text = format!("#+ID: {file}\n#+TITLE: page\n- w1 <<l1>>\n");
        let got = new_page_at_removed_path(&text, |page| live.contains(&page));
        assert_eq!(got, is_new.then(|| new.clone()), "{file} {live:?}");
    }
}

pub const LOST_RECORD_ASKS: &str = "the user is asked about a page whose file Holon took off before the records went back (LOSTRECORDASKS1987)";

/// LOSTRECORDASKS1987: a slot still has the text that a write of Holon took off
/// the path, and the records of this write are lost.
pub fn lost_record_asks(taken_off: Option<&str>, slots: &[&str], file: Option<&str>) -> bool {
    file.is_none() && taken_off.is_some_and(|text| slots.contains(&text))
}

#[test]
fn a_lost_record_asks_only_while_a_slot_has_the_file() {
    for (taken_off, slots, file, asks) in [
        (Some("a"), vec!["b", "a"], None, true),
        (Some("a"), vec!["b"], None, false),
        (None, vec!["a"], None, false),
        (Some("a"), vec!["a"], Some("a"), false),
    ] {
        let got = lost_record_asks(taken_off, &slots, file);
        assert_eq!(got, asks, "{taken_off:?} {slots:?} {file:?}");
    }
}

fn typed(op: TextOp, at: usize) -> Action {
    Action::Type {
        buffer: 0,
        op,
        at,
        other: 0,
    }
}

/// Holon types a word that only the store has when the person deletes the file,
/// and the world loses it, or not. What the file had goes; that word does not.
#[test]
fn a_word_that_the_deleted_file_did_not_have_is_lost_without_an_actor() {
    let holon = |op, at| Action::Holon { op, at, other: 0 };
    let word_of_holon = holon(HolonOp::Edit, 0);
    let edit = [typed(TextOp::Edit, 1), save(0)];
    // The file still shows a line that Holon deleted.
    let shown = vec![
        open(0),
        word_of_holon.clone(),
        holon(HolonOp::Delete, 1),
        Action::RunUntil(Kind::Change),
    ];
    // Holon read the first save of the program, not the second one.
    let unread = [
        vec![open(0)],
        edit.to_vec(),
        vec![Action::RunUntil(Kind::View)],
        edit.to_vec(),
        vec![word_of_holon],
    ]
    .concat();
    for (limit, word, before, page_goes) in [
        (LINE_GOES_WITH_FILE, "w4", shown, None),
        (
            TAKEN_OUT_THEN_DELETED,
            "w6",
            unread,
            Some(Action::DeletePage),
        ),
    ] {
        for (org, lost) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut steps = before.clone();
            steps.extend(lost.then_some(Action::Extra(Extra::TextLost { at: 0 })));
            steps.extend(page_goes.clone());
            steps.extend([Action::DeleteFile, Action::Rest]);
            let end = run_case(org, Start::Both, false, &steps, Want::Nothing, true);
            let end = end.map(|_| ());
            assert!(last_count(limit) > 0, "{limit}, org {org}: {end:?}");
            match lost {
                true => {
                    let red = end.expect_err(limit);
                    let told = format!("O1: {word} (Holon) is lost");
                    assert!(red.contains(&told), "{limit}, {red}");
                }
                false => assert_eq!(end, Ok(()), "{limit}, org {org}"),
            }
        }
    }
}

#[test]
fn a_text_put_aside_goes_only_with_the_file_that_shows_it() {
    let words = |words: &[&str]| BTreeSet::from_iter(words.iter().map(|w| w.to_string()));
    for (shown, stays) in [
        (words(&["w4", "w5"]), words(&[])),
        (words(&["w4"]), words(&["w5"])),
        (words(&["w1"]), words(&["w4", "w5"])),
    ] {
        assert_eq!(put_aside_and_not_in(&words(&["w4", "w5"]), &shown), stays);
    }
}

#[test]
fn a_bad_line_needs_no_refusal_only_when_the_user_is_asked_about_a_missing_file() {
    for (there, asked, not_needed) in [
        (false, true, true),
        (false, false, false),
        (true, true, false),
        (true, false, false),
    ] {
        let got = bad_line_needs_no_refusal(there, asked);
        assert_eq!(got, not_needed, "{there} {asked}");
    }
}

#[test]
fn synced_words_go_with_the_file_only_under_an_unread_save() {
    let words = |words: &[&str]| BTreeSet::from_iter(words.iter().map(|w| w.to_string()));
    for (unread, gone) in [(false, words(&["w4"])), (true, words(&["w1", "w4"]))] {
        let synced = ["w1".to_string()].into_iter();
        assert_eq!(words_that_go(words(&["w4"]), synced, unread), gone);
    }
}

#[test]
fn a_crash_forgets_a_sight_only_without_a_saved_removal_and_of_a_live_page() {
    for (saved, back, seen, forgotten) in [
        (false, true, None, true),
        (false, true, Some(false), true),
        (false, true, Some(true), true),
        (false, false, Some(true), true),
        (false, false, None, false),
        (false, false, Some(false), false),
        (true, true, Some(true), false),
        (true, true, None, false),
        (true, false, Some(true), false),
    ] {
        let got = sight_is_forgotten(saved, back, seen);
        assert_eq!(got, forgotten, "{saved} {back} {seen:?}");
    }
}

#[test]
fn a_stop_misses_only_a_file_that_a_person_deleted() {
    for (deleted, file, may) in [
        (true, None, true),
        (true, Some("- w1\n"), false),
        (false, None, false),
        (false, Some("- w1\n"), false),
    ] {
        assert_eq!(
            may_be_missing_at_stop(deleted, file),
            may,
            "{deleted} {file:?}"
        );
    }
}

#[test]
fn a_stop_misses_an_edit_only_beside_the_question_or_before_it_can_come() {
    let ms = |ms| Some(Duration::from_millis(ms));
    for (age, asked, file, may) in [
        (ms(0), false, None, true),
        (ms(2_001), false, None, true),
        (ms(2_002), false, None, false),
        (ms(2_002), true, None, true),
        (ms(0), true, Some("- w1\n"), false),
        (None, true, None, false),
        (None, false, None, false),
    ] {
        assert_eq!(
            may_miss_an_edit_at_stop(age, asked, file),
            may,
            "{age:?} {asked} {file:?}"
        );
    }
}

#[test]
fn a_question_that_comes_needs_news_and_a_missing_file() {
    let page = super::case::page_id();
    let rows = |text| {
        Rows::of_text(
            &format!("#+ID: p1\n#+TITLE: page\n- {text} <<l1>>\n"),
            &page,
        )
    };
    let [synced, edited] = ["w1", "w2"].map(|text| rows(text).unwrap());
    let two = |ids: [&str; 2]| {
        let lines = ids.map(|id| format!("- w1 <<{id}>>\n")).concat();
        Rows::of_text(&format!("#+ID: p1\n#+TITLE: page\n{lines}"), &page).unwrap()
    };
    let [ab, ba] = [["l1", "l2"], ["l2", "l1"]].map(two);
    for (there, store, caused) in [(false, &ba, true), (false, &ab, false), (true, &ba, false)] {
        let got = question_has_its_cause(there, false, store, &ab);
        assert_eq!(got, caused, "{there} {store:?}");
    }
    for (there, behind, store, caused) in [
        (false, false, &edited, true),
        (false, true, &synced, true),
        (false, false, &synced, false),
        (true, false, &edited, false),
        (true, true, &edited, false),
    ] {
        let got = question_has_its_cause(there, behind, store, &synced);
        assert_eq!(got, caused, "{there} {behind} {store:?}");
    }
}

#[test]
fn a_question_needs_news_or_an_older_store() {
    for form in 0..16 {
        let [behind, lines, order, heads] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let got = has_a_reason_to_ask(behind, lines, order, heads);
        assert_eq!(got, form != 0, "{behind} {lines} {order} {heads}");
    }
}
