//! What a check of a page without its file excuses, and the rows just outside.

use std::collections::BTreeSet;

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

/// The user is asked about a page without a file for a change that no file
/// has, or because the core cannot tell what is new in an older store.
pub fn has_a_reason_to_ask(store_behind: bool, new_lines: bool, new_heads: bool) -> bool {
    store_behind || new_lines || new_heads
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
fn a_question_needs_news_or_an_older_store() {
    for form in 0..8 {
        let [behind, lines, heads] = [1, 2, 4].map(|bit| form & bit != 0);
        let got = has_a_reason_to_ask(behind, lines, heads);
        assert_eq!(got, form != 0, "{behind} {lines} {heads}");
    }
}
