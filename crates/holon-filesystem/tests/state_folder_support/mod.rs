// What another device can put at a name below `<vault>/.holon`, planted on
// the real file system, and a snapshot of the files that never follows a
// link. Shared by the state-folder properties of the lock, the bases, the
// kept copies and the boot.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use proptest::strategy::Strategy;
use proptest::test_runner::TestCaseResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Absent,
    Real,
    LinkToFile,
    LinkToFolderWithFiles,
    Dangling,
    LinkInsideTheVault,
    /// A file where a folder belongs, a folder where a file belongs.
    WrongType,
    Fifo,
    /// Only at a file name: another name of a file outside the vault.
    HardLinkToFile,
    /// Only at a file name: another name of the user's file in the vault.
    HardLinkInsideTheVault,
}

pub const KINDS: [Kind; 8] = [
    Kind::Absent,
    Kind::Real,
    Kind::LinkToFile,
    Kind::LinkToFolderWithFiles,
    Kind::Dangling,
    Kind::LinkInsideTheVault,
    Kind::WrongType,
    Kind::Fifo,
];

/// The order of the fixed cases: a red shows a link case first.
pub const KINDS_LINKS_FIRST: [Kind; 8] = [
    Kind::LinkToFile,
    Kind::LinkToFolderWithFiles,
    Kind::Dangling,
    Kind::LinkInsideTheVault,
    Kind::WrongType,
    Kind::Fifo,
    Kind::Absent,
    Kind::Real,
];

/// The order of the fixed cases of a folder name: a red shows first a write
/// or a delete that lands in the folder outside.
pub const FOLDER_KINDS_LINKS_FIRST: [Kind; 8] = [
    Kind::LinkToFolderWithFiles,
    Kind::LinkToFile,
    Kind::Dangling,
    Kind::LinkInsideTheVault,
    Kind::WrongType,
    Kind::Fifo,
    Kind::Absent,
    Kind::Real,
];

/// What another device can put at a file name Holon writes or reads; a red
/// shows first a write or a read that reaches a file not Holon's own.
pub const FILE_KINDS: [Kind; 10] = [
    Kind::LinkToFile,
    Kind::HardLinkToFile,
    Kind::LinkInsideTheVault,
    Kind::HardLinkInsideTheVault,
    Kind::LinkToFolderWithFiles,
    Kind::Dangling,
    Kind::WrongType,
    Kind::Fifo,
    Kind::Real,
    Kind::Absent,
];

pub fn any_file_kind() -> impl Strategy<Value = Kind> + Clone {
    proptest::sample::select(FILE_KINDS.to_vec())
}

impl Kind {
    pub fn is_real_or_absent(self) -> bool {
        matches!(self, Kind::Absent | Kind::Real)
    }
}

/// The file that the `file` row names as the page an exchange took off its
/// path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Nothing,
    /// The file now at the page's path.
    ThePage,
    /// The target of the `Kind`s that name a file outside the vault.
    TheFileOutside,
    /// The target of the `Kind`s that name a file in the vault.
    TheFileInside,
}

impl Recorded {
    pub const ALL: [Recorded; 4] = [
        Recorded::ThePage,
        Recorded::TheFileOutside,
        Recorded::TheFileInside,
        Recorded::Nothing,
    ];

    pub fn inode(self, ground: &Ground, page: &Path) -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        let file = match self {
            Recorded::Nothing => return None,
            Recorded::ThePage => page.to_path_buf(),
            Recorded::TheFileOutside => ground.outside.join("notes.txt"),
            Recorded::TheFileInside => ground.vault.join("inner/keep.txt"),
        };
        Some(std::fs::metadata(file).unwrap().ino())
    }

    /// A `kind` at the exchange slot is the recorded file under another name.
    pub fn is_at_the_slot_as(self, kind: Kind) -> bool {
        matches!(
            (self, kind),
            (Recorded::TheFileOutside, Kind::HardLinkToFile)
                | (Recorded::TheFileInside, Kind::HardLinkInsideTheVault)
        )
    }
}

pub fn any_slot() -> impl Strategy<Value = (Kind, Recorded)> + Clone {
    (
        any_file_kind(),
        proptest::sample::select(Recorded::ALL.to_vec()),
    )
}

/// Each kind at the exchange slot beside each recorded file.
pub fn each_slot() -> Vec<(Kind, Recorded)> {
    Recorded::ALL
        .into_iter()
        .flat_map(|recorded| FILE_KINDS.map(|kind| (kind, recorded)))
        .collect()
}

pub fn any_kind() -> impl Strategy<Value = Kind> + Clone {
    proptest::sample::select(KINDS.to_vec())
}

/// A name the sweep takes for its own: 64 hex digits, also with `.intent`.
pub const FOREIGN_HEX: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

pub fn is_base_name(name: &str) -> bool {
    let hex = name.strip_suffix(".intent").unwrap_or(name);
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The vault and a folder outside it that a link may point at: a file with
/// content and files named as the sweep names its own.
pub struct Ground {
    pub vault: PathBuf,
    pub outside: PathBuf,
}

impl Ground {
    pub fn lay(vault: &Path, outside: &Path) -> Self {
        std::fs::create_dir_all(vault.join("inner")).unwrap();
        std::fs::write(vault.join("inner/keep.txt"), "the user's\n").unwrap();
        std::fs::create_dir_all(outside).unwrap();
        std::fs::write(outside.join("notes.txt"), "outside the vault\n").unwrap();
        std::fs::write(outside.join(FOREIGN_HEX), "named like a base\n").unwrap();
        std::fs::write(outside.join(format!("{FOREIGN_HEX}.intent")), "an intent\n").unwrap();
        Self {
            vault: vault.to_path_buf(),
            outside: outside.to_path_buf(),
        }
    }

    pub fn state(&self) -> PathBuf {
        self.vault.join(".holon")
    }

    /// Make `path` a `kind`; `folder` says what a real one is. A real file
    /// holds `real_text`.
    pub fn plant(&self, path: &Path, kind: Kind, folder: bool, real_text: &str) {
        let link = |to: PathBuf| std::os::unix::fs::symlink(to, path).unwrap();
        match kind {
            Kind::Absent => {}
            Kind::Real if folder => std::fs::create_dir(path).unwrap(),
            Kind::Real => std::fs::write(path, real_text).unwrap(),
            Kind::LinkToFile => link(self.outside.join("notes.txt")),
            Kind::LinkToFolderWithFiles => link(self.outside.clone()),
            Kind::Dangling => link(self.outside.join("missing")),
            Kind::LinkInsideTheVault if folder => link(self.vault.join("inner")),
            Kind::LinkInsideTheVault => link(self.vault.join("inner/keep.txt")),
            Kind::WrongType if folder => std::fs::write(path, "not a folder\n").unwrap(),
            Kind::WrongType => std::fs::create_dir(path).unwrap(),
            Kind::Fifo => {
                let made = std::process::Command::new("mkfifo")
                    .arg(path)
                    .status()
                    .unwrap();
                assert!(made.success(), "mkfifo {}", path.display());
            }
            Kind::HardLinkToFile => {
                assert!(!folder, "a hard link stands only at a file name");
                std::fs::hard_link(self.outside.join("notes.txt"), path).unwrap();
            }
            Kind::HardLinkInsideTheVault => {
                assert!(!folder, "a hard link stands only at a file name");
                std::fs::hard_link(self.vault.join("inner/keep.txt"), path).unwrap();
            }
        }
    }

    /// Puts a `kind` at the first name each file Holon writes below `below`
    /// is staged at, as another device may between the naming and the
    /// making. Stops when the returned value drops.
    #[cfg(feature = "crash-injection")]
    pub fn plant_at_staging_names(&self, below: &Path, kind: Kind) -> Staged {
        let planted = std::sync::Arc::new(Mutex::new(BTreeMap::new()));
        let record = planted.clone();
        let targets = Mutex::new(std::collections::BTreeSet::new());
        let ground = Ground {
            vault: self.vault.clone(),
            outside: self.outside.clone(),
        };
        holon_filesystem::crash_injection::plant_at_staging_names(
            below.to_path_buf(),
            std::sync::Arc::new(move |name: &Path| {
                let target = holon_filesystem::fs_port::atomic_temp_target(name)
                    .unwrap_or_else(|| panic!("{} is no staging name", name.display()));
                if !targets.lock().unwrap().insert(target) || entry_of(name).is_some() {
                    return;
                }
                ground.plant(name, kind, false, "left by a crash\n");
                if let Some(entry) = entry_of(name) {
                    record.lock().unwrap().insert(name.to_path_buf(), entry);
                }
            }),
        );
        Staged {
            below: below.to_path_buf(),
            planted,
        }
    }

    /// Remove what `plant` put at `path` when it is not real.
    pub fn unplant(&self, path: &Path) {
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(path).unwrap(),
            Ok(_) => std::fs::remove_file(path).unwrap(),
            Err(e) => panic!("unplant {}: {e}", path.display()),
        }
    }

    /// Every entry of the vault and of the outside folder, links not
    /// followed and FIFOs not opened, minus those `own` names.
    pub fn others(&self, own: impl Fn(&Path, &Entry) -> bool) -> BTreeMap<PathBuf, Entry> {
        let mut all = entries_under(&self.vault);
        all.extend(entries_under(&self.outside));
        all.into_iter().filter(|(p, e)| !own(p, e)).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    File(Vec<u8>),
    Folder,
    Link(PathBuf),
    Special,
}

/// What `Ground::plant_at_staging_names` put, by staging name.
#[cfg(feature = "crash-injection")]
pub struct Staged {
    below: PathBuf,
    pub planted: std::sync::Arc<Mutex<BTreeMap<PathBuf, Entry>>>,
}

#[cfg(feature = "crash-injection")]
impl Drop for Staged {
    fn drop(&mut self) {
        holon_filesystem::crash_injection::stop_planting_at_staging_names(&self.below);
    }
}

/// Mode, size, inode, link count, modification and change time.
pub type Metadata = (u32, u64, u64, u64, (i64, i64), (i64, i64));

/// The `Metadata` of each entry that is no folder: what a write through
/// another name of a file would change.
pub fn metadata_of(entries: &BTreeMap<PathBuf, Entry>) -> BTreeMap<PathBuf, Metadata> {
    use std::os::unix::fs::MetadataExt;
    entries
        .iter()
        .filter(|(_, entry)| !matches!(entry, Entry::Folder))
        .map(|(path, _)| {
            let m = std::fs::symlink_metadata(path)
                .unwrap_or_else(|e| panic!("metadata of {}: {e}", path.display()));
            let times = ((m.mtime(), m.mtime_nsec()), (m.ctime(), m.ctime_nsec()));
            (
                path.clone(),
                (m.mode(), m.size(), m.ino(), m.nlink(), times.0, times.1),
            )
        })
        .collect()
}

/// The entry at `path`, a link not followed and a FIFO not opened.
pub fn entry_of(path: &Path) -> Option<Entry> {
    let kind = std::fs::symlink_metadata(path).ok()?.file_type();
    Some(if kind.is_symlink() {
        Entry::Link(std::fs::read_link(path).unwrap())
    } else if kind.is_dir() {
        Entry::Folder
    } else if kind.is_file() {
        Entry::File(std::fs::read(path).unwrap())
    } else {
        Entry::Special
    })
}

pub fn entries_under(dir: &Path) -> BTreeMap<PathBuf, Entry> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let seen = entry_of(&path).unwrap();
        if seen == Entry::Folder {
            found.extend(entries_under(&path));
        }
        found.insert(path, seen);
    }
    found
}

/// `message` names one of `bad` itself, not only a path below it or a
/// longer name that starts with it.
pub fn names_a_bad_path(message: &str, bad: &[PathBuf]) -> TestCaseResult {
    let names = |path: &PathBuf| {
        let shown = path.display().to_string();
        message.match_indices(&shown).any(|(at, _)| {
            message[at + shown.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '/' | '.' | '-' | '_'))
        })
    };
    proptest::prop_assert!(
        bad.iter().any(names),
        "the refusal names none of {:?}: {}",
        bad,
        message
    );
    Ok(())
}

/// [`check_each_of`] over [`KINDS`].
pub fn check_each<S>(
    names: &[&'static str],
    fixed: Vec<S::Value>,
    strategy: S,
    cases: u32,
    drawn: fn(&S::Value) -> Vec<(&'static str, Kind)>,
    property: fn(S::Value) -> TestCaseResult,
) where
    S: Strategy,
    S::Value: Clone + Debug + Send + 'static,
{
    check_each_of(&KINDS, names, fixed, strategy, cases, drawn, property);
}

/// Runs `property` on each of `fixed`, then on `cases` draws of `strategy`,
/// each case under its own time limit (a FIFO must not hang the run). Prints
/// how often each of `names` was drawn as each of `kinds`, and fails when a
/// pair was never drawn.
pub fn check_each_of<S>(
    kinds: &[Kind],
    names: &[&'static str],
    fixed: Vec<S::Value>,
    strategy: S,
    cases: u32,
    drawn: fn(&S::Value) -> Vec<(&'static str, Kind)>,
    property: fn(S::Value) -> TestCaseResult,
) where
    S: Strategy,
    S::Value: Clone + Debug + Send + 'static,
{
    let counts = Mutex::new(BTreeMap::new());
    let in_time = |case: S::Value| -> TestCaseResult {
        for pair in drawn(&case) {
            *counts.lock().unwrap().entry(pair).or_insert(0usize) += 1;
        }
        let (done, result) = std::sync::mpsc::channel();
        let shown = format!("{case:?}");
        std::thread::spawn(move || done.send(property(case)));
        result
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("the case {shown} did not end within 30 s"))
    };
    for case in fixed {
        let shown = format!("{case:?}");
        in_time(case).unwrap_or_else(|e| panic!("{shown}: {e}"));
    }
    let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases,
        failure_persistence: None,
        ..Default::default()
    });
    runner
        .run(&strategy, in_time)
        .unwrap_or_else(|e| panic!("{e}"));
    let counts = counts.into_inner().unwrap();
    for name in names {
        for &kind in kinds {
            let count = counts.get(&(*name, kind)).copied().unwrap_or(0);
            eprintln!("drawn {name} as {kind:?}: {count}");
            assert!(count > 0, "{name} was never drawn as {kind:?}");
        }
    }
}
