//! Many files at one moment: another branch of git, the folder of the vault
//! that goes and comes. And the page without lines.
//!
//! LEFT OUT: a branch change beside a second copy of a page or beside a file
//! that nobody can read; a stay of the vault folder with only some files.

use super::Step::*;
use super::*;

const SWITCHED: &str = "a branch change gives other texts, files that come and files that go";
const OLD_TEXT: &str = "a branch change gives a page an older text";
const MOVED_BACK: &str = "a branch change gives a line to another file";
const BESIDE_NEWS: &str = "a branch change meets a page that Holon changed and no file has";
const VAULT_WENT: &str = "the folder of the vault went with several files";
const VAULT_AT_REST: &str = "REST while the folder of the vault is not there";
const WITHOUT_LINES: &str = "REST beside the file of a page without lines";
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

    /// The files of git: a new file without the id of its page is not in it.
    pub(super) fn branch_now(&self) -> BTreeMap<String, String> {
        let mut files = self.page_files();
        files.retain(|f| {
            !self.ledger.new_files.contains(f) && self.outline(f).unwrap().page.is_some()
        });
        let text = |f: &String| self.disk.text(f).unwrap().to_string();
        files.into_iter().map(|f| (f.clone(), text(&f))).collect()
    }

    /// The texts of now are the other branch after it.
    pub(super) fn switch(&mut self) -> Option<()> {
        let (now, then) = (self.branch_now(), self.other_branch.clone());
        let page = |text: &String| page_in(text).expect("each file of a branch names its page");
        let pages = |branch: &BTreeMap<String, String>| -> BTreeMap<String, String> {
            branch.iter().map(|(f, t)| (page(t), f.clone())).collect()
        };
        let (now_at, then_at) = (pages(&now), pages(&then));
        let untracked = |f: &String| self.disk.text(f).is_some() && !now.contains_key(f);
        if now == then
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
        self.other_branch = now.clone();
        let goes = Vec::from_iter(now_at.iter().filter(|(p, _)| !then_at.contains_key(*p)));
        for (_, file) in &goes {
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
        let (before, store) = (self.files_view(), self.store_view());
        let mut other_text = false;
        for (p, file) in &stays {
            let old = &then[*file];
            // git makes a new file for each text that it changes, also for one
            // with a new name.
            if now[&now_at[*p]] != *old || now_at[*p] != **file {
                other_text |= now[&now_at[*p]] != *old;
                self.disk.create(file, old);
                self.touched.push(path(file));
            }
        }
        let after = self.files_view();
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
        self.ledger.did(Side::Outside, &before, &after);
        let comes = Vec::from_iter(then_at.iter().filter(|(p, _)| !now_at.contains_key(*p)));
        for (_, file) in &comes {
            self.bring_back(file, &then[*file])
                .expect("the path and the page are free");
        }
        let all = other_text && !goes.is_empty();
        for (what, is) in [
            (SWITCHED, all || other_text && !comes.is_empty()),
            (OLD_TEXT, other_text),
            (MOVED_BACK, moved),
            (BESIDE_NEWS, news),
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
        let (with, without): (Vec<_>, Vec<_>) =
            empty.partition(|(page, _)| named.contains(*page));
        if !with.is_empty() {
            self.meets(WITHOUT_LINES);
        }
        let tells = |page: &String| {
            let of = |n: &Notice| matches!(&n.about, About::Page(p) if p.id() == page.as_str());
            seen.notices.iter().any(of)
        };
        (without.into_iter())
            .filter(|(page, _)| !tells(page))
            .map(|(page, _)| (1, format!("{page} has no lines, no file and no notice")))
            .collect()
    }
}

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";

fn all(cases: impl IntoIterator<Item = Vec<Step>>, meets: &[&str]) {
    let stats = cases::in_orders(cases, cases::ORDERS.len());
    for what in meets {
        assert!(stats.done.contains_key(*what), "never met: {what}");
    }
}

/// Files come, files go and the files that stay get other texts, all at one
/// moment, and back.
#[test]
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
        cases.push(vec![carry, DeleteFile(A), Rest, Switch, Rest, edit, time, Switch]);
    }
    cases.push(vec![two[0], Rest, Switch, Go(5), Crash(0), Rest, Switch]);
    cases.push(vec![two[0], Rest, Switch, Lose, Rest, Switch, Lose]);
    all(cases, &[SWITCHED, OLD_TEXT, MOVED_BACK, BESIDE_NEWS]);
}

/// The page goes before Holon saw the new name of its file: a copy with the
/// text of the last sync goes too.
#[test]
fn files_a_copy_beside_a_renamed_file_goes_with_its_deleted_page() {
    const D: &str = "f/d.outline";
    let gone = [CopyFile(B, D), Rest, Rename(B, C), DeletePage("p2"), Rest];
    let mut taken = gone.to_vec();
    taken.push(Rename(A, D));
    all([gone.to_vec(), taken], &[]);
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
    all(cases, &[]);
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
