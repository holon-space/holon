//! A page loses its mark below a line of another page and comes back to the
//! root: its own file has its lines, and the other file no longer.

use std::cell::Cell;

use holon_file_sync::record::Held;
use holon_file_sync::record::Row;
use proptest::prelude::*;

use super::super::endless::fixed_and_drawn;
use super::super::oracle::copied_words;
use super::super::oracle::word_list;
use super::cases::ORDERS;
use super::ledger::crash_loses_unsaved;
use super::*;

const TOP: &str = "p2";
const OTHER: &str = "p1";
const LINES: [&str; 3] = ["l4", "l5", "l6"];

#[derive(Debug, Clone, Copy)]
enum Act {
    /// So many calls and events.
    Go(usize),
    /// So many seconds.
    Wait(u64),
    /// A person adds a word to this line in the file of this page.
    File(&'static str, usize),
    /// The same in Holon.
    Holon(usize),
    /// A person adds a word to this line in both files.
    BothFiles(usize),
    /// A person types over the first word of this line, in the file of this
    /// page and with another word in Holon.
    SameWord(&'static str, usize),
    Crash,
    /// Nobody can read the file of this page while the next act runs.
    Unreadable(&'static str),
}

#[derive(Debug, Clone)]
struct DownAndUp {
    org: bool,
    order: &'static [usize],
    at: usize,
    below: Vec<Act>,
    back: Vec<Act>,
    /// A person deletes the own file of the page at the end.
    deleted: bool,
}

#[derive(Default)]
struct Typed {
    /// Each word with its line.
    words: Vec<(String, &'static str)>,
    in_holon: BTreeSet<String>,
    unreadable: Vec<String>,
}

fn file_of(files: &Files, page: &str) -> Option<String> {
    let mut names = files.page_files().into_iter();
    names.find(|name| page_in(files.disk.text(name).unwrap()).as_deref() == Some(page))
}

fn change(files: &mut Files, writes: &[BlockWrite]) {
    let end = files.store.change(&[], writes);
    assert!(matches!(end, Applied::Done(_)), "{writes:?} ends {end:?}");
    files.told.append(&mut files.store.told);
}

/// The page loses its mark and is a line of the other one.
fn goes_down(files: &mut Files, page: &str, other: &str, at: usize) {
    let block = EntityUri::block(page);
    let place = files.place_behind(&EntityUri::block(other), &[], at);
    let mark = BlockWrite::SetField {
        block: block.clone(),
        field: BlockWriteField::Tags,
        value: None,
    };
    change(files, &[BlockWrite::Move { block, place }, mark]);
}

fn comes_back(files: &mut Files, page: &str) {
    let block = EntityUri::block(page);
    let place = Place {
        parent: EntityUri::no_parent(),
        after: None,
    };
    change(files, &[BlockWrite::Move { block, place }]);
}

/// Each line with the page of the file that shows it.
fn shown(files: &Files) -> BTreeSet<(String, String)> {
    (files.page_files().iter())
        .flat_map(|name| {
            let outline = read_outline(files.disk.text(name).unwrap()).unwrap();
            let page = outline.page.unwrap_or_default();
            let ids = outline.lines.into_iter().filter_map(|line| line.id);
            ids.map(move |id| (id, page.clone()))
        })
        .collect()
}

fn each_at_home() -> BTreeSet<(String, String)> {
    let lines = [("l1", "p1"), ("l2", "p1"), ("l3", "p1")].into_iter();
    (lines.chain(LINES.map(|id| (id, TOP))))
        .map(|(id, page)| (id.to_string(), page.to_string()))
        .collect()
}

fn over_the_first(text: &str, word: &str) -> String {
    fields::with_title(text, |title| {
        let first = word_list(title)
            .into_iter()
            .next()
            .expect("a line has a word");
        title.replacen(&first, word, 1)
    })
}

fn count(trace: &[String], what: &str) -> usize {
    trace.iter().filter(|line| line.contains(what)).count()
}

/// The most writes of one page between two of these places in the trace.
fn most_writes(trace: &[String], changes: &[usize]) -> usize {
    let ends = changes[1..].iter().copied().chain([trace.len()]);
    let between = changes.iter().zip(ends).map(|(from, to)| {
        let mut writes = BTreeMap::new();
        for line in trace[*from..to]
            .iter()
            .filter(|l| l.contains("-> WriteOut"))
        {
            *writes.entry(line).or_insert(0) += 1;
        }
        writes.into_values().max().unwrap_or(0)
    });
    let most = between.max().expect("there was a change");
    println!("at most {most} writes of one page after one change");
    most
}

impl Typed {
    fn into_file(&mut self, files: &mut Files, page: &str, at: usize) {
        self.change_file(files, page, at, with_word);
    }

    /// `false`: the file does not show the line.
    fn change_file(
        &mut self,
        files: &mut Files,
        page: &str,
        at: usize,
        change: fn(&str, &str) -> String,
    ) -> bool {
        let Some(name) = file_of(files, page) else {
            return false;
        };
        let text = files.disk.text(&name).unwrap().to_string();
        let mut outline = read_outline(&text).unwrap();
        let mut lines = outline.lines.iter_mut();
        let Some(line) = lines.find(|line| line.id.as_deref() == Some(LINES[at])) else {
            return false;
        };
        let word = files.ledger.new_word();
        let was = std::mem::take(&mut line.text);
        line.text = change(&was, &word);
        self.typed_over(&was, &line.text);
        files
            .disk
            .write_in_place(&name, &text_with(&text, &outline));
        files.touched.push(path(&name));
        self.words.push((word, LINES[at]));
        true
    }

    fn change_holon(
        &mut self,
        files: &mut Files,
        at: usize,
        change_text: fn(&str, &str) -> String,
    ) {
        let block = EntityUri::block(LINES[at]);
        let word = files.ledger.new_word();
        let was = files.store.mem.blocks[&block].content.clone();
        let text = change_text(&was, &word);
        self.typed_over(&was, &text);
        let write = BlockWrite::SetField {
            block,
            field: BlockWriteField::Content,
            value: Some(Value::String(text)),
        };
        change(files, &[write]);
        self.in_holon.insert(word.clone());
        self.words.push((word, LINES[at]));
    }

    /// A word that the person took away is not asked for.
    fn typed_over(&mut self, was: &str, now: &str) {
        let [was, now] = [was, now].map(words_in);
        self.words
            .retain(|(word, _)| !was.contains(word) || now.contains(word));
    }

    fn act(&mut self, files: &mut Files, act: Act) {
        let hidden = std::mem::take(&mut self.unreadable);
        match act {
            Act::Go(calls) => files.step(Step::Go(calls)),
            Act::Wait(seconds) => files.pass(Duration::from_secs(seconds)),
            Act::File(page, at) => self.into_file(files, page, at),
            Act::BothFiles(at) => {
                self.into_file(files, OTHER, at);
                self.into_file(files, TOP, at);
            }
            Act::Holon(at) => self.change_holon(files, at, with_word),
            Act::SameWord(page, at) => {
                if self.change_file(files, page, at, over_the_first) {
                    self.change_holon(files, at, over_the_first);
                }
            }
            Act::Crash => {
                let words = |files: &Files| -> BTreeSet<String> {
                    let blocks = files.store.mem.blocks.values();
                    blocks.flat_map(|b| words_in(&b.content)).collect()
                };
                let before = words(files);
                files.step(Step::Crash(0));
                let after = words(files);
                let in_files: BTreeSet<String> = (files.page_files().iter())
                    .flat_map(|name| words_in(files.disk.text(name).unwrap()))
                    .collect();
                // A word that only the store had, not saved, goes with the
                // crash.
                self.words.retain(|(word, _)| {
                    let [mem, saved, disk] =
                        [&before, &after, &in_files].map(|words| words.contains(word));
                    !self.in_holon.contains(word) || !crash_loses_unsaved(mem, saved, disk)
                });
            }
            Act::Unreadable(page) => {
                self.unreadable.extend(file_of(files, page));
                files.nobody_can_read(&self.unreadable);
            }
        }
        if !hidden.is_empty() {
            files.all_can_read(hidden);
        }
    }
}

impl DownAndUp {
    fn run(&self) -> Result<(), String> {
        let mut files = Files::new(self.org, self.order);
        files.start();
        files.rest().map_err(|why| format!("{why:?}"))?;
        let mut typed = Typed::default();
        goes_down(&mut files, TOP, OTHER, self.at);
        for act in &self.below {
            typed.act(&mut files, *act);
        }
        comes_back(&mut files, TOP);
        for act in &self.back {
            typed.act(&mut files, *act);
        }
        typed.act(&mut files, Act::Go(0));
        files.pass(REST);
        if self.deleted
            && let Some(name) = file_of(&files, TOP)
        {
            files.disk.remove(&name);
            files.touched.push(path(&name));
            files.pass(REST);
        }
        self.judge(&files, &typed)
    }

    fn judge(&self, files: &Files, typed: &Typed) -> Result<(), String> {
        let seen = files.seen();
        let in_files: Vec<(String, OutlineLine)> = (files.page_files().iter())
            .flat_map(|name| {
                let outline = read_outline(files.disk.text(name).unwrap()).unwrap();
                let page = outline.page.unwrap_or_default();
                outline.lines.into_iter().map(move |l| (page.clone(), l))
            })
            .collect();
        // Without its file the page is only a line that no page has: its lines
        // stay where they are shown, and an edit of them goes to a copy.
        let own_file = file_of(files, TOP).is_some();
        let mut wrong = Vec::new();
        for id in LINES {
            let in_holon = files.store.mem.blocks.get(&EntityUri::block(id));
            let in_holon = in_holon.map(shown_text);
            let shown = Vec::from_iter(
                (in_files.iter())
                    .filter(|(_, line)| line.id.as_deref() == Some(id))
                    .map(|(page, line)| (page.as_str(), line.text.as_str())),
            );
            let once = matches!(shown[..], [(page, text)]
                if !own_file || page == TOP && Some(text) == in_holon.as_deref());
            if !self.deleted && !once {
                wrong.push(format!(
                    "{id} is {in_holon:?} in Holon, and in the files {shown:?}"
                ));
            }
        }
        let copied = copied_words(&files.disk, &seen.notices, &BTreeSet::new());
        let blocks = files.store.mem.blocks.values();
        let stand: BTreeSet<String> = blocks.flat_map(|b| words_in(&b.content)).collect();
        let gone = || typed.words.iter().filter(|(word, _)| !stand.contains(word));
        for (word, line) in gone() {
            if !copied.contains(word) {
                wrong.push(format!("{word} of {line} stands nowhere"));
            }
            // Of more than one such line in a copy the notice names one.
            let names = |notice: &Notice| {
                let What::KeptCopy {
                    at,
                    page:
                        Some(PageOfCopy::HasHolonsLine {
                            page,
                            line: Some(id),
                        }),
                    ..
                } = &notice.what
                else {
                    return false;
                };
                let copy = words_in(files.disk.text(at.as_str()).unwrap());
                page.id() == TOP
                    && copy.contains(word)
                    && gone().any(|(word, line)| id.id() == *line && copy.contains(word))
            };
            if own_file && !seen.notices.iter().any(names) {
                wrong.push(format!("no notice names the page and {line} for {word}"));
            }
        }
        match wrong.is_empty() {
            true => Ok(()),
            false => Err(format!(
                "{}\n{:#?}\n{}",
                wrong.join("\n"),
                seen.notices,
                files.trace.join("\n")
            )),
        }
    }
}

fn acts() -> impl Strategy<Value = Vec<Act>> {
    let page = || prop::sample::select(vec![TOP, OTHER]);
    let act = prop_oneof![
        3 => (0..=40_usize).prop_map(Act::Go),
        3 => prop::sample::select(vec![1, 5, 30, 400]).prop_map(Act::Wait),
        2 => (page(), 0..LINES.len()).prop_map(|(page, at)| Act::File(page, at)),
        2 => (0..LINES.len()).prop_map(Act::Holon),
        1 => (0..LINES.len()).prop_map(Act::BothFiles),
        1 => (page(), 0..LINES.len()).prop_map(|(page, at)| Act::SameWord(page, at)),
        1 => Just(Act::Crash),
        1 => page().prop_map(Act::Unreadable),
    ];
    prop::collection::vec(act, 0..6)
}

/// Assures that each line below a page without its mark that is back at the
/// root is once in Holon and only in the own file of the page, whatever was
/// typed on each side meanwhile, and that each typed word stands there or in a
/// copy whose notice names the page and the line.
#[test]
fn files_the_lines_of_a_page_without_its_mark_leave_the_other_file() {
    // The other file has the lines and the own file is still there only between
    // two calls, so each number of calls is a case.
    let between = (0..=40).flat_map(|calls| {
        [
            vec![],
            vec![Act::BothFiles(0)],
            vec![Act::File(OTHER, 1)],
            vec![Act::SameWord(OTHER, 1)],
            vec![Act::Go(3), Act::Crash],
        ]
        .map(|back| (vec![Act::Go(calls)], back))
    });
    let fixed = [
        (vec![Act::Wait(400)], vec![]),
        (vec![Act::Wait(400)], vec![Act::BothFiles(0)]),
        (vec![Act::Wait(400)], vec![Act::File(OTHER, 1)]),
        (vec![Act::Wait(400)], vec![Act::SameWord(OTHER, 1)]),
        (vec![Act::Wait(400), Act::BothFiles(2)], vec![]),
        (
            vec![Act::Wait(400)],
            vec![Act::Unreadable(TOP), Act::Wait(400)],
        ),
        (vec![Act::Wait(400)], vec![Act::Go(3), Act::Crash]),
    ];
    let fixed = between.chain(fixed).map(|(below, back)| DownAndUp {
        org: false,
        order: ORDERS[0],
        at: 0,
        below,
        back,
        deleted: false,
    });
    let drawn = (
        any::<bool>(),
        prop::sample::select(&ORDERS[..]),
        0..3_usize,
        acts(),
        acts(),
        prop::bool::weighted(0.1),
    )
        .prop_map(|(org, order, at, below, back, deleted)| DownAndUp {
            org,
            order,
            at,
            below,
            back,
            deleted,
        });
    fixed_and_drawn(fixed, &drawn, DownAndUp::run);
}

/// Assures that a stop at any call after the page is back, also between the
/// write of its file and the one of the other file, leaves no second copy.
#[test]
fn files_a_stop_before_the_other_file_is_written_again_leaves_no_line_twice() {
    // Each case is a place of the stop, so there is nothing to draw.
    let mut between = 0;
    for calls in 0..=60 {
        let mut files = Files::new(false, ORDERS[0]);
        files.start();
        files.rest().unwrap();
        goes_down(&mut files, TOP, OTHER, 0);
        files.step(Step::Go(21));
        comes_back(&mut files, TOP);
        files.step(Step::Go(0));
        files.pass(Duration::from_secs(1));
        files.step(Step::Go(calls));
        let new_file = file_of(&files, TOP).is_some();
        let twice = |id: &str| shown(&files).iter().filter(|(l, _)| l == id).count() == 2;
        between += usize::from(new_file && LINES.iter().all(|id| twice(id)));
        files.step(Step::Crash(0));
        files.pass(REST);
        assert_eq!(
            shown(&files),
            each_at_home(),
            "a stop after {calls} calls\n{}",
            files.trace.join("\n")
        );
    }
    assert!(between > 0, "no stop was between the two writes");
}

/// Assures that two pages that were each below the other one end with their own
/// lines after few writes, and that an edit after that makes no job read the
/// other file.
#[test]
fn files_two_pages_that_showed_the_lines_of_each_other_come_to_rest() {
    let gaps = prop::array::uniform4(0..=40_usize);
    let fixed = (0..=60).step_by(3).map(|calls| [calls; 4]);
    fixed_and_drawn(fixed, &gaps, |gaps| {
        let mut files = Files::new(false, ORDERS[0]);
        files.start();
        files.rest().map_err(|why| format!("{why:?}"))?;
        for (page, other, below, back) in [
            (TOP, OTHER, gaps[0], gaps[1]),
            (OTHER, TOP, gaps[2], gaps[3]),
        ] {
            goes_down(&mut files, page, other, 0);
            files.step(Step::Go(below));
            comes_back(&mut files, page);
            files.step(Step::Go(back));
        }
        let from = files.trace.len();
        files.pass(REST);
        let writes = count(&files.trace[from..], "-> WriteOut");
        let from = files.trace.len();
        files.pass(REST);
        let later = count(&files.trace[from..], "-> ");
        let from = files.trace.len();
        Typed::default().act(&mut files, Act::Holon(0));
        files.pass(REST);
        let trace = &files.trace[from..];
        // The store tells no page, so the other one has a job too.
        let read = count(trace, "Read of FileKey(\"a.outline\")")
            - count(trace, "-> WriteOut(EntityUri(\"block:p1\"))");
        // A page that lost its file is no page any more without its mark.
        let homes = each_at_home();
        let shown_now = shown(&files);
        let once = shown_now.len() == homes.len()
            && homes.iter().all(|(id, page)| {
                shown_now.contains(&(id.clone(), page.clone()))
                    || file_of(&files, page).is_none() && shown_now.iter().any(|(l, _)| l == id)
            });
        let right = once && writes <= 12 && later == 0 && read == 0;
        right.then_some(()).ok_or_else(|| {
            format!(
                "{writes} writes, {later} jobs after the rest, {read} reads of the other file, {:?}\n{}",
                shown(&files),
                files.trace.join("\n")
            )
        })
    });
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hidden {
    No,
    Unreadable,
    /// Its text is refused, also when it is back, before a person repairs it.
    Refused,
}

/// The file of a page goes for some calls and is back, with the text that it
/// had or with one more word.
#[derive(Debug, Clone)]
struct GoesAndComes {
    org: bool,
    order: &'static [usize],
    /// The calls before it goes, and before it is back.
    go: [usize; 2],
    word: bool,
    /// Holon hears nothing of it when the file goes, and when it is back.
    lost: [bool; 2],
    /// How the file is from the start until it goes.
    hidden: Hidden,
    /// Holon types a word on the other page after each of the two changes.
    typed: bool,
}

const TOP_FILE: &str = "b.outline";
/// Of one page after one change from outside.
const MOST_WRITES: usize = 4;

/// The line with its child is on the page with its mark.
fn homes_after_the_move() -> BTreeSet<(String, String)> {
    let moved = |(line, page): (String, String)| match line.as_str() {
        "l1" | "l2" => (line, TOP.to_string()),
        _ => (line, page),
    };
    each_at_home().into_iter().map(moved).collect()
}

impl GoesAndComes {
    fn new() -> impl Strategy<Value = Self> {
        let gone = prop_oneof![0..=40_usize, Just(200)];
        let order = prop::sample::select(&ORDERS[..]);
        let hidden = prop::sample::select(&[Hidden::No, Hidden::Unreadable, Hidden::Refused][..]);
        let flags = (any::<(bool, bool, [bool; 2], bool)>(), hidden);
        (order, 0..=40_usize, gone, flags).prop_map(
            |(order, go, gone, ((org, word, lost, typed), hidden))| Self {
                org,
                order,
                go: [go, gone],
                word,
                lost,
                hidden,
                typed,
            },
        )
    }

    fn fixed() -> impl Iterator<Item = Self> {
        let calls = (0..=40).flat_map(|go| [[go, 6], [go, 20], [go, 200]]);
        calls.flat_map(|go| {
            [
                (false, false, Hidden::No, false),
                (true, false, Hidden::No, false),
                (false, true, Hidden::No, false),
                (false, true, Hidden::No, true),
                (false, true, Hidden::Unreadable, true),
                (false, true, Hidden::Refused, true),
            ]
            .map(|(word, lost, hidden, typed)| Self {
                org: false,
                order: ORDERS[0],
                go,
                word,
                lost: [lost; 2],
                hidden,
                typed,
            })
        })
    }

    fn started(&self) -> Result<Files, String> {
        let mut files = Files::new(self.org, self.order);
        files.start();
        files.rest().map_err(|why| format!("{why:?}"))?;
        Ok(files)
    }

    fn hide(&self, files: &mut Files) {
        match self.hidden {
            Hidden::No => {}
            Hidden::Unreadable => files.step(Step::Readable(TOP_FILE, false)),
            Hidden::Refused => files.step(Step::Unparsable(TOP_FILE, true)),
        }
    }

    /// After the file went, or is back.
    fn then(&self, files: &mut Files, change: usize) {
        if self.lost[change] {
            files.step(Step::Lose);
        }
        if self.typed {
            files.step(Step::Holon(OTHER, Op::Append, 0));
        }
    }
}

/// Assures that a line that Holon moved to a page with its mark leaves the old
/// file, also when the file of the page went after it had the line and is back
/// with the same text.
#[test]
fn files_a_moved_line_leaves_the_old_file_when_the_new_one_went_and_is_back() {
    fixed_and_drawn(GoesAndComes::fixed(), &GoesAndComes::new(), |case| {
        let mut files = case.started()?;
        case.hide(&mut files);
        files.step(Step::Move {
            page: OTHER,
            at: 0,
            to: TOP,
            to_at: 0,
        });
        files.step(Step::Go(case.go[0]));
        let mut changes = vec![files.trace.len()];
        files.step(Step::DeleteFile(TOP_FILE));
        case.then(&mut files, 0);
        files.step(Step::Go(case.go[1]));
        changes.push(files.trace.len());
        files.step(Step::BringBack);
        if case.hidden == Hidden::Refused {
            files.step(Step::Go(case.go[1]));
            changes.push(files.trace.len());
            files.step(Step::Unparsable(TOP_FILE, false));
        }
        if case.word {
            files.step(Step::Edit(TOP_FILE, Op::Append, 0));
        }
        case.then(&mut files, 1);
        let trace = |files: &Files| files.trace.join("\n");
        // The judge does not know a file that is back with a refused text.
        let later = if case.hidden == Hidden::Refused {
            files.pass(REST);
            let from = files.trace.len();
            files.pass(REST);
            count(&files.trace[from..], "-> ")
        } else {
            let end = files.rest();
            end.map_err(|why| format!("{why:?}\n{}", trace(&files)))?;
            0
        };
        let shown = shown(&files);
        let writes = most_writes(&files.trace, &changes);
        (shown == homes_after_the_move() && writes <= MOST_WRITES && later == 0)
            .then_some(())
            .ok_or_else(|| {
                format!(
                    "{writes} writes, {later} jobs after the rest, {shown:?}\n{}",
                    trace(&files)
                )
            })
    });
}

/// Assures that a second file of a page comes to rest when the first one goes
/// and is back, that no word goes, and that one of the two is told.
#[test]
fn files_a_refused_second_file_rests_when_the_first_one_went_and_is_back() {
    const SECOND: &str = "d.outline";
    fixed_and_drawn(GoesAndComes::fixed(), &GoesAndComes::new(), |case| {
        let mut files = case.started()?;
        files.step(Step::CopyFile(TOP_FILE, SECOND));
        files.pass(REST);
        let first = file_of(&files, TOP).expect("the page has a file");
        let text = files.disk.text(&first).unwrap().to_string();
        case.hide(&mut files);
        files.step(Step::Go(case.go[0]));
        let mut changes = vec![files.trace.len()];
        files.disk.remove(&first);
        files.ledger.unreadable.remove(&first);
        files.touched.push(path(&first));
        case.then(&mut files, 0);
        files.step(Step::Go(case.go[1]));
        changes.push(files.trace.len());
        files.disk.create(&first, &text);
        files.touched.push(path(&first));
        let mut typed = Typed::default();
        if case.word {
            typed.into_file(&mut files, TOP, 0);
        }
        case.then(&mut files, 1);
        files.pass(REST);
        let from = files.trace.len();
        files.pass(REST);
        let later = count(&files.trace[from..], "-> ");
        let seen = files.seen();
        let mut stand = copied_words(&files.disk, &seen.notices, &BTreeSet::new());
        let blocks = files.store.mem.blocks.values();
        stand.extend(blocks.flat_map(|b| words_in(&b.content)));
        // The words of a file that is told as the second one stand in it.
        stand.extend(seen.notices.iter().flat_map(|n| match (&n.about, &n.what) {
            (About::File(file), What::Refused(Cause::SecondFile { .. })) => {
                words_in(files.disk.text(file.as_str()).unwrap())
            }
            _ => BTreeSet::new(),
        }));
        let lost = Vec::from_iter(typed.words.iter().filter(|(word, _)| !stand.contains(word)));
        let of_page =
            |name: &&String| page_in(files.disk.text(name).unwrap()).as_deref() == Some(TOP);
        let names = files.page_files();
        let both = names.iter().filter(of_page).count();
        let told = (seen.notices.iter())
            .filter(|n| {
                matches!(
                    &n.what,
                    What::Refused(Cause::SecondFile { .. }) | What::SecondFile { .. }
                )
            })
            .count();
        let lines = LINES.map(|id| files.store.mem.blocks.contains_key(&EntityUri::block(id)));
        let writes = most_writes(&files.trace, &changes);
        let right = lost.is_empty()
            && later == 0
            && writes <= MOST_WRITES
            && told + 1 == both
            && lines == [true; 3];
        right.then_some(()).ok_or_else(|| {
            format!(
                "{writes} writes, lost {lost:?}, {later} jobs after the rest, {told} of {both} files told, {lines:?}\n{:#?}\n{}",
                seen.notices,
                files.trace.join("\n")
            )
        })
    });
}

/// What a wait held before it could hold "nothing": the text of the last sync
/// of the file of this page.
fn held_before(files: &Files) -> Option<Held> {
    let mut rows = files.records.disk.files.iter();
    let row = rows.find(|row| row.file.as_str() == TOP_FILE)?;
    let Base::Known { text, .. } = &row.base else {
        return None;
    };
    let text = TextHash::of(text);
    Some(Held::Text(TextHash::of(&format!("{text:?}\n"))))
}

/// Assures that a saved wait that holds the text of the last sync, though the
/// file was gone as it was saved, comes to rest after a start. It ends when the
/// file is back after the start, and with the next write when it was back
/// before the start.
#[test]
fn files_a_saved_wait_for_the_last_text_of_a_gone_file_ends_with_the_next_write() {
    let (formed, old, twice) = (Cell::new(0), Cell::new(0), Cell::new(0));
    let fixed = GoesAndComes::fixed().filter(|case| case.hidden == Hidden::No);
    let fixed = fixed.flat_map(|case| [(case.clone(), false), (case, true)]);
    let drawn = GoesAndComes::new().prop_map(|case| GoesAndComes {
        hidden: Hidden::No,
        ..case
    });
    fixed_and_drawn(fixed, &(drawn, any::<bool>()), |(case, back_before)| {
        let mut files = case.started()?;
        files.step(Step::Move {
            page: OTHER,
            at: 0,
            to: TOP,
            to_at: 0,
        });
        files.step(Step::Go(case.go[0]));
        let held = held_before(&files);
        let waits = |files: &mut Files, of: Option<Held>, to: Option<Held>| {
            let page = EntityUri::block(TOP);
            let rows = files.records.disk.files.iter_mut();
            let waits = rows.flat_map(|row| &mut row.waits);
            let of_page = waits.filter(|w| w.row == Row::Page(page.clone()) && Some(w.held) == of);
            of_page
                .map(|wait| wait.held = to.expect("a last sync"))
                .count()
        };
        formed.set(formed.get() + waits(&mut files, held, held));
        files.step(Step::DeleteFile(TOP_FILE));
        case.then(&mut files, 0);
        files.step(Step::Go(case.go[1]));
        if *back_before {
            files.step(Step::BringBack);
        }
        let held = held_before(&files);
        let is_old = waits(&mut files, held.and(Some(Held::Nothing)), held) > 0;
        old.set(old.get() + usize::from(is_old));
        let mut changes = vec![files.trace.len()];
        files.step(Step::Crash(0));
        if !back_before {
            files.step(Step::Go(case.go[1]));
            changes.push(files.trace.len());
            files.step(Step::BringBack);
        }
        files.pass(REST);
        // The stop can take a move that was not saved.
        let line = &files.store.mem.blocks[&EntityUri::block("l1")];
        let homes = match line.parent_id == EntityUri::block(TOP) {
            true => homes_after_the_move(),
            false => each_at_home(),
        };
        let first = shown(&files);
        let writes = most_writes(&files.trace, &changes);
        let from = files.trace.len();
        files.pass(REST);
        let later = count(&files.trace[from..], "-> ");
        let stays = is_old && *back_before && first.is_superset(&homes);
        twice.set(twice.get() + usize::from(first != homes));
        files.step(Step::Holon(OTHER, Op::Append, 0));
        files.pass(REST);
        let right = (first == homes || stays)
            && shown(&files) == homes
            && later == 0
            && writes <= MOST_WRITES;
        right.then_some(()).ok_or_else(|| {
            format!(
                "{writes} writes, {later} jobs after the rest, {first:?}, then {:?}\n{}",
                shown(&files),
                files.trace.join("\n")
            )
        })
    });
    let [formed, old, twice] = [formed, old, twice].map(Cell::into_inner);
    println!("{old} old waits, {twice} times a line stood in both files up to the next write");
    assert!(
        formed > 0,
        "no wait of the product has the form of this test"
    );
    assert!(old > 0, "no case had such a wait");
}
