//! Each rule of the judge goes red for its own fault and for no other one, and
//! each exemption is no wider than its ruling.

use holon_file_sync::decide::Asked;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Choice;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::Question;
use holon_file_sync::notice::Versions;
use holon_file_sync::notice::What;
use holon_file_sync::record::Cause;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::WhyNoFile;

use super::judge::Same;
use super::judge::has_a_reason;
use super::*;

fn line(id: &str) -> About {
    About::Line(EntityUri::block(id))
}

fn page(id: &str) -> About {
    About::Page(EntityUri::block(id))
}

fn notice(about: About, what: What) -> Notice {
    Notice {
        about,
        what,
        question: None,
    }
}

fn sound() -> (Seen, Ledger) {
    let files = Files::new(false, &[0]);
    (files.seen(), files.ledger)
}

fn rules(seen: &Seen, ledger: &Ledger) -> Vec<u8> {
    let broken = judge(seen, ledger, &mut Excused::new());
    let mut rules: Vec<u8> = broken.iter().map(|(rule, _)| *rule).collect();
    rules.dedup();
    rules
}

/// The text of this line of page p1 in the store and in the file.
fn both_sides(seen: &mut Seen, at: usize, text: &str) {
    seen.store.get_mut("p1").unwrap()[at].text = text.into();
    let file = seen.files.get_mut("a.outline").unwrap();
    let (_, lines) = file.page.as_mut().unwrap();
    file.text = file.text.replace(&lines[at].text, text);
    lines[at].text = text.into();
}

fn removed(ledger: &mut Ledger, side: Side, line: &str) {
    let old = view_of(&Files::new(false, &[0]).store.mem);
    let mut new = old.clone();
    let lines = new.get_mut("p1").unwrap();
    lines.retain(|l| l.id.as_deref() != Some(line));
    ledger.did(side, &old, &new);
}

#[test]
fn a_vault_at_rest_breaks_no_rule() {
    let (seen, ledger) = sound();
    assert_eq!(judge(&seen, &ledger, &mut Excused::new()), []);
}

#[test]
fn rule_1_a_typed_word_is_lost() {
    let (mut seen, ledger) = sound();
    both_sides(&mut seen, 1, "");
    assert_eq!(rules(&seen, &ledger), [1]);
    let at = path("a.kept-1.outline");
    seen.kept.insert(at.as_str().into(), "- w2".into());
    assert_eq!(rules(&seen, &ledger), [1], "nobody is told about the copy");
}

#[test]
fn rule_2_a_page_has_two_files() {
    let (mut seen, mut ledger) = sound();
    let copy = seen.files["a.outline"].clone();
    seen.files.insert("c.outline".into(), copy);
    assert_eq!(rules(&seen, &ledger), [2]);
    ledger.copies.insert("c.outline".into());
    let refused = |home: &str| {
        let home = path(home);
        let cause = Cause::SecondFile { home };
        notice(About::File(path("c.outline")), What::Refused(cause))
    };
    seen.notices = vec![refused("b.outline")];
    assert_eq!(rules(&seen, &ledger), [2], "the wrong home");
    seen.notices = vec![refused("a.outline")];
    assert_eq!(rules(&seen, &ledger), [0; 0]);
    seen.files.remove("a.outline");
    assert_eq!(rules(&seen, &ledger), [2], "no file at all");
}

#[test]
fn rule_3_the_file_lacks_a_line() {
    let (mut seen, ledger) = sound();
    let file = seen.files.get_mut("a.outline").unwrap();
    file.page.as_mut().unwrap().1.remove(1);
    assert_eq!(rules(&seen, &ledger), [3]);
}

/// Assures that a page and a file that are wrong in the same way are seen.
#[test]
fn rule_3_both_sides_have_another_order_than_the_person() {
    let shift = Shift {
        at: 2,
        count: 1,
        to: 0,
    };
    for (outside, holon) in [(true, false), (false, true), (true, true)] {
        let mut files = Files::new(false, &[0]);
        let mut seen = files.seen();
        if outside {
            files.shift_in("a.outline", shift).unwrap();
        }
        if holon {
            files.shift_holon("p1", shift).unwrap();
        }
        files.ledger.at_rest();
        let broken = judge(&seen, &files.ledger, &mut Excused::new());
        let known = |(rule, why): &(u8, String)| *rule == 3 && why.starts_with(judge::ORDER);
        assert_eq!(broken.len(), usize::from(outside != holon), "{broken:?}");
        assert!(broken.iter().all(known), "{broken:?}");
        let lines = &mut seen
            .files
            .get_mut("a.outline")
            .unwrap()
            .page
            .as_mut()
            .unwrap()
            .1;
        lines.rotate_right(1);
        seen.store.insert("p1".into(), lines.clone());
        assert_eq!(rules(&seen, &files.ledger), [0; 0], "as the person left it");
    }
}

#[test]
fn neighbours_go_up_and_down_under_their_parent() {
    let end = |at, count, to| shifted(&[0, 1, 0, 0, 0], Shift { at, count, to }).map(|s| s.new);
    assert_eq!(end(3, 2, 0), Some(vec![3, 4, 0, 2]));
    assert_eq!(end(0, 3, 1), Some(vec![4, 0, 2, 3]));
    assert_eq!(end(2, 1, 3), Some(vec![0, 3, 4, 2]));
    assert_eq!(end(0, 2, 0), Some(vec![3, 0, 2, 4]), "never the old order");
    assert_eq!(
        end(1, 1, 1),
        Some(vec![0, 3, 2, 4]),
        "line 1 is an only child"
    );
    let only = shifted(
        &[0, 1],
        Shift {
            at: 0,
            count: 1,
            to: 0,
        },
    );
    assert!(only.is_none());
}

#[test]
fn rule_4_a_line_stands_two_times() {
    let (mut seen, mut ledger) = sound();
    both_sides(&mut seen, 2, "w3 w1");
    assert_eq!(rules(&seen, &ledger), [4]);
    ledger.tokens.get_mut("w1").unwrap().at.insert("p2".into());
    assert_eq!(rules(&seen, &ledger), [0; 0], "a person copied it");
}

#[test]
fn rule_5_a_hidden_value_or_an_id_goes() {
    let (mut seen, ledger) = sound();
    let value = seen.hidden.remove("l1").unwrap();
    assert_eq!(rules(&seen, &ledger), [5]);
    seen.hidden.insert("l1".into(), value);
    seen.store.get_mut("p1").unwrap()[1].id = Some("new".into());
    let file = seen.files.get_mut("a.outline").unwrap();
    file.page.as_mut().unwrap().1[1].id = Some("new".into());
    assert_eq!(rules(&seen, &ledger), [5]);
}

#[test]
fn rule_6_a_deleted_line_comes_back() {
    let (mut seen, mut ledger) = sound();
    removed(&mut ledger, Side::Outside, "l3");
    ledger.at_rest();
    assert_eq!(rules(&seen, &ledger), [3, 6]);
    seen.notices = vec![notice(line("l3"), What::PutBack)];
    assert_eq!(
        rules(&seen, &ledger),
        [3, 7],
        "told, but only one side acted"
    );
}

/// Assures that the notice about a page that is back is seen, and that one
/// about another page does not count.
#[test]
fn rule_6_a_deleted_page_comes_back_with_a_notice() {
    let (seen, first) = sound();
    for (told, end) in [("p1", vec![]), ("p2", vec![6, 7])] {
        let (mut seen, mut ledger) = (seen.clone(), first.clone());
        let mut new = seen.store.clone();
        new.remove("p1");
        ledger.did(Side::Holon, &seen.store, &new);
        let mut edited = seen.store.clone();
        edited.get_mut("p1").unwrap()[0].text = "w1 w2".into();
        ledger.did(Side::Outside, &seen.store, &edited);
        ledger.at_rest();
        seen.notices = vec![notice(line(told), What::Overruled(Overruled::Life))];
        assert_eq!(rules(&seen, &ledger), end);
    }
}

#[test]
fn rule_7_a_notice_without_a_reason() {
    let (mut seen, mut ledger) = sound();
    seen.notices = vec![notice(line("l3"), What::PutBack)];
    assert_eq!(rules(&seen, &ledger), [7]);
    let old = seen.store.clone();
    let mut new = old.clone();
    new.get_mut("p1").unwrap()[2].text = "w3 w1".into();
    ledger.did(Side::Holon, &old, &new);
    removed(&mut ledger, Side::Outside, "l3");
    ledger.at_rest();
    assert_eq!(rules(&seen, &ledger), [0; 0], "one side edits, one deletes");
}

#[test]
fn rule_8_two_orders_end_differently() {
    let (a, _) = sound();
    let same = |b: &Seen| judge::same_end(&a, b);
    assert_eq!(same(&a), Ok(Same::All));
    let mut b = a.clone();
    b.store.get_mut("p1").unwrap().swap(0, 2);
    assert!(matches!(same(&b), Ok(Same::But(why)) if why.starts_with("(a)")));
    let mut b = a.clone();
    let line_3 = b.store.get_mut("p1").unwrap().remove(2);
    b.store.get_mut("p2").unwrap().push(line_3.clone());
    assert!(same(&b).is_err(), "it stands once, on another page");
    b.store.get_mut("p1").unwrap().push(line_3.clone());
    assert!(same(&b).is_err(), "a copy that nobody has a reason for");
    let mut may = a.clone();
    may.may_double.insert("w3".into());
    assert!(judge::same_end(&may, &b).is_err(), "no reason in its order");
    assert!(judge::same_end(&b, &may).is_err(), "no reason in its order");
    b.may_double.insert("w3".into());
    for (x, y) in [(&a, &b), (&b, &a)] {
        assert!(matches!(judge::same_end(x, y), Ok(Same::But(why)) if why.starts_with("(c)")));
    }
    b.store.get_mut("p2").unwrap().push(line_3);
    assert!(same(&b).is_err(), "two more copies");
    b.notices = vec![notice(line("l3"), What::PutBack)];
    assert_eq!(same(&b), Ok(Same::Words), "only the words count");
    both_sides(&mut b, 1, "");
    assert!(judge::same_end(&a, &b).is_err(), "a word is lost");
}

#[test]
fn rule_9_the_jobs_do_not_end() {
    let (mut seen, ledger) = sound();
    seen.jobs = judge::MOST_JOBS;
    assert_eq!(rules(&seen, &ledger), [0; 0]);
    seen.jobs += 1;
    assert_eq!(rules(&seen, &ledger), [9]);
}

#[test]
fn a_page_without_a_file_is_excused_only_while_its_notice_stands() {
    let (mut seen, mut ledger) = sound();
    seen.files.remove("a.outline");
    assert_eq!(rules(&seen, &ledger), [2]);
    let told = |of| vec![notice(page(of), What::NoFile(WhyNoFile::GoneWithNews))];
    seen.notices = told("p1");
    assert_eq!(
        rules(&seen, &ledger),
        [2, 7],
        "no person took the file away"
    );
    ledger.taken.insert("p1".into());
    assert!(!rules(&seen, &ledger).contains(&2));
    seen.notices = told("p2");
    assert!(rules(&seen, &ledger).contains(&2), "about another page");
    seen.notices = vec![];
    assert_eq!(rules(&seen, &ledger), [2]);
}

#[test]
fn one_of_two_lines_that_went_takes_an_id_but_no_word() {
    for form in 0..4 {
        let [copied, one_went] = [1, 2].map(|bit| form & bit != 0);
        let (_, mut ledger) = sound();
        for name in ["l1", "w1"] {
            let token = ledger.tokens.get_mut(name).unwrap();
            (token.copied, token.one_went) = (copied, one_went);
        }
        assert_eq!(judge::one_of_two_went("l1", &ledger), form == 3);
        assert!(!judge::one_of_two_went("w1", &ledger));
    }
}

#[test]
fn only_a_line_that_was_moved_and_deleted_can_stand_untold() {
    for (moves, deletes) in [(true, true), (true, false), (false, true)] {
        let (seen, mut ledger) = sound();
        if moves {
            let mut new = seen.store.clone();
            let line = new.get_mut("p1").unwrap().remove(2);
            new.get_mut("p2").unwrap().push(line);
            ledger.did(Side::Holon, &seen.store, &new);
        }
        if deletes {
            removed(&mut ledger, Side::Outside, "l3");
        }
        ledger.at_rest();
        let excused = judge::moved_while_deleted(Some("l3"), &ledger);
        assert_eq!(excused, moves && deletes);
        assert!(!judge::moved_while_deleted(Some("l1"), &ledger));
        assert!(!judge::moved_while_deleted(None, &ledger));
    }
}

/// Assures that the places where the persons want a word follow a cut and
/// paste, a copy, and a side that did not see the other one yet.
#[test]
fn the_ledger_knows_where_a_word_is_wanted() {
    let (seen, first) = sound();
    let start = &seen.store;
    let mut moved = start.clone();
    let line = moved.get_mut("p1").unwrap().remove(2);
    moved.get_mut("p2").unwrap().push(line.clone());
    let mut both = start.clone();
    both.get_mut("p2").unwrap().push(line.clone());
    let at = |ledger: &Ledger| Vec::from_iter(ledger.tokens["w3"].at.clone());

    let mut ledger = first.clone();
    ledger.did(Side::Outside, start, &both);
    ledger.did(Side::Outside, &both, &moved);
    assert_eq!(at(&ledger), ["p2"], "pasted, then cut");
    removed(&mut ledger, Side::Holon, "l3");
    assert_eq!(at(&ledger), [""; 0], "Holon deletes it at its old place");

    let mut ledger = first.clone();
    ledger.second_made(&[line]);
    ledger.did(Side::Outside, start, &both);
    removed(&mut ledger, Side::Outside, "l3");
    removed(&mut ledger, Side::Holon, "l3");
    assert_eq!(
        at(&ledger),
        ["p2"],
        "the copy stays, however often the first goes"
    );
}

/// The sound vault with what Holon knows of its files.
fn known() -> (Seen, Ledger) {
    let (mut seen, ledger) = sound();
    for (path, file) in &seen.files {
        let page = file.page.as_ref().unwrap().0.clone().unwrap();
        seen.known.insert(path.clone(), file.text.clone());
        seen.known_of_page.insert(page, file.text.clone());
    }
    (seen, ledger)
}

fn cannot_read(file: &str) -> Notice {
    let why = Reason("no permission".into());
    notice(About::File(path(file)), What::CannotRead(why))
}

fn lines_of<'s>(seen: &'s mut Seen, file: &str) -> &'s mut Vec<Line> {
    &mut seen.files.get_mut(file).unwrap().page.as_mut().unwrap().1
}

#[test]
fn an_emptied_file_is_excused_only_while_holon_asks_the_person_who_did_it() {
    for (by_a_person, told, asks) in [
        (true, true, true),
        (true, true, false),
        (true, false, false),
        (false, true, true),
    ] {
        let (mut seen, mut ledger) = known();
        if by_a_person {
            let mut new = seen.store.clone();
            new.insert("p1".into(), Vec::new());
            ledger.did(Side::Outside, &seen.store, &new);
        }
        lines_of(&mut seen, "a.outline").clear();
        let question = Question {
            asked: Asked::File(path("a.outline")),
            choices: vec![Choice::AcceptRemoval],
            saw: Versions {
                file: None,
                page: None,
            },
        };
        let refused = Notice {
            question: asks.then_some(question),
            ..notice(
                About::File(path("a.outline")),
                What::Refused(Cause::Emptied),
            )
        };
        seen.notices = Vec::from_iter(told.then_some(refused));
        let end = match (by_a_person, told, asks) {
            (true, true, true) => vec![],
            (true, false, _) => vec![3, 6],
            _ => vec![3, 7],
        };
        assert_eq!(rules(&seen, &ledger), end, "{by_a_person} {told} {asks}");
    }
}

/// A person cuts l3 out of the file of p1, and Holon read that.
fn cut_and_read() -> (Seen, Ledger, Line) {
    let (mut seen, mut ledger) = known();
    let old = seen.store.clone();
    let line = seen.store.get_mut("p1").unwrap().remove(2);
    lines_of(&mut seen, "a.outline").remove(2);
    seen.files.get_mut("a.outline").unwrap().text = "- w1\n  - w2\n".into();
    let mut new = seen.store.clone();
    new.get_mut("p2").unwrap().push(line.clone());
    ledger.did(Side::Outside, &old, &new);
    ledger.at_rest();
    (seen, ledger, line)
}

#[test]
fn a_line_is_excused_only_where_a_person_can_find_it_and_is_told() {
    for (stands, told, knew, end) in [
        (true, true, false, vec![]),
        (true, false, false, vec![5]),
        (true, true, true, vec![5]),
        (false, true, false, vec![1, 5]),
    ] {
        let (mut seen, mut ledger, line) = cut_and_read();
        ledger.unreadable.insert("b.outline".into());
        if stands {
            seen.files.get_mut("b.outline").unwrap().text += "- w3\n";
            lines_of(&mut seen, "b.outline").push(line);
        }
        if knew {
            // The text of the file of p1 has the line l3.
            let text = sound().0.files["a.outline"].text.clone();
            seen.known_of_page.insert("p2".into(), text);
        }
        seen.notices = Vec::from_iter(told.then(|| cannot_read("b.outline")));
        assert_eq!(rules(&seen, &ledger), end, "{stands} {told} {knew}");
    }
}

#[test]
fn a_file_shows_a_page_that_went_only_unread_told_and_deleted_by_a_person() {
    for (deleted, unreadable, told, end) in [
        (true, true, true, vec![]),
        (true, true, false, vec![6]),
        (true, false, false, vec![6]),
        (false, true, true, vec![2, 5]),
    ] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        seen.store.remove("p1");
        if deleted {
            ledger.did(Side::Holon, &old, &seen.store);
        }
        if unreadable {
            ledger.unreadable.insert("a.outline".into());
        }
        seen.notices = Vec::from_iter(told.then(|| cannot_read("a.outline")));
        let what = format!("{deleted} {unreadable} {told}");
        assert_eq!(rules(&seen, &ledger), end, "{what}");
    }
}

/// HIDDENBACK1987: Holon deletes page p1, and it is back from its file.
#[test]
fn a_hidden_value_is_excused_only_after_a_change_against_a_deletion() {
    let (seen, ledger) = known();
    let deleted_against_an_edit = |ledger: &mut Ledger, edits: bool| {
        let mut without = seen.store.clone();
        without.remove("p1");
        ledger.did(Side::Holon, &seen.store, &without);
        if edits {
            let mut edited = seen.store.clone();
            edited.get_mut("p1").unwrap()[0].text = "w1 w2".into();
            ledger.did(Side::Outside, &seen.store, &edited);
        }
        ledger.at_rest();
    };
    let mut back = seen.clone();
    for id in ["p1", "l1", "l3"] {
        back.hidden.remove(id).unwrap();
    }
    back.notices = vec![notice(line("p1"), What::Overruled(Overruled::Life))];
    assert_eq!(rules(&back, &ledger), [5, 7], "nobody deleted the page");

    let mut met = ledger.clone();
    deleted_against_an_edit(&mut met, true);
    assert_eq!(rules(&back, &met), [0; 0]);
    let mut other = back.clone();
    other.hidden.insert("l1".into(), "another value".into());
    assert_eq!(rules(&other, &met), [5], "a wrong value");

    let mut alone = ledger.clone();
    deleted_against_an_edit(&mut alone, false);
    assert!(rules(&back, &alone).contains(&5), "only a deletion");
    met.accept(&seen.store);
    deleted_against_an_edit(&mut met, false);
    assert!(rules(&back, &met).contains(&5), "they met before a rest");
}

#[test]
fn a_write_waits_only_for_the_call_that_hangs() {
    let of = |file: &str| Some(file.to_string());
    for (hung, why, holds) in [
        (vec![of("a.outline")], "Look hangs", true),
        (vec![None], "Look hangs", true),
        (vec![of("b.outline")], "Look hangs", false),
        (vec![], "Look hangs", false),
        (vec![of("a.outline")], "no space", false),
    ] {
        let (mut seen, mut ledger) = known();
        let what = What::WriteWaits(Reason(why.into()));
        seen.notices = vec![notice(About::File(path("a.outline")), what)];
        ledger.hung = hung.clone();
        let end = if holds { vec![] } else { vec![7] };
        assert_eq!(rules(&seen, &ledger), end, "{hung:?} {why}");
    }
}

/// Rule 10.
#[test]
fn a_second_file_is_told_only_after_both_were_read() {
    let (mut seen, _) = known();
    let [a, b] = ["a.outline", "b.outline"].map(|file| seen.known[file].clone());
    let home = path("a.outline");
    let cause = Cause::SecondFile { home };
    let told = notice(About::File(path("c.outline")), What::Refused(cause));
    for (home, copy, holds) in [
        (Some(&a), Some(&a), true),
        (None, Some(&a), false),
        (Some(&a), None, false),
        (None, None, false),
        (Some(&a), Some(&b), false),
    ] {
        let texts = [("a.outline", home), ("c.outline", copy)];
        let texts = texts
            .into_iter()
            .filter_map(|(path, text)| Some((path.to_string(), text?.clone())));
        seen.known = texts.collect();
        assert_eq!(judge::read_both(&told, &seen), holds, "{home:?} {copy:?}");
    }
}

/// Rule 12: each of the three has its own word, one time, and only while it
/// stands.
#[test]
fn rule_12_a_file_or_folder_that_holon_does_not_read_is_told_once() {
    let words = [
        What::SyncConflictFile,
        What::NotOnThisDisk,
        What::CannotRead(Reason("no permission".into())),
    ];
    for (n, word) in words.iter().enumerate() {
        let (mut seen, ledger) = known();
        let told = notice(About::File(path("x")), word.clone());
        seen.notices = vec![told.clone()];
        assert_eq!(rules(&seen, &ledger), [7], "{word:?} of nothing");
        let there = match n {
            0 => &mut seen.conflicts,
            1 => &mut seen.placeholders,
            _ => &mut seen.closed,
        };
        there.insert("x".into());
        assert_eq!(rules(&seen, &ledger), [0; 0], "{word:?}");
        seen.notices = vec![told.clone(), told];
        assert_eq!(rules(&seen, &ledger), [12], "{word:?} two times");
        seen.notices.clear();
        assert_eq!(rules(&seen, &ledger), [12], "{word:?} not told");
        let other = &words[(n + 1) % words.len()];
        seen.notices = vec![notice(About::File(path("x")), other.clone())];
        assert_eq!(rules(&seen, &ledger), [7, 12], "{other:?} for {word:?}");
    }
}

/// Assures that the word "cannot be read" is right for a conflict file only
/// when no listing could show it.
#[test]
fn only_a_conflict_file_that_no_listing_showed_is_told_as_unreadable() {
    let cannot = notice(
        About::File(path("x")),
        What::CannotRead(Reason("no permission".into())),
    );
    let (mut seen, ledger) = known();
    seen.never_listed.insert("x".into());
    assert_eq!(rules(&seen, &ledger), [0; 0], "the folder tells it");
    seen.notices = vec![cannot];
    assert_eq!(rules(&seen, &ledger), [0; 0]);
    seen.notices = vec![notice(About::File(path("x")), What::SyncConflictFile)];
    assert_eq!(rules(&seen, &ledger), [7]);
}

/// Assures that a broken file excuses no other one.
#[test]
fn the_other_files_are_at_rest_while_one_cannot_be_read() {
    let (mut seen, mut ledger) = known();
    ledger.unreadable.insert("b.outline".into());
    seen.notices = vec![cannot_read("b.outline")];
    lines_of(&mut seen, "b.outline").remove(0);
    assert_eq!(rules(&seen, &ledger), [0; 0]);
    lines_of(&mut seen, "a.outline").remove(1);
    assert_eq!(rules(&seen, &ledger), [3]);
}

#[test]
fn a_cut_and_paste_alone_gives_no_reason_for_a_notice() {
    let (mut seen, ledger, carried) = cut_and_read();
    let file = seen.files.get_mut("b.outline").unwrap();
    file.text += "- w3\n";
    file.page.as_mut().unwrap().1.push(carried.clone());
    seen.store.get_mut("p2").unwrap().push(carried);
    assert_eq!(rules(&seen, &ledger), [0; 0]);
    for what in [What::PutBack, What::Overruled(Overruled::Life)] {
        seen.notices = vec![notice(line("l3"), what)];
        assert_eq!(rules(&seen, &ledger), [7]);
    }
}

/// UNREADABLE: the file of p1 went while the one of p2 cannot be read.
#[test]
fn a_page_without_a_file_waits_only_while_the_unread_file_is_told() {
    for (went, told, end) in [
        (true, true, vec![]),
        (true, false, vec![2, 6]),
        (false, true, vec![2]),
    ] {
        let (mut seen, mut ledger) = known();
        ledger.unreadable.insert("b.outline".into());
        seen.files.remove("a.outline");
        if went {
            let mut new = seen.store.clone();
            new.remove("p1");
            ledger.did(Side::Outside, &seen.store, &new);
            ledger.taken.insert("p1".into());
            ledger.gone_beside_unreadable.insert("p1".into());
        }
        seen.notices = Vec::from_iter(told.then(|| cannot_read("b.outline")));
        assert_eq!(rules(&seen, &ledger), end, "{went} {told}");
    }
}

/// The three conditions are all inputs.
#[test]
fn a_page_with_a_replaced_file_stays_only_beside_the_told_copy_of_that_file() {
    let text = "#+ID: p2\n#+TITLE: b\n- w4 <<l4>>\n";
    for form in 0..8 {
        let [by_a_person, over, told] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let mut new = seen.store.clone();
        new.remove("p1");
        let side = if by_a_person {
            Side::Outside
        } else {
            Side::Holon
        };
        ledger.did(side, &seen.store, &new);
        let at = "a.kept-1.outline";
        seen.kept.insert(at.into(), text.into());
        ledger.off_with_another_page.insert(text.into());
        let off = if over { text } else { "another text" };
        ledger.written_over.insert("p1".into(), off.into());
        let what = What::KeptCopy {
            at: path(at),
            lost: Vec::new(),
        };
        seen.notices = Vec::from_iter(told.then(|| notice(About::File(path(at)), what)));
        assert_eq!(rules(&seen, &ledger).contains(&6), form != 7, "{form}");
    }
}

/// Two texts are all inputs: the one that came off, and one word more.
#[test]
fn a_copy_of_the_file_of_another_page_is_right_only_with_the_whole_text() {
    let text = "#+ID: p2\n#+TITLE: b\n- w4 <<l4>>\n";
    for (off, end) in [(None, vec![7]), (Some("w9"), vec![7]), (Some(""), vec![])] {
        let (mut seen, mut ledger) = known();
        let at = "a.kept-1.outline";
        seen.kept.insert(at.into(), text.into());
        let what = What::KeptCopy {
            at: path(at),
            lost: Vec::new(),
        };
        seen.notices = vec![notice(About::File(path(at)), what)];
        let off = off.map(|more| format!("{text}{more}"));
        ledger.off_with_another_page.extend(off);
        assert_eq!(rules(&seen, &ledger), end);
    }
}

#[test]
fn a_notice_about_work_in_hand_has_no_reason_at_rest() {
    for by in [vec![Side::Outside], vec![Side::Outside, Side::Holon]] {
        let (mut seen, mut ledger) = known();
        let mut new = seen.store.clone();
        new.get_mut("p1").unwrap()[0].text = "w1 w2".into();
        for side in &by {
            ledger.did(*side, &seen.store, &new);
        }
        let slot = SlotName(".holon/slots/s1".into());
        let waits = notice(page("p1"), What::TextWaitsInSlot(slot));
        assert_eq!(judge::can_come_for_a_time(&waits, &ledger), by.len() == 2);
        let mut off = ledger.clone();
        off.came_off.insert("p1".into());
        assert!(judge::can_come_for_a_time(&waits, &off));
        let at = path("a.outline");
        let going = notice(page("p1"), What::NoFile(WhyNoFile::Going { at }));
        assert!(!judge::can_come_for_a_time(&going, &ledger));
        ledger.taken.insert("p1".into());
        ledger.gone_paths.insert("a.outline".into());
        assert!(judge::can_come_for_a_time(&going, &ledger));
        for notice in [waits, going] {
            seen.notices = vec![notice];
            assert!(rules(&seen, &ledger).contains(&7));
        }
    }
}

/// Assures that a text in a slot keeps only the lines that it lacks and that
/// the store has: no line that was typed over, and none that went to another
/// file with its id.
#[test]
fn a_text_that_came_off_keeps_only_the_lines_that_it_lacks() {
    let line = |id: Option<&str>, text: &str| Line {
        id: id.map(String::from),
        depth: 0,
        text: text.into(),
    };
    for id in [None, Some("l1")] {
        for new in [None, Some("w1 w9"), Some("w9")] {
            for (moved, stored) in [(false, true), (true, true), (false, false)] {
                let other = line(Some("l3"), "w3");
                let before = [line(id, "w1"), other.clone()];
                let off = Vec::from_iter(new.map(|t| line(id, t)).into_iter().chain([other]));
                let old = View::from([("p1".into(), before.to_vec()), ("p2".into(), Vec::new())]);
                let mut now = View::from([("p1".into(), off.clone()), ("p2".into(), Vec::new())]);
                if moved && new.is_none() {
                    now.insert("p2".into(), vec![before[0].clone()]);
                }
                let mut ledger = Ledger::default();
                ledger.did(Side::Outside, &old, &now);
                let store = &before[usize::from(!stored)..];
                let kept = ledger.text_came_off("p1", &before, &off, store);
                let stays = new.is_none() && stored && !(moved && id.is_some());
                let what = format!("{id:?} {new:?} {moved} {stored}");
                assert_eq!(kept, u64::from(stays), "{what}");
                let wanted = ledger.tokens["w1"].at.contains("p1");
                assert_eq!(wanted, stays || new == Some("w1 w9"), "{what}");
            }
        }
    }
}

/// Assures that a crash excuses the state of a page only when the older store
/// has a deletion back.
#[test]
fn a_crash_excuses_only_a_page_that_has_a_deletion_back() {
    for deletes in [true, false] {
        let (seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut mem = old.clone();
        let lines = mem.get_mut("p1").unwrap();
        match deletes {
            true => _ = lines.pop(),
            false => lines[0].text = "w1 w2".into(),
        }
        ledger.did(Side::Holon, &old, &mem);
        ledger.accept(&mem);
        let mut outside = mem.clone();
        outside.get_mut("p1").unwrap()[1].text = "w2 w1".into();
        ledger.did(Side::Outside, &mem, &outside);
        ledger.crash(&mem, &old, &outside);
        assert_eq!(ledger.left_by_one_side("p1").is_none(), deletes);
    }
}

/// Assures that a line can go after the question about its emptied file, and
/// not when the person had filled the file again before the rest.
#[test]
fn a_line_goes_only_after_the_question_about_its_file() {
    for (fills, end) in [(false, vec![]), (true, vec![1, 5])] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut empty = old.clone();
        empty.insert("p1".into(), Vec::new());
        ledger.did(Side::Outside, &old, &empty);
        if fills {
            ledger.did(Side::Outside, &empty, &old);
        }
        ledger.accept(&old);
        both_sides(&mut seen, 1, "");
        for lines in [
            seen.store.get_mut("p1").unwrap(),
            &mut seen
                .files
                .get_mut("a.outline")
                .unwrap()
                .page
                .as_mut()
                .unwrap()
                .1,
        ] {
            lines.remove(1);
        }
        assert_eq!(rules(&seen, &ledger), end, "{fills}");
    }
}

/// R-024: the person's name stands in Holon, the file shows the title, and in
/// org the name is the one of the file.
#[test]
fn rule_11_a_page_has_another_name_than_its_file() {
    let (sound, ledger) = sound();
    let mut seen = sound.clone();
    seen.files.get_mut("a.outline").unwrap().title = Some("b".into());
    assert_eq!(rules(&seen, &ledger), [judge::NAME], "the file is behind");

    let mut named = ledger.clone();
    named.named("p1", "d");
    assert_eq!(rules(&sound, &named), [judge::NAME], "both are behind");
    named.named("p1", "a");
    assert_eq!(rules(&sound, &named), [0; 0], "two names, one stands");

    let store = View::new();
    named = ledger;
    named.named("p1", "d");
    named.crash(&store, &store, &store);
    assert_eq!(rules(&sound, &named), [0; 0], "a crash can lose a name");

    for (org, end) in [(false, vec![]), (true, vec![judge::NAME])] {
        let files = Files::new(org, &[0]);
        let mut seen = files.seen();
        let file = seen.files.remove("a.outline").unwrap();
        seen.files.insert("f/d.outline".into(), file);
        assert_eq!(rules(&seen, &files.ledger), end, "org: {org}");
    }
}

/// The values are excused for the page that the user deleted in Holon, for a
/// line of a page that lives only when a notice names it, and not for a page
/// that Holon still had when its file came back.
#[test]
fn a_file_that_comes_back_excuses_only_the_values_that_went_with_its_page() {
    for (went, told, end) in [
        (Some("p1"), true, vec![]),
        (Some("p1"), false, vec![]),
        (Some("l1"), true, vec![]),
        (Some("l1"), false, vec![5, 6]),
        (None, false, vec![5]),
    ] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        files.known_of_page.insert("p1".into(), text);
        files.lose_file("a.outline");
        if let Some(went) = went {
            let before = files.store_view();
            let delete = BlockWrite::Delete(EntityUri::block(went));
            files.store.change(&[], &[delete]);
            let after = files.store_view();
            files.ledger.did(Side::Holon, &before, &after);
        }
        let (name, text) = files.lost.pop().unwrap();
        files.bring_back(&name, &text).unwrap();
        let mut seen = Files::new(false, &[0]).seen();
        let without: &[&str] = match went {
            Some("l1") => &["l1"],
            _ => &["p1", "l1", "l3"],
        };
        for id in without {
            seen.hidden.remove(*id).unwrap();
        }
        seen.notices.extend(told.then(|| Notice {
            about: About::Line(EntityUri::block(went.unwrap())),
            what: What::Overruled(Overruled::Life),
            question: None,
        }));
        assert_eq!(rules(&seen, &files.ledger), end, "{went:?} {told}");
    }
}

/// PATHTAKEN1987: a text without an id is the file of the page of this path as
/// long as Holon has the page; else it is a new file.
#[test]
fn a_text_without_an_id_at_an_old_path_is_the_file_of_the_page() {
    for page_went in [false, true] {
        let mut files = Files::new(false, &[0]);
        files.lose_file("a.outline");
        if page_went {
            let page = EntityUri::block("p1");
            files.store.change(&[], &[BlockWrite::Delete(page)]);
        }
        files.new_file("a.outline", None).unwrap();
        let page = files.page_at("a.outline");
        assert_eq!(page.as_deref(), (!page_went).then_some("p1"));
        assert_eq!(files.ledger.new_files.contains("a.outline"), page_went);
        files.rename(&[("a.outline".into(), "c.outline".into())]);
        assert_eq!(files.page_at("c.outline"), page, "the page goes along");
        assert_eq!(files.page_at("a.outline"), None);
    }
}

/// A notice is judged when it comes, also one that goes before the rest.
#[test]
fn a_notice_that_goes_again_is_judged_when_it_comes() {
    let refused = What::Refused(Cause::SecondFile {
        home: path("a.outline"),
    });
    let refused = notice(About::File(path("c.outline")), refused);
    let text = |files: &Files, name: &str| files.disk.text(name).unwrap().to_string();
    for (copied, read, reds) in [(true, true, 0), (true, false, 1), (false, true, 1)] {
        let mut files = Files::new(false, &[0]);
        if copied {
            files.copy_file("a.outline", "c.outline").unwrap();
        }
        let a = text(&files, "a.outline");
        files.known.insert("a.outline".into(), a.clone());
        if read {
            files.known.insert("c.outline".into(), a);
        }
        files.notices_are(vec![refused.clone()]);
        files.notices_are(vec![refused.clone()]);
        files.notices_are(Vec::new());
        assert_eq!(files.without_reason.len(), reds, "{copied} {read}");
    }
}

/// Only lines that stand on the page and that a person took out of its file.
#[test]
fn a_notice_that_lines_stay_needs_a_cut_of_each_line() {
    for bits in 0..8 {
        let [cut, stands, on_page] = [1, 2, 4].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        if cut {
            removed(&mut ledger, Side::Outside, "l2");
        }
        if !stands {
            let lines = seen.store.get_mut("p1").unwrap();
            lines.retain(|l| l.id.as_deref() != Some("l2"));
        }
        let about = line(if on_page { "p1" } else { "p2" });
        let stay = |ids: &[&str]| {
            let ids = ids.iter().map(|id| EntityUri::block(id));
            notice(about.clone(), What::LinesStay(ids.collect()))
        };
        let right = cut && stands && on_page;
        assert_eq!(
            has_a_reason(&stay(&["l2"]), &seen, &ledger),
            right,
            "{bits}"
        );
        assert!(
            !has_a_reason(&stay(&["l2", "l3"]), &seen, &ledger),
            "{bits}"
        );
    }
    let (seen, mut ledger) = sound();
    removed(&mut ledger, Side::Holon, "l2");
    let lines = [EntityUri::block("l2")].into();
    let stay = notice(line("p1"), What::LinesStay(lines));
    assert!(!has_a_reason(&stay, &seen, &ledger), "Holon deleted it");
}

/// The text that a person put back is older than the page: order and depth are
/// not compared with it, but no word of the page may go.
#[test]
fn an_old_text_that_comes_back_excuses_no_lost_word() {
    let mut files = Files::new(false, &[0]);
    files.lose_file("a.outline");
    files.holon_edit("p1", Op::Append, 0).unwrap();
    let (name, text) = files.lost.pop().unwrap();
    files.bring_back(&name, &text).unwrap();
    let mut seen = files.seen();
    let merged = seen.store["p1"].clone();
    let shown = |seen: &mut Seen, lines: &[Line]| *lines_of(seen, "a.outline") = lines.to_vec();
    shown(&mut seen, &merged);
    assert_eq!(
        rules(&seen, &files.ledger),
        [0; 0],
        "the file has the new word"
    );
    let old = lines_of(&mut files.seen(), "a.outline").clone();
    seen.store.insert("p1".into(), old.clone());
    shown(&mut seen, &old);
    assert_eq!(rules(&seen, &files.ledger), [1], "the new word is lost");
}

#[test]
fn a_file_is_excused_only_while_its_read_hangs_and_the_user_is_told() {
    let hangs = notice(
        About::File(path("a.outline")),
        What::WriteWaits(Reason("Look hangs".into())),
    );
    for (read, told, page, line, end) in [
        (true, true, true, true, vec![]),
        (true, false, true, true, vec![3]),
        (false, true, true, true, vec![3]),
        // Holon knew the line in this file.
        (true, true, true, false, vec![5]),
        (true, true, false, true, vec![]),
        (true, false, false, true, vec![2, 5]),
        (false, true, false, true, vec![2, 5]),
    ] {
        let (mut seen, mut ledger) = known();
        match (page, line) {
            (false, _) => _ = seen.store.remove("p1"),
            (true, false) => _ = seen.store.get_mut("p1").unwrap().remove(2),
            (true, true) => lines_of(&mut seen, "a.outline").swap(0, 2),
        }
        ledger.hung = vec![Some("a.outline".into())];
        ledger.hung_reads.extend(read.then(|| "a.outline".into()));
        seen.notices = Vec::from_iter(told.then(|| hangs.clone()));
        let form = format!("read {read}, told {told}, page {page}, line {line}");
        assert_eq!(rules(&seen, &ledger), end, "{form}");
    }
}

#[test]
fn two_orders_may_differ_only_when_their_steps_met_other_pages() {
    let (a, _) = sound();
    let mut b = a.clone();
    b.store.get_mut("p1").unwrap().remove(2);
    assert!(judge::same_end(&a, &b).is_err());
    let mut c = b.clone();
    b.met.push("p3".into());
    assert!(matches!(judge::same_end(&a, &b), Ok(Same::But(_))));
    c.back_as_new.insert("p1".into());
    assert!(matches!(judge::same_end(&a, &c), Ok(Same::But(_))));
}

/// Only a page that nobody deleted in Holon is a new one when its file is back.
#[test]
fn a_page_comes_again_as_new_only_when_holon_let_it_go_with_its_file() {
    for (deleted, went, new) in [
        (true, true, false),
        (false, true, true),
        (false, false, false),
    ] {
        let mut files = Files::new(false, &[0]);
        if deleted {
            files.holon(&[BlockWrite::Delete(EntityUri::block("p1"))]);
        }
        files.lose_file("a.outline");
        if went && !deleted {
            let page = BlockWrite::Delete(EntityUri::block("p1"));
            assert!(matches!(files.store.change(&[], &[page]), Applied::Done(_)));
        }
        let (name, text) = files.lost.pop().unwrap();
        files.bring_back(&name, &text).unwrap();
        assert_eq!(files.back_as_new.contains("p1"), new, "{deleted} {went}");
    }
}

/// A text goes with its file only when Holon never read it; else the copy that
/// is left stands for all of it.
#[test]
fn a_page_with_a_copy_loses_only_what_holon_never_read() {
    for read in [false, true] {
        let mut files = Files::new(false, &[0]);
        files.copy_file("a.outline", "c.outline").unwrap();
        files.edit("a.outline", Op::Append, 0).unwrap();
        if read {
            let text = files.disk.text("a.outline").unwrap().to_string();
            files.known_of_page.insert("p1".into(), text);
        }
        files.lose_file("a.outline");
        let wanted = |w: &str| !files.ledger.tokens[w].at.is_empty();
        assert_eq!([wanted("w1"), wanted("w7")], [true, read], "{read}");
    }
}

/// The path decides which of two files with one text is the file of the page.
#[test]
fn a_copy_at_the_path_where_holon_read_the_page_can_be_its_file() {
    for (to, twin) in [("a.outline", true), ("c.outline", false)] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        files.known.insert("a.outline".into(), text);
        files.rename(&[("a.outline".into(), "d.outline".into())]);
        files.copy_file("d.outline", to).unwrap();
        assert_eq!(files.ledger.twins.contains(to), twin, "{to}");
    }
}

/// What a person deleted in Holon stays so when Holon takes the other one of
/// two files with one text; what only the copy has comes to the page.
#[test]
fn a_copy_that_becomes_the_file_brings_no_deleted_line_back() {
    let mut files = Files::new(false, &[0]);
    files.copy_file("a.outline", "c.outline").unwrap();
    files.edit("c.outline", Op::Append, 2).unwrap();
    files.holon_edit("p1", Op::Delete, 1).unwrap();
    let lines = ["c.outline", "a.outline"].map(|f| view_lines(&files.outline(f).unwrap().lines));
    let lines = lines.each_ref().map(Vec::as_slice);
    files
        .ledger
        .twin_is_home("p1", ["c.outline", "a.outline"], lines);
    let at_page = |name: &str| files.ledger.tokens[name].at.contains("p1");
    assert_eq!(["l1", "l2", "w7"].map(at_page), [true, false, true]);
}

/// The path of a lost copy was never the path of the page.
#[test]
fn a_new_file_at_the_path_of_a_lost_copy_is_a_new_page() {
    for copy in [true, false] {
        let mut files = Files::new(false, &[0]);
        files.copy_file("a.outline", "c.outline").unwrap();
        let name = if copy { "c.outline" } else { "a.outline" };
        files.lose_file(name);
        files.new_file(name, None).unwrap();
        assert_eq!(files.ledger.new_files.contains(name), copy, "{name}");
    }
}

/// The file of p1 went, and only the read of the other file hangs, which can be
/// p1; of a file of a page that hangs, a notice about its old path is right.
#[test]
fn a_page_waits_beside_a_read_that_hangs_only_while_the_user_is_told() {
    for (hangs, told) in [(true, true), (true, false), (false, false)] {
        let mut files = Files::new(false, &[0]);
        if hangs {
            files.ledger.hung.push(Some("b.outline".into()));
            files.ledger.hung_reads.insert("b.outline".into());
        }
        files.lose_file("a.outline");
        let mut seen = files.seen();
        if told {
            let why = What::WriteWaits(Reason("Look hangs".into()));
            seen.notices
                .push(notice(About::File(path("b.outline")), why));
        }
        let waits = judge::page_waits_for_an_unread_file("p1", &seen, &files.ledger);
        assert_eq!(waits, told, "{hangs} {told}");
        let by = EntityUri::block("p3");
        let at = path("d.outline");
        let replaced = notice(page("p2"), What::NoFile(WhyNoFile::Replaced { by, at }));
        assert_eq!(
            judge::has_a_reason(&replaced, &seen, &files.ledger),
            told,
            "{hangs} {told}"
        );
    }
}

/// Both notices are right only while the page is there and nobody can read the
/// file that is back.
#[test]
fn a_page_may_go_beside_its_file_only_while_nobody_can_read_it() {
    for (back, unreadable, stands, end) in [
        (true, true, true, vec![]),
        (false, true, true, vec![7]),
        (true, false, true, vec![7]),
        (true, true, false, vec![2, 5, 7]),
    ] {
        let (mut seen, mut ledger) = known();
        let at = path("a.outline");
        let going = notice(page("p1"), What::NoFile(WhyNoFile::Going { at }));
        seen.notices = vec![going];
        if unreadable {
            ledger.unreadable.insert("a.outline".into());
            seen.notices.push(cannot_read("a.outline"));
        }
        if back {
            ledger.back.insert("p1".into(), "a.outline".into());
        }
        if !stands {
            seen.store.remove("p1");
        }
        let form = format!("back {back}, unreadable {unreadable}, stands {stands}");
        assert_eq!(rules(&seen, &ledger), end, "{form}");
    }
}

/// The question stands only until the look at the file that is back has ended.
#[test]
fn a_question_about_a_file_that_is_back_ends_with_the_look() {
    let asks = notice(page("p1"), What::NoFile(WhyNoFile::GoneWithNews));
    for (changed, looked, reds) in [(true, false, 0), (false, false, 1), (true, true, 1)] {
        let mut files = Files::new(false, &[0]);
        files.lose_file("a.outline");
        let (name, text) = files.lost.pop().unwrap();
        files.bring_back(&name, &text).unwrap();
        if changed {
            files.holon_edit("p1", Op::Replace, 0).unwrap();
        }
        files.notices_are(vec![asks.clone()]);
        if looked {
            files.looked_at(&path("a.outline"));
        }
        assert_eq!(files.without_reason.len(), reds, "{changed} {looked}");
    }
}

/// The file of p2 goes with another file, and a text without an id stands at
/// the path where Holon last read p2.
#[test]
fn a_new_file_is_the_file_of_the_page_that_holon_last_read_there() {
    for (read, went) in [(true, true), (false, true), (true, false)] {
        let mut files = Files::new(false, &[0]);
        if read {
            let text = files.disk.text("b.outline").unwrap().to_string();
            files.known.insert("b.outline".into(), text);
        }
        files.rename(&[("b.outline".into(), "d.outline".into())]);
        files.new_file("b.outline", None).unwrap();
        if went {
            files.lose_file("d.outline");
        }
        files.stand_in();
        let is_file = files.page_at("b.outline").as_deref() == Some("p2");
        assert_eq!(is_file, read && went, "{read} {went}");
    }
}

/// OLDFILEBACK1987: a line that Holon deleted or typed over stays so below an
/// edited line, and the word of the edit is wanted.
#[test]
fn only_a_line_as_at_the_last_sync_stays_away_in_a_file_that_is_back() {
    for (op, at, edited, wanted) in [
        (Op::Delete, 0, 0, vec!["w1", "w7"]),
        (Op::Delete, 0, 1, vec!["w2", "w7"]),
        (Op::Replace, 1, 1, vec!["w1", "w7"]),
        (Op::Replace, 1, 0, vec!["w1", "w7"]),
    ] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        files.known_of_page.insert("p1".into(), text);
        files.edit("a.outline", Op::Append, edited).unwrap();
        files.holon_edit("p1", op, at).unwrap();
        files.lose_file("a.outline");
        let (name, text) = files.lost.pop().unwrap();
        files.bring_back(&name, &text).unwrap();
        let is_wanted = |w: &&str| !files.ledger.tokens[*w].at.is_empty();
        let now = Vec::from_iter(["w1", "w2", "w7"].into_iter().filter(is_wanted));
        assert_eq!(now, wanted, "{op:?} {at}, edit {edited}");
    }
}

/// OLDFILEBACK1987: only the text that Holon knows brings nothing back, and
/// only until Holon saw that the file is gone.
#[test]
fn a_deletion_in_holon_holds_only_against_the_text_of_the_last_sync() {
    for page_went in [false, true] {
        for (other_text, saw_gone) in [(false, false), (true, false), (false, true)] {
            let mut files = Files::new(false, &[0]);
            let text = files.disk.text("a.outline").unwrap().to_string();
            files.known_of_page.insert("p1".into(), text.clone());
            if !saw_gone {
                files.known.insert("a.outline".into(), text);
            }
            if other_text {
                files.edit("a.outline", Op::Append, 2).unwrap();
            }
            match page_went {
                true => files
                    .holon(&[BlockWrite::Delete(EntityUri::block("p1"))])
                    .unwrap(),
                false => files.holon_edit("p1", Op::Delete, 0).unwrap(),
            }
            files.lose_file("a.outline");
            let (name, text) = files.lost.pop().unwrap();
            files.bring_back(&name, &text).unwrap();
            let wanted = !files.ledger.tokens["w1"].at.is_empty();
            let holds = !page_went || !other_text && !saw_gone;
            let form = format!("page {page_went}, text {other_text}, gone {saw_gone}");
            assert_eq!(wanted, !holds, "{form}");
            let counted = files.excused.get("OLDFILEBACK1987").copied();
            assert_eq!(counted.unwrap_or_default() > 0, holds, "{form}");
        }
    }
}

/// PATHTAKEN1987: exactly one notice at the page, and only while the file of
/// another page stands at its path.
#[test]
fn a_page_whose_path_is_taken_is_excused_only_with_one_notice() {
    for (title, notices, reds) in [
        ("a", 1, vec![]),
        ("a", 0, vec![2]),
        ("a", 2, vec![2]),
        ("c", 1, vec![2, 7]),
    ] {
        let mut files = Files::new(false, &[0]);
        let place = files.store.mem.last_place();
        let (writes, _) = files.page_with(title, &[0], place);
        files.holon(&writes).expect("a new page");
        let mut seen = files.seen();
        let by = Cause::PathTaken {
            by: EntityUri::block("p1"),
        };
        seen.notices = vec![notice(page("p3"), What::Refused(by)); notices];
        assert_eq!(rules(&seen, &files.ledger), reds, "{title} {notices}");
    }
}

/// Of a file and its copy with one text either may be the file of the page when
/// both have names that Holon never read; the other one is refused.
#[test]
fn a_copy_is_the_file_only_when_nobody_can_tell_the_two_apart() {
    for (read, edited, twin) in [
        (false, false, true),
        (true, false, false),
        (false, true, false),
    ] {
        let mut files = Files::new(false, &[0]);
        files.copy_file("a.outline", "c.outline").unwrap();
        if read {
            files.known.insert("c.outline".into(), String::new());
        }
        if edited {
            files.edit("c.outline", Op::Append, 0).unwrap();
        }
        files.rename(&[("a.outline".into(), "d.outline".into())]);
        assert_eq!(
            files.ledger.twins.contains("c.outline"),
            twin,
            "{read} {edited}"
        );
    }
    let mut files = Files::new(false, &[0]);
    files.copy_file("a.outline", "c.outline").unwrap();
    files.rename(&[("a.outline".into(), "d.outline".into())]);
    let lines = ["c.outline", "d.outline"].map(|f| view_lines(&files.outline(f).unwrap().lines));
    files.ledger.twin_is_home(
        "p1",
        ["c.outline", "d.outline"],
        lines.each_ref().map(Vec::as_slice),
    );
    let mut seen = files.seen();
    assert_eq!(rules(&seen, &files.ledger), [2], "both are the file");
    let refused = What::Refused(Cause::SecondFile {
        home: path("c.outline"),
    });
    seen.notices = vec![notice(About::File(path("d.outline")), refused)];
    assert_eq!(rules(&seen, &files.ledger), [0; 0], "one is refused");
}
