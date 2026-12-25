//! What the user answers about a page without a file.

use std::cell::RefCell;

use super::*;
use crate::file_port::GoneProof;
use crate::job::PageSeen;
use crate::notice::By;
use crate::notice::Choice;
use crate::notice::Choice::AcceptRemoval;
use crate::notice::Choice::RewriteFromStore;
use crate::notice::Versions;
use crate::record::Cause;

fn no() -> Reason {
    Reason("no".into())
}

fn gone() -> DiskSeen {
    DiskSeen::Gone(GoneProof {
        folder: String::new(),
    })
}

fn text_of(version: u64) -> Shown {
    shown(&format!("v{version}"), version)
}

fn state(version: u64) -> TextHash {
    TextHash::of(&format!("state {version}"))
}

fn row(version: u64) -> NoFile {
    NoFile {
        page: page(),
        why: WhyNoFile::GoneWithNews,
        base: Base::None,
        base_file: file(),
        store: None,
        lines: Default::default(),
        state: Some(state(version)),
    }
}

/// Where the first job of the answer stops.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stop {
    Nowhere,
    BeforeEachStep,
    /// The save of the record with the open write also ended the row.
    AfterOpenWrite,
    AfterStoreChange,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum How {
    Fails,
    /// Its end comes after its time limit.
    Hangs,
    /// The app stops with it.
    Restarts,
}

/// The vault, the saved rows and the store, with jobs that decide as
/// `decide/homes.rs` does.
struct World {
    /// The version of the page. `None`: the store does not have it.
    store: Option<u64>,
    file: Option<Shown>,
    record: Option<Arc<FileRecord>>,
    /// Holon refuses the text of the file.
    refuses: bool,
    unreadable: bool,
    row: Option<NoFile>,
    stop: Stop,
    how: How,
    /// The app stopped; no effect ends any more.
    down: bool,
}

impl World {
    fn new(stop: Stop, how: How) -> Self {
        Self {
            store: Some(1),
            file: None,
            record: None,
            refuses: false,
            unreadable: false,
            row: Some(row(1)),
            stop,
            how,
            down: false,
        }
    }

    fn start(&mut self) -> Hand {
        self.down = false;
        let mut hand = Hand::start(Loaded {
            files: self.record.iter().map(|r| (**r).clone()).collect(),
            no_file: self.row.iter().cloned().collect(),
            ..Loaded::default()
        });
        hand.event(Event::FeedRestarted {
            pages: self.store.iter().map(|_| page()).collect(),
        });
        hand
    }

    fn save(&mut self, changes: &[RecordChange]) {
        for change in changes {
            match change {
                RecordChange::Record(record) => self.record = Some(record.clone()),
                RecordChange::End { .. } => self.record = None,
                RecordChange::NoFile(row) => self.row = Some(row.clone()),
                RecordChange::EndNoFile(_) => self.row = None,
                other => panic!("no job made {other:?}"),
            }
        }
    }

    fn write(&mut self, version: u64) -> JobEnd {
        let text = text_of(version);
        self.file = Some(text.clone());
        self.sees(vec![RecordChange::Record(Arc::new(record(&text)))])
    }

    fn disk(&self) -> DiskSeen {
        if self.unreadable {
            return DiskSeen::Unreadable(no());
        }
        self.file.clone().map_or_else(gone, DiskSeen::Text)
    }

    fn taken_in(&self, text: &Shown) -> FileRecord {
        if self.refuses {
            refused(text, Some("state"))
        } else {
            record(text)
        }
    }

    fn sees(&self, changes: Vec<RecordChange>) -> JobEnd {
        JobEnd {
            seen: Some(self.disk()),
            path: Some(file()),
            after: Some(After {
                changes,
                ..After::default()
            }),
            ..JobEnd::default()
        }
    }

    fn fails(&self) -> JobEnd {
        JobEnd {
            failed: Some(no()),
            after: None,
            ..self.sees(Vec::new())
        }
    }

    fn answered(&mut self, answer: &Answer) -> JobEnd {
        assert_eq!(self.record, None, "the page has a file");
        let stop = std::mem::replace(&mut self.stop, Stop::Nowhere);
        self.down = stop != Stop::Nowhere && self.how == How::Restarts;
        if stop == Stop::BeforeEachStep {
            return self.fails();
        }
        let ends = RecordChange::EndNoFile(page());
        let Some(version) = self.store else {
            return self.sees(vec![ends]);
        };
        if answer.saw.page != Some(state(version)) {
            let asked = self.row.as_ref().is_some_and(|r| *r == row(version));
            let new = (!asked).then(|| RecordChange::NoFile(row(version)));
            return self.sees(Vec::from_iter(new));
        }
        match (&answer.choice, &answer.by) {
            (RewriteFromStore, _) => {
                let opened = first_opened(&page(), &text_of(version).text);
                self.save(&[RecordChange::Record(Arc::new(opened.clone())), ends.clone()]);
                let mut end = if stop == Stop::AfterOpenWrite {
                    self.fails()
                } else {
                    self.write(version)
                };
                end.opened = Some(opened);
                if let Some(after) = &mut end.after {
                    after.changes.push(ends);
                }
                end
            }
            (AcceptRemoval, By::Agent(_)) => self.sees(Vec::new()),
            (AcceptRemoval, By::User) => {
                self.store = None;
                if stop == Stop::AfterStoreChange {
                    return JobEnd {
                        apply_in_doubt: Some(TextHash::of("a text of another page")),
                        ..self.fails()
                    };
                }
                self.sees(vec![ends])
            }
            other => panic!("{other:?} is no answer about a page"),
        }
    }

    fn end(&mut self, hand: &Hand, work: &Work, ran: u64) -> Option<End> {
        if self.down {
            return None;
        }
        Some(match work {
            Work::Scan { .. } => listing(&Vec::from_iter(&self.file)),
            Work::Look(_) => sees_page(self.disk()),
            Work::LookSlot { .. } => End::LookSlot(SlotSeen::Empty),
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(9))),
            Work::SaveRecords(changes) => {
                self.save(changes);
                End::SaveRecords(Ok(()))
            }
            Work::Job(Job::Answer(Asked::Page(_), answer)) => {
                if self.how == How::Hangs && self.stop != Stop::Nowhere && ran < 12 {
                    return None;
                }
                let end = self.answered(answer);
                if self.down {
                    return None;
                }
                End::Job(Box::new(end))
            }
            Work::Job(Job::PageLost(_)) => {
                let changes = match self.store {
                    None => vec![RecordChange::EndNoFile(page())],
                    Some(now) if self.row != Some(row(now)) => {
                        vec![RecordChange::NoFile(row(now))]
                    }
                    Some(_) => Vec::new(),
                };
                End::Job(Box::new(self.sees(changes)))
            }
            Work::Job(Job::TakeIn(_)) => {
                let of_a_text =
                    |r: &FileRecord| r.refusal.as_ref().is_some_and(|x| x.saw.is_some());
                let refused = (self.record.as_ref()).filter(|r| r.only_refused() && of_a_text(r));
                let changes = match (&self.file, refused) {
                    _ if self.unreadable => Vec::new(),
                    (Some(text), _) => vec![RecordChange::Record(Arc::new(self.taken_in(text)))],
                    (None, Some(refused)) => vec![RecordChange::End {
                        file: refused.file.clone(),
                        page: refused.page.clone(),
                    }],
                    (None, None) => Vec::new(),
                };
                End::Job(Box::new(self.sees(changes)))
            }
            // The store has the text of the file.
            Work::Job(Job::WriteOut(_)) if self.file.is_some() => {
                assert!(
                    !self.refuses && !self.unreadable,
                    "a write over an unknown text"
                );
                let text = self.file.as_ref().expect("checked above");
                let same = RecordChange::Record(Arc::new(record(text)));
                End::Job(Box::new(self.sees(vec![same])))
            }
            Work::Job(Job::WriteOut(_)) => End::Job(Box::new(match self.store {
                Some(version) => {
                    assert_eq!(self.row, None, "nobody ordered a file\n{}", hand.table());
                    self.write(version)
                }
                None => JobEnd {
                    page_seen: Some(PageSeen {
                        page: page(),
                        absent: true,
                        damaged: None,
                    }),
                    ..self.sees(Vec::new())
                },
            })),
            _ => panic!("{work:?} runs"),
        })
    }
}

/// `n` seconds pass.
fn pass(world: &RefCell<World>, hand: &mut Hand, n: u64) {
    let until = hand.clock + n;
    goes_on(hand, until, |hand, work, ran| {
        world.borrow_mut().end(hand, work, ran)
    });
}

/// The state of the page that each open question names.
fn questions(hand: &Hand) -> Vec<Option<TextHash>> {
    let notices = hand.sync.notices();
    let asked = notices.iter().filter_map(|n| n.question.as_ref());
    asked
        .map(|q| {
            assert_eq!(q.asked, Asked::Page(page()));
            q.saw.page
        })
        .collect()
}

fn answer(choice: Choice, by: By, version: u64) -> Event {
    let saw = Versions {
        file: None,
        page: Some(state(version)),
    };
    Event::Answer(Asked::Page(page()), Answer { choice, saw, by })
}

fn an_answer_is_carried_out(choice: Choice, by: By, late: bool, stop: Stop, how: How) {
    let case = format!("{choice:?} by {by:?}, late {late}, stops {stop:?} {how:?}");
    let world = RefCell::new(World::new(stop, how));
    let mut hand = world.borrow_mut().start();
    pass(&world, &mut hand, 30);
    assert_eq!(questions(&hand), [Some(state(1))], "{case}");
    if late {
        world.borrow_mut().store = Some(2);
        hand.event(page_changed(2));
    }
    hand.event(answer(choice, by.clone(), 1));
    pass(&world, &mut hand, 60);
    if stop != Stop::Nowhere && how == How::Restarts {
        assert!(world.borrow().down, "{case}: no job ran");
        hand = world.borrow_mut().start();
        pass(&world, &mut hand, 60);
        assert_eq!(hand.started(GIVE_ANSWER), 0, "{case}");
    }

    let world = world.into_inner();
    let table = hand.table();
    assert_eq!(hand.sync.not_at_rest(), None, "{case}\n{table}");
    assert!(hand.sync.tried.is_empty(), "{case}: {:?}", hand.sync.tried);
    let version = if late { 2 } else { 1 };
    let forgotten = stop == Stop::BeforeEachStep && how == How::Restarts;
    let carried_out = !late && !forgotten && (choice == RewriteFromStore || by == By::User);
    if !carried_out {
        assert_eq!(questions(&hand), [Some(state(version))], "{case}\n{table}");
        assert_eq!(world.store, Some(version), "{case}");
        assert_eq!(world.file, None, "{case}");
        assert_eq!(world.row, Some(row(version)), "{case}");
        return;
    }
    assert_eq!(hand.sync.notices(), Vec::new(), "{case}\n{table}");
    assert_eq!(world.row, None, "{case}");
    if choice == RewriteFromStore {
        assert_eq!(world.store, Some(1), "{case}");
        assert_eq!(world.file, Some(text_of(1)), "{case}");
        let saved = world.record.as_deref();
        assert_eq!(saved, Some(&record(&text_of(1))), "{case}");
    } else {
        assert_eq!(world.store, None, "{case}");
        assert_eq!(world.file, None, "{case}");
        assert_eq!(world.record, None, "{case}");
    }
    if stop == Stop::Nowhere || stop == Stop::AfterOpenWrite && how != How::Restarts {
        assert_eq!(hand.started(GIVE_ANSWER), 1, "{case}");
    }
}

// All cases, not drawn ones: each answer, who gave it, if the page changed
// before it, and where and how its first job stops.
#[test]
fn an_answer_about_a_page_is_carried_out_once_or_asked_again() {
    for choice in [AcceptRemoval, RewriteFromStore] {
        for by in [By::User, By::Agent("a".into())] {
            for late in [false, true] {
                let deletes = choice == AcceptRemoval && by == By::User;
                let mut stops = vec![Stop::BeforeEachStep];
                if !late && choice == RewriteFromStore {
                    stops.push(Stop::AfterOpenWrite);
                }
                if !late && deletes {
                    stops.push(Stop::AfterStoreChange);
                }
                an_answer_is_carried_out(choice, by.clone(), late, Stop::Nowhere, How::Fails);
                for stop in stops {
                    for how in [How::Fails, How::Hangs, How::Restarts] {
                        an_answer_is_carried_out(choice, by.clone(), late, stop, how);
                    }
                }
            }
        }
    }
}

fn asks(world: &RefCell<World>) -> Hand {
    let mut hand = world.borrow_mut().start();
    pass(world, &mut hand, 30);
    assert_eq!(questions(&hand), [Some(state(1))]);
    hand
}

fn told_of_the_page(hand: &Hand) -> Vec<What> {
    let of_page = |n: &Notice| n.about == crate::notice::About::Page(page());
    let notices = hand.sync.notices();
    let told = notices.into_iter().filter(|n| of_page(n));
    told.filter(|n| n.question.is_none())
        .map(|n| n.what)
        .collect()
}

// All cases, not drawn ones: why no job can carry out the answer, and what ends
// its notice.
#[test]
fn an_answer_that_cannot_be_carried_out_says_why_beside_the_question() {
    let taken = Cause::PathTaken {
        by: PageId::parse("block:b").expect("an id"),
    };
    // `None`: the path holds a text that no listing shows.
    for cause in [Some(taken), Some(Cause::NoPath(no())), None] {
        for choice in [AcceptRemoval, RewriteFromStore] {
            for good_answer in [true, false] {
                let case = format!("{cause:?}, {choice:?}, good answer {good_answer}");
                let world = RefCell::new(World::new(Stop::Nowhere, How::Fails));
                let mut hand = asks(&world);
                hand.event(answer(choice, By::User, 1));
                let mut refused = world.borrow().sees(Vec::new());
                refused.refused = cause.clone();
                if cause.is_none() {
                    refused.seen = Some(DiskSeen::Text(shown("hidden", 5)));
                }
                hand.end(GIVE_ANSWER, End::Job(Box::new(refused)));
                pass(&world, &mut hand, 60);
                let told = told_of_the_page(&hand);
                match (&cause, &told[..]) {
                    (Some(cause), [What::Refused(told)]) => assert_eq!(told, cause, "{case}"),
                    (None, [What::Refused(Cause::NoPath(_))]) => {}
                    _ => panic!("{case}: {told:?}"),
                }
                assert_eq!(questions(&hand), [Some(state(1))], "{case}");
                assert_eq!(hand.started(GIVE_ANSWER), 1, "{case}");
                assert_eq!(hand.sync.not_at_rest(), None, "{case}");

                if good_answer {
                    hand.event(answer(RewriteFromStore, By::User, 1));
                } else {
                    world.borrow_mut().store = None;
                    hand.event(page_changed(2));
                }
                pass(&world, &mut hand, 60);
                assert_eq!(hand.sync.notices(), Vec::new(), "{case}");
                assert_eq!(world.borrow().file.is_some(), good_answer, "{case}");
            }
        }
    }
}

// All cases, not drawn ones: what the job saw in place of the path, and if the
// page changes before the next try.
#[test]
fn an_answer_whose_path_cannot_be_read_is_told_and_tried_again() {
    for seen in [DiskSeen::Unreadable(no()), DiskSeen::FolderNotPresent] {
        for changes in [false, true] {
            let case = format!("{seen:?}, changes {changes}");
            let unreadable = matches!(seen, DiskSeen::Unreadable(_));
            let world = RefCell::new(World::new(Stop::Nowhere, How::Fails));
            let mut hand = asks(&world);
            hand.event(answer(AcceptRemoval, By::User, 1));
            let mut end = world.borrow().sees(Vec::new());
            end.seen = Some(seen.clone());
            hand.end(GIVE_ANSWER, End::Job(Box::new(end)));
            // A vault that is not there is the one notice of all that fails.
            let vault = hand.sync.notices();
            let vault = vault.iter().any(|n| n.what == What::VaultNotThere);
            let told = told_of_the_page(&hand).len();
            assert_eq!(
                (vault, told),
                (!unreadable, usize::from(unreadable)),
                "{case}"
            );
            assert_eq!(hand.started(GIVE_ANSWER), 1, "{case}");
            if changes {
                hand.event(page_changed(2));
                assert_eq!(hand.started(GIVE_ANSWER), 2, "{case}\n{}", hand.table());
            }
            pass(&world, &mut hand, 60);
            assert_eq!(hand.started(GIVE_ANSWER), 2, "{case}");
            assert_eq!(world.borrow().store, None, "{case}");
            assert_eq!(told_of_the_page(&hand), [], "{case}");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum When {
    /// It waits for its next try.
    Before,
    /// The take-in runs that finds out what the file names.
    DuringTakeIn,
    After,
}

// All cases, not drawn ones: when the answer comes, if the file is refused, and
// if it goes again.
#[test]
fn an_answer_goes_when_a_file_names_the_page() {
    for when in [When::Before, When::DuringTakeIn, When::After] {
        for is_refused in [false, true] {
            for choice in [AcceptRemoval, RewriteFromStore] {
                let case = format!("{when:?}, refused {is_refused}, {choice:?}");
                let world = RefCell::new(World::new(Stop::BeforeEachStep, How::Fails));
                let mut hand = asks(&world);
                let given = usize::from(when == When::Before);
                if when == When::Before {
                    hand.event(answer(choice, By::User, 1));
                    let fails = world.borrow().fails();
                    hand.end(GIVE_ANSWER, End::Job(Box::new(fails)));
                }
                let text = shown("back", 7);
                world.borrow_mut().file = Some(text.clone());
                world.borrow_mut().refuses = is_refused;
                hand.event(Event::FileTouched(file()));
                let names = match when {
                    When::DuringTakeIn => Names::Page(None),
                    _ => Names::Page(Some(page())),
                };
                hand.end(
                    LOOK,
                    End::Look {
                        disk: DiskSeen::Text(text.clone()),
                        names: Some(names),
                    },
                );
                // Only a listed file is taken in.
                hand.end(SCAN, listing(&[&text]));
                if when == When::DuringTakeIn {
                    hand.event(answer(choice, By::User, 1));
                }
                let new = world.borrow().taken_in(&text);
                hand.end(TAKE_IN, saves(&text, new));
                if when == When::After {
                    hand.event(answer(choice, By::User, 1));
                }
                pass(&world, &mut hand, 60);
                assert_eq!(hand.started(GIVE_ANSWER), given, "{case}\n{}", hand.table());
                assert_eq!(hand.sync.not_at_rest(), None, "{case}\n{}", hand.table());
                assert_eq!(world.borrow().store, Some(1), "{case}");
                assert_eq!(world.borrow().file, Some(text), "{case}");
                let notices = hand.sync.notices();
                let without = |n: &Notice| matches!(n.what, What::NoFile(_));
                assert!(!notices.iter().any(without), "{case}: {notices:?}");
                assert_eq!(told_of_the_page(&hand), [], "{case}");

                if is_refused {
                    world.borrow_mut().file = None;
                    hand.event(Event::FileTouched(file()));
                    pass(&world, &mut hand, 60);
                    let table = hand.table();
                    assert_eq!(questions(&hand), [Some(state(1))], "{case}\n{table}");
                    assert_eq!(hand.started(GIVE_ANSWER), given, "{case}");
                    assert_eq!(hand.sync.not_at_rest(), None, "{case}");
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Went {
    Refused,
    Unreadable,
    RefusedThenUnreadable,
}

// All cases, not drawn ones: what kept the file from being taken in before the
// person removed it.
#[test]
fn a_page_that_stays_without_a_file_gets_none_when_a_file_that_names_it_goes() {
    for went in [Went::Refused, Went::Unreadable, Went::RefusedThenUnreadable] {
        let world = RefCell::new(World::new(Stop::Nowhere, How::Fails));
        let mut hand = asks(&world);
        let mut disk_changes = |file: Option<Shown>, refuses, unreadable| {
            {
                let mut world = world.borrow_mut();
                world.file = file;
                world.refuses = refuses;
                world.unreadable = unreadable;
            }
            hand.event(Event::FileTouched(self::file()));
            pass(&world, &mut hand, 60);
        };
        let bad = Some(shown("bad", 7));
        if went != Went::Unreadable {
            disk_changes(bad.clone(), true, false);
        }
        if went != Went::Refused {
            disk_changes(bad, false, true);
        }
        let had_record = world.borrow().record.is_some();
        assert_eq!(had_record, went != Went::Unreadable, "{went:?}");
        disk_changes(None, false, false);
        assert_eq!(
            hand.started(WRITE_OUT),
            0,
            "{went:?}: nobody ordered a file\n{}",
            hand.table()
        );
        assert_eq!(world.borrow().file, None, "{went:?}");
        assert_eq!(world.borrow().record, None, "{went:?}\n{}", hand.table());
        assert_eq!(questions(&hand), [Some(state(1))], "{went:?}");
        assert_eq!(hand.sync.not_at_rest(), None, "{went:?}\n{}", hand.table());
    }
}

// Example, not a PBT: a save by a delete and a create is one order of events.
#[test]
fn a_refused_file_that_is_away_for_a_moment_stays_refused() {
    for looked_again in [true, false] {
        refused_file_is_away(looked_again);
    }
}

/// Before Holon looked again after the notice, the notice goes and comes back.
fn refused_file_is_away(looked_again: bool) {
    let world = RefCell::new(World::new(Stop::Nowhere, How::Fails));
    let mut hand = asks(&world);
    let bad = Some(shown("bad", 7));
    world.borrow_mut().refuses = true;
    world.borrow_mut().file = bad.clone();
    hand.event(Event::FileTouched(file()));
    pass(&world, &mut hand, 60);
    let record = world.borrow().record.clone();
    assert!(record.as_ref().is_some_and(|r| r.only_refused()));
    if looked_again {
        hand.event(Event::FileTouched(file()));
        pass(&world, &mut hand, 1);
    }
    let (notices, take_ins) = (hand.sync.notices(), hand.started(TAKE_IN));

    world.borrow_mut().file = None;
    hand.event(Event::FileTouched(file()));
    pass(&world, &mut hand, 1);
    let seen = hand.sync.text_of(ON_DISK, file().as_str(), "seen");
    assert_eq!(seen.as_deref(), Some("gone"));
    if looked_again {
        assert_eq!(hand.sync.notices(), notices, "{}", hand.table());
    }
    world.borrow_mut().file = bad;
    hand.event(Event::FileTouched(file()));
    pass(&world, &mut hand, 60);
    assert_eq!(hand.sync.notices(), notices, "{}", hand.table());
    if looked_again {
        assert_eq!(hand.started(TAKE_IN), take_ins, "{}", hand.table());
    }
    assert_eq!(world.borrow().record, record);
    assert_eq!(hand.sync.not_at_rest(), None, "{}", hand.table());
}

// Example, not a PBT: one order of events. The test above is the opposite row.
#[test]
fn a_refusal_of_an_older_text_is_not_told_again_when_the_file_goes() {
    let world = RefCell::new(World::new(Stop::Nowhere, How::Fails));
    let mut hand = asks(&world);
    world.borrow_mut().refuses = true;
    world.borrow_mut().file = Some(shown("bad", 7));
    hand.event(Event::FileTouched(file()));
    pass(&world, &mut hand, 60);
    let is_told = |hand: &Hand| {
        let of_file = |n: &Notice| matches!(&n.about, About::File(f) if *f == file());
        hand.sync.notices().iter().any(of_file)
    };
    assert!(is_told(&hand), "{}", hand.table());

    for (now, seen) in [(Some(shown("newer", 8)), "newer"), (None, "gone")] {
        world.borrow_mut().file = now;
        hand.event(Event::FileTouched(file()));
        let until = hand.clock + 1;
        goes_on(&mut hand, until, |hand, work, ran| match work {
            Work::Job(Job::TakeIn(_)) => None,
            _ => world.borrow_mut().end(hand, work, ran),
        });
        let on_disk = hand.sync.text_of(ON_DISK, file().as_str(), "seen");
        assert_eq!(on_disk.as_deref() == Some("gone"), seen == "gone");
        assert!(!is_told(&hand), "{seen}: {}", hand.table());
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Gets {
    NewPage,
    /// The disk refused its first write.
    DiskRefused,
    /// A refused file with its name went before its first write.
    RefusedFileWent,
    Answered,
    CameBack,
}

// All cases, not drawn ones: why the page has no file, or got one again.
#[test]
fn a_page_that_may_have_a_file_is_written() {
    for gets in [
        Gets::NewPage,
        Gets::DiskRefused,
        Gets::RefusedFileWent,
        Gets::Answered,
        Gets::CameBack,
    ] {
        let mut world = World::new(Stop::Nowhere, How::Fails);
        let refusal = refused(&shown("bad", 7), None);
        match gets {
            Gets::Answered | Gets::CameBack => {}
            Gets::NewPage => world.row = None,
            Gets::RefusedFileWent => {
                world.row = None;
                world.record = Some(Arc::new(refusal));
            }
            Gets::DiskRefused => {
                world.row = None;
                let mut record = refusal;
                let told = record.refusal.as_mut().expect("a refusal");
                told.saw = None;
                told.cause = Cause::DiskRefuses(no());
                world.record = Some(Arc::new(record));
            }
        }
        let world = RefCell::new(world);
        let mut hand = world.borrow_mut().start();
        pass(&world, &mut hand, 30);
        match gets {
            Gets::Answered => {
                hand.event(answer(RewriteFromStore, By::User, 1));
                pass(&world, &mut hand, 60);
            }
            Gets::CameBack => {
                world.borrow_mut().file = Some(text_of(1));
                hand.event(Event::FileTouched(file()));
                pass(&world, &mut hand, 60);
            }
            _ => {}
        }
        let before = hand.started(WRITE_OUT);
        world.borrow_mut().store = Some(2);
        hand.event(page_changed(2));
        pass(&world, &mut hand, 60);
        assert!(
            hand.started(WRITE_OUT) > before,
            "{gets:?}: no write\n{}",
            hand.table()
        );
        assert!(world.borrow().file.is_some(), "{gets:?}");
        assert_eq!(world.borrow().row, None, "{gets:?}");
        assert_eq!(questions(&hand), [], "{gets:?}");
        assert_eq!(hand.sync.not_at_rest(), None, "{gets:?}\n{}", hand.table());
    }
}
