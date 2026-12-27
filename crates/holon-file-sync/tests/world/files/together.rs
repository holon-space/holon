//! Many files at one moment: another branch of git, the folder of the vault
//! that goes and comes. And the page without lines.
//!
//! LEFT OUT: a branch change beside a second copy of a page or beside a file
//! that nobody can read; a stay of the vault folder with only some files.

use holon_file_sync::notice::PageOfCopy;
use holon_file_sync::types::UnreadPlace;

use super::Step::*;
use super::*;

const SWITCHED: &str = "a branch change gives other texts, files that come and files that go";
const OLD_TEXT: &str = "a branch change gives a page an older text";
const MOVED_BACK: &str = "a branch change gives a line to another file";
const BESIDE_NEWS: &str = "a branch change meets a page that Holon changed and no file has";
const VAULT_WENT: &str = "the folder of the vault went with several files";
const VAULT_AT_REST: &str = "REST while the folder of the vault is not there";
const BRINGS_AGAIN: &str = "a branch change brings a word that Holon had just put back";
/// The moment of BRANCHBACK1987: an edit now must not stand in the place of the
/// word of the file.
const EDIT_BESIDE: &str = "Holon changes a page whose file shows a word that the store lacks";
/// The paste is undone in the store and the cut is not.
const HALF_UNDONE: &str = "a stop while only a file that no read showed since has the line back";
/// A take-in of an older text put a line on the page of its file again and
/// stopped before its record. Now that file lacks the line and another shows
/// it.
pub(super) const BACK_IN_THE_STORE: &str =
    "a take-in that moved a line back stopped before its record, and the newer text came";
const MOST_TAKE_INS: usize = 4;
const TAKE_INS: &str = "take-ins of one file since the last step: ";
const WITHOUT_LINES: &str = "REST beside the file of a page without lines";
pub(super) const EMPTY_BESIDE_UNREAD: &str =
    "a page without a line has no file while nobody can read another one, and a notice tells it";
pub(super) const TOGETHER: [&str; 7] = [
    SWITCHED,
    OLD_TEXT,
    MOVED_BACK,
    BESIDE_NEWS,
    VAULT_WENT,
    VAULT_AT_REST,
    WITHOUT_LINES,
];

impl Files {
    fn meets(&mut self, what: &str) {
        *self.done.entry(what.into()).or_default() += 1;
    }

    pub(super) fn edit_beside_a_word_that_is_back(&mut self, page: &str) {
        let words = |view: &View| -> BTreeSet<String> {
            (view.get(page).into_iter().flatten())
                .flat_map(|line| line.text.split_whitespace().map(String::from))
                .collect()
        };
        if !words(&self.files_view()).is_subset(&words(&self.store_view())) {
            self.meets(EDIT_BESIDE);
        }
    }

    pub(super) fn stop_beside_a_half_undone_move(&mut self) {
        let store = self.store_view();
        let read = |page: &String, id: &str| {
            (self.known.values())
                .any(|text| page_in(text).as_ref() == Some(page) && text.contains(id))
        };
        let half = self.files_view().iter().any(|(shows, lines)| {
            lines.iter().filter_map(|l| l.id.as_ref()).any(|id| {
                store.iter().any(|(home, held)| {
                    home != shows
                        && held.iter().any(|l| l.id.as_ref() == Some(id))
                        && !read(home, id)
                })
            })
        });
        if half {
            self.meets(HALF_UNDONE);
        }
    }

    pub(super) fn count_take_ins(&mut self) {
        let is_step = |l: &String| l.contains(" STEP ");
        let rest = self.trace.iter().rposition(|l| l.ends_with(" REST"));
        let before = &self.trace[..rest.unwrap_or(0)];
        let last = before
            .iter()
            .rposition(|l| is_step(l) || l.ends_with(" REST"));
        // The rest before this one counted the take-ins of the last step.
        let last = planted_faults::fault!(
            "holon-file-sync::judge-a-second-rest-counts-the-take-ins-of-the-first-again",
            last.filter(|at| is_step(&before[*at])).or(rest),
            before.iter().rposition(is_step)
        );
        let before = std::mem::replace(&mut self.known_at_rest, self.known.clone());
        let pages = |file: &str| -> BTreeSet<String> {
            // A file can come and go between two rests.
            let went = planted_faults::fault!(
                "holon-file-sync::judge-a-file-that-came-and-went-has-no-page",
                self.ledger.read_before_gone.get(file),
                None
            );
            ([before.get(file), self.known.get(file), went]
                .into_iter()
                .flatten())
            .filter_map(|text| page_in(text))
            .collect()
        };
        if let Some(most) = most_take_ins(&self.trace[last.unwrap_or(0)..], pages) {
            if most > MOST_TAKE_INS {
                println!("{most} take-ins of one file:\n{}", self.trace.join("\n"));
            }
            self.meets(&format!("{TAKE_INS}{most}"));
        }
    }

    /// The files of git: a new file without the id of its page is not in it.
    pub(super) fn branch_now(&self) -> BTreeMap<String, String> {
        let mut files = self.page_files();
        files.retain(|f| {
            !self.ledger.new_files.contains(f) && self.outline(f).unwrap().page.is_some()
        });
        let text = |f: &String| self.disk.text(f).unwrap().to_string();
        files.into_iter().map(|f| (f.clone(), text(&f))).collect()
    }

    fn a_stop_left_a_line_moved_back(&self) -> bool {
        let (files, store) = (self.files_view(), self.store_view());
        let has =
            |lines: &[Line], id: &EntityUri| lines.iter().any(|l| l.id.as_deref() == Some(id.id()));
        let rows = self.records.disk.files.iter();
        rows.filter(|row| row.being_taken_in.is_some()).any(|row| {
            let page = row.page.id();
            let copies = row
                .lines
                .iter()
                .filter(|(_, mark)| **mark == LineMark::Copy);
            copies.map(|(id, _)| id).any(|id| {
                store.get(page).is_some_and(|lines| has(lines, id))
                    && files.get(page).is_some_and(|lines| !has(lines, id))
                    && files
                        .iter()
                        .any(|(other, lines)| other != page && has(lines, id))
            })
        })
    }

    /// The texts of now are the other branch after it.
    /// `only`: git writes one file, and the other branch stays the same.
    pub(super) fn switch(&mut self, only: Option<&str>) -> Option<()> {
        let now = self.branch_now();
        let mut then = self.other_branch.clone();
        let mut brought = None;
        if let Some(file) = only {
            let old = then.get(file)?.clone();
            then = now.clone();
            brought = page_in(&old).map(|page| (page, old.clone()));
            then.insert(file.into(), old);
        }
        let page = |text: &String| page_in(text).expect("each file of a branch names its page");
        let pages = |branch: &BTreeMap<String, String>| -> BTreeMap<String, String> {
            branch.iter().map(|(f, t)| (page(t), f.clone())).collect()
        };
        let (now_at, then_at) = (pages(&now), pages(&then));
        let untracked = |f: &String| self.disk.text(f).is_some() && !now.contains_key(f);
        if now == then && only.is_none()
            || now_at.len() < now.len()
            || then_at.len() < then.len()
            || !self.ledger.copies.is_empty()
            || !self.ledger.unreadable.is_empty()
            || !self.disk.closed.is_empty()
            || then.keys().any(untracked)
            // A new file has the page of a file that would come.
            || self.page_files().iter().any(|f| {
                !now.contains_key(f)
                    && self.outline(f).unwrap().page.is_some_and(|p| then_at.contains_key(&p))
            })
        {
            return None;
        }
        if only.is_none() {
            self.other_branch = now.clone();
        }
        self.brought_by_git.extend(brought);
        for (page, file) in then_at.iter().filter(|(p, _)| !now_at.contains_key(*p)) {
            let page = EntityUri::block(page);
            if self
                .files_of_lines
                .get(&page)
                .is_some_and(|(old, _)| old == file)
            {
                self.old_files_back.insert(page);
            }
        }
        let whole = self.files_view();
        let goes = Vec::from_iter(now_at.iter().filter(|(p, _)| !then_at.contains_key(*p)));
        for (page, file) in &goes {
            if self.ledger.as_lines.contains_key(*page) && self.known.get(*file) == now.get(*file) {
                let read = whole[*page].clone();
                self.ledger.read_in_a_branch.insert(page.to_string(), read);
            }
            self.lose_file(file);
        }
        let renamed = Vec::from_iter(then_at.iter().filter_map(|(p, to)| {
            let from = now_at.get(p)?;
            (from != to).then(|| (from.clone(), to.clone()))
        }));
        if !renamed.is_empty() {
            self.rename(&renamed);
        }
        let stays = Vec::from_iter(then_at.iter().filter(|(p, _)| now_at.contains_key(*p)));
        // The title of an outline is in its text.
        for (p, file) in stays.iter().filter(|_| !is_org()) {
            let title = |text: &String| read_outline(text).unwrap().title;
            let (Some(was), Some(is)) = (title(&now[&now_at[*p]]), title(&then[*file])) else {
                continue;
            };
            // A title that Holon typed and no file had is no older one.
            let has = self.title(p);
            if is != was && [&was, &is].into_iter().any(|t| Some(t) == has.as_ref()) {
                self.ledger.title_came_with_a_text(p, &is);
            }
        }
        let (before, store) = (self.files_view(), self.store_view());
        let mut other_text = false;
        for (p, file) in &stays {
            let old = &then[*file];
            // git makes a new file for each text that it changes, also for one
            // with a new name.
            let again = only == Some(file.as_str());
            if now[&now_at[*p]] != *old || now_at[*p] != **file || again {
                other_text |= now[&now_at[*p]] != *old;
                self.disk.create(file, old);
                self.touched.push(path(file));
            }
        }
        let after = self.files_view();
        if only.is_some() {
            let ids = |view: &View| -> BTreeSet<String> {
                view.values()
                    .flatten()
                    .filter_map(|l| l.id.clone())
                    .collect()
            };
            let cut = &ids(&before) - &ids(&after);
            for page in cut.iter().filter(|page| !after.contains_key(*page)) {
                if let Some(text) = self.brought_by_git.get(page).cloned() {
                    *self.excused.entry(WENT_BEFORE_THE_CUT).or_default() += 1;
                    self.went_unseen(WENT_BEFORE_THE_CUT, &text);
                    let lines = view_of_text(&read_outline(&text).unwrap());
                    let ids = lines.into_iter().filter_map(|line| line.id);
                    (self.went_unseen.entry(WENT_BEFORE_THE_CUT).or_default())
                        .extend(ids.chain([page.clone()]));
                }
            }
            self.taken_out.extend(cut);
            self.stood_at_git = after.keys().cloned().collect();
        }
        let page_of = |view: &View, id: &Option<String>| {
            let has = |(_, lines): &(&String, &Vec<Line>)| lines.iter().any(|l| l.id == *id);
            view.iter().find(has).map(|(page, _)| page.clone())
        };
        let mut moved = false;
        for (p, _) in &stays {
            let new = after[*p].iter().filter(|l| l.id.is_some());
            let new = new.filter(|l| before[*p].iter().all(|b| b.id != l.id));
            // Holon moved the line, and no file shows it there yet.
            let twice = Vec::from_iter(new.filter(|l| {
                let (file, home) = (page_of(&before, &l.id), page_of(&store, &l.id));
                moved |= file.is_some();
                home.as_ref() != Some(*p) && home.is_some() && home != file
            }))
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
            self.ledger.second_made(&twice);
        }
        let news =
            (stays.iter()).any(|(p, _)| after[*p] != before[*p] && store.get(*p) != before.get(*p));
        self.ledger.switch_undoes_moves(&store, &before, &after);
        self.ledger.switch_shows_older(&whole, &store, &after);
        self.ledger.switch_moves(&before, &after);
        self.ledger.did(Side::Outside, &before, &after);
        let mut again = false;
        for (p, _) in &stays {
            again |= self.ledger.brings_again(p, &after[*p]);
        }
        let words = |branch: &BTreeMap<String, String>| -> BTreeSet<String> {
            (branch
                .values()
                .flat_map(|text| read_outline(text).unwrap().lines))
            .flat_map(|line| word_list(&line.text))
            .collect()
        };
        self.only_in_the_other_branch = &words(&now) - &words(&then);
        let comes = Vec::from_iter(then_at.iter().filter(|(p, _)| !now_at.contains_key(*p)));
        for (_, file) in &comes {
            self.bring_back(file, &then[*file])
                .expect("the path and the page are free");
        }
        self.ledger.pages_went(&whole, &self.files_view());
        let all = other_text && !goes.is_empty();
        for (what, is) in [
            (SWITCHED, all || other_text && !comes.is_empty()),
            (OLD_TEXT, other_text),
            (MOVED_BACK, moved),
            (BESIDE_NEWS, news),
            (BRINGS_AGAIN, again),
            (BACK_IN_THE_STORE, self.a_stop_left_a_line_moved_back()),
        ] {
            if is {
                self.meets(what);
            }
        }
        Some(())
    }

    /// The drive of the vault goes, or it is there again with all files as they
    /// were. No program tells Holon of it.
    pub(super) fn vault(&mut self, there: bool) -> Option<()> {
        if self.disk.folder_gone != there {
            return None;
        }
        self.disk.folder_gone = !there;
        self.ledger.vault_gone = !there;
        if !there && self.page_files().len() > 1 {
            self.meets(VAULT_WENT);
        }
        Some(())
    }

    /// Nobody can touch a file of a vault that is not there.
    pub(super) fn without_the_vault(&self, step: &Step) -> bool {
        self.disk.folder_gone
            && !matches!(
                step,
                Vault(_)
                    | Holon(..)
                    | HolonBlock(..)
                    | ShiftHolon(..)
                    | Move { .. }
                    | Name(..)
                    | DeletePage(_)
                    | NewPage(_)
                    | EmptyPage(_)
                    | Go(_)
                    | Wait(_)
                    | Crash(_)
            )
    }

    /// A rest without the vault: one notice, and no page went for its file.
    /// Then the vault is there again.
    pub(super) fn vault_rests(&mut self) -> Result<(), Broken> {
        if !self.disk.folder_gone {
            return Ok(());
        }
        let had = self.store_view();
        self.pass(REST);
        let (has, seen) = (self.store_view(), self.seen());
        let told = |n: &&Notice| n.what == What::VaultNotThere;
        let mut broken = Broken::new();
        let gone = Vec::from_iter(had.keys().filter(|p| !has.contains_key(*p)));
        if !gone.is_empty() {
            broken.push((1, format!("{gone:?} went with the folder of the vault")));
        }
        let told = seen.notices.iter().filter(told).count();
        let beside = seen.notices.iter().filter(|n| judge::without_its_vault(n));
        for notice in beside {
            broken.push((7, format!("beside the vault that is not there: {notice:?}")));
        }
        if told != 1 {
            broken.push((6, format!("the vault is not there: told {told} times")));
        }
        self.meets(VAULT_AT_REST);
        self.vault(true);
        if broken.is_empty() {
            Ok(())
        } else {
            Err(broken)
        }
    }

    pub(super) fn empty_page(&mut self, title: &str) -> Option<()> {
        let place = self.store.mem.last_place();
        let (writes, _) = self.page_with(title, &[], place);
        let did = self.holon(&writes);
        self.pages_at_new_files();
        did
    }

    /// A page without lines has its file as each other page.
    pub(super) fn empty_pages_rest(&mut self, seen: &Seen) -> Broken {
        let of_file = |f: &'_ judge::VaultFile| f.page.as_ref()?.0.clone();
        let named = BTreeSet::from_iter(seen.files.values().filter_map(of_file));
        let empty = seen.store.iter().filter(|(_, lines)| lines.is_empty());
        let (with, without): (Vec<_>, Vec<_>) = empty.partition(|(page, _)| named.contains(*page));
        if !with.is_empty() {
            self.meets(WITHOUT_LINES);
        }
        let tells = |page: &String| {
            let of = |n: &Notice| matches!(&n.about, About::Page(p) if p.id() == page.as_str());
            seen.notices.iter().any(of)
        };
        let untold = (without.into_iter())
            .filter(|(page, _)| !seen.only_folders.contains(*page))
            .filter(|(page, _)| !tells(page) && !judge::told_no_folder(page, seen))
            .filter(|(page, _)| !judge::empty_page_of_an_emptied_vault(page, seen))
            .filter(|(page, _)| !judge::empty_page_has_the_name_of_a_file(page, seen))
            .filter(|(page, _)| {
                !judge::replaced_page_waits_for_an_unread_file(page, seen, &self.ledger)
            })
            .filter(|(page, _)| !judge::told_below_a_long_name(page, seen, &self.ledger))
            .filter(|(page, _)| !judge::empty_page_waits_for_a_hang(page, seen, &self.ledger));
        let (waits, broken): (Vec<_>, Vec<_>) = untold.partition(|(page, _)| {
            planted_faults::fault!(
                "holon-file-sync::judge-an-empty-page-waits-for-an-unread-file",
                judge::page_waits_for_an_unread_file(page, seen, &self.ledger),
                false
            )
        });
        if !waits.is_empty() {
            self.meets(EMPTY_BESIDE_UNREAD);
        }
        (broken.into_iter())
            .map(|(page, _)| (1, format!("{page} has no lines, no file and no notice")))
            .collect()
    }
}

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";

/// The most take-ins of one file. Holon cannot tell its own change from another
/// one, so each store event that names the page of the file pays for one
/// take-in after it.
fn most_take_ins(trace: &[String], pages: impl Fn(&str) -> BTreeSet<String>) -> Option<usize> {
    let took = |line: &String| line.contains("-> TakeIn(");
    let file_in = |line: &String| line.split('"').nth(1).map(String::from);
    let files: BTreeSet<String> = trace
        .iter()
        .filter(|line| took(line))
        .filter_map(file_in)
        .collect();
    let count = |file: &String| {
        let names = pages(file);
        let (mut counted, mut paid) = (0, 0);
        for line in trace {
            if took(line) && file_in(line).as_ref() == Some(file) {
                if paid == 0 {
                    counted += 1;
                } else if planted_faults::fault!(
                    "holon-file-sync::judge-a-store-event-pays-for-each-take-in-after-it",
                    true,
                    false
                ) {
                    paid -= 1;
                }
            } else if line.contains(" StoreChanged {")
                && names
                    .iter()
                    .any(|page| line.contains(&format!("\"block:{page}\"")))
            {
                paid += 1;
            }
        }
        counted
    };
    files.iter().map(count).max()
}

// Example, not a PBT: the order of the events and the page are the whole input.
#[test]
fn files_a_store_event_pays_for_one_take_in_of_its_page() {
    let take_in = "  -> TakeIn((\"a.outline\"))";
    let event =
        |page| format!("401s StoreChanged {{ no: ChangeNo(1), pages: [(\"block:{page}\")] }}");
    let (of_page, of_other) = (event("p1"), event("p2"));
    let (of_page, of_other) = (of_page.as_str(), of_other.as_str());
    for (case, after_four, counted) in [
        ("no event", vec![take_in], 5),
        ("an event of the page", vec![of_page, take_in], 4),
        ("an event of another page", vec![of_other, take_in], 5),
        (
            "two take-ins for one event",
            vec![of_page, take_in, take_in],
            5,
        ),
        ("two events", vec![of_page, of_page, take_in, take_in], 4),
        ("the event comes later", vec![take_in, of_page], 5),
    ] {
        let trace = [take_in; 4].into_iter().chain(after_four).map(String::from);
        let trace: Vec<String> = trace.collect();
        let pages = |_: &str| BTreeSet::from(["p1".to_string()]);
        assert_eq!(most_take_ins(&trace, pages), Some(counted), "{case}");
    }
}

fn all(cases: impl IntoIterator<Item = Vec<Step>>, meets: &[&str]) -> check::Stats {
    let stats = cases::in_orders(cases, cases::ORDERS.len());
    for n in stats.done.keys().filter_map(|k| k.strip_prefix(TAKE_INS)) {
        assert!(
            n.parse::<usize>().unwrap() <= MOST_TAKE_INS,
            "{n} take-ins of one file"
        );
    }
    for what in meets {
        assert!(stats.done.contains_key(*what), "never met: {what}");
    }
    stats
}

/// Files come, files go and the files that stay get other texts, all at one
/// moment, and back.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_another_branch_and_back() {
    let carry = Carry(Carried {
        from: A,
        at: 0,
        to: B,
        to_at: 2,
        what: CarryWhat::CutWithAllBelow,
        paste_first: false,
        between: 0,
        typed: None,
    });
    let two = [Edit(A, Op::Append, 0), Edit(B, Op::Add, 1)];
    let mut cases = Vec::new();
    // What the other branch has: other texts, files that come and go, a line in
    // another file, another name.
    for changes in [
        vec![two[0], two[1], Checkout(true)],
        vec![Edit(A, Op::Replace, 0), DeleteFile(B)],
        vec![Edit(A, Op::Delete, 2), two[1]],
        vec![carry, two[1]],
        vec![carry, DeleteFile(A)],
        vec![Rename(A, C), two[1]],
        vec![Name("p1", "d")],
        vec![Name("p1", super::names::TOO_LONG), Edit(A, Op::Append, 0)],
        vec![Holon("p1", Op::Replace, 0), Holon("p2", Op::Delete, 2)],
        vec![
            Holon("p1", Op::Add, 2),
            Edit(A, Op::Append, 0),
            Checkout(true),
        ],
    ] {
        for beside in [
            vec![],
            vec![Crash(0)],
            // No file has these words yet.
            vec![Holon("p1", Op::Append, 0)],
            vec![Holon("p1", Op::Add, 1), Go(3)],
        ] {
            let mut steps = changes.clone();
            steps.push(Rest);
            steps.extend(beside);
            steps.extend([Switch, Rest, Switch]);
            cases.push(steps.clone());
            if !steps.contains(&Go(3)) {
                steps.insert(steps.len() - 1, Go(9));
                steps.remove(steps.len() - 3);
                cases.push(steps);
            }
        }
    }
    // Holon has no time to see the other branch.
    cases.push(vec![carry, DeleteFile(A), Rest, Switch, Switch]);
    cases.push(vec![two[0], two[1], Rest, Switch, Switch]);
    // Holon takes in an edit of the other branch.
    for time in [Rest, Go(9)] {
        let edit = Edit(B, Op::Replace, 0);
        cases.push(vec![
            carry,
            DeleteFile(A),
            Rest,
            Switch,
            Rest,
            edit,
            time,
            Switch,
        ]);
    }
    cases.push(vec![two[0], Rest, Switch, Go(5), Crash(0), Rest, Switch]);
    cases.push(vec![two[0], Rest, Switch, Lose, Rest, Switch, Lose]);
    // Holon changes the word again, before or after the take-in of the text
    // that is back.
    let times = [Go(9), Rest].into_iter();
    for (time, go) in times.flat_map(|time| (1..=6).map(move |go| (time, go))) {
        cases.push(vec![
            two[0],
            two[1],
            Checkout(true),
            Rest,
            Holon("p1", Op::Add, 1),
            Go(3),
            Switch,
            time,
            Switch,
            Go(go),
            Holon("p1", Op::Append, 0),
        ]);
    }
    // The other branch has the word more, so its text went over none.
    for time in [Rest, Go(9)] {
        cases.push(vec![
            two[0],
            two[1],
            Rest,
            Switch,
            Rest,
            Holon("p1", Op::Add, 1),
            Go(3),
            Switch,
            time,
            Switch,
        ]);
    }
    let stats = all(
        cases,
        &[
            SWITCHED,
            OLD_TEXT,
            MOVED_BACK,
            BESIDE_NEWS,
            EDIT_BESIDE,
            BRINGS_AGAIN,
        ],
    );
    assert!(stats.compared.times(super::judge::OTHER_BRANCH) > 0);
}

/// The page goes before Holon saw the new name of its file: a copy with the
/// text of the last sync goes too, and an edited one brings the page back.
#[test]
fn files_a_copy_beside_a_renamed_file_goes_with_its_deleted_page() {
    const D: &str = "f/d.outline";
    let gone = [CopyFile(B, D), Rest, Rename(B, C), DeletePage("p2"), Rest];
    let mut taken = gone.to_vec();
    taken.push(Rename(A, D));
    let mut edited = gone.to_vec();
    edited.insert(1, Edit(D, Op::Append, 0));
    all([gone.to_vec(), taken, edited], &[]);
}

/// COPYOFDELETED1987: an old window makes a copy with a word beside the renamed
/// file, Holon deletes the page, and the person takes the word out again. A
/// copy with another word, or one that Holon read, keeps the page.
#[test]
fn files_a_word_goes_out_of_the_copy_of_a_deleted_page_again() {
    let gone = [
        Open(A),
        Rename(A, "f/d.outline"),
        SaveOpen(Op::Add, 1),
        DeletePage("p1"),
    ];
    let out = Edit(A, Op::Delete, 2);
    let with = |more: &[Step]| [&gone[..], more].concat();
    let stats = all([with(&[out, Rest])], &[]);
    assert!(stats.times_excused(super::COPY_OF_DELETED) > 0);
    let other = with(&[Edit(A, Op::Append, 0), Rest]);
    let read = with(&[Rest, out, Rest]);
    let stats = all([other, read], &[]);
    assert_eq!(stats.times_excused(super::COPY_OF_DELETED), 0);
}

/// The last line of a goes to b, and both programs undo it. Then the file with
/// the paste goes too, or not.
#[test]
fn files_a_cut_and_its_paste_are_undone_in_both_programs() {
    let carry = |from, at, to, to_at| {
        Carry(Carried {
            from,
            at,
            to,
            to_at,
            what: CarryWhat::CutWithAllBelow,
            paste_first: false,
            between: 0,
            typed: None,
        })
    };
    let (there, back) = (carry(A, 2, B, 2), carry(B, 3, A, 0));
    let mut cases = Vec::new();
    for go in 1..=10 {
        cases.push(vec![there, Go(go), back]);
        cases.push(vec![there, Go(go), back, DeleteFile(B)]);
    }
    for go in [1, 2, 3, 5, 6] {
        cases.push(vec![there, Go(go), back, DeleteFile(B), Go(go), Crash(0)]);
    }
    // The page can go before the take-in of the file with the undone cut.
    for go in [2, 5, 9] {
        cases.push(vec![there, Rest, back, DeleteFile(B)]);
        cases.push(vec![there, Rest, DeleteFile(B), Go(go), back]);
        cases.push(vec![there, Rest, back, DeleteFile(B), Go(go), Crash(0)]);
    }
    all(cases, &[HALF_UNDONE]);
}

#[test]
fn files_the_folder_of_the_vault_goes_and_comes() {
    let gone = Vault(false);
    all(
        [
            vec![gone, Rest],
            vec![Checkout(true), Rest, gone, Rest],
            vec![gone, Go(5), Vault(true)],
            vec![
                gone,
                Holon("p1", Op::Append, 0),
                Holon("p2", Op::Add, 1),
                Rest,
            ],
            vec![Holon("p1", Op::Append, 0), Go(3), gone, Rest],
            vec![
                Edit(A, Op::Append, 0),
                Edit(B, Op::Add, 1),
                Go(2),
                gone,
                Rest,
            ],
            vec![DeleteFile(A), Go(2), gone, Rest],
            vec![Checkout(true), Rest, Checkout(false), Go(4), gone, Rest],
            vec![gone, Crash(0), Rest],
            vec![gone, Wait(400_000), Vault(true), Edit(A, Op::Append, 0)],
        ],
        &[VAULT_WENT, VAULT_AT_REST],
    );
}

#[test]
fn files_a_page_without_lines_gets_its_file() {
    all(
        [
            vec![EmptyPage("c")],
            vec![EmptyPage("c"), Crash(0)],
            vec![EmptyPage("c"), Go(2), Crash(0)],
            vec![EmptyPage("c"), Rest, Crash(0)],
            vec![EmptyPage("c"), Rest, Edit(C, Op::Add, 0), Rest],
            vec![EmptyPage("c"), Rest, Name("p3", "d"), Rest],
            vec![EmptyPage("c"), EmptyPage("d"), Rest, DeleteFile(C)],
            vec![
                CrashWithoutFile("p1"),
                EmptyPage("c"),
                CrashWithoutFile("p3"),
            ],
        ],
        &[WITHOUT_LINES],
    );
}

/// UNREADABLE60-1987: "After the 60 s the normal rule: [...] the page goes, its
/// text into a kept copy with the notice". "Same 60 s for the closed folder".
/// The file of the page without lines goes while a folder is closed, and it is
/// not in there.
#[test]
fn files_a_page_without_lines_loses_its_file_beside_a_closed_folder() {
    let gone = [
        Rename("#0", "f/d.outline"),
        Rest,
        Closed("f", true),
        DeleteFile(C),
    ];
    let with = |last: &[Step]| {
        let mut steps = vec![EmptyPage("c"), Rest];
        steps.extend(gone.iter().cloned().chain(last.iter().cloned()));
        steps
    };
    let mut stats = check::Stats::default();
    for steps in [with(&[]), with(&[Rest, Closed("f", false), Rest])] {
        for (org, order) in [false, true]
            .into_iter()
            .flat_map(|org| cases::ORDERS.map(|o| (org, o)))
        {
            let orders = vec![order.to_vec()];
            let case = check::Case {
                org,
                merges: true,
                orders,
                steps: steps.clone(),
            };
            let end = stats
                .run(&case, order)
                .map_err(|red| format!("{} {}", red.class, red.why));
            let trace = stats.last_trace.join("\n    ");
            let seen = end.unwrap_or_else(|red| panic!("{red} {case:?}\n    {trace}"));
            let copies = seen.notices.iter().filter_map(|n| match &n.what {
                What::KeptCopy { page, .. } => Some(page.clone()),
                _ => None,
            });
            let named = PageOfCopy::MayBeIn(UnreadPlace::Folder("f".into()));
            let pages = Vec::from_iter(seen.store.keys().map(String::as_str));
            let folder = folders::page_of_folder("f");
            assert_eq!(
                (pages, seen.kept.len(), Vec::from_iter(copies)),
                (vec![folder.id(), "p1", "p2"], 1, vec![Some(named)]),
                "{case:?}\n    {trace}"
            );
        }
    }
}

/// OLDCOPY1987: the user deletes a line in Holon, a person deletes the file,
/// and the copy that is left still has the line.
#[test]
fn files_the_last_copy_brings_a_deleted_line_back() {
    let steps = |rest: bool, at| {
        let mut steps = vec![CopyFile("#0", "+2"), Rest, Holon("@0", Op::Delete, at)];
        steps.extend([Wait(5), DeleteFile(A)]);
        steps.extend(rest.then_some(Rest));
        steps
    };
    let cases = [steps(false, 6), steps(true, 2), steps(true, 0)];
    let stats = cases::in_orders(cases, cases::ORDERS.len());
    assert!(stats.times_excused(judge::BACK_WITHOUT_ITS_VALUE) > 0);
}
