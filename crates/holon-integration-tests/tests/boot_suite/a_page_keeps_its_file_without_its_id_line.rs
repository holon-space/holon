//! The user takes the id line out of a page's file whose name is another
//! spelling of the page's title. The file stays the page's and keeps its name,
//! except when another file has the id line.
//!
//! Runs every case of its input space, so there is nothing to draw.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use holon::core::queryable_cache::QueryableCache;
use holon_api::StreamPosition;
use holon_conditions::ConditionKind;
use holon_core::SyncableProvider as _;
use holon_filesystem::File;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_integration_tests::pbt_mcp_fake::InMemorySyncTokenStore;
use holon_orgmode::OrgModeSyncProvider;

const TITLE_FILE: &str = "My notes.org";
const PAGE_FILE: &str = "My  notes.org";
const ID_LINE: &str = "#+ID: own-notes\n";
const PAGE_ORG: &str = "#+ID: own-notes\n* First note\n:PROPERTIES:\n:ID: own-note-1\n:END:\n";
const OTHER_ORG: &str = "* In the other file\n";
const EDIT: &str = "Edited in Holon";

#[derive(Clone, Copy, Debug, PartialEq)]
enum IdLine {
    RemovedWhileRunning,
    RemovedWhileClosed,
    /// Holon writes what its vault scan found after it read the files in.
    RemovedWhileClosedLateScan,
    /// The user moves the line to the file of this name while Holon is closed.
    MovedTo(&'static str),
    /// As `RemovedWhileClosed`, in a database whose row does not record the
    /// page. An older Holon left such rows.
    RemovedWithoutARecord,
}

/// What the user finds at one moment.
#[derive(Clone, Debug, Default, PartialEq)]
struct Seen {
    files: BTreeMap<String, String>,
    /// The files with the text that Holon kept aside.
    copies: Vec<String>,
    /// How many notices name such a copy.
    copy_notices: usize,
    /// The file that is recorded for each page.
    homes: Vec<String>,
    /// The blocks of the page.
    lines: Vec<String>,
    refused: Vec<String>,
}

/// `text` without the id that Holon gave the line of the other file.
fn without_new_id(text: &str) -> String {
    let lines = text.lines().map(|line| match line.strip_prefix(":ID: ") {
        Some(id) if id != "own-note-1" => ":ID: new\n".to_string(),
        _ => format!("{line}\n"),
    });
    lines.collect()
}

async fn seen(app: &TestEnvironment) -> Seen {
    let found = async |sql: &str| -> Vec<String> {
        let rows = app.query_sql(sql).await;
        rows.unwrap_or_else(|e| panic!("{sql}: {e:#}"))
            .iter()
            .map(|row| row["found"].as_string().expect("text").to_string())
            .collect()
    };
    let scanned = app.org_fs.scan_directory(app.org_root()).await;
    let mut files = BTreeMap::new();
    let mut copies = Vec::new();
    for path in scanned.expect("scan the vault").files {
        let name = path.file_name().expect("a name").to_string_lossy();
        if name.contains("notes") {
            let text = app.org_fs.read_to_string(&path).await.expect("read");
            match holon_core::conflict_copy::is_conflict_copy(&path) {
                true => copies.push(text),
                false => {
                    files.insert(name.to_string(), without_new_id(&text));
                }
            }
        }
    }
    let homes = "SELECT name || ' -> ' || document_id AS found FROM file \
                 WHERE name LIKE '%notes%' AND document_id IS NOT NULL ORDER BY name";
    let lines = "SELECT content AS found FROM block_raw \
                 WHERE parent_id = 'block:own-notes' ORDER BY content";
    let bus = app
        .injector()
        .expect("injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>();
    let conditions = bus.current();
    let copy_notices = conditions
        .iter()
        .filter(|c| matches!(c.reason, ConditionKind::HolonEditOverruled { .. }))
        .count();
    let mut refused: Vec<String> = conditions
        .into_iter()
        .filter_map(|condition| match condition.reason {
            ConditionKind::VaultIngestFailed(refused) => Some(refused.examples().to_vec()),
            _ => None,
        })
        .flatten()
        .map(|file| {
            let name = file.path.rsplit('/').next().expect("a name").to_string();
            assert!(file.reason.contains("SHARED PAGE NAME"), "{file:?}");
            name
        })
        .collect();
    refused.sort();
    Seen {
        files,
        copies,
        copy_notices,
        homes: found(homes).await,
        lines: found(lines).await,
        refused,
    }
}

fn expected(second: bool, id_line: IdLine, line: &str) -> Seen {
    let page = PAGE_ORG.replace("First note", line);
    let mut files = BTreeMap::new();
    let mut refused = Vec::new();
    if second {
        files.insert(TITLE_FILE.to_string(), OTHER_ORG.to_string());
        refused.push(TITLE_FILE.to_string());
    }
    let mut seen = Seen::default();
    match id_line {
        IdLine::MovedTo(name) => {
            let without_id = PAGE_ORG.replace("First note", EDIT).replace(ID_LINE, "");
            files.insert(PAGE_FILE.to_string(), without_id);
            files.insert(
                name.to_string(),
                format!("{ID_LINE}{OTHER_ORG}:PROPERTIES:\n:ID: new\n:END:\n"),
            );
            refused.insert(0, PAGE_FILE.to_string());
            seen.copies = vec![PAGE_ORG.replace("First note", EDIT)];
            seen.homes = vec![format!("{name} -> own-notes")];
            seen.lines = vec!["In the other file".to_string()];
        }
        // Only their names say that the files are the page's, and both do.
        IdLine::RemovedWithoutARecord if second => {
            files.insert(PAGE_FILE.to_string(), PAGE_ORG.replace(ID_LINE, ""));
            refused.insert(0, PAGE_FILE.to_string());
            seen.lines = vec![line.to_string()];
        }
        _ => {
            files.insert(PAGE_FILE.to_string(), page);
            seen.homes = vec![format!("{PAGE_FILE} -> own-notes")];
            seen.lines = vec![line.to_string()];
        }
    }
    Seen {
        files,
        refused,
        ..seen
    }
}

async fn run(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    second: bool,
    id_line: IdLine,
) -> Vec<String> {
    let mut builder = TestEnvironmentBuilder::new().with_org_file(TITLE_FILE, PAGE_ORG);
    if !loro {
        builder = builder.without_loro();
    }
    let mut app = builder.build(rt.clone()).await.expect("first boot");
    app.settle().await;
    let page_file = app.org_file_path(PAGE_FILE);
    app.stop_app().await.expect("stop");
    app.org_fs
        .rename(&app.org_file_path(TITLE_FILE), &page_file)
        .await
        .expect("rename the page's file");
    // A running session owes the row of a file that it wrote until it stops.
    app.start_app(true).await.expect("start");
    app.settle().await;
    app.stop_app().await.expect("stop");
    app.start_app(true).await.expect("start");
    app.settle().await;
    let scan = OrgModeSyncProvider::new(
        app.org_root().to_path_buf(),
        Arc::new(InMemorySyncTokenStore::new()),
        app.org_fs.clone(),
    );
    let mut found = scan.subscribe_files();
    scan.sync(StreamPosition::Beginning).await.expect("scan");
    found.recv().await.expect("the first scan");

    let moved = matches!(id_line, IdLine::MovedTo(_));
    if moved {
        app.update_block_content("own-note-1", EDIT)
            .await
            .expect("edit in Holon");
        app.settle().await;
    }
    if id_line == IdLine::RemovedWithoutARecord {
        let sql = format!("UPDATE file SET document_id = NULL WHERE name = '{PAGE_FILE}'");
        app.query_sql(&sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    }
    let running = id_line == IdLine::RemovedWhileRunning;
    if !running {
        app.stop_app().await.expect("stop");
    }
    if second {
        app.write_org_file(TITLE_FILE, OTHER_ORG)
            .await
            .expect("write the second file");
    }
    let text = app.org_fs.read_to_string(&page_file).await.expect("read");
    assert!(text.starts_with(ID_LINE), "{text}");
    app.write_org_file(PAGE_FILE, &text.replace(ID_LINE, ""))
        .await
        .expect("take the id line out");
    if let IdLine::MovedTo(name) = id_line {
        app.write_org_file(name, &format!("{ID_LINE}{OTHER_ORG}"))
            .await
            .expect("write the id line into the other file");
    }
    scan.sync(StreamPosition::Beginning).await.expect("scan");
    let batch = found.recv().await.expect("the second scan");
    if !running {
        app.start_app(true).await.expect("start");
    }
    app.settle().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    if id_line == IdLine::RemovedWhileClosedLateScan {
        let cache = app.injector().expect("injector");
        let cache = cache.resolve_async::<QueryableCache<File>>().await;
        cache.apply_batch(&batch.inner, None).await.expect("write");
    }
    let mut wrong = Vec::new();
    let mut compare = |moment: &str, found: Seen, expected: Seen| {
        if found != expected {
            wrong.push(format!("{moment}: {found:#?}\nexpected {expected:#?}"));
        }
    };
    let mut line = "First note";
    let told = usize::from(moved);
    let expect = |line: &str, copy_notices: usize| Seen {
        copy_notices,
        ..expected(second, id_line, line)
    };
    compare("read in", seen(&app).await, expect(line, told));
    app.update_block_content("own-notes", "My notes")
        .await
        .expect("touch");
    if !moved {
        line = EDIT;
        app.update_block_content("own-note-1", line)
            .await
            .expect("edit in Holon");
    }
    app.settle().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    compare("edited", seen(&app).await, expect(line, told));
    app.stop_app().await.expect("stop");
    app.start_app(true).await.expect("start");
    app.settle().await;
    compare("started again", seen(&app).await, expect(line, 0));
    if !second && !moved {
        app.update_block_content("own-notes", "Other notes")
            .await
            .expect("rename the page in Holon");
        app.settle().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let expected = Seen {
            files: BTreeMap::from([(
                "Other notes.org".to_string(),
                PAGE_ORG.replace("First note", line),
            )]),
            homes: vec!["Other notes.org -> own-notes".to_string()],
            lines: vec![line.to_string()],
            ..Seen::default()
        };
        compare("renamed in Holon", seen(&app).await, expected.clone());
        app.stop_app().await.expect("stop");
        app.start_app(true).await.expect("start");
        app.settle().await;
        compare("started after the rename", seen(&app).await, expected);
    }
    app.stop_app().await.expect("stop");
    wrong
}

fn check(loro: bool, second: bool) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    for id_line in [
        IdLine::RemovedWhileRunning,
        IdLine::RemovedWhileClosed,
        IdLine::RemovedWhileClosedLateScan,
        IdLine::MovedTo("A notes.org"),
        IdLine::MovedTo("Z notes.org"),
        IdLine::RemovedWithoutARecord,
    ] {
        let wrong = rt.block_on(run(&rt, loro, second, id_line));
        println!(
            "[case] loro {loro} second file {second} {id_line:?}: {} wrong",
            wrong.len()
        );
        broken.extend(wrong.into_iter().map(|w| format!("{id_line:?} {w}")));
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

#[allow(clippy::module_inception)]
mod a_page_keeps_its_file_without_its_id_line {
    use super::check;

    #[test]
    fn loro() {
        check(true, false);
    }

    #[test]
    fn loro_with_a_second_file() {
        check(true, true);
    }

    #[test]
    fn store() {
        check(false, false);
    }

    #[test]
    fn store_with_a_second_file() {
        check(false, true);
    }
}
