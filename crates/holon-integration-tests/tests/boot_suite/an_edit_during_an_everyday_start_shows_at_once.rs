//! A second start of a vault with Loro shows an edit while the files still
//! wait for their first look, and no edit of the user or of another program is
//! lost by that. A store that does not belong to the database shows its rows
//! only after the looks, because the first pass deletes each row that the
//! store lacks. A limit: when an older store comes back with its version, a
//! newer row that no record names goes at once, not after the looks.
//!
//! @pbt kind property
//! @pbt covers edit-during-everyday-start — an edit reaches the block feed
//! while the listing of the vault is held, and stays through a crash and
//! through a change of the same file by another program
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone holds no
//! listing, so its first looks are over before its first edit
//!
//! The kinds of a store that is not the one of the database run each once:
//! they are a finite list.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use holon_api::EntityUri;
use holon_api::live_data::BlockFeed;
use holon_conditions::FileSyncKind;
use holon_filesystem::FileSystem;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_loro::loro_sync_controller::LoroProjection;
use holon_loro::loro_sync_controller::SIDECAR_FILENAME;
use holon_turso::turso::ConnectOpts;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use tokio::runtime::Runtime;

use super::kept_copies::copies;
use super::kept_copies::file_sync_notices;

const FILE: &str = "Everyday.org";
const LINE: &str = "everyday-line";
const OTHER: &str = "everyday-other";
const LATE: &str = "everyday-late";
/// From the edit to the feed, in the test profile.
const SHOWN_WITHIN: Duration = Duration::from_secs(2);
/// A loop that does not wait starts at once.
const GATE_WATCHED: Duration = Duration::from_secs(3);
/// Only a loop that never starts is red, not a loaded machine.
const LOOP_STARTS_WITHIN: Duration = Duration::from_secs(30);

fn page(line: &str, other: &str) -> String {
    format!(
        "#+ID: everyday-page\n* {line}\n:PROPERTIES:\n:ID: {LINE}\n:END:\n* \
         {other}\n:PROPERTIES:\n:ID: {OTHER}\n:END:\n"
    )
}

fn runtime() -> Arc<Runtime> {
    let mut rt = tokio::runtime::Builder::new_multi_thread();
    Arc::new(rt.enable_all().build().expect("runtime"))
}

async fn first_session(rt: &Arc<Runtime>) -> TestEnvironment {
    let app = TestEnvironmentBuilder::new()
        .with_org_file(FILE, page("Line", "Other"))
        .build(rt.clone())
        .await
        .expect("first start");
    app.settle().await;
    app
}

/// Starts while no file can get its first look.
async fn start_with_looks_held(app: &TestEnvironment) {
    app.org_fs.hold_scans();
    app.start_app(false).await.expect("start");
    app.org_fs.scan_parked().await;
}

async fn shows(app: &TestEnvironment, id: &str, text: &str) -> bool {
    let feed = app.injector().expect("a session").resolve::<BlockFeed>();
    let key = format!("block:{id}");
    let end = tokio::time::Instant::now() + SHOWN_WITHIN;
    loop {
        let shown = feed.0.read().get(&key).map(|b| b.content.to_string());
        if shown.as_deref() == Some(text) {
            return true;
        }
        if tokio::time::Instant::now() > end {
            eprintln!("the feed has {shown:?} for {key}, not {text:?}");
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn writes_of_the_page(app: &TestEnvironment) -> usize {
    let path = app.org_file_path(FILE);
    let targets = app.org_fs.write_targets();
    targets.iter().filter(|target| **target == path).count()
}

async fn file(app: &TestEnvironment) -> String {
    let path = app.org_file_path(FILE);
    let text = app.org_fs.read_to_string(&path).await;
    text.unwrap_or_else(|e| panic!("read {FILE}: {e}"))
}

#[derive(Clone, Copy, Debug)]
enum Outside {
    Nothing,
    OtherLine,
    SameLine,
}

#[derive(Clone, Copy, Debug)]
enum End {
    Looks,
    /// The process dies after the edit was on the screen.
    CrashWhenShown,
    /// The process dies as soon as the command of the edit answered.
    CrashAtOnce,
}

/// `word` is the edit in Holon, `theirs` the one of the other program.
fn check(word: &str, theirs: &str, outside: Outside, end: End) {
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = first_session(&rt).await;
        app.stop_app().await.expect("first stop");
        let there = match outside {
            Outside::Nothing => file(&app).await,
            Outside::OtherLine => page("Line", &format!("Other {theirs}")),
            Outside::SameLine => page(&format!("Line {theirs}"), "Other"),
        };
        if !matches!(outside, Outside::Nothing) {
            app.write_org_file(FILE, &there)
                .await
                .expect("edit the file");
        }
        let written = writes_of_the_page(&app);

        start_with_looks_held(&app).await;
        let edited = format!("{word} Line");
        app.update_block_content(LINE, &edited).await.expect("edit");
        if !matches!(end, End::CrashAtOnce) {
            let shown = shows(&app, LINE, &edited).await;
            assert!(shown, "the edit {edited:?} waits for the first looks");
        }
        assert_eq!(writes_of_the_page(&app), written, "written before its look");
        assert_eq!(file(&app).await, there, "changed before its look");
        if !matches!(end, End::Looks) {
            app.kill_app().await.expect("crash");
        }
        app.org_fs.release_scans();
        if !matches!(end, End::Looks) {
            app.start_app(true).await.expect("start after the crash");
        }
        app.settle().await;

        let (line, other) = match outside {
            Outside::Nothing => (edited, "Other".to_string()),
            Outside::OtherLine => (edited, format!("Other {theirs}")),
            Outside::SameLine => (format!("{word} Line {theirs}"), "Other".to_string()),
        };
        let text = file(&app).await;
        assert!(
            text.contains(&format!("* {line}\n")),
            "no {line:?} in {text}"
        );
        assert!(
            text.contains(&format!("* {other}\n")),
            "no {other:?} in {text}"
        );
        assert!(shows(&app, LINE, &line).await, "no {line:?} on the screen");
        assert!(
            shows(&app, OTHER, &other).await,
            "no {other:?} on the screen"
        );
        app.stop_app().await.expect("last stop");
    });
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2, max_shrink_iters: 0, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn an_edit_shows_while_the_first_looks_wait(word in "[a-z]{3,8}") {
        check(&word, "", Outside::Nothing, End::Looks);
    }

    #[test]
    fn an_edit_that_was_shown_stays_after_a_crash(word in "[a-z]{3,8}") {
        check(&word, "", Outside::Nothing, End::CrashWhenShown);
    }

    #[test]
    fn an_edit_that_was_taken_stays_after_a_crash(word in "[a-z]{3,8}") {
        check(&word, "", Outside::Nothing, End::CrashAtOnce);
    }

    #[test]
    fn an_edit_and_a_change_of_another_line_outside_both_stay(
        word in "[a-m]{3,8}", theirs in "[n-z]{3,8}",
    ) {
        check(&word, &theirs, Outside::OtherLine, End::Looks);
    }

    #[test]
    fn an_edit_and_a_change_of_the_same_line_outside_both_stay(
        word in "[a-m]{3,8}", theirs in "[n-z]{3,8}",
    ) {
        check(&word, &theirs, Outside::SameLine, End::Looks);
    }

    #[test]
    fn an_edit_a_crash_and_a_change_outside_both_stay(
        word in "[a-m]{3,8}", theirs in "[n-z]{3,8}",
    ) {
        check(&word, &theirs, Outside::SameLine, End::CrashWhenShown);
    }
}

/// What happened to the file since the last sync, always with the same text.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Since {
    Nothing,
    /// A copy with the date of the file took its place, as from a backup. Holon
    /// cannot tell it from a save, and one copy too many is no harm.
    Replaced,
    /// A person saved it. The lost end of a record can have known a newer text.
    Saved,
}

/// `synced_by_holon`: Holon wrote the text of the last sync, else it read it.
fn check_copies(word: &str, synced_by_holon: bool, since: Since) {
    use std::os::unix::fs::MetadataExt;
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = first_session(&rt).await;
        if synced_by_holon {
            app.update_block_content(OTHER, "Other by Holon")
                .await
                .expect("first edit");
            app.settle().await;
        }
        app.stop_app().await.expect("first stop");
        let path = app.org_file_path(FILE);
        let there = file(&app).await;
        assert_eq!(there.contains("Other by Holon"), synced_by_holon);
        let was = std::fs::metadata(&path).expect("the file");
        if since != Since::Nothing {
            let beside = path.with_extension("beside");
            std::fs::write(&beside, &there).expect("write the copy");
            if since == Since::Replaced {
                let copy = std::fs::File::options().write(true).open(&beside);
                let date = was.modified().expect("the date");
                copy.expect("open")
                    .set_modified(date)
                    .expect("set the date");
            }
            std::fs::rename(&beside, &path).expect("replace the file");
        }
        let now = std::fs::metadata(&path).expect("the file");
        assert_eq!(now.ino() == was.ino(), since == Since::Nothing);
        let date = |of: &std::fs::Metadata| of.modified().expect("the date");
        assert_eq!(date(&now) == date(&was), since != Since::Saved);

        start_with_looks_held(&app).await;
        let edited = format!("{word} Line");
        app.update_block_content(LINE, &edited).await.expect("edit");
        assert!(shows(&app, LINE, &edited).await, "the edit waits");
        assert_eq!(file(&app).await, there, "changed before its look");
        app.org_fs.release_scans();
        app.settle().await;

        let text = file(&app).await;
        assert!(text.contains(&format!("* {edited}\n")), "no edit in {text}");
        let kept: Vec<_> = copies(&app)
            .into_iter()
            .map(|c| (c.name, c.text, c.told))
            .collect();
        let notices = file_sync_notices(&app);
        for notice in &notices {
            println!("COPIES {since:?}: {}", notice.detail.headline);
        }
        println!(
            "COPIES {since:?}, by Holon {synced_by_holon}: {} copies, {} notices",
            kept.len(),
            notices.len()
        );
        let wanted = usize::from(since != Since::Nothing);
        assert_eq!(kept.len(), wanted, "{since:?}: {kept:#?}");
        assert_eq!(notices.len(), wanted, "{since:?}: {notices:#?}");
        for (_, old, told) in &kept {
            assert_eq!((old, *told), (&there, true), "{since:?}");
        }
        app.stop_app().await.expect("last stop");
    });
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2, max_shrink_iters: 0, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn an_edit_before_the_first_looks_leaves_no_copy(word in "[a-z]{3,8}") {
        check_copies(&word, false, Since::Nothing);
        check_copies(&word, true, Since::Nothing);
    }

    #[test]
    fn an_edit_before_the_first_looks_at_a_restored_file_leaves_one_copy(word in "[a-z]{3,8}") {
        check_copies(&word, false, Since::Replaced);
        check_copies(&word, true, Since::Replaced);
    }

    #[test]
    fn an_edit_before_the_first_look_at_a_saved_file_leaves_one_copy(word in "[a-z]{3,8}") {
        check_copies(&word, false, Since::Saved);
        check_copies(&word, true, Since::Saved);
    }
}

async fn store_folder(app: &TestEnvironment) -> PathBuf {
    let store = app.loro_doc_store().expect("a session with Loro");
    store.read().await.storage_dir().to_path_buf()
}

/// The files of the global document: its snapshot and its log.
fn document(folder: &Path) -> Vec<(String, Vec<u8>)> {
    let mut parts = Vec::new();
    for entry in std::fs::read_dir(folder).expect("list the store") {
        let path = entry.expect("an entry").path();
        let name = path.file_name().expect("a name").to_string_lossy();
        if name.starts_with(holon_loro::GLOBAL_SNAPSHOT_NAME) && name != SIDECAR_FILENAME {
            parts.push((name.to_string(), std::fs::read(&path).expect("read")));
        }
    }
    assert!(!parts.is_empty(), "no document in {}", folder.display());
    parts
}

fn put_document(folder: &Path, parts: Vec<(String, Vec<u8>)>) {
    for (name, _) in document(folder) {
        std::fs::remove_file(folder.join(name)).expect("remove the document");
    }
    for (name, bytes) in parts {
        std::fs::write(folder.join(name), bytes).expect("put the document");
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Store {
    /// Without the last block, as after a restore of the document.
    Older,
    /// The same, with the version that the database had then.
    OlderWithItsVersion,
    /// The one of another device, as after a pairing.
    Joined,
    /// Nothing says how far the database followed it.
    WithoutVersion,
    /// The database is made again.
    WithNewDatabase,
    /// The first start on a database from before the versions.
    BesideRecordsWithoutVersion,
    BesideADamagedRecord,
}

async fn has_row(app: &TestEnvironment, id: &str) -> bool {
    let sql = format!("SELECT id FROM block_raw WHERE id = 'block:{id}'");
    !app.query_sql(&sql).await.expect("read the row").is_empty()
}

async fn rows(app: &TestEnvironment) -> BTreeSet<String> {
    let rows = app.query_sql("SELECT id FROM block_raw").await;
    let rows = rows.expect("read the rows");
    let ids = rows.iter().map(|row| row["id"].as_string().expect("an id"));
    ids.map(|id| id.to_string()).collect()
}

const FORGET_THE_VERSION: &str =
    "UPDATE file_sync SET record = json_set(record, '$.row.Record.store', NULL)";

/// In a closed session.
fn change_database(app: &TestEnvironment, statements: &[String]) {
    let db = TursoBackend::open_database(app.temp_path().join("test.db")).expect("open");
    let connection = db.connect(ConnectOpts::new()).expect("connect");
    for sql in statements {
        let changed = connection.execute(sql);
        changed.unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert!(connection.changes() > 0, "{sql}");
    }
}

fn check_waits(store: Store) {
    let rt = runtime();
    rt.clone().block_on(async {
        let mut joined = None;
        if store == Store::Joined {
            let mut other = first_session(&rt).await;
            let folder = store_folder(&other).await;
            other.stop_app().await.expect("stop the other device");
            joined = Some(document(&folder));
        }
        let mut app = first_session(&rt).await;
        let folder = store_folder(&app).await;
        app.stop_app().await.expect("first stop");
        let older = document(&folder);
        let older_version = std::fs::read(folder.join(SIDECAR_FILENAME)).expect("the version");
        app.start_app(true).await.expect("second start");
        app.create_block(&format!("block:{LATE}"), "block:everyday-page", "Late")
            .await
            .expect("make the late block");
        app.settle().await;
        assert!(has_row(&app, LATE).await, "{store:?}: no row to lose");
        app.stop_app().await.expect("second stop");
        match store {
            Store::Older => put_document(&folder, older),
            Store::OlderWithItsVersion => {
                put_document(&folder, older);
                std::fs::write(folder.join(SIDECAR_FILENAME), older_version)
                    .expect("put the version")
            }
            Store::Joined => put_document(&folder, joined.expect("made above")),
            Store::WithoutVersion => {
                std::fs::remove_file(folder.join(SIDECAR_FILENAME)).expect("forget the version")
            }
            Store::WithNewDatabase => {
                for name in ["test.db", "test.db-wal"] {
                    let part = app.temp_path().join(name);
                    if part.exists() {
                        std::fs::remove_file(part).expect("remove the database");
                    }
                }
            }
            Store::BesideRecordsWithoutVersion => {
                change_database(&app, &[FORGET_THE_VERSION.to_string()])
            }
            Store::BesideADamagedRecord => change_database(
                &app,
                &[format!(
                    "UPDATE file_sync SET record = '{{' WHERE id = '{}'",
                    EntityUri::file(FILE)
                )],
            ),
        }

        start_with_looks_held(&app).await;
        tokio::time::sleep(GATE_WATCHED).await;
        let handle = app.loro_sync_handle().expect("a session with Loro").clone();
        assert!(
            !handle.run_loop_started(),
            "{store:?}: the store went to the database before the first looks"
        );
        if store != Store::WithNewDatabase {
            assert!(has_row(&app, LATE).await, "{store:?}: the row was deleted");
        }
        app.org_fs.release_scans();
        // The seed of the default layout runs between the looks and the loop,
        // and a settle does not wait for it.
        let end = tokio::time::Instant::now() + LOOP_STARTS_WITHIN;
        while !handle.run_loop_started() && tokio::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        app.settle().await;
        assert!(
            handle.run_loop_started(),
            "{store:?}: the store never went on"
        );
        assert!(
            has_row(&app, LATE).await,
            "{store:?}: the late block is gone"
        );
        let text = file(&app).await;
        assert!(
            text.contains("* Late\n"),
            "{store:?}: no late block in {text}"
        );
        drop(handle);
        app.stop_app().await.expect("last stop");
    });
}

#[test]
fn an_older_store_waits_for_the_first_looks() {
    check_waits(Store::Older);
}

#[test]
fn an_older_store_with_its_version_waits_for_the_first_looks() {
    check_waits(Store::OlderWithItsVersion);
}

#[test]
fn a_joined_store_waits_for_the_first_looks() {
    check_waits(Store::Joined);
}

#[test]
fn a_store_without_a_version_waits_for_the_first_looks() {
    check_waits(Store::WithoutVersion);
}

#[test]
fn a_store_with_a_new_database_waits_for_the_first_looks() {
    check_waits(Store::WithNewDatabase);
}

#[test]
fn a_store_beside_records_without_a_version_waits_for_the_first_looks() {
    check_waits(Store::BesideRecordsWithoutVersion);
}

#[test]
fn a_store_beside_a_damaged_record_waits_for_the_first_looks() {
    check_waits(Store::BesideADamagedRecord);
}

/// A large vault always has a refused file.
#[test]
fn a_file_without_a_version_and_one_without_a_record_hold_no_edit_back() {
    let rt = runtime();
    rt.clone().block_on(async {
        let other =
            |name: &str| format!("#+ID: {name}-page\n* {name}\n:PROPERTIES:\n:ID: {name}\n:END:\n");
        let mut app = TestEnvironmentBuilder::new()
            .with_org_file(FILE, page("Line", "Other"))
            .with_org_file("Versionless.org", other("versionless"))
            .with_org_file("Recordless.org", other("recordless"))
            .build(rt.clone())
            .await
            .expect("first start");
        app.settle().await;
        app.stop_app().await.expect("first stop");
        let versionless = EntityUri::file("Versionless.org");
        let recordless = EntityUri::file("Recordless.org");
        change_database(
            &app,
            &[
                format!("{FORGET_THE_VERSION} WHERE id = '{versionless}'"),
                format!("DELETE FROM file_sync WHERE id = '{recordless}'"),
            ],
        );

        start_with_looks_held(&app).await;
        app.update_block_content(LINE, "Edited")
            .await
            .expect("edit");
        assert!(shows(&app, LINE, "Edited").await, "the edit waits");
        app.org_fs.release_scans();
        app.settle().await;
        assert!(file(&app).await.contains("* Edited\n"), "the edit is lost");
        for name in ["versionless", "recordless"] {
            assert!(shows(&app, name, name).await, "{name} is gone");
        }
        app.stop_app().await.expect("last stop");
    });
}

/// The files of the database of a closed session.
fn database(app: &TestEnvironment) -> Vec<(PathBuf, Vec<u8>)> {
    ["test.db", "test.db-wal"]
        .map(|name| app.temp_path().join(name))
        .into_iter()
        .filter(|part| part.exists())
        .map(|part| {
            (
                part.clone(),
                std::fs::read(part).expect("read the database"),
            )
        })
        .collect()
}

/// The database comes from a backup, so the store has a line that it does not
/// know, and lacks one that it has. A crash after an edit looks the same.
#[test]
fn a_store_that_is_newer_than_the_database_shows_before_the_first_looks() {
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = first_session(&rt).await;
        app.stop_app().await.expect("first stop");
        let backup = database(&app);
        app.start_app(true).await.expect("second start");
        app.create_block(&format!("block:{LATE}"), "block:everyday-page", "Late")
            .await
            .expect("make the late block");
        app.delete_block(OTHER).await.expect("delete a block");
        app.settle().await;
        app.stop_app().await.expect("second stop");
        let there = file(&app).await;
        assert!(there.contains("* Late\n") && !there.contains("* Other\n"));
        for (part, _) in database(&app) {
            std::fs::remove_file(part).expect("remove the database");
        }
        for (part, bytes) in backup {
            std::fs::write(part, bytes).expect("put the backup");
        }
        let written = writes_of_the_page(&app);

        start_with_looks_held(&app).await;
        app.update_block_content(LINE, "Edited")
            .await
            .expect("edit");
        let shown = shows(&app, LINE, "Edited").await && shows(&app, LATE, "Late").await;
        assert!(shown, "the store waits for the first looks");
        assert!(!has_row(&app, OTHER).await, "the deleted line has a row");
        assert_eq!(writes_of_the_page(&app), written, "written before its look");
        assert_eq!(file(&app).await, there, "changed before its look");
        app.org_fs.release_scans();
        app.settle().await;

        let text = file(&app).await;
        for line in ["* Edited\n", "* Late\n"] {
            assert!(text.contains(line), "no {line:?} in {text}");
        }
        assert!(!text.contains("* Other\n"), "the deleted line is in {text}");
        assert!(has_row(&app, LATE).await && !has_row(&app, OTHER).await);
        app.stop_app().await.expect("last stop");
    });
}

/// The store, the database and the file lack a block that each boot seed adds,
/// as when a new version ships one.
#[test]
fn a_seed_row_that_is_new_in_an_everyday_start_stays() {
    const SEEDED: &str = "journals::action::0";
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = first_session(&rt).await;
        app.delete_block(&format!("block:{SEEDED}"))
            .await
            .expect("delete a seeded block");
        app.settle().await;
        app.stop_app().await.expect("first stop");

        start_with_looks_held(&app).await;
        assert!(!has_row(&app, SEEDED).await, "nothing is new in the seed");
        let edited = "Before the seed";
        app.update_block_content(LINE, edited).await.expect("edit");
        let everyday = shows(&app, LINE, edited).await;
        app.org_fs.release_scans();
        app.settle().await;
        assert!(has_row(&app, SEEDED).await, "the new seed row is gone");
        assert!(everyday, "no everyday start");
        app.stop_app().await.expect("last stop");
    });
}

#[derive(Clone, Copy, Debug)]
enum Ends {
    Quit,
    Kill,
}

/// The projection's first pass is late, so the user types and makes a line
/// before it, and the session ends. The word itself changes nothing here, so
/// only the ends are listed.
fn check_an_end_before_the_first_pass(ends: Ends) {
    const RECIPE: &str = "My food/Soup.cook";
    const STEP: &str = "My%20food/Soup.cook::b::0";
    const EDITED: &str = "Typed Line";
    // SAFETY: the first statement of a test with its own process, before any
    // other thread exists.
    unsafe { std::env::set_var("HOLON_TEST_PROJECTOR_LAG_MS", "4000") };
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = TestEnvironmentBuilder::new()
            .with_org_file(FILE, page("Line", "Other"))
            .with_vault_file(RECIPE, "Boil water.\n")
            .build(rt.clone())
            .await
            .expect("first start");
        app.settle().await;
        app.stop_app().await.expect("first stop");
        let there = file(&app).await;

        app.org_fs.hold_scans();
        app.start_app(false).await.expect("start");
        let rows_before = rows(&app).await;
        app.update_block_content(LINE, EDITED).await.expect("edit");
        app.create_block(&format!("block:{LATE}"), "block:everyday-page", "Late")
            .await
            .expect("make a line");
        let refused = app.update_block_content(STEP, "Typed").await;
        assert!(refused.is_err(), "the edit of a recipe is taken");
        let passed = {
            let injector = app.injector().expect("a session");
            injector.resolve::<LoroProjection>().is_seeded()
        };
        assert!(!passed, "the first pass is over: the test typed too late");
        match ends {
            Ends::Quit => {
                app.org_fs.release_scans();
                app.stop_app().await.expect("a quit before the first pass");
            }
            Ends::Kill => {
                app.kill_app().await.expect("crash");
                app.org_fs.release_scans();
                assert_eq!(file(&app).await, there, "written before its look");
            }
        }
        app.start_app(true).await.expect("the next start");
        app.settle().await;
        let text = file(&app).await;
        for line in [EDITED, "Other", "Late"] {
            assert!(text.contains(&format!("* {line}\n")), "{ends:?}: {text}");
        }
        assert!(shows(&app, LATE, "Late").await, "{ends:?}: not shown");
        assert!(shows(&app, LINE, EDITED).await, "{ends:?}: not shown");
        let gone: Vec<_> = rows_before.difference(&rows(&app).await).cloned().collect();
        assert!(gone.is_empty(), "{ends:?}: rows are gone: {gone:?}");
        app.stop_app().await.expect("last stop");
    });
}

#[test]
fn a_quit_before_the_first_pass_keeps_the_edit() {
    check_an_end_before_the_first_pass(Ends::Quit);
}

#[test]
fn a_kill_before_the_first_pass_keeps_the_edit() {
    check_an_end_before_the_first_pass(Ends::Kill);
}

/// A recipe is read-only from the first moment of an everyday start, a change
/// of its file by another program arrives, and an edit of an ordinary page too.
fn check_a_recipe(word: &str, theirs: Option<&str>) {
    const RECIPE: &str = "My food/Soup.cook";
    const STEP: &str = "My%20food/Soup.cook::b::0";
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = TestEnvironmentBuilder::new()
            .with_org_file(FILE, page("Line", "Other"))
            .with_vault_file(RECIPE, "Boil water.\n")
            .build(rt.clone())
            .await
            .expect("first start");
        app.settle().await;
        assert!(shows(&app, STEP, "Boil water.").await, "no recipe");
        app.stop_app().await.expect("first stop");

        app.org_fs.hold_scans();
        app.start_app(false).await.expect("start");
        let mut refused = Vec::new();
        refused.push(app.update_block_content(STEP, word).await);
        app.org_fs.scan_parked().await;
        refused.push(app.update_block_content(STEP, word).await);
        let text = theirs.map_or("Boil water.".to_string(), |theirs| {
            format!("Boil {theirs}.")
        });
        if theirs.is_some() {
            let saved = app.write_org_file(RECIPE, &format!("{text}\n")).await;
            saved.expect("edit the recipe in its file");
        }
        let edited = format!("{word} Line");
        app.update_block_content(LINE, &edited).await.expect("edit");
        app.org_fs.release_scans();
        app.settle().await;

        assert!(refused.iter().all(Result::is_err), "taken: {refused:?}");
        let recipe = app.org_fs.read_to_string(&app.org_file_path(RECIPE)).await;
        assert_eq!(recipe.expect("read the recipe"), format!("{text}\n"));
        assert!(shows(&app, STEP, &text).await, "no {text:?} on the screen");
        assert!(file(&app).await.contains(&format!("* {edited}\n")));
        app.stop_app().await.expect("last stop");
    });
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2, max_shrink_iters: 0, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn a_recipe_stays_read_only_in_an_everyday_start(
        word in "[a-m]{3,8}", theirs in proptest::option::of("[n-z]{3,8}"),
    ) {
        check_a_recipe(&word, theirs.as_deref());
    }
}

/// Tries an edit of each recipe line that the store has, and gives their
/// number.
async fn each_recipe_line_is_refused(app: &TestEnvironment, when: &str) -> usize {
    let sql = "SELECT id FROM block_raw WHERE id LIKE '%.cook::b::%'";
    let rows = app.query_sql(sql).await.expect("read the lines");
    eprintln!("RECIPE LINES {} {when}", rows.len());
    for row in &rows {
        let id = row["id"].as_string().expect("an id").to_string();
        eprintln!("RECIPE LINE {id} {when}");
        let end = app.update_block_content(&id, "Typed").await;
        assert!(end.is_err(), "an edit of {id} is taken {when}");
    }
    rows.len()
}

/// The page of a renamed recipe that cannot be read can go or stay. A line
/// that stays is refused, and a notice names the file.
#[test]
fn a_renamed_recipe_that_cannot_be_read_is_told_and_never_editable() {
    const DAMAGED: &str = "Stir @flour{200%g in.\n";
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = TestEnvironmentBuilder::new()
            .with_org_file(FILE, page("Line", "Other"))
            .with_vault_file("Soup.cook", "Boil water.\n")
            .build(rt.clone())
            .await
            .expect("first start");
        app.settle().await;
        let saved = app.write_org_file("Soup.cook", DAMAGED).await;
        saved.expect("damage the recipe");
        app.settle().await;
        let lines = each_recipe_line_is_refused(&app, "before the new name").await;
        assert!(lines > 0, "the damaged recipe has no line");
        print_recipe_pages(&app, "before the new name").await;
        let (from, to) = (
            app.org_file_path("Soup.cook"),
            app.org_file_path("Stew.cook"),
        );
        app.org_fs
            .rename_file(&from, &to)
            .expect("rename the recipe");
        app.settle().await;
        each_recipe_line_is_refused(&app, "after the new name").await;
        check_told(&app, "Stew.cook", "after the new name");
        app.stop_app().await.expect("first stop");

        app.org_fs.hold_scans();
        app.start_app(false).await.expect("start");
        each_recipe_line_is_refused(&app, "at once after the start").await;
        app.org_fs.scan_parked().await;
        each_recipe_line_is_refused(&app, "before the first looks").await;
        app.org_fs.release_scans();
        app.settle().await;
        each_recipe_line_is_refused(&app, "after the first looks").await;
        check_told(&app, "Stew.cook", "after the first looks");
        let text = app.org_fs.read_to_string(&to).await;
        assert_eq!(text.expect("read the recipe"), DAMAGED);
        let saved = app.write_org_file("Stew.cook", "Stir well.\n").await;
        saved.expect("repair the recipe");
        app.settle().await;
        let lines = each_recipe_line_is_refused(&app, "after the repair").await;
        assert!(lines > 0, "the repaired recipe has no line");
        print_recipe_pages(&app, "after the repair").await;
        app.stop_app().await.expect("last stop");
    });
}

async fn print_recipe_pages(app: &TestEnvironment, when: &str) {
    let sql = "SELECT DISTINCT p.id, p.content FROM block_raw p JOIN block_raw s \
               ON s.parent_id = p.id WHERE s.id LIKE '%.cook::b::%'";
    let pages = app.query_sql(sql).await.expect("read the pages");
    eprintln!("RECIPE PAGE {when}: {pages:?}");
}

fn check_told(app: &TestEnvironment, file: &str, when: &str) {
    let notices = file_sync_notices(app);
    let told = notices
        .iter()
        .any(|n| n.kind == FileSyncKind::Refused && format!("{:?}", n.detail).contains(file));
    assert!(told, "no notice names {file} {when}: {notices:?}");
}

#[test]
fn a_renamed_recipe_stays_read_only_after_a_restart() {
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = TestEnvironmentBuilder::new()
            .with_org_file(FILE, page("Line", "Other"))
            .with_vault_file("Soup.cook", "Boil water.\n")
            .build(rt.clone())
            .await
            .expect("first start");
        app.settle().await;
        let (from, to) = (
            app.org_file_path("Soup.cook"),
            app.org_file_path("Stew.cook"),
        );
        app.org_fs
            .rename_file(&from, &to)
            .expect("rename the recipe");
        app.settle().await;
        let lines = each_recipe_line_is_refused(&app, "after the new name").await;
        assert!(lines > 0, "no recipe line");
        app.stop_app().await.expect("first stop");

        app.org_fs.hold_scans();
        app.start_app(false).await.expect("start");
        let lines = each_recipe_line_is_refused(&app, "at once after the start").await;
        assert!(lines > 0, "no recipe line");
        app.org_fs.scan_parked().await;
        let lines = each_recipe_line_is_refused(&app, "before the first looks").await;
        assert!(lines > 0, "no recipe line");
        app.org_fs.release_scans();
        app.settle().await;
        let lines = each_recipe_line_is_refused(&app, "after the first looks").await;
        assert!(lines > 0, "no recipe line");
        app.stop_app().await.expect("last stop");
    });
}
