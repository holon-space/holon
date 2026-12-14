//! The file sync writes below `<vault>/.holon`, inside a vault that other
//! devices write. Whatever is there, a kept copy and the boot change no file
//! but Holon's own in real folders, and each fails, naming the path, when a
//! name on the way is a link, the wrong type or a FIFO.
//!
//! @pbt kind property
//! @pbt covers state-folder-kept-copy — the kinds of `.holon`, `kept` and a
//! folder below it: the copies land only in real folders, a refusal names the
//! path and changes nothing
//! @pbt covers state-folder-boot — the kinds of `.holon`, `bases` and an open
//! Intent after a first boot: `initialize` refuses naming the path and changes
//! nothing
//! @pbt covers exchange-slot-boot — each staging kind at the exchange slot
//! beside a file whose open Intent the file holds: the boot reads the slot
//! only as a real file of its own, and refuses naming the slot otherwise
//! @pbt gate nextest (holon-orgmode, test binary `main`)

use std::path::Path;
use std::path::PathBuf;

use holon_api::entity_uri::EntityUri;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_filesystem::fs_port::walk_directory;
use proptest::prelude::*;

use crate::org_vault_double::Vault;
use crate::org_vault_double::vault;
use crate::state_folder_support;
use crate::state_folder_support::Entry;
use crate::state_folder_support::FOLDER_KINDS_LINKS_FIRST;
use crate::state_folder_support::Ground;
use crate::state_folder_support::Kind;
use crate::state_folder_support::STAGING_KINDS;
use crate::state_folder_support::any_kind;
use crate::state_folder_support::any_staging_kind;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// The vault of `v` with a folder outside it that a link may point at.
fn ground(v: &Vault, outside: &tempfile::TempDir) -> Ground {
    Ground::lay(
        v.path.parent().expect("the vault file lies in its root"),
        &outside.path().join("outside"),
    )
}

/// The planted names of `paths` whose kind is neither real nor absent.
fn not_real(drawn: &[(&'static str, Kind)], paths: &[PathBuf]) -> Vec<PathBuf> {
    drawn
        .iter()
        .zip(paths)
        .filter(|((_, kind), _)| !kind.is_real_or_absent())
        .map(|(_, path)| path.clone())
        .collect()
}

/// Each of three nested names as each kind once, the others real; `order`
/// gives the name whose cases come first.
fn each_pair<T>(order: [usize; 3], make: impl Fn([Kind; 3]) -> T) -> Vec<T> {
    order
        .into_iter()
        .flat_map(|name| {
            FOLDER_KINDS_LINKS_FIRST.map(|k| {
                let mut kinds = [Kind::Real; 3];
                kinds[name] = k;
                make(kinds)
            })
        })
        .collect()
}

/// How many of three nested names exist: each lies in the one before it.
fn depth(kinds: [Kind; 3]) -> usize {
    kinds
        .iter()
        .take(2)
        .position(|k| *k != Kind::Real)
        .map_or(3, |at| at + 1)
}

fn any_nested() -> impl Strategy<Value = [Kind; 3]> {
    use Kind::Real;
    prop_oneof![
        1 => any_kind().prop_map(|k| [k, Real, Real]),
        1 => any_kind().prop_map(|k| [Real, k, Real]),
        2 => any_kind().prop_map(|k| [Real, Real, k]),
    ]
}

/// The kinds of `.holon`, `kept` and the folder `sub` in it.
#[derive(Debug, Clone, Copy)]
struct Kept([Kind; 3]);

impl Kept {
    const NAMES: [&'static str; 3] = [".holon", "kept", "sub"];

    fn drawn(&self) -> Vec<(&'static str, Kind)> {
        Self::NAMES
            .into_iter()
            .zip(self.0)
            .take(depth(self.0))
            .collect()
    }
}

const TEXTS: [&str; 2] = ["* the user's text\n", "* the user's latest save\n"];

/// `keep_copy` of `sub/page.org` puts each text in a real
/// `.holon/kept/sub` and changes nothing else, or refuses naming the name
/// that is not real and changes nothing.
fn a_kept_copy_lands_only_in_real_folders(state: Kept) -> Result<(), TestCaseError> {
    let mut v = vault();
    let outside = tempfile::tempdir().unwrap();
    let ground = ground(&v, &outside);
    let holon = ground.state();
    let paths = [holon.clone(), holon.join("kept"), holon.join("kept/sub")];
    for (path, (_, kind)) in paths.iter().zip(state.drawn()) {
        ground.plant(path, kind, true, "");
    }
    let bad = not_real(&state.drawn(), &paths);
    let own = |path: &Path, entry: &Entry| match entry {
        Entry::Folder => paths.iter().any(|p| p == path),
        _ => path.parent() == Some(paths[2].as_path()),
    };
    let before = ground.others(own);
    let source = ground.vault.join("sub/page.org");
    let kept = runtime().block_on(v.controller.keep_copy(
        &source,
        &TEXTS,
        holon_conditions::KeptCopy::HeldText,
    ));
    prop_assert_eq!(
        &ground.others(own),
        &before,
        "keep_copy changed a file it does not own"
    );
    match kept {
        Ok(copies) => {
            prop_assert!(bad.is_empty(), "keep_copy wrote past {:?}", bad);
            prop_assert_eq!(copies.len(), TEXTS.len());
            for (copy, text) in copies.iter().zip(TEXTS) {
                prop_assert_eq!(copy.parent(), Some(paths[2].as_path()));
                prop_assert_eq!(std::fs::read_to_string(copy).unwrap(), text);
            }
        }
        Err(err) => {
            let message = format!("{err:#}");
            prop_assert!(
                !bad.is_empty(),
                "a real kept folder was refused: {}",
                message
            );
            state_folder_support::names_a_bad_path(&message, &bad)?;
        }
    }
    Ok(())
}

#[test]
fn a_kept_copy_lands_only_in_real_folders_of_the_state_folder() {
    state_folder_support::check_each(
        &Kept::NAMES,
        each_pair([1, 0, 2], Kept),
        any_nested().prop_map(Kept),
        64,
        Kept::drawn,
        a_kept_copy_lands_only_in_real_folders,
    );
}

/// The kinds of `.holon`, `bases` and the open Intent of the vault file, as
/// another device left them after a first boot.
#[derive(Debug, Clone, Copy)]
struct Boot([Kind; 3]);

impl Boot {
    const NAMES: [&'static str; 3] = [".holon", "bases", "intent"];

    fn drawn(&self) -> Vec<(&'static str, Kind)> {
        Self::NAMES
            .into_iter()
            .zip(self.0)
            .take(depth(self.0))
            .collect()
    }
}

/// The boot over every org file the walk yields, as the file-sync task runs it.
async fn boot(v: &Vault) -> Result<(), String> {
    let root = v.path.parent().unwrap();
    let mut controller = v.restart();
    controller
        .initialize()
        .await
        .map_err(|e| format!("initialize: {e:#}"))?;
    controller.begin_initial_scan();
    let org_files = walk_directory(root)
        .files
        .into_iter()
        .filter(|path| path.extension().is_some_and(|e| e == "org"));
    for path in org_files {
        let _ = controller
            .on_file_changed(&path)
            .await
            .map_err(|e| format!("scan {}: {e:#}", path.display()))?;
    }
    controller
        .finish_initial_scan(30_000)
        .await
        .map_err(|e| format!("finish the scan: {e:#}"))
}

/// After a first boot, `initialize` reads the open Intents and sweeps the
/// bases only in real folders and changes nothing outside `.holon`, or
/// fails naming the name that is not real and changes nothing.
fn the_boot_reads_and_sweeps_only_real_folders(state: Boot) -> Result<(), TestCaseError> {
    let v = vault();
    let outside = tempfile::tempdir().unwrap();
    let ground = ground(&v, &outside);
    let rt = runtime();
    rt.block_on(boot(&v)).map_err(TestCaseError::fail)?;
    let rows: Vec<EntityUri> = v.rows.lock().unwrap().keys().cloned().collect();
    prop_assert_eq!(
        rows.len(),
        1,
        "the first boot records one file row: {:?}",
        rows
    );
    let holon = ground.state();
    if std::fs::symlink_metadata(&holon).is_ok() {
        std::fs::remove_dir_all(&holon).unwrap();
    }
    let bases = holon.join("bases");
    let intent = bases
        .join(BaseSidecars::hash(&rows[0].to_string()))
        .with_extension("intent");
    let paths = [holon.clone(), bases, intent];
    let disk = std::fs::read_to_string(&v.path).unwrap();
    for (i, (path, (_, kind))) in paths.iter().zip(state.drawn()).enumerate() {
        ground.plant(path, kind, i < 2, &disk);
    }
    let bad = not_real(&state.drawn(), &paths);
    let own = |path: &Path, _: &Entry| path.starts_with(&holon) && !bad.iter().any(|b| b == path);
    let before = ground.others(own);
    let started = rt.block_on(async { v.restart().initialize().await });
    prop_assert_eq!(
        &ground.others(own),
        &before,
        "the boot changed a file it does not own"
    );
    match started {
        Ok(()) => prop_assert!(bad.is_empty(), "the file sync started past {:?}", bad),
        Err(err) => {
            let message = format!("{err:#}");
            prop_assert!(
                !bad.is_empty(),
                "a real state folder stopped the boot: {}",
                message
            );
            state_folder_support::names_a_bad_path(&message, &bad)?;
        }
    }
    Ok(())
}

#[test]
fn the_boot_reads_and_sweeps_only_real_folders_of_the_state_folder() {
    state_folder_support::check_each(
        &Boot::NAMES,
        each_pair([1, 2, 0], Boot),
        any_nested().prop_map(Boot),
        64,
        Boot::drawn,
        the_boot_reads_and_sweeps_only_real_folders,
    );
}

/// After a crash in an exchange, the file holds its open Intent and the
/// exchange slot beside it is `kind`. The boot reads the slot only when it is
/// a real file of its own, and changes nothing but its own files; anything
/// else at the slot stops the boot, naming the slot, and changes nothing.
fn the_boot_reads_the_exchange_slot_only_as_its_own_file(kind: Kind) -> Result<(), TestCaseError> {
    let v = vault();
    let outside = tempfile::tempdir().unwrap();
    let ground = ground(&v, &outside);
    let rt = runtime();
    rt.block_on(boot(&v)).map_err(TestCaseError::fail)?;
    let rows: Vec<EntityUri> = v.rows.lock().unwrap().keys().cloned().collect();
    prop_assert_eq!(rows.len(), 1, "the first boot records one file row");
    let intent = std::fs::read_to_string(&v.path).unwrap() + "* the write a crash cut\n";
    std::fs::write(&v.path, &intent).unwrap();
    std::fs::write(
        ground
            .state()
            .join("bases")
            .join(BaseSidecars::hash(&rows[0].to_string()))
            .with_extension("intent"),
        &intent,
    )
    .unwrap();
    let slot = holon_filesystem::fs_port::swap_temp_path(&v.path).unwrap();
    ground.plant(&slot, kind, false, "* the save the exchange swapped out\n");
    let holon = ground.state();
    let own = |path: &Path, _: &Entry| {
        path.starts_with(&holon) || (kind == Kind::Real && (*path == v.path || *path == slot))
    };
    let before = ground.others(own);
    let started = rt.block_on(async { v.restart().initialize().await });
    prop_assert_eq!(
        &ground.others(own),
        &before,
        "the boot changed a file it does not own"
    );
    match started {
        Ok(()) => prop_assert!(
            kind.is_real_or_absent(),
            "the boot read past a {:?} at the exchange slot",
            kind
        ),
        Err(err) => {
            let message = format!("{err:#}");
            prop_assert!(
                !kind.is_real_or_absent(),
                "a {:?} exchange slot stopped the boot: {}",
                kind,
                message
            );
            state_folder_support::names_a_bad_path(&message, &[slot])?;
        }
    }
    Ok(())
}

#[test]
fn the_boot_reads_the_exchange_slot_only_as_a_real_file() {
    state_folder_support::check_each_of(
        &STAGING_KINDS,
        &["slot"],
        STAGING_KINDS.to_vec(),
        any_staging_kind(),
        16,
        |&kind| vec![("slot", kind)],
        the_boot_reads_the_exchange_slot_only_as_its_own_file,
    );
}
