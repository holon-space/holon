//! One question: "is this page gone, and did the person delete it?" Each test
//! is one answer that a person sees as wrong when Holon gives another one.

use holon_file_sync::notice::PageOfCopy;
use holon_file_sync::types::UnreadPlace;
use proptest::prelude::*;

use super::super::oracle::words_in;
use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Stats;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";
const D: &str = "d.outline";

/// In both formats, and each order is a case of its own: a red ends its case.
fn cases(steps: impl IntoIterator<Item = Vec<Step>>) -> Vec<Case> {
    let mut cases = Vec::new();
    for steps in steps {
        for org in [false, true] {
            for order in ORDERS {
                cases.push(Case {
                    org,
                    merges: true,
                    orders: vec![order.to_vec()],
                    steps: steps.clone(),
                });
            }
        }
    }
    cases
}

/// Each order of a drawn case is a case of its own.
fn drawn(case: Case) -> Vec<Case> {
    let one = |order: &Vec<usize>| Case {
        orders: vec![order.clone()],
        ..case.clone()
    };
    case.orders.iter().map(one).collect()
}

/// These cases, and from `first` on each one of `each` also in a vault without
/// the values that no file can hold.
fn both(mut all: Vec<Case>, first: usize, each: usize) -> Vec<Case> {
    let bare = all
        .iter()
        .skip(first)
        .step_by(each)
        .cloned()
        .map(|mut case| {
            case.steps.insert(0, NoHidden);
            case
        });
    let bare = Vec::from_iter(bare);
    all.extend(bare);
    all
}

/// Of the second form in a test of more than 60 s. 12 orders and formats have
/// no common divisor with it, so each of them comes.
const PART: usize = 7;

/// What Holon did after the last step with this name, and before it.
fn at<'a>(trace: &'a [String], step: &str) -> Option<(&'a [String], &'a [String])> {
    let name = format!(" STEP {step}");
    trace
        .iter()
        .rposition(|line| line.contains(&name))
        .map(|n| trace.split_at(n))
}

/// The place of the first read of this file that ended so.
fn read(trace: &[String], file: &str, end: &str) -> Option<usize> {
    let of = format!(" Read of {:?} hangs: false", path(file));
    trace.windows(2).position(|two| {
        two[0].contains(&of) && two[1].trim_start().starts_with(&format!("ended {end}"))
    })
}

fn first(trace: &[String], what: &str) -> Option<usize> {
    trace.iter().position(|line| line.contains(what))
}

const LIST: &str = " List hangs: false";

/// Red when a case is red, and also when no case reached the state.
fn judged(cases: Vec<Case>, reached: impl Fn(&[String]) -> bool) {
    let cases = both(cases, 0, 1);
    let mut stats = Stats::default();
    let (all, mut there, mut red_there) = (cases.len(), 0, 0);
    for (n, case) in cases.into_iter().enumerate() {
        let end = stats.try_case(&case);
        let is_there = reached(&stats.last_trace);
        there += usize::from(is_there);
        red_there += usize::from(is_there && end.is_err());
        let class = end
            .as_ref()
            .map_or_else(|red| red.class.as_str(), |()| "GREEN");
        println!("GONE {n} reached {is_there} {class} {case:?}");
        if let Err(red) = end {
            println!("GONE {n} WHY {:?}", red.why);
            stats.red(1, case, red);
        }
    }
    println!("GONE SUM {all} cases, {there} reached the state, {red_there} of them red");
    assert!(
        there > 0,
        "NOT REACHED: no case came to the state of this test"
    );
    stats.report();
}

/// The person made a line a page in Holon, and a git switch brought the old
/// file with the line back and took the page file away.
#[test]
fn files_gone_a_switch_brings_the_line_of_a_page_back() {
    let to_page = ToPage("p1", 1);
    let mut all = drawn(Case {
        org: false,
        merges: false,
        orders: vec![vec![2], vec![99]],
        steps: vec![DeleteFile("#2"), ToPage("@0", 7), Rest, Switch, Rest],
    });
    all.extend(cases([
        vec![to_page, Rest, Switch],
        vec![DeleteFile(A), to_page, Rest, Switch],
    ]));
    judged(all, |trace| {
        at(trace, "Switch").is_some_and(|(_, after)| {
            read(after, "a/w2.outline", "Gone").is_some() && read(after, A, "Text").is_some()
        })
    });
}

/// The person copied a page file, and later deleted all files at one moment.
#[test]
fn files_gone_a_copy_goes_with_all_files() {
    let mut all = drawn(Case {
        org: false,
        merges: true,
        orders: vec![vec![6], vec![4, 99]],
        steps: vec![CopyFile("#0", "Über.outline"), Rest, AllGo, Rest],
    });
    all.extend(cases([vec![CopyFile(A, C), Rest, AllGo]]));
    judged(all, |trace| {
        at(trace, "AllGo").is_some_and(|(before, after)| {
            first(before, "Refused(SecondFile").is_some()
                && read(after, A, "Gone").is_some()
                && read(after, B, "Gone").is_some()
                && first(after, LIST).is_some()
        })
    });
}

/// The person deleted all files, and one of them was back within a second.
#[test]
fn files_gone_one_file_is_back_after_a_listing_without_files() {
    let mut all = drawn(Case {
        org: false,
        merges: true,
        orders: vec![vec![0, 99, 7, 99, 7, 99], vec![7, 6, 99, 4, 2, 99]],
        steps: vec![
            SaveAs {
                from: "#0",
                to: "+2",
                op: Op::Append,
                at: 2,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::Newer,
                go: 14,
            },
            Rest,
            Carry(Carried {
                from: "#0",
                at: 7,
                to: "*0",
                to_at: 5,
                what: CarryWhat::CutAlone,
                paste_first: true,
                between: 7,
                typed: None,
            }),
            Rest,
            Edit("#0", Op::Append, 4),
            Rest,
            Switch,
            Wait(14),
            EmptyPage("b"),
            Rest,
            AllGo,
            Go(4),
            BringBack,
        ],
    });
    for go in 0..12 {
        all.extend(cases([
            vec![AllGo, Go(go), BringBack],
            vec![EmptyPage("b"), Rest, AllGo, Go(go), BringBack],
        ]));
    }
    judged(all, |trace| {
        let gone = at(trace, "AllGo").and_then(|(_, after)| at(after, "BringBack"));
        gone.is_some_and(|(between, _)| first(between, LIST).is_some())
    });
}

/// The person made a line a page in Holon and typed a word into the line in the
/// old file, and a git switch brought the file from before.
#[test]
fn files_gone_a_switch_takes_a_page_with_a_new_word_in_its_title() {
    let mut all = drawn(Case {
        org: true,
        merges: true,
        orders: vec![vec![99, 6, 1, 99, 6], vec![99, 4, 5, 2, 3, 3]],
        steps: vec![
            ToPage("@2", 2),
            Edit("#0", Op::Append, 11),
            Rest,
            Switch,
            Rest,
        ],
    });
    all.extend(cases([vec![
        ToPage("p1", 2),
        Edit(A, Op::Append, 2),
        Rest,
        Switch,
    ]]));
    judged(all, |trace| {
        at(trace, "Switch").is_some_and(|(_, after)| {
            read(after, "a/w3.outline", "Gone").is_some() && read(after, A, "Text").is_some()
        })
    });
}

/// The person copied a page file and renamed the file over its copy, while
/// nobody could list another folder.
#[test]
fn files_gone_a_file_goes_over_its_copy_beside_a_closed_folder() {
    let mut all = drawn(Case {
        org: true,
        merges: false,
        orders: vec![vec![6, 5], vec![99, 99, 2, 99]],
        steps: vec![
            Folds,
            Rename("#0", "B.outline"),
            Rename("#0", "f/d.outline"),
            Rest,
            Closed("f", true),
            BringBack,
            CopyFile("#1", "+0"),
            Rest,
            Rename("#1", "A.outline"),
            Rest,
        ],
    });
    all.extend(cases([vec![
        Rename(A, "f/d.outline"),
        Rest,
        Closed("f", true),
        CopyFile(B, A),
        Rest,
        Rename(B, A),
    ]]));
    judged(all, |trace| {
        at(trace, "Rename").is_some_and(|(before, after)| {
            first(before, "STEP Closed").is_some()
                && first(before, "Refused(SecondFile").is_some()
                && read(after, B, "Gone").is_some()
                && read(after, A, "Text").is_some()
        })
    });
}

/// The person gave a page file a new name and deleted it while a read of it
/// hung.
#[test]
fn files_gone_a_read_hangs_at_the_path_of_a_deleted_file() {
    let mut all = drawn(Case {
        org: false,
        merges: true,
        orders: vec![vec![1, 1, 99, 1], vec![3, 5, 6, 4, 4]],
        steps: vec![
            Rename("#0", "über.outline"),
            Rename("#1", "A.outline"),
            Carry(Carried {
                from: "#1",
                at: 5,
                to: "*0",
                to_at: 2,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 2,
                typed: None,
            }),
            Hang,
            DeleteFile("#1"),
            Rename("#2", "Über.outline"),
        ],
    });
    for go in 0..12 {
        all.extend(cases([
            vec![Rename(B, D), Go(go), Hang, DeleteFile(D)],
            vec![Rename(B, D), Go(go), Hang, Rename(D, C), DeleteFile(C)],
        ]));
    }
    judged(all, |trace| {
        let hangs = |line: &String| line.contains(" Read of ") && line.contains("hangs: true");
        at(trace, "DeleteFile").is_some_and(|(before, after)| {
            before.iter().any(hangs)
                && (read(before, B, "Gone").is_some() || read(after, B, "Gone").is_some())
                && first(after, LIST).is_some()
        })
    });
}

/// The person renamed the file of another page over a page file, while nobody
/// could read a third file that has a copy.
#[test]
fn files_gone_a_file_is_replaced_beside_an_unreadable_one() {
    let mut all = drawn(Case {
        org: false,
        merges: true,
        orders: vec![vec![99], vec![4, 99, 4]],
        steps: vec![
            Rename("#1", "Über.outline"),
            CopyFile("#0", "U\u{308}ber.outline"),
            NewPageBelow("@0", "a", 1),
            Readable("#1", false),
            Rest,
            Rename("#1", "Über.outline"),
        ],
    });
    all.extend(cases([vec![
        NewPage("d"),
        CopyFile(A, C),
        Readable(A, false),
        Rest,
        Rename(D, B),
    ]]));
    judged(all, |trace| {
        at(trace, "Rename").is_some_and(|(before, after)| {
            first(before, "CannotRead").is_some()
                && ["\u{dc}ber.outline", B]
                    .iter()
                    .any(|to| read(after, to, "Text").is_some())
                && first(after, LIST).is_some()
        })
    });
}

/// The cases with a word that Holon typed directly before the files changed, so
/// that no file has it, and those without one.
type Typed = Vec<(Case, Option<&'static str>)>;

fn typed(steps: Vec<Step>, word: Option<&'static str>) -> Typed {
    cases([steps])
        .into_iter()
        .map(|case| (case, word))
        .collect()
}

/// Beside the judge: the store never let one of these pages go, not even until
/// its new file was read, and the typed word lives or stands in a told copy.
/// Gives each form that reached the state.
fn never_deleted(
    all: Typed,
    step: &str,
    pages: &[&str],
    reached: impl Fn(&[String]) -> bool,
) -> BTreeMap<String, usize> {
    let mut stats = Stats::default();
    let mut sum = BTreeMap::<&str, usize>::new();
    let mut bad = Vec::new();
    let mut forms = BTreeMap::<String, usize>::new();
    let (cases, words): (Vec<_>, Vec<_>) = all.into_iter().unzip();
    let bare = Vec::from_iter(words.iter().step_by(PART).copied());
    let all = both(cases, 0, PART).into_iter().zip([words, bare].concat());
    for (n, (case, word)) in all.enumerate() {
        let end = stats.run(&case, &case.orders[0]);
        let mut count = |what| *sum.entry(what).or_default() += 1;
        count("cases");
        let gone = |line: &String| {
            pages
                .iter()
                .any(|page| *line == format!("  LETS GO {page}"))
        };
        let (before, after) = at(&stats.last_trace, step).expect("each case has this step");
        if before.iter().any(gone) {
            count("deleted before that step");
            continue;
        }
        if !reached(&stats.last_trace) {
            continue;
        }
        count("reached");
        let how = |step: &&Step| matches!(step, Readable(..) | Placeholder(..) | Hang);
        let how = case.steps.iter().find(how).map(|step| format!("{step:?}"));
        *forms
            .entry(format!("reached {}", how.unwrap_or_default()))
            .or_default() += 1;
        if word.is_some() {
            count("reached with a typed word");
        }
        let mut whys = Vec::new();
        if after.iter().any(gone) {
            count("DELETED");
            whys.push("DELETED: the store let the page go".to_string());
        }
        match end {
            Err(red) => {
                count("RED OF THE JUDGE");
                whys.push(format!("{} {}", red.class, red.why));
            }
            Ok(seen) => {
                let has = |text: &str| word.is_none_or(|word| words_in(text).contains(word));
                let told = |at: &String| {
                    let is = |n: &Notice| matches!(&n.what, What::KeptCopy { at: told, .. } if told.as_str() == at);
                    seen.notices.iter().any(is)
                };
                let lives = seen.store.values().flatten().any(|line| has(&line.text));
                if !lives && !seen.kept.iter().any(|(at, text)| has(text) && told(at)) {
                    count("WORD LOST");
                    whys.push(format!("WORD LOST: {word:?}"));
                }
            }
        }
        if !whys.is_empty() {
            println!("GONE {n} {whys:?} {case:?}");
            if bad.is_empty() {
                println!("    {}", stats.last_trace.join("\n    "));
            }
            bad.push(n);
        }
    }
    // The run prints a line that begins so also for a green test.
    println!("done: GONE SUM {sum:?}");
    for (what, n) in &forms {
        println!("done: GONE FORM {what}: {n}");
    }
    assert!(
        !sum.contains_key("deleted before that step"),
        "a page went too early: {sum:?}"
    );
    assert!(
        !stats.done.contains_key("Holon did nothing"),
        "a word was not typed"
    );
    assert!(
        sum.contains_key("reached with a typed word"),
        "NOT REACHED: {sum:?}"
    );
    assert!(
        sum["reached"] > sum["reached with a typed word"],
        "NOT REACHED: {sum:?}"
    );
    assert!(bad.is_empty(), "{sum:?}");
    forms
}

/// The person deleted all files, and Holon looked at the first one before it
/// listed the vault.
#[test]
fn files_gone_the_first_file_is_taken_in_before_the_listing() {
    let types = Holon("p1", Op::Append, 0);
    let mut all = typed(vec![AllGo], None);
    all.extend(typed(vec![types, AllGo], Some("w7")));
    for go in 0..40 {
        let edit = [Edit(A, Op::Append, 1), Go(go)];
        // A listing is owed or runs when the other files go.
        let deletes = [NewPage("c"), Rest, DeleteFile(C), Go(go)];
        for steps in [&edit[..], &deletes] {
            all.extend(typed([steps, &[AllGo]].concat(), None));
            all.extend(typed([steps, &[types, AllGo]].concat(), Some("w8")));
        }
    }
    never_deleted(all, "AllGo", &["p1", "p2"], |trace| {
        let Some((_, after)) = at(trace, "AllGo") else {
            return false;
        };
        let before_the_list = &after[..first(after, LIST).unwrap_or(after.len())];
        [A, B].iter().any(|file| {
            first(before_the_list, &format!("-> TakeIn({:?})", path(file)))
                .is_some_and(|job| read(&before_the_list[job..], file, "Gone").is_some())
        })
    });
}

/// p2 goes to `d.outline` and p3 has `c.outline` in the other branch of git.
/// In this one p2 has `b.outline`, and p3 is not there.
const OTHER_BRANCH: [Step; 5] = [Rename(B, D), NewPage("c"), Rest, Switch, Rest];

/// A git switch puts another page into the file that showed p2, and brings p2
/// at a third path. Holon reads the first path first.
fn switched(trace: &[String]) -> Option<(&[String], &[String])> {
    let (before, after) = at(trace, "Switch")?;
    let (_, before) = at(before, "Rename")?;
    let there = read(after, C, "Text")?;
    let reads_c_first = read(after, D, "Text").is_none_or(|d| there < d);
    let gone = read(before, B, "Gone")?;
    let listed = before.iter().rposition(|line| line.contains(LIST))?;
    (reads_c_first && gone < listed).then_some((before, after))
}

/// The person renamed a page file that Holon could not read (a cloud drive had
/// only a placeholder of it, or the read hung), and changed the branch of git
/// when it could be read again: its page has a third path there.
/// UNREADABLE60-1987: "a page goes beside a place that cannot be read only
/// after 60 s", so all this takes 30 s.
#[test]
fn files_gone_a_switch_changes_a_file_that_was_listed_and_not_read() {
    let types = Holon("p2", Op::Append, 0);
    let mut all = Vec::new();
    for go in 0..12 {
        let unreadable = [
            Rename(B, C),
            Readable(C, false),
            Wait(30_000),
            Go(go),
            Readable(C, true),
            Switch,
        ];
        all.extend(typed([&OTHER_BRANCH[..], &unreadable].concat(), None));
        let hides = [Rename(B, C), Placeholder(C, true), Wait(30_000), Go(go)];
        let back = [Placeholder("", false), Switch];
        all.extend(typed([&OTHER_BRANCH[..], &hides, &back].concat(), None));
        all.extend(typed(
            [&OTHER_BRANCH[..], &hides, &[types], &back].concat(),
            Some("w8"),
        ));
    }
    let forms = never_deleted(all, "Switch", &["p2"], |trace| {
        switched(trace).is_some_and(|(before, _)| read(before, C, "Text").is_none())
    });
    for form in ["Readable", "Placeholder"] {
        let reached = forms
            .keys()
            .any(|of| of.starts_with(&format!("reached {form}")));
        assert!(reached, "NOT REACHED: {form} {forms:?}");
    }
}

/// The form of
/// `files_gone_a_switch_changes_a_file_that_was_listed_and_not_read`
/// where the read of the file hangs, and with it each listing that reads.
#[test]
fn files_gone_a_switch_changes_a_file_whose_read_hangs() {
    let (mut reached, mut bad) = (BTreeMap::<bool, usize>::new(), Vec::new());
    for org in [false, true] {
        for order in ORDERS {
            for word in [None, Some("w8")] {
                let head = format!("org {org} {order:?} {word:?}");
                let mut files = Files::new(org, order);
                files.start();
                files.rest().expect("the start is at rest");
                for step in OTHER_BRANCH {
                    match step {
                        Rest => _ = files.rest().expect("the branch is at rest"),
                        step => files.step(step),
                    }
                }
                files.step(Rename(B, C));
                files.list_and_read_hang(C, Duration::from_secs(10));
                if word.is_some() {
                    files.step(Holon("p2", Op::Append, 0));
                }
                files.step(Switch);
                files.step(HangEnds(true));
                let end = files.rest();
                let is_there = switched(&files.trace)
                    .is_some_and(|(before, _)| read(before, C, "Text").is_none());
                *reached.entry(org).or_default() += usize::from(is_there);
                let mut whys = Vec::new();
                if first(&files.trace, "  LETS GO p2").is_some() {
                    whys.push("DELETED: the store let the page go".to_string());
                }
                match end {
                    Err(broken) => whys.push(format!("{broken:?}")),
                    Ok(seen) => {
                        let has =
                            |text: &str| word.is_none_or(|word| words_in(text).contains(word));
                        let told = |at: &String| {
                            let is = |n: &Notice| matches!(&n.what, What::KeptCopy { at: told, .. } if told.as_str() == at);
                            seen.notices.iter().any(is)
                        };
                        let lives = seen.store.values().flatten().any(|line| has(&line.text));
                        if !lives && !seen.kept.iter().any(|(at, text)| has(text) && told(at)) {
                            whys.push(format!("WORD LOST: {word:?}"));
                        }
                    }
                }
                println!("done: HANGS reached {is_there} {whys:?} {head}");
                if !whys.is_empty() || !is_there && !reached.values().any(|n| *n > 0) {
                    println!("    {}", files.trace.join("\n    "));
                }
                if !whys.is_empty() {
                    bad.push(head);
                }
            }
        }
    }
    assert!(reached.values().all(|n| *n > 0), "NOT REACHED: {reached:?}");
    assert!(bad.is_empty(), "{bad:?}");
}

/// The person renamed a page file, and directly after Holon listed the vault a
/// git switch put another page into this file and its page at a third path.
#[test]
fn files_gone_a_switch_overwrites_the_file_after_the_listing() {
    let types = Holon("p2", Op::Append, 0);
    let mut all = Vec::new();
    for go in 0..40 {
        let renamed = [Rename(B, C), Go(go)];
        all.extend(typed(
            [&OTHER_BRANCH[..], &renamed, &[Switch]].concat(),
            None,
        ));
        all.extend(typed(
            [&OTHER_BRANCH[..], &renamed, &[types, Switch]].concat(),
            Some("w8"),
        ));
    }
    never_deleted(all, "Switch", &["p2"], |trace| {
        switched(trace).is_some_and(|(before, _)| {
            let taken_in = format!("saves {:?}", path(C));
            read(before, C, "Text").is_some() && first(before, &taken_in).is_none()
        })
    });
}

/// What the person types in Holon, and the word that a kept copy must have.
const TYPED: [(Step, Option<&str>); 5] = [
    (Holon("p2", Op::Append, 0), Some("w7")),
    (Name("p2", "b w8"), Some("w8")),
    (Holon("p2", Op::Field(fields::Field::Keyword), 0), None),
    (
        Holon("p2", Op::Field(fields::Field::Property), 0),
        Some("w7"),
    ),
    (Holon("p2", Op::Add, 0), Some("w7")),
];

/// The person deletes the file of p2, which is right, and types a word into p2
/// in Holon that no file ever had: at each moment until the store lets the page
/// go. The page stays, and the person is asked. Without the word it goes. When
/// the person then says that the page goes, a told copy has the word.
#[test]
fn files_gone_a_word_that_only_holon_has_does_not_go_with_the_file() {
    let deletes = DeleteFile(B);
    let mut moments = vec![("before the file goes", vec![], vec![deletes])];
    moments.push((
        "while the store change of the job is open",
        vec![deletes, ToLanding],
        vec![],
    ));
    for go in 0..12 {
        moments.push(("after a listing", vec![deletes, Wait(1000), Go(go)], vec![]));
    }
    let accept = Answer {
        at: 0,
        accept: true,
        late: false,
    };
    let mut stats = Stats::default();
    let mut sum = BTreeMap::<String, usize>::new();
    let mut bad = Vec::new();
    let mut nth = 0;
    let lets_go = |trace: &[String]| first(trace, "  LETS GO p2").is_some();
    for (when, before, after) in &moments {
        for (n, (types, word)) in TYPED.into_iter().enumerate() {
            for accepts in [false, true] {
                let mut steps = [&before[..], &[types], &after[..], &[Rest]].concat();
                steps.extend(accepts.then_some(accept));
                nth += 1;
                for case in both(cases([steps]), nth % PART, PART) {
                    // No name of an org file shows this title: NEWSORCOPY1987
                    // (b).
                    if case.org && matches!(types, Name(..)) {
                        continue;
                    }
                    let end = stats.run(&case, &case.orders[0]);
                    let step = format!("{types:?}");
                    let (until, then) = at(&stats.last_trace, &step).expect("the step is there");
                    if lets_go(until) {
                        continue;
                    }
                    let (then, answered) = match at(then, "Answer") {
                        Some((then, answered)) => (then, answered),
                        None => (then, &[][..]),
                    };
                    let mut whys = Vec::new();
                    if lets_go(then) {
                        whys.push("DELETED: the page went with the word".to_string());
                    }
                    match end {
                        Err(red) => whys.push(format!("{} {}", red.class, red.why)),
                        Ok(seen) if accepts => {
                            let told = |at: &String| {
                                let is = |n: &Notice| matches!(&n.what, What::KeptCopy { at: told, .. } if told.as_str() == at);
                                seen.notices.iter().any(is)
                            };
                            let has =
                                |text: &str| word.is_none_or(|word| words_in(text).contains(word));
                            if !lets_go(answered) {
                                whys.push("the page stays after the answer".into());
                            }
                            if !seen.kept.iter().any(|(at, text)| has(text) && told(at)) {
                                whys.push(format!("WORD LOST: {word:?}, copies {:?}", seen.kept));
                            }
                        }
                        Ok(seen) => {
                            let asks = |n: &Notice| matches!((&n.about, &n.what), (About::Page(page), What::NoFile(WhyNoFile::GoneWithNews)) if page.id() == "p2");
                            if !seen.notices.iter().any(asks) {
                                whys.push("the person is not asked".into());
                            }
                        }
                    }
                    *sum.entry(format!("{when}, word {n}")).or_default() += 1;
                    if !whys.is_empty() {
                        println!("GONE {when} {whys:?} {case:?}");
                        if bad.is_empty() {
                            println!("    {}", stats.last_trace.join("\n    "));
                        }
                        bad.push(when);
                    }
                }
            }
        }
    }
    let mut goes = 0;
    for case in both(cases([vec![deletes]]), 0, 1) {
        let end = stats.run(&case, &case.orders[0]);
        goes += usize::from(end.is_ok() && lets_go(&stats.last_trace));
    }
    println!(
        "done: GONE SUM {} red, without a word {goes} went, {sum:?}",
        bad.len()
    );
    assert_eq!(sum.len(), 3 * TYPED.len(), "NOT REACHED: {sum:?}");
    assert!(goes > 0, "NOT REACHED: the page never goes");
    assert!(bad.is_empty(), "{} red", bad.len());
}

/// The page of `files_gone_a_switch_takes_a_page_with_a_new_word_in_its_title`
/// is a line again. Its word is not lost, whatever else the judge says.
#[test]
fn files_gone_the_word_in_the_title_of_a_page_that_is_a_line_again_stands_in_a_copy() {
    let mut stats = Stats::default();
    let all = both(
        cases([vec![ToPage("p1", 2), Edit(A, Op::Append, 2), Rest, Switch]]),
        0,
        1,
    );
    let mut lost = Vec::new();
    for case in &all {
        if let Err(red) = stats.run(case, &case.orders[0])
            && (red.class.starts_with("RULES {1,")
                || red.class == "RULES {1}"
                || !red.class.starts_with("RULES"))
        {
            println!(
                "GONE {} {} {case:?}\n    {}",
                red.class,
                red.why,
                red.trace.join("\n    ")
            );
            lost.push(red.class);
        }
    }
    println!("done: GONE SUM {} cases, {} lost", all.len(), lost.len());
    assert!(lost.is_empty(), "{lost:?}");
}

/// NEWSORCOPY1987: "What the file could never hold: the page goes, a kept copy
/// and its notice" and "Holon's own fields never make a copy". The page l3 is a
/// line of a.outline again. A copy stands exactly when its value left the
/// store. A value that the line of the other branch lacks stays in the store,
/// so Holon writes it into the line: the only end that differs from the file of
/// the person.
#[test]
fn files_gone_a_value_of_a_page_that_is_a_line_again_stands_in_the_store_or_in_a_copy() {
    use super::super::format::SHOWN;
    let page = [ToPage("p1", 2)];
    let sets = |key, value| Sets("l3", key, value);
    // The other branch shows another value of the line.
    let other = [sets(SHOWN, "a"), Rest, Switch, Rest];
    let part = sets(SHOWN, "b~v7");
    let stories: [(&str, &str, Vec<Step>); 6] = [
        (
            "no file has a place for it",
            UNHELD,
            [&page[..], &[sets(UNHELD, "v7")]].concat(),
        ),
        (
            "beside a new name",
            UNHELD,
            [&page[..], &[sets(UNHELD, "v7"), Name("l3", "n")]].concat(),
        ),
        (
            "the line has no such value",
            SHOWN,
            [&page[..], &[part]].concat(),
        ),
        (
            "the line has another value",
            SHOWN,
            [&other[..], &page, &[part]].concat(),
        ),
        (
            "a field of Holon",
            "_provenance",
            [&other[..], &page, &[sets("_provenance", "v7")]].concat(),
        ),
        ("a fold", "", [&other[..], &page, &[Fold("l3")]].concat()),
    ];
    let mut sum = BTreeMap::<String, usize>::new();
    let (mut bad, mut written) = (Vec::new(), 0);
    for (what, key, story) in &stories {
        for org in [false, true] {
            // An org file holds a fold.
            if org && *what == "a fold" {
                continue;
            }
            for order in ORDERS {
                let steps = [&[NoHidden, Rest], &story[..], &[Rest, Switch]].concat();
                let mut files = Files::new(org, order);
                let end = files.run(&steps);
                let line = &files.store.mem.blocks[&EntityUri::block("l3")];
                let reached = !line.is_page();
                let of = |value: &Value| value.to_display_string().contains("v7");
                let went = !key.is_empty() && !line.properties.get(*key).is_some_and(of);
                let shown = if org { " :p=b~v7:" } else { " :p=b:" };
                let only_the_value = |red: &str| {
                    let lines = red.strip_prefix("[(3, \"not as the person left it: p1 has ");
                    let lines =
                        lines.and_then(|red| red.strip_suffix("\")]")?.split_once(", wanted "));
                    lines.is_some_and(|(is, wanted)| {
                        is.matches(shown).count() == 1 && is.replace(shown, "") == wanted
                    })
                };
                let copied = files
                    .stands
                    .iter()
                    .any(|n| matches!(n.what, What::KeptCopy { .. }));
                let (why, copies) = match end {
                    Err(broken)
                        if *what == "the line has no such value"
                            && !went
                            && !copied
                            && only_the_value(&format!("{broken:?}")) =>
                    {
                        written += 1;
                        (None, Vec::new())
                    }
                    Err(broken) => (Some(format!("{broken:?}")), Vec::new()),
                    Ok(seen) => {
                        let copies =
                            Vec::from_iter(seen.notices.iter().filter_map(|n| match &n.what {
                                What::KeptCopy { at, lost, .. } => {
                                    let text = seen
                                        .kept
                                        .get(at.as_str())
                                        .is_some_and(|text| text.contains("v7"));
                                    Some(text || lost.iter().any(|loss| loss.value.contains("v7")))
                                }
                                _ => None,
                            }));
                        let wants = Vec::from_iter(went.then_some(true));
                        (
                            (copies != wants).then(|| "not in a copy, or a needless copy".into()),
                            copies,
                        )
                    }
                };
                let kind =
                    format!("{what}, org {org}: a line {reached}, went {went}, copies {copies:?}");
                if why.is_some() || !reached {
                    println!("GONE {kind} {why:?} {steps:?} {order:?}");
                    if !bad.contains(&kind) {
                        println!("    {}", files.trace.join("\n    "));
                    }
                    bad.push(kind.clone());
                }
                *sum.entry(kind).or_default() += 1;
            }
        }
    }
    println!("done: GONE SUM {sum:#?}, {written} written into the line");
    assert_eq!(
        written,
        2 * ORDERS.len(),
        "NOT REACHED: the value in the line"
    );
    for end in ["went true", "went false"] {
        assert!(
            sum.keys().any(|kind| kind.contains(end)),
            "NOT REACHED: {end}, {sum:?}"
        );
    }
    assert!(bad.is_empty(), "{sum:#?}");
}

/// What a person or Holon changes in p2, the word of it, and whether a file of
/// this format can hold it. `None`: the field is Holon's own.
#[expect(clippy::type_complexity, reason = "the columns of one table")]
const KINDS: [(Step, &str, fn(bool) -> Option<bool>); 9] = [
    (Holon("p2", Op::Append, 0), "w7", |_| Some(true)),
    (Holon("p2", Op::Add, 0), "w7", |_| Some(true)),
    (
        Holon("p2", Op::Field(fields::Field::Keyword), 0),
        "",
        |_| Some(true),
    ),
    (
        Holon("p2", Op::Field(fields::Field::Property), 0),
        "w7",
        |_| Some(true),
    ),
    (Name("p2", "b w8"), "w8", |org| Some(!org)),
    (Name("p2", "w8"), "w8", |_| Some(true)),
    (Sets("p2", super::super::format::UNHELD, "v7"), "v7", |_| {
        Some(false)
    }),
    (Sets("p2", "_provenance", "v7"), "v7", |_| None),
    // FOLDNOCOPY1987: a fold alone makes no kept copy.
    (Fold("l4"), "", |_| None),
];

/// NEWSORCOPY1987: "What came into Holon since the last sync: question, the
/// page stays. What the file could never hold: the page goes, a kept copy and
/// its notice." and "Holon's own fields never make a copy". Each kind of
/// content at each moment, in both formats.
#[test]
fn files_gone_news_is_asked_and_what_no_file_can_hold_goes_into_a_copy() {
    let deletes = DeleteFile(B);
    let mut moments = vec![
        ("before the last sync", vec![], vec![Rest, deletes]),
        ("after the last sync", vec![], vec![deletes]),
        (
            "while the store change of the job is open",
            vec![deletes, ToLanding],
            vec![],
        ),
    ];
    for go in 0..12 {
        moments.push(("after a listing", vec![deletes, Wait(1000), Go(go)], vec![]));
    }
    let lets_go = |trace: &[String]| first(trace, "  LETS GO p2").is_some();
    let mut stats = Stats::default();
    let mut sum = BTreeMap::<String, usize>::new();
    let mut bad = BTreeMap::<String, usize>::new();
    for (when, before, after) in &moments {
        for (types, word, holds) in KINDS {
            // The new name moves the file, so there is no b.outline to delete.
            if *when == "before the last sync" && types == Name("p2", "w8") {
                continue;
            }
            let steps = [
                &[NoHidden, Rest],
                &before[..],
                &[types],
                &after[..],
                &[Rest],
            ]
            .concat();
            for case in cases([steps]) {
                // An org file holds a fold.
                if case.org && matches!(types, Fold(_)) {
                    continue;
                }
                let end = stats.run(&case, &case.orders[0]);
                let (until, then) =
                    at(&stats.last_trace, &format!("{types:?}")).expect("the step is there");
                if lets_go(until) {
                    continue;
                }
                let wants = match holds(case.org) {
                    Some(true) if *when != "before the last sync" => "asked",
                    Some(false) => "copy",
                    _ => "goes",
                };
                let kind = format!("{when}, {types:?}, org {}, {wants}", case.org);
                *sum.entry(kind.clone()).or_default() += 1;
                let why = match end {
                    Err(red) => Some(format!("{} {}", red.class, red.why)),
                    Ok(seen) => {
                        let asked = seen.notices.iter().any(|n| {
                            matches!((&n.about, &n.what), (About::Page(page), What::NoFile(WhyNoFile::GoneWithNews)) if page.id() == "p2")
                        });
                        let copies =
                            Vec::from_iter(seen.notices.iter().filter_map(|n| match &n.what {
                                What::KeptCopy { at, lost, .. } => {
                                    let text = seen
                                        .kept
                                        .get(at.as_str())
                                        .is_some_and(|text| words_in(text).contains(word));
                                    Some(text || lost.iter().any(|loss| loss.value == word))
                                }
                                _ => None,
                            }));
                        let is = match (lets_go(then), asked, &copies[..]) {
                            (false, true, []) => "asked",
                            (true, false, [true]) => "copy",
                            (true, false, []) => "goes",
                            _ => "none of the three",
                        };
                        (is != wants).then(|| {
                            format!(
                                "{is}: went {}, asked {asked}, copies {copies:?}",
                                lets_go(then)
                            )
                        })
                    }
                };
                if let Some(why) = why {
                    println!("GONE {kind}: {why} {case:?}");
                    if bad.is_empty() {
                        println!("    {}", stats.last_trace.join("\n    "));
                    }
                    *bad.entry(kind).or_default() += 1;
                }
            }
        }
    }
    println!("done: GONE SUM {sum:?}\ndone: GONE RED {bad:?}");
    let reached = |what: &str| sum.keys().any(|kind| kind.ends_with(what));
    assert!(
        ["asked", "copy", "goes"].into_iter().all(reached),
        "NOT REACHED: {sum:?}"
    );
    assert!(
        moments
            .iter()
            .all(|(when, ..)| sum.keys().any(|kind| kind.starts_with(when))),
        "NOT REACHED: {sum:?}"
    );
    assert!(bad.is_empty(), "{bad:?}");
}

/// PAGELOST1987: "The own file of a page stays but names another page: no
/// PageLost. The take-in of that file writes `NoFile(Q) { Replaced }`". Also
/// when Holon was off as the other file came to the path.
#[test]
fn files_gone_another_page_is_put_over_a_file_while_holon_is_off() {
    for org in [false, true] {
        for order in ORDERS {
            let seen = Files::new(org, order)
                .run(&[Rename(B, A), Crash(0), Rest])
                .expect("the rules hold");
            assert!(
                ["p1", "p2"]
                    .iter()
                    .all(|page| seen.store.contains_key(*page)),
                "{:?}",
                seen.store
            );
            let asked = |n: &Notice| matches!((&n.about, &n.what), (About::Page(page), What::NoFile(WhyNoFile::Replaced { .. })) if page.id() == "p1");
            assert_eq!(
                seen.notices.iter().filter(|n| asked(n)).count(),
                1,
                "{:?}",
                seen.notices
            );
        }
    }
}

/// NEWSORCOPY1987: "What the file could never hold: the page goes, a kept copy
/// and its notice." A page whose file had all of it goes without a copy.
#[test]
fn files_gone_a_page_has_a_copy_exactly_when_its_file_could_not_hold_all() {
    let mut stats = Stats::default();
    for case in both(cases([vec![DeleteFile(B), Rest]]), 0, 1) {
        let end = stats.run(&case, &case.orders[0]);
        let trace = stats.last_trace.join("\n    ");
        let seen =
            end.unwrap_or_else(|red| panic!("{} {} {case:?}\n    {trace}", red.class, red.why));
        assert!(
            first(&stats.last_trace, "  LETS GO p2").is_some(),
            "{case:?}\n    {trace}"
        );
        let copies = seen
            .notices
            .iter()
            .filter(|n| matches!(n.what, What::KeptCopy { .. }))
            .count();
        assert_eq!(
            copies,
            usize::from(!case.steps.contains(&NoHidden)),
            "{case:?}\n    {trace}"
        );
    }
}

/// UNREADABLE60-1987: "a page goes beside a place that cannot be read only
/// after 60 s", "no new start by a new stamp or by another unreadable file".
/// The person deleted the file of p2, and a new file that nobody can read is
/// there since before.
#[test]
fn files_gone_a_page_goes_sixty_seconds_after_its_file_beside_an_unreadable_one() {
    let mut stats = Stats::default();
    let mut bad = Vec::new();
    for other in [None, Some(Rest), Some(Readable(D, false))] {
        let mut steps = vec![
            CopyFile(A, C),
            CopyFile(A, D),
            Readable(C, false),
            Rest,
            DeleteFile(B),
        ];
        steps.extend([Wait(30_000)].into_iter().chain(other));
        steps.push(Rest);
        for case in both(cases([steps]), 0, 1) {
            let end = stats.run(&case, &case.orders[0]);
            let (_, after) = at(&stats.last_trace, "DeleteFile").expect("each case deletes it");
            let seconds = |line: &str| {
                let (time, _) = line.trim_start().split_once("s ")?;
                time.parse::<f64>().ok()
            };
            let begins = seconds(&after[0]).expect("a step has its time");
            let goes = first(after, "  LETS GO p2");
            let went = goes.map(|n| {
                after[..n]
                    .iter()
                    .rev()
                    .find_map(|line| seconds(line))
                    .expect("a call has its time")
                    - begins
            });
            println!(
                "done: SIXTY {went:?} {:?} {case:?}",
                end.as_ref().map(|_| ()).map_err(|red| &red.class)
            );
            if !went.is_some_and(|after| (60.0..75.0).contains(&after)) {
                if bad.is_empty() {
                    println!("    {}", stats.last_trace.join("\n    "));
                }
                bad.push((went, case));
            }
        }
    }
    assert!(bad.is_empty(), "{} cases: {:?}", bad.len(), bad[0]);
}

/// OLDCOPY1987: "the copy gets the page only when no other file has it any
/// more, with the full proof of a deletion". The person deletes the page file:
/// after the listing the copy is its file, and nothing is told.
#[test]
fn files_gone_a_copy_gets_the_page_of_a_file_that_was_deleted() {
    let mut stats = Stats::default();
    let all = both(
        cases([vec![CopyFile(B, C), Rest, DeleteFile(B), Rest]]),
        0,
        1,
    );
    assert!(!all.is_empty());
    for case in &all {
        let end = stats
            .run(case, &case.orders[0])
            .map(|_| ())
            .map_err(|red| red.class);
        let (_, after) = at(&stats.last_trace, "DeleteFile").expect("the step is there");
        let took = first(
            after,
            &format!("saves {:?} folder Some(\"\") {{}} waits []", path(C)),
        )
        .is_some();
        let told = first(after, "CAME ").is_some();
        assert!(
            took && !told && end.is_ok(),
            "took {took} told {told} {end:?} {case:?}\n    {}",
            stats.last_trace.join("\n    ")
        );
    }
}

/// OLDCOPY1987: "the copy gets the page only when no other file has it any
/// more, with the full proof of a deletion". A program saves the page file with
/// a delete and a new file 0.3 s later: the page stays with its path, and
/// nothing new is told.
#[test]
fn files_gone_a_copy_does_not_take_the_page_of_a_file_that_is_back_at_once() {
    let mut stats = Stats::default();
    let (mut there, mut bad) = (0, 0);
    let all = cases((0..12).map(Go).chain([Wait(300)]).map(|then| {
        vec![
            CopyFile(B, C),
            Rest,
            DeleteFile(B),
            then,
            CopyFile(C, B),
            Rest,
        ]
    }));
    let all = both(all, 0, 1);
    for case in &all {
        let end = stats.run(case, &case.orders[0]);
        let (before, after) =
            at(&stats.last_trace, &format!("{:?}", CopyFile(C, B))).expect("the step is there");
        let (_, between) = at(before, "DeleteFile").expect("the step is there");
        if read(between, B, "Gone").is_none() || first(between, "s Due").is_some() {
            continue;
        }
        there += 1;
        let takes = format!("saves {:?} folder Some(\"\") {{}} waits []", path(C));
        let took = first(between, &takes).or(first(after, &takes)).is_some();
        // The refusal of the copy is told again when its home is back.
        let is_new = |line: &&String| line.contains("CAME ") && !before.contains(line);
        let told = between.iter().chain(after).find(is_new).is_some();
        if took || told || end.is_err() {
            println!(
                "GONE took {took} told {told} {:?} {case:?}",
                end.map(|_| ()).map_err(|red| red.class)
            );
            if bad == 0 {
                println!("    {}", stats.last_trace.join("\n    "));
            }
            bad += 1;
        }
    }
    println!(
        "done: GONE SUM {} cases, {there} reached the state, {bad} of them red",
        all.len()
    );
    assert!(
        there > 0,
        "NOT REACHED: no look saw the file gone before it was back"
    );
    assert_eq!(bad, 0, "the copy took the page");
}

/// UNREADABLE60-1987: "The copy names the unreadable file as the place where
/// the page may still be.", also after a start, and "the copy stays, its notice
/// says that the page is back". The person deleted the file of p2 beside a new
/// file that nobody can read, and that one shows p2 as it can be read again.
#[test]
fn files_gone_a_page_comes_back_from_the_file_that_its_copy_names() {
    let gone = vec![CopyFile(B, C), Readable(C, false), DeleteFile(B), Rest];
    let back = [&gone[..], &[Readable(C, true), Rest]].concat();
    let after_a_start = [&gone[..], &[Crash(0), Rest]].concat();
    let may_be_in = PageOfCopy::MayBeIn(UnreadPlace::File(path(C)));
    let wants = [
        (gone, may_be_in.clone()),
        (after_a_start, may_be_in),
        (back, PageOfCopy::IsBack),
    ];
    let mut stats = Stats::default();
    let mut bad = Vec::new();
    for (steps, wanted) in wants {
        for case in both(cases([steps]), 0, 1) {
            let end = stats.run(&case, &case.orders[0]);
            let went = first(&stats.last_trace, "  LETS GO p2").is_some();
            let is = end
                .map_err(|red| format!("{} {}", red.class, red.why))
                .map(|seen| {
                    let copies = seen.notices.iter().filter_map(|n| match &n.what {
                        What::KeptCopy { page, .. } => Some(page.clone()),
                        _ => None,
                    });
                    (Vec::from_iter(copies), seen.store.contains_key("p2"))
                });
            let lives = wanted == PageOfCopy::IsBack;
            if !went || is != Ok((vec![Some(wanted.clone())], lives)) {
                println!("GONE wants {wanted:?}: went {went}, {is:?} {case:?}");
                if bad.is_empty() {
                    println!("    {}", stats.last_trace.join("\n    "));
                }
                bad.push(case);
            }
        }
    }
    println!("done: GONE SUM {} red", bad.len());
    assert!(bad.is_empty(), "{} cases: {:?}", bad.len(), bad[0]);
}

/// p1, p2 and the new page `c`, at rest, and then in the order p2, c, p1 when a
/// person moves p1 behind the others in Holon.
fn three_pages(org: bool, order: &[usize], moves: bool) -> Files {
    let mut files = Files::new(org, order);
    files.start();
    files.rest().expect("the start is at rest");
    files.step(NewPage("c"));
    files.rest().expect("the new page gets its file");
    if moves {
        let before = pages_below(&files.store.mem, &root());
        files.step(PageLast("p1"));
        let after = pages_below(&files.store.mem, &root());
        assert!(super::judge::other_order(&before, &after), "{after:?}");
        files.rest().expect("a person can move a page");
        assert_eq!(
            pages_below(&files.store.mem, &root()),
            after,
            "Holon moved it back"
        );
    }
    files
}

/// OLDCOPY1987: a page goes only "with the full proof of a deletion", which
/// takes a second and a listing. A git switch changes `a.outline`, takes
/// `b.outline` away and brings it back within a second: p2 never leaves the
/// store, and all pages stand as before, also where a person had moved one.
#[test]
fn files_gone_a_switch_brings_a_file_back_at_once_and_its_page_keeps_its_place() {
    let (mut there, mut all) = (0, 0);
    for org in [false, true] {
        for order in ORDERS {
            for (moves, go) in (0..12).flat_map(|go| [(false, go), (true, go)]) {
                let head = format!("org {org} {order:?} moves {moves} go {go}");
                let mut files = three_pages(org, order, moves);
                let was = pages_below(&files.store.mem, &root());
                let begin = files.now.awake;
                files.step(DeleteFile(B));
                files.step(Edit(A, Op::Append, 1));
                files.step(Go(go));
                let at_once = files.now.awake - begin < Duration::from_secs(1);
                files.step(BringBack);
                all += 1;
                let rest = files.rest();
                let trace = files.trace.join("\n    ");
                assert!(rest.is_ok(), "{head}: {:?}\n    {trace}", rest.err());
                if !at_once {
                    continue;
                }
                let (before, _) = at(&files.trace, "BringBack").expect("the step is there");
                let (_, between) = at(before, "DeleteFile").expect("the step is there");
                there += usize::from(read(between, B, "Gone").is_some());
                assert!(
                    !files.let_go.contains("p2"),
                    "{head}: p2 left the store\n    {trace}"
                );
                assert_eq!(
                    pages_below(&files.store.mem, &root()),
                    was,
                    "{head}\n    {trace}"
                );
            }
        }
    }
    println!("done: GONE PLACE {all} cases, in {there} a look saw the file gone");
    assert!(
        there > 0,
        "NOT REACHED: no look saw the file gone before it was back"
    );
}

/// PLACEOFBACKPAGE1987: "a file that comes back after its page went makes the
/// page again at the first level", and its place is gone. The file is away for
/// so long that the page went with its proof: 5 s without a lock file of git,
/// or 2 hours. The page has its id again, so the links to it hold.
#[test]
fn files_gone_a_page_whose_file_is_back_after_its_proof_has_its_id_and_not_its_place() {
    let mut places = BTreeMap::<String, usize>::new();
    for away in [5_000, 7_200_000] {
        let mut went = 0;
        for org in [false, true] {
            for order in ORDERS {
                let head = format!("org {org} {order:?} away {away}");
                let mut files = three_pages(org, order, false);
                files.step(DeleteFile(B));
                files.step(Wait(away));
                if !files.let_go.contains("p2") {
                    *places.entry(format!("{away} ms: never left")).or_default() += 1;
                    continue;
                }
                went += 1;
                files.step(BringBack);
                let rest = files.rest();
                let trace = files.trace.join("\n    ");
                assert!(rest.is_ok(), "{head}: {:?}\n    {trace}", rest.err());
                let is = pages_below(&files.store.mem, &root());
                assert!(
                    is.contains(&EntityUri::block("p2")),
                    "{head}: {is:?}\n    {trace}"
                );
                let counted = files.excused.get(super::judge::ORDER_WENT).copied();
                let at = is.iter().position(|page| page.id() == "p2");
                *places
                    .entry(format!("{away} ms: place {at:?}, counted {counted:?}"))
                    .or_default() += 1;
            }
        }
        assert!(went > 0, "NOT REACHED: {away} ms are too short, {places:?}");
    }
    println!("done: GONE PLACE {places:?}");
}

const LOCK: &str = "/repo/.git/index.lock";

/// Lets Holon work for this time; the seconds until the store let page p2 go.
fn p2_goes_within(files: &mut Files, time: Duration) -> Option<f64> {
    let begin = files.now.awake;
    let p2 = EntityUri::block("p2");
    for _ in 0..STEP_GUARD {
        let past = files.now.awake - begin;
        if !files.store.mem.is_live(&p2) {
            return Some(past.as_secs_f64());
        }
        if past >= time {
            return None;
        }
        files.do_go(1);
    }
    panic!("no end: {:#?}", files.trace);
}

/// SWITCHRUNS60-1987: "the sign of a running git or jj holds a deletion". A git
/// switch takes the file of a page away, and 5 seconds later it brings the page
/// at another path. The lock of git is there from before the first file until
/// after the last one (measured with git 2.56 and jj 0.48).
#[test]
fn files_gone_a_switch_pauses_between_two_files() {
    // Without a file and without an answer of git, the page goes in the pause.
    let mut goes_without_the_lock = 0;
    for org in [false, true] {
        for order in ORDERS {
            for by_folder in [false, true] {
                for lock in [Some(LOCK.to_string()), None] {
                    let head = format!("org {org} {order:?} by_folder {by_folder} {lock:?}");
                    let mut files = Files::new(org, order);
                    files.start();
                    files.rest().expect("the start is at rest");
                    files.by_folder = by_folder;
                    files.disk.lock = lock.clone();
                    files.step(DeleteFile(B));
                    let goes = p2_goes_within(&mut files, Duration::from_secs(5));
                    if lock.is_none() {
                        goes_without_the_lock += usize::from(goes.is_some());
                        continue;
                    }
                    let trace = files.trace.join("\n    ");
                    assert!(
                        goes.is_none(),
                        "{head}: the page went in the pause\n    {trace}"
                    );
                    files.step(BringBack);
                    files.step(Rename(B, D));
                    files.disk.lock = None;
                    let rest = files.rest();
                    let trace = files.trace.join("\n    ");
                    assert!(rest.is_ok(), "{head}: {:?}\n    {trace}", rest.err());
                    assert!(
                        files.store.mem.is_live(&EntityUri::block("p2")),
                        "{head}\n    {trace}"
                    );
                    assert_eq!(
                        files.page_at(D).as_deref(),
                        Some("p2"),
                        "{head}\n    {trace}"
                    );
                }
            }
        }
    }
    println!("done: GONE without the lock the page went in {goes_without_the_lock} cases");
    assert!(
        goes_without_the_lock > 0,
        "NOT REACHED: 5 s are too short to lose a page"
    );
}

/// The person deleted a page file while git ran: the page goes when the lock
/// went.
#[test]
fn files_gone_a_deletion_beside_a_switch_counts_after_it() {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            files.start();
            files.rest().expect("the start is at rest");
            files.disk.lock = Some(LOCK.to_string());
            files.step(DeleteFile(B));
            let goes = p2_goes_within(&mut files, Duration::from_secs(5));
            assert!(goes.is_none(), "{:#?}", files.trace);
            files.disk.lock = None;
            let goes = p2_goes_within(&mut files, Duration::from_secs(15));
            let trace = files.trace.join("\n    ");
            assert!(
                goes.is_some(),
                "org {org} {order:?}: the page stays\n    {trace}"
            );
            let rest = files.rest();
            assert!(
                rest.is_ok(),
                "org {org} {order:?}: {:?}\n    {trace}",
                rest.err()
            );
        }
    }
}

/// The lock file stays. The file of p2 goes, and 40 seconds later this happens;
/// p2 goes so long after it. SWITCHRUNS60-1987: "The notice names the lock
/// file".
fn p2_goes_beside_a_lock_that_stays(then: Step, seconds: std::ops::Range<f64>) {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            files.start();
            files.step(NewPage("c"));
            files.rest().expect("the new page is at rest");
            files.disk.lock = Some(LOCK.to_string());
            files.step(DeleteFile(B));
            let early = p2_goes_within(&mut files, Duration::from_secs(40));
            files.step(then);
            let goes = p2_goes_within(&mut files, Duration::from_secs(100));
            println!("done: SWITCH {then:?} org {org} {order:?}: {early:?}, {goes:?}");
            let trace = files.trace.join("\n    ");
            assert!(
                early.is_none(),
                "org {org} {order:?}: it went after {early:?} s\n    {trace}"
            );
            assert!(
                goes.is_some_and(|goes| seconds.contains(&goes)),
                "org {org} {order:?}: it went {goes:?} s after {then:?}\n    {trace}"
            );
            let seen = files
                .rest()
                .unwrap_or_else(|red| panic!("{red:?}\n    {trace}"));
            let names = Some(PageOfCopy::MayBeIn(UnreadPlace::LockFile(LOCK.into())));
            let told =
                |n: &Notice| matches!(&n.what, What::KeptCopy { page, .. } if *page == names);
            assert!(
                seen.notices.iter().any(told),
                "org {org} {order:?}: {:?}",
                seen.notices
            );
        }
    }
}

/// SWITCHRUNS60-1987: "it ends like the row UNREADABLE60: 60 s", "typing in
/// another page does not start it again". Git was killed, so its lock stays.
#[test]
fn files_gone_a_lock_that_stays_holds_a_page_for_sixty_seconds() {
    p2_goes_beside_a_lock_that_stays(Edit(A, Op::Append, 0), 20.0..35.0);
}

/// SWITCHRUNS60-1987: "counted from the last file that WENT in the vault (a
/// long switch goes on taking files away)".
#[test]
fn files_gone_a_long_switch_holds_a_page_until_sixty_seconds_after_its_last_file() {
    p2_goes_beside_a_lock_that_stays(DeleteFile(C), 60.0..75.0);
}

/// A file that nobody can read stands beside three page files: a new one, or
/// one that Holon read before.
fn beside_one_that_nobody_can_read() -> Vec<Vec<Step>> {
    let new = |hide: Step| vec![NewPage("c"), Rest, NewFile(D, Some("n1")), hide, Rest];
    let known = |hide: Step| vec![NewPage("c"), NewPage("d"), Rest, hide, Rest];
    vec![
        new(Placeholder(D, true)),
        new(Readable(D, false)),
        known(Placeholder(D, true)),
        known(Readable(D, false)),
        vec![
            NewPage("c"),
            NewPage("d"),
            Rest,
            Rename(D, "f/d.outline"),
            Rest,
            Closed("f", true),
            Rest,
        ],
    ]
}

/// The files that the one notice names, or none without the notice.
fn went_together(seen: &Seen) -> Vec<Vec<String>> {
    let files = seen.notices.iter().filter_map(|n| match &n.what {
        What::GoneTogether { files, .. } => {
            Some(files.iter().map(|f| f.as_str().to_string()).collect())
        }
        _ => None,
    });
    files.collect()
}

fn kept_copies(seen: &Seen) -> usize {
    seen.notices
        .iter()
        .filter(|n| matches!(n.what, What::KeptCopy { .. }))
        .count()
}

/// Each case, with what is wrong in its end.
fn no_wrong_end(all: Vec<Case>, wrong: impl Fn(&Case, &Seen, &[String]) -> Option<String>) {
    let mut stats = Stats::default();
    let (mut bad, sum) = (0, all.len());
    for case in all {
        let end = stats.run(&case, &case.orders[0]);
        let why = match &end {
            Ok(seen) => wrong(&case, seen, &stats.last_trace),
            Err(red) => Some(format!("{} {}", red.class, red.why)),
        };
        if let Some(why) = why {
            println!("GONE WHY {why} {case:?}");
            if bad == 0 {
                println!("    {}", stats.last_trace.join("\n    "));
            }
            bad += 1;
        }
    }
    println!("done: GONE SUM {sum} cases, {bad} of them red");
    assert_eq!(bad, 0, "of {sum} cases");
}

/// ALLREADABLE1987: "The mark 'all files went' is set when no file that Holon
/// can read is left, whatever unread or unreadable places there are. Every page
/// stays, with the one question. This wins over the 60 s: a marked page never
/// goes by time." A drive goes away and leaves one file that nobody can read,
/// and comes back.
#[test]
fn files_gone_all_that_can_be_read_go_beside_one_that_nobody_can_read() {
    let mut all = Vec::new();
    for before in beside_one_that_nobody_can_read() {
        for away in [70_000, 7_200_000] {
            let gone = [&before[..], &[AllGo, Wait(away), Rest]].concat();
            let back = [&gone[..], &[BringBack, BringBack, BringBack, Rest]].concat();
            all.extend(cases([gone, back]));
        }
    }
    no_wrong_end(all, |case, seen, trace| {
        let is_back = case.steps.contains(&BringBack);
        let files = [A, B, C].map(String::from);
        let wanted = if is_back {
            vec![]
        } else {
            vec![files.to_vec()]
        };
        let told = went_together(seen);
        let live = ["p1", "p2", "p3"].map(|page| seen.store.contains_key(page));
        let homes = files.each_ref().map(|file| seen.files.contains_key(file));
        let went = first(trace, "  LETS GO ").is_some();
        let copies = kept_copies(seen);
        (told != wanted || live != [true; 3] || homes != [is_back; 3] || went || copies != 0).then(
            || {
                format!(
                    "told {told:?}, live {live:?}, files {homes:?}, went {went}, copies {copies}"
                )
            },
        )
    });
}

/// ALLREADABLE1987: "The mark 'all files went' is set when no file that Holon
/// can read is left, whatever unread or unreadable places there are." The look
/// at the new text of b hangs, and a goes; then a is back.
#[test]
fn files_gone_together_beside_a_look_that_hangs() {
    let shift = Shift {
        at: 6,
        count: 1,
        to: 3,
    };
    let gone = vec![ShiftIn(B, shift), Hang, Rest, DeleteFile(A), Rest];
    let back = [&gone[..], &[BringBack, Rest]].concat();
    let all = [gone, back].into_iter().flat_map(|steps| {
        [false, true].map(|org| Case {
            org,
            merges: true,
            orders: vec![vec![1, 7, 99, 6, 2, 5, 99]],
            steps: steps.clone(),
        })
    });
    no_wrong_end(all.collect(), |case, seen, _| {
        let is_back = case.steps.contains(&BringBack);
        let wanted = if is_back {
            vec![]
        } else {
            vec![vec![A.to_string()]]
        };
        let live = ["p1", "p2"].map(|page| seen.store.contains_key(page));
        let told = went_together(seen);
        (live != [true; 2] || told != wanted).then(|| format!("live {live:?}, told {told:?}"))
    });
}

/// UNREADABLE60-1987: only one of three files goes beside such a file. Its page
/// goes, after 60 seconds when the other file can have it.
#[test]
fn files_gone_one_of_three_goes_beside_one_that_nobody_can_read() {
    let all = beside_one_that_nobody_can_read().into_iter();
    let all = cases(all.map(|before| [&before[..], &[DeleteFile(B), Wait(75_000), Rest]].concat()));
    no_wrong_end(all, |_, seen, _| {
        let live = ["p1", "p2", "p3"].map(|page| seen.store.contains_key(page));
        let told = went_together(seen);
        (live != [true, false, true] || !told.is_empty())
            .then(|| format!("live {live:?}, told {told:?}"))
    });
}

/// ALLGONE1987: the person deletes one file after the other, and each page is
/// gone before the next file goes. Only the page of the last file that can be
/// read stays, as in a vault with one file.
#[test]
fn files_gone_one_after_the_other_beside_one_that_nobody_can_read() {
    let all = beside_one_that_nobody_can_read().into_iter().map(|before| {
        let each = [A, B, C].map(|file| [DeleteFile(file), Wait(75_000), Rest]);
        [&before[..], &each.concat()].concat()
    });
    no_wrong_end(cases(all), |_, seen, _| {
        let live = ["p1", "p2", "p3"].map(|page| seen.store.contains_key(page));
        let told = went_together(seen);
        (live != [false, false, true] || told != [[C]])
            .then(|| format!("live {live:?}, told {told:?}"))
    });
}

/// ALLREADABLE1987: "Pages whose file is not back yet must stay under the mark
/// until their own file is back or the person answers, and not go by the normal
/// proof because 'at least one file stands' now." The files of a drive come
/// back one by one, with and without a file that nobody can read.
#[test]
fn files_gone_the_drive_comes_back_in_parts() {
    let mut all = Vec::new();
    let alone = vec![NewPage("c"), Rest];
    for before in beside_one_that_nobody_can_read().into_iter().chain([alone]) {
        for gap in [2_000, 180_000] {
            let mut steps = [&before[..], &[AllGo, Rest]].concat();
            for _ in 0..3 {
                steps.extend([BringBack, Wait(gap)]);
                all.push([&steps[..], &[Rest]].concat());
            }
        }
        let one = [&before[..], &[AllGo, Rest, BringBack, Wait(180_000)]].concat();
        all.push([&one[..], &[Crash(0), Wait(180_000), Rest]].concat());
        all.push([&one[..], &[DeletePage("p1"), Wait(180_000), Rest]].concat());
    }
    no_wrong_end(cases(all), |case, seen, trace| {
        let answered = case.steps.contains(&DeletePage("p1"));
        let pages = [(A, "p1"), (B, "p2"), (C, "p3")];
        let back = case.steps.iter().filter(|step| **step == BringBack).count();
        let there = pages
            .iter()
            .filter(|(file, _)| seen.files.contains_key(*file))
            .count();
        let live = pages.map(|(_, page)| seen.store.contains_key(page));
        let away = pages
            .iter()
            .filter(|(file, page)| !seen.files.contains_key(*file) && !(answered && *page == "p1"));
        let away = Vec::from_iter(away.map(|(file, _)| file.to_string()));
        let wanted = if away.is_empty() { vec![] } else { vec![away] };
        let told = went_together(seen);
        let went = first(trace, "  LETS GO ").is_some();
        (there != back || live != [!answered, true, true] || told != wanted || went).then(|| {
            format!("back {back}, files {there}, live {live:?}, told {told:?}, went {went}")
        })
    });
}

/// `Files::run` begins with a start.
fn goes_on(files: &mut Files, steps: &[Step]) -> Result<Seen, judge::Broken> {
    for step in steps {
        match step {
            Rest => _ = files.rest()?,
            step => files.step(*step),
        }
    }
    files.rest()
}

/// The person deletes p2 while all files are away. ALLGONE1987: "after each the
/// notice goes and the state ends", and "a page that Holon deleted has no file"
/// (`round-2.md`), so its file goes when it is back. `end`: what comes after
/// the deletion. Gives the files after it.
fn p2_deleted_while_away(before: &[Step], end: &[Step], order: &[usize], org: bool) -> Files {
    let steps = [before, &[AllGo, Rest, DeletePage("p2"), Rest]].concat();
    let mut files = Files::new(org, order);
    let seen = files.run(&steps);
    let trace = files.trace.join("\n");
    let seen = seen.unwrap_or_else(|red| panic!("{order:?} {org} {before:?}: {red:?}\n{trace}"));
    assert!(!seen.store.contains_key("p2"), "not deleted\n{trace}");
    let named = went_together(&seen).concat();
    assert!(
        !named.is_empty() && !named.contains(&B.to_string()),
        "told {named:?}\n{trace}"
    );
    let seen = goes_on(&mut files, end);
    let trace = files.trace.join("\n");
    let seen =
        seen.unwrap_or_else(|red| panic!("{order:?} {org} {before:?} {end:?}: {red:?}\n{trace}"));
    let is_back = seen.store.contains_key("p2") || seen.files.contains_key(B);
    assert!(
        !is_back,
        "{order:?} {org} {before:?} {end:?}: p2 is back\n{trace}"
    );
    files
}

/// Nothing knows of p2 after its file was back and went, and the others live.
fn p2_stays_deleted(befores: &[Vec<Step>], end: &[Step]) {
    for before in befores {
        for (order, org) in ORDERS
            .into_iter()
            .flat_map(|order| [(order, false), (order, true)])
        {
            let files = p2_deleted_while_away(before, end, order, org);
            let trace = files.trace.join("\n");
            let came = trace.matches(" STEP BringBack").count();
            assert_eq!(
                came,
                end.iter().filter(|step| **step == BringBack).count(),
                "NOT REACHED"
            );
            let disk = &files.records.disk;
            let knows = disk.no_file.iter().any(|row| row.page.id() == "p2")
                || disk.files.iter().any(|row| row.page.id() == "p2")
                || disk
                    .gone_together
                    .pages
                    .keys()
                    .any(|page| page.id() == "p2");
            assert!(
                !knows,
                "{order:?} {org} {before:?} {end:?}: never ends\n{trace}"
            );
            for page in ["p1", "p3"] {
                assert!(
                    files.store.mem.is_live(&EntityUri::block(page)),
                    "{page} went\n{trace}"
                );
            }
        }
    }
}

fn three_files() -> Vec<Vec<Step>> {
    vec![vec![NewPage("c"), Rest]]
}

#[test]
fn files_gone_a_page_deleted_while_the_drive_is_away_stays_deleted() {
    p2_stays_deleted(&three_files(), &[BringBack, BringBack, BringBack, Rest]);
}

#[test]
fn files_gone_a_page_deleted_while_the_drive_is_away_beside_an_unreadable_file_stays_deleted() {
    p2_stays_deleted(
        &beside_one_that_nobody_can_read(),
        &[BringBack, BringBack, BringBack, Rest],
    );
}

/// `BringBack` takes the files of the live pages first, so the one of p2 is
/// last.
#[test]
fn files_gone_a_page_deleted_while_the_drive_is_away_stays_deleted_when_its_file_is_last() {
    let mut all = beside_one_that_nobody_can_read();
    all.extend(three_files());
    for gap in [2_000, 180_000] {
        p2_stays_deleted(
            &all,
            &[BringBack, Wait(gap), BringBack, Wait(gap), BringBack, Rest],
        );
    }
}

#[test]
fn files_gone_a_page_deleted_while_the_drive_is_away_stays_deleted_after_a_start() {
    let mut all = beside_one_that_nobody_can_read();
    all.extend(three_files());
    p2_stays_deleted(
        &all,
        &[Crash(0), Rest, BringBack, BringBack, BringBack, Rest],
    );
}

/// The drive never comes back, and the person deletes each page: the notice
/// ends, also after a start, and a new page gets a file, also with the title of
/// a deleted one ("no page without a file").
fn a_new_page_has_a_file(title: &'static str) {
    for (order, org) in ORDERS
        .into_iter()
        .flat_map(|order| [(order, false), (order, true)])
    {
        for start in [&[][..], &[Crash(0), Rest]] {
            let rest = [DeletePage("p1"), DeletePage("p3"), Rest];
            let end = [&rest[..], start, &[NewPage(title), Wait(180_000), Rest]].concat();
            let mut files =
                p2_deleted_while_away(&three_files()[0], &end[..end.len() - 3], order, org);
            let seen = goes_on(&mut files, &end[end.len() - 3..]);
            let trace = files.trace.join("\n");
            let seen =
                seen.unwrap_or_else(|red| panic!("{order:?} {org} {start:?}: {red:?}\n{trace}"));
            let told = went_together(&seen);
            assert!(
                told.is_empty(),
                "{order:?} {org} {start:?}: told {told:?}\n{trace}"
            );
            let (live, there) = (seen.store.len(), seen.files.len());
            assert_eq!(
                (live, there),
                (1, 1),
                "{order:?} {org} {start:?}: no file\n{trace}"
            );
        }
    }
}

#[test]
fn files_gone_a_new_page_has_a_file_after_each_page_of_a_drive_was_deleted() {
    a_new_page_has_a_file("x");
}

#[test]
fn files_gone_a_new_page_has_the_title_of_a_page_deleted_while_the_drive_is_away() {
    a_new_page_has_a_file("b");
}

/// UNREADABLE60-1987: "holds ANOTHER page only for 60 s", counted "from the
/// moment at which the page would have gone". The unreadable file is saved
/// again each 10 seconds.
#[test]
fn files_gone_a_page_goes_sixty_seconds_after_its_file_beside_one_that_is_saved_again() {
    let mut bad = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            files.start();
            files.rest().expect("the start is at rest");
            files.step(CopyFile(A, C));
            files.step(Readable(C, false));
            files.rest().expect("the unreadable file is at rest");
            files.step(DeleteFile(B));
            let begin = files.now.awake;
            let went = (0..12).any(|_| {
                let text = files.disk.text(C).unwrap().to_string();
                files.disk.write_in_place(C, &text);
                files.touched.push(path(C));
                p2_goes_within(&mut files, Duration::from_secs(10)).is_some()
            });
            let after = (files.now.awake - begin).as_secs_f64();
            println!("done: SAVED went {went} after {after} org {org} {order:?}");
            if !went || !(60.0..75.0).contains(&after) {
                if bad.is_empty() {
                    println!("    {}", files.trace.join("\n    "));
                }
                bad.push((org, order, after));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

/// Every read of a file with a new name hangs, also the one inside a listing
/// that reads. The next listing of names finds the file, and then the person
/// deletes the file: "A read hangs where no file is any more: it holds nothing"
/// (pagegone3/rule.md), so p2 does not wait for the end of "`Hangs` gets the
/// same 60 s as the unreadable file". When no look is due any more, p2 waits
/// for the next regular listing: late, never wrong.
#[test]
fn files_gone_a_read_hangs_at_the_empty_path_that_a_listing_found() {
    let limit = Duration::from_secs(10);
    let mut bad = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            for wait in [0, 20] {
                let head = format!("org {org} {order:?} wait {wait}");
                let in_time = |after: f64| {
                    if wait == 0 {
                        after < 60.0
                    } else {
                        after <= 300.0
                    }
                };
                let mut files = Files::new(org, order);
                files.start();
                files.rest().expect("the start is at rest");
                files.step(Rename(B, D));
                files.list_and_read_hang(D, limit);
                let found = files.now.awake;
                let early = p2_goes_within(&mut files, Duration::from_secs(wait));
                assert!(
                    early.is_none(),
                    "{head}: {early:?}\n    {}",
                    files.trace.join("\n    ")
                );
                files.step(DeleteFile(D));
                let goes = p2_goes_within(&mut files, Duration::from_secs(400));
                let after = goes.map(|_| (files.now.awake - found).as_secs_f64());
                println!("done: EMPTY {after:?} s after the listing, {head}");
                if !after.is_some_and(in_time) {
                    if bad.is_empty() {
                        println!("    {}", files.trace.join("\n    "));
                    }
                    bad.push((head, after));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

/// The placeholder got the record of p2, then its read hung (or not), and the
/// person deleted it before Holon read it. The end: when p2 went after the last
/// event, and what the person has. `whys`: what breaks HANGATADELETEDFILE1987.
fn placeholder_with_the_record_goes(
    org: bool,
    order: &[usize],
    hangs: bool,
    stops: bool,
) -> (Option<f64>, String, Vec<String>, Files) {
    let mut files = all_read(org, order);
    files.step(Rename(B, D));
    files.step(Placeholder(D, true));
    files.rest().expect("no rule breaks beside the placeholder");
    let has_it = |r: &FileRecord| r.page.id() == "p2" && r.file == path(D);
    assert!(
        files.records.disk.files.iter().any(has_it),
        "NOT REACHED: org {org} {order:?}: the record is not at the placeholder\n    {}",
        files.trace.join("\n    ")
    );
    let mut whys = Vec::new();
    files.step(Placeholder(D, false));
    if hangs {
        files.list_and_read_hang(D, Duration::from_secs(10));
        assert!(files.hung_call.is_some(), "NOT REACHED: no read hangs");
    }
    files.step(DeleteFile(D));
    let told = |files: &Files| {
        let hang = |n: &Notice| matches!((&n.about, &n.what), (About::File(at), What::WriteWaits(why)) if *at == path(D) && why.0.contains("hangs"));
        files.core.as_ref().unwrap().notices().iter().any(hang)
    };
    for second in (0..700).step_by(10).filter(|_| hangs) {
        if !told(&files) {
            whys.push(format!(
                "no notice about the read that hangs, {second} s after the deletion"
            ));
            break;
        }
        if p2_goes_within(&mut files, Duration::from_secs(10)).is_some() {
            whys.push(format!(
                "p2 went while the read hangs, {second} s after the deletion"
            ));
            break;
        }
    }
    if stops {
        files.step(Crash(0));
    } else if hangs {
        files.step(HangEnds(true));
    }
    let after = p2_goes_within(&mut files, Duration::from_secs(300));
    let broken = files.rest().err().unwrap_or_default();
    let mut seen = files.seen();
    let known = if org {
        asks_about_the_old_title(&seen)
    } else {
        Vec::new()
    };
    if broken != known || after.is_none() != org {
        whys.push(format!("p2 went after {after:?} s, {broken:?}"));
    }
    // The read that hangs holds the copy back, so only its time differs.
    for notice in &mut seen.notices {
        if let What::KeptCopy {
            saved: Some(at), ..
        } = &mut notice.what
        {
            *at = WallTime(0);
        }
    }
    let end = format!("{:?} {:?} {:?}", seen.store, seen.kept, seen.notices);
    if told(&files) {
        whys.push("the notice stays after the read ended".into());
    }
    (after, end, whys, files)
}

/// Known gap, card "RENAMED BEFORE ITS READ": the title is still the old name
/// of the org file, and Holon takes it for news. So the page stays, with a
/// question.
fn asks_about_the_old_title(seen: &Seen) -> Broken {
    let asks = |n: &&Notice| matches!((&n.about, &n.what), (About::Page(page), What::NoFile(WhyNoFile::GoneWithNews)) if page.id() == "p2");
    let asked = seen.notices.iter().filter(asks);
    let [notice] = asked.collect::<Vec<_>>()[..] else {
        panic!(
            "the known gap RENAMED BEFORE ITS READ has another end: {:?}",
            seen.notices
        );
    };
    vec![
        (10, came_without_a_reason(notice)),
        (7, format!("a needless notice {notice:?}")),
    ]
}

/// HANGATADELETEDFILE1987, a known limit: "The page STAYS in Holon as long as
/// the call hangs, and the notice "reading <file> hangs" stands for that time.
/// When the call ends, or after a start of Holon, the page goes as each deleted
/// page": as after the same steps without a hang.
// Example, not a PBT: one order of three events, in all orders of the calls.
fn a_page_stays_while_the_read_of_its_deleted_file_hangs(org: bool) {
    let mut bad = Vec::new();
    for order in ORDERS {
        for stops in [false, true] {
            let [hung, plain] = [true, false]
                .map(|hangs| placeholder_with_the_record_goes(org, order, hangs, stops));
            let head = format!("org {org} {order:?} stops {stops}");
            println!(
                "done: EMPTY PLACEHOLDER goes {:?} s after the end, without a hang {:?} s, {head}",
                hung.0, plain.0
            );
            let mut whys = hung.2;
            whys.extend(plain.2.iter().map(|why| format!("without a hang: {why}")));
            if hung.0.is_some() != plain.0.is_some() || hung.1 != plain.1 {
                whys.push(format!(
                    "another end:\n      {}\n      without a hang:\n      {}",
                    hung.1, plain.1
                ));
            }
            if !whys.is_empty() {
                if bad.is_empty() {
                    println!("    {}", hung.3.trace.join("\n    "));
                    println!("    WITHOUT A HANG\n    {}", plain.3.trace.join("\n    "));
                }
                println!("  WHY {head}: {}", whys.join("\n    "));
                bad.push(head);
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn files_gone_a_read_hangs_at_the_empty_path_of_a_placeholder_with_the_record() {
    a_page_stays_while_the_read_of_its_deleted_file_hangs(false);
}

/// The name of an org file is the title of its page. Holon never read the file
/// with its new name, so the page still has the old title: see
/// [`asks_about_the_old_title`].
#[test]
fn files_gone_a_read_hangs_at_the_empty_path_of_a_placeholder_with_the_record_in_org() {
    a_page_stays_while_the_read_of_its_deleted_file_hangs(true);
}

impl Files {
    /// Each read of `file` and each listing that reads files hangs until
    /// `limit` after the first read hung. Ends after the first listing that
    /// ends.
    fn list_and_read_hang(&mut self, file: &str, limit: Duration) {
        let mut hung = None;
        for _ in 0..STEP_GUARD {
            let over = hung.is_some_and(|at| self.now.awake > at + limit);
            let is_read = |call: &Call| matches!(call, Call::Read(at) if *at == path(file));
            let reads = |call: &Call| matches!(call, Call::List(_, walk) if walk.lock().unwrap().reads_files());
            let hangs = |call: &Call| is_read(call) || !over && reads(call);
            let open = self.free_calls();
            if let Some(id) = open
                .into_iter()
                .find(|id| self.hub.open_matches(*id, hangs))
            {
                if self.hub.open_matches(id, is_read) {
                    hung.get_or_insert(self.now.awake);
                }
                self.release(id, true, Fault::None);
                continue;
            }
            let from = self.trace.len();
            self.do_go(1);
            if over && first(&self.trace[from..], LIST).is_some() {
                return;
            }
        }
        panic!("NOT REACHED: no listing ended: {:#?}", self.trace);
    }
}

const MOVED: &str = "f/b.outline";

/// At rest, and Holon read each file long after its save, so its stamp is sure.
fn all_read(org: bool, order: &[usize]) -> Files {
    let mut files = Files::new(org, order);
    files.now.wall.0 += 10_000;
    files.disk.names.clock_ns += 10_000_000_000;
    files.start();
    files.rest().expect("the start is at rest");
    files
}

fn has_copy(files: &Files) -> bool {
    files
        .disk
        .vault_files()
        .iter()
        .any(|name| name.contains(".kept-"))
}

/// SAMESTAMP1987: "an UNREAD file with exactly the stamp of the page's last
/// known file is the file of this page, at any path". Cloud files that are not
/// loaded get a new folder: no page goes, no copy and no notice comes, and a
/// word that the person types into the file after its load arrives.
fn pages_stay_while_their_unread_files_move(
    before: &[Step],
    unread: &[&'static str],
    moves: Step,
    b: &'static str,
) {
    for org in [false, true] {
        for order in ORDERS {
            for crash in [false, true] {
                let mut files = all_read(org, order);
                for step in before {
                    match step {
                        Rest => _ = files.rest().expect("the pages have their files"),
                        step => files.step(*step),
                    }
                }
                files.rest().expect("the pages have their files");
                for file in unread {
                    files.step(Placeholder(file, true));
                }
                files
                    .rest()
                    .expect("the pages stay behind their placeholders");
                if crash {
                    files.step(Crash(0));
                    files.rest().expect("the second start is at rest");
                }
                files.step(moves);
                let goes = p2_goes_within(&mut files, Duration::from_secs(100));
                let notices = files.core.as_ref().unwrap().notices();
                let head = format!("org {org} {order:?} crash {crash}");
                let trace = files.trace.join("\n    ");
                assert!(
                    goes.is_none() && files.let_go.is_empty(),
                    "{head}: {goes:?} {:?}\n    {trace}",
                    files.let_go
                );
                assert!(!has_copy(&files), "{head}: a copy\n    {trace}");
                let other = notices
                    .iter()
                    .find(|n| !matches!(n.what, What::NotOnThisDisk));
                assert!(other.is_none(), "{head}: {other:?}\n    {trace}");
                files.step(Placeholder("", false));
                let loaded = files.rest();
                assert!(
                    loaded.is_ok(),
                    "{head}: {:?}\n    {}",
                    loaded.err(),
                    files.trace.join("\n    ")
                );
                let was = files.store_view();
                files.step(Edit(b, Op::Append, 1));
                let edited = files.rest();
                let trace = files.trace.join("\n    ");
                assert!(edited.is_ok(), "{head}: {:?}\n    {trace}", edited.err());
                assert!(
                    files.store_view() != was,
                    "{head}: the word did not arrive\n    {trace}"
                );
                // The page of the old folder goes with its last file.
                let old_folder = folders::page_of_folder("f");
                let only_folder = files
                    .let_go
                    .iter()
                    .all(|page| page.as_str() == old_folder.id());
                assert!(only_folder && !has_copy(&files), "{head}\n    {trace}");
            }
        }
    }
}

#[test]
fn files_gone_a_page_stays_while_its_unread_file_moves() {
    pages_stay_while_their_unread_files_move(&[], &[B], Rename(B, MOVED), MOVED);
}

#[test]
fn files_gone_three_pages_stay_while_their_unread_files_move_with_the_folder() {
    let before = [
        NewPage("c"),
        Rest,
        Rename(A, "f/a.outline"),
        Rename(B, MOVED),
        Rename(C, "f/c.outline"),
    ];
    let unread = ["f/a.outline", MOVED, "f/c.outline"];
    pages_stay_while_their_unread_files_move(
        &before,
        &unread,
        RenameFolder("f", "g"),
        "g/b.outline",
    );
}

/// The text of b.outline with another page in it, of the same length.
fn of_another_page(files: &Files, at: &str) -> String {
    let text = files.disk.text(at).expect("the file is there");
    let other = text.replace("p2", "p9");
    assert!(other != text, "it names no page: {text}");
    other
}

/// The file of p2 is gone, and no unread file is known to be it.
fn p2_goes_after_sixty_seconds(files: &mut Files, head: &str) {
    let goes = p2_goes_within(files, Duration::from_secs(100));
    let trace = files.trace.join("\n    ");
    assert!(
        goes.is_some_and(|goes| (60.0..80.0).contains(&goes)),
        "{head}: {goes:?}\n    {trace}"
    );
    assert!(has_copy(files), "{head}: no copy\n    {trace}");
}

/// SAMESTAMP1987: "exactly one such file, with two it is no answer". Both names
/// of a hard link are unread; so UNREADABLE60-1987 holds.
#[test]
fn files_gone_two_unread_files_with_the_stamp_of_a_page_are_no_answer() {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = all_read(org, order);
            files.step(Placeholder(B, true));
            files.rest().expect("the page stays behind its placeholder");
            files.step(Rename(B, MOVED));
            let inode = files.disk.inode_of(MOVED).expect("it was moved");
            files.disk.names.insert(D.into(), inode);
            files.disk.placeholders.insert(D.into());
            p2_goes_after_sixty_seconds(&mut files, &format!("org {org} {order:?}"));
        }
    }
}

/// SAMESTAMP1987: "exactly the stamp (inode, save time, size)". Another unread
/// file has the same time and size; so UNREADABLE60-1987 holds.
#[test]
fn files_gone_an_unread_file_with_the_same_time_and_size_is_another_file() {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = all_read(org, order);
            let other = of_another_page(&files, B);
            let saved = files.disk.shown(B).unwrap().stamp;
            let inode = files.disk.create(D, &other);
            files.disk.set_time(inode, saved.modified_ns);
            files.disk.placeholders.insert(D.into());
            let stamp = files.disk.shown(D).unwrap().stamp;
            assert!(
                stamp.size == saved.size
                    && stamp.modified_ns == saved.modified_ns
                    && stamp != saved
            );
            files.step(DeleteFile(B));
            p2_goes_after_sixty_seconds(&mut files, &format!("org {org} {order:?}"));
        }
    }
}

/// SAMESTAMP1987: "when the file is read and shows another page, the normal
/// rule goes on from there": p2 stays until the load, and then it goes.
#[test]
fn files_gone_a_moved_unread_file_shows_another_page_after_its_load() {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = all_read(org, order);
            files.step(Placeholder(B, true));
            files.rest().expect("the page stays behind its placeholder");
            files.step(Rename(B, MOVED));
            let other = of_another_page(&files, MOVED);
            let inode = files.disk.inode_of(MOVED).expect("it was moved");
            let node = files.disk.inodes.get_mut(&inode).expect("it has a text");
            node.text.clone_from(&other);
            node.whole = other;
            let early = p2_goes_within(&mut files, Duration::from_secs(100));
            files.step(Placeholder("", false));
            let goes = p2_goes_within(&mut files, Duration::from_secs(20));
            let trace = files.trace.join("\n    ");
            assert!(
                early.is_none(),
                "org {org} {order:?}: before the load {early:?}\n    {trace}"
            );
            assert!(
                goes.is_some(),
                "org {org} {order:?}: the page stays\n    {trace}"
            );
        }
    }
}

/// PASTEDINTOGONE1987: "The pasted line is news from outside, so it goes to a
/// kept copy with a notice, or the page stays with the question. Not silent."
/// The person deletes p1 in Holon, cuts a line out of `b.outline` and pastes it
/// into `a.outline` after 0 to 12 calls. The text of the line is a new one for
/// p1, or p1 had a line with the same text, which the person had copied to
/// `b.outline` before; then the person can also take the first line out of
/// `a.outline`. Or the person writes the text of a line of p1 a second time,
/// without an id. Opposite: p1 goes without a copy when the person pastes
/// nothing or saves the same text again.
/// Limit: the line of p1 goes and the person writes its text again without an
/// id. The page has the text as often as before, so nothing tells it.
#[test]
fn files_gone_a_line_pasted_into_the_file_of_a_page_that_holon_deletes_is_told() {
    let carried = |from, at, to, what, between| {
        Carry(Carried {
            from,
            at,
            to,
            to_at: 1,
            what,
            paste_first: false,
            between,
            typed: None,
        })
    };
    const COPY: &str = "a copy of a line of p1";
    const COPY_ALONE: &str = "a copy, and the line of p1 goes";
    const NO_ID: &str = "the text of a line of p1 without an id";
    const NEW: &str = "a line that p1 never had";
    const SAME: &str = "the same text again";
    const ROWS: [(&str, &str); 5] = [
        (COPY, "w3"),
        (COPY_ALONE, "w3"),
        (NO_ID, "w3"),
        (NEW, "w6"),
        (SAME, "w3"),
    ];
    let mut sum = BTreeMap::<String, usize>::new();
    let (mut bad, mut carried_told) = (Vec::new(), 0);
    for (org, order) in [false, true]
        .into_iter()
        .flat_map(|org| ORDERS.map(|order| (org, order)))
    {
        for (row, word) in ROWS {
            for go in (0..=12).map(Some).chain([None]) {
                let case = format!("org {org} {order:?} {row} go {go:?}");
                let mut files = Files::new(org, order);
                files.merges(true);
                files.start();
                files.rest().expect("the start is at rest");
                if row == COPY || row == COPY_ALONE {
                    files.step(carried(A, 2, B, CarryWhat::Copy, 0));
                    files.rest().expect("the copy is taken in");
                }
                let at = |files: &Files, name| {
                    let lines = files.outline(name)?.lines;
                    lines.iter().rposition(|line| line.text.contains(word))
                };
                let begin = files.trace.len();
                files.step(DeletePage("p1"));
                match (go, row) {
                    (None, _) => {}
                    (Some(go), NO_ID | SAME) => {
                        files.do_go(go);
                        if let Some(outline) = files.outline(A) {
                            let line = OutlineLine {
                                id: None,
                                ..outline.lines[2].clone()
                            };
                            match row {
                                NO_ID => files.paste(A, outline.lines.get(1), &[line]),
                                _ => files.save(A, &outline),
                            }
                        }
                    }
                    (Some(go), _) => {
                        let line = at(&files, B).expect("b has it");
                        files.step(carried(B, line, A, CarryWhat::CutAlone, go));
                    }
                }
                // The paste is the last act of its step.
                let is_read = read(&files.trace[begin..], A, "Text").is_some();
                let moment = match (go, files.disk.text(A)) {
                    (None, _) => "nothing pasted",
                    (_, None) => "after the exchange: no file to paste into",
                    (_, Some(_)) if is_read => "between a read and the exchange",
                    _ => "before the last read",
                };
                if go.is_some() && row == COPY_ALONE && files.disk.text(A).is_some() {
                    let first = at(&files, A).expect("a has it");
                    files.step(Edit(A, Op::Delete, first));
                    let lines = files.outline(A).expect("a is there").lines;
                    let left = lines.iter().filter(|line| line.text.contains(word));
                    assert_eq!(left.count(), 1, "{case}: only the pasted line is left");
                }
                let pasted = go.is_some() && row != SAME;
                *sum.entry(format!("{row}: {moment}")).or_default() += 1;
                let mut whys = Vec::new();
                let early = files.rest();
                // A slot lives for 600 s, and one rest is 400 s.
                files.step(Wait(300_000));
                match early.and_then(|_| files.rest()) {
                    Err(broken) => whys.push(format!("RED OF THE JUDGE {broken:?}")),
                    Ok(seen) => {
                        assert!(
                            files.disk.slots().is_empty(),
                            "{case}: a slot is still there"
                        );
                        let told = |at: &String| {
                            let is = |n: &Notice| matches!(&n.what, What::KeptCopy { at: told, .. } if told.as_str() == at);
                            seen.notices.iter().any(is)
                        };
                        let has = |text: &str| words_in(text).contains(word);
                        let lives = seen.store.values().flatten().any(|line| has(&line.text));
                        let kept = seen.kept.iter().any(|(at, text)| has(text) && told(at));
                        if !pasted && !(seen.kept.is_empty() && seen.notices.is_empty()) {
                            whys.push(format!("needless: {:?} {:?}", seen.kept, seen.notices));
                        }
                        carried_told += usize::from(
                            files
                                .excused
                                .contains_key(judge::CARRIED_INTO_A_PAGE_THAT_WENT),
                        );
                        if pasted && files.disk.names.contains_key(A) && !lives {
                            whys.push(format!("the page stays without {word}"));
                        }
                        if pasted && !moment.starts_with("after") && !lives && !kept {
                            whys.push(format!("WORD LOST: {word}, {:?}", seen.notices));
                        }
                    }
                }
                if !whys.is_empty() {
                    println!("GONE {moment} {whys:?} {case}");
                    if bad.is_empty() {
                        println!("    {}", files.trace[begin..].join("\n    "));
                    }
                    *sum.entry(format!("RED {row}: {moment}")).or_default() += 1;
                    bad.push(case);
                }
            }
        }
    }
    println!("done: GONE PASTE carried_told {carried_told} {sum:?}");
    assert!(
        carried_told > 0,
        "NOT REACHED: a told copy has a line of another page"
    );
    for (row, _) in ROWS {
        for moment in [
            "before the last read",
            "between a read and the exchange",
            "after the exchange: no file to paste into",
        ] {
            assert!(
                sum.contains_key(&format!("{row}: {moment}")),
                "NOT REACHED: {row}: {moment}, {sum:?}"
            );
        }
    }
    assert!(bad.is_empty(), "{sum:?}");
}

/// The pages that Holon makes, in this order; the vault begins with p1 and p2.
const MADE: [&str; 5] = ["p3", "p4", "p5", "p6", "p7"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Old {
    One,
    Two,
    /// Two, and the file of the second one stays.
    SecondStays,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Meanwhile {
    MakePage,
    EditNewest(Op),
    EditFirst(Op),
    Listing,
    Restart,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum WayOut {
    FileBack,
    PageDeleted,
}

/// Without the copy of the one page that the person deleted before, or beside a
/// file that stays: that page goes with a notice of its own.
fn notices_left(files: &Files, old: Old) -> Vec<Notice> {
    let copy_of = match old {
        Old::One => Some(".holon/kept/b."),
        Old::SecondStays => Some(".holon/kept/a."),
        Old::Two => None,
    };
    let mut told = notices_of(files.core.as_ref().unwrap());
    told.retain(|n| {
        !matches!(&n.what, What::KeptCopy { at, .. }
            if copy_of.is_some_and(|copy| at.as_str().starts_with(copy)))
    });
    told
}

/// What a person still misses: each of these pages has a file with the text
/// that it had in Holon at `typed`, and no notice is there.
fn missed(files: &Files, old: Old, pages: &[&str], typed: &ledger::View) -> Vec<String> {
    let (disk, store) = (files.files_view(), files.store_view());
    let mut missed = Vec::from_iter(pages.iter().filter_map(|page| {
        let wanted = typed.get(*page);
        (wanted.is_none() || disk.get(*page) != wanted || store.get(*page) != wanted).then(|| {
            format!(
                "{page}: typed {wanted:?}, file {:?}, Holon {:?}",
                disk.get(*page),
                store.get(*page)
            )
        })
    }));
    missed.extend(notices_left(files, old).iter().map(|n| {
        let what = format!("{:?}", n.what);
        let kind = what.split([' ', '(']).next().unwrap();
        format!("{kind} of {:?}", n.about)
    }));
    missed
}

/// ALLGONE1987, SMALLVAULT1987: a page is new in Holon, and every file from
/// before goes before the next listing. The new pages wait until the person
/// does what the notice says, and then each of them has its file with its whole
/// text.
fn new_pages_wait_for_a_way_out(
    org: bool,
    order: &[usize],
    old: Old,
    acts: &[(Meanwhile, u64)],
    ways: [WayOut; 2],
) -> Result<(), TestCaseError> {
    let mut files = Files::new(org, order);
    let end = waits_and_gets_out(&mut files, old, acts, ways);
    end.map_err(|why| {
        let trace = files.trace.join("\n    ");
        TestCaseError::fail(format!("{why}\n    {trace}"))
    })
}

fn waits_and_gets_out(
    files: &mut Files,
    old: Old,
    acts: &[(Meanwhile, u64)],
    ways: [WayOut; 2],
) -> Result<(), String> {
    let judged = |files: &mut Files, at: &str| {
        files
            .rest()
            .map(|_| ())
            .map_err(|red| format!("JUDGE {at}: {red:?}"))
    };
    let live = |files: &Files, page: &str| files.store.mem.is_live(&EntityUri::block(page));
    files.start();
    judged(files, "the start")?;
    if old == Old::One {
        files.step(DeleteFile(B));
        files.step(Wait(100_000));
        if live(files, "p2") {
            return Err("NOT REACHED: p2 stays beside p1".into());
        }
    }
    files.step(NewPage("c"));
    files.step(Wait(20_000));
    if !files.has_a_file(MADE[0]) {
        return Err("NOT REACHED: the first new page has no file".into());
    }
    files.step(DeleteFile(A));
    if old == Old::Two {
        files.step(DeleteFile(B));
    }
    files.step(Wait(20_000));
    let mut made = 1;
    for (act, then) in acts {
        match act {
            Meanwhile::MakePage => {
                files.step(NewPage(["d", "e", "g", "h"][made - 1]));
                made += 1;
            }
            Meanwhile::EditNewest(op) => files.step(Holon(MADE[made - 1], *op, 0)),
            Meanwhile::EditFirst(op) => files.step(Holon(MADE[0], *op, 0)),
            Meanwhile::Listing => files.step(Wait(301_000)),
            Meanwhile::Restart => files.step(Crash(0)),
        }
        files.step(Wait(*then));
    }
    files.step(Wait(20_000));
    let typed = files.store_view();
    let made = &MADE[..made];

    if old == Old::SecondStays {
        judged(files, "the end")?;
        let missed = missed(files, old, made, &typed);
        let lives = ["p1", "p2"].map(|page| live(files, page));
        return (missed.is_empty() && lives == [false, true] && files.has_a_file("p2"))
            .then_some(())
            .ok_or_else(|| format!("CONTROL: p1 and p2 live {lives:?}, missed {missed:?}"));
    }

    let went: &[&str] = if old == Old::Two { &[A, B] } else { &[A] };
    let told = notices_left(files, old);
    let stands = told.iter().any(|n| {
        matches!(&n.what, What::GoneTogether { files, none_left: true }
            if files.iter().map(|f| f.as_str()).eq(went.iter().copied()))
    });
    if !stands || !live(files, "p1") {
        return Err(format!(
            "NOT REACHED: the vault is not emptied, told {told:?}"
        ));
    }
    let of_first = missed(files, old, &made[..1], &typed);
    if of_first.len() != told.len() {
        return Err(format!("THE FIRST NEW PAGE lacks its text: {of_first:#?}"));
    }
    if let Some(page) = made[1..].iter().find(|page| files.has_a_file(page)) {
        return Err(format!("NOT REACHED: {page} did not wait"));
    }

    let ways = &ways[..went.len()];
    for (n, way) in ways.iter().enumerate() {
        if n > 0 {
            // Else the next listing comes 10 s after the second way out.
            files.step(Wait(100_000));
        }
        match way {
            WayOut::FileBack => files.step(BringBack),
            WayOut::PageDeleted => {
                let page = ["p1", "p2"].into_iter();
                let page = { page }.find(|page| live(files, page) && !files.has_a_file(page));
                files.step(DeletePage(page.expect("a page that went is left")));
            }
        }
        let is_last = n + 1 == ways.len();
        // The next listing can be 300 s away, and the way out needs none.
        files.step(Wait(20_000));
        let soon = missed(files, old, made, &typed);
        if is_last && !soon.is_empty() {
            return Err(format!(
                "NO WAY OUT SOON after {n} {way:?}, missed {soon:?}"
            ));
        }
        judged(files, &format!("way out {n} {way:?}"))?;
        let mut missed = missed(files, old, made, &typed);
        if !is_last {
            // The notice still names the other file.
            missed.retain(|what| !what.contains("GoneTogether"));
        }
        if (is_last || ways[..=n].contains(&WayOut::FileBack)) && !missed.is_empty() {
            return Err(format!("NO WAY OUT after {n} {way:?}, missed {missed:?}"));
        }
    }
    let back = ways.iter().filter(|way| **way == WayOut::FileBack).count();
    let old = ["p1", "p2"].map(|page| (live(files, page), files.has_a_file(page)));
    let homes = old.iter().filter(|(_, file)| *file).count();
    if old.iter().any(|(live, file)| live != file) || homes != back {
        return Err(format!(
            "OLD PAGES: {back} files are back, live and file {old:?}"
        ));
    }
    Ok(())
}

/// Two pages wait, and one of them and the first new page get a word. Then the
/// vault is listed twice.
const WAIT: [(Meanwhile, u64); 6] = [
    (Meanwhile::MakePage, 2_000),
    (Meanwhile::EditNewest(Op::Append), 2_000),
    (Meanwhile::MakePage, 2_000),
    (Meanwhile::EditFirst(Op::Append), 2_000),
    (Meanwhile::Listing, 0),
    (Meanwhile::Listing, 0),
];

fn way_out_of_fixed_cases(old: Old, way: WayOut) {
    let mut red = Vec::new();
    let restart = [&WAIT[..], &[(Meanwhile::Restart, 2_000)]].concat();
    for acts in [&WAIT[..], &restart] {
        for org in [false, true] {
            for order in ORDERS {
                if let Err(why) = new_pages_wait_for_a_way_out(org, order, old, acts, [way; 2]) {
                    let restart = acts.len() > WAIT.len();
                    red.push(format!("org {org} restart {restart} {order:?}: {why}"));
                }
            }
        }
    }
    let heads = Vec::from_iter(red.iter().map(|red| red.lines().next().unwrap()));
    println!(
        "done: WAY OUT {old:?} {way:?}, 24 cases, {} red {heads:#?}",
        red.len()
    );
    assert!(red.is_empty(), "the first red: {}", red[0]);
}

#[test]
fn files_gone_way_out_the_only_old_file_is_back() {
    way_out_of_fixed_cases(Old::One, WayOut::FileBack);
}

#[test]
fn files_gone_way_out_the_only_old_page_is_deleted() {
    way_out_of_fixed_cases(Old::One, WayOut::PageDeleted);
}

#[test]
fn files_gone_way_out_two_old_files_are_back() {
    way_out_of_fixed_cases(Old::Two, WayOut::FileBack);
}

#[test]
fn files_gone_way_out_two_old_pages_are_deleted() {
    way_out_of_fixed_cases(Old::Two, WayOut::PageDeleted);
}

#[test]
fn files_gone_no_way_out_is_needed_beside_an_old_file_that_stays() {
    way_out_of_fixed_cases(Old::SecondStays, WayOut::FileBack);
    // A new file of a person starts a listing, so it is a known one at once.
    for (org, order) in [false, true]
        .iter()
        .flat_map(|org| ORDERS.map(|o| (*org, o)))
    {
        let mut files = Files::new(org, order);
        files.start();
        files.rest().expect("the start is at rest");
        for file in [DeleteFile(B), NewFile(C, Some("n1")), DeleteFile(A)] {
            files.step(file);
            files.step(Wait(100_000));
        }
        files.rest().expect("the judge");
        assert!(files.store_view().keys().eq(["n1"]) && files.has_a_file("n1"));
    }
}

/// These five and up to two more, in any order.
fn meanwhile() -> impl Strategy<Value = Vec<(Meanwhile, u64)>> {
    let op = || prop::sample::select(&[Op::Append, Op::Replace, Op::Add][..]);
    let must = (op(), op()).prop_map(|(newest, first)| {
        vec![
            Meanwhile::MakePage,
            Meanwhile::MakePage,
            Meanwhile::EditNewest(newest),
            Meanwhile::EditFirst(first),
            Meanwhile::Listing,
        ]
    });
    let more = prop_oneof![
        1 => Just(Meanwhile::MakePage),
        2 => op().prop_map(Meanwhile::EditNewest),
        2 => Just(Meanwhile::Listing),
        2 => Just(Meanwhile::Restart),
    ];
    let acts =
        (must, prop::collection::vec(more, 0..=2)).prop_map(|(must, more)| [must, more].concat());
    acts.prop_shuffle().prop_flat_map(|acts| {
        let gaps = prop::sample::select(&[0, 1_000, 20_000, 90_000_u64][..]);
        let gaps = prop::collection::vec(gaps, acts.len());
        (Just(acts), gaps).prop_map(|(acts, gaps)| acts.into_iter().zip(gaps).collect())
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    #[test]
    fn files_gone_way_out_after_any_order_of_acts(
        org in any::<bool>(),
        order in prop::sample::select(&ORDERS[..]),
        old in prop::sample::select(&[Old::One, Old::Two, Old::Two, Old::SecondStays][..]),
        acts in meanwhile(),
        ways in prop::array::uniform2(prop::sample::select(&[WayOut::FileBack, WayOut::PageDeleted][..])),
    ) {
        new_pages_wait_for_a_way_out(org, order, old, &acts, ways)?;
    }
}
