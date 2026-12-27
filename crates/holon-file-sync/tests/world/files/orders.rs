//! The orders in which the app lost a text before this core: what makes each of
//! them, and their fixed cases.

use super::cases::came;
use super::cases::carry;
use super::cases::changes_in_holon;
use super::cases::each_step_did;
use super::cases::in_orders;
use super::cases::with_orders;
use super::check::Case;
use super::check::Red;
use super::check::Stats;
use super::*;

const PATH_TAKEN: &str = "a file took the path of a renamed one before a look";
const DELETED_IN_A_WRITE: &str = "a line was deleted in a file whose write has two steps";
const DELETED_AFTER_A_STOP: &str =
    "a line that Holon moved stood in its other file at a stop and was deleted there";
const CUT_AFTER_A_STOP: &str =
    "a line that Holon moved stood in its other file at a stop and was cut there";
const PASTED_MOVED_DELETED: &str = "Holon moved and deleted a line that a person pasted";
const RENAMED_IN_A_WRITE: &str = "a file got another name while a write of it ran";
const MOVED_BEFORE_A_RENAME: &str =
    "a file got another name while it showed a line that Holon moved away";

const LOST_THE_LAST_MOVE: &str =
    "a stop lost the last move of a line, and a file shows it on the page before";
const STANDS_WHERE_IT_WENT: &str =
    "a person deleted a line where Holon had moved it from, and another file showed it";
const MOVED_TWICE_THEN_CUT: &str = "Holon moved a line over a page to a third one and stopped before a file had it, and a person moved it to the page between";

pub(super) const GOES_BESIDE_UNREAD: &str =
    "a file went or got another name while nobody could read another one";

/// What the steps so far did to the lines and paths, by the ids of the lines.
#[derive(Default)]
pub struct Before {
    moved: BTreeSet<String>,
    pasted: BTreeSet<String>,
    /// Of `moved`: another file than the one of their page showed them at the
    /// last stop.
    stopped: BTreeSet<String>,
    left: BTreeSet<String>,
    /// The pages that Holon moved each line over, from the first one on.
    way: BTreeMap<String, Vec<String>>,
    /// The last three pages of the way of a line, when Holon stopped while only
    /// the file of the first one showed the line.
    unwritten: BTreeMap<String, [String; 3]>,
    /// Each page that Holon moved a line away from, with the line, while the
    /// file of the page has shown it ever since.
    still_in: BTreeSet<(String, String)>,
}

/// The last two moves of a line over three pages.
fn two_moves(way: &[String]) -> Option<[String; 3]> {
    match way {
        [.., first, between, last] if first != last => {
            Some([first, between, last].map(String::clone))
        }
        [first, last] => planted_faults::fault!(
            "holon-file-sync::the-judge-permits-a-double-after-one-move",
            None,
            Some([first, last, last].map(String::clone))
        ),
        _ => None,
    }
}

pub struct Met {
    whats: Vec<&'static str>,
    /// The page of each line in the store, and the pages whose files show it.
    views: Option<[BTreeSet<(String, String)>; 2]>,
}

fn places(view: &View) -> BTreeSet<(String, String)> {
    (view.iter())
        .flat_map(|(page, lines)| {
            let ids = lines.iter().filter_map(|l| l.id.clone());
            ids.map(|id| (page.clone(), id))
        })
        .collect()
}

impl Files {
    pub fn pasted_and_moved(&self) -> BTreeSet<String> {
        &self.orders.pasted & &self.orders.moved
    }

    /// The last page of the way that the store or a file still has the line on,
    /// when a stop lost the moves behind it.
    fn last_moves_were_lost(&mut self, places: [&BTreeSet<(String, String)>; 2]) -> bool {
        let mut lost = Vec::new();
        for (id, way) in &self.orders.way {
            let has = |page: &&String| {
                let place = ((*page).clone(), id.clone());
                places.iter().any(|there| there.contains(&place))
            };
            if let Some(at) = way.iter().rposition(|page| has(&page))
                && at > 0
                && at + 1 < way.len()
            {
                lost.push((id.clone(), way[at].clone()));
            }
        }
        let [store, files] = [self.store_view(), self.files_view()];
        for (id, page) in &lost {
            let mut lines = store.values().chain(files.values()).flatten();
            let line = lines.find(|l| l.id.as_ref() == Some(id));
            self.ledger
                .move_was_lost(line.expect("a line of a view"), page);
        }
        !lost.is_empty()
    }

    fn both_places(&self) -> [BTreeSet<(String, String)>; 2] {
        [places(&self.store_view()), places(&self.files_view())]
    }

    /// Before the step.
    pub fn orders_before(&self, step: Step, first: &str, second: &str) -> Met {
        let is_written = |name: &str| {
            self.hub.any_open(
                |call| matches!(call, Call::Change(change, _) if change.path().as_str() == name),
            )
        };
        let moves_lines = matches!(
            step,
            Step::Move { .. }
                | Step::Carry(_)
                | Step::Holon(_, Op::Delete, _)
                | Step::Edit(_, Op::Delete, _)
                | Step::Rename(..)
                | Step::Crash(_)
        );
        let views = moves_lines.then(|| self.both_places());
        let mut whats = Vec::new();
        let taken = match step {
            Step::NewFile(..) => first,
            Step::Rename(..) => second,
            _ => "",
        };
        if self.orders.left.contains(taken)
            && self.disk.text(taken).is_none()
            && self.touched.iter().any(|file| file.as_str() == taken)
        {
            whats.push(PATH_TAKEN);
        }
        let goes = matches!(step, Step::DeleteFile(_) | Step::Rename(..));
        if goes && self.ledger.unreadable.iter().any(|file| file != first) {
            whats.push(GOES_BESIDE_UNREAD);
        }
        match step {
            Step::Edit(_, Op::Delete, _) if self.disk.no_swap && is_written(first) => {
                whats.push(DELETED_IN_A_WRITE);
            }
            Step::Rename(..) => {
                if is_written(first) {
                    whats.push(RENAMED_IN_A_WRITE);
                }
                let page = self.page_at(first);
                let [store, files] = views.as_ref().expect("a rename has its views");
                let moved_away = |(at, id): &(String, String)| {
                    Some(at) == page.as_ref()
                        && self.orders.moved.contains(id)
                        && !store.contains(&(at.clone(), id.clone()))
                };
                if files.iter().any(moved_away) {
                    whats.push(MOVED_BEFORE_A_RENAME);
                }
            }
            _ => {}
        }
        Met { whats, views }
    }

    /// A line that a git switch brings back into its old file is no unwritten
    /// one.
    pub fn old_files_that_were_written(&mut self) {
        if !self.orders.still_in.is_empty() {
            let shown = places(&self.files_view());
            planted_faults::fault!(
                "holon-file-sync::the-judge-permits-a-double-after-the-old-file-was-written",
                self.orders.still_in.retain(|place| shown.contains(place)),
                ()
            );
        }
    }

    /// After a step that did something.
    pub fn orders_after(&mut self, step: Step, first: &str, met: Met) {
        let Met { mut whats, views } = met;
        if let Step::Rename(..) = step {
            self.orders.left.insert(first.into());
        }
        self.old_files_that_were_written();
        if let Some([store, files]) = views {
            let [store_now, files_now] = self.both_places();
            let ids = |a: &BTreeSet<(String, String)>, b: &BTreeSet<(String, String)>| {
                BTreeSet::from_iter(a.difference(b).map(|(_, id)| id.clone()))
            };
            let gone = ids(&files, &files_now);
            let from_a_stop = !gone.is_disjoint(&self.orders.stopped);
            match step {
                Step::Move { .. } => {
                    self.orders.moved.extend(ids(&store_now, &store));
                    for (page, id) in store_now.difference(&store) {
                        let (from, _) = (store.iter().find(|(_, was)| was == id))
                            .expect("a moved line stood in the store");
                        let way = self.orders.way.entry(id.clone()).or_default();
                        if way.last() != Some(from) {
                            *way = vec![from.clone()];
                        }
                        way.push(page.clone());
                        self.orders.still_in.remove(&(page.clone(), id.clone()));
                        let left = (from.clone(), id.clone());
                        if files_now.contains(&left) {
                            self.orders.still_in.insert(left);
                        }
                    }
                }
                Step::Carry(_) => {
                    self.orders.pasted.extend(ids(&files_now, &files));
                    whats.extend(from_a_stop.then_some(CUT_AFTER_A_STOP));
                    for (cut, id) in files.difference(&files_now) {
                        let moved_here =
                            (self.orders.way.get(id)).is_some_and(|way| way[1..].contains(cut));
                        let pastes = files_now
                            .difference(&files)
                            .filter(|(_, there)| there == id);
                        for (to, _) in pastes.filter(|_| moved_here) {
                            let olds = self.orders.still_in.iter().filter(|(_, there)| there == id);
                            self.ledger
                                .cut_before_its_old_file
                                .extend(olds.map(|(old, _)| [id.clone(), old.clone(), to.clone()]));
                        }
                        let news = store.iter().filter(|(page, there)| {
                            let unwritten = planted_faults::fault!(
                                "holon-file-sync::the-judge-permits-a-double-after-the-new-file-was-written",
                                !files.contains(&(page.clone(), id.clone())),
                                true
                            );
                            there == id && page != cut && unwritten
                        });
                        for (new, _) in news {
                            let pastes = files_now.difference(&files);
                            let pastes = pastes.filter(|(to, there)| there == id && to != new);
                            self.ledger.cut_before_its_old_file.extend(
                                pastes.map(|(to, _)| [id.clone(), new.clone(), to.clone()]),
                            );
                        }
                    }
                    for (id, [first, between, last]) in &self.orders.unwritten {
                        let shown = |files: &BTreeSet<(String, String)>, page: &String| {
                            files.contains(&(page.clone(), id.clone()))
                        };
                        if shown(&files, first)
                            && !shown(&files_now, first)
                            && !shown(&files, between)
                            && shown(&files_now, between)
                        {
                            whats.push(MOVED_TWICE_THEN_CUT);
                            let pages = [between.clone(), last.clone()];
                            self.ledger.cut_into_between.insert(id.clone(), pages);
                        }
                    }
                }
                Step::Edit(..) => {
                    whats.extend(from_a_stop.then_some(DELETED_AFTER_A_STOP));
                    for (cut, id) in files.difference(&files_now) {
                        let moved_here =
                            (self.orders.way.get(id)).is_some_and(|way| way[1..].contains(cut));
                        let olds = self.orders.still_in.iter();
                        let olds = olds.filter(|(_, there)| moved_here && there == id);
                        (self.ledger.deleted_before_its_old_file)
                            .extend(olds.map(|(old, _)| [id.clone(), old.clone()]));
                    }
                    for id in &gone {
                        let shown = files_now.iter().any(|(_, there)| there == id);
                        if shown && self.orders.moved.contains(id) {
                            self.ledger.deleted_where_it_left.insert(id.clone());
                            whats.push(STANDS_WHERE_IT_WENT);
                        } else {
                            self.ledger.deleted_where_it_left.remove(id);
                        }
                    }
                }
                Step::Holon(..) => {
                    let deleted = ids(&store, &store_now);
                    let orders = &self.orders;
                    let both =
                        |id: &String| orders.moved.contains(id) && orders.pasted.contains(id);
                    whats.extend(deleted.iter().any(both).then_some(PASTED_MOVED_DELETED));
                }
                Step::Crash(_) => {
                    let lost = self.last_moves_were_lost([&store_now, &files_now]);
                    whats.extend(lost.then_some(LOST_THE_LAST_MOVE));
                    let other = ids(&files_now, &store_now);
                    self.orders.stopped = other.intersection(&self.orders.moved).cloned().collect();
                    let unwritten = |(id, way): (&String, &Vec<String>)| {
                        let pages = two_moves(way)?;
                        let shows = files_now.iter().filter(|(_, shown)| shown == id);
                        (store_now.contains(&(pages[2].clone(), id.clone()))
                            && shows.map(|(page, _)| page).eq([&pages[0]]))
                        .then(|| (id.clone(), pages))
                    };
                    self.orders.unwritten = self.orders.way.iter().filter_map(unwritten).collect();
                }
                _ => {}
            }
        }
        for what in whats {
            *self.done.entry(what.into()).or_default() += 1;
        }
    }
}

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";
const D: &str = "d.outline";

const fn to_page(page: &'static str, at: usize, to: &'static str, to_at: usize) -> Step {
    Step::Move {
        page,
        at,
        to,
        to_at,
    }
}

/// C40 and C49, RENAMECHAIN: the path of a renamed file is taken by a new file,
/// by a file of a page, or by the file of the other page, at each point of the
/// open writes of both pages and of the first look.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_the_path_of_a_renamed_file_is_taken_at_each_point() {
    let mut cases = Vec::new();
    for go in 0..=14 {
        for taken in [
            Step::NewFile(B, None),
            Step::NewFile(B, Some("n1")),
            Step::Rename(A, B),
        ] {
            let rename = Step::Rename(B, C);
            cases.push(vec![
                Step::Holon("p1", Op::Append, 0),
                Step::Holon("p2", Op::Append, 0),
                Step::Go(go),
                rename,
                taken,
            ]);
            cases.push(vec![
                Step::Holon("p2", Op::Append, 0),
                rename,
                Step::Go(go),
                taken,
            ]);
        }
    }
    came(&in_orders(cases, 3), &[PATH_TAKEN]);
}

/// C41: on a disk without an exchange, a person deletes a line at each point of
/// a write.
#[test]
fn files_a_line_is_deleted_during_a_write_without_an_exchange() {
    let mut cases = Vec::new();
    for go in 0..=16 {
        for (holon, at) in [(0, 0), (0, 1), (2, 1)] {
            cases.push(vec![
                Step::NoSwap,
                Step::Holon("p1", Op::Append, holon),
                Step::Go(go),
                Step::Edit(A, Op::Delete, at),
            ]);
        }
    }
    let stats = in_orders(cases, 3);
    came(&stats, &[DELETED_IN_A_WRITE]);
    assert!(stats.compared.times(super::judge::DELETION_CAME_OFF) > 0);
    assert!(stats.compared.times(super::judge::BELOW_A_TYPED_WORD) > 0);
}

/// C44 (OTHEROPEN1987) and C46 (L128): Holon moves a line over two pages, or
/// over one, and stops at each point of the writes. Then a person deletes the
/// line in the file that still shows it, or cuts it there.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_a_moved_line_goes_from_its_other_file_after_a_stop() {
    let mut cases = Vec::new();
    for go in 0..=16 {
        for older in 0..2 {
            let one = [to_page("p1", 0, "p2", 2), Step::Go(go), Step::Crash(older)];
            let two = [
                Step::NewPage("c"),
                Step::Rest,
                to_page("p1", 0, "p2", 2),
                Step::Go(go),
                to_page("p2", 3, "p3", 0),
                Step::Go(go % 5),
                Step::Crash(older),
            ];
            for then in [
                Step::Edit(A, Op::Delete, 0),
                Step::Edit(B, Op::Delete, 3),
                Step::Carry(carry(A, 0, B, CarryWhat::CutAlone)),
                Step::Carry(carry(B, 3, A, CarryWhat::CutAlone)),
            ] {
                cases.push([&one[..], &[then]].concat());
                cases.push([&two[..], &[then]].concat());
            }
            let third = Step::Carry(carry(B, 3, C, CarryWhat::CutAlone));
            cases.push([&two[..], &[third]].concat());
            let once = [&[Step::NewPage("c"), Step::Rest], &one[..], &[third]];
            cases.push(once.concat());
        }
    }
    let stats = in_orders(cases, 2);
    came(
        &stats,
        &[
            DELETED_AFTER_A_STOP,
            CUT_AFTER_A_STOP,
            MOVED_TWICE_THEN_CUT,
            LOST_THE_LAST_MOVE,
            STANDS_WHERE_IT_WENT,
        ],
    );
    assert_eq!(stats.times_excused(super::judge::TWICE_AFTER_TWO_MOVES), 0);
}

/// Holon moved a line, and its old file still shows it. A person cuts it out of
/// the new file at each point, and may paste it into a third one.
#[test]
fn files_a_moved_line_is_cut_before_its_old_file_is_written() {
    let mut cases = Vec::new();
    for go in 0..=16 {
        let begin = [
            Step::NewPage("c"),
            Step::Rest,
            to_page("p1", 0, "p2", 2),
            Step::Go(go),
        ];
        for what in [CarryWhat::CutAlone, CarryWhat::Copy] {
            let third = Step::Carry(carry(B, 3, C, what));
            cases.push([&begin[..], &[third]].concat());
            cases.push([&begin[..], &[Step::Edit(A, Op::Append, 0), third]].concat());
            let unread = [
                Step::Readable(A, false),
                third,
                Step::Go(8),
                Step::Readable(A, true),
            ];
            cases.push([&begin[..], &unread].concat());
        }
        cases.push([&begin[..], &[Step::Edit(B, Op::Delete, 3)]].concat());
    }
    let stats = in_orders(cases, 2);
    assert!(stats.times_excused(super::judge::TWICE_BEFORE_THE_OLD_FILE) > 0);
    assert!(stats.times_excused(super::judge::DELETED_BEFORE_THE_OLD_FILE) > 0);
}

/// The store lost a change, and a write of the texts before the stop is open. A
/// line that only this write would bring into the file was deleted by nobody,
/// also when another program made the file of a new page.
#[test]
fn files_a_lost_write_deletes_no_line_that_the_file_never_had() {
    let mut cases = Vec::new();
    for go in 0..=16 {
        for older in 1..=2 {
            let two = [
                Step::Holon("p1", Op::Add, 0),
                Step::Go(go % 4),
                Step::Holon("p1", Op::Append, 3),
                Step::Go(go),
                Step::Crash(older),
            ];
            cases.push(two.to_vec());
            cases.push([&two[..], &[Step::Edit(A, Op::Append, 0)]].concat());
            let new = [Step::NewPage("c"), Step::Go(go)];
            let more = [Step::Holon("p3", Op::Append, 0), Step::Go(go % 4)];
            let file = [Step::Crash(older), Step::NewFile(C, Some("p3"))];
            cases.push([&new[..], &more, &file].concat());
            cases.push([&new[..], &more[..1], &[Step::Go(go)], &file].concat());
        }
    }
    let stats = in_orders(cases, 3);
    assert!(stats.times_excused(super::judge::LOST_AND_BACK) > 0);
}

/// C47 (L129): a person pastes a line into another file, and Holon moves it to
/// this or to its own page and deletes it, at each point of the take-in.
#[test]
fn files_holon_moves_and_deletes_a_pasted_line() {
    let mut cases = Vec::new();
    for go in 0..=16 {
        for what in [CarryWhat::Copy, CarryWhat::CutAlone] {
            // Behind three jobs the third place is another line in each order.
            for (later, at) in [(0, 1), (0, 2), (3, 2)] {
                cases.push(vec![
                    Step::Carry(carry(A, 0, B, what)),
                    Step::Go(go),
                    to_page("p1", 0, "p2", 0),
                    Step::Go(later),
                    Step::Holon("p2", Op::Delete, at),
                ]);
                cases.push(vec![
                    to_page("p1", 0, "p2", 0),
                    Step::Go(later),
                    Step::Carry(carry(A, 0, B, what)),
                    Step::Go(go),
                    Step::Holon("p2", Op::Delete, at),
                ]);
            }
        }
    }
    let stats = in_orders(cases, 3);
    came(&stats, &[PASTED_MOVED_DELETED]);
    for what in [
        super::judge::PASTE_AFTER_A_DELETION,
        super::judge::DELETED_ANOTHER_LINE,
    ] {
        assert!(stats.compared.times(what) > 0, "{what}");
    }
}

/// C59 (OPENGONE1987) and the change directly before a rename: the file of an
/// open write gets another name, or goes and comes back, at each point of it.
#[test]
fn files_the_file_of_an_open_write_gets_another_name_at_each_point() {
    let mut cases = Vec::new();
    for go in 0..=16 {
        for change in changes_in_holon() {
            let and = |then: &[Step]| [&change[..], &[Step::Go(go)], then].concat();
            cases.push(and(&[Step::Rename(A, D)]));
            cases.push([vec![Step::NoSwap], and(&[Step::Rename(A, D)])].concat());
        }
    }
    let stats = in_orders(cases, 3);
    // Without an exchange the file is off its path at some points.
    let renames = stats.done.get("Rename").copied().unwrap_or_default();
    let idle = stats.done.get("Rename did nothing").copied();
    assert!(renames > 4 * idle.unwrap_or_default(), "{idle:?}");
    came(&stats, &[RENAMED_IN_A_WRITE, MOVED_BEFORE_A_RENAME]);

    let with_swap = (0..=16).map(|go| {
        let change = Step::Holon("p1", Op::Append, 0);
        vec![change, Step::Go(go), Step::DeleteFile(A), Step::BringBack]
    });
    each_step_did(&in_orders(with_swap, 3));
}

/// A change of Holon, a new name for its file, and a stop. Apart: the move to
/// another page, beside which Holon keeps a needless copy, one case per order.
fn renamed_before_a_stop() -> (Vec<Case>, Vec<Case>) {
    let stops = (0..=16).flat_map(|go| {
        changes_in_holon().into_iter().flat_map(move |change| {
            [0, 2, 5].map(|later| {
                let then = [
                    Step::Go(go),
                    Step::Rename(A, D),
                    Step::Go(later),
                    Step::Crash(0),
                ];
                [&change[..], &then].concat()
            })
        })
    });
    let (apart, cases): (Vec<_>, Vec<_>) = with_orders(stops, 3)
        .into_iter()
        .partition(|case| matches!(case.steps[0], Step::Move { to: "p2", .. }));
    let mut known_red = Vec::new();
    for case in apart {
        for order in &case.orders {
            known_red.push(Case {
                orders: vec![order.clone()],
                ..case.clone()
            });
        }
    }
    (cases, known_red)
}

/// The change of Holon stands at the new name after the start.
#[test]
fn files_the_file_of_an_open_write_gets_another_name_and_holon_stops() {
    let mut stats = Stats::default();
    for case in renamed_before_a_stop().0 {
        stats.case(&case);
    }
    stats.report();
    came(&stats, &[RENAMED_IN_A_WRITE]);
}

/// Each broken rule is about the one notice of the needless copy, which names
/// no lost line.
pub(super) fn only_a_needless_copy(red: &Red) -> bool {
    let known = ["RULES {7, 10}", "RULES {7, 10, 17}"].contains(&red.class.as_str());
    let whys = Vec::from_iter(red.why.split("\n  ").filter(|why| !why.is_empty()));
    let notice = |why: &str| {
        let from = why.find("Notice {")?;
        let to = why.find("question: None }")?;
        Some(why[from..to].to_string())
    };
    let copy = |n: &String| n.contains("KeptCopy {") && n.contains("lost: []");
    known
        && notice(whys[0]).is_some_and(|n| copy(&n))
        && whys.iter().all(|why| notice(why) == notice(whys[0]))
}

/// No text is lost: the copy has a notice, and its lines stand on the pages.
/// Another red comes first and in its own words.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_known_red_a_moved_line_leaves_a_copy_behind_a_rename_and_a_stop() {
    let mut stats = Stats::default();
    let mut others = Vec::new();
    for case in renamed_before_a_stop().1 {
        match stats.try_case(&case) {
            Err(red) if only_a_needless_copy(&red) => stats.red(1, case, red),
            Err(red) => others.push(format!(
                "OTHER RED {}: {case:?}{}\n    {}",
                red.class,
                red.why,
                red.trace.join("\n    ")
            )),
            Ok(()) => {}
        }
    }
    assert!(
        others.is_empty(),
        "{} other reds, the first: {}",
        others.len(),
        others[0]
    );
    stats.report();
}
