//! One writer per vault (Model.md invariant 4, at the process boundary).
//!
//! Every session that opens a vault writes into it: org write-back, the
//! `.loro` snapshots and sidecars, `.holon/*`. Two such sessions
//! each save their whole Loro document, so the last saver drops the other's
//! edits. The first session therefore holds an exclusive `flock` on
//! `{vault}/.holon/writer.lock` for its lifetime, and any other session on the
//! same vault refuses to boot. The OS drops the lock when the holder dies, so
//! a crash leaves nothing to clean up.

use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io::Read;
use std::io::Seek;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use holon_filesystem::RealFileSystem;
use holon_filesystem::state_dir::EntryKind;
use holon_filesystem::state_dir::StateDir;
pub use holon_filesystem::state_dir::VAULT_STATE_DIR;
use holon_filesystem::state_dir::not_real;
/// The writer lock, inside [`VAULT_STATE_DIR`].
pub const WRITER_LOCK_FILE: &str = "writer.lock";

/// Create `vault_root` and seed an empty one with the bundled `index.org`.
///
/// A mobile platform hands the app a data dir, not a vault, so its entry runs
/// this before the boot. [`VaultLock::acquire`] stays strict: a desktop user
/// who names a missing vault has made a mistake the boot must report.
pub fn ensure_vault_dir(vault_root: &Path) -> Result<()> {
    std::fs::create_dir_all(vault_root)
        .with_context(|| format!("creating the vault {}", vault_root.display()))?;
    let empty = std::fs::read_dir(vault_root)
        .with_context(|| format!("listing the vault {}", vault_root.display()))?
        .next()
        .is_none();
    if empty {
        // The Journals page is seeded at boot as blocks: a `Journals.org`
        // here would make a second Journals page.
        let seed = vault_root.join("index.org");
        std::fs::write(&seed, DEFAULT_INDEX_ORG)
            .with_context(|| format!("seeding the vault with {}", seed.display()))?;
    }
    Ok(())
}

const DEFAULT_INDEX_ORG: &str = include_str!("../../../assets/default/index.org");

/// The held writer lock of one vault. Released by [`VaultLock::release`] or,
/// failing that, when the value drops and the file closes.
#[derive(Debug)]
pub struct VaultLock {
    vault_root: PathBuf,
    file: Mutex<Option<File>>,
}

impl VaultLock {
    /// Take the writer lock of `vault_root`, or refuse because another
    /// session holds it or because a name of the state folder is not the
    /// real file or folder Holon keeps there. This is the one check that
    /// stops the start; the bases and the kept copies check again at each
    /// write.
    pub fn acquire(vault_root: &Path) -> Result<Self> {
        if !vault_root.is_dir() {
            return Err(anyhow!(
                "refusing to start: vault {} does not exist or is not a directory",
                vault_root.display()
            ));
        }
        let refuse = |e: std::io::Error| anyhow!("refusing to start: {e}");
        let dir = StateDir::ensure(&RealFileSystem, vault_root, Path::new("")).map_err(refuse)?;
        for below in ["bases", "kept"] {
            StateDir::find(&RealFileSystem, vault_root, Path::new(below)).map_err(refuse)?;
        }
        let path = dir.path().join(WRITER_LOCK_FILE);
        let mut file = open_lock_file(&path).map_err(refuse)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(anyhow!(
                    "refusing to start: vault {} is held by {}. Quit that instance first.",
                    vault_root.display(),
                    describe_holder(&mut file, &path)
                ));
            }
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| {
                    format!(
                        "taking the vault writer lock {} failed (a vault on a network file \
                         system cannot be locked)",
                        path.display()
                    )
                });
            }
        }

        // Who holds the lock, for the refusal message only: the `flock` is the
        // truth.
        let holder = serde_json::json!({
            "pid": std::process::id(),
            "binary": std::env::current_exe()
                .context("resolving this binary's path for the vault lock")?
                .display()
                .to_string(),
            "started_at": chrono::Utc::now().to_rfc3339(),
        });
        file.set_len(0)
            .and_then(|()| file.write_all(format!("{holder}\n").as_bytes()))
            .with_context(|| format!("recording the holder in {}", path.display()))?;

        Ok(Self {
            vault_root: vault_root.to_path_buf(),
            file: Mutex::new(Some(file)),
        })
    }

    /// Give the vault to the next writer. Called once the session wrote its
    /// last byte into the vault; a later call does nothing.
    pub fn release(&self) -> Result<()> {
        let Some(file) = self.file.lock().expect("vault lock mutex poisoned").take() else {
            return Ok(());
        };
        file.unlock().with_context(|| {
            format!(
                "releasing the writer lock of vault {}",
                self.vault_root.display()
            )
        })
    }
}

/// `path` as the regular file it was when checked: made new, or opened
/// without following a link and without cutting it.
fn open_lock_file(path: &Path) -> std::io::Result<File> {
    let at = |e: std::io::Error| std::io::Error::new(e.kind(), format!("{}: {e}", path.display()));
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => return Ok(file),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(at(e)),
    }
    let checked = std::fs::symlink_metadata(path).map_err(at)?;
    let found = EntryKind::of(checked.file_type());
    if found != EntryKind::File {
        return Err(not_real(path, found, EntryKind::File));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(at)?;
    let opened = file.metadata().map_err(at)?;
    if !same_file(&checked, &opened) {
        return Err(not_real(path, EntryKind::Link, EntryKind::File));
    }
    if has_second_name(&opened) {
        return Err(not_real(path, EntryKind::HardLink, EntryKind::File));
    }
    Ok(file)
}

#[cfg(unix)]
fn has_second_name(opened: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(opened) != 1
}

/// Windows has no stable std call for the link count; a hard link there is
/// not seen.
#[cfg(not(unix))]
fn has_second_name(_: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn same_file(checked: &std::fs::Metadata, opened: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (checked.dev(), checked.ino()) == (opened.dev(), opened.ino())
}

/// Windows has no stable std call to compare the two; the check before the
/// open stands alone there.
#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    true
}

fn describe_holder(file: &mut File, path: &Path) -> String {
    let mut raw = String::new();
    let read = file
        .rewind()
        .and_then(|()| file.read_to_string(&mut raw).map(drop));
    let raw = match read {
        Ok(()) => raw,
        Err(e) => {
            return format!(
                "an instance whose record in {} cannot be read ({e})",
                path.display()
            );
        }
    };
    let recorded = serde_json::from_str::<serde_json::Value>(raw.trim())
        .ok() // ALLOW(ok): an unparseable record is reported verbatim below
        .and_then(|v| {
            Some((
                v.get("pid")?.as_u64()?,
                v.get("binary")?.as_str()?.to_string(),
                v.get("started_at")?.as_str()?.to_string(),
            ))
        });
    match recorded {
        Some((pid, binary, started_at)) => format!("pid {pid} ({binary}, since {started_at})"),
        None => format!(
            "a Holon instance that has not recorded itself yet ({} holds {raw:?})",
            path.display()
        ),
    }
}

/// The vault a session writes, held from before its DB opens until
/// `shutdown_session` releases it. Every composition that boots a session
/// registers one.
#[derive(Debug)]
pub enum SessionVault {
    /// The session is configured without a vault.
    Absent,
    Held(VaultLock),
}

impl SessionVault {
    pub fn acquire(vault_root: Option<&Path>) -> Result<Self> {
        Ok(match vault_root {
            Some(root) => Self::Held(VaultLock::acquire(root)?),
            None => Self::Absent,
        })
    }

    pub fn assert_holds(&self, vault_root: Option<&Path>) {
        let held = match self {
            Self::Absent => None,
            Self::Held(lock) => Some(lock.vault_root.as_path()),
        };
        assert_eq!(
            held, vault_root,
            "the session vault the composition acquired is not the configured one"
        );
    }

    pub fn register(self, injector: &fluxdi::Injector) {
        let vault = fluxdi::Shared::new(self);
        injector.provide::<SessionVault>(fluxdi::Provider::root(move |_| vault.clone()));
    }
}

#[cfg(all(test, unix))]
#[path = "../../holon-filesystem/tests/state_folder_support/mod.rs"]
pub(crate) mod state_folder_support;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_vault_refuses_a_second_lock_and_names_the_holder() {
        let vault = tempfile::tempdir().unwrap();
        let held = VaultLock::acquire(vault.path()).unwrap();
        let err = VaultLock::acquire(vault.path()).unwrap_err().to_string();
        assert!(
            err.contains(&format!("pid {}", std::process::id())),
            "the refusal must name the holder's pid: {err}"
        );
        held.release().unwrap();
        VaultLock::acquire(vault.path()).expect("a released vault can be locked again");
    }

    #[test]
    fn dropping_the_holder_frees_the_vault() {
        let vault = tempfile::tempdir().unwrap();
        drop(VaultLock::acquire(vault.path()).unwrap());
        VaultLock::acquire(vault.path()).expect("a dropped holder frees the vault");
    }

    #[test]
    fn a_missing_vault_root_is_refused_without_creating_it() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("mistyped");
        let err = format!("{:#}", VaultLock::acquire(&root).unwrap_err());
        assert!(
            err.contains(&root.display().to_string()),
            "the refusal must name the missing vault: {err}"
        );
        assert!(
            !root.exists(),
            "acquiring a missing vault created {}",
            root.display()
        );
    }

    #[test]
    fn an_unreadable_holder_record_keeps_the_refusal() {
        let vault = tempfile::tempdir().unwrap();
        let _held = VaultLock::acquire(vault.path()).unwrap();
        std::fs::write(
            vault.path().join(VAULT_STATE_DIR).join(WRITER_LOCK_FILE),
            [0xff, 0xfe, 0xfd],
        )
        .unwrap();
        let err = format!("{:#}", VaultLock::acquire(vault.path()).unwrap_err());
        assert!(
            err.contains("refusing to start") && err.contains(&vault.path().display().to_string()),
            "an unreadable holder record must not hide the refusal: {err}"
        );
    }

    #[test]
    fn a_second_release_is_harmless() {
        let vault = tempfile::tempdir().unwrap();
        let held = VaultLock::acquire(vault.path()).unwrap();
        held.release().unwrap();
        held.release()
            .expect("a released lock releases again without effect");
    }

    #[test]
    fn two_vaults_lock_independently() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let _a = VaultLock::acquire(a.path()).unwrap();
        VaultLock::acquire(b.path()).expect("another vault is not held");
    }

    #[derive(Debug, Clone)]
    enum VaultState {
        /// Missing, under `depth` missing parents.
        Absent {
            depth: usize,
        },
        Empty,
        Holding(Vec<(String, Vec<u8>)>),
        /// A file sits where the vault dir belongs.
        FileInTheWay,
    }

    fn any_vault_state() -> impl proptest::strategy::Strategy<Value = VaultState> {
        use proptest::prelude::*;
        prop_oneof![
            (0usize..4).prop_map(|depth| VaultState::Absent { depth }),
            Just(VaultState::Empty),
            prop::collection::btree_map(
                "[a-z]{1,8}(\\.org)?",
                prop::collection::vec(any::<u8>(), 0..64),
                1..4
            )
            .prop_map(|files| VaultState::Holding(files.into_iter().collect())),
            Just(VaultState::FileInTheWay),
        ]
    }

    fn files_under(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect()
    }

    proptest::proptest! {
        /// Whatever the vault's state, the result is a lockable vault dir:
        /// a missing or empty one holds exactly the bundled `index.org`, an
        /// existing one keeps its bytes, and a second call changes nothing.
        /// A file in the way is an error that leaves the file alone.
        #[test]
        fn ensure_vault_dir_makes_a_lockable_vault(state in any_vault_state()) {
            let temp = tempfile::tempdir().unwrap();
            let vault = match &state {
                VaultState::Absent { depth } => (0..*depth)
                    .fold(temp.path().to_path_buf(), |p, i| p.join(format!("d{i}")))
                    .join("vault"),
                _ => temp.path().join("vault"),
            };
            match &state {
                VaultState::Absent { .. } => {}
                VaultState::Empty => std::fs::create_dir(&vault).unwrap(),
                VaultState::Holding(files) => {
                    std::fs::create_dir(&vault).unwrap();
                    for (name, bytes) in files {
                        std::fs::write(vault.join(name), bytes).unwrap();
                    }
                }
                VaultState::FileInTheWay => std::fs::write(&vault, b"not a vault").unwrap(),
            }

            let result = ensure_vault_dir(&vault);
            if let VaultState::FileInTheWay = state {
                proptest::prop_assert!(result.is_err());
                proptest::prop_assert_eq!(std::fs::read(&vault).unwrap(), b"not a vault".to_vec());
                proptest::prop_assert!(VaultLock::acquire(&vault).is_err());
                return Ok(());
            }
            result.unwrap();
            proptest::prop_assert!(vault.is_dir());
            let after = files_under(&vault);
            let expected = match &state {
                VaultState::Holding(files) => files
                    .iter()
                    .map(|(name, bytes)| (vault.join(name), bytes.clone()))
                    .collect(),
                _ => std::collections::BTreeMap::from([(
                    vault.join("index.org"),
                    DEFAULT_INDEX_ORG.as_bytes().to_vec(),
                )]),
            };
            proptest::prop_assert_eq!(&after, &expected);

            ensure_vault_dir(&vault).unwrap();
            proptest::prop_assert_eq!(files_under(&vault), after);
            VaultLock::acquire(&vault).expect("an ensured vault can be locked");
        }
    }

    /// The kinds of `.holon` and of `writer.lock`, `bases` and `kept` in it;
    /// the inner three exist only below a real `.holon`.
    #[cfg(unix)]
    #[derive(Debug, Clone, Copy)]
    struct StartState {
        holon: state_folder_support::Kind,
        lock: state_folder_support::Kind,
        bases: state_folder_support::Kind,
        kept: state_folder_support::Kind,
    }

    #[cfg(unix)]
    impl StartState {
        const NAMES: [&'static str; 4] = [".holon", WRITER_LOCK_FILE, "bases", "kept"];

        fn drawn(&self) -> Vec<(&'static str, state_folder_support::Kind)> {
            let all = [self.holon, self.lock, self.bases, self.kept];
            let inner = if self.holon == state_folder_support::Kind::Real {
                4
            } else {
                1
            };
            Self::NAMES.into_iter().zip(all).take(inner).collect()
        }

        /// Each name as each kind once, the other names real; `writer.lock`
        /// first, whose link the open would follow.
        fn each_pair() -> Vec<Self> {
            use state_folder_support::Kind::Real;
            let real = Self {
                holon: Real,
                lock: Real,
                bases: Real,
                kept: Real,
            };
            [1, 0, 2, 3]
                .into_iter()
                .flat_map(|name| {
                    let kinds = if name == 1 {
                        state_folder_support::FILE_KINDS.to_vec()
                    } else {
                        state_folder_support::KINDS_LINKS_FIRST.to_vec()
                    };
                    kinds.into_iter().map(move |k| match name {
                        0 => Self { holon: k, ..real },
                        1 => Self { lock: k, ..real },
                        2 => Self { bases: k, ..real },
                        _ => Self { kept: k, ..real },
                    })
                })
                .collect()
        }

        fn any() -> impl proptest::strategy::Strategy<Value = Self> {
            use proptest::prelude::*;
            use state_folder_support::Kind::Real;
            use state_folder_support::any_file_kind;
            use state_folder_support::any_kind;
            prop_oneof![
                1 => any_kind().prop_map(|holon| Self { holon, lock: Real, bases: Real, kept: Real }),
                3 => (any_file_kind(), any_kind(), any_kind())
                    .prop_map(|(lock, bases, kept)| Self { holon: Real, lock, bases, kept }),
            ]
        }
    }

    /// Whatever another device put into the state folder, `acquire` changes
    /// no file but its own `writer.lock` in a real `.holon`, refuses the
    /// start exactly when `.holon`, `writer.lock`, `bases` or `kept` is a
    /// link, the wrong type, a FIFO or a second name of another file, names
    /// that path, and starts once the bad names are gone.
    #[cfg(unix)]
    #[test]
    fn acquire_changes_only_its_own_files_and_refuses_what_is_not_real() {
        use state_folder_support::Entry;
        use state_folder_support::Ground;
        state_folder_support::check_each(
            &StartState::NAMES,
            StartState::each_pair(),
            StartState::any(),
            128,
            StartState::drawn,
            |state| {
                let temp = tempfile::tempdir().unwrap();
                let ground = Ground::lay(&temp.path().join("vault"), &temp.path().join("outside"));
                let holon = ground.state();
                ground.plant(&holon, state.holon, true, "");
                let paths = [
                    holon.clone(),
                    holon.join(WRITER_LOCK_FILE),
                    holon.join("bases"),
                    holon.join("kept"),
                ];
                if state.holon == state_folder_support::Kind::Real {
                    ground.plant(&paths[1], state.lock, false, "a stale holder record\n");
                    ground.plant(&paths[2], state.bases, true, "");
                    ground.plant(&paths[3], state.kept, true, "");
                }
                let bad: Vec<PathBuf> = state
                    .drawn()
                    .into_iter()
                    .zip(&paths)
                    .filter(|((_, kind), _)| !kind.is_real_or_absent())
                    .map(|(_, path)| path.clone())
                    .collect();
                let own = |path: &Path, entry: &Entry| match entry {
                    Entry::Folder => *path == holon,
                    Entry::File(_) => *path == paths[1],
                    _ => false,
                };
                let before = ground.others(own);
                let result = VaultLock::acquire(&ground.vault);
                proptest::prop_assert_eq!(
                    &ground.others(own),
                    &before,
                    "acquire changed a file it does not own"
                );
                match result {
                    Ok(lock) => {
                        proptest::prop_assert!(bad.is_empty(), "acquire started past {:?}", bad);
                        drop(lock);
                    }
                    Err(err) => {
                        let message = format!("{err:#}");
                        proptest::prop_assert!(
                            !bad.is_empty(),
                            "a real state folder was refused: {}",
                            message
                        );
                        proptest::prop_assert!(
                            message.contains("refusing to start"),
                            "{}",
                            message
                        );
                        state_folder_support::names_a_bad_path(&message, &bad)?;
                        for path in &bad {
                            ground.unplant(path);
                        }
                        VaultLock::acquire(&ground.vault).map_err(|e| {
                            proptest::test_runner::TestCaseError::fail(format!(
                                "the second start after the bad names were removed: {e:#}"
                            ))
                        })?;
                    }
                }
                Ok(())
            },
        );
    }
}
