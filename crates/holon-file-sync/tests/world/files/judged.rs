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
use holon_file_sync::record::Overruled;
use holon_file_sync::record::WhyNoFile;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::types::TextHash;

use super::judge::NAME;
use super::judge::can_come_for_a_time;
use super::judge::Same;
use super::judge::has_a_reason;
use super::judge::news_in;
use super::ledger::MovedThenDeleted;
use super::ledger::Texts;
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
    both_sides_of(seen, "p1", "a.outline", at, text);
}

fn both_sides_of(seen: &mut Seen, page: &str, path: &str, at: usize, text: &str) {
    seen.store.get_mut(page).unwrap()[at].text = text.into();
    let file = seen.files.get_mut(path).unwrap();
    let (_, lines) = file.page.as_mut().unwrap();
    file.text = file.text.replace(&lines[at].text, text);
    lines[at].text = text.into();
}

fn removed(ledger: &mut Ledger, side: Side, line: &str) {
    let old = view_of(&Files::new(false, &[0]).store.mem);
    let mut new = old.clone();
    let lines = new.get_mut("p1").unwrap();
    let at = lines.iter().position(|l| l.id.as_deref() == Some(line)).unwrap();
    let below = lines[at + 1..].iter().take_while(|l| l.depth > lines[at].depth).count();
    lines.drain(at..=at + below);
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

/// Assures that only a page that Holon deleted, with a notice that it lives,
/// can have a copy as its file.
#[test]
fn rule_2_a_copy_keeps_only_a_deleted_page_with_a_notice() {
    for (deleted, told) in [(true, true), (true, false), (false, true), (false, false)] {
        let (mut seen, mut ledger) = sound();
        let copy = seen.files.remove("a.outline").unwrap();
        seen.files.insert("c.outline".into(), copy);
        ledger.copies.insert("c.outline".into());
        ledger.can_be_called("p1", ["c".into()]);
        if deleted {
            let mut without = seen.store.clone();
            without.remove("p1");
            ledger.did(Side::Holon, &seen.store, &without);
        }
        if told {
            let life = What::Overruled(Overruled::Life);
            seen.notices = vec![notice(About::Line(EntityUri::block("p1")), life)];
        }
        let red = rules(&seen, &ledger).contains(&2);
        assert_eq!(red, !(deleted && told), "deleted {deleted}, told {told}");
    }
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

/// A pasted block may be missing in Holon only while the read of its file hangs,
/// a notice tells it, and the file still has the block.
#[test]
fn a_pasted_block_waits_only_in_a_file_whose_read_hangs() {
    for bits in 0..8 {
        let [hangs, told, in_file] = [1, 2, 4].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        let mut there = seen.store.clone();
        there.get_mut("p2").unwrap().push(Line {
            id: Some("s1".into()),
            depth: 1,
            text: "src w90 w91".into(),
        });
        ledger.did(Side::Outside, &seen.store, &there);
        if in_file {
            let file = seen.files.get_mut("b.outline").unwrap();
            file.page.as_mut().unwrap().1 = there["p2"].clone();
        }
        if hangs {
            ledger.hung = vec![Some("b.outline".into())];
            ledger.hung_reads.insert("b.outline".into(), String::new());
        }
        if told {
            let about = About::File(FileKey::parse("b.outline").unwrap());
            seen.notices.push(notice(about, What::WriteWaits(Reason("Look hangs".into()))));
        }
        let red = rules(&seen, &ledger).contains(&judge::BLOCK);
        assert_eq!(!red, hangs && told && in_file, "{bits}");
    }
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

/// Puts `lines` on the page in Holon and in its file.
fn page_is(seen: &mut Seen, page: &str, file: &str, lines: Vec<Line>) {
    *lines_of(seen, file) = lines.clone();
    seen.store.insert(page.into(), lines);
}

fn source(text: &str) -> Line {
    Line {
        id: Some("s1".into()),
        depth: 1,
        text: text.into(),
    }
}

/// Assures that a block that Holon wrote goes with an older text at a free path
/// only when the last sync had it and the older text does not show it.
#[test]
fn an_older_text_takes_only_blocks_that_the_last_sync_had() {
    for form in 0..4 {
        let [synced, shown] = [1, 2].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let old = seen.store["p1"].clone();
        let mut with = old.clone();
        with.push(source("src w90 w91"));
        let view = |lines: &Vec<Line>| View::from([("p1".to_string(), lines.clone())]);
        ledger.did(Side::Holon, &view(&old), &view(&with));
        let last = if synced { &with } else { &old };
        let comes = if shown { &with } else { &old };
        let went = ledger.older_text_comes_back("p1", last, comes);
        let goes = synced && !shown;
        assert_eq!(went > 0, goes, "{form}");
        page_is(&mut seen, "p1", "a.outline", old);
        assert_eq!(!rules(&seen, &ledger).contains(&judge::BLOCK), goes, "{form}");
    }
}

/// Assures that a block goes with its cut headline, also when Holon typed into
/// the headline before, and that only a headline with each word of the paste is
/// the same one.
#[test]
fn a_block_moves_with_a_headline_that_has_a_new_word() {
    for (above, first_goes, good) in [
        ("w70 w71", true, true),
        ("w70", true, true),
        ("w71", true, false),
        ("w72 w71", true, false),
        ("w70 w71", false, false),
    ] {
        let (mut seen, mut ledger) = known();
        let headline = |text: &str| Line {
            id: Some("l70".into()),
            depth: 0,
            text: text.into(),
        };
        let with = |lines: &Vec<Line>, text: &str| {
            let mut lines = lines.clone();
            lines.extend([headline(text), source("src w90 w91")]);
            lines
        };
        let [p1, p2] = ["p1", "p2"].map(|page| seen.store[page].clone());
        let view = |one: Vec<Line>, two: Vec<Line>| {
            View::from([("p1".to_string(), one), ("p2".to_string(), two)])
        };
        let put = view(with(&p1, "w70"), p2.clone());
        ledger.did(Side::Outside, &view(p1.clone(), p2.clone()), &put);
        let typed = view(with(&p1, "w70 w71"), p2.clone());
        ledger.did(Side::Holon, &put, &typed);
        ledger.did(Side::Outside, &put, &view(p1.clone(), with(&p2, "w70")));
        let first = if first_goes { p1.clone() } else { with(&p1, "w70 w71") };
        page_is(&mut seen, "p1", "a.outline", first);
        page_is(&mut seen, "p2", "b.outline", with(&p2, above));
        let red = rules(&seen, &ledger).contains(&judge::BLOCK);
        assert_eq!(!red, good, "{above} {first_goes}");
    }
}

/// Assures that a page whose file was replaced may live with the blocks of that
/// file and no others, and only while a notice tells it.
#[test]
fn a_page_without_a_file_has_only_the_blocks_that_its_file_had() {
    for form in 0..8 {
        let [told, had, has_a_file] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let mut with = seen.store["p1"].clone();
        with.push(source("src w90 w91"));
        let mut there = seen.store.clone();
        there.insert("p1".into(), with.clone());
        ledger.did(Side::Outside, &seen.store, &there);
        let mut gone = there.clone();
        gone.remove("p1");
        ledger.did(Side::Outside, &there, &gone);
        ledger.taken.insert("p1".into());
        let showed = if had { &with } else { &seen.store["p1"] };
        ledger.taken_lines.insert("p1".into(), showed.clone());
        page_is(&mut seen, "p1", "a.outline", with);
        if !has_a_file {
            seen.files.remove("a.outline");
        }
        if told {
            let what = What::NoFile(WhyNoFile::Replaced {
                by: EntityUri::block("p2"),
                at: path("a.outline"),
            });
            seen.notices = vec![notice(page("p1"), what)];
        }
        let red = rules(&seen, &ledger).contains(&judge::BLOCK);
        assert_eq!(!red, told && had && !has_a_file, "{form}");
    }
}

/// Assures that a page waits for a free path only while Holon last read the
/// file there of the page that the notice names, and that file lives elsewhere.
#[test]
fn a_page_waits_for_a_free_path_only_until_holon_looks_again() {
    for form in 0..8 {
        let [free, read, lives] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, ledger) = known();
        let file = seen.files.remove("b.outline").unwrap();
        // A file with no page is no reason of another rule.
        if !free {
            let mut other = seen.files["a.outline"].clone();
            other.page.as_mut().unwrap().0 = Some("p1".into());
            seen.files.insert("b.outline".into(), other);
        }
        if lives {
            seen.files.insert("d.outline".into(), file);
        }
        if !read {
            seen.known.remove("b.outline");
        }
        seen.titles.insert("p1".into(), ["b".into(), "b".into()]);
        let by = EntityUri::block("p2");
        let told = notice(page("p1"), What::Refused(Cause::PathTaken { by }));
        let right = judge::waits_for_a_path_that_got_free(&told, &seen);
        assert_eq!(right, free && read && lives, "{form}");
        assert_eq!(has_a_reason(&told, &seen, &ledger), right, "{form}");
    }
}

/// Assures that a file waits for the name of another one after an exchange of
/// the two only while Holon did not read it again.
#[test]
fn a_file_waits_for_an_exchanged_name_only_until_holon_reads_it() {
    for form in 0..8 {
        let [here, there, unread] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, ledger) = known();
        let [a, b] = ["a.outline", "b.outline"].map(|name| seen.files[name].clone());
        if here {
            seen.files.insert("a.outline".into(), b.clone());
        }
        if there {
            seen.files.insert("b.outline".into(), a);
        }
        if !unread {
            seen.known.insert("a.outline".into(), b.text);
        }
        seen.titles.insert("p1".into(), ["b".into(), "a".into()]);
        seen.titles.insert("p2".into(), ["a".into(), "b".into()]);
        let by = EntityUri::block("p2");
        let told = notice(About::File(path("a.outline")), What::Refused(Cause::PathTaken { by }));
        let right = judge::waits_for_a_path_that_got_free(&told, &seen);
        assert_eq!(right, form == 7, "{form}");
        // While p1 stands there, its own name is the reason.
        assert_eq!(has_a_reason(&told, &seen, &ledger), right || !here, "{form}");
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

/// LINETAKESOWNPATH1987. A fixed table: a line is back untold only on the page
/// that went over the old file of its line, and only when a file lost it.
#[test]
fn rule_6_a_line_is_back_untold_only_on_a_page_over_the_old_file_of_its_line() {
    for (side, over, is_told) in [
        (Side::Outside, Some("p1"), false),
        (Side::Outside, Some("p2"), true),
        (Side::Outside, None, true),
        (Side::Holon, Some("p1"), true),
    ] {
        let (seen, mut ledger) = sound();
        removed(&mut ledger, side, "l3");
        ledger.at_rest();
        ledger.over_its_line.extend(over.map(String::from));
        assert_eq!(rules(&seen, &ledger).contains(&6), is_told, "{side:?} {over:?}");
    }
}

/// LINETAKESOWNPATH1987. A fixed table: a page whose file was replaced has it
/// again without one more notice only when that was told, and only whole.
#[test]
fn rule_6_a_replaced_page_has_a_file_again_untold_only_after_its_notice() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Then {
        Whole,
        NeverTold,
        LineDeletedBefore,
        LineDeletedLater,
        LineLost,
        NoFile,
    }
    use Then::*;
    for then in [Whole, NeverTold, LineDeletedBefore, LineDeletedLater, LineLost, NoFile] {
        let (mut seen, mut ledger) = sound();
        let mut shown = seen.store.clone();
        if then == LineDeletedBefore {
            removed(&mut ledger, Side::Outside, "l3");
            shown.get_mut("p1").unwrap().pop();
        }
        let mut without = shown.clone();
        let lines = without.remove("p1").unwrap();
        ledger.did(Side::Outside, &shown, &without);
        ledger.taken_lines.insert("p1".into(), lines);
        ledger.file_went("p1");
        let why = WhyNoFile::Replaced {
            by: EntityUri::block("p2"),
            at: path("a.outline"),
        };
        let told = notice(page("p1"), What::NoFile(why));
        ledger.replaced_is_told(if then == NeverTold { &[] } else { std::slice::from_ref(&told) });
        match then {
            Whole | NeverTold | LineDeletedBefore => {}
            LineDeletedLater => {
                ledger.did(Side::Outside, &without, &shown);
                removed(&mut ledger, Side::Outside, "l3");
            }
            LineLost => {
                seen.store.get_mut("p1").unwrap().pop();
            }
            NoFile => {
                seen.files.remove("a.outline");
            }
        }
        assert_eq!(rules(&seen, &ledger).contains(&6), then != Whole, "{then:?}");
    }
}

/// EXCHANGEINWRITE1987. All four cases of the two notices: a page has no file of
/// its name only beside the told copy and with a notice of its own.
#[test]
fn a_name_waits_after_an_exchange_only_with_both_notices() {
    let text = "#+ID: p2\n#+TITLE: b\n- w4 <<l4>>\n";
    for (copy_told, page_told) in [(true, true), (true, false), (false, true), (false, false)] {
        let (mut seen, mut ledger) = sound();
        seen.files.remove("b.outline");
        let at = path("a.kept-1.outline");
        seen.kept.insert(at.as_str().into(), text.into());
        let came = ("a.outline".into(), "p2".into());
        ledger.off_with_another_page.insert(text.into(), came);
        let lost = Vec::new();
        let kept = notice(About::File(at.clone()), What::KeptCopy { at, lost });
        let by = EntityUri::block("p1");
        let taken = notice(page("p2"), What::Refused(Cause::PathTaken { by }));
        seen.notices.extend(copy_told.then_some(kept));
        seen.notices.extend(page_told.then_some(taken));
        let waits = |page| super::judge::name_waits_after_an_exchange(page, &seen, &ledger);
        assert_eq!(waits("p2"), copy_told && page_told, "{copy_told} {page_told}");
        assert!(!waits("p1"), "no notice names a second file");
    }
}

/// MOVEUNDONEBYSWITCH1987. A fixed table: PutBack has this reason only with
/// the move in Holon and with the switch.
#[test]
fn rule_7_a_put_back_line_needs_a_move_in_holon_and_the_switch_that_undoes_it() {
    for (moves, switches) in [(true, true), (true, false), (false, true), (false, false)] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut new = old.clone();
        let l3 = new.get_mut("p1").unwrap().pop().unwrap();
        assert_eq!(l3.id.as_deref(), Some("l3"));
        new.get_mut("p2").unwrap().push(l3);
        if moves {
            ledger.did(Side::Holon, &old, &new);
        }
        if switches {
            ledger.switch_undoes_moves(&new, &new, &old);
        }
        seen.notices = vec![notice(line("l3"), What::PutBack)];
        let told = rules(&seen, &ledger).contains(&7);
        assert_eq!(told, !(moves && switches), "{moves} {switches}");
    }
}

/// SWITCHBACK1987 and SWITCHMOVEDLINE1987. A fixed table: the word of Holon
/// stands over the older text of a git switch whole and in the file too, with or
/// without a notice.
#[test]
fn rule_3_a_word_stands_over_a_git_switch_whole_and_on_both_sides() {
    let rows = [
        (true, true, "w2 w9", "w2 w9", false),
        (false, true, "w2 w9", "w2 w9", false),
        (true, false, "w2 w9", "w2 w9", true),
        (false, false, "w2 w9", "w2 w9", true),
        (true, true, "w9", "w9", true),
        (false, true, "w9", "w9", true),
        (true, true, "w2 w9", "w2", true),
        (false, true, "w2 w9", "w2", true),
        (false, true, "w2", "w2 w9", true),
    ];
    for (tells, switches, in_store, in_file, red) in rows {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut new = old.clone();
        new.get_mut("p1").unwrap()[1].text = "w2 w9".into();
        ledger.did(Side::Holon, &old, &new);
        ledger.at_rest();
        ledger.accept(&new);
        if switches {
            ledger.switch_shows_older(&new, &new, &old);
        }
        ledger.did(Side::Outside, &new, &old);
        ledger.at_rest();
        both_sides(&mut seen, 1, in_file);
        seen.store.get_mut("p1").unwrap()[1].text = in_store.into();
        if tells {
            seen.notices = vec![notice(line("l2"), What::Overruled(Overruled::OldText))];
        }
        let row = (tells, switches, in_store, in_file);
        let broken = rules(&seen, &ledger);
        assert_eq!(broken.contains(&3), red, "{row:?}");
        assert!(red || !broken.contains(&6), "{row:?}");
        // The notice has a reason only when it is true.
        let told = notice(line("l2"), What::Overruled(Overruled::OldText));
        seen.notices = vec![told.clone()];
        let is_true = switches && in_store == "w2 w9";
        assert_eq!(has_a_reason(&told, &seen, &ledger), is_true, "{row:?}");
    }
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
        let copy = What::KeptCopy {
            at: at.clone(),
            lost: Vec::new(),
        };
        let kept = notice(About::File(at), copy);
        seen.notices = Vec::from_iter(told.then_some(kept));
        // With the word of the person in the copy it does not matter who changed
        // the line: the lost records alone knew which text is the last one.
        let named = lost && told && other;
        assert_eq!(rules(&seen, &ledger).contains(&6), !named, "{form}");
    }
}

/// All inputs of the rule: a stop took a new line out of the store or not, and
/// a person deleted it before or not.
#[test]
fn a_line_that_a_stop_took_comes_back_untold_only_when_nobody_deleted_it() {
    for (lost, deleted) in [(true, false), (true, true), (false, true)] {
        let (seen, mut ledger) = sound();
        let with = seen.store.clone();
        let mut without = with.clone();
        without.get_mut("p1").unwrap().pop();
        if lost {
            ledger.crash(&with, &without, &without, false);
        }
        if deleted {
            ledger.did(Side::Outside, &with, &without);
        }
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let case = format!("{lost} {deleted}: {broken:?}");
        assert_eq!(broken.iter().any(|(rule, _)| *rule == 6), deleted, "{case}");
        let count = excused.get(super::judge::LOST_AND_BACK).copied();
        assert_eq!(count.is_some(), !deleted, "{case}");
    }
}

/// All inputs of the rule: a person replaced a word and put it back, and Holon
/// has the later word. The records were lost, and a told copy has the old word.
#[test]
fn a_replaced_word_is_back_untold_only_beside_the_copy_that_lost_records_made() {
    for form in 0..8 {
        let [lost, told, other] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut new = old.clone();
        new.get_mut("p1").unwrap()[0].text = "w77".into();
        ledger.did(Side::Outside, &old, &new);
        ledger.did(Side::Outside, &new, &old);
        ledger.older_records = lost;
        both_sides(&mut seen, 0, "w77");
        let at = path("a.kept-1.outline");
        let word = if other { "w77" } else { "w1" };
        let text = format!("#+ID: p1\n#+TITLE: a\n- {word} <<l1>>\n");
        seen.kept.insert(at.as_str().into(), text);
        let kept = notice(About::File(at.clone()), What::KeptCopy { at, lost: Vec::new() });
        seen.notices = Vec::from_iter(told.then_some(kept));
        assert_eq!(rules(&seen, &ledger).contains(&6), form != 3, "{form}");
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
    let added = Some("w3 w8");
    let replaced = Some("w8");
    for (cut, typed, pasted, file_first, stay) in [
        (true, added, "w3", false, true),
        (false, added, "w3", false, false),
        (true, None, "w3", false, false),
        (false, replaced, "w3", false, false),
        (true, added, "w3 w9", false, true),
        (true, added, "w2", false, false),
        (true, added, "w3 w8", false, false),
        (true, replaced, "w3", false, true),
        (true, replaced, "w3", true, true),
        (true, replaced, "w2", true, false),
    ] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut new = old.clone();
        if let Some(text) = typed {
            new.get_mut("p1").unwrap()[2].text = text.into();
            both_sides(&mut seen, 2, text);
        }
        if !file_first {
            ledger.did(Side::Holon, &old, &new);
        }
        let mut file = old.clone();
        let mut pasted_line = file["p1"][2].clone();
        if cut {
            file.get_mut("p1").unwrap().remove(2);
        }
        pasted_line.text = pasted.into();
        file.get_mut("p2").unwrap().push(pasted_line.clone());
        ledger.did(Side::Outside, &old, &file);
        if file_first {
            ledger.did(Side::Holon, &old, &new);
        }
        ledger.at_rest();
        pasted_line.id = Some("copy".into());
        seen.store.get_mut("p2").unwrap().push(pasted_line);
        let ends = ledger.two_texts_stay(&seen.store);
        let wanted = stay.then(|| ("p1".to_string(), "l3".to_string()));
        assert_eq!(ends, Vec::from_iter(wanted), "{cut} {typed:?} {pasted} {file_first}");
        let stays = notice(line("p1"), What::LinesStay([EntityUri::block("l3")].into()));
        let back = notice(line("l3"), What::PutBack);
        let elsewhere = notice(line("p2"), stays.what.clone());
        let another = notice(line("l2"), What::PutBack);
        for told in [&stays, &back] {
            seen.notices = vec![told.clone()];
            let rules = rules(&seen, &ledger);
            let double = cut && pasted.contains("w3") && !stay;
            assert_eq!(rules.contains(&4), double, "{typed:?} {pasted}: {rules:?}");
            assert!(!(stay && rules.contains(&6)), "{typed:?} {pasted}: {rules:?}");
            if cut && typed.is_some() {
                assert_eq!(rules.contains(&7), !stay, "{told:?} {pasted}");
            }
        }
        assert_eq!(
            has_a_reason(&stays, &seen, &ledger),
            cut,
            "{typed:?} {pasted}"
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

/// Assures that a word that Holon replaced is wanted again when the person
/// typed beside it, or when Holon did not replace it, and never because the
/// person carried its line, in both orders of the cut and the paste.
#[test]
fn a_word_that_holon_replaced_does_not_come_back_with_its_carried_line() {
    for (holon, pasted, broken) in [
        (Some("w8"), "w3", vec![]),
        (Some("w8"), "w3 w9", vec![1]),
        (Some("w3 w8"), "w3", vec![1]),
        (None, "w3", vec![1]),
    ] {
        for way in ["cut first", "paste first", "written before the cut"] {
            let (mut seen, mut ledger) = sound();
            let old = seen.store.clone();
            if let Some(text) = holon {
                let mut new = old.clone();
                new.get_mut("p1").unwrap()[2].text = text.into();
                ledger.did(Side::Holon, &old, &new);
            }
            let mut line = old["p1"][2].clone();
            line.text = pasted.into();
            let [mut cut, mut both] = [old.clone(), old.clone()];
            cut.get_mut("p1").unwrap().remove(2);
            both.get_mut("p2").unwrap().push(line.clone());
            let mut end = cut.clone();
            end.get_mut("p2").unwrap().push(line);
            let between = if way == "cut first" { &cut } else { &both };
            ledger.did(Side::Outside, &old, between);
            let mut between = between.clone();
            if let (Some(text), "written before the cut") = (holon, way) {
                between.get_mut("p1").unwrap()[2].text = text.into();
            }
            ledger.did(Side::Outside, &between, &end);
            ledger.at_rest();
            // The text of Holon stands: w3 is nowhere but in the third case.
            both_sides(&mut seen, 2, "w8");
            let rules = rules(&seen, &ledger);
            let lost = Vec::from_iter(rules.into_iter().filter(|rule| *rule == 1));
            assert_eq!(lost, broken, "{holon:?} {pasted} {way}");
        }
    }
}

#[test]
fn two_orders_may_differ_by_a_told_second_line_with_the_word_that_holon_replaced() {
    for (typed, pasted, told, may) in [
        ("w3", "w3", true, true),
        ("w3", "w3", false, false),
        ("w3", "w3 w9", true, false),
        ("w3 w9", "w3 w9", true, false),
    ] {
        for paste_first in [false, true] {
            let what = format!("{typed} {pasted} {told} {paste_first}");
            let (mut seen, mut ledger) = sound();
            both_sides(&mut seen, 2, "w8");
            let one_line = seen.clone();
            let mut file = sound().0.store;
            ledger.did(Side::Holon, &file, &seen.store);
            let mut act = |change: &dyn Fn(&mut View)| {
                let old = file.clone();
                change(&mut file);
                ledger.did(Side::Outside, &old, &file);
            };
            act(&|file| file.get_mut("p1").unwrap()[2].text = typed.into());
            let paste = |file: &mut View| {
                let text = pasted.into();
                let id = Some("l3".into());
                let line = Line { id, depth: 0, text };
                file.get_mut("p2").unwrap().push(line);
            };
            let cut = |file: &mut View| _ = file.get_mut("p1").unwrap().remove(2);
            let steps: [&dyn Fn(&mut View); 2] = match paste_first {
                true => [&paste, &cut],
                false => [&cut, &paste],
            };
            steps.iter().for_each(|step| act(step));
            seen.store.get_mut("p2").unwrap().push(Line {
                id: Some("l9".into()),
                depth: 0,
                text: pasted.into(),
            });
            _ = ledger.two_texts_stay(&seen.store);
            seen.replaced_beside = ledger.replaced_beside.clone();
            seen.notices = Vec::from_iter(told.then(|| notice(line("l3"), What::PutBack)));
            for (x, y) in [(&seen, &one_line), (&one_line, &seen)] {
                let same = judge::same_end(x, y);
                let excused = same == Ok(Same::But(judge::CUT_FIRST_DOUBLE));
                assert_eq!((excused, same.is_err()), (may, !may), "{what}: {same:?}");
            }
        }
    }
}

/// Assures that a deleted line may come back in one order only below a line that
/// stands two times, and only when notices name both.
#[test]
fn two_orders_may_differ_by_a_deleted_line_below_a_told_second_text() {
    let stay = || What::LinesStay([EntityUri::block("l1")].into());
    let life = || What::Overruled(Overruled::Life);
    for (deleted, twice, notices, may) in [
        (true, true, vec![("p1", stay()), ("u7", life())], true),
        (true, true, vec![("u7", life())], false),
        (true, true, vec![("p1", stay())], false),
        (true, false, vec![("p1", stay()), ("u7", life())], false),
        (false, true, vec![("p1", stay()), ("u7", life())], false),
    ] {
        let (mut seen, _) = sound();
        let without = seen.clone();
        let of = |id: &str, depth, text: &str| Line { id: Some(id.into()), depth, text: text.into() };
        let page = seen.store.get_mut("p1").unwrap();
        page.push(of("l9", 0, if twice { "w1" } else { "w9" }));
        page.push(of("u7", 1, "w7"));
        if deleted {
            seen.deleted_in_holon.insert("w7".into());
        }
        let what = format!("{deleted} {twice} {notices:?}");
        seen.notices = Vec::from_iter(notices.into_iter().map(|(at, n)| notice(line(at), n)));
        for (x, y) in [(&seen, &without), (&without, &seen)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::CUT_FIRST_DOUBLE));
            assert_eq!((excused, same.is_err()), (may, !may), "{what}: {same:?}");
        }
    }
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
        // Over rests while it stands; one that went needs a new paste.
        for (stands, reason) in [(true, older), (true, older), (false, false)] {
            ledger.notices_are(if stands { &seen.notices } else { &[] });
            ledger.accept(&seen.store);
            assert_eq!(has_a_reason(&seen.notices[0], &seen, &ledger), reason);
        }
        // A notice that nobody told before the rest has no reason after it.
        ledger.did(Side::Outside, &old, &cut);
        ledger.did(Side::Outside, &cut, &pasted);
        ledger.accept(&seen.store);
        assert!(!has_a_reason(&seen.notices[0], &seen, &ledger));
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
            ledger.crash(&old, if kept { &old } else { &new }, &old, false);
            ledger.store_has(|| if read_again { old.clone() } else { new.clone() });
        }
        let mut cut = old.clone();
        let line = cut.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Outside, &old, &cut);
        if stop == AfterTheCut {
            ledger.crash(&old, &new, &cut, false);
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
            let lacks = [u64::from(stands), u64::from(!stands), 0];
            let synced = [line.clone()];
            let is = ledger.moved_with_old_texts(&[line], &there, &synced, &synced);
            assert_eq!(is, lacks);
        }
        if removed_again {
            ledger.did(Side::Outside, &there, &cut);
        }
        seen.store = if removed_again { cut } else { there };
        let lost = rules(&seen, &ledger).contains(&1);
        assert_eq!(lost, wanted, "{pasted} {removed_again} {stop:?}");
    }
}

/// CARRIEDOLDTEXT1987: Holon replaced w3 by w7. The person typed w9 into the
/// line, cuts it, and pastes the text that Holon wrote.
#[test]
fn only_the_word_that_holon_replaced_goes_with_a_paste_of_its_line() {
    for (typed, end, broken) in [
        ("w3", "w7", false),
        ("w3 w9", "w7 w9", false),
        ("w3 w9", "w7", true),
    ] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let with = |text: &str| {
            let mut view = old.clone();
            view.get_mut("p1").unwrap()[2].text = text.into();
            view
        };
        ledger.did(Side::Holon, &old, &with("w7"));
        let shown = with(typed);
        ledger.did(Side::Outside, &old, &shown);
        let mut cut = shown.clone();
        let line = cut.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Outside, &shown, &cut);
        let pasted = Line {
            text: "w7".into(),
            ..line.clone()
        };
        let mut there = cut.clone();
        there.get_mut("p2").unwrap().push(pasted.clone());
        ledger.did(Side::Outside, &cut, &there);
        let mut written = with("w7");
        written.get_mut("p2").unwrap().push(pasted);
        let of_the_person = if typed == "w3" { 0 } else { 2 };
        let shown = [line.clone()];
        let lacks = ledger.moved_with_old_texts(&[line], &written, &shown, &[]);
        assert_eq!(lacks, [of_the_person, 0, 0]);
        both_sides(&mut seen, 2, end);
        assert_eq!(rules(&seen, &ledger).contains(&1), broken, "{typed} {end}");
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
    let told = [What::Overruled(Overruled::Place), What::PutBack];
    for what in told.clone() {
        seen.notices = vec![notice(line("l3"), what)];
        assert_eq!(rules(&seen, &ledger), [7]);
    }
    ledger.pasted_below_itself.insert("l3".into());
    seen.notices = vec![notice(line("l3"), told[0].clone())];
    assert_eq!(rules(&seen, &ledger), [0; 0]);
    assert!(judge::has_a_reason(&notice(line("l3"), told[1].clone()), &seen, &ledger));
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
    let mut full = a.clone();
    let mut out = b.clone();
    full.unread_in_the_other_branch.insert("w2".into());
    assert!(judge::same_end(&full, &b).is_err(), "not in its order");
    out.unread_in_the_other_branch.insert("w3".into());
    assert!(judge::same_end(&a, &out).is_err(), "another word");
    out.unread_in_the_other_branch.insert("w2".into());
    assert_eq!(judge::same_end(&a, &out), Ok(Same::But(judge::OTHER_BRANCH)));
    assert_eq!(judge::same_end(&out, &a), Ok(Same::But(judge::OTHER_BRANCH)));
}

/// BRANCHBACK1987: Holon puts a word back into the file that a program had
/// taken out, and then a program brings a text of the page.
#[test]
fn a_word_that_a_program_brings_again_is_wanted() {
    let (seen, sound) = sound();
    let lines = &seen.store["p1"];
    for (side, with_it) in [
        (Side::Outside, true),
        (Side::Outside, false),
        (Side::Holon, true),
    ] {
        let mut ledger = sound.clone();
        removed(&mut ledger, side, "l3");
        ledger.at_rest();
        assert!(rules(&seen, &ledger).contains(&6), "it came back");
        let brought = if with_it { &lines[..] } else { &lines[..2] };
        let again = ledger.brings_again("p1", brought);
        assert_eq!(again, with_it && side == Side::Outside);
        assert_eq!(rules(&seen, &ledger).contains(&6), !again, "{side:?} {with_it}");
    }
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
            acts: with.acts.clone(),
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

/// MOVEDTWICESTOP1987. The five conditions are all inputs.
#[test]
fn a_line_stands_two_times_only_after_two_moves_a_stop_and_a_cut_into_the_page_between() {
    let to = |page, at, to| Step::Move {
        page,
        at,
        to,
        to_at: 0,
    };
    for form in 0..32 {
        let [two_moves, stop, between, one_copy, cut] = [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        files.step(Step::NewPage("c"));
        let [middle, last] = if two_moves == between {
            ["p2", "p3"]
        } else {
            ["p3", "p2"]
        };
        if two_moves {
            files.step(to("p1", 0, middle));
            let lines = &files.store_view()[middle];
            let at = lines.iter().position(|l| l.id.as_deref() == Some("l1"));
            files.step(to(middle, at.expect("l1 moved"), last));
        } else {
            files.step(to("p1", 0, last));
        }
        if stop {
            files.store.saved = files.store.mem.clone();
            files.step(Step::Crash(0));
        }
        let what = if cut {
            CarryWhat::CutAlone
        } else {
            CarryWhat::Copy
        };
        files.step(Step::Carry(cases::carry("a.outline", 0, "b.outline", what)));
        let mut seen = files.seen();
        let itself = |l: &&Line| l.id.as_deref() == Some("l1");
        let l1 = seen.store[last]
            .iter()
            .find(itself)
            .expect("l1 moved")
            .clone();
        let copy = Line {
            id: Some("copy".into()),
            ..l1
        };
        let p2 = seen.store.get_mut("p2").expect("p2 lives");
        p2.extend(vec![copy; if one_copy { 1 } else { 3 }]);
        let mut excused = Excused::new();
        let broken = judge(&seen, &files.ledger, &mut excused);
        let doubled = broken
            .iter()
            .any(|(rule, why)| *rule == 4 && why.starts_with("w1 stands"));
        let named = excused.contains_key(judge::TWICE_AFTER_TWO_MOVES);
        assert_eq!(named, form == 31, "{form}: {broken:?}");
        if cut {
            assert_eq!(doubled, form != 31, "{form}: {broken:?}");
        }
    }
}

/// CUTBEFOREOLDFILE1987.
#[test]
fn a_line_stands_two_times_when_it_was_cut_before_its_old_file_was_written() {
    for form in 0..16 {
        let [unwritten, told, one_copy, cut] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        files.start();
        files.step(Step::NewPage("c"));
        files.rest().expect("the two sides meet");
        files.step(Step::Move {
            page: "p1",
            at: 0,
            to: "p2",
            to_at: 2,
        });
        let has_l1 = |files: &Files, name: &str| files.disk.text(name).unwrap().contains("<<l1>>");
        files.go_until_moved("l1", "b.outline");
        if !unwritten {
            files.rest().expect("the two sides meet");
            // As a git switch, that brings the old file back.
            let old = files.disk.text("a.outline").unwrap().to_string();
            files.disk.write_in_place("a.outline", &format!("{old}- w1 <<l1>>\n"));
        }
        assert!(has_l1(&files, "a.outline"));
        let what = if cut {
            CarryWhat::CutAlone
        } else {
            CarryWhat::Copy
        };
        files.step(Step::Carry(cases::carry("b.outline", 3, "c.outline", what)));
        assert_eq!(has_l1(&files, "b.outline"), !cut);
        let mut seen = files.seen();
        let w1 = |id: &str| Line {
            id: Some(id.into()),
            depth: 0,
            text: "w1".into(),
        };
        for lines in seen.store.values_mut() {
            lines.retain(|l| l.id.as_deref() != Some("l1"));
        }
        seen.store.get_mut("p1").unwrap().push(w1("l1"));
        let copies = if one_copy { 1 } else { 2 };
        seen.store.get_mut("p3").unwrap().extend(vec![w1("copy"); copies]);
        seen.notices = Vec::from_iter(told.then(|| notice(line("l1"), What::PutBack)));
        let mut excused = Excused::new();
        let broken = judge(&seen, &files.ledger, &mut excused);
        let doubled = broken
            .iter()
            .any(|(rule, why)| *rule == 4 && why.starts_with("w1 stands"));
        let named = excused.contains_key(judge::TWICE_BEFORE_THE_OLD_FILE);
        assert_eq!(named, form == 15, "{form}: {broken:?}");
        if cut {
            assert_eq!(doubled, form != 15, "{form}: {broken:?}");
        }
    }
}

/// CUTBEFOREOLDFILE1987, the other way round: the person cuts the line out of its
/// old file while the new one still waits for its write.
#[test]
fn a_line_stands_two_times_when_it_was_cut_before_its_new_file_was_written() {
    for form in 0..8 {
        let [unwritten, told, one_copy] = [1, 2, 4].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        files.start();
        files.step(Step::NewPage("c"));
        files.rest().expect("the two sides meet");
        files.step(Step::Move {
            page: "p1",
            at: 0,
            to: "p2",
            to_at: 2,
        });
        if !unwritten {
            files.rest().expect("the two sides meet");
            // As a git switch, that brings the old file back.
            let old = files.disk.text("a.outline").unwrap().to_string();
            files.disk.write_in_place("a.outline", &format!("{old}- w1 <<l1>>\n"));
        }
        let shows = |files: &Files, name: &str| files.disk.text(name).unwrap().contains("<<l1>>");
        assert_eq!(shows(&files, "b.outline"), !unwritten);
        let old = files.outline("a.outline").unwrap().lines;
        let at = old.iter().position(|l| l.id.as_deref() == Some("l1")).unwrap();
        files.step(Step::Carry(cases::carry("a.outline", at, "c.outline", CarryWhat::CutAlone)));
        assert_eq!(["a.outline", "c.outline"].map(|name| shows(&files, name)), [false, true]);
        let mut seen = files.seen();
        let copy = Line {
            id: Some("copy".into()),
            depth: 0,
            text: "w1".into(),
        };
        let copies = if one_copy { 1 } else { 2 };
        seen.store.get_mut("p3").unwrap().extend(vec![copy; copies]);
        seen.notices = Vec::from_iter(told.then(|| notice(line("l1"), What::PutBack)));
        let mut excused = Excused::new();
        let broken = judge(&seen, &files.ledger, &mut excused);
        let doubled = |(rule, why): &(_, String)| *rule == 4 && why.starts_with("w1 stands");
        let named = excused.contains_key(judge::TWICE_BEFORE_THE_OLD_FILE);
        assert_eq!(named, form == 7, "{form}: {broken:?}");
        // The written new file and the paste both show the line, so one copy is right.
        let two_are_right = if unwritten { told && one_copy } else { one_copy };
        assert_eq!(broken.iter().any(doubled), !two_are_right, "{form}: {broken:?}");
    }
}

/// The person deleted the file with the copy of w1, and the job that takes its
/// page out of the store hangs.
#[test]
fn a_page_without_a_file_doubles_no_word_only_while_a_told_call_hangs() {
    for form in 0..16 {
        let [no_file, hangs, told, elsewhere] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        if no_file {
            seen.files.remove("b.outline");
        }
        ledger.hung.extend(hangs.then_some(None));
        if told {
            let why = What::WriteWaits(Reason("TakeIn hangs".into()));
            seen.notices.push(notice(page("p2"), why));
        }
        let copy = Line {
            id: Some("copy".into()),
            depth: 0,
            text: "w1".into(),
        };
        let at = if elsewhere { "p2" } else { "p1" };
        seen.store.get_mut(at).unwrap().push(copy);
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let doubled = |(rule, why): &(_, String)| *rule == 4 && why.starts_with("w1 stands");
        assert_eq!(broken.iter().any(doubled), form != 15, "{form}: {broken:?}");
    }
}

/// DELETEDBEFORETHEOLDFILE1987: Holon moved l1 with l2 below it, and a person
/// deletes l1 in the new file. Both are back on the old page.
#[test]
fn a_line_deleted_before_its_old_file_was_written_is_back_only_with_its_notice() {
    for form in 0..4 {
        let [unwritten, told] = [1, 2].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        files.start();
        // Without a last sync, the old file takes the line back.
        files.rest().expect("the two sides meet");
        files.step(Step::Move {
            page: "p1",
            at: 0,
            to: "p2",
            to_at: 2,
        });
        let old = files.disk.text("a.outline").unwrap().to_string();
        files.go_until_moved("l1", "b.outline");
        if !unwritten {
            files.rest().expect("the two sides meet");
            // As a git switch, that brings the old file back.
            files.disk.write_in_place("a.outline", &old);
        }
        files.step(Step::Edit("b.outline", Op::Delete, 3));
        let mut seen = files.seen();
        lines_of(&mut seen, "b.outline").retain(|l| l.id.as_deref() != Some("l2"));
        for (page, file) in [("p1", "a.outline"), ("p2", "b.outline")] {
            let lines = lines_of(&mut seen, file).clone();
            seen.store.insert(page.into(), lines);
        }
        seen.notices = Vec::from_iter(told.then(|| notice(line("l1"), What::PutBack)));
        let mut excused = Excused::new();
        let broken = judge(&seen, &files.ledger, &mut excused);
        let named = excused.contains_key(judge::DELETED_BEFORE_THE_OLD_FILE);
        assert_eq!(named, form == 3, "{form}: {broken:?}");
        // After a rest nothing says how p1 stands, so there rule 6 judges the line.
        let untold = |(rule, why): &(_, String)| {
            *rule == 3 && why.contains("p1 has") || *rule == 6 && why.starts_with("l1 came back on p1")
        };
        if !told || unwritten {
            assert_eq!(broken.iter().any(untold), !told, "{form}: {broken:?}");
        }
    }
}

/// CUTINSLOT1987, for a pasted copy that the write put back.
#[test]
fn a_cut_copy_that_a_write_put_back_is_double_only_when_it_is_typed_into_and_told() {
    for form in 0..16 {
        let [cut, typed, told, once] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger, line) = cut_and_read();
        let id = line.id.clone().unwrap();
        let off = Vec::from_iter((!cut).then(|| line.clone()));
        ledger.cut_while_written("p1", std::slice::from_ref(&line), &off);
        let copy = |id: &str| Line {
            id: Some(id.into()),
            ..line.clone()
        };
        let mut edited = copy(&id);
        if typed {
            edited.text += " more";
        }
        let [was, is] = [copy(&id), edited].map(|l| View::from([("p1".to_string(), vec![l])]));
        ledger.did(Side::Outside, &was, &is);
        let copies = if once { 1 } else { 2 };
        seen.store.get_mut("p2").unwrap().push(line.clone());
        (seen.store.get_mut("p1").unwrap()).extend((0..copies).map(|n| copy(&format!("copy{n}"))));
        seen.notices = Vec::from_iter(told.then(|| notice(self::line(&id), What::PutBack)));
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let named = excused.contains_key(judge::TWICE_WHERE_IT_WAS_PUT_BACK);
        assert_eq!(named, form == 15, "{form}: {broken:?}");
    }
}

/// EDITEDPUTBACK1987, before the wait of the copy ends: only its file has it.
#[test]
fn a_put_back_copy_is_told_before_it_is_a_line_only_when_its_file_shows_it_typed() {
    for form in 0..16 {
        let [typed, shown, kept, pasted] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger, line) = cut_and_read();
        let id = line.id.clone().unwrap();
        ledger.cut_while_written("p1", std::slice::from_ref(&line), &[]);
        let mut edited = line.clone();
        edited.text += " more";
        if typed {
            let [was, is] =
                [&line, &edited].map(|l| View::from([("p1".to_string(), vec![l.clone()])]));
            ledger.did(Side::Outside, &was, &is);
        }
        if !kept {
            edited.text = "more".into();
        }
        if shown {
            lines_of(&mut seen, "a.outline").push(edited);
        }
        if pasted {
            seen.store.get_mut("p2").unwrap().push(line.clone());
        }
        let told = notice(self::line(&id), What::PutBack);
        assert_eq!(has_a_reason(&told, &seen, &ledger), form == 15, "{form}");
    }
}

/// TYPEDMOVE1987: the person pastes a line, Holon types into it, and the person
/// cuts it. The pasted text is wanted on its page.
#[test]
fn the_pasted_one_of_two_texts_stands_as_the_person_left_it() {
    for (depth, more, as_left) in [(0, false, true), (1, false, false), (0, true, false)] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut line = old["p1"][2].clone();
        line.depth = 0;
        let mut pasted = old.clone();
        pasted.get_mut("p2").unwrap().push(line.clone());
        ledger.did(Side::Outside, &old, &pasted);
        let mut new = old.clone();
        new.get_mut("p1").unwrap()[2].text = "w3 w8".into();
        both_sides(&mut seen, 2, "w3 w8");
        ledger.did(Side::Holon, &old, &new);
        let mut cut = pasted.clone();
        cut.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Outside, &pasted, &cut);
        ledger.at_rest();
        line.id = Some("copy".into());
        line.depth = depth;
        let mut comes = vec![line];
        if more {
            comes.push(Line {
                id: Some("other".into()),
                depth: 0,
                text: String::new(),
            });
        }
        seen.store.get_mut("p2").unwrap().extend(comes.clone());
        lines_of(&mut seen, "b.outline").extend(comes);
        seen.notices = vec![notice(self::line("l3"), What::PutBack)];
        let stay = ledger.two_texts_stay(&seen.store);
        assert_eq!(stay, [("p1".to_string(), "l3".to_string())]);
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let is_as_left = broken.iter().all(|(rule, _)| *rule != 3);
        assert_eq!(is_as_left, as_left, "{depth} {more}: {broken:?}");
    }
}

/// The word stands only in the copy, and a stop took it out of the store.
#[test]
fn a_copy_with_a_word_of_a_lost_store_has_a_reason() {
    for form in 0..8 {
        let [lost, on_a_page, in_a_file] = [1, 2, 4].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        if lost {
            files.ledger.lost_at_a_stop.insert("w90".into());
        }
        let mut seen = files.seen();
        if on_a_page {
            seen.store.get_mut("p1").unwrap()[0].text += " w90";
        }
        if in_a_file {
            let file = seen.files.get_mut("b.outline").unwrap();
            file.text += "- w90\n";
        }
        let text = "#+ID: p1\n#+TITLE: a\n- w1 w90 <<l1>>\n";
        let reason = judge::kept_with_a_word_of_a_lost_store(text, &seen, &files.ledger);
        assert_eq!(reason, form == 1, "{form}");
    }
}

/// DELETEDINAWRITE1987. The four conditions are all inputs.
#[test]
fn two_orders_may_differ_by_a_told_line_whose_deletion_came_off() {
    for form in 0..16 {
        let [came_off, unchanged, told, gone] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        if !unchanged {
            files.holon_edit("p1", Op::Append, 2).unwrap();
        }
        let expected = files.disk.text("a.outline").unwrap().to_string();
        files.edit("a.outline", Op::Delete, 2).unwrap();
        if came_off {
            let off = files.disk.text("a.outline").unwrap().to_string();
            files.text_came_off("a.outline", &expected, &off);
        }
        let mut with = files.seen();
        assert_eq!(with.deletion_came_off.contains("l3"), came_off);
        let lines = [EntityUri::block("l3")].into();
        with.notices = Vec::from_iter(told.then(|| notice(line("p1"), What::LinesStay(lines))));
        let mut without = Seen {
            store: with.store.clone(),
            files: with.files.clone(),
            acts: with.acts.clone(),
            ..Seen::default()
        };
        let lines = without.store.get_mut("p1").unwrap();
        if gone {
            lines.retain(|l| l.id.as_deref() != Some("l3"));
        } else {
            // The line stands in both orders, with another text.
            let l3 = lines.iter_mut().find(|l| l.id.as_deref() == Some("l3"));
            l3.unwrap().text = "w90".into();
        }
        without.find_cuts(&files.ledger);
        for (x, y) in [(&with, &without), (&without, &with)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::DELETION_CAME_OFF));
            assert_eq!(excused, form == 15, "{form}: {same:?}");
            assert_eq!(same.is_err(), form != 15, "{form}: {same:?}");
        }
    }
}

/// Only one of two orders lost p1. The three conditions are all inputs.
#[test]
fn two_orders_may_differ_by_a_page_whose_file_went_before_the_last_one() {
    for form in 0..8 {
        let [all_went, went_first, other_same] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut with, _) = sound();
        with.ever_went.extend(all_went.then(|| "p2".into()));
        with.went_first.extend(went_first.then(|| "p1".into()));
        with.files.clear();
        let mut without = with.clone();
        without.store.remove("p1").expect("a page");
        if !other_same {
            without.store.get_mut("p2").unwrap()[0].text = "w9".into();
        }
        for (x, y) in [(&with, &without), (&without, &with)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::ONE_LOOK));
            assert_eq!(excused, form == 7, "{form}: {same:?}");
            assert_eq!(same.is_err(), form != 7, "{form}: {same:?}");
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
            files.known_of_page.insert("p2".into(), off.clone());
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

/// Holon empties a line, and a paste brings its words back (UNDONEAFTERSTOP1987).
/// The six conditions of the excuse are all inputs.
#[test]
fn words_that_holon_took_may_come_back_only_after_a_stop_before_the_record() {
    let mark = TextHash::of("the text that is taken in");
    for form in 0..128 {
        let [landed, stopped, adds, moved, other_text, pasted, told] =
            [1, 2, 4, 8, 16, 32, 64].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let line = |text: &str| {
            let mut store = View::new();
            store.insert("p1".into(), seen.store["p1"].clone());
            store.get_mut("p1").unwrap()[0].text = text.into();
            store
        };
        let [added, taken] = [line("w1 w8"), line("")];
        let of_take_in = ledger::Landed {
            page: "p1".into(),
            text: "w1".into(),
            mark,
            stopped: false,
        };
        let unsaved = Vec::from_iter(landed.then(|| ("l1".to_string(), of_take_in)));
        if adds {
            ledger.holon_changed_landed_lines(unsaved, &added);
            ledger.holon_changed_landed_lines(Vec::new(), &taken);
        } else {
            ledger.holon_changed_landed_lines(unsaved, &taken);
        }
        if stopped {
            let of = if other_text { "a later text" } else { "the text that is taken in" };
            ledger.take_ins_stopped(&BTreeMap::from([("p1".to_string(), TextHash::of(of))]));
        }
        let texts = Texts {
            base: "w1".into(),
            sides: [Some("w1 w7".into()), Some(String::new())],
        };
        ledger.texts.insert("l1".into(), texts);
        let mut line = seen.store.get_mut("p1").unwrap().remove(0);
        line.text = if pasted { "w1 w7" } else { "w1" }.into();
        let to = if moved { "p2" } else { "p1" };
        seen.store.get_mut(to).unwrap().insert(0, line);
        seen.notices = Vec::from_iter(told.then(|| notice(self::line("l1"), What::PutBack)));
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let may = landed && stopped && !adds && moved && !other_text && pasted && told;
        let red = broken.iter().any(|(rule, why)| *rule == 1 && why.starts_with("l1: from"));
        assert_eq!(excused.contains_key(judge::UNDONE_AFTER_STOP), may, "{form}: {broken:?}");
        assert_eq!(red, !may, "{form}: {broken:?}");
        if may {
            let of_notice = |(_, why): &&(u8, String)| why.contains("PutBack");
            assert_eq!(broken.iter().find(of_notice), None, "{form}");
        }
    }
}

/// The stop came after the mark and before the take-in landed. The conditions of
/// the excuse are all inputs.
#[test]
fn words_that_holon_took_may_come_back_after_a_stop_before_the_take_in() {
    for form in 0..128 {
        let [stopped, adds, moved, same_text, unsaved, typed, told] =
            [1, 2, 4, 8, 16, 32, 64].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let holon = if adds { "w1 w8" } else { "" };
        let texts = Texts {
            base: "w1 w7".into(),
            sides: [Some("w1 w7".into()), Some(holon.into())],
        };
        ledger.texts.insert("l1".into(), texts);
        let mut saved = View::new();
        saved.insert("p1".into(), seen.store["p1"].clone());
        saved.get_mut("p1").unwrap()[0].text = if unsaved { "w1 w7" } else { holon }.into();
        let [base, text] = ["w1 w7", if same_text { "w1 w7" } else { "w1" }]
            .map(|text| BTreeMap::from([("l1".to_string(), text.to_string())]));
        if stopped {
            let mut before = saved.clone();
            before.get_mut("p1").unwrap()[0].text = holon.into();
            ledger.stopped_before_a_take_in("p1", [&base, &text], [&before, &saved]);
        }
        // Holon empties the line after the stop, also one with an added word.
        ledger.texts.get_mut("l1").unwrap().sides[1] = Some(String::new());
        let file = if typed { "w1 w7 w9" } else { "w1 w7" };
        ledger.texts.get_mut("l1").unwrap().sides[0] = Some(file.into());
        let mut line = seen.store.get_mut("p1").unwrap().remove(0);
        line.text = file.into();
        let to = if moved { "p2" } else { "p1" };
        seen.store.get_mut(to).unwrap().insert(0, line);
        seen.notices = Vec::from_iter(told.then(|| notice(self::line("l1"), What::PutBack)));
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let may = stopped && !adds && moved && !same_text && !unsaved && !typed && told;
        let red = broken.iter().any(|(rule, why)| *rule == 1 && why.starts_with("l1: from"));
        let is = excused.contains_key(judge::UNDONE_BEFORE_IT_LANDED);
        assert_eq!(is, may, "{form}: {broken:?}");
        assert_eq!(red, !may, "{form}: {broken:?}");
        if may {
            let of_notice = |(_, why): &&(u8, String)| why.contains("PutBack");
            assert_eq!(broken.iter().find(of_notice), None, "{form}");
        }
    }
}

/// Holon emptied the line, and the person cut its old text and pasted it. The
/// conditions of the excuse are all inputs.
#[test]
fn a_line_that_holon_emptied_stands_beside_its_paste_only_with_the_text_and_the_notice() {
    for form in 0..16 {
        let [whole, elsewhere, told, empty] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let texts = Texts {
            base: "w1 w7".into(),
            sides: [Some("w1 w7".into()), Some(String::new())],
        };
        ledger.texts.insert("l1".into(), texts);
        let line = &mut seen.store.get_mut("p1").unwrap()[0];
        line.text = if empty { "" } else { "w1" }.into();
        let mut paste = line.clone();
        paste.id = Some("own".into());
        paste.text = if whole { "w1 w7" } else { "w1" }.into();
        let to = if elsewhere { "p2" } else { "p1" };
        seen.store.get_mut(to).unwrap().push(paste);
        seen.notices = Vec::from_iter(told.then(|| notice(self::line("l1"), What::PutBack)));
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let red = broken.iter().any(|(rule, why)| *rule == 1 && why.starts_with("l1: from"));
        let is = excused.contains_key(judge::EMPTIED_BESIDE_ITS_PASTE);
        assert_eq!(is, form == 15, "{form}: {broken:?}");
        assert_eq!(red, form != 15, "{form}: {broken:?}");
    }
}

/// A git switch takes w7 out of the line and brings it back, and Holon empties
/// the line in between. The word may go only when the store still had it then,
/// and never one that the person typed since. In the last row Holon typed w8,
/// and the take-in of the older text left that word alone beside w1.
#[test]
fn a_word_goes_with_a_line_that_holon_emptied_only_when_holon_saw_it() {
    for (saw, back, may) in [
        ("w1 w7", "w1 w7", true),
        ("w1", "w1 w7", false),
        ("w1 w7", "w1 w7 w9", false),
        ("w1 w8", "w1 w7", false),
    ] {
        let (mut seen, mut ledger) = sound();
        let with = |text: &str| {
            let mut view = sound().0.store;
            view.get_mut("p1").unwrap()[0].text = text.into();
            view
        };
        ledger.did(Side::Outside, &with("w1"), &with("w1 w7"));
        ledger.at_rest();
        ledger.accept(&with("w1 w7"));
        ledger.did(Side::Outside, &with("w1 w7"), &with("w1"));
        if saw == "w1 w8" {
            ledger.did(Side::Holon, &with("w1 w7"), &with("w1 w7 w8"));
        }
        ledger.did(Side::Holon, &with(saw), &with(""));
        ledger.did(Side::Outside, &with("w1"), &with(back));
        ledger.at_rest();
        both_sides(&mut seen, 0, "");
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let lost = broken.iter().any(|(rule, _)| *rule == 1);
        assert_eq!(lost, !may, "{saw} {back}: {broken:?}");
        assert_eq!(excused.contains_key(judge::EMPTIED_AS_SYNCED), may, "{saw} {back}");
        if may {
            ledger.accept(&seen.store);
            ledger.at_rest();
            assert_eq!(rules(&seen, &ledger), [0; 0], "after one more rest");
        }
    }
}

/// A stop took the take-in and the edit of Holon after it out of the store, or
/// only the edit; the paste then has the text of the last sync. Such an edit is
/// gone, and PutBack has a reason only on another page and with that text.
#[test]
fn a_stopped_take_in_of_a_line_is_a_reason_for_a_paste_with_its_last_synced_text() {
    for form in 0..16 {
        let [behind, typed, moved, last] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (seen, mut ledger) = known();
        let holon = if typed { "w1 w8" } else { "" };
        let texts = Texts {
            base: "w1".into(),
            sides: [None, Some(holon.into())],
        };
        ledger.texts.insert("l1".into(), texts);
        let mut saved = View::new();
        saved.insert("p1".into(), seen.store["p1"].clone());
        saved.get_mut("p1").unwrap()[0].text = if behind { "w1 w7" } else { holon }.into();
        let [base, text] =
            ["w1 w7", "w1"].map(|text| BTreeMap::from([("l1".to_string(), text.to_string())]));
        let mut before = saved.clone();
        before.get_mut("p1").unwrap()[0].text = holon.into();
        let lost = ledger.stopped_before_a_take_in("p1", [&base, &text], [&before, &saved]);
        assert_eq!(lost, u64::from(behind), "{form}");
        assert_eq!(ledger.texts["l1"].sides[1].is_none(), behind, "{form}");
        let on = if moved { "p2" } else { "p1" };
        let now = if last { "w1 w7" } else { "w1 w9" };
        let taken = moved && !typed && !behind;
        let reason = ledger.stopped_elsewhere("l1", on, now);
        assert_eq!(reason, moved && last || taken, "{form}");
        // The notice may stand over a rest only while the line has that text.
        let line = Line { id: Some("l1".into()), depth: 0, text: now.into() };
        ledger.accept(&View::from([(on.into(), vec![line])]));
        let reason = ledger.stopped_elsewhere("l1", on, now);
        assert_eq!(reason, moved && last, "{form}, after a rest");
    }
}

/// Holon typed w8, and after the stop the store and the file lack it. The stop
/// took it only when the store still had it just before, or when Holon had
/// deleted the line itself. Else the word is lost, on both ways to the excuse.
#[test]
fn a_word_that_had_gone_from_the_store_before_the_stop_is_lost() {
    for form in 0..16 {
        let [take_in, had, there, deleted] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        if deleted {
            removed(&mut ledger, Side::Holon, "l1");
        }
        let texts = Texts {
            base: "w1".into(),
            sides: [Some(String::new()), Some("w1 w8".into())],
        };
        ledger.texts.insert("l1".into(), texts);
        let with = |text: &str| {
            let mut view = View::from([("p1".into(), seen.store["p1"].clone())]);
            view.get_mut("p1").unwrap()[0].text = text.into();
            view
        };
        let mut before = with(if had { "w1 w8" } else { "w1" });
        if !there {
            before.get_mut("p1").unwrap().drain(..2);
        }
        let (saved, files) = (with("w1"), with(""));
        let lost = if take_in {
            let [base, text] =
                ["w1", ""].map(|text| BTreeMap::from([("l1".to_string(), text.to_string())]));
            ledger.stopped_before_a_take_in("p1", [&base, &text], [&before, &saved])
        } else {
            ledger.edits_lost([&before, &saved], &files)
        };
        both_sides(&mut seen, 0, "");
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let red = broken.iter().any(|(rule, why)| *rule == 1 && why.starts_with("l1: from"));
        let by_the_stop = if there { had } else { deleted };
        assert_eq!(lost, u64::from(by_the_stop), "{form}");
        assert_eq!(red, !by_the_stop, "{form}: {broken:?}");
    }
}

/// The file of a page that nobody could ever read is no missing page, while it is
/// told and Holon had no text of it. The four conditions are all inputs.
#[test]
fn a_page_may_wait_only_in_a_file_that_holon_never_read_and_tells() {
    for form in 0..16 {
        let [unreadable, told, path_known, page_known] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let mut new = seen.files["a.outline"].clone();
        let (page, lines) = new.page.as_mut().unwrap();
        *page = Some("n1".into());
        lines.clear();
        new.text = "#+ID: n1\n#+TITLE: d\n".into();
        let at = "d.outline";
        if unreadable {
            ledger.unreadable.insert(at.into());
            seen.placeholders.insert(at.into());
        }
        if told {
            seen.notices
                .push(notice(About::File(path(at)), What::NotOnThisDisk));
        }
        if path_known {
            seen.known.insert(at.into(), new.text.clone());
        }
        if page_known {
            seen.known_of_page.insert("n1".into(), new.text.clone());
        }
        seen.files.insert(at.into(), new);
        let missing = rules(&seen, &ledger).contains(&2);
        assert_eq!(missing, form != 3, "{form}: {:?}", rules(&seen, &ledger));
    }
}

/// A file of no page may wait only for a call that hangs and is told at this
/// file. Its ids may be gone from the store only while its own job hangs.
#[test]
fn a_file_of_no_page_may_wait_only_for_a_told_call_that_hangs() {
    for form in 0..16 {
        let [hangs, told, here, job] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        seen.store.remove("p2");
        if hangs {
            ledger.hung.push(None);
        }
        if job {
            ledger.hung_jobs.insert("b.outline".into());
        }
        let at = path(if here { "b.outline" } else { "a.outline" });
        if told {
            let what = What::WriteWaits(Reason("TakeIn hangs".into()));
            seen.notices.push(notice(About::File(at), what));
        }
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let missing = (broken.iter()).any(|(_, why)| why.contains("b.outline shows p2, which"));
        let waits = told && here && (hangs || job);
        assert_eq!(missing, !waits, "{form}: {broken:?}");
        for id in ["p2", "l4", "l5", "l6"] {
            let red = format!("the id {id} is gone");
            let gone = broken.iter().any(|(_, why)| why.contains(&red));
            assert_eq!(gone, !(told && here && job), "{form}: {broken:?}");
        }
        let counted = excused.contains_key(judge::NO_PAGE_IN_A_HANG);
        assert_eq!(counted, waits, "{form}: {excused:?}");
    }
}

/// A person deleted the file of a page. The orders may differ only when the page
/// was deleted in Holon too and Holon never read the text that went.
#[test]
fn two_orders_may_differ_by_a_text_that_went_before_holon_read_it() {
    for form in 0..8 {
        let [deleted, read, whole] = [1, 2, 4].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        let old = files.disk.text("b.outline").unwrap().to_string();
        let text = old.replace("w4", "w4 w7");
        files.disk.write_in_place("b.outline", &text);
        let with = {
            let mut seen = files.seen();
            let line = &mut seen.store.get_mut("p2").unwrap()[0];
            line.text = if whole { "w4 w7" } else { "w4 w8" }.into();
            seen
        };
        if deleted {
            files.delete_page("p2").unwrap();
        }
        let known = if read { text } else { old };
        files.known_of_page.insert("p2".into(), known);
        files.lose_file("b.outline");
        let mut without = files.seen();
        without.store.remove("p2");
        // The same persons did the same in both orders.
        without.acts = with.acts.clone();
        for (x, y) in [(&with, &without), (&without, &with)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(super::DELETED_UNREAD));
            assert_eq!(excused, form == 5, "{form}: {same:?}");
            assert_eq!(same.is_err(), form != 5, "{form}: {same:?}");
        }
    }
}

/// The page lives, and a person deleted its file: only a word that Holon never
/// read may be in one order alone.
#[test]
fn two_orders_may_differ_by_a_word_that_went_before_holon_read_it() {
    for form in 0..16 {
        let [read, other, known_went, written] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        let old = files.disk.text("b.outline").unwrap().to_string();
        let text = old.replace("w4", "w4 w7");
        files.disk.write_in_place("b.outline", &text);
        let with = {
            let mut seen = files.seen();
            let line = &mut seen.store.get_mut("p2").unwrap()[0];
            line.text = if other { "w4 w8" } else { "w4 w7" }.into();
            seen
        };
        if written {
            files.known.insert("b.outline".into(), text.clone());
        }
        let known = if read { text } else { old };
        files.known_of_page.insert("p2".into(), known);
        files.lose_file("b.outline");
        let mut without = files.seen();
        if known_went {
            without.store.get_mut("p2").unwrap()[1].text.clear();
        }
        without.acts = with.acts.clone();
        for (x, y) in [(&with, &without), (&without, &with)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(super::UNREAD_WENT));
            assert_eq!(excused, form == 0, "{form}: {same:?}");
            assert_eq!(same.is_err(), form != 0, "{form}: {same:?}");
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

/// Holon deleted a line with the one below it, and the person copied the upper
/// one behind it or to another page, or moved both.
#[test]
fn a_line_below_the_original_does_not_move_with_the_copy() {
    let line = |n: usize, depth| Line {
        id: Some(format!("m{n}")),
        depth,
        text: format!("w{}", n + 20),
    };
    let view = |a: Vec<Line>, b: Vec<Line>| BTreeMap::from([("p1".into(), a), ("p2".into(), b)]);
    let (up, low, other) = (line(0, 0), line(1, 1), line(2, 0));
    let all = || vec![up.clone(), low.clone(), other.clone()];
    let start = view(all(), vec![]);
    let deleted = view(vec![other.clone()], vec![]);
    let behind = [all(), vec![up.clone()]].concat();
    let moved = vec![other.clone(), up.clone(), low.clone()];
    for (now, stays) in [
        (view(all(), vec![up.clone()]), true),
        (view(behind, vec![]), true),
        (view(moved, vec![]), false),
    ] {
        let mut ledger = Ledger::default();
        ledger.did(Side::Holon, &start, &deleted);
        ledger.did(Side::Outside, &start, &now);
        assert_eq!(ledger.deleted_and_did_not_move("m1"), stays, "{now:?}");
        assert!(stays || ledger.contested("m1"), "{now:?}");
    }
}

/// All inputs of the rule: the store lacks the line that the person cut, Holon
/// did not delete it, and the paste is at another place.
#[test]
fn only_a_pasted_line_whose_cut_the_lost_records_knew_is_told() {
    for form in 0..16 {
        let [lost, taken, other_place, by_holon] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        let start = seen.store.clone();
        let mut cut = start.clone();
        let line = cut.get_mut("p1").unwrap().remove(2);
        let id = line.id.clone().unwrap();
        ledger.did(Side::Outside, &start, &cut);
        let mut pasted = cut.clone();
        let row = pasted.get_mut("p1").unwrap();
        row.insert(if other_place { 0 } else { 2 }, line);
        ledger.did(Side::Outside, &cut, &pasted);
        if by_holon {
            ledger.did(Side::Holon, &start, &cut);
        }
        if lost {
            ledger.records_went_back(if taken { &cut } else { &start }, &pasted);
        }
        seen.notices = vec![notice(
            About::Line(EntityUri::block(&id)),
            What::Overruled(Overruled::Life),
        )];
        let told = super::judge::tells_a_cut_of_lost_records(&seen.notices[0], &ledger);
        assert_eq!(told, form == 7, "{form}");
        if !by_holon {
            assert_eq!(rules(&seen, &ledger).contains(&7), form != 7, "{form}");
        }
    }
}

/// The person cuts a line of a row of four and pastes it. Holon deleted `gone`.
#[test]
fn a_deleted_line_can_go_only_when_it_stands_on_the_same_side_of_each_line() {
    for (order, gone, can_go) in [
        ([1, 0, 2, 3], 0, false),
        ([1, 0, 2, 3], 1, false),
        ([2, 0, 1, 3], 0, false),
        ([1, 0, 2, 3], 2, true),
        ([1, 2, 3, 0], 0, false),
        ([1, 2, 3, 0], 1, false),
        ([3, 0, 1, 2], 3, false),
        ([2, 3, 0, 1], 1, false),
        ([0, 2, 1, 3], 0, true),
        ([0, 2, 1, 3], 3, true),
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
            deleted.deleted_and_did_not_move(&id),
            can_go,
            "{order:?}, {id}"
        );
        let word = format!("w{}", gone + 20);
        assert_eq!(
            deleted.word_that_did_not_move(&word),
            can_go,
            "{order:?}, {id}"
        );
        // A neighbour that passes it in a cut and a paste is a reason for a
        // notice, and one that comes back to its place is none.
        let first = if gone == 0 { 1 } else { 0 };
        let mut passed = Ledger::default();
        passed.did(Side::Holon, &start, &without);
        let mut cut = start.clone();
        let taken = cut.get_mut("p1").unwrap().remove(first);
        passed.did(Side::Outside, &start, &cut);
        assert!(!passed.contested(&id), "{gone}");
        let mut last = cut.clone();
        let to = if gone == 0 { 0 } else { 3 };
        last.get_mut("p1").unwrap().insert(to, taken);
        passed.did(Side::Outside, &cut, &last);
        assert!(passed.contested(&id), "{gone}");
        passed.did(Side::Outside, &last, &cut);
        passed.did(Side::Outside, &cut, &start);
        assert!(!passed.contested(&id), "{gone}");
        let mut alive = Ledger::default();
        alive.did(Side::Outside, &start, &page(order.map(line).to_vec()));
        assert!(
            !alive.deleted_and_did_not_move(&id),
            "Holon deleted nothing"
        );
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

/// Holon moved l3 to p2 or made a page of it, and the old file shows it still:
/// what the person does there is done to the line.
#[test]
fn an_act_in_the_old_file_of_a_moved_line_is_an_act_on_the_line() {
    for (moves, is_a_page, deletes) in [
        (true, false, true),
        (true, false, false),
        (true, true, true),
        (false, false, true),
    ] {
        let (seen, mut ledger) = sound();
        let mut store = seen.store.clone();
        let mut files = seen.store.clone();
        if moves {
            let line = store.get_mut("p1").unwrap().remove(2);
            match is_a_page {
                true => _ = store.insert("l3".into(), Vec::new()),
                false => store.get_mut("p2").unwrap().push(line),
            }
            ledger.did(Side::Holon, &seen.store, &store);
            let new = if is_a_page { "l3" } else { "p2" };
            files.insert(new.into(), store[new].clone());
        }
        let before = files.clone();
        let lines = files.get_mut("p1").unwrap();
        match deletes {
            true => _ = lines.remove(2),
            false => lines[2].text.push_str(" w7"),
        }
        ledger.did(Side::Outside, &before, &files);
        ledger.at_rest();
        let form = format!("{moves} {is_a_page} {deletes}");
        let excused = judge::moved_while_deleted(Some("l3"), &ledger);
        assert!(!excused, "a notice must tell it: {form}");
        if moves && !is_a_page {
            let deleted = ledger.left_by_one_side("p2").map(|(_, deleted)| deleted);
            assert_eq!(deleted, deletes.then(|| ["l3".to_string()].into()), "{form}");
        }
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

/// PASTEISORIGINAL1987: the word may go only when the file never showed the id
/// of the paste, Holon had changed the paste, and Holon read no text between.
#[test]
fn an_original_goes_with_its_paste_only_when_no_file_showed_the_id_of_the_paste() {
    for (own_id, changed, read, excused) in [
        (false, true, false, true),
        (true, true, false, false),
        (false, false, false, false),
        (false, true, true, false),
    ] {
        let (mut seen, mut ledger) = sound();
        let start = seen.store.clone();
        let line = start["p2"][2].clone();
        let paste = Line {
            id: Some("paste".into()),
            ..line.clone()
        };
        let with = |view: &View, line: &Line| {
            let mut view = view.clone();
            view.get_mut("p1").unwrap().push(line.clone());
            view
        };
        let shown = with(&start, if own_id { &paste } else { &line });
        ledger.second_made(std::slice::from_ref(&line));
        ledger.did(Side::Outside, &start, &shown);
        if changed {
            let store = with(&start, &paste);
            ledger.did(Side::Holon, &store, &start);
            ledger.pastes_changed(&shown, &store, &start);
        }
        ledger.did(Side::Outside, &shown, &start);
        if read {
            ledger.file_was_read("p1");
        }
        ledger.did(Side::Outside, &start, &with(&start, &line));
        let mut moved = start.clone();
        moved.get_mut("p2").unwrap().remove(2);
        ledger.did(Side::Outside, &with(&start, &line), &with(&moved, &line));
        seen.store = moved;
        let file = seen.files.get_mut("b.outline").unwrap();
        file.text = file.text.replace(&line.text, "");
        lines_of(&mut seen, "b.outline").remove(2);
        let lost = rules(&seen, &ledger).contains(&1);
        assert_eq!(lost, !excused, "{own_id} {changed} {read}");
    }
}

/// Rule 8: only the order without the word needs the reason, and must have it.
#[test]
fn an_original_goes_with_its_paste_only_in_an_order_with_the_reason() {
    for (reason_without, reason_with) in [(true, false), (false, true), (false, false)] {
        let (mut with, _) = sound();
        let (mut without, _) = sound();
        let word = without.store.get_mut("p2").unwrap().remove(2).text;
        let file = without.files.get_mut("b.outline").unwrap();
        file.text = file.text.replace(&word, "");
        lines_of(&mut without, "b.outline").remove(2);
        for (seen, reason) in [(&mut without, reason_without), (&mut with, reason_with)] {
            seen.in_place_of_a_paste
                .extend(reason.then(|| word.clone()));
        }
        for (x, y) in [(&with, &without), (&without, &with)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::IN_PLACE_OF_ITS_PASTE));
            assert_eq!(excused, reason_without, "{same:?}");
            assert_eq!(same.is_err(), !reason_without, "{same:?}");
        }
    }
}

/// CUTINSLOT1987: the notice comes when the slot is read, so its reason must
/// stand before the next rest: the cut in the slot AND the paste in the old file.
#[test]
fn a_cut_line_is_beside_its_paste_before_the_rest() {
    let line = |id: &str| Line {
        id: Some(id.into()),
        depth: 0,
        text: format!("w{}", &id[1..]),
    };
    let page = vec![line("l3"), line("p9")];
    for [pasted, in_slot] in [[true, true], [true, false], [false, true], [false, false]] {
        let mut ledger = Ledger::default();
        let view = |old: &[Line]| {
            View::from([("p1".into(), page.clone()), ("p9".into(), old.to_vec())])
        };
        ledger.did(Side::Holon, &View::new(), &view(&[]));
        ledger.as_lines.insert("p9".into(), ("p1".into(), "w9".into()));
        let old = [line("l8"), line("l3")];
        let old = &old[..1 + usize::from(pasted)];
        ledger.did(Side::Outside, &view(&[]), &view(old));
        if in_slot {
            ledger.cut_while_written("p1", &page, &page[1..]);
        }
        assert_eq!(ledger.is_beside_its_paste("l3"), pasted && in_slot, "{pasted} {in_slot}");
    }
}

/// The user makes a line a page, and its old file stands. Told as the second
/// file it has a reason only when it stood there and both name the page.
#[test]
fn an_old_file_is_told_beside_the_page_that_was_its_line() {
    let [old, home] = ["a.outline", "b/a.outline"];
    let told = notice(
        About::File(path(old)),
        What::Refused(Cause::SecondFile { home: path(home) }),
    );
    for [stood, same_page] in [[true, true], [true, false], [false, true]] {
        let mut ledger = Ledger::default();
        if stood {
            ledger.stood_before_the_page.insert(old.into());
        }
        let mut seen = Seen::default();
        let of = if same_page { "p1" } else { "p2" };
        for (path, page) in [(old, "p1"), (home, of)] {
            let text = format!("#+ID: {page}\n#+TITLE: a\n- w1 <<l1>>\n");
            seen.known.insert(path.into(), text);
        }
        let right = stood && same_page;
        assert_eq!(has_a_reason(&told, &seen, &ledger), right, "{stood} {same_page}");
    }
}

/// A person acts in a file. It says how all lines of the page stand, except
/// when the file came back with an older text or was the old file of a line.
#[test]
fn an_act_in_an_older_text_does_not_say_how_the_page_stands() {
    let view = |text: &str| {
        let line = Line { id: Some("l1".into()), depth: 0, text: text.into() };
        View::from([("p1".into(), vec![line])])
    };
    for older in [false, true] {
        let mut ledger = Ledger::default();
        ledger.did(Side::Holon, &View::new(), &view("w1 w7"));
        ledger.accept(&view("w1 w7"));
        if older {
            ledger.shows_an_old_text("p1");
        }
        ledger.did(Side::Outside, &view("w1"), &view("w1 w8"));
        assert_eq!(ledger.left_by_one_side("p1").is_none(), older, "older {older}");
    }
    for was_line in [false, true] {
        let mut ledger = Ledger::default();
        ledger.did(Side::Holon, &View::new(), &view("w1"));
        ledger.accept(&view("w1"));
        if was_line {
            ledger.as_lines.insert("p1".into(), ("p2".into(), "w9".into()));
            ledger.did(Side::Outside, &view("w1"), &view("w1 w8"));
            ledger.as_lines.clear();
        }
        ledger.did(Side::Holon, &view("w1"), &view("w1 w5"));
        assert_eq!(ledger.left_by_one_side("p1").is_none(), was_line, "line {was_line}");
    }
}

/// A person pastes l3 into the old file of the line p9 on its own page, then
/// cuts it at its first place. It is gone only when the paste goes too, or when
/// the new file showed it below p9; double only when the cut stands in a slot.
#[test]
fn a_line_pasted_into_an_old_file_stands_on_the_page_of_its_line() {
    let named = |id: &str, depth| Line {
        id: Some(id.into()),
        depth,
        text: format!("w{}", &id[1..]),
    };
    let view = |page: &[Line], old: &[Line]| {
        View::from([("p1".into(), page.to_vec()), ("p9".into(), old.to_vec())])
    };
    let (top, line, own) = (named("p9", 0), named("l3", 0), named("l8", 0));
    let below = Line { depth: 1, ..line.clone() };
    for form in 0..16 {
        let [pasted, written, in_slot, twice] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        let mut page = vec![line.clone(), top.clone()];
        ledger.did(Side::Holon, &View::new(), &view(&page, &[]));
        ledger.as_lines.insert("p9".into(), ("p1".into(), top.text.clone()));
        let old = [own.clone(), line.clone()];
        let old = &old[..1 + usize::from(pasted)];
        ledger.did(Side::Outside, &view(&page, &old[..1]), &view(&page, old));
        if written {
            page = vec![top.clone(), below.clone()];
        }
        let without = [top.clone()];
        ledger.did(Side::Outside, &view(&page, old), &view(&without, old));
        assert_eq!(!ledger.tokens["l3"].at.is_empty(), pasted && !written, "{form}");
        if in_slot {
            ledger.cut_while_written("p1", &page, &without);
        }
        let copy = Line { id: Some("copy".into()), ..below.clone() };
        let store = match twice {
            true => view(&[line.clone(), top.clone(), copy], &[]),
            false => view(&[top.clone(), below.clone()], &[]),
        };
        let double = ledger.stays_double(&store);
        assert_eq!(double, u64::from(pasted && in_slot && twice), "{form}");
        let stay = notice(About::Line(EntityUri::block("p1")), What::LinesStay([EntityUri::block("l3")].into()));
        let seen = Seen { store, ..Seen::default() };
        let beside = ledger.is_beside_its_paste("l3");
        assert_eq!(beside, pasted && in_slot, "{form}");
        // Only the paste stands: the person carried the line, and cut no text
        // that Holon keeps.
        let is_carried = pasted && !written && !in_slot;
        assert_eq!(has_a_reason(&stay, &seen, &ledger), !is_carried, "{form}");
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
fn a_value_is_gone_after_a_move_only_when_it_went_with_the_page_that_a_notice_names() {
    for form in 0..32 {
        let [deleted, put_back, stood, told, value] = [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let mut without = seen.store.clone();
        without.remove("p1");
        if deleted {
            ledger.did(Side::Holon, &seen.store, &without);
        }
        if put_back {
            ledger.did(Side::Outside, &without, &seen.store);
        }
        if stood {
            ledger.store_has_again(|| (seen.store.clone(), BTreeMap::new()));
        }
        if !value {
            seen.hidden.remove("l3").unwrap();
        }
        let about = if told { "p1" } else { "p2" };
        seen.notices = vec![notice(line(about), What::Overruled(Overruled::Life))];
        let moved = judge::moved_after_its_page_came_back("l3", &seen, &ledger);
        assert_eq!(moved, form == 15, "{form}");
    }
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
        let unread = What::CannotRead(Reason(why.into()));
        let unread = notice(About::File(path("a.outline")), unread);
        assert_eq!(judge::has_a_reason(&unread, &seen, &ledger), holds, "{failed:?} {why}");
    }
}

/// The job of a.outline waits for a call about b.outline, which ends well or not.
#[test]
fn a_time_limit_is_told_about_the_file_of_the_job_that_hung() {
    let carried = Carried {
        between: 11,
        paste_first: true,
        ..super::cases::carry("#1", 3, "*0", CarryWhat::CutAlone)
    };
    let steps = [Step::DeletePage("@1"), Step::Carry(carried), Step::Go(3), Step::Hang];
    for good in [true, false] {
        let mut files = Files::new(false, &[LAST]);
        files.run(&steps).expect("the hang is told");
        let trace = files.trace.join("\n");
        assert!(files.ledger.hung_jobs.contains("a.outline"), "{trace}");
        assert_eq!(files.ledger.hung, [Some("b.outline".to_string())], "{trace}");
        let (seen, _) = known();
        files.step(Step::HangEnds(good));
        for (at, why, holds) in [
            ("a.outline", "the job took too long and starts again", true),
            ("c.outline", "the job took too long and starts again", false),
            ("a.outline", "no space", false),
        ] {
            let told = notice(About::File(path(at)), What::WriteWaits(Reason(why.into())));
            let has = judge::has_a_reason(&told, &seen, &files.ledger);
            assert_eq!(has, holds, "{good} {at} {why}");
        }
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
    let of_a = Some("a.outline".to_string());
    for (hung, why, holds) in [
        (vec![None], "SaveRecords hangs", true),
        (vec![None], "no space", false),
        (vec![of_a], "SaveRecords hangs", false),
        (vec![], "SaveRecords hangs", false),
    ] {
        let (mut seen, mut ledger) = known();
        let what = What::RecordNotSaved(Reason(why.into()));
        seen.notices = vec![notice(About::Vault, what)];
        let end = if holds { vec![] } else { vec![7] };
        ledger.hung = hung;
        assert_eq!(rules(&seen, &ledger), end, "{:?} {why}", ledger.hung);
    }
}

/// Only a told call that hangs may keep the row of a slot, and none keeps the
/// ids out of a file.
#[test]
fn a_file_never_lacks_ids_and_a_slot_its_row_only_beside_a_told_call_that_hangs() {
    for form in 0..16 {
        let [hangs, told, here, words] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let line = &mut lines_of(&mut seen, "b.outline")[0];
        line.id = None;
        if !words {
            line.text = "w4 w5".into();
        }
        if hangs {
            ledger.hung.push(None);
        }
        let at = path(if here { "b.outline" } else { "a.outline" });
        if told {
            let what = What::WriteWaits(Reason("TakeIn hangs".into()));
            seen.notices.push(notice(About::File(at), what));
        }
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let red = broken.iter().any(|(rule, _)| *rule == 3);
        assert!(red, "{form}: {broken:?}");
        let waits = judge::row_waits_for_a_hang("p2", &seen, &ledger);
        assert_eq!(waits, hangs && told && here, "{form}");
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
    // A copy that a person took away after Holon read it, and its home was read.
    for (went, home, holds) in [
        (true, Some(&a), true),
        (true, None, false),
        (false, Some(&a), false),
    ] {
        seen.known = home.map(|text| ("a.outline".into(), text.clone())).into_iter().collect();
        ledger.gone_paths = went.then(|| "c.outline".into()).into_iter().collect();
        assert_eq!(judge::read_both(&told, &seen, &ledger), holds, "{went} {home:?}");
        ledger.gone_paths.clear();
        ledger.put_over_home = went.then(|| "c.outline".into()).into_iter().collect();
        assert_eq!(judge::read_both(&told, &seen, &ledger), holds, "over: {went} {home:?}");
        ledger.put_over_home.clear();
    }
    // The file went after the read: only when it named the page of the copy.
    for (read, holds) in [(&a, true), (&b, false)] {
        seen.known = [("c.outline".to_string(), a.clone())].into();
        ledger.read_before_gone = [("a.outline".to_string(), read.clone())].into();
        assert_eq!(judge::read_both(&told, &seen, &ledger), holds, "{read:?}");
    }
    ledger.read_before_gone.clear();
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

/// Which of the two files went since the last rest: a notice about them can
/// come for a time only when one of them did.
#[test]
fn a_second_file_is_told_for_a_time_only_when_one_of_the_two_just_went() {
    for (went, holds) in [
        (None, false),
        (Some("a.outline"), true),
        (Some("c.outline"), true),
        (Some("b.outline"), false),
    ] {
        let (_, mut ledger) = known();
        ledger.gone_paths = went.into_iter().map(String::from).collect();
        let home = path("a.outline");
        let what = What::Refused(Cause::SecondFile { home });
        let told = notice(About::File(path("c.outline")), what);
        assert_eq!(can_come_for_a_time(&told, &ledger), holds, "{went:?}");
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

/// Rule 7, all inputs: beside which file Holon made the one at the old path,
/// and which page the refused file has.
#[test]
fn a_file_is_second_beside_the_one_that_holon_made_while_nobody_could_read_it() {
    for made_for in [None, Some("c.outline"), Some("d.outline")] {
        for same_page in [true, false] {
            let (mut seen, mut ledger) = known();
            let of = if same_page { "a.outline" } else { "b.outline" };
            let text = seen.known[of].clone();
            seen.known.insert("c.outline".into(), text);
            if let Some(file) = made_for {
                ledger.made_beside_unread.insert("a.outline".into(), file.into());
            }
            let home = path("a.outline");
            let what = What::Refused(Cause::SecondFile { home });
            let told = notice(About::File(path("c.outline")), what);
            let right = made_for == Some("c.outline") && same_page;
            assert_eq!(
                super::judge::beside_the_one_made_for_it(&told, &seen, &ledger),
                right,
                "{made_for:?} {same_page}"
            );
        }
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

/// Assures that a page has a second file only as a copy of a person that nobody
/// can read and that a notice tells.
#[test]
fn a_page_has_a_copy_beside_its_file_only_while_it_is_told_as_unreadable() {
    for (copy, unreadable, told) in [
        (true, true, true),
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let (mut seen, mut ledger) = known();
        let file = seen.files["a.outline"].clone();
        seen.files.insert("c.outline".into(), file);
        if copy {
            ledger.copies.insert("c.outline".into());
        }
        if unreadable {
            ledger.unreadable.insert("c.outline".into());
        }
        seen.notices = Vec::from_iter(told.then(|| cannot_read("c.outline")));
        let red = rules(&seen, &ledger);
        let holds = copy && unreadable && told;
        assert_eq!(
            red.contains(&2),
            !holds,
            "{copy} {unreadable} {told}: {red:?}"
        );
    }
}

/// Assures that a line that Holon moved is wanted at its new place when a person
/// deletes its old file, if the new file shows it, and nowhere if no file does.
#[test]
fn a_moved_line_goes_with_its_old_file_only_when_no_other_file_shows_it() {
    for written in [true, false] {
        let (seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut moved = old.clone();
        let line = moved.get_mut("p2").unwrap().remove(0);
        moved.get_mut("p2").unwrap()[0].depth = 0;
        let id = line.id.clone().unwrap();
        moved.get_mut("p1").unwrap().push(line.clone());
        ledger.did(Side::Holon, &old, &moved);
        let mut files = old.clone();
        if written {
            files.get_mut("p1").unwrap().push(line);
        }
        let mut left = files.clone();
        left.remove("p2");
        ledger.did(Side::Outside, &files, &left);
        let wanted = BTreeSet::from_iter(written.then(|| "p1".to_string()));
        assert_eq!(ledger.tokens[&id].at, wanted, "{written}");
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

/// LINEBELOWSTAYS1987. The three conditions are all inputs: l5 stands below l4
/// in the file of p2, and the file of p1 shows l4 when that one goes.
#[test]
fn a_line_stays_below_another_one_only_when_its_file_came_and_went_since_the_rest() {
    for form in 0..8 {
        let [came, moved, shown] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let [l4, l5] = [0, 1].map(|at| old["p2"][at].clone());
        assert_eq!((l4.depth, l5.depth), (0, 1));
        let mut new = old.clone();
        new.remove("p2");
        let page = new.get_mut("p1").unwrap();
        if moved {
            page.push(l4);
        }
        if shown {
            page.push(Line { depth: 0, ..l5.clone() });
        }
        ledger.did(Side::Outside, &old, &new);
        ledger.accept(&new);
        if came {
            ledger.did(Side::Outside, &new, &old);
            ledger.did(Side::Outside, &old, &new);
        }
        let stays = came && moved && !shown;
        let along = stays.then(|| ("l5".to_string(), "p1".to_string()));
        assert_eq!(ledger.taken_along, BTreeSet::from_iter(along), "{form}");
        if stays {
            let lines: Vec<Line> = new["p1"].iter().cloned().chain([l5]).collect();
            seen.store = View::from([("p1".into(), lines.clone())]);
            seen.files.remove("b.outline");
            let file = seen.files.get_mut("a.outline").unwrap();
            file.page.as_mut().unwrap().1 = lines;
            for along in [true, false] {
                if !along {
                    ledger.taken_along.clear();
                }
                let broken = rules(&seen, &ledger);
                assert_eq!([3, 6].map(|rule| broken.contains(&rule)), [!along; 2], "{broken:?}");
            }
        }
    }
}

/// The four conditions are all inputs.
#[test]
fn a_copy_has_a_line_of_a_page_only_when_its_file_went_and_another_one_has_it_changed() {
    for form in 0..16 {
        let [file_goes, moved, changed, its_text] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut new = old.clone();
        let mut line = new.get_mut("p2").unwrap().remove(0);
        assert_eq!((line.id.as_deref(), &*line.text), (Some("l4"), "w4"));
        new.get_mut("p2").unwrap()[0].depth = 0;
        if file_goes {
            new.remove("p2");
        }
        if changed {
            line.text = "w4 w1".into();
        }
        if moved {
            new.get_mut("p1").unwrap().push(line);
        }
        ledger.did(Side::Outside, &old, &new);
        let text = if its_text { "w4" } else { "w5" };
        let text = format!("#+ID: p2\n#+TITLE: b\n- {text} <<l4>>\n");
        let right = judge::is_copy_of_a_page_without_a_file(&text, &ledger);
        assert_eq!(right, form == 15, "{form}");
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

/// All forms, not drawn ones: the last copy leaves a word away only when the last
/// sync had it and Holon has it no more.
#[test]
fn a_word_stays_away_from_the_last_copy_only_when_holon_replaced_it() {
    for (synced, replaced) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        let known = if synced { text } else { text.replace("w1", "w0") };
        files.known_of_page.insert("p1".into(), known);
        files.copy_file("a.outline", "c.outline").unwrap();
        if replaced {
            files.holon_edit("p1", Op::Replace, 0).unwrap();
        }
        files.lose_file("a.outline");
        let away = files.ledger.tokens["w1"].at.is_empty();
        assert_eq!(away, synced && replaced, "{synced} {replaced}");
    }
}

/// All forms, not drawn ones: a line that the last copy brings back may lack its
/// hidden value only when Holon deleted it, before or after the copy was made,
/// also when a person then took it out of the file that still showed it.
#[test]
fn the_last_copy_brings_a_line_back_that_only_holon_deleted() {
    let forms = [(true, false), (false, true), (true, true)]
        .into_iter()
        .flat_map(|by| [true, false].map(|copy_first| (by, copy_first)));
    for ((by_holon, then_by_person), copy_first) in forms {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        if copy_first {
            files.copy_file("a.outline", "c.outline").unwrap();
        }
        if by_holon {
            files.holon_edit("p1", Op::Delete, 0).unwrap();
        }
        if then_by_person {
            files.edit("a.outline", Op::Delete, 0).unwrap();
        }
        if !copy_first {
            files.copy_comes("c.outline", "p1", &text);
        }
        files.ledger.at_rest();
        files.known.insert("a.outline".into(), text.replace("w1", "w0"));
        files.lose_file("a.outline");
        let back = files.ledger.came_back.contains("l1");
        assert_eq!(back, by_holon, "{by_holon} {then_by_person} {copy_first}");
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
    ledger.only_the_copy_is_left("p1", "c.outline", None);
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
        ledger.crash(&mem, &old, &outside, false);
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
    // The path alone names an org page without the property `title`.
    let mut by_path = sound().0;
    by_path.named_by_path.insert("p1".into());
    assert_eq!(
        rules(&by_path, &ledger),
        [NAME],
        "the file shows a title that the page does not have"
    );
    by_path.files.get_mut("a.outline").unwrap().title = None;
    assert_eq!(rules(&by_path, &ledger), [0; 0]);
    by_path.named_by_path.clear();
    assert_eq!(
        rules(&by_path, &ledger),
        [NAME],
        "the file does not show the title of the page"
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

/// Assures that the name of an exchange stands only with one notice about the
/// title of Holon, and that a plain rename gives way. These are all rows.
#[test]
fn rule_11_the_name_of_an_exchange_stands_with_a_notice() {
    use_org(true);
    let files = Files::new(true, &[0]);
    for (exchanged, renamed_later, notices, right) in [
        (true, false, 1, true),
        (true, false, 0, false),
        (true, false, 2, false),
        (false, false, 1, false),
        (true, true, 1, false),
    ] {
        let (mut seen, mut ledger) = (files.seen(), files.ledger.clone());
        ledger.names_now(&seen);
        ledger.named("p1", Side::Holon, "c");
        ledger.named("p1", Side::Outside, "d");
        if exchanged {
            ledger.name_was_exchanged("p1");
        }
        if renamed_later {
            ledger.named("p1", Side::Outside, "d");
        }
        call(&mut seen, "a.outline", "d");
        let file = seen.files.remove("a.outline").unwrap();
        seen.files.insert("d.outline".into(), file);
        let old = What::OldTitle("c".into());
        let told = notice(About::Line(EntityUri::block("p1")), old);
        seen.notices = vec![told; notices];
        let red = rules(&seen, &ledger);
        let what = format!("{exchanged} {renamed_later} {notices}: {red:?}");
        assert_eq!(!red.contains(&NAME), right, "{what}");
    }
    use_org(false);
}

/// Assures that a rest beside an unreadable file settles the names of the other
/// pages only, and that an earlier title gives the file no other name.
#[test]
fn a_file_has_only_a_name_that_its_page_had() {
    for (unread, name, rest, right) in [
        ("b.outline", "c", true, true),
        ("a.outline", "c", true, false),
        ("b.outline", "e", true, false),
        ("b.outline", "c", false, true),
        ("b.outline", "e", false, false),
    ] {
        let files = Files::new(false, &[0]);
        let (mut seen, mut ledger) = (files.seen(), files.ledger.clone());
        ledger.names_now(&seen);
        ledger.named("p1", Side::Holon, "c");
        if rest {
            let mut then = seen.clone();
            call(&mut then, "a.outline", "c");
            if unread == "b.outline" {
                let file = then.files.remove("a.outline").unwrap();
                then.files.insert("c.outline".into(), file);
            }
            ledger.unreadable.insert(unread.into());
            ledger.names_now(&then);
            ledger.unreadable.clear();
            let settled = ledger.was_called("p1", "c");
            assert_eq!(settled, unread == "b.outline", "{unread}");
            if !settled {
                continue;
            }
        }
        ledger.named("p1", Side::Holon, ".a");
        call(&mut seen, "a.outline", ".a");
        let file = seen.files.remove("a.outline").unwrap();
        seen.files.insert(format!("{name}.outline"), file);
        let red = rules(&seen, &ledger);
        assert_eq!(!red.contains(&NAME), right, "{unread} {name} {rest}: {red:?}");
    }
}

/// Assures that only a page without a name at the last rest has a first title,
/// and that it gives its file no other name.
#[test]
fn the_first_title_names_the_file_of_a_new_page_only() {
    for (new, name, right) in [(true, "c", true), (true, "e", false), (false, "c", false)] {
        let files = Files::new(false, &[0]);
        let (mut seen, mut ledger) = (files.seen(), files.ledger.clone());
        if !new {
            ledger.names_now(&seen);
        }
        ledger.had_the_title("p1", "c");
        ledger.named("p1", Side::Holon, ".a");
        call(&mut seen, "a.outline", ".a");
        let file = seen.files.remove("a.outline").unwrap();
        seen.files.insert(format!("{name}.outline"), file);
        let red = rules(&seen, &ledger);
        assert_eq!(!red.contains(&NAME), right, "{new} {name}: {red:?}");
    }
}

/// DELETEDINTHECOPY1987: a line that a person deleted in the copy goes only
/// when the person deleted the file too, and never with a word of Holon.
// Not drawn: each row changes one fact of the first.
#[test]
fn a_line_deleted_in_a_copy_goes_only_with_the_file_that_a_person_deleted() {
    for (deleted, by_person, refused, typed, reds) in [
        (true, true, false, false, [false, false]),
        // The placeholder still has the word.
        (false, true, false, false, [false, true]),
        (true, false, false, false, [true, true]),
        (true, true, true, false, [true, true]),
        (true, true, false, true, [true, false]),
    ] {
        let mut files = Files::new(false, &[0]);
        files.copy_file("a.outline", "c.outline").unwrap();
        if typed {
            files.holon_edit("p1", Op::Append, 0).unwrap();
        }
        files.edit("c.outline", Op::Delete, 0).unwrap();
        if refused {
            files.records.disk.files.push(row("p1", "c.outline", "a", None));
        }
        match (deleted, by_person) {
            (false, _) => {
                files.step(super::Step::Placeholder("a.outline", true));
            }
            (true, true) => {
                files.step(super::Step::DeleteFile("a.outline"));
            }
            (true, false) => files.lose_file("a.outline"),
        }
        let mut seen = files.seen();
        let copy = view_lines(&files.outline("c.outline").unwrap().lines);
        seen.store.insert("p1".into(), copy);
        let red = rules(&seen, &files.ledger);
        let what = format!("{deleted} {by_person} {refused} {typed}: {red:?}");
        assert_eq!([1, 5].map(|rule| red.contains(&rule)), reds, "{what}");
    }
}

/// Assures that a page has an older title only from a text that came with it,
/// and that a refused name needs no notice only after a later name of the file.
#[test]
fn an_older_title_and_a_missing_notice_have_their_own_reasons() {
    let (mut first, ledger) = sound();
    call(&mut first, "a.outline", "d");
    let file = first.files.remove("a.outline").unwrap();
    first.files.insert("d.outline".into(), file);
    for (came, title, right) in [(Some("a"), "a", true), (Some("a"), "e", false), (None, "a", false)] {
        let (mut seen, mut ledger) = (sound().0, ledger.clone());
        ledger.names_now(&first);
        ledger.named("p1", Side::Outside, "a");
        if let Some(came) = came {
            ledger.title_came_with_a_text("p1", came);
        }
        call(&mut seen, "a.outline", title);
        let red = rules(&seen, &ledger);
        assert_eq!(!red.contains(&NAME), right, "{came:?} {title}: {red:?}");
    }
    let long = super::names::TOO_LONG;
    // `again`: Holon gives the same title once more after the rename.
    for (shown, renamed, again, right) in [
        (true, true, false, true),
        (false, true, false, false),
        (true, false, false, false),
        (true, true, true, false),
    ] {
        for rests in [false, true] {
            let (mut seen, mut ledger) = sound();
            ledger.names_now(&seen);
            ledger.named("p1", Side::Holon, long);
            let mut home = "a.outline";
            if renamed {
                ledger.file_showed("p1", if shown { long } else { "a" });
                ledger.named("p1", Side::Outside, "d");
                let file = seen.files.remove(home).unwrap();
                home = "d.outline";
                seen.files.insert(home.into(), file);
            }
            if again {
                ledger.named("p1", Side::Holon, long);
            }
            call(&mut seen, home, long);
            if rests {
                ledger.names_now(&seen);
            }
            let red = rules(&seen, &ledger);
            assert_eq!(!red.contains(&NAME), right, "{shown} {renamed} {again} {rests}: {red:?}");
        }
    }
}

/// Assures that a name of a person stands beside a new title of Holon only
/// when the title is another spelling of the old one.
#[test]
fn a_new_name_beside_another_title_gives_way_but_not_to_a_spelling() {
    for (title, right) in [("A", true), ("c", false)] {
        let (mut seen, mut ledger) = sound();
        ledger.names_now(&seen);
        ledger.named("p1", Side::Holon, title);
        ledger.named("p1", Side::Outside, "d");
        call(&mut seen, "a.outline", title);
        let file = seen.files.remove("a.outline").unwrap();
        seen.files.insert("d.outline".into(), file);
        let red = rules(&seen, &ledger);
        assert_eq!(!red.contains(&NAME), right, "{title}: {red:?}");
    }
}

/// Assures that the name of a file waits over a rest only for the answer to the
/// question about this file.
#[test]
fn the_name_of_an_emptied_file_waits_only_with_its_question() {
    use_org(true);
    for (asked, right) in [(Some("d.outline"), true), (Some("b.outline"), false), (None, false)] {
        let files = Files::new(true, &[0]);
        let (mut seen, mut ledger) = (files.seen(), files.ledger.clone());
        ledger.names_now(&seen);
        ledger.named("p1", Side::Outside, "d");
        let file = seen.files.remove("a.outline").unwrap();
        seen.files.insert("d.outline".into(), file);
        let mut waits = seen.clone();
        if let Some(asked) = asked {
            let about = About::File(FileKey::parse(asked).unwrap());
            waits.notices.push(notice(about, What::Refused(Cause::Emptied)));
        }
        ledger.names_now(&waits);
        call(&mut seen, "d.outline", "d");
        let red = rules(&seen, &ledger);
        assert_eq!(!red.contains(&NAME), right, "{asked:?}: {red:?}");
    }
    use_org(false);
}

/// Assures that a page takes an older title from its file only when a told copy
/// has the title that went, and that a line never goes so (OLDERTITLE1987).
#[test]
fn an_older_title_of_the_file_needs_a_told_copy_with_the_last_one() {
    let at = "a.kept-1.outline";
    for (in_copy, told, line_goes, right) in [
        ("e", true, false, true),
        ("a", true, false, false),
        ("e", false, false, false),
        ("e", true, true, false),
    ] {
        let (mut seen, mut ledger) = sound();
        let mut typed = seen.clone();
        call(&mut typed, "a.outline", "e");
        ledger.names_now(&typed);
        let text = seen.files["a.outline"].text.replace("TITLE: a", &format!("TITLE: {in_copy}"));
        seen.kept.insert(at.into(), text);
        if told {
            let at = FileKey::parse(at).unwrap();
            let lost = Vec::new();
            seen.notices.push(notice(About::File(at.clone()), What::KeptCopy { at, lost }));
        }
        if line_goes {
            seen.store.get_mut("p1").unwrap().pop();
            let file = seen.files.get_mut("a.outline").unwrap();
            let gone = file.page.as_mut().unwrap().1.pop().unwrap();
            file.text = file.text.replace(&gone.text, "");
        }
        let red = rules(&seen, &ledger);
        assert_eq!(!red.contains(&NAME), in_copy == "e" && told, "{in_copy} {told}: {red:?}");
        assert_eq!(red.is_empty(), right, "{in_copy} {told} {line_goes}: {red:?}");
    }
}

/// OLDERTITLE1987 after a title of Holon: the file keeps the name that it had at
/// the last rest, and no other one.
// Not drawn: the two rows are the two names that the file can have.
#[test]
fn an_older_title_leaves_the_file_its_last_name_only() {
    for (name, right) in [("a", true), ("d", false)] {
        let (mut seen, mut ledger) = sound();
        ledger.names_now(&seen);
        ledger.named("p1", Side::Holon, "e");
        let text = seen.files["a.outline"].text.replace("TITLE: a", "TITLE: e");
        seen.kept.insert("a.kept-1.outline".into(), text);
        let at = FileKey::parse("a.kept-1.outline").unwrap();
        let what = What::KeptCopy { at: at.clone(), lost: Vec::new() };
        seen.notices.push(notice(About::File(at), what));
        let file = seen.files.remove("a.outline").unwrap();
        seen.files.insert(format!("{name}.outline"), file);
        let red = rules(&seen, &ledger);
        assert_eq!(!red.contains(&NAME), right, "{name}: {red:?}");
    }
}

/// Assures that a copy that a look read is a twin of the renamed file only
/// without a record and with the text of that file.
#[test]
fn a_look_at_a_copy_makes_it_a_twin_only_without_a_record() {
    for (recorded, same, twin) in [(false, true, true), (true, true, false), (false, false, false)] {
        let mut files = Files::new(false, &[0]);
        files.copy_file("a.outline", "c.outline").unwrap();
        let text = files.disk.text("c.outline").unwrap().to_string();
        files.known.insert("c.outline".into(), text);
        if recorded {
            files.records.disk.files.push(row("p1", "c.outline", "a", None));
        }
        if !same {
            files.step(super::Step::Edit("a.outline", super::Op::Append, 0));
        }
        files.rename(&[("a.outline".into(), "d.outline".into())]);
        let is = files.ledger.twins.contains("c.outline");
        assert_eq!(is, twin, "{recorded} {same}");
    }
}

/// Assures that the notice of an emptied vault names a file with a new name only
/// while nobody can read it there.
#[test]
fn a_renamed_file_went_with_all_others_only_while_nobody_can_read_it() {
    for (unread, moved) in [(true, true), (false, true), (true, false)] {
        let mut files = Files::new(false, &[0]);
        if moved {
            files.rename(&[("a.outline".into(), "d.outline".into())]);
        }
        if unread {
            files.ledger.unreadable.extend(["a.outline".to_string(), "d.outline".to_string()]);
        }
        let mut seen = files.seen();
        seen.known_pages.insert("p1".into(), "a.outline".into());
        seen.all_went.clear();
        seen.none_left = true;
        let gone = BTreeSet::from([path("a.outline")]);
        let told = notice(About::Vault, What::GoneTogether { files: gone, none_left: true });
        let right = has_a_reason(&told, &seen, &files.ledger);
        assert_eq!(right, unread && moved, "{unread} {moved}");
    }
}

/// Assures that the vault cannot be read only with the reason of a listing that
/// failed.
#[test]
fn a_vault_that_cannot_be_read_is_told_only_after_a_failed_listing() {
    for (failed, right) in [(Some("the listing failed"), true), (Some("another"), false), (None, false)] {
        let mut files = Files::new(false, &[0]);
        files.ledger.failed.extend(failed.map(|why| (None, why.to_string())));
        let why = What::CannotRead(Reason("the listing failed".into()));
        let told = notice(About::Vault, why);
        assert_eq!(has_a_reason(&told, &files.seen(), &files.ledger), right, "{failed:?}");
    }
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

/// Assures that a line can go after the question about its emptied file when the
/// next text lacks it, not while the question is open, and not when the person
/// had filled the file again before the rest.
#[test]
fn a_line_goes_only_after_the_question_about_its_file() {
    for (fills, answers, end) in [
        (false, true, vec![]),
        (false, false, vec![1, 3, 5]),
        (true, false, vec![1, 5]),
    ] {
        let still_lost = Vec::from_iter(end.iter().copied().filter(|rule| *rule != 5));
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut empty = old.clone();
        empty.insert("p1".into(), Vec::new());
        ledger.did(Side::Outside, &old, &empty);
        if fills {
            ledger.did(Side::Outside, &empty, &old);
        }
        ledger.accept(&old);
        if answers {
            let mut next = old.clone();
            next.get_mut("p1").unwrap().remove(1);
            ledger.did(Side::Outside, &empty, &next);
        }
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
        assert_eq!(rules(&seen, &ledger), end, "{fills} {answers}");
        // The next rest asks for a lost word again. Without an answer the
        // question is open, so the page is not as the person left it.
        ledger.accept(&seen.store);
        assert_eq!(rules(&seen, &ledger), still_lost, "{fills} {answers}, one rest later");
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
        files.seen_empty.insert("a.outline".into());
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

/// `l2` stays although the person cut it: a stop inside its take-in with a
/// notice, or a stop that took the store back, explains it.
#[test]
fn a_cut_line_stays_only_after_a_stop() {
    for bits in 0..32 {
        let [doubt, told, older, on_page, by_holon] =
            [1, 2, 4, 8, 16].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        let page = if on_page { "p1" } else { "p2" };
        let mut left = seen.store["p1"].clone();
        left.retain(|l| l.id.as_deref() != Some("l2"));
        let side = if by_holon { Side::Holon } else { Side::Outside };
        removed(&mut ledger, side, "l2");
        ledger.stopped_in_doubt = doubt;
        if told {
            let lines = [EntityUri::block("l2")].into();
            seen.notices.push(notice(line(page), What::LinesStay(lines)));
        }
        if older {
            (ledger.on_older_page).insert(("l2".to_string(), page.to_string()));
        }
        let lines = &seen.store["p1"];
        let is = super::judge::stays_after_a_stop("p1", &left, lines, &seen, &ledger);
        let wanted = if doubt && told && on_page {
            Some(super::judge::STAYS_IN_DOUBT)
        } else {
            (older && on_page && !by_holon).then_some(super::judge::OLDER_PAGE_HAS_IT)
        };
        assert_eq!(is, wanted, "{bits}");
        let mut less = left.clone();
        less.push(Line { text: "gone".into(), ..left[0].clone() });
        let is = super::judge::stays_after_a_stop("p1", &less, lines, &seen, &ledger);
        assert_eq!(is, None, "a line of the person is not there, {bits}");
    }
}

/// The notice that `l2` is back has a reason only when an older store has it on
/// the page where it stands, and a person deleted it in a file.
#[test]
fn a_line_back_on_an_older_page_is_told_with_a_reason() {
    for bits in 0..8 {
        let [older, on_page, by_holon] = [1, 2, 4].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        let side = if by_holon { Side::Holon } else { Side::Outside };
        removed(&mut ledger, side, "l2");
        if older {
            let page = if on_page { "p1" } else { "p2" };
            (ledger.on_older_page).insert(("l2".to_string(), page.to_string()));
        }
        let told = notice(line("l2"), What::PutBack);
        seen.notices.push(told.clone());
        let has = super::judge::has_a_reason(&told, &seen, &ledger);
        assert_eq!(has, older && on_page && !by_holon, "{bits}");
    }
}

/// Only a store call without an answer that took `l2` off its page explains the
/// notice that it is back, and only while the line stands one time.
#[test]
fn a_line_back_after_a_store_call_without_an_answer_is_told_with_a_reason() {
    for what in [What::PutBack, What::Overruled(Overruled::Life), What::Overruled(Overruled::Place)] {
        for bits in 0..16 {
            let [open, twice, gone, other] = [1, 2, 4, 8].map(|bit| bits & bit != 0);
            let (mut seen, mut ledger) = sound();
            let at = (seen.store["p1"].iter()).position(|l| l.id.as_deref() == Some("l2")).unwrap();
            let l2 = seen.store["p1"][at].clone();
            if gone {
                seen.store.get_mut("p1").unwrap().remove(at);
            }
            if twice {
                seen.store.get_mut("p2").unwrap().extend([l2.clone(), l2]);
            }
            if open {
                (ledger.changed_without_an_answer).insert(if other { "l3" } else { "l2" }.into());
            }
            let told = notice(line("l2"), what.clone());
            let right = open && !other && !twice && !gone && what != What::Overruled(Overruled::Place);
            assert_eq!(has_a_reason(&told, &seen, &ledger), right, "{bits} {what:?}");
        }
    }
}

/// `l2` is on `p2` although the person cut it back to `p1`: only an open call
/// and the notice explain it, and only for one line.
#[test]
fn a_line_cut_back_in_an_open_call_stays_one_time_and_told() {
    for bits in 0..16 {
        let [open, told, twice, other_page] = [1, 2, 4, 8].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        let left = seen.store.clone();
        let p1 = seen.store.get_mut("p1").unwrap();
        let at = p1.iter().position(|l| l.id.as_deref() == Some("l2")).unwrap();
        let line_back = if twice { p1[at].clone() } else { p1.remove(at) };
        seen.store.get_mut("p2").unwrap().push(line_back);
        if open {
            ledger.back_in_open_call.insert("l2".into());
        }
        if told {
            let lines = [EntityUri::block("l2")].into();
            let page = if other_page { "p3" } else { "p2" };
            seen.notices.push(notice(line(page), What::LinesStay(lines)));
        }
        let wanted = open && told && !twice && !other_page;
        for page in ["p1", "p2"].into_iter().filter(|page| left[*page] != seen.store[*page]) {
            let texts = [&left[page][..], &seen.store[page][..]];
            let is = super::judge::stays_in_open_call(page, texts, &seen, &ledger);
            assert_eq!(is, wanted, "{bits} {page}");
        }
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

/// `l2` stands on `p1` as in the store that a stop took back, and at the stop
/// the files had it on `p2`: the notice has a reason, and without it the judge
/// is red.
#[test]
fn a_move_that_an_older_store_undid_is_told() {
    for bits in 0..16 {
        let [older, moved, told, both] = [1, 2, 4, 8].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        let saved = view_of(&Files::new(false, &[0]).store.mem);
        let mut after = saved.clone();
        let lines = after.get_mut("p1").unwrap();
        let at = lines.iter().position(|l| l.id.as_deref() == Some("l2")).unwrap();
        let line_there = lines.remove(at);
        after.get_mut("p2").unwrap().push(line_there);
        let files = if moved { &after } else { &saved };
        ledger.crash(&after, if older { &saved } else { &after }, files, older);
        if told {
            let mut lines = BTreeSet::from([EntityUri::block("l2")]);
            lines.extend(both.then(|| EntityUri::block("l3")));
            seen.notices.push(notice(line("p1"), What::LinesStay(lines)));
        }
        let wanted: &[u8] = match (older && moved, told) {
            (true, false) => &[6],
            (true, true) if !both => &[],
            (_, true) => &[7],
            (false, false) => &[],
        };
        assert_eq!(rules(&seen, &ledger), wanted, "{bits}");
    }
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

/// Assures that a line stays with a notice when a person took it out of an old
/// text that did not show its new word, and that a shown word is no excuse.
#[test]
fn a_notice_that_lines_stay_is_right_beside_a_word_that_the_old_text_lacked() {
    for shown in [false, true] {
        let (mut seen, mut ledger) = sound();
        let lines = seen.store.get_mut("p1").unwrap();
        let l2 = lines.iter_mut().find(|l| l.id.as_deref() == Some("l2"));
        let l2 = l2.unwrap();
        let old = l2.text.clone();
        l2.text += " w99";
        let in_old = if shown { l2.text.clone() } else { old };
        removed(&mut ledger, Side::Outside, "l2");
        ledger.line_was_cut_from_old_text("l2".into(), "p1", &in_old);
        let stay = notice(
            line("p1"),
            What::LinesStay([EntityUri::block("l2")].into()),
        );
        assert_eq!(has_a_reason(&stay, &seen, &ledger), !shown, "{shown}");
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
        // Another call of its job hangs, and no person deleted the page.
        (false, true, false, true, vec![5]),
    ] {
        let (mut seen, mut ledger) = known();
        match (page, line) {
            (false, _) => _ = seen.store.remove("p1"),
            (true, false) => _ = seen.store.get_mut("p1").unwrap().remove(2),
            (true, true) => lines_of(&mut seen, "a.outline").swap(0, 2),
        }
        ledger.hung = vec![Some("a.outline".into())];
        let knew = seen.known["a.outline"].clone();
        ledger.hung_reads.extend(read.then(|| ("a.outline".into(), knew)));
        seen.notices = Vec::from_iter(told.then(|| hangs.clone()));
        let form = format!("read {read}, told {told}, page {page}, line {line}");
        assert_eq!(rules(&seen, &ledger), end, "{form}");
    }
}

/// The empty page p3 has no file: excused only while a call for its free path
/// hangs and the person is told. All forms, not drawn ones.
#[test]
fn an_empty_page_waits_only_for_a_hanging_call_at_its_path() {
    for bits in 0..16 {
        let [hangs, told, empty, free] = [1, 2, 4, 8].map(|bit| bits & bit != 0);
        let mut files = Files::new(false, &[0]);
        files.empty_page("c").unwrap();
        let mut seen = files.seen();
        let empty_one = |(page, lines): (&String, &Vec<Line>)| lines.is_empty().then(|| page.clone());
        let page = seen.store.iter().find_map(empty_one).unwrap();
        if !empty {
            let lines = seen.store["p1"].clone();
            seen.store.insert(page.clone(), lines);
        }
        if !free {
            let other = seen.files["a.outline"].clone();
            seen.files.insert("c.outline".into(), other);
        }
        let at = if hangs { "c.outline" } else { "b.outline" };
        files.ledger.hung.push(Some(at.into()));
        if told {
            let why = What::WriteWaits(Reason("WriteOut hangs".into()));
            seen.notices = vec![notice(About::File(path("c.outline")), why)];
        }
        let mut excused = Excused::new();
        let mut red = judge(&seen, &files.ledger, &mut excused);
        red.extend(files.empty_pages_rest(&seen));
        let waits = hangs && told && empty && free;
        let form = format!("{hangs} {told} {empty} {free}: {red:?}");
        assert_eq!(excused.contains_key(judge::EMPTY_BESIDE_A_HANG), waits, "{form}");
        let about = |rule: u8| (red.iter()).any(|(of, why)| *of == rule && why.contains(&page));
        assert_eq!(about(2), !waits, "{form}");
        let no_file = red.iter().any(|(_, why)| why.contains("has no lines, no file"));
        assert_eq!(no_file, empty && !waits, "{form}");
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
    b.left_a_line.clear();
    for (page, may) in [("p2", false), ("p1", true)] {
        let mut a = a.clone();
        b.either_folder = BTreeSet::from([page.to_string()]);
        a.either_folder = b.either_folder.clone();
        let end = judge::same_end(&a, &b);
        assert_eq!(matches!(end, Ok(Same::But(_))), may, "{page}: {end:?}");
    }
    b.either_folder.clear();
    b.left_a_line = BTreeSet::from(["p1".to_string()]);
    gone.left_a_line = b.left_a_line.clone();
    assert!(judge::same_end(&a, &gone).is_err(), "no file");
    let mut both = a.clone();
    both.left_a_line = b.left_a_line.clone();
    assert!(
        judge::same_end(&both, &b).is_err(),
        "it left in both orders"
    );
}

/// A step that met another text is another event. One that met the same text is
/// none, also when the end has another one.
#[test]
fn two_orders_may_differ_when_a_step_met_another_text() {
    let end = |before: bool, op: Op| {
        let mut files = Files::new(false, &[0]);
        let at = if before { 0 } else { 2 };
        files.step(Step::Edit("a.outline", Op::Append, at));
        files.step(Step::Edit("a.outline", op, 0));
        files.seen()
    };
    for op in [Op::CutWords, Op::Replace, Op::Delete] {
        let (a, b) = (end(true, op), end(false, op));
        assert_eq!(
            judge::same_end(&a, &b),
            Ok(Same::But(judge::MET_ANOTHER_TEXT)),
            "{op:?}"
        );
        assert_eq!(judge::same_end(&a, &a), Ok(Same::All));
        for end in [&a, &b] {
            let mut lost = end.clone();
            lose(&mut lost, "w3");
            assert!(judge::same_end(&a, &lost).is_err(), "{op:?}: w3 is lost");
        }
    }
}

/// Takes the word out of the store and out of each file.
fn lose(seen: &mut Seen, word: &str) {
    for line in seen.store.values_mut().flatten() {
        line.text = line.text.replace(word, "");
    }
    for file in seen.files.values_mut() {
        file.text = file.text.replace(word, "");
    }
}

/// All inputs of the reason for a word that one of two orders has in a copy.
#[test]
fn two_orders_may_differ_by_a_removed_word_in_a_copy() {
    for form in 0..64 {
        let [here, there, copied, other_copy, stands, other_acts] =
            [1, 2, 4, 8, 16, 32].map(|bit| form & bit != 0);
        let (sound, _) = sound();
        let end = |copy: Option<&str>| {
            let mut seen = sound.clone();
            if let Some(text) = copy {
                let at = "a.kept-1.outline";
                seen.kept.insert(at.into(), text.into());
                let (at, lost) = (path(at), Vec::new());
                let what = What::KeptCopy {
                    at: at.clone(),
                    lost,
                };
                seen.notices = vec![notice(About::File(at), what)];
            }
            seen
        };
        let mut a = end(copied.then_some("- w9\n"));
        let mut b = end(other_copy.then_some("- w1\n"));
        if stands {
            both_sides(&mut a, 0, "w1 w9");
        }
        a.removed.extend(here.then(|| "w9".to_string()));
        b.removed.extend(there.then(|| "w9".to_string()));
        b.acts.extend(other_acts.then(|| "another line".to_string()));
        let only_copied = here && copied && !stands;
        let moment = only_copied && there && other_copy;
        let mut lost = b.clone();
        lose(&mut lost, "w4");
        for (x, y) in [(&a, &b), (&b, &a)] {
            let same = judge::same_end(x, y);
            let is = same == Ok(Same::But(judge::OTHER_MOMENT));
            assert_eq!(is, moment, "{form}: {same:?}");
            let differs = copied || stands;
            let decided = differs && !moment && other_acts && (!there || only_copied);
            let is = same == Ok(Same::But(judge::OTHER_ACTS));
            assert_eq!(is, decided, "{form}: {same:?}");
            assert_eq!(same.is_err(), differs && !moment && !decided, "{form}: {same:?}");
        }
        assert!(judge::same_end(&a, &lost).is_err(), "{form}: w4 is lost");
        assert!(judge::same_end(&lost, &a).is_err(), "{form}: w4 is lost");
    }
}

/// All inputs of the reason for a word that one of two orders lacks because its
/// persons did other things.
#[test]
fn two_orders_may_differ_by_a_word_only_when_a_person_decided_otherwise() {
    for form in 0..16 {
        let [other_acts, other_word_acts, removed, wanted] =
            [1, 2, 4, 8].map(|bit| form & bit != 0);
        if removed && wanted {
            continue;
        }
        let (mut a, _) = sound();
        let mut b = a.clone();
        both_sides(&mut a, 0, "w1 w9");
        b.acts.extend(other_acts.then(|| "another line".to_string()));
        if other_word_acts {
            b.acts.push("p1: [\"w1\"] for [\"w1 w9\"]".to_string());
        }
        b.removed.extend(removed.then(|| "w9".to_string()));
        b.wanted.extend(wanted.then(|| "w9".to_string()));
        let may = if removed { other_word_acts } else { !wanted && (other_acts || other_word_acts) };
        for (x, y) in [(&a, &b), (&b, &a)] {
            let same = judge::same_end(x, y);
            let is = same == Ok(Same::But(judge::OTHER_ACTS));
            assert_eq!(is, may, "{form}: {same:?}");
            assert_eq!(same.is_err(), !may, "{form}: {same:?}");
        }
    }
}

/// The first file of p3 came before or after its place changed. Each of the
/// other forms has another folder for no such reason.
#[test]
fn two_orders_may_differ_in_the_folder_that_the_first_place_of_a_page_gave() {
    let (mut a, _) = sound();
    let file = a.files["a.outline"].clone();
    let page = file.page.map(|(_, lines)| (Some("p3".to_string()), lines));
    let file = VaultFile { page, ..file };
    a.store.insert("p3".into(), a.store["p1"].clone());
    let with = |first: Option<&str>, home: &str, given: &[&str]| {
        let mut seen = a.clone();
        seen.files.insert(home.into(), file.clone());
        (seen.first_at).extend(first.map(|at| ("p3".to_string(), at.to_string())));
        let given = given.iter().map(|at| at.to_string()).collect();
        seen.paths_given.insert("p3".into(), given);
        seen
    };
    let (old, new) = ("a/c.outline", "b/c.outline");
    let one = with(Some(old), old, &[old, new]);
    for (other, may) in [
        (with(Some(new), new, &[old, new]), true),
        (with(Some(old), new, &[old, new]), false),
        (with(None, new, &[old, new]), false),
        (with(Some(new), new, &[old]), false),
        (with(Some(new), "d/c.outline", &[old, new]), false),
    ] {
        for (x, y) in [(&one, &other), (&other, &one)] {
            let end = judge::same_end(x, y);
            assert_eq!(end == Ok(Same::But(judge::OTHER_FOLDER)), may, "{end:?}");
            assert_eq!(end.is_err(), !may, "{end:?}");
        }
        let mut lost = other.clone();
        lose(&mut lost, "w4");
        assert!(judge::same_end(&one, &lost).is_err());
    }
}

/// The new page has its file once in both orders, in the folder of the old or
/// the new name.
#[test]
fn two_orders_may_differ_in_the_folder_of_a_page_made_during_a_rename() {
    let (mut a, _) = sound();
    let file = a.files.remove("a.outline").unwrap();
    let at = |paths: &[&str], made: bool| {
        let mut seen = a.clone();
        seen.files.extend(paths.iter().map(|path| (path.to_string(), file.clone())));
        let folders = BTreeSet::from(["c", "d"].map(String::from));
        seen.made_in_a_rename = (made.then(|| ("p1".to_string(), folders)).into_iter()).collect();
        seen
    };
    let old = at(&["c/a.outline"], true);
    let new = at(&["d/a.outline"], true);
    let folder = Ok(Same::But(judge::MADE_IN_A_RENAME));
    assert_eq!(judge::same_end(&old, &new), folder);
    assert_eq!(judge::same_end(&new, &old), folder);

    let mut text = new.clone();
    text.store.get_mut("p1").unwrap()[0].text = "other".into();
    for (one, other, why) in [
        (at(&["c/a.outline"], false), at(&["d/a.outline"], false), "no rename"),
        (old.clone(), at(&["e/a.outline"], true), "a third folder"),
        (old.clone(), at(&["d/b.outline"], true), "another name"),
        (old.clone(), at(&["c/a.outline", "d/a.outline"], true), "two times"),
        (old.clone(), at(&[], true), "no file"),
        (old, text, "another text"),
    ] {
        assert!(judge::same_end(&one, &other).is_err(), "{why}");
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

/// The path decides which of two files with one text is the file of the page:
/// a copy is no twin while only its file has a path where Holon read the page
/// or that a saved record names.
#[test]
fn a_copy_can_be_the_file_unless_holon_knows_the_page_only_at_the_other_path() {
    let (old, new, third) = ("a.outline", "d.outline", "c.outline");
    for (to, read, recorded, twin) in [
        (old, vec![old], None, true),
        (old, vec![old, new], None, true),
        (third, vec![old], None, true),
        (third, vec![old, new], None, false),
        (old, vec![new], None, false),
        (old, vec![new], Some(new), false),
        (old, vec![new], Some(old), true),
        (third, vec![new], Some(old), false),
    ] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text(old).unwrap().to_string();
        files.known_of_page.insert("p1".into(), text.clone());
        files.rename(&[(old.into(), new.into())]);
        for path in &read {
            files.known.insert((*path).into(), text.clone());
        }
        let rows = recorded.map(|file| row("p1", file, "a", None));
        files.records.disk.files.extend(rows);
        files.copy_file(new, to).unwrap();
        assert_eq!(
            files.ledger.twins.contains(to),
            twin,
            "{to} {read:?} {recorded:?}"
        );
    }
}

/// A copy is a twin by a saved record only when this record names the page at the
/// path of the copy.
#[test]
fn a_record_makes_a_copy_a_twin_only_at_its_own_path_and_page() {
    for (of, to, twin) in [
        ("p1", "a.outline", true),
        ("p1", "c.outline", false),
        ("p2", "a.outline", false),
    ] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        files.known_of_page.insert("p1".into(), text.clone());
        files.known.insert("d.outline".into(), text);
        files.records.disk.files = vec![row(of, "a.outline", "a", None)];
        files.rename(&[("a.outline".into(), "d.outline".into())]);
        files.copy_file("d.outline", to).unwrap();
        assert_eq!(files.ledger.twins.contains(to), twin, "{of} {to}");
    }
}

/// After a stop the two are twins only when no saved record names the page at
/// one of the two paths.
#[test]
fn a_stop_makes_a_copy_a_twin_only_without_a_record_of_one_path() {
    for (records, twin) in [
        (vec![], true),
        (vec![row("p2", "a.outline", "a", None)], true),
        (vec![row("p1", "a.outline", "a", None)], false),
        (vec![row("p1", "c.outline", "c", None)], false),
    ] {
        let form = format!("{records:?}");
        let mut files = Files::new(false, &[0]);
        files.copy_file("a.outline", "c.outline").unwrap();
        files.ledger.twins.clear();
        files.records.disk.files = records;
        files.twins_after_a_stop();
        assert_eq!(files.ledger.twins.contains("c.outline"), twin, "{form}");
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
            files
                .ledger
                .hung_reads
                .insert("b.outline".into(), String::new());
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
    for (unread, told, read, sound) in [
        (true, true, true, true),
        (false, false, true, false),
        (true, false, true, false),
        (true, true, false, false),
    ] {
        let (mut seen, mut ledger) = known();
        let before = seen.store.clone();
        seen.store.get_mut("p1").unwrap()[0].text = "w1 w9".into();
        ledger.did(Side::Holon, &before, &seen.store);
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
        if told {
            seen.notices.push(cannot_read("b.outline"));
        }
        let form = format!("{unread} {told} {read}");
        assert_eq!(!rules(&seen, &ledger).contains(&2), sound, "{form}");
        let asks = notice(page("p1"), What::NoFile(gone_with_news()));
        assert!(!sound || !has_a_reason(&asks, &seen, &ledger), "{form}");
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
/// and the moved file is still there, is the new file at its old path a new page.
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

/// The page stayed when its file went. What the person took out of the file before
/// goes when the file is back; what only Holon has, a line that Holon changed,
/// and what an older text of the page lacks are still wanted.
#[test]
fn what_a_person_took_out_before_the_file_went_goes_when_it_is_back() {
    let append = |at| Some((Op::Append, at));
    for (edit, holon, older, wanted) in [
        (Some(Op::Replace), None, false, vec!["w2", "w7"]),
        (Some(Op::Replace), append(1), false, vec!["w2", "w7", "w8"]),
        (Some(Op::Replace), append(2), false, vec!["w2", "w7", "w8"]),
        (Some(Op::Delete), None, false, vec!["w2"]),
        (Some(Op::Delete), append(2), false, vec!["w2", "w3", "w7"]),
        (Some(Op::Replace), None, true, vec!["w2", "w7"]),
        (None, append(2), false, vec!["w2", "w3", "w7"]),
    ] {
        let mut files = Files::new(false, &[0]);
        let synced = files.disk.text("a.outline").unwrap().to_string();
        files.known_of_page.insert("p1".into(), synced.clone());
        if let Some(op) = edit {
            files.edit("a.outline", op, 2).unwrap();
        }
        if let Some((op, at)) = holon {
            files.holon_edit("p1", op, at).unwrap();
        }
        files.lose_file("a.outline");
        let store = files.store_view();
        files.ledger.accept(&store);
        let (name, text) = files.lost.last().cloned().unwrap();
        if older {
            files.lost.push((name.clone(), synced));
        }
        files.bring_back(&name, &text).unwrap();
        let is_wanted = |w: &&str| (files.ledger.tokens.get(*w)).is_some_and(|t| !t.at.is_empty());
        let now = Vec::from_iter(["w2", "w3", "w7", "w8"].into_iter().filter(is_wanted));
        let form = format!("{edit:?} {holon:?} {older}");
        assert_eq!(now, wanted, "{form}");
        let counted = files.excused.get(ledger::TAKEN_OUT_BEFORE).copied();
        let goes = edit.is_some() && !older && !wanted.contains(&"w3");
        assert_eq!(counted.unwrap_or_default() > 0, goes, "{form}");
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
            match saw_gone {
                true => _ = files.seen_empty.insert("a.outline".into()),
                false => _ = files.known.insert("a.outline".into(), text),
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

/// What the next text of an emptied file takes away is not lost, at a later rest
/// either. A word is lost that goes while the question is open, that the next
/// text has, or that stood in another page.
#[test]
fn a_word_of_an_emptied_file_stays_away_after_the_next_text() {
    let next: [(&str, Option<Option<usize>>, &str, bool); 5] = [
        ("a text without the word", Some(Some(1)), "p1", false),
        ("the file is removed", Some(None), "p1", false),
        ("the question is open", None, "p1", true),
        ("a text with the word", Some(Some(3)), "p1", true),
        ("a word of another page", Some(Some(1)), "p2", true),
    ];
    for (title, next, page, lost) in next {
        for later in [false, true] {
            let (mut seen, mut ledger) = sound();
            let full = seen.store.clone();
            let mut empty = full.clone();
            empty.get_mut("p1").unwrap().clear();
            ledger.did(Side::Outside, &full, &empty);
            ledger.at_rest();
            ledger.accept(&full);
            if let Some(lines) = next {
                let mut then = empty.clone();
                match lines {
                    Some(n) => _ = then.insert("p1".into(), full["p1"][..n].to_vec()),
                    None => _ = then.remove("p1"),
                }
                ledger.did(Side::Outside, &empty, &then);
                ledger.at_rest();
            }
            both_sides(&mut seen, 1, "");
            both_sides(&mut seen, 2, "");
            if page == "p2" {
                both_sides_of(&mut seen, "p2", "b.outline", 0, "");
            }
            if later {
                ledger.accept(&seen.store);
            }
            let red = rules(&seen, &ledger).contains(&1);
            let why = judge(&seen, &ledger, &mut Excused::new());
            assert_eq!(red, lost, "{title}, later {later}: {why:?}");
        }
    }
}

/// Assures that two orders may end in other texts only by the words that a
/// change of a person met in one order and not in the other.
#[test]
fn two_orders_may_differ_by_a_change_that_met_another_text() {
    use Op::{Append, CutWords, Delete, Replace};
    for (op, met, ends, may) in [
        (Delete, ["w3", "w3 w9"], ["w3 w9", ""], true),
        (Delete, ["w3 w9", "w3 w9"], ["w3 w9", ""], false),
        (Replace, ["w3", "w3 w9"], ["w8 w9", "w8"], true),
        (CutWords, ["w3", "w3 w9"], ["w3 w9", ""], true),
        (Append, ["w3", "w3 w9"], ["w3 w8 w9", "w3 w9 w8"], true),
        // The same text met.
        (Replace, ["w3", "w3"], ["w8 w9", "w8"], false),
        (CutWords, ["w3 w9", "w3 w9"], ["w3 w9", ""], false),
        (Append, ["w3", "w3"], ["w3 w8 w9", "w3 w9 w8"], false),
        // An added word takes no other one away.
        (Append, ["w3", "w3 w9"], ["w3 w8 w9", "w3 w8"], false),
        // A word that no order met.
        (Replace, ["w3", "w3 w9"], ["w7 w8 w9", "w8"], false),
    ] {
        let [a, b] = [0, 1].map(|n| {
            let mut seen = sound().0;
            seen.store.get_mut("p1").unwrap()[2].text = ends[n].into();
            seen.met = vec![(op, met[n].into())];
            seen
        });
        for (x, y) in [(&a, &b), (&b, &a)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::MET_ANOTHER_TEXT));
            assert_eq!((excused, same.is_err()), (may, !may), "{op:?} {met:?} {ends:?}: {same:?}");
        }
    }
}

/// LINEBELOWSTAYS1987 for two orders: only the line that another one took
/// along may be in one end alone.
#[test]
fn two_orders_may_differ_by_a_line_that_another_one_took_along() {
    for form in 0..16 {
        let [along, other_word, other_place, renamed] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let a = sound().0;
        let mut b = a.clone();
        let l5 = ("l5".to_string(), "p2".to_string());
        assert_eq!(b.store["p2"][1].id.as_ref(), Some(&l5.0));
        b.store.get_mut("p2").unwrap().remove(1);
        let file = b.files.get_mut("b.outline").unwrap();
        file.text = (file.text.lines())
            .filter(|line| !line.contains("w5"))
            .map(|line| format!("{line}\n"))
            .collect();
        let [mut a, mut b] = [a, b].map(|mut seen| {
            seen.taken_along.extend(along.then(|| l5.clone()));
            seen
        });
        let p1 = b.store.get_mut("p1").unwrap();
        if other_word {
            p1[2].text.push_str(" w9");
        }
        if other_place {
            p1[1].depth = 0;
        }
        if renamed {
            let file = a.files.remove("a.outline").unwrap();
            a.files.insert("d.outline".into(), file);
        }
        let may = along && !other_word && !other_place && !renamed;
        for (x, y) in [(&a, &b), (&b, &a)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::TAKEN_ALONG));
            assert_eq!((excused, same.is_err()), (may, !may), "{form}: {same:?}");
        }
    }
}

/// SWITCHBACK1987 and LINEBELOWSTAYS1987: the page went in both orders. One has
/// its line below another one, the other has the page in a told copy. A word of
/// the copy that no person had deleted before is a difference.
#[test]
fn two_orders_may_differ_by_a_line_taken_along_and_a_copy_of_its_page() {
    const COPY: &str = "- w5\n- w6\n";
    for form in 0..32 {
        let [along, told, of_the_page, other_word, by_the_person] =
            [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let (mut a, _) = sound();
        let file = a.files.get_mut("b.outline").unwrap();
        file.text = (file.text.lines())
            .filter(|line| !line.contains("w5") && !line.contains("w6"))
            .map(|line| format!("{line}\n"))
            .collect();
        a.store.get_mut("p2").unwrap().truncate(2);
        let mut b = a.clone();
        a.store.get_mut("p2").unwrap().truncate(1);
        let at = "b.kept-1.outline";
        a.kept.insert(at.into(), COPY.into());
        let what = What::KeptCopy {
            at: path(at),
            lost: Vec::new(),
        };
        a.notices = Vec::from_iter(told.then(|| notice(About::File(path(at)), what)));
        a.copies_without_a_file.extend(of_the_page.then(|| COPY.to_string()));
        a.went_with_a_deleted_file.extend(by_the_person.then(|| "w6".to_string()));
        (b.taken_along).extend(along.then(|| ("l5".to_string(), "p2".to_string())));
        if other_word {
            b.store.get_mut("p2").unwrap()[0].text.push_str(" w9");
        }
        let end = match (along && !other_word, told, of_the_page && by_the_person) {
            (true, false, _) => Some(judge::TAKEN_ALONG),
            (true, true, true) => Some(judge::ALONG_OR_IN_A_COPY),
            _ => None,
        };
        for (x, y) in [(&a, &b), (&b, &a)] {
            let same = judge::same_end(x, y);
            assert_eq!(same.clone().ok(), end.map(Same::But), "{form}: {same:?}");
        }
    }
}

/// Assures that the title of a name that the file had for a time stands only
/// while a told call of the file hangs, and only in org.
#[test]
fn a_page_has_the_title_of_a_name_that_its_file_had_only_while_a_call_of_it_hangs() {
    for (org, first, hung, told, right) in [
        (true, Some("c"), true, true, true),
        (true, Some("c"), true, false, false),
        (true, Some("c"), false, true, false),
        (true, None, true, true, false),
        (true, Some("e"), true, true, false),
        (false, Some("c"), true, true, false),
    ] {
        use_org(org);
        let files = Files::new(org, &[0]);
        let (mut seen, mut ledger) = (files.seen(), files.ledger.clone());
        ledger.names_now(&seen);
        for name in first.into_iter().chain(["a"]) {
            ledger.named("p1", Side::Outside, name);
        }
        call(&mut seen, "a.outline", "c");
        seen.files.get_mut("a.outline").unwrap().title = Some("a".into());
        let why = What::WriteWaits(Reason("Look hangs".into()));
        seen.notices.extend(told.then(|| notice(About::File(path("a.outline")), why)));
        ledger.hung = Vec::from_iter(hung.then(|| Some("a.outline".to_string())));
        let red = rules(&seen, &ledger);
        use_org(false);
        assert_eq!(red.contains(&NAME), !right, "{org} {first:?} {hung} {told}: {red:?}");
    }
}

/// A word may stand in one order only when the deletion of Holon took it in the
/// other order alone.
#[test]
fn two_orders_may_differ_by_the_line_that_a_person_of_holon_deleted() {
    for form in 0..4 {
        let [here, there] = [1, 2].map(|bit| form & bit != 0);
        let mut with = sound().0;
        let mut without = sound().0;
        for (seen, took) in [(&mut with, here), (&mut without, there)] {
            seen.deleted_in_holon.extend(took.then(|| "w3".into()));
        }
        both_sides(&mut without, 2, "");
        without.store.get_mut("p1").unwrap().pop();
        for (x, y) in [(&with, &without), (&without, &with)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::DELETED_ANOTHER_LINE));
            assert_eq!((excused, same.is_err()), (form == 2, form != 2), "{form}: {same:?}");
        }
    }
}

/// The deleted line lives in one order alone only when the other order never
/// read the edit on it, and a notice tells that it lives.
#[test]
fn two_orders_may_differ_by_a_deleted_line_whose_edit_holon_read_in_one() {
    for form in 0..32 {
        let [unread, on_it, deleted, told, stands] =
            [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let mut with = sound().0;
        let mut without = sound().0;
        both_sides(&mut without, 2, "");
        without.store.get_mut("p1").unwrap().pop();
        if stands {
            both_sides(&mut with, 2, "w3 w7");
        }
        if unread {
            (without.went_unseen).insert(super::UNREAD_WENT, BTreeSet::from(["w7".into()]));
        }
        without.edited_unread.extend(on_it.then(|| "l3".into()));
        for seen in [&mut with, &mut without] {
            seen.deleted_in_holon.extend(deleted.then(|| "w3".into()));
        }
        with.notices.extend(told.then(|| {
            let line = About::Line(EntityUri::block("l3"));
            notice(line, What::Overruled(Overruled::Life))
        }));
        for (x, y) in [(&with, &without), (&without, &with)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::UNREAD_EDIT));
            assert_eq!((excused, same.is_err()), (form == 31, form != 31), "{form}: {same:?}");
        }
    }
}

/// PATHTAKEN1987: the write of a new page waits for a file that nobody can read
/// only when that file stands at the path of the page.
#[test]
fn a_write_waits_with_a_reason_only_for_an_unreadable_file_at_its_path() {
    for (title, unreadable, reason) in [
        ("a", true, true),
        ("a", false, false),
        ("c", true, false),
    ] {
        let mut files = Files::new(false, &[0]);
        let place = files.store.mem.last_place();
        let (writes, _) = files.page_with(title, &[0], place);
        files.holon(&writes).expect("a new page");
        if unreadable {
            files.ledger.unreadable.insert("a.outline".into());
        }
        let mut seen = files.seen();
        let waits = What::WriteWaits(Reason("no permission".into()));
        seen.notices = Vec::from_iter(unreadable.then(|| cannot_read("a.outline")));
        seen.notices.push(notice(page("p3"), waits));
        let red = rules(&seen, &files.ledger).contains(&7);
        assert_eq!(red, !reason, "{title} {unreadable}");
    }
}

/// Of a file and its copy with one text either may be the file of the page when
/// both have names that Holon never read; the other one is refused. When Holon
/// deletes the page, the notice about the other one has a reason only then.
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
            files.records.disk.files.push(row("p1", "c.outline", "a", None));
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
        let refused = What::Refused(Cause::SecondFile {
            home: path("c.outline"),
        });
        let refused = notice(About::File(path("d.outline")), refused);
        let told = |files: &Files| judge::has_a_reason(&refused, &files.seen(), &files.ledger);
        assert!(!told(&files), "the page lives");
        files.delete_page("p1").unwrap();
        assert_eq!(told(&files), twin, "{page_read} {source_read} {read} {edited}");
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

/// Assures that a copy goes with a page that the user deleted in Holon only when
/// it is word for word the last sync (COPYOFDELETED1987): in both orders, and
/// also when the file of the page has a new name.
#[test]
fn a_copy_goes_with_its_deleted_page_only_without_an_own_word() {
    for form in 0..8 {
        let [renamed, copy_first, edited] = [1, 2, 4].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        files.known.insert("a.outline".into(), text.clone());
        files.known_of_page.insert("p1".into(), text);
        let home = if renamed { "d.outline" } else { "a.outline" };
        if renamed {
            files.rename(&[("a.outline".into(), home.into())]);
        }
        if copy_first {
            files.copy_file(home, "c.outline").unwrap();
        }
        if edited {
            let name = if copy_first { "c.outline" } else { home };
            files.edit(name, Op::Append, 0).unwrap();
        }
        files.delete_page("p1").unwrap();
        if !copy_first {
            files.copy_file(home, "c.outline").unwrap();
        }
        let goes = files.ledger.tokens["w1"].at.is_empty();
        assert_eq!(goes, !edited, "{renamed} {copy_first}");
    }
}

/// Assures that a page may live at a free path in one order only when that order
/// told of it and the other has no page.
#[test]
fn a_page_lives_at_a_free_path_in_one_order_only() {
    for form in 0..4 {
        let [excused, page_went] = [1, 2].map(|bit| form & bit != 0);
        let (mut lives, _) = known();
        let mut gone = lives.clone();
        if page_went {
            gone.store.remove("p1");
            gone.titles.remove("p1");
            gone.files.remove("a.outline");
        } else {
            gone.store.get_mut("p1").unwrap().remove(2);
            lines_of(&mut gone, "a.outline").remove(2);
        }
        lives.at_a_free_path.extend(excused.then(|| "p1".into()));
        let right = Ok(Same::But(judge::AT_A_FREE_PATH));
        for (a, b) in [(&lives, &gone), (&gone, &lives)] {
            assert_eq!(judge::same_end(a, b) == right, excused && page_went, "{form}");
        }
    }
}

/// Assures that the end at a free path is the reason of one notice, and of none
/// when the page has no file or the notice is gone.
#[test]
fn a_page_at_a_free_path_gives_one_notice_a_reason() {
    for form in 0..4 {
        let [stands, has_file] = [1, 2].map(|bit| form & bit != 0);
        let mut files = Files::new(false, &[0]);
        let page = files.ledger.tokens.get_mut("p1").unwrap();
        page.at.clear();
        page.gone_by = Some(Side::Holon);
        if !has_file {
            files.disk.remove("a.outline");
        }
        let line = About::Line(EntityUri::block("p1"));
        let told = notice(line, What::Overruled(Overruled::Life));
        let why = (judge::CAME, came_without_a_reason(&told));
        files.without_reason = vec![why.clone(), why];
        files.stands.extend(stands.then_some(told));
        files.to_a_free_path.insert("p1".into());
        files.free_path_ends();
        let left = if stands && has_file { 1 } else { 2 };
        assert_eq!(files.without_reason.len(), left, "{form}");
    }
}

/// Assures that a line of Holon is put back beside a refused copy only when the
/// copy lacked it and shows it now.
#[test]
fn a_line_is_put_back_only_into_the_refused_copy_that_lacked_it() {
    for form in 0..16 {
        let [by_holon, refused, lacked, shows] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        let before = seen.store.clone();
        let old = before["p1"].clone();
        let line = Line {
            id: Some("u7".into()),
            depth: 0,
            text: "w7".into(),
        };
        let mut after = before.clone();
        after.get_mut("p1").unwrap().push(line.clone());
        let side = if by_holon { Side::Holon } else { Side::Outside };
        ledger.did(side, &before, &after);
        let has = if lacked { old } else { after["p1"].clone() };
        let copies = refused.then(|| ("d.outline".to_string(), has));
        ledger.went_beside_refused_copies("p1", &after["p1"], &copies.into_iter().collect());
        seen.store = after;
        let copy = seen.files.remove("a.outline").unwrap();
        seen.files.insert("d.outline".into(), copy);
        if shows {
            lines_of(&mut seen, "d.outline").push(line);
        }
        let told = notice(About::Line(EntityUri::block("u7")), What::PutBack);
        seen.notices = vec![told];
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let needless = (broken.iter())
            .any(|(_, why)| why.starts_with("a needless notice") && why.contains("u7"));
        assert_eq!(needless, form != 15, "{form:04b}");
    }
}

/// Assures that a file which came back after Holon saw none is news as long as
/// its page is deleted, and is the last sync after Holon read a live page there.
#[test]
fn a_file_that_was_away_is_known_again_when_holon_read_its_live_page() {
    for (deleted, read) in [(false, false), (false, true), (true, true)] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        files.known_of_page.insert("p1".into(), text);
        files.seen_empty.insert("a.outline".into());
        if deleted {
            files.delete_page("p1").unwrap();
        }
        if read {
            files.read_there("a.outline", "p1");
        }
        let known = files.synced("a.outline", "p1").is_some();
        assert_eq!(known, read && !deleted, "deleted {deleted}, read {read}");
    }
}

/// Assures that a line which a person took away, alone or with its whole file,
/// is wanted nowhere after Holon turned the line above it into a page and back.
/// It is wanted when nobody took it, and while it stands on the new page after
/// its file went.
#[test]
fn a_line_that_a_person_took_away_stays_off_after_an_undone_turn() {
    #[derive(Debug, PartialEq)]
    enum Took {
        Nothing,
        TheLine,
        TheFile,
    }
    for took in [Took::Nothing, Took::TheLine, Took::TheFile] {
        let mut files = Files::new(false, &[0]);
        match took {
            Took::Nothing => {}
            Took::TheLine => files.edit("a.outline", Op::Delete, 1).unwrap(),
            Took::TheFile => files.lose_file("a.outline"),
        }
        files.turn_to_page("p1", 0, 0).unwrap();
        let off = |files: &Files| ["w2", "l2"].map(|t| files.ledger.tokens[t].at.is_empty());
        assert_eq!(off(&files), [took == Took::TheLine; 2], "on the new page: {took:?}");
        files.undo_turn(0).unwrap();
        assert_eq!(files.store.mem.page_of(&EntityUri::block("l2")), Some(EntityUri::block("p1")));
        assert_eq!(off(&files), [took != Took::Nothing; 2], "{took:?}");
    }
}

/// Assures that a line above a page, which the file of the page still shows,
/// counts as pasted below itself when a person put it there, not when Holon
/// moved it out of the page.
#[test]
fn a_line_counts_as_pasted_below_itself_only_when_a_person_moved_it() {
    for (by_person, line, at) in [(true, "l4", 1), (false, "l1", 3)] {
        let mut files = Files::new(false, &[0]);
        if by_person {
            let carried = Carried {
                from: "b.outline",
                at: 0,
                to: "a.outline",
                to_at: 7,
                what: CarryWhat::CutAlone,
                paste_first: false,
                between: 0,
                typed: None,
            };
            files.carry("b.outline", "a.outline", carried).unwrap();
        } else {
            files.holon_move("p1", 0, "p2", 1).unwrap();
        }
        files.to_line("p1", "p2", at).unwrap();
        let above = files.store.mem.above(&EntityUri::block("p1"));
        assert!(above.iter().any(|b| b.id == EntityUri::block(line)));
        assert_eq!(files.ledger.pasted_below_itself.contains(line), by_person);
    }
}

/// Assures that a word which a person typed at a line goes with the file of the
/// page that the line is now only when that file shows it in its title.
#[test]
fn a_word_goes_with_the_file_that_shows_it_in_its_title() {
    for shows in [false, true] {
        let mut files = Files::new(false, &[0]);
        files.edit("a.outline", Op::Append, 2).unwrap();
        files.to_page("p1", 2).unwrap();
        let text = files.disk.text("a.outline").unwrap();
        let rest: String = (text.lines().filter(|l| !l.contains("l3"))).map(|l| format!("{l}\n")).collect();
        files.disk.write_in_place("a.outline", &rest);
        let title = if shows { "w3 w7" } else { "w3" };
        files.disk.write_in_place("a/w3.outline", &format!("#+ID: l3\n#+TITLE: {title}\n"));
        assert!(!files.ledger.tokens["w7"].at.is_empty());
        files.lose_file("a/w3.outline");
        assert_eq!(files.ledger.tokens["w7"].at.is_empty(), shows);
    }
}

/// Assures that a word that stands only in an old title or in a slot is lost
/// unless a notice names that title or that slot.
#[test]
fn a_word_in_an_old_title_or_in_a_slot_needs_its_notice() {
    let slot = |n: u8| What::TextWaitsInSlot(SlotName(format!(".holon/slots/s{n}")));
    for (what, good) in [
        (None, false),
        (Some(What::OldTitle("a w7".into())), true),
        (Some(What::OldTitle("a".into())), false),
        (Some(slot(1)), true),
        (Some(slot(2)), false),
    ] {
        let (mut seen, mut ledger) = known();
        let mut new = seen.store.clone();
        new.get_mut("p1").unwrap()[0].text = "w1 w7".into();
        ledger.did(Side::Outside, &seen.store, &new);
        for (n, text) in [(1, "w1 w7"), (2, "w1")] {
            (seen.slot_texts).insert(format!(".holon/slots/s{n}"), text.into());
        }
        let about = match &what {
            Some(What::OldTitle(_)) => line("p1"),
            _ => page("p1"),
        };
        seen.notices.extend(what.clone().map(|what| notice(about, what)));
        let lost = rules(&seen, &ledger).contains(&1);
        assert_eq!(!lost, good, "{what:?}");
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

/// RECORDBACK1987, all forms.
#[test]
fn an_id_goes_at_a_start_only_into_a_copy_that_the_start_names() {
    for form in 0..8 {
        let [named, has_line, another] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        seen.files.remove("a.outline");
        seen.store.remove("p1");
        seen.titles.remove("p1");
        let line = if has_line { "- w1 <<l1>>\n" } else { "" };
        let text = format!("#+ID: p1\n#+TITLE: a\n{line}");
        seen.kept.insert("a.kept-1.outline".into(), text);
        ledger.gone_copies.insert("a.kept-1.outline".into());
        let at = if another { "a.kept-2.outline" } else { "a.kept-1.outline" };
        let what = What::GoneAtStart { copies: vec![path(at)] };
        seen.notices = Vec::from_iter(named.then(|| notice(About::Vault, what)));
        let lost = judge(&seen, &ledger, &mut Excused::new());
        let lost = lost.iter().any(|(_, why)| why.starts_with("the id l1 is gone"));
        assert_eq!(lost, !(named && has_line && !another), "{form:03b}");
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

/// SLOTTOLD1987: only a notice about this slot or its page makes it right.
#[test]
fn a_text_that_is_not_stored_waits_in_a_slot_only_with_a_notice() {
    let slot = |name: &str| SlotName(name.into());
    let no = || Reason("no".into());
    for (what, right) in [
        (None, false),
        (Some(What::TextWaitsInSlot(slot("s1"))), true),
        (Some(What::TextWaitsInSlot(slot("s2"))), false),
        (Some(What::CannotRead(no())), true),
        (Some(What::RecordNotSaved(no())), true),
        (Some(What::PutBack), false),
    ] {
        let (mut seen, ledger) = sound();
        seen.undecided_slots.insert("s1".into(), "p1".into());
        seen.notices = what.iter().map(|w| notice(page("p1"), w.clone())).collect();
        let silent = "nobody is told of the text in s1";
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let red = broken.iter().any(|(_, why)| why.contains(silent));
        assert_eq!(red, !right, "{what:?}: {broken:?}");
    }
}

/// The write that put the text into the slot has no end yet.
#[test]
fn a_text_waits_in_the_slot_of_a_write_only_while_that_hangs() {
    for form in 0..16 {
        let [undecided, own, hangs, told] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        if undecided {
            let of = if own { "p1" } else { "p2" };
            seen.undecided_slots.insert("s1".into(), of.into());
        }
        let what = What::TextWaitsInSlot(SlotName("s1".into()));
        seen.notices = vec![notice(page("p1"), what)];
        ledger.hung.extend(hangs.then(|| Some("b.outline".into())));
        if told {
            let what = What::WriteWaits(Reason("WriteOut hangs".into()));
            seen.notices.push(notice(About::File(path("b.outline")), what));
        }
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let needless = "a needless notice Notice { about: Page";
        let red = broken.iter().any(|(rule, why)| *rule == 7 && why.starts_with(needless));
        assert_eq!(red, form != 15, "{form}: {broken:?}");
    }
}

/// The saved record of a page `of` with one line.
fn row(of: &str, file: &str, title: &str, old_title: Option<&str>) -> FileRecord {
    FileRecord {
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
    }
}

/// LOSTTITLE1987: each place that still has the title makes its loss red.
#[test]
fn a_title_is_lost_with_the_store_only_when_no_file_and_no_record_has_it() {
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
    use super::judge::{LOST_MOVE, LOST_NEW_MOVE};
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
            ledger.crash(&new, &saved, files, false);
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

/// Limit #2082: only a word whose record was saved, and that a person took out of
/// a file that showed it, can go with a line that Holon moves later. A word that
/// went with its whole line, alone or with the file, is wanted with the line.
#[test]
fn a_word_goes_with_a_moved_line_only_when_a_person_took_it_after_a_rest() {
    #[derive(Debug, PartialEq)]
    enum Took {
        Nothing,
        TheWord,
        TheLine,
        TheFile,
    }
    let all = [Took::Nothing, Took::TheWord, Took::TheLine, Took::TheFile];
    for (rested, took) in all.iter().flat_map(|took| [(true, took), (false, took)]) {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut typed = old.clone();
        let line = |view: &mut View| {
            let lines = view.get_mut("p1").unwrap();
            let at = lines.iter().position(|l| l.id.as_deref() == Some("l3"));
            lines.remove(at.unwrap())
        };
        let mut l3 = line(&mut typed);
        let without = l3.clone();
        l3.text.push_str(" w90");
        typed.get_mut("p1").unwrap().push(l3.clone());
        ledger.did(Side::Holon, &old, &typed);
        if rested {
            ledger.at_rest();
            ledger.accept(&typed);
        }
        let mut file = typed.clone();
        match took {
            Took::Nothing => {}
            Took::TheWord => file = old.clone(),
            Took::TheLine => _ = line(&mut file),
            Took::TheFile => _ = file.remove("p1"),
        }
        ledger.did(Side::Outside, &typed, &file);
        let mut moved = typed.clone();
        line(&mut moved);
        seen.store = moved.clone();
        moved.get_mut("p2").unwrap().push(l3);
        ledger.did(Side::Holon, &typed, &moved);
        seen.store.get_mut("p2").unwrap().push(without);
        let mut excused = Excused::new();
        let broken = judge::judge(&seen, &ledger, &mut excused);
        let lost = broken.iter().any(|(rule, why)| *rule == 1 && why.contains("w90"));
        let case = format!("rested {rested}, {took:?}: {broken:?}");
        assert_eq!(lost, !(rested && *took == Took::TheWord), "{case}");
        assert_eq!(ledger.moved_without_a_word, u64::from(!lost), "{case}");
    }
}

#[test]
fn a_cut_line_comes_back_only_while_its_file_lacks_a_word_of_holon() {
    for shown in [false, true] {
        for cut in [true, false] {
            let (mut seen, mut ledger) = known();
            let old = seen.store.clone();
            let lines = seen.store.get_mut("p1").unwrap();
            lines.iter_mut().find(|l| l.id.as_deref() == Some("l1")).unwrap().text += " w90";
            ledger.did(Side::Holon, &old, &seen.store);
            ledger.at_rest();
            ledger.accept(&seen.store);
            let file = if shown { &seen.store } else { &old };
            if cut {
                let mut left = file.clone();
                left.get_mut("p1").unwrap().retain(|l| l.id.as_deref() == Some("l3"));
                ledger.did(Side::Outside, file, &left);
            }
            let back = notice(line("l1"), What::PutBack);
            assert!(!judge::can_come_for_a_time(&back, &ledger), "{shown} {cut}");
            let can = judge::cut_without_a_word_of_holon(&back, &seen, &ledger);
            assert_eq!(can, cut && !shown, "shown {shown}, cut {cut}");
        }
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

/// A person replaced w2 in the file, or in Holon, and it stands again.
#[test]
fn a_word_comes_back_with_an_older_text_that_came_off_only_beside_a_told_copy_without_it() {
    for form in 0..32 {
        let [in_a_file, came_off, told, same_line, without] =
            [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut new = old.clone();
        new.get_mut("p1").unwrap()[1].text = "w9".into();
        let side = if in_a_file { Side::Outside } else { Side::Holon };
        ledger.did(side, &old, &new);
        if came_off {
            ledger.came_off.insert("p1".into());
        }
        let at = path("c.kept-1.outline");
        let word = if without { "w9" } else { "w9 w2" };
        let id = if same_line { "l2" } else { "l8" };
        let text = format!("#+ID: p1\n#+TITLE: a\n- {word} <<{id}>>\n");
        seen.kept.insert(at.as_str().into(), text);
        let what = What::KeptCopy { at: at.clone(), lost: Vec::new() };
        seen.notices = Vec::from_iter(told.then(|| notice(About::File(at), what)));
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let back = (broken.iter()).any(|(_, why)| why.starts_with("w2 came back"));
        assert_eq!(back, form != 31, "{form}: {broken:?}");
        let counted = excused.contains_key(judge::OLDER_TEXT_CAME_OFF);
        assert_eq!(counted, form == 31, "{form}: {excused:?}");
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

/// LINEWAITSFORUNREADFILE1987: Holon moves l6 from p2 to p1, and a.outline is
/// only a placeholder. All forms, not drawn ones.
#[test]
fn a_moved_line_stays_in_its_file_only_beside_an_unread_file_that_is_told() {
    use super::judge::WAITS_FOR_AN_UNREAD_FILE;
    // `moved`: else l6 is deleted, and no other page has it.
    let forms = [false, true].into_iter().flat_map(|unread| {
        (0..3).flat_map(move |told| (0..8).map(move |bits| (unread, told, bits)))
    });
    for (unread, told, bits) in forms {
        let [moved, in_old, in_new] = [1, 2, 4].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let line = seen.store.get_mut("p2").unwrap().pop().unwrap();
        if moved {
            seen.store.get_mut("p1").unwrap().push(line.clone());
        }
        ledger.did(Side::Holon, &old, &seen.store);
        if !in_old {
            lines_of(&mut seen, "b.outline").pop();
        }
        if in_new {
            lines_of(&mut seen, "a.outline").push(line);
        }
        if unread {
            seen.placeholders.insert("a.outline".into());
            ledger.unreadable.insert("a.outline".into());
        }
        for _ in 0..told {
            seen.notices
                .push(notice(About::File(path("a.outline")), What::NotOnThisDisk));
        }
        let mut excused = Excused::new();
        let red = judge(&seen, &ledger, &mut excused);
        let differs = |file: &str| {
            red.iter()
                .any(|(rule, why)| [2, 3].contains(rule) && why.starts_with(file))
        };
        let form = format!("{unread} {told} moved {moved} old {in_old} new {in_new}: {red:?}");
        let waits = unread && told == 1 && moved && in_old;
        assert_eq!(differs("b.outline"), in_old && !waits, "{form}");
        assert_eq!(excused.contains_key(WAITS_FOR_AN_UNREAD_FILE), waits, "{form}");
        if !unread {
            assert_eq!(differs("a.outline"), in_new != moved, "{form}");
        }
    }
}

/// The same for page p1 that Holon made a line of p2, or that it deleted. All
/// forms, not drawn ones.
#[test]
fn the_old_file_of_a_page_line_stays_only_beside_an_unread_file_that_is_told() {
    use super::judge::PAGE_LINE_WAITS_UNREAD;
    let forms = [false, true].into_iter().flat_map(|unread| {
        (0..3).flat_map(move |told| [false, true].map(move |line| (unread, told, line)))
    });
    for (unread, told, line) in forms {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut lines = seen.store.remove("p1").unwrap();
        if line {
            let mut of_page = lines[0].clone();
            of_page.id = Some("p1".into());
            of_page.text = "a".into();
            lines.iter_mut().for_each(|l| l.depth += 1);
            of_page.depth = 0;
            let new = seen.store.get_mut("p2").unwrap();
            new.push(of_page);
            new.extend(lines);
        }
        ledger.did(Side::Holon, &old, &seen.store);
        if unread {
            seen.placeholders.insert("b.outline".into());
            ledger.unreadable.insert("b.outline".into());
        }
        for _ in 0..told {
            seen.notices
                .push(notice(About::File(path("b.outline")), What::NotOnThisDisk));
        }
        let mut excused = Excused::new();
        let red = judge(&seen, &ledger, &mut excused);
        let shows = "a.outline shows p1, which Holon does not have";
        let is_red = red.iter().any(|(_, why)| why == shows);
        let waits = unread && told == 1 && line;
        let form = format!("{unread} {told} {line}: {red:?}");
        // Told two times, the file waits too, and only the second notice is red.
        assert_eq!(is_red, !(unread && told > 0 && line), "{form}");
        assert_eq!(red.is_empty(), waits, "{form}");
        assert_eq!(excused.contains_key(PAGE_LINE_WAITS_UNREAD), waits, "{form}");
    }
}

/// Assures that a word of a file goes only when a person puts an older copy at
/// the path of this file, and that it is wanted when the copy goes elsewhere.
#[test]
fn a_word_goes_with_its_file_only_when_its_copy_takes_the_same_path() {
    for over in [true, false] {
        let mut files = Files::new(false, &[0]);
        files.copy_file("b.outline", "c.outline").unwrap();
        let word = files.ledger.new_word();
        let mut outline = files.outline("b.outline").unwrap();
        outline.lines[0].text += &format!(" {word}");
        files.save("b.outline", &outline);
        let to = if over { "b.outline" } else { "d.outline" };
        if over {
            files.replaced_by_its_copy("c.outline", to);
            files.lose_file(to);
        }
        files.rename(&[("c.outline".into(), to.into())]);
        assert_eq!(files.ledger.tokens[&word].at.is_empty(), over, "{over}");
        let counted = files.excused.contains_key(REPLACED_BY_COPY);
        assert_eq!(counted, over, "{over}");
    }
}

/// The take-in of b.outline hangs. A line that a person cut from a.outline and
/// pasted there waits, in the store or with its page gone from it. All forms,
/// not drawn ones.
#[test]
fn a_cut_line_waits_only_beside_a_hanging_job_of_the_file_that_has_it() {
    use super::judge::PASTED_BESIDE_A_HANG;
    for bits in 0..32 {
        let [hangs, told, pasted, taken, knew] = [1, 2, 4, 8, 16].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let line = lines_of(&mut seen, "a.outline").pop().unwrap();
        let mut new = old.clone();
        new.get_mut("p1").unwrap().pop();
        if pasted {
            lines_of(&mut seen, "b.outline").push(line.clone());
            new.get_mut("p2").unwrap().push(line);
        }
        ledger.did(Side::Outside, &old, &new);
        if taken {
            seen.store.get_mut("p1").unwrap().pop();
        }
        if knew {
            let with_it = seen.known_of_page["p1"].clone();
            seen.known_of_page.insert("p2".into(), with_it);
        }
        // The call that hangs is about the other file.
        if hangs {
            ledger.hung.push(Some("a.outline".into()));
            ledger.hung_jobs.insert("b.outline".into());
        }
        if told {
            let what = What::WriteWaits(Reason("TakeIn hangs".into()));
            seen.notices = vec![notice(About::File(path("b.outline")), what)];
        }
        let mut excused = Excused::new();
        let red = judge(&seen, &ledger, &mut excused);
        let has = |of: u8, start: &str| {
            red.iter().any(|(rule, why)| *rule == of && why.starts_with(start))
        };
        let form = format!("{hangs} {told} {pasted} {taken} {knew}: {red:?}");
        let waits = hangs && told;
        let holds = waits && pasted && !taken;
        assert_eq!(has(3, "a.outline"), !taken && !holds, "{form}");
        assert_eq!(excused.contains_key(PASTED_BESIDE_A_HANG), holds, "{form}");
        assert_eq!(has(3, "b.outline"), pasted && !waits, "{form}");
        let gone = taken && pasted && (!waits || knew);
        assert_eq!(has(5, "the id"), gone, "{form}");
        assert_eq!(has(7, "a needless notice"), told && !hangs, "{form}");
    }
}

/// Assures that a word goes with an older file only when the last sync had it.
#[test]
fn an_older_text_takes_only_words_that_the_last_sync_had() {
    for synced in [true, false] {
        let (seen, mut ledger) = known();
        let now = &seen.store["p1"];
        let mut last = now.clone();
        let typed = View::from([("p1".to_string(), {
            let mut lines = now.clone();
            lines[0].text += " w77";
            lines
        })]);
        let old = View::from([("p1".to_string(), now.clone())]);
        ledger.did(Side::Holon, &old, &typed);
        if synced {
            last = typed["p1"].clone();
        }
        assert_eq!(ledger.older_text_comes_back("p1", &last, now), u64::from(synced));
        assert_eq!(ledger.tokens["w77"].at.is_empty(), synced, "typed");
    }
}

/// Assures that a kept copy after a crash needs the older text of a line that
/// the files do not have, and that a question about a page needs such a line.
#[test]
fn only_a_text_that_a_crash_brought_back_is_a_reason_for_its_kept_copy() {
    // The lost store had another text; a file still has the old one; the copy
    // has it.
    for form in 0..8 {
        let [lost, shown, in_copy] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let saved = seen.store.clone();
        let mut newer = saved.clone();
        newer.get_mut("p1").unwrap()[0].text = "w9".into();
        let mem = if lost { &newer } else { &saved };
        ledger.crash(mem, &saved, if shown { &saved } else { &newer }, false);
        let word = if in_copy { "w1" } else { "w8" };
        let at = "a.kept-1.outline";
        seen.kept.insert(at.into(), format!("- {word} <<l1>>\n"));
        let what = What::KeptCopy {
            at: path(at),
            lost: Vec::new(),
        };
        let copy = notice(About::File(path(at)), what);
        assert_eq!(has_a_reason(&copy, &seen, &ledger), form == 5, "{form}");
        // The reason ends with its copy, until a crash brings the text again.
        let text = seen.kept[at].clone();
        ledger.copy_was_made(at, &text);
        let later = "a.kept-2.outline";
        seen.kept.insert(later.into(), text);
        let what = What::KeptCopy {
            at: path(later),
            lost: Vec::new(),
        };
        let second = notice(About::File(path(later)), what);
        assert_eq!(has_a_reason(&copy, &seen, &ledger), form == 5, "{form}");
        assert!(!has_a_reason(&second, &seen, &ledger), "{form}");
        ledger.crash(mem, &saved, if shown { &saved } else { &newer }, false);
        assert_eq!(has_a_reason(&second, &seen, &ledger), form == 5, "{form}");
        assert_eq!(ledger.has_older_lines("p1"), lost && !shown, "{form}");
        assert!(!ledger.has_older_lines("p2"));
    }
}

/// Assures that a pasted line may be missing only while its own page has it and
/// a notice says that the file of this page cannot be read.
#[test]
fn a_pasted_line_waits_only_for_a_file_that_nobody_can_read() {
    for form in 0..8 {
        let [unread, told, on_its_page] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let id = if on_its_page { "l4" } else { "l9" };
        let line = Line {
            id: Some(id.into()),
            depth: 0,
            text: "w4".into(),
        };
        let file = seen.files.get_mut("a.outline").unwrap();
        file.page.as_mut().unwrap().1.push(line);
        if unread {
            ledger.unreadable.insert("b.outline".into());
        }
        if told {
            let what = What::CannotRead(Reason("no permission".into()));
            seen.notices = vec![notice(About::File(path("b.outline")), what)];
        }
        assert_eq!(rules(&seen, &ledger).contains(&3), form != 7, "{form}");
    }
}

/// UNREADABLE: the page still needs its own file, and a copy of a file that
/// Holon knew never takes it.
#[test]
fn a_second_file_is_excused_only_while_nobody_can_read_it_and_that_is_told() {
    for (unread, told, own, end) in [
        ("c.outline", true, "a.outline", vec![]),
        ("c.outline", false, "a.outline", vec![2]),
        ("a.outline", true, "a.outline", vec![2]),
        ("a.outline", true, "c.outline", vec![]),
    ] {
        let (mut seen, mut ledger) = known();
        let second = seen.files["a.outline"].clone();
        seen.files.insert("c.outline".into(), second);
        let copy = ["a.outline", "c.outline"].into_iter().find(|f| *f != own);
        ledger.copies.insert(copy.unwrap().into());
        ledger.can_be_called("p1", ["c".to_string()]);
        ledger.unreadable.insert(unread.into());
        seen.notices = Vec::from_iter(told.then(|| cannot_read(unread)));
        let red = rules(&seen, &ledger);
        assert_eq!(red.contains(&2), end.contains(&2), "{unread} {told} {own}: {red:?}");
    }
}

/// A new file has no page while its read hangs, and only when that is told.
#[test]
fn a_new_file_has_no_page_only_while_its_read_hangs_and_is_told() {
    for (hangs, told) in [(true, true), (true, false), (false, false)] {
        let (mut seen, mut ledger) = known();
        let mut file = seen.files["a.outline"].clone();
        file.text = "w9".into();
        file.page = Some((None, Vec::new()));
        seen.files.insert("c.outline".into(), file);
        if hangs {
            ledger.hung_reads.insert("c.outline".into(), String::new());
            ledger.hung = vec![Some("c.outline".into())];
        }
        let why = What::WriteWaits(Reason("Look hangs".into()));
        seen.notices = Vec::from_iter(told.then(|| notice(About::File(path("c.outline")), why)));
        let red = rules(&seen, &ledger);
        assert_eq!(red.contains(&2), !(hangs && told), "{hangs} {told}: {red:?}");
    }
}

/// Holon moves a line to the page where a person made a second one: only then
/// its word stands there two times. A stop that loses the deletion of the
/// first one brings only this one back.
#[test]
fn a_word_stands_two_times_only_after_a_person_made_a_second_one() {
    for copied in [true, false] {
        let (seen, first) = sound();
        let old = seen.store.clone();
        let line = old["p1"][2].clone();
        let mut both = old.clone();
        let mut second = line.clone();
        second.id = Some("copy".into());
        both.get_mut("p2").unwrap().push(second);
        let mut ledger = first.clone();
        if copied {
            ledger.second_made(&[line.clone()]);
            ledger.did(Side::Outside, &old, &both);
        }
        let had = if copied { &both } else { &old };
        let times = |ledger: &Ledger| ledger.tokens["w3"].times();
        let mut without = had.clone();
        without.get_mut("p1").unwrap().remove(2);

        let mut moved = without.clone();
        moved.get_mut("p2").unwrap().push(line);
        let mut after_move = ledger.clone();
        after_move.did(Side::Holon, had, &moved);
        assert_eq!(times(&after_move), 1 + usize::from(copied), "moved");

        ledger.did(Side::Holon, had, &without);
        assert_eq!(times(&ledger), 1, "deleted");
        ledger.crash(&without, had, had, false);
        assert_eq!(times(&ledger), 1 + usize::from(copied), "it is back");
    }
}

/// Both sides move a line to one page: it is wanted there. When the person only
/// cuts it in the old file, its words stay with the move of Holon
/// (MOVEDTHENDELETED1987).
#[test]
fn a_line_that_both_sides_move_to_one_page_is_wanted_there() {
    for pasted in [true, false] {
        let (seen, mut ledger) = sound();
        let old = seen.store.clone();
        let line = old["p1"][2].clone();
        let mut there = old.clone();
        there.get_mut("p2").unwrap().push(line);
        let mut moved = there.clone();
        moved.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Holon, &old, &moved);
        if pasted {
            ledger.did(Side::Outside, &old, &there);
            ledger.did(Side::Outside, &there, &moved);
        } else {
            let mut cut = old.clone();
            cut.get_mut("p1").unwrap().remove(2);
            ledger.did(Side::Outside, &old, &cut);
        }
        for (name, stays) in [("l3", pasted), ("w3", true)] {
            assert_eq!(!ledger.tokens[name].at.is_empty(), stays, "{name} {pasted}");
        }
    }
}

/// The id of a cut line goes only after the pasted copy got its own one, and
/// with no word that its file had not shown.
#[test]
fn an_id_goes_with_the_cut_only_when_its_file_had_shown_each_word() {
    for (pasted, shown, now, right) in [
        (true, "w3", "w3", true),
        (true, "w3 w8", "w3 w8", true),
        (true, "w3", "w3 w8", false),
        (false, "w3", "w3", false),
    ] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut there = old.clone();
        there.get_mut("p2").unwrap().push(old["p1"][2].clone());
        if pasted {
            ledger.did(Side::Outside, &old, &there);
        }
        ledger.cut_beside_its_copy("l3", "p1", shown, now);
        let mut copy = seen.store.get_mut("p1").unwrap().remove(2);
        copy.id = Some("copy".into());
        seen.store.get_mut("p2").unwrap().push(copy);
        let red = rules(&seen, &ledger);
        assert_eq!(!red.contains(&5), right, "{pasted} {shown} {now}: {red:?}");
    }
}

/// Holon moves l6 from p2 to p1, whose file a person emptied. The file of p2
/// shows l6 only while Holon asks about that, and shows nothing else too much.
#[test]
fn a_moved_line_stays_in_its_file_only_while_holon_asks_about_the_emptied_one() {
    for (emptied, asks, went, lost, right) in [
        (true, true, false, false, true),
        (true, false, false, false, false),
        (false, true, false, false, false),
        // Holon deleted l6 and moved nothing.
        (true, true, true, false, false),
        // The store has l5 no more, and nobody took it away.
        (true, true, false, true, false),
    ] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let line = seen.store.get_mut("p2").unwrap().pop().unwrap();
        if !went {
            seen.store.get_mut("p1").unwrap().push(line);
        }
        ledger.did(Side::Holon, &old, &seen.store);
        *lines_of(&mut seen, "a.outline") = if emptied {
            let mut new = old.clone();
            new.get_mut("p1").unwrap().clear();
            ledger.did(Side::Outside, &old, &new);
            Vec::new()
        } else {
            seen.store["p1"].clone()
        };
        if lost {
            seen.store.get_mut("p2").unwrap().pop();
        }
        let question = Question {
            asked: Asked::File(path("a.outline")),
            choices: vec![Choice::AcceptRemoval],
            saw: Versions {
                file: None,
                page: None,
            },
        };
        let about = About::File(path("a.outline"));
        seen.notices = vec![Notice {
            question: asks.then_some(question),
            ..notice(about, What::Refused(Cause::Emptied))
        }];
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let red = (broken.iter()).any(|(rule, why)| *rule == 3 && why.starts_with("b.outline"));
        assert_eq!(!red, right, "{emptied} {asks} {went} {lost}: {broken:?}");
    }
}

/// Holon read only the copy, and nobody can read the original, which has a new
/// name: the copy has the page. Never when Holon can tell the two apart.
#[test]
fn a_copy_beside_an_unread_file_has_the_page_only_when_holon_read_it_alone() {
    for (unread, copy_read, original_read, copy_known_before, right) in [
        (true, true, false, false, true),
        (false, true, false, false, false),
        (true, false, false, false, false),
        (true, true, true, false, false),
        (true, true, false, true, false),
    ] {
        let mut files = Files::new(false, &[0]);
        let text = files.disk.text("a.outline").unwrap().to_string();
        files.known_of_page.insert("p1".into(), text.clone());
        files.known.insert("a.outline".into(), text.clone());
        files.copy_file("a.outline", "c.outline").unwrap();
        if copy_known_before {
            files.known.insert("c.outline".into(), text.clone());
            files.records.disk.files.push(row("p1", "c.outline", "a", None));
        }
        files.rename(&[("a.outline".into(), "d.outline".into())]);
        for (name, read) in [("c.outline", copy_read), ("d.outline", original_read)] {
            if read {
                files.known.insert(name.into(), text.clone());
            }
        }
        if unread {
            files.ledger.unreadable.insert("d.outline".into());
        }
        files.adopt();
        let mut seen = files.seen();
        seen.notices = vec![cannot_read("d.outline")];
        let red = rules(&seen, &files.ledger);
        let case = format!("{unread} {copy_read} {original_read} {copy_known_before}: {red:?}");
        assert_eq!(files.ledger.copies.contains("d.outline"), right, "{case}");
        assert_eq!(!red.contains(&2), right, "{case}");
    }
}

/// The three conditions are all inputs: a line that went from both files has no
/// PutBack notice, and one that no person deleted has none.
#[test]
fn a_line_deleted_where_holon_moved_it_from_comes_with_its_notice() {
    for form in 0..8 {
        let [deleted, stands, put_back] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        if deleted {
            ledger.deleted_where_it_left.insert("l1".into());
        }
        if !stands {
            for lines in seen.store.values_mut() {
                lines.retain(|l| l.id.as_deref() != Some("l1"));
            }
        }
        let what = if put_back {
            What::PutBack
        } else {
            What::Overruled(Overruled::Life)
        };
        let right = judge::has_a_reason(&notice(line("l1"), what), &seen, &ledger);
        assert_eq!(right, form == 7, "{form}");
    }
}

/// The three conditions are all inputs.
#[test]
fn two_orders_may_differ_by_a_told_pasted_line_that_holon_deleted() {
    for form in 0..8 {
        let [pasted, told, gone] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut with, _) = sound();
        let mut without = Seen {
            store: with.store.clone(),
            files: with.files.clone(),
            ..Seen::default()
        };
        if pasted {
            with.pasted_and_moved.insert("l3".into());
        }
        let life = What::Overruled(Overruled::Life);
        with.notices = Vec::from_iter(told.then(|| notice(line("l3"), life)));
        both_sides(&mut without, 2, if gone { "" } else { "w90" });
        let lines = without.store.get_mut("p1").unwrap();
        lines.retain(|l| !gone || l.id.as_deref() != Some("l3"));
        for (x, y) in [(&with, &without), (&without, &with)] {
            let same = judge::same_end(x, y);
            let excused = same == Ok(Same::But(judge::PASTE_AFTER_A_DELETION));
            assert_eq!(excused, form == 7, "{form}: {same:?}");
            assert_eq!(same.is_err(), form != 7, "{form}: {same:?}");
        }
    }
}

/// A stop lost the last move: the line and its words are wanted on the page
/// before, and one with a second copy stays as it was.
#[test]
fn after_a_lost_move_a_line_is_wanted_on_the_page_before() {
    for copied in [false, true] {
        let (seen, mut ledger) = sound();
        let l1 = seen.store["p1"].iter().find(|l| l.id.as_deref() == Some("l1"));
        for name in ["l1", "w1"] {
            ledger.tokens.get_mut(name).unwrap().copied = copied;
        }
        let was = ledger.tokens.clone();
        ledger.move_was_lost(l1.unwrap(), "p2");
        for (name, token) in &ledger.tokens {
            let moved = !copied && ["l1", "w1"].contains(&name.as_str());
            let wanted = match moved {
                true => BTreeSet::from(["p2".to_string()]),
                false => was[name].at.clone(),
            };
            assert_eq!(token.at, wanted, "{name} {copied}");
        }
    }
}

/// Example, not a PBT: the rows are the ways in which the list and the notices
/// can differ.
#[test]
fn rule_15_an_unheld_value_has_one_notice_with_its_list() {
    let loss = |field: &str, value: &str| {
        let value = holon_api::Value::String(value.into());
        super::super::format::left_out(&EntityUri::block("l1"), field, &value)
    };
    let told = |id: &str, lost| notice(page(id), What::NotInFormat(lost));
    let right = || told("p1", vec![loss(UNHELD, "v")]);
    let (mut seen, ledger) = sound();
    seen.unheld
        .insert("p1".into(), vec![("l1".into(), "v".into())]);
    for (notices, wanted) in [
        (vec![right()], &[][..]),
        (vec![], &[15]),
        (vec![right(), right()], &[15]),
        (vec![told("p1", vec![loss(UNHELD, "old")])], &[15]),
        (vec![right(), told("p2", vec![loss(UNHELD, "v")])], &[15]),
        (vec![told("p1", vec![loss(hidden(), "v")])], &[7]),
    ] {
        seen.notices = notices;
        let mut rules = rules(&seen, &ledger);
        rules.sort();
        assert_eq!(rules, wanted, "{:?}", seen.notices);
    }
}

/// Assures that a way with more jobs than its bound is red also when it ended
/// long before the rest, where `Seen::jobs` is zero.
#[test]
fn rule_9_the_way_to_a_rest_has_too_many_jobs() {
    for (steps, files, minutes) in [(0, 0, 0), (1, 4, 0), (3, 2, 15), (32, 6, 0)] {
        let mut way = judge::WayToRest {
            steps,
            files,
            minutes,
            jobs: 0,
        };
        way.jobs = way.bound();
        assert_eq!(way.too_long(), None);
        assert!(way.share().contains("100 %"), "{}", way.share());
        way.jobs += 1;
        assert_eq!(way.too_long().map(|red| red.0), Some(9));
    }
}

#[test]
fn a_file_without_the_text_of_its_page_is_excused_only_when_the_disk_refuses_it_and_one_notice_tells() {
    for (read_only, notices) in [(true, 1), (true, 0), (true, 2), (false, 1)] {
        let (mut seen, mut ledger) = known();
        let mut new = seen.store.clone();
        new.get_mut("p1").unwrap()[0].text = "w1 w7".into();
        ledger.did(Side::Holon, &seen.store, &new);
        seen.store = new;
        if read_only {
            ledger.read_only.insert("a.outline".into());
        }
        let told = notice(
            About::File(path("a.outline")),
            What::Refused(Cause::DiskRefuses(Reason("read-only".into()))),
        );
        seen.notices = vec![told; notices];
        let end = rules(&seen, &ledger);
        match (read_only, notices) {
            (true, 1) => assert!(end.is_empty(), "{end:?}"),
            _ => assert!(end.contains(&3), "{read_only} {notices}: {end:?}"),
        }
    }
}

/// Assures that a notice that may come while Holon acts may not stay: at a rest
/// none of these reasons counts.
#[test]
fn a_notice_that_came_too_late_is_excused_only_until_the_rest() {
    let file = || About::File(path("c.outline"));
    let of: [(What, fn(&mut Ledger)); 3] = [
        (
            What::Refused(Cause::SecondFile {
                home: path("a.outline"),
            }),
            |l| _ = l.gone_paths.insert("c.outline".into()),
        ),
        (
            What::Refused(Cause::DiskRefuses(Reason("read-only".into()))),
            |l| _ = l.were_read_only.insert("c.outline".into()),
        ),
        (
            What::WriteWaits(Reason("the answer cannot be carried out now".into())),
            |l| _ = l.answered.insert("c.outline".into()),
        ),
    ];
    for (what, happens) in of {
        let (mut seen, mut ledger) = known();
        let notice = notice(file(), what);
        assert!(!can_come_for_a_time(&notice, &ledger), "{notice:?}");
        happens(&mut ledger);
        assert!(can_come_for_a_time(&notice, &ledger), "{notice:?}");
        seen.notices = vec![notice.clone()];
        assert_eq!(rules(&seen, &ledger), vec![7], "{notice:?}");
        ledger.accept(&seen.store);
        assert!(!can_come_for_a_time(&notice, &ledger), "{notice:?}");
    }
}

/// Assures that a copy with lines ends no question about the emptied file of
/// its page, and that the emptied file ends it when it has lines again.
#[test]
fn a_copy_with_lines_does_not_end_the_question_about_an_emptied_file() {
    for empty in [true, false] {
        let (mut seen, mut ledger) = known();
        let copy = seen.files["a.outline"].clone();
        seen.files.insert("d.outline".into(), copy);
        let mut emptied = seen.store.clone();
        emptied.insert("p1".into(), Vec::new());
        ledger.did(Side::Outside, &seen.store, &emptied);
        if empty {
            lines_of(&mut seen, "a.outline").clear();
        }
        ledger.files_with_lines(&seen);
        assert_eq!(ledger.emptied.contains("p1"), empty);
    }
}

/// Assures that a change of Holon from before a rest meets the next text of an
/// emptied file while Holon still asks, and never after that.
#[test]
fn the_two_sides_of_an_emptied_file_meet_after_a_rest_only_while_holon_asks() {
    for asks in [true, false] {
        let (mut seen, mut ledger) = known();
        let mut typed = seen.store.clone();
        typed.get_mut("p1").unwrap()[0].text = "w1 w7".into();
        ledger.did(Side::Holon, &seen.store, &typed);
        let mut empty = seen.store.clone();
        empty.insert("p1".into(), Vec::new());
        ledger.did(Side::Outside, &seen.store, &empty);
        seen.store = typed;
        if asks {
            lines_of(&mut seen, "a.outline").clear();
        }
        ledger.at_rest();
        ledger.files_with_lines(&seen);
        ledger.accept(&seen.store);
        let mut next = empty.clone();
        next.get_mut("p1").unwrap().push(Line {
            id: None,
            depth: 0,
            text: "w8".into(),
        });
        ledger.did(Side::Outside, &empty, &next);
        assert_eq!(ledger.left_by_one_side("p1").is_none(), asks, "{asks}");
    }
}

/// Assures that a copy at a start is right only when the process started again,
/// a person saved the file, and Holon took a line or a word that the copy has.
#[test]
fn a_copy_at_a_start_is_right_only_with_something_that_holon_took() {
    for form in 0..16 {
        let [started, saved, by_holon, word] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut new = old.clone();
        let lines = new.get_mut("p1").unwrap();
        if word {
            lines[2].text = "w77".into();
        } else {
            lines.pop();
        }
        let side = if by_holon { Side::Holon } else { Side::Outside };
        ledger.did(side, &old, &new);
        if saved {
            let mut edited = old.clone();
            edited.get_mut("p1").unwrap()[0].text = "w1 w78".into();
            ledger.did(Side::Outside, &old, &edited);
        }
        ledger.started_since_rest = started;
        let name = "a.kept-1.outline";
        let text = "#+ID: p1\n#+TITLE: a\n- w1 <<l1>>\n  - w2 <<l2>>\n- w3 <<l3>>\n";
        seen.kept.insert(name.into(), text.into());
        let (at, lost) = (path(name), Vec::new());
        let copy = notice(About::File(at.clone()), What::KeptCopy { at, lost });
        let right = judge::is_copy_of_older_records(&copy, &seen, &ledger);
        assert_eq!(right, started && saved && by_holon, "{form}");
    }
}

/// REMADEAFTERSTOP1987: a person deleted the file of p1, and Holon made it
/// again for its own unfinished change.
#[test]
fn a_file_that_is_made_again_is_told_only_beside_a_change_of_holon() {
    // The last one: Holon stopped after the exchange (named limit).
    for (changed, told, exchanged, reds) in [
        (true, true, false, vec![]),
        (true, false, false, vec![6]),
        (false, true, false, vec![7]),
        (true, false, true, vec![]),
    ] {
        let (mut seen, mut ledger) = sound();
        if changed {
            both_sides(&mut seen, 0, "w1 w8");
            let old = view_of(&Files::new(false, &[0]).store.mem);
            ledger.did(Side::Holon, &old, &seen.store);
        }
        let mut without = seen.store.clone();
        without.remove("p1");
        ledger.did(Side::Outside, &seen.store, &without);
        if exchanged {
            ledger.gone_after_exchange.insert("p1".into());
        }
        seen.notices = Vec::from_iter(told.then(|| notice(line("p1"), What::PutBack)));
        let mut red = rules(&seen, &ledger);
        red.sort();
        assert_eq!(red, reds, "{changed} {told} {exchanged}");
    }
}

/// Assures that the older store excuses the note and the hidden values of the
/// page that the user deleted then, and never the page that is back untold.
#[test]
fn only_a_told_page_is_back_after_its_deletion_in_an_older_store() {
    for (older, told, end) in [
        (true, true, vec![]),
        (true, false, vec![5, 6]),
        (false, true, vec![5, 7]),
    ] {
        let mut files = Files::new(false, &[0]);
        let mut seen = files.seen();
        if older {
            let store = Some(StoreVersion("99=1".into()));
            let row = row("p1", "a.outline", "a", None);
            files.records.disk.files.push(FileRecord { store, ..row });
        }
        files.delete_page("p1").unwrap();
        for id in ["p1", "l1", "l3"] {
            seen.hidden.remove(id).unwrap();
        }
        seen.notices.extend(told.then(|| Notice {
            about: About::Line(EntityUri::block("p1")),
            what: What::Overruled(Overruled::Life),
            question: None,
        }));
        assert_eq!(rules(&seen, &files.ledger), end, "{older} {told}");
    }
}

/// Assures that a page has no file for a title above it only when no folder can
/// have this title, and one notice names the page or its path of now.
#[test]
fn a_page_has_no_file_below_a_name_that_no_folder_has_only_when_one_notice_tells_it() {
    let long = names::TOO_LONG;
    let refused = |path: String| Notice {
        about: About::File(FileKey::parse(&path).unwrap()),
        what: What::Refused(Cause::DiskRefuses(Reason("the name is too long".into()))),
        question: None,
    };
    let dot = |page: &str| Notice {
        about: About::Page(EntityUri::block(page)),
        what: What::Refused(Cause::NoPath(Reason("a dot".into()))),
        question: None,
    };
    let now = || refused(format!("{long}/w1/c.outline"));
    for (above, notices, may) in [
        (long, vec![now()], true),
        (names::DOT, vec![dot("p3")], true),
        (long, vec![], false),
        (long, vec![now(), dot("p3")], false),
        (long, vec![refused(format!("{long}/w1/d.outline"))], false),
        (names::DOT, vec![dot("p2")], false),
        ("a", vec![refused("a/w1/c.outline".into())], false),
        ("a", vec![dot("p3")], false),
    ] {
        let (mut seen, ledger) = sound();
        seen.store.insert("p3".into(), vec![]);
        seen.titles.insert("p3".into(), ["c".into(), "c".into()]);
        seen.titles_above.insert("p3".into(), vec![above.into(), "w1".into()]);
        let what = format!("{} {notices:?}", above == long);
        seen.notices = notices;
        assert_eq!(judge::told_no_folder("p3", &seen), may, "{what}");
        assert_eq!(!rules(&seen, &ledger).contains(&2), may, "{what}");
    }
}

/// Assures that a file may keep a line that became a page only while no file can
/// have the name of the page and one notice names it (LONGNAME1987).
#[test]
fn a_file_keeps_a_line_that_became_a_page_only_while_its_name_gives_no_file() {
    let dot = |page: &str| Notice {
        about: About::Page(EntityUri::block(page)),
        what: What::Refused(Cause::NoPath(Reason("a dot".into()))),
        question: None,
    };
    for (title, above, notices, may) in [
        ("w3", names::DOT, vec![dot("l3")], true),
        (names::DOT, "a", vec![dot("l3")], true),
        ("w3", names::DOT, vec![], false),
        (names::DOT, "a", vec![], false),
        ("w3", "a", vec![dot("l3")], false),
        ("w3", names::DOT, vec![dot("p2")], false),
    ] {
        let (mut seen, ledger) = sound();
        let lines = seen.store.get_mut("p1").unwrap();
        lines.retain(|l| l.id.as_deref() != Some("l3"));
        seen.store.insert("l3".into(), vec![]);
        seen.titles.insert("l3".into(), [title.into(), title.into()]);
        seen.titles_above.insert("l3".into(), vec![above.into()]);
        let what = format!("{title} {above} {notices:?}");
        seen.notices = notices;
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let differ = |(rule, why): &(_, String)| *rule == 3 && why.starts_with("a.outline has");
        assert_eq!(!broken.iter().any(differ), may, "{what}: {broken:?}");
    }
}

/// Assures that a text that a person gave to a line in its old file counts for
/// the page that Holon moved it to, and a text of another line there does not.
#[test]
fn a_text_typed_into_the_old_file_of_a_moved_line_is_one_of_both_sides() {
    for (typed_at, line, moved_along) in
        [("p1", "l1", true), ("p1", "l2", true), ("p2", "l1", true), ("p1", "l3", false)]
    {
        let (seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut moved = old.clone();
        // Line l1 goes with l2 below it.
        let lines: Vec<_> = moved.get_mut("p1").unwrap().drain(..2).collect();
        moved.get_mut("p2").unwrap().extend(lines);
        ledger.did(Side::Holon, &old, &moved);
        // Holon has written the new file and not yet the old one.
        let mut files = moved.clone();
        files.insert("p1".into(), old["p1"].clone());
        let mut typed = files.clone();
        let lines = typed.get_mut(typed_at).unwrap();
        let at = (lines.iter()).position(|l| l.id.as_deref() == Some(line));
        lines[at.unwrap()].text.push_str(" w9");
        ledger.did(Side::Outside, &files, &typed);
        let judged = ledger.left_by_one_side("p2").is_some();
        assert_eq!(judged, !moved_along, "{typed_at} {line}");
    }
}

/// Holon moves l3 to p2, a stop comes, and a person deletes it in the old file.
/// Assures that the line must live when the store has the move, also from a
/// second move after the stop, and can go when the stop took the move back.
#[test]
fn a_moved_line_deleted_in_its_old_file_after_a_stop_can_go_only_without_its_move() {
    for (kept, again) in [(true, false), (false, false), (false, true)] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut moved = old.clone();
        let carried = moved.get_mut("p1").unwrap().remove(2);
        moved.get_mut("p2").unwrap().push(carried);
        ledger.did(Side::Holon, &old, &moved);
        ledger.crash(&moved, if kept { &moved } else { &old }, &old, false);
        if again {
            ledger.did(Side::Holon, &old, &moved);
        }
        let mut deleted = old.clone();
        deleted.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Outside, &old, &deleted);
        seen.store = deleted;
        lines_of(&mut seen, "a.outline").remove(2);
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let gone = broken.iter().any(|(rule, why)| *rule == 1 && why.starts_with("l3 is gone"));
        assert_eq!(gone, kept || again, "{kept} {again}: {broken:?}");
    }
}

/// Assures that such a deletion is told as soon as Holon can know it: no notice
/// is owed only while the old file is a placeholder and the last text that
/// Holon read of it still shows the line. Example based: these are all rows.
#[test]
fn a_moved_line_deleted_in_its_old_file_is_not_told_behind_a_placeholder() {
    for (is_placeholder, read_before) in [(true, true), (true, false), (false, true)] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut moved = old.clone();
        let mut carried = moved.get_mut("p1").unwrap().remove(1);
        assert_eq!(carried.id.as_deref(), Some("l2"));
        carried.depth = 0;
        moved.get_mut("p2").unwrap().push(carried);
        ledger.did(Side::Holon, &old, &moved);
        let mut files = old.clone();
        files.insert("p1".into(), moved["p1"].clone());
        ledger.did(Side::Outside, &old, &files);
        ledger.at_rest();
        seen.store = moved;
        if is_placeholder {
            seen.placeholders.insert("a.outline".into());
        }
        if !read_before {
            seen.known.remove("a.outline");
        }
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let owed = broken.iter().any(|(rule, why)| *rule == 6 && why.contains("put l2 back"));
        let excused = excused.contains_key(judge::DELETED_BEHIND_A_PLACEHOLDER);
        let hidden = is_placeholder && read_before;
        assert_eq!((owed, excused), (!hidden, hidden), "{broken:?}");
    }
}

/// Assures, for a line that Holon moved and a person deletes in the old file:
/// alone there, one PutBack is owed; beside the new file or with the whole old
/// file, none or one. Two, or another notice, or a line that is gone, is red.
#[test]
fn a_moved_line_deleted_in_its_old_file_is_told_by_what_the_new_file_showed() {
    use MovedThenDeleted::{Alone, BesideTheNewFile, WithItsFile};
    for (id, at) in [("l3", 2), ("l2", 1)] {
        let back = || notice(line(id), What::PutBack);
        let life = || notice(line(id), What::Overruled(Overruled::Life));
        let ends = [
            (vec![], false, [
                None,
                Some(judge::DELETED_BESIDE_THE_NEW_FILE),
                Some(judge::MOVED_OFF_A_DELETED_FILE),
            ]),
            (
                vec![back()],
                false,
                [
                    Some(judge::DELETED_BEFORE_THE_NEW_FILE),
                    Some(judge::DELETED_BESIDE_AND_TOLD),
                    Some(judge::DELETED_BEFORE_THE_NEW_FILE),
                ],
            ),
            (vec![back(), back()], false, [None; 3]),
            (vec![life()], false, [None; 3]),
            (vec![], true, [None; 3]),
        ];
        for (notices, gone, sides) in ends {
            for (how, side) in [Alone, BesideTheNewFile, WithItsFile].into_iter().zip(sides) {
                let (mut seen, mut ledger) = known();
                let old = seen.store.clone();
                let mut moved = old.clone();
                let mut carried = moved.get_mut("p1").unwrap().remove(at);
                assert_eq!(carried.id.as_deref(), Some(id));
                carried.depth = 0;
                moved.get_mut("p2").unwrap().push(carried);
                ledger.did(Side::Holon, &old, &moved);
                // The person deletes l1 with l2, the line that Holon moved.
                moved.get_mut("p1").unwrap().retain(|l| id == "l3" || l.id.as_deref() != Some("l1"));
                let mut files = old.clone();
                if how == BesideTheNewFile {
                    files.insert("p2".into(), moved["p2"].clone());
                }
                let mut deleted = files.clone();
                if how == WithItsFile {
                    deleted.remove("p1");
                    moved.remove("p1");
                    seen.files.remove("a.outline");
                } else {
                    deleted.insert("p1".into(), moved["p1"].clone());
                }
                ledger.did(Side::Outside, &files, &deleted);
                ledger.at_rest();
                if gone {
                    moved.get_mut("p2").unwrap().pop();
                }
                for (path, page) in [("a.outline", "p1"), ("b.outline", "p2")] {
                    let Some(lines) = moved.get(page) else {
                        continue;
                    };
                    *lines_of(&mut seen, path) = lines.clone();
                    let text = lines.iter().map(|l| format!("- {}\n", l.text)).collect();
                    seen.files.get_mut(path).unwrap().text = text;
                }
                seen.store = moved;
                seen.notices = notices.clone();
                let mut excused = Excused::new();
                let broken = judge(&seen, &ledger, &mut excused);
                let red = broken.iter().any(|(rule, _)| [1, 3, 6, 7, 10].contains(rule));
                assert_eq!(!red, side.is_some(), "{how:?} {gone} {notices:?}: {broken:?}");
                let lost = broken.iter().any(|(rule, _)| *rule == 1);
                assert_eq!(lost, gone, "{how:?} {notices:?}: {broken:?}");
                if let Some(side) = side {
                    assert_eq!(excused.get(side), Some(&1), "{excused:?}");
                }
            }
        }
    }
}

/// l1 with l2 below it goes to p2 in Holon, and a person deletes both in the old
/// file. Assures that their words stay when no other file showed the move; a word
/// that the person typed there after it, or a move that a stop took back, can go.
#[test]
fn the_words_of_a_moved_line_stay_when_a_person_deletes_it_in_its_old_file() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Then {
        Rest,
        /// The person typed w91 into both lines first.
        Typed,
        /// The store on the disk is from before the move.
        Stop,
        /// Holon deletes both on p2.
        Deleted,
    }
    for with_its_file in [false, true] {
        for then in [Then::Rest, Then::Typed, Then::Stop, Then::Deleted] {
            for gone in 0..2 {
                let (mut seen, mut ledger) = known();
                let old = seen.store.clone();
                let mut moved = old.clone();
                let lines: Vec<_> = moved.get_mut("p1").unwrap().drain(..2).collect();
                let mut word = word_list(&lines[gone].text)[0].clone();
                moved.get_mut("p2").unwrap().extend(lines);
                ledger.did(Side::Holon, &old, &moved);
                let mut files = old.clone();
                if then == Then::Typed {
                    word = "w91".into();
                    files.get_mut("p1").unwrap()[gone].text.push_str(" w91");
                    ledger.did(Side::Outside, &old, &files);
                }
                let mut deleted = files.clone();
                match with_its_file {
                    true => _ = deleted.remove("p1"),
                    false => _ = deleted.get_mut("p1").unwrap().drain(..2),
                }
                ledger.did(Side::Outside, &files, &deleted);
                let mut store = moved.clone();
                match then {
                    Then::Rest | Then::Typed => {}
                    Then::Stop => _ = ledger.crash(&moved, &old, &deleted, false),
                    Then::Deleted => {
                        store.get_mut("p2").unwrap().truncate(3);
                        ledger.did(Side::Holon, &moved, &store);
                    }
                }
                for line in store.values_mut().flatten() {
                    line.text = line.text.replace(&word, "");
                }
                seen.store = store;
                seen.files.clear();
                let broken = judge(&seen, &ledger, &mut Excused::new());
                let lost = format!("{word} is lost");
                let lost = broken.iter().any(|(rule, why)| *rule == 1 && why.starts_with(&lost));
                let case = format!("{with_its_file} {then:?} {gone}: {broken:?}");
                assert_eq!(lost, then == Then::Rest, "{case}");
            }
        }
    }
}

/// Holon moved l3 to p2, both files show it, and the person deletes it in the
/// old one. Assures that only this line of p2 can have any text then: a word or
/// the place of another line there is still checked, and nothing is when the
/// person typed into l3.
#[test]
fn a_page_is_checked_beside_a_line_that_a_person_deleted_in_its_old_file() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Wrong {
        Nothing,
        ThisLine,
        AnotherText,
        AnotherOrder,
    }
    let all = [Wrong::Nothing, Wrong::ThisLine, Wrong::AnotherText, Wrong::AnotherOrder];
    for (deletes, wrong) in all.iter().flat_map(|wrong| [(true, *wrong), (false, *wrong)]) {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut moved = old.clone();
        let line = moved.get_mut("p1").unwrap().remove(2);
        moved.get_mut("p2").unwrap().push(line);
        ledger.did(Side::Holon, &old, &moved);
        let mut files = moved.clone();
        files.insert("p1".into(), old["p1"].clone());
        let mut after = files.clone();
        match deletes {
            true => _ = after.get_mut("p1").unwrap().pop(),
            false => after.get_mut("p1").unwrap()[2].text.push_str(" w91"),
        }
        ledger.did(Side::Outside, &files, &after);
        let lines = moved.get_mut("p2").unwrap();
        match wrong {
            Wrong::Nothing => {}
            Wrong::ThisLine => lines[3].text.push_str(" x"),
            Wrong::AnotherText => lines[0].text.push_str(" x"),
            Wrong::AnotherOrder => lines.rotate_left(2),
        }
        for (path, page) in [("a.outline", "p1"), ("b.outline", "p2")] {
            *lines_of(&mut seen, path) = moved[page].clone();
        }
        seen.store = moved;
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let red = broken.iter().any(|(rule, why)| *rule == 3 && why.contains("p2 has"));
        let other = matches!(wrong, Wrong::AnotherText | Wrong::AnotherOrder);
        assert_eq!(red, deletes && other, "{deletes} {wrong:?}: {broken:?}");
    }
}

/// The file of p1 loses l3, and p2 shows it. Assures that only a line that Holon
/// added goes along, only below l3, and only when p1 has no l3 any more: with a
/// copy, the person pastes it, takes it off and pastes it again.
#[test]
fn only_a_line_added_below_a_cut_line_goes_along_to_its_new_page() {
    let forms = [
        ("u7", true, false, false, true),
        ("u7", true, true, false, true),
        ("u7", true, true, true, false),
        ("u7", false, false, false, false),
        ("u7", false, true, false, false),
        ("l2", true, false, false, false),
    ];
    for (id, below_l3, copied, original_stands, good) in forms {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let l3 = old["p1"][2].clone();
        let mut both = old.clone();
        both.get_mut("p2").unwrap().push(l3.clone());
        ledger.did(Side::Outside, &old, &both);
        if copied {
            ledger.second_made(std::slice::from_ref(&l3));
            ledger.did(Side::Outside, &both, &old);
            ledger.did(Side::Outside, &old, &both);
        }
        let mut moved = both.clone();
        if !original_stands {
            moved.get_mut("p1").unwrap().pop();
            ledger.did(Side::Outside, &both, &moved);
        }
        let u7 = Line { id: Some("u7".into()), depth: l3.depth + 1, text: "w7".into() };
        let mut in_holon = old.clone();
        // A word that Holon typed into l2 moves no line.
        match id {
            "u7" => in_holon.get_mut("p1").unwrap().push(u7),
            _ => in_holon.get_mut("p1").unwrap()[1].text.push_str(" w7"),
        }
        ledger.did(Side::Holon, &old, &in_holon);
        let line = in_holon["p1"].iter().find(|l| l.id.as_deref() == Some(id)).unwrap();
        let line = Line { depth: l3.depth + 1, ..line.clone() };
        moved.get_mut("p1").unwrap().retain(|l| l.id.as_deref() != Some(id));
        let lines = moved.get_mut("p2").unwrap();
        lines.insert(lines.len() - usize::from(!below_l3), line);
        for (path, page) in [("a.outline", "p1"), ("b.outline", "p2")] {
            *lines_of(&mut seen, path) = moved[page].clone();
        }
        seen.store = moved;
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let red = broken.iter().any(|(rule, why)| *rule == 3 && why.contains("p2 has"));
        let told = excused.contains_key(judge::ADDED_BELOW_A_CUT_LINE);
        assert_eq!(
            (red, told),
            (!good, good),
            "{id} {below_l3} {copied} {original_stands}: {broken:?}"
        );
        seen.store.get_mut("p2").unwrap().retain(|l| l.id.as_deref() != Some("u7"));
        lines_of(&mut seen, "b.outline").retain(|l| l.id.as_deref() != Some("u7"));
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let lost = broken.iter().any(|(rule, why)| *rule == 1 && why.contains("w7"));
        assert_eq!(lost, id == "u7", "{below_l3} {copied} {original_stands}: {broken:?}");
    }
}

/// Assures that a title typed into the file of a page is lost when the line
/// that the page became lacks it, unless a notice or Holon gave it another.
#[test]
fn a_title_typed_into_the_file_of_a_page_is_owed_to_its_line() {
    for (text, holon_typed, good) in [("a typed", false, true), ("a", false, false), ("a", true, true)] {
        let (mut seen, mut ledger) = known();
        ledger.named("p1", Side::Outside, "a typed");
        ledger.typed_titles.insert("p1".into(), "a typed".into());
        if holon_typed {
            ledger.named("p1", Side::Holon, "a");
        }
        seen.store.remove("p1");
        seen.files.remove("a.outline");
        let line = Line {
            id: Some("p1".into()),
            depth: 0,
            text: text.into(),
        };
        seen.store.get_mut("p2").unwrap().push(line);
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let lost = broken.iter().any(|(rule, why)| *rule == 1 && why.contains("a typed"));
        assert_eq!(!lost, good, "{text} {holon_typed}");
    }
}

/// What the copy has, what Holon did to the text, and what stands now.
#[test]
fn a_word_under_a_new_link_stays_only_beside_a_copy_of_the_text_of_the_file() {
    for bits in 0..8 {
        let [copy, links, stands] = [1, 2, 4].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        let old = view_of(&Files::new(false, &[0]).store.mem);
        let with = |text: &str| {
            let mut new = old.clone();
            new.get_mut("p1").unwrap()[0].text = text.into();
            new
        };
        let holon = if links { "[[block:p2][w1]]" } else { "w1 w77" };
        ledger.did(Side::Holon, &old, &with(holon));
        ledger.did(Side::Outside, &old, &with("w88"));
        both_sides(&mut seen, 0, if stands { holon } else { "w1" });
        let at = FileKey::parse("a.kept-1.outline").unwrap();
        let kept = if copy { "w88" } else { "w1" };
        let text = format!("#+ID: p1\n#+TITLE: a\n- {kept} <<l1>>\n");
        seen.kept.insert(at.as_str().into(), text);
        let what = What::KeptCopy {
            at: at.clone(),
            lost: Vec::new(),
        };
        seen.notices.push(notice(About::File(at), what));
        let mut excused = Excused::new();
        judge(&seen, &ledger, &mut excused);
        let is_excused = excused.contains_key(judge::LINK_KEPT);
        assert_eq!(is_excused, copy && links && stands, "{bits}");
    }
}

#[test]
fn a_kept_copy_with_a_link_needs_that_a_crash_took_the_page_of_the_link() {
    for bits in 0..8 {
        let [links, lost, live] = [1, 2, 4].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        let page = if live { "p2" } else { "p9" };
        if lost {
            ledger.lost_pages.insert(page.into());
        }
        let first = if links { format!("[[block:{page}][w1]]") } else { "w1".into() };
        let at = FileKey::parse("a.kept-1.outline").unwrap();
        let text = format!("#+ID: p1\n#+TITLE: a\n- {first} <<l1>>\n");
        seen.kept.insert(at.as_str().into(), text);
        let what = What::KeptCopy {
            at: at.clone(),
            lost: Vec::new(),
        };
        let copy = notice(About::File(at), what);
        let right = links && lost && !live;
        assert_eq!(has_a_reason(&copy, &seen, &ledger), right, "{bits}");
    }
}

/// Assures that a line which is back as Holon last saw it brings nothing back
/// that the user took away in Holon, and that a look at the file without it, a
/// new word in it and another place each make it an act of the person.
#[test]
fn a_line_that_is_back_unseen_types_nothing() {
    for (what, back) in [
        ("as it was", false),
        ("a look between", true),
        ("a look at a copy", true),
        ("pasted two times", true),
        ("a new word", true),
        ("another place", true),
        ("Holon did nothing", true),
    ] {
        let (seen, mut ledger) = sound();
        let old = seen.store;
        ledger.holon_looked("p1", Some(old["p1"].clone()));
        let mut cut = old.clone();
        let mut line = cut.get_mut("p1").unwrap().remove(2);
        if what != "Holon did nothing" {
            ledger.did(Side::Holon, &old, &cut);
        }
        ledger.did(Side::Outside, &old, &cut);
        if what == "a look between" {
            ledger.holon_looked("p1", Some(cut["p1"].clone()));
        }
        if what == "a look at a copy" {
            ledger.holon_looked("p1", None);
        }
        let at = if what == "another place" { 0 } else { 2 };
        if what == "a new word" {
            line.text += " w10";
        }
        let mut now = cut.clone();
        now.get_mut("p1").unwrap().insert(at, line.clone());
        if what == "pasted two times" {
            now.get_mut("p2").unwrap().push(line);
        }
        ledger.did(Side::Outside, &cut, &now);
        for name in ["w3", "l3"] {
            assert_eq!(!ledger.tokens[name].at.is_empty(), back, "{what} {name}");
        }
    }
}

/// The words that the judge calls lost.
fn lost_words(seen: &Seen, ledger: &Ledger) -> BTreeSet<String> {
    let broken = judge(seen, ledger, &mut Excused::new());
    let lost = broken.into_iter().filter(|(rule, _)| *rule == 1);
    lost.filter_map(|(_, why)| Some(why.split_once(" is lost")?.0.to_string()))
        .collect()
}

/// Assures that each excuse for a lost word needs its fact, and that a word of
/// the line above, which went in the same way without this fact, is lost.
#[test]
fn an_excuse_for_a_lost_word_covers_no_word_beside_it() {
    for what in [
        "emptied",
        "renamed copy",
        "unseen old window",
        "replaced by the other side",
    ] {
        for fact in [true, false] {
            let (mut seen, mut ledger) = sound();
            let old = seen.store.clone();
            let mut without = old.clone();
            let line = without.get_mut("p1").unwrap().remove(2);
            match what {
                "emptied" => ledger.tokens.get_mut("w3").unwrap().may_go = fact,
                "renamed copy" => {
                    ledger.went_beside_copy("p1", &old["p1"], &without["p1"]);
                    if fact {
                        ledger.copy_stands_for_the_file("p1");
                    }
                }
                "unseen old window" => {
                    ledger.holon_looked("p1", Some(old["p1"].clone()));
                    ledger.did(Side::Outside, &old, &without);
                    if !fact {
                        ledger.holon_looked("p1", Some(without["p1"].clone()));
                    }
                    ledger.did(Side::Holon, &old, &without);
                    ledger.did(Side::Outside, &without, &old);
                }
                "replaced by the other side" => {
                    let mut typed = old.clone();
                    typed.get_mut("p1").unwrap()[2].text = "w9".into();
                    if fact {
                        ledger.did(Side::Holon, &old, &typed);
                    }
                    let mut pasted = without.clone();
                    pasted.get_mut("p2").unwrap().push(line);
                    ledger.did(Side::Outside, &old, &without);
                    ledger.did(Side::Outside, &without, &pasted);
                }
                _ => unreachable!(),
            }
            seen.store.get_mut("p1").unwrap().truncate(1);
            seen.files.remove("a.outline");
            let lost = lost_words(&seen, &ledger);
            assert!(lost.contains("w2"), "{what}, fact {fact}: {lost:?}");
            assert_eq!(lost.contains("w3"), !fact, "{what}, fact {fact}: {lost:?}");
        }
    }
}

/// Assures that an old window takes a word away without a red only when its file
/// showed it and Holon had it in the same line (#2082).
#[test]
fn an_old_window_takes_only_a_word_that_the_file_showed_and_holon_had() {
    let everywhere = [true, true, true];
    let (nothing, holon, read, person) = (None, Some(1), Some(2), Some(3));
    for (what, [in_file, in_store, in_read], other_line, window_has, lost, count) in [
        ("landed", everywhere, false, false, false, holon),
        ("of a person", everywhere, false, false, false, person),
        ("before the exchange", [false, true, false], false, false, true, nothing),
        ("only read", [true, false, true], false, false, true, read),
        ("in another line", everywhere, true, false, true, read),
        ("the window has it", everywhere, false, true, true, nothing),
    ] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let with = |at: usize| {
            let mut view = old.clone();
            view.get_mut("p1").unwrap()[at].text.push_str(" w90");
            view
        };
        let new = with(2);
        let of_person = ["only read", "of a person"].contains(&what);
        let side = if of_person { Side::Outside } else { Side::Holon };
        ledger.did(side, &old, &new);
        if in_read {
            ledger.holon_looked("p1", Some(new["p1"].clone()));
        }
        let had = if window_has { &new } else { &old };
        let stored = match (in_store, other_line) {
            (false, _) => old.clone(),
            (true, true) => with(0),
            (true, false) => new.clone(),
        };
        let mut before = if in_file { new.clone() } else { old.clone() };
        let file = before.get_mut("p1").unwrap();
        let met = ledger.before_the_window("p1", file, &had["p1"], &old["p1"], &stored["p1"]);
        assert_eq!(met.iter().position(|met| *met), count, "{what}");
        ledger.did(Side::Outside, &before, had);
        seen.store = old.clone();
        let is = lost_words(&seen, &ledger).contains("w90");
        assert_eq!(is, lost, "{what}");
    }
}

/// Assures that the lines which an old window brings back do not make the word
/// wanted that Holon replaced, and that no word of Holon and no word that the
/// person typed in this window is forgiven.
#[test]
fn an_old_window_types_only_what_nobody_had() {
    for (holon, window, wanted) in [
        (true, "w3", vec!["w9"]),
        (true, "w3 w10", vec!["w3", "w9", "w10"]),
        (false, "w3", vec!["w3"]),
        (false, "w3 w10", vec!["w3", "w10"]),
    ] {
        let (seen, mut ledger) = sound();
        let old = seen.store;
        if holon {
            let mut new = old.clone();
            new.get_mut("p1").unwrap()[2].text = "w9".into();
            ledger.did(Side::Holon, &old, &new);
        }
        let mut cut = old.clone();
        cut.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Outside, &old, &cut);
        let mut back = old.clone();
        back.get_mut("p1").unwrap()[2].text = window.into();
        ledger.did(Side::Outside, &cut, &back);
        let is_wanted = |w: &&str| ledger.tokens.get(*w).is_some_and(|t| !t.at.is_empty());
        let is = Vec::from_iter(["w3", "w9", "w10"].into_iter().filter(is_wanted));
        assert_eq!(is, wanted, "Holon {holon}, window {window}");
        assert!(!ledger.tokens["l3"].at.is_empty());
    }
}

/// Assures that the word of a line that one side replaced and the other side
/// carries is not wanted again, and that it is wanted when the line was
/// deleted, copied, or edited by the side that carries it.
#[test]
fn a_replaced_word_is_wanted_only_with_a_reason() {
    for side in [Side::Outside, Side::Holon] {
        let other = [Side::Holon, Side::Outside][side as usize];
        for (what, wanted) in [
            ("replaced", false),
            ("only carried", true),
            ("deleted", true),
            ("replaced, then deleted", true),
            ("copied", true),
            ("edited here too", true),
            ("cut with the new text", true),
        ] {
            let (seen, mut ledger) = sound();
            let old = seen.store;
            let mut changed = old.clone();
            changed.get_mut("p1").unwrap()[2].text = "w9".into();
            match what {
                "only carried" => {}
                "deleted" => {
                    changed.get_mut("p1").unwrap().remove(2);
                    ledger.did(other, &old, &changed);
                }
                _ => ledger.did(other, &old, &changed),
            }
            if what == "replaced, then deleted" {
                let mut gone = changed.clone();
                gone.get_mut("p1").unwrap().remove(2);
                ledger.did(other, &changed, &gone);
            }
            let mut line = old["p1"][2].clone();
            if what == "copied" {
                ledger.second_made(&[line.clone()]);
            }
            let mut from = match what {
                "cut with the new text" => changed.clone(),
                _ => old.clone(),
            };
            if what == "edited here too" {
                line.text += " w10";
                from.get_mut("p1").unwrap()[2] = line.clone();
                ledger.did(side, &old, &from);
            }
            let mut cut = from.clone();
            cut.get_mut("p1").unwrap().remove(2);
            let mut pasted = cut.clone();
            pasted.get_mut("p2").unwrap().push(line);
            match side {
                Side::Outside => {
                    ledger.did(side, &from, &cut);
                    ledger.did(side, &cut, &pasted);
                }
                Side::Holon => ledger.did(side, &from, &pasted),
            }
            let words = if what == "edited here too" {
                "w10"
            } else {
                "w3"
            };
            let is = !ledger.tokens[words].at.is_empty();
            assert_eq!(is, wanted, "{side:?} {what}");
        }
    }
}

/// Assures that the answer to the question about an emptied file takes away no
/// word that a person put to a place after the question.
#[test]
fn a_word_that_came_after_the_question_does_not_go_with_the_answer() {
    for (what, end) in [
        ("only the question", vec!["w3"]),
        ("the question and its answer", vec![]),
        ("Holon moved it", vec!["w3"]),
        ("the person pasted it", vec!["w3"]),
    ] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut empty = old.clone();
        empty.insert("p1".into(), Vec::new());
        ledger.did(Side::Outside, &old, &empty);
        ledger.accept(&old);
        let mut moved = old.clone();
        let line = moved.get_mut("p1").unwrap().remove(2);
        moved.get_mut("p2").unwrap().push(line.clone());
        let mut pasted = empty.clone();
        pasted.get_mut("p2").unwrap().push(line);
        match what {
            "Holon moved it" => ledger.did(Side::Holon, &old, &moved),
            "the person pasted it" => ledger.did(Side::Outside, &empty, &pasted),
            _ => {}
        }
        if what != "only the question" {
            let files = if what == "the person pasted it" { pasted } else { empty };
            let mut answered = files.clone();
            answered.remove("p1");
            ledger.did(Side::Outside, &files, &answered);
        }
        seen.store.get_mut("p1").unwrap().remove(2);
        seen.files.remove("a.outline");
        let lost = Vec::from_iter(lost_words(&seen, &ledger));
        assert_eq!(lost, end, "{what}");
    }
}

/// Assures that a word is an own word of the file of a deleted page only when
/// Holon did not have it at the deletion.
#[test]
fn a_file_of_a_deleted_page_has_an_own_word_only_when_holon_lacked_it() {
    let (seen, mut ledger) = sound();
    let old = seen.store;
    let mut without = old.clone();
    without.remove("p1");
    ledger.did(Side::Holon, &old, &without);
    assert!(!ledger.has_an_own_word("p1", "w1 w2 w3"));
    let mut typed = old.clone();
    typed.get_mut("p1").unwrap()[2].text += " w10";
    ledger.did(Side::Outside, &old, &typed);
    assert!(ledger.has_an_own_word("p1", "w1 w2 w3 w10"));
    assert!(!ledger.has_an_own_word("p2", "w1 w2 w3 w10"));
}

/// COPYOFDELETED1987: the old file of a page that lives in its copy is the
/// copy only when the copy decided and a notice refuses that file.
// Example, not a PBT: these two facts are the whole input.
#[test]
fn the_refused_file_of_a_page_that_lives_in_its_copy_is_a_copy() {
    for (decided, told) in [(true, true), (true, false), (false, true)] {
        let mut files = Files::new(false, &[0]);
        files.copy_file("a.outline", "c.outline").unwrap();
        files.ledger.copies.clear();
        if decided {
            let given = Default::default();
            files.ledger.decided.insert("c.outline".into(), given);
        }
        let home = path("c.outline");
        let what = What::Refused(Cause::SecondFile { home });
        let refused = notice(About::File(path("a.outline")), what);
        files.refused_beside_its_twin(&Vec::from_iter(told.then_some(refused)));
        let times = if decided && told { 1 } else { 2 };
        let case = format!("decided {decided}, told {told}");
        assert_eq!(files.files_view()["p1"].len(), 3 * times, "{case}");
    }
}

/// A copy that Holon took for the file is a reason only when nobody can tell
/// the two apart, and only as long as both name the page.
#[test]
fn a_file_is_told_beside_its_copy_only_when_the_two_are_twins() {
    for (twin, both, right) in [
        (true, true, true),
        (false, true, false),
        (true, false, false),
    ] {
        let (mut seen, mut ledger) = known();
        let text = seen.known["a.outline"].clone();
        let copy = "d.outline".to_string();
        ledger.copies.insert(copy.clone());
        if twin {
            ledger.twins.insert(copy.clone());
        }
        if both {
            seen.known.insert(copy.clone(), text);
        }
        let what = What::Refused(Cause::SecondFile { home: path(&copy) });
        let notice = notice(About::File(path("a.outline")), what);
        let is = judge::has_a_reason(&notice, &seen, &ledger);
        assert_eq!(is, right, "twin {twin}, both {both}");
    }
}

/// UNDOBESIDEDELETE1987: assures that a line which goes after an undo is no
/// loss only when a person deleted this line and no saved record lacks it, and
/// that another line and a new word are lost all the same.
#[test]
fn only_a_line_that_a_person_deleted_goes_beside_an_undo() {
    for (what, right) in [
        ("deleted by the person", true),
        ("deleted by nobody", false),
        ("a saved record lacks it", false),
        ("put back", false),
        ("Holon wrote it back", false),
        ("a new word of Holon", false),
        ("another line goes too", false),
        ("it lived at a rest", false),
    ] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let line = old["p1"][1].clone();
        let mut without = old.clone();
        without.get_mut("p1").unwrap().remove(1);
        if what != "deleted by nobody" {
            ledger.did(Side::Outside, &old, &without);
        }
        ledger.did(Side::Holon, &old, &without);
        match what {
            "put back" => ledger.did(Side::Outside, &without, &old),
            "Holon wrote it back" => ledger.holon_looked("p1", Some(old["p1"].clone())),
            _ => {}
        }
        ledger.did(Side::Holon, &without, &old);
        let synced = match what {
            "a saved record lacks it" => &without,
            _ => &old,
        };
        ledger.undone_beside("p1", &[line], &synced["p1"], &without["p1"]);
        if what == "a new word of Holon" {
            let mut typed = old.clone();
            typed.get_mut("p1").unwrap()[1].text += " w10";
            ledger.did(Side::Holon, &old, &typed);
        }
        if what == "it lived at a rest" {
            assert_eq!(ledger.end_beside_an_undo(&old), [0, 1]);
        }
        seen.store = without;
        seen.files.remove("a.outline");
        if what == "another line goes too" {
            seen.store.get_mut("p1").unwrap().remove(1);
        }
        ledger.end_beside_an_undo(&seen.store);
        assert_eq!(lost_words(&seen, &ledger).is_empty(), right, "{what}");
    }
}

/// Assures that two orders of the looks may differ in such a line, and only in
/// the word of this line.
#[test]
fn a_line_goes_beside_an_undo_in_one_order_only_with_its_fact() {
    for fact in [None, Some("w2"), Some("w3")] {
        let (lives, _) = known();
        let mut gone = lives.clone();
        gone.store.get_mut("p1").unwrap().remove(2);
        lines_of(&mut gone, "a.outline").remove(2);
        let file = gone.files.get_mut("a.outline").unwrap();
        file.text = file.text.replace("w3", "");
        gone.went_beside_an_undo.extend(fact.map(String::from));
        let right = Ok(Same::But(judge::WENT_BESIDE_AN_UNDO));
        for (a, b) in [(&lives, &gone), (&gone, &lives)] {
            assert_eq!(judge::same_end(a, b) == right, fact == Some("w3"), "{fact:?}");
        }
    }
}

/// Assures that two orders of the looks may differ in the text of a carried
/// line only beside an old window and with a notice for the newer text.
#[test]
fn a_line_has_the_text_of_a_window_in_one_order_only_with_its_facts() {
    for (what, right) in [
        ("a window", true),
        ("no window", false),
        ("no notice", false),
        ("a third text", false),
        ("another word goes too", false),
    ] {
        let (mut old, _) = known();
        both_sides(&mut old, 2, "w3");
        let mut newer = old.clone();
        both_sides(&mut newer, 2, "w8");
        if what != "no window" {
            for end in [&mut old, &mut newer] {
                let text = if what == "a third text" { "w9" } else { "w3" };
                end.from_a_window.insert("l3".into(), text.into());
            }
        }
        if what != "no notice" {
            let line = About::Line(EntityUri::block("l3"));
            newer.notices = vec![notice(line, What::Overruled(Overruled::OldText))];
        }
        if what == "another word goes too" {
            both_sides(&mut old, 1, "w7");
        }
        let excused = Ok(Same::But(judge::WINDOW_IN_ONE_ORDER));
        for (a, b) in [(&old, &newer), (&newer, &old)] {
            assert_eq!(judge::same_end(a, b) == excused, right, "{what}");
        }
    }
}

/// Assures that a word which the person replaced may stand in one order only
/// with the notice and with a kept copy of what the person typed.
#[test]
fn a_replaced_word_stands_in_one_order_only_with_its_notice_and_its_copy() {
    for (what, right) in [
        ("both", true),
        ("no notice", false),
        ("no copy", false),
        ("a copy with the old word", false),
        ("another word of the line goes too", false),
    ] {
        let (mut joined, _) = known();
        let mut told = joined.clone();
        both_sides(&mut joined, 2, "w10 w9");
        let more = what == "another word of the line goes too";
        both_sides(&mut told, 2, if more { "w3 w8 w9" } else { "w3 w9" });
        if what != "no notice" {
            let line = About::Line(EntityUri::block("l3"));
            told.notices.push(notice(line, What::Overruled(Overruled::OldText)));
        }
        if what != "no copy" {
            let at = path("a.kept-1.outline");
            let typed = if what == "a copy with the old word" { "w3 w10" } else { "w10" };
            let text = format!("#+ID: p1\n#+TITLE: a\n- {typed} <<l3>>\n");
            told.kept.insert(at.as_str().into(), text);
            let lost = Vec::new();
            told.notices.push(notice(About::File(at.clone()), What::KeptCopy { at, lost }));
        }
        let excused = Ok(Same::But(judge::OLD_TEXT_IN_ONE_ORDER));
        for (a, b) in [(&joined, &told), (&told, &joined)] {
            assert_eq!(judge::same_end(a, b) == excused, right, "{what}");
        }
    }
}

/// The reverse: the text of Holon may be in the copy alone, whole and told.
#[test]
fn a_text_of_holon_stands_in_a_copy_in_one_order_only_whole_and_told() {
    for (what, right) in [
        ("both", true),
        ("no copy", false),
        ("the copy is not told", false),
        ("the copy lacks the word of Holon", false),
        ("the copy has it in another line", false),
        ("the line has a third word", false),
    ] {
        let (mut joined, _) = known();
        let mut apart = joined.clone();
        both_sides(&mut joined, 2, "w10 w9");
        let third = what == "the line has a third word";
        both_sides(&mut apart, 2, if third { "w10 w8" } else { "w10" });
        if what != "no copy" {
            let at = path("a.kept-1.outline");
            let lacks = what == "the copy lacks the word of Holon";
            let held = if lacks { "w3" } else { "w3 w9" };
            let of = if what == "the copy has it in another line" { "l4" } else { "l3" };
            let text = format!("#+ID: p1\n#+TITLE: a\n- {held} <<{of}>>\n");
            apart.kept.insert(at.as_str().into(), text);
            if what != "the copy is not told" {
                let lost = Vec::new();
                apart.notices.push(notice(About::File(at.clone()), What::KeptCopy { at, lost }));
            }
        }
        let excused = Ok(Same::But(judge::OLD_TEXT_IN_A_COPY));
        for (a, b) in [(&joined, &apart), (&apart, &joined)] {
            assert_eq!(judge::same_end(a, b) == excused, right, "{what}");
        }
    }
}

/// CARRIEDOLDTEXT1987: assures that a line more than the person left is
/// permitted only after its paste came off, one time, and until a person changes
/// the file that shows it. A listing of that file changes nothing.
#[test]
fn a_line_more_stands_only_after_its_paste_came_off() {
    for bits in 0..32 {
        let [off, twice, shown, other_page, listed] =
            [1, 2, 4, 8, 16].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        let line = seen.store.get_mut("p1").unwrap().remove(2);
        let left = seen.store["p2"].clone();
        let mut pasted = left.clone();
        pasted.push(line.clone());
        if off {
            let page = if other_page { "p1" } else { "p2" };
            ledger.paste_came_off(page, &left, &pasted);
        }
        seen.store.insert("p2".into(), pasted);
        if listed {
            let view = seen.store.clone();
            ledger.did(Side::Outside, &view, &view);
        }
        if shown {
            let view = seen.store.clone();
            let mut cut = view.clone();
            cut.get_mut("p2").unwrap().pop();
            ledger.did(Side::Outside, &view, &cut);
        }
        if twice {
            seen.store.get_mut("p1").unwrap().push(line);
        }
        let texts = [&left[..], &seen.store["p2"][..]];
        let is = judge::stands_after_its_paste_came_off("p2", texts, &seen, &ledger);
        assert_eq!(is, off && !twice && !shown && !other_page, "{bits}");
    }
}

/// OLDWINDOWWORDKEPT1987: assures that the old text of a carried line never goes
/// without a kept copy, also when an old window brought it back and a notice
/// tells it.
#[test]
fn an_old_text_that_a_window_brought_back_never_goes_without_a_copy() {
    for what in [
        "a window",
        "the person typed it",
        "a look between",
        "no notice",
        "also in another line",
    ] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut newer = old.clone();
        newer.get_mut("p1").unwrap()[2].text = "w8".into();
        ledger.did(Side::Holon, &old, &newer);
        ledger.accept(&newer);
        ledger.holon_looked("p1", Some(newer["p1"].clone()));
        if what != "the person typed it" {
            ledger.old_window_saves(&old["p1"], &old["p1"]);
        }
        ledger.did(Side::Outside, &newer, &old);
        if what == "a look between" {
            ledger.holon_looked("p1", Some(old["p1"].clone()));
        }
        let mut cut = old.clone();
        let line = cut.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Outside, &old, &cut);
        let mut pasted = cut.clone();
        pasted.get_mut("p2").unwrap().push(line);
        if what == "also in another line" {
            let line = Line {
                id: None,
                depth: 0,
                text: "w3".into(),
            };
            pasted.insert(new_key("c.outline"), vec![line]);
        }
        ledger.did(Side::Outside, &cut, &pasted);
        let mut store = pasted.clone();
        store.remove(&new_key("c.outline"));
        store.get_mut("p2").unwrap().last_mut().unwrap().text = "w8".into();
        seen.store = store;
        seen.files.clear();
        if what != "no notice" {
            let line = About::Line(EntityUri::block("l3"));
            seen.notices = vec![notice(line, What::Overruled(Overruled::OldText))];
        }
        let lost = Vec::from_iter(lost_words(&seen, &ledger));
        assert_eq!(lost, ["w3"], "{what}");
    }
}

/// OLDWINDOWWORDKEPT1987, also after one more rest.
#[test]
fn a_copy_for_an_old_window_needs_a_word_that_stands_nowhere_else() {
    for form in 0..8 {
        let [of_a_window, on_a_page, in_a_file] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let at = "b.kept-1.outline";
        seen.kept.insert(at.into(), "#+ID: p2\n#+TITLE: b\n- w90 <<l3>>\n".into());
        if of_a_window {
            ledger.window_copies.insert(at.into(), ["w90".to_string()].into());
        }
        if on_a_page {
            seen.store.get_mut("p1").unwrap()[0].text += " w90";
        }
        if in_a_file {
            seen.files.get_mut("b.outline").unwrap().text += "- w90\n";
        }
        let what = What::KeptCopy { at: path(at), lost: Vec::new() };
        let copy = notice(About::File(path(at)), what);
        for rest in [false, true] {
            if rest {
                ledger.accept(&seen.store);
            }
            let right = judge::kept_for_an_old_window(&copy, &seen, &ledger);
            assert_eq!(right, form == 1, "{form} {rest}");
        }
    }
}

/// Assures that a line whose neighbour alone moved is not excused when
/// Holon deleted its whole page.
#[test]
fn deleted_and_not_moved_excuses_no_line_of_a_deleted_page() {
    for (what, excused) in [
        ("deleted", true),
        ("page deleted", false),
    ] {
        let (seen, mut ledger) = sound();
        let old = seen.store;
        let mut without = old.clone();
        without.get_mut("p1").unwrap().remove(2);
        let mut without_page = old.clone();
        without_page.remove("p1");
        let of_holon = match what {
            "page deleted" => &without_page,
            _ => &without,
        };
        ledger.did(Side::Holon, &old, of_holon);
        let mut typed = old.clone();
        typed.get_mut("p1").unwrap()[1].text += " w9";
        ledger.did(Side::Outside, &old, &typed);
        assert_eq!(ledger.word_that_did_not_move("w3"), excused, "{what}");
    }
}

/// Assures that a line that Holon deleted is no unmoved line any more when a
/// read of Holon found it gone before the person brought it back, but for one
/// that went and came below a line that the person moved.
#[test]
fn deleted_and_not_moved_excuses_no_line_that_holon_saw_gone() {
    for (looked, with_parent) in [(false, false), (true, false), (false, true), (true, true)] {
        let (seen, mut ledger) = sound();
        let old = seen.store;
        let mut without = old.clone();
        let (word, at) = if with_parent { ("w2", 1) } else { ("w3", 2) };
        without.get_mut("p1").unwrap().remove(at);
        ledger.did(Side::Holon, &old, &without);
        let (mut cut, mut pasted) = (without, old.clone());
        if with_parent {
            cut = old.clone();
            let section = Vec::from_iter(cut.get_mut("p1").unwrap().drain(..2));
            pasted = cut.clone();
            pasted.get_mut("p1").unwrap().extend(section);
        }
        ledger.did(Side::Outside, &old, &cut);
        if looked {
            ledger.holon_looked("p1", Some(cut["p1"].clone()));
        }
        ledger.did(Side::Outside, &cut, &pasted);
        assert_eq!(
            ledger.word_that_did_not_move(word),
            !looked || with_parent,
            "{looked} {with_parent}"
        );
    }
}

/// Assures that a line that Holon deleted, and saw gone with the line above it,
/// may go only when that one lives and nothing else about the line changed.
// Rows, not drawn: each is one condition of the rule.
#[test]
fn a_deleted_line_goes_with_its_parent_only_when_that_one_alone_moved() {
    let line = |id: &str, depth, text: &str| Line {
        id: Some(id.into()),
        depth,
        text: text.into(),
    };
    let (l1, l2, l3) = (line("l1", 0, "w1"), line("l2", 1, "w2"), line("l3", 0, "w3"));
    let moved = vec![l3.clone(), l1.clone(), l2.clone()];
    let typed = vec![l3.clone(), l1.clone(), line("l2", 1, "w2 w9")];
    let other_parent = vec![l1.clone(), l3.clone(), l2.clone()];
    let other_depth = vec![l3.clone(), l1.clone(), line("l2", 0, "w2")];
    let back = vec![l1.clone(), l2.clone(), l3.clone()];
    for (what, pasted, both, excused) in [
        ("its parent moved", Some(moved), false, true),
        ("another text", Some(typed), false, false),
        ("another parent", Some(other_parent), false, false),
        ("no parent", Some(other_depth), false, false),
        ("another file", None, false, false),
        ("the parent was deleted too", Some(back), true, false),
    ] {
        let (seen, mut ledger) = sound();
        let old = seen.store;
        assert_eq!(old["p1"], [l1.clone(), l2.clone(), l3.clone()]);
        let mut of_holon = old.clone();
        (of_holon.get_mut("p1").unwrap())
            .retain(|l| *l != l2 && !(both && *l == l1));
        ledger.did(Side::Holon, &old, &of_holon);
        let mut cut = old.clone();
        cut.insert("p1".into(), vec![l3.clone()]);
        ledger.did(Side::Outside, &old, &cut);
        ledger.holon_looked("p1", Some(cut["p1"].clone()));
        let mut file = cut.clone();
        match pasted {
            Some(lines) => _ = file.insert("p1".into(), lines),
            None => file.get_mut("p2").unwrap().extend([l1.clone(), l2.clone()]),
        }
        ledger.did(Side::Outside, &cut, &file);
        // Holon writes the file, and then it lists all files.
        for lines in file.values_mut() {
            lines.retain(|l| l.id != l2.id);
        }
        ledger.did(Side::Outside, &file, &file);
        assert_eq!(ledger.word_that_did_not_move("w2"), excused, "{what}");
        assert_eq!(ledger.deleted_and_did_not_move("l2"), excused, "{what}");
    }
}

/// Assures that an undo that no job saw wants a word again unless the last sync
/// had it and the file lacks it (UNDOLINE1987).
#[test]
fn an_unseen_undo_leaves_only_what_a_person_took_out_after_the_last_sync() {
    for (synced, cut) in [(true, true), (true, false), (false, true)] {
        let (seen, mut ledger) = sound();
        let old = seen.store;
        let line = old["p1"][1].clone();
        let mut without = old.clone();
        without.get_mut("p1").unwrap().remove(1);
        if cut {
            ledger.did(Side::Outside, &old, &without);
        }
        ledger.did(Side::Holon, &old, &without);
        ledger.did(Side::Holon, &without, &old);
        let base = if synced { &old } else { &without };
        let file = if cut { &without } else { &old };
        ledger.undone_unseen("p1", &[line], &base["p1"], file);
        let wanted = !ledger.tokens["w2"].at.is_empty();
        assert_eq!(wanted, !(synced && cut), "{synced} {cut}");
    }
}

/// Assures that an undo that no job saw leaves a carried line where the person
/// put it.
#[test]
fn an_unseen_undo_leaves_a_carried_line_at_its_new_place() {
    let (seen, mut ledger) = sound();
    let old = seen.store;
    let mut without = old.clone();
    let line = without.get_mut("p1").unwrap().remove(1);
    let mut carried = without.clone();
    carried.get_mut("p2").unwrap().push(line.clone());
    ledger.did(Side::Outside, &old, &without);
    ledger.did(Side::Outside, &without, &carried);
    ledger.did(Side::Holon, &old, &without);
    ledger.did(Side::Holon, &without, &old);
    let stay_out = ledger.undone_unseen("p1", &[line], &old["p1"], &carried);
    assert_eq!(stay_out, 0);
    assert!(ledger.tokens["w2"].at.iter().eq(["p2"]));
    assert!(ledger.tokens["l2"].at.contains("p2"));
    assert!(!ledger.tokens["l2"].at.contains("p1"));
}

/// Assures that a line that came back by an undo goes without a word only with
/// its page, and only when the deleted file showed it (UNDOLINE1987).
#[test]
fn a_line_of_an_undo_goes_only_with_the_page_whose_deleted_file_showed_it() {
    for form in 0..8 {
        let [shown, page_went, no_file] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut without = old.clone();
        let line = without.get_mut("p1").unwrap().remove(2);
        let file = if shown { &old } else { &without };
        ledger.did(Side::Holon, &old, &without);
        ledger.file_was_deleted("p1", &file["p1"]);
        ledger.did(Side::Holon, &without, &old);
        ledger.undone_after_a_look("p1", &[line], !no_file);
        match page_went {
            true => _ = seen.store.remove("p1"),
            false => _ = seen.store.get_mut("p1").unwrap().remove(2),
        }
        let goes = ["l3", "w3"].map(|name| ledger.went_with_its_file(name, &seen));
        assert_eq!(goes, [shown && page_went && no_file; 2], "{form}");
    }
}

/// Assures that two orders of the looks end with and without a line only when
/// its undo came after a look in the one and before each look in the other.
#[test]
fn a_line_lives_in_one_order_only_after_a_look_between_its_deletion_and_the_undo() {
    for form in 0..4 {
        let [looked, unseen] = [1, 2].map(|bit| form & bit != 0);
        let (mut lives, _) = known();
        let mut gone = lives.clone();
        gone.store.get_mut("p1").unwrap().remove(2);
        lines_of(&mut gone, "a.outline").remove(2);
        let file = gone.files.get_mut("a.outline").unwrap();
        file.text = file.text.replace("w3", "");
        lives.undone_after_look.extend(looked.then(|| "w3".into()));
        gone.undone_unseen.extend(unseen.then(|| "w3".into()));
        let right = Ok(Same::But(judge::UNDONE_IN_ONE_ORDER));
        for (a, b) in [(&lives, &gone), (&gone, &lives)] {
            assert_eq!(judge::same_end(a, b) == right, looked && unseen, "{form}");
        }
    }
}

/// Assures that a word that a person typed over beside an undo may go, and that
/// its line and the new word may not.
#[test]
fn only_the_word_that_a_person_typed_over_goes_beside_an_undo() {
    for (goes, right) in [("w2", true), ("w9", false), ("the line", false)] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut typed = old.clone();
        typed.get_mut("p1").unwrap()[1].text = "w9".into();
        let mut without = old.clone();
        let line = without.get_mut("p1").unwrap().remove(1);
        ledger.did(Side::Outside, &old, &typed);
        ledger.did(Side::Holon, &old, &without);
        ledger.did(Side::Holon, &without, &old);
        ledger.undone_beside("p1", &[line], &old["p1"], &typed["p1"]);
        seen.store = match goes {
            "w2" => typed,
            "w9" => old,
            _ => without,
        };
        ledger.end_beside_an_undo(&seen.store);
        assert_eq!(lost_words(&seen, &ledger).is_empty(), right, "{goes}");
    }
}

/// A read after the start of the call that hangs is no take-in: the job that
/// waits for the call holds the file.
#[test]
fn a_line_that_came_to_a_hanging_file_is_not_known_there() {
    for came_later in [false, true] {
        let (mut seen, mut ledger) = known();
        seen.store.get_mut("p1").unwrap().remove(2);
        let text = &seen.known["a.outline"];
        let mut knew = text.clone();
        if came_later {
            knew.truncate(text.find("- w3").unwrap());
        }
        ledger.hung = vec![Some("a.outline".into())];
        ledger.hung_reads.insert("a.outline".into(), knew);
        let what = What::WriteWaits(Reason("Look hangs".into()));
        seen.notices = vec![notice(About::File(path("a.outline")), what)];
        let end = if came_later { vec![] } else { vec![5] };
        assert_eq!(rules(&seen, &ledger), end, "{came_later}");
    }
}

/// A line that lived in Holon, a page that lives, and a copy that is not told
/// are no reason.
#[test]
fn a_line_pasted_into_a_page_that_went_needs_the_told_copy() {
    for (deleted, page_went, told) in [
        (true, true, true),
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let (mut seen, mut ledger) = known();
        let start = seen.store.clone();
        if deleted {
            let mut without = start.clone();
            without.get_mut("p1").unwrap().retain(|l| l.id.as_deref() != Some("l3"));
            ledger.did(Side::Holon, &start, &without);
        }
        if page_went {
            seen.store.remove("p1");
            let token = ledger.tokens.get_mut("p1").unwrap();
            token.at.clear();
            token.gone_by = Some(Side::Holon);
        }
        ledger.tokens.get_mut("l3").unwrap().at = BTreeSet::from(["p1".to_string()]);
        let at = "a.kept-1.outline";
        let text = seen.known["a.outline"].clone();
        seen.kept.insert(at.into(), text);
        if told {
            let what = What::KeptCopy { at: path(at), lost: Vec::new() };
            seen.notices.push(notice(page("p1"), what));
        }
        assert_eq!(
            judge::pasted_into_a_page_that_went("l3", &seen, &ledger),
            deleted && page_went && told,
            "{deleted} {page_went} {told}"
        );
    }
}

/// OLDCOPY1987, rule (b): the text of the copy stands, and the later one of
/// Holon is in a kept copy that a notice names.
#[test]
fn an_older_word_comes_with_a_copy_only_beside_the_told_later_text() {
    for (copy, told, later) in [
        (true, true, true),
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let (mut seen, mut ledger) = known();
        let mut new = seen.store.clone();
        new.get_mut("p1").unwrap()[2].text = "w9".into();
        ledger.did(Side::Holon, &seen.store, &new);
        if copy {
            ledger.copies.insert("c.outline".into());
            ledger.only_the_copy_is_left("p1", "c.outline", None);
        }
        let text = if later { "w9" } else { "w3 w9" };
        let text = seen.files["a.outline"].text.replace("- w3", &format!("- {text}"));
        seen.kept.insert("a.kept-1.outline".into(), text);
        if told {
            let at = path("a.kept-1.outline");
            let lost = Vec::new();
            let what = What::KeptCopy { at, lost };
            seen.notices.push(notice(About::File(path("a.kept-1.outline")), what));
        }
        let end = rules(&seen, &ledger);
        let case = format!("{copy} {told} {later}: {end:?}");
        assert_eq!(!end.contains(&6), copy && told && later, "{case}");
        assert_eq!(end.is_empty(), copy && told && later, "{case}");
    }
}

/// UNDOBESIDETYPED1987: a word that the person replaced comes back with an older
/// file, and does not when only an undo of Holon had put it into the file.
#[test]
fn a_word_that_only_an_undo_put_into_a_file_stays_away_with_it() {
    for undone in [false, true] {
        let mut files = Files::new(false, &[0]);
        let older = files.disk.text("a.outline").unwrap().to_string();
        let old = files.files_view()["p1"].clone();
        files.edit("a.outline", Op::Replace, 0).unwrap();
        if undone {
            let now = files.files_view();
            // The undo in Holon wants the word again.
            files.ledger.tokens.get_mut("w1").unwrap().at.insert("p1".into());
            files.ledger.undone_unseen("p1", &old[..1], &old, &now);
        }
        files.lose_file("a.outline");
        files.bring_back("a.outline", &older).unwrap();
        assert_eq!(files.ledger.tokens["w1"].at.is_empty(), undone);
        assert_eq!(files.excused[UNDONE_IN_A_FILE_BACK], u64::from(undone));
    }
}

/// All forms: both notices stand only while the file is not on this disk and a
/// page without a file wants its path, each of them once.
#[test]
fn a_placeholder_has_two_notices_only_while_a_page_wants_its_path() {
    for bits in 0..16 {
        let [away, wanted, no_file, twice] = [1, 2, 4, 8].map(|bit| bits & bit != 0);
        let (mut seen, _) = known();
        if away {
            seen.placeholders.insert("a.outline".into());
        }
        let title = if wanted { "a" } else { "c" };
        seen.titles.insert("p3".into(), [title.into(), title.into()]);
        seen.store.insert("p3".into(), Vec::new());
        if !no_file {
            let mut own = seen.files["b.outline"].clone();
            own.page.as_mut().unwrap().0 = Some("p3".into());
            seen.files.insert("c.outline".into(), own);
        }
        let why = Reason("another file is at this path, and Holon cannot read it".into());
        let refused = || {
            let what = What::Refused(Cause::DiskRefuses(why.clone()));
            notice(About::File(path("a.outline")), what)
        };
        let not_here = notice(About::File(path("a.outline")), What::NotOnThisDisk);
        seen.notices = vec![not_here, refused()];
        seen.notices.extend(twice.then(refused));
        let both = judge::two_facts("a.outline", &seen);
        assert_eq!(both, bits == 7, "{away} {wanted} {no_file} {twice}");
    }
}

/// The path of a page below another one is taken only by a file in its folder.
#[test]
fn a_file_at_the_top_does_not_take_the_path_of_a_page_below_another_one() {
    for (at, above, taken) in [
        ("a/w1.outline", vec!["a"], true),
        ("w1.outline", vec!["a"], false),
        ("w1.outline", vec![], true),
        ("a/w1.outline", vec![], false),
    ] {
        let (mut seen, _) = known();
        let of_p2 = seen.files.remove("b.outline").unwrap();
        seen.files.insert(at.into(), of_p2);
        seen.titles.insert("p3".into(), ["w1".into(), "w1".into()]);
        let above = above.into_iter().map(String::from).collect();
        seen.titles_above.insert("p3".into(), above);
        let path = judge::taken_path("p3", &seen);
        assert_eq!(path.as_deref(), taken.then_some(at));
    }
}

/// All forms: a page is untold only while the file of another page stands over
/// its own, and a told file that nobody can read has another text now.
#[test]
fn a_replaced_page_is_untold_only_beside_an_unread_file_of_any_page() {
    for bits in 0..16 {
        let [taken, over, told, changed] = [1, 2, 4, 8].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = known();
        if taken {
            ledger.taken.insert("p2".into());
        }
        if over {
            let of_p1 = seen.files.remove("a.outline").unwrap();
            seen.files.insert("b.outline".into(), of_p1);
        }
        seen.titles.insert("p3".into(), ["c".into(), "c".into()]);
        seen.known.insert("c.outline".into(), "#+ID: p3\n#+TITLE: c\n".into());
        ledger.unreadable.insert("c.outline".into());
        if changed {
            seen.other_stamp.insert("c.outline".into());
        }
        seen.notices = Vec::from_iter(told.then(|| cannot_read("c.outline")));
        let waits = judge::replaced_page_waits_for_an_unread_file("p2", &seen, &ledger);
        assert_eq!(waits, bits == 15, "{taken} {over} {told} {changed}");
    }
}

/// All forms, not drawn ones: an empty page without a file is excused only when
/// its file went beside one that can be read later, and the person is told.
#[test]
fn an_empty_page_waits_only_beside_a_told_unread_file() {
    for bits in 0..8 {
        let [went, unread, told] = [1, 2, 4].map(|bit| bits & bit != 0);
        let mut files = Files::new(false, &[0]);
        files.empty_page("c").unwrap();
        let mut seen = files.seen();
        let empty = |(page, lines): (&String, &Vec<Line>)| lines.is_empty().then(|| page.clone());
        let page = seen.store.iter().find_map(empty).unwrap();
        if went {
            files.ledger.gone_beside_unreadable.insert(page);
        }
        if unread {
            files.ledger.unreadable.insert("b.outline".into());
            seen.placeholders.insert("b.outline".into());
        }
        seen.notices = Vec::from_iter(
            told.then(|| notice(About::File(path("b.outline")), What::NotOnThisDisk)),
        );
        let red = files.empty_pages_rest(&seen);
        let form = format!("{went} {unread} {told}: {red:?}");
        assert_eq!(red.is_empty(), went && unread && told, "{form}");
    }
}

/// All forms, not drawn ones: the last copy brings a line back without its hidden
/// value only when the user deleted it in Holon, and a notice names it.
#[test]
fn the_last_copy_brings_only_a_deleted_line_back_without_its_value() {
    for (deleted, told) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut files = Files::new(false, &[0]);
        let before = files.seen().store;
        files.copy_file("a.outline", "c.outline").unwrap();
        if deleted {
            files.holon_edit("p1", Op::Delete, 2).unwrap();
        }
        files.lose_file("a.outline");
        let mut seen = files.seen();
        seen.store = before;
        assert!(files.ledger.hidden.contains_key("l3"));
        seen.hidden = files.ledger.hidden.clone();
        seen.hidden.remove("l3");
        let life = notice(
            About::Line(EntityUri::block("l3")),
            What::Overruled(Overruled::Life),
        );
        seen.notices = Vec::from_iter(told.then_some(life));
        let mut excused = Excused::new();
        let red = judge(&seen, &files.ledger, &mut excused);
        let lost = red.iter().any(|(rule, why)| *rule == 5 && why.contains("value of l3"));
        assert_eq!(lost, !(deleted && told), "{deleted} {told}: {red:?}");
    }
}

/// All forms, not drawn ones: a line that a copy still shows comes back without its
/// hidden value only when the user deleted it in Holon, a person changed it in the
/// file, and a notice names the line.
#[test]
fn a_line_that_a_copy_shows_comes_back_without_its_value_only_with_a_notice() {
    for bits in 0..8 {
        let [deleted, edited, told] = [1, 2, 4].map(|bit| bits & bit != 0);
        let mut files = Files::new(false, &[0]);
        let before = files.seen().store;
        files.copy_file("a.outline", "c.outline").unwrap();
        if deleted {
            files.holon_edit("p1", Op::Delete, 2).unwrap();
        }
        if edited {
            files.edit("a.outline", Op::Append, 2).unwrap();
        }
        let mut seen = files.seen();
        seen.store = before;
        seen.hidden = files.ledger.hidden.clone();
        seen.hidden.remove("l3").expect("l3 has a hidden value");
        let life = notice(
            About::Line(EntityUri::block("l3")),
            What::Overruled(Overruled::Life),
        );
        seen.notices = Vec::from_iter(told.then_some(life));
        let red = judge(&seen, &files.ledger, &mut Excused::new());
        let lost = red
            .iter()
            .any(|(rule, why)| *rule == 5 && why.contains("value of l3"));
        assert_eq!(
            lost,
            !(deleted && edited && told),
            "{deleted} {edited} {told}: {red:?}"
        );
    }
}

/// All forms, not drawn ones: a word that the file took may stand only in the
/// whole text of Holon, without a merge and beside a told copy of the other text.
#[test]
fn a_word_that_the_file_took_stands_only_beside_a_told_copy_without_a_merge() {
    for bits in 0..32 {
        let [no_merge, stands, told, has, in_a_new_file] =
            [1, 2, 4, 8, 16].map(|bit| bits & bit != 0);
        let (mut seen, mut ledger) = sound();
        ledger.no_merge = no_merge;
        let old = seen.store.clone();
        let mut files = old.clone();
        if in_a_new_file {
            let mut cut = old.clone();
            let lines = cut.get_mut("p1").unwrap();
            let line = lines.remove(0);
            lines[0].depth = 0;
            ledger.did(Side::Outside, &old, &cut);
            files = cut.clone();
            files.insert(new_key("c.outline"), vec![line]);
            ledger.did(Side::Outside, &cut, &files);
        }
        let mut typed = files.clone();
        let mut lines = typed.values_mut().flatten();
        let line = lines.find(|l| l.id.as_deref() == Some("l1"));
        line.expect("the line in a file").text = "w8".into();
        ledger.did(Side::Outside, &files, &typed);
        let mut new = old.clone();
        new.get_mut("p1").unwrap()[0].text = "w1 w7".into();
        ledger.did(Side::Holon, &old, &new);
        ledger.at_rest();
        both_sides(&mut seen, 0, if stands { "w1 w7" } else { "w1" });
        let at = path("a.kept-1.outline");
        let word = if has { "w8" } else { "w7" };
        let text = format!("#+ID: p1\n#+TITLE: a\n- {word} <<l1>>\n");
        seen.kept.insert(at.as_str().into(), text);
        let lost = Vec::new();
        let kept = notice(About::File(at.clone()), What::KeptCopy { at, lost });
        seen.notices = Vec::from_iter(told.then_some(kept));
        let red = rules(&seen, &ledger).contains(&6);
        assert_eq!(red, bits & 15 != 15, "{no_merge} {stands} {told} {has} {in_a_new_file}");
    }
}

/// All forms, not drawn ones: a page without its file waits for a read that hangs
/// only when Holon had the page at that moment, and the person is told.
#[test]
fn a_page_waits_for_a_hanging_read_only_while_its_deletion_is_open_and_told() {
    for (hangs, decided, told) in [
        (true, false, true),
        (true, false, false),
        (true, true, true),
        (false, false, true),
    ] {
        let mut files = Files::new(false, &[0]);
        files.start();
        let before = files.rest().expect("the two sides meet");
        files.step(Step::DeleteFile("a.outline"));
        if decided {
            files.pass(REST);
            assert!(!files.store_view().contains_key("p1"));
            files.step(Step::Edit("b.outline", Op::Append, 0));
        }
        if hangs {
            files.step(Step::Hang);
        }
        files.pass(REST);
        files.ledger.at_rest();
        let mut seen = files.seen();
        assert_eq!(seen.store.contains_key("p1"), hangs && !decided);
        seen.store.insert("p1".into(), before.store["p1"].clone());
        seen.titles.insert("p1".into(), before.titles["p1"].clone());
        if !told {
            seen.notices.clear();
        }
        let red = rules(&seen, &files.ledger);
        let waits = hangs && !decided && told;
        assert_eq!(red.contains(&2) || red.contains(&6), !waits, "{hangs} {decided} {told}: {red:?}");
    }
}

/// The notice about a path that no disk takes counts only while a title makes
/// that path, for the page of its last part, and only one time.
#[test]
fn a_page_without_a_file_has_a_long_title_and_one_notice_that_is_not_stale() {
    let long = names::TOO_LONG;
    let below = format!("{long}/w3.outline");
    let own = format!("{long}.outline");
    for (above, title, at, notices, right) in [
        (long, "w3", &below, 1, true),
        ("a", long, &own, 1, true),
        (long, "w3", &below, 0, false),
        (long, "w3", &below, 2, false),
        ("a", "w3", &below, 1, false),
        ("a", "w3", &own, 1, false),
        (long, "w4", &below, 1, false),
    ] {
        let (mut seen, ledger) = known();
        seen.store.insert("p3".into(), Vec::new());
        for (page, title) in [("p1", above), ("p3", title)] {
            seen.titles.insert(page.into(), [title.into(), title.into()]);
        }
        let refused = What::Refused(Cause::DiskRefuses(Reason("the name is too long".into())));
        seen.notices = vec![notice(About::File(path(at)), refused); notices];
        let told = judge::told_below_a_long_name("p3", &seen, &ledger);
        assert_eq!(told, right, "{above} {title} {at} {notices}");
    }
    // The page with the long title is deleted, and p3 still stands below it.
    for (above, right) in [(long, true), ("a", false)] {
        let (mut seen, ledger) = known();
        seen.store.insert("p3".into(), Vec::new());
        seen.titles.insert("p3".into(), ["w3".into(), "w3".into()]);
        seen.titles_above.insert("p3".into(), vec![above.into()]);
        let refused = What::Refused(Cause::DiskRefuses(Reason("the name is too long".into())));
        seen.notices = vec![notice(About::File(path(&below)), refused)];
        assert_eq!(judge::told_below_a_long_name("p3", &seen, &ledger), right, "{above}");
    }
}

/// Assures that a value may be gone without the note of its page only while
/// the take-in of that page hangs and a notice names its file.
#[test]
fn the_note_of_a_page_that_comes_back_waits_only_for_a_told_hang() {
    for form in 0..8 {
        let [hangs, told, of_page] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let mut without = seen.store.clone();
        without.remove("p1");
        ledger.did(Side::Holon, &seen.store, &without);
        ledger.did(Side::Outside, &without, &seen.store);
        ledger.store_has_again(|| (seen.store.clone(), BTreeMap::new()));
        seen.hidden.remove("l3").unwrap();
        let file = if of_page { "a.outline" } else { "b.outline" };
        if hangs {
            ledger.hung_jobs.insert(file.into());
        }
        if told {
            let what = What::WriteWaits(Reason("TakeIn hangs".into()));
            seen.notices = vec![notice(About::File(path(file)), what)];
        }
        let moved = judge::moved_after_its_page_came_back("l3", &seen, &ledger);
        assert_eq!(moved, form == 7, "{form}");
    }
}

/// Assures that a line of the last sync can be missing in its page beside a
/// told hang only when Holon deleted it and the store never had it since.
#[test]
fn a_line_that_came_again_waits_for_a_hang_until_the_store_had_it() {
    for form in 0..16 {
        let [deleted, had, hangs, rested] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let with = seen.store.clone();
        let mut without = with.clone();
        without.get_mut("p1").unwrap().pop();
        if deleted {
            ledger.did(Side::Holon, &with, &without);
            ledger.did(Side::Outside, &without, &with);
        }
        if had {
            ledger.store_has_again(|| (with.clone(), BTreeMap::new()));
        }
        if rested {
            ledger.accept(if had { &with } else { &without });
        }
        if hangs {
            ledger.hung_jobs.insert("a.outline".into());
        }
        let what = What::WriteWaits(Reason("TakeIn hangs".into()));
        seen.notices = vec![notice(About::File(path("a.outline")), what)];
        seen.store = without;
        let text = seen.files["a.outline"].text.clone();
        seen.known_of_page.insert("p1".into(), text);
        let stands = judge::stands_in_a_hanging_file("l3", &seen, &ledger);
        assert_eq!(stands, deleted && !had && hangs, "{form}");
    }
}

/// Assures that the word of a copied line can stand two times only when Holon
/// deleted its page and the person changed the file of that page.
#[test]
fn a_copied_line_stands_beside_its_original_only_when_its_page_comes_back() {
    for form in 0..8 {
        let [copied, deleted, edited] = [1, 2, 4].map(|bit| form & bit != 0);
        let (seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut without = old.clone();
        let lines = without.remove("p1").unwrap();
        if deleted {
            ledger.did(Side::Holon, &old, &without);
        }
        if edited {
            let mut more = old.clone();
            more.get_mut("p1").unwrap().push(Line {
                id: None,
                depth: 0,
                text: "w9".into(),
            });
            ledger.did(Side::Outside, &old, &more);
        }
        if copied {
            ledger.second_made(&lines[2..]);
            ledger.copied_out_of("p1", &lines[2..]);
        }
        let two = copied && deleted && edited;
        assert_eq!(ledger.times("w3"), 1 + usize::from(two), "{form}");
    }
}

/// PLACEOFBACKPAGE1987: only a page that did not live loses its place.
#[test]
fn a_page_that_is_made_again_stands_at_the_top() {
    let other = EntityUri::block("p2");
    for (was, is, right) in [
        (false, Some(&root()), true),
        (true, Some(&root()), false),
        (false, Some(&other), false),
        (false, None, false),
    ] {
        let went = judge::made_again_without_its_place(was, is);
        assert_eq!(went, right, "{was} {is:?}");
    }
}

/// PLACEOFBACKPAGE1987: only a page that went and is back loses the page that
/// was below it, and only when that page lives at another place.
#[test]
fn a_page_loses_the_page_below_it_only_when_it_went_and_is_back() {
    let [top, above] = [root(), EntityUri::block("p1")];
    for lived in [[false, true], [true, true], [true, false], [false, false]] {
        for (is, elsewhere) in [(Some(&top), true), (Some(&above), false), (None, false)] {
            let lost = judge::is_back_without_the_page_below(lived, &above, is);
            let right = lived == [false, true] && elsewhere;
            assert_eq!(lost, right, "{lived:?} {is:?}");
        }
    }
}

/// The old file of a line takes only the names off that no other page has.
#[test]
fn an_old_file_that_nobody_read_takes_only_its_own_names_off() {
    for beside in [false, true] {
        let (seen, mut ledger) = known();
        let lines = seen.store["p1"].clone();
        let of_p1 = |ledger: &Ledger| {
            let alone = |t: &&super::ledger::Token| t.at.iter().eq(["p1"]);
            ledger.tokens.values().filter(alone).count() as u64
        };
        if beside {
            ledger.tokens.get_mut("w1").unwrap().at.insert("p2".into());
        }
        let own = of_p1(&ledger);
        assert!(own > 0);
        assert_eq!(ledger.came_and_went_unread("p1", &lines), own);
        assert_eq!(ledger.tokens["w1"].at.is_empty(), !beside);
        assert_eq!(of_p1(&ledger), 0);
    }
}

/// A place goes with a crash only when the store that is left has another one.
#[test]
fn a_place_goes_only_with_the_store_that_had_it() {
    let [top, other] = [root(), EntityUri::block("p1")];
    for (was, is, right) in [
        (Some(&other), Some(&top), true),
        (Some(&other), None, true),
        (Some(&other), Some(&other), false),
        (None, Some(&top), false),
    ] {
        let went = judge::place_went_with_the_store(was, is);
        assert_eq!(went, right, "{was:?} {is:?}");
    }
}

/// OLDTITLEGOES1987: the last act on the title decides, and the line has the
/// name of the file.
#[test]
fn an_old_title_goes_only_with_a_rename_and_no_later_word() {
    #[derive(Debug, PartialEq, Clone, Copy)]
    enum Typed {
        Never,
        BeforeTheLine,
        InTheLine,
    }
    for (renamed_first, typed, text, right) in [
        (true, Typed::Never, "d", true),
        (false, Typed::Never, "d", true),
        (false, Typed::InTheLine, "d", false),
        (false, Typed::Never, "e", false),
        (true, Typed::BeforeTheLine, "d", false),
        (true, Typed::InTheLine, "d", false),
        (true, Typed::Never, "e", false),
    ] {
        let (mut seen, mut ledger) = known();
        let line = |text: &str| Line {
            id: Some("l90".into()),
            depth: 0,
            text: text.into(),
        };
        let mut made = seen.store.clone();
        made.get_mut("p1").unwrap().push(line("w90"));
        if renamed_first {
            ledger.named("l90", Side::Outside, "d");
        }
        if typed == Typed::BeforeTheLine {
            ledger.named("l90", Side::Holon, "w90");
        }
        ledger.did(Side::Holon, &seen.store, &made);
        ledger.becomes_a_line("l90", "w90");
        if !renamed_first {
            ledger.named("l90", Side::Outside, "d");
        }
        if typed == Typed::InTheLine {
            ledger.named("l90", Side::Holon, "w90");
        }
        seen.store.get_mut("p1").unwrap().push(line(text));
        let case = format!("{renamed_first} {typed:?} {text}");
        assert_eq!(ledger.old_titles_go(&seen.store), u64::from(right), "{case}");
        let broken = judge(&seen, &ledger, &mut Excused::new());
        let lost = (broken.iter()).any(|(rule, why)| *rule == 1 && why.contains("w90"));
        assert_eq!(lost, !right, "{case}: {broken:?}");
    }
}

/// #2082: an old window carries a line. A word goes without a red only when Holon
/// typed it, it stood in this line of the file at the paste, and the last sync
/// lacks it.
#[test]
fn a_word_goes_with_a_paste_of_an_old_window_only_after_the_exchange() {
    #[derive(Debug, PartialEq, Clone, Copy)]
    enum Form {
        Landed,
        PastedBeforeTheExchange,
        InAnotherLine,
        InTheLastSync,
        OfAPerson,
        TheWindowHadIt,
    }
    use Form::*;
    for form in [
        Landed,
        PastedBeforeTheExchange,
        InAnotherLine,
        InTheLastSync,
        OfAPerson,
        TheWindowHadIt,
    ] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut new = old.clone();
        new.get_mut("p1").unwrap()[2].text.push_str(" w90");
        let side = [Side::Holon, Side::Outside][usize::from(form == OfAPerson)];
        ledger.did(side, &old, &new);
        let mut cut = new.clone();
        let line = cut.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Outside, &new, &cut);
        let pasted = match form {
            TheWindowHadIt => line.clone(),
            _ => old["p1"][2].clone(),
        };
        let mut there = cut.clone();
        there.get_mut("p2").unwrap().push(pasted);
        ledger.did(Side::Outside, &cut, &there);
        let mut other = old["p1"].clone();
        other[0].text.push_str(" w90");
        let at_paste = match form {
            PastedBeforeTheExchange => &old["p1"],
            InAnotherLine => &other,
            _ => &new["p1"],
        };
        let synced = [&old, &new][usize::from(form == InTheLastSync)];
        let went = ledger.moved_with_old_texts(&[line], &there, at_paste, &synced["p1"]);
        assert_eq!(went[2], u64::from(form == Landed), "{form:?}");
        let mut end = there.clone();
        end.get_mut("p2").unwrap().last_mut().unwrap().text = "w3".into();
        seen.store = end;
        let lost = lost_words(&seen, &ledger).contains("w90");
        assert_eq!(lost, form != Landed, "{form:?}");
    }
}

/// A word that an old window did not have may stand in the line that it carried,
/// and not in another line, and not when a person took it out.
#[test]
fn a_landed_word_stands_without_a_notice_only_in_the_line_that_an_old_window_carried() {
    for (what, at, right) in [
        ("carried", 1, true),
        ("in another line", 0, false),
        ("a person took it out", 1, false),
    ] {
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut new = old.clone();
        new.get_mut("p1").unwrap()[2].text.push_str(" w90");
        ledger.did(Side::Holon, &old, &new);
        let mut cut = new.clone();
        let line = cut.get_mut("p1").unwrap().remove(2);
        let mut there = cut.clone();
        if what == "a person took it out" {
            ledger.did(Side::Outside, &new, &old);
            ledger.did(Side::Outside, &old, &cut);
        } else {
            ledger.did(Side::Outside, &new, &cut);
        }
        there.get_mut("p2").unwrap().push(old["p1"][2].clone());
        ledger.did(Side::Outside, &cut, &there);
        if what != "a person took it out" {
            ledger.moved_with_old_texts(&[line], &there, &new["p1"], &old["p1"]);
        }
        let lines = there.get_mut("p2").unwrap();
        let last = lines.len() - 1;
        lines[last * at].text.push_str(" w90");
        seen.store = there;
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let back = (broken.iter()).any(|(rule, why)| *rule == 6 && why.starts_with("w90 "));
        assert_eq!(back, !right, "{what}: {broken:?}");
        assert_eq!(excused.contains_key(judge::LANDED_STANDS), right, "{what}");
    }
}

/// Two orders may differ by the paste of a line that Holon emptied only with the
/// notice, the whole text, the fact and the empty line in both. All are inputs.
#[test]
fn an_emptied_line_has_its_paste_beside_it_in_one_order_only_with_its_facts() {
    for form in 0..16 {
        let [told, whole, fact, empty] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let (mut alone, _) = known();
        both_sides(&mut alone, 0, "");
        let mut beside = alone.clone();
        beside.store.get_mut("p2").unwrap().push(Line {
            id: Some("own".into()),
            depth: 0,
            text: if whole { "w1 w7" } else { "w1 w7 w9" }.into(),
        });
        if !empty {
            both_sides(&mut alone, 0, "w8");
        }
        beside.notices = Vec::from_iter(told.then(|| notice(line("l1"), What::PutBack)));
        if fact {
            alone.went_empty.insert("l1".into(), "w1 w7".into());
        }
        let excused = Ok(Same::But(judge::EMPTIED_IN_ONE_ORDER));
        for (a, b) in [(&alone, &beside), (&beside, &alone)] {
            assert_eq!(judge::same_end(a, b) == excused, form == 15, "{form}");
        }
    }
}

/// A word that two files show goes with an edit in one of them only when Holon moved
/// its line, no person copied it, and the edit takes this word away.
#[test]
fn a_word_typed_over_goes_from_both_files_only_when_holon_moved_its_line() {
    for bits in 0..8 {
        let [moved, copied, keeps] = [1, 2, 4].map(|bit| bits & bit != 0);
        let (_, mut ledger) = sound();
        let mut old = View::from([("p1".to_string(), Vec::new()), ("p2".into(), Vec::new())]);
        let line = Line {
            id: Some("l90".into()),
            depth: 0,
            text: "w90".into(),
        };
        let nothing = old.clone();
        old.get_mut("p1").unwrap().push(line.clone());
        ledger.did(Side::Holon, &nothing, &old);
        ledger.accept(&old);
        let mut new = nothing.clone();
        new.get_mut("p2").unwrap().push(line.clone());
        if moved {
            ledger.did(Side::Holon, &old, &new);
        }
        if copied {
            ledger.second_made(&[line.clone()]);
        }
        let now = if keeps { "w90 w91" } else { "w91" };
        let went = ledger.edited_beside_its_new_place(&line, now);
        let right = moved && !copied && !keeps;
        assert_eq!(went, u64::from(right), "{moved} {copied} {keeps}");
        assert_eq!(ledger.tokens["w90"].at.is_empty(), right);
    }
}

/// Assures that the old file of a page that became a line stays only while the
/// page of the line has no file, a notice tells it, and the store has each word.
#[test]
fn the_old_file_of_a_new_line_waits_only_for_a_told_page() {
    for (told, typed) in [(true, false), (false, false), (true, true)] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut now = old.clone();
        let below = now.remove("p1").unwrap();
        let on = now.get_mut("p2").unwrap();
        on.push(Line { id: Some("p1".into()), depth: 0, text: "a".into() });
        on.extend(below.into_iter().map(|line| Line { depth: line.depth + 1, ..line }));
        ledger.did(Side::Holon, &old, &now);
        ledger.at_rest();
        seen.store = now;
        seen.files.remove("b.outline");
        seen.known.remove("b.outline");
        if told {
            seen.notices.push(Notice {
                about: page("p2"),
                what: What::NoFile(gone_with_news()),
                question: None,
            });
        }
        if typed {
            seen.files.get_mut("a.outline").unwrap().text += "- w99\n";
        }
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let stays = broken.iter().any(|(_, why)| why.contains("a.outline shows p1, which"));
        let excused = excused.contains_key(judge::NEW_HOME_WAITS);
        assert_eq!((stays, excused), (!told || typed, told && !typed), "{broken:?}");
    }
}

/// Assures the opposite sides of two excuses for a word that is back: a late
/// write only for the names that it brought and that nobody deleted again, a
/// told copy only for the title of a page that Holon made of the same line.
#[test]
fn a_word_that_is_back_is_excused_only_by_its_own_facts() {
    for form in 0..32 {
        let [late, again, linked, copy, told] = [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = sound();
        let old = seen.store.clone();
        let mut new = old.clone();
        new.get_mut("p1").unwrap()[2].text.push_str(" w90");
        ledger.did(Side::Holon, &old, &new);
        ledger.did(Side::Outside, &new, &old);
        if late {
            ledger.late_write_back.insert("w90".into());
        }
        if again {
            ledger.did(Side::Outside, &new, &old);
        }
        let line = new["p1"][2].clone();
        if linked {
            new.get_mut("p1").unwrap()[2].text = format!("[[block:p9][{}]]", line.text);
        }
        seen.store = new;
        let id = line.id.unwrap();
        let without = if copy { "w3" } else { "w3 w90" };
        let text = format!("#+ID: p1\n#+TITLE: a\n- {without} <<{id}>>\n");
        seen.kept.insert("a.kept-1.outline".into(), text);
        if told {
            let at = path("a.kept-1.outline");
            seen.notices.push(notice(About::File(at.clone()), What::KeptCopy { at, lost: vec![] }));
        }
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let back = (broken.iter()).any(|(rule, why)| *rule == 6 && why.starts_with("w90 "));
        let by_late = late && !again;
        let by_copy = !by_late && linked && copy && told;
        assert_eq!(excused.contains_key(judge::LATE_WRITE_BACK), by_late, "{form}: {broken:?}");
        assert_eq!(excused.contains_key(judge::TITLE_BESIDE_A_COPY), by_copy, "{form}");
        assert_eq!(back, !(by_late || by_copy), "{form}: {broken:?}");
    }
}

/// Assures FILEGONENONOTICE1987 for a line that Holon made a page: with the
/// whole old file no notice is owed and one is right. Two, a page that is gone,
/// or no notice when the person deleted only the line, is red.
#[test]
fn a_line_that_became_a_page_owes_no_notice_only_when_its_whole_old_file_goes() {
    for (whole, told, lives, right) in [
        (true, 0, true, true),
        (true, 1, true, true),
        (true, 2, true, false),
        (true, 0, false, false),
        (false, 0, true, false),
    ] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut now = old.clone();
        now.get_mut("p1").unwrap().retain(|l| l.id.as_deref() != Some("l3"));
        now.insert("l3".into(), Vec::new());
        ledger.did(Side::Holon, &old, &now);
        let mut files = old.clone();
        if whole {
            files.remove("p1");
            now.remove("p1");
            seen.files.remove("a.outline");
        } else {
            files.insert("p1".into(), now["p1"].clone());
        }
        ledger.did(Side::Outside, &old, &files);
        ledger.at_rest();
        let title = seen.titles["p1"].clone();
        if lives {
            seen.titles.insert("l3".into(), title);
        } else {
            now.remove("l3");
        }
        seen.store = now;
        seen.notices.extend((0..told).map(|_| notice(line("l3"), What::PutBack)));
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let red = (broken.iter()).any(|(rule, why)| [1, 6, 7].contains(rule) && why.contains("l3"));
        assert_eq!(red, !right, "{whole} {told} {lives}: {broken:?}");
        let counted = excused.contains_key(judge::MOVED_OFF_A_DELETED_FILE);
        assert_eq!(counted, right && told == 0, "{whole} {told} {lives}: {excused:?}");
    }
}

/// TAKENINTHENOLDER1987: a word that Holon had only read goes with the text of an
/// old window only when the store had it as a look read this text.
#[test]
fn a_word_that_was_read_goes_for_an_older_text_only_from_the_store() {
    let (seen, _) = sound();
    let old = seen.store.clone();
    let mut new = old.clone();
    new.get_mut("p1").unwrap()[2].text.push_str(" w90");
    let mut elsewhere = old.clone();
    elsewhere.get_mut("p2").unwrap()[0].text.push_str(" w90");
    // Each look: the text that it read and the store at this time.
    for (what, looks, count) in [
        ("it stood in the store", vec![(&old, &new)], Some(0)),
        ("a look had read the older text before too", vec![(&old, &old), (&old, &new)], Some(1)),
        ("it never reached the store", vec![(&old, &old)], None),
        ("no look read the older text", vec![], None),
        ("another page has it", vec![(&old, &elsewhere)], None),
        ("the file had it again", vec![(&new, &new), (&old, &old)], None),
    ] {
        let (_, mut ledger) = sound();
        ledger.did(Side::Outside, &old, &new);
        ledger.holon_looked("p1", Some(new["p1"].clone()));
        let mut before = new.clone();
        let file = before.get_mut("p1").unwrap();
        let met = ledger.before_the_window("p1", file, &old["p1"], &old["p1"], &old["p1"]);
        assert_eq!(met, [false, false, true, false], "{what}");
        ledger.did(Side::Outside, &before, &old);
        for (text, store) in looks {
            ledger.file_text_was_read("p1", &text["p1"], store);
        }
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let lost = broken.iter().any(|(rule, why)| *rule == 1 && why.starts_with("w90 is lost"));
        assert_eq!(lost, count.is_none(), "{what}: {broken:?}");
        for (n, why) in judge::TAKEN_IN_THEN_OLDER.iter().enumerate() {
            assert_eq!(excused.contains_key(why), count == Some(n), "{what}: {why}");
        }
    }
}

/// READISKEPT1987 over a change of the git branch: only the lines that Holon read
/// in the old file of a line stand below this line, each with its text.
#[test]
fn a_page_has_only_the_lines_of_another_branch_that_holon_read() {
    let (seen, _) = sound();
    let left = seen.store["p1"].clone();
    let below = |line: &Line| Line { depth: line.depth + 2, ..line.clone() };
    let read: Vec<Line> = seen.store["p2"][..2].to_vec();
    let more: Vec<Line> = read.iter().map(below).collect();
    let with = |at: usize, more: &[Line]| [&left[..at], more, &left[at..]].concat();
    let mut typed = more.clone();
    typed[0].text.push_str(" w90");
    for (what, was_read, is, right) in [
        ("both were read", true, with(2, &more), true),
        ("no look read them", false, with(2, &more), false),
        ("one has another word", true, with(2, &typed), false),
        ("they stand below another line", true, with(3, &more), false),
        ("a line of the person is away", true, with(2, &more)[1..].to_vec(), false),
        ("nothing more", true, left.clone(), false),
    ] {
        let (_, mut ledger) = sound();
        if was_read {
            ledger.read_in_a_branch.insert("l2".into(), read.clone());
        }
        assert_eq!(judge::has_lines_of_a_branch(&left, &is, &ledger), right, "{what}");
    }
    let (mut seen, mut ledger) = sound();
    ledger.read_in_a_branch.insert("l2".into(), read.clone());
    seen.store.insert("p1".into(), with(2, &more));
    assert!(rules(&seen, &ledger).contains(&3), "the store alone has them");
}

/// Assures that a line which a person deletes in its old file, while the page that
/// Holon made of it has its own file, may have one notice or none. Two, a page or
/// a text that is gone, or no notice when the page had no file yet, is red.
#[test]
fn a_page_with_its_own_file_owes_no_notice_for_its_line_in_the_old_file() {
    for (own_file, told, page_lives, text_lives, right) in [
        (true, 0, true, true, true),
        (true, 1, true, true, true),
        (true, 2, true, true, false),
        (true, 0, false, false, false),
        (true, 0, true, false, false),
        (false, 0, true, true, false),
    ] {
        let form = (own_file, told, page_lives, text_lives);
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut now = old.clone();
        // l2 stands below l1.
        now.get_mut("p1").unwrap().retain(|l| l.id.as_deref() == Some("l3"));
        let below = Line { depth: 0, ..old["p1"][1].clone() };
        now.insert("l1".into(), vec![below]);
        ledger.did(Side::Holon, &old, &now);
        let mut files = old.clone();
        if own_file {
            files.insert("l1".into(), now["l1"].clone());
        }
        let mut deleted = files.clone();
        deleted.insert("p1".into(), now["p1"].clone());
        ledger.did(Side::Outside, &files, &deleted);
        ledger.at_rest();
        if page_lives {
            seen.titles.insert("l1".into(), seen.titles["p1"].clone());
        } else {
            now.remove("l1");
        }
        if !text_lives && page_lives {
            now.insert("l1".into(), Vec::new());
        }
        seen.store = now;
        seen.notices.extend((0..told).map(|_| notice(line("l1"), What::PutBack)));
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let of_it = |why: &str| ["l1", "l2", "w2"].iter().any(|name| why.contains(name));
        let red = (broken.iter()).any(|(rule, why)| [1, 5, 6, 7].contains(rule) && of_it(why));
        assert_eq!(red, !right, "{form:?}: {broken:?}");
        for (count, why) in [
            (0, judge::PAGE_DELETED_IN_THE_OLD_FILE),
            (1, judge::PAGE_DELETED_THERE_AND_TOLD),
        ] {
            assert_eq!(excused.contains_key(why), own_file && told == count, "{form:?}");
        }
    }
}

/// Assures that the old title of a page that became a line has a reason only when
/// a copy with another name was its last file, and the line has another text now.
#[test]
fn the_old_title_of_a_line_has_a_reason_only_after_its_last_copy_named_it() {
    for (copy, text, told, right) in [
        (true, "d", "c", true),
        (true, "c", "c", false),
        (true, "d", "x", false),
        (false, "d", "c", false),
    ] {
        let (mut seen, mut ledger) = known();
        let mut of_page = seen.store["p2"][0].clone();
        (of_page.id, of_page.text) = (Some("p9".into()), text.into());
        seen.store.get_mut("p2").unwrap().push(of_page);
        if copy {
            ledger.named_by_a_copy.insert("p9".into(), ["c".to_string()].into());
        }
        let old_title = notice(line("p9"), What::OldTitle(told.into()));
        let reason = judge::has_a_reason(&old_title, &seen, &ledger);
        assert_eq!(reason, right, "{copy} {text} {told}");
    }
}

/// Assures that a path is no copy any more after Holon moved a page there, and
/// that a copy which Holon moves stays one.
#[test]
fn a_path_stays_a_copy_until_holon_moves_a_page_there() {
    for (from_a_copy, was_a_copy) in [(false, true), (true, true), (false, false)] {
        let (_, mut ledger) = known();
        if from_a_copy {
            ledger.copies.insert("b.outline".into());
        }
        if was_a_copy {
            ledger.copies.insert("c.outline".into());
        }
        let ends = ledger.holon_moved("b.outline", "c.outline");
        assert_eq!(ends, was_a_copy && !from_a_copy);
        assert_eq!(ledger.copies.contains("c.outline"), was_a_copy && from_a_copy);
    }
}

/// Assures that a notice PutBack beside one text is needless after a paste, also
/// beside another file that is back, and not when the file of its page is back.
#[test]
fn a_line_that_is_back_with_its_file_was_not_pasted() {
    for (back, right) in [(None, false), (Some("p2"), false), (Some("p1"), true)] {
        let (mut seen, mut ledger) = known();
        let old = seen.store.clone();
        let mut typed = old.clone();
        typed.get_mut("p1").unwrap()[2].text = "w3 w70".into();
        ledger.did(Side::Holon, &old, &typed);
        let mut cut = old.clone();
        let line_3 = cut.get_mut("p1").unwrap().remove(2);
        ledger.did(Side::Outside, &old, &cut);
        let mut there = cut.clone();
        there.get_mut("p1").unwrap().insert(0, line_3);
        ledger.did(Side::Outside, &cut, &there);
        ledger.files_that_came.extend(back.map(String::from));
        seen.store = typed;
        seen.notices.push(notice(line("l3"), What::PutBack));
        assert!(ledger.one_text_stands("l3"));
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        let needless = (broken.iter()).any(|(rule, why)| *rule == 7 && why.contains("one text"));
        assert_eq!(needless, !right, "{back:?}: {broken:?}");
        assert_eq!(excused.contains_key(judge::BACK_WITH_ITS_FILE), right);
    }
}

/// HANGOFPAGE1987: a page whose file has another path now waits for the job that
/// hangs at the old one, and a new page below it too: only with the notice, the
/// path and the hang.
// Not drawn: all states of the facts are inputs.
#[test]
fn a_page_waits_for_a_hang_at_a_path_that_it_had_only_with_its_facts() {
    for form in 0..8 {
        let [told, had, hangs] = [1, 2, 4].map(|bit| form & bit != 0);
        let (mut seen, mut ledger) = known();
        let was = if had { "f/d.outline" } else { "f/e.outline" };
        seen.paths_of.insert("p1".into(), BTreeSet::from(["a.outline".into(), was.into()]));
        if hangs {
            ledger.hung_reads.insert("f/d.outline".into(), String::new());
            ledger.hung.push(Some("f/d.outline".into()));
        }
        if told {
            let what = What::WriteWaits(Reason("WriteOut hangs".into()));
            seen.notices.push(notice(About::File(path("f/d.outline")), what));
        }
        seen.page_above.insert("n1".into(), "p1".into());
        let right = form == 7;
        assert_eq!(judge::waits_for_a_hang_of_its_path("p1", &seen, &ledger), right, "{form}");
        assert!(!judge::waits_for_a_hang_of_its_path("p2", &seen, &ledger), "{form}");
        assert_eq!(judge::waits_below_a_hang("n1", &seen, &ledger), right, "{form}");
        // It had a file before, or stands below no such page.
        seen.first_at.insert("n1".into(), "a/n.outline".into());
        assert!(!judge::waits_below_a_hang("n1", &seen, &ledger), "{form}");
        assert!(!judge::waits_below_a_hang("n2", &seen, &ledger), "{form}");
        seen.store.get_mut("p1").unwrap()[0].depth = 1;
        seen.files.get_mut("a.outline").unwrap().title = Some("b".into());
        let mut excused = Excused::new();
        let broken = judge(&seen, &ledger, &mut excused);
        for rule in [3, NAME] {
            assert_eq!(broken.iter().any(|(of, _)| *of == rule), !right, "{form} {rule}");
        }
        assert_eq!(excused.contains_key(judge::HANG_OF_ITS_PATH), right, "{form}");
    }
}
