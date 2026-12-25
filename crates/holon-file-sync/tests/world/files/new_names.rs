//! SAVEDAS2387: a person saves a page under a new name with a new text, and
//! saves the new file again, with a newer text or with the one from before.

use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Red;
use super::check::Stats;
use super::judge::TAKEN_IN_THEN_OLDER;
use super::*;

const A: &str = "a.outline";
const C: &str = "c.outline";
const TYPED_WORD_IN_A_COPY: &str =
    "a word typed in Holon is in a told copy, because both files of its page stood";

/// What comes between the two saves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Between {
    Nothing,
    Rest,
    Stop,
    StopOldRecords,
    TypedInAnotherLine,
}

const BETWEEN: [Between; 5] = [
    Between::Nothing,
    Between::Rest,
    Between::Stop,
    Between::StopOldRecords,
    Between::TypedInAnotherLine,
];

/// The first save puts w7 for w1. A read, a change of the store or its end can
/// be open after `go` calls.
fn steps(gap: NameGap, between: Between, words: Again, go: usize) -> Vec<Step> {
    let first = SaveAs {
        from: A,
        to: C,
        op: Op::Replace,
        at: 0,
        between: gap,
    };
    let again = |go| SaveAgain { words, go };
    match between {
        Between::Nothing => vec![first, again(go)],
        Between::Rest => vec![first, Rest, again(go)],
        Between::Stop => vec![first, Go(go), Crash(0), again(0)],
        Between::StopOldRecords => vec![first, Go(go), CrashOldRecords(1), again(0)],
        Between::TypedInAnotherLine => {
            vec![first, Go(go), Holon("p1", Op::Append, 1), again(0)]
        }
    }
}

/// Page p1 has the last words of the person in the store and in its only file.
fn stands(seen: &Seen, gap: NameGap, between: Between, words: Again) -> bool {
    let typed = between == Between::TypedInAnotherLine;
    let first = match (words, typed) {
        (Again::FromBefore, _) => "w1",
        (Again::Newer, false) => "w8",
        (Again::Newer, true) => "w9",
    };
    let Some(store) = seen.store.get("p1") else {
        return false;
    };
    let file = seen.files.get(C).and_then(|file| file.page.as_ref());
    let texts = |lines: &[ledger::Line]| Vec::from_iter(lines.iter().map(|l| l.text.clone()));
    let copy = |n: &Notice| matches!(n.what, What::KeptCopy { .. });
    texts(store)[0] == first
        && store[1].text.contains("w8") == typed
        && file.is_some_and(|(_, lines)| texts(lines) == texts(store))
        && !seen.files.contains_key(A)
        // With an older record nobody knows whose text is the newer one, and a
        // copy that gets the page keeps the text that it replaces.
        && (between == Between::StopOldRecords
            || matches!(gap, NameGap::BothFiles(_))
            || seen.kept.is_empty() && !seen.notices.iter().any(copy))
}

/// OLDCOPY1987: the first file went while the new one stood, so Holon has no
/// last sync of the new one. The later word of the person stands, and the line
/// that somebody typed in Holon is in a kept copy that a notice names.
fn typed_word_is_in_a_copy(seen: &Seen, gap: NameGap, between: Between, words: Again) -> bool {
    let told = |at: &String| {
        (seen.notices.iter())
            .any(|n| matches!(&n.what, What::KeptCopy { at: of, .. } if of.as_str() == at))
    };
    let mut without = seen.clone();
    let Some([_, typed, ..]) = without.store.get_mut("p1").map(|lines| &mut lines[..]) else {
        return false;
    };
    let lacks = !typed.text.contains("w8");
    typed.text.push_str(" w8");
    let file = without.files.get_mut(C).and_then(|file| file.page.as_mut());
    if let Some((_, lines)) = file
        && let Some(typed) = lines.get_mut(1)
    {
        typed.text.push_str(" w8");
    }
    matches!(gap, NameGap::BothFiles(_))
        && between == Between::TypedInAnotherLine
        && words == Again::Newer
        && lacks
        && (seen.kept.iter()).any(|(at, text)| text.contains("w8") && told(at))
        && stands(&without, gap, between, words)
}

fn loses(red: &Red) -> bool {
    red.class == "RULES {1}" || red.class.starts_with("RULES {1,")
}

fn holds(gaps: &[NameGap]) -> Stats {
    let mut stats = Stats::default();
    let mut known_open = 0;
    for (gap, between) in (gaps.iter()).flat_map(|gap| BETWEEN.map(|between| (*gap, between))) {
        for go in [0, 1, 2, 3, 4, 5, 7, 9, 11, 12, 13, 14] {
            for (words, org) in [Again::Newer, Again::FromBefore]
                .into_iter()
                .flat_map(|words| [(words, false), (words, true)])
            {
                let case = Case {
                    org,
                    merges: true,
                    orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                    steps: steps(gap, between, words, go),
                };
                for order in &case.orders {
                    let red = match stats.run(&case, order) {
                        Ok(seen) if stands(&seen, gap, between, words) => continue,
                        Ok(seen) if typed_word_is_in_a_copy(&seen, gap, between, words) => {
                            *(stats.excused).entry(TYPED_WORD_IN_A_COPY.into()).or_default() += 1;
                            continue;
                        }
                        Ok(seen) => Red {
                            class: format!("END {words:?} {between:?}"),
                            why: format!("{:?}\n  {:?}", seen.store, seen.notices),
                            trace: stats.last_trace.clone(),
                        },
                        Err(red) => red,
                    };
                    println!("REDCASE {}: {case:?} {order:?} WHY {}", red.class, red.why);
                    // A stop that loses the records too leaves no mark of the
                    // first save, so only a lost word is red.
                    if between == Between::StopOldRecords && !loses(&red) {
                        known_open += 1;
                        continue;
                    }
                    stats.red(1, case.clone(), red);
                }
            }
        }
    }
    let idle = |name: &&String| name.starts_with("Save") && name.ends_with("did nothing");
    assert_eq!(stats.done.keys().find(idle), None);
    println!("KNOWN OPEN, older records: {known_open}");
    stats.report();
    stats
}

/// Runs the steps with each order and gives the ends to `right`.
fn all_right(cases: Vec<Vec<Step>>, right: impl Fn(&Seen) -> bool) -> Stats {
    let mut stats = Stats::default();
    for (steps, org) in (cases.into_iter()).flat_map(|c| [(c.clone(), false), (c, true)]) {
        let case = Case {
            org,
            merges: true,
            orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
            steps,
        };
        for order in &case.orders {
            let red = match stats.run(&case, order) {
                Ok(seen) if right(&seen) => continue,
                Ok(seen) => Red {
                    class: "END".into(),
                    why: format!("{:?}\n  {:?}", seen.store, seen.notices),
                    trace: stats.last_trace.clone(),
                },
                Err(red) => red,
            };
            println!("REDCASE {}: {case:?} {order:?} WHY {}", red.class, red.why);
            stats.red(1, case.clone(), red);
        }
    }
    stats.report();
    stats
}

const FIRST: Step = SaveAs {
    from: A,
    to: C,
    op: Op::Replace,
    at: 0,
    between: NameGap::None,
};

/// The first take-in hangs after its store change, and the file gets a third
/// name before it is taken in again.
#[test]
fn files_a_page_gets_two_new_names_beside_a_take_in_that_hangs() {
    let cases = (0..=14).flat_map(|go| {
        [Rename(C, "d.outline"), Exchange(C, "b.outline")].map(|third| {
            let words = Again::FromBefore;
            vec![FIRST, SaveAgain { words, go }, Hang, third]
        })
    });
    let stats = all_right(cases.collect(), |seen| {
        let is_first = |lines: &[ledger::Line]| lines[0].text == "w1";
        let files = seen.files.values().filter_map(|f| f.page.as_ref());
        let of_page = Vec::from_iter(files.filter(|(page, _)| page.as_deref() == Some("p1")));
        seen.store.get("p1").is_some_and(|lines| is_first(lines))
            && matches!(&of_page[..], [(_, lines)] if is_first(lines))
    });
    assert!(stats.done.contains_key(BEFORE_AGAIN));
    // The person wrote over the text that was read, in the same file.
    assert!(!stats.excused.contains_key(judge::TEXT_WAITS_IN_A_HANG));
}

/// NAMEAFTERSTOP1987: Holon stopped while the store on the disk had the title of
/// the second name and no record said that it came from the file. So the file is
/// back at that name, with each word.
fn second_name_stands(red: &Red) -> bool {
    let stop = red.trace.iter().position(|line| line.contains("STEP Crash"));
    let gap = red.trace[..stop.unwrap_or(0)].iter().fold(0, |gap, line| match gap {
        _ if line.contains(" SaveRecords ") => 0,
        _ if line.contains(" Apply ") => 1,
        1 if line.contains(" Save ") => 2,
        gap => gap,
    });
    let at_second = format!("AT THE END {C}: Some(");
    let whole = |line: &String| {
        line.starts_with(&at_second) && ["w7", "w2", "w3"].iter().all(|word| line.contains(word))
    };
    // 7 and 10 are the notice about the copy, 11 is the name.
    gap == 2 && red.class == "RULES {7, 10, 11}" && red.trace.iter().any(whole)
}

/// NAMEAFTERSTOP1987: the person gives the file a third name while the take-in
/// of the second one is open. The name of the person wins without a stop, and
/// with one after the record. The smallest case of the limit: org, `Go(16)`, the
/// first order, `Crash(0)` last.
#[test]
fn files_a_third_name_stands_unless_holon_stops_before_the_record() {
    const D: &str = "d.outline";
    let third = Rename(C, D);
    let mut stats = Stats::default();
    let mut limit = Vec::new();
    for go in 0..=24 {
        for (org, steps) in [false, true].into_iter().flat_map(|org| {
            [
                vec![FIRST, Go(go), third],
                vec![FIRST, Go(go), third, Crash(0)],
                vec![FIRST, Go(go), Crash(0), third],
            ]
            .map(|steps| (org, steps))
        }) {
            let case = Case {
                org,
                merges: true,
                orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                steps,
            };
            for order in &case.orders {
                let red = match stats.run(&case, order) {
                    Ok(seen)
                        if seen.files.contains_key(D)
                            && !seen.files.contains_key(C)
                            && seen.store["p1"][0].text == "w7" =>
                    {
                        continue;
                    }
                    Ok(seen) => Red {
                        class: "END".into(),
                        why: format!("{:?}\n  {:?}", seen.store, seen.notices),
                        trace: stats.last_trace.clone(),
                    },
                    Err(red) => red,
                };
                if planted_faults::fault!(
                    "holon-file-sync::judge-a-second-name-after-a-stop-is-no-limit",
                    org && second_name_stands(&red),
                    false
                ) {
                    limit.push(red);
                } else {
                    stats.red(1, case.clone(), red);
                }
            }
        }
    }
    println!("NAMEAFTERSTOP1987, the second name stands: {}", limit.len());
    stats.report();
    let red = limit.first().expect("never came: the second name after a stop");
    // The limit is no wider: each of these stays red.
    let but = |change: &dyn Fn(&mut Red)| {
        let mut red = Red {
            class: red.class.clone(),
            why: red.why.clone(),
            trace: red.trace.clone(),
        };
        change(&mut red);
        second_name_stands(&red)
    };
    let stop = |red: &Red| red.trace.iter().position(|l| l.contains("STEP Crash")).unwrap();
    assert!(but(&|_| ()));
    assert!(!but(&|red| drop(red.trace.remove(stop(red)))), "no stop");
    let saved = |red: &mut Red| red.trace.insert(stop(red), "400s SaveRecords hangs".into());
    assert!(!but(&saved), "the record was saved before the stop");
    let lost = |red: &mut Red| red.trace.retain(|l| !l.contains(" Save "));
    assert!(!but(&lost), "the stop took the title out of the store too");
    assert!(!but(&|red| red.class = "RULES {11}".into()), "no notice");
    let word = |red: &mut Red| red.trace.iter_mut().for_each(|l| *l = l.replace("w2", ""));
    assert!(!but(&word), "a word went");
}

/// The opposite: the person deletes the new file while its take-in hangs, so
/// the text that was read waits for the end of the hang, and a notice says it.
#[test]
fn files_a_text_that_was_read_waits_for_a_hang_with_a_notice_after_its_file_went() {
    let mut stats = Stats::default();
    for go in 0..=8 {
        for org in [false, true] {
            stats.case(&Case {
                org,
                merges: true,
                orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                steps: vec![FIRST, Go(go), Hang, DeleteFile(C)],
            });
        }
    }
    stats.report();
    assert!(stats.excused.contains_key(judge::TEXT_WAITS_IN_A_HANG));
}

/// The take-in of the first save changed the store, and its end never comes. The
/// person saved the text from before while the take-in was on its way.
fn hanging_and_saved_again(first: Step, then: &[Step]) -> Vec<Step> {
    let again = SaveAgain {
        words: Again::FromBefore,
        go: 0,
    };
    [&[first, ToLanding, again, HangLanding], then].concat()
}

/// The first save adds a line, and the person takes it out again while the end
/// of the take-in is not known.
#[test]
fn files_a_line_that_a_hanging_take_in_brought_goes_again() {
    let words = Again::FromBefore;
    let first = SaveAs {
        from: A,
        to: C,
        op: Op::Add,
        at: 0,
        between: NameGap::None,
    };
    let thirds = [Rename(C, "d.outline"), Rename(C, A)];
    let at_landing = thirds.map(|third| hanging_and_saved_again(first, &[third]));
    let at_any_call = (0..=14).flat_map(|go| {
        let [new, old] = thirds.map(|third| vec![first, SaveAgain { words, go }, Hang, third]);
        let stop = vec![first, Go(go), Crash(0), SaveAgain { words, go: 0 }];
        [new, old, stop]
    });
    let mut stats = Stats::default();
    for steps in at_landing.into_iter().chain(at_any_call) {
        for org in [false, true] {
            stats.case(&Case {
                org,
                merges: true,
                orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            });
        }
    }
    stats.report();
    assert!(stats.done.contains_key(BEFORE_AGAIN));
}

/// Page p1 has this first word and both words of its second line, in the store
/// and in its only file.
fn first_word_is(seen: &Seen, word: &str) -> bool {
    let files = seen.files.values().filter_map(|f| f.page.as_ref());
    let of_page = Vec::from_iter(files.filter(|(page, _)| page.as_deref() == Some("p1")));
    let is_right = |lines: &[ledger::Line]| {
        lines[0].text == word && lines[1].text.split_whitespace().count() == 2
    };
    seen.store.get("p1").is_some_and(|lines| is_right(lines))
        && matches!(&of_page[..], [(_, lines)] if is_right(lines))
}

/// The first save changes a word, and the person takes it back while the end of
/// the take-in is not known. Holon changed another line, so the page is not
/// exactly the text that the take-in brought.
#[test]
fn files_a_word_that_a_hanging_take_in_changed_goes_back() {
    let typed = Holon("p1", Op::Append, 1);
    let cases = [Rename(C, "d.outline"), Rename(C, A)].map(|third| {
        hanging_and_saved_again(FIRST, &[typed, third])
    });
    let stats = all_right(cases.into(), |seen| first_word_is(seen, "w1"));
    assert!(stats.done.contains_key(BEFORE_AGAIN));
}

/// HANGCHANGEDTHENSTOP1987: a stop before the next look takes away what the
/// take-in brought. Then the page and its file keep the changed word.
#[test]
fn files_a_word_that_a_hanging_take_in_changed_goes_back_before_a_stop() {
    let typed = Holon("p1", Op::Append, 1);
    let cases = [Rename(C, "d.outline"), Rename(C, A)].map(|third| {
        // The store is saved before the stop.
        hanging_and_saved_again(FIRST, &[typed, Rest, third, Crash(0)])
    });
    let limit = std::cell::Cell::new(0);
    let stats = all_right(cases.into(), |seen| {
        let changed = planted_faults::fault!(
            "holon-file-sync::judge-a-changed-word-after-a-stop-is-no-limit",
            first_word_is(seen, "w7"),
            false
        );
        limit.set(limit.get() + usize::from(changed));
        changed || first_word_is(seen, "w1")
    });
    println!("HANGCHANGEDTHENSTOP1987, the changed word stands: {}", limit.get());
    assert!(limit.get() > 0, "never came: the changed word after a stop");
    assert!(stats.done.contains_key(BEFORE_AGAIN));
}

/// Opposite case: Holon changed the same line after the take-in, so its word
/// stands and the later text of the person is kept.
#[test]
fn files_a_page_with_a_new_name_is_edited_in_holon_before_a_stop() {
    let cases = (9..=16).map(|go| {
        let again = SaveAgain {
            words: Again::Newer,
            go: 0,
        };
        let typed = Holon("p1", Op::Replace, 0);
        vec![FIRST, Go(go), typed, Crash(0), again]
    });
    // The rules of the judge say what stands.
    all_right(cases.collect(), |_| true);
}

#[test]
fn files_a_page_gets_a_new_name_and_text_and_is_saved_again() {
    let stats = holds(&[NameGap::None]);
    for what in [NEWER_AGAIN, BEFORE_AGAIN] {
        assert!(stats.done.contains_key(what), "{what}");
    }
}

#[test]
fn files_a_page_goes_and_comes_with_a_new_name_and_is_saved_again() {
    holds(&[1, 3, 6].map(NameGap::NoFile));
}

#[test]
fn files_a_page_comes_with_a_new_name_and_goes_and_is_saved_again() {
    let stats = holds(&[1, 4, 9].map(NameGap::BothFiles));
    assert!(stats.times_excused(TYPED_WORD_IN_A_COPY) > 0);
}

/// All forms: which files stood, the notice, the copy, and whether the page
/// still has the word.
#[test]
fn a_typed_word_may_be_in_a_copy_only_when_both_files_stood() {
    for bits in 0..32 {
        let [both, told, kept, stands, older] = [1, 2, 4, 8, 16].map(|bit| bits & bit != 0);
        let mut seen = Files::new(false, &[0]).seen();
        let mut file = seen.files.remove(A).unwrap();
        let second = if stands { "w2 w8" } else { "w2" };
        for lines in [&mut file.page.as_mut().unwrap().1, seen.store.get_mut("p1").unwrap()] {
            lines[0].text = if older { "w7" } else { "w9" }.into();
            lines[1].text = second.into();
        }
        seen.files.insert(C.into(), file);
        let at = "kept.outline";
        if kept {
            seen.kept.insert(at.into(), "w7\nw2 w8".into());
        }
        if told {
            seen.notices.push(Notice {
                about: About::File(path(C)),
                what: What::KeptCopy {
                    at: path(at),
                    lost: Vec::new(),
                },
                question: None,
            });
        }
        let gaps = match both {
            true => vec![NameGap::BothFiles(1)],
            false => vec![NameGap::None, NameGap::NoFile(1)],
        };
        for gap in gaps {
            let is = typed_word_is_in_a_copy(
                &seen,
                gap,
                Between::TypedInAnotherLine,
                Again::Newer,
            );
            let right = both && told && kept && !stands && !older;
            assert_eq!(is, right, "{gap:?} {told} {kept} {stands} {older}");
        }
    }
}

/// Opposite case: Holon gave the page another title after the old file went, so
/// this title stands and the file gets it.
#[test]
fn files_a_page_gets_a_title_in_holon_while_its_refused_file_is_saved_again() {
    let first = SaveAs {
        from: A,
        to: C,
        op: Op::Replace,
        at: 0,
        between: NameGap::BothFiles(9),
    };
    let words = Again::Newer;
    let cases = [0, 1, 2].map(|go| vec![first, Name("p1", "e"), SaveAgain { words, go }]);
    all_right(cases.to_vec(), |seen| {
        let of_page = seen.files.iter().filter(|(_, file)| {
            (file.page.as_ref()).is_some_and(|(page, _)| page.as_deref() == Some("p1"))
        });
        let paths = Vec::from_iter(of_page.map(|(path, _)| path.as_str()));
        seen.titles["p1"][0] == "e"
            && paths == ["e.outline"]
            && seen.store["p1"][0].text == "w8"
    });
}

/// A case of the random draw: a take-in hangs after its store change, and the
/// file with the new name changes its place with another one.
#[test]
fn files_a_page_with_a_new_name_goes_to_the_place_of_another_beside_a_hang() {
    let first = SaveAs {
        from: "#0",
        to: "+2",
        op: Op::Replace,
        at: 2,
        between: NameGap::None,
    };
    let words = Again::FromBefore;
    let case = Case {
        org: false,
        merges: false,
        orders: vec![vec![2, 99, 99, 3, 1], vec![99, 5]],
        steps: vec![
            Rename("#0", "+3"),
            ShiftHolon("@0", Shift { at: 7, count: 1, to: 1 }),
            Rest,
            first,
            SaveAgain { words, go: 7 },
            Hang,
            Exchange("#1", "*0"),
            Rest,
            Holon("@0", Op::Replace, 5),
            Rest,
            SaveLate(5),
            Edit("#0", Op::Add, 6),
            DeletePage("@2"),
            Holon("@0", Op::Replace, 0),
            Rest,
            SaveLate(0),
            NewPage("x/n"),
        ],
    };
    let mut open = 0;
    let mut stats = Stats::default();
    for order in &case.orders {
        if let Err(red) = stats.run(&case, order) {
            println!("REDCASE {}: {order:?} WHY {}", red.class, red.why);
            // Open: the take-in that hangs keeps the path. A notice names the
            // file, and the other page that stands there now cannot be written.
            if red.class == "RULES {3}" && red.why.contains("f/d.outline has") {
                open += 1;
                continue;
            }
            stats.red(1, case.clone(), red);
        }
    }
    println!("KNOWN OPEN, a page at the path of a hanging take-in: {open}");
    stats.report();
    assert!(stats.done.contains_key(BEFORE_AGAIN));
}

/// NEWNAMESTOP1987: the process ends and loses the record of the first save, and
/// the person puts the old word back. Holon cannot know which word is the last
/// one: a told copy has the old word.
#[test]
fn files_the_old_word_comes_back_under_a_new_name_after_the_records_went_back() {
    let words = Again::FromBefore;
    let cases = [1, 6].into_iter().flat_map(|wait| {
        (0..=16).map(move |go| {
            let first = SaveAs {
                from: A,
                to: C,
                op: Op::Replace,
                at: 0,
                between: NameGap::NoFile(wait),
            };
            let again = SaveAgain { words, go: 0 };
            vec![first, Go(go), CrashOldRecords(1), again]
        })
    });
    let stats = all_right(cases.collect(), |_| true);
    let counted = stats.excused.get(super::judge::OLD_WORD_IN_A_COPY);
    assert!(counted.is_some_and(|n| *n > 0), "{:?}", stats.excused);
}

const B: &str = "b.outline";

/// RENAMEBESIDELATEWRITE1987: a program copies the file of a page to a new name
/// and deletes the old file, and a write of Holon lands in the old one between
/// the two. The copy never showed the word of Holon, so the word stays.
#[test]
fn files_a_copy_from_before_a_late_write_becomes_the_file() {
    let mut cases = Vec::new();
    for typed in [Op::Append, Op::Add] {
        for go in 0..=14 {
            for gap in [0, 3, 8] {
                let copied = [Holon("p2", typed, 0), Go(go), CopyFile(B, C), Go(gap)];
                let saved_as = SaveAs {
                    from: B,
                    to: C,
                    op: Op::Append,
                    at: 1,
                    between: NameGap::BothFiles(gap),
                };
                let word = Edit(C, Op::Append, 1);
                cases.push([&copied[..], &[DeleteFile(B)]].concat());
                cases.push([&copied[..], &[word, DeleteFile(B)]].concat());
                cases.push([&copied[..], &[word, DeleteFile(B), NewFile(B, Some("n1"))]].concat());
                cases.push(vec![Holon("p2", typed, 0), Go(go), saved_as]);
            }
        }
    }
    all_right(cases, |seen| {
        let has = |lines: &[ledger::Line]| lines.iter().any(|l| l.text.contains("w7"));
        seen.store.get("p2").is_some_and(|lines| has(lines))
            || seen.notices.iter().any(|n| matches!(n.what, What::KeptCopy { .. }))
    });
}

/// The opposite: the person read the word of Holon and deletes its line, with
/// the save under the new name or after it.
#[test]
fn files_a_word_that_a_person_read_goes_with_a_save_under_a_new_name() {
    let saved_as = SaveAs {
        from: B,
        to: C,
        op: Op::Delete,
        at: 0,
        between: NameGap::None,
    };
    let typed = Holon("p2", Op::Append, 0);
    let mut cases = vec![vec![typed, Rest, saved_as]];
    for go in [0, 4, 12] {
        let gone = Edit(C, Op::Delete, 0);
        cases.push(vec![typed, Rest, CopyFile(B, C), DeleteFile(B), Go(go), gone]);
    }
    all_right(cases, |seen| {
        let lines = &seen.store["p2"];
        !lines.is_empty() && lines.iter().all(|l| !l.text.contains("w7"))
    });
}

/// #2082 under a new name: Holon writes a line and a person saves the page with
/// it, then a window from before both saves and the file gets a new name. A line
/// that the window had read, or that comes after its save, stands. The word of the
/// person goes when Holon took it in before it read the text of the window
/// (TAKENINTHENOLDER1987), under the old name as under the new one.
#[test]
fn files_an_old_window_saves_after_a_person_and_the_file_gets_a_new_name() {
    let cases = [0, 4, 12, 20].map(|go| {
        let [typed, word] = [Holon("p2", Op::Add, 0), Edit(B, Op::Append, 1)];
        vec![Open(B), typed, Rest, word, Go(go), SaveOpen(Op::Append, 0), Rename(B, C)]
    });
    let went = |stats: &Stats| TAKEN_IN_THEN_OLDER.map(|what| stats.times_excused(what));
    let same_name = cases.clone().map(|steps| steps[..6].to_vec());
    println!("the name stays: {:?}", went(&all_right(same_name.to_vec(), |_| true)));
    let stats = all_right(cases.to_vec(), |_| true);
    println!("a new name: {:?}", went(&stats));
    assert!(went(&stats)[0] > 0, "{:?}", went(&stats));
    let count = |stats: &Stats| stats.done.get(OPEN_OVER_SYNCED).copied();
    assert!(count(&stats) > Some(0), "never came");
    let typed = Holon("p2", Op::Add, 0);
    let late = [SaveOpen(Op::Append, 0), Rename(B, C)];
    let read = [0, 4, 12, 20].map(|go| [&[typed, Rest, Open(B), Go(go)][..], &late].concat());
    let before = [&[Open(B), typed][..], &late].concat();
    let stats = all_right([&read[..], &[before]].concat(), |seen| {
        seen.store.get("p2").is_some_and(|lines| lines.len() == 4)
    });
    assert_eq!(count(&stats), None);
    assert_eq!(went(&stats), [0, 0]);
}

/// The cost that WINDOWINOPENWRITE1987 accepts: the person deletes the one line
/// that a write brought a moment ago. The judge decides about each end.
#[test]
fn files_the_one_line_of_a_write_goes_at_once_with_a_new_name() {
    let cases = (6..=30).step_by(3).map(|go| {
        let saved_as = SaveAs {
            from: B,
            to: C,
            op: Op::Delete,
            at: 1,
            between: NameGap::None,
        };
        vec![Holon("p2", Op::Add, 0), Go(go), saved_as]
    });
    all_right(cases.collect(), |_| true);
}

/// Assures that the notice of a line which Holon made a page, and which a person
/// deleted in its old file, ends when Holon deletes this page.
#[test]
fn files_the_notice_of_a_page_that_was_put_back_ends_with_the_page() {
    let cases = [0, 1, 2].map(|go| {
        vec![ToPage("p1", 1), Go(go), Edit(A, Op::Delete, 1), Rest, DeletePage("l2"), Rest]
    });
    all_right(cases.to_vec(), |seen| {
        seen.notices.iter().all(|n| n.what != What::PutBack)
    });
}

/// RENAMEWAIT1987: files with new names wait for one listing that began after
/// their old paths were found empty, and not one for each file.
// Not drawn: the count of the listings needs many files, and the draw has few.
#[test]
fn files_many_files_with_new_names_are_in_after_one_listing() {
    const FILES: usize = 200;
    // At most so many come at one moment, for the guard of a rest.
    const AT_ONCE: usize = 20;
    for order in &ORDERS[..3] {
        let mut files = Files::new(false, order);
        files.run(&[]).expect("the rules hold");
        let names = Vec::from_iter(
            (0..FILES).map(|n| (format!("m{n}.outline"), format!("n{n}.outline"))),
        );
        for some in names.chunks(AT_ONCE) {
            for (old, _) in some {
                files.adopt();
                files.new_file(old, None).expect("the path is free");
            }
            files.rest().expect("the rules hold");
        }
        let mut words = Vec::new();
        for (old, _) in &names {
            files.adopt();
            words.push(files.ledger.next_word());
            files.edit(old, Op::Append, 0).expect("the file has a line");
        }
        files.adopt();
        let open = files.free_calls();
        assert!(open.is_empty(), "no listing began before the rename");
        files.rename(&names);
        let before = files.listings;
        let out = |files: &Files| {
            let store = files.store_view();
            let there: BTreeSet<String> =
                (store.values().flatten()).flat_map(|line| word_list(&line.text)).collect();
            words.iter().filter(|word| !there.contains(*word)).count()
        };
        let mut steps = 0;
        while out(&files) > 0 {
            files.do_go(1);
            steps += 1;
            let listings = files.listings - before;
            assert!(listings <= 1, "{} files wait after {listings} listings", out(&files));
            assert!(steps < 100 * FILES, "{} files never come", out(&files));
        }
        assert_eq!(files.listings - before, 1, "{order:?}");
        files.rest().expect("the rules hold");
    }
}

/// RENAMEWAIT1987: a listing that hangs or fails ends the wait too.
#[test]
fn files_an_edited_file_with_a_new_name_comes_in_beside_a_listing_that_hangs_or_fails() {
    const D: &str = "d.outline";
    let ends = [Hang, Fails(Kind::List, Fault::Before)];
    let mut stats = Stats::default();
    let mut met = [0; 2];
    for (go, org) in (0..=8).flat_map(|go| [(go, false), (go, true)]) {
        for (end, met) in ends.iter().zip(&mut met) {
            let steps = vec![Edit(A, Op::Append, 0), Rename(A, D), Go(go), *end, Rest];
            let orders = ORDERS.iter().map(|order| order.to_vec()).collect();
            let case = Case { org, merges: true, orders, steps };
            for order in &case.orders {
                let ran = stats.run(&case, order);
                let of_list = |line: &&String| {
                    line.contains(" List hangs: true") || line.contains(" List hangs: false Before")
                };
                let of_lists = stats.last_trace.iter().filter(of_list).count();
                *met += of_lists;
                let red = match ran {
                    // The call that hangs can be the read of the file itself.
                    Ok(seen) if has_the_edit(&seen, D) || of_lists == 0 => None,
                    Ok(seen) => Some(Red {
                        class: "END".into(),
                        why: format!("{:?}\n  {:?}", seen.store, seen.notices),
                        trace: stats.last_trace.clone(),
                    }),
                    Err(red) => Some(red),
                };
                if let Some(red) = red {
                    println!("REDCASE {}: {case:?} {order:?} WHY {}", red.class, red.why);
                    stats.red(1, case.clone(), red);
                }
            }
        }
    }
    println!("listings that hung, that failed: {met:?}");
    stats.report();
    assert!(met.iter().all(|times| *times > 0), "{met:?}");
}

/// The store and the only file of page p1 have the word that the person added.
fn has_the_edit(seen: &Seen, file: &str) -> bool {
    let has = |lines: &[ledger::Line]| lines.iter().any(|line| line.text.contains("w7"));
    let file = seen.files.get(file).and_then(|file| file.page.as_ref());
    seen.store.get("p1").is_some_and(|lines| has(lines))
        && file.is_some_and(|(page, lines)| page.as_deref() == Some("p1") && has(lines))
        && !seen.files.contains_key(A)
}
