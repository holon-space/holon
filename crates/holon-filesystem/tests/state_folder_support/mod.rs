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

impl Kind {
    pub fn is_real_or_absent(self) -> bool {
        matches!(self, Kind::Absent | Kind::Real)
    }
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

pub fn entries_under(dir: &Path) -> BTreeMap<PathBuf, Entry> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
        let seen = if kind.is_symlink() {
            Entry::Link(std::fs::read_link(&path).unwrap())
        } else if kind.is_dir() {
            found.extend(entries_under(&path));
            Entry::Folder
        } else if kind.is_file() {
            Entry::File(std::fs::read(&path).unwrap())
        } else {
            Entry::Special
        };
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

/// Runs `property` on each of `fixed`, then on `cases` draws of `strategy`,
/// each case under its own time limit (a FIFO must not hang the run). Prints
/// how often each of `names` was drawn as each kind, and fails when a pair
/// was never drawn.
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
        for kind in KINDS {
            let count = counts.get(&(*name, kind)).copied().unwrap_or(0);
            eprintln!("drawn {name} as {kind:?}: {count}");
            assert!(count > 0, "{name} was never drawn as {kind:?}");
        }
    }
}
