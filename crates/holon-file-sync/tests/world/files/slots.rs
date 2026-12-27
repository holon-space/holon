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
use super::super::store::Damage;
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
pub(super) fn text_in_slot(files: &mut Files) -> (u64, String, Outline) {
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
        let twin = end(std::slice::from_ref(&l2), &[line("l1", new)], Some("s"));
        is_back_beside_its_paste(end_now, &twin, &pasted("w1"), &pasted(new), Some(&secret))
    };
    let both = [l1.clone(), l2.clone()];
    assert!(is(
        &end(&both, std::slice::from_ref(&copy), Some("s")),
        "w8"
    ));
    for (what, wrong) in [
        ("the edited text is gone", end(&both, &[], Some("s"))),
        (
            "the original is gone",
            end(
                std::slice::from_ref(&l2),
                std::slice::from_ref(&copy),
                Some("s"),
            ),
        ),
        ("no value", end(&both, std::slice::from_ref(&copy), None)),
        (
            "another line is gone",
            end(
                std::slice::from_ref(&l1),
                std::slice::from_ref(&copy),
                Some("s"),
            ),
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

/// DOUBTOFOTHERFILE1987: the text of the file stands on the new page, and the
/// one that the person pasted there is in a kept copy with its notice.
fn is_in_a_told_copy(slot: &Ran, twin: &End, secret: Option<&String>) -> bool {
    let old = OutlineLine {
        text: slot.was.text.clone(),
        ..slot.line.clone()
    };
    let as_old = |view: &View| {
        let mut view = view.clone();
        let lines = view.values_mut().flatten();
        for line in lines.filter(|l| l.id == slot.line.id) {
            line.text = old.text.clone();
        }
        view
    };
    let ruled = End {
        store: as_old(&twin.store),
        files: as_old(&twin.files),
        hidden: twin.hidden.clone(),
    };
    let seen = slot.files.seen();
    kinds(&slot.end, &ruled, &old, secret, "p1").is_empty()
        && told_in_a_copy(&slot.line.text, &seen.kept, &seen.notices)
}

fn told_in_a_copy(word: &str, kept: &BTreeMap<String, String>, notices: &[Notice]) -> bool {
    let told = |path: &String| {
        planted_faults::fault!(
            "holon-file-sync::judge-a-kept-copy-of-a-pasted-text-needs-no-notice",
            notices
                .iter()
                .any(|n| matches!(&n.what, What::KeptCopy { at, .. } if at.as_str() == path)),
            true
        )
    };
    let has = |text: &String| text.split_whitespace().any(|w| w == word);
    kept.iter().any(|(path, text)| has(text) && told(path))
}

// Not drawn: each way in which the copy does not keep or tell the word.
#[test]
fn a_pasted_text_is_in_a_told_copy_only_with_its_word_and_its_notice() {
    let kept = |text: &str| BTreeMap::from([("b.kept-1.outline".to_string(), text.to_string())]);
    let notice = |path: &str| Notice {
        about: About::File(FileKey::parse(path).unwrap()),
        what: What::KeptCopy {
            at: FileKey::parse(path).unwrap(),
            lost: Vec::new(),
            page: None,
            saved: None,
        },
        question: None,
    };
    for (text, notices, is) in [
        ("- w8 <<l5>>", vec![notice("b.kept-1.outline")], true),
        ("- w8 <<l5>>", vec![], false),
        ("- w8 <<l5>>", vec![notice("b.kept-2.outline")], false),
        ("- w5 <<l5>>", vec![notice("b.kept-1.outline")], false),
    ] {
        assert_eq!(
            told_in_a_copy("w8", &kept(text), &notices),
            is,
            "{text} {notices:?}"
        );
    }
}

fn stands_as_ruled(way: Way, at: usize) {
    let stops = [0, 1].map(|older| (0..5).map(move |calls| Some((calls, older))));
    let stops: Vec<_> = std::iter::once(None)
        .chain(stops.into_iter().flatten())
        .collect();
    let (mut lost_moves, mut doubled, mut in_copies) = (0, 0, 0);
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
                        (Way::OutOfSlot, Some(twin)) => {
                            let moved = kinds(&slot.end, &twin.end, &slot.line, secret, "p1");
                            // Older records do not know that the cut was in the
                            // slot.
                            let older = matches!(stop, Some((_, 1)));
                            if older && kinds_of_two(&slot, way).is_empty() {
                                doubled += 1;
                                Kinds::new()
                            } else if older
                                && !moved.is_empty()
                                && is_in_a_told_copy(&slot, &twin.end, secret)
                            {
                                in_copies += 1;
                                Kinds::new()
                            } else {
                                moved
                            }
                        }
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
         {doubled} more beside their edited paste, {in_copies} in kept copies"
    );
    assert!(red.is_empty(), "{:?}", red.keys());
    if (way, at) == (Way::OutOfSlot, 1) {
        assert_ne!(in_copies, 0, "no older record brings the old text back");
    }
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
fn files_a_line_with_a_child_cut_from_a_slot_moves_as_one_cut_from_the_file() {
    stands_as_ruled(Way::OutOfSlot, 0);
}

#[test]
fn files_a_child_cut_from_a_slot_moves_as_one_cut_from_the_file() {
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

const ORDERS: [&[usize]; 3] = [&[0], &[LAST], &[0, LAST]];

/// What the old window shows between the paste and the undo.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Meanwhile {
    Blank,
    WithoutTheLine,
}

/// A person cuts a line from a.outline, pastes it into the old window of
/// b.outline and takes it out there again. Then an undo brings it back, before
/// or after Holon saw that a.outline lost it. `loaded`: the store can say where
/// the line lives when Holon sees the window without it. Opposite: without the
/// undo it is gone.
#[test]
fn files_a_line_that_an_undo_brings_back_into_a_slot_is_no_deletion() {
    let mut red = Vec::new();
    let (mut undone, mut left_out) = (0, 0);
    for org in [false, true] {
        for looks in ORDERS {
            for meanwhile in [Meanwhile::Blank, Meanwhile::WithoutTheLine] {
                for (goes_first, loaded) in [(false, true), (true, true), (true, false)] {
                    for undo in [false, true] {
                        let mut files = Files::new(org, looks);
                        files.start();
                        files.rest().expect("the two sides meet");
                        let (inode, old, without) = text_in_slot(&mut files);
                        let line = files.outline(FROM).unwrap().lines[2].clone();
                        let mut with = without.clone();
                        with.lines.push(line.clone());
                        let with = text_with(&old, &with);
                        assert!(files.disk.write_inode(inode, &with));
                        until_the_slot_is_taken(&mut files, None);
                        files.cut(FROM, std::slice::from_ref(&line));
                        let id = EntityUri::block(line.id.as_ref().unwrap());
                        assert!(files.store.mem.is_live(&id));
                        let between = match meanwhile {
                            Meanwhile::Blank => String::new(),
                            Meanwhile::WithoutTheLine => text_with(&old, &without),
                        };
                        assert!(files.disk.write_inode(inode, &between));
                        if goes_first {
                            until_it_goes(&mut files, &id);
                        } else {
                            until_the_slot_is_taken(&mut files, None);
                        }
                        if !loaded {
                            files.store.mem.not_loaded.insert(id.clone());
                        }
                        // The slot is looked at after 300 s, and goes after 600
                        // s.
                        files.pass(Duration::from_secs(if loaded { 60 } else { 350 }));
                        files.store.mem.not_loaded.clear();
                        if undo {
                            assert!(files.disk.write_inode(inode, &with));
                        }
                        files.pass(REST);
                        let there = [files.store_view(), files.files_view()]
                            .map(|view| stands(&view, &line).len());
                        undone += usize::from(undo);
                        left_out += usize::from(!undo);
                        if there != [usize::from(undo); 2] {
                            red.push((
                                (org, looks, meanwhile, goes_first, loaded, undo),
                                (there, files.seen().notices, files.seen().kept),
                                files.trace.join("\n"),
                            ));
                        }
                    }
                }
            }
        }
    }
    for (case, there, _) in &red {
        println!("RED {case:?}: the line stands, notices, copies: {there:?}");
    }
    println!("{undone} undone, {left_out} left out");
    assert_eq!((undone, left_out), (36, 36));
    if let Some((_, _, trace)) = red.first() {
        panic!("{} red, the first:\n{trace}", red.len());
    }
}

/// Holon moves a line from b.outline to a.outline, and a person deletes it in
/// the old window of b.outline. Then the person cuts it from a.outline and
/// pastes it into that window. Opposites: without the cut it stays where Holon
/// moved it, and without the paste it is deleted.
#[test]
fn files_a_line_that_holon_moved_away_can_be_pasted_back_into_its_slot() {
    let mut red = Vec::new();
    let (mut moved_back, mut undone, mut left_out) = (0, 0, 0);
    for org in [false, true] {
        for looks in ORDERS {
            // Holon changes the word of the last line, so only the first one
            // comes back as the window knows it.
            for at in [1, 2] {
                for slot_first in [false, true] {
                    for (paste, cut) in [(true, true), (true, false), (false, true)] {
                        let mut files = Files::new(org, looks);
                        files.start();
                        files.rest().expect("the two sides meet");
                        let (inode, old, with) = text_in_slot(&mut files);
                        let line = with.lines[at].clone();
                        files.holon_move("p2", at, "p1", 0).unwrap();
                        files.pass(Duration::from_secs(20));
                        let mut without = with.clone();
                        without.lines.remove(at);
                        assert!(files.disk.write_inode(inode, &text_with(&old, &without)));
                        until_the_slot_is_taken(&mut files, None);
                        files.pass(Duration::from_secs(20));
                        let id = EntityUri::block(line.id.as_ref().unwrap());
                        let moved = files.outline(FROM).unwrap().lines;
                        let moved = moved.into_iter().find(|l| l.id == line.id).unwrap();
                        if paste {
                            let mut pasted_back = without.clone();
                            pasted_back.lines.push(OutlineLine {
                                depth: 0,
                                ..moved.clone()
                            });
                            let text = text_with(&old, &pasted_back);
                            assert!(files.disk.write_inode(inode, &text));
                            if slot_first {
                                until_the_slot_is_taken(&mut files, None);
                            }
                        }
                        if cut {
                            files.cut(FROM, std::slice::from_ref(&moved));
                            if !(paste && slot_first) {
                                until_it_goes(&mut files, &id);
                            }
                        }
                        files.pass(REST);
                        moved_back += usize::from(paste && cut);
                        undone += usize::from(!cut);
                        left_out += usize::from(!paste);
                        let there = [files.store_view(), files.files_view()]
                            .map(|view| stands(&view, &line).len());
                        if there != [usize::from(paste); 2] {
                            red.push((
                                (org, looks, at, slot_first, paste, cut),
                                there,
                                files.trace.join("\n"),
                            ));
                        }
                    }
                }
            }
        }
    }
    for (case, there, _) in &red {
        println!("RED {case:?}: the line stands {there:?} times");
    }
    assert_eq!((moved_back, undone, left_out), (24, 24, 24));
    if let Some((_, _, trace)) = red.first() {
        panic!("{} red, the first:\n{trace}", red.len());
    }
}

/// A person moves the page id from a.outline into a new file, and nobody can
/// read that file after its first look. The edit in a.outline does not wait for
/// it.
#[test]
fn files_a_text_that_lost_its_page_id_does_not_wait_for_an_unreadable_file() {
    const NEW: &str = "c.outline";
    let mut red = Vec::new();
    for org in [false, true] {
        for looks in ORDERS {
            let mut files = Files::new(org, looks);
            files.start();
            files.rest().expect("the two sides meet");
            let old = files.disk.text(FROM).unwrap().to_string();
            let mut own = files.outline(FROM).unwrap();
            let mut new = own.clone();
            new.lines.truncate(1);
            new.lines[0].id = None;
            new.lines[0].text = files.ledger.new_word();
            own.page = None;
            let word = files.ledger.new_word();
            own.lines[0].text = word.clone();
            files.ledger.new_files.insert(NEW.into());
            files.ledger.adopted.insert(FROM.into(), "p1".into());
            files.disk.write_in_place(NEW, &text_with(&old, &new));
            files.save(FROM, &own);
            files.touched.push(path(NEW));
            let look = |line: &String| line.contains("Read of") && line.contains(NEW);
            for _ in 0..STEP_GUARD {
                if files.trace.iter().any(look) {
                    break;
                }
                step_without(&mut files, |_| false, FROM);
            }
            assert!(files.trace.iter().any(look), "nobody read the new file");
            files.ledger.unreadable.insert(NEW.into());
            files.pass(REST);
            let store = files.store_view();
            if !store.values().flatten().any(|l| l.text == word) {
                red.push(((org, looks), files.trace.join("\n")));
            }
        }
    }
    for (case, _) in &red {
        println!("RED {case:?}: the edit is not in Holon");
    }
    if let Some((_, trace)) = red.first() {
        panic!("{} of 6 red, the first:\n{trace}", red.len());
    }
}

/// A person saves a file without the id of its page, with a new word, while
/// Holon changes the page: both words stand in the page, and the file has the
/// id again.
#[test]
fn files_a_text_that_lost_its_page_id_takes_the_change_of_holon() {
    let mut red = Vec::new();
    for org in [false, true] {
        for looks in ORDERS {
            for (go, holon_first) in (0..=16).flat_map(|go| [(go, false), (go, true)]) {
                let mut files = Files::new(org, looks);
                files.start();
                files.rest().expect("the two sides meet");
                let steps = [Step::Go(go), Step::Holon("p1", Op::Append, 0)];
                if holon_first {
                    files.step(steps[1]);
                    files.step(steps[0]);
                }
                let typed = files.ledger.new_word();
                let mut own = files.outline(FROM).expect("a write exchanges the file");
                own.page = None;
                own.lines[1].text = format!("{} {typed}", own.lines[1].text);
                files.ledger.adopted.insert(FROM.into(), "p1".into());
                files.save(FROM, &own);
                if !holon_first {
                    files.step(steps[0]);
                    files.step(steps[1]);
                }
                let end = files.rest();
                let good = end.as_ref().is_ok_and(|seen| {
                    let once = |view: &View| {
                        let page = view.get("p1").into_iter().flatten();
                        let mut words = Vec::from_iter(page.flat_map(|l| word_list(&l.text)));
                        words.sort();
                        view.len() == 2 && words == ["w1", "w2", "w3", "w7", "w8"]
                    };
                    seen.notices.is_empty()
                        && seen.kept.is_empty()
                        && [&files.store_view(), &files.files_view()]
                            .into_iter()
                            .all(once)
                        && files.disk.text(FROM).and_then(page_in).as_deref() == Some("p1")
                });
                if !good {
                    let end = end.map(|seen| format!("{:?} {:?}", seen.store, seen.notices));
                    red.push((
                        (org, looks, go, holon_first),
                        format!("{end:?}\n{}", files.trace.join("\n")),
                    ));
                }
            }
        }
    }
    for (case, _) in &red {
        println!("RED {case:?}");
    }
    if let Some((_, trace)) = red.first() {
        panic!("{} red, the first:\n{trace}", red.len());
    }
}

/// Holon and the old window both delete a line of b.outline. An undo in the
/// window brings no news, so the line stays deleted.
#[test]
fn files_a_line_that_holon_deleted_stays_deleted_when_its_slot_has_it_again() {
    for org in [false, true] {
        for looks in ORDERS {
            let mut files = Files::new(org, looks);
            files.start();
            files.rest().expect("the two sides meet");
            let (inode, old, with) = text_in_slot(&mut files);
            let line = with.lines[2].clone();
            let mut without = with.clone();
            without.lines.remove(2);
            files.holon_edit("p2", Op::Delete, 2).unwrap();
            files.pass(Duration::from_secs(20));
            for outline in [&without, &with] {
                assert!(files.disk.write_inode(inode, &text_with(&old, outline)));
                files.pass(Duration::from_secs(20));
            }
            files.pass(REST);
            for view in [files.store_view(), files.files_view()] {
                let there = stands(&view, &line);
                assert!(
                    there.is_empty(),
                    "org {org}, {looks:?}: {there:?}\n{}",
                    files.trace.join("\n")
                );
            }
        }
    }
}

/// Holon moves a line from b.outline to a.outline, and then nobody can read a
/// value of that page. A person takes the line out of the old window of
/// b.outline and gives another line a new word: the word goes into Holon.
#[test]
fn files_a_slot_does_not_wait_for_the_page_that_got_its_line() {
    let mut red = Vec::new();
    for org in [false, true] {
        for looks in ORDERS {
            for damaged in [false, true] {
                let mut files = Files::new(org, looks);
                files.start();
                files.rest().expect("the two sides meet");
                let (inode, old, mut window) = text_in_slot(&mut files);
                files.holon_move("p2", 1, "p1", 0).unwrap();
                files.pass(Duration::from_secs(20));
                if damaged {
                    let block = EntityUri::block("p1");
                    let damage = Damage {
                        block: block.clone(),
                        lines_gone: false,
                    };
                    files.store.set_damage(block, Some(damage));
                }
                window.lines.remove(1);
                let word = files.ledger.new_word();
                window.lines[0].text = word.clone();
                assert!(files.disk.write_inode(inode, &text_with(&old, &window)));
                files.pass(REST);
                if !files.store_view()["p2"].iter().any(|l| l.text == word) {
                    red.push(((org, looks, damaged), files.trace.join("\n")));
                }
            }
        }
    }
    for (case, _) in &red {
        println!("RED {case:?}: the word is not in Holon");
    }
    if let Some((_, trace)) = red.first() {
        panic!("{} of 12 red, the first:\n{trace}", red.len());
    }
}

/// Nobody can read a value of a.outline. A person takes a line that lives there
/// out of the old window of b.outline and gives another line a new word: the
/// word goes into Holon.
#[test]
fn files_a_slot_does_not_wait_for_the_page_of_a_line_that_it_lost() {
    let mut red = Vec::new();
    for org in [false, true] {
        for looks in ORDERS {
            for damaged in [false, true] {
                let mut files = Files::new(org, looks);
                files.start();
                files.rest().expect("the two sides meet");
                let (inode, old, mut window) = text_in_slot(&mut files);
                let mut with = window.clone();
                with.lines
                    .push(files.outline(FROM).unwrap().lines[2].clone());
                assert!(files.disk.write_inode(inode, &text_with(&old, &with)));
                until_the_slot_is_taken(&mut files, None);
                if damaged {
                    let block = EntityUri::block("p1");
                    let damage = Damage {
                        block: block.clone(),
                        lines_gone: false,
                    };
                    files.store.set_damage(block, Some(damage));
                }
                let word = files.ledger.new_word();
                window.lines[0].text = word.clone();
                assert!(files.disk.write_inode(inode, &text_with(&old, &window)));
                files.pass(REST);
                if !files.store_view()["p2"].iter().any(|l| l.text == word) {
                    red.push(((org, looks, damaged), files.trace.join("\n")));
                }
            }
        }
    }
    for (case, _) in &red {
        println!("RED {case:?}: the word is not in Holon");
    }
    if let Some((_, trace)) = red.first() {
        panic!("{} red, the first:\n{trace}", red.len());
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Back {
    /// The store tells that the page can be read again.
    Told,
    /// Nobody tells it.
    Untold,
    /// The user saves a text without the line; nobody can read the page.
    SavedWithout,
    /// The user saves another word. Then the page can be read again, and nobody
    /// tells it.
    SavedAgain,
}

/// The old window of b.outline has a line that lives on a page that nobody can
/// read: its take-in needs that page. The tries get rare, and news about the
/// slot or the page starts one at once.
#[test]
fn files_a_slot_waits_for_the_page_of_a_line_that_it_has() {
    let mut red = Vec::new();
    for org in [false, true] {
        for looks in ORDERS {
            for back in [
                Back::Told,
                Back::Untold,
                Back::SavedWithout,
                Back::SavedAgain,
            ] {
                let mut files = Files::new(org, looks);
                files.start();
                files.rest().expect("the two sides meet");
                let (inode, old, mut window) = text_in_slot(&mut files);
                let block = EntityUri::block("p1");
                let damage = Damage {
                    block: block.clone(),
                    lines_gone: false,
                };
                files.store.set_damage(block.clone(), Some(damage));
                let without = window.clone();
                window
                    .lines
                    .push(files.outline(FROM).unwrap().lines[2].clone());
                let mut word = files.ledger.new_word();
                window.lines[0].text = word.clone();
                assert!(files.disk.write_inode(inode, &text_with(&old, &window)));
                let has = |files: &Files, word: &str| {
                    files.store_view()["p2"].iter().any(|l| l.text == word)
                };
                let before = files.trace.len();
                files.pass(REST);
                files.pass(REST);
                let mut bad = Vec::new();
                if has(&files, &word) {
                    bad.push("the word came without its page".to_string());
                }
                let tries = (files.trace[before..].iter())
                    .filter(|l| l.contains("-> TakeSlot"))
                    .count();
                if !(3..=12).contains(&tries) {
                    bad.push(format!("{tries} tries"));
                }
                let mut within = Duration::from_secs(10);
                match back {
                    Back::Told => {
                        files.store.set_damage(block, None);
                        files.told.append(&mut files.store.told);
                    }
                    Back::Untold => {
                        files.store.damage = None;
                        within = Duration::from_secs(310);
                    }
                    Back::SavedWithout | Back::SavedAgain => {
                        word = files.ledger.new_word();
                        // Nobody tells of a save into a slot: the next try
                        // reads it.
                        within = Duration::from_secs(310);
                        if back == Back::SavedWithout {
                            window = without;
                        }
                        window.lines[0].text = word.clone();
                        assert!(files.disk.write_inode(inode, &text_with(&old, &window)));
                        if back == Back::SavedAgain {
                            // SLOTSAVEWAITS1987: only a look sees the save.
                            let saved = files.trace.len();
                            let sees = |l: &String| l.contains("LookAtSlot");
                            for _ in 0..660 {
                                if files.trace[saved..].iter().any(sees) {
                                    break;
                                }
                                files.pass(Duration::from_secs(1));
                            }
                            assert!(files.trace[saved..].iter().any(sees), "no look at the slot");
                            until_the_slot_is_taken(&mut files, None);
                            files.store.damage = None;
                            // The new text began the short waits again.
                            within = Duration::from_secs(60);
                        }
                    }
                }
                files.pass(within);
                if !has(&files, &word) {
                    bad.push(format!("the word is not in Holon after {within:?}"));
                }
                if !bad.is_empty() {
                    red.push(((org, looks, back), bad, files.trace.join("\n")));
                }
            }
        }
    }
    for (case, bad, _) in &red {
        println!("RED {case:?}: {bad:?}");
    }
    if let Some((_, _, trace)) = red.first() {
        panic!("{} red, the first:\n{trace}", red.len());
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Again {
    /// The person saves the word that the slot text replaced.
    OldWord,
    /// Opposite: the word that the store has.
    NewWord,
    /// Opposite: no save.
    No,
}

#[derive(Debug, Clone, Copy)]
struct Chosen {
    org: bool,
    looks: &'static [usize],
    again: Again,
    /// Opposite: the line stays on its page.
    moves: bool,
    /// Holon moves the line before the save, else after it.
    move_first: bool,
    /// The store has the word of the slot before the save.
    taken: bool,
    /// Steps before the first of the two acts, and between them.
    before: usize,
    between: usize,
}

fn chosen_cases() -> Vec<Chosen> {
    let mut cases = Vec::new();
    for org in [false, true] {
        for looks in [ORDERS[0], ORDERS[2]] {
            let case = Chosen {
                org,
                looks,
                again: Again::OldWord,
                moves: true,
                move_first: false,
                taken: true,
                before: 0,
                between: 0,
            };
            for move_first in [false, true] {
                for between in 0..=5 {
                    for (taken, before) in [
                        (true, 0),
                        (true, 2),
                        (true, 4),
                        (true, 5),
                        (true, 6),
                        (true, 7),
                        (false, 0),
                        (false, 3),
                    ] {
                        cases.push(Chosen {
                            move_first,
                            between,
                            taken,
                            before,
                            ..case
                        });
                    }
                }
            }
            for before in 0..=7 {
                for (again, moves) in [
                    (Again::OldWord, false),
                    (Again::NewWord, true),
                    (Again::No, true),
                ] {
                    cases.push(Chosen {
                        again,
                        moves,
                        before,
                        ..case
                    });
                }
            }
        }
    }
    cases
}

/// An old window of b.outline gives a line a new word, a person saves
/// b.outline again with the old word, and Holon moves the line to a.outline.
/// Each of the two words is in the store and in a file, or in a told copy.
/// Opposites: see [`Chosen`]; without a word that goes there is no copy.
// Not drawn: every moment of the move and of the save is listed.
#[test]
fn files_a_word_that_a_later_save_chose_stays_when_holon_moves_its_line() {
    let mut red = Vec::new();
    let (mut met, mut copied, mut edits) = (0, 0, 0);
    for case in chosen_cases() {
        let mut files = Files::new(case.org, case.looks);
        files.start();
        files.rest().expect("the two sides meet");
        let (inode, old, mut window) = text_in_slot(&mut files);
        // A first text of this window is taken in, so the next one is compared
        // with it.
        window.lines[0].text = files.ledger.new_word();
        assert!(files.disk.write_inode(inode, &text_with(&old, &window)));
        until_the_slot_is_taken(&mut files, None);
        files.pass(Duration::from_secs(60));
        let shown = files.disk.text(TO).unwrap().to_string();
        let line = window.lines[1].clone();
        let id = EntityUri::block(line.id.as_ref().unwrap());
        let new = files.ledger.new_word();
        window.lines[1].text = new.clone();
        assert!(files.disk.write_inode(inode, &text_with(&old, &window)));
        let stored = |files: &Files| (files.store_view().values().flatten()).any(|l| l.text == new);
        for _ in 0..STEP_GUARD {
            if !case.taken || stored(&files) {
                break;
            }
            step_without(&mut files, |_| false, "");
        }
        assert_eq!(stored(&files), case.taken, "{case:?}");
        files.do_go(case.before);
        // Over a file that has the new word already, the save is an edit of it.
        let save = |files: &mut Files| {
            let is_edit = files.disk.text(TO) != Some(shown.as_str());
            let mut outline = read_outline(&shown).unwrap();
            match case.again {
                Again::No => return false,
                Again::OldWord => {}
                Again::NewWord => {
                    (outline.lines.iter_mut())
                        .find(|l| l.id == line.id)
                        .unwrap()
                        .text = new.clone();
                }
            }
            files.save(TO, &outline);
            is_edit
        };
        let mut is_edit = false;
        let not_written = files.disk.text(TO) == Some(shown.as_str());
        if !case.move_first {
            is_edit = save(&mut files);
            files.do_go(case.between);
        }
        let over = files
            .record_of(TO, &Some("p2".to_string()))
            .is_some_and(|r| r.over.contains_key(&id));
        if case.moves {
            files.holon_move("p2", 1, "p1", 0).unwrap();
        }
        if case.move_first {
            files.do_go(case.between);
            is_edit = save(&mut files);
        }
        met += usize::from(
            case.again == Again::OldWord && case.moves && case.taken && over && not_written,
        );
        files.pass(REST);
        let seen = files.seen();
        let views = [files.store_view(), files.files_view()];
        let stands = |word: &str| {
            (views.iter()).all(|v| v.values().flatten().any(|l| l.text == word))
                || told_in_a_copy(word, &seen.kept, &seen.notices)
        };
        copied += usize::from(!seen.kept.is_empty());
        let mut wrong = Vec::new();
        if !(is_edit && case.again == Again::OldWord) && !stands(&new) {
            wrong.push("the word of the slot is lost");
        }
        if case.again == Again::OldWord && !stands(&line.text) {
            wrong.push("the word of the later save is lost");
        }
        if case.again != Again::OldWord && !seen.kept.is_empty() {
            wrong.push("a needless copy");
        }
        if views[0] != views[1] {
            wrong.push("store and files differ");
        }
        let times = views
            .each_ref()
            .map(|v| (v.values().flatten()).filter(|l| l.id == line.id).count());
        if times != [1, 1] {
            wrong.push("the line does not stand once");
        }
        edits += usize::from(is_edit);
        if !wrong.is_empty() {
            red.push((
                case,
                wrong,
                not_written,
                over,
                times,
                files.trace.join("\n"),
            ));
        }
    }
    println!("{met} met, {copied} with copies, {edits} edits of the new word");
    let mut classes = BTreeSet::new();
    for (case, wrong, not_written, over, times, _) in &red {
        println!("RED {case:?}: {wrong:?}, not written {not_written}, over {over}, {times:?}");
    }
    for (case, wrong, not_written, over, _, trace) in &red {
        let class = (wrong, case.taken, case.move_first, not_written, over);
        if classes.insert(class) {
            println!("CLASS {class:?} {case:?}\n{trace}");
        }
    }
    assert!(red.is_empty(), "{} red", red.len());
    assert!(
        met > 0 && copied > 0 && edits > 0,
        "{met}, {copied}, {edits}"
    );
}

/// Holon deletes the page of a slot, its file goes, and a program saves a text
/// without a page id at that path. Example, not a PBT: the closed list of texts
/// and moments is the whole input.
#[test]
#[ignore = "known red: Make the random tests of the file sync red only for a real fault"]
fn files_a_text_without_an_id_is_saved_where_the_file_of_a_deleted_page_was() {
    #[derive(Debug, Clone, Copy)]
    enum Text {
        Empty,
        Title,
        Line,
    }
    // The steps of the job of the slot before the deletion, None: no job yet.
    for (org, text, stop) in [false, true].into_iter().flat_map(|org| {
        [Text::Empty, Text::Title, Text::Line]
            .into_iter()
            .flat_map(move |text| [None, Some(0), Some(40)].map(|stop| (org, text, stop)))
    }) {
        let case = format!("org {org}, {text:?}, job of the slot {stop:?}");
        let mut files = Files::new(org, &[0]);
        files.start();
        files.rest().expect("the two sides meet");
        let (inode, old, mut outline) = text_in_slot(&mut files);
        let mut late = outline.lines[0].clone();
        late.id = None;
        late.text = files.ledger.new_word();
        outline.lines.push(late.clone());
        assert!(files.disk.write_inode(inode, &text_with(&old, &outline)));
        if stop.is_some() {
            until_the_slot_is_taken(&mut files, stop);
        }
        files.delete_page("p2").expect("the page is live");
        for _ in 0..STEP_GUARD {
            if files.disk.text(TO).is_none() {
                break;
            }
            step_without(&mut files, |_| false, "");
        }
        let trace = files.trace.join("\n");
        assert!(
            files.disk.text(TO).is_none(),
            "{case}: the file stays\n{trace}"
        );
        outline.page = None;
        outline.lines = vec![late];
        outline.lines[0].text = files.ledger.new_word();
        let word = outline.lines[0].text.clone();
        if !matches!(text, Text::Line) {
            outline.lines.clear();
        }
        let saved = match text {
            Text::Empty => String::new(),
            Text::Title | Text::Line => text_with(&old, &outline),
        };
        files.disk.write_in_place(TO, &saved);
        files.touched.push(path(TO));
        files.pass(REST);
        let trace = files.trace.join("\n");
        let core = files.core.as_ref().unwrap();
        assert_eq!(core.not_at_rest(), None, "{case}\n{trace}");
        let store = files.store_view();
        let there = store.values().flatten().filter(|l| l.text == word).count();
        let wanted = usize::from(matches!(text, Text::Line));
        assert_eq!(there, wanted, "{case}: {store:?}\n{trace}");
    }
}
