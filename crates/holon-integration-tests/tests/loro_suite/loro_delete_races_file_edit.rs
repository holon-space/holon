//! A block deleted or moved in Holon while an external editor saves the same
//! file with an edit to ANOTHER block, before the write-back that carries the
//! Holon change has landed. The saved file then still holds the block where
//! the Loro tree no longer does. The vault must converge: the edit reaches the
//! store, the Holon change stands, and the write-back carries it to disk.
//! When the editor also changed the block Holon deleted — its text or only a
//! property — the block lives on with the editor's change, and a notice names
//! its page. An edit of a block Holon moved lands at the block's new place.
//!
//! @pbt kind harness
//! @pbt covers delete-races-file-edit — a Holon delete or move racing an
//! external edit of the same file loses neither the edit nor the Holon change

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use holon_api::Value;
use holon_conditions::FileSyncKind;
use holon_conditions::FileSyncNotice;
use holon_integration_tests::TestEnvironment;

use crate::boot_suite::kept_copies;
use crate::boot_suite::kept_copies::names_page;

const VAULT: &str = "* Alpha
:PROPERTIES:
:ID: d91-alpha
:END:
* Beta
:PROPERTIES:
:ID: d91-beta
:END:
* Gamma
:PROPERTIES:
:ID: d91-gamma
:END:
";

#[derive(Debug, Clone, Copy)]
enum HolonChange {
    DeleteBeta,
    IndentBetaUnderAlpha,
}

/// What the editor's save changes on Beta, the block Holon changed.
#[derive(Debug, Clone, Copy, PartialEq)]
enum BetaEdit {
    Untouched,
    Content,
    PropertyOnly,
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
    )
}

/// A file whose ingest keeps the sync loop busy while the race is staged
/// behind it.
fn bulk_file() -> String {
    (0..200)
        .map(|i| format!("* bulk {i}\n:PROPERTIES:\n:ID: d91-bulk-{i}\n:END:\n"))
        .collect()
}

async fn row(env: &TestEnvironment, id: &str) -> Option<(String, String)> {
    let rows = env
        .query_sql(&format!(
            "SELECT content, parent_id FROM block_raw WHERE id = '{id}'"
        ))
        .await
        .expect("query block_raw");
    rows.first().map(|r| {
        let column = |name: &str| {
            r.get(name)
                .and_then(|v| v.as_string())
                .unwrap_or_else(|| panic!("{name} column of {id}"))
                .to_string()
        };
        (column("content"), column("parent_id"))
    })
}

async fn properties(env: &TestEnvironment, id: &str) -> HashMap<String, Value> {
    let sql = format!("SELECT properties FROM block_raw WHERE id = '{id}'");
    let rows = env.query_sql(&sql).await.expect("query block_raw");
    match rows.first().and_then(|row| row.get("properties")) {
        Some(Value::Object(bag)) => bag.clone().into_iter().collect(),
        None | Some(Value::Null) => HashMap::new(),
        other => panic!("`properties` is not an object: {other:?}"),
    }
}

/// Whether the store holds the owner that the editor gave Beta, and only then.
/// A key keeps the case of the file.
fn owner_right(properties: &HashMap<String, Value>, beta_edit: BetaEdit) -> bool {
    let owner = properties.get("OWNER").and_then(|v| v.as_string());
    owner == (beta_edit == BetaEdit::PropertyOnly).then_some("editor")
}

/// The notices that Holon chose between two changes on the page of vault.org.
fn told_overruled(env: &TestEnvironment) -> Vec<FileSyncNotice> {
    let mut notices = kept_copies::file_sync_notices(env);
    notices.retain(|n| n.kind == FileSyncKind::Overruled && names_page(n, "vault"));
    notices
}

async fn disk(env: &TestEnvironment, path: &std::path::Path) -> String {
    holon_filesystem::FileSystem::read_to_string(env.org_fs.as_ref(), path)
        .await
        .expect("read vault.org")
}

#[test]
fn a_delete_racing_an_external_edit_of_the_same_file_converges() {
    let rt = runtime();
    rt.clone().block_on(holon_change_races_edit(
        rt,
        HolonChange::DeleteBeta,
        BetaEdit::Untouched,
    ));
}

#[test]
fn a_delete_racing_an_external_edit_of_the_deleted_block_discloses_the_lost_text() {
    let rt = runtime();
    rt.clone().block_on(holon_change_races_edit(
        rt,
        HolonChange::DeleteBeta,
        BetaEdit::Content,
    ));
}

#[test]
fn a_delete_racing_a_property_only_edit_of_the_deleted_block_discloses_the_lost_text() {
    let rt = runtime();
    rt.clone().block_on(holon_change_races_edit(
        rt,
        HolonChange::DeleteBeta,
        BetaEdit::PropertyOnly,
    ));
}

#[test]
fn a_move_racing_an_external_edit_of_the_same_file_converges() {
    let rt = runtime();
    rt.clone().block_on(holon_change_races_edit(
        rt,
        HolonChange::IndentBetaUnderAlpha,
        BetaEdit::Untouched,
    ));
}

#[test]
fn a_move_racing_an_external_edit_of_the_moved_block_keeps_both() {
    let rt = runtime();
    rt.clone().block_on(holon_change_races_edit(
        rt,
        HolonChange::IndentBetaUnderAlpha,
        BetaEdit::Content,
    ));
}

#[test]
fn a_move_racing_a_property_only_edit_of_the_moved_block_keeps_both() {
    let rt = runtime();
    rt.clone().block_on(holon_change_races_edit(
        rt,
        HolonChange::IndentBetaUnderAlpha,
        BetaEdit::PropertyOnly,
    ));
}

async fn holon_change_races_edit(
    runtime: Arc<tokio::runtime::Runtime>,
    change: HolonChange,
    beta_edit: BetaEdit,
) {
    holon_integration_tests::test_tracing::SpanCollector::global();
    let mut env = TestEnvironment::new(runtime).expect("TestEnvironment::new");
    assert!(env.loro_enabled(), "this race needs the Loro wiring");
    let path = env
        .write_org_file("vault.org", VAULT)
        .await
        .expect("write vault.org");
    env.start_app(true).await.expect("start_app");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while row(&env, "block:d91-gamma").await.is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the org scan never projected vault.org into SQL"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    env.settle().await;

    env.write_org_file("bulk.org", &bulk_file())
        .await
        .expect("write bulk.org");
    match change {
        HolonChange::DeleteBeta => env.delete_block("d91-beta").await.expect("delete Beta"),
        HolonChange::IndentBetaUnderAlpha => {
            env.execute_operation(
                "block",
                "move_block",
                HashMap::from([
                    ("id".to_string(), Value::String("block:d91-beta".into())),
                    (
                        "parent_id".to_string(),
                        Value::String("block:d91-alpha".into()),
                    ),
                ]),
            )
            .await
            .expect("move Beta under Alpha");
        }
    }
    let before = disk(&env, &path).await;
    assert!(
        before.contains("\n* Beta"),
        "the race was not staged: the write-back carried the {change:?} before the editor \
         saved:\n{before}"
    );
    let mut edited = before.replacen("* Alpha", "* Alpha edited outside", 1);
    assert_ne!(edited, before, "the editor's change must touch Alpha");
    let beta_marker = match beta_edit {
        BetaEdit::Untouched => None,
        BetaEdit::Content => {
            edited = edited.replacen("\n* Beta", "\n* Beta edited outside", 1);
            Some("* Beta edited outside")
        }
        BetaEdit::PropertyOnly => {
            edited = edited.replacen(":ID: d91-beta\n", ":ID: d91-beta\n:OWNER: editor\n", 1);
            Some(":OWNER: editor")
        }
    };
    if let Some(marker) = beta_marker {
        assert!(edited.contains(marker), "the editor must edit Beta");
    }
    let beta_text = match beta_edit {
        BetaEdit::Content => "Beta edited outside",
        BetaEdit::Untouched | BetaEdit::PropertyOnly => "Beta",
    };
    // The file's words on a line that Holon deleted win over the deletion.
    let lives_on = matches!(change, HolonChange::DeleteBeta) && beta_marker.is_some();
    let stars = match change {
        HolonChange::DeleteBeta => "*",
        HolonChange::IndentBetaUnderAlpha => "**",
    };
    env.write_org_file("vault.org", &edited)
        .await
        .expect("the editor saves vault.org");

    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let alpha = row(&env, "block:d91-alpha").await;
        let beta = row(&env, "block:d91-beta").await;
        let on_disk = disk(&env, &path).await;
        let edit_landed = alpha.as_ref().map(|(c, _)| c.as_str()) == Some("Alpha edited outside")
            && on_disk.contains("* Alpha edited outside");
        let on_the_page = beta.as_ref().is_some_and(|(content, parent)| {
            let below_alpha = parent == "block:d91-alpha";
            content == beta_text && below_alpha == (stars == "**")
        }) && on_disk.contains(&format!("\n{stars} {beta_text}\n"))
            && beta_marker.is_none_or(|marker| on_disk.contains(marker));
        let beta_bag = properties(&env, "block:d91-beta").await;
        let change_stands = match change {
            HolonChange::DeleteBeta if !lives_on => beta.is_none() && !on_disk.contains("d91-beta"),
            HolonChange::DeleteBeta | HolonChange::IndentBetaUnderAlpha => {
                on_the_page && owner_right(&beta_bag, beta_edit)
            }
        };
        let told = told_overruled(&env);
        let disclosure_right = told.is_empty() != lives_on;
        if edit_landed && change_stands && disclosure_right {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the vault did not converge after the race with a {change:?}: Alpha in the store \
             {alpha:?} (want the editor's text), Beta in the store {beta:?} with the properties \
             {beta_bag:?} (want it back: {lives_on}), the notices about it {told:?}, vault.org on \
             disk:\n{on_disk}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let copies = kept_copies::copies(&env);
    assert!(
        copies.is_empty(),
        "all of the editor's words are on the page, and copies are there: {copies:?}"
    );
    if !lives_on {
        return;
    }
    env.settle().await;
    let before = disk(&env, &path).await;
    env.stop_app().await.expect("stop_app");
    env.start_app(true).await.expect("restart");
    env.settle().await;
    let beta = row(&env, "block:d91-beta").await;
    assert_eq!(
        beta.map(|(content, _)| content).as_deref(),
        Some(beta_text),
        "Beta must live on after a restart"
    );
    let beta_bag = properties(&env, "block:d91-beta").await;
    assert!(
        owner_right(&beta_bag, beta_edit),
        "the owner that the editor gave Beta must stay after a restart: {beta_bag:?}"
    );
    assert_eq!(
        disk(&env, &path).await,
        before,
        "a restart changed vault.org"
    );
}

const PARENT_VAULT: &str = "* Alpha
:PROPERTIES:
:ID: d92-alpha
:END:
** Child
:PROPERTIES:
:ID: d92-child
:END:
* Gamma
:PROPERTIES:
:ID: d92-gamma
:END:
";

/// Holon deletes a parent and keeps its child, and the editor saves the file
/// that still holds the child, edited, under that parent. The child stays live
/// in Holon, the parent stays deleted, the editor's other edit lands, and the
/// child's lost edit is disclosed as overruled by a move, not by a delete.
#[test]
#[ignore = "D97 write-back state machine: per-block classification needs the bound base; round-4 rule mislabels a kept child as Deleted"]
fn a_parent_delete_keeping_its_child_racing_an_external_edit_keeps_the_child() {
    let rt = runtime();
    rt.clone().block_on(async move {
        holon_integration_tests::test_tracing::SpanCollector::global();
        let env = TestEnvironment::new(rt).expect("TestEnvironment::new");
        assert!(env.loro_enabled(), "this race needs the Loro wiring");
        let path = env
            .write_org_file("vault.org", PARENT_VAULT)
            .await
            .expect("write vault.org");
        env.start_app(true).await.expect("start_app");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while row(&env, "block:d92-gamma").await.is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the org scan never projected vault.org into SQL"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        env.settle().await;
        let doc = row(&env, "block:d92-alpha").await.expect("Alpha row").1;

        env.write_org_file("bulk.org", &bulk_file())
            .await
            .expect("write bulk.org");
        env.execute_operation(
            "block",
            "delete_keep_children",
            HashMap::from([("id".to_string(), Value::String("block:d92-alpha".into()))]),
        )
        .await
        .expect("delete Alpha, keep Child");
        let before = disk(&env, &path).await;
        assert!(
            before.contains("* Alpha\n") && before.contains("** Child\n"),
            "the race was not staged: the write-back carried the delete before the editor \
             saved:\n{before}"
        );
        let edited = before
            .replacen("* Gamma", "* Gamma edited outside", 1)
            .replacen("** Child", "** Child edited outside", 1);
        env.write_org_file("vault.org", &edited)
            .await
            .expect("the editor saves vault.org");

        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let alpha = row(&env, "block:d92-alpha").await;
            let child = row(&env, "block:d92-child").await;
            let gamma = row(&env, "block:d92-gamma").await;
            let on_disk = disk(&env, &path).await;
            let disclosed = env
                .injector()
                .expect("injector")
                .resolve::<Arc<holon_conditions::ConditionBus>>()
                .current()
                .into_iter()
                .find_map(|c| match c.reason {
                    holon_conditions::ConditionKind::FileEditOverruled { change, .. }
                        if c.subject == "block:d92-child" =>
                    {
                        Some(change)
                    }
                    _ => None,
                });
            if disclosed == Some(holon_conditions::HolonChange::Moved)
                && gamma.as_ref().map(|(c, _)| c.as_str()) == Some("Gamma edited outside")
                && on_disk.contains("* Gamma edited outside")
                && alpha.is_none()
                && !on_disk.contains("d92-alpha")
                && child.as_ref().map(|(c, p)| (c.as_str(), p.as_str()))
                    == Some(("Child", doc.as_str()))
                && on_disk.contains("\n* Child\n")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the vault did not converge after a parent delete keeping its child raced an \
                 edit: Alpha {alpha:?} (want none), Child {child:?} (want under {doc}), Gamma \
                 {gamma:?} (want the editor's text), Child's lost edit disclosed as overruled by \
                 {disclosed:?} (want Moved), vault.org on disk:\n{on_disk}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
}

const DEMOTE_VAULT: &str = "* Alpha
:PROPERTIES:
:ID: d93-alpha
:END:
* Child
:PROPERTIES:
:ID: d93-child
:END:
* Gamma
:PROPERTIES:
:ID: d93-gamma
:END:
";

/// Holon deletes a root block, and the editor saves the file with another
/// root block demoted under it and a third block edited. The demoted block is
/// live in Holon and must not be re-parented under the deleted one: the ingest
/// lands the editor's other edit, the deleted block stays deleted, and the
/// demoted block stays at the root.
#[test]
fn a_demote_under_a_holon_deleted_parent_converges() {
    let rt = runtime();
    rt.clone().block_on(async move {
        holon_integration_tests::test_tracing::SpanCollector::global();
        let env = TestEnvironment::new(rt).expect("TestEnvironment::new");
        assert!(env.loro_enabled(), "this race needs the Loro wiring");
        let path = env
            .write_org_file("vault.org", DEMOTE_VAULT)
            .await
            .expect("write vault.org");
        env.start_app(true).await.expect("start_app");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while row(&env, "block:d93-gamma").await.is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the org scan never projected vault.org into SQL"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        env.settle().await;
        let doc = row(&env, "block:d93-alpha").await.expect("Alpha row").1;

        env.write_org_file("bulk.org", &bulk_file())
            .await
            .expect("write bulk.org");
        env.execute_operation(
            "block",
            "delete",
            HashMap::from([("id".to_string(), Value::String("block:d93-alpha".into()))]),
        )
        .await
        .expect("delete Alpha");
        let before = disk(&env, &path).await;
        assert!(
            before.contains("d93-alpha"),
            "the race was not staged: the write-back carried the delete before the editor \
             saved:\n{before}"
        );
        let edited = before
            .replacen("* Gamma", "* Gamma edited outside", 1)
            .replacen("* Child", "** Child", 1);
        assert!(
            edited.contains("** Child\n"),
            "the editor must demote Child"
        );
        env.write_org_file("vault.org", &edited)
            .await
            .expect("the editor saves vault.org");

        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let alpha = row(&env, "block:d93-alpha").await;
            let child = row(&env, "block:d93-child").await;
            let gamma = row(&env, "block:d93-gamma").await;
            let on_disk = disk(&env, &path).await;
            if gamma.as_ref().map(|(c, _)| c.as_str()) == Some("Gamma edited outside")
                && on_disk.contains("* Gamma edited outside")
                && alpha.is_none()
                && !on_disk.contains("d93-alpha")
                && child.as_ref().map(|(c, p)| (c.as_str(), p.as_str()))
                    == Some(("Child", doc.as_str()))
                && on_disk.contains("\n* Child\n")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the vault did not converge after a demote under a Holon-deleted parent raced \
                 the delete: Alpha {alpha:?} (want none), Child {child:?} (want under {doc}), \
                 Gamma {gamma:?} (want the editor's text), vault.org on disk:\n{on_disk}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
}

/// Holon deletes Beta and the write-back removes it from the file. The app
/// restarts, so the base is seeded from the store, which cannot hold Beta. An
/// editor then restores the file with Beta still in it and Alpha edited. The
/// edit lands and Beta stays deleted.
#[test]
#[ignore = "D97 write-back state machine Inc 2 (A11): seed-from-store path does not ask ever_seen"]
fn a_restart_then_a_file_still_holding_a_holon_deleted_block_keeps_it_deleted() {
    let rt = runtime();
    rt.clone().block_on(async move {
        holon_integration_tests::test_tracing::SpanCollector::global();
        let mut env = TestEnvironment::new(rt).expect("TestEnvironment::new");
        assert!(env.loro_enabled(), "this hole needs the Loro wiring");
        let path = env
            .write_org_file("vault.org", VAULT)
            .await
            .expect("write vault.org");
        env.start_app(true).await.expect("start_app");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while row(&env, "block:d91-gamma").await.is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the org scan never projected vault.org into SQL"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        env.settle().await;
        let with_beta = disk(&env, &path).await;

        env.delete_block("d91-beta").await.expect("delete Beta");
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while disk(&env, &path).await.contains("d91-beta") {
            assert!(
                std::time::Instant::now() < deadline,
                "the write-back never removed Beta from vault.org"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        env.settle().await;

        env.stop_app().await.expect("stop_app");
        let restored = with_beta.replacen("* Alpha", "* Alpha edited outside", 1);
        assert_ne!(restored, with_beta, "the editor must touch Alpha");
        env.write_org_file("vault.org", &restored)
            .await
            .expect("the editor restores vault.org");
        env.start_app(true).await.expect("restart");

        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let alpha = row(&env, "block:d91-alpha").await;
            if alpha.as_ref().map(|(c, _)| c.as_str()) == Some("Alpha edited outside") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the editor's edit never reached the store: Alpha {alpha:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        env.settle().await;
        let beta = row(&env, "block:d91-beta").await;
        let on_disk = disk(&env, &path).await;
        assert!(
            beta.is_none() && !on_disk.contains("d91-beta"),
            "Beta, deleted in Holon, was resurrected by a file that still held it after a \
             restart: Beta in the store {beta:?}, vault.org on disk:\n{on_disk}"
        );
    });
}
