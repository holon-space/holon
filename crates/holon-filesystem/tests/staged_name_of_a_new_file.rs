//! A new file is staged at a fixed temp name beside it before the step that
//! never replaces a file. A link that another device planted at that temp
//! name must not be written through.
//!
//! @pbt kind property
//! @pbt gate nextest (holon-filesystem)
#![cfg(unix)]

use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::RealFileSystem;
use holon_filesystem::fs_port::swap_temp_path;
use proptest::prelude::*;

fn a_new_file_never_goes_through_a_link_at_its_temp_name(
    name: String,
    text: String,
) -> Result<(), TestCaseError> {
    let temp = tempfile::tempdir().unwrap();
    let vault = temp.path().join("vault");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let theirs = outside.join("notes.txt");
    std::fs::write(&theirs, "outside the vault\n").unwrap();
    let path = vault.join(&name);
    std::os::unix::fs::symlink(&theirs, swap_temp_path(&path).unwrap()).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let _ = rt.block_on(RealFileSystem.write_new(&path, text.as_bytes()));
    prop_assert_eq!(
        std::fs::read_to_string(&theirs).unwrap(),
        "outside the vault\n",
        "creating {} wrote through the link at its temp name",
        name
    );
    Ok(())
}

#[test]
fn a_new_file_is_never_staged_through_a_link() {
    a_new_file_never_goes_through_a_link_at_its_temp_name("page.org".into(), "* new\n".into())
        .unwrap_or_else(|e| panic!("page.org: {e}"));
    proptest::proptest!(
        ProptestConfig { cases: 16, failure_persistence: None, ..ProptestConfig::default() },
        |(name in "[a-z]{1,12}\\.org", text in "[a-z* \n]{1,40}")| {
            a_new_file_never_goes_through_a_link_at_its_temp_name(name, text)?;
        }
    );
}
