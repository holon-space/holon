//! The steps of a listing. A port only looks at one folder or reads one file at
//! a time; what these looks prove together is decided here (STILLNESS1987).
//!
//! A proof is one moment at which all files are known. Each folder is taken:
//! its names and stamps, and the text of each file whose stamp the core does
//! not know. Then all folders are looked at again, the one that was taken last
//! first. One that differs is taken again, alone, and the second look begins
//! anew. When all were the same in one round, the proof is the moment at which
//! that round began.
//!
//! Two folders that both change in each round give no proof: late, never wrong.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use crate::decide::shown;
use crate::file_port::DiskSeen;
use crate::file_port::Listed;
use crate::file_port::ListedKind;
use crate::file_port::Listing;
use crate::file_port::Scope;
use crate::file_port::UnreadableFolder;
use crate::types::FileKey;
use crate::types::Reason;
use crate::types::Shown;
use crate::types::Stamp;

/// How often one folder is taken before the listing ends without a proof.
const TAKES: usize = 8;

/// The files with the stamp of the text that the core knows. `None`: a read of
/// this file hangs, so the listing does not read it.
pub type Known = BTreeMap<FileKey, Option<Stamp>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderLook {
    Seen(FolderSeen),
    /// It went after its parent was looked at.
    Gone,
    Unreadable(Reason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSeen {
    /// The time of the folder, taken before its first name.
    pub time_ns: i128,
    /// The clock of this disk before the first name.
    pub now_ns: i128,
    /// One step of this clock, as it was measured.
    pub clock_step_ns: i128,
    /// Only the files directly in it.
    pub files: Vec<Listed>,
    /// The paths of the folders directly in it, also the empty ones.
    pub folders: Vec<String>,
    /// The lock file of a git or jj operation, looked for before the first
    /// name. In the nearest folder with `.git`, from the vault upwards, it is
    /// `index.lock` in the folder of git (`.git` can be a file that names it);
    /// for `.jj` it is `working_copy/working_copy.lock` in `.jj`.
    pub switch_runs: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Answer with [`Walk::looked`].
    Look(String),
    /// Answer with [`Walk::was_read`].
    Read(FileKey),
    End(Listing),
}

#[derive(Debug)]
struct Taken {
    seen: FolderSeen,
    times: usize,
}

#[derive(Debug)]
pub struct Walk {
    known: Option<Known>,
    /// The folders below are listed too.
    deep: bool,
    new: Vec<String>,
    taken: BTreeMap<String, Taken>,
    /// The next one is the first.
    round: VecDeque<String>,
    /// So many folders of this round were the same.
    same: usize,
    to_read: Vec<FileKey>,
    texts: BTreeMap<FileKey, DiskSeen>,
    read_again: Vec<(FileKey, DiskSeen)>,
    unreadable: Vec<UnreadableFolder>,
    still: bool,
    /// The last lock file that a look saw.
    switch_runs: Option<String>,
}

impl Walk {
    /// `known`: the listing can prove a page gone, so it reads each other file.
    /// Without it only names are listed, and `still` is about names.
    pub fn new(scope: &Scope, known: Option<Known>) -> Self {
        Self {
            known,
            deep: matches!(scope, Scope::Vault),
            new: match scope {
                Scope::Vault => vec![String::new()],
                Scope::Folders(folders) => folders.iter().rev().cloned().collect(),
            },
            taken: BTreeMap::new(),
            round: VecDeque::new(),
            same: 0,
            to_read: Vec::new(),
            texts: BTreeMap::new(),
            read_again: Vec::new(),
            unreadable: Vec::new(),
            still: true,
            switch_runs: None,
        }
    }

    /// Else it lists only names.
    pub fn reads_files(&self) -> bool {
        self.known.is_some()
    }

    pub fn next(&self) -> Step {
        if let Some(file) = self.to_read.last() {
            return Step::Read(file.clone());
        }
        // A listing that proves nothing still lists each folder.
        if let Some(folder) = self.new.last() {
            return Step::Look(folder.clone());
        }
        if self.still && self.same < self.round.len() {
            return Step::Look(self.round[0].clone());
        }
        Step::End(self.end())
    }

    /// What the look of [`Step::Look`] saw.
    pub fn looked(&mut self, look: FolderLook) {
        let folder = match self.new.pop() {
            Some(new) => new,
            None => self.round.pop_front().expect("a look has a folder"),
        };
        let seen = match look {
            FolderLook::Seen(seen) => seen,
            FolderLook::Gone => return self.goes(&folder),
            FolderLook::Unreadable(reason) => {
                self.goes(&folder);
                self.unreadable.push(UnreadableFolder { folder, reason });
                return;
            }
        };
        self.switch_runs = (seen.switch_runs.clone()).or(self.switch_runs.take());
        if (self.taken.get(&folder)).is_some_and(|before| self.is_same(&before.seen, &seen)) {
            self.same += 1;
            self.round.push_back(folder);
            return;
        }
        let before = self.taken.remove(&folder);
        let times = before.as_ref().map_or(0, |b| b.times) + 1;
        let again = planted_faults::fault!(
            "holon-file-sync::a-folder-that-differs-ends-the-listing",
            self.known.is_some() && times <= TAKES,
            false
        );
        self.still &= before.is_none() || again;
        self.to_read = self.unknown(&seen);
        if self.deep {
            let old = before.map(|b| b.seen.folders).unwrap_or_default();
            for went in old.iter().filter(|old| !seen.folders.contains(old)) {
                self.goes(went);
            }
            let new = seen.folders.iter().rev();
            self.new
                .extend(new.filter(|f| !self.taken.contains_key(*f)).cloned());
        }
        self.taken.insert(folder.clone(), Taken { seen, times });
        self.round.push_front(folder);
        self.same = 0;
    }

    /// What the read of [`Step::Read`] saw.
    pub fn was_read(&mut self, disk: DiskSeen) {
        let file = self.to_read.pop().expect("a read has a file");
        if let Some(before) = self.texts.insert(file.clone(), disk) {
            self.read_again.push((file, before));
        }
    }

    /// The folder and all below it.
    fn goes(&mut self, folder: &str) {
        let below = |f: &str| {
            f.strip_prefix(folder)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        self.taken.retain(|f, _| !below(f));
        self.round.retain(|f| !below(f));
        self.new.retain(|f| !below(f));
        self.unreadable.retain(|u| !below(&u.folder));
        self.same = 0;
    }

    /// Nothing changed in the folder since it was taken.
    fn is_same(&self, before: &FolderSeen, now: &FolderSeen) -> bool {
        let names = planted_faults::fault!(
            "holon-file-sync::a-name-that-went-and-came-back-is-no-change",
            before.time_ns == now.time_ns
                // A change in the moment of the look can leave the time as it is.
                && planted_faults::fault!(
                    "holon-file-sync::a-folder-time-of-this-moment-counts-as-evidence",
                    (before.now_ns - before.time_ns).abs() >= before.clock_step_ns,
                    true
                ),
            true
        );
        names
            && planted_faults::fault!(
                "holon-file-sync::a-text-that-came-in-place-beside-a-listing-is-not-seen",
                self.unknown(now).is_empty(),
                true
            )
    }

    /// The files of a folder that is taken with a text that nobody knows.
    fn unknown(&self, seen: &FolderSeen) -> Vec<FileKey> {
        let Some(known) = &self.known else {
            return Vec::new();
        };
        // Only the text of a page can be the text of a page that is looked for.
        (seen.files.iter().filter(|l| l.kind == ListedKind::Page))
            .filter(|l| {
                let of_core = known.get(&l.file);
                let proof = match self.texts.get(&l.file) {
                    // The core still calls it unread.
                    Some(DiskSeen::Unreadable(_)) => return false,
                    // It was away at its read and is back.
                    Some(DiskSeen::Gone(_))
                        if planted_faults::fault!(
                            "holon-file-sync::a-file-that-is-back-after-its-read-is-not-read-again",
                            false,
                            true
                        ) =>
                    {
                        return false;
                    }
                    Some(disk) => shown(disk).and_then(Shown::proof),
                    None => of_core.copied().flatten(),
                };
                proof != Some(l.stamp) && of_core != Some(&None)
            })
            .map(|l| l.file.clone())
            .filter(|_| {
                planted_faults::fault!(
                    "holon-file-sync::a-new-file-is-read-only-after-the-listing",
                    true,
                    false
                )
            })
            .collect()
    }

    fn end(&self) -> Listing {
        let mut files: Vec<Listed> = (self.taken.values())
            .flat_map(|t| t.seen.files.iter().cloned())
            .collect();
        files.sort_by(|a, b| a.file.cmp(&b.file));
        let (texts, left) = (self.texts.clone().into_iter())
            .partition(|(file, _)| files.binary_search_by(|l| l.file.cmp(file)).is_ok());
        let left: BTreeMap<FileKey, DiskSeen> = left;
        Listing {
            files,
            texts,
            went: planted_faults::fault!(
                "holon-file-sync::a-text-that-only-a-listing-read-goes-with-its-file",
                self.read_again.iter().cloned().chain(left).collect(),
                Vec::new()
            ),
            still: self.still,
            switch_runs: self.switch_runs.clone(),
            unreadable: self.unreadable.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::file_port::GoneProof;

    const CLOCK_STEP: i128 = 10;
    const PATHS: [&str; 6] = ["a.org", "b.org", "f/a.org", "f/b.org", "g/a.org", "g/b.org"];
    const PAGE: &str = "page";

    /// What becomes of the place where the page stood, after its text is in the
    /// new place.
    #[derive(Debug, Clone, Copy)]
    enum Old {
        Deleted,
        InPlace,
        Renamed,
    }

    #[derive(Debug, Clone, Copy)]
    enum Change {
        /// `in_place`: when a file is there.
        PageGoesTo { to: usize, in_place: bool, old: Old },
        /// A program saves another text by a rename.
        Save(usize),
        /// The name goes and the same file comes back.
        OutAndBack(usize),
    }

    #[derive(Default)]
    struct Disk {
        files: BTreeMap<&'static str, (Stamp, &'static str)>,
        folders: BTreeMap<&'static str, i128>,
        now: i128,
        inode: u64,
    }

    fn folder_of(path: &str) -> &str {
        path.rsplit_once('/').map_or("", |(folder, _)| folder)
    }

    impl Disk {
        fn put(&mut self, path: &'static str, text: &'static str, in_place: bool) {
            let old = self
                .files
                .get(path)
                .filter(|_| in_place)
                .map(|(s, _)| s.inode);
            let inode = old.unwrap_or_else(|| {
                self.inode += 1;
                self.folders.insert(folder_of(path), self.now);
                self.inode
            });
            let stamp = Stamp {
                modified_ns: self.now,
                size: 4,
                inode,
            };
            self.files.insert(path, (stamp, text));
        }

        fn remove(&mut self, path: &'static str) {
            self.files.remove(path);
            self.folders.insert(folder_of(path), self.now);
        }

        /// The text of the page stands in a file at each moment.
        fn change(&mut self, change: Change) {
            let at = *self
                .files
                .iter()
                .find(|(_, (_, t))| *t == PAGE)
                .expect("it stands")
                .0;
            match change {
                Change::PageGoesTo { to, in_place, old } if PATHS[to] != at => {
                    self.put(PATHS[to], PAGE, in_place);
                    match old {
                        Old::Deleted => self.remove(at),
                        Old::InPlace => self.put(at, "else", true),
                        Old::Renamed => self.put(at, "else", false),
                    }
                }
                Change::Save(n) if PATHS[n] != at => self.put(PATHS[n], "else", false),
                Change::OutAndBack(n) => {
                    self.folders.insert(folder_of(PATHS[n]), self.now);
                }
                Change::PageGoesTo { .. } | Change::Save(_) => {}
            }
        }

        fn look(&self, folder: &str) -> FolderLook {
            let inside = self
                .files
                .iter()
                .filter(|(path, _)| folder_of(path) == folder);
            FolderLook::Seen(FolderSeen {
                time_ns: self.folders[folder],
                now_ns: self.now,
                clock_step_ns: CLOCK_STEP,
                switch_runs: None,
                files: inside
                    .map(|(path, (stamp, _))| Listed {
                        file: FileKey::parse(path).unwrap(),
                        stamp: *stamp,
                        kind: ListedKind::Page,
                    })
                    .collect(),
                folders: match folder {
                    "" => vec!["f".into(), "g".into()],
                    _ => Vec::new(),
                },
            })
        }

        fn read(&self, file: &FileKey) -> DiskSeen {
            match self.files.get(file.as_str()) {
                Some((stamp, text)) => DiskSeen::Text(Shown {
                    text: (*text).into(),
                    stamp: *stamp,
                    young: self.now - stamp.modified_ns < CLOCK_STEP,
                }),
                None => DiskSeen::Gone(GoneProof {
                    folder: file.folder().into(),
                }),
            }
        }
    }

    fn change() -> impl Strategy<Value = Change> {
        let old = prop_oneof![Just(Old::Deleted), Just(Old::InPlace), Just(Old::Renamed)];
        prop_oneof![
            4 => (0..PATHS.len(), any::<bool>(), old)
                .prop_map(|(to, in_place, old)| Change::PageGoesTo { to, in_place, old }),
            1 => (0..PATHS.len()).prop_map(Change::Save),
            1 => (0..PATHS.len()).prop_map(Change::OutAndBack),
        ]
    }

    /// What was saved in the moment before the listing.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum JustNow {
        Nothing,
        Folders,
        Files,
    }

    /// The listing of a vault in which the core knows each older file but the
    /// one with the page. `changes`: before this step. `ticks`: how far the
    /// clock goes in each step.
    fn listing(
        at: usize,
        there: [bool; 6],
        changes: &BTreeMap<usize, Vec<Change>>,
        ticks: &[i128],
        just_now: JustNow,
    ) -> Listing {
        let mut disk = Disk {
            now: if just_now == JustNow::Files { 1000 } else { 0 },
            ..Disk::default()
        };
        for (n, path) in PATHS
            .iter()
            .enumerate()
            .filter(|(n, _)| there[*n] || *n == at)
        {
            disk.put(path, if n == at { PAGE } else { "else" }, false);
        }
        let time = if just_now == JustNow::Folders {
            1000
        } else {
            0
        };
        disk.folders = [("", time), ("f", time), ("g", time)].into();
        let known = (disk.files.iter())
            .filter(|(_, (stamp, text))| *text != PAGE && stamp.modified_ns == 0)
            .map(|(path, (stamp, _))| (FileKey::parse(path).unwrap(), Some(*stamp)))
            .collect();
        disk.now = 1000;
        let mut walk = Walk::new(&Scope::Vault, Some(known));
        let mut reads = Vec::new();
        for step in 0..1000 {
            for change in changes.get(&step).into_iter().flatten() {
                disk.change(*change);
            }
            match walk.next() {
                Step::Look(folder) => walk.looked(disk.look(&folder)),
                Step::Read(file) => {
                    let read = disk.read(&file);
                    reads.push((file, read.clone()));
                    walk.was_read(read);
                }
                Step::End(listing) => {
                    for (file, read) in &reads {
                        let told = listing.texts.get(file) == Some(read)
                            || listing.went.contains(&(file.clone(), read.clone()));
                        assert!(
                            told,
                            "the listing keeps its read of {file:?} for itself: {read:?}"
                        );
                    }
                    return listing;
                }
            }
            disk.now += ticks[step % ticks.len()];
        }
        panic!("the listing has no end")
    }

    fn found(listing: &Listing) -> bool {
        (listing.texts.values()).any(|disk| shown(disk).is_some_and(|s| &*s.text == PAGE))
    }

    /// Not drawn: drawn moves hit the moments between two looks too seldom.
    /// "The folder time the same (equal names and stamps are not enough)",
    /// "young folder time is no evidence", "young file stamp in the second look
    /// is no evidence" (rule of STILLNESS1987).
    #[test]
    fn a_still_listing_found_the_page_after_each_pair_of_moves() {
        let to = |n| (0..PATHS.len()).map(move |to| (n, to));
        let moves: Vec<_> = (0..9).flat_map(to).collect();
        let mut stills = 0;
        for just_now in [JustNow::Nothing, JustNow::Folders, JustNow::Files] {
            for (at, there, stands) in [0, 2, 4]
                .map(|at| [(at, true), (at, false)])
                .concat()
                .into_iter()
                .flat_map(|(at, there)| [0, 3, 4, 5, 6, 7].map(|n| (at, there, n)))
            {
                // The clock stands for so many steps.
                let mut ticks = vec![0; stands];
                ticks.extend([CLOCK_STEP; 1000]);
                for (i, first) in moves.iter().enumerate() {
                    for second in &moves[i..] {
                        let mut changes = BTreeMap::<usize, Vec<Change>>::new();
                        for (n, to) in [*first, *second] {
                            changes.entry(n).or_default().push(Change::PageGoesTo {
                                to,
                                in_place: true,
                                old: Old::Deleted,
                            });
                        }
                        let listing = listing(at, [there; 6], &changes, &ticks, just_now);
                        stills += usize::from(listing.still);
                        assert!(
                            !listing.still || found(&listing),
                            "{just_now:?}, at {at}, there {there}, the clock stands {stands}, \
                             {changes:?}: {listing:#?}"
                        );
                    }
                }
            }
        }
        assert!(stills > 1000, "only {stills} listings were still");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(20_000))]

        /// The core knew the page only at a path that is free now.
        #[test]
        fn a_still_listing_found_the_page_that_always_stood_somewhere(
            at in 0..PATHS.len(),
            there in any::<[bool; 6]>(),
            changes in prop::collection::btree_map(0..24usize, prop::collection::vec(change(), 1..3), 0..5),
            ticks in prop::collection::vec(prop_oneof![Just(0), Just(3), Just(CLOCK_STEP)], 1..6),
        ) {
            let listing = listing(at, there, &changes, &ticks, JustNow::Nothing);
            prop_assert!(!listing.still || found(&listing), "{listing:#?}");
        }

        /// Each folder is taken again fewer times than its limit.
        #[test]
        fn a_listing_beside_a_few_changes_is_still(
            at in 0..PATHS.len(),
            there in any::<[bool; 6]>(),
            changes in prop::collection::btree_map(0..24usize, prop::collection::vec(change(), 1..3), 0..3),
        ) {
            let listing = listing(at, there, &changes, &[CLOCK_STEP], JustNow::Nothing);
            prop_assert!(listing.still && found(&listing), "{listing:#?}");
        }
    }
}
