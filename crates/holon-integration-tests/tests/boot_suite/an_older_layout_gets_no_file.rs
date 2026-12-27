//! The vault of an older Holon holds a layout that the bundled one does not
//! have. A start writes no file for it; a change by the user does, also one
//! right before a quit. A session that was killed before the first write of the
//! layout leaves the same vault, so the next change must bring the lost one
//! too.
//!
//! Runs every case of its input space, so there is nothing to draw.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use holon_api::EntityUri;
use holon_integration_tests::TestEnvironment;
use holon_turso::turso::ConnectOpts;
use holon_turso::turso::TursoBackend;

const LAYOUT_FILE: &str = "__default__.org";
const LATE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
enum Store {
    Sql,
    Loro,
    /// The database is made again: the layout in Loro stays, and its file comes
    /// with the first change.
    LoroWithNewDatabase,
}

async fn mail(app: &TestEnvironment) -> String {
    let rows = app
        .query_sql("SELECT content FROM block_raw WHERE id = 'block:gmail-view'")
        .await
        .expect("read the mail block");
    rows[0]["content"].as_string().expect("a text").to_string()
}

/// Closed, with an older layout in the store and no file of it. Also the text
/// of its mail block, which the user changed if `edited`.
async fn older_vault(
    rt: &Arc<tokio::runtime::Runtime>,
    store: Store,
    edited: bool,
) -> (TestEnvironment, String) {
    let mut app = TestEnvironment::new_on_disk(rt.clone()).expect("environment");
    app.set_enable_loro(!matches!(store, Store::Sql));
    let notes = "#+ID: notes\n* A note\n:PROPERTIES:\n:ID: note\n:END:\n";
    std::fs::write(app.org_root().join("Notes.org"), notes).expect("write a page");
    app.start_app(true).await.expect("first start");
    app.create_block("block:older-widget", "block:__default__", "Older widget")
        .await
        .expect("make the older block");
    if edited {
        app.update_block_content("block:gmail-view", "Older mail")
            .await
            .expect("make the older text");
    }
    app.settle().await;
    let older_mail = mail(&app).await;
    assert_eq!(
        older_mail == "Older mail",
        edited,
        "{store:?}: {older_mail}"
    );
    app.stop_app().await.expect("stop");

    let file = app.org_root().join(LAYOUT_FILE);
    let text = std::fs::read_to_string(&file)
        .unwrap_or_else(|e| panic!("{store:?}: the quit did not wait for the file: {e}"));
    for edit in ["Older widget", &older_mail] {
        assert!(text.contains(edit), "{store:?}: no {edit:?} in {text}");
    }
    // An older Holon and a killed session have no file.
    std::fs::remove_file(file).expect("remove the file");
    let database = app.temp_path().join("test.db");
    if matches!(store, Store::LoroWithNewDatabase) {
        for name in ["test.db", "test.db-wal"] {
            let part = app.temp_path().join(name);
            if part.exists() {
                std::fs::remove_file(part).expect("remove the database");
            }
        }
    } else {
        let db = TursoBackend::open_database(database).expect("open the store");
        let connection = db.connect(ConnectOpts::new()).expect("connect");
        let row = EntityUri::file(LAYOUT_FILE);
        for table in ["file", "file_sync"] {
            connection
                .execute(format!("DELETE FROM {table} WHERE id = '{row}'"))
                .expect("forget the file");
            assert_eq!(connection.changes(), 1, "{store:?}: no row in {table}");
        }
    }
    (app, older_mail)
}

/// Each file that the user sees, with its text and the time of its last write.
fn files(folder: &Path) -> BTreeMap<PathBuf, (String, SystemTime)> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(folder).expect("list the vault") {
        let path = entry.expect("an entry").path();
        let name = path.file_name().expect("a name").to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            let text = std::fs::read_to_string(&path).expect("read a file");
            let written = path.metadata().and_then(|m| m.modified());
            found.insert(path, (text, written.expect("the time of the write")));
        }
    }
    found
}

async fn check(rt: &Arc<tokio::runtime::Runtime>, store: Store, edited: bool) {
    let (mut app, older_mail) = older_vault(rt, store, edited).await;
    let file = app.org_root().join(LAYOUT_FILE);
    let before = files(app.org_root());

    app.start_app(true).await.expect("second start");
    app.settle().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let kept = "SELECT id FROM block_raw WHERE id = 'block:older-widget'";
    let kept = app.query_sql(kept).await.expect("read the older block");
    assert_eq!(kept.len(), 1, "{store:?}: the older block is not there");
    let after = files(app.org_root());
    assert_eq!(after, before, "{store:?}: a start wrote into the vault");
    assert_eq!(mail(&app).await, older_mail, "{store:?}: the older text");

    app.update_block_content("block:older-widget", "Changed by the user")
        .await
        .expect("change the layout");
    let start = tokio::time::Instant::now();
    while !file.exists() && start.elapsed() < LATE {
        app.settle().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let text = std::fs::read_to_string(&file)
        .unwrap_or_else(|e| panic!("{store:?}: the change reached no file: {e}"));
    for part in ["Changed by the user", &older_mail, ":ID: root-layout"] {
        assert!(text.contains(part), "{store:?}: no {part:?} in {text}");
    }
    app.stop_app().await.expect("last stop");
}

#[test]
fn an_older_layout_gets_its_file_with_the_first_change() {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
    rt.clone().block_on(async {
        for store in [Store::Sql, Store::Loro, Store::LoroWithNewDatabase] {
            for edited in [true, false] {
                check(&rt, store, edited).await;
            }
        }
    });
}
