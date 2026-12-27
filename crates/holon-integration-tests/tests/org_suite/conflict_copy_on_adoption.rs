//! A file holds a copy of a block, and the copy and Holon's version were
//! edited apart. Then the copy takes the block's place, or stands beside it:
//! both values are on the page, or in a kept copy that a notice names.
//!
//! * The user deletes the owner's version (from its file, or the whole file):
//!   the block moves to the copy's page with Holon's value, and the copy's file
//!   is kept.
//! * Holon moves the block into the copy's page: both stand there as two lines,
//!   each under its own id.
//!
//! @pbt kind harness
//! @pbt covers cross-doc-membership(adoption) — no side of a copy that was
//! edited apart goes without a word
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone does not edit
//! a copy and its owner apart before the release

use std::sync::Arc;
use std::time::Duration;

use holon_conditions::FileSyncKind;
use holon_integration_tests::TestEnvironment;

use crate::boot_suite::kept_copies;
use crate::boot_suite::kept_copies::names_page;

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime"),
    )
}

const COPIED: &str = "block:bulk-0-0";

const DAY_PAGE: &str = "\
#+TITLE: DayPage
#+ID: area-daypage
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
* Day keeps this
:PROPERTIES:
:ID: day-keeps
:END:
";

const DAY_PAGE_TEXT_AFTER_SOURCE: &str = "\
#+TITLE: DayPage
#+ID: area-daypage
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
#+BEGIN_SRC sh
echo hi
#+END_SRC
text after the source block
* Day keeps this
:PROPERTIES:
:ID: day-keeps
:END:
";

const DAY_PAGE_RELEASED: &str = "\
#+TITLE: DayPage
#+ID: area-daypage
* Day keeps this
:PROPERTIES:
:ID: day-keeps
:END:
";

const OVERVIEW: &str = "\
#+TITLE: Overview
#+ID: overview
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
* Overview own line
:PROPERTIES:
:ID: overview-own
:END:
";

const OVERVIEW_TODO: &str = "\
#+TITLE: Overview
#+ID: overview
* TODO Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
* Overview own line
:PROPERTIES:
:ID: overview-own
:END:
";

async fn read_file(env: &TestEnvironment, path: &std::path::Path) -> String {
    holon_filesystem::FileSystem::read_to_string(env.org_fs.as_ref(), path)
        .await
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

async fn rows(env: &TestEnvironment, id: &str, expr: &str) -> Vec<String> {
    env.query_sql(&format!(
        "SELECT {expr} AS v FROM block_raw WHERE id = '{id}'"
    ))
    .await
    .unwrap_or_else(|e| panic!("query {expr} of {id}: {e:#}"))
    .into_iter()
    .map(|r| match r.get("v") {
        Some(holon_api::Value::String(s)) => s.clone(),
        other => format!("{other:?}"),
    })
    .collect()
}

async fn wait_for_row(env: &TestEnvironment, id: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while rows(env, id, "id").await.is_empty() {
        assert!(std::time::Instant::now() < deadline, "{id} never landed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
}

async fn settle(env: &TestEnvironment) {
    let seq = env.org_fs.last_change_seq();
    env.wait_for_org_change_processed(seq, Duration::from_secs(20))
        .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
}

async fn save_and_settle(env: &TestEnvironment, name: &str, body: &str) {
    env.write_org_file(name, body)
        .await
        .unwrap_or_else(|e| panic!("write {name}: {e:#}"));
    settle(env).await;
}

async fn eventually_on_disk(env: &TestEnvironment, name: &str, needle: &str) {
    let path = env.org_root().join(name);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let disk = read_file(env, &path).await;
        if disk.contains(needle) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{name} never held {needle:?}:\n{disk}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn set_task_state(env: &TestEnvironment, state: &str) {
    let mut params: holon_api::StorageEntity = std::collections::HashMap::new();
    params.insert("id".into(), holon_api::Value::String(COPIED.to_string()));
    params.insert(
        "field".into(),
        holon_api::Value::String("task_state".into()),
    );
    params.insert("value".into(), holon_api::Value::String(state.into()));
    env.test_ctx()
        .execute_op("block", "set_field", params)
        .await
        .expect("set the copied block's task state in Holon");
}

/// DayPage.org owns the block, Overview.org holds a copy; the copy is set
/// TODO in the file and the block DONE in Holon.
async fn edited_apart(rt: Arc<tokio::runtime::Runtime>) -> TestEnvironment {
    edited_apart_owning(rt, DAY_PAGE).await
}

async fn edited_apart_owning(rt: Arc<tokio::runtime::Runtime>, day_page: &str) -> TestEnvironment {
    let env = TestEnvironment::new(rt).expect("TestEnvironment::new");
    env.set_enable_loro(false);
    env.write_org_file("DayPage.org", day_page)
        .await
        .expect("write DayPage.org");
    env.start_app(true).await.expect("start_app");
    wait_for_row(&env, COPIED).await;
    save_and_settle(&env, "Overview.org", OVERVIEW).await;
    save_and_settle(&env, "Overview.org", OVERVIEW_TODO).await;
    set_task_state(&env, "DONE").await;
    eventually_on_disk(&env, "DayPage.org", "DONE Q1W").await;
    assert!(
        kept_copies::copies(&env).is_empty(),
        "premise: no conflict copy yet"
    );
    env
}

/// The block stands on Overview with Holon's DONE, in the store and in the
/// file, and the one kept copy is Overview.org as the user saved it.
async fn assert_done_moved_and_todo_kept(env: &TestEnvironment) {
    assert_eq!(
        rows(env, COPIED, "parent_id").await,
        vec!["block:overview".to_string()],
        "the block must move to the page that still holds it"
    );
    assert_eq!(
        rows(env, COPIED, "json_extract(properties, '$.task_state')").await,
        vec!["DONE".to_string()],
        "Holon's value must stand"
    );
    eventually_on_disk(env, "Overview.org", "* DONE Q1W").await;
    let overview = read_file(env, &env.org_root().join("Overview.org")).await;
    assert_eq!(
        overview.matches(" Q1W").count(),
        1,
        "the block must stand once on Overview:\n{overview}"
    );
    let copies = kept_copies::copies(env);
    let [copy] = copies.as_slice() else {
        panic!("the file's TODO must be in exactly one kept copy: {copies:?}");
    };
    assert_eq!(copy.text, OVERVIEW_TODO, "{} is another text", copy.name);
    assert!(copy.told, "no notice names {}", copy.name);
}

/// The user deletes the block from its owner's file and saves that file again.
#[test]
fn a_repeated_release_saves_holons_version() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = edited_apart(rt).await;
        for _ in 0..2 {
            save_and_settle(&env, "DayPage.org", DAY_PAGE_RELEASED).await;
            assert_done_moved_and_todo_kept(&env).await;
        }
        env.stop_app().await.expect("stop_app");
    });
}

/// The user deletes the owner's whole file.
#[test]
fn deleting_the_owners_file_saves_holons_version() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = edited_apart(rt).await;
        holon_filesystem::FileSystem::remove(
            env.org_fs.as_ref(),
            &env.org_root().join("DayPage.org"),
        )
        .await
        .expect("delete DayPage.org");
        settle(&env).await;
        assert_done_moved_and_todo_kept(&env).await;
        env.stop_app().await.expect("stop_app");
    });
}

/// Holon moves the block into Overview's page. The copy there gets its own id
/// and stays beside the block, with the user's TODO.
#[test]
fn moving_the_block_into_the_copys_page_saves_the_file() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = edited_apart(rt).await;
        let mut params = std::collections::HashMap::new();
        params.insert(
            "id".to_string(),
            holon_api::Value::String(COPIED.to_string()),
        );
        params.insert(
            "parent_id".to_string(),
            holon_api::Value::String("block:overview".to_string()),
        );
        env.execute_operation("block", "move_block", params)
            .await
            .expect("move the block in Holon into Overview's page");
        // A copy can wait 30 s for the cut of its first block.
        tokio::time::sleep(Duration::from_secs(31)).await;
        settle(&env).await;
        let file = read_file(&env, &env.org_root().join("Overview.org")).await;
        let in_file = |state: &str| {
            let (_, block) = file
                .split_once(&format!("* {state} Q1W  q9\n:PROPERTIES:\n:ID: "))
                .unwrap_or_else(|| panic!("Overview.org has no {state} line:\n{file}"));
            format!("block:{}", block.lines().next().expect("an id"))
        };
        let (done, todo) = (in_file("DONE"), in_file("TODO"));
        assert_eq!(done, COPIED, "the moved block must keep its id:\n{file}");
        assert_ne!(todo, COPIED, "the copy must have an id of its own:\n{file}");
        assert_eq!(file.matches(" Q1W").count(), 2, "{file}");
        for (id, state) in [(&done, "DONE"), (&todo, "TODO")] {
            assert_eq!(
                rows(&env, id, "parent_id").await,
                vec!["block:overview".to_string()],
                "the {state} line must be on Overview in the store"
            );
            assert_eq!(
                rows(&env, id, "json_extract(properties, '$.task_state')").await,
                vec![state.to_string()],
                "the state of {id} in the store"
            );
        }
        let day_page = read_file(&env, &env.org_root().join("DayPage.org")).await;
        assert!(
            !day_page.contains(" Q1W"),
            "the block left DayPage:\n{day_page}"
        );
        let copies = kept_copies::copies(&env);
        assert!(copies.is_empty(), "both texts are on the page: {copies:?}");
        env.stop_app().await.expect("stop_app");
    });
}

/// The block that moves holds a value that the org form cannot write (text
/// that stood after a source block): the value moves in the store, and a
/// notice says that Overview.org does not hold it.
#[test]
fn a_lossy_conflict_copy_is_disclosed() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = edited_apart_owning(rt, DAY_PAGE_TEXT_AFTER_SOURCE).await;
        holon_filesystem::FileSystem::remove(
            env.org_fs.as_ref(),
            &env.org_root().join("DayPage.org"),
        )
        .await
        .expect("delete DayPage.org");
        settle(&env).await;
        assert_done_moved_and_todo_kept(&env).await;
        let content = rows(&env, COPIED, "content").await.concat();
        assert!(
            content.contains("text after the source block"),
            "the text that the file cannot hold is gone: {content:?}"
        );
        let notices = kept_copies::file_sync_notices(&env);
        assert!(
            notices
                .iter()
                .any(|n| n.kind == FileSyncKind::NotInFormat && names_page(n, "Overview")),
            "no notice says that Overview.org lacks a value: {notices:?}"
        );
        env.stop_app().await.expect("stop_app");
    });
}
