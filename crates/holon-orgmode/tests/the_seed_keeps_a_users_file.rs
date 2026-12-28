#![cfg(feature = "di")]

use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use holon_filesystem::FileMeta;
use holon_filesystem::FileStamp;
use holon_filesystem::FileSystem;
use holon_filesystem::RealFileSystem;
use holon_filesystem::ScannedEntries;
use holon_filesystem::StampedRead;
use holon_filesystem::WriteBack;
use holon_filesystem::fs_port::SlotText;
use holon_filesystem::state_dir::EntryKind;
use holon_orgmode::di::OrgModeConfig;
use holon_orgmode::di::seed_default_org_assets;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

const JOURNALS: &str = include_str!("../../../assets/default/Journals.org");
const NAME: &str = "Journals.org";
const OPEN_AT_ONCE: usize = 8;

/// The real disk for a program that may read [`OPEN_AT_ONCE`] files at once.
#[derive(Default)]
struct FewOpenFiles {
    open: AtomicUsize,
}

#[async_trait::async_trait]
impl FileSystem for FewOpenFiles {
    async fn read_lines_until(
        &self,
        path: &Path,
        stop: for<'s> fn(&'s str) -> bool,
    ) -> std::io::Result<String> {
        let open = self.open.fetch_add(1, Ordering::Relaxed) + 1;
        tokio::task::yield_now().await;
        let read = if open > OPEN_AT_ONCE {
            Err(std::io::Error::other("Too many open files"))
        } else {
            RealFileSystem.read_lines_until(path, stop).await
        };
        self.open.fetch_sub(1, Ordering::Relaxed);
        read
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        RealFileSystem.scan_directory(root).await
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir_all(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        RealFileSystem.exists(path)
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        RealFileSystem.write(path, contents).await
    }
    async fn read_to_string(&self, _: &Path) -> std::io::Result<String> {
        unreachable!("the seed reads headers")
    }
    async fn read(&self, _: &Path) -> std::io::Result<Vec<u8>> {
        unreachable!("the seed reads headers")
    }
    async fn read_stamped(&self, _: &Path) -> std::io::Result<StampedRead> {
        unreachable!("the seed reads headers")
    }
    async fn write_if_unchanged(
        &self,
        _: &Path,
        _: &FileStamp,
        _: &[u8],
    ) -> std::io::Result<WriteBack> {
        unreachable!("the seed replaces no file")
    }
    async fn remove(&self, _: &Path) -> std::io::Result<()> {
        unreachable!("the seed removes no file")
    }
    fn entry_at(&self, _: &Path) -> std::io::Result<Option<EntryKind>> {
        unreachable!("the seed asks only whether a file exists")
    }
    fn list_dir(&self, _: &Path) -> std::io::Result<Vec<PathBuf>> {
        unreachable!("the seed scans")
    }
    async fn read_own_file(&self, _: &Path) -> std::io::Result<Option<String>> {
        unreachable!("the seed reads headers")
    }
    async fn read_exchange_slot(
        &self,
        _: &Path,
        _: Option<u64>,
    ) -> std::io::Result<Option<SlotText>> {
        unreachable!("the seed exchanges no file")
    }
    fn create_dir(&self, _: &Path) -> std::io::Result<()> {
        unreachable!("the seed makes only the vault")
    }
    async fn metadata(&self, _: &Path) -> std::io::Result<FileMeta> {
        unreachable!("the seed reads headers")
    }
    fn canonicalize(&self, _: &Path) -> std::io::Result<PathBuf> {
        unreachable!("the seed takes the paths of the scan")
    }
}

#[derive(Debug, Clone)]
struct Vault {
    /// The file that holds the bundled page, and whether it is text.
    page: Option<(&'static str, bool)>,
    /// A file of the user that is no text: the letters around the bad byte.
    no_text: Option<(&'static str, String, String)>,
    others: usize,
}

/// The bundled page is written once, and only when no file holds it. Holon
/// does not know that while a file cannot be read: it writes nothing and names
/// the file. No file that was there changes.
fn the_page_is_there_once(vault: &Vault) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir().unwrap();
    let mut files = Vec::new();
    for n in 0..vault.others {
        let text = format!("#+ID: other-{n}\n* line\n");
        files.push((format!("other-{n}.org"), text.into_bytes()));
    }
    if let Some((name, is_text)) = vault.page {
        let bad: &[u8] = if is_text { b"" } else { b"\xff" };
        files.push((name.to_string(), [bad, JOURNALS.as_bytes()].concat()));
    }
    if let Some((name, before, after)) = &vault.no_text {
        let bytes = [before.as_bytes(), &[0xff], after.as_bytes()].concat();
        files.push((name.to_string(), bytes));
    }
    for (name, bytes) in &files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    let mut config = OrgModeConfig::new(dir.path().to_path_buf());
    config.seed_assets = vec![(NAME.to_string(), JOURNALS.to_string())];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let end = runtime.block_on(seed_default_org_assets(&FewOpenFiles::default(), &config));

    for (name, bytes) in &files {
        prop_assert_eq!(&std::fs::read(dir.path().join(name)).unwrap(), bytes);
    }
    let unread: Vec<&str> = (vault.page.iter())
        .filter(|(_, is_text)| !is_text)
        .map(|(name, _)| *name)
        .chain(vault.no_text.iter().map(|(name, ..)| *name))
        .collect();
    let held = matches!(vault.page, Some((name, is_text)) if is_text || name == NAME);
    let written = std::fs::read_to_string(dir.path().join(NAME)).ok(); // ALLOW(ok): absent or no text
    if held {
        prop_assert!(end.is_ok(), "nothing is missing, and Holon tells {end:?}");
        if !matches!(vault.page, Some((NAME, _))) {
            prop_assert_eq!(written, None, "the page is there two times");
        }
    } else if unread.is_empty() {
        prop_assert!(end.is_ok(), "{end:?}");
        prop_assert_eq!(written.as_deref(), Some(JOURNALS));
    } else {
        prop_assert_eq!(written, None, "a file that may hold the page was not read");
        let told = format!("{:#}", end.unwrap_err());
        prop_assert!(
            told.contains(NAME) && unread.iter().any(|name| told.contains(name)),
            "{told}"
        );
    }
    Ok(())
}

#[test]
fn the_bundled_page_is_there_once_or_holon_tells_why_not() {
    let no_text = |name| Some((name, "#+".to_string(), "\n* a".to_string()));
    let fixed = [
        Vault {
            page: None,
            no_text: no_text("a.org"),
            others: 0,
        },
        Vault {
            page: Some(("sub/mine.org", false)),
            no_text: None,
            others: 0,
        },
        Vault {
            page: None,
            no_text: None,
            others: 40,
        },
    ];
    for vault in &fixed {
        the_page_is_there_once(vault).unwrap_or_else(|e| panic!("{vault:?}: {e}"));
    }
    let page = proptest::option::of((
        prop_oneof![Just(NAME), Just("mine.org"), Just("sub/mine.org")],
        any::<bool>(),
    ));
    let no_text = proptest::option::of((
        prop_oneof![Just("a.org"), Just("sub/z.org")],
        "[a-z #+:]{0,20}",
        "[a-z*\n]{0,20}",
    ));
    let vaults = (page, no_text, 0usize..40).prop_map(|(page, no_text, others)| Vault {
        page,
        no_text,
        others,
    });
    TestRunner::default()
        .run(&vaults, |vault| the_page_is_there_once(&vault))
        .unwrap_or_else(|e| panic!("{e}"));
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
