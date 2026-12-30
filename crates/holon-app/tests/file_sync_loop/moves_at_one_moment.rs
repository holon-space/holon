//! A change of Holon and a step of a person at one moment, on both real
//! stores: a new name of the file while Holon's write is open, a move while a
//! save is read, a child put beside its parent between two saves. Each case
//! checks that its moment was reached; a card with no such run is red.

use super::a_shared_page_loses_its_file::QUIET;
use super::page_and_file_both_go::until;
use super::*;

const KINDS: [StoreKind; 2] = [StoreKind::Sql, StoreKind::Loro];

/// Of each case name: the runs, and those that reached their moment.
#[derive(Default)]
struct Reached(BTreeMap<String, (usize, usize)>);

impl Reached {
    fn add(&mut self, name: &str, here: bool) {
        let at = self.0.entry(name.to_string()).or_default();
        at.0 += 1;
        at.1 += usize::from(here);
    }

    fn check(self) {
        for (name, (runs, hit)) in &self.0 {
            println!("REACHED {hit} of {runs}: {name}");
        }
        let never = Vec::from_iter(self.0.iter().filter(|(_, (_, hit))| *hit == 0));
        assert!(
            never.is_empty(),
            "MOMENT1987: no run reached the moment: {never:?}"
        );
    }
}

fn first_page(world: &World) -> String {
    world.expected.keys().next().cloned().expect("a page")
}

fn index_of(world: &World, page: &str) -> usize {
    let at = world.expected.keys().position(|p| p == page);
    at.expect("the page is expected")
}

/// The end is right, and still right after `QUIET`: a rest knows only what
/// Holon has heard.
async fn arrives(world: &mut World, case: &str) {
    for wait in [Duration::ZERO, QUIET] {
        tokio::time::sleep(wait).await;
        let came = world.arrives().await;
        came.unwrap_or_else(|e| panic!("{case}, after {wait:?}: {e}\nkept {:?}", kept(world)));
    }
}

/// The first word of each line of the page that `before` lacks.
fn new_lines(world: &World, page: &str, before: &Pages) -> Vec<String> {
    let had = before.get(page).cloned().unwrap_or_default();
    let new = world.expected[page]
        .iter()
        .filter(|line| !had.contains(line));
    new.map(|line| line.words[0].clone()).collect()
}

#[derive(Debug, Clone, Copy)]
enum Change {
    Word,
    NewLine,
    Below,
    MoveToTheEnd,
    MoveToTheOtherPage,
}

impl Change {
    fn edit(self) -> Edit {
        match self {
            Change::Word => Edit::Word(0, 0),
            Change::NewLine => Edit::NewLine(0),
            Change::Below => Edit::Below(0, 0),
            Change::MoveToTheEnd => Edit::Move(0, 0, 0),
            Change::MoveToTheOtherPage => Edit::Move(0, 0, 1),
        }
    }
}

/// #2243: Holon changes the first page, and its file gets a new name outside
/// before the write is done: before Holon asks for it (`open` false), or while
/// the write waits (`open` true).
async fn new_name_after_a_change(kind: StoreKind, change: Change, open: bool) -> bool {
    let case = format!("2243 {kind:?} {change:?}, write open {open}");
    let mut world = two_pages(kind).await;
    let saves = world.stored.saves.clone();
    let page = first_page(&world);
    let write = saves.changes.hold.lock().await;
    let before = saves.changes.came();
    world.edit_store(&[change.edit()]).await;
    world.stored.settled().await.expect("the change is stored");
    if open {
        until(&world, "Holon writes", || saves.changes.came() > before).await;
    }
    let here = (saves.changes.came() > before) == open;
    let new = world.name('P');
    std::fs::rename(world.file(&page), world.file(&new)).expect("the new name");
    let lines = world.expected.remove(&page).expect("the page");
    world.expected.insert(new, lines);
    drop(write);
    arrives(&mut world, &case).await;
    world.stop().await.expect("a stop");
    here
}

/// #2243: Holon gives the first page a new title, and the person types two
/// words into it while the write of the new name waits or before it came.
async fn own_new_name_while_typing(kind: StoreKind, open: bool) -> bool {
    let case = format!("2243 {kind:?} Holon's own new name, write open {open}");
    let mut world = two_pages(kind).await;
    let saves = world.stored.saves.clone();
    let had = BTreeSet::from_iter(world.expected.keys().cloned());
    let write = saves.changes.hold.lock().await;
    let before = saves.changes.came();
    world.acts(Act::Rename).await;
    world.stored.settled().await.expect("the title is stored");
    if open {
        until(&world, "Holon writes", || saves.changes.came() > before).await;
    }
    let here = (saves.changes.came() > before) == open;
    let new = world.expected.keys().find(|page| !had.contains(*page));
    let at = index_of(&world, &new.expect("the new title").clone());
    world
        .edit_store(&[Edit::Word(at, 0), Edit::Word(at, 1)])
        .await;
    drop(write);
    arrives(&mut world, &case).await;
    world.stop().await.expect("a stop");
    here
}

#[test]
fn moves_at_one_moment_a_file_gets_a_new_name_after_a_change_in_holon() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    let mut reached = Reached::default();
    for kind in KINDS {
        for open in [false, true] {
            for change in [
                Change::Word,
                Change::NewLine,
                Change::Below,
                Change::MoveToTheEnd,
                Change::MoveToTheOtherPage,
            ] {
                let here = rt.block_on(new_name_after_a_change(kind, change, open));
                reached.add(&format!("2243 {kind:?} {change:?}"), here);
            }
            let here = rt.block_on(own_new_name_while_typing(kind, open));
            reached.add(&format!("2243 {kind:?} Holon's own new name"), here);
        }
    }
    reached.check();
}

/// #2257: a save of the first page is read, and before the store has it Holon
/// moves the first line of this page to its end or to the other page.
async fn move_while_a_save_is_read(kind: StoreKind, change: Change) -> bool {
    let case = format!("2257 {kind:?} {change:?}");
    let mut world = two_pages(kind).await;
    let saves = world.stored.saves.clone();
    let page = first_page(&world);
    let read = saves.reads.hold.lock().await;
    let before = saves.reads.came();
    world.edit_files(&[Edit::Word(0, 0)], &Round::default());
    until(&world, "the save is read", || saves.reads.came() > before).await;
    let here = world.in_store().await.get(&page) != world.expected.get(&page);
    world.edit_store(&[change.edit()]).await;
    world.stored.settled().await.expect("the move is stored");
    drop(read);
    arrives(&mut world, &case).await;
    world.stop().await.expect("a stop");
    here
}

#[test]
fn moves_at_one_moment_a_line_moves_while_a_save_is_read() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    let mut reached = Reached::default();
    for kind in KINDS {
        for change in [Change::MoveToTheEnd, Change::MoveToTheOtherPage] {
            let here = rt.block_on(move_while_a_save_is_read(kind, change));
            reached.add(&format!("2257 {kind:?} {change:?}"), here);
        }
    }
    reached.check();
}

/// The text before the first headline, and each headline with the lines below
/// it up to the next headline.
fn sections(text: &str) -> (String, Vec<String>) {
    let mut head = String::new();
    let mut sections: Vec<String> = Vec::new();
    for line in text.lines() {
        match (headline(line), sections.last_mut()) {
            (Some(_), _) => sections.push(format!("{line}\n")),
            (None, Some(last)) => last.push_str(&format!("{line}\n")),
            (None, None) => head.push_str(&format!("{line}\n")),
        }
    }
    (head, sections)
}

fn depth(section: &str) -> usize {
    headline(section).expect("a headline").0
}

fn first_word(section: &str) -> String {
    let title = headline(section.lines().next().expect("a line"))
        .expect("a headline")
        .1;
    words(title)[0].clone()
}

fn at_depth(section: &str, depth: usize) -> String {
    format!("{}{}", "*".repeat(depth), section.trim_start_matches('*'))
}

/// A form of #2199: the lines that stand at the depth of `d` in the other
/// file, in this order. `d` comes with the children that no other entry names.
#[derive(Debug, Clone, Copy)]
struct Form {
    name: &'static str,
    beside: &'static [&'static str],
    /// So many new lines of Holon below `d`.
    new_in_holon: usize,
}

const FORMS: [Form; 4] = [
    Form {
        name: "(d, c): the new line of Holon beside its parent",
        beside: &["d", "c1"],
        new_in_holon: 1,
    },
    Form {
        name: "(c, d): the new line of Holon in front of its parent",
        beside: &["c1", "d"],
        new_in_holon: 1,
    },
    Form {
        name: "(c, c): both new lines of Holon beside their parent",
        beside: &["d", "c1", "c2"],
        new_in_holon: 2,
    },
    Form {
        name: "(c, x, c): a line of the file between the two new lines of Holon",
        beside: &["d", "c1", "x", "c2"],
        new_in_holon: 2,
    },
];

/// #2199: `d` is the first line of the first page, with a child `x` from its
/// file and children `c1`, `c2` new in Holon. The person cuts `d` from its file
/// and pastes it into the other file with some children beside it; Holon reads
/// the first save before the second one comes.
async fn put_beside_its_parent(
    kind: StoreKind,
    form: Form,
    paste_first: bool,
    restart: bool,
) -> bool {
    let case = format!(
        "2199 {kind:?} {} paste first {paste_first}, restart {restart}",
        form.name
    );
    let mut world = two_pages(kind).await;
    let saves = world.stored.saves.clone();
    let [from, to] = [0, 1].map(|n| world.expected.keys().nth(n).cloned().expect("two pages"));
    let d = world.expected[&from][0].words[0].clone();
    let mut named = BTreeMap::from([("d", d.clone())]);
    let had = world.expected.clone();
    world.edit_files(&[Edit::Below(0, 0)], &Round::default());
    arrives(&mut world, &case).await;
    named.insert("x", new_lines(&world, &from, &had).pop().expect("x"));
    for c in ["c1", "c2"].into_iter().take(form.new_in_holon) {
        let had = world.expected.clone();
        world.edit_store(&[Edit::Below(0, 0)]).await;
        arrives(&mut world, &case).await;
        named.insert(c, new_lines(&world, &from, &had).pop().expect("a new line"));
    }
    let read = |page: &str| std::fs::read_to_string(world.file(page)).expect("the file");
    let (head, mut lines) = sections(&read(&from));
    let at = lines.iter().position(|s| first_word(s) == d).expect("d");
    let below = lines[at + 1..]
        .iter()
        .take_while(|s| depth(s) > depth(&lines[at]))
        .count();
    let block = Vec::from_iter(lines.drain(at..=at + below));
    let children = BTreeSet::from_iter(block[1..].iter().map(|s| first_word(s)));
    let expected = BTreeSet::from_iter(
        named
            .iter()
            .filter(|(k, _)| **k != "d")
            .map(|(_, w)| w.clone()),
    );
    assert_eq!(
        children, expected,
        "{case}: the children of d are not the ones made"
    );
    let of = |word: &str| {
        block
            .iter()
            .find(|s| first_word(s) == word)
            .expect("a line of d")
    };
    let pulled = BTreeSet::from_iter(form.beside.iter().map(|k| named[k].clone()));
    let mut pasted = String::new();
    for key in form.beside {
        pasted.push_str(&at_depth(of(&named[key]), 1));
        if *key == "d" {
            let stay = block[1..]
                .iter()
                .filter(|s| !pulled.contains(&first_word(s)));
            pasted.extend(stay.map(|s| at_depth(s, 2)));
        }
    }
    let cut = format!("{head}{}", lines.concat());
    let pasted = format!("{}{pasted}", read(&to));
    let (first, second) = match paste_first {
        true => ((&to, pasted), (&from, cut)),
        false => ((&from, cut), (&to, pasted)),
    };
    let held = saves.reads.hold.lock().await;
    let before = saves.reads.came();
    std::fs::write(world.file(first.0), first.1).expect("the first save");
    until(&world, "the first save is read", || {
        saves.reads.came() > before
    })
    .await;
    let here = world.in_store().await != world.on_disk();
    std::fs::write(world.file(second.0), second.1).expect("the second save");
    drop(held);
    world.expected = world.on_disk();
    arrives(&mut world, &case).await;
    if restart {
        world.stop().await.expect("a stop");
        world.app = start_app(&world.root(), &world.db, &world.stored).await;
        arrives(&mut world, &case).await;
    }
    world.stop().await.expect("a stop");
    here
}

/// #2199 F1: a new line of Holon that its file does not have yet moves while a
/// save of this file is read.
async fn new_line_moves_while_a_save_is_read(kind: StoreKind, to_the_other_page: bool) -> bool {
    let case = format!("2199 F1 {kind:?} to the other page {to_the_other_page}");
    let mut world = two_pages(kind).await;
    let saves = world.stored.saves.clone();
    let page = first_page(&world);
    let had = world.expected.clone();
    let write = saves.changes.hold.lock().await;
    world.edit_store(&[Edit::NewLine(0)]).await;
    world
        .stored
        .settled()
        .await
        .expect("the new line is stored");
    let new = new_lines(&world, &page, &had).pop().expect("the new line");
    let read = saves.reads.hold.lock().await;
    let before = saves.reads.came();
    world.edit_files(&[Edit::Word(0, 0)], &Round::default());
    until(&world, "the save is read", || saves.reads.came() > before).await;
    let store = world.in_store().await;
    let unwritten = !std::fs::read_to_string(world.file(&page))
        .expect("the file")
        .contains(&new);
    let here = unwritten && store.get(&page) != world.expected.get(&page);
    let at = store[&page].iter().position(|line| line.words[0] == new);
    let at = at.expect("the new line is in the store");
    world.mover = None;
    world
        .edit_store(&[Edit::Move(0, at, usize::from(to_the_other_page))])
        .await;
    world.stored.settled().await.expect("the move is stored");
    drop(read);
    drop(write);
    arrives(&mut world, &case).await;
    world.stop().await.expect("a stop");
    here
}

#[test]
fn moves_at_one_moment_a_child_is_put_beside_its_parent() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    let mut reached = Reached::default();
    for kind in KINDS {
        for form in FORMS {
            for paste_first in [false, true] {
                for restart in [false, true] {
                    let here = rt.block_on(put_beside_its_parent(kind, form, paste_first, restart));
                    reached.add(&format!("2199 {kind:?} {}", form.name), here);
                }
            }
        }
        for to_the_other_page in [false, true] {
            let here = rt.block_on(new_line_moves_while_a_save_is_read(kind, to_the_other_page));
            reached.add(
                &format!("2199 F1 {kind:?} to the other page {to_the_other_page}"),
                here,
            );
        }
    }
    reached.check();
}
