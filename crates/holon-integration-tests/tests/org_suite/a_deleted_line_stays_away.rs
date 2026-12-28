//! A heading with its lines stands in two or three files, because the person
//! copied it. The person deletes, types and edits these lines, in the files
//! and in Holon. A line goes only out of the file that the person takes it
//! out of, a deleted line comes back to no file and no row, and what the
//! person writes later stays. A copied line is a line of its own after 30 s: an
//! edit of the first line goes with the first line, and the copy stays with its
//! text. No line, page or file appears that nobody made. When the first line is
//! cut within the 30 s it moves to the copy: the last text of Holon and the
//! last text of the file are each on a page or in a kept copy that a notice
//! names.
//!
//! Many cases share one vault, so that the waits of 30 s are paid once.
//!
//! @pbt kind harness
//! @pbt covers cross-doc-membership(deletes) — deletes of copied lines in any
//! order of files, open, over a quit and over a crash
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone's
//! `PasteBlockCopy` does not delete one line out of several copies

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::btree_map::Entry;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::mpsc::Sender;
use std::sync::mpsc::channel;
use std::time::Duration;
use std::time::Instant;

use Act::*;
use Line::*;
use Page::*;
use holon_api::Value;
use holon_conditions::FileSyncKind;
use holon_integration_tests::TestEnvironment;
use holon_loro::LoroDocumentStore;
use proptest::prelude::any;
use proptest::prelude::prop;
use proptest::sample::Index;
use proptest::sample::subsequence;
use proptest::strategy::Strategy;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;

use crate::boot_suite::kept_copies::copies;
use crate::boot_suite::kept_copies::file_sync_notices;
use crate::boot_suite::kept_copies::names_page;

/// After this time no copy waits for the cut of its first block.
const NO_COPY_WAITS: Duration = Duration::from_secs(31);
/// A cut that Holon has read this soon after the copy finds the copy waiting.
const COPY_WAITS: Duration = Duration::from_secs(30);
/// So long after a write Holon knows the text that it wrote over.
const OLD_TEXT_LIVES: Duration = Duration::from_secs(600);
const DRAWN: usize = 12;
/// What belongs to no case.
const NO_CASE: usize = usize::MAX;
const DRAWN_QUICK: usize = 3;
/// The acts before which the two cases of a line below a deleted one rest.
const TYPED_LINE_WAITS: usize = 2;
const TYPED_LINE_RESTS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Page {
    /// Has the first lines.
    Day,
    /// Takes a copy; its file is older than the copy.
    Overview,
    /// Takes a copy; its file comes with the copy.
    Third,
    /// Takes no copy.
    Notes,
}

const PAGES: [Page; 4] = [Day, Overview, Third, Notes];

/// Each one stands below the one before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Line {
    Head,
    Kid,
    Grand,
}

const LINES: [Line; 3] = [Head, Kid, Grand];

/// One act of the person. An act that names no page is on `Day`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Act {
    Cut(Page, Line),
    DeleteInHolon(Page, Line),
    DeleteFile(Page),
    /// The line comes back into the file, with its id and a new text.
    TypeAgain(Line),
    /// A new `Grand`, with a new id.
    CreateInHolon,
    EditInHolon(Line),
    /// The line gets a new text in one save of the file. Only in a fixed case.
    EditInFile(Line),
    /// `Kid` goes to `Notes`.
    MoveInHolon,
    /// A new line below the page's own line.
    WriteInHolon(Page),
    /// The page's own line gets a new text.
    EditOwnInHolon(Page),
    /// The new line that Holon made on the first page is copied into the file
    /// of the second one.
    CopyWritten(Page, Page),
    /// The line gets one text in Holon and another one in the file of the
    /// page, and then it is cut out of `Day`.
    ChangeBothAndCut(Page, Line),
}

impl Act {
    fn in_holon(self) -> bool {
        match self {
            DeleteInHolon(..) | CreateInHolon | EditInHolon(_) | MoveInHolon | WriteInHolon(_)
            | EditOwnInHolon(_) | ChangeBothAndCut(..) => true,
            Cut(..) | DeleteFile(_) | TypeAgain(_) | EditInFile(_) | CopyWritten(..) => false,
        }
    }

    fn all() -> Vec<Self> {
        let mut all = vec![CreateInHolon, MoveInHolon, TypeAgain(Kid), TypeAgain(Grand)];
        all.extend(LINES.map(EditInHolon));
        all.extend([Day, Overview, Third].map(DeleteFile));
        for page in PAGES {
            all.extend([WriteInHolon(page), EditOwnInHolon(page)]);
            all.extend(PAGES.map(|to| CopyWritten(page, to)));
            for line in LINES {
                all.extend([Cut(page, line), DeleteInHolon(page, line)]);
                all.push(ChangeBothAndCut(page, line));
            }
        }
        all
    }
}

#[derive(Debug, Clone)]
struct Case {
    copies: Vec<Page>,
    /// The first act comes later than 30 s after the copy.
    waited: bool,
    /// No copy waits any more just before this act.
    rest_before: Option<usize>,
    acts: Vec<Act>,
}

/// What the person expects of the pages of case `at`.
#[derive(Debug, Clone)]
struct Expected {
    at: usize,
    lines: BTreeMap<(Page, Line), String>,
    texts: BTreeMap<Line, Vec<String>>,
    /// The copies had their own ids before the first act, so no edit of the
    /// first line belongs to them.
    own_copies: bool,
    no_file: BTreeSet<Page>,
    /// The page that has the new line, and the page that Holon made it on.
    written: BTreeSet<(Page, Page)>,
    own_edited: BTreeSet<Page>,
    /// Lines that a copy did not have when Holon edited the first one. Holon
    /// may put the edit into the copy when the first one goes, and says so.
    edited_after_cut: BTreeSet<(Page, Line)>,
    typed_again: BTreeSet<Line>,
    made_in_holon: BTreeSet<String>,
    /// Texts that a cut within 30 s after the copy put together. Each one is on
    /// a page or in a told kept copy, until the person takes it off its page.
    owed: BTreeSet<String>,
    /// What the person typed where the text of Holon stands: each one is in a
    /// kept copy that a notice names, to the end.
    kept: BTreeSet<String>,
    /// The text of Holon that `Day` showed on a first line when the person cut
    /// it out and no copy waited for it.
    cut_with: BTreeMap<Line, String>,
    /// How often such a line was typed again.
    retyped: usize,
    /// What a copied line may show instead of its own text after such a cut.
    moved_in: BTreeMap<(Page, Line), String>,
    /// Copies that wait on after the first line moved to another one, with the
    /// text of Holon: they get it only when the line goes there too.
    waits_on: BTreeMap<(Page, Line), String>,
    /// Typed lines below a line that was deleted in Holon, while Holon did not
    /// show them yet: the delete does not name them, so each one may stay.
    not_shown: BTreeMap<(Page, Line), String>,
    /// One of them stayed. The acts expect lines below their old line, so the
    /// case ends here.
    stayed: bool,
}

/// A cut of a first line, as the files were just before it.
struct CutOfFirst {
    before: Expected,
    page: Page,
    line: Line,
    /// The copied lines that still had the id of the first line.
    waiting: BTreeSet<(Page, Line)>,
    /// The cut lines that still had the id of the first line, and whose text
    /// the file showed.
    first: BTreeSet<Line>,
}

impl Expected {
    fn new(at: usize, copies: &[Page], own_copies: bool) -> Self {
        let mut lines = BTreeMap::new();
        for page in std::iter::once(&Day).chain(copies) {
            lines.extend(LINES.map(|line| ((*page, line), mark(at, line))));
        }
        let no_file = [Overview, Third]
            .into_iter()
            .filter(|p| !copies.contains(p));
        Self {
            at,
            lines,
            texts: LINES.map(|line| (line, vec![mark(at, line)])).into(),
            own_copies,
            no_file: no_file.collect(),
            written: BTreeSet::new(),
            own_edited: BTreeSet::new(),
            edited_after_cut: BTreeSet::new(),
            typed_again: BTreeSet::new(),
            made_in_holon: BTreeSet::new(),
            owed: BTreeSet::new(),
            kept: BTreeSet::new(),
            cut_with: BTreeMap::new(),
            retyped: 0,
            moved_in: BTreeMap::new(),
            waits_on: BTreeMap::new(),
            not_shown: BTreeMap::new(),
            stayed: false,
        }
    }

    /// The first line moved to `home`. Both sides changed it on `changed`: "the
    /// text of Holon stands and the text of the person goes into a kept copy
    /// with ONE notice" (ONECUTMEMORY1987). A line below it that only Holon
    /// changed: "the text of the store stands" (COPYBASE1987, point 2), and the
    /// kept copy of the page has the pasted text.
    fn moved_to(&mut self, home: Page, line: Line, changed: Page, cut: &CutOfFirst) {
        let of_holon = &cut.before.lines[&(Day, line)];
        for (page, _) in cut.waiting.iter().filter(|(_, copied)| *copied == line) {
            self.moved_in.remove(&(*page, line));
            if *page != home {
                self.waits_on.insert((*page, line), of_holon.clone());
            }
        }
        self.lines.insert((home, line), of_holon.clone());
        if home == changed {
            self.kept.insert(cut.before.lines[&(home, line)].clone());
        }
    }

    /// `line` and all below it go off `page`. The copies that waited on for one
    /// of them can get it now.
    fn goes_off(&mut self, page: Page, line: Line) {
        for (copy, of_holon) in std::mem::take(&mut self.waits_on) {
            if copy.1 >= line && self.lines.get(&(page, copy.1)) == Some(&of_holon) {
                self.moved_in.insert(copy, of_holon);
            } else {
                self.waits_on.insert(copy, of_holon);
            }
        }
        for texts in [&mut self.lines, &mut self.moved_in, &mut self.waits_on] {
            texts.retain(|(p, l), _| *p != page || *l < line);
        }
    }

    fn is_right(&self, page: Page, line: Line, there: &[&str]) -> bool {
        match (self.lines.get(&(page, line)), there) {
            (None, []) => true,
            (Some(text), [one]) => {
                let moved_in = self.moved_in.get(&(page, line));
                text == one || moved_in.is_some_and(|text| text == one)
            }
            _ => false,
        }
    }

    /// The person takes these titles off a page, so nobody misses them there.
    fn release(&mut self, titles: &[&str]) {
        self.owed.retain(|text| !titles.contains(&&**text));
    }

    /// `true`: an edit in Holon was owed.
    fn after_cut(&mut self, cut: &CutOfFirst, in_time: bool) -> bool {
        let mut strict = false;
        for line in LINES.into_iter().filter(|line| *line >= cut.line) {
            let Some(text) = cut.before.lines.get(&(cut.page, line)) else {
                continue;
            };
            if !cut.before.made_in_holon.contains(text) {
                continue;
            }
            let waits = cut.waiting.iter().any(|(_, copied)| *copied == line);
            if cut.page == Day && cut.first.contains(&line) && !waits {
                self.cut_with.insert(line, text.clone());
            }
            for page in PAGES.into_iter().filter(|page| *page != cut.page) {
                let at = (page, line);
                if cut.waiting.contains(&at) {
                    self.moved_in.insert(at, text.clone());
                    let copy = &cut.before.lines[&at];
                    // The person typed it in the file after the copy.
                    if in_time && *copy != cut.before.texts[&line][0] {
                        self.owed.insert(copy.clone());
                    }
                } else if !cut.waiting.contains(&(page, cut.line))
                    || !cut.before.edited_after_cut.contains(&at)
                {
                    continue;
                }
                if in_time {
                    self.owed.insert(text.clone());
                    strict = true;
                }
            }
        }
        strict
    }

    fn has(&self, page: Page, line: Line) -> bool {
        self.lines.contains_key(&(page, line))
    }

    fn possible(&self, act: Act) -> bool {
        match act {
            Cut(page, line) | DeleteInHolon(page, line) => self.has(page, line),
            DeleteFile(page) => !self.no_file.contains(&page),
            ChangeBothAndCut(page, line) => {
                [Overview, Third].contains(&page) && self.has(page, line) && self.has(Day, line)
            }
            TypeAgain(Head) => false,
            TypeAgain(Kid) => self.has(Day, Head) && !self.has(Day, Kid),
            TypeAgain(Grand) | CreateInHolon => self.has(Day, Kid) && !self.has(Day, Grand),
            EditInHolon(line) | EditInFile(line) => self.has(Day, line),
            MoveInHolon => self.has(Day, Kid) && !self.has(Notes, Kid),
            WriteInHolon(page) => {
                !self.no_file.contains(&page) && !self.written.contains(&(page, page))
            }
            EditOwnInHolon(page) => {
                !self.no_file.contains(&page) && !self.own_edited.contains(&page)
            }
            CopyWritten(from, to) => {
                self.written.contains(&(from, from))
                    && !self.no_file.contains(&to)
                    && !self.written.contains(&(to, from))
            }
        }
    }

    fn own_text(&self, page: Page) -> String {
        let edited = if self.own_edited.contains(&page) {
            " Edited in Holon."
        } else {
            ""
        };
        own(self.at, page) + edited
    }

    fn new_text(&mut self, line: Line) {
        let texts = self.texts.get_mut(&line).expect("the line");
        let text = format!("{} text {}", mark(self.at, line), texts.len() + 1);
        texts.push(text.clone());
        self.lines.insert((Day, line), text);
    }

    fn act(&mut self, act: Act) {
        assert!(self.possible(act), "{act:?} on {self:?}");
        match act {
            Cut(page, line) | DeleteInHolon(page, line) => {
                self.goes_off(page, line);
            }
            DeleteFile(page) => {
                self.goes_off(page, Head);
                self.no_file.insert(page);
                self.written.retain(|(on, _)| *on != page);
            }
            TypeAgain(line) => {
                self.new_text(line);
                self.typed_again.insert(line);
                // "Row 4 of PASTEDEDIT1987 holds for the typed line too,
                // because Holon cannot tell the two apart" (RETYPED1987): "the
                // text of the store stands, the edit is in a kept copy with a
                // notice".
                if let Some(of_holon) = self.cut_with.remove(&line) {
                    let typed = self.lines.insert((Day, line), of_holon);
                    self.kept.extend(typed);
                    self.retyped += 1;
                }
            }
            CreateInHolon => {
                self.new_text(Grand);
                self.made_in_holon.insert(self.lines[&(Day, Grand)].clone());
            }
            EditInFile(line) => self.new_text(line),
            EditInHolon(line) => {
                self.new_text(line);
                self.made_in_holon.insert(self.lines[&(Day, line)].clone());
                if !self.own_copies {
                    let without = [Overview, Third].map(|page| (page, line));
                    let without = without
                        .into_iter()
                        .filter(|at| !self.lines.contains_key(at));
                    self.edited_after_cut.extend(without);
                }
            }
            ChangeBothAndCut(page, line) => {
                self.new_text(line);
                self.made_in_holon.insert(self.lines[&(Day, line)].clone());
                self.new_text(line);
                let text = self.lines[&(Day, line)].clone();
                self.lines.insert((page, line), text);
                self.moved_in.remove(&(page, line));
                self.act(Cut(Day, line));
            }
            MoveInHolon => {
                for line in [Kid, Grand] {
                    if let Some(text) = self.lines.remove(&(Day, line)) {
                        self.lines.insert((Notes, line), text);
                    }
                }
            }
            WriteInHolon(page) => {
                self.written.insert((page, page));
            }
            EditOwnInHolon(page) => {
                self.own_edited.insert(page);
            }
            CopyWritten(from, to) => {
                self.written.insert((to, from));
            }
        }
    }
}

/// Far more than ten times the longest save measured on a loaded Mac.
const SAVED_WITHIN: Duration = Duration::from_secs(1);

/// In every text that `line` of case `at` has, and in no other headline.
fn mark(at: usize, line: Line) -> String {
    format!("{line:?} of {at}.")
}

fn written(at: usize, page: Page) -> String {
    format!("Written on {page:?} {at}.")
}

fn own(at: usize, page: Page) -> String {
    format!("Own line of {page:?} {at}.")
}

fn file_name(at: usize, page: Page) -> String {
    format!("{page:?}{at}.org")
}

fn line_id(at: usize, line: Line) -> String {
    format!("dl{at}-{line:?}")
}

fn headline(level: usize, text: &str, id: &str) -> String {
    let stars = "*".repeat(level);
    format!("{stars} {text}\n:PROPERTIES:\n:ID: {id}\n:END:\n")
}

fn first_lines(at: usize) -> String {
    let lines = LINES.map(|line| headline(line as usize + 1, &mark(at, line), &line_id(at, line)));
    lines.concat()
}

fn own_page(at: usize, page: Page) -> String {
    let id = format!("dl{at}-{page:?}");
    let own = headline(1, &own(at, page), &format!("{id}-own"));
    format!("#+TITLE: {page:?}{at}\n#+ID: {id}\n{own}")
}

fn level_and_title(line: &str) -> Option<(usize, &str)> {
    let title = line.trim_start_matches('*');
    let level = line.len() - title.len();
    (level > 0 && title.starts_with(' ')).then(|| (level, title.trim()))
}

fn outline(text: &str) -> Vec<(usize, String)> {
    let lines = text.lines().filter_map(level_and_title);
    lines
        .map(|(level, title)| (level, title.to_string()))
        .collect()
}

/// The text before the headline with `mark`, the headline with all below it,
/// and the text behind that.
fn around<'a>(text: &'a str, mark: &str) -> (&'a str, &'a str, &'a str) {
    let (mut offset, mut start, mut end) = (0, None, text.len());
    for line in text.split_inclusive('\n') {
        if let Some((level, title)) = level_and_title(line) {
            match start {
                None if title.contains(mark) => start = Some((offset, level)),
                Some((_, own)) if level <= own => {
                    end = offset;
                    break;
                }
                _ => {}
            }
        }
        offset += line.len();
    }
    let (start, _) = start.unwrap_or_else(|| panic!("no headline {mark:?} in\n{text}"));
    (&text[..start], &text[start..end], &text[end..])
}

fn ids(text: &str) -> Vec<&str> {
    let ids = text.lines().filter_map(|l| l.trim().strip_prefix(":ID:"));
    ids.map(str::trim).collect()
}

fn titles_with<'a>(text: &'a str, mark: &str) -> Vec<&'a str> {
    let titles = text.lines().filter_map(level_and_title);
    titles
        .map(|(_, t)| t)
        .filter(|t| t.contains(mark))
        .collect()
}

fn org_files(folder: &Path, found: &mut BTreeMap<PathBuf, String>) {
    for entry in std::fs::read_dir(folder).expect("the vault") {
        let path = entry.expect("an entry of the vault").path();
        let name = path.file_name().expect("a name").to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            org_files(&path, found);
        } else if name.ends_with(".org") {
            let text = std::fs::read_to_string(&path).expect("an org file");
            found.insert(path, text);
        }
    }
}

/// A copy that no notice names does not count.
fn in_told_copy(copies: &[crate::boot_suite::kept_copies::Copy], text: &str) -> bool {
    let has_it = |page: &str| titles_with(page, text).contains(&text);
    copies.iter().any(|copy| copy.told && has_it(&copy.text))
}

/// How Holon is between two acts of a case.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    Open,
    /// Holon quits, the person changes the files, Holon starts.
    Quit,
    /// The person changes the files, Holon crashes at once and starts.
    Crash,
}

struct Vault {
    rig: TestEnvironment,
    expected: Vec<Expected>,
    /// When the person began to copy the lines of a case.
    pasted: BTreeMap<usize, Instant>,
    /// After a delete in Holon.
    longest_rest: Duration,
    /// The files and the ids of the rows before the first case.
    seeded: (BTreeSet<PathBuf>, BTreeSet<String>),
}

impl Vault {
    async fn start(&self) {
        self.rig.start_app(true).await.expect("start_app");
        self.rig.settle().await;
    }

    async fn until_no_copy_waits(&self) {
        tokio::time::sleep(NO_COPY_WAITS).await;
        self.rig.settle().await;
    }

    fn path(&self, at: usize, page: Page) -> PathBuf {
        self.rig.org_root().join(file_name(at, page))
    }

    fn read(&self, at: usize, page: Page) -> String {
        let path = self.path(at, page);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    fn shows(&self, at: usize, page: Page, line: Line) -> bool {
        !titles_with(&self.read(at, page), &mark(at, line)).is_empty()
    }

    async fn save(&self, at: usize, page: Page, text: &str) {
        let saved = self.rig.write_org_file(&file_name(at, page), text).await;
        saved.expect("the editor saves");
    }

    /// The day page and the pages without a copy of a new case.
    async fn first_files(&mut self, at: usize, case: &Case) {
        assert_eq!(at, self.expected.len());
        let expected = Expected::new(at, &case.copies, case.waited);
        self.expected.push(expected);
        let day = own_page(at, Day) + first_lines(at).as_str();
        self.save(at, Day, &day).await;
        self.save(at, Notes, &own_page(at, Notes)).await;
        if case.copies.contains(&Overview) {
            self.save(at, Overview, &own_page(at, Overview)).await;
        }
    }

    /// What `act` takes off the pages; for a cut of a first line in a file, how
    /// the copies stood just before it.
    fn before_act(&mut self, at: usize, act: Act) -> Option<CutOfFirst> {
        let (page, line) = match act {
            Cut(page, line) | DeleteInHolon(page, line) => (page, line),
            DeleteFile(page) => (page, Head),
            _ => return None,
        };
        let text = self.path(at, page).exists().then(|| self.read(at, page))?;
        let gone = if matches!(act, DeleteFile(_)) {
            &text[..]
        } else {
            around(&text, &mark(at, line)).1
        };
        self.expected[at].release(&titles_with(gone, ""));
        if matches!(act, DeleteInHolon(..)) || !matches!(page, Day | Notes) {
            return None;
        }
        let before = self.expected[at].clone();
        Some(self.cut_of_first(at, before, page, line))
    }

    fn cut_of_first(&self, at: usize, before: Expected, page: Page, line: Line) -> CutOfFirst {
        let id = |page, line| ids(around(&self.read(at, page), &mark(at, line)).1)[0].to_string();
        let copied = before.lines.keys().copied();
        let copied = copied.filter(|(p, l)| *p != page && *l >= line && before.has(page, *l));
        let waiting = copied.filter(|(p, l)| id(*p, *l) == id(page, *l));
        let first = LINES
            .into_iter()
            .filter(|l| *l >= line && before.has(page, *l));
        let text = self.read(at, page);
        let shows = |l| titles_with(&text, &mark(at, l)) == [before.lines[&(page, l)].as_str()];
        let first = first.filter(|l| id(page, *l) == line_id(at, *l) && shows(*l));
        let first = first.collect();
        CutOfFirst {
            waiting: waiting.collect(),
            first,
            before,
            page,
            line,
        }
    }

    /// Holon has read the cut. `true`: it had to keep an edit.
    fn after_cut(&mut self, at: usize, cut: &CutOfFirst) -> bool {
        let since = self.pasted[&at].elapsed();
        let strict = self.expected[at].after_cut(cut, since < COPY_WAITS);
        let waiting = cut.waiting.len();
        println!(
            "DELETED case {at}: cut read {since:?} after the copy, {waiting} waiting, strict {strict}"
        );
        strict
    }

    async fn paste(&mut self, at: usize, case: &Case) {
        self.pasted.insert(at, Instant::now());
        for page in &case.copies {
            let text = own_page(at, *page) + first_lines(at).as_str();
            self.save(at, *page, &text).await;
            self.rig.settle().await;
        }
    }

    async fn act_on_file(&self, at: usize, act: Act) {
        match act {
            Cut(page, line) => {
                let text = self.read(at, page);
                let (before, _, behind) = around(&text, &mark(at, line));
                self.save(at, page, &[before, behind].concat()).await;
            }
            DeleteFile(page) => {
                let gone = self.rig.org_fs.remove_file(&self.path(at, page));
                gone.expect("the person deletes the file");
            }
            TypeAgain(line) => {
                let above = if line == Kid { Head } else { Kid };
                let page = self.read(at, Day);
                let (before, section, behind) = around(&page, &mark(at, above));
                let expected = &self.expected[at];
                let since = self.pasted[&at].elapsed();
                let in_time = expected.retyped == 0 || since < OLD_TEXT_LIVES;
                assert!(in_time, "case {at} is too slow for its wish: {since:?}");
                let text = expected.texts[&line].last().expect("a text");
                let typed = headline(line as usize + 1, text, &line_id(at, line));
                self.save(at, Day, &[before, section, &typed, behind].concat())
                    .await;
            }
            EditInFile(line) => {
                let page = self.read(at, Day);
                let old = titles_with(&page, &mark(at, line))[0];
                let new = &self.expected[at].lines[&(Day, line)];
                let changed = page.replacen(&format!("{old}\n"), &format!("{new}\n"), 1);
                self.save(at, Day, &changed).await;
            }
            CopyWritten(from, to) => {
                let text = self.read(at, from);
                let line = around(&text, &written(at, from)).1.trim_start_matches('*');
                let copied = [self.read(at, to).as_str(), "*", line].concat();
                self.save(at, to, &copied).await;
            }
            _ => unreachable!("{act:?} is in Holon"),
        }
    }

    /// The id that `mark` has in the file of `page`. An id that also stands
    /// in another file is the id of the first line, until no copy waits.
    async fn id_in(&self, at: usize, page: Page, mark: &str, is_first: bool) -> String {
        let id = |text: &str| ids(around(text, mark).1)[0].to_string();
        let own = id(&self.read(at, page));
        let holders = self
            .texts_of(at)
            .into_iter()
            .filter(|text| ids(text).contains(&&*own));
        if is_first || holders.count() == 1 {
            return own;
        }
        self.until_no_copy_waits().await;
        id(&self.read(at, page))
    }

    async fn operation(&self, at: usize, act: Act) -> (&'static str, HashMap<String, Value>) {
        let expected = &self.expected[at];
        let first = |line| !expected.typed_again.contains(&line);
        let text = |line| expected.lines[&(Day, line)].clone();
        let (op, params) = match act {
            DeleteInHolon(page, line) => {
                let first = page == Day && first(line);
                let id = self.id_in(at, page, &mark(at, line), first).await;
                ("delete_subtree", vec![("id", id)])
            }
            EditInHolon(line) => {
                let id = self.id_in(at, Day, &mark(at, line), first(line)).await;
                let field = ("field", "content".to_string());
                ("set_field", vec![("id", id), field, ("value", text(line))])
            }
            MoveInHolon => {
                let id = self.id_in(at, Day, &mark(at, Kid), first(Kid)).await;
                let to = self.id_in(at, Notes, &own(at, Notes), true).await;
                ("move_block", vec![("id", id), ("parent_id", to)])
            }
            CreateInHolon => {
                let below = self.id_in(at, Day, &mark(at, Kid), first(Kid)).await;
                let nth = expected.texts[&Grand].len();
                let id = ("id", format!("dl{at}-Grand-{nth}"));
                let content = ("content", text(Grand));
                ("create", vec![id, ("parent_id", below), content])
            }
            WriteInHolon(page) => {
                let below = self.id_in(at, page, &own(at, page), true).await;
                let id = ("id", format!("dl{at}-{page:?}-written"));
                let content = ("content", written(at, page));
                ("create", vec![id, ("parent_id", below), content])
            }
            EditOwnInHolon(page) => {
                let id = self.id_in(at, page, &own(at, page), true).await;
                let field = ("field", "content".to_string());
                let value = ("value", expected.own_text(page));
                ("set_field", vec![("id", id), field, value])
            }
            _ => unreachable!("{act:?} is in a file"),
        };
        let params = params.into_iter().map(|(key, value)| {
            let value = match key {
                "id" | "parent_id" => format!("block:{value}"),
                _ => value,
            };
            (key.to_string(), Value::String(value))
        });
        (op, params.collect())
    }

    async fn execute(&self, op: &str, params: HashMap<String, Value>) {
        let done = self.rig.execute_operation("block", op, params).await;
        done.unwrap_or_else(|e| panic!("{op}: {e:#}"));
    }

    /// The screen offers a person only `delete_subtree`. An agent can also send
    /// a plain `delete`, which Holon with Loro refuses for a line with lines
    /// below it.
    async fn delete(&mut self, at: usize, page: Page, line: Line, params: HashMap<String, Value>) {
        let rows = self.rows().await;
        let text = self.read(at, page);
        for below in LINES.into_iter().filter(|below| *below > line) {
            for title in titles_with(&text, &mark(at, below)) {
                if !rows.iter().any(|(_, content)| content == title) {
                    println!("DELETED case {at}: {title:?} was not shown yet");
                    (self.expected[at].not_shown).insert((page, below), title.to_string());
                }
            }
        }
        if at != PLAIN_DELETE {
            return self.execute("delete_subtree", params).await;
        }
        let with_below = ids(around(&self.read(at, page), &mark(at, line)).1).len() > 1;
        let id = params["id"].clone();
        let done = (self.rig).execute_operation("block", "delete", params.clone());
        match done.await {
            Ok(()) => {
                println!("DELETED {id:?} without a refusal, lines below it: {with_below}");
                let loro = self.rig.loro_enabled();
                assert!(!(loro && with_below), "{id:?} went with the lines below it");
            }
            Err(e) => {
                let why = format!("{e:#}");
                let refused = with_below && why.contains("refusing to cascade");
                assert!(refused, "delete {id:?}: {why}");
                println!("DELETED {id:?} was refused as expected");
                self.execute("delete_subtree", params).await;
            }
        }
    }

    /// Where the lines of a case are and what the person is told.
    async fn facts(&self, at: usize) -> String {
        let marks = LINES.map(|line| mark(at, line));
        let mine = |text: &str| marks.iter().any(|mark| text.contains(mark));
        let mut facts = Vec::new();
        for (id, content) in self.rows().await {
            if mine(&content) {
                facts.push(format!("row {id}: {content}"));
            }
        }
        for copy in copies(&self.rig) {
            if at == NO_CASE || mine(&copy.text) {
                facts.push(format!("kept, told {}: {}", copy.told, copy.name));
                facts.push(copy.text);
            }
        }
        for notice in file_sync_notices(&self.rig) {
            let of_case = |page: &Page| names_page(&notice, &format!("{page:?}{at}"));
            if at == NO_CASE || PAGES.iter().any(of_case) {
                let detail = &notice.detail;
                facts.push(format!("notice: {} {:?}", detail.headline, detail.body));
            }
        }
        if at != NO_CASE {
            facts.extend(self.texts_of(at));
        }
        facts.join("\n")
    }

    /// `true`: the cut had to keep both texts.
    async fn change_both_and_cut(&mut self, at: usize, page: Page, line: Line) -> bool {
        let expected = &self.expected[at];
        let [.., in_holon, in_file] = &expected.texts[&line][..] else {
            unreachable!("the act made two texts")
        };
        let (in_holon, in_file) = (in_holon.clone(), in_file.clone());
        let mark = mark(at, line);
        let first = !expected.typed_again.contains(&line);
        let id = self.id_in(at, Day, &mark, first).await;
        let params = [
            ("id", format!("block:{id}")),
            ("field", "content".to_string()),
            ("value", in_holon.clone()),
        ];
        let params = params.map(|(key, value)| (key.to_string(), Value::String(value)));
        self.execute("set_field", params.into()).await;
        self.rig.settle().await;
        let text = self.read(at, page);
        let old = titles_with(&text, &mark)[0];
        self.expected[at].release(&[old]);
        let changed = text.replacen(&format!("{old}\n"), &format!("{in_file}\n"), 1);
        self.save(at, page, &changed).await;
        self.rig.settle().await;
        let day = self.read(at, Day);
        let mut before = self.expected[at].clone();
        before.lines.insert((Day, line), in_holon);
        for below in LINES.into_iter().filter(|below| *below > line) {
            if let [title] = titles_with(&day, &self::mark(at, below))[..] {
                before.lines.insert((Day, below), title.to_string());
            }
        }
        let cut = self.cut_of_first(at, before, Day, line);
        self.act_on_file(at, Cut(Day, line)).await;
        self.rig.settle().await;
        let strict = self.after_cut(at, &cut);
        if strict {
            self.text_of_holon_stands(at, page, &cut, &day).await;
        }
        strict
    }

    /// Holon's store says to which copy the first line moved.
    async fn text_of_holon_stands(
        &mut self,
        at: usize,
        changed: Page,
        cut: &CutOfFirst,
        day: &str,
    ) {
        let rows = self.rig.query_sql("SELECT id, parent_id FROM block_raw");
        let rows = rows.await.expect("the rows");
        let text = |value: &Value| value.as_string().map(|text| text.to_string());
        let above: HashMap<String, Option<String>> = (rows.iter())
            .map(|row| (text(&row["id"]).expect("an id"), text(&row["parent_id"])))
            .collect();
        for line in LINES.into_iter().filter(|line| *line >= cut.line) {
            let waited = cut.waiting.iter().any(|(_, copied)| *copied == line);
            if !waited || !(cut.before.made_in_holon).contains(&cut.before.lines[&(Day, line)]) {
                continue;
            }
            let first = format!("block:{}", ids(around(day, &mark(at, line)).1)[0]);
            // The wait ended meanwhile: the first line went.
            if !above.contains_key(&first) {
                continue;
            }
            let mut chain = vec![first];
            while let Some(Some(up)) = above.get(&chain[chain.len() - 1]) {
                // This row is its own parent.
                if up == "sentinel:no_parent" {
                    break;
                }
                chain.push(up.clone());
                assert!(chain.len() <= above.len(), "a circle: {chain:?}");
            }
            let mut pages = chain.into_iter().filter_map(|id| {
                PAGES
                    .into_iter()
                    .find(|page| id == format!("block:dl{at}-{page:?}"))
            });
            let home = pages
                .next_back()
                .expect("a line stands on a page of its case");
            // A copy that lacked the line can get it back: `edited_after_cut`.
            if !cut.waiting.contains(&(home, line)) {
                continue;
            }
            println!("DELETED case {at}: {line:?} moved to {home:?}");
            self.expected[at].moved_to(home, line, changed, cut);
        }
    }

    /// `true`: a copy still has the id of the line that the person deleted in
    /// Holon.
    async fn act_in_holon(&mut self, at: usize, act: Act) -> bool {
        if let ChangeBothAndCut(page, line) = act {
            return self.change_both_and_cut(at, page, line).await;
        }
        let (op, params) = self.operation(at, act).await;
        let block = params["id"].as_string().expect("an id").to_string();
        if let DeleteInHolon(page, line) = act {
            self.delete(at, page, line, params).await;
        } else {
            self.execute(op, params).await;
        }
        let acted = Instant::now();
        self.rig.settle().await;
        if !matches!(act, DeleteInHolon(..)) {
            return false;
        }
        self.longest_rest = self.longest_rest.max(acted.elapsed());
        let id = block.strip_prefix("block:").expect("a block");
        let has_it = |page: &Page| {
            let path = self.path(at, *page);
            path.exists() && ids(&self.read(at, *page)).contains(&id)
        };
        let on: Vec<Page> = PAGES.into_iter().filter(has_it).collect();
        println!("DELETED case {at} {act:?}: {id} still stands on {on:?}");
        !on.is_empty()
    }

    fn texts_of(&self, at: usize) -> Vec<String> {
        let there = PAGES.map(|page| self.path(at, page));
        let there = there.iter().filter(|path| path.exists());
        there
            .map(|path| std::fs::read_to_string(path).expect("a page"))
            .collect()
    }

    /// The saved document, `None` without Loro.
    async fn snapshot(&self) -> Option<PathBuf> {
        let store = self.rig.loro_doc_store()?;
        let folder = store.read().await.storage_dir().to_path_buf();
        Some(folder.join("holon_tree.loro"))
    }

    /// How long the delete of `id` took until it was in the saved document.
    async fn until_saved(&self, id: &str) -> Duration {
        let Some(store) = self.rig.loro_doc_store() else {
            return Duration::ZERO;
        };
        let start = Instant::now();
        loop {
            let store = store.read().await;
            let saved = store.read_persisted(holon_loro::DocScope::Global).await;
            let (doc, _) = saved.expect("the saved document");
            let mut there = holon_loro::loro_backend::build_tid_index(&doc).into_values();
            let (saved, took) = (!there.any(|block| block == id), start.elapsed());
            assert!(
                took < SAVED_WITHIN,
                "the delete of {id} is not saved after {SAVED_WITHIN:?}"
            );
            if saved {
                return took;
            }
            drop(store);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Id and text of each row.
    async fn rows(&self) -> Vec<(String, String)> {
        let rows = self
            .rig
            .query_sql("SELECT id, content FROM block_raw")
            .await;
        let rows = rows.expect("the rows");
        let rows = rows.iter().map(|row| {
            let text = |key: &str| {
                let value = row.get(key).and_then(|v| v.as_string());
                value.expect("a text column").to_string()
            };
            (text("id"), text("content"))
        });
        rows.collect()
    }

    /// The files, pages and lines of the vault that no act made.
    fn unknown(&self, files: &BTreeMap<PathBuf, String>, rows: &[String]) -> Vec<String> {
        let mut wrong = Vec::new();
        let mut paths = BTreeSet::new();
        let mut texts = BTreeSet::new();
        for expected in &self.expected {
            let at = expected.at;
            for page in PAGES {
                if !expected.no_file.contains(&page) {
                    paths.insert(self.path(at, page));
                    texts.insert(expected.own_text(page));
                }
            }
            texts.extend(expected.written.iter().map(|(_, made)| written(at, *made)));
            texts.extend(expected.texts.values().flatten().cloned());
        }
        for path in files.keys() {
            if !paths.contains(path) && !self.seeded.0.contains(path) {
                wrong.push(format!("nobody made the file {}", path.display()));
            }
        }
        // The rows of the pages themselves have no text of an act.
        let pages: Vec<&String> = rows.iter().filter(|row| !texts.contains(*row)).collect();
        if pages.len() != paths.len() {
            let (there, wanted) = (pages.len(), paths.len());
            wrong.push(format!("{there} rows of pages, not {wanted}: {pages:?}"));
        }
        wrong
    }

    fn take_stayed_lines(&mut self) {
        for at in 0..self.expected.len() {
            for ((page, line), title) in std::mem::take(&mut self.expected[at].not_shown) {
                if titles_with(&self.read(at, page), &mark(at, line)) == [title.as_str()] {
                    println!("DELETED case {at}: {title:?} stayed");
                    self.expected[at].lines.insert((page, line), title);
                    self.expected[at].stayed = true;
                }
            }
        }
    }

    fn take_told_put_backs(&mut self) {
        let notices = file_sync_notices(&self.rig);
        for at in 0..self.expected.len() {
            for (page, line) in self.expected[at].edited_after_cut.clone() {
                let expected = &self.expected[at];
                if !self.path(at, page).exists() || expected.has(Day, line) {
                    continue;
                }
                let told = notices.iter().any(|notice| {
                    notice.kind == FileSyncKind::PutBack
                        && names_page(notice, &format!("{page:?}{at}"))
                });
                let last = expected.texts[&line].last().expect("a text").clone();
                let text = self.read(at, page);
                if told && titles_with(&text, &mark(at, line)) == [last.as_str()] {
                    self.expected[at].lines.insert((page, line), last);
                }
            }
        }
    }

    /// What is not as the person expects it, for each case or for [`NO_CASE`].
    async fn wrong(&mut self, no_copy_waits: bool) -> Vec<(usize, String)> {
        self.take_stayed_lines();
        self.take_told_put_backs();
        let mut files = BTreeMap::new();
        org_files(self.rig.org_root(), &mut files);
        let mut rows = self.rows().await;
        rows.retain(|(id, _)| !self.seeded.1.contains(id));
        let rows: Vec<String> = rows.into_iter().map(|(_, content)| content).collect();
        let mut wrong = Vec::new();
        let kept = copies(&self.rig);
        for expected in &self.expected {
            let at = expected.at;
            let texts = self.texts_of(at);
            for owed in &expected.owed {
                let shows = |text: &str| titles_with(text, owed).contains(&&**owed);
                if !in_told_copy(&kept, owed) && !texts.iter().any(|text| shows(text)) {
                    let copies = kept.iter().filter(|copy| shows(&copy.text));
                    let untold: Vec<&String> = copies.map(|copy| &copy.name).collect();
                    let what = format!(
                        "UNTOLD LOSS: {owed:?} is on no page and in no told copy \
                         (copies without a notice: {untold:?}, in a row of the store: {}):\n{}",
                        rows.iter().any(|row| row.contains(owed.as_str())),
                        texts.join("\n--\n")
                    );
                    wrong.push((at, what));
                }
            }
            for typed in &expected.kept {
                if !in_told_copy(&kept, typed) {
                    wrong.push((at, format!("{typed:?} is in no told copy")));
                }
            }
            let all_ids: Vec<&str> = texts.iter().flat_map(|text| ids(text)).collect();
            let one_id_each = all_ids.iter().collect::<BTreeSet<_>>().len() == all_ids.len();
            if no_copy_waits && !one_id_each {
                wrong.push((at, format!("an id stands twice: {all_ids:?}")));
            }
            for page in PAGES {
                let Some(text) = files.get(&self.path(at, page)) else {
                    if !expected.no_file.contains(&page) {
                        wrong.push((at, format!("{page:?} has no file")));
                    }
                    continue;
                };
                if expected.no_file.contains(&page) {
                    wrong.push((at, format!("{page:?} has a file again:\n{text}")));
                }
                for line in LINES {
                    let there = titles_with(text, &mark(at, line));
                    if !expected.is_right(page, line, &there) {
                        let wanted = expected.lines.get(&(page, line));
                        let what = format!("{page:?} has {there:?}, not {wanted:?}:\n{text}");
                        wrong.push((at, what));
                    }
                }
                let on_page = expected.lines.keys().filter(|(p, _)| *p == page);
                let new = expected.written.iter().filter(|(on, _)| *on == page);
                let made = 1 + on_page.count() + new.count();
                let there = titles_with(text, "").len();
                if there != made {
                    let what = format!("{page:?} has {there} headlines, not {made}:\n{text}");
                    wrong.push((at, what));
                }
                let there = titles_with(text, &own(at, page));
                if there != [expected.own_text(page)] {
                    wrong.push((at, format!("{page:?} has {there:?} as its own line")));
                }
                for made in PAGES {
                    let there = titles_with(text, &written(at, made)).len();
                    if there != usize::from(expected.written.contains(&(page, made))) {
                        let what = format!("{page:?} has the new line of {made:?} {there} times");
                        wrong.push((at, what));
                    }
                }
            }
            for made in PAGES {
                let wanted = expected.written.iter().filter(|(_, m)| *m == made);
                let wanted = wanted.count();
                let new = written(at, made);
                let in_rows = rows.iter().filter(|row| **row == new).count();
                let least = if one_id_each { wanted } else { wanted.min(1) };
                if !(least..=wanted).contains(&in_rows) {
                    let what = format!("the new line of {made:?} has {in_rows} rows, not {wanted}");
                    wrong.push((at, what));
                }
            }
            for line in LINES {
                let mark = mark(at, line);
                let wanted = expected.lines.keys().filter(|(_, l)| *l == line).count();
                let in_files: usize = files.values().map(|t| titles_with(t, &mark).len()).sum();
                if in_files != wanted {
                    wrong.push((
                        at,
                        format!("{line:?} is {in_files} times in files, not {wanted}"),
                    ));
                }
                let in_rows = rows.iter().filter(|row| row.contains(&mark)).count();
                let least = if one_id_each { wanted } else { wanted.min(1) };
                if !(least..=wanted).contains(&in_rows) {
                    wrong.push((at, format!("{line:?} has {in_rows} rows, not {wanted}")));
                }
            }
        }
        let unknown = self.unknown(&files, &rows).into_iter();
        wrong.extend(unknown.map(|what| (NO_CASE, what)));
        wrong
    }
}

/// The case that sends a plain `delete` for a line with a line below it.
const PLAIN_DELETE: usize = 26;

/// Each way in which the last copy of a line goes, and each kind of text that
/// the person writes after a delete.
fn fixed() -> Vec<(Vec<Page>, Vec<Act>)> {
    let (one, two) = (vec![Overview], vec![Overview, Third]);
    let cut = Cut(Day, Kid);
    let last = Cut(Overview, Kid);
    let again = TypeAgain(Kid);
    vec![
        (one.clone(), vec![last, cut]),
        (one.clone(), vec![cut, last]),
        (one.clone(), vec![cut, Cut(Overview, Head)]),
        (one.clone(), vec![cut, DeleteFile(Overview)]),
        (one.clone(), vec![cut, DeleteInHolon(Overview, Kid)]),
        (two.clone(), vec![cut, Cut(Third, Head), last]),
        (two.clone(), vec![cut, DeleteFile(Third), last]),
        (one.clone(), vec![Cut(Overview, Grand), cut, last]),
        (one.clone(), vec![Cut(Overview, Head)]),
        (one.clone(), vec![cut, Cut(Day, Head)]),
        (one.clone(), vec![DeleteInHolon(Day, Kid), Cut(Day, Head)]),
        (one.clone(), vec![last, Cut(Day, Head)]),
        (
            one.clone(),
            vec![DeleteInHolon(Day, Head), DeleteInHolon(Overview, Head)],
        ),
        (one.clone(), vec![cut, again, last]),
        (one.clone(), vec![cut, again, EditInHolon(Kid), last]),
        (one.clone(), vec![cut, again, TypeAgain(Grand), last]),
        (one.clone(), vec![cut, again, CreateInHolon, last]),
        (
            one.clone(),
            vec![cut, again, TypeAgain(Grand), EditInHolon(Grand), last],
        ),
        (one.clone(), vec![cut, again, MoveInHolon, last]),
        (
            two.clone(),
            vec![
                EditInHolon(Head),
                WriteInHolon(Overview),
                WriteInHolon(Third),
            ],
        ),
        (
            two,
            vec![
                WriteInHolon(Overview),
                CopyWritten(Overview, Third),
                DeleteFile(Overview),
            ],
        ),
        (
            one.clone(),
            vec![DeleteInHolon(Day, Kid), DeleteInHolon(Overview, Kid)],
        ),
        (one.clone(), vec![EditOwnInHolon(Overview), cut, last]),
        (one.clone(), vec![ChangeBothAndCut(Overview, Head)]),
        (one.clone(), vec![ChangeBothAndCut(Overview, Kid)]),
        (one.clone(), vec![EditInHolon(Head), Cut(Day, Head)]),
        (one.clone(), vec![last, EditInHolon(Kid), Cut(Day, Head)]),
        (one, vec![DeleteFile(Day)]),
    ]
}

/// Edits that a cut soon after the copy must keep. Each case runs alone, so
/// that its cut is within the 30 s. The first one must be.
fn quick() -> Vec<Case> {
    let one = vec![Overview];
    let two = vec![Overview, Third];
    let cut_head = Cut(Day, Head);
    let fixed = [
        (one.clone(), vec![EditInHolon(Head), cut_head]),
        (one.clone(), vec![EditInHolon(Kid), Cut(Day, Kid)]),
        (
            one.clone(),
            vec![Cut(Overview, Kid), EditInHolon(Kid), cut_head],
        ),
        (one.clone(), vec![EditInHolon(Head), DeleteFile(Day)]),
        (one.clone(), vec![ChangeBothAndCut(Overview, Head)]),
        (one.clone(), vec![ChangeBothAndCut(Overview, Kid)]),
        (
            one,
            vec![
                EditInHolon(Grand),
                ChangeBothAndCut(Overview, Kid),
                DeleteInHolon(Overview, Kid),
            ],
        ),
        (two.clone(), vec![EditInHolon(Head), cut_head]),
        (
            two,
            vec![
                ChangeBothAndCut(Overview, Kid),
                DeleteInHolon(Day, Head),
                DeleteFile(Overview),
                DeleteInHolon(Third, Head),
            ],
        ),
    ];
    let fixed = fixed.into_iter().map(|(copies, acts)| Case {
        copies,
        waited: false,
        rest_before: None,
        acts,
    });
    // The new `Kid` has its own id at the delete. The new `Grand` below it
    // still waits, or has its own id too.
    let below = [TYPED_LINE_WAITS, TYPED_LINE_RESTS].map(|act| Case {
        copies: vec![Overview],
        waited: false,
        rest_before: Some(act),
        acts: vec![
            MoveInHolon,
            TypeAgain(Kid),
            TypeAgain(Grand),
            DeleteInHolon(Day, Kid),
        ],
    });
    // No copy waits any more at the cut.
    let typed_after_cut = Case {
        copies: vec![Overview, Third],
        waited: false,
        rest_before: Some(1),
        acts: vec![
            WriteInHolon(Overview),
            ChangeBothAndCut(Overview, Kid),
            TypeAgain(Kid),
            Cut(Third, Head),
        ],
    };
    // The line never went, so the text of the person stands.
    let changed_in_one_save = Case {
        copies: vec![Overview],
        waited: false,
        rest_before: None,
        acts: vec![EditInHolon(Kid), EditInFile(Kid)],
    };
    let edits = subsequence(LINES.to_vec(), 1..=3);
    let copies = subsequence(vec![Overview, Third], 1..=2);
    let drawn = (copies, edits, 0..LINES.len()).prop_map(|(copies, edits, cut)| {
        let mut acts: Vec<Act> = edits.into_iter().map(EditInHolon).collect();
        acts.push(Cut(Day, LINES[cut]));
        Case {
            copies,
            waited: false,
            rest_before: None,
            acts,
        }
    });
    let mut runner = TestRunner::default();
    let draw = || drawn.new_tree(&mut runner).expect("a case").current();
    fixed
        .chain(below)
        .chain([typed_after_cut, changed_in_one_save])
        .chain(std::iter::repeat_with(draw).take(DRAWN_QUICK))
        .collect()
}

/// In half of the cases the last acts delete `Kid` out of each page.
fn drawn() -> impl Strategy<Value = Case> {
    let copies = subsequence(vec![Overview, Third], 1..=2);
    let picks = prop::collection::vec(any::<Index>(), 1..=4);
    let ends = prop::collection::vec(any::<Index>(), PAGES.len());
    (copies, any::<bool>(), picks, any::<bool>(), ends).prop_map(
        |(copies, waited, picks, all_go, ends)| {
            let mut expected = Expected::new(0, &copies, waited);
            let mut acts = Vec::new();
            let mut pick = |index: &Index, wanted: &dyn Fn(&Expected, Act) -> bool| {
                let mut can = Act::all();
                can.retain(|act| expected.possible(*act) && wanted(&expected, *act));
                if !can.is_empty() {
                    let act = *index.get(&can);
                    expected.act(act);
                    acts.push(act);
                }
            };
            for index in &picks {
                pick(index, &|_, _| true);
            }
            if all_go {
                for index in &ends {
                    pick(index, &|now, act| match act {
                        Cut(page, line) | DeleteInHolon(page, line) => {
                            line <= Kid && now.has(page, Kid)
                        }
                        DeleteFile(page) => now.has(page, Kid),
                        _ => false,
                    });
                }
            }
            Case {
                copies,
                waited,
                rest_before: None,
                acts,
            }
        },
    )
}

fn cases(loro: bool) -> Vec<Case> {
    let fixed = fixed().into_iter().enumerate();
    let mut cases: Vec<Case> = fixed
        .map(|(at, (copies, acts))| Case {
            copies,
            waited: (at % 2 == 0) == loro,
            rest_before: None,
            acts,
        })
        .collect();
    let mut runner = TestRunner::default();
    let draw = || drawn().new_tree(&mut runner).expect("a case").current();
    cases.extend(std::iter::repeat_with(draw).take(DRAWN));
    cases
}

#[derive(Default)]
struct Tally {
    red: BTreeMap<usize, String>,
    /// Deletes in Holon that left a copy.
    lives_on: usize,
    /// Cases with a cut that had to keep an edit.
    strict: BTreeSet<usize>,
    /// Deletes that were on the disk after the kill. `kill_app` lets a save
    /// that has begun end, so a cut in the middle of a save is not here.
    saved: usize,
    not_saved: usize,
    /// Cases with a delete that was not on the disk yet and that came back:
    /// all of it stands again, and the later acts do not run.
    undone: BTreeSet<usize>,
}

/// The blocks of the document on the disk.
fn saved_blocks(snapshot: &Path) -> BTreeSet<String> {
    let (doc, _) = holon_loro::update_log::read_persisted(snapshot).expect("the saved document");
    let index = holon_loro::loro_backend::build_tid_index(&doc);
    index.into_values().collect()
}

impl Tally {
    async fn note(&mut self, vault: &Vault, when: &str, wrong: Vec<(usize, String)>) {
        println!("DELETED {when}: {} wrong", wrong.len());
        let known: BTreeSet<usize> = self.red.keys().copied().collect();
        for (at, what) in wrong.into_iter().filter(|(at, _)| !known.contains(at)) {
            println!("DELETED red, case {at}, {when}: {what}");
            if let Entry::Vacant(entry) = self.red.entry(at) {
                println!("DELETED facts, case {at}:\n{}", vault.facts(at).await);
                entry.insert(format!("{when}: {what}"));
            }
        }
    }
}

/// The acts of the cases `run`: the first act of each one, then the second.
async fn rounds(vault: &mut Vault, cases: &[Case], run: Range<usize>, way: Way, tally: &mut Tally) {
    let rounds = cases[run.clone()].iter().map(|case| case.acts.len()).max();
    for round in 0..rounds.expect("cases") {
        if (run.clone()).any(|at| cases[at].rest_before == Some(round)) {
            vault.until_no_copy_waits().await;
        }
        let acts: Vec<(usize, Act)> = (run.clone())
            .filter(|at| !tally.red.contains_key(at) && !tally.undone.contains(at))
            .filter(|at| !vault.expected[*at].stayed)
            .filter_map(|at| Some((at, *cases[at].acts.get(round)?)))
            .collect();
        let pasted_now = |at: usize| round == 0 && !cases[at].waited;
        if way != Way::Open {
            for (at, _) in acts.iter().filter(|(at, _)| pasted_now(*at)) {
                vault.paste(*at, &cases[*at]).await;
            }
        }
        if way == Way::Quit {
            vault.rig.stop_app().await.expect("stop_app");
        }
        let (in_holon, on_files): (Vec<_>, Vec<_>) =
            acts.into_iter().partition(|(_, act)| act.in_holon());
        let mut cuts = Vec::new();
        for (at, act) in on_files {
            if way == Way::Open && pasted_now(at) {
                vault.paste(at, &cases[at]).await;
            }
            let cut = vault.before_act(at, act);
            vault.expected[at].act(act);
            vault.act_on_file(at, act).await;
            cuts.extend(cut.map(|cut| (at, cut)));
            if way == Way::Open {
                vault.rig.settle().await;
                for (at, cut) in cuts.drain(..) {
                    if vault.after_cut(at, &cut) {
                        tally.strict.insert(at);
                    }
                }
            }
        }
        if way == Way::Crash {
            vault.rig.kill_app().await.expect("kill_app");
        }
        if way != Way::Open {
            vault.start().await;
        }
        for (at, cut) in cuts {
            if vault.after_cut(at, &cut) {
                tally.strict.insert(at);
            }
        }
        let when = format!("after act {}", round + 1);
        let mut killed = Vec::new();
        for (at, act) in in_holon {
            if way == Way::Open && pasted_now(at) {
                vault.paste(at, &cases[at]).await;
            }
            let before = vault.expected[at].clone();
            vault.before_act(at, act);
            vault.expected[at].act(act);
            if let (Way::Crash, DeleteInHolon(page, line)) = (way, act) {
                let params = vault.operation(at, act).await.1;
                killed.push((at, page, line, params, before));
                continue;
            }
            let yes = vault.act_in_holon(at, act).await;
            if matches!(act, ChangeBothAndCut(..)) {
                if yes {
                    tally.strict.insert(at);
                }
            } else {
                tally.lives_on += usize::from(yes);
            }
        }
        let mut broken = Vec::new();
        if !killed.is_empty() {
            let snapshot = vault.snapshot().await;
            let mut deleted = Vec::new();
            for (at, page, line, params, before) in killed {
                let id = params["id"].as_string().expect("an id").to_string();
                let page_before = outline(&vault.read(at, page));
                vault.delete(at, page, line, params).await;
                deleted.push((at, page, line, id, before, page_before));
            }
            vault.rig.kill_app().await.expect("kill_app");
            let on_disk = snapshot.as_deref().map(saved_blocks);
            let in_file: Vec<bool> = (deleted.iter())
                .map(|(at, page, line, ..)| vault.shows(*at, *page, *line))
                .collect();
            vault.start().await;
            for ((at, page, line, id, before, page_before), in_file) in
                deleted.into_iter().zip(in_file)
            {
                let saved = on_disk.as_ref().is_none_or(|blocks| !blocks.contains(&id));
                let back = vault.shows(at, page, line);
                println!(
                    "DELETED case {at}, act {}: {id} saved before the kill: {saved}, in the file at the kill: {in_file}, came back: {back}",
                    round + 1
                );
                if saved {
                    tally.saved += 1;
                    continue;
                }
                tally.not_saved += 1;
                if back {
                    vault.expected[at] = before;
                    tally.undone.insert(at);
                    let now = outline(&vault.read(at, page));
                    if now != page_before {
                        let what = format!("{page:?} came back as {now:?}, not {page_before:?}");
                        broken.push((at, what));
                    }
                }
            }
        }
        let mut wrong = vault.wrong(false).await;
        wrong.extend(broken);
        tally.note(vault, &when, wrong).await;
    }
}

async fn a_deleted_line_stays_away(rt: Arc<tokio::runtime::Runtime>, loro: bool, way: Way) {
    let mut cases = quick();
    let quick = cases.len();
    cases.extend(self::cases(loro));
    assert!(matches!(
        cases[PLAIN_DELETE].acts[0],
        DeleteInHolon(Day, Kid)
    ));
    for (at, case) in cases.iter().enumerate() {
        println!("DELETED case {at} = {case:?}");
    }
    let rig = TestEnvironment::new(rt).expect("TestEnvironment::new");
    rig.set_enable_loro(loro);
    let mut vault = Vault {
        rig,
        expected: Vec::new(),
        pasted: BTreeMap::new(),
        longest_rest: Duration::ZERO,
        seeded: Default::default(),
    };
    let mut tally = Tally::default();
    vault.start().await;
    let mut seeded = BTreeMap::new();
    org_files(vault.rig.org_root(), &mut seeded);
    let rows = vault.rows().await.into_iter().map(|(id, _)| id);
    vault.seeded = (seeded.into_keys().collect(), rows.collect());
    for at in 0..quick {
        vault.first_files(at, &cases[at]).await;
        vault.rig.settle().await;
        rounds(&mut vault, &cases, at..at + 1, way, &mut tally).await;
    }
    for (at, case) in cases.iter().enumerate().skip(quick) {
        vault.first_files(at, case).await;
    }
    vault.rig.settle().await;
    for at in (quick..cases.len()).filter(|at| cases[*at].waited) {
        vault.paste(at, &cases[at]).await;
    }
    vault.until_no_copy_waits().await;
    rounds(&mut vault, &cases, quick..cases.len(), way, &mut tally).await;

    vault.until_no_copy_waits().await;
    let wrong = vault.wrong(true).await;
    tally.note(&vault, "at the end", wrong).await;
    let mut before = BTreeMap::new();
    org_files(vault.rig.org_root(), &mut before);
    vault.rig.stop_app().await.expect("stop_app");
    vault.start().await;
    vault.until_no_copy_waits().await;
    let wrong = vault.wrong(true).await;
    tally.note(&vault, "after a restart", wrong).await;
    let mut after = BTreeMap::new();
    org_files(vault.rig.org_root(), &mut after);
    vault.rig.stop_app().await.expect("stop_app");

    println!(
        "DELETED loro={loro} {way:?}: {} cases ran to the end, {} of them red",
        cases.len(),
        tally.red.len()
    );
    if way == Way::Crash {
        println!(
            "DELETED loro={loro}: {} deletes saved before the kill, {} not saved, of these came back in the cases {:?}",
            tally.saved, tally.not_saved, tally.undone
        );
    }
    let mut red: Vec<(usize, String)> = tally.red.into_iter().collect();
    red.sort_by_key(|(at, _)| cases.get(*at).map(|case| case.acts.len()));
    let red: Vec<String> = (red.into_iter())
        .map(|(at, what)| format!("{at} {:?}\n{what}", cases.get(at)))
        .collect();
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n\n"));
    assert_eq!(before, after, "the restart changed a file");
    let (lives_on, strict) = (tally.lives_on, tally.strict);
    println!(
        "DELETED loro={loro} {way:?}: {lives_on} deletes in Holon left a copy, longest time until rest {:?}",
        vault.longest_rest
    );
    let retyped: usize = vault.expected.iter().map(|expected| expected.retyped).sum();
    println!("DELETED loro={loro} {way:?}: RETYPED1987 came {retyped} times");
    println!("DELETED loro={loro} {way:?}: cuts within 30 s kept an edit in the cases {strict:?}");
    assert!(
        strict.contains(&0),
        "no cut came within 30 s after the copy in case 0"
    );
    for (at, case) in cases.iter().enumerate() {
        if let Some(act) = case.rest_before
            && !tally.undone.contains(&at)
        {
            let stayed = vault.expected[at].stayed;
            assert_eq!(
                stayed,
                act == TYPED_LINE_WAITS,
                "case {at}: the line stayed"
            );
        }
    }
    if way == Way::Crash {
        assert!(tally.saved > 0, "no delete was saved before a kill");
    }
    if way == Way::Open {
        assert!(lives_on > 0, "no delete in Holon left a copy");
    }
}

/// Until the kill, no save gets to its write; then each one ends without it.
fn hold_saves(store: &LoroDocumentStore, begun: Sender<()>, killed: Arc<OnceLock<()>>) {
    let next = store.clone();
    store.hold_next_save(move || {
        hold_saves(&next, begun.clone(), killed.clone());
        begun.send(()).expect("the test waits for the save");
        killed.wait();
        panic!("killed in the save");
    });
}

/// Fixed cases: the drawn cases seldom kill Holon before a delete is saved.
async fn only_an_unsaved_delete_comes_back(rt: Arc<tokio::runtime::Runtime>) {
    const SAVED: usize = 5;
    let rig = TestEnvironment::new(rt).expect("TestEnvironment::new");
    rig.set_enable_loro(true);
    let mut vault = Vault {
        rig,
        expected: Vec::new(),
        pasted: BTreeMap::new(),
        longest_rest: Duration::ZERO,
        seeded: Default::default(),
    };
    vault.start().await;
    let act = DeleteInHolon(Day, Kid);
    let case = Case {
        copies: Vec::new(),
        waited: false,
        rest_before: None,
        acts: vec![act],
    };
    for at in 0..=SAVED {
        vault.first_files(at, &case).await;
    }
    vault.rig.settle().await;
    let snapshot = vault.snapshot().await.expect("Loro is on");

    let mut deleted = Vec::new();
    for at in 0..SAVED {
        let params = vault.operation(at, act).await.1;
        let id = params["id"].as_string().expect("an id").to_string();
        vault.execute("delete_subtree", params).await;
        println!(
            "DELETED {id} was saved after {:?}",
            vault.until_saved(&id).await
        );
        deleted.push(id);
    }
    vault.rig.kill_app().await.expect("kill_app");
    vault.start().await;
    let rows = vault.rows().await;
    for (at, id) in deleted.iter().enumerate() {
        assert!(
            !vault.shows(at, Day, Kid),
            "{id} was saved and is on the page"
        );
        assert!(
            !rows.iter().any(|(row, _)| row == id),
            "{id} was saved and has a row"
        );
    }

    let page = vault.read(SAVED, Day);
    let rows: BTreeSet<_> = vault.rows().await.into_iter().collect();
    let params = vault.operation(SAVED, act).await.1;
    let id = params["id"].as_string().expect("an id").to_string();
    let store = vault
        .rig
        .loro_doc_store()
        .expect("Loro is on")
        .read()
        .await
        .clone();
    let (begun, save) = channel();
    let killed = Arc::new(OnceLock::new());
    hold_saves(&store, begun, killed.clone());
    vault.execute("delete_subtree", params).await;
    save.recv_timeout(SAVED_WITHIN).expect("a save begins");
    let kill = async { killed.set(()).expect("one kill") };
    // The kill is polled first: it stops the tasks before the save goes on.
    let (done, ()) = tokio::join!(biased; vault.rig.kill_app(), kill);
    done.expect("kill_app");
    store.hold_next_save(|| ());
    assert!(
        saved_blocks(&snapshot).contains(&id),
        "{id} was saved in spite of the hold"
    );
    vault.start().await;
    assert_eq!(
        vault.read(SAVED, Day),
        page,
        "the unsaved delete changed the page"
    );
    let now: BTreeSet<_> = vault.rows().await.into_iter().collect();
    assert_eq!(now, rows, "the unsaved delete changed the rows");
    vault.rig.stop_app().await.expect("stop_app");
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    let builder = builder.worker_threads(4).enable_all();
    Arc::new(builder.build().expect("runtime"))
}

fn run(loro: bool, way: Way) {
    let rt = runtime();
    rt.clone()
        .block_on(a_deleted_line_stays_away(rt, loro, way));
}

#[test]
fn a_deleted_line_stays_away_open_loro() {
    run(true, Way::Open);
}

/// Known red in some runs: the lower lines of a copied heading stay when the
/// heading is deleted in Holon.
///
/// While this mark stands, the test does not guard against a deleted line that
/// comes back.
#[test]
#[ignore = "known red: Take the lower lines out too when you delete a copied heading in Holon"]
fn a_deleted_line_stays_away_open_sqlonly() {
    run(false, Way::Open);
}

#[test]
fn a_deleted_line_stays_away_over_a_quit_loro() {
    run(true, Way::Quit);
}

#[test]
fn a_deleted_line_stays_away_over_a_quit_sqlonly() {
    run(false, Way::Quit);
}

#[test]
fn a_deleted_line_stays_away_over_a_crash_loro() {
    run(true, Way::Crash);
}

#[test]
fn only_an_unsaved_delete_comes_back_after_a_crash_loro() {
    let rt = runtime();
    rt.clone().block_on(only_an_unsaved_delete_comes_back(rt));
}

#[test]
fn a_deleted_line_stays_away_over_a_crash_sqlonly() {
    run(false, Way::Crash);
}

/// Not a PBT: two pages with one of three texts are the whole input.
#[test]
fn the_text_of_holon_is_wanted_only_where_the_line_moved() {
    for home in [Overview, Third] {
        let mut expected = Expected::new(1, &[Overview, Third], false);
        let mut before = expected.clone();
        before.lines.insert((Day, Kid), "Kid of 1. text 2".into());
        before
            .lines
            .insert((Overview, Kid), "Kid of 1. text 3".into());
        let cut = CutOfFirst {
            before: before.clone(),
            page: Day,
            line: Kid,
            waiting: BTreeSet::from([(Overview, Kid), (Third, Kid)]),
            first: BTreeSet::from([Kid]),
        };
        expected.act(ChangeBothAndCut(Overview, Kid));
        expected.moved_to(home, Kid, Overview, &cut);
        for page in [Overview, Third] {
            for text in ["Kid of 1.", "Kid of 1. text 2", "Kid of 1. text 3"] {
                let wanted: &str = if page == home {
                    "Kid of 1. text 2"
                } else {
                    &before.lines[&(page, Kid)]
                };
                assert_eq!(expected.is_right(page, Kid, &[text]), text == wanted);
            }
            assert!(!expected.is_right(page, Kid, &[]));
        }
        assert_eq!(expected.kept.contains("Kid of 1. text 3"), home == Overview);
    }
}

/// Not a PBT: the three states of one kept copy are the whole input.
#[test]
fn only_a_told_copy_with_the_text_counts_as_kept() {
    let copy = |text: &str, told| crate::boot_suite::kept_copies::Copy {
        name: String::new(),
        text: headline(2, text, "id"),
        told,
    };
    assert!(!in_told_copy(&[], "Kid of 1. text 3"));
    assert!(!in_told_copy(
        &[copy("Kid of 1. text 3", false)],
        "Kid of 1. text 3"
    ));
    assert!(!in_told_copy(
        &[copy("Kid of 1. text 2", true)],
        "Kid of 1. text 3"
    ));
    assert!(in_told_copy(
        &[copy("Kid of 1. text 3", true)],
        "Kid of 1. text 3"
    ));
}

/// Not a PBT: the four states before the line is typed again are all.
#[test]
fn a_typed_line_stands_unless_holon_changed_it_and_the_file_showed_it() {
    for (in_holon, shown) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut expected = Expected::new(1, &[Overview], true);
        if in_holon {
            expected.act(EditInHolon(Kid));
        }
        let cut = CutOfFirst {
            before: expected.clone(),
            page: Day,
            line: Kid,
            waiting: BTreeSet::new(),
            first: BTreeSet::from_iter(shown.then_some(Kid)),
        };
        expected.act(Cut(Day, Kid));
        expected.after_cut(&cut, false);
        expected.act(TypeAgain(Kid));
        let typed = expected.texts[&Kid].last().expect("a text").clone();
        let of_holon_stands = in_holon && shown;
        assert_eq!(expected.lines[&(Day, Kid)] != typed, of_holon_stands);
        assert_eq!(expected.kept.contains(&typed), of_holon_stands);
        assert_eq!(expected.retyped, usize::from(of_holon_stands));
    }
}
