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
use holon_file_sync::record::Base;
use holon_file_sync::record::Cause;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::WhyNoFile;

use super::judge::NAME;
use super::judge::Same;
use super::judge::has_a_reason;
use super::judge::news_in;
use super::ledger::file_name;
use super::*;

fn gone_with_news() -> WhyNoFile {
    WhyNoFile::GoneWithNews
}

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

/// Assures that a pasted block that Holon takes out of the page and of the file
/// is seen while its first one still has its words, and that only a kept copy
/// that a notice names excuses it.
#[test]
fn a_pasted_block_that_went_is_seen_beside_its_first_one() {
    let (mut seen, mut ledger) = sound();
    let block = |id: &str| Line {
        id: Some(id.into()),
        depth: 1,
        text: "src w90 w91".into(),
    };
    let mut there = seen.store.clone();
    for (page, id) in [("p1", "s1"), ("p2", "s2")] {
        let old = there.clone();
        there.get_mut(page).unwrap().push(block(id));
        ledger.second_made(&[block("s1")]);
        ledger.did(Side::Outside, &old, &there);
    }
    for (page, file) in [("p1", "a.outline"), ("p2", "b.outline")] {
        let lines = there[page].clone();
        seen.files.get_mut(file).unwrap().page.as_mut().unwrap().1 = lines.clone();
        seen.store.insert(page.into(), lines);
    }
    assert_eq!(rules(&seen, &ledger), [0; 0]);
    seen.store.get_mut("p2").unwrap().pop();
    let file = seen.files.get_mut("b.outline").unwrap();
    file.page.as_mut().unwrap().1.pop();
    assert!(rules(&seen, &ledger).contains(&judge::BLOCK));
    let at = "b.kept-1.outline";
    seen.kept.insert(at.into(), "- src w90 w91\n".into());
    assert!(rules(&seen, &ledger).contains(&judge::BLOCK));
    seen.notices.push(notice(
        page("p2"),
        What::KeptCopy {
            at: FileKey::parse(at).unwrap(),
            lost: Vec::new(),
        },
    ));
    assert!(!rules(&seen, &ledger).contains(&judge::BLOCK));
}

/// Assures that another text at the place of a pasted block is seen, and that it
/// is excused only when it has a word that the paste lacks and a kept copy that
/// a notice names has the pasted text.
#[test]
fn a_pasted_block_gives_way_only_to_a_word_that_it_lacks() {
    for (stands, copy, told, good) in [
        ("src w90 w92", "- src w90 w91\n", true, true),
        ("src w90 w92", "- src w90 w91\n", false, false),
        ("src w90 w92", "- src w90\n", true, false),
        ("src w90", "- src w90 w91\n", true, false),
    ] {
        let (mut seen, mut ledger) = sound();
        let block = |text: &str| Line {
            id: Some("s1".into()),
            depth: 1,
            text: text.into(),
        };
        let mut there = seen.store.clone();
        there.get_mut("p1").unwrap().push(block("src w90 w91"));
        ledger.did(Side::Outside, &seen.store, &there);
        let lines = seen.store.get_mut("p1").unwrap();
        lines.push(block(stands));
        let lines = lines.clone();
        let file = seen.files.get_mut("a.outline").unwrap();
        file.page.as_mut().unwrap().1 = lines;
        let at = "a.kept-1.outline";
        seen.kept.insert(at.into(), copy.into());
        if told {
            seen.notices.push(notice(
                page("p1"),
                What::KeptCopy {
                    at: FileKey::parse(at).unwrap(),
                    lost: Vec::new(),
                },
            ));
        }
        let red = rules(&seen, &ledger).contains(&judge::BLOCK);
        assert_eq!(!red, good, "{stands} {copy} {told}");
    }
}

/// Assures that only org, and only a block, can stand before a headline that is
/// before it in Holon.
#[test]
fn only_a_block_of_org_stands_before_the_headlines_of_its_parent() {
    for (text, org, red) in [
        ("src w90 w91", true, false),
        ("src w90 w91", false, true),
        ("w90", true, true),
    ] {
        let (mut seen, ledger) = sound();
        use_org(org);
        let line = Line {
            id: Some("s1".into()),
            depth: 1,
            text: text.into(),
        };
        // l1 has the child l2.
        seen.store.get_mut("p1").unwrap().insert(2, line.clone());
        let file = seen.files.get_mut("a.outline").unwrap();
        file.page.as_mut().unwrap().1.insert(1, line);
        assert_eq!(rules(&seen, &ledger).contains(&3), red, "{text} {org}");
    }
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

/// Assures that words come back beside a side without words only when a kept
/// copy that a notice names has the other text of this line.
#[test]
fn rule_6_a_word_comes_back_only_beside_a_kept_copy_of_its_line() {
    let copy = |first: &str, second: &str| {
        format!("#+ID: p1\n#+TITLE: a\n- {first} <<l1>>\n  - {second} <<l2>>\n")
    };
    for (text, told, end) in [
        (copy("", "w2"), true, vec![]),
        (copy("", "w2"), false, vec![1, 6]),
        (copy("w1 w7", ""), true, vec![1, 6]),
    ] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let with = |text: &str| {
            let mut new = old.clone();
            new.get_mut("p1").unwrap()[0].text = text.into();
            new
        };
        ledger.did(Side::Outside, &old, &with(""));
        ledger.did(Side::Holon, &old, &with("w1 w7"));
        ledger.at_rest();
        both_sides(&mut seen, 0, "w1 w7");
        let at = path("a.kept-1.outline");
        seen.kept.insert(at.as_str().into(), text.clone());
        let lost = Vec::new();
        let kept = notice(About::File(at.clone()), What::KeptCopy { at, lost });
        seen.notices = Vec::from_iter(told.then_some(kept));
        assert_eq!(rules(&seen, &ledger), end, "{text} {told}");
    }
}

/// All inputs of the rule: the record was lost, Holon changed the line, and a
/// told copy has the text of Holon.
#[test]
fn a_changed_word_comes_back_untold_only_beside_the_copy_of_a_lost_record() {
    for form in 0..16 {
        let [lost, by_holon, told, other] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut new = old.clone();
        new.get_mut("p1").unwrap()[0].text = "w77".into();
        let side = if by_holon { Side::Holon } else { Side::Outside };
        ledger.did(side, &old, &new);
        ledger.at_rest();
        ledger.older_records = lost;
        let at = path("a.kept-1.outline");
        let word = if other { "w77" } else { "w1" };
        let text = format!("#+ID: p1\n#+TITLE: a\n- {word} <<l1>>\n");
        seen.kept.insert(at.as_str().into(), text);
        let lost = Vec::new();
        let kept = notice(About::File(at.clone()), What::KeptCopy { at, lost });
        seen.notices = Vec::from_iter(told.then_some(kept));
        assert_eq!(rules(&seen, &ledger).contains(&6), form != 15, "{form}");
    }
}

/// Assures that a note about a line without an id in its file is right only when
/// Holon deleted that line and a person moved it.
#[test]
fn a_line_without_an_id_lives_only_when_a_person_moved_it() {
    for form in 0..8 {
        let [deleted, moved, own_word] = [1, 2, 4].map(|bit| form & bit != 0);
        let (seen, mut ledger) = known();
        if deleted {
            removed(&mut ledger, Side::Holon, "l3");
        }
        if moved {
            let word = if own_word { "w3" } else { "w1" };
            ledger.moved_without_id(&[word.into()]);
        }
        let life = notice(line("l3"), What::Overruled(Overruled::Life));
        let right = judge::has_a_reason(&life, &seen, &ledger);
        assert_eq!(right, form == 7, "{form}");
    }
}

/// Assures that the copy that lost records made keeps its reason at the next
/// rest, and that no other copy gets it.
#[test]
fn only_the_copy_of_a_rest_after_lost_records_is_right_at_the_next_rest() {
    for form in 0..4 {
        let [lost, same] = [1, 2].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let mut old = seen.store.clone();
        old.get_mut("p1").unwrap().pop();
        ledger.did(Side::Outside, &old, &seen.store.clone());
        ledger.older_records = lost;
        let mut copy = |name: &str| {
            let at = path(name);
            seen.kept.insert(name.into(), "#+ID: p1\n- w1 <<l1>>\n".into());
            let lost = Vec::new();
            notice(About::File(at.clone()), What::KeptCopy { at, lost })
        };
        let [first, other] = ["a.kept-1.outline", "a.kept-2.outline"].map(&mut copy);
        seen.notices = vec![first.clone()];
        judge::keep_copies_of_older_records(&seen, &mut ledger);
        ledger.accept(&seen.store);
        let now = if same { &first } else { &other };
        let excused = judge::is_copy_of_older_records(now, &seen, &ledger);
        assert_eq!(excused, form == 3, "{form}");
    }
}

/// Assures that two texts of one line can stand only when a person cut it and
/// Holon typed into it, with another text at the place of the paste, and that
/// one notice about it, LinesStay or PutBack, tells it (TYPEDMOVE1987).
#[test]
fn two_texts_of_one_line_stand_only_after_a_cut_and_a_text_of_holon() {
    for (cut, typed, pasted, stay) in [
        (true, true, "w3", true),
        (false, true, "w3", false),
        (true, false, "w3", false),
        (true, true, "w3 w9", true),
        (true, true, "w2", false),
        (true, true, "w3 w8", false),
    ] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut new = old.clone();
        if typed {
            new.get_mut("p1").unwrap()[2].text = "w3 w8".into();
            ledger.did(Side::Holon, &old, &new);
            both_sides(&mut seen, 2, "w3 w8");
        }
        let mut file = old.clone();
        let mut pasted_line = file["p1"][2].clone();
        if cut {
            file.get_mut("p1").unwrap().remove(2);
        }
        pasted_line.text = pasted.into();
        file.get_mut("p2").unwrap().push(pasted_line.clone());
        ledger.did(Side::Outside, &old, &file);
        ledger.at_rest();
        pasted_line.id = Some("copy".into());
        seen.store.get_mut("p2").unwrap().push(pasted_line);
        let ends = ledger.two_texts_stay(&seen.store);
        let wanted = stay.then(|| ("p1".to_string(), "l3".to_string()));
        assert_eq!(ends, Vec::from_iter(wanted), "{cut} {typed} {pasted}");
        let stays = notice(line("p1"), What::LinesStay([EntityUri::block("l3")].into()));
        let back = notice(line("l3"), What::PutBack);
        let elsewhere = notice(line("p2"), stays.what.clone());
        let another = notice(line("l2"), What::PutBack);
        for told in [&stays, &back] {
            seen.notices = vec![told.clone()];
            let rules = rules(&seen, &ledger);
            let double = cut && pasted.contains("w3") && !stay;
            assert_eq!(rules.contains(&4), double, "{typed} {pasted}: {rules:?}");
            if cut && typed {
                assert_eq!(rules.contains(&7), !stay, "{told:?} {pasted}");
            }
        }
        assert_eq!(
            has_a_reason(&stays, &seen, &ledger),
            cut,
            "{typed} {pasted}"
        );
        for (notices, once) in [
            (vec![stays.clone()], Some(judge::BOTH_STAND[0])),
            (vec![back.clone()], Some(judge::BOTH_STAND[1])),
            (vec![], None),
            (vec![elsewhere], None),
            (vec![another], None),
            (vec![stays, back], None),
        ] {
            seen.notices = notices;
            assert_eq!(judge::told_once_that_it_stays("l3", "p1", &seen), once);
        }
    }
}

/// Assures that a line without a typed word stands two times only as the
/// parent of a typed line that is back with it, with one equal line at the
/// place of the paste and its own PutBack (TYPEDMOVE1987).
#[test]
fn the_parent_of_a_typed_line_stands_two_times_only_with_its_child_and_its_notice() {
    let back = notice(line("l1"), What::PutBack);
    let stays = notice(line("p1"), What::LinesStay([EntityUri::block("l1")].into()));
    let told = [
        (vec![back.clone()], true),
        (vec![], false),
        (vec![stays.clone()], false),
        (vec![back.clone(), stays], false),
    ];
    let mut right_ones = 0;
    for form in 0..16 {
        let [typed, child_back, one_paste, same_text] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        for (notices, once) in &told {
            let (mut seen, mut ledger) = sound();
            let old = seen.store.clone();
            if typed {
                let mut new = old.clone();
                new.get_mut("p1").unwrap()[1].text = "w2 w8".into();
                ledger.did(Side::Holon, &old, &new);
                both_sides(&mut seen, 1, "w2 w8");
                seen.notices.push(notice(line("l2"), What::PutBack));
            }
            let mut file = old.clone();
            let mut pasted: Vec<_> = file.get_mut("p1").unwrap().drain(..2).collect();
            if !same_text {
                pasted[0].text = "w1 w3".into();
            }
            file.get_mut("p2").unwrap().extend(pasted.clone());
            ledger.did(Side::Outside, &old, &file);
            ledger.at_rest();
            for l in &mut pasted {
                l.id = l.id.as_ref().map(|id| format!("copy-{id}"));
            }
            if !one_paste {
                pasted.push(Line {
                    id: Some("second".into()),
                    ..pasted[0].clone()
                });
            }
            seen.store.get_mut("p2").unwrap().extend(pasted);
            if !child_back {
                seen.store.get_mut("p1").unwrap().remove(1);
            }
            seen.notices.extend(notices.clone());
            let what = format!("{typed} {child_back} {one_paste} {same_text} {notices:?}");
            assert_eq!(
                judge::can_come_for_a_time(&back, &ledger),
                typed,
                "{what}"
            );
            _ = ledger.two_texts_stay(&seen.store);
            let count = ledger.parents_stay(&seen.store, |id, page| {
                judge::told_once_that_it_stays(id, page, &seen) == Some(judge::BOTH_STAND[1])
            });
            let right = typed && child_back && one_paste && same_text && *once;
            right_ones += count;
            assert_eq!(count, u64::from(right), "{what}");
            let rules = rules(&seen, &ledger);
            assert_eq!(rules.contains(&4), !right, "{what}: {rules:?}");
        }
    }
    assert_eq!(right_ones, 1);
}

/// Assures that the notice about an older text needs an older text.
#[test]
fn an_older_text_has_its_notice_only_when_a_person_pasted_one() {
    for (text, older) in [("w3", false), ("w2", true)] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut cut = old.clone();
        let mut back = cut.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Outside, &old, &cut);
        back.text = text.into();
        let mut pasted = cut.clone();
        pasted.get_mut("p1").unwrap().push(back);
        ledger.did(Side::Outside, &cut, &pasted);
        seen.notices = vec![notice(line("l3"), What::Overruled(Overruled::OldText))];
        assert_eq!(has_a_reason(&seen.notices[0], &seen, &ledger), older);
        ledger.at_rest();
        ledger.accept(&seen.store);
        assert_eq!(has_a_reason(&seen.notices[0], &seen, &ledger), older);
    }
}

/// Assures that a cut line takes a word of Holon with it only when the person
/// does not paste an older text of the line, or when a stop took the word out
/// of the store and Holon did not read it again before the cut.
#[test]
fn an_older_text_that_a_person_pastes_removes_no_word() {
    /// A stop before the cut: with the store that the next start finds.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Stop {
        NoStop,
        BeforeTheCut { kept: bool, read_again: bool },
        AfterTheCut,
    }
    use Stop::*;
    let before = |kept, read_again| BeforeTheCut { kept, read_again };
    for (pasted, removed_again, stop, wanted) in [
        (false, false, NoStop, false),
        (true, false, NoStop, true),
        (true, true, NoStop, false),
        (true, false, AfterTheCut, false),
        (true, false, before(false, false), false),
        (true, false, before(false, true), true),
        (true, false, before(true, false), true),
    ] {
        let (mut seen, mut ledger) = sound();
        let mut old = seen.store.clone();
        let new = old.clone();
        old.get_mut("p1").unwrap()[2].text = "w3 w7".into();
        ledger.did(Side::Holon, &new, &old);
        if let BeforeTheCut { kept, read_again } = stop {
            ledger.crash(&old, if kept { &old } else { &new }, &old);
            ledger.store_has(|| if read_again { old.clone() } else { new.clone() });
        }
        let mut cut = old.clone();
        let line = cut.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Outside, &old, &cut);
        if stop == AfterTheCut {
            ledger.crash(&old, &new, &cut);
        }
        let mut there = cut.clone();
        if pasted {
            let back = Line {
                text: "w3".into(),
                ..line.clone()
            };
            there.get_mut("p2").unwrap().push(back);
            ledger.did(Side::Outside, &cut, &there);
            let stands = wanted || removed_again;
            let lacks = [u64::from(stands), u64::from(!stands)];
            assert_eq!(ledger.moved_with_old_texts(&[line], &there), lacks);
        }
        if removed_again {
            ledger.did(Side::Outside, &there, &cut);
        }
        seen.store = if removed_again { cut } else { there };
        let lost = rules(&seen, &ledger).contains(&1);
        assert_eq!(lost, wanted, "{pasted} {removed_again} {stop:?}");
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
fn a_place_is_overruled_without_a_change_of_holon_only_for_a_paste_below_itself() {
    let (mut seen, mut ledger) = sound();
    seen.notices = vec![notice(line("l3"), What::Overruled(Overruled::Place))];
    assert_eq!(rules(&seen, &ledger), [7]);
    ledger.pasted_below_itself.insert("l3".into());
    assert_eq!(rules(&seen, &ledger), [0; 0]);
    seen.notices = vec![notice(line("l3"), What::Overruled(Overruled::OldText))];
    assert_eq!(rules(&seen, &ledger), [7], "only the place");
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

/// All inputs of CHILDSTAYS1987. l2 stands below l1, and l3 beside it.
#[test]
fn two_orders_may_differ_by_a_told_line_below_one_with_a_typed_word() {
    for form in 0..32 {
        let [typed, stays, below, unchanged, told] = [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        if typed {
            files.holon_edit("p1", Op::Append, 0).unwrap();
        }
        let (at, child) = if below { (1, "l2") } else { (2, "l3") };
        if !unchanged {
            files.holon_edit("p1", Op::Append, at).unwrap();
        }
        files.edit("a.outline", Op::Delete, 0).unwrap();
        if !below {
            files.edit("a.outline", Op::Delete, 0).unwrap();
        }
        let mut with = files.seen();
        let lines = [EntityUri::block(child)].into();
        (with.notices).extend(told.then(|| notice(line("p1"), What::LinesStay(lines))));
        let mut without = Seen {
            store: with.store.clone(),
            ..Seen::default()
        };
        let gone =
            |l: &Line| l.id.as_deref() == Some(child) || !stays && l.id.as_deref() == Some("l1");
        without.store.get_mut("p1").unwrap().retain(|l| !gone(l));
        without.files.clone_from(&with.files);
        without.find_cuts(&files.ledger);
        for (x, y) in [(&with, &without), (&without, &with)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::BELOW_A_TYPED_WORD));
            assert_eq!(excused, form == 31, "{form}: {same:?}");
            assert_eq!(same.is_err(), form != 31, "{form}: {same:?}");
        }
    }
}

/// Holon wrote p1 over the file of p2, and only one of two orders has the copy.
/// The four conditions are all inputs.
#[test]
fn two_orders_may_differ_by_the_told_copy_of_a_deleted_page_beside_a_live_one() {
    for form in 0..16 {
        let [lives, deleted, unchanged, told] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let end = |copy: bool| {
            let mut files = Files::new(false, &[0]);
            let [old, mut off] =
                ["a.outline", "b.outline"].map(|f| files.disk.text(f).unwrap().to_string());
            if !unchanged {
                off = off.replace("w4", "w4 w9");
            }
            files.file_came_off("a.outline", &old, &off);
            files.lose_file("b.outline");
            if !lives {
                files.delete_page("p1").unwrap();
            }
            if copy {
                files.copy_came(off.clone());
            }
            if deleted {
                files.delete_page("p2").unwrap();
            }
            let mut seen = files.seen();
            if copy {
                let at = "a.kept-1.outline";
                seen.kept.insert(at.into(), off);
                let what = What::KeptCopy {
                    at: path(at),
                    lost: Vec::new(),
                };
                seen.notices
                    .extend(told.then(|| notice(About::File(path(at)), what)));
            }
            seen
        };
        let (with, without) = (end(true), end(false));
        for (x, y) in [(&with, &without), (&without, &with)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::DELETED_COPY));
            assert_eq!(excused, form == 15, "{form}: {same:?}");
            // The words of a page that lives, or of a copy that nobody is
            // told of, are no difference between the orders.
            let differs = told && (deleted || !unchanged);
            assert_eq!(same.is_err(), differs && form != 15, "{form}: {same:?}");
        }
    }
}

#[test]
fn rule_9_the_jobs_do_not_end() {
    let (mut seen, ledger) = sound();
    seen.one_job_each = false;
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
    let told = |of| vec![notice(page(of), What::NoFile(gone_with_news()))];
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

/// The person cuts a line of a row of four and pastes it. Holon deleted `gone`.
#[test]
fn a_deleted_line_can_go_only_when_the_shortest_reading_did_not_move_it() {
    for (order, gone, can_go) in [
        ([1, 0, 2, 3], 0, false),
        ([1, 0, 2, 3], 1, false),
        ([2, 0, 1, 3], 0, true),
        ([1, 0, 2, 3], 2, true),
        ([1, 2, 3, 0], 0, false),
        ([1, 2, 3, 0], 1, true),
        ([3, 0, 1, 2], 3, false),
    ] {
        let line = |n: usize| Line {
            id: Some(format!("m{n}")),
            depth: 0,
            text: format!("w{}", n + 20),
        };
        let page = |lines: Vec<Line>| View::from([("p1".to_string(), lines)]);
        let start = page((0..4).map(line).collect());
        let mut without = start.clone();
        without.get_mut("p1").unwrap().remove(gone);
        let mut deleted = Ledger::default();
        deleted.did(Side::Holon, &start, &without);
        let mut cut = start.clone();
        cut.get_mut("p1").unwrap().remove(gone);
        deleted.did(Side::Outside, &start, &cut);
        deleted.did(Side::Outside, &cut, &page(order.map(line).to_vec()));
        let id = format!("m{gone}");
        assert_eq!(
            deleted.only_neighbours_moved(&id),
            can_go,
            "{order:?}, {id}"
        );
        let word = format!("w{}", gone + 20);
        assert_eq!(deleted.word_beside_a_move(&word), can_go, "{order:?}, {id}");
        let mut alive = Ledger::default();
        alive.did(Side::Outside, &start, &page(order.map(line).to_vec()));
        assert!(!alive.only_neighbours_moved(&id), "Holon deleted nothing");
    }
}

/// A line that goes along with the moved one above it can live with a notice,
/// but not one that Holon deleted while no line moved.
#[test]
fn only_a_line_that_went_along_has_a_reason_to_live() {
    for moves in [true, false] {
        let line = |n: usize, depth| Line {
            id: Some(format!("m{n}")),
            depth,
            text: format!("w{}", n + 20),
        };
        let page = |lines: &[Line]| View::from([("p1".to_string(), lines.to_vec())]);
        let start = page(&[line(0, 0), line(1, 1), line(2, 0)]);
        let mut ledger = Ledger::default();
        ledger.did(Side::Holon, &start, &page(&[line(0, 0), line(2, 0)]));
        if moves {
            let moved = page(&[line(2, 0), line(0, 0), line(1, 1)]);
            ledger.did(Side::Outside, &start, &moved);
        }
        ledger.at_rest();
        assert_eq!(ledger.contested("m1"), moves);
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

/// Holon deleted p1 too. The rule of the file of a page that went is met only
/// while the question about the emptied file stands.
#[test]
fn the_emptied_file_of_a_deleted_page_stays_only_while_holon_asks() {
    for (emptied, told, asks) in [
        (true, true, true),
        (true, true, false),
        (true, false, false),
        (false, true, true),
    ] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        seen.store.remove("p1");
        ledger.did(Side::Holon, &old, &seen.store);
        if emptied {
            let mut new = old.clone();
            new.insert("p1".into(), Vec::new());
            ledger.did(Side::Outside, &old, &new);
            lines_of(&mut seen, "a.outline").clear();
        }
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
        let stays = emptied && told && asks;
        let broken = rules(&seen, &ledger);
        assert_eq!(broken.contains(&6), !stays, "{emptied} {told} {asks}: {broken:?}");
    }
}

/// Holon deleted p1, and l6 of p2 went into the file of p1. Its id may go only
/// with this page and only when one told copy has its words.
#[test]
fn the_id_of_a_line_goes_with_the_deleted_page_only_beside_a_told_copy_of_it() {
    let good = (true, Side::Outside, Some("w6"), true);
    for case in [
        good,
        (false, good.1, good.2, good.3),
        (good.0, Side::Holon, good.2, good.3),
        (good.0, good.1, None, good.3),
        (good.0, good.1, Some("w5"), good.3),
        (good.0, good.1, good.2, false),
    ] {
        let (deleted, by, copy, told) = case;
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let is_l6 = |line: &Line| line.id.as_deref() == Some("l6");
        seen.store.get_mut("p2").unwrap().retain(|line| !is_l6(line));
        lines_of(&mut seen, "b.outline").retain(|line| !is_l6(line));
        if deleted {
            let mut without = old.clone();
            without.remove("p1");
            ledger.did(Side::Holon, &old, &without);
            seen.store.remove("p1");
            seen.files.remove("a.outline");
        }
        let mut new = old.clone();
        let at = old["p2"].iter().position(is_l6).unwrap();
        let line = new.get_mut("p2").unwrap().remove(at);
        new.get_mut("p1").unwrap().push(line);
        ledger.did(by, &old, &new);
        assert_eq!(Vec::from_iter(&ledger.tokens["l6"].at), ["p1"], "{case:?}");
        let kept = "a.kept-1.outline";
        if let Some(word) = copy {
            seen.kept.insert(kept.into(), format!("#+ID: p1\n- {word}\n"));
        }
        let what = What::KeptCopy {
            at: path(kept),
            lost: Vec::new(),
        };
        seen.notices = Vec::from_iter(told.then(|| notice(About::File(path(kept)), what)));
        let broken = rules(&seen, &ledger);
        assert_eq!(broken.contains(&5), case != good, "{case:?}: {broken:?}");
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
        (true, false, false, vec![2, 5]),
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

/// CUTINSLOT1987: a person moves l3 from p1 to p2. Two lines are right only
/// when the cut came after the last look of Holon and before its write.
#[test]
fn a_cut_line_is_double_only_when_the_cut_stands_in_a_slot() {
    for form in 0..4 {
        let [expected, off] = [1, 2].map(|bit| form & bit != 0);
        let (mut seen, mut ledger, line) = cut_and_read();
        let copy = Line {
            id: Some("copy".into()),
            ..line.clone()
        };
        seen.store.get_mut("p1").unwrap().push(line.clone());
        seen.store.get_mut("p2").unwrap().push(copy);
        let of = |has: bool| Vec::from_iter(has.then(|| line.clone()));
        ledger.cut_while_written("p1", &of(expected), &of(off));
        let right = expected && !off;
        assert_eq!(ledger.stays_double(&seen.store), u64::from(right), "{form}");
        assert_eq!(rules(&seen, &ledger).contains(&4), !right, "{form}");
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
fn a_value_goes_with_the_original_only_when_holon_deleted_it_and_a_notice_names_the_copy() {
    for form in 0..32 {
        let [copied, in_holon, gone, own_note, value] = [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        if copied {
            let copy = seen.store["p1"][2..].to_vec();
            let mut with = seen.store.clone();
            with.get_mut("p2").unwrap().extend(copy.clone());
            ledger.second_made(&copy);
            ledger.did(Side::Outside, &seen.store, &with);
        }
        if gone {
            let side = if in_holon { Side::Holon } else { Side::Outside };
            removed(&mut ledger, side, "l3");
        }
        if !value {
            seen.hidden.remove("l3").unwrap();
        }
        let about = if own_note { "l3" } else { "p2" };
        seen.notices = vec![notice(line(about), What::Overruled(Overruled::Life))];
        let went = judge::value_went_with_the_original("l3", &seen, &ledger);
        assert_eq!(went, form == 15, "{form}");
    }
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

#[test]
fn a_file_waits_for_its_title_only_while_its_own_call_hangs() {
    for (hung, at, end) in [
        (Some("a.outline"), "a.outline", vec![]),
        (Some("b.outline"), "a.outline", vec![NAME, 7]),
        (None, "a.outline", vec![NAME, 7]),
        (Some("b.outline"), "b.outline", vec![NAME]),
    ] {
        let (mut seen, mut ledger) = sound();
        seen.files.get_mut("a.outline").unwrap().title = Some("b".into());
        ledger.hung = Vec::from_iter(hung.map(|file| Some(file.to_string())));
        let what = What::WriteWaits(Reason("TakeIn hangs".into()));
        seen.notices = vec![notice(About::File(path(at)), what)];
        assert_eq!(rules(&seen, &ledger), end, "{hung:?} {at}");
    }
}

#[test]
fn a_vault_is_unreadable_only_while_a_call_hangs() {
    for (hung, why, end) in [
        (vec![None], "Scan hangs", vec![]),
        (vec![], "Scan hangs", vec![7]),
        (vec![None], "no permission", vec![7]),
    ] {
        let (mut seen, mut ledger) = sound();
        seen.notices = vec![notice(About::Vault, What::CannotRead(Reason(why.into())))];
        ledger.hung = hung.clone();
        ledger.hung_listing = !hung.is_empty();
        assert_eq!(rules(&seen, &ledger), end, "{hung:?} {why}");
    }
}

#[test]
fn a_write_waits_only_for_the_call_that_failed() {
    let of = |file: &str| Some(file.to_string());
    for (failed, why, holds) in [
        (Some((of("a.outline"), "no space".into())), "no space", true),
        (Some((None, "no space".into())), "no space", true),
        (
            Some((of("b.outline"), "no space".into())),
            "no space",
            false,
        ),
        (
            Some((of("a.outline"), "no space".into())),
            "no answer",
            false,
        ),
        (None, "no space", false),
    ] {
        let (mut seen, mut ledger) = known();
        let what = What::WriteWaits(Reason(why.into()));
        seen.notices = vec![notice(About::File(path("a.outline")), what)];
        ledger.failed = Vec::from_iter(failed.clone());
        let end = if holds { vec![] } else { vec![7] };
        assert_eq!(rules(&seen, &ledger), end, "{failed:?} {why}");
    }
}

/// Rule 10.
#[test]
fn the_vault_cannot_be_read_only_while_a_listing_hangs() {
    for (listing, why, holds) in [
        (true, "Scan hangs", true),
        (false, "Scan hangs", false),
        (true, "no such folder", false),
    ] {
        let (seen, mut ledger) = known();
        ledger.hung = vec![None];
        ledger.hung_listing = listing;
        let told = notice(About::Vault, What::CannotRead(Reason(why.into())));
        assert_eq!(
            judge::has_a_reason(&told, &seen, &ledger),
            holds,
            "{listing} {why}"
        );
    }
}

#[test]
fn a_record_is_not_saved_only_after_a_call_that_failed() {
    let of = |file: &str| Some(file.to_string());
    for (failed, why, holds) in [
        (Some((of("a.outline"), "no space".into())), "no space", true),
        (Some((None, "no space".into())), "no space", true),
        (Some((None, "no space".into())), "no answer", false),
        (None, "no space", false),
    ] {
        let (mut seen, mut ledger) = known();
        let what = What::RecordNotSaved(Reason(why.into()));
        seen.notices = vec![notice(About::Vault, what)];
        ledger.failed = Vec::from_iter(failed.clone());
        let end = if holds { vec![] } else { vec![7] };
        assert_eq!(rules(&seen, &ledger), end, "{failed:?} {why}");
    }
}

/// Rule 10.
#[test]
fn a_second_file_is_told_only_after_both_were_read() {
    let (mut seen, mut ledger) = known();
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
        assert_eq!(
            judge::read_both(&told, &seen, &ledger),
            holds,
            "{home:?} {copy:?}"
        );
    }
    // A text without an id: only as the file of the page of the copy, and read.
    let no_id = a.replacen("#+ID: p1\n", "", 1);
    assert_ne!(no_id, a);
    for (is_of, read, holds) in [
        (Some("p1"), true, true),
        (Some("p2"), true, false),
        (None, true, false),
        (Some("p1"), false, false),
    ] {
        ledger.adopted = is_of
            .map(|page| ("a.outline".to_string(), page.to_string()))
            .into_iter()
            .collect();
        seen.known = [("c.outline".to_string(), a.clone())].into();
        if read {
            seen.known.insert("a.outline".into(), no_id.clone());
        }
        assert_eq!(
            judge::read_both(&told, &seen, &ledger),
            holds,
            "{is_of:?} {read}"
        );
    }
}

/// Rule 10, all inputs: the event waits, the copy has another text, the file
/// beside it is the one of the page, and both named the page when Holon read
/// them.
#[test]
fn a_copy_that_changed_is_told_only_until_an_event_or_a_read_can_say_so() {
    for form in 0..16 {
        let [waits, changed, is_home, named] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let text = seen.known["a.outline"].clone();
        let other = seen.files["b.outline"].clone();
        let read = if named { &text } else { &other.text };
        seen.known.insert("c.outline".into(), read.clone());
        let mut now = if changed == named {
            other
        } else {
            seen.files["a.outline"].clone()
        };
        now.page = None;
        seen.files.insert("c.outline".into(), now);
        if waits {
            seen.untold.insert("c.outline".into());
        }
        if !is_home {
            ledger.copies.insert("a.outline".into());
        }
        let home = path("a.outline");
        let what = What::Refused(Cause::SecondFile { home });
        let told = notice(About::File(path("c.outline")), what);
        assert_eq!(has_a_reason(&told, &seen, &ledger), form == 15, "{form}");
    }
}

/// Rule 10, all inputs: which page each of the two files names now, and where
/// Holon wrote over the file of another page.
#[test]
fn a_file_is_second_beside_the_one_that_holon_wrote_over_another_page() {
    let paths = [None, Some("b.outline"), Some("d.outline")];
    let pages = [None, Some("p1"), Some("p2")];
    for form in 0..27 {
        let (over, of_copy, of_home) = (paths[form % 3], pages[form / 3 % 3], pages[form / 9]);
        let (mut seen, mut ledger) = known();
        let mut names = |file: &str, page: Option<&str>| {
            let mut it = seen.files["b.outline"].clone();
            it.page = Some((page.map(String::from), Vec::new()));
            seen.files.insert(file.into(), it);
        };
        names("c.outline", of_copy);
        names("b.outline", of_home);
        if let Some(over) = over {
            let came = (over.to_string(), "p1".to_string());
            ledger.off_with_another_page.insert("off".into(), came);
        }
        let home = path("b.outline");
        let what = What::Refused(Cause::SecondFile { home });
        let told = notice(About::File(path("c.outline")), what);
        let right = over == Some("b.outline") && of_copy.is_some() && of_copy == of_home;
        assert_eq!(
            has_a_reason(&told, &seen, &ledger),
            right,
            "{over:?} {of_copy:?} {of_home:?}"
        );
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
    let (mut seen, ledger) = known();
    seen.never_listed.insert("f/x".into());
    seen.closed.insert("f".into());
    seen.notices = vec![cannot_read("f")];
    assert_eq!(rules(&seen, &ledger), [0; 0], "the folder tells it");
    seen.notices.push(cannot_read("f/x"));
    assert_eq!(rules(&seen, &ledger), [0; 0]);
    seen.notices[1] = notice(About::File(path("f/x")), What::SyncConflictFile);
    assert_eq!(rules(&seen, &ledger), [7]);
    // A folder that opened again shows its files.
    seen.closed.clear();
    seen.notices.clear();
    assert_eq!(rules(&seen, &ledger), [12], "no folder is closed");
    seen.closed.insert("g".into());
    seen.notices = vec![cannot_read("g")];
    assert_eq!(rules(&seen, &ledger), [12], "another folder is closed");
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

/// Assures that a page that Holon cannot write is never silent.
#[test]
fn an_unreadable_file_that_lacks_a_change_of_holon_has_one_notice() {
    for told in 0..3 {
        for lacks in ["nothing", "a line", "the title"] {
            let (mut seen, mut ledger) = known();
            ledger.unreadable.insert("b.outline".into());
            seen.notices = vec![cannot_read("b.outline"); told];
            match lacks {
                "a line" => _ = lines_of(&mut seen, "b.outline").remove(0),
                "the title" => {
                    seen.files.get_mut("b.outline").unwrap().title = Some("old".into());
                }
                _ => {}
            }
            let silent = lacks != "nothing" && told != 1;
            let end = if silent { vec![2] } else { vec![] };
            assert_eq!(rules(&seen, &ledger), end, "{lacks}, {told} notices");
        }
    }
    // The notice of its closed folder is enough, also beside one of the file.
    for (closed, file_too, silent) in [("f", false, false), ("f", true, false), ("g", false, true)]
    {
        let (mut seen, mut ledger) = known();
        let file = seen.files.remove("b.outline").unwrap();
        seen.files.insert("f/b.outline".into(), file);
        lines_of(&mut seen, "f/b.outline").remove(0);
        ledger.unreadable.insert("f/b.outline".into());
        seen.closed.insert(closed.into());
        seen.notices = vec![cannot_read(closed)];
        seen.notices
            .extend(file_too.then(|| cannot_read("f/b.outline")));
        let red = rules(&seen, &ledger).contains(&2);
        assert_eq!(red, silent, "{closed} {file_too}");
    }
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
fn a_page_without_a_file_waits_only_for_a_told_file_that_is_read_later() {
    for (went, told, later, end) in [
        (true, true, true, vec![]),
        (true, true, false, vec![2, 6]),
        (true, false, true, vec![2, 6, 12]),
        (false, true, true, vec![2]),
    ] {
        let (mut seen, mut ledger) = known();
        ledger.unreadable.insert("b.outline".into());
        if later {
            seen.placeholders.insert("b.outline".into());
        }
        seen.files.remove("a.outline");
        if went {
            let mut new = seen.store.clone();
            new.remove("p1");
            ledger.did(Side::Outside, &seen.store, &new);
            ledger.taken.insert("p1".into());
            ledger.gone_beside_unreadable.insert("p1".into());
        }
        seen.notices = Vec::from_iter(told.then(|| match later {
            true => notice(About::File(path("b.outline")), What::NotOnThisDisk),
            false => cannot_read("b.outline"),
        }));
        assert_eq!(rules(&seen, &ledger), end, "{went} {told} {later}");
    }
}

/// UNREADABLE: a new file without an id, all cases.
#[test]
fn a_new_file_has_no_page_only_while_it_is_told_as_unreadable() {
    for (unreadable, told) in [(true, true), (true, false), (false, true), (false, false)] {
        let (mut seen, mut ledger) = known();
        let mut file = seen.files["a.outline"].clone();
        file.text = "w9".into();
        file.page = Some((None, Vec::new()));
        seen.files.insert("c.outline".into(), file);
        if unreadable {
            ledger.unreadable.insert("c.outline".into());
        }
        seen.notices = Vec::from_iter(told.then(|| cannot_read("c.outline")));
        let red = rules(&seen, &ledger);
        assert_eq!(
            red.contains(&2),
            !(unreadable && told),
            "{unreadable} {told}: {red:?}"
        );
    }
}

/// UNREADABLE: p1 is out of the store, and nobody can read a file.
#[test]
fn a_page_goes_beside_an_unread_file_only_with_one_told_copy() {
    // `deleted`: its file went beside the one of p2. Else its own file stands
    // and is the one that nobody can read.
    for (deleted, copies, told, end) in [
        (true, 1, true, vec![]),
        (true, 1, false, vec![1]),
        (true, 0, true, vec![1]),
        (true, 2, true, vec![1]),
        (false, 1, true, vec![]),
        (false, 0, true, vec![2, 5]),
    ] {
        let (mut seen, mut ledger) = known();
        let unread = if deleted { "b.outline" } else { "a.outline" };
        ledger.unreadable.insert(unread.into());
        ledger.gone_beside_unreadable.insert("p1".into());
        let text = seen.files["a.outline"].text.clone();
        let before = seen.store.clone();
        seen.store.remove("p1");
        seen.titles.remove("p1");
        if deleted {
            seen.files.remove("a.outline");
            ledger.did(Side::Outside, &before, &seen.store);
            ledger.taken.insert("p1".into());
            let beside = BTreeSet::from([unread.to_string()]);
            ledger.went_beside.insert("p1".into(), (1, beside));
        }
        seen.notices = vec![cannot_read(unread)];
        for n in 0..copies {
            let at = format!("a.kept-{n}.outline");
            seen.kept.insert(at.clone(), text.clone());
            if told {
                let what = What::KeptCopy {
                    at: path(&at),
                    lost: Vec::new(),
                };
                seen.notices.push(notice(page("p1"), what));
            }
        }
        let mut broken = rules(&seen, &ledger);
        broken.dedup();
        assert_eq!(broken, end, "{deleted} {copies} {told}");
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
        let came = ("a.outline".to_string(), "p2".to_string());
        ledger.off_with_another_page.insert(text.into(), came);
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
        let came = ("a.outline".to_string(), "p2".to_string());
        (ledger.off_with_another_page).extend(off.map(|text| (text, came)));
        assert_eq!(rules(&seen, &ledger), end);
    }
}

/// The three conditions are all inputs.
#[test]
fn a_renamed_file_is_refused_beside_its_old_path_and_the_new_file_there_is_told() {
    for form in 0..8 {
        let [renamed, without_id, told] = [1, 2, 4].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        let old = files.disk.text("a.outline").unwrap().to_string();
        if renamed {
            files.rename(&[("a.outline".into(), "c.outline".into())]);
        }
        files.disk.write_in_place("a.outline", &old);
        let head = if without_id { "" } else { "#+ID: p1\n" };
        let off = format!("{head}#+TITLE: a\n- w8\n");
        files.file_came_off("a.outline", &old, &off);
        let before = files.files_view();
        let mut after = before.clone();
        let typed = Line {
            id: None,
            depth: 0,
            text: "w8".into(),
        };
        after.insert(new_key("a.outline"), vec![typed]);
        files.ledger.did(Side::Outside, &before, &after);
        let mut seen = files.seen();
        let at = "a.kept-1.outline";
        seen.kept.insert(at.into(), off);
        let copy = What::KeptCopy {
            at: path(at),
            lost: Vec::new(),
        };
        let copy = notice(About::File(path(at)), copy);
        seen.notices = Vec::from_iter(told.then(|| copy.clone()));
        let home = path("a.outline");
        let refused = What::Refused(Cause::SecondFile { home });
        let refused = notice(About::File(path("c.outline")), refused);
        let holds = |notice| has_a_reason(notice, &seen, &files.ledger);
        assert_eq!(holds(&refused), renamed && without_id, "{form}");
        assert_eq!(holds(&copy), renamed && without_id, "{form}");
        // Only a told copy is a place where the person finds the new word.
        let red = rules(&seen, &files.ledger);
        assert_eq!(red.contains(&1), !told, "{form}: {red:?}");
        if renamed {
            files.ledger.names_now(&sound().0);
            files.ledger.named("p1", Side::Outside, "c");
            seen.notices.push(refused);
            let red = rules(&seen, &files.ledger);
            assert_eq!(red.contains(&NAME), form != 7, "{form}: {red:?}");
            seen.notices.pop();
            let red = rules(&seen, &files.ledger);
            assert!(red.contains(&NAME) || red.contains(&2), "{form}: {red:?}");
        }
    }
}

/// OLDCOPY1987: the refusal of a copy has a reason only while the file that it
/// names is there, also when it comes before the next rest.
#[test]
fn the_last_copy_is_not_refused_for_the_file_that_went() {
    let (mut seen, mut ledger) = known();
    let copy = seen.files["a.outline"].clone();
    seen.files.insert("c.outline".into(), copy);
    ledger.copies.insert("c.outline".into());
    let home = path("a.outline");
    let refused = notice(
        About::File(path("c.outline")),
        What::Refused(Cause::SecondFile { home }),
    );
    assert!(has_a_reason(&refused, &seen, &ledger.since_the_last_rest()));
    seen.files.remove("a.outline");
    ledger.only_the_copy_is_left("p1", "c.outline");
    assert!(!has_a_reason(
        &refused,
        &seen,
        &ledger.since_the_last_rest()
    ));
}

/// SLOTUNREAD1987: p1 went, and its text can be in a slot of p2 that nobody
/// can read.
#[test]
fn a_page_goes_beside_an_unread_slot_only_with_a_told_copy() {
    for (slot_told, copy, end) in [
        (true, true, vec![]),
        (true, false, vec![1]),
        (false, true, vec![12]),
    ] {
        let (mut seen, mut ledger) = known();
        let text = seen.files.remove("a.outline").unwrap().text;
        let before = seen.store.clone();
        seen.store.remove("p1");
        seen.titles.remove("p1");
        ledger.did(Side::Outside, &before, &seen.store);
        ledger.taken.insert("p1".into());
        ledger.gone_beside_unreadable.insert("p1".into());
        ledger.unread_slots.insert("s1".into(), "p2".into());
        ledger
            .went_beside
            .insert("p1".into(), (1, BTreeSet::from(["s1".to_string()])));
        if slot_told {
            let what = What::CannotRead(Reason("no permission".into()));
            seen.notices.push(notice(page("p2"), what));
        }
        if copy {
            seen.kept.insert("a.kept-1.outline".into(), text);
            let at = path("a.kept-1.outline");
            let what = What::KeptCopy {
                at,
                lost: Vec::new(),
            };
            seen.notices.push(notice(page("p1"), what));
        }
        let mut broken = rules(&seen, &ledger);
        broken.dedup();
        assert_eq!(broken, end, "{slot_told} {copy}");
        if slot_told && copy {
            ledger.unread_slots.clear();
            assert!(rules(&seen, &ledger).contains(&7), "the slot can be read");
        }
    }
}

/// The file of p2 went over the one of p1. The page p1 stays without a file
/// and without a notice of its own only while nobody can read what stands
/// there.
#[test]
fn a_page_stays_beside_a_file_that_nobody_can_read_only_at_its_own_path() {
    for form in 0..8 {
        let [unreadable, told, own] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let before = seen.store.clone();
        let mut after = before.clone();
        after.remove("p1");
        ledger.did(Side::Outside, &before, &after);
        let of_p2 = |f: &VaultFile| matches!(&f.page, Some((Some(p), _)) if p == "p2");
        let old = (seen.files.iter())
            .find(|(_, f)| of_p2(f))
            .unwrap()
            .0
            .clone();
        let file = seen.files.remove(&old).unwrap();
        if !own {
            seen.known.insert("a.outline".into(), file.text.clone());
        }
        seen.files.insert("a.outline".into(), file);
        if unreadable {
            ledger.unreadable.insert("a.outline".into());
        }
        seen.notices = Vec::from_iter(told.then(|| cannot_read("a.outline")));
        let broken = rules(&seen, &ledger);
        let good = unreadable && told && own;
        for rule in [2, 6] {
            assert_eq!(!broken.contains(&rule), good, "{form}: {broken:?}");
        }
    }
}

/// The four conditions are all inputs.
#[test]
fn a_notice_beside_a_file_that_came_off_needs_the_told_copy_of_it() {
    let text = "#+ID: p1\n#+TITLE: a\n- w1 <<l1>>\n";
    for form in 0..16 {
        let [told, whole, same_path, no_file] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let at = "b.kept-1.outline";
        seen.kept.insert(at.into(), text.into());
        let what = What::KeptCopy {
            at: path(at),
            lost: Vec::new(),
        };
        seen.notices = Vec::from_iter(told.then(|| notice(About::File(path(at)), what)));
        let off = if whole { text } else { "another text" };
        let came = if same_path { "b.outline" } else { "d.outline" };
        let came = (came.to_string(), "p1".to_string());
        ledger.off_with_another_page.insert(off.into(), came);
        if no_file {
            seen.files.remove("a.outline");
        }
        let home = path("b.outline");
        let second = notice(
            About::File(path("a.outline")),
            What::Refused(Cause::SecondFile { home }),
        );
        let replaced = |of: &str| {
            let by = EntityUri::block("p2");
            let at = path("a.outline");
            notice(page(of), What::NoFile(WhyNoFile::Replaced { by, at }))
        };
        let holds = |notice: &Notice| has_a_reason(notice, &seen, &ledger);
        assert_eq!(holds(&second), told && whole && same_path, "{form}");
        assert_eq!(holds(&replaced("p1")), told && whole && no_file, "{form}");
        assert!(!holds(&replaced("p2")), "{form}");
    }
}

/// All inputs: where the text is, which call hangs, and which one is told. The
/// calls are the write of a path and the look at the slot of a page.
#[test]
fn a_page_whose_file_holon_wrote_over_has_none_only_while_that_call_hangs() {
    let text = "#+ID: p1\n#+TITLE: a\n- w1 <<l1>>\n";
    let calls = [
        None,
        Some("b.outline"),
        Some("d.outline"),
        Some("p2"),
        Some("p3"),
    ];
    for form in 0..100 {
        let (slot, hung, told) = (form % 4, calls[form / 4 % 5], calls[form / 20]);
        let (mut seen, mut ledger) = known();
        let came = ("b.outline".to_string(), "p1".to_string());
        ledger.off_with_another_page.insert(text.into(), came);
        if slot & 1 != 0 {
            seen.slots.insert(text.into());
        }
        if slot & 2 != 0 {
            seen.slots.insert("another text".into());
        }
        match hung {
            Some(of) if of.ends_with(".outline") => ledger.hung.push(Some(of.into())),
            Some(of) => {
                ledger.hung_slots.insert(of.into());
            }
            None => {}
        }
        let reason = |call: &str| Reason(format!("{call} hangs"));
        let waits = |of: &str| match of.ends_with(".outline") {
            true => notice(About::File(path(of)), What::WriteWaits(reason("WriteOut"))),
            false => notice(page(of), What::CannotRead(reason("LookSlot"))),
        };
        seen.notices = told.map(waits).into_iter().collect();
        seen.files.remove("a.outline");
        let of_it = matches!(hung, Some("b.outline" | "p2")) && told == hung;
        let waits = |page| super::judge::waits_for_a_hanging_write(page, &seen, &ledger);
        assert_eq!(waits("p1"), slot & 1 != 0 && of_it, "{form}");
        assert!(!waits("p2"), "{form}");
        for (files, two) in [
            (vec!["a.outline", "b.outline"], true),
            (vec!["a.outline", "c.outline"], false),
            (vec!["a.outline", "b.outline", "c.outline"], false),
        ] {
            let files: Vec<String> = files.into_iter().map(String::from).collect();
            let undecided = super::judge::undecided_beside_a_hanging_write(&files, &seen, &ledger);
            assert_eq!(undecided, two && waits("p1"), "{form} {files:?}");
        }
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
        // A file that nobody can read is no reason by itself.
        let mut unread = ledger.clone();
        unread.gone_beside_unreadable.insert("p1".into());
        assert!(!judge::can_come_for_a_time(&going, &unread));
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

fn call(seen: &mut Seen, file: &str, name: &str) {
    seen.titles.insert("p1".into(), [name.into(), name.into()]);
    seen.files.get_mut(file).unwrap().title = Some(name.into());
}

#[test]
fn rule_11_the_name_of_a_page_and_its_file() {
    let (mut seen, ledger) = sound();
    call(&mut seen, "a.outline", "c");
    let mut called = ledger.clone();
    called.names_now(&sound().0);
    assert_eq!(rules(&seen, &called), [NAME], "nobody gave it this title");
    let mut behind = sound().0;
    behind.files.get_mut("a.outline").unwrap().title = Some("b".into());
    assert_eq!(
        rules(&behind, &ledger),
        [NAME],
        "the file shows another one"
    );
    called.named("p1", Side::Holon, "c");
    assert_eq!(rules(&seen, &called), [NAME], "its file has the old name");
    let file = seen.files.remove("a.outline").unwrap();
    seen.files.insert("c.outline".into(), file);
    assert_eq!(rules(&seen, &called), Vec::<u8>::new());
    let mut taken = notice(
        About::File(path("c.outline")),
        What::Refused(Cause::PathTaken {
            by: EntityUri::block("p2"),
        }),
    );
    seen.notices.push(taken.clone());
    assert_eq!(rules(&seen, &called), [7], "the file has the name");
    taken.about = About::File(path("a.outline"));
    seen.notices = vec![taken];
    let file = seen.files.remove("c.outline").unwrap();
    seen.files.insert("a.outline".into(), file);
    assert_eq!(
        rules(&seen, &called),
        Vec::<u8>::new(),
        "it waits for the name"
    );
}

/// All inputs of the rule: the records are lost, the notice tells the title
/// that Holon gave.
#[test]
fn rule_11_only_lost_records_and_a_notice_let_the_old_name_of_a_file_win() {
    use_org(true);
    let files = Files::new(true, &[0]);
    for form in 0..4 {
        let [lost, told] = [1, 2].map(|bit| form & bit != 0);
        let mut ledger = files.ledger.clone();
        let mut seen = files.seen();
        ledger.names_now(&seen);
        ledger.older_records = lost;
        ledger.named("p1", Side::Holon, "c");
        let old = What::OldTitle("c".into());
        let of_page = notice(About::Line(EntityUri::block("p1")), old);
        seen.notices.extend(told.then_some(of_page));
        let red = rules(&seen, &ledger).contains(&NAME);
        assert_eq!(red, form != 3, "{form}");
    }
    use_org(false);
}

/// Assures that two new names of one page have one end when Holon met both at
/// once: the name of Holon, and the other one in exactly one kept copy.
#[test]
fn rule_11_two_new_names_of_one_page() {
    for org in [false, true] {
        use_org(org);
        let files = Files::new(org, &[0]);
        let mut old = files.ledger.clone();
        old.names_now(&files.seen());
        // The new title and name, the wanted ones, whether the name goes into a
        // copy, whether a notice tells the title.
        for (title, name, [end_title, end_name], copy, note) in [
            ("c", "d", ["c", "c"], true, false),
            ("c", "c", ["c", "c"], false, false),
            ("c more", "c", ["c more", "c"], false, false),
            (
                "a more",
                "d",
                if org { ["d", "d"] } else { ["a more", "d"] },
                false,
                org,
            ),
        ] {
            let mut ledger = old.clone();
            ledger.named("p1", Side::Holon, title);
            ledger.named("p1", Side::Outside, name);
            let old_title = notice(
                About::Line(EntityUri::block("p1")),
                What::OldTitle(title.into()),
            );
            let end = |title: &str, name: &str, copies: usize| {
                let mut seen = files.seen();
                call(&mut seen, "a.outline", title);
                let file = seen.files.remove("a.outline").unwrap();
                let home = format!("{name}.outline");
                for n in 0..copies {
                    let at = path(&format!("d.kept-{n}.outline"));
                    seen.kept.insert(at.as_str().into(), file.text.clone());
                    let what = What::KeptCopy {
                        at: at.clone(),
                        lost: Vec::new(),
                    };
                    seen.notices.push(notice(About::File(at), what));
                }
                seen.files.insert(home, file);
                seen.notices.extend(note.then(|| old_title.clone()));
                seen
            };
            let what = format!("{org} {title} {name}");
            let copies = usize::from(copy);
            let right = end(end_title, end_name, copies);
            let broken = judge(&right, &ledger, &mut Excused::new());
            assert_eq!(broken, [], "{what}");
            let mut other = right.clone();
            other.notices.retain(|n| *n != old_title);
            if note {
                assert_eq!(rules(&other, &ledger), [NAME], "{what}: no notice");
                other.notices = vec![old_title.clone(); 2];
                assert_eq!(rules(&other, &ledger), [NAME], "{what}: two notices");
                let mut later = ledger.clone();
                later.accept(&right.store);
                later.names_now(&right);
                assert_eq!(rules(&right, &later), [0; 0], "{what}: it stays");
                other.notices.clear();
                assert_eq!(rules(&other, &later), [NAME], "{what}: it went");
            } else {
                other.notices.push(old_title.clone());
                assert_eq!(rules(&other, &ledger), [7], "{what}: a notice of nothing");
            }
            for joined in ["c d", "a"] {
                let red = rules(&end(joined, file_name(joined), copies), &ledger);
                assert!(red.contains(&NAME), "{what} ends as {joined}: {red:?}");
            }
            if copy {
                let mut newer = old.clone();
                newer.named("p1", Side::Outside, name);
                assert!(!newer.name_was_taken_in("p1", "a"), "{what}");
                let mut at_once = newer.clone();
                assert!(newer.name_was_taken_in("p1", name), "{what}");
                newer.named("p1", Side::Holon, title);
                at_once.named("p1", Side::Holon, title);
                let gone = end(end_title, end_name, 0);
                assert_eq!(rules(&gone, &newer), [0; 0], "{what}: the newer title");
                assert_eq!(rules(&gone, &at_once), [NAME], "{what}: not taken in");
                for copies in [0, 2] {
                    let red = rules(&end(end_title, end_name, copies), &ledger);
                    assert!(red.contains(&NAME), "{what} with {copies} copies: {red:?}");
                }
            }
        }
    }
    use_org(false);
}

/// Assures that two new names stand beside each other only while a call of this
/// file hangs, and that a name of nobody stays red.
#[test]
fn two_new_names_wait_for_each_other_only_while_a_call_of_the_file_hangs() {
    for (org, hung, title, right) in [
        (false, Some("d.outline"), "a more", true),
        (true, Some("d.outline"), "a more", true),
        (true, Some("b.outline"), "a more", false),
        (true, None, "a more", false),
        (true, Some("d.outline"), "e", false),
    ] {
        use_org(org);
        let files = Files::new(org, &[0]);
        let (mut seen, mut ledger) = (files.seen(), files.ledger.clone());
        ledger.names_now(&seen);
        ledger.named("p1", Side::Holon, "a more");
        ledger.named("p1", Side::Outside, "d");
        call(&mut seen, "a.outline", title);
        let mut file = seen.files.remove("a.outline").unwrap();
        file.title = Some("a".into());
        seen.files.insert("d.outline".into(), file);
        let why = What::WriteWaits(Reason("TakeIn hangs".into()));
        seen.notices = vec![notice(About::File(path("d.outline")), why)];
        ledger.hung = Vec::from_iter(hung.map(|file| Some(file.to_string())));
        let red = rules(&seen, &ledger);
        let what = format!("{org} {hung:?} {title}: {red:?}");
        assert_eq!(red.is_empty(), right, "{what}");
        assert_eq!(red.contains(&NAME), !right, "{what}");
    }
    use_org(false);
}

/// Assures that a read of the old path that hangs keeps only the page that had
/// this path, also after another read found the path empty.
#[test]
fn a_read_of_an_old_path_that_hangs_is_of_the_page_that_left_it() {
    let files = Files::new(false, &[0]);
    let mut ledger = files.ledger.clone();
    ledger.names_now(&files.seen());
    let page = |stem: &str| ledger.page_called(stem);
    assert_eq!(page("a").as_deref(), Some("p1"));
    assert_eq!(page("b").as_deref(), Some("p2"));
    assert_eq!(page("d"), None);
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

/// Only a page of Holon that has no file, with the name of the path, can become
/// one with the new file.
#[test]
fn a_new_file_becomes_one_only_with_a_page_without_a_file_that_has_its_path() {
    for (title, one) in [("c", true), ("d", false)] {
        for file_first in [false, true] {
            let mut files = Files::new(false, &[0]);
            let new = |files: &mut Files| files.new_file("c.outline", None).unwrap();
            if file_first {
                new(&mut files);
            }
            let place = files.store.mem.last_place();
            let (writes, _) = files.page_with(title, &[0], place);
            files.holon(&writes).unwrap();
            files.pages_at_new_files();
            if !file_first {
                new(&mut files);
            }
            assert_eq!(files.ledger.has_path("c.outline", "p3"), one, "{title}");
            assert!(!files.ledger.has_path("c.outline", "p1"));
        }
    }
    // The page of this path has a file.
    let mut files = Files::new(false, &[0]);
    files.rename(&[("a.outline".into(), "f/a.outline".into())]);
    files.new_file("a.outline", None);
    assert!(!files.ledger.has_path("a.outline", "p1"));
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

/// When a notice comes that tells what a person took out.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Comes {
    AtOnce,
    /// It was told before the rest, and stands.
    StillStands,
    AfterARest,
    /// The first notice about it went.
    Again,
    BesideTheFirst,
}

impl Comes {
    const ALL: [Comes; 5] = [
        Comes::AtOnce,
        Comes::StillStands,
        Comes::AfterARest,
        Comes::Again,
        Comes::BesideTheFirst,
    ];

    fn happens(self, notice: &Notice, seen: &Seen, ledger: &mut Ledger) {
        let news = news_in(notice, seen, ledger);
        match self {
            Comes::AtOnce => {}
            Comes::StillStands => {
                ledger.told(&news, &notice.about);
                ledger.notices_are(std::slice::from_ref(notice));
                ledger.accept(&seen.store);
            }
            Comes::AfterARest => ledger.accept(&seen.store),
            Comes::Again => {
                ledger.told(&news, &notice.about);
                ledger.notices_are(&[]);
            }
            Comes::BesideTheFirst => ledger.told(&news, &About::Vault),
        }
    }

    fn is_news(self) -> bool {
        matches!(self, Comes::AtOnce | Comes::StillStands)
    }
}

/// A word that a person typed in Holon hinders no note about a line that went
/// from the file; any other word does, and so does a line that did not go, or
/// one that was told already.
#[test]
fn a_notice_that_lines_stay_is_right_beside_a_word_typed_in_holon() {
    for (bits, comes) in (0..16).flat_map(|bits| Comes::ALL.map(|comes| (bits, comes))) {
        let [cut, more, typed, replaced] = [1, 2, 4, 8].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        if more {
            let lines = seen.store.get_mut("p1").unwrap();
            let line = lines.iter_mut().find(|l| l.id.as_deref() == Some("l2"));
            line.unwrap().text += " w99";
        }
        if replaced {
            let lines = seen.store.get_mut("p1").unwrap();
            let line = lines.iter_mut().find(|l| l.id.as_deref() == Some("l2"));
            line.unwrap().text = "w98".into();
        }
        if typed {
            let old = view_of(&Files::new(false, &[0]).store.mem);
            ledger.did(Side::Holon, &old, &seen.store);
        }
        if cut {
            removed(&mut ledger, Side::Outside, "l2");
        }
        let lines = [EntityUri::block("l2")].into();
        let stay = notice(line("p1"), What::LinesStay(lines));
        comes.happens(&stay, &seen, &mut ledger);
        let right = cut && (!(more || replaced) || typed && comes.is_news());
        assert_eq!(
            has_a_reason(&stay, &seen, &ledger),
            right,
            "{bits} {comes:?}"
        );
    }
}

/// The four conditions are all inputs, and the time.
#[test]
fn a_kept_copy_beside_an_older_file_needs_a_word_that_stands_nowhere_else() {
    for (form, comes) in (0..16).flat_map(|form| Comes::ALL.map(|comes| (form, comes))) {
        let [deleted, live, file, last_place] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let word = if last_place { " w99" } else { "" };
        let text = format!("#+ID: p1\n#+TITLE: a\n- w1{word} <<l1>>\n");
        let at = "a.kept-1.outline";
        seen.kept.insert(at.into(), text);
        if deleted {
            ledger.file_went("p1");
        }
        if !file {
            seen.files.remove("a.outline");
        }
        if !live {
            seen.store.remove("p1");
        }
        let what = What::KeptCopy {
            at: path(at),
            lost: Vec::new(),
        };
        let copy = notice(About::File(path(at)), what);
        comes.happens(&copy, &seen, &mut ledger);
        let right = deleted && live && file && last_place && comes.is_news();
        assert_eq!(
            has_a_reason(&copy, &seen, &ledger),
            right,
            "{form} {comes:?}"
        );
    }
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

/// Assures that a second file of a page is excused only while a call for this
/// file hangs and the user is told, and that the other file is still judged.
#[test]
fn a_second_file_of_a_page_is_excused_only_while_a_call_for_it_hangs() {
    for (hung, about, same, end) in [
        (Some("c.outline"), Some("c.outline"), true, vec![]),
        (Some("c.outline"), Some("c.outline"), false, vec![3]),
        (Some("c.outline"), None, true, vec![2]),
        (Some("c.outline"), Some("b.outline"), true, vec![2, 7]),
        (None, Some("c.outline"), true, vec![2, 7]),
    ] {
        let (mut seen, mut ledger) = known();
        let second = seen.files["a.outline"].clone();
        seen.files.insert("c.outline".into(), second);
        if !same {
            lines_of(&mut seen, "a.outline").swap(0, 2);
        }
        ledger.hung = Vec::from_iter(hung.map(|file| Some(file.into())));
        seen.notices = Vec::from_iter(about.map(|file| {
            let why = What::WriteWaits(Reason("Look hangs".into()));
            notice(About::File(path(file)), why)
        }));
        let form = format!("{hung:?} {about:?} {same}");
        assert_eq!(rules(&seen, &ledger), end, "{form}");
        let mut excused = Excused::new();
        judge(&seen, &ledger, &mut excused);
        let counted = excused.contains_key(judge::HANGS_BESIDE_ITS_FILE);
        assert_eq!(counted, !end.contains(&2), "{form}");
    }
}

/// Assures that the old file of a page is judged as its only one beside a file
/// that hangs, but for the write that took the file of another page off.
#[test]
fn the_old_file_beside_a_hanging_write_over_another_page_is_not_decided() {
    for writes in [false, true] {
        let (mut seen, mut ledger) = known();
        let second = seen.files["a.outline"].clone();
        seen.files.insert("c.outline".into(), second);
        ledger.copies.insert("a.outline".into());
        ledger.hung = vec![Some("c.outline".into())];
        let why = What::WriteWaits(Reason("WriteOut hangs".into()));
        seen.notices = vec![notice(About::File(path("c.outline")), why)];
        if writes {
            let off = seen.files.remove("b.outline").unwrap().text;
            seen.slots.insert(off.clone());
            let of = ("c.outline".into(), "p2".into());
            ledger.off_with_another_page.insert(off, of);
        }
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        assert_eq!(excused.contains_key(judge::UNDECIDED), writes);
        assert_eq!(excused.contains_key(judge::HANGS_BESIDE_ITS_FILE), !writes);
        assert_eq!(broken.iter().any(|(rule, _)| *rule == 2), !writes, "{broken:?}");
    }
}

/// Only the page that left a line in one of the orders has another folder, and
/// it has its file in both.
#[test]
fn two_orders_may_differ_in_the_folder_of_a_page_that_left_a_deleted_line() {
    let (a, _) = sound();
    let mut b = a.clone();
    let file = b.files.remove("a.outline").unwrap();
    let mut gone = b.clone();
    b.files.insert("d/a.outline".into(), file);
    assert!(judge::same_end(&a, &b).is_err());
    for (page, may) in [("p2", false), ("p1", true)] {
        b.left_a_line = BTreeSet::from([page.to_string()]);
        for (one, other) in [(&a, &b), (&b, &a)] {
            let end = judge::same_end(one, other);
            assert_eq!(matches!(end, Ok(Same::But(_))), may, "{page}: {end:?}");
        }
    }
    gone.left_a_line = b.left_a_line.clone();
    assert!(judge::same_end(&a, &gone).is_err(), "no file");
    let mut both = a.clone();
    both.left_a_line = b.left_a_line.clone();
    assert!(
        judge::same_end(&both, &b).is_err(),
        "it left in both orders"
    );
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

/// The path decides which of two files with one text is the file of the page:
/// a copy is no twin while only its file has a path where Holon read the page.
#[test]
fn a_copy_can_be_the_file_unless_holon_read_the_page_only_at_the_other_path() {
    for (to, read_new, twin) in [
        ("a.outline", false, true),
        ("a.outline", true, true),
        ("c.outline", false, true),
        ("c.outline", true, false),
    ] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        files.known.insert("a.outline".into(), text.clone());
        files.known_of_page.insert("p1".into(), text.clone());
        files.rename(&[("a.outline".into(), "d.outline".into())]);
        if read_new {
            files.known.insert("d.outline".into(), text);
        }
        files.copy_file("d.outline", to).unwrap();
        assert_eq!(files.ledger.twins.contains(to), twin, "{to} {read_new}");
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

/// Assures that a new file over the file of a page is the file of this page
/// only when it names no page and Holon knew the page at this path.
#[test]
fn a_new_file_over_the_file_of_a_page_stands_for_it_only_without_an_id() {
    for (id, knew, stands) in [
        (None, true, true),
        (Some("n1"), true, false),
        (None, false, false),
    ] {
        let mut files = Files::new(false, &[0]);
        if knew {
            let text = files.disk.text("a.outline").unwrap().to_string();
            files.known.insert("a.outline".into(), text);
        }
        files.new_file("c.outline", id).unwrap();
        files.lose_file("a.outline");
        files.rename(&[("c.outline".into(), "a.outline".into())]);
        let page = files.ledger.adopted.get("a.outline");
        let what = format!("{id:?} {knew}");
        assert_eq!(page.is_some_and(|p| p == "p1"), stands, "{what}");
        assert_eq!(files.ledger.taken.contains("p1"), !stands, "{what}");
    }
}

/// The path of a lost copy was never the path of the page, and a page with a
/// copy that is left has its file there, as after a rename.
#[test]
fn a_new_file_at_the_path_of_a_lost_one_is_a_new_page_only_beside_the_other_one() {
    for (copy, name) in [
        (true, "c.outline"),
        (true, "a.outline"),
        (false, "a.outline"),
    ] {
        let mut files = Files::new(false, &[0]);
        if copy {
            files.copy_file("a.outline", "c.outline").unwrap();
        }
        files.lose_file(name);
        files.new_file(name, None).unwrap();
        assert_eq!(files.ledger.new_files.contains(name), copy, "{copy} {name}");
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

/// GOINGNOTICE1987: the page is told exactly while a named cause keeps it.
#[test]
fn a_page_that_cannot_go_is_told_only_beside_the_cause() {
    for (cause, told, end) in [
        (true, true, vec![]),
        (true, false, vec![2]),
        (false, true, vec![2, 7]),
    ] {
        let (mut seen, mut ledger) = known();
        seen.files.remove("a.outline");
        let mut new = seen.store.clone();
        new.remove("p1");
        ledger.did(Side::Outside, &seen.store, &new);
        ledger.taken.insert("p1".into());
        ledger.gone_paths.insert("a.outline".into());
        ledger.gone_beside_unreadable.insert("p1".into());
        seen.going.insert("p1".into());
        assert!(!judge::something_holds_pages(&seen, &ledger));
        if cause {
            ledger.unreadable.insert("b.outline".into());
            seen.placeholders.insert("b.outline".into());
            let about = About::File(path("b.outline"));
            seen.notices.push(notice(about, What::NotOnThisDisk));
        }
        assert_eq!(judge::something_holds_pages(&seen, &ledger), cause);
        if told {
            let at = path("a.outline");
            let going = What::NoFile(WhyNoFile::Going { at });
            seen.notices.push(notice(page("p1"), going));
        }
        assert_eq!(rules(&seen, &ledger), end, "{cause} {told}");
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

/// The file of p1 went over the one of p2, whose name changed in Holon. Both
/// pages stay without a red only while nobody can read that file, the notice
/// says so, and Holon read p2 there.
#[test]
fn two_pages_wait_for_one_file_only_while_nobody_can_read_it() {
    for (unread, told, read, changed, sound) in [
        (true, true, true, true, true),
        (false, false, true, true, false),
        (true, false, true, true, false),
        (true, true, false, true, false),
        (true, true, true, false, false),
    ] {
        let (mut seen, mut ledger) = known();
        if changed {
            let before = seen.store.clone();
            seen.store.get_mut("p1").unwrap()[0].text = "w1 w9".into();
            ledger.did(Side::Holon, &before, &seen.store);
        }
        let file = seen.files.remove("a.outline").unwrap();
        seen.files.insert("b.outline".into(), file);
        seen.known.remove("a.outline");
        seen.titles.insert("p2".into(), ["d".into(), "d".into()]);
        if !read {
            seen.known.remove("b.outline");
        }
        if unread {
            ledger.unreadable.insert("b.outline".into());
        }
        let asks = notice(page("p1"), What::NoFile(gone_with_news()));
        seen.notices = vec![asks.clone()];
        if told {
            seen.notices.push(cannot_read("b.outline"));
        }
        let form = format!("{unread} {told} {read} {changed}");
        let excused = has_a_reason(&asks, &seen, &ledger) && !rules(&seen, &ledger).contains(&2);
        assert_eq!(excused, sound, "{form}");
    }
}

/// The question stands only until the look at the file that is back has ended.
#[test]
fn a_question_about_a_file_that_is_back_ends_with_the_look() {
    let asks = notice(page("p1"), What::NoFile(gone_with_news()));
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

/// The file of p1 went and came back. Only when the person then moved it away,
/// and the moved file is still there, is the new file at its old path a new
/// page.
#[test]
fn a_new_file_at_the_path_that_a_page_was_moved_from_is_a_new_page() {
    for (moved, deleted) in [(false, false), (true, false), (true, true)] {
        let mut files = Files::new(false, &[0]);
        files.lose_file("a.outline");
        let (name, text) = files.lost.last().cloned().unwrap();
        files.bring_back(&name, &text).unwrap();
        if moved {
            files.rename(&[("a.outline".into(), "d.outline".into())]);
        } else {
            files.lose_file("a.outline");
        }
        if deleted {
            files.lose_file("d.outline");
        }
        files.new_file("a.outline", None).unwrap();
        files.stand_in();
        let new = moved && !deleted;
        assert_eq!(files.ledger.new_files.contains("a.outline"), new);
        let page = files.page_at("a.outline");
        assert_eq!(page.as_deref(), (!new).then_some("p1"));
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
    for (page_read, source_read, read, edited, twin) in [
        (true, true, false, false, true),
        (true, true, true, false, false),
        (true, true, false, true, false),
        (true, false, true, false, true),
        (false, false, true, false, false),
    ] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        if page_read {
            files.known_of_page.insert("p1".into(), text.clone());
        }
        // Else Holon read the page only at a third path, or never.
        if source_read {
            files.known.insert("a.outline".into(), text);
        }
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
            "{page_read} {source_read} {read} {edited}"
        );
    }
    let mut files = Files::new(false, &[0]);
    files.known.insert("a.outline".into(), String::new());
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

/// UNREADBYNAME1987: the page p3 waits for the path that p1 had, and nobody can
/// read the file of p1, which has another name now.
#[test]
fn a_page_behind_a_file_that_nobody_can_read_waits_only_with_one_notice() {
    for (unread, by, notices, reds) in [
        (true, "p1", 1, vec![]),
        (true, "p1", 0, vec![2]),
        (true, "p1", 2, vec![2]),
        (true, "p2", 1, vec![2, 7]),
        (false, "p1", 1, vec![2, 7]),
    ] {
        let mut files = Files::new(false, &[0]);
        let place = files.store.mem.last_place();
        let (writes, _) = files.page_with("a", &[0], place);
        files.holon(&writes);
        files.rename(&[("a.outline".into(), "c.outline".into())]);
        let mut seen = files.seen();
        if unread {
            files.ledger.unreadable.insert("c.outline".into());
            seen.notices.push(cannot_read("c.outline"));
        }
        let cause = Cause::PathTaken {
            by: EntityUri::block(by),
        };
        let told = notice(page("p3"), What::Refused(cause));
        seen.notices.extend(vec![told; notices]);
        let red = rules(&seen, &files.ledger);
        assert_eq!(red, reds, "{unread} {by} {notices}");
    }
}

/// The notice names the page that Holon made of the file, so this page is in
/// the store, and the file stands at the path of the other one.
#[test]
fn a_new_file_takes_a_path_only_with_a_page_of_the_store() {
    for (title, by, reason) in [
        ("c", "p2", true),
        ("c", "p9", false),
        ("c", "p3", false),
        ("d", "p2", false),
    ] {
        let mut files = Files::new(false, &[0]);
        let place = files.store.mem.last_place();
        let (writes, _) = files.page_with(title, &[0], place);
        files.holon(&writes);
        files.new_file("c.outline", None).unwrap();
        let mut seen = files.seen();
        let cause = Cause::PathTaken {
            by: EntityUri::block(by),
        };
        seen.notices = vec![notice(page("p3"), What::Refused(cause))];
        let red = rules(&seen, &files.ledger);
        assert_eq!(!red.contains(&7), reason, "{title} {by}: {red:?}");
    }
}

/// Holon deleted the page p1, and the copy c is its only file then.
#[test]
fn the_name_of_a_copy_stands_only_when_it_was_edited_and_is_alone() {
    for (edited, alone, title, right) in [
        (true, true, "a", true),
        (true, true, "x", false),
        (true, false, "a", false),
        (false, true, "a", false),
    ] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        files.known.insert("a.outline".into(), text);
        files.ledger.names_now(&files.seen());
        let before = files.seen();
        files.copy_file("a.outline", "c.outline").unwrap();
        if edited {
            files.edit("c.outline", Op::Append, 0).unwrap();
        }
        files.delete_page("p1").unwrap();
        let mut seen = files.seen();
        if alone {
            seen.files.remove("a.outline");
        }
        let lines = lines_of(&mut seen, "c.outline").clone();
        seen.store.insert("p1".into(), lines);
        seen.hidden = before.hidden;
        call(&mut seen, "c.outline", title);
        seen.notices = vec![notice(line("p1"), What::Overruled(Overruled::Life))];
        let red = rules(&seen, &files.ledger);
        assert_eq!(red.is_empty(), right, "{edited} {alone} {title}: {red:?}");
    }
}

/// SLOTOFOTHERPAGE1987: Holon wrote p2 over the file of p1, whose copy is left.
#[test]
fn a_page_that_stands_again_over_another_file_has_one_notice() {
    for (stands_again, notices, reds) in [
        (Some(false), 1, vec![]),
        (Some(false), 0, vec![6]),
        (Some(false), 2, vec![6]),
        (Some(true), 0, vec![]),
        (None, 1, vec![7]),
    ] {
        let (mut seen, mut ledger) = sound();
        if let Some(renamed) = stands_again {
            ledger.stands_again("p2", "b.outline", renamed);
            ledger.named("p2", Side::Holon, "b");
            let old = view_of(&Files::new(false, &[0]).store.mem);
            let mut new = old.clone();
            if !renamed {
                new.remove("p2");
            }
            ledger.did(Side::Outside, &old, &new);
        }
        seen.notices = vec![notice(line("p2"), What::PutBack); notices];
        let red = rules(&seen, &ledger);
        assert_eq!(red, reds, "{stands_again:?} {notices}");
    }
}

/// The same, and the file of p1 is in a slot: no notice that p2 stands again
/// only while nobody can read this slot and the user is told so.
#[test]
fn a_page_that_stands_again_needs_no_notice_only_beside_its_told_unread_slot() {
    for form in 0..8 {
        let [unread, told, put_back] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        ledger.stands_again("p2", "b.outline", false);
        if unread {
            ledger.unread_slots.insert("s1".into(), "p2".into());
        }
        if told {
            let what = What::CannotRead(Reason("no permission".into()));
            seen.notices.push(notice(page("p2"), what));
        }
        if put_back {
            seen.notices.push(notice(line("p2"), What::PutBack));
        }
        let red = rules(&seen, &ledger).contains(&6);
        assert_eq!(red, !(put_back || unread && told), "{form}");
    }
}

#[test]
fn a_copy_without_a_reason_is_right_only_when_a_start_named_it() {
    for named in [false, true] {
        let (mut seen, mut ledger) = sound();
        let at = "a.kept-1.outline";
        seen.kept
            .insert(at.into(), "#+ID: p1\n#+TITLE: a\n- w1 <<l1>>\n".into());
        if named {
            ledger.gone_copies.insert(at.into());
        }
        let what = What::KeptCopy {
            at: path(at),
            lost: Vec::new(),
        };
        seen.notices = vec![notice(About::File(path(at)), what)];
        assert_eq!(rules(&seen, &ledger).contains(&7), !named);
    }
}

/// The person took the file of p1 away, and it stands there again: all inputs.
#[test]
fn a_page_whose_file_went_comes_back_untold_only_after_lost_records() {
    for form in 0..4 {
        let [lost, taken] = [1, 2].map(|bit| form & bit != 0);
        let (seen, mut ledger) = sound();
        let mut without = seen.store.clone();
        without.remove("p1");
        ledger.did(Side::Outside, &seen.store, &without);
        ledger.at_rest();
        ledger.older_records = lost;
        ledger.taken.clear();
        if taken {
            ledger.taken.insert("p1".into());
        }
        let red = rules(&seen, &ledger).contains(&6);
        assert_eq!(red, form != 3, "{form}");
    }
}

/// All inputs of the rule: the records lost commits, a person changed the file
/// of p1, the copy is of p1.
#[test]
fn a_needless_copy_is_excused_only_after_lost_records() {
    for form in 0..8 {
        let [lost, changed, of_page] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        if changed {
            let mut edited = seen.store.clone();
            edited.get_mut("p1").unwrap()[0].text = "w1 w2".into();
            ledger.did(Side::Outside, &seen.store, &edited);
            ledger.did(Side::Outside, &edited, &seen.store);
        }
        ledger.at_rest();
        ledger.older_records = lost;
        let at = "a.kept-1.outline";
        let page = if of_page { "p1" } else { "p2" };
        seen.kept
            .insert(at.into(), format!("#+ID: {page}\n#+TITLE: a\n- old\n"));
        let what = What::KeptCopy {
            at: path(at),
            lost: Vec::new(),
        };
        seen.notices = vec![notice(About::File(path(at)), what)];
        let red = rules(&seen, &ledger).contains(&7);
        assert_eq!(red, form != 7, "{form}");
    }
}

/// All inputs of the rule: the lost commits had the row of the slot, and no
/// file has all the words of its text.
#[test]
fn a_text_waits_in_a_slot_only_when_its_row_is_lost_and_no_file_has_it() {
    for (lost, text, right) in [
        (true, "- w1 w77", true),
        (true, "- w1 w2", false),
        (false, "- w1 w77", false),
        (false, "- w1 w2", false),
    ] {
        let (mut seen, ledger) = sound();
        let slot = ".holon/slots/s1";
        if lost {
            seen.lost_slots.insert(slot.into(), text.into());
        }
        let what = What::TextWaitsInSlot(SlotName(slot.into()));
        seen.notices = vec![notice(page("p1"), what)];
        let red = rules(&seen, &ledger).contains(&7);
        assert_eq!(red, !right, "{lost} {text}");
    }
}

/// LOSTTITLE1987: each place that still has the title makes its loss red.
#[test]
fn a_title_is_lost_with_the_store_only_when_no_file_and_no_record_has_it() {
    let row = |of: &str, file: &str, title: &str, old_title: Option<&str>| FileRecord {
        file: path(file),
        page: EntityUri::block(of),
        base: Base::Known {
            text: format!("#+ID: {of}\n#+TITLE: {title}\n- w1\n").into(),
            stamp: None,
        },
        base_file: None,
        old_title: old_title.map(String::from),
        store: None,
        stored: None,
        paired: true,
        home_unread: false,
        format: None,
        saved: None,
        over: BTreeMap::new(),
        being_taken_in: None,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        waits: Vec::new(),
        owes: Default::default(),
    };
    for (what, rows, file, lost) in [
        ("nobody has it", vec![], "a.outline", true),
        ("the file name", vec![], "c.outline", false),
        (
            "a record without it",
            vec![row("p1", "a.outline", "a", None)],
            "a.outline",
            true,
        ),
        (
            "the path of a record",
            vec![row("p1", "c.outline", "a", None)],
            "a.outline",
            false,
        ),
        (
            "the text of a record",
            vec![row("p1", "a.outline", "c", None)],
            "a.outline",
            false,
        ),
        (
            "the old title",
            vec![row("p1", "a.outline", "a", Some("c"))],
            "a.outline",
            false,
        ),
        (
            "another page",
            vec![row("p2", "c.outline", "c", Some("c"))],
            "a.outline",
            true,
        ),
    ] {
        let mut files = Files::new(false, &[0]);
        if file != "a.outline" {
            files.rename(&[("a.outline".into(), file.into())]);
        }
        files.records.disk.files = rows;
        assert_eq!(files.only_the_store_had("p1", "c"), lost, "{what}");
    }
    let mut files = Files::new(false, &[0]);
    let text = files.disk.text("a.outline").unwrap();
    let text = text.replace("TITLE: a", "TITLE: c");
    assert!(text.contains("TITLE: c"), "{text}");
    files.disk.remove("a.outline");
    files.disk.create("a.outline", &text);
    assert!(!files.only_the_store_had("p1", "c"), "the text of the file");
}

/// Only a copy that Holon refused, beside a file that it never missed, leaves
/// the page to a new text at the old path.
#[test]
fn a_text_that_lost_its_id_keeps_the_page_only_beside_a_refused_copy() {
    for (refused, missed) in [(false, false), (true, false), (true, true), (false, true)] {
        let mut files = Files::new(false, &[0]);
        files.copy_file("a.outline", "c.outline").unwrap();
        if refused {
            files.refused_copies.insert("c.outline".into(), "p1".into());
        }
        files.lose_file("a.outline");
        if missed {
            files.gone_seen.insert("a.outline".into());
        }
        files.new_file("a.outline", None).unwrap();
        let what = format!("{refused} {missed}");
        let stays = refused && !missed;
        assert_eq!(files.ledger.copies.contains("c.outline"), stays, "{what}");
        assert_eq!(
            files.page_at("a.outline").as_deref(),
            stays.then_some("p1"),
            "{what}"
        );
        assert_eq!(
            files.ledger.new_files.contains("a.outline"),
            !stays,
            "{what}"
        );
        assert_eq!(
            files.excused.contains_key(super::LOST_ITS_ID),
            stays,
            "{what}"
        );
    }
}

/// The end in which the new text at the path of p1 is the file of `page`.
fn new_text_has(files: &mut Files, page: &str) -> Seen {
    let mut outline = files.outline("a.outline").unwrap();
    outline.page = Some(page.into());
    for (n, line) in outline.lines.iter_mut().enumerate() {
        line.id = Some(format!("l{}", n + 20));
    }
    let text = write_outline(&outline);
    files.disk.write_in_place("a.outline", &text);
    let mut seen = files.seen();
    seen.store.insert(page.into(), view_lines(&outline.lines));
    seen.titles
        .insert(page.into(), ["a", "a"].map(String::from));
    seen
}

fn copy_refused() -> Notice {
    let home = path("a.outline");
    let why = What::Refused(Cause::SecondFile { home });
    notice(About::File(path("c.outline")), why)
}

/// The file of the page went over its refused copy: the new text at its path
/// has the page only when Holon did not see the empty path.
#[test]
fn a_new_text_behind_a_file_over_its_refused_copy_has_the_page_only_when_nobody_missed_it() {
    for missed in [false, true] {
        let mut files = Files::new(false, &[0]);
        files.copy_file("a.outline", "c.outline").unwrap();
        files.refused_copies.insert("c.outline".into(), "p1".into());
        files.step(Step::Rename("a.outline", "c.outline"));
        if missed {
            files.gone_seen.insert("a.outline".into());
        }
        files.new_file("a.outline", None).unwrap();
        let mut seen = new_text_has(&mut files, "p1");
        seen.notices = vec![copy_refused()];
        let red = rules(&seen, &files.ledger);
        assert_eq!(red.is_empty(), !missed, "{missed}: {red:?}");
    }
}

/// Before the end of the job of the copy both ends are right, and each has one
/// file of the page and the text of the copy.
#[test]
fn a_new_text_before_the_end_of_the_job_of_a_copy_has_one_of_two_ends() {
    let came = || {
        let mut files = Files::new(false, &[0]);
        files.copy_file("a.outline", "c.outline").unwrap();
        files.read_copies.insert("c.outline".into(), "p1".into());
        files.lose_file("a.outline");
        files.new_file("a.outline", None).unwrap();
        assert!(files.either.contains_key("a.outline"));
        files
    };
    let mut files = came();
    files.ledger.has_a_page("a.outline", "n1", &[]);
    let seen = new_text_has(&mut files, "n1");
    files.adopt();
    assert!(files.either.is_empty());
    assert_eq!(rules(&seen, &files.ledger), [0; 0], "a new page");

    let mut files = came();
    let mut seen = new_text_has(&mut files, "p1");
    files.adopt();
    assert!(files.either.is_empty());
    let both = rules(&seen, &files.ledger);
    assert!(both.contains(&2), "two files of one page: {both:?}");
    seen.notices = vec![copy_refused()];
    assert_eq!(rules(&seen, &files.ledger), [0; 0], "the file of the page");
    let new = seen.files["a.outline"].clone();
    seen.files.insert("c.outline".into(), new);
    assert_ne!(
        rules(&seen, &files.ledger),
        [0; 0],
        "the copy is overwritten"
    );
}

/// The deletion of a line in a refused file waits only while nobody can read
/// the other file, and both are told.
#[test]
fn a_deletion_waits_only_beside_a_file_that_nobody_can_read() {
    for (unreadable, refused, back) in [
        (true, true, false),
        (true, false, true),
        (false, true, true),
    ] {
        let mut files = Files::new(false, &[0]);
        files.rename(&[("a.outline".into(), "c.outline".into())]);
        files.edit("c.outline", Op::Delete, 1).unwrap();
        let mut seen = files.seen();
        if unreadable {
            files.ledger.unreadable.insert("a.outline".into());
            seen.notices.push(cannot_read("a.outline"));
        }
        if refused {
            let home = path("a.outline");
            let second = What::Refused(Cause::SecondFile { home });
            seen.notices
                .push(notice(About::File(path("c.outline")), second));
        }
        let found = BTreeSet::from_iter(rules(&seen, &files.ledger));
        let form = format!("unreadable {unreadable}, refused {refused}");
        assert_eq!(found.contains(&6), back, "{form}: {found:?}");
    }
}

/// Assures that a line has another id than the person left only while the line
/// with this id stands on another page too.
#[test]
fn only_a_line_that_stands_twice_gets_another_id() {
    for twice in [true, false] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut new = old.clone();
        new.get_mut("p1").unwrap()[1].text = "w2 w1".into();
        ledger.did(Side::Outside, &old, &new);
        if twice {
            let line = ledger.tokens.get_mut("l1").unwrap();
            line.at.insert("p2".into());
        }
        let mut lines = new["p1"].clone();
        lines[0].id = Some("copy-1".into());
        seen.store.insert("p1".into(), lines.clone());
        for (_, file) in seen.files.values_mut().filter_map(|f| f.page.as_mut()) {
            if file.iter().any(|l| l.id.as_deref() == Some("l1")) {
                file.clone_from(&lines);
            }
        }
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let order = broken
            .iter()
            .any(|(_, why)| why.starts_with(super::judge::ORDER));
        assert_eq!(order, !twice, "{broken:?}");
    }
}

/// Holon moves l6 from p2 to p1, which has no file.
#[test]
fn a_moved_line_stays_in_its_file_only_while_its_new_page_waits_for_an_answer() {
    for (taken, told) in [(true, true), (true, false), (false, true)] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let line = seen.store.get_mut("p2").unwrap().pop().unwrap();
        seen.store.get_mut("p1").unwrap().push(line);
        ledger.did(Side::Holon, &old, &seen.store);
        seen.files.remove("a.outline");
        if taken {
            ledger.taken.insert("p1".into());
        }
        if told {
            let why = gone_with_news();
            let about = About::Page(EntityUri::block("p1"));
            seen.notices.push(notice(about, What::NoFile(why)));
        }
        let waits = !rules(&seen, &ledger).contains(&3);
        assert_eq!(waits, taken && told, "{taken} {told}");
    }
}

/// LOSTMOVE1987: Holon moves l3 from p1 to p2, and l3 is on p1 again.
#[test]
fn a_moved_line_goes_back_only_with_the_store_that_lost_the_move() {
    use super::judge::LOST_MOVE;
    use super::judge::LOST_NEW_MOVE;
    // `shows`: the file of p1 still has l3.
    for (lost, line_saved, by, shows) in [
        (true, true, Side::Holon, true),
        (true, false, Side::Holon, true),
        (true, false, Side::Holon, false),
        (false, true, Side::Holon, true),
        (true, true, Side::Outside, false),
        (true, false, Side::Outside, false),
    ] {
        let (seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut new = old.clone();
        let line = new.get_mut("p1").unwrap().pop().unwrap();
        new.get_mut("p2").unwrap().push(line);
        ledger.did(by, &old, &new);
        if lost {
            let files = if shows { &old } else { &new };
            let mut saved = old.clone();
            if !line_saved {
                saved.get_mut("p1").unwrap().pop();
            }
            ledger.crash(&new, &saved, files);
        }
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let right = lost && shows;
        let case = format!("{lost} {line_saved} {by:?} {shows}: {broken:?}");
        assert_eq!(broken.is_empty(), right, "{case}");
        let count = [LOST_MOVE, LOST_NEW_MOVE].map(|name| excused.get(name).copied());
        let one = |is: bool| (right && is).then_some(1);
        assert_eq!(count, [one(line_saved), one(!line_saved)], "{case}");
    }
}

#[test]
fn a_cut_line_comes_back_for_a_time_only_when_holon_changed_it_or_something_below_it() {
    for (changed, comes) in [
        (None, false),
        (Some("l1"), true),
        (Some("l2"), true),
        (Some("l3"), false),
    ] {
        for cut in [true, false] {
            let (seen, mut ledger) = known();
            let mut new = seen.store.clone();
            let lines = new.get_mut("p1").unwrap();
            for line in lines.iter_mut() {
                if line.id.as_deref() == changed {
                    line.text.push_str(" w90");
                }
            }
            ledger.did(Side::Holon, &seen.store, &new);
            if cut {
                let mut left = seen.store.clone();
                let lines = left.get_mut("p1").unwrap();
                lines.retain(|l| l.id.as_deref() == Some("l3"));
                ledger.did(Side::Outside, &seen.store, &left);
            }
            let back = notice(line("l1"), What::PutBack);
            let can = judge::can_come_for_a_time(&back, &ledger);
            assert_eq!(can, comes && cut, "{changed:?}, cut {cut}");
        }
    }
}

#[test]
fn many_jobs_are_no_circle_only_when_none_of_them_came_again() {
    assert!(judge::one_job_each(&["a", "b", "c", "d", "e"]));
    assert!(!judge::one_job_each(&["a", "b", "c", "d", "a"]));
    let (mut seen, ledger) = known();
    seen.jobs = judge::MOST_JOBS + 1;
    for one_job_each in [true, false] {
        seen.one_job_each = one_job_each;
        assert_eq!(rules(&seen, &ledger).contains(&9), !one_job_each);
    }
}

/// The known text of the copy names the page, and the home is gone.
#[test]
fn a_copy_is_told_beside_a_gone_file_only_while_that_one_is_a_placeholder() {
    let (mut seen, ledger) = known();
    let text = seen.known.remove("a.outline").unwrap();
    seen.known.insert("c.outline".into(), text);
    let home = path("a.outline");
    let told = notice(
        About::File(path("c.outline")),
        What::Refused(Cause::SecondFile { home }),
    );
    assert!(!judge::read_both(&told, &seen, &ledger));
    seen.placeholders.insert("a.outline".into());
    assert!(judge::read_both(&told, &seen, &ledger));
    seen.known_of_page.remove("p1");
    assert!(!judge::read_both(&told, &seen, &ledger), "never read");
}

/// TWOFACTSTWONOTICES1987, all pairs of the two facts and one more.
#[test]
fn a_placeholder_has_a_second_notice_only_for_its_taken_path() {
    let by = EntityUri::block("p2");
    let whats = [
        What::NotOnThisDisk,
        What::Refused(Cause::PathTaken { by }),
        What::SyncConflictFile,
    ];
    for form in 0..27 {
        let picked = [form % 3, form / 3 % 3, form / 9];
        for many in [2, 3] {
            let (mut seen, ledger) = known();
            seen.placeholders.insert("x".into());
            let about = || About::File(path("x"));
            seen.notices = (picked[..many].iter())
                .map(|n| notice(about(), whats[*n].clone()))
                .collect();
            let fine = many == 2 && picked[..2].iter().sum::<usize>() == 1;
            let twelve = rules(&seen, &ledger).contains(&12);
            assert_eq!(twelve, !fine, "{:?}", &picked[..many]);
        }
    }
}

/// OLDCOPY1987 (b), all cases.
#[test]
fn a_word_comes_back_from_an_older_file_only_beside_a_told_copy_without_it() {
    for form in 0..128 {
        let [went, decided, told, same_line, without, left, of_another_page] =
            [1, 2, 4, 8, 16, 32, 64].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        if went {
            ledger.taken.insert("p1".into());
        }
        if decided {
            ledger.decided.insert("c.outline".into(), Default::default());
        }
        if left {
            let page = if of_another_page { "p2" } else { "p1" };
            ledger.only_a_copy.insert(page.into());
        }
        let at = path("c.kept-1.outline");
        let word = if without { "w9" } else { "w1" };
        let id = if same_line { "l1" } else { "l9" };
        let text = format!("#+ID: p1\n#+TITLE: a\n- {word} <<{id}>>\n");
        seen.kept.insert(at.as_str().into(), text);
        let what = What::KeptCopy { at: at.clone(), lost: Vec::new() };
        seen.notices = Vec::from_iter(told.then(|| notice(About::File(at), what)));
        let excused = judge::older_file_decides("w1", "l1", "p1", &seen, &ledger);
        let older_file = went && decided || left && !of_another_page;
        let expected = older_file && told && same_line && without;
        assert_eq!(excused, expected, "{form:07b}");
    }
}
