//! A program saves a page in place in parts. While the last lines are missing,
//! nobody can say if the person deleted them.
//!
//! All cases, not drawn ones: each place where a text of this size can be cut.

use super::cases::ORDERS;
use super::*;

const PAGE: &str = "b.outline";

fn start(org: bool) -> (Files, u64, String, Outline) {
    let mut files = Files::new(org, &[0]);
    files.start();
    files.rest().expect("the two sides meet");
    let inode = files.disk.inode_of(PAGE).unwrap();
    let old = files.disk.text(PAGE).unwrap().to_string();
    let lines = files.outline(PAGE).unwrap();
    assert!(lines.lines.len() > 2, "{old}");
    (files, inode, old, lines)
}

fn write(files: &mut Files, inode: u64, text: &str) {
    assert!(files.disk.write_inode(inode, text));
    files.touched.push(path(PAGE));
}

fn write_all(files: &mut Files, inode: u64, text: &str, before: &View) {
    write(files, inode, text);
    files.ledger.did(Side::Outside, before, &files.files_view());
}

fn deleted(files: &Files, page: &Outline) -> Vec<String> {
    let ids = page.lines.iter().map(|line| line.id.clone().unwrap());
    ids.filter(|id| files.store.mem.deleted.contains_key(&EntityUri::block(id)))
        .collect()
}

/// `None` when nothing is deleted in this time.
fn first_deletion(files: &mut Files, page: &Outline, ms: u64) -> Option<(u64, Vec<String>)> {
    (1..=ms / 10).find_map(|n| {
        files.pass(Duration::from_millis(10));
        let gone = deleted(files, page);
        (!gone.is_empty()).then_some((n * 10, gone))
    })
}

#[test]
fn a_save_in_two_parts_deletes_no_line() {
    let (mut wrong, mut cuts) = (Vec::new(), 0);
    for org in [false, true] {
        for moved in [false, true] {
            let (first, _, old, page) = start(org);
            let word = first.ledger.next_word();
            let mut new = page.clone();
            if moved {
                let line = new.lines.remove(1);
                new.lines.insert(0, OutlineLine { depth: 0, ..line });
            } else {
                new.lines[0].text.push_str(&format!(" {word}"));
            }
            let whole = text_with(&old, &new);
            for at in (1..whole.len()).filter(|at| whole.is_char_boundary(*at)) {
                let (mut files, inode, ..) = start(org);
                if !moved {
                    assert_eq!(files.ledger.new_word(), word);
                }
                let before = files.files_view();
                write(&mut files, inode, &whole[..at]);
                let mut gone = first_deletion(&mut files, &page, 300);
                // What came about the first part was true then. A notice that
                // stays after the whole text is red at the rest.
                files.without_reason.clear();
                write_all(&mut files, inode, &whole, &before);
                gone = gone.or(first_deletion(&mut files, &page, 300));
                if let Err(e) = files.rest() {
                    if wrong.is_empty() {
                        println!("{}", files.trace.join("\n"));
                    }
                    wrong.push(format!("org {org}, moved {moved}, cut at {at}: {e:?}"));
                }
                if let Some(gone) = gone {
                    wrong.push(format!("org {org}, moved {moved}, cut at {at}: {gone:?}"));
                }
                cuts += 1;
            }
        }
    }
    assert!(cuts > 100, "{cuts}");
    assert!(
        wrong.is_empty(),
        "{} of {cuts}:\n{}",
        wrong.len(),
        wrong[..wrong.len().min(12)].join("\n")
    );
}

#[test]
fn a_deletion_of_the_last_lines_comes_after_one_second_without_a_new_save() {
    for org in [false, true] {
        for last in [true, false] {
            let (mut files, inode, old, page) = start(org);
            let mut new = page.clone();
            // The last line has no line below it, and `leaf` neither.
            let leaf =
                (0..new.lines.len() - 1).find(|&n| new.lines[n + 1].depth <= new.lines[n].depth);
            let at = if last {
                new.lines.len() - 1
            } else {
                leaf.expect("a leaf")
            };
            let id = new.lines.remove(at).id.unwrap();
            let before = files.files_view();
            write_all(&mut files, inode, &text_with(&old, &new), &before);
            let gone = first_deletion(&mut files, &page, 3_000);
            let (ms, gone) = gone.unwrap_or_else(|| panic!("org {org}, last {last}: it stays"));
            assert_eq!(gone, [id], "org {org}, last {last}");
            let right = if last { 1_000..=1_500 } else { 0..=500 };
            assert!(right.contains(&ms), "org {org}, last {last}: {ms} ms");
            files.rest().expect("the two sides meet");
        }
    }
}

#[test]
fn a_program_that_writes_again_and_again_holds_the_deletion_for_five_seconds() {
    for org in [false, true] {
        let (mut files, inode, old, page) = start(org);
        let mut new = page.clone();
        new.lines.pop();
        let mut at = None;
        for n in 0..30 {
            new.lines[0].text = format!("w{}", 900 + n);
            write(&mut files, inode, &text_with(&old, &new));
            if let Some((ms, _)) = first_deletion(&mut files, &page, 300) {
                at = Some(n * 300 + ms);
                break;
            }
        }
        let at = at.unwrap_or_else(|| panic!("org {org}: no deletion in 9 s"));
        assert!((4_500..=6_000).contains(&at), "org {org}: {at} ms");
    }
}

// Example, not a PBT: the two rows are the whole input, a file that shows its
// old lines or none of them.
#[test]
fn another_page_in_a_file_waits_one_second_only_without_a_line_of_the_last_sync() {
    for org in [false, true] {
        for shows_old_lines in [true, false] {
            let (mut files, inode, old, page) = start(org);
            let mut new = page.clone();
            new.page = Some("p9".into());
            if !shows_old_lines {
                new.lines.truncate(1);
                new.lines[0].id = Some("l90".into());
            }
            write(&mut files, inode, &text_with(&old, &new));
            let came = (1..=300).find(|_| {
                files.pass(Duration::from_millis(10));
                files.store_view().contains_key("p9")
            });
            let ms = 10 * came.unwrap_or_else(|| panic!("org {org}, {shows_old_lines}: no page"));
            let right = if shows_old_lines {
                0..=500
            } else {
                1_000..=1_500
            };
            assert!(right.contains(&ms), "org {org}, {shows_old_lines}: {ms} ms");
        }
    }
}

fn texts(view: &View, page: &str) -> Option<Vec<String>> {
    let lines = view.get(page)?.iter();
    Some(lines.map(|line| line.text.clone()).collect())
}

fn write_by_name(files: &mut Files, name: &str, text: &str) {
    files.disk.write_in_place(name, text);
    files.touched.push(path(name));
}

/// The app's start waits for both.
fn owed(files: &Files) -> Option<String> {
    let core = files.core.as_ref().unwrap();
    let waits = core
        .texts_waiting()
        .next()
        .map(|file| format!("{file:?} waits"));
    core.not_at_rest().or(waits)
}

/// All that the store has of the lines of a page.
fn values(files: &Files, page: &str) -> Vec<Block> {
    let view = files.store_view();
    let ids = view[page].iter().map(|line| line.id.clone().unwrap());
    ids.map(|id| files.store.mem.blocks[&EntityUri::block(&id)].clone())
        .collect()
}

/// The values of a line that its file does not show.
fn only_holon(line: &Block) -> BTreeMap<&'static str, String> {
    let properties =
        BTreeMap::from_iter(line.properties.iter().map(|(k, v)| (k, format!("{v:?}"))));
    BTreeMap::from([
        ("id", line.id.to_string()),
        (
            "task state",
            format!("{:?}", line.properties.get("task_state")),
        ),
        ("created at", line.created_at.to_string()),
        ("updated at", line.updated_at.to_string()),
        ("properties", format!("{properties:?}")),
    ])
}

/// The ones of `was`, in the order of the page now.
fn of_before(files: &Files, page: &str, was: &[Block]) -> Vec<Block> {
    let mut now = values(files, page);
    now.retain(|line| was.iter().any(|old| old.id == line.id));
    now
}

// Not drawn: the app's test of the ordinary uses draws a file that comes in
// steps.
/// An agent makes a section a page: first its own file with only the id and the
/// title, later the lines. The section leaves the old file before or after
/// them.
#[test]
fn a_page_file_that_comes_before_its_lines_waits_beside_the_old_section() {
    let all = |org| {
        ORDERS.map(|order| {
            // The last one: a line that only Holon has below the section.
            [(false, false), (true, false), (true, true)]
                .map(|(cut, typed)| [false, true].map(|end| (org, order, cut, typed, end)))
        })
    };
    let cases = [false, true].into_iter().flat_map(all).flatten().flatten();
    for (org, order, cut_first, typed, crash) in cases {
        let case =
            format!("org {org}, {order:?}, cut first {cut_first}, typed {typed}, crash {crash}");
        let mut files = Files::new(org, order);
        files.start();
        files.rest().expect("the two sides meet");
        let pages = files.store_view();
        let was = ["p1", "p2"].map(|page| values(&files, page));
        let [mut own, old] = [OWN, PAGE].map(|name| files.disk.text(name).unwrap().to_string());
        assert!(files.outline(OWN).unwrap().lines.len() > 1, "{own}");
        files.step(Step::ToLine("p1", "p2", 0));
        files.rest().expect("the section is in the old file");
        assert_eq!(files.disk.text(OWN), None, "{case}");
        let (with_section, section) = (
            files.store_view(),
            files.disk.text(PAGE).unwrap().to_string(),
        );

        let only_title = Outline {
            lines: Vec::new(),
            ..read_outline(&own).unwrap()
        };
        let title = text_with(&own, &only_title);
        write_by_name(&mut files, OWN, &title);
        files.pass(Duration::from_secs(30));
        if crash {
            files.step(Step::Crash(0));
            files.pass(Duration::from_secs(30));
        }
        assert_eq!(files.store_view(), with_section, "{case}: the title alone");
        assert_eq!(files.disk.text(OWN), Some(&*title), "{case}");
        assert_eq!(files.disk.text(PAGE), Some(&*section), "{case}");
        let notices = notices_of(files.core.as_ref().unwrap());
        assert!(notices.is_empty(), "{case}: {notices:?}");
        assert_eq!(owed(&files), None, "{case}");

        if cut_first {
            if typed {
                let at = files.store_view()["p2"]
                    .iter()
                    .position(|l| l.id.as_deref() == Some("p1"));
                files.step(Step::Holon("p2", Op::AddBelow, at.unwrap()));
            }
            write_by_name(&mut files, PAGE, &old);
            if crash {
                files.pass(Duration::from_secs(5));
                files.step(Step::Crash(0));
            }
            files.pass(Duration::from_secs(600));
            let now = files.store_view();
            let page = &now
                .get("p1")
                .unwrap_or_else(|| panic!("{case}: no page: {now:?}"));
            let typed_line = usize::from(typed);
            assert_eq!(page.len(), was[0].len() + typed_line, "{case}: {now:?}");
            assert_eq!(
                texts(&now, "p2"),
                texts(&pages, "p2"),
                "{case}: the old file"
            );
            let shown = files.outline(OWN).unwrap();
            assert_eq!(shown.lines.len(), page.len(), "{case}: {shown:?}");
            assert_eq!(of_before(&files, "p1", &was[0]), was[0], "{case}");
            assert_eq!(owed(&files), None, "{case}");
            // The save of the agent has a line that is nowhere yet.
            let mut whole = shown;
            whole.lines.push(OutlineLine {
                id: Some("l90".into()),
                depth: 0,
                text: "w90".into(),
                ..whole.lines[0].clone()
            });
            own = text_with(&own, &whole);
        }
        write_by_name(&mut files, OWN, &own);
        files.pass(Duration::from_secs(30));
        write_by_name(&mut files, PAGE, &old);
        files.pass(Duration::from_secs(600));
        let end = files.store_view();
        for (page, name, text) in [("p1", OWN, &own), ("p2", PAGE, &old)] {
            let lines = read_outline(text).unwrap().lines.into_iter();
            let texts_of_file = lines.map(|line| line.text).collect();
            assert_eq!(texts(&end, page), Some(texts_of_file), "{case}: {page}");
            assert_eq!(files.disk.text(name), Some(&**text), "{case}: {name}");
        }
        assert_eq!(of_before(&files, "p1", &was[0]), was[0], "{case}");
        assert_eq!(values(&files, "p2"), was[1], "{case}");
    }
}

// Not drawn, as the test above.
/// The section left the old file while the title file waited, and an editor
/// saves the old file with it again: the page keeps its lines, and the old file
/// has one copy.
#[test]
fn a_section_that_comes_back_beside_its_new_page_is_one_copy() {
    let all = |org| {
        ORDERS.map(|order| {
            [false, true].map(|before| [false, true].map(|end| (org, order, before, end)))
        })
    };
    let cases = [false, true].into_iter().flat_map(all).flatten().flatten();
    for (org, order, before_the_save, crash) in cases {
        let case =
            format!("org {org}, {order:?}, before the save {before_the_save}, crash {crash}");
        let mut files = Files::new(org, order);
        files.start();
        files.rest().expect("the two sides meet");
        let was = values(&files, "p1");
        let [own, old] = [OWN, PAGE].map(|name| files.disk.text(name).unwrap().to_string());
        files.step(Step::ToLine("p1", "p2", 0));
        files.rest().expect("the section is in the old file");
        let section = files.disk.text(PAGE).unwrap().to_string();
        let only_title = Outline {
            lines: Vec::new(),
            ..read_outline(&own).unwrap()
        };
        write_by_name(&mut files, OWN, &text_with(&own, &only_title));
        files.pass(Duration::from_secs(30));
        write_by_name(&mut files, PAGE, &old);
        files.pass(Duration::from_secs(600));
        assert!(files.store_view().contains_key("p1"), "{case}");

        for back in [before_the_save, !before_the_save] {
            let (name, text) = if back { (PAGE, &section) } else { (OWN, &own) };
            write_by_name(&mut files, name, text);
            files.pass(Duration::from_secs(30));
            if crash {
                files.step(Step::Crash(0));
            }
            files.pass(Duration::from_secs(600));
        }
        assert_eq!(values(&files, "p1"), was, "{case}");
        assert_eq!(files.disk.text(OWN), Some(&*own), "{case}");
        let store = files.store_view();
        let mut wanted = read_outline(&section).unwrap().lines;
        let copy = |l: &OutlineLine| ["p1", "l1", "l2", "l3"].contains(&l.id.as_deref().unwrap());
        let lines_of_page = wanted.iter().filter(|l| copy(l)).count();
        assert_eq!(lines_of_page, was.len() + 1, "{case}: {section}");
        let wanted: Vec<_> = wanted.drain(..).map(|line| line.text).collect();
        assert_eq!(
            texts(&store, "p2"),
            Some(wanted),
            "{case}: one copy: {store:?}"
        );
        let ids: Vec<_> = store
            .values()
            .flatten()
            .map(|line| line.id.clone())
            .collect();
        let once: BTreeSet<_> = ids.iter().collect();
        assert_eq!(ids.len(), once.len(), "{case}: {store:?}");
        assert!(!ids.contains(&Some("p1".into())), "{case}: {store:?}");
        assert_eq!(owed(&files), None, "{case}");
    }
}

const OWN: &str = "a.outline";

/// The title file of p1 waits beside its section on p2.
struct Waiting {
    files: Files,
    case: String,
    was: Vec<Block>,
    own: String,
    title: String,
    section: String,
    with_section: View,
}

fn waiting(org: bool, order: &'static [usize]) -> Waiting {
    let mut files = Files::new(org, order);
    files.start();
    files.rest().expect("the two sides meet");
    let was = values(&files, "p1");
    let own = files.disk.text(OWN).unwrap().to_string();
    files.step(Step::ToLine("p1", "p2", 0));
    files.rest().expect("the section is in the old file");
    let (with_section, section) = (
        files.store_view(),
        files.disk.text(PAGE).unwrap().to_string(),
    );
    let only_title = Outline {
        lines: Vec::new(),
        ..read_outline(&own).unwrap()
    };
    let title = text_with(&own, &only_title);
    write_by_name(&mut files, OWN, &title);
    files.pass(Duration::from_secs(30));
    Waiting {
        files,
        case: format!("org {org}, {order:?}"),
        was,
        own,
        title,
        section,
        with_section,
    }
}

impl Waiting {
    fn then(&mut self, steps: &[Step], crash: bool) {
        self.case = format!("{}, {steps:?}, crash {crash}", self.case);
        for step in steps {
            self.files.step(*step);
        }
        if crash {
            self.files.pass(Duration::from_secs(5));
            self.files.step(Step::Crash(0));
        }
        self.files.pass(Duration::from_secs(1200));
    }

    /// The place of a line on p2.
    fn at(&self, id: &str) -> usize {
        let mut lines = self.with_section["p2"].iter();
        lines.position(|l| l.id.as_deref() == Some(id)).unwrap()
    }
}

/// Both formats, each order, without and with a restart.
fn each_waiting(check: impl Fn(Waiting, bool)) {
    for org in [false, true] {
        for order in ORDERS {
            for crash in [false, true] {
                check(waiting(org, order), crash);
            }
        }
    }
}

// Not drawn, as the tests above: so are the next ones.
#[test]
fn the_old_file_goes_beside_a_waiting_title_file_and_the_page_gets_its_lines_with_the_next_save() {
    each_waiting(|mut w, crash| {
        w.then(&[Step::DeleteFile(PAGE)], crash);
        let (case, files) = (&w.case, &mut w.files);
        assert_eq!(texts(&files.store_view(), "p1"), Some(Vec::new()), "{case}");
        assert_eq!(files.disk.text(OWN), Some(&*w.title), "{case}");
        assert_eq!(owed(files), None, "{case}");
        let kept: Vec<_> = (files.disk.names.keys())
            .filter(|name| name.starts_with(".holon"))
            .filter_map(|name| Some((name, files.disk.text(name)?)))
            .collect();
        for line in &w.was {
            let word = &line.content;
            let copies = kept.iter().filter(|(_, text)| text.contains(word.as_str()));
            let copies: Vec<_> = copies.map(|(name, _)| name).collect();
            println!("KEPT {case}: {word:?} in {copies:?}");
        }

        write_by_name(files, OWN, &w.own);
        files.pass(Duration::from_secs(600));
        let shown = |blocks: &[Block]| -> Vec<_> {
            let of = |b: &Block| (b.id.clone(), b.parent_id.clone(), b.content.clone());
            blocks.iter().map(of).collect()
        };
        let now = values(files, "p1");
        assert_eq!(shown(&now), shown(&w.was), "{case}");
        assert_eq!(files.disk.text(OWN), Some(&*w.own), "{case}");
        for (now, was) in now.iter().zip(&w.was) {
            let (id, is, had) = (&now.id, only_holon(now), only_holon(was));
            for (name, had) in had {
                let is = &is[name];
                let back = *is == had;
                println!("ONLY HOLON HAD {case}: {id} {name} back {back}: {had} now {is}");
            }
        }
        assert_eq!(owed(files), None, "{case}");
    });
}

#[test]
fn a_new_word_of_holon_stays_when_the_old_file_goes_beside_a_waiting_title_file() {
    each_waiting(|mut w, crash| {
        let word = w.files.ledger.next_word();
        w.then(
            &[
                Step::Holon("p2", Op::Append, w.at("l1")),
                Step::DeleteFile(PAGE),
            ],
            crash,
        );
        let (case, files) = (&w.case, &w.files);
        let store = files.store_view();
        let in_store = (store.values().flatten()).any(|line| line.text.contains(&word));
        let mut names = files.disk.names.keys();
        let in_file = names.find(|n| files.disk.text(n).is_some_and(|t| t.contains(&word)));
        let notices = notices_of(files.core.as_ref().unwrap());
        println!("NEW WORD {case}: in store {in_store}, in {in_file:?}, notices {notices:?}");
        assert!(in_store || in_file.is_some(), "{case}: {word} in {store:?}");
        let asks = |n: &Notice| {
            matches!(n.what, What::NoFile(WhyNoFile::GoneWithNews)) && n.question.is_some()
        };
        assert!(notices.iter().any(asks), "{case}: {notices:?}");
    });
}

#[test]
fn a_title_file_waits_beside_its_section_in_a_renamed_file() {
    each_waiting(|mut w, crash| {
        w.then(&[Step::Rename(PAGE, "z.outline")], crash);
        let (case, files) = (&w.case, &w.files);
        assert_eq!(files.store_view(), w.with_section, "{case}");
        assert_eq!(files.disk.text("z.outline"), Some(&*w.section), "{case}");
        assert_eq!(files.disk.text(OWN), Some(&*w.title), "{case}");
        assert_eq!(owed(files), None, "{case}");
    });
}

#[test]
fn a_section_that_a_person_deletes_in_holon_stays_deleted_beside_its_title_file() {
    each_waiting(|mut w, crash| {
        w.then(&[Step::Holon("p2", Op::Delete, w.at("p1"))], crash);
        let (case, files) = (&w.case, &w.files);
        let now = files.store_view();
        println!("THE TITLE FILE {case}: {:?}, {now:?}", files.disk.text(OWN));
        let blocks = &files.store.mem.blocks;
        let live: Vec<_> = (w.was.iter())
            .filter(|b| blocks.contains_key(&b.id))
            .collect();
        assert!(live.is_empty(), "{case}: {live:?}");
        assert_eq!(owed(files), None, "{case}");
    });
}
