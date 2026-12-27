//! A block stands in two files, or it moves from one file to the other, while
//! one of them is empty, missing, not readable or restored, or while Holon is
//! closed. The deletes of copied lines are in `a_deleted_line_stays_away`.
//!
//! Not drawn: each case has its own fault of the vault or its own notice.
//!
//! @pbt kind harness
//! @pbt covers cross-doc-membership(faults) — a copied or moved block beside a
//! file that is empty, missing, not readable, restored or of a sync tool
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone's
//! `PasteBlockCopy` reaches the two-copies state only through a cut & paste

use std::sync::Arc;
use std::time::Duration;

use holon_integration_tests::TestEnvironment;

use crate::boot_suite::kept_copies::copies;
use crate::boot_suite::kept_copies::file_sync_notices;
use crate::boot_suite::kept_copies::names_all;

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime"),
    )
}

/// Hang deadline of the waits on files and conditions.
const HANG: Duration = Duration::from_secs(20);
/// A copy waits 30 s for the cut of its line before a line gets a new id.
const NEW_ID: Duration = Duration::from_secs(60);
const STALE_ID: &str = "block:bulk-0-0";
const DAY_PAGE: &str = "block:area-daypage";

const DAY_PAGE_ORG: &str = "\
#+TITLE: DayPage
#+ID: area-daypage
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
";

// The aggregator carrying a STALE flat copy of the day-page's child.
const OVERVIEW_ORG: &str = "\
#+TITLE: Overview
#+ID: overview
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
";

async fn read_file(env: &TestEnvironment, name: &str) -> String {
    use holon_filesystem::FileSystem;
    let path = env.org_root().join(name);
    env.org_fs.read_to_string(&path).await.unwrap_or_default()
}

async fn parent_of(env: &TestEnvironment, id: &str) -> Option<String> {
    let rows = env
        .query_sql(&format!(
            "SELECT parent_id FROM block_raw WHERE id = '{id}'"
        ))
        .await
        .expect("query block_raw parent_id");
    rows.first()
        .and_then(|r| r.get("parent_id").and_then(|v| v.as_string()))
        .map(|s| s.to_string())
}

async fn count_rows(env: &TestEnvironment, id: &str) -> usize {
    env.query_sql(&format!("SELECT id FROM block_raw WHERE id = '{id}'"))
        .await
        .expect("query block_raw count")
        .len()
}

async fn wait_for_row(env: &TestEnvironment, id: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while count_rows(env, id).await < 1 {
        assert!(std::time::Instant::now() < deadline, "{id} never landed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    env.settle().await;
}

async fn save_and_settle(env: &TestEnvironment, name: &str, body: &str) {
    env.write_org_file(name, body)
        .await
        .unwrap_or_else(|e| panic!("write {name}: {e:#}"));
    let seq = env.org_fs.last_change_seq();
    env.wait_for_org_change_processed(seq, Duration::from_secs(20))
        .await;
    env.settle().await;
}

async fn started_with_day_page(
    rt: Arc<tokio::runtime::Runtime>,
    day_page: &str,
) -> TestEnvironment {
    let env = TestEnvironment::new(rt).expect("TestEnvironment::new");
    env.set_enable_loro(false);
    env.write_org_file("DayPage.org", day_page)
        .await
        .expect("write DayPage.org");
    env.start_app(true).await.expect("start_app");
    wait_for_row(&env, STALE_ID).await;
    env
}

/// The day page's file is empty for a moment while a copy of its line is saved
/// in another file: the line moves to the copy's page with its id. When the day
/// page is back, both files keep their line, and the day page's line gets a new
/// id.
#[test]
fn a_copy_saved_while_its_owner_file_is_empty_takes_the_line() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = started_with_day_page(rt, DAY_PAGE_ORG).await;

        save_and_settle(&env, "DayPage.org", "").await;
        assert_eq!(
            parent_of(&env, STALE_ID).await.as_deref(),
            Some(DAY_PAGE),
            "premise: an empty owner file is a save in flight and keeps its blocks"
        );
        save_and_settle(&env, "Overview.org", OVERVIEW_ORG).await;
        assert_eq!(
            parent_of(&env, STALE_ID).await.as_deref(),
            Some("block:overview")
        );

        save_and_settle(&env, "DayPage.org", DAY_PAGE_ORG).await;
        until_file(&env, "DayPage.org", NEW_ID, |day| {
            day.contains("* Q1W  q9\n") && !day.contains(":ID: bulk-0-0\n")
        })
        .await;
        assert_eq!(read_file(&env, "Overview.org").await, OVERVIEW_ORG);
        assert_eq!(
            parent_of(&env, STALE_ID).await.as_deref(),
            Some("block:overview")
        );
        assert_eq!(rows_titled(&env, "Q1W  q9").await, 2);

        env.stop_app().await.expect("stop_app");
    });
}

const OVERVIEW_WITH_OWN_BLOCK: &str = "\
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

const OVERVIEW_WITH_CHILD: &str = "\
#+TITLE: Overview
#+ID: overview
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
** child line
:PROPERTIES:
:ID: bulk-0-0-kid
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

const DAY_PAGE_WITH_KEEPER: &str = "\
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

/// `expr` over `id`'s `block_raw` row.
async fn column_of(env: &TestEnvironment, id: &str, expr: &str) -> String {
    let rows = env
        .query_sql(&format!(
            "SELECT {expr} AS v FROM block_raw WHERE id = '{id}'"
        ))
        .await
        .unwrap_or_else(|e| panic!("query {expr} of {id}: {e:#}"));
    let value = rows
        .first()
        .and_then(|r| r.get("v").cloned())
        .unwrap_or_else(|| panic!("{id} has no row for {expr}"));
    match value {
        holon_api::Value::String(s) => s,
        other => format!("{other:?}"),
    }
}

/// `(subject, kind)` of every condition about copies in effect.
fn copy_conditions(env: &TestEnvironment) -> Vec<(String, &'static str)> {
    let mut out: Vec<(String, &'static str)> = env
        .injector()
        .expect("test environment must expose its injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>()
        .current()
        .into_iter()
        .map(|c| (c.subject, c.reason.condition_kind()))
        .filter(|(_, kind)| {
            [
                holon_conditions::ConditionKind::BLOCK_IN_TWO_FILES,
                holon_conditions::ConditionKind::BLOCK_EDITED_IN_TWO_FILES,
                holon_conditions::ConditionKind::DELETED_BLOCK_KEPT_IN_FILE,
                holon_conditions::ConditionKind::DELETION_UNDONE_BLOCK_IN_OTHER_FILE,
            ]
            .contains(kind)
        })
        .collect();
    out.sort();
    out
}

async fn eventually_on_disk(env: &TestEnvironment, name: &str, needle: &str) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let disk = read_file(env, name).await;
        if disk.contains(needle) {
            return disk;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{name} never held {needle:?}:\n{disk}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

const OVERVIEW_WITH_TODO_COPY: &str = "\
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

/// The person changes the copy in its file and the first block in Holon, and
/// then cuts the first one: the block goes to the copy, and both task states
/// are still there, one on the page and the other in one told kept copy.
#[test]
fn both_changes_of_a_copied_block_are_kept_when_the_first_one_is_cut() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = started_with_day_page(rt, DAY_PAGE_WITH_KEEPER).await;
        save_and_settle(&env, "Overview.org", OVERVIEW_WITH_OWN_BLOCK).await;
        save_and_settle(&env, "Overview.org", OVERVIEW_WITH_TODO_COPY).await;
        let mut params: holon_api::StorageEntity = std::collections::HashMap::new();
        params.insert("id".into(), holon_api::Value::String(STALE_ID.to_string()));
        params.insert(
            "field".into(),
            holon_api::Value::String("task_state".into()),
        );
        params.insert("value".into(), holon_api::Value::String("DONE".into()));
        env.test_ctx()
            .execute_op("block", "set_field", params)
            .await
            .expect("set the copied block DONE in Holon");
        eventually_on_disk(&env, "DayPage.org", "DONE Q1W").await;

        save_and_settle(&env, "DayPage.org", DAY_PAGE_RELEASED).await;
        assert_eq!(read_file(&env, "DayPage.org").await, DAY_PAGE_RELEASED);
        assert_eq!(
            parent_of(&env, STALE_ID).await.as_deref(),
            Some("block:overview")
        );
        let overview = read_file(&env, "Overview.org").await;
        assert_eq!(overview.matches("Q1W").count(), 1, "{overview}");
        let kept = copies(&env);
        let other = if overview.contains("* DONE Q1W") {
            "TODO Q1W"
        } else {
            assert!(overview.contains("* TODO Q1W"), "{overview}");
            "DONE Q1W"
        };
        assert!(
            matches!(&kept[..], [one] if one.told && one.text.contains(other)),
            "{other} is not in one told copy: {kept:?}, Overview.org:\n{overview}"
        );

        env.stop_app().await.expect("stop_app");
    });
}

const OVERVIEW_OWN_ONLY: &str = "\
#+TITLE: Overview
#+ID: overview
* Overview own line
:PROPERTIES:
:ID: overview-own
:END:
";

/// The block moved while Holon was closed. Whichever file the boot scan reads
/// first, the file with the block adopts it: the block is never deleted and
/// re-created, which would lose what only the store holds (its `created_at`).
fn moved_while_closed_is_adopted(copy_file: &'static str) {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = started_with_day_page(rt, DAY_PAGE_WITH_KEEPER).await;
        save_and_settle(&env, copy_file, OVERVIEW_OWN_ONLY).await;
        let created_at = column_of(&env, STALE_ID, "created_at").await;
        env.stop_app().await.expect("stop_app");

        env.write_org_file("DayPage.org", DAY_PAGE_RELEASED)
            .await
            .expect("save DayPage.org without the block");
        env.write_org_file(copy_file, OVERVIEW_WITH_OWN_BLOCK)
            .await
            .expect("save the block into the other file");
        env.start_app(true).await.expect("restart");
        wait_for_row(&env, "block:day-keeps").await;
        env.settle().await;

        assert_eq!(
            parent_of(&env, STALE_ID).await.as_deref(),
            Some("block:overview"),
            "{copy_file} must adopt the block that moved while Holon was closed"
        );
        assert_eq!(
            column_of(&env, STALE_ID, "created_at").await,
            created_at,
            "the block was deleted and re-created at boot"
        );
        assert!(
            copy_conditions(&env).is_empty(),
            "{:?}",
            copy_conditions(&env)
        );

        env.stop_app().await.expect("stop_app");
    });
}

#[test]
fn moved_while_closed_is_adopted_when_the_owner_boots_first() {
    moved_while_closed_is_adopted("Overview.org");
}

#[test]
fn moved_while_closed_is_adopted_when_the_copy_boots_first() {
    moved_while_closed_is_adopted("Aaa-overview.org");
}

const DAY_PAGE_WITH_KID_AND_KEEPER: &str = "\
#+TITLE: DayPage
#+ID: area-daypage
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
** child line
:PROPERTIES:
:ID: bulk-0-0-kid
:END:
* Day keeps this
:PROPERTIES:
:ID: day-keeps
:END:
";

const DAY_PAGE_KID_REMOVED: &str = "\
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

const OVERVIEW_COPY_WITHOUT_KID: &str = "\
#+TITLE: Overview
#+ID: overview
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
";

const KID: &str = "block:bulk-0-0-kid";

/// The person puts a line from outside the copied heading below it, in Holon
/// and in the copy, at different places, and then cuts the heading: the
/// heading goes to the copy with each line once.
#[test]
fn a_line_moved_apart_into_a_copied_heading_stands_once_after_the_cut() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let line = |stars: &str| format!("{stars} mover\n:PROPERTIES:\n:ID: mover\n:END:\n");
        let day_page = format!("{DAY_PAGE_WITH_KID_AND_KEEPER}{}", line("*"));
        let mut env = started_with_day_page(rt, &day_page).await;
        wait_for_row(&env, "block:mover").await;
        save_and_settle(&env, "Overview.org", OVERVIEW_WITH_CHILD).await;

        let to = |key: &str, id: &str| (key.to_string(), holon_api::Value::String(id.into()));
        let params = [
            to("id", "block:mover"),
            to("parent_id", STALE_ID),
            to("after_block_id", KID),
        ];
        env.execute_operation("block", "move_block", params.into())
            .await
            .expect("move the line below the copied heading, after its child");
        eventually_on_disk(&env, "DayPage.org", "** mover").await;
        let copy = OVERVIEW_WITH_CHILD.replacen("** child", &(line("**") + "** child"), 1);
        save_and_settle(&env, "Overview.org", &copy).await;

        save_and_settle(&env, "DayPage.org", DAY_PAGE_RELEASED).await;
        assert_eq!(read_file(&env, "DayPage.org").await, DAY_PAGE_RELEASED);
        assert_eq!(
            parent_of(&env, STALE_ID).await.as_deref(),
            Some("block:overview")
        );
        let overview = read_file(&env, "Overview.org").await;
        for (id, title) in [(KID, "** child line\n"), ("block:mover", "** mover\n")] {
            assert_eq!(overview.matches(title).count(), 1, "{title}:\n{overview}");
            assert_eq!(parent_of(&env, id).await.as_deref(), Some(STALE_ID));
        }

        env.stop_app().await.expect("stop_app");
    });
}

/// The path of every refused file, of every format.
fn ingest_refusals(env: &TestEnvironment) -> Vec<String> {
    let bus = env
        .injector()
        .expect("injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>();
    bus.current()
        .into_iter()
        .filter_map(|c| match c.reason {
            holon_conditions::ConditionKind::VaultIngestFailed(refusals) => {
                Some(bus.refused_files(refusals.format()))
            }
            _ => None,
        })
        .flatten()
        .map(|file| file.path)
        .collect()
}

/// The owner's file is edited while a copy of one of its headings, with a
/// child, stands in another file: the edit is ingested, and the owner is not
/// refused as declaring the copy's ids.
#[test]
fn the_owner_of_a_copied_subtree_is_still_ingested() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = started_with_day_page(rt, DAY_PAGE_WITH_KID_AND_KEEPER).await;
        wait_for_row(&env, KID).await;
        save_and_settle(&env, "Overview.org", OVERVIEW_WITH_CHILD).await;

        save_and_settle(
            &env,
            "DayPage.org",
            &DAY_PAGE_WITH_KID_AND_KEEPER.replace("** child line", "** child edited"),
        )
        .await;
        assert_eq!(ingest_refusals(&env), Vec::<String>::new());
        assert_eq!(column_of(&env, KID, "content").await, "child edited");

        env.stop_app().await.expect("stop_app");
    });
}

const JOURNALS_ORG: &str = "#+TITLE: Journals\n#+ID: journals\n";

const JOURNAL_DAY_ORG: &str = "\
#+ID: day-0116
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
** child line
:PROPERTIES:
:ID: bulk-0-0-kid
:END:
";

/// The journal shape of the same: a day page's heading is pasted into
/// `Journals.org`, the file of the page the day page sits under.
#[test]
fn a_journal_day_page_whose_heading_is_copied_into_journals_is_still_ingested() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = TestEnvironment::new(rt).expect("TestEnvironment::new");
        env.set_enable_loro(false);
        env.write_org_file("Journals.org", JOURNALS_ORG)
            .await
            .expect("write Journals.org");
        env.write_org_file("Journals/2026-01-16.org", JOURNAL_DAY_ORG)
            .await
            .expect("write the day file");
        env.start_app(true).await.expect("start_app");
        wait_for_row(&env, KID).await;

        let copy = JOURNAL_DAY_ORG.trim_start_matches("#+ID: day-0116\n");
        save_and_settle(&env, "Journals.org", &format!("{JOURNALS_ORG}{copy}")).await;

        save_and_settle(
            &env,
            "Journals/2026-01-16.org",
            &JOURNAL_DAY_ORG.replace("** child line", "** child edited"),
        )
        .await;
        assert_eq!(ingest_refusals(&env), Vec::<String>::new());
        assert_eq!(column_of(&env, KID, "content").await, "child edited");
        let journals = read_file(&env, "Journals.org").await;
        assert_eq!(journals.matches("** child line\n").count(), 1, "{journals}");

        env.stop_app().await.expect("stop_app");
    });
}

async fn rows_titled(env: &TestEnvironment, title: &str) -> usize {
    env.query_sql(&format!(
        "SELECT id FROM block_raw WHERE content = '{title}'"
    ))
    .await
    .expect("query block_raw content")
    .len()
}

async fn until_file(
    env: &TestEnvironment,
    name: &str,
    limit: Duration,
    is_right: impl Fn(&str) -> bool,
) {
    let what = format!("{name} as expected");
    holon_integration_tests::polling::wait_until(&what, limit, || async {
        let text = read_file(env, name).await;
        if is_right(&text) {
            holon_integration_tests::polling::Probe::Reached(())
        } else {
            holon_integration_tests::polling::Probe::NotYet(text)
        }
    })
    .await
    .unwrap_or_else(|hung| panic!("{hung}"));
}

/// The user deletes the child from the day page while another file holds a copy
/// of it, Holon is closed, and at the next start it cannot read that file.
async fn child_cut_and_copy_refused(rt: Arc<tokio::runtime::Runtime>) -> TestEnvironment {
    let mut env = started_with_day_page(rt, DAY_PAGE_WITH_KID_AND_KEEPER).await;
    wait_for_row(&env, KID).await;
    save_and_settle(&env, "Overview.org", OVERVIEW_WITH_CHILD).await;
    save_and_settle(&env, "DayPage.org", DAY_PAGE_KID_REMOVED).await;
    env.stop_app().await.expect("stop_app");
    env.write_org_file("Overview.org", OVERVIEW_WITH_CHILD_REFUSED)
        .await
        .expect("give Overview.org a page id Holon refuses");
    env.start_app(true).await.expect("restart");
    wait_for_row(&env, "block:day-keeps").await;
    let notices = file_sync_notices(&env);
    assert!(names_all(&notices, &["Overview.org"]), "{notices:?}");
    assert_eq!(
        read_file(&env, "Overview.org").await,
        OVERVIEW_WITH_CHILD_REFUSED,
        "Holon wrote into a file it cannot read"
    );
    assert_not_in_day_page(&env).await;
    env
}

async fn assert_not_in_day_page(env: &TestEnvironment) {
    let day = read_file(env, "DayPage.org").await;
    assert!(
        day.contains("* Day keeps this\n") && !day.contains("child line"),
        "{day}"
    );
}

fn condition_subjects(env: &TestEnvironment, kind: &str) -> Vec<String> {
    env.injector()
        .expect("injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>()
        .current()
        .into_iter()
        .filter(|c| c.reason.condition_kind() == kind)
        .map(|c| c.subject)
        .collect()
}

async fn condition_raised(env: &TestEnvironment, kind: &str) {
    holon_integration_tests::polling::wait_until(
        &format!("condition {kind} raised"),
        HANG,
        || async {
            if condition_subjects(env, kind).is_empty() {
                holon_integration_tests::polling::Probe::NotYet(format!("no {kind} condition"))
            } else {
                holon_integration_tests::polling::Probe::Reached(())
            }
        },
    )
    .await
    .unwrap_or_else(|hung| panic!("{hung}"));
}

/// A conflict file that a sync tool left beside a page is told and not read,
/// and the vault syncs.
#[test]
fn a_conflict_file_of_a_sync_tool_is_told_and_the_vault_syncs() {
    let rt = runtime();
    rt.clone().block_on(async move {
        const CONFLICT: &str = "DayPage.sync-conflict-20260101-000000-ABCDEFG.org";
        let mut env = TestEnvironment::new(rt).expect("TestEnvironment::new");
        env.set_enable_loro(false);
        for name in ["DayPage.org", CONFLICT] {
            env.write_org_file(name, DAY_PAGE_WITH_KID_AND_KEEPER)
                .await
                .unwrap_or_else(|e| panic!("write {name}: {e:#}"));
        }
        env.start_app(true).await.expect("start_app");
        wait_for_row(&env, KID).await;

        env.update_block_content(KID, "child edited in Holon")
            .await
            .expect("edit the child in Holon");
        eventually_on_disk(&env, "DayPage.org", "child edited in Holon").await;
        save_and_settle(&env, "DayPage.org", DAY_PAGE_KID_REMOVED).await;
        assert_eq!(count_rows(&env, KID).await, 0);
        assert_eq!(
            read_file(&env, CONFLICT).await,
            DAY_PAGE_WITH_KID_AND_KEEPER
        );
        let notices = file_sync_notices(&env);
        assert!(names_all(&notices, &[CONFLICT]), "{notices:?}");

        env.stop_app().await.expect("stop_app");
    });
}

/// A vault the app cannot watch says so, and still syncs: the vault is
/// ingested and Holon's edits reach its files. The in-memory twin of the
/// boot-step fault PBT's watch-registration fault.
#[test]
fn a_vault_that_cannot_be_watched_is_disclosed() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = TestEnvironment::new(rt).expect("TestEnvironment::new");
        env.set_enable_loro(false);
        env.write_org_file("DayPage.org", DAY_PAGE_WITH_KID_AND_KEEPER)
            .await
            .expect("write DayPage.org");
        holon_filesystem::crash_injection::arm_and_hold("arm_watcher");
        env.start_app(true).await.expect("start_app");
        condition_raised(&env, holon_conditions::FileSyncKind::NotWatched.name()).await;
        let not_watched =
            condition_subjects(&env, holon_conditions::FileSyncKind::NotWatched.name());
        assert_eq!(
            not_watched.len(),
            1,
            "the vault is not watched and nothing says so"
        );
        assert_eq!(
            count_rows(&env, "block:day-keeps").await,
            1,
            "the vault was not ingested"
        );
        env.create_block("unwatched-probe", "area-daypage", "probe")
            .await
            .expect("create a block");
        holon_integration_tests::polling::wait_for_file_condition(
            env.org_fs.as_ref(),
            &env.org_root().join("DayPage.org"),
            |content| content.contains("unwatched-probe"),
            HANG,
        )
        .await
        .unwrap_or_else(|hung| panic!("the new block was not written back: {hung}"));
        env.stop_app().await.expect("stop_app");
    });
}

const OVERVIEW_WITH_CHILD_REFUSED: &str = "\
#+TITLE: Overview
#+ID: doc:overview
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
** child line
:PROPERTIES:
:ID: bulk-0-0-kid
:END:
";

/// The deletion holds while the file with the copy cannot be read. When it can
/// be read again the copy lives on there, until the user deletes it there too.
#[test]
fn a_deletion_holds_while_the_file_of_the_copy_cannot_be_read() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = child_cut_and_copy_refused(rt).await;

        save_and_settle(&env, "Overview.org", OVERVIEW_WITH_CHILD).await;
        assert!(
            read_file(&env, "Overview.org")
                .await
                .contains("** child line\n")
        );
        assert_eq!(rows_titled(&env, "child line").await, 1);
        assert_not_in_day_page(&env).await;

        save_and_settle(&env, "Overview.org", OVERVIEW_COPY_WITHOUT_KID).await;
        until_file(&env, "Overview.org", HANG, |text| {
            text.contains("* Q1W  q9\n") && !text.contains("child line")
        })
        .await;
        assert_eq!(rows_titled(&env, "child line").await, 0);
        assert_not_in_day_page(&env).await;
        env.stop_app().await.expect("stop_app");
    });
}

/// The user deletes the file with the copy while Holon cannot read it: its page
/// goes, and its text is in a kept copy that a notice names.
#[test]
fn an_unread_file_the_user_deletes_is_kept_and_told() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = child_cut_and_copy_refused(rt).await;
        env.org_fs
            .remove_file(&env.org_root().join("Overview.org"))
            .expect("delete Overview.org");
        holon_integration_tests::polling::wait_until("a told copy", HANG, || async {
            let kept = copies(&env);
            if kept
                .iter()
                .any(|copy| copy.told && copy.text.contains("child line"))
            {
                holon_integration_tests::polling::Probe::Reached(())
            } else {
                holon_integration_tests::polling::Probe::NotYet(format!("{kept:?}"))
            }
        })
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
        env.settle().await;
        assert_eq!(rows_titled(&env, "child line").await, 0);
        assert_eq!(count_rows(&env, "block:overview").await, 0);
        assert!(!env.org_root().join("Overview.org").exists());
        assert_not_in_day_page(&env).await;
        env.stop_app().await.expect("stop_app");
    });
}

async fn all_rows(env: &TestEnvironment) -> Vec<String> {
    let rows = env
        .query_sql("SELECT id, parent_id, content FROM block_raw ORDER BY id")
        .await
        .expect("query block_raw");
    rows.iter()
        .map(|row| {
            let [id, parent, content] = ["id", "parent_id", "content"].map(|c| row.get(c));
            format!("{id:?} {parent:?} {content:?}")
        })
        .collect()
}

/// The whole vault cannot be opened at a start: Holon refuses to start and says
/// why. At the next start, with the vault open, no page and no line is gone.
fn a_closed_vault_refuses_the_start(loro: bool) {
    fn set_mode(folder: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode))
            .expect("set the mode of the vault");
    }

    const FILES: [&str; 2] = ["DayPage.org", "Notes.org"];
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = TestEnvironment::new(rt).expect("TestEnvironment::new");
        env.set_enable_loro(loro);
        for (name, text) in FILES
            .into_iter()
            .zip([DAY_PAGE_WITH_KID_AND_KEEPER, NOTES_ORG])
        {
            env.write_org_file(name, text).await.expect("write a page");
        }
        env.start_app(true).await.expect("start_app");
        for id in [KID, "block:day-keeps", "block:notes-1"] {
            wait_for_row(&env, id).await;
        }
        let rows_before = all_rows(&env).await;
        env.stop_app().await.expect("stop_app");
        let mut files_before = Vec::new();
        for name in FILES {
            files_before.push(read_file(&env, name).await);
        }

        let vault = env.org_root().to_path_buf();
        set_mode(&vault, 0o000);
        let is_closed = std::fs::read_dir(&vault).is_err();
        let started = env.start_app(true).await;
        set_mode(&vault, 0o755);
        assert!(is_closed, "premise: the mode does nothing");
        let reason = format!(
            "{:#}",
            started.expect_err("Holon started without its vault")
        );
        assert!(
            reason.contains("refusing to start")
                && reason.contains("Permission denied")
                && reason.contains(&*vault.to_string_lossy()),
            "{reason}"
        );

        env.start_app(true)
            .await
            .expect("start with the vault open");
        for id in [KID, "block:day-keeps", "block:notes-1"] {
            wait_for_row(&env, id).await;
        }
        let rows_after = all_rows(&env).await;
        let gone: Vec<_> = rows_before
            .iter()
            .filter(|row| !rows_after.contains(row))
            .collect();
        assert!(gone.is_empty(), "gone or changed: {gone:#?}");
        for (name, before) in FILES.into_iter().zip(files_before) {
            assert_eq!(read_file(&env, name).await, before, "{name}");
        }
        env.stop_app().await.expect("stop_app");
    });
}

#[test]
fn a_closed_vault_refuses_the_start_sqlonly() {
    a_closed_vault_refuses_the_start(false);
}

#[test]
fn a_closed_vault_refuses_the_start_loro() {
    a_closed_vault_refuses_the_start(true);
}

const NOTES_ORG: &str = "\
#+TITLE: Notes
#+ID: notes
* Note one
:PROPERTIES:
:ID: notes-1
:END:
";

/// Holon writes an edit to Notes.org and closes; the user restores the bytes
/// Holon read before the edit; the next boot reads the restore.
#[test]
fn a_restore_of_earlier_bytes_while_closed_is_read_at_boot() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = started_with_day_page(rt, DAY_PAGE_WITH_KEEPER).await;
        save_and_settle(&env, "Notes.org", NOTES_ORG).await;
        wait_for_row(&env, "block:notes-1").await;
        let read_before_the_edit = read_file(&env, "Notes.org").await;
        env.update_block_content("block:notes-1", "Note edited in Holon")
            .await
            .expect("edit notes-1 in Holon");
        eventually_on_disk(&env, "Notes.org", "Note edited in Holon").await;
        env.settle().await;
        env.stop_app().await.expect("stop_app");
        env.write_org_file("Notes.org", &read_before_the_edit)
            .await
            .expect("restore the earlier bytes while closed");
        env.start_app(true).await.expect("restart");
        wait_for_row(&env, "block:day-keeps").await;
        env.settle().await;
        assert_eq!(
            read_file(&env, "Notes.org").await,
            read_before_the_edit,
            "the boot wrote over the restore"
        );
        assert_eq!(
            column_of(&env, "block:notes-1", "content").await,
            "Note one",
            "the boot did not read the restore"
        );
        env.stop_app().await.expect("stop_app");
    });
}

/// Holon is killed just after it wrote an edit to Notes.org, and the user
/// restores the earlier bytes. Whether the kill came before Holon had recorded
/// its write is left to chance: the restore stands, or it is in a kept copy
/// that a notice names.
#[test]
fn a_restore_after_a_kill_stands_or_is_kept_and_told() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = started_with_day_page(rt, DAY_PAGE_WITH_KEEPER).await;
        save_and_settle(&env, "Notes.org", NOTES_ORG).await;
        wait_for_row(&env, "block:notes-1").await;
        let read_before_the_edit = read_file(&env, "Notes.org").await;
        env.update_block_content("block:notes-1", "Note edited in Holon")
            .await
            .expect("edit notes-1 in Holon");
        eventually_on_disk(&env, "Notes.org", "Note edited in Holon").await;
        env.kill_app().await.expect("kill_app");
        env.write_org_file("Notes.org", &read_before_the_edit)
            .await
            .expect("restore the earlier bytes while closed");
        env.start_app(true).await.expect("restart");
        wait_for_row(&env, "block:day-keeps").await;
        let title = column_of(&env, "block:notes-1", "content").await;
        until_file(&env, "Notes.org", HANG, |text| {
            text.contains(&format!("* {title}\n"))
        })
        .await;
        if title != "Note one" {
            assert_eq!(title, "Note edited in Holon");
            let kept = copies(&env);
            assert!(
                kept.iter()
                    .any(|copy| copy.told && copy.text.contains("* Note one\n")),
                "the restored text is in no told copy: {kept:?}"
            );
        }
        env.stop_app().await.expect("stop_app");
    });
}

const NOTES_WITH_A_COPY: &str = "\
#+TITLE: Notes
#+ID: notes
* Note one
:PROPERTIES:
:ID: notes-1
:END:
* Q1W  q9
:PROPERTIES:
:ID: bulk-0-0
:END:
";

/// Notes.org is read, the user pastes a copy of a DayPage block into it, and
/// Holon edits a Notes.org block. While Holon is closed the user restores the
/// bytes from before the paste. The next boot reads them.
#[test]
fn a_restore_of_pre_paste_bytes_while_closed_is_read_at_boot() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let mut env = started_with_day_page(rt, DAY_PAGE_WITH_KEEPER).await;
        save_and_settle(&env, "Notes.org", NOTES_ORG).await;
        wait_for_row(&env, "block:notes-1").await;
        let before_the_paste = read_file(&env, "Notes.org").await;
        save_and_settle(&env, "Notes.org", NOTES_WITH_A_COPY).await;
        env.update_block_content("block:notes-1", "Note edited in Holon")
            .await
            .expect("edit notes-1 in Holon");
        eventually_on_disk(&env, "Notes.org", "Note edited in Holon").await;
        env.settle().await;
        env.stop_app().await.expect("stop_app");
        env.write_org_file("Notes.org", &before_the_paste)
            .await
            .expect("restore the bytes from before the paste");
        env.start_app(true).await.expect("restart");
        wait_for_row(&env, "block:day-keeps").await;
        env.settle().await;
        assert_eq!(
            column_of(&env, "block:notes-1", "content").await,
            "Note one",
            "the boot did not read the restore"
        );
        assert_eq!(
            read_file(&env, "Notes.org").await,
            before_the_paste,
            "the boot wrote over the restore"
        );
        env.stop_app().await.expect("stop_app");
    });
}
