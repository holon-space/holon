//! Which pages one git switch changes back within 10 minutes after Holon
//! wrote their files. Fixed sequences: the branches are the whole input.

use super::Step::*;
use super::*;

const FILES: [&str; 24] = [
    "a.outline",
    "b.outline",
    "c.outline",
    "d.outline",
    "e.outline",
    "f.outline",
    "g.outline",
    "h.outline",
    "i.outline",
    "j.outline",
    "k.outline",
    "l.outline",
    "m.outline",
    "n.outline",
    "o.outline",
    "p.outline",
    "q.outline",
    "r.outline",
    "s.outline",
    "t.outline",
    "u.outline",
    "v.outline",
    "w.outline",
    "x.outline",
];
const PAGES: [&str; 24] = [
    "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10", "p11", "p12", "p13", "p14", "p15",
    "p16", "p17", "p18", "p19", "p20", "p21", "p22", "p23", "p24",
];
const ORDERS: [&[usize]; 2] = [&[0], &[LAST]];
const OLDER_LINE_BACK: &str =
    "a line that was absent comes back with an older text within 10 minutes of a write of Holon";
const PAGE_BACK_AGAIN: &str =
    "a page whose file was absent before comes back again with the notice that it lives on";

type Branch = BTreeMap<String, String>;

/// What Holon wrote into a file just before.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Wrote {
    Nothing,
    Word,
    /// The id of a line that came without one.
    Ids,
}

impl Wrote {
    fn line(self) -> usize {
        match self {
            Wrote::Ids => 3,
            Wrote::Nothing | Wrote::Word => 1,
        }
    }
}

/// What the branch in the middle does not have.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Lacks {
    /// It has the text from before the write of Holon.
    Nothing,
    Line,
    /// It has one more word.
    Text,
    File,
}

struct Vault {
    files: Files,
    wrote: Vec<Wrote>,
    /// The texts just before Holon wrote, and `pause` after it.
    before: Branch,
    after: Branch,
    wrote_at: Duration,
}

impl Vault {
    /// Holon wrote the first pages; there are at least four.
    fn new(org: bool, order: &[usize], wrote: &[Wrote], pause: u64) -> Self {
        let mut files = Files::new(org, order);
        let old = files.store_view();
        for file in &FILES[2..wrote.len().max(4)] {
            files.first_page(file.strip_suffix(".outline").unwrap());
        }
        files.store.saved = files.store.mem.clone();
        files.store.told.clear();
        let new = files.store_view();
        files.ledger.did(Side::Holon, &old, &new);
        files.ledger.accept(&new);
        files.ledger.may_double.clear();
        files.ledger.typed_in_holon.clear();
        files
            .run(&[NoHidden])
            .unwrap_or_else(|red| panic!("{red:?}"));
        let wrote_at = files.now.awake;
        for (file, wrote) in FILES.iter().zip(wrote) {
            if *wrote == Wrote::Ids {
                files.step(Edit(file, Op::Add, 2));
            }
        }
        let before = files.branch_now();
        for (page, wrote) in PAGES.iter().zip(wrote) {
            if *wrote == Wrote::Word {
                files.step(Holon(page, Op::Append, wrote.line()));
            }
        }
        let many = wrote.iter().filter(|w| **w != Wrote::Nothing).count();
        let written = |files: &Files| {
            let now = files.branch_now();
            before.iter().filter(|(f, text)| now[*f] != **text).count()
        };
        for _ in 0..60 {
            if written(&files) == many {
                break;
            }
            files.step(Wait(1_000));
        }
        files.step(Wait(pause));
        assert_eq!(written(&files), many, "{}", files.trace.join("\n"));
        assert!(files.disk.slot_texts().len() >= many);
        Self {
            after: files.branch_now(),
            files,
            wrote: wrote.to_vec(),
            before,
            wrote_at,
        }
    }

    /// The line that [`Self::each`] changes: one that Holon wrote only with
    /// [`Wrote::Ids`].
    fn line(&self) -> usize {
        self.wrote[0].line().max(2)
    }

    fn each(&mut self, op: Op) -> Branch {
        let line = self.line();
        for file in &FILES[..self.wrote.len()] {
            self.files.step(Edit(file, op, line));
        }
        let branch = self.files.branch_now();
        self.files.step(Wait(60_000));
        branch
    }

    fn switch(&mut self, to: &Branch, wait: u64) {
        self.files.other_branch = to.clone();
        self.files.step(Switch);
        assert_eq!(self.files.branch_now(), *to, "git did not switch");
        self.files.step(Wait(wait));
    }

    fn has_slots(&self) -> bool {
        self.files.now.awake - self.wrote_at < Duration::from_secs(600)
    }

    /// The files that do not have the bytes of the branch.
    fn others(&self, branch: &Branch) -> Vec<String> {
        let now = self.files.branch_now();
        let other = branch.iter().filter(|(f, text)| now.get(*f) != Some(*text));
        other
            .map(|(f, text)| format!("{f}: {text:?} IS {:?}", now.get(f)))
            .collect()
    }

    /// Empty when each file has the bytes of the branch and Holon tells nothing
    /// but `excused`.
    fn differs(&self, branch: &Branch, excused: &dyn Fn(&Notice) -> bool) -> Vec<String> {
        let seen = self.files.seen();
        let mut all = self.others(branch);
        let told = seen.notices.iter().filter(|n| !excused(n));
        all.extend(told.map(|n| format!("{n:?}")));
        all.extend(seen.kept.keys().map(|at| format!("kept copy {at}")));
        all
    }

    /// [`OLDER_LINE_BACK`]: only this line of each page differs from the branch, it
    /// has its text of `older`, and one notice for each page names it.
    fn is_older_line_back(&self, branch: &Branch, older: &Branch) -> bool {
        let mut back = branch.clone();
        let mut told = Vec::new();
        for file in &FILES[..self.wrote.len()] {
            let line = read_outline(&older[*file]).unwrap().lines[self.line()].clone();
            let mut outline = read_outline(&back[*file]).unwrap();
            told.push(line.id.clone().expect("Holon knew the line"));
            outline.lines[self.line()] = line;
            back.insert(file.to_string(), write_outline(&outline));
        }
        let notices = self.files.seen().notices;
        let named = |id: &String| {
            notices.iter().any(|n| {
                n.what == What::Overruled(Overruled::OldText)
                    && matches!(&n.about, About::Line(l) if l.id() == id)
            })
        };
        self.has_slots()
            && self.others(&back).is_empty()
            && notices.len() == told.len()
            && told.iter().all(named)
    }

    fn without(&self, branch: &Branch) -> Branch {
        let mut branch = branch.clone();
        branch.retain(|f, _| !FILES[..self.wrote.len()].contains(&f.as_str()));
        branch
    }
}

fn worlds() -> impl Iterator<Item = (bool, &'static [usize], usize, Wrote)> {
    [false, true].into_iter().flat_map(|org| {
        ORDERS.into_iter().flat_map(move |order| {
            [1, 3].into_iter().flat_map(move |many| {
                [Wrote::Word, Wrote::Ids].map(|wrote| (org, order, many, wrote))
            })
        })
    })
}

fn all_green(red: Vec<String>) {
    assert!(red.is_empty(), "{} red\n{}", red.len(), red.join("\n"));
}

/// The last switch gives the bytes of its branch, but for [`OLDER_LINE_BACK`].
/// A line that comes without an id gets one.
#[test]
fn files_git_back_over_three_texts() {
    let mut red = Vec::new();
    for (org, order, many, wrote) in worlds() {
        for (lacks, late) in [
            (Lacks::Nothing, false),
            (Lacks::Line, false),
            (Lacks::Line, true),
            (Lacks::File, false),
        ] {
            // To the commit before the write of Holon, or to the one after it.
            for older in [false, true] {
                let no_id = older && wrote == Wrote::Ids;
                // The line gets a new id: no slot knows the old one.
                if late && no_id {
                    continue;
                }
                let mut vault = Vault::new(org, order, &vec![wrote; many], 30_000);
                let edited = vault.each(Op::Append);
                match lacks {
                    Lacks::Line => _ = vault.each(Op::Delete),
                    Lacks::File => vault.switch(&vault.without(&edited), 60_000),
                    Lacks::Nothing | Lacks::Text => {}
                }
                if late {
                    vault.files.step(Wait(600_000));
                }
                let to = if older { &vault.before } else { &vault.after }.clone();
                vault.switch(&to, 60_000);
                assert_eq!(vault.has_slots(), !late);
                let expected = if no_id { vault.after.clone() } else { to };
                let differs = vault.differs(&expected, &|_| false);
                let known = lacks == Lacks::Line && vault.is_older_line_back(&expected, &edited);
                let what = format!(
                    "org {org} order {order:?} wrote {wrote:?} on {many} lacks {lacks:?} late {late} to the text before the write {older}"
                );
                let excused = if known { OLDER_LINE_BACK } else { "-" };
                println!("ROW {what}: {} differ, excused: {excused}", differs.len());
                if !differs.is_empty() && !known {
                    red.push(format!("{what}: {}", differs.join("\n  ")));
                }
            }
        }
    }
    all_green(red);
}

/// There and back: the other branch has an older text, lacks a line, or lacks
/// the files.
#[test]
fn files_git_back_to_the_same_branch() {
    let mut red = Vec::new();
    for (org, order, many, wrote) in worlds() {
        for lacks in [Lacks::Nothing, Lacks::Line, Lacks::Text, Lacks::File] {
            let mut vault = Vault::new(org, order, &vec![wrote; many], 30_000);
            let home = vault.after.clone();
            match lacks {
                Lacks::Nothing => vault.switch(&vault.before.clone(), 60_000),
                Lacks::Line => _ = vault.each(Op::Delete),
                Lacks::Text => _ = vault.each(Op::Append),
                Lacks::File => vault.switch(&vault.without(&home), 60_000),
            }
            vault.switch(&home, 60_000);
            assert!(vault.has_slots());
            let differs = vault.differs(&home, &|_| false);
            let what = format!(
                "org {org} order {order:?} wrote {wrote:?} on {many} the other branch lacks {lacks:?}"
            );
            println!("ROW {what}: {} differ", differs.len());
            if !differs.is_empty() {
                red.push(format!("{what}: {}", differs.join("\n  ")));
            }
        }
    }
    all_green(red);
}

/// Twice there and back over a vault where each page has another mix of what
/// Holon wrote and what the other branch has, seconds after the write.
fn many_pages(org: bool) {
    let wrote =
        Vec::from_iter((0..FILES.len()).map(|i| [Wrote::Word, Wrote::Ids, Wrote::Nothing][i % 3]));
    let lacks = |i: usize| [Lacks::Nothing, Lacks::Line, Lacks::Text, Lacks::File][i / 3 % 4];
    let mut red = Vec::new();
    for order in ORDERS {
        for (pause, middle) in [
            (1_000, 2_000),
            (1_000, 60_000),
            (10_000, 2_000),
            (10_000, 60_000),
        ] {
            let mut vault = Vault::new(org, order, &wrote, pause);
            let home = vault.after.clone();
            for (i, file) in FILES.iter().enumerate() {
                // The line that Holon wrote, then one that it did not write.
                let line = if i < 12 { wrote[i].line() } else { 2 };
                match lacks(i) {
                    Lacks::Line => vault.files.step(Edit(file, Op::Delete, line)),
                    Lacks::Text => vault.files.step(Edit(file, Op::Append, line)),
                    Lacks::Nothing | Lacks::File => {}
                }
            }
            let mut there = vault.files.branch_now();
            for (i, file) in FILES.iter().enumerate() {
                match lacks(i) {
                    Lacks::Nothing => {
                        _ = there.insert(file.to_string(), vault.before[*file].clone())
                    }
                    Lacks::File => _ = there.remove(*file),
                    Lacks::Line | Lacks::Text => {}
                }
            }
            let same = home.iter().filter(|(f, text)| there.get(*f) == Some(*text));
            assert_eq!(
                same.count(),
                2,
                "only what neither Holon nor the branch changed"
            );
            let what = format!("org {org} order {order:?} pause {pause} middle {middle}");
            for round in [1, 2] {
                vault.switch(&there, middle);
                vault.switch(&home, 60_000);
                assert!(vault.has_slots());
                let lives = |n: &Notice| {
                    let was_absent = |id: &str| {
                        (0..FILES.len()).any(|i| lacks(i) == Lacks::File && PAGES[i] == id)
                    };
                    round > 1
                        && n.what == What::Overruled(Overruled::Life)
                        && matches!(&n.about, About::Line(l) if was_absent(l.id()))
                };
                let differs = vault.differs(&home, &lives);
                let excused = vault
                    .files
                    .seen()
                    .notices
                    .iter()
                    .filter(|n| lives(n))
                    .count();
                println!(
                    "ROW {what} round {round}: {} differ, {excused} excused: {PAGE_BACK_AGAIN}",
                    differs.len()
                );
                if !differs.is_empty() {
                    red.push(format!("{what} round {round}: {}", differs.join("\n  ")));
                }
            }
            // The judge sees one page of all: the line that Holon wrote was
            // absent and comes back as it was before the write.
            let file = FILES[3];
            assert_eq!((wrote[3], lacks(3)), (Wrote::Word, Lacks::Line));
            let mut older = home.clone();
            older.insert(file.into(), vault.before[file].clone());
            vault.switch(&there, 60_000);
            vault.switch(&older, 60_000);
            assert!(vault.has_slots());
            let differs = vault.differs(&older, &|_| false);
            println!("CONTROL {what}: {differs:?}");
            let sees = |what: &str| differs.iter().filter(|d| d.contains(what)).count() == 1;
            if differs.len() != 2 || !sees("d.outline: ") || !sees("Overruled(OldText)") {
                red.push(format!("CONTROL {what}: {}", differs.join("\n  ")));
            }
        }
    }
    all_green(red);
}

#[test]
fn files_git_back_many_pages() {
    many_pages(false);
}

#[test]
fn files_git_back_many_pages_org() {
    many_pages(true);
}
