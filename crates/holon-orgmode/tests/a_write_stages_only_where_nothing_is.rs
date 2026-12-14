//! Each write of the file sync stages its bytes in a new file beside the
//! target, in a vault that other devices write. Whatever another device puts
//! at that staging name between its naming and its making, the write changes
//! no file but its own and still lands.
//!
//! @pbt kind property
//! @pbt covers staging-name — a link (symbolic or hard), a folder, a FIFO or a
//! file at the staging name of put, put_intent, keep_copy, write_new and
//! write_swapping: no other file changes, the write lands
//! @pbt covers exchange-slot-write — a link (symbolic or hard) left at the
//! exchange slot before write_new and write_swapping: no other file changes,
//! the write lands
//! @pbt gate nextest (holon-orgmode, test binary `main`)

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use holon_api::entity_uri::EntityUri;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::RealFileSystem;
use holon_filesystem::fs_port::swap_temp_path;
use proptest::prelude::*;

use crate::org_vault_double::vault;
use crate::state_folder_support;
use crate::state_folder_support::Entry;
use crate::state_folder_support::Ground;
use crate::state_folder_support::Kind;
use crate::state_folder_support::STAGING_KINDS;

#[derive(Debug, Clone, Copy)]
enum Write {
    Put,
    PutIntent,
    KeepCopy,
    WriteNew,
    WriteSwapping,
}

const WRITES: [Write; 5] = [
    Write::Put,
    Write::PutIntent,
    Write::KeepCopy,
    Write::WriteNew,
    Write::WriteSwapping,
];
const NAMES: [&str; 5] = [
    "put",
    "put_intent",
    "keep_copy",
    "write_new",
    "write_swapping",
];

/// What another device or a crash can leave at the exchange slot of the
/// file before write_new and write_swapping stage anything.
const SLOT_KINDS: [Kind; 5] = [
    Kind::Absent,
    Kind::LinkToFile,
    Kind::HardLinkToFile,
    Kind::LinkInsideTheVault,
    Kind::HardLinkInsideTheVault,
];

type Case = (Write, Kind, Kind, String);

fn drawn(&(write, kind, _, _): &Case) -> Vec<(&'static str, Kind)> {
    vec![(NAMES[write as usize], kind)]
}

fn a_write_lands_and_changes_only_its_own_files(
    (write, kind, at_slot, text): Case,
) -> Result<(), TestCaseError> {
    let mut v = vault();
    let outside = tempfile::tempdir().unwrap();
    let root = v.path.parent().unwrap().to_path_buf();
    let ground = Ground::lay(&root, &outside.path().join("outside"));
    let state = ground.state();
    let row = EntityUri::file("page.org");
    let base = state
        .join("bases")
        .join(BaseSidecars::hash(&row.to_string()));
    let kept = state.join("kept/sub");
    let source = root.join("sub/page.org");
    let new = root.join("new.org");
    let slot = match write {
        Write::WriteNew => swap_temp_path(&new).unwrap(),
        _ => swap_temp_path(&v.path).unwrap(),
    };
    if matches!(write, Write::WriteNew | Write::WriteSwapping) {
        ground.plant(&slot, at_slot, false, "left by a crash\n");
    }
    let target: PathBuf = match write {
        Write::Put => base.clone(),
        Write::PutIntent => base.with_extension("intent"),
        Write::KeepCopy => kept.clone(),
        Write::WriteNew => new.clone(),
        Write::WriteSwapping => v.path.clone(),
    };
    let folders = [
        state.clone(),
        state.join("bases"),
        state.join("kept"),
        kept.clone(),
    ];
    let own = |path: &Path, entry: &Entry| match (write, entry) {
        (_, Entry::Folder) => folders.iter().any(|f| f == path),
        (Write::KeepCopy, _) => path.parent() == Some(kept.as_path()),
        (Write::WriteSwapping, _) => *path == target || *path == slot,
        _ => *path == target,
    };
    let before = ground.others(own);
    let staged = ground.plant_at_staging_names(&root, kind);
    let sidecars = BaseSidecars::new(&root, Arc::new(RealFileSystem));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let landed: std::io::Result<PathBuf> = runtime.block_on(async {
        match write {
            Write::Put => sidecars.put(&row, &text).await.map(|_| target.clone()),
            Write::PutIntent => sidecars
                .put_intent(&row, &text)
                .await
                .map(|()| target.clone()),
            Write::KeepCopy => v
                .controller
                .keep_copy(&source, &[&text], holon_conditions::KeptCopy::HeldText)
                .await
                .map(|copies| copies[0].clone())
                .map_err(std::io::Error::other),
            Write::WriteNew => RealFileSystem
                .write_new(&new, text.as_bytes())
                .await
                .map(|()| target.clone()),
            Write::WriteSwapping => RealFileSystem
                .write_swapping(&v.path, text.as_bytes())
                .await
                .map(|_| target.clone()),
        }
    });
    let planted = staged.planted.lock().unwrap().clone();
    drop(staged);
    let mut expected = before;
    expected.extend(planted.clone());
    prop_assert_eq!(
        &ground.others(own),
        &expected,
        "the {:?} write changed a file it does not own",
        write
    );
    prop_assert_eq!(
        planted.is_empty(),
        kind == Kind::Absent,
        "the {:?} write was staged at no name",
        write
    );
    let landed = landed.map_err(|e| {
        TestCaseError::fail(format!("the {write:?} write failed past {kind:?}: {e:#}"))
    })?;
    prop_assert_eq!(
        std::fs::read_to_string(&landed).unwrap(),
        text,
        "the {:?} write did not land at {}",
        write,
        landed.display()
    );
    Ok(())
}

/// Every write family that stages a file: each as each kind at its staging
/// name, the exchanges past each kind at the slot, then random draws.
#[test]
fn a_write_stages_only_where_nothing_is() {
    let text = || "* text\n".to_string();
    let fixed = STAGING_KINDS
        .into_iter()
        .flat_map(|kind| WRITES.map(|write| (write, kind, Kind::Absent, text())))
        .chain(SLOT_KINDS.into_iter().flat_map(|at_slot| {
            [Write::WriteNew, Write::WriteSwapping]
                .map(|write| (write, Kind::Absent, at_slot, text()))
        }))
        .collect();
    state_folder_support::check_each_of(
        &STAGING_KINDS,
        &NAMES,
        fixed,
        (
            proptest::sample::select(WRITES.to_vec()),
            state_folder_support::any_staging_kind(),
            proptest::sample::select(SLOT_KINDS.to_vec()),
            "[a-z* \n]{1,40}",
        ),
        32,
        drawn,
        a_write_lands_and_changes_only_its_own_files,
    );
}
