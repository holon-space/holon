//! The facts that let a word go for good, each with the ends just outside.

use std::collections::BTreeSet;

use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::types::TextHash;

use super::case::page_id;
use super::format::read_outline;
use super::oracle::words_in;
use super::overs::OverSlot;
use super::page_deleted::BACK_UNSEEN;
use super::page_deleted::SIGHT_LOST;

/// A person deletes the file: the words that only the file had.
pub fn only_in_file(file: &str, store: &BTreeSet<String>) -> Vec<String> {
    words_in(file).difference(store).cloned().collect()
}

/// The page goes with its file: the words that the file showed, and the hidden
/// values, which no file can show.
pub fn goes_with_file(store: BTreeSet<String>, file: &str, hidden: &str) -> BTreeSet<String> {
    let shown = words_in(file);
    let mut words = store;
    words.retain(|w| shown.contains(w));
    words.extend(words_in(hidden));
    words
}

/// The page is gone after a person deleted its file, and Holon did not bring it
/// back after the core saw its deletion.
pub fn went_with_deleted_file(live: bool, back_seen: Option<bool>) -> bool {
    !live && back_seen != Some(true)
}

/// The page is gone after a person deleted its file and then brought it back in
/// Holon. Right only when no view showed the deletion to the core (`seen`)
/// before the return, or when a crash took that view (`lost`). The count.
pub fn goes_after_its_return(seen: bool, lost: bool) -> Result<&'static str, String> {
    if seen {
        return Err(
            "a view showed the deletion of the page, it was brought back, and it is gone".into(),
        );
    }
    Ok(if lost { SIGHT_LOST } else { BACK_UNSEEN })
}

/// The kept copy has a text that the start had read before the page came back.
pub fn start_decided(read: &BTreeSet<TextHash>, copy: Option<&str>) -> bool {
    copy.is_some_and(|text| read.contains(&TextHash::of(text)))
}

pub const MADE_AGAIN_AT_A_START: &str =
    "O4 excused: a person deleted the file beside a write of Holon, and a start makes it again";

/// The note that the file of the page is there again. `beside_write`: a person
/// deleted it while a write of Holon was open, and it stands. `in_slot`: this
/// write had put the old file into its slot, so no note is owed.
pub fn made_again_at_a_start(
    n: &Notice,
    beside_write: bool,
    in_slot: bool,
    restarted: bool,
) -> bool {
    let needless = planted_faults::fault!(
        "holon-file-sync::judge-a-note-beside-the-old-file-in-a-slot-is-permitted",
        in_slot,
        false
    );
    n.what == What::PutBack
        && n.about == About::Line(page_id())
        && beside_write
        && !needless
        && restarted
}

#[test]
fn only_a_start_after_a_deletion_beside_a_write_makes_the_file_again() {
    let note = |what, about| Notice {
        about,
        what,
        question: None,
    };
    let put_back = || note(What::PutBack, About::Line(page_id()));
    assert!(made_again_at_a_start(&put_back(), true, false, true));
    assert!(!made_again_at_a_start(&put_back(), true, true, true));
    assert!(!made_again_at_a_start(&put_back(), false, false, true));
    assert!(!made_again_at_a_start(&put_back(), true, false, false));
    let line = About::Line(holon_api::EntityUri::block("l1"));
    assert!(!made_again_at_a_start(
        &note(What::PutBack, line),
        true,
        false,
        true
    ));
    let life = What::Overruled(holon_file_sync::record::Overruled::Life);
    assert!(!made_again_at_a_start(
        &note(life, About::Line(page_id())),
        true,
        false,
        true
    ));
}

pub const COPY_AT_A_START: &str =
    "a start keeps the text that a program saved, and Holon had replaced a word of it";

/// After a start the record can be older than what Holon knew. A program saved
/// `copy` since the last rest, and the page lacks a word of it, or shows
/// another text at a line of it.
pub fn copy_at_a_start<'t>(
    restarted: bool,
    mut saves: impl Iterator<Item = &'t str>,
    copy: Option<&str>,
    page: &str,
) -> bool {
    copy.is_some_and(|copy| {
        let went = !words_in(copy).is_subset(&words_in(page))
            || planted_faults::fault!(
                "holon-file-sync::judge-a-word-at-another-line-is-no-word-that-went",
                another_text_at_a_line(copy, page),
                false
            );
        restarted && saves.any(|save| save == copy) && went
    })
}

fn another_text_at_a_line(copy: &str, page: &str) -> bool {
    let (Ok(copy), Ok(page)) = (read_outline(copy), read_outline(page)) else {
        return false;
    };
    copy.lines
        .iter()
        .filter(|line| line.id.is_some())
        .any(|line| (page.lines.iter()).any(|now| now.id == line.id && now.text != line.text))
}

/// Holon brings a line with these words back: the ones that an old buffer saved
/// over since the last base.
pub fn saved_over_since(
    over: &BTreeSet<String>,
    words: &BTreeSet<String>,
    bases: [u64; 2],
) -> Vec<String> {
    if bases[0] != bases[1] {
        return Vec::new();
    }
    over.intersection(words).cloned().collect()
}

/// The typed text over a line that Holon brought back stands: the old words.
pub fn typed_over_stands(over: &OverSlot, now: &str) -> Option<Vec<String>> {
    let gone = words_in(&over.old);
    (now == over.typed || over.arrived)
        .then(|| gone.difference(&words_in(&over.typed)).cloned().collect())
}

/// A line that a take-in deleted again is on neither side.
pub fn deleted_again(live: bool, in_file: bool) -> bool {
    !live && !in_file
}

#[cfg(test)]
mod tests {
    use holon_file_sync::notice::About;
    use holon_file_sync::notice::Choice;
    use holon_file_sync::notice::Notice;
    use holon_file_sync::notice::Versions;
    use holon_file_sync::notice::What;
    use holon_file_sync::types::Reason;

    use super::super::case::FILE;
    use super::super::case::page_id;
    use super::super::disk::SimDisk;
    use super::super::last_save::store_of_lines;
    use super::super::notices::cut_off;
    use super::super::notices::words_given_up;
    use super::super::oracle::Ledger;
    use super::super::oracle::Saver;
    use super::super::oracle::Side;
    use super::super::oracle::Why;
    use super::*;

    type End = (SimDisk, Vec<Notice>);

    /// Form 0 has all the facts of the excuse, each other form lacks one.
    type Row = (&'static str, usize, fn(&mut Ledger, &str, usize) -> End);

    fn set(word: &str, has: bool) -> BTreeSet<String> {
        has.then(|| word.to_string()).into_iter().collect()
    }

    fn quiet() -> End {
        (SimDisk::default(), Vec::new())
    }

    const ROWS: &[Row] = &[
        (
            "W1 a crash: no store, no file, no slot has it",
            4,
            |ledger, word, form| {
                let mut disk = SimDisk::default();
                if form > 1 {
                    let at = if form == 2 { FILE } else { ".holon/slots/s1" };
                    disk.create(at, &format!("- {word}\n"));
                }
                let none = BTreeSet::new();
                ledger.crash(&set(word, form == 1), &disk, false, &none, &none);
                quiet()
            },
        ),
        (
            "W1 brought back, and only its deletion was saved",
            6,
            |ledger, word, form| {
                if form != 1 {
                    ledger.holon_deleted([word.to_string()]);
                    ledger.back(&set(word, true), false, &BTreeSet::new(), &BTreeSet::new());
                }
                let mut disk = SimDisk::default();
                disk.create(FILE, &format!("- {word}\n"));
                let unchanged = set(word, form != 2);
                let saved = set(word, form == 3);
                let deleted = set(word, form != 4);
                ledger.crash(&saved, &disk, form == 5, &unchanged, &deleted);
                quiet()
            },
        ),
        (
            "W27 the page came back before a view, and goes with its file",
            2,
            |ledger, word, form| {
                if goes_after_its_return(form == 1, false).is_ok() {
                    ledger.excuse(set(word, true), Why::Removed);
                }
                quiet()
            },
        ),
        (
            "W30 the person takes the file, and the question showed the store",
            3,
            |ledger, word, form| {
                let page = format!("- {word}\n");
                let shown = if form == 1 { "- w2\n" } else { &page };
                let saw = Versions {
                    file: None,
                    page: (form != 2).then(|| TextHash::of(shown)),
                };
                let gone = words_given_up(Choice::AcceptRemoval, saw, "", Some(&page));
                ledger.excuse(gone, Why::Removed);
                quiet()
            },
        ),
        (
            "W30 cut off a save, and no read had it",
            3,
            |ledger, word, form| {
                let page = if form == 1 { word } else { "" };
                ledger.excuse(cut_off(word, page, &set(word, form == 2)), Why::Removed);
                quiet()
            },
        ),
        (
            "W10 an old buffer saved over a line that comes back",
            3,
            |ledger, word, form| {
                let bases = [1, 1 + u64::from(form == 1)];
                let gone = saved_over_since(&set(word, form != 2), &set(word, true), bases);
                ledger.excuse(gone, Why::OldBuffer);
                quiet()
            },
        ),
        ("W18 typed over in Holon", 2, |ledger, word, form| {
            ledger.holon_typed_over(set(word, form == 0));
            quiet()
        }),
        ("W18 deleted in Holon", 2, |ledger, word, form| {
            ledger.holon_deleted(set(word, form == 0));
            quiet()
        }),
        (
            "W19 W22 typed over by a program that read it",
            4,
            |ledger, word, form| {
                let text = |has: bool| if has { word } else { "" };
                ledger.typed_over(text(form != 1), text(form != 2), text(form == 3));
                quiet()
            },
        ),
        (
            "W23 deleted with the file that alone had it",
            3,
            |ledger, word, form| {
                let file = if form == 1 { "" } else { word };
                ledger.excuse(only_in_file(file, &set(word, form == 2)), Why::Removed);
                quiet()
            },
        ),
        (
            "W25 the page goes with the file that shows it",
            2,
            |ledger, word, form| {
                let file = if form == 1 { "" } else { word };
                ledger.excuse(goes_with_file(set(word, true), file, ""), Why::Removed);
                quiet()
            },
        ),
        (
            "W26 a program that read it takes it out",
            3,
            |ledger, word, form| {
                let held = if form == 1 { "" } else { word };
                let saved = if form == 2 { word } else { "" };
                ledger.save_begins();
                ledger.editor_saves(word, "", held, saved, &BTreeSet::new(), &Saver::nobody());
                ledger.by = 0;
                quiet()
            },
        ),
        (
            "W28 the text typed over it arrived",
            2,
            |ledger, word, form| {
                let over = OverSlot {
                    old: word.into(),
                    typed: "w2".into(),
                    back: true,
                    arrived: false,
                };
                let now = if form == 0 { "w2" } else { "w3" };
                let gone = typed_over_stands(&over, now);
                ledger.excuse(gone.into_iter().flatten(), Why::Removed);
                quiet()
            },
        ),
        (
            "W29 the page went with the deleted file",
            3,
            |ledger, word, form| {
                if went_with_deleted_file(form == 1, (form == 2).then_some(true)) {
                    ledger.excuse(set(word, true), Why::Removed);
                }
                quiet()
            },
        ),
        (
            "W32 a take-in deletes the line again",
            3,
            |ledger, word, form| {
                if deleted_again(form == 1, form == 2) {
                    ledger.excuse(set(word, true), Why::Removed);
                }
                quiet()
            },
        ),
        (
            "W33 in a slot whose look hangs, and a notice says so",
            4,
            |_, word, form| {
                let mut disk = SimDisk::default();
                let slot = ".holon/slots/s1";
                disk.create(slot, if form == 1 { "- w2\n" } else { word });
                if form != 2 {
                    disk.hung_looks.insert(slot.into());
                }
                let cannot = Notice {
                    about: About::Vault,
                    what: What::CannotRead(Reason("LookSlot hangs".into())),
                    question: None,
                };
                (disk, (form != 3).then_some(cannot).into_iter().collect())
            },
        ),
    ];

    /// Example: each row lacks one fact of the first one.
    #[test]
    fn a_start_keeps_only_a_saved_text_with_a_word_that_went() {
        let copy = Some("- w1\n- w2\n");
        for (restarted, save, copy, page, allowed) in [
            (true, "- w1\n- w2\n", copy, "- w3\n- w2\n", true),
            (false, "- w1\n- w2\n", copy, "- w3\n- w2\n", false),
            (true, "- w1\n", copy, "- w3\n- w2\n", false),
            (true, "- w1\n- w2\n", copy, "- w2\n- w1\n", false),
            (true, "- w1\n- w2\n", None, "- w3\n", false),
            (
                true,
                "- w1 <<l1>>\n",
                Some("- w1 <<l1>>\n"),
                "- w3 <<l1>>\n- w1\n",
                true,
            ),
            (
                true,
                "- w1 <<l1>>\n",
                Some("- w1 <<l1>>\n"),
                "- w1 <<l1>>\n- w1\n",
                false,
            ),
        ] {
            let is = copy_at_a_start(restarted, [save].into_iter(), copy, page);
            assert_eq!(is, allowed, "{restarted} {save:?} {copy:?} {page:?}");
        }
    }

    /// N30, example: the three forms are the whole input space. A start read
    /// the text of the copy, it read another one, or there is no copy.
    #[test]
    fn a_copy_stands_after_the_return_only_with_a_text_that_the_start_read() {
        let read = BTreeSet::from([TextHash::of("- w1\n")]);
        for (copy, stands) in [
            (Some("- w1\n"), true),
            (Some("- w2\n"), false),
            (None, false),
        ] {
            assert_eq!(start_decided(&read, copy), stands, "{copy:?}");
        }
        assert!(!start_decided(&BTreeSet::new(), Some("- w1\n")));
    }

    /// Example, not a PBT: the forms of a row are its whole input space, and
    /// the end is made by hand, so no run of the core can hide a wide excuse.
    #[test]
    fn each_excuse_for_a_lost_word_needs_its_fact() {
        for (name, forms, act) in ROWS {
            for form in 0..*forms {
                let mut ledger = Ledger::default();
                let word = ledger.type_word(Side::Holon, false);
                let stands = ledger.type_word(Side::Editor, false);
                ledger.entered([&word, &stands]);
                let (disk, notices) = act(&mut ledger, &word, form);
                let store = store_of_lines("page", &[stands.as_str()]);
                let file = format!("#+ID: p1\n#+TITLE: page\n- {stands} <<l1>>\n");
                let none = BTreeSet::new();
                let end =
                    ledger.check_no_loss(&store, &page_id(), Some(&file), &disk, &notices, &none);
                match end {
                    Ok(_) => assert_eq!(form, 0, "{name}: the word is lost, and nobody says so"),
                    Err(red) => {
                        let lost = red.starts_with(&format!("O1: {word} "));
                        assert!(form != 0 && lost, "{name}, form {form}: {red}");
                    }
                }
            }
        }
    }
}
