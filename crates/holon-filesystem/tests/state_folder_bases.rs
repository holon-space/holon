//! The merge bases live in `<vault>/.holon/bases`, inside a vault that other
//! devices write. Whatever is there, the bases change no file but their own
//! base-named files in a real `bases`, and each call fails, naming the path,
//! when a folder on the way or the file it reads is a link, the wrong type,
//! a FIFO or a second name of another file. Each absent folder is checked
//! before it is made, so a link that appears in between is refused, never
//! followed.
//!
//! @pbt kind property
//! @pbt gate nextest (holon-filesystem)
#![cfg(unix)]

mod state_folder_support;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use holon_api::EntityUri;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_filesystem::fs_port::FileMeta;
use holon_filesystem::fs_port::FileStamp;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::RealFileSystem;
use holon_filesystem::fs_port::ScannedEntries;
use holon_filesystem::fs_port::StampedRead;
use holon_filesystem::fs_port::WriteBack;
use holon_filesystem::state_dir::EntryKind;
use holon_filesystem::state_dir::StateDir;
use proptest::prelude::*;
use state_folder_support::Entry;
use state_folder_support::Ground;
use state_folder_support::Kind;
use state_folder_support::any_file_kind;
use state_folder_support::any_kind;

const NAMES: [&str; 4] = [".holon", "bases", "base", "intent"];
const ORPHAN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// The kinds of `.holon`, `bases`, and the base and the Intent of one row.
#[derive(Debug, Clone, Copy)]
struct Bases {
    holon: Kind,
    bases: Kind,
    base: Kind,
    intent: Kind,
}

impl Bases {
    fn kinds(&self) -> [Kind; 4] {
        [self.holon, self.bases, self.base, self.intent]
    }

    /// How many names exist: each lies in the one before it.
    fn depth(&self) -> usize {
        match (self.holon, self.bases) {
            (Kind::Real, Kind::Real) => 4,
            (Kind::Real, _) => 2,
            _ => 1,
        }
    }

    fn drawn(&self) -> Vec<(&'static str, Kind)> {
        NAMES
            .into_iter()
            .zip(self.kinds())
            .take(self.depth())
            .collect()
    }

    /// Each name as each kind once, the others real; `bases` first, whose
    /// link the sweep would follow.
    fn each_pair() -> Vec<Self> {
        use Kind::Real;
        let real = Self {
            holon: Real,
            bases: Real,
            base: Real,
            intent: Real,
        };
        [1, 0, 2, 3]
            .into_iter()
            .flat_map(|name| {
                let kinds = if name < 2 {
                    state_folder_support::FOLDER_KINDS_LINKS_FIRST.to_vec()
                } else {
                    state_folder_support::FILE_KINDS.to_vec()
                };
                kinds.into_iter().map(move |k| match name {
                    0 => Self { holon: k, ..real },
                    1 => Self { bases: k, ..real },
                    2 => Self { base: k, ..real },
                    _ => Self { intent: k, ..real },
                })
            })
            .collect()
    }
}

fn any_bases() -> impl Strategy<Value = Bases> {
    use Kind::Real;
    prop_oneof![
        1 => any_kind().prop_map(|holon| Bases { holon, bases: Real, base: Real, intent: Real }),
        1 => any_kind().prop_map(|bases| Bases { holon: Real, bases, base: Real, intent: Real }),
        3 => (any_file_kind(), any_file_kind())
            .prop_map(|(base, intent)| Bases { holon: Real, bases: Real, base, intent }),
    ]
}

fn row() -> EntityUri {
    EntityUri::file("page.org")
}

fn property(state: Bases) -> Result<(), TestCaseError> {
    let temp = tempfile::tempdir().unwrap();
    let ground = Ground::lay(&temp.path().join("vault"), &temp.path().join("outside"));
    let dir = ground.state().join("bases");
    let base_path = dir.join(BaseSidecars::hash(&row().to_string()));
    let intent_path = base_path.with_extension("intent");
    let paths = [ground.state(), dir.clone(), base_path, intent_path];
    let texts = ["", "", "* base\n", "* intent\n"];
    for (i, kind) in state.kinds().into_iter().enumerate().take(state.depth()) {
        ground.plant(&paths[i], kind, i < 2, texts[i]);
    }
    if state.depth() == 4 {
        std::fs::write(dir.join(ORPHAN), "an orphan base\n").unwrap();
        std::fs::write(dir.join(format!("{ORPHAN}.intent")), "an orphan intent\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "not a base\n").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join(ORPHAN), "deeper\n").unwrap();
    }
    let not_real = |i: usize| i < state.depth() && !state.kinds()[i].is_real_or_absent();
    let bad: Vec<PathBuf> = (0..4)
        .filter(|&i| not_real(i))
        .map(|i| paths[i].clone())
        .collect();
    let folder_bad = not_real(0) || not_real(1);
    let own = |path: &Path, entry: &Entry| match entry {
        Entry::Folder => *path == paths[0] || *path == paths[1],
        _ => {
            path.parent() == Some(dir.as_path())
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(state_folder_support::is_base_name)
        }
    };
    let before = ground.others(own);
    let bases = BaseSidecars::new(&ground.vault, Arc::new(RealFileSystem));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let row = row();
    let wrong = |i: usize| i < state.depth() && state.kinds()[i] == Kind::WrongType;
    let check =
        |step: &str, result: std::io::Result<()>, refused: bool| -> Result<(), TestCaseError> {
            prop_assert_eq!(
                &ground.others(own),
                &before,
                "{} changed a file the bases do not own",
                step
            );
            match result {
                Ok(()) => prop_assert!(!refused, "{} acted past {:?}", step, bad),
                Err(err) => {
                    prop_assert!(refused, "{} failed: {}", step, err);
                    state_folder_support::names_a_bad_path(&err.to_string(), &bad)?;
                }
            }
            Ok(())
        };
    check(
        "sweep",
        runtime.block_on(async { bases.sweep(std::slice::from_ref(&row)).await.map(drop) }),
        folder_bad,
    )?;
    check(
        "intents",
        runtime.block_on(async { bases.intents(std::slice::from_ref(&row)).await.map(drop) }),
        folder_bad || not_real(3),
    )?;
    check(
        "get",
        runtime.block_on(async {
            bases
                .get(&row, &BaseSidecars::hash("* base\n"))
                .await
                .map(drop)
        }),
        folder_bad || not_real(2),
    )?;
    check(
        "put_intent",
        runtime.block_on(async { bases.put_intent(&row, "* next\n").await }),
        folder_bad || wrong(3),
    )?;
    check(
        "put",
        runtime.block_on(async { bases.put(&row, "* next\n").await.map(drop) }),
        folder_bad || wrong(2),
    )?;
    check(
        "drop_intent",
        runtime.block_on(async { bases.drop_intent(&row).await }),
        folder_bad || wrong(3),
    )?;
    if state.depth() == 4 {
        prop_assert!(!dir.join(ORPHAN).exists(), "the sweep left an orphan base");
        prop_assert!(
            !dir.join(format!("{ORPHAN}.intent")).exists(),
            "the sweep left an orphan intent"
        );
    }
    Ok(())
}

#[test]
fn the_bases_change_only_their_own_files_in_a_real_folder() {
    state_folder_support::check_each(
        &NAMES,
        Bases::each_pair(),
        any_bases(),
        128,
        Bases::drawn,
        property,
    );
}

/// [`RealFileSystem`] where, right after Holon looked at `at` and found
/// nothing there, another device puts a `kind` at `at`: the window between
/// the check of a part and its making.
struct Appearing<'a> {
    ground: &'a Ground,
    at: PathBuf,
    kind: Kind,
    seen_absent: AtomicBool,
}

#[async_trait]
impl FileSystem for Appearing<'_> {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        RealFileSystem.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        RealFileSystem.read(path).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        RealFileSystem.read_stamped(path).await
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        RealFileSystem
            .write_if_unchanged(path, expected, contents)
            .await
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        RealFileSystem.write(path, contents).await
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.remove(path).await
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir_all(path).await
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir(path)
    }
    async fn read_own_file(&self, path: &std::path::Path) -> std::io::Result<Option<String>> {
        RealFileSystem.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &std::path::Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<holon_filesystem::fs_port::SlotText>> {
        RealFileSystem.read_exchange_slot(page, recorded).await
    }
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<std::path::PathBuf>> {
        RealFileSystem.list_dir(dir)
    }
    fn entry_at(&self, path: &Path) -> std::io::Result<Option<EntryKind>> {
        let found = RealFileSystem.entry_at(path)?;
        if path == self.at && found.is_none() && !self.seen_absent.swap(true, Ordering::SeqCst) {
            self.ground.plant(&self.at, self.kind, true, "");
        }
        Ok(found)
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        RealFileSystem.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        RealFileSystem.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        RealFileSystem.exists(path)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        RealFileSystem.canonicalize(path)
    }
}

const LEVELS: [&str; 3] = [".holon", "kept", "sub"];

fn appeared(&(level, kind): &(usize, Kind)) -> Vec<(&'static str, Kind)> {
    vec![(LEVELS[level], kind)]
}

/// Holon makes the absent parts of `.holon/kept/sub` one at a time, each
/// checked first. Whatever appears at a part between its check and its
/// making, no name outside the vault and no file of the user changes, and
/// the making fails naming that part unless a real folder appeared.
fn each_part_is_checked_before_it_is_made(
    (level, kind): (usize, Kind),
) -> Result<(), TestCaseError> {
    let temp = tempfile::tempdir().unwrap();
    let ground = Ground::lay(&temp.path().join("vault"), &temp.path().join("outside"));
    let parts: Vec<PathBuf> = (1..=3)
        .map(|n| LEVELS[..n].iter().collect::<PathBuf>())
        .map(|part| ground.vault.join(part))
        .collect();
    let own = |path: &Path, entry: &Entry| {
        *path == parts[level] || (*entry == Entry::Folder && parts.iter().any(|p| p == path))
    };
    let before = ground.others(own);
    let fs = Appearing {
        ground: &ground,
        at: parts[level].clone(),
        kind,
        seen_absent: AtomicBool::new(false),
    };
    let result = StateDir::ensure(&fs, &ground.vault, Path::new("kept/sub"));
    prop_assert!(
        fs.seen_absent.load(Ordering::SeqCst),
        "{} was made without a check that found it absent",
        parts[level].display()
    );
    prop_assert_eq!(
        &ground.others(own),
        &before,
        "making the state folder changed a name it does not own"
    );
    match result {
        Ok(dir) => {
            prop_assert!(
                kind.is_real_or_absent(),
                "made past {:?} at {}",
                kind,
                parts[level].display()
            );
            prop_assert_eq!(dir.path(), parts[2].as_path());
        }
        Err(err) => {
            prop_assert!(
                !kind.is_real_or_absent(),
                "a real part was refused: {}",
                err
            );
            prop_assert!(err.to_string().contains("of Holon's own"), "{}", err);
            state_folder_support::names_a_bad_path(&err.to_string(), &parts[level..=level])?;
        }
    }
    Ok(())
}

#[test]
fn each_part_of_the_state_folder_is_checked_before_it_is_made() {
    let fixed = (0..3)
        .flat_map(|level| state_folder_support::KINDS_LINKS_FIRST.map(|kind| (level, kind)))
        .collect();
    state_folder_support::check_each(
        &LEVELS,
        fixed,
        (0..3usize, any_kind()),
        64,
        appeared,
        each_part_is_checked_before_it_is_made,
    );
}
