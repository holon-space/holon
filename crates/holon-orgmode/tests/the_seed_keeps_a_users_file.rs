#![cfg(feature = "di")]

use holon_filesystem::RealFileSystem;
use holon_orgmode::di::OrgModeConfig;
use holon_orgmode::di::seed_default_org_assets;
use proptest::prelude::*;

const JOURNALS: &str = include_str!("../../../assets/default/Journals.org");

proptest! {
    /// A foreign file that is no text keeps its bytes, and the bundled page
    /// is written beside it, or not at all when the file has its name.
    #[test]
    fn a_file_that_cannot_be_read_does_not_stop_the_seed(
        name in prop_oneof![Just("Journals.org"), Just("a.org"), Just("sub/z.org")],
        before in "[a-z #+:]{0,20}",
        after in "[a-z*\n]{0,20}",
    ) {
        let dir = tempfile::tempdir().unwrap();
        let foreign = dir.path().join(name);
        let bytes = [before.as_bytes(), &[0xff], after.as_bytes()].concat();
        std::fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        std::fs::write(&foreign, &bytes).unwrap();
        let mut config = OrgModeConfig::new(dir.path().to_path_buf());
        config.seed_assets = vec![("Journals.org".to_string(), JOURNALS.to_string())];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime
            .block_on(seed_default_org_assets(&RealFileSystem, &config))
            .unwrap();
        prop_assert_eq!(&std::fs::read(&foreign).unwrap(), &bytes);
        if name != "Journals.org" {
            let written = std::fs::read_to_string(dir.path().join("Journals.org")).unwrap();
            prop_assert_eq!(written, JOURNALS);
        }
    }
}

#[tokio::test]
async fn the_seed_keeps_a_users_journals_org_that_declares_another_id() {
    let dir = tempfile::tempdir().unwrap();
    let user = "#+ID: 6f1c2a4e-user-page\n* My journals index\nhand-written notes\n";
    std::fs::write(dir.path().join("Journals.org"), user).unwrap();
    let mut config = OrgModeConfig::new(dir.path().to_path_buf());
    config.seed_assets = vec![(
        "Journals.org".to_string(),
        include_str!("../../../assets/default/Journals.org").to_string(),
    )];
    seed_default_org_assets(&RealFileSystem, &config)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("Journals.org")).unwrap(),
        user,
        "the seed replaced the user's Journals.org with the bundled asset"
    );
}
