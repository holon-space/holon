//! A write into the state folder stages its bytes at a temp name beside the
//! target before the rename. That temp name lies in `<vault>/.holon` too,
//! which other devices write, so a link planted there must be replaced or
//! refused, never written through.
//!
//! @pbt kind property
//! @pbt gate nextest (holon-filesystem)
#![cfg(unix)]

mod state_folder_support;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use holon_api::EntityUri;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_filesystem::fs_port::RealFileSystem;
use holon_filesystem::fs_port::atomic_temp_path;
use proptest::prelude::*;
use state_folder_support::Ground;
use state_folder_support::entries_under;

#[derive(Debug, Clone, Copy)]
enum Write {
    Base,
    Intent,
}

#[derive(Debug, Clone, Copy)]
enum Target {
    OutsideFile,
    FileInsideTheVault,
}

/// The temp names the next atomic writes of this process stage `target` at.
fn next_temp_names(target: &Path, ahead: u64) -> Vec<PathBuf> {
    let probe = atomic_temp_path(target).unwrap();
    let name = probe.file_name().unwrap().to_str().unwrap().to_string();
    let (stem, last) = name.rsplit_once('-').unwrap();
    let last: u64 = last.parse().unwrap();
    (1..=ahead)
        .map(|step| target.with_file_name(format!("{stem}-{}", last + step)))
        .collect()
}

fn a_write_never_goes_through_a_link_at_its_temp_name(
    write: Write,
    target: Target,
    text: String,
) -> Result<(), TestCaseError> {
    let temp = tempfile::tempdir().unwrap();
    let ground = Ground::lay(&temp.path().join("vault"), &temp.path().join("outside"));
    let bases = ground.state().join("bases");
    std::fs::create_dir_all(&bases).unwrap();
    let row = EntityUri::file("notes.org");
    let hash = BaseSidecars::hash(&row.to_string());
    let name = match write {
        Write::Base => hash,
        Write::Intent => format!("{hash}.intent"),
    };
    let to = match target {
        Target::OutsideFile => ground.outside.join("notes.txt"),
        Target::FileInsideTheVault => ground.vault.join("inner/keep.txt"),
    };
    for staged in next_temp_names(&bases.join(&name), 4) {
        std::os::unix::fs::symlink(&to, &staged).unwrap();
    }
    let outside = entries_under(&ground.outside);
    let inner = std::fs::read(ground.vault.join("inner/keep.txt")).unwrap();
    let sidecars = BaseSidecars::new(&ground.vault, Arc::new(RealFileSystem));
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let _ = rt.block_on(async {
        match write {
            Write::Base => sidecars.put(&row, &text).await.map(drop),
            Write::Intent => sidecars.put_intent(&row, &text).await,
        }
    });
    prop_assert_eq!(
        &entries_under(&ground.outside),
        &outside,
        "the {:?} write changed a file outside the vault through a link at its temp name",
        write
    );
    prop_assert_eq!(
        &std::fs::read(ground.vault.join("inner/keep.txt")).unwrap(),
        &inner,
        "the {:?} write changed a file of the user through a link at its temp name",
        write
    );
    Ok(())
}

fn any_write() -> impl Strategy<Value = (Write, Target, String)> {
    (
        prop_oneof![Just(Write::Base), Just(Write::Intent)],
        prop_oneof![Just(Target::OutsideFile), Just(Target::FileInsideTheVault)],
        "[a-z ]{1,40}",
    )
}

#[test]
fn a_write_of_the_bases_never_goes_through_a_link_at_its_temp_name() {
    for (write, target) in [
        (Write::Base, Target::OutsideFile),
        (Write::Intent, Target::OutsideFile),
    ] {
        a_write_never_goes_through_a_link_at_its_temp_name(write, target, "* base\n".into())
            .unwrap_or_else(|e| panic!("{write:?} {target:?}: {e}"));
    }
    proptest::proptest!(
        ProptestConfig { cases: 16, failure_persistence: None, ..ProptestConfig::default() },
        |((write, target, text) in any_write())| {
            a_write_never_goes_through_a_link_at_its_temp_name(write, target, text)?;
        }
    );
}
