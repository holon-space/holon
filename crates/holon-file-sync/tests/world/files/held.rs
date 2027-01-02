//! A program has a page file open when Holon replaces it, and goes on with the
//! old file: it writes, only reads, closes, or stays for more than a day.

use std::cell::RefCell;

use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use super::cases::ORDERS;
use super::*;

const PAGE: &str = "p2";
const FILE: &str = "b.outline";
const MOVED: &str = "moved.outline";
/// The step guard of [`Files::pass`] holds for each part. Holon writes a page
/// about 27 times in it, however many words wait.
const PART: Duration = Duration::from_secs(60);
/// Two seldom looks at an old file and a take-in.
const SELDOM: Duration = Duration::from_secs(1_300);
/// The limits of the contract for an old file whose programs nobody can name.
const NO_ANSWER_STAYS: Duration = Duration::from_secs(24 * 3_600);
const TOO_MANY_STAYS: Duration = Duration::from_secs(600);
const OLD_FILES_OF_A_PAGE: usize = 60;

const WROTE_LATE: &str = "a program wrote ten minutes after Holon replaced its file";
const WROTE_AFTER_A_DAY: &str = "a program wrote a day after Holon replaced its file";
const AT_THE_REMOVAL: &str = "a removal was about to run";
const READER: &str = "an old file with only a reader went";
const WENT_UNASKED: &str = "an old file without an answer went at its limit";
const WENT_SET_BACK: &str = "an old file without an answer went by the older time of its program";
const SHOWN_AT_THE_END: &str = "a page went with a word of a program in it";
const UNREAD_AT_THE_END: &str = "a page went before a word of a program was in it";
const TOLD_A_DAY: &str = "a program that held a file for a day was told";
const TOLD_MANY: &str = "a page with 60 held files was told";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Act {
    /// This program opens the page file, also to write or only to read.
    Opens(usize, bool),
    /// It adds a word through its open file.
    Writes(usize),
    /// As `Writes`, and it gives the file an older time, as `rsync -t` or
    /// `cp -p` do.
    WritesTimeBack(usize),
    Closes(usize),
    /// So many writes of Holon, a second after each other.
    Holon(usize),
    /// As many, and another program opens the page before each.
    HolonBesideNew(usize),
    Seconds(u64),
    /// The device sleeps.
    Asleep(u64),
    Calls(usize),
    /// Until Holon is about to remove an old file, at most a quarter of an
    /// hour.
    ToTheRemoval,
    Stop,
    MovesTheFile,
    DeletesThePage,
}
use Act::*;

#[derive(Debug, Clone)]
struct Held {
    org: bool,
    order: &'static [usize],
    /// The system can say which programs have a file open.
    answers: bool,
    acts: Vec<Act>,
}

#[derive(Debug, Clone, Copy)]
struct Program {
    inode: u64,
    writes: bool,
    /// The file was still the page, or this program wrote into it.
    last: Duration,
    /// The file was still the page.
    page_until: Duration,
    old_from: Option<Duration>,
    /// Holon asks about an old file only after it was awake for a while.
    old_awake: Option<Duration>,
    set_back: bool,
}

struct World {
    files: Files,
    /// The first two do the acts of a case.
    programs: Vec<Option<Program>>,
    words: Vec<String>,
    /// The inode of each file that an edit of Holon replaced, and the start of
    /// that edit.
    old: Vec<(u64, Duration)>,
    /// The last time when the page had too many old files that may go. Holon
    /// can need [`SELDOM`] to learn that a program holds one.
    crowded: Duration,
    deleted: bool,
    /// The last stop of Holon or end of a sleep, and the last time when a
    /// program closed.
    started: Duration,
    closed: Duration,
    met: BTreeSet<&'static str>,
}

impl World {
    fn new(case: &Held) -> Self {
        let mut files = Files::new(case.org, case.order);
        // Here the disk counts from the moment of Holon's wall, as in
        // production; the disks of the other worlds start at 0.
        files.disk.names.clock_ns = planted_faults::fault!(
            "holon-file-sync::world-the-disk-clock-starts-at-zero",
            i128::from(super::super::disk::WALL_START_MS) * 1_000_000,
            0
        );
        files.disk.programs.no_answer = !case.answers;
        files.start();
        files.rest().expect("the two sides meet");
        Self {
            files,
            programs: vec![None; 2],
            words: Vec::new(),
            old: Vec::new(),
            crowded: Duration::ZERO,
            deleted: false,
            started: Duration::ZERO,
            closed: Duration::ZERO,
            met: BTreeSet::new(),
        }
    }

    /// By the wall clock: the other one starts again with Holon.
    fn now(&self) -> Duration {
        Duration::from_millis(u64::try_from(self.files.now.wall.0).expect("a time after 1970"))
    }

    fn page_file(&self) -> Option<&'static str> {
        [FILE, MOVED]
            .into_iter()
            .find(|name| self.files.disk.names.contains_key(*name))
    }

    fn is_old(&self, inode: u64) -> bool {
        self.page_file()
            .is_none_or(|name| self.files.disk.names[name] != inode)
    }

    fn pass(&mut self, time: Duration) {
        let end = self.files.now.awake + time;
        while self.files.now.awake < end {
            let left = end - self.files.now.awake;
            self.files.pass(PART.min(left));
            self.look_at_programs();
        }
    }

    /// Holon looks at nothing in this time.
    fn sleep(&mut self, time: Duration) {
        let ms = u64::try_from(time.as_millis()).expect("a short time");
        self.files.step(Step::Asleep(ms));
        self.started = self.now();
    }

    /// The named limits: nobody can say who has the file open, and at its
    /// removal its text was still for a day, or for ten minutes among more
    /// than 60 old files. Holon's own writes count for these.
    /// The named exception under which a word of the program may be lost.
    fn may_go_unasked(&self, program: Program) -> Option<&'static str> {
        let went = self.files.disk.went_among.get(&program.inode)?;
        if !self.files.disk.programs.no_answer {
            return None;
        }
        let at_a_limit = went.still >= NO_ANSWER_STAYS
            || went.among > OLD_FILES_OF_A_PAGE && went.still >= TOO_MANY_STAYS;
        let set_back = program.set_back && went.off_for.is_some_and(|off| off >= NO_ANSWER_STAYS);
        if at_a_limit {
            Some(WENT_UNASKED)
        } else {
            set_back.then_some(WENT_SET_BACK)
        }
    }

    fn tell_disk(&mut self) {
        let open = self.programs.iter().flatten();
        self.files.disk.programs.writers = open.filter(|p| p.writes).map(|p| p.inode).collect();
    }

    fn writes(&mut self, n: usize) -> Result<(), String> {
        let Some(program) = self.programs[n].filter(|p| p.writes) else {
            return Ok(());
        };
        let text = self.files.disk.inodes[&program.inode].text.clone();
        let mut outline = read_outline(&text).expect("a page that Holon wrote");
        let word = self.files.ledger.new_word();
        outline.lines[0].text = with_word(&outline.lines[0].text, &word);
        let there = (self.files.disk).write_inode(program.inode, &text_with(&text, &outline));
        let since = self.now() - program.last;
        if !there && let Some(rule) = self.may_go_unasked(program) {
            self.met.insert(rule);
            self.programs[n] = None;
            self.tell_disk();
            return Ok(());
        }
        if !there {
            return Err(format!(
                "Holon removed the old file that a program has open: {word}, written {since:?} \
                 after the last text, is in no file"
            ));
        }
        if self.is_old(program.inode) {
            self.met
                .extend((since >= TOO_MANY_STAYS).then_some(WROTE_LATE));
            self.met
                .extend((since >= NO_ANSWER_STAYS).then_some(WROTE_AFTER_A_DAY));
        } else {
            let name = self.page_file().expect("the page file is there");
            self.files.touched.push(path(name));
        }
        self.words.push(word);
        self.programs[n].as_mut().unwrap().last = self.now();
        Ok(())
    }

    fn act(&mut self, act: Act) -> Result<(), String> {
        match act {
            Opens(n, writes) => {
                if let Some(program) = self.new_program(writes) {
                    self.programs[n] = Some(program);
                    self.closed = self.now();
                    self.tell_disk();
                }
            }
            Writes(n) => self.writes(n)?,
            WritesTimeBack(n) => {
                self.writes(n)?;
                if let Some(program) = self.programs[n].as_mut().filter(|p| p.writes) {
                    program.set_back = true;
                    let year_ago = self.files.disk.names.clock_ns - 365 * 86_400 * 1_000_000_000;
                    self.files.disk.set_time(program.inode, year_ago);
                }
            }
            Closes(n) => {
                self.programs[n] = None;
                self.closed = self.now();
                self.tell_disk();
            }
            Holon(times) => (0..times).for_each(|_| self.holon_writes()),
            HolonBesideNew(times) => {
                for _ in 0..times {
                    let program = self.new_program(true);
                    self.programs.push(program);
                    self.tell_disk();
                    self.holon_writes();
                    // So these were the page for longer than those of `Holon`.
                    self.files.pass(Duration::from_millis(1_100));
                    self.look_at_programs();
                }
            }
            Seconds(s) => self.pass(Duration::from_secs(s)),
            Asleep(s) => self.sleep(Duration::from_secs(s)),
            Calls(times) => self.files.do_go(times),
            ToTheRemoval => {
                let end = self.now() + Duration::from_secs(900);
                let removes = |files: &Files| {
                    let mut open = files.hub.open_ids().into_iter();
                    open.any(|id| files.hub.open_kind(id) == Kind::RemoveSlot)
                };
                while self.now() < end && !removes(&self.files) {
                    self.files.do_go(1);
                }
                self.met
                    .extend(removes(&self.files).then_some(AT_THE_REMOVAL));
            }
            Stop => {
                self.files.stayed.clear();
                for program in self.programs.iter_mut().flatten() {
                    program.old_awake = None;
                }
                self.files.crash(0);
                self.started = self.now();
            }
            MovesTheFile => {
                if self.page_file() == Some(FILE) {
                    self.files.step(Step::Rename(FILE, MOVED));
                }
            }
            DeletesThePage => {
                // The person deletes what the page shows.
                let shown = self.store_words();
                let before = self.words.len();
                self.words.retain(|word| !shown.contains(word));
                self.met
                    .extend((self.words.len() < before).then_some(SHOWN_AT_THE_END));
                self.met
                    .extend((!self.words.is_empty()).then_some(UNREAD_AT_THE_END));
                self.files.step(Step::DeletePage(PAGE));
                self.deleted = true;
            }
        }
        self.look_at_programs();
        self.questions_are_rare()?;
        self.young_files_stay()
    }

    fn new_program(&self, writes: bool) -> Option<Program> {
        Some(Program {
            inode: self.files.disk.names[self.page_file()?],
            writes,
            last: self.now(),
            page_until: self.now(),
            old_from: None,
            old_awake: None,
            set_back: false,
        })
    }

    fn holon_writes(&mut self) {
        let before = self.page_file().map(|name| self.files.disk.names[name]);
        let from = self.now();
        // The edit adds one, and Holon can remove it in the same second.
        let crowded = self.is_crowded(1);
        self.files.holon_edit(PAGE, Op::Append, 2);
        self.files.pass(Duration::from_millis(1_100));
        if let Some(inode) = before.filter(|inode| self.is_old(*inode)) {
            self.old.push((inode, from));
        }
        if crowded {
            self.crowded = self.now();
        }
    }

    /// An old file that came off after the page had too many stays for ten
    /// minutes, unless its text was still for a day. The page can have too
    /// many only for the moment of the removal.
    fn young_files_stay(&self) -> Result<(), String> {
        let (disk, now) = (&self.files.disk, self.now());
        let there = disk.slots().into_iter().map(|slot| disk.names[&slot.0]);
        let there: BTreeSet<u64> = there.collect();
        let may_go = |inode: &u64| {
            let went = disk.went_among.get(inode);
            went.is_some_and(|went| went.still >= NO_ANSWER_STAYS || self.crowded_with(went.among))
        };
        let went = self.old.iter().find(|(inode, from)| {
            *from > self.crowded
                && now - *from < TOO_MANY_STAYS
                && !there.contains(inode)
                && !may_go(inode)
        });
        match went {
            Some((_, from)) if !self.deleted => Err(format!(
                "an old file went {:?} after Holon replaced it, and the page had few that may go",
                now - *from
            )),
            _ => Ok(()),
        }
    }

    /// Holon asks at most once in ten minutes who has an old file open, while
    /// its text stays the same. A start of Holon asks anew.
    fn questions_are_rare(&self) -> Result<(), String> {
        let mut last = BTreeMap::new();
        for (at, slot, text) in &self.files.stayed {
            if let Some(before) = last.insert((&slot.0, text.0), *at)
                && *at - before < TOO_MANY_STAYS
            {
                return Err(format!(
                    "Holon asked again after {:?} who has {} open, and nothing changed",
                    *at - before,
                    slot.0
                ));
            }
        }
        Ok(())
    }

    fn look_at_programs(&mut self) {
        let now = self.now();
        for n in 0..self.programs.len() {
            let Some(mut program) = self.programs[n] else {
                continue;
            };
            if self.is_old(program.inode) {
                program.old_from.get_or_insert(now);
                program.old_awake.get_or_insert(self.files.now.awake);
            } else {
                (program.last, program.page_until) = (now, now);
            }
            self.programs[n] = Some(program);
        }
        if self.is_crowded(0) {
            self.crowded = now;
        }
    }

    /// With so many more, the page has too many old files that may go.
    fn is_crowded(&self, more: usize) -> bool {
        self.crowded_with(self.files.disk.slots().len() + more)
    }

    fn crowded_with(&self, slots: usize) -> bool {
        let awake = self.files.now.awake;
        let held = self.programs.iter().flatten().filter(|p| p.writes);
        let held = held.filter(|p| {
            p.old_awake
                .is_some_and(|from| awake.saturating_sub(from) >= SELDOM)
        });
        let held: BTreeSet<u64> = held.map(|p| p.inode).collect();
        slots > OLD_FILES_OF_A_PAGE + held.len()
    }

    /// The person is told once for a page, when a program held an old file for
    /// a day or programs hold 60 of them, and not before.
    fn notices(&mut self, came: usize) -> Result<(), String> {
        let now = self.now();
        let notices = notices_of(self.files.core.as_ref().unwrap());
        let told = Vec::from_iter((notices.iter()).filter_map(|n| match &n.what {
            What::OldFileInUse(names) => Some((&n.about, names)),
            _ => None,
        }));
        let writers = || self.programs.iter().flatten().filter(|p| p.writes);
        let held = || writers().filter_map(|p| p.old_from);
        // Two programs can hold one old file: the product counts files.
        let held_files = |since: Duration| {
            let old = writers().filter(|p| p.old_from.is_some_and(|from| now - from >= since));
            old.map(|p| p.inode).collect::<BTreeSet<u64>>().len()
        };
        let known = !self.files.disk.programs.no_answer;
        let settled = known && now - self.started.max(self.closed) >= SELDOM;
        let a_day = held().any(|from| now - from >= NO_ANSWER_STAYS + SELDOM);
        let many = held_files(SELDOM) >= OLD_FILES_OF_A_PAGE;
        if settled && (a_day || many) && told.is_empty() {
            return Err("nobody told that a program holds old files".into());
        }
        let near_a_day = writers().any(|p| now - p.page_until >= NO_ANSWER_STAYS);
        let near_many = held_files(Duration::ZERO) >= OLD_FILES_OF_A_PAGE;
        let just_closed = now - self.started.max(self.closed) < SELDOM;
        if !told.is_empty() && !(known && (near_a_day || near_many || just_closed)) {
            return Err(format!("told without a reason: {told:?}"));
        }
        let names = BTreeSet::from(["editor".to_string()]);
        let is_right = |(about, got): &(&About, &BTreeSet<String>)| {
            matches!(about, About::Page(page) if page.id() == PAGE) && **got == names
        };
        if told.len() > 1 || !told.iter().all(is_right) {
            return Err(format!("not one notice for the page: {told:?}"));
        }
        let again = self.came() - came;
        if again > 1 {
            return Err(format!("told {again} times"));
        }
        if !told.is_empty() {
            self.met.extend(a_day.then_some(TOLD_A_DAY));
            self.met.extend(many.then_some(TOLD_MANY));
        }
        Ok(())
    }

    fn came(&self) -> usize {
        let came = self.files.done.get("CAME OldFileInUse");
        came.map_or(0, |n| usize::try_from(*n).expect("a small number"))
    }

    fn store_words(&self) -> BTreeSet<String> {
        let store = self.files.store_view();
        let lines = store.values().flatten();
        lines.flat_map(|line| words_in(&line.text)).collect()
    }

    /// Each word that a program wrote is in Holon. The words of a page that
    /// its user deleted can be in a kept copy, or wait in the old file.
    fn all_words(&self) -> Result<(), String> {
        let mut texts = Vec::from_iter(self.files.seen().kept.into_values());
        if self.deleted {
            let old = self.files.disk.slots().into_iter();
            texts.extend(old.filter_map(|slot| self.files.disk.text(&slot.0).map(String::from)));
        }
        let mut there = self.store_words();
        there.extend(texts.iter().flat_map(|text| words_in(text)));
        let lost = self.words.iter().filter(|word| !there.contains(*word));
        let lost = Vec::from_iter(lost);
        if lost.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "words that a program wrote are not in Holon: {lost:?}"
            ))
        }
    }

    /// The old files that no program writes into.
    fn free_old_files(&self) -> Vec<String> {
        let disk = &self.files.disk;
        let slots = disk.slots().into_iter().map(|slot| slot.0);
        slots
            .filter(|slot| !disk.programs.writers.contains(&disk.names[slot]))
            .collect()
    }

    fn judge(&mut self) -> Result<(), String> {
        for n in 0..self.programs.len() {
            self.writes(n)?;
        }
        self.pass(SELDOM);
        self.all_words()?;
        if !self.files.disk.programs.no_answer && !self.deleted {
            let stay = self.free_old_files();
            if !stay.is_empty() {
                return Err(format!("old files that nobody writes into stay: {stay:?}"));
            }
            let readers = self.programs.iter().flatten().filter(|p| !p.writes);
            let went = readers.filter(|p| self.is_old(p.inode)).count() > 0;
            self.met.extend(went.then_some(READER));
        }
        let came = self.came();
        self.notices(came)?;
        self.questions_are_rare()?;
        self.programs.clear();
        self.closed = self.now();
        self.tell_disk();
        if self.files.disk.programs.no_answer {
            self.sleep(NO_ANSWER_STAYS);
        }
        self.pass(SELDOM);
        self.questions_are_rare()?;
        self.notices(came)?;
        self.all_words()?;
        let stay = self.free_old_files();
        if stay.is_empty() || self.deleted {
            Ok(())
        } else {
            Err(format!(
                "old files stay after each program closed: {stay:?}"
            ))
        }
    }
}

fn run(case: &Held) -> Result<BTreeSet<&'static str>, String> {
    let mut world = World::new(case);
    let mut end = Ok(());
    for act in &case.acts {
        world
            .files
            .trace
            .push(format!("{:?} ACT {act:?}", world.now()));
        let came = world.came();
        end = world.act(*act).and_then(|()| world.notices(came));
        if end.is_err() {
            break;
        }
    }
    match end.and_then(|()| world.judge()) {
        Ok(()) => Ok(world.met),
        Err(why) => {
            let trace = &world.files.trace;
            let last = trace[trace.len().saturating_sub(40)..].join("\n");
            Err(format!("{why}\n{last}"))
        }
    }
}

fn act() -> impl Strategy<Value = Act> {
    let n = || 0..2_usize;
    prop_oneof![
        3 => (n(), prop::bool::weighted(0.75)).prop_map(|(n, writes)| Opens(n, writes)),
        5 => n().prop_map(Writes),
        1 => n().prop_map(WritesTimeBack),
        2 => n().prop_map(Closes),
        4 => (1..=2_usize).prop_map(Holon),
        1 => (59..=64_usize).prop_map(Holon),
        1 => (59..=64_usize).prop_map(HolonBesideNew),
        3 => (1..=8_usize).prop_map(Calls),
        2 => (1..=290_u64).prop_map(Seconds),
        3 => (590..=1_300_u64).prop_map(Seconds),
        1 => (80_000..=180_000_u64).prop_map(Asleep),
        3 => Just(ToTheRemoval),
        2 => Just(Stop),
        1 => Just(MovesTheFile),
        1 => Just(DeletesThePage),
    ]
}

fn held() -> impl Strategy<Value = Held> {
    let acts = prop::collection::vec(act(), 1..=8);
    let order = prop::sample::select(&ORDERS[..]);
    (any::<bool>(), order, prop::bool::weighted(0.75), acts).prop_map(
        |(org, order, answers, acts)| Held {
            org,
            order,
            answers,
            // Nothing is at stake before a program has the file and Holon
            // writes.
            acts: [vec![Opens(0, true), Holon(1)], acts].concat(),
        },
    )
}

/// The cases that a real disk showed, and those of the contract.
fn fixed() -> Vec<Held> {
    let acts = [
        vec![Opens(0, true), Holon(1), Seconds(660), Writes(0)],
        vec![Opens(0, true), Holon(1), Seconds(100), Writes(0)],
        vec![Opens(0, true), Holon(1), Stop, Seconds(660), Writes(0)],
        vec![
            Opens(0, true),
            Holon(1),
            Seconds(660),
            Stop,
            Seconds(660),
            Writes(0),
        ],
        vec![Opens(0, true), Holon(1), ToTheRemoval, Writes(0), Closes(0)],
        vec![
            Opens(0, true),
            Holon(1),
            ToTheRemoval,
            Calls(1),
            Writes(0),
            Closes(0),
        ],
        vec![Opens(0, true), Holon(1), Writes(0), Closes(0), Seconds(660)],
        vec![Opens(0, true), Holon(1), Seconds(100_000), Stop, Writes(0)],
        vec![
            Opens(0, true),
            Opens(1, true),
            Holon(1),
            Closes(0),
            Seconds(660),
            Writes(1),
        ],
        vec![
            Opens(0, true),
            Holon(61),
            Writes(0),
            Seconds(1_300),
            Writes(0),
        ],
        vec![Opens(0, true), Holon(1), Asleep(100_000), Writes(0)],
        vec![HolonBesideNew(62), Seconds(1_300), Writes(0)],
        vec![HolonBesideNew(62), Seconds(1_300), Holon(10), Seconds(100)],
        vec![Opens(0, false), Holon(1), Seconds(660)],
        vec![
            Opens(0, true),
            Holon(1),
            Writes(0),
            Seconds(590),
            Closes(0),
            DeletesThePage,
        ],
        vec![
            Opens(0, true),
            Holon(1),
            Writes(0),
            Closes(0),
            DeletesThePage,
        ],
        vec![
            Opens(0, true),
            Holon(1),
            MovesTheFile,
            Seconds(660),
            Writes(0),
        ],
        vec![
            Opens(0, true),
            Holon(1),
            DeletesThePage,
            Seconds(660),
            Writes(0),
        ],
        // Two programs hold one of the 60 old files.
        vec![Opens(0, true), Holon(1), Opens(0, true), HolonBesideNew(59)],
        // Holon slept: what it knows of the programs is as old as its last
        // look.
        vec![
            Opens(0, true),
            Holon(1),
            Seconds(599),
            Closes(0),
            Asleep(85_200),
        ],
        vec![Opens(0, true), Holon(1), Asleep(80_000), Holon(60)],
        vec![
            Opens(0, true),
            Holon(1),
            HolonBesideNew(59),
            Writes(0),
            Seconds(771),
        ],
        vec![Opens(0, true), Holon(1), Writes(0), Holon(59), Seconds(235)],
        vec![Opens(0, true), Holon(1), HolonBesideNew(59), Seconds(771)],
        vec![Opens(0, true), Holon(1), HolonBesideNew(60)],
        vec![
            Opens(0, true),
            Holon(1),
            Stop,
            Calls(4),
            Asleep(86_401),
            Holon(1),
        ],
        vec![
            Opens(0, true),
            Holon(1),
            Asleep(85_500),
            Writes(0),
            Seconds(99),
            Seconds(800),
        ],
        vec![
            Opens(0, true),
            Holon(1),
            Asleep(85_200),
            ToTheRemoval,
            Writes(0),
            Seconds(600),
        ],
        vec![
            Opens(0, true),
            Holon(1),
            Asleep(85_500),
            WritesTimeBack(0),
            Seconds(99),
            Seconds(800),
        ],
        vec![
            Opens(0, true),
            Holon(1),
            WritesTimeBack(0),
            Seconds(99),
            Seconds(800),
        ],
    ];
    let sides = [(false, true), (true, true), (false, false)];
    let case = |acts: &Vec<Act>, (org, answers)| Held {
        org,
        order: ORDERS[0],
        answers,
        acts: acts.clone(),
    };
    acts.iter()
        .flat_map(|acts| sides.map(|side| case(acts, side)))
        .collect()
}

/// Assures that no text which a program writes into the file that Holon
/// replaced is lost, however late it comes, and that an old file goes once no
/// program can write into it. The drawn cases go through the same rules.
#[test]
fn files_a_program_that_has_the_old_file_open_loses_no_text() {
    let mut met = BTreeSet::new();
    let mut red = Vec::new();
    for case in fixed() {
        match run(&case) {
            Ok(now) => met.extend(now),
            Err(why) => red.push(format!("{case:?}: {why}")),
        }
    }
    println!("HELD FIXED {} cases, {} red", fixed().len(), red.len());
    assert!(red.is_empty(), "{}", red.join("\n\n"));
    for what in [
        WROTE_LATE,
        WROTE_AFTER_A_DAY,
        AT_THE_REMOVAL,
        READER,
        WENT_UNASKED,
        WENT_SET_BACK,
        SHOWN_AT_THE_END,
        UNREAD_AT_THE_END,
        TOLD_A_DAY,
        TOLD_MANY,
    ] {
        assert!(met.contains(what), "never came: {what}");
    }
}

/// All parts together draw as many cases as one property.
fn a_drawn_part() {
    let config = Config::default();
    let cases = config.cases.div_ceil(PARTS);
    let met = RefCell::new(BTreeSet::new());
    let drawn = TestRunner::new(Config { cases, ..config }).run(&held(), |case| {
        met.borrow_mut()
            .extend(run(&case).map_err(TestCaseError::fail)?);
        Ok(())
    });
    println!("HELD DRAWN {cases} cases, met {:?}", met.borrow());
    if let Err(why) = drawn {
        panic!("{why}");
    }
}

macro_rules! drawn_parts {
    ($($name:ident)*) => {
        $(#[test]
        fn $name() {
            a_drawn_part();
        })*

        const PARTS: u32 = [$(stringify!($name)),*].len() as u32;
    };
}
drawn_parts! {
    files_held_drawn_1
    files_held_drawn_2
    files_held_drawn_3
    files_held_drawn_4
    files_held_drawn_5
    files_held_drawn_6
}
