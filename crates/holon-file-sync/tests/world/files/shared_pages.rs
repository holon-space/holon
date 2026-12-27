//! A page with a document of its own and two pages below it, whose files go. A
//! file that is gone takes no page away from the others who share it.

use holon_file_sync::notice::About;
use holon_file_sync::notice::Answer;
use holon_file_sync::notice::By;
use holon_file_sync::notice::Choice;
use holon_file_sync::notice::What;
use proptest::prelude::*;

use super::super::endless::fixed_and_drawn;
use super::cases::ORDERS;
use super::*;

/// The top page of the share first.
const PAGES: [(&str, &str); 3] = [
    ("p3", "s.outline"),
    ("p4", "s/x.outline"),
    ("p5", "s/y.outline"),
];

/// The end of the job that takes the top page away.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Exit {
    Good,
    FailsOnce,
    FailsOften,
    FailsForEver,
    Refused,
    Hangs,
}

const EXITS: [Exit; 6] = [
    Exit::Good,
    Exit::FailsOnce,
    Exit::FailsOften,
    Exit::FailsForEver,
    Exit::Refused,
    Exit::Hangs,
];

impl Exit {
    fn ends_well(self) -> bool {
        matches!(self, Exit::Good | Exit::FailsOnce | Exit::FailsOften)
    }
}

#[derive(Debug, Clone)]
struct Goes {
    org: bool,
    order: &'static [usize],
    /// A line is written into the page below in Holon, so many calls before.
    typed: Option<usize>,
    exit: Exit,
    /// The files that go, in this order, and the calls after each.
    files: Vec<(usize, usize)>,
    /// The process ends so many calls later, and starts again.
    stop: Option<usize>,
    /// The last file is back so many calls after that.
    back: Option<usize>,
    /// It comes back with a new line.
    edited: bool,
}

fn stays(files: &Files) -> Vec<(About, usize)> {
    let notices = files.seen().notices.into_iter();
    notices
        .filter_map(|notice| match notice.what {
            What::SharedStays { pages } => Some((notice.about, pages)),
            _ => None,
        })
        .collect()
}

/// The world with the share, at rest.
fn shared(org: bool, order: &[usize]) -> Files {
    let mut files = Files::new(org, order);
    files.start();
    files.rest().unwrap_or_else(|why| panic!("{why:?}"));
    files.step(Step::NewPage("s"));
    files.rest().unwrap_or_else(|why| panic!("{why:?}"));
    files.store.shares(&EntityUri::block("p3"));
    files.step(Step::NewPageBelow("p3", "x", 0));
    files.step(Step::NewPageBelow("p3", "y", 0));
    files.rest().unwrap_or_else(|why| panic!("{why:?}"));
    let before = files.store_view();
    for (page, file) in PAGES {
        assert!(
            before.contains_key(page) && files.disk.text(file).is_some(),
            "{page} at {file}"
        );
    }
    files
}

/// A share that left owes nothing, also when each document is saved once more.
fn rests_after_the_share(files: &mut Files) -> Result<(), String> {
    if files.store.mem.share.is_some() {
        return Ok(());
    }
    for again in [false, true] {
        if again {
            let pages = files.store.mem.pages();
            files.tell(Event::FeedRestarted { pages });
            files.pass(REST);
        }
        if let Some(owed) = files.core.as_ref().unwrap().not_at_rest() {
            let trace = files.trace.join("\n");
            return Err(format!(
                "no rest, the feed started again: {again}: {owed}\n{trace}"
            ));
        }
    }
    Ok(())
}

/// The most calls of a write that began before Holon saw that the file of the
/// top page is gone.
const CALLS_OF_A_WRITE: usize = 10;

/// The file of the top page went, and the one of a page below before it. From
/// the take-in of the top page on, Holon knows that the pages below go too.
fn no_file_beside_the_exit(files: &mut Files, below: &str) -> Result<(), String> {
    let from = files.trace.len();
    let went = (files.trace.iter())
        .rposition(|line| line.contains("STEP DeleteFile(\"s.outline\")"))
        .expect("the file of the top page went");
    let mut since = 0;
    let mut told = stays(files);
    for _ in 0..100 {
        let had = files.disk.text(below).is_some();
        let mut lines = files.trace[went..].iter();
        let knows = lines.any(|line| line.contains("-> TakeIn(FileKey(\"s.outline\"))"));
        files.step(Step::Go(1));
        let now = stays(files);
        if knows && let Some(new) = now.iter().find(|notice| !told.contains(notice)) {
            let trace = files.trace.join("\n");
            return Err(format!(
                "told to stay while its share leaves: {new:?}\n{trace}"
            ));
        }
        told = now;
        let mut lines = files.trace[from..].iter();
        let looked = lines.any(|line| line.contains("Read of") && line.contains("\"s.outline\""));
        since += usize::from(looked);
        if since > CALLS_OF_A_WRITE && !had && files.disk.text(below).is_some() {
            let trace = files.trace.join("\n");
            return Err(format!(
                "{below} is written while its share leaves\n{trace}"
            ));
        }
    }
    Ok(())
}

impl Goes {
    fn run(&self) -> Result<(), String> {
        let mut files = shared(self.org, self.order);
        if let Some(calls) = self.typed {
            files.step(Step::Holon("p4", Op::Add, 0));
            files.step(Step::Go(calls));
        }
        let before = files.store_view();
        files.store.top_is_refused = self.exit == Exit::Refused;
        files.store.exit_hangs = self.exit == Exit::Hangs;
        files.store.exits_that_fail = match self.exit {
            Exit::Good | Exit::Refused | Exit::Hangs => 0,
            Exit::FailsOnce => 1,
            Exit::FailsOften => 4,
            Exit::FailsForEver => usize::MAX,
        };

        for &(at, calls) in &self.files {
            files.step(Step::DeleteFile(PAGES[at].1));
            files.step(Step::Go(calls));
        }
        let whole =
            self.files.len() == PAGES.len() && self.files.iter().all(|(_, calls)| *calls == 0);
        if whole && self.exit == Exit::Good && self.stop.is_none() && self.back.is_none() {
            for _ in 0..100 {
                files.step(Step::Go(1));
                if let Some((page, _)) = PAGES
                    .iter()
                    .find(|(_, file)| files.disk.text(file).is_some())
                {
                    let trace = files.trace.join("\n");
                    return Err(format!(
                        "{page} leaves with its share, and it got a file\n{trace}"
                    ));
                }
            }
        }
        if self.files.len() == 2 && self.files[1] == (0, 0) && self.exit == Exit::Good {
            no_file_beside_the_exit(&mut files, PAGES[self.files[0].0].1)?;
        }
        if let Some(calls) = self.stop {
            files.step(Step::Go(calls));
            files.step(Step::Crash(0));
        }
        if let Some(calls) = self.back {
            files.step(Step::Go(calls));
            files.step(Step::BringBack);
            let file = PAGES[self.files.last().expect("a file went").0].1;
            if self.edited && files.disk.text(file).is_some() {
                let words = |files: &Files| words_in(files.disk.text(file).expect("it is back"));
                let had = words(&files);
                files.step(Step::Edit(file, Op::Add, 0));
                let new = words(&files)
                    .difference(&had)
                    .next()
                    .expect("a new word")
                    .clone();
                files.pass(REST);
                let seen = files.seen();
                let store = files.store_view().into_values().flatten();
                let in_files = files.page_files().into_iter();
                // UNSENT1987: a word that was in the store may go with its
                // share, as before (holon-work#2178). SHAREBACK1987: each other
                // word stays.
                let in_time = files.store.mem.share.is_none()
                    && files.store.left_with_the_share.contains(&new);
                let mut texts = (store.map(|line| line.text))
                    .chain(in_files.filter_map(|name| files.disk.text(&name).map(String::from)))
                    .chain((seen.notices.iter()).filter_map(|n| files.text_of_copy(n)));
                if !in_time && !texts.any(|text| text.contains(&new)) {
                    let trace = files.trace.join("\n");
                    return Err(format!("{new} went, and no notice names a copy\n{trace}"));
                }
                return rests_after_the_share(&mut files);
            }
        }
        files.pass(REST);
        let wrong = self.removes_when_asked(&mut files);
        let wrong = wrong.and_then(|()| self.wrong(&mut files, &before));
        let wrong = wrong.and_then(|()| rests_after_the_share(&mut files));
        let trace = files.trace.join("\n");
        wrong.map_err(|why| format!("{why}\n{:#?}\n{trace}", files.seen().notices))
    }

    /// The file went before the new line of Holon was in it, so the person is
    /// asked. "Delete it" takes a shared page from nobody: its file comes back.
    fn removes_when_asked(&self, files: &mut Files) -> Result<(), String> {
        let mut notices = files.seen().notices.into_iter();
        let Some(notice) =
            notices.find(|notice| notice.what == What::NoFile(WhyNoFile::GoneWithNews))
        else {
            return Ok(());
        };
        let can_ask = self.typed.is_some()
            && self.files.iter().any(|(at, _)| *at == 1)
            && notice.about == About::Page(EntityUri::block("p4"));
        let Some(question) = notice.question.filter(|_| can_ask) else {
            return Err("a needless question, or a notice without one".into());
        };
        files.tell(Event::Answer(
            question.asked,
            Answer {
                choice: Choice::AcceptRemoval,
                saw: question.saw,
                by: By::User,
            },
        ));
        files.pass(REST);
        Ok(())
    }

    fn wrong(&self, files: &mut Files, before: &View) -> Result<(), String> {
        let tries = files.store.refused_for_the_share;
        files.pass(REST);
        let again = files.store.refused_for_the_share - tries;
        if again > 0 {
            return Err(format!("{again} more tries at rest"));
        }
        let (store, shown) = (files.store_view(), files.files_view());
        let went = |at: usize| self.files.iter().any(|(gone, _)| *gone == at);
        let left = files.store.mem.share.is_none();
        let can_leave = went(0) && self.exit.ends_well();
        if left && !can_leave || !left && can_leave && self.back.is_none() {
            return Err(format!("the share left: {left}"));
        }
        for (at, (page, file)) in PAGES.into_iter().enumerate() {
            let texts = |view: &View| {
                view[page]
                    .iter()
                    .map(|line| line.text.clone())
                    .collect::<Vec<_>>()
            };
            let is_back = self.back.is_some() && self.files.last().is_some_and(|(of, _)| *of == at);
            // Its file came back after the share left, so it is an ordinary
            // page.
            if left && is_back && store.contains_key(page) {
                if texts(&store) != texts(before) || !shown.contains_key(page) {
                    return Err(format!("{page} is back without its text"));
                }
                continue;
            }
            if store.contains_key(page) == left {
                return Err(format!(
                    "{page} is in the store: {}, the share left: {left}",
                    !left
                ));
            }
            let has_file = files.disk.text(file).is_some();
            let top_is_owed = at == 0 && !self.exit.ends_well() && went(0);
            if has_file == left && !top_is_owed {
                return Err(format!(
                    "{page} has its file: {has_file}, the share left: {left}"
                ));
            }
            if !left && texts(&store) != texts(before) || has_file && !shown.contains_key(page) {
                return Err(format!("{page} has another text"));
            }
        }
        let told = stays(files);
        let expected = self.files.iter().filter(|(at, _)| *at != 0).count();
        let right = match &told[..] {
            [] => left || expected == 0 || self.stop.is_some() || self.back.is_some(),
            [(About::Page(page), pages)] => {
                let stood = self.stop.is_some() || self.back.is_some();
                !left
                    && store.contains_key(page.id())
                    && (*pages == expected || stood && *pages < expected)
            }
            _ => false,
        };
        if !right {
            return Err(format!(
                "told {told:?}, {expected} files went from pages that stay"
            ));
        }
        if let Some((about, pages)) = told.into_iter().next() {
            files.tell(Event::Close(
                about.clone(),
                What::SharedStays { pages: pages + 1 },
            ));
            if stays(files).is_empty() {
                return Err("a notice that nobody read is closed".into());
            }
            files.tell(Event::Close(about, What::SharedStays { pages }));
            if !stays(files).is_empty() {
                return Err("the notice was read, and it stands".into());
            }
        }
        Ok(())
    }
}

fn drawn(back: impl Strategy<Value = Option<usize>>, edited: bool) -> impl Strategy<Value = Goes> {
    let files = prop::sample::subsequence(vec![0, 1, 2], 1..=3)
        .prop_shuffle()
        .prop_flat_map(|files| {
            let calls = prop_oneof![Just(0), 0..30_usize];
            files
                .into_iter()
                .map(|at| (Just(at), calls.clone()))
                .collect::<Vec<_>>()
        });
    let drawn = (
        any::<bool>(),
        prop::sample::select(&ORDERS[..]),
        prop::option::weighted(0.3, 0..30_usize),
        prop::sample::select(&EXITS[..]),
        files,
        prop::option::weighted(0.3, 0..=60_usize),
        back,
    );
    drawn.prop_map(move |(org, order, typed, exit, files, stop, back)| Goes {
        org,
        order,
        typed,
        exit,
        files,
        stop,
        back,
        edited,
    })
}

/// Assures that a page of a share stays in its document when its file goes,
/// gets the file again after one try and is told once; that a page below waits
/// for the end of the top page, each end of it, and not longer.
#[test]
fn files_a_shared_page_whose_file_goes_stays_for_the_others() {
    let mut fixed = Vec::new();
    for org in [false, true] {
        let mut add = |exit, files: &[(usize, usize)], stop, back| {
            let files = files.to_vec();
            fixed.push(Goes {
                org,
                order: ORDERS[0],
                typed: None,
                exit,
                files,
                stop,
                back,
                edited: false,
            });
        };
        let below_first = [(1, 0), (2, 0), (0, 0)];
        for exit in EXITS {
            for files in [
                &[(0, 0), (1, 0), (2, 0)][..],
                &below_first,
                &[(1, 0)],
                &[(0, 0)],
            ] {
                add(exit, files, None, None);
            }
            for calls in [0, 5, 10, 20, 40] {
                add(exit, &below_first, Some(calls), None);
            }
            // The file of the top page goes after the page below was refused.
            for calls in (0..60).step_by(3) {
                add(exit, &[(1, calls), (0, 0)], None, None);
            }
        }
        for calls in (0..60).step_by(6) {
            for files in [[(0, 0), (1, 0)], [(1, 0), (0, 0)]] {
                add(Exit::Good, &files, None, Some(calls));
            }
        }
    }
    fixed_and_drawn(
        fixed,
        &drawn(prop::option::weighted(0.3, 0..=60_usize), false),
        Goes::run,
    );
}

/// Assures that a new line in a file that comes back while its share leaves is
/// in the store, in a page file or in a copy that a notice names. It may go
/// only when the share left and the line was in the store before.
#[test]
fn files_a_file_of_a_share_that_comes_back_with_a_new_line_keeps_it() {
    let mut fixed = Vec::new();
    for org in [false, true] {
        for calls in (0..60).step_by(6) {
            for files in [[(0, 0), (1, 0)], [(1, 0), (0, 0)]] {
                fixed.push(Goes {
                    org,
                    order: ORDERS[0],
                    typed: None,
                    exit: Exit::Good,
                    files: files.to_vec(),
                    stop: None,
                    back: Some(calls),
                    edited: true,
                });
            }
        }
    }
    fixed_and_drawn(
        fixed,
        &drawn((0..=60_usize).prop_map(Some), true),
        Goes::run,
    );
}

/// Assures that the core comes to rest when a share leaves with a change whose
/// save did not land before.
#[test]
fn files_a_change_just_before_its_share_leaves_is_not_saved_for_ever() {
    let mut fixed = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            fixed.extend((0..30).step_by(2).map(|calls| Goes {
                org,
                order,
                typed: Some(calls),
                exit: Exit::Good,
                files: vec![(0, 0)],
                stop: None,
                back: None,
                edited: false,
            }));
            // The file of the page with the change goes too, or alone.
            for files in [vec![(1, 0)], vec![(1, 0), (0, 0)], vec![(1, 60), (0, 0)]] {
                fixed.extend([Exit::Good, Exit::FailsForEver].map(|exit| Goes {
                    org,
                    order,
                    typed: Some(0),
                    exit,
                    files: files.clone(),
                    stop: None,
                    back: None,
                    edited: false,
                }));
            }
        }
    }
    fixed_and_drawn(fixed, &drawn(Just(None), false), Goes::run);
}

/// Assures that a page below gets no file and no notice that it stays while its
/// share leaves, also when its own job stands before the store as the file of
/// the top page goes.
#[test]
fn files_a_page_below_is_refused_while_the_top_of_its_share_leaves() {
    for calls in 0..30 {
        let mut files = shared(false, ORDERS[0]);
        files.step(Step::DeleteFile("s/x.outline"));
        files.until_landing().expect("the page below goes");
        files.held = files.landing();
        files.step(Step::DeleteFile("s.outline"));
        files.step(Step::Go(calls));
        files.held = None;
        if let Err(why) = no_file_beside_the_exit(&mut files, "s/x.outline") {
            panic!("after {calls} calls: {why}");
        }
        files.pass(REST);
        let trace = files.trace.join("\n");
        assert!(
            !files.store_view().contains_key("p3"),
            "after {calls} calls the share stays\n{trace}"
        );
        assert_eq!(files.disk.text("s/x.outline"), None, "{trace}");
    }
}

/// Assures that a page below gets its file when the one of the top page went
/// with all other files: such a top does not leave, so nobody waits for it.
#[test]
fn files_a_page_of_a_share_does_not_wait_for_a_top_that_went_with_all_files() {
    let mut files = shared(false, ORDERS[0]);
    files.step(Step::AllGo);
    files.pass(REST);
    for name in ["a.outline", "s/x.outline"] {
        let lost = files.lost.iter().rfind(|(at, _)| at == name);
        let (name, text) = lost.expect("it went").clone();
        files.bring_back(&name, &text).expect("its path is free");
    }
    files.pass(REST);
    assert!(files.store_view().contains_key("p3"), "the top page stays");
    assert_eq!(files.disk.text("s.outline"), None);
    files.step(Step::DeleteFile("s/x.outline"));
    files.pass(REST);
    let trace = files.trace.join("\n");
    assert!(files.store_view().contains_key("p4"), "{trace}");
    assert!(files.disk.text("s/x.outline").is_some(), "{trace}");
    let page = About::Page(EntityUri::block("p4"));
    assert_eq!(stays(&files), [(page, 1)], "{trace}");
}
