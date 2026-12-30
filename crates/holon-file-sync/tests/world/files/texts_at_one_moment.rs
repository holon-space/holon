//! Two texts of one page at one moment: a change in Holon that no file has yet,
//! and a save outside. Each case names the card of the old fault that it asks
//! about again, checks that its moment came, and fails when no run reached it.

use std::collections::BTreeMap;

use holon_file_sync::notice::PageOfCopy;

use super::super::calls::Kind;
use super::super::case::Action;
use super::super::case::Case as Run;
use super::super::case::SaveHow;
use super::super::case::page_id;
use super::super::editors::HolonOp;
use super::super::editors::TextOp;
use super::super::fault_cases::Extra;
use super::super::oracle::store_word_list;
use super::super::oracle::typed_words;
use super::super::oracle::word_list;
use super::super::property::Start;
use super::super::property::run_watched;
use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Red;
use super::check::Stats;
use super::judge::Seen;
use super::*;

const A: &str = "a.outline";

/// The start has three words: the first change of a case types w4, the next w5.
const HOLONS: &str = "w4";
const FILES: &str = "w5";

const OPEN: Action = Action::Open { buffer: 0 };
const SAVE: Action = Action::Save {
    buffer: 0,
    how: SaveHow::InPlace,
};
const SAVE_BY_RENAME: Action = Action::Save {
    buffer: 0,
    how: SaveHow::Rename,
};

fn holon(op: HolonOp) -> Action {
    Action::Holon {
        op,
        at: 0,
        other: 0,
    }
}

fn typed(op: TextOp, other: usize) -> Action {
    Action::Type {
        buffer: 0,
        op,
        at: 0,
        other,
    }
}

fn replace(old: &'static str, new: &'static str) -> Action {
    Action::Extra(Extra::Replace {
        buffer: 0,
        old,
        new,
    })
}

fn word(n: usize) -> &'static str {
    Box::leak(format!("w{n}").into_boxed_str())
}

fn count(words: &[String], word: &str) -> usize {
    words.iter().filter(|w| *w == word).count()
}

/// What a case shows after one step.
struct Look {
    store: Vec<String>,
    file: Vec<String>,
    text: String,
    /// The fields of the page row in the store.
    head: String,
    /// Each kept copy that a notice names: does the notice name this page
    /// (`None`: it names no page), and the text of the copy.
    copies: Vec<(Option<bool>, String)>,
}

fn look(run: &Run<'_>) -> Look {
    let disk = &run.world.disk;
    let copies = run.notices_at_rest.iter().filter_map(|n| match &n.what {
        What::KeptCopy { at, page, .. } => {
            let named = page.as_ref().map(|page| {
                matches!(
                    page,
                    PageOfCopy::HasHolonsLine(p) | PageOfCopy::HasBoth(p) if *p == page_id()
                )
            });
            Some((
                named,
                disk.text(at.as_str()).unwrap_or_default().to_string(),
            ))
        }
        _ => None,
    });
    let store = &run.world.store.mem;
    let page = store.is_live(&page_id()).then(|| store.subtree(&page_id()));
    let head = page.and_then(|rows| {
        rows.first()
            .map(|row| format!("{:?}", row.block.properties))
    });
    Look {
        head: head.unwrap_or_default(),
        store: store_word_list(&run.world.store, &page_id()),
        file: word_list(&run.file_text()),
        text: run.file_text(),
        copies: copies.collect(),
    }
}

/// The end that the card wants.
#[derive(Clone, Copy)]
enum End {
    /// Both texts stand once in the store and in the file, and no copy comes.
    BothStand,
    /// Holon's text stands; the text of the file stands beside it, or a copy
    /// that a notice names, for this page or for no page, holds it.
    HolonsStandsFilesCopied,
    /// Holon's text stands, and the file and the page row keep this header
    /// line of the person.
    HeaderKept(&'static str),
    /// The word of the last save stands once in the store and in the file.
    LastSave(&'static str),
}

impl End {
    fn judge(self, last: &Look) -> Result<(), String> {
        let once = |w| count(&last.store, w) == 1 && count(&last.file, w) == 1;
        if let End::LastSave(word) = self {
            return match once(word) {
                true => Ok(()),
                false => Err(format!("the last save's {word} is not once on both sides")),
            };
        }
        if !once(HOLONS) {
            return Err(format!("Holon's {HOLONS} is not once on both sides"));
        }
        match self {
            End::HolonsStandsFilesCopied if once(FILES) => Ok(()),
            End::BothStand if !once(FILES) => Err(format!("{FILES} is not once on both sides")),
            End::BothStand if !last.copies.is_empty() => Err("a copy came".into()),
            End::HolonsStandsFilesCopied => {
                // A notice without a page still names the copy by its path.
                let held = last.copies.iter().find(|(named, text)| {
                    *named != Some(false) && typed_words(text).contains(&FILES.into())
                });
                match held {
                    Some((None, _)) => {
                        println!("COPY WITHOUT PAGE {FILES}");
                        Ok(())
                    }
                    Some(_) => Ok(()),
                    None => Err(format!("no told copy of the page holds {FILES}")),
                }
            }
            End::HeaderKept(line) => {
                let file = last.text.contains(line);
                let store = last.head.contains(line.trim_end());
                println!("HEADER1924 {line:?}: in the file {file}, in the store {store}");
                match file && store {
                    true => Ok(()),
                    false => Err(format!(
                        "{line:?}: in the file {file}, in the store {store}; head {}",
                        last.head
                    )),
                }
            }
            _ => Ok(()),
        }
    }
}

struct Written {
    name: &'static str,
    org_only: bool,
    steps: Vec<Action>,
    /// After these steps the moment of the card must stand.
    moment_after: usize,
    moment: fn(&Look) -> bool,
    end: End,
    /// A needless told copy is reported, not judged: the card asks for the
    /// header line only.
    copy_reported: bool,
}

/// Holon's change is in the store, and the file has it not.
fn holons_only_in_store(look: &Look) -> bool {
    count(&look.store, HOLONS) == 1 && count(&look.file, HOLONS) == 0
}

/// #1924: each field of the page head, one side or both, at the moment when
/// Holon's change is not on disk yet: once before the next rest, once while
/// Holon's write of it is open.
fn page_fields() -> Vec<Written> {
    let mut cases = Vec::new();
    let mut add = |name, org_only, in_holon: Action, outside: Action, end| {
        for during in [false, true] {
            let mut steps = vec![in_holon.clone(), OPEN, outside.clone()];
            steps.extend(during.then_some(Action::RunUntil(Kind::Change)));
            let moment_after = steps.len();
            steps.extend([SAVE, Action::Rest]);
            cases.push(Written {
                name,
                org_only,
                steps,
                moment_after,
                moment: holons_only_in_store,
                end,
                copy_reported: matches!(end, End::HeaderKept(_)),
            });
        }
    };
    use End::*;
    add(
        "1924 the title in Holon, the same title field outside",
        false,
        holon(HolonOp::Title),
        typed(TextOp::Title, 0),
        HolonsStandsFilesCopied,
    );
    add(
        "1924 the title in Holon, a line outside",
        false,
        holon(HolonOp::Title),
        typed(TextOp::Edit, 0),
        BothStand,
    );
    add(
        "1924 the property p of the page on both sides",
        false,
        holon(HolonOp::PageShown),
        typed(TextOp::PageShown, 0),
        HolonsStandsFilesCopied,
    );
    add(
        "1924 the property p of the page in Holon, a line outside",
        false,
        holon(HolonOp::PageShown),
        typed(TextOp::Edit, 0),
        BothStand,
    );
    add(
        "1924 the second key of the drawer in Holon, the first one outside",
        true,
        holon(HolonOp::PageSecond),
        typed(TextOp::PageShown, 0),
        BothStand,
    );
    // BOTHTOPTEXTS1987: both top texts stand after the merge.
    add(
        "1924 the text before the first headline on both sides",
        true,
        holon(HolonOp::PageTop),
        typed(TextOp::PageTop, 0),
        BothStand,
    );
    add(
        "1924 the text before the first headline in Holon, a line outside",
        true,
        holon(HolonOp::PageTop),
        typed(TextOp::Edit, 0),
        BothStand,
    );
    // The task keywords outside are not asked here: at each rest the world
    // allows only its own `#+TODO:` line (rest.rs, `check_todo_stays`).
    let header = replace("#+TITLE: page\n", "#+TITLE: page\n#+DESCRIPTION: d\n");
    for (name, in_holon) in [
        (
            "1924 the title in Holon, a header line outside",
            HolonOp::Title,
        ),
        (
            "1924 the property p of the page in Holon, a header line outside",
            HolonOp::PageShown,
        ),
    ] {
        add(
            name,
            true,
            holon(in_holon),
            header.clone(),
            HeaderKept("#+DESCRIPTION: d\n"),
        );
    }
    cases
}

/// #2450: a program writes the page whole again and again, and nobody edits it
/// in Holon. Each save is on disk after its step, and at rest the last one
/// stands on both sides without a copy.
fn whole_saves() -> Vec<Written> {
    let mut cases = Vec::new();
    for (name, between) in [
        ("2450 six whole saves, no pause", None),
        ("2450 six whole saves, a short pause", Some(Action::Settle)),
        ("2450 six whole saves, a long pause", Some(Action::Rest)),
    ] {
        // The text alone, the drawer of the line, the keyword; and the cause
        // that the old lane proved: a line that ends in a space.
        for (op, space) in [
            (TextOp::Edit, false),
            (TextOp::SetShown, false),
            (TextOp::SetTask, false),
            (TextOp::Edit, true),
        ] {
            for how in [SAVE, SAVE_BY_RENAME] {
                let mut steps = Vec::new();
                for n in 0..6 {
                    let last = word(5 + 2 * n);
                    // An even `other` gives the next keyword: each save changes
                    // it.
                    let other = if op == TextOp::SetTask { 0 } else { n };
                    steps.extend([OPEN, typed(op, other), typed(TextOp::Append, n)]);
                    if space {
                        let old = Box::leak(format!("{last}\n").into_boxed_str());
                        let new = Box::leak(format!("{last} \n").into_boxed_str());
                        steps.push(replace(old, new));
                    }
                    steps.push(how.clone());
                    steps.extend(between.clone());
                }
                steps.push(Action::Rest);
                cases.push(Written {
                    name,
                    org_only: op == TextOp::SetTask || space,
                    moment_after: steps.len() - 1,
                    // Each save reached the disk: the last one is there.
                    moment: |look| count(&look.file, word(5 + 2 * 5)) == 1,
                    steps,
                    end: End::LastSave(word(5 + 2 * 5)),
                    copy_reported: false,
                });
            }
        }
    }
    cases
}

fn written(cases: Vec<Written>, holon_types: bool) {
    let mut red = Vec::new();
    let mut reached = BTreeMap::<&str, (usize, usize)>::new();
    for case in cases {
        let orgs: &[bool] = if case.org_only {
            &[true]
        } else {
            &[false, true]
        };
        for &org in orgs {
            let mut looks = Vec::new();
            let end = run_watched(org, Start::Both, &case.steps, &mut |run| {
                looks.push(look(run))
            });
            let there = looks.get(case.moment_after - 1).is_some_and(case.moment);
            let tally = reached.entry(case.name).or_default();
            tally.0 += 1;
            tally.1 += usize::from(there);
            let last = looks.last().expect("the run looks at its end");
            let end = match end {
                Err(why)
                    if case.copy_reported
                        && why.starts_with("O4: a notice without two sides")
                        && why.lines().next().is_some_and(|l| l.contains("KeptCopy")) =>
                {
                    println!("NEEDLESS COPY {}, org {org}", case.name);
                    Ok(())
                }
                end => end.map(|_| ()),
            };
            let mut end = end.and_then(|()| case.end.judge(last));
            if !holon_types && end.is_ok() && looks.iter().any(|l| !l.copies.is_empty()) {
                end = Err("a copy came, and nobody edited the page in Holon".into());
            }
            if let Err(why) = end {
                println!(
                    "REDCASE {}, org {org}: {why}\n  file: {:?}\n  copies: {:?}",
                    case.name, last.text, last.copies
                );
                red.push(format!("{}, org {org}", case.name));
            }
        }
    }
    for (name, (ran, there)) in &reached {
        println!("REACHED {name}: {there} of {ran}");
    }
    let never = Vec::from_iter(reached.iter().filter(|(_, t)| t.1 == 0).map(|(n, _)| *n));
    assert_eq!(
        never,
        Vec::<&str>::new(),
        "no run reached the moment of these cases"
    );
    assert_eq!(red, Vec::<String>::new());
}

#[test]
fn texts_at_one_moment_a_field_of_the_page_head_on_both_sides() {
    let mut cases = page_fields();
    cases.retain(|case| !matches!(case.end, End::HeaderKept(_)));
    written(cases, true);
}

/// #1924: a header line that a person adds stays in the file, also when Holon
/// changes the title or a property at the same moment.
#[test]
fn texts_at_one_moment_a_field_of_the_page_head_beside_a_header_line() {
    let mut cases = page_fields();
    cases.retain(|case| matches!(case.end, End::HeaderKept(_)));
    written(cases, true);
}

#[test]
fn texts_at_one_moment_a_program_writes_the_page_whole_again_and_again() {
    written(whole_saves(), false);
}

struct Old {
    name: &'static str,
    steps: Vec<Step>,
    /// The trace of the run shows the moment of the card.
    moment: fn(&[String]) -> bool,
    end: fn(&Seen, &Seen) -> Result<(), String>,
    /// A needless told copy is reported, not judged: the card asks for the
    /// text only.
    copy_reported: bool,
}

/// The world broke only rule 7 or 10, for a told copy that it finds needless.
fn only_a_needless_copy(red: &Red) -> bool {
    let reasons = red.why.split("\n  ").filter(|r| !r.is_empty());
    let needless = |r: &str| {
        (r.starts_with("7: a needless notice") || r.starts_with("10: came without a reason"))
            && r.contains("KeptCopy")
    };
    red.class.starts_with("RULES") && reasons.into_iter().all(needless)
}

/// The trace between the last step that contains `from` and the next one that
/// contains `to`.
fn between<'a>(trace: &'a [String], from: &str, to: &str) -> Option<&'a [String]> {
    let step = |line: &String, what: &str| line.contains(" STEP ") && line.contains(what);
    let start = trace.iter().rposition(|l| step(l, from))?;
    let len = trace[start..].iter().position(|l| step(l, to))?;
    Some(&trace[start..start + len])
}

fn no_call(trace: &[String], from: &str, to: &str, call: &str) -> bool {
    let of = format!(" {call} of ");
    between(trace, from, to)
        .is_some_and(|part| !part.iter().any(|l| l.contains(&of) && l.contains(A)))
}

fn words_of_store(seen: &Seen) -> Vec<String> {
    let lines = seen.store.values().flatten();
    lines.flat_map(|l| typed_words(&l.text)).collect()
}

fn words_of_file(seen: &Seen) -> Vec<String> {
    let files = seen.files.iter().filter(|(at, _)| at.ends_with(A));
    files.flat_map(|(_, f)| typed_words(&f.text)).collect()
}

fn page_files(seen: &Seen) -> impl Iterator<Item = (&String, &VaultFile)> {
    let page = |(at, _): &(&String, &VaultFile)| {
        !seen.kept.contains_key(*at) && !at.starts_with(KEPT_FOLDER)
    };
    seen.files.iter().filter(page)
}

/// A kept copy holds the word, and a notice names this copy. A notice that
/// names no page is printed: the person then reads only the copy's file name.
fn copy_holds(seen: &Seen, word: &str) -> bool {
    seen.notices.iter().any(|n| match &n.what {
        What::KeptCopy { at, page, .. } => {
            let holds = seen
                .kept
                .get(at.as_str())
                .is_some_and(|text| typed_words(text).contains(&word.into()));
            if holds && page.is_none() {
                println!("COPY WITHOUT PAGE {word}: {at:?}");
            }
            holds
        }
        _ => false,
    })
}

/// How often the word stands in the store (a line or a title) and in the
/// page files.
fn counts(seen: &Seen, word: &str) -> (usize, usize) {
    let titles = seen
        .titles
        .values()
        .flat_map(|[store, _]| typed_words(store));
    let store = Vec::from_iter(words_of_store(seen).into_iter().chain(titles));
    let files = page_files(seen).flat_map(|(_, f)| typed_words(&f.text));
    let file = Vec::from_iter(files);
    (count(&store, word), count(&file, word))
}

/// The typed word stands at least once in the store and in the page files:
/// a line that became a page holds it in its title and in the line that
/// links to the page.
fn stands(seen: &Seen, word: &str) -> Result<(), String> {
    match counts(seen, word) {
        (s, f) if s >= 1 && f >= 1 => Ok(()),
        _ => kept(seen, word),
    }
}

/// The typed word stands once in the store (a line or a title) and once in
/// the page files, or a told copy holds it.
fn kept(seen: &Seen, word: &str) -> Result<(), String> {
    match counts(seen, word) {
        (1, 1) => Ok(()),
        _ if copy_holds(seen, word) => Ok(()),
        (s, f) => Err(format!(
            "{word}: {s} in the store, {f} in the page files, no told copy\n  files: {:?}\n  kept: {:?}\n  titles: {:?}",
            Vec::from_iter(page_files(seen).map(|(at, f)| (at, &f.text))),
            seen.kept,
            seen.titles,
        )),
    }
}

/// #2267: the person types a word into a line while Holon turns this line into
/// a page; the save comes before, between and after the changes of the turn.
fn word_while_the_line_becomes_a_page() -> Vec<Old> {
    let mut cases = Vec::new();
    for go in [0, 1, 2, 3, 5, 8, 13] {
        for parts in [0, 1, 3, 6] {
            cases.push(Old {
                name: "2267 a word in the file, then Holon turns this line into a page",
                steps: vec![Edit(A, Op::Append, 0), Go(go), TurnToPage("p1", 0, parts)],
                // The turn begins before Holon read the word.
                moment: |trace| no_call(trace, "Edit(", "TurnToPage(", "Read"),
                end: |seen, _| stands(seen, "w7"),
                copy_reported: false,
            });
            cases.push(Old {
                name: "2267 Holon turns the line into a page, then a word in the file",
                steps: vec![TurnToPage("p1", 0, parts), Go(go), Edit(A, Op::Append, 0)],
                // The word comes before Holon wrote the turned file.
                moment: |trace| no_call(trace, "TurnToPage(", "Edit(", "Change"),
                end: |seen, _| stands(seen, "w7"),
                copy_reported: false,
            });
        }
    }
    cases
}

/// #2213: the file is refused, Holon moves its first note to another page, and
/// the person corrects the file and gives the note a new title.
fn refused_file_corrected_after_a_move() -> Vec<Old> {
    let to_p2 = Move {
        page: "p1",
        at: 0,
        to: "p2",
        to_at: 0,
    };
    let mut cases = Vec::new();
    for go in [0, 2, 5, 9, 14] {
        for title in [Op::Append, Op::Replace] {
            cases.push(Old {
                name: "2213 a refused file is corrected with a new title of a note that moved",
                steps: vec![
                    Unparsable(A, true),
                    Rest,
                    to_p2,
                    Go(go),
                    Unparsable(A, false),
                    Edit(A, title, 0),
                ],
                // The refusal was told before the move.
                moment: |trace| {
                    let refused = "Unparsable(\"a.outline\", true)";
                    between(trace, refused, "Move {").is_some_and(|part| {
                        part.iter()
                            .any(|l| l.starts_with("notices") && l.contains("Refused"))
                    })
                },
                end: |seen, _| {
                    let moved = seen.store.get("p2").into_iter().flatten();
                    let l1 = moved.filter(|l| l.id.as_deref() == Some("l1")).count();
                    match l1 {
                        1 => kept(seen, "w7"),
                        n => Err(format!("l1 is {n} times on p2")),
                    }
                },
                copy_reported: true,
            });
        }
    }
    cases
}

/// #2408: a shared page gets a word in Holon, its file goes and comes back,
/// and before Holon reads it again a person types another word; a stop before
/// it comes back too. UNSENT1987 lets Holon's word go with the share
/// (holon-work#2178); each old word and the word of the file stay once.
fn shared_file_goes_and_comes_back() -> Vec<Old> {
    let mut cases = Vec::new();
    for go in [0, 3, 8] {
        for stop in [false, true] {
            let mut steps = vec![
                Share("p1"),
                Holon("p1", Op::Append, 0),
                Go(go),
                DeleteFile(A),
                Rest,
            ];
            if stop {
                steps.push(Crash(0));
            }
            steps.extend([BringBack, Edit(A, Op::Append, 1)]);
            cases.push(Old {
                name: "2408 a shared page with a word of Holon loses its file, it comes back with another word",
                steps,
                moment: |trace| no_call(trace, "BringBack", "Edit(", "Read"),
                end: |seen, start| {
                    let (store, file) = (words_of_store(seen), words_of_file(seen));
                    let mut old = words_of_file(start);
                    old.push("w8".into());
                    let lost = Vec::from_iter(old.iter().filter(|w| {
                        count(&store, w) != 1 || count(&file, w) != 1
                    }));
                    match lost.is_empty() {
                        true => Ok(()),
                        false => Err(format!("not once on both sides: {lost:?}")),
                    }
                },
                copy_reported: false,
            });
        }
    }
    cases
}

/// Each case in both formats and in each order of the looks.
fn holds(cases: Vec<Old>) {
    let mut stats = Stats::default();
    let mut reached = BTreeMap::<&str, (usize, usize)>::new();
    for Old {
        name,
        steps,
        moment,
        end,
        copy_reported,
    } in cases
    {
        for org in [false, true] {
            let case = Case {
                org,
                merges: true,
                orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            };
            let bare = Case {
                steps: Vec::new(),
                ..case.clone()
            };
            let start = stats
                .run(&bare, &bare.orders[0])
                .unwrap_or_else(|red| panic!("the start: {}", red.why));
            for order in &case.orders {
                let seen = stats.run(&case, order);
                let tally = reached.entry(name).or_default();
                tally.0 += 1;
                tally.1 += usize::from(moment(&stats.last_trace));
                let red = match seen.map(|seen| end(&seen, &start).map_err(|why| (why, seen))) {
                    Ok(Ok(())) => continue,
                    Ok(Err((why, seen))) => Red {
                        class: format!("END {name}"),
                        why: format!("{why}\n  {:?}\n  {:?}", seen.store, seen.notices),
                        trace: stats.last_trace.clone(),
                    },
                    Err(red) if copy_reported && only_a_needless_copy(&red) => {
                        let seen = stats
                            .last_broken
                            .take()
                            .expect("a broken run keeps its end");
                        match end(&seen, &start) {
                            Ok(()) => {
                                println!("NEEDLESS COPY {name}: {case:?} {order:?}");
                                continue;
                            }
                            Err(why) => Red {
                                class: format!("END {name}"),
                                why: format!("{why}\n  {:?}\n  {:?}", seen.store, seen.notices),
                                trace: red.trace,
                            },
                        }
                    }
                    Err(red) => red,
                };
                println!("REDCASE {}: {name}: {case:?} {order:?}", red.class);
                stats.red(1, case.clone(), red);
            }
        }
    }
    for (name, (ran, there)) in &reached {
        println!("REACHED {name}: {there} of {ran}");
    }
    let never = Vec::from_iter(reached.iter().filter(|(_, t)| t.1 == 0).map(|(n, _)| *n));
    stats.report();
    assert_eq!(
        never,
        Vec::<&str>::new(),
        "no run reached the moment of these cases"
    );
}

#[test]
fn texts_at_one_moment_a_word_while_its_line_becomes_a_page() {
    holds(word_while_the_line_becomes_a_page());
}

#[test]
fn texts_at_one_moment_a_refused_file_is_corrected_after_a_move() {
    holds(refused_file_corrected_after_a_move());
}

#[test]
fn texts_at_one_moment_a_shared_file_goes_and_comes_back() {
    holds(shared_file_goes_and_comes_back());
}
