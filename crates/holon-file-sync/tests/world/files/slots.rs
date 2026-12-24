//! A person cuts a line from one file and saves it, with a new stamp, into the
//! old text of another page, which waits in its slot. The file that lost the
//! line is taken in first, so nothing says yet that the slot has it. Or the
//! slot is taken in first, while the line still lives on its old page.
//!
//! Or a person cuts a line from the old text in the slot, and pastes it into
//! another file, and the slot is taken in first. A text that lacks a line
//! deletes nothing in a slot, so the paste is a second line.
//!
//! Or the line is only copied into the slot: it stays where it lives, and a
//! copy with a new text is a line of its own.
//!
//! No draw: the order of the two take-ins is held, and all else is listed.

use super::super::disk::SLOT_FOLDER;
use super::*;

const FROM: &str = "a.outline";
const TO: &str = "b.outline";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    IntoSlot,
    IntoSlotFirst,
    OutOfSlot,
    CopiedIntoSlot,
}

#[derive(Debug, Clone, Copy)]
struct Order {
    org: bool,
    way: Way,
    /// The line of the text that is cut.
    at: usize,
    new_text: bool,
    /// So many calls and events after the store lost the line, or after the
    /// slot began to be taken in, the process ends, and the store on the disk
    /// is so many saves older.
    stop: Option<(usize, usize)>,
    looks: &'static [usize],
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Into {
    Slot,
    File,
}

#[derive(Debug, PartialEq)]
struct End {
    store: View,
    files: View,
    hidden: BTreeMap<String, String>,
}

struct Ran {
    /// The store before the person saved.
    before: View,
    end: End,
    /// A record names a commit that the store at the start lacks.
    lost_commit: bool,
    /// The slot was taken in again after the rest.
    again: bool,
    line: OutlineLine,
    was: OutlineLine,
    /// The hidden value of the line before it was cut.
    secret: Option<String>,
    trace: Vec<String>,
    files: Files,
}

/// One step without the calls of `held` and without the news of `file`.
fn step_without(files: &mut Files, held: fn(&Kind) -> bool, file: &str) {
    let mut calls = files.free_calls().into_iter();
    let call = calls.find(|id| !held(&files.hub.open_kind(*id)));
    let news = (files.touched.iter()).position(|touched| touched.as_str() != file);
    if let Some(id) = call {
        files.release(id, false, Fault::None);
    } else if let Some(at) = news {
        let touched = files.touched.remove(at);
        files.tell(Event::FileTouched(touched));
    } else {
        files.go_on(files.now.awake + Duration::from_secs(1));
    }
}

/// The look at the slot waits until the store lost the line.
fn until_it_goes(files: &mut Files, line: &EntityUri) {
    for _ in 0..STEP_GUARD {
        if !files.store.mem.is_live(line) {
            return;
        }
        let of_slot = |kind: &Kind| matches!(kind, Kind::LookAtSlot | Kind::ReadSlot);
        step_without(files, of_slot, "");
    }
    panic!("the store keeps {line:?}\n{}", files.trace.join("\n"));
}

/// Nobody tells Holon of the paste until the slot is taken in.
fn until_the_slot_is_taken(files: &mut Files, stop: Option<usize>) {
    let before = files.trace.len();
    for _ in 0..STEP_GUARD {
        if files.trace[before..]
            .iter()
            .any(|l| l.contains("-> TakeSlot"))
        {
            for _ in 0..stop.unwrap_or(40) {
                step_without(files, |_| false, FROM);
            }
            return;
        }
        step_without(files, |_| false, FROM);
    }
    panic!("nothing takes the slot in\n{}", files.trace.join("\n"));
}

/// Holon writes b.outline, so its text comes off into a slot: the file number
/// of that text, the text and its lines.
fn text_in_slot(files: &mut Files) -> (u64, String, Outline) {
    let inode = files.disk.inode_of(TO).unwrap();
    let old = files.disk.text(TO).unwrap().to_string();
    let in_program = files.outline(TO).unwrap();
    files.holon_edit("p2", Op::Append, 2).unwrap();
    let in_slot = |files: &Files| {
        let mut names = files.disk.names.iter();
        names.any(|(name, i)| *i == inode && name.starts_with(SLOT_FOLDER))
    };
    while !in_slot(files) {
        files.do_go(1);
    }
    (inode, old, in_program)
}

fn end_of(order: Order, into: Into) -> Ran {
    let mut files = Files::new(order.org, order.looks);
    files.start();
    files.rest().expect("the two sides meet");
    let (inode, old, mut in_program) = text_in_slot(&mut files);

    let id_of = |line: &OutlineLine| line.id.clone().unwrap();
    let from = match order.way {
        Way::IntoSlot | Way::IntoSlotFirst | Way::CopiedIntoSlot => files.outline(FROM).unwrap(),
        Way::OutOfSlot => in_program.clone(),
    };
    let was = from.lines[order.at].clone();
    let before = files.store_view();
    let mut line = was.clone();
    if order.new_text {
        line.text = files.ledger.new_word();
    }
    let secret = files.seen().hidden.get(&id_of(&line)).cloned();
    let paste = |files: &mut Files, name| {
        let behind = files.outline(name).unwrap().lines.pop();
        files.paste(name, behind.as_ref(), std::slice::from_ref(&line));
    };
    match (order.way, into) {
        (Way::IntoSlot | Way::IntoSlotFirst | Way::CopiedIntoSlot, _) => {
            if order.way != Way::CopiedIntoSlot {
                files.cut(FROM, std::slice::from_ref(&was));
            }
            if into == Into::Slot {
                in_program.lines.push(OutlineLine {
                    depth: 0,
                    ..line.clone()
                });
                assert!(files.disk.write_inode(inode, &text_with(&old, &in_program)));
            }
            if order.way != Way::IntoSlot && into == Into::Slot {
                until_the_slot_is_taken(&mut files, order.stop.map(|(calls, _)| calls));
            } else {
                until_it_goes(&mut files, &EntityUri::block(&id_of(&line)));
            }
        }
        (Way::OutOfSlot, Into::Slot) => {
            for more in below(&in_program.lines, order.at) {
                in_program.lines[more].depth -= 1;
            }
            in_program.lines.remove(order.at);
            assert!(files.disk.write_inode(inode, &text_with(&old, &in_program)));
            paste(&mut files, FROM);
            until_the_slot_is_taken(&mut files, order.stop.map(|(calls, _)| calls));
        }
        (Way::OutOfSlot, Into::File) => {
            files.cut(TO, std::slice::from_ref(&was));
            paste(&mut files, FROM);
        }
    }
    let mut lost_commit = false;
    if let Some((calls, older)) = order.stop {
        let slot_first = order.way != Way::IntoSlot && into == Into::Slot;
        if !slot_first {
            files.do_go(calls);
        }
        files.crash(older);
        let mut named = (files.records.disk.files.iter()).filter_map(|r| r.store.as_ref());
        lost_commit = named.any(|version| !files.store.saved.contains(version));
    }
    if order.way != Way::OutOfSlot && into == Into::File {
        paste(&mut files, TO);
    }
    files.pass(REST);
    let end = End {
        store: files.store_view(),
        files: files.files_view(),
        hidden: files.seen().hidden,
    };
    files
        .trace
        .push(format!("notices {:?}", files.seen().notices));
    let take_ins = |files: &Files| {
        let lines = files.trace.iter();
        lines.filter(|l| l.contains("-> TakeSlot")).count()
    };
    let at_rest = take_ins(&files);
    files.pass(REST);
    Ran {
        before,
        lost_commit,
        again: take_ins(&files) > at_rest,
        end,
        line,
        was,
        secret,
        trace: files.trace.clone(),
        files,
    }
}

/// The lines that are the cut one, by the id or by the text, with their pages.
fn stands<'v>(view: &'v View, line: &OutlineLine) -> Vec<(&'v str, &'v str)> {
    let pages = view.iter();
    let lines = pages.flat_map(|(page, lines)| lines.iter().map(move |l| (page.as_str(), l)));
    lines
        .filter(|(_, l)| l.id == line.id || l.text == line.text)
        .map(|(page, l)| (page, l.text.as_str()))
        .collect()
}

type Kinds = Vec<&'static str>;

fn without(view: &View, id: Option<&String>) -> View {
    let mut view = view.clone();
    for lines in view.values_mut() {
        lines.retain(|l| l.id.as_ref() != id);
    }
    view
}

/// LOSTMOVE1987: the line stands once, as pasted, on its old page, and all
/// else is as in the twin.
fn is_back(end: &End, twin: &End, line: &OutlineLine, secret: Option<&String>) -> bool {
    let id = line.id.as_ref();
    let same = |a: &View, b: &View| {
        stands(a, line) == [("p1", line.text.as_str())] && without(a, id) == without(b, id)
    };
    same(&end.store, &twin.store)
        && same(&end.files, &twin.files)
        && end.hidden.get(id.unwrap()) == secret
        && end.hidden == twin.hidden
}

/// The store lost the cut, so Holon wrote the line into its old file again, and
/// the slot then has an edited copy of a line that stands: both stay
/// (SLOTOLDSTORE1987).
fn is_back_beside_its_paste(
    end: &End,
    twin: &End,
    was: &OutlineLine,
    line: &OutlineLine,
    secret: Option<&String>,
) -> bool {
    let (id, was, new) = (&was.id, was.text.as_str(), &line.text);
    let others = |view: &View| {
        let mut view = without(view, id.as_ref());
        for lines in view.values_mut() {
            lines.retain(|l| l.text != *new);
        }
        view
    };
    let on_old_page = |view: &View| view["p1"].iter().any(|l| l.id == *id && l.text == was);
    let same = |a: &View, b: &View| {
        stands(a, line) == [("p1", was), ("p2", new.as_str())]
            && on_old_page(a)
            && others(a) == others(b)
    };
    was != new
        && same(&end.store, &twin.store)
        && same(&end.files, &twin.files)
        && end.hidden.get(id.as_ref().unwrap()) == secret
        && end.hidden == twin.hidden
}

/// The person deletes the line of this text in this file: does the other one
/// stand alone then?
fn one_goes(slot: &mut Ran, name: &str, gone: &str, stays: (&str, &str)) -> bool {
    let files = &mut slot.files;
    let lines = files.outline(name).unwrap().lines;
    let line = lines.into_iter().find(|l| l.text == gone).unwrap();
    files.cut(name, &[line]);
    files.pass(REST);
    [files.store_view(), files.files_view()].iter().all(|view| {
        let all = view
            .iter()
            .flat_map(|(page, lines)| lines.iter().map(move |l| (page.as_str(), l.text.as_str())));
        let two = [gone, stays.1];
        all.filter(|(_, text)| two.contains(text))
            .collect::<Vec<_>>()
            == [stays]
    })
}

// Not drawn: each way in which the double can be wrong.
#[test]
fn a_line_is_back_beside_its_paste_only_when_the_text_was_edited() {
    let line = |id: &str, text: &str| Line {
        id: Some(id.into()),
        depth: 0,
        text: text.into(),
    };
    let end = |p1: &[Line], p2: &[Line], value: Option<&str>| {
        let view = View::from([("p1".into(), p1.to_vec()), ("p2".into(), p2.to_vec())]);
        End {
            store: view.clone(),
            files: view,
            hidden: value.map(|v| ("l1".into(), v.into())).into_iter().collect(),
        }
    };
    let pasted = |text: &str| OutlineLine {
        depth: 0,
        text: text.into(),
        shown: None,
        id: Some("l1".into()),
        outside: BTreeMap::new(),
    };
    let (l1, l2, copy) = (line("l1", "w1"), line("l2", "w2"), line("copy", "w8"));
    let secret = String::from("s");
    let is = |end_now: &End, new: &str| {
        let twin = end(&[l2.clone()], &[line("l1", new)], Some("s"));
        is_back_beside_its_paste(end_now, &twin, &pasted("w1"), &pasted(new), Some(&secret))
    };
    let both = [l1.clone(), l2.clone()];
    assert!(is(&end(&both, &[copy.clone()], Some("s")), "w8"));
    for (what, wrong) in [
        ("the edited text is gone", end(&both, &[], Some("s"))),
        (
            "the original is gone",
            end(&[l2.clone()], &[copy.clone()], Some("s")),
        ),
        ("no value", end(&both, &[copy.clone()], None)),
        (
            "another line is gone",
            end(&[l1.clone()], &[copy.clone()], Some("s")),
        ),
        (
            "the paste has the id",
            end(
                &[line("copy", "w1"), l2.clone()],
                &[line("l1", "w8")],
                Some("s"),
            ),
        ),
        (
            "three times",
            end(&both, &[copy.clone(), copy.clone()], Some("s")),
        ),
    ] {
        assert!(!is(&wrong, "w8"), "{what}");
    }
    let equal = end(&both, &[line("copy", "w1")], Some("s"));
    assert!(!is(&equal, "w1"), "equal text is one line");
}

/// The line stays on its page, and nothing else changes.
fn kinds_of_copy(slot: &Ran) -> Kinds {
    let id = slot.line.id.as_ref();
    let one = [("p1", slot.line.text.as_str())];
    let views = [&slot.end.store, &slot.end.files];
    let all = [
        (
            "not once on its page",
            views.iter().any(|view| stands(view, &slot.line) != one),
        ),
        (
            "other lines",
            (views.iter()).any(|view| without(view, id) != without(&slot.before, id)),
        ),
        (
            "hidden value",
            slot.end.hidden.get(id.unwrap()) != slot.secret.as_ref(),
        ),
    ];
    (all.iter().filter(|(_, is)| *is).map(|(kind, _)| *kind)).collect()
}

/// The line stays on its page as it was, and the paste is a line of its own.
fn kinds_of_two(slot: &Ran, way: Way) -> Kinds {
    let id = slot.was.id.as_ref().unwrap();
    let (was, new) = (slot.was.text.as_str(), slot.line.text.as_str());
    let (both, paste_on) = match way {
        Way::CopiedIntoSlot => ([("p1", was), ("p2", new)], "p2"),
        _ => ([("p1", new), ("p2", was)], "p1"),
    };
    let ids = |page: &str| -> Vec<_> {
        let lines = slot.end.store[page].iter();
        lines.filter_map(|l| l.id.clone()).collect()
    };
    // Without the line above it, its child can stand before it or behind it.
    let old_page = [["l4", "l5", "l6"], ["l5", "l4", "l6"]];
    let all = [
        (
            "not two in the store",
            stands(&slot.end.store, &slot.line) != both,
        ),
        (
            "not two in the files",
            stands(&slot.end.files, &slot.line) != both,
        ),
        ("the paste has the id", ids(paste_on).contains(id)),
        (
            "lines of the old page",
            match way {
                Way::CopiedIntoSlot => slot.end.store["p1"] != slot.before["p1"],
                _ => !old_page.iter().any(|lines| ids("p2") == lines),
            },
        ),
        (
            "hidden value",
            slot.end.hidden.get(id) != slot.secret.as_ref(),
        ),
    ];
    (all.iter().filter(|(_, is)| *is).map(|(kind, _)| *kind)).collect()
}

/// What differs from one line, with its hidden value, on `page`.
fn kinds(end: &End, twin: &End, line: &OutlineLine, secret: Option<&String>, page: &str) -> Kinds {
    let id = line.id.as_ref().unwrap();
    let views = [&end.store, &end.files].map(|view| stands(view, line));
    let others = |end: &End| {
        let mut hidden = end.hidden.clone();
        hidden.remove(id);
        hidden
    };
    let one = |is: &dyn Fn(&str, &str) -> bool| {
        (views.iter()).any(|at| matches!(at[..], [(on, text)] if !is(on, text)))
    };
    let all = [
        ("lost", views.iter().any(Vec::is_empty)),
        ("twice", views.iter().any(|at| at.len() > 1)),
        ("other text", one(&|_, text| text == line.text)),
        ("other page", one(&|on, _| on == page)),
        ("hidden value", end.hidden.get(id) != secret),
        (
            "hidden value, pasted into the file",
            twin.hidden.get(id) != secret,
        ),
        ("hidden value of another line", others(end) != others(twin)),
        ("lines of the store", end.store != twin.store),
        ("lines of the files", end.files != twin.files),
    ];
    all.iter()
        .filter(|(_, is)| *is)
        .map(|(kind, _)| *kind)
        .collect()
}

fn stands_as_ruled(way: Way, at: usize) {
    let stops = [0, 1].map(|older| (0..5).map(move |calls| Some((calls, older))));
    let stops: Vec<_> = std::iter::once(None)
        .chain(stops.into_iter().flatten())
        .collect();
    let (mut lost_moves, mut doubled) = (0, 0);
    let mut red: BTreeMap<Kinds, (Vec<Order>, String)> = BTreeMap::new();
    for org in [false, true] {
        for new_text in [false, true] {
            for &stop in &stops {
                for looks in [&[0][..], &[LAST]] {
                    let order = Order {
                        org,
                        way,
                        at,
                        new_text,
                        stop,
                        looks,
                    };
                    let mut slot = end_of(order, Into::Slot);
                    // A copy has no cut that a twin could see.
                    let twin = (way != Way::CopiedIntoSlot).then(|| end_of(order, Into::File));
                    let secret = slot.secret.clone();
                    let secret = secret.as_ref();
                    let mut kinds = match (way, &twin) {
                        (_, None) if new_text => kinds_of_two(&slot, way),
                        (_, None) => kinds_of_copy(&slot),
                        (Way::OutOfSlot, _) => kinds_of_two(&slot, way),
                        (_, Some(twin))
                            if slot.lost_commit
                                && is_back(&slot.end, &twin.end, &slot.line, secret) =>
                        {
                            lost_moves += 1;
                            Kinds::new()
                        }
                        (_, Some(twin))
                            if slot.lost_commit
                                && is_back_beside_its_paste(
                                    &slot.end, &twin.end, &slot.was, &slot.line, secret,
                                ) =>
                        {
                            doubled += 1;
                            let (was, new) = (slot.was.text.clone(), slot.line.text.clone());
                            // Each of the two goes in every second case.
                            let alone = match doubled % 2 {
                                0 => one_goes(&mut slot, FROM, &was, ("p2", &new)),
                                _ => one_goes(&mut slot, TO, &new, ("p1", &was)),
                            };
                            match alone {
                                true => Kinds::new(),
                                false => {
                                    slot.trace = slot.files.trace.clone();
                                    vec!["the double is back after one line was deleted"]
                                }
                            }
                        }
                        (_, Some(twin)) => kinds(&slot.end, &twin.end, &slot.line, secret, "p2"),
                    };
                    if slot.again {
                        kinds.push("taken in again after the rest");
                    }
                    if !kinds.is_empty() {
                        let first = || {
                            let twin = twin.as_ref().unwrap_or(&slot);
                            let last = &slot.trace[slot.trace.len().saturating_sub(120)..];
                            format!(
                                "{:?}\n{:?}\nin the file: {:?}\n{}\nin the file:\n{}",
                                slot.line,
                                slot.end,
                                twin.end,
                                last.join("\n"),
                                twin.trace[twin.trace.len().saturating_sub(120)..].join("\n")
                            )
                        };
                        let of_kind = red.entry(kinds).or_insert_with(|| (Vec::new(), first()));
                        of_kind.0.push(order);
                    }
                }
            }
        }
    }
    for (kinds, (orders, first)) in &red {
        println!("KIND {kinds:?}: {} red", orders.len());
        for order in orders {
            println!("  {order:?}");
        }
        println!("the first: {first}");
    }
    println!(
        "{way:?}: {lost_moves} lines are back on their old page with a lost commit, \
         {doubled} more beside their edited paste"
    );
    assert!(red.is_empty(), "{:?}", red.keys());
    if way == Way::IntoSlot {
        assert_ne!(lost_moves, 0, "no order loses the commit of the cut");
        assert!(
            doubled > 1,
            "{doubled} edited pastes stand beside their lines"
        );
    }
}

// Not drawn: each way in which the line can stand wrong.
#[test]
fn a_line_is_back_on_its_old_page_only_once_and_with_its_values() {
    let line = |id: &str, text: &str| Line {
        id: Some(id.into()),
        depth: 0,
        text: text.into(),
    };
    let (l1, l2, l4) = (line("l1", "w1"), line("l2", "w2"), line("l4", "w4"));
    let end = |p1: &[&Line], p2: &[&Line], value: Option<&str>| {
        let lines = |of: &[&Line]| of.iter().map(|l| (*l).clone()).collect::<Vec<_>>();
        let view = View::from([("p1".into(), lines(p1)), ("p2".into(), lines(p2))]);
        End {
            store: view.clone(),
            files: view,
            hidden: value.map(|v| ("l1".into(), v.into())).into_iter().collect(),
        }
    };
    let cut = OutlineLine {
        depth: 0,
        text: "w1".into(),
        shown: None,
        id: Some("l1".into()),
        outside: BTreeMap::new(),
    };
    let secret = String::from("s");
    let twin = end(&[&l2], &[&l4, &l1], Some("s"));
    let back = |end: &End| is_back(end, &twin, &cut, Some(&secret));
    assert!(back(&end(&[&l1, &l2], &[&l4], Some("s"))));
    let copy = line("copy", "w1");
    let old_text = line("l1", "w0");
    for (what, wrong) in [
        ("nowhere", end(&[&l2], &[&l4], Some("s"))),
        ("twice", end(&[&l1, &l2], &[&l4, &l1], Some("s"))),
        (
            "twice, by its text",
            end(&[&l1, &l2], &[&l4, &copy], Some("s")),
        ),
        ("no value", end(&[&l1, &l2], &[&l4], None)),
        ("other text", end(&[&old_text, &l2], &[&l4], Some("s"))),
        ("another line is gone", end(&[&l1], &[&l4], Some("s"))),
        ("pasted", end(&[&l2], &[&l4, &l1], Some("s"))),
    ] {
        assert!(!back(&wrong), "{what}");
    }
    let only_in_the_store = End {
        files: twin.files.clone(),
        ..end(&[&l1, &l2], &[&l4], Some("s"))
    };
    assert!(!back(&only_in_the_store));
}

#[test]
fn files_the_first_line_saved_into_a_slot_stands_as_one_pasted_into_the_file() {
    stands_as_ruled(Way::IntoSlot, 0);
}

#[test]
fn files_a_child_saved_into_a_slot_stands_as_one_pasted_into_the_file() {
    stands_as_ruled(Way::IntoSlot, 1);
}

#[test]
fn files_the_last_line_saved_into_a_slot_stands_as_one_pasted_into_the_file() {
    stands_as_ruled(Way::IntoSlot, 2);
}

#[test]
fn files_a_line_with_a_child_cut_from_a_slot_stays_beside_its_paste() {
    stands_as_ruled(Way::OutOfSlot, 0);
}

#[test]
fn files_a_child_cut_from_a_slot_stays_beside_its_paste() {
    stands_as_ruled(Way::OutOfSlot, 1);
}

#[test]
fn files_the_first_line_pasted_into_a_slot_that_is_taken_in_first_stands_as_one_pasted_into_the_file()
 {
    stands_as_ruled(Way::IntoSlotFirst, 0);
}

#[test]
fn files_the_child_pasted_into_a_slot_that_is_taken_in_first_stands_as_one_pasted_into_the_file() {
    stands_as_ruled(Way::IntoSlotFirst, 1);
}

#[test]
fn files_the_last_line_pasted_into_a_slot_that_is_taken_in_first_stands_as_one_pasted_into_the_file()
 {
    stands_as_ruled(Way::IntoSlotFirst, 2);
}

/// A person saves a line of a.outline into the slot of b.outline too, and it
/// stays in a.outline. Then Holon edits it, and Holon starts again.
#[test]
fn files_a_line_copied_into_a_slot_stays_on_its_page_with_its_newest_word() {
    for (org, new_text) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut files = Files::new(org, &[0]);
        files.start();
        files.rest().expect("the two sides meet");
        let (inode, old, mut outline) = text_in_slot(&mut files);
        let mut line = files.outline(FROM).unwrap().lines[0].clone();
        if new_text {
            line.text = files.ledger.new_word();
        }
        outline.lines.push(line.clone());
        assert!(files.disk.write_inode(inode, &text_with(&old, &outline)));
        files.pass(REST);
        let case = format!("org {org}, new text {new_text}");
        let taken_in = |files: &Files| {
            let jobs = files.trace.iter();
            jobs.filter(|l| l.contains("-> TakeSlot")).count()
        };
        let before = taken_in(&files);
        assert!((1..=2).contains(&before), "{case}: {before} take-ins");
        files.holon_edit("p1", Op::Append, 0).unwrap();
        files.pass(REST);
        assert_eq!(
            taken_in(&files),
            before,
            "{case}: nothing in the slot changed"
        );
        let edited = files.store_view()["p1"].clone();
        files.crash(0);
        files.pass(REST);
        assert_eq!(files.store_view()["p1"], edited, "{case}");
        let store = files.store_view();
        let pages: Vec<_> = (store.iter())
            .flat_map(|(page, lines)| lines.iter().map(move |l| (page.as_str(), l)))
            .filter(|(_, l)| l.id == line.id)
            .map(|(page, _)| page)
            .collect();
        assert_eq!(pages, ["p1"], "{case}\n{}", files.trace.join("\n"));
        assert_eq!(store, files.files_view(), "{case}");
    }
}

/// Holon moves a line of the old text in the slot to a.outline. A person cuts
/// it there after the slot was saved again: it is deleted.
#[test]
fn files_a_line_that_holon_moved_out_of_the_page_of_a_slot_can_be_deleted() {
    for org in [false, true] {
        let mut files = Files::new(org, &[0]);
        files.start();
        files.rest().expect("the two sides meet");
        let (inode, old, mut outline) = text_in_slot(&mut files);
        let moved = outline.lines[2].clone();
        files.holon_move("p2", 2, "p1", 0).unwrap();
        files.pass(Duration::from_secs(20));
        outline.lines[0].text = files.ledger.new_word();
        assert!(files.disk.write_inode(inode, &text_with(&old, &outline)));
        files.pass(Duration::from_secs(20));
        files.cut(FROM, std::slice::from_ref(&moved));
        files.pass(REST);
        for view in [files.store_view(), files.files_view()] {
            let mut lines = view.values().flatten();
            assert!(
                lines.all(|l| l.id != moved.id),
                "org {org}: {view:?}\n{}",
                files.trace.join("\n")
            );
        }
    }
}

#[test]
fn files_the_first_line_copied_into_a_slot_stays_on_its_page() {
    stands_as_ruled(Way::CopiedIntoSlot, 0);
}

#[test]
fn files_a_child_copied_into_a_slot_stays_on_its_page() {
    stands_as_ruled(Way::CopiedIntoSlot, 1);
}

#[test]
fn files_the_last_line_copied_into_a_slot_stays_on_its_page() {
    stands_as_ruled(Way::CopiedIntoSlot, 2);
}

/// The last line of a.outline is saved into the slot of b.outline too, and the
/// slot is taken in. `cut`: then a.outline loses it, and Holon has no news of
/// that.
fn pasted_and_taken_in(org: bool, cut: bool) -> (Files, OutlineLine) {
    let mut files = Files::new(org, &[0]);
    files.start();
    files.rest().expect("the two sides meet");
    let (inode, old, mut outline) = text_in_slot(&mut files);
    let line = files.outline(FROM).unwrap().lines[2].clone();
    outline.lines.push(line.clone());
    assert!(files.disk.write_inode(inode, &text_with(&old, &outline)));
    until_the_slot_is_taken(&mut files, None);
    if cut {
        files.cut(FROM, std::slice::from_ref(&line));
    }
    let id = EntityUri::block(line.id.as_ref().unwrap());
    assert!(files.store.mem.is_live(&id), "{}", files.trace.join("\n"));
    (files, line)
}

/// Holon ends between the deletion of the line and the new compare of the slot,
/// and starts two days later.
#[test]
fn files_a_line_pasted_into_a_slot_has_its_hidden_value_after_two_days_without_holon() {
    const TWO_DAYS_MS: i64 = 2 * 24 * 60 * 60 * 1000;
    for org in [false, true] {
        let (mut files, line) = pasted_and_taken_in(org, true);
        let name = line.id.clone().unwrap();
        let id = EntityUri::block(&name);
        let secret = files.seen().hidden[&name].clone();
        until_it_goes(&mut files, &id);
        let on_disk = |files: &Files| {
            let mut rows = files.records.disk.hidden.iter();
            !files.store.saved.is_live(&id) && rows.any(|row| row.line == id)
        };
        for _ in 0..STEP_GUARD {
            if on_disk(&files) {
                break;
            }
            let of_slot = |kind: &Kind| matches!(kind, Kind::LookAtSlot | Kind::ReadSlot);
            step_without(&mut files, of_slot, "");
        }
        assert!(on_disk(&files), "org {org}\n{}", files.trace.join("\n"));
        assert!(!files.store.mem.is_live(&id), "org {org}: compared already");
        files.now.wall = WallTime(files.now.wall.0 + TWO_DAYS_MS);
        files.crash(0);
        files.pass(REST);
        let trace = files.trace.join("\n");
        for view in [files.store_view(), files.files_view()] {
            let there = stands(&view, &line);
            assert_eq!(there, [("p2", line.text.as_str())], "org {org}\n{trace}");
        }
        let hidden = files.seen().hidden;
        assert_eq!(hidden.get(&name), Some(&secret), "org {org}\n{trace}");
    }
}

/// Holon deletes the page of the slot before or after a.outline loses the line.
/// Then the slot has the only text of it. A line that was only copied stays on
/// its page, and needs no copy.
#[test]
fn files_a_line_pasted_into_the_slot_of_a_deleted_page_is_in_a_kept_copy() {
    for org in [false, true] {
        for (cut, page_first) in [(true, true), (true, false), (false, true)] {
            let (mut files, line) = pasted_and_taken_in(org, cut);
            if !page_first {
                until_it_goes(&mut files, &EntityUri::block(line.id.as_ref().unwrap()));
            }
            files.delete_page("p2").expect("the page is live");
            files.pass(REST);
            let case = format!("org {org}, cut {cut}, page first {page_first}");
            let trace = files.trace.join("\n");
            let kept = files.seen().kept;
            let copies = kept.values().filter(|text| text.contains(&line.text));
            assert_eq!(
                copies.count(),
                usize::from(cut),
                "{case}: {kept:?}\n{trace}"
            );
            let there = stands(&files.store_view(), &line).len();
            assert_eq!(there, usize::from(!cut), "{case}\n{trace}");
        }
    }
}
