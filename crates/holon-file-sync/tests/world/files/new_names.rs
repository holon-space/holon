//! SAVEDAS2387: a person saves a page under a new name with a new text, and
//! saves the new file again, with a newer text or with the one from before.

use super::super::oracle::words_in;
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
const OLD_WORD_IN_A_COPY: &str =
    "OLDWORDCOPY1987: a word typed back after a stop with older records is in one told copy only";

const OLD_WORD_WHY: &str = concat!(
    "\n  17: KEPTTOLD1987 side: [\"w1\"] of Holon went from block:p1, and the notice says that both stand",
    "\n  1: w1 is lost but for a copy for safety, wanted at {\"p1\"}",
);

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

/// The word of the first line in the store that the stop left on the disk.
/// `None`: Holon had saved its record of the new file.
fn word_at_the_stop(trace: &[String]) -> Option<&'static str> {
    let at = |what: &str| trace.iter().position(|line| line.contains(what));
    let [save, stop] =
        ["STEP SaveAs", "STEP Crash"].map(|step| at(step).expect("the trace has it"));
    let mut calls = trace[save..stop].iter();
    let mut then = |what: &str| calls.any(|l| l.contains(what));
    if !(then(" Apply ") && then(" Save ")) {
        return Some("w1");
    }
    let recorded = then("saves FileKey(\"c.outline\")") && then(" SaveRecords ");
    (!recorded).then_some("w7")
}

/// UNSEENNEWNAME1987: Holon has no row of the new file after a stop. A word of
/// the last sync that this file lacks is in the only kept copy, which one
/// notice names. With a row (`None`) the next save is a plain edit without a
/// copy.
fn copy_after_a_stop(seen: &Seen, synced: Option<&str>) -> bool {
    if planted_faults::fault!("holon-file-sync::judge-any-copy-after-a-stop", false, true) {
        return true;
    }
    let told = |n: &&Notice| matches!(n.what, What::KeptCopy { .. });
    let told = Vec::from_iter(seen.notices.iter().filter(told).map(|n| &n.what));
    let words = words_in(&seen.files[C].text);
    let Some(synced) = synced.filter(|word| !words.contains(*word)) else {
        return seen.kept.is_empty() && told.is_empty();
    };
    let kept = Vec::from_iter(&seen.kept);
    matches!((&kept[..], &told[..]), ([(name, text)], [What::KeptCopy { at, .. }])
        if at.as_str() == name.as_str() && words_in(text).contains(synced))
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
        // copy that gets the page keeps the text that it replaces. After a plain
        // stop see `copy_after_a_stop`.
        && (matches!(between, Between::Stop | Between::StopOldRecords)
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

/// OLDWORDCOPY1987: the stop took the last records too, and the person had
/// typed the word from before back before Holon read a file again. Nobody knows
/// that it is the newer one, so the page has w7, and w1 is in the only kept
/// copy, which one notice names. Nothing else is lost.
fn old_word_is_in_a_copy(
    red: &Red,
    seen: &Seen,
    gap: NameGap,
    between: Between,
    words: Again,
) -> bool {
    let lost_records = red
        .trace
        .windows(2)
        .any(|two| two[0].contains("STEP CrashOldRecords") && two[1].contains("Watching(true)"));
    let typed_before_any_read = red
        .trace
        .windows(2)
        .any(|two| two[0].contains("STEP SaveAgain") && two[1].ends_with(" REST"));
    let mut back = seen.clone();
    let file = back.files.get_mut(C).and_then(|file| file.page.as_mut());
    let (Some(store), Some((_, file))) = (back.store.get_mut("p1"), file) else {
        return false;
    };
    let first = [&mut store[0].text, &mut file[0].text];
    let has_w7 = first.iter().all(|text| text.as_str() == "w7");
    for text in first {
        *text = "w1".into();
    }
    let kept = Vec::from_iter(&seen.kept);
    let told = Vec::from_iter(seen.notices.iter().filter_map(|n| match &n.what {
        What::KeptCopy { at, .. } => Some(at.as_str()),
        _ => None,
    }));
    between == Between::StopOldRecords
        && words == Again::FromBefore
        && lost_records
        && typed_before_any_read
        && red.class == "RULES {1, 17}"
        && red.why == OLD_WORD_WHY
        && has_w7
        && stands(&back, gap, between, words)
        && matches!((&kept[..], &told[..]), ([(name, text)], [at])
            if at == name && words_in(text).contains("w1"))
}

fn loses(red: &Red) -> bool {
    red.class == "RULES {1}" || red.class.starts_with("RULES {1,")
}

fn holds(gaps: &[NameGap]) -> Stats {
    holds_in(gaps, &[false, true])
}

fn holds_in(gaps: &[NameGap], formats: &[bool]) -> Stats {
    let mut stats = Stats::default();
    let mut known_open = 0;
    for (gap, between) in (gaps.iter()).flat_map(|gap| BETWEEN.map(|between| (*gap, between))) {
        for go in [0, 1, 2, 3, 4, 5, 7, 9, 11, 12, 13, 14] {
            for (words, org) in [Again::Newer, Again::FromBefore]
                .into_iter()
                .flat_map(|words| formats.iter().map(move |org| (words, *org)))
            {
                let case = Case {
                    org,
                    merges: true,
                    orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                    steps: steps(gap, between, words, go),
                };
                let one_name = between == Between::Stop && !matches!(gap, NameGap::BothFiles(_));
                for order in &case.orders {
                    let red = match stats.run(&case, order) {
                        Ok(seen)
                            if stands(&seen, gap, between, words)
                                && (!one_name
                                    || copy_after_a_stop(
                                        &seen,
                                        word_at_the_stop(&stats.last_trace),
                                    )) =>
                        {
                            continue;
                        }
                        Ok(seen)
                            if planted_faults::fault!(
                                "holon-file-sync::judge-a-typed-word-is-always-in-a-copy",
                                typed_word_is_in_a_copy(&seen, gap, between, words),
                                true
                            ) =>
                        {
                            *(stats.excused)
                                .entry(TYPED_WORD_IN_A_COPY.into())
                                .or_default() += 1;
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
                    if (stats.last_broken.as_ref())
                        .is_some_and(|seen| old_word_is_in_a_copy(&red, seen, gap, between, words))
                    {
                        *(stats.excused)
                            .entry(OLD_WORD_IN_A_COPY.into())
                            .or_default() += 1;
                        continue;
                    }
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
    let old_words = stats.times_excused(OLD_WORD_IN_A_COPY);
    println!("KNOWN OPEN, OLDWORDCOPY1987: {old_words}");
    stats.report();
    assert!(old_words <= 1, "{old_words} times {OLD_WORD_IN_A_COPY}");
    stats
}

/// Runs the steps with each order and gives the ends to `right`.
fn all_right(cases: Vec<Vec<Step>>, right: impl Fn(&Seen) -> bool) -> Stats {
    all_right_but(cases, right, |_| false).0
}

/// As [`all_right`], with the reds of a known limit apart.
fn all_right_but(
    cases: Vec<Vec<Step>>,
    right: impl Fn(&Seen) -> bool,
    is_limit: impl Fn(&Red) -> bool,
) -> (Stats, Vec<Red>) {
    let mut stats = Stats::default();
    let mut limit = Vec::new();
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
            if is_limit(&red) {
                limit.push(red);
                continue;
            }
            println!("REDCASE {}: {case:?} {order:?} WHY {}", red.class, red.why);
            stats.red(1, case.clone(), red);
        }
    }
    stats.report();
    (stats, limit)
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
#[ignore = "known red: Make no kept copy when no word goes"]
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

/// NAMEAFTERSTOP1987: Holon stopped while the store on the disk had the title
/// of the second name and no record said that it came from the file. So the
/// file is back at that name, with each word.
fn second_name_stands(red: &Red) -> bool {
    let stop = red
        .trace
        .iter()
        .position(|line| line.contains("STEP Crash"));
    let gap = red.trace[..stop.unwrap_or(0)]
        .iter()
        .fold(0, |gap, line| match gap {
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
/// with one after the record. The record comes late: the take-in waits for a
/// listing first (RENAMEWAIT1987).
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_a_third_name_stands_unless_holon_stops_before_the_record() {
    const D: &str = "d.outline";
    let third = Rename(C, D);
    let mut stats = Stats::default();
    let mut limit = Vec::new();
    for go in 0..=32 {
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
    let red = limit
        .first()
        .expect("never came: the second name after a stop");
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
    let stop = |red: &Red| {
        red.trace
            .iter()
            .position(|l| l.contains("STEP Crash"))
            .unwrap()
    };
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
#[ignore = "known red: Keep a typed word when its file goes or hangs at once"]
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

/// The take-in of the first save changed the store, and its end never comes.
/// The person saved the text from before while the take-in was on its way.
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

/// Assures that a line or a word that a hanging take-in brought stays when the
/// file whose text lacks it went before the store change of the next take-in.
// Not drawn: a list of the moments after the second save.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_what_a_hanging_take_in_brought_stays_when_the_next_text_went() {
    let line = SaveAs {
        from: A,
        to: C,
        op: Op::Add,
        at: 0,
        between: NameGap::None,
    };
    let mut stats = Stats::default();
    for first in [line, FIRST] {
        for go in 0..20 {
            for org in [false, true] {
                stats.case(&Case {
                    org,
                    merges: true,
                    orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                    steps: hanging_and_saved_again(first, &[Go(go), DeleteFile(C), Rest]),
                });
            }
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
    let cases = [Rename(C, "d.outline"), Rename(C, A)]
        .map(|third| hanging_and_saved_again(FIRST, &[typed, third]));
    let stats = all_right(cases.into(), |seen| first_word_is(seen, "w1"));
    assert!(stats.done.contains_key(BEFORE_AGAIN));
}

/// HANGCHANGEDTHENSTOP1987: Holon stopped after the store change of a take-in
/// and before a later one, so nothing knows any more who changed the word. It
/// stands, and the text of the person is in a told copy.
fn changed_word_stands(red: &Red) -> bool {
    let at = |what: &str| red.trace.iter().rposition(|line| line.contains(what));
    let stopped = (at("Apply hangs: true").zip(at("STEP Crash"))).is_some_and(|(hang, stop)| {
        hang < stop
            && !red.trace[hang + 1..stop]
                .iter()
                .any(|line| line.contains(" Apply "))
    });
    let came_back = red
        .why
        .lines()
        .filter(|line| line.trim_start().starts_with("6: "));
    let only_this =
        Vec::from_iter(came_back.map(str::trim)) == ["6: w7 came back on p1 without a notice"];
    let ends = |start: &str, words: &[&str]| {
        let mut lines = (red.trace.iter()).filter(|line| line.starts_with("AT THE END "));
        lines.any(|line| line.contains(start) && words.iter().all(|word| line.contains(word)))
    };
    // 7 and 10 are the notice about the copy, 11 is NAMEAFTERSTOP1987.
    ["RULES {6, 7, 10}", "RULES {6, 7, 10, 11}"].contains(&red.class.as_str())
        && stopped
        && only_this
        && ends("the store: ", &["w7", "w2 w8", "w3"])
        && ends(".kept-", &["w1", "w2", "w3"])
}

#[test]
#[ignore = "known red: Keep a typed word when its file goes or hangs at once"]
fn files_a_word_that_a_hanging_take_in_changed_goes_back_before_a_stop() {
    let typed = Holon("p1", Op::Append, 1);
    let cases = [Rename(C, "d.outline"), Rename(C, A)].map(|third| {
        // The store is saved before the stop.
        hanging_and_saved_again(FIRST, &[typed, Rest, third, Crash(0)])
    });
    let (stats, limit) = all_right_but(
        cases.into(),
        |seen| first_word_is(seen, "w1"),
        |red| {
            planted_faults::fault!(
                "holon-file-sync::judge-a-changed-word-after-a-stop-is-no-limit",
                changed_word_stands(red),
                false
            )
        },
    );
    println!(
        "HANGCHANGEDTHENSTOP1987, the changed word stands: {}",
        limit.len()
    );
    let red = limit
        .first()
        .expect("never came: the changed word after a stop");
    // The limit is no wider: each of these stays red.
    let but = |change: &dyn Fn(&mut Red)| {
        let mut red = Red {
            class: red.class.clone(),
            why: red.why.clone(),
            trace: red.trace.clone(),
        };
        change(&mut red);
        changed_word_stands(&red)
    };
    assert!(but(&|_| ()));
    let no_stop = |red: &mut Red| red.trace.retain(|line| !line.contains("STEP Crash"));
    assert!(!but(&no_stop), "no stop");
    let no_word = |red: &mut Red| red.trace.iter_mut().for_each(|l| *l = l.replace("w8", ""));
    assert!(!but(&no_word), "the word of Holon went");
    let no_copy = |red: &mut Red| red.trace.retain(|line| !line.contains(".kept-"));
    assert!(!but(&no_copy), "no copy of the text of the person");
    let other = |red: &mut Red| red.why.push_str("\n6: w9 came back on p1 without a notice");
    assert!(!but(&other), "another word came back");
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

/// Each test has one gap and one file format: together they take minutes.
macro_rules! goes_and_comes {
    ($($name:ident: $gap:literal, $org:literal;)*) => {
        $(#[test]
        fn $name() {
            holds_in(&[NameGap::NoFile($gap)], &[$org]);
        })*
    };
}

goes_and_comes! {
    files_a_page_goes_and_comes_with_a_new_name_and_is_saved_again_1: 1, false;
    files_a_page_goes_and_comes_with_a_new_name_and_is_saved_again_1_org: 1, true;
    files_a_page_goes_and_comes_with_a_new_name_and_is_saved_again_3: 3, false;
    files_a_page_goes_and_comes_with_a_new_name_and_is_saved_again_3_org: 3, true;
    files_a_page_goes_and_comes_with_a_new_name_and_is_saved_again_6: 6, false;
    files_a_page_goes_and_comes_with_a_new_name_and_is_saved_again_6_org: 6, true;
}

#[test]
fn files_a_page_comes_with_a_new_name_and_goes_and_is_saved_again() {
    let stats = holds(&[1, 4, 9].map(NameGap::BothFiles));
    assert!(stats.times_excused(TYPED_WORD_IN_A_COPY) > 0);
}

/// All forms: how many copies stand, which word the first one has, how many
/// notices name it, and whether the file still has the word of the last sync or
/// Holon has a record of the file.
#[test]
fn a_stop_beside_a_new_name_leaves_one_told_copy_of_the_word_that_went() {
    let mut wrong = Vec::new();
    for (copies, word, told, synced) in [0, 1, 2].into_iter().flat_map(|copies| {
        ["w1", "w7", "w9"].into_iter().flat_map(move |word| {
            [0, 1, 2].into_iter().flat_map(move |told| {
                [Some("w1"), Some("w7"), Some("w8"), None]
                    .map(|synced| (copies, word, told, synced))
            })
        })
    }) {
        let mut seen = Files::new(false, &[0]).seen();
        let mut file = seen.files.remove(A).unwrap();
        file.text = file.text.replace("w1", "w8");
        seen.files.insert(C.into(), file);
        for (n, text) in [word, synced.unwrap_or("w1")]
            .into_iter()
            .enumerate()
            .take(copies)
        {
            seen.kept
                .insert(format!("{n}.outline"), format!("- {text}\n"));
        }
        for _ in 0..told {
            seen.notices.push(Notice {
                about: About::File(path("0.outline")),
                what: What::KeptCopy {
                    at: path("0.outline"),
                    lost: Vec::new(),
                    page: None,
                    saved: None,
                },
                question: None,
            });
        }
        let is = copy_after_a_stop(&seen, synced);
        let right = match synced {
            Some("w8") | None => copies == 0 && told == 0,
            Some(synced) => copies == 1 && told == 1 && word == synced,
        };
        if is != right {
            wrong.push(format!(
                "{copies} copies, the first has {word}, {told} notices, last sync {synced:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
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
        for lines in [
            &mut file.page.as_mut().unwrap().1,
            seen.store.get_mut("p1").unwrap(),
        ] {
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
                    page: None,
                    saved: None,
                },
                question: None,
            });
        }
        let gaps = match both {
            true => vec![NameGap::BothFiles(1)],
            false => vec![NameGap::None, NameGap::NoFile(1)],
        };
        for gap in gaps {
            let is = typed_word_is_in_a_copy(&seen, gap, Between::TypedInAnotherLine, Again::Newer);
            let right = both && told && kept && !stands && !older;
            assert_eq!(is, right, "{gap:?} {told} {kept} {stands} {older}");
        }
    }
}

/// OLDWORDCOPY1987: the real end is permitted, and each single change of it is
/// red. Not a PBT: one state, and a list of what must not be missing in it.
#[test]
fn an_old_word_may_be_in_a_copy_only_when_one_notice_names_the_one_copy() {
    let gap = NameGap::NoFile(6);
    let case = Case {
        org: true,
        merges: true,
        orders: vec![vec![0]],
        steps: steps(gap, Between::StopOldRecords, Again::FromBefore, 13),
    };
    let mut stats = Stats::default();
    let red = (stats.run(&case, &[0])).expect_err("mended: take OLD_WORD_IN_A_COPY away, card 30");
    let seen = stats.last_broken.expect("a rule was broken");
    let is = |red: &Red, seen: &Seen| {
        old_word_is_in_a_copy(red, seen, gap, Between::StopOldRecords, Again::FromBefore)
    };
    assert!(is(&red, &seen), "{} {}", red.class, red.why);

    type Change = fn(&mut Red, &mut Seen);
    let changes: [(&str, Change); 14] = [
        ("the copy is missing", |_, seen| seen.kept.clear()),
        ("the copy lacks the word", |_, seen| {
            seen.kept
                .values_mut()
                .for_each(|text| *text = "- w7\n".into());
        }),
        ("a second copy", |_, seen| {
            seen.kept.insert("0.outline".into(), "- w1\n".into());
        }),
        ("no notice", |_, seen| seen.notices.clear()),
        ("the notice names no copy", |_, seen| {
            for notice in &mut seen.notices {
                if let What::KeptCopy { at, .. } = &mut notice.what {
                    *at = path("0.outline");
                }
            }
        }),
        ("two notices", |_, seen| {
            seen.notices.extend(seen.notices.clone());
        }),
        ("another line lost its word", |_, seen| {
            seen.store.get_mut("p1").unwrap()[1].text = String::new();
        }),
        ("the file has another word", |_, seen| {
            let file = seen.files.get_mut(C).unwrap();
            file.page.as_mut().unwrap().1[0].text = "w8".into();
        }),
        ("a second lost word", |red, _| {
            red.why.push_str("\n  1: w4 is lost")
        }),
        ("another word is the lost one", |red, _| {
            red.why = red.why.replace("w1 is lost", "w4 is lost");
        }),
        ("a wait that no notice tells", |red, _| {
            red.why.push_str("\n  17: no notice tells it: x")
        }),
        ("another rule", |red, _| {
            red.class = "RULES {1, 3, 17}".into()
        }),
        ("the records stayed", |red, _| {
            red.trace
                .retain(|line| !line.contains("STEP CrashOldRecords"));
        }),
        ("Holon read a file before the word came back", |red, _| {
            let save = |line: &String| line.contains("STEP SaveAgain");
            let at = red.trace.iter().position(save).unwrap();
            let read = format!("0ns Read of {:?} hangs: false None", path(C));
            red.trace.insert(at + 1, read);
        }),
    ];
    for (what, change) in changes {
        let (mut red, mut seen) = (red.clone(), seen.clone());
        change(&mut red, &mut seen);
        assert!(!is(&red, &seen), "{what}");
    }
    for (between, words) in [
        (Between::Stop, Again::FromBefore),
        (Between::StopOldRecords, Again::Newer),
    ] {
        let is = old_word_is_in_a_copy(&red, &seen, gap, between, words);
        assert!(!is, "{between:?} {words:?}");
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
        seen.titles["p1"][0] == "e" && paths == ["e.outline"] && seen.store["p1"][0].text == "w8"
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
            ShiftHolon(
                "@0",
                Shift {
                    at: 7,
                    count: 1,
                    to: 1,
                },
            ),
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

/// NEWNAMESTOP1987: the process ends and loses the record of the first save,
/// and the person puts the old word back. Holon cannot know which word is the
/// last one: a told copy has the old word.
#[test]
#[ignore = "known red: Keep your last state when Holon starts with older records after a crash"]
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
macro_rules! late_writes {
    ($($name:ident: $typed:expr, $gap:literal;)*) => {
        $(#[test]
        fn $name() {
            a_copy_from_before_a_late_write_becomes_the_file($typed, $gap);
        })*
    };
}

late_writes! {
    files_a_copy_from_before_a_late_write_becomes_the_file_append_0: Op::Append, 0;
    files_a_copy_from_before_a_late_write_becomes_the_file_append_3: Op::Append, 3;
    files_a_copy_from_before_a_late_write_becomes_the_file_append_8: Op::Append, 8;
    files_a_copy_from_before_a_late_write_becomes_the_file_add_0: Op::Add, 0;
    files_a_copy_from_before_a_late_write_becomes_the_file_add_3: Op::Add, 3;
    files_a_copy_from_before_a_late_write_becomes_the_file_add_8: Op::Add, 8;
}

fn a_copy_from_before_a_late_write_becomes_the_file(typed: Op, gap: usize) {
    let mut cases = Vec::new();
    for go in 0..=14 {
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
    all_right(cases, |seen| {
        let has = |lines: &[ledger::Line]| lines.iter().any(|l| l.text.contains("w7"));
        seen.store.get("p2").is_some_and(|lines| has(lines))
            || seen
                .notices
                .iter()
                .any(|n| matches!(n.what, What::KeptCopy { .. }))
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
        cases.push(vec![
            typed,
            Rest,
            CopyFile(B, C),
            DeleteFile(B),
            Go(go),
            gone,
        ]);
    }
    all_right(cases, |seen| {
        let lines = &seen.store["p2"];
        !lines.is_empty() && lines.iter().all(|l| !l.text.contains("w7"))
    });
}

/// #2082 under a new name: Holon writes a line and a person saves the page with
/// it, then a window from before both saves and the file gets a new name. A
/// line that the window had read, or that comes after its save, stands. The
/// word of the person goes when Holon took it in before it read the text of the
/// window (TAKENINTHENOLDER1987), under the old name as under the new one.
#[test]
fn files_an_old_window_saves_after_a_person_and_the_file_gets_a_new_name() {
    let cases = [0, 4, 12, 20].map(|go| {
        let [typed, word] = [Holon("p2", Op::Add, 0), Edit(B, Op::Append, 1)];
        vec![
            Open(B),
            typed,
            Rest,
            word,
            Go(go),
            SaveOpen(Op::Append, 0),
            Rename(B, C),
        ]
    });
    let went = |stats: &Stats| TAKEN_IN_THEN_OLDER.map(|what| stats.times_excused(what));
    let same_name = cases.clone().map(|steps| steps[..6].to_vec());
    println!(
        "the name stays: {:?}",
        went(&all_right(same_name.to_vec(), |_| true))
    );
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

/// Assures that the notice of a line which Holon made a page, and which a
/// person deleted in its old file, ends when Holon deletes this page.
#[test]
fn files_the_notice_of_a_page_that_was_put_back_ends_with_the_page() {
    let cases = [0, 1, 2].map(|go| {
        vec![
            ToPage("p1", 1),
            Go(go),
            Edit(A, Op::Delete, 1),
            Rest,
            DeletePage("l2"),
            Rest,
        ]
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
        let names =
            Vec::from_iter((0..FILES).map(|n| (format!("m{n}.outline"), format!("n{n}.outline"))));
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
            let there: BTreeSet<String> = (store.values().flatten())
                .flat_map(|line| word_list(&line.text))
                .collect();
            words.iter().filter(|word| !there.contains(*word)).count()
        };
        let (mut steps, mut first, start) = (0, None, files.now.awake);
        while out(&files) > 0 {
            files.do_go(1);
            steps += 1;
            if first.is_none() && out(&files) < FILES {
                first = Some(files.listings);
            }
            assert!(steps < 100 * FILES, "{} files never come", out(&files));
        }
        // The first new file asks for a listing too, and one can be due anyway.
        let listings = files.listings - before;
        assert!(
            (1..=3).contains(&listings),
            "{order:?}: {listings} listings"
        );
        assert_eq!(
            first,
            Some(files.listings),
            "{order:?}: a file waits for a later listing"
        );
        let waited = files.now.awake - start;
        assert!(waited < Duration::from_secs(2), "{order:?}: {waited:?}");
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
            let case = Case {
                org,
                merges: true,
                orders,
                steps,
            };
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
