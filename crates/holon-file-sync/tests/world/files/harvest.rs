//! All causes of the red random cases of several files, from one run.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use proptest::prelude::*;

use super::super::property::cause_key;
use super::super::property::end_of_list;
use super::check::Case;
use super::check::Red;
use super::check::WAITS;
use super::draw;
use super::judge::ORDER;

type Draw = (&'static str, u32, fn() -> BoxedStrategy<Case>);
/// The draws of the three tests, each with its part of the cases.
const DRAWS: [Draw; 3] = [
    ("nine rules", 1, || draw::case().boxed()),
    ("special names", 1, || draw::case_with_names().boxed()),
    ("long page", draw::LONG_PART, || {
        draw::case_with_a_long_page().boxed()
    }),
];
/// nextest stops a test after 15 minutes. A case that is not made smaller
/// before this moment stands in a group of its own kind.
const NO_SMALLER_AFTER: Duration = Duration::from_secs(420);
const NOT_SMALLER: &str = " | NOT MADE SMALLER";
const BETWEEN: &str = " || ";

fn between<'a>(text: &'a str, from: &str, to: &str) -> Option<&'a str> {
    let rest = &text[text.find(from)? + from.len()..];
    Some(&rest[..rest.find(to)?])
}

/// The names of files and the titles have no digit, so [`cause_key`] leaves
/// them.
fn without_names(why: &str) -> String {
    let mut why = why.replace("c more", "c_more");
    for (from, to) in [
        ("OldTitle(\"", "\")"),
        (" has the title ", " and the file "),
        ("the title ", " of the line "),
        ("the old title ", " of "),
        ("have the name ", " of "),
        ("shows the title \"", "\""),
        (" has \"", "\""),
    ] {
        if let Some(title) = between(&why, from, to) {
            why = why.replacen(
                &format!("{from}{title}{to}"),
                &format!("{from}<title>{to}"),
                1,
            );
        }
    }
    for (begin, from) in [("", " lost the name "), ("the title of ", ".outline is ")] {
        if let Some((before, _)) = why.split_once(from)
            && why.starts_with(begin)
        {
            why = format!("{before}{from}<title>");
        }
    }
    let mut shown = String::new();
    let mut rest = &why[..];
    while let Some(at) = rest.find(".outline") {
        let start = rest[..at].rfind(['"', ' ', '(']).map_or(0, |n| n + 1);
        let kind = match rest[start..at].contains(".kept-") {
            true => "<kept>",
            false => "<file>",
        };
        shown += &rest[..start];
        shown += kind;
        rest = &rest[at + ".outline".len()..];
    }
    (shown + rest)
        .replace("0 notices", "no notices")
        .replace("0 kept copies", "no kept copies")
        .replace("[]", "nothing")
        .replace("{}", "nothing")
}

/// Id, depth and text of each line of a printed list.
fn lines(list: &str) -> Vec<[&str; 3]> {
    (list.split("Line { ").skip(1))
        .map(|line| {
            let of = |from, to| between(line, from, to).expect("a printed line has all fields");
            [
                of("id: ", ", depth: "),
                of("depth: ", ", text: "),
                of("text: ", " }"),
            ]
        })
        .collect()
}

/// In what the two lists of lines, or the two ends, of a message differ.
fn differences(why: &str) -> Vec<&'static str> {
    if let Some((x, y)) = why
        .split_once("End { ")
        .and_then(|(_, ends)| ends.split_once("End { "))
    {
        return [
            ("words: ", ", homes: "),
            ("homes: ", ", places: "),
            ("places: ", ", ids: "),
            ("ids: ", " }"),
        ]
        .iter()
        .filter(|(from, to)| between(x, from, to) != between(y, from, to))
        .map(|(from, _)| from.trim_end_matches(": "))
        .collect();
    }
    let Some((_, first)) = why.split_once(" has [") else {
        return Vec::new();
    };
    // The bracket belongs to the list.
    let first = &why[why.len() - first.len() - 1..];
    let (first, second) = first.split_at(end_of_list(first));
    if !first.contains("Line {") && !second.contains("Line {") {
        return Vec::new();
    }
    let (first, second) = (lines(first), lines(second));
    let words = |of: &[[&str; 3]]| -> BTreeSet<String> {
        (of.iter().flat_map(|line| line[2].split(' ')))
            .map(|word| word.replace('"', ""))
            .collect()
    };
    let ids_of =
        |of: &[[&str; 3]]| -> Vec<String> { of.iter().map(|line| line[0].into()).collect() };
    let (a, b) = (ids_of(&first), ids_of(&second));
    let both = |of: &[String], other: &[String]| -> Vec<String> {
        of.iter().filter(|id| other.contains(id)).cloned().collect()
    };
    let field =
        |n: usize| (first.iter()).any(|x| second.iter().any(|y| x[0] == y[0] && x[n] != y[n]));
    [
        ("a line less", b.iter().any(|id| !a.contains(id))),
        ("a line more", a.iter().any(|id| !b.contains(id))),
        ("a word less", !words(&second).is_subset(&words(&first))),
        ("a word more", !words(&first).is_subset(&words(&second))),
        ("order", both(&a, &b) != both(&b, &a)),
        ("depth", field(1)),
        ("text", field(2)),
    ]
    .into_iter()
    .filter_map(|(what, is)| is.then_some(what))
    .collect()
}

/// Every message of a red without its names, the one with the most damage
/// first.
fn key_of(class: &str, why: &str) -> String {
    if class.starts_with("PANIC") || class.starts_with(WAITS) {
        return format!("{class} {}", cause_key(&without_names(why)));
    }
    let mut messages = BTreeSet::new();
    for line in why.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (rule, why) = line
            .split_once(": ")
            .expect("a message begins with its rule");
        let rule: u8 = rule.parse().expect("a rule is a number");
        let mut key = format!("{rule}: {}", cause_key(&without_names(why)));
        let differs = differences(why);
        if !differs.is_empty() {
            key += &format!(" ({})", differs.join(", "));
        }
        messages.insert((rule, key));
    }
    Vec::from_iter(messages.into_iter().map(|(_, key)| key)).join(BETWEEN)
}

/// The kinds of the notices that came in a case.
fn notices(trace: &[String]) -> String {
    let kinds: BTreeSet<&str> = (trace.iter())
        .filter(|line| line.trim_start().starts_with("CAME "))
        .map(|line| {
            let what = line.split_once("what: ").expect("a notice says what").1;
            let end = what.find(|c: char| !c.is_alphanumeric() && c != '(');
            what[..end.unwrap_or(what.len())].trim_end_matches('(')
        })
        .collect();
    format!(" | came: {}", Vec::from_iter(kinds).join(", "))
}

/// The rules 1 to 5, but not a difference that its message calls told and not
/// the order alone.
fn can_be_a_loss(key: &str) -> bool {
    key.starts_with("PANIC")
        || key.split(BETWEEN).any(|message| {
            let (rule, why) = message
                .split_once(": ")
                .expect("a message begins with its rule");
            matches!(rule, "1" | "2" | "3" | "4" | "5")
                && !why.starts_with(ORDER)
                && !why.contains("<n> notices")
        })
}

/// The case as Rust text, for a list of fixed cases with `use super::Step::*`.
fn literal(case: &Case) -> String {
    let text = format!("{case:?}").replace("between: None", "between: NameGap::None");
    let mut shown = String::new();
    for part in text.split_inclusive(|c: char| !c.is_alphanumeric()) {
        let word = part.trim_end_matches(|c: char| !c.is_alphanumeric());
        shown += match word {
            "Append" | "Replace" | "Add" | "AddBelow" | "Delete" => "Op::",
            "CutAlone" | "CutWithAllBelow" | "CutLastChildBeside" | "Copy" => "CarryWhat::",
            "BeforeTheSaves" | "BetweenTheSaves" | "AfterTheSaves" => "Typed::",
            "Newer" | "FromBefore" => "Again::",
            _ => "",
        };
        shown += part;
    }
    shown.replace('[', "vec![")
}

struct Cause {
    count: usize,
    draws: BTreeSet<&'static str>,
    case: Case,
    red: Red,
}

struct RedCase {
    draw: &'static str,
    case: Case,
    red: Red,
    key: String,
}

fn grouped(reds: Vec<RedCase>) -> Vec<(String, Cause)> {
    let mut causes: BTreeMap<String, Cause> = BTreeMap::new();
    for RedCase {
        draw,
        case,
        red,
        key,
    } in reds
    {
        let cause = causes.entry(key).or_insert_with(|| Cause {
            count: 0,
            draws: BTreeSet::new(),
            case: case.clone(),
            red: red.clone(),
        });
        cause.count += 1;
        cause.draws.insert(draw);
        if case.steps.len() < cause.case.steps.len() {
            (cause.case, cause.red) = (case, red);
        }
    }
    let mut causes = Vec::from_iter(causes);
    causes.sort_by_key(|(key, cause)| (!can_be_a_loss(key), std::cmp::Reverse(cause.count)));
    causes
}

fn table(cases: usize, causes: &[(String, Cause)]) {
    println!("HARVEST | group | loss | cases | steps of the smallest | cause");
    for (at, (key, cause)) in causes.iter().enumerate() {
        let loss = if can_be_a_loss(key) { "loss" } else { "-" };
        println!(
            "HARVEST | {} | {loss} | {} | {} | {key} | drawn by {:?}",
            at + 1,
            cause.count,
            cause.case.steps.len(),
            cause.draws
        );
    }
    let red: usize = causes.iter().map(|(_, cause)| cause.count).sum();
    println!(
        "HARVEST {cases} drawn cases, {red} red, {} causes",
        causes.len()
    );
}

/// The three tests show one case for each set of broken rules. This groups the
/// red ones of the same cases (`RANDOM_SEED`, `PROPTEST_CASES`) by cause.
#[test]
#[ignore = "a measurement: it collects the causes of all red random cases"]
fn files_harvest_of_all_causes() {
    let begin = Instant::now();
    let cases = AtomicUsize::new(0);
    let reds: Mutex<Vec<RedCase>> = Mutex::default();
    for (draw, part, drawn) in DRAWS {
        draw::each_drawn(part, drawn, &|stats, case| {
            cases.fetch_add(1, Ordering::Relaxed);
            if let Err(red) = stats.try_case(case) {
                let key = key_of(&red.class, &red.why);
                let case = case.clone();
                reds.lock().unwrap().push(RedCase {
                    draw,
                    case,
                    red,
                    key,
                });
            }
        });
        println!(
            "HARVEST {draw}: drawn at {:.1} s",
            begin.elapsed().as_secs_f64()
        );
    }
    let cases = cases.into_inner();
    let mut reds = reds.into_inner().unwrap();
    // Losses first, for a run that has no time for all.
    reds.sort_by_cached_key(|red| {
        (
            !can_be_a_loss(&red.key),
            red.case.steps.len(),
            format!("{:?}", red.case),
        )
    });
    let copy = |red: &RedCase| RedCase {
        draw: red.draw,
        case: red.case.clone(),
        red: red.red.clone(),
        key: red.key.clone(),
    };
    // Also before the slow part, for a run that its time limit stops.
    table(cases, &grouped(reds.iter().map(copy).collect()));
    let end = begin + NO_SMALLER_AFTER;
    let next = AtomicUsize::new(0);
    let less = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..draw::THREADS {
            scope.spawn(|| {
                while let Some(of) = reds.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let mut of = copy(of);
                    let same = |red: &Red| key_of(&red.class, &red.why) == of.key;
                    let (case, red) = draw::smaller(of.case, of.red, end, same);
                    of.key += &notices(&red.trace);
                    if Instant::now() >= end {
                        of.key += NOT_SMALLER;
                    }
                    (of.case, of.red) = (case, red);
                    less.lock().unwrap().push(of);
                }
            });
        }
    });
    let mut less = less.into_inner().unwrap();
    less.sort_by_cached_key(|red| (red.case.steps.len(), format!("{:?}", red.case)));
    let causes = grouped(less);
    for (at, (key, Cause { case, red, .. })) in causes.iter().enumerate() {
        println!("HARVEST GROUP {}: {key}", at + 1);
        println!("  {}\n  {}", literal(case), red.why.trim_start());
        println!("    {}\n", red.trace.join("\n    "));
    }
    table(cases, &causes);
    println!(
        "HARVEST {:.1} s, {} threads",
        begin.elapsed().as_secs_f64(),
        draw::THREADS
    );
    assert!(causes.is_empty(), "{} causes", causes.len());
}

/// Messages of the judge, each of another rule, with another notice or another
/// difference. `n` and `more` give the names and the lengths.
const REDS: [fn(u32, bool) -> String; 16] = [
    |n, _| format!("1: w{n} is lost, wanted at {{\"p{n}\"}}"),
    |n, more| {
        format!(
            "2: {}.outline shows p{n}, which Holon does not have",
            file(more)
        )
    },
    |n, _| format!("2: 0 notices tell the old title a of p{n}"),
    |n, _| format!("2: {} notices tell the old title c more of p{n}", 2 + n % 7),
    |n, more| {
        format!(
            "3: not as the person left it: p{n} has [{}], wanted [{}, {}]",
            line(n, 0, "w1"),
            line(n, 0, "w1"),
            line(n + 1, 0, if more { "w2 w3" } else { "w2" })
        )
    },
    |n, _| {
        format!(
            "3: not as the person left it: p{n} has [{}], wanted [{}]",
            line(n, 1, "w1"),
            line(n, 0, "w1")
        )
    },
    |n, more| {
        format!(
            "3: {}.outline has [{}], p{n} has [{}]",
            file(more),
            line(n, 1, "w1"),
            line(n, 0, "w1")
        )
    },
    |n, _| {
        format!(
            "3: {ORDER}p{n} has [{}, {}], wanted [{}, {}]",
            line(n, 0, "w1"),
            line(n + 1, 0, "w2"),
            line(n + 1, 0, "w2"),
            line(n, 0, "w1")
        )
    },
    |n, _| format!("4: w{n} stands 2 times in the store"),
    |n, _| notice(&format!("Line(EntityUri(\"block:l{n}\"))"), "PutBack"),
    |n, _| {
        notice(
            &format!("Line(EntityUri(\"block:p{n}\"))"),
            "Overruled(Life)",
        )
    },
    |n, more| {
        let title = if more { "c more" } else { "d" };
        notice(
            &format!("Line(EntityUri(\"block:p{n}\"))"),
            &format!("OldTitle(\"{title}\")"),
        )
    },
    |n, more| {
        let at = format!("FileKey(\"{}.kept-1d{n}.outline\")", file(more));
        notice(
            &format!("File({at})"),
            &format!("KeptCopy {{ at: {at}, lost: [] }}"),
        )
    },
    |_, more| {
        let at = format!("File(FileKey(\"{}.outline\"))", file(more));
        notice(&at, "CannotRead(Reason(\"the read that hung failed\"))")
    },
    |n, _| {
        format!(
            "8: two orders of the looks end in End {{ words: {{\"w{n}\"}}, homes: {{}}, places: {{}}, ids: {{}} }} and End {{ words: {{}}, homes: {{}}, places: {{}}, ids: {{}} }}"
        )
    },
    |n, more| {
        let [title, file] = if more { ["c more", "c"] } else { ["a", "f/d"] };
        format!("11: p{n} has the title {title} and the file {file}.outline")
    },
];

fn file(more: bool) -> &'static str {
    if more { "f/d" } else { "\u{fc}ber" }
}

fn line(n: u32, depth: usize, text: &str) -> String {
    format!("Line {{ id: Some(\"l{n}\"), depth: {depth}, text: \"{text}\" }}")
}

fn notice(about: &str, what: &str) -> String {
    format!("10: came without a reason: Notice {{ about: {about}, what: {what}, question: None }}")
}

proptest! {
    /// Assures that two reds are of one group only when they break the same
    /// rules in the same way, whatever names, words and lengths they have, and
    /// that the order of the messages in one red is no difference.
    #[test]
    fn files_a_key_is_all_messages_without_their_names(
        (a, b, n, more) in (0..REDS.len(), 0..REDS.len(), 1..5000_u32, any::<bool>()),
        (c, d, m, longer) in (0..REDS.len(), 0..REDS.len(), 1..5000_u32, any::<bool>()),
    ) {
        let key = |x: usize, y: usize, n, more| {
            key_of("RULES", &format!("\n  {}\n  {}", REDS[x](n, more), REDS[y](n, more)))
        };
        let first = key(a, b, n, more);
        prop_assert_eq!(&first, &key(b, a, m, longer));
        let other = key(c, d, m, longer);
        let same = BTreeSet::from([a, b]) == BTreeSet::from([c, d]);
        prop_assert_eq!(first == other, same, "{} and {}", first, other);
        let alone = key(c, c, m, longer);
        prop_assert_eq!(can_be_a_loss(&alone), [0, 1, 2, 4, 5, 6, 8].contains(&c), "{}", alone);
    }
}
