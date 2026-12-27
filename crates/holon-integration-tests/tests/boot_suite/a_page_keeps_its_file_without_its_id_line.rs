//! The user takes the id line out of a page's file whose name is another
//! spelling of the page's title. The file stays the page's and keeps its name,
//! except when another file has the id line. Each other file becomes a page of
//! its own, and no line leaves its file.
//!
//! Runs every case of its input space, so there is nothing to draw.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;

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
    /// The texts that Holon kept aside, and whether a notice names each.
    copies: Vec<(String, bool)>,
    /// The file that is recorded for each page.
    homes: Vec<String>,
    /// The blocks of each page, with the file of the page.
    lines: Vec<String>,
    notices: Vec<String>,
}

/// `text` without the ids that Holon gave.
fn without_new_id(text: &str) -> String {
    let lines = text.lines().map(|line| match line.strip_prefix(":ID: ") {
        Some(id) if id != "own-note-1" => ":ID: new\n".to_string(),
        _ if line.starts_with("#+ID: ") && !ID_LINE.starts_with(line) => "#+ID: new\n".to_string(),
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
    for path in scanned.expect("scan the vault").files {
        let name = path.file_name().expect("a name").to_string_lossy();
        if name.contains("notes") {
            let text = app.org_fs.read_to_string(&path).await.expect("read");
            files.insert(name.to_string(), without_new_id(&text));
        }
    }
    let homes = "SELECT name || ' -> ' || document_id AS found FROM file \
                 WHERE name LIKE '%notes%' AND document_id IS NOT NULL ORDER BY name";
    let lines = "SELECT f.name || ': ' || b.content AS found \
                 FROM block_raw b JOIN file f ON b.parent_id = 'block:' || f.document_id \
                 WHERE f.name LIKE '%notes%' ORDER BY f.name";
    let homes = found(homes).await;
    let pages: Vec<&str> = homes
        .iter()
        .map(|home| home.split(" -> ").nth(1).expect("a page"))
        .collect();
    let distinct: BTreeSet<&&str> = pages.iter().collect();
    assert_eq!(
        distinct.len(),
        pages.len(),
        "one page has two files: {homes:?}"
    );
    let homes = homes
        .iter()
        .map(|home| match home.split_once(" -> ") {
            Some((file, page)) if page != "own-notes" => format!("{file} -> new"),
            _ => home.clone(),
        })
        .collect();
    let copies = super::kept_copies::copies(app);
    let mut notices = super::kept_copies::file_sync_notices(app);
    notices.retain(|n| !(copies.iter()).any(|copy| super::kept_copies::says_kept(n, &copy.name)));
    Seen {
        files,
        copies: copies.into_iter().map(|c| (c.text, c.told)).collect(),
        homes,
        lines: found(lines).await,
        notices: notices.iter().map(|n| format!("{n:?}")).collect(),
    }
}

fn expected(second: bool, id_line: IdLine, line: &str) -> Seen {
    let new = "#+ID: new\n";
    let other = format!("{OTHER_ORG}:PROPERTIES:\n:ID: new\n:END:\n");
    let page = PAGE_ORG.replace("First note", line);
    let mut files = Vec::new();
    if second {
        files.push((
            TITLE_FILE,
            "new",
            format!("{new}{other}"),
            "In the other file",
        ));
    }
    if let IdLine::MovedTo(name) = id_line {
        files.push((
            name,
            "own-notes",
            format!("{ID_LINE}{other}"),
            "In the other file",
        ));
        let page = page.replace(ID_LINE, new);
        files.push((PAGE_FILE, "new", page, line));
    } else {
        files.push((PAGE_FILE, "own-notes", page, line));
    }
    files.sort();
    let mut seen = Seen::default();
    // Holon cannot tell this file from a new one, so it can keep the page's
    // text.
    let kept = match id_line {
        IdLine::MovedTo(_) => Some(EDIT),
        IdLine::RemovedWithoutARecord => Some("First note"),
        _ => None,
    };
    seen.copies
        .extend(kept.map(|line| (PAGE_ORG.replace("First note", line), true)));
    for (file, page, text, line) in files {
        seen.files.insert(file.to_string(), text);
        seen.homes.push(format!("{file} -> {page}"));
        seen.lines.push(format!("{file}: {line}"));
    }
    seen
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
        // Holon takes a file of the first 5 s after its write for a copy from
        // before the write, and keeps the text from before it.
        tokio::time::sleep(Duration::from_secs(6)).await;
        app.write_org_file(name, &format!("{ID_LINE}{OTHER_ORG}"))
            .await
            .expect("write the id line into the other file");
    }
    if !running {
        app.start_app(true).await.expect("start");
    }
    app.settle().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let mut wrong = Vec::new();
    let mut compare = |moment: &str, found: Seen, mut expected: Seen| {
        // The expected files show every word of the page, so no copy is owed.
        if found.copies.is_empty() {
            expected.copies.clear();
        }
        if found != expected {
            wrong.push(format!("{moment}: {found:#?}\nexpected {expected:#?}"));
        }
    };
    let mut line = if moved { EDIT } else { "First note" };
    let expect = |line: &str| expected(second, id_line, line);
    compare("read in", seen(&app).await, expect(line));
    let title = "SELECT content AS found FROM block_raw WHERE id = 'block:own-notes'";
    let title = app.query_sql(title).await.expect("the title");
    let title = title[0]["found"].as_string().expect("text").to_string();
    println!("[title] {id_line:?}: {title:?}");
    app.update_block_content("own-notes", &title)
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
    compare("edited", seen(&app).await, expect(line));
    app.stop_app().await.expect("stop");
    app.start_app(true).await.expect("start");
    app.settle().await;
    compare("started again", seen(&app).await, expect(line));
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
            lines: vec![format!("Other notes.org: {line}")],
            copies: expect(line).copies,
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
