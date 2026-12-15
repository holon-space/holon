//! The user moves the file of the page `Notes` and writes a `Notes.org` of
//! their own. The page keeps its blocks and the user's file keeps its line, in
//! a session with Loro and in one without it.
//!
//! Runs every case of its input space, so there is nothing to draw.

use std::sync::Arc;

use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;

const PAGE_ID_LINE: &str = "#+ID: own-notes";
const PAGE_ORG: &str = "#+ID: own-notes\n\
     * First note\n:PROPERTIES:\n:ID: own-note-1\n:END:\n\
     * Last note\n:PROPERTIES:\n:ID: own-note-2\n:END:\n";
const PAGE_BLOCKS: [&str; 2] = ["block:own-note-1", "block:own-note-2"];

/// The first name of the page's file, and then the name of the user's file.
const USER_FILE: &str = "Notes.org";
const USER_LINE: &str = "A line the user typed";

#[derive(Clone, Copy, Debug, PartialEq)]
enum When {
    Closed,
    Running,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    loro: bool,
    /// Closed: to another file name. Running: to a folder, with the same name,
    /// because a page that Holon sees renamed takes the new name.
    moved: When,
    written: When,
    /// One more stop and boot.
    restart: bool,
}

async fn stop(app: &mut TestEnvironment) {
    app.stop_app()
        .await
        .unwrap_or_else(|e| panic!("stop: {e:#}"));
}

async fn start(app: &mut TestEnvironment) {
    app.start_app(true)
        .await
        .unwrap_or_else(|e| panic!("boot: {e:#}"));
    app.settle().await;
}

async fn move_page_file(app: &TestEnvironment, to: &str) {
    let to = app.org_file_path(to);
    app.org_fs
        .mkdir_all(to.parent().expect("a vault file has a folder"));
    app.org_fs
        .rename(&app.org_file_path(USER_FILE), &to)
        .await
        .unwrap_or_else(|e| panic!("move the page's file: {e}"));
}

/// Whether the page has a second file, under the name of its title.
async fn holon_wrote_a_second_file(app: &TestEnvironment) -> bool {
    match app
        .org_fs
        .read_to_string(&app.org_file_path(USER_FILE))
        .await
    {
        Ok(text) => text.lines().any(|line| line == PAGE_ID_LINE),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => panic!("read {USER_FILE}: {e}"),
    }
}

/// The broken properties of one case.
async fn check(rt: &Arc<tokio::runtime::Runtime>, case: Case) -> Vec<String> {
    let mut builder = TestEnvironmentBuilder::new().with_org_file(USER_FILE, PAGE_ORG);
    if !case.loro {
        builder = builder.without_loro();
    }
    let mut app = builder
        .build(rt.clone())
        .await
        .unwrap_or_else(|e| panic!("{case:?}: first boot: {e:#}"));
    app.settle().await;

    if case.moved == When::Running {
        move_page_file(&app, "Old/Notes.org").await;
        app.settle().await;
    }
    if case.moved == When::Closed || case.written == When::Closed {
        stop(&mut app).await;
    }
    if case.moved == When::Closed {
        move_page_file(&app, "Page.org").await;
    }
    if case.moved == When::Closed && case.written == When::Running {
        start(&mut app).await;
    }
    let mut broken = Vec::new();
    if holon_wrote_a_second_file(&app).await {
        broken.push(format!("{case:?}: Holon wrote a second file for the page"));
    }
    app.write_org_file(USER_FILE, &format!("* {USER_LINE}\n"))
        .await
        .unwrap_or_else(|e| panic!("write {USER_FILE}: {e:#}"));
    match case.written {
        When::Closed => start(&mut app).await,
        When::Running => app.settle().await,
    }
    if case.restart {
        stop(&mut app).await;
        start(&mut app).await;
    }

    for id in PAGE_BLOCKS {
        let rows = app
            .query_sql(&format!("SELECT id FROM block_raw WHERE id = '{id}'"))
            .await
            .unwrap_or_else(|e| panic!("query {id}: {e:#}"));
        if rows.is_empty() {
            broken.push(format!("{case:?}: {id} left the store"));
        }
    }
    let text = app
        .org_fs
        .read_to_string(&app.org_file_path(USER_FILE))
        .await
        .unwrap_or_else(|e| panic!("{case:?}: read {USER_FILE}: {e}"));
    if !text.contains(USER_LINE) {
        broken.push(format!("{case:?}: {USER_FILE} lost the user's line"));
    }
    broken
}

#[test]
fn a_new_file_under_a_moved_pages_name_takes_no_block_of_the_page() {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    let mut ran = 0;
    for loro in [true, false] {
        for moved in [When::Closed, When::Running] {
            for written in [When::Closed, When::Running] {
                for restart in [false, true] {
                    let case = Case {
                        loro,
                        moved,
                        written,
                        restart,
                    };
                    let found = rt.block_on(check(&rt, case));
                    println!("[case] {case:?} broken: {found:?}");
                    broken.extend(found);
                    ran += 1;
                }
            }
        }
    }
    println!("[cases] ran {ran}");
    assert!(broken.is_empty(), "{broken:#?}");
}
