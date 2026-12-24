//! A quit does all its steps after a background task failed, and its
//! error names each failure.
//!
//! The input space is small and listed, so nothing is drawn at random: each
//! failure of a background task (a panic in a task of a share, a watcher that
//! never ends) with and without the other, a failed checkpoint, a failed close
//! of the database, typed text that neither the store nor a file takes, all of
//! these at once, and a kill. The release of the vault
//! lock can fail too; no test makes it fail.
//! Each has its own test because the quit waits its whole write-back budget for
//! the edit that no projection pass reads.
//!
//! @pbt kind harness
//! @pbt covers quit-after-a-failed-task — an edit that only the quit's
//! checkpoint saves is there after a restart, the vault is free, and typed
//! text that the store refuses is in its file or in the error

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_api::block::BlockContent;
use holon_api::lifecycle::SessionShutdown;
use holon_api::repository::CoreOperations;
use holon_core::storage::types::StorageEntity;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_loro::DocScope;
use holon_loro::LoroBackend;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::LoroSyncControllerHandle;
use holon_loro::iroh_advertiser::ALPN_PREFIX;
use holon_loro::iroh_sync_adapter::create_endpoint;
use holon_loro::iroh_sync_adapter::make_alpn;
use holon_loro::loro_share_backend::LoroShareBackend;
use holon_loro::share_credentials::ShareCredentials;
use holon_orgmode::OrgSyncIdleSignal;

use crate::close_keeps_typed_text::UNSAVED_FILE;
use crate::close_keeps_typed_text::type_text;
use crate::close_keeps_typed_text::unsaved_texts;

const VAULT_ORG: &str = "\
* Quit page
:PROPERTIES:
:ID: quit-page
:END:
";
const PAGE: &str = "block:quit-page";
const SHARED: &str = "block:shared-by-quit";
const EDIT: &str = "block:unread-edit";
const STUCK: &str = "watcher-that-never-ends";
const REFUSED: &str = "typed into a block that is not there";

struct Booted {
    engine: Arc<holon::api::BackendEngine>,
    injector: fluxdi::Injector,
    session: Arc<holon_frontend::FrontendSession>,
}

async fn boot(vault: &Path, state: &Path) -> anyhow::Result<Booted> {
    let credentials = Arc::new(ShareCredentials::in_memory(&state.to_string_lossy()));
    let (session, engine, injector) = crate::isolated_boot::new_from_config_with_di(
        HolonConfig {
            db_path: Some(state.join("holon.db")),
            vault: VaultConfig {
                root: Some(vault.to_path_buf()),
            },
            ..Default::default()
        },
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            Arc::new(holon_api::SystemClock),
        ),
        state.to_path_buf(),
        HashSet::new(),
        Arc::new(holon_conditions::ConditionBus::new()),
        move |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            injector.override_provider::<ShareCredentials>(fluxdi::Provider::root(move |_| {
                credentials.clone()
            }));
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await?;
    Ok(Booted {
        engine,
        injector,
        session,
    })
}

async fn user_op(
    engine: &holon::api::BackendEngine,
    entity: &str,
    op: &str,
    params: &[(&str, &str)],
) -> Option<Value> {
    let params: StorageEntity = params
        .iter()
        .map(|(k, v)| ((*k).into(), Value::String((*v).to_string())))
        .collect::<HashMap<_, _>>();
    engine
        .execute_operation(&EntityName::new(entity), op, params, OpOrigin::User)
        .await
        .unwrap_or_else(|e| panic!("{entity}.{op}: {e:#}"))
        .response
}

/// Share a block and return the id of the share.
async fn share(engine: &holon::api::BackendEngine) -> String {
    user_op(
        engine,
        "block",
        "create",
        &[("id", SHARED), ("parent_id", PAGE), ("content", "shared")],
    )
    .await;
    let answer = user_op(
        engine,
        "tree",
        "share_subtree",
        &[("id", SHARED), ("retention", "none")],
    )
    .await
    .expect("a share answers with its ticket");
    let Value::String(answer) = answer else {
        panic!("the answer of a share is text: {answer:?}");
    };
    let answer: serde_json::Value = serde_json::from_str(&answer).expect("the answer is JSON");
    answer["shared_tree_id"]
        .as_str()
        .expect("the answer names the share")
        .to_string()
}

/// A dial of the served share `id` panics after it has connected.
async fn panic_in_a_task_of(injector: &fluxdi::Injector, id: &str) {
    let peer = create_endpoint(vec![make_alpn(ALPN_PREFIX, id)])
        .await
        .expect("the peer binds");
    let accepting = tokio::spawn({
        let peer = peer.clone();
        async move {
            peer.accept()
                .await
                .expect("the peer gets the dial")
                .await
                .expect("the dial connects")
        }
    });
    let shares = injector.resolve_async::<Arc<LoroShareBackend>>().await;
    shares
        .advertiser_for_test()
        .dial::<(), _, _>(id, peer.addr(), None, |_connection| async {
            panic!("planted: a share task fails")
        })
        .await
        .expect_err("the panic ends the dial");
    accepting.await.expect("the peer accepted the dial");
    peer.close().await;
}

/// Wait until the write-back has owed nothing for a second.
async fn writeback_is_quiet(injector: &fluxdi::Injector) {
    let idle = injector.resolve::<OrgSyncIdleSignal>();
    let mut quiet = 0;
    for _ in 0..600 {
        quiet = if idle.writeback_unsettled().is_empty() {
            quiet + 1
        } else {
            0
        };
        if quiet == 20 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!(
        "the write-back still owes: {:?}",
        idle.writeback_unsettled()
    );
}

/// An edit after the projection's last pass: the projection is cancelled
/// first, so from there on only the quit's checkpoint saves the document.
async fn edit_that_no_pass_reads(injector: &fluxdi::Injector) {
    // Settled, so the cancel meets no running pass that could still read the
    // edit.
    injector
        .resolve_async::<LoroSyncControllerHandle>()
        .await
        .wait_settled()
        .await
        .expect("the projection reads every edit so far");
    writeback_is_quiet(injector).await;
    injector.resolve::<SessionShutdown>().token().cancel();
    let doc = document(injector).await;
    LoroBackend::from_document(doc, Arc::new(holon_api::SystemClock))
        .create_block(
            EntityUri::parse(PAGE).expect("a block id"),
            BlockContent::text("unread edit"),
            Some(EntityUri::parse(EDIT).expect("a block id")),
        )
        .await
        .expect("make the edit");
    assert!(
        !saved(injector).await,
        "the edit was saved before the quit, so this case proves nothing"
    );
}

async fn document(injector: &fluxdi::Injector) -> Arc<LoroDocument> {
    injector
        .resolve::<LoroDocumentStore>()
        .get_doc(DocScope::Global)
        .await
        .expect("the document")
}

/// Whether the document on disk holds the edit.
async fn saved(injector: &fluxdi::Injector) -> bool {
    let (on_disk, _) = injector
        .resolve::<LoroDocumentStore>()
        .read_persisted(DocScope::Global)
        .await
        .expect("read the saved document");
    holds(&LoroDocument::from_existing(Arc::new(on_disk), "saved"))
}

fn holds(doc: &LoroDocument) -> bool {
    let id = EntityUri::parse(EDIT).expect("a block id");
    doc.find_by_stable_id(id.id())
        .expect("look the edit up")
        .is_some()
}

/// The quit saves the edit, frees the vault and names each failure.
async fn quit_saves_and_frees(panics: bool, sticks: bool) {
    let vault = tempfile::tempdir().expect("create the vault dir");
    std::fs::write(vault.path().join("page.org"), VAULT_ORG).expect("write the vault page");
    let state = tempfile::tempdir().expect("state dir");

    let first = boot(vault.path(), state.path())
        .await
        .expect("the first boot");
    let share = share(&first.engine).await;
    if panics {
        panic_in_a_task_of(&first.injector, &share).await;
    }
    if sticks {
        first
            .injector
            .resolve::<SessionShutdown>()
            .spawn(STUCK, std::future::pending());
    }
    edit_that_no_pass_reads(&first.injector).await;
    let quit = holon_app::shutdown_session(&first.injector).await;

    let mut violations = Vec::new();
    if !saved(&first.injector).await {
        violations.push("the quit lost the edit".to_string());
    }
    // `first` still holds its container, so only a released lock lets the next
    // session into the vault.
    match boot(vault.path(), state.path()).await {
        Err(e) => violations.push(format!("the next session does not boot: {e:#}")),
        Ok(second) => {
            if !holds(&*document(&second.injector).await) {
                violations.push("the next session does not show the edit".to_string());
            }
            holon_app::shutdown_session(&second.injector)
                .await
                .expect("the next session quits");
        }
    }
    let error = quit.err().map(|e| format!("{e:#}")).unwrap_or_default();
    let named = [share.as_str(), "panicked", STUCK].map(|name| error.contains(name));
    if named != [panics, panics, sticks] || error.is_empty() != (!panics && !sticks) {
        violations.push(format!("the quit answers {error:?}"));
    }
    drop(first);
    assert!(violations.is_empty(), "{violations:#?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_without_a_failure_saves_the_edit() {
    quit_saves_and_frees(false, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_after_a_stuck_watcher_saves_the_edit() {
    quit_saves_and_frees(false, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_after_a_panic_in_a_share_task_saves_the_edit() {
    quit_saves_and_frees(true, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_after_both_failures_saves_the_edit() {
    quit_saves_and_frees(true, true).await;
}

/// What fails beside a panic in a share task.
#[derive(Default)]
struct Failing {
    watcher: bool,
    checkpoint: bool,
    close: bool,
    /// The place of the file for typed text is taken.
    typed_text_file: bool,
}

#[derive(PartialEq)]
enum End {
    Quit,
    #[cfg(feature = "crash-injection")]
    Kill,
}

/// Every step after a failed one still runs, and the error names exactly the
/// failed steps. A kill does the same without the checkpoint. Typed text that
/// the store refuses is in its file after the quit, or in the error when the
/// file cannot be written.
async fn later_steps_run(failing: Failing, end: End) {
    let vault = tempfile::tempdir().expect("create the vault dir");
    std::fs::write(vault.path().join("page.org"), VAULT_ORG).expect("write the vault page");
    let state = tempfile::tempdir().expect("state dir");
    let first = boot(vault.path(), state.path())
        .await
        .expect("the first boot");
    let share = share(&first.engine).await;
    panic_in_a_task_of(&first.injector, &share).await;
    if failing.watcher {
        first
            .injector
            .resolve::<SessionShutdown>()
            .spawn(STUCK, std::future::pending());
    }
    edit_that_no_pass_reads(&first.injector).await;
    let store = first.injector.resolve::<LoroDocumentStore>();
    let dir = store.storage_dir().to_path_buf();
    let aside = dir.with_extension("aside");
    if failing.checkpoint {
        std::fs::rename(&dir, &aside).expect("move the document folder away");
        std::fs::write(&dir, "a file in the way").expect("block the document folder");
    }
    if failing.close {
        first
            .engine
            .db_handle()
            .shutdown()
            .await
            .expect("close the database before the quit");
    }
    let unsaved = state.path().join(UNSAVED_FILE);
    if failing.typed_text_file {
        std::fs::create_dir(&unsaved).expect("take the place of the file");
    }
    let _refused =
        (end == End::Quit).then(|| type_text(&first.session, "block:never-made", "", REFUSED));
    let ending = async {
        match end {
            End::Quit => holon_app::shutdown_session(&first.injector).await,
            #[cfg(feature = "crash-injection")]
            End::Kill => holon_app::kill_session(&first.injector).await,
        }
    };
    let error = tokio::time::timeout(std::time::Duration::from_secs(90), ending)
        .await
        .expect("the session never ended: hung")
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default();

    let mut violations = Vec::new();
    if first.engine.db_handle().shutdown().await.is_ok() {
        violations.push("the database actor still runs".to_string());
    }
    if failing.checkpoint {
        std::fs::remove_file(&dir).expect("free the document folder");
        std::fs::rename(&aside, &dir).expect("move the document folder back");
    }
    if failing.typed_text_file {
        std::fs::remove_dir(&unsaved).expect("nothing is in the place of the file");
    }
    let texts: Vec<String> = unsaved_texts(&unsaved)
        .into_iter()
        .map(|text| text.value)
        .collect();
    let in_file: &[&str] = if end == End::Quit && !failing.typed_text_file {
        &[REFUSED]
    } else {
        &[]
    };
    if texts != in_file {
        violations.push(format!("the file has the typed texts {texts:?}"));
    }
    let kept = saved(&first.injector).await;
    if kept != (end == End::Quit && !failing.checkpoint) {
        violations.push(format!("the edit is saved: {kept}"));
    }
    match boot(vault.path(), state.path()).await {
        Err(e) => violations.push(format!("the next session does not boot: {e:#}")),
        Ok(second) => holon_app::shutdown_session(&second.injector)
            .await
            .expect("the next session quits"),
    }
    for (name, wanted) in [
        (share.as_str(), true),
        (STUCK, failing.watcher),
        ("checkpointing the Loro store failed", failing.checkpoint),
        ("Turso actor shutdown failed", failing.close),
        (REFUSED, failing.typed_text_file),
    ] {
        if error.contains(name) != wanted {
            violations.push(format!("the error names {name:?}: {}", !wanted));
        }
    }
    assert!(violations.is_empty(), "{violations:#?}\n{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_checkpoint_stops_no_later_step_of_the_quit() {
    let failing = Failing {
        checkpoint: true,
        ..Default::default()
    };
    later_steps_run(failing, End::Quit).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_database_close_stops_no_later_step_of_the_quit() {
    let failing = Failing {
        close: true,
        ..Default::default()
    };
    later_steps_run(failing, End::Quit).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_text_that_no_file_takes_stops_no_later_step_of_the_quit() {
    let failing = Failing {
        typed_text_file: true,
        ..Default::default()
    };
    later_steps_run(failing, End::Quit).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_names_every_failure_when_all_steps_fail() {
    let failing = Failing {
        watcher: true,
        checkpoint: true,
        close: true,
        typed_text_file: true,
    };
    later_steps_run(failing, End::Quit).await;
}

#[cfg(feature = "crash-injection")]
#[tokio::test(flavor = "multi_thread")]
async fn a_kill_after_failures_saves_nothing() {
    let failing = Failing {
        watcher: true,
        ..Default::default()
    };
    later_steps_run(failing, End::Kill).await;
}
