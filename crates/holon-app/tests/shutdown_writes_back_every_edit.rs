//! A session's shutdown leaves every acknowledged edit on disk, and the next
//! writer — with a DB of its own — keeps it.
//!
//! The write-back loop lets shutdown win over its backlog, so a shutdown that
//! did not first wait for the write-back chain left an edit in `.loro` but not
//! in its org file. The next boot with a fresh DB (a DB drop, `holon-mcp` on
//! `:memory:`, a hand-over between builds) then ingested the stale file and
//! deleted the edit from Loro (bugfunnel
//! `2026-09-29-a-fresh-db-boot-deletes-an-edit-whose-write-back-shutdown-dropped`).
//!
//! @pbt kind harness
//! @pbt covers shutdown-flushes-writeback — `shutdown_session` returns only
//! after the org write-back wrote every edit, so a hand-over to a fresh DB
//! loses nothing

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_core::storage::types::StorageEntity;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::HooksConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_loro::LoroBackend;
use holon_loro::LoroDocument;

pub(crate) const VAULT_ORG: &str = "\
* Hand-over page
:PROPERTIES:
:ID: hand-over-page
:END:
";

pub(crate) struct Booted {
    pub(crate) engine: Arc<holon::api::BackendEngine>,
    pub(crate) injector: fluxdi::Injector,
    _session: Arc<holon_frontend::FrontendSession>,
}

/// One state dir (DB + config) per session, as each build keeps its own DB.
async fn boot(vault: &Path, state: &Path) -> Booted {
    boot_with(vault, state, HolonConfig::default()).await
}

async fn boot_with(vault: &Path, state: &Path, config: HolonConfig) -> Booted {
    boot_over(vault, state, config, |_| {}).await
}

pub(crate) async fn boot_over(
    vault: &Path,
    state: &Path,
    config: HolonConfig,
    overrides: impl FnOnce(&fluxdi::Injector) + Send + 'static,
) -> Booted {
    let holon_config = HolonConfig {
        db_path: Some(state.join("holon.db")),
        vault: VaultConfig {
            root: Some(vault.to_path_buf()),
        },
        ..config
    };
    let (session, engine, injector) = crate::isolated_boot::new_from_config_with_di(
        holon_config,
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            std::sync::Arc::new(holon_api::SystemClock),
        ),
        state.to_path_buf(),
        HashSet::new(),
        std::sync::Arc::new(holon_conditions::ConditionBus::new()),
        |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            overrides(injector);
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the shared wiring boots a session");
    Booted {
        engine,
        injector,
        _session: session,
    }
}

pub(crate) async fn create_block(engine: &holon::api::BackendEngine, bare_id: &str) {
    create_block_under(engine, "hand-over-page", bare_id).await;
}

pub(crate) async fn create_block_under(
    engine: &holon::api::BackendEngine,
    parent: &str,
    bare_id: &str,
) {
    let mut params: StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String(format!("block:{bare_id}")));
    params.insert("parent_id".into(), Value::String(format!("block:{parent}")));
    params.insert("content".into(), Value::String(bare_id.to_string()));
    engine
        .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::User)
        .await
        .unwrap_or_else(|e| panic!("creating `{bare_id}`: {e}"));
}

async fn snapshot_holds(vault: &Path, bare_id: &str) -> bool {
    let path = vault.join(".loro").join(holon_loro::GLOBAL_SNAPSHOT_NAME);
    let doc = LoroDocument::load_from_file(&path, "probe".to_string())
        .unwrap_or_else(|e| panic!("the snapshot at {} does not load: {e:#}", path.display()));
    LoroBackend::from_document(Arc::new(doc), std::sync::Arc::new(holon_api::SystemClock))
        .resolve_to_tree_id(&format!("block:{bare_id}"))
        .await
        .is_some()
}

pub(crate) fn page_file(vault: &Path) -> String {
    std::fs::read_to_string(vault.join("page.org")).expect("read the page file")
}

/// Not a property test: the drawn counts, lengths and pauses are in
/// `file_sync::post_write_command::tests`. This is the way from the
/// setting to the quit.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_waits_for_the_command_after_the_last_write() {
    let vault = tempfile::tempdir().expect("create the vault dir");
    std::fs::write(vault.path().join("page.org"), VAULT_ORG).expect("write the vault page");
    let state = tempfile::tempdir().expect("state dir");
    let log = state.path().join("runs");
    let command = format!(
        "sleep 1; cp page.org '{state}/seen'; echo \"$HOLON_FILES\" >> '{log}'",
        state = state.path().display(),
        log = log.display()
    );
    let config = HolonConfig {
        hooks: HooksConfig {
            post_org_write: Some(command),
        },
        ..Default::default()
    };
    let session = boot_with(vault.path(), state.path(), config).await;
    create_block(&session.engine, "written-last").await;
    holon_app::shutdown_session(&session.injector)
        .await
        .expect("the session shuts down");

    let runs = std::fs::read_to_string(&log).expect("the command ran before the quit answered");
    assert!(runs.contains("page.org"), "{runs}");
    let seen = std::fs::read_to_string(state.path().join("seen")).expect("the copy of the run");
    assert!(
        seen.contains(":ID: written-last"),
        "no whole run after the last write:\n{seen}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_made_just_before_shutdown_survives_a_hand_over_to_a_fresh_db() {
    let vault = tempfile::tempdir().expect("create the vault dir");
    std::fs::write(vault.path().join("page.org"), VAULT_ORG).expect("write the vault page");
    let state_a = tempfile::tempdir().expect("state dir A");
    let state_b = tempfile::tempdir().expect("state dir B");

    // No settle between the edit and the shutdown: waiting for the write-back
    // is the shutdown's job, not the caller's.
    let a = boot(vault.path(), state_a.path()).await;
    create_block(&a.engine, "written-by-a").await;
    holon_app::shutdown_session(&a.injector)
        .await
        .expect("the first writer shuts down");

    assert!(
        page_file(vault.path()).contains(":ID: written-by-a"),
        "shutdown returned with an acknowledged edit missing from its org file:\n{}",
        page_file(vault.path())
    );

    let b = boot(vault.path(), state_b.path()).await;
    holon_app::shutdown_session(&b.injector)
        .await
        .expect("the next writer shuts down");

    assert!(
        snapshot_holds(vault.path(), "written-by-a").await,
        "the hand-over to a fresh DB deleted the first writer's edit from Loro"
    );
    assert!(
        page_file(vault.path()).contains(":ID: written-by-a"),
        "the hand-over to a fresh DB removed the first writer's edit from its org file:\n{}",
        page_file(vault.path())
    );
}

const TWO_LINES: &str = "\
* Hand-over page
:PROPERTIES:
:ID: hand-over-page
:END:
** The line that goes
:PROPERTIES:
:ID: line-that-goes
:END:
** The line that stays
:PROPERTIES:
:ID: line-that-stays
:END:
";

/// The ids of the two lines that the database holds.
async fn stored_lines(engine: &holon::api::BackendEngine) -> Vec<String> {
    let sql = "SELECT id FROM block_raw WHERE id LIKE 'block:line-that-%' ORDER BY id";
    let rows = engine.db_handle().query(sql, HashMap::new()).await;
    let rows = rows.expect("read the lines");
    rows.iter()
        .map(|row| {
            let id = row.get("id").and_then(|id| id.as_string());
            id.expect("a line has an id").to_string()
        })
        .collect()
}

async fn wait_for_line(engine: &holon::api::BackendEngine, id: &str) {
    for _ in 0..200 {
        if stored_lines(engine).await.iter().any(|line| line == id) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("`{id}` is not in the database after 10 s");
}

/// Each org file of the vault, the ones that Holon set aside included.
pub(crate) fn org_files(folder: &Path) -> Vec<(std::path::PathBuf, String)> {
    let entries = std::fs::read_dir(folder).expect("read the folder");
    entries
        .map(|entry| entry.expect("an entry").path())
        .flat_map(|path| {
            if path.is_dir() {
                org_files(&path)
            } else if path.extension().is_some_and(|e| e == "org") {
                let text = std::fs::read_to_string(&path).expect("read an org file");
                vec![(path, text)]
            } else {
                vec![]
            }
        })
        .collect()
}

fn assert_only_the_other_line(vault: &Path, when: &str) {
    let page = page_file(vault);
    assert!(
        page.contains("The line that stays") && page.contains(":ID: line-that-stays"),
        "{when}: the page file lost the line that nobody deleted:\n{page}"
    );
    for (path, text) in org_files(vault) {
        assert!(
            !text.contains("line that goes") && !text.contains("line-that-goes"),
            "{when}: the deleted line is in {}:\n{text}",
            path.display()
        );
    }
}

/// Deletes one of two lines in Holon and quits at once, then starts again with
/// the same database or with a fresh one.
async fn delete_a_line_and_quit(loro: bool, fresh_db: bool) {
    let form = format!("loro={loro} fresh_db={fresh_db}");
    let config = || HolonConfig {
        crdt: CrdtPreferences {
            enabled: Some(loro),
            ..Default::default()
        },
        ..Default::default()
    };
    let vault = tempfile::tempdir().expect("create the vault dir");
    std::fs::write(vault.path().join("page.org"), TWO_LINES).expect("write the vault page");
    let state_a = tempfile::tempdir().expect("state dir A");
    let state_b = tempfile::tempdir().expect("state dir B");

    let a = boot_with(vault.path(), state_a.path(), config()).await;
    wait_for_line(&a.engine, "block:line-that-goes").await;
    wait_for_line(&a.engine, "block:line-that-stays").await;
    let id = Value::String("block:line-that-goes".to_string());
    a.engine
        .execute_operation(
            &EntityName::new("block"),
            "delete",
            HashMap::from([("id".into(), id)]),
            OpOrigin::User,
        )
        .await
        .expect("delete the line");
    // No settle between the edit and the shutdown, as above.
    holon_app::shutdown_session(&a.injector)
        .await
        .expect("the first session shuts down");
    assert_only_the_other_line(vault.path(), &format!("{form}, after the quit"));
    drop(a);

    let state = if fresh_db { &state_b } else { &state_a };
    let b = boot_with(vault.path(), state.path(), config()).await;
    wait_for_line(&b.engine, "block:line-that-stays").await;
    assert_eq!(
        stored_lines(&b.engine).await,
        ["block:line-that-stays"],
        "{form}: the database after the next start"
    );
    holon_app::shutdown_session(&b.injector)
        .await
        .expect("the next session shuts down");
    assert_only_the_other_line(vault.path(), &format!("{form}, after the next start"));
    if loro {
        assert!(
            snapshot_holds(vault.path(), "line-that-stays").await
                && !snapshot_holds(vault.path(), "line-that-goes").await,
            "{form}: Loro holds not exactly the line that stays"
        );
    }
}

/// Not a property test: with Loro or without, the same database or a fresh
/// one, these are all the forms.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_deleted_just_before_shutdown_stays_deleted_with_loro() {
    delete_a_line_and_quit(true, false).await;
    delete_a_line_and_quit(true, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_deleted_just_before_shutdown_stays_deleted_without_loro() {
    delete_a_line_and_quit(false, false).await;
    delete_a_line_and_quit(false, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_write_back_fails_the_shutdown_by_name() {
    use std::os::unix::fs::PermissionsExt;

    let vault = tempfile::tempdir().expect("create the vault dir");
    let locked = vault.path().join("locked");
    std::fs::create_dir(&locked).expect("create the page's dir");
    std::fs::write(
        locked.join("locked.org"),
        "* Locked page\n:PROPERTIES:\n:ID: locked-page\n:END:\n",
    )
    .expect("write the locked page");
    let state = tempfile::tempdir().expect("state dir");

    let a = boot(vault.path(), state.path()).await;
    // The atomic write cannot create its temp file beside the page.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555))
        .expect("make the page's dir read-only");
    create_block_under(&a.engine, "locked-page", "refused-edit").await;
    // A later step of the shutdown fails too, and must not hide the refusal.
    a.injector
        .resolve::<holon_api::lifecycle::SessionShutdown>()
        .spawn("watcher-that-never-ends", std::future::pending());
    let shut_down = holon_app::shutdown_session(&a.injector).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
        .expect("make the page's dir writable again");

    let on_disk = std::fs::read_to_string(locked.join("locked.org")).expect("read the page");
    assert!(
        !on_disk.contains("refused-edit"),
        "the write-back was not refused, so this test proves nothing:\n{on_disk}"
    );
    let err = match shut_down {
        Ok(()) => panic!(
            "shutdown returned Ok with an acknowledged edit in the store but not in \
             locked/locked.org: a refused write-back was counted as written"
        ),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("locked.org") && err.contains("Permission denied"),
        "the shutdown error must name the document not written and why: {err}"
    );
    assert!(
        err.contains("watcher-that-never-ends"),
        "the shutdown error must also name the watcher that did not stop: {err}"
    );
}

/// Not a property test: the drawn exit codes are in
/// `file_sync::post_write_command::tests`. This is the way from a failed
/// command to the notices of a running Holon.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_command_reaches_the_notices_and_a_good_run_ends_it() {
    let vault = tempfile::tempdir().expect("create the vault dir");
    std::fs::write(vault.path().join("page.org"), VAULT_ORG).expect("write the vault page");
    let state = tempfile::tempdir().expect("state dir");
    let good = state.path().join("good");
    let command = format!(
        "[ -e '{}' ] || {{ echo no such luck >&2; exit 7; }}",
        good.display()
    );
    let config = HolonConfig {
        hooks: HooksConfig {
            post_org_write: Some(command),
        },
        ..Default::default()
    };
    let session = boot_with(vault.path(), state.path(), config).await;
    let bus = session
        .injector
        .resolve::<Arc<holon_conditions::ConditionBus>>();
    let notices = async |wanted: usize| {
        let mut seen = Vec::new();
        for _ in 0..200 {
            seen = bus
                .current()
                .into_iter()
                .filter(|c| c.reason.condition_kind() == "post-write-command-failed")
                .map(|c| format!("{:?}", c.reason))
                .collect::<Vec<_>>();
            if seen.len() == wanted {
                return seen;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("wanted {wanted} notices of the command, there are {seen:?}");
    };

    create_block(&session.engine, "one").await;
    let failed = notices(1).await;
    assert!(
        failed[0].contains("exit status: 7") && failed[0].contains("no such luck"),
        "{failed:?}"
    );
    std::fs::write(&good, "").expect("let the command succeed");
    create_block(&session.engine, "two").await;
    notices(0).await;
    holon_app::shutdown_session(&session.injector)
        .await
        .expect("the session shuts down");
}
