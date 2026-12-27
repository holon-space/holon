//! A page below a page is a file of its own, so the file of the upper page does
//! not show its place between the lines. A person moves the lines of that file.

use super::Step::*;
use super::cases::ORDERS;
use super::*;

const N: &str = "c.outline";
const PAGE: &str = "p3";

/// COUNT: the store took a move of lines beside a page between them.
pub(super) const LINES_MOVED: &str = "lines moved in a page with a page between them";
/// KNOWN GAP, card "A page below a line loses its place when the line goes to
/// another file".
pub(super) const BEHIND_CARRIED_LINES: &str = "a page that stood first below a line, or behind its blocks, fell behind the lines there when they went to another page";
/// COUNT: a page went to the place that a person gave it in a file, where it
/// was still a line.
pub(super) const PUT_BY_A_PERSON: &str =
    "a page went to the place that a person gave it in a file while it was a line";
const PAGE_JUMPS: &str = "a page went to another place between lines that did not move: ";

fn below(state: &StoreState, parent: &EntityUri) -> Vec<EntityUri> {
    state.children.get(parent).cloned().unwrap_or_default()
}

fn is_page(store: &StoreState, id: &EntityUri) -> bool {
    store.blocks[id].is_page()
}

/// A page stood first below `parent`, or behind its images and source blocks
/// only: a store puts these before all others. The parent is a line that went
/// to another page with all below it, and now all pages there stand behind all
/// lines, further pages of the row too. A last line that no file shows was not
/// carried: it stays last.
fn fell_behind_carried_lines(
    [before, now]: [&StoreState; 2],
    parent: &EntityUri,
    [was, is]: [&[&EntityUri]; 2],
    is_in_a_file: &dyn Fn(&EntityUri) -> bool,
) -> bool {
    let not_carried = |id: &EntityUri| !is_page(before, id) && !is_in_a_file(id);
    let stay = (was.iter().rev().zip(is.iter().rev()))
        .take_while(|(was, is)| was == is && not_carried(was))
        .count();
    let [was, is] = [was, is].map(|row| &row[..row.len() - stay]);
    let (pages, lines): (Vec<_>, Vec<_>) = was.iter().copied().partition(|id| is_page(before, id));
    let mut headlines =
        (was.iter()).filter(|id| before.blocks[**id].content_type == holon_api::ContentType::Text);
    let is_line = [before, now].iter().all(|store| !is_page(store, parent));
    is_line
        && before.page_of(parent) != now.page_of(parent)
        && headlines.next().is_some_and(|id| is_page(before, id))
        && is == [lines, pages].concat()
}

/// The lines whose order to a line beside them a person changed in a file, each
/// with the new row: the lines below the same parent.
pub(super) fn rows_by_a_person(
    before: &[Line],
    now: &[Line],
) -> BTreeMap<EntityUri, Vec<EntityUri>> {
    let rows = |lines: &[Line]| {
        let mut rows = BTreeMap::<Option<usize>, Vec<EntityUri>>::new();
        for (at, line) in lines.iter().enumerate() {
            let parent = lines[..at].iter().rposition(|l| l.depth < line.depth);
            let ids = line.id.iter().map(|id| EntityUri::block(id));
            rows.entry(parent).or_default().extend(ids);
        }
        Vec::from_iter(rows.into_values())
    };
    let old = rows(before);
    let mut given = BTreeMap::new();
    for row in rows(now) {
        for (at, id) in row.iter().enumerate() {
            let Some(was) = old.iter().find(|was| was.contains(id)) else {
                continue;
            };
            let first = |of: &Vec<EntityUri>| of.iter().position(|i| i == id);
            let turned = (was.iter().enumerate()).any(|(n, other)| {
                let now = row.iter().position(|i| i == other);
                now.is_some_and(|now| (now < at) != (Some(n) < first(was)))
            });
            if turned {
                given.insert(id.clone(), row.clone());
            }
        }
    }
    given
}

/// The blocks that both rows have stand in one order.
fn in_one_order(a: &[EntityUri], b: &[EntityUri]) -> bool {
    let in_b = a.iter().filter(|id| b.contains(id));
    in_b.eq(b.iter().filter(|id| a.contains(id)))
}

/// Only one page has another place, and all stand as a person put them in a
/// file while that page was a line.
fn put_by_a_person(
    given: &BTreeMap<EntityUri, Vec<EntityUri>>,
    now: &StoreState,
    [was, is]: [&[&EntityUri]; 2],
) -> bool {
    given.iter().any(|(page, row)| {
        let others = |of: &[&EntityUri]| {
            Vec::from_iter(of.iter().copied().filter(|id| *id != page).cloned())
        };
        is.contains(&page)
            && is_page(now, page)
            && others(was) == others(is)
            && row
                .iter()
                .filter(|id| is.contains(id))
                .eq(is.iter().copied())
    })
}

/// One change of the store by a job. A page keeps its place between the lines
/// unless a line beside it moves. The jumps, the changes with moved lines, and
/// the jumps of the known gap, and those to the place that a person gave.
/// `given` loses each row that the store has now.
pub(super) fn pages_that_jump(
    before: &StoreState,
    now: &StoreState,
    is_in_a_file: &dyn Fn(&EntityUri) -> bool,
    given: &mut BTreeMap<EntityUri, Vec<EntityUri>>,
) -> (Vec<String>, u64, u64, u64) {
    let (mut jumps, mut moves, mut gaps, mut put) = (Vec::new(), 0, 0, 0);
    for parent in before.children.keys().filter(|parent| **parent != root()) {
        let (was, is) = (below(before, parent), below(now, parent));
        let stays = |id: &&EntityUri| {
            was.contains(id) && is.contains(id) && is_page(before, id) == is_page(now, id)
        };
        let [was, is] = [&was, &is].map(|row| Vec::from_iter(row.iter().filter(stays)));
        if !was.iter().any(|id| is_page(before, id)) {
            continue;
        }
        let lines = |row: &[&EntityUri]| {
            Vec::from_iter(
                row.iter()
                    .filter(|id| !is_page(before, id))
                    .map(|id| id.id().to_string()),
            )
        };
        if lines(&was) != lines(&is) {
            moves += 1;
        } else if was != is {
            if fell_behind_carried_lines([before, now], parent, [&was, &is], is_in_a_file) {
                gaps += 1;
            } else if put_by_a_person(given, now, [&was, &is]) {
                put += 1;
            } else {
                jumps.push(format!("{PAGE_JUMPS}{was:?} are {is:?} below {parent:?}"));
            }
        }
    }
    given.retain(|id, row| {
        let block = now.blocks.get(id);
        block.is_some_and(|block| !in_one_order(row, &below(now, &block.parent_id)))
    });
    (jumps, moves, gaps, put)
}

/// The page has the lines a, b, c, d and so on. Those named in `pages` become
/// pages in Holon, and then a person saves the file.
struct Reorder {
    lines: usize,
    pages: &'static str,
    save: fn(&mut Files),
    want: &'static str,
    /// The end of the sync before this one, where it was another. Holon moves
    /// the fewest lines, and a page stays where it is; there it went with the
    /// line before it.
    old: Option<&'static str>,
}

fn shift(files: &mut Files, at: usize, count: usize, to: usize) {
    files.step(ShiftIn(N, Shift { at, count, to }));
}

fn save_with(files: &mut Files, change: fn(&mut Vec<OutlineLine>)) {
    let mut outline = files.can_read(N).expect("the page has its file");
    change(&mut outline.lines);
    files.save(N, &outline);
}

const REORDERS: [Reorder; 11] = [
    // A move over the page, beside it, and behind a page that is first.
    Reorder {
        lines: 4,
        pages: "b",
        save: |f| shift(f, 1, 1, 0),
        want: "b c a d",
        old: Some("c a b d"),
    },
    Reorder {
        lines: 4,
        pages: "b",
        save: |f| shift(f, 2, 1, 1),
        want: "a b d c",
        old: None,
    },
    Reorder {
        lines: 4,
        pages: "a",
        save: |f| shift(f, 1, 1, 0),
        want: "a c b d",
        old: None,
    },
    // The lines on both sides of the pages change places.
    Reorder {
        lines: 5,
        pages: "bc",
        save: |f| shift(f, 0, 1, 2),
        want: "b c d e a",
        old: Some("d e a b c"),
    },
    Reorder {
        lines: 5,
        pages: "bd",
        save: |f| shift(f, 1, 1, 0),
        want: "b c a d e",
        old: Some("c d a b e"),
    },
    // The line before the page leaves: deleted, to another file, below another
    // line.
    Reorder {
        lines: 4,
        pages: "c",
        save: |f| f.step(Edit(N, Op::Delete, 1)),
        want: "a c d",
        old: None,
    },
    Reorder {
        lines: 4,
        pages: "b",
        save: |f| f.step(Edit(N, Op::Delete, 0)),
        want: "b c d",
        old: None,
    },
    Reorder {
        lines: 4,
        pages: "c",
        save: |f| {
            f.step(Carry(Carried {
                from: N,
                at: 1,
                to: "b.outline",
                to_at: 2,
                what: CarryWhat::CutAlone,
                paste_first: true,
                between: 6,
                typed: None,
            }));
        },
        want: "a c d",
        old: None,
    },
    Reorder {
        lines: 4,
        pages: "c",
        save: |f| save_with(f, |lines| lines[1].depth = 1),
        want: "a c d",
        old: None,
    },
    // No line gets another place.
    Reorder {
        lines: 4,
        pages: "b",
        save: |f| save_with(f, |_| ()),
        want: "a b c d",
        old: None,
    },
    Reorder {
        lines: 4,
        pages: "b",
        save: |f| f.step(Edit(N, Op::Append, 2)),
        want: "a b c d",
        old: None,
    },
];

/// The blocks directly below the page, by the letters that they began with.
fn letters(files: &Files, names: &[EntityUri]) -> String {
    let letter = |id: &EntityUri| match names.iter().position(|name| name == id) {
        Some(n) => char::from(b'a' + u8::try_from(n).unwrap()).to_string(),
        None => id.to_string(),
    };
    let row = below(&files.store.mem, &EntityUri::block(PAGE));
    Vec::from_iter(row.iter().map(letter)).join(" ")
}

fn faults_of(case: &Reorder, org: bool, order: &[usize]) -> Vec<String> {
    let mut files = Files::new(org, order);
    files.start();
    files.rest().expect("the start is at rest");
    files.step(NewPage("c"));
    for at in 1..case.lines {
        files.step(Holon(PAGE, Op::Add, at - 1));
    }
    files.rest().expect("the new page gets its file");
    let names = below(&files.store.mem, &EntityUri::block(PAGE));
    assert_eq!(names.len(), case.lines);
    let mut pages = Vec::new();
    for (before, letter) in case.pages.bytes().enumerate() {
        let at = usize::from(letter - b'a');
        files.step(ToPage(PAGE, at - before));
        files.rest().expect("the page gets its file");
        assert!(
            files.store.mem.blocks[&names[at]].is_page(),
            "RIG: {letter} is no page"
        );
        pages.push(names[at].id().to_string());
    }
    let was = letters(&files, &names);
    let pages_of = |files: &Files| {
        let of = |page: &String| {
            let home = files.home_of(page).expect("the page has a file");
            (home.clone(), files.disk.text(&home).unwrap().to_string())
        };
        Vec::from_iter(pages.iter().map(of))
    };
    let own = pages_of(&files);
    let text = |files: &Files| files.disk.text(N).expect("the page has a file").to_string();
    let text_before = text(&files);

    (case.save)(&mut files);
    let mut faults = Vec::new();
    let rest = |files: &mut Files, faults: &mut Vec<String>| {
        if let Err(broken) = files.rest() {
            faults.push(format!("judge {broken:?}"));
        }
    };
    rest(&mut files, &mut faults);
    let first = letters(&files, &names);
    let (version, texts) = (files.store.mem.version_text(), files.files_view());
    rest(&mut files, &mut faults);
    let quiet = files.store.mem.version_text() == version && files.files_view() == texts;
    files.step(Edit(N, Op::Append, 0));
    rest(&mut files, &mut faults);
    let next = letters(&files, &names);

    let idle = |step: &&String| step.ends_with("did nothing");
    assert_eq!(files.done.keys().find(idle), None, "RIG");
    if first != case.want {
        faults.push(format!(
            "ORDER {was} is {first}, not {}\n--- file before\n{text_before}--- file after\n{}",
            case.want,
            text(&files)
        ));
    }
    if !quiet {
        faults.push("SECOND ROUND: Holon changes something without a new act".into());
    }
    if next != first {
        faults.push(format!("SECOND SAVE: {first} is {next} after a word"));
    }
    if pages_of(&files) != own {
        faults.push(format!("PAGE FILE: {own:?} is {:?}", pages_of(&files)));
    }
    faults
}

// Fixed cases, not a PBT: they are the 11 cases of the old sync. The random
// world draws the same acts, and `pages_that_jump` judges each change there.
#[test]
fn files_a_person_moves_the_lines_around_a_page() {
    let (mut runs, mut red) = (0, 0);
    for (n, case) in REORDERS.iter().enumerate() {
        let mut shown = false;
        let mut red_here = 0;
        for org in [false, true] {
            for order in ORDERS {
                runs += 1;
                let faults = faults_of(case, org, order);
                red_here += usize::from(!faults.is_empty());
                if !faults.is_empty() && !std::mem::replace(&mut shown, true) {
                    println!(
                        "case {}, org {org}, {order:?}: {}",
                        n + 1,
                        faults.join("\n")
                    );
                }
            }
        }
        println!(
            "done: BETWEEN case {} pages {} old {:?}: {red_here} of 12 red",
            n + 1,
            case.pages,
            case.old
        );
        red += red_here;
    }
    assert_eq!(red, 0, "{red} of {runs} runs are red");
}

/// The line l1 gets a page as its first child, or between two lines, and goes
/// with all below it from a.outline to b.outline. The page, and what the judge
/// says.
fn carried_with_a_page(org: bool, order: &[usize], between: bool) -> (Files, EntityUri, String) {
    let l1 = EntityUri::block("l1");
    let mut files = Files::new(org, order);
    files.start();
    files.rest().expect("the start is at rest");
    if between {
        files.step(Holon("p1", Op::AddBelow, 0));
        files.rest().expect("the new line is in the file");
    }
    files.step(NewPageBelow("p1", "n", 0));
    files.rest().expect("the new page gets its file");
    let row = below(&files.store.mem, &l1);
    if between {
        let place = Place {
            parent: l1.clone(),
            after: Some(row[1].clone()),
        };
        let block = row[0].clone();
        files
            .holon(&[BlockWrite::Move { block, place }])
            .expect("the page can move");
        files.rest().expect("the page is between the lines");
    }
    let is_page_there = Vec::from_iter(
        below(&files.store.mem, &l1)
            .iter()
            .map(|id| is_page(&files.store.mem, id)),
    );
    let want: &[bool] = if between {
        &[false, true, false]
    } else {
        &[true, false]
    };
    assert_eq!(is_page_there, want, "RIG");
    files.step(Carry(Carried {
        from: "a.outline",
        at: 0,
        to: "b.outline",
        to_at: 1,
        what: CarryWhat::CutWithAllBelow,
        paste_first: true,
        between: 1,
        typed: None,
    }));
    let end = files
        .rest()
        .err()
        .map_or(String::new(), |red| format!("{red:?}"));
    let there = files.store.mem.page_of(&l1);
    assert_eq!(there, Some(EntityUri::block("p2")), "RIG");
    (files, row[0].clone(), end)
}

/// The runs in which the page is below the line, and not at `place` there.
fn at_another_place(between: bool, place: usize) -> Vec<String> {
    let mut wrong = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            let (files, page, end) = carried_with_a_page(org, order, between);
            let row = below(&files.store.mem, &EntityUri::block("l1"));
            let is = row.iter().position(|id| *id == page);
            if is.is_some_and(|is| is != place) {
                let count = files.excused.get(BEHIND_CARRIED_LINES);
                wrong.push(format!(
                    "org {org}, {order:?}: counted {count:?}, judge {end:?}"
                ));
            }
        }
    }
    wrong
}

/// Red until the repair of `BEHIND_CARRIED_LINES`; no text is lost.
// Fixed cases, not a PBT: the random world draws these acts, and
// `pages_that_jump` counts them there.
#[test]
#[ignore = "known red: Keep the place of a page below a line that you cut into another file"]
fn files_known_red_a_page_below_a_line_that_goes_to_another_file_keeps_its_place() {
    let wrong = at_another_place(false, 0);
    assert!(
        wrong.is_empty(),
        "the page fell behind the line: {wrong:#?}"
    );
}

/// Red until the repair of `BEHIND_CARRIED_LINES`; no text is lost. The judge
/// does not excuse a page between two lines.
// Fixed cases, not a PBT: the random world draws these acts, and
// `pages_that_jump` judges them there.
#[test]
#[ignore = "known red: Keep the place of a page below a line that you cut into another file"]
fn files_known_red_a_page_between_two_lines_that_go_to_another_file_keeps_its_place() {
    let wrong = at_another_place(true, 1);
    assert!(
        wrong.is_empty(),
        "the page fell behind the lines: {wrong:#?}"
    );
}

/// Red until a page goes along when Holon reads the cut before the paste: it
/// stays on the page that the line left, and no notice tells of it.
// Fixed cases, not a PBT: the judge has no rule for the line above a page.
#[test]
#[ignore = "known red: Keep the place of a page below a line that you cut into another file"]
fn files_known_red_a_page_goes_along_with_the_line_above_it() {
    let mut wrong = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            let (files, page, _) = carried_with_a_page(org, order, false);
            let parent = &files.store.mem.blocks[&page].parent_id;
            if *parent != EntityUri::block("l1") {
                wrong.push(format!("org {org}, {order:?}: below {parent:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "the page stayed behind: {wrong:#?}");
}

/// Of the lines a, b, c and d, b is a page. A job puts it at each place, and a
/// person had put it at each place in the file, beside the lines as they are or
/// turned. Only the place of the person is no jump, and only once.
// Fixed cases, not a PBT: they are all cases of one page beside three lines.
#[test]
fn files_a_page_jumps_only_to_the_place_that_a_person_gave_it() {
    let mut files = Files::new(false, &[0]);
    files.start();
    files.rest().expect("the start is at rest");
    files.step(NewPage("c"));
    for at in 1..4 {
        files.step(Holon(PAGE, Op::Add, at - 1));
    }
    files.step(ToPage(PAGE, 1));
    let parent = EntityUri::block(PAGE);
    let was = files.store.mem.clone();
    let row = below(&was, &parent);
    let page = row[1].clone();
    assert!(row.len() == 4 && is_page(&was, &page), "RIG: {row:?}");
    let lines = [&row[0], &row[2], &row[3]].map(EntityUri::clone);
    let turned = [&row[3], &row[0], &row[2]].map(EntityUri::clone);
    let with_page = |lines: &[EntityUri], at: usize| {
        let mut row = lines.to_vec();
        row.insert(at, page.clone());
        row
    };
    let mut excused = 0;
    for beside in [&lines, &turned] {
        for (to, person) in (0..4).flat_map(|to| (0..4).map(move |person| (to, person))) {
            let mut now = was.clone();
            now.children.insert(parent.clone(), with_page(&lines, to));
            let mut given = BTreeMap::from([(page.clone(), with_page(beside, person))]);
            let (jumps, _, _, put) = pages_that_jump(&was, &now, &|_| true, &mut given);
            let is_there = below(&now, &parent) == with_page(beside, person);
            let case = format!("to {to}, a person put it to {person} of {beside:?}");
            let want = match (to == 1, is_there) {
                (true, _) => (0, 0),
                (false, true) => (0, 1),
                (false, false) => (1, 0),
            };
            assert_eq!((jumps.len(), put), want, "{case}");
            assert_eq!(given.is_empty(), is_there, "{case}");
            if put > 0 {
                let (back, _, _, put) = pages_that_jump(&now, &was, &|_| true, &mut given);
                assert_eq!((back.len(), put), (1, 0), "{case}, and back");
                excused += 1;
            }
        }
    }
    assert_eq!(excused, 3, "each other place of the page, once");
}
