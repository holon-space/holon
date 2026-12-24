//! What a session leaves of its store when `shutdown_session` answers.
//!
//! @pbt kind harness
//! @pbt covers session-close-frees-store — the database actor of a session
//! that is shut down holds the store no longer, the next session boots on the
//! same file, and a close that fails is an error of the shutdown; an ended
//! session frees its database however it ends

use std::collections::HashMap;
use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use holon::api::BackendEngine;
use holon::di::SessionDatabase;
use holon::di::session_database::FREE_WITHIN;
use holon::storage::turso::TursoBackend;
use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_frontend::FrontendSession;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;

use crate::actor_end::ActorEnd;
use crate::actor_end::Hold;

const DB_FILE: &str = "holon.db";

const VAULT_ORG: &str = "\
* Store close page
:PROPERTIES:
:ID: store-close-page
:END:
";

struct Booted {
    injector: fluxdi::Injector,
    _session: Arc<FrontendSession>,
}

impl Booted {
    fn database(&self) -> SessionDatabase {
        holon_app::session_database(&self.injector).expect("a session on Turso")
    }

    async fn write(&self, edit: usize) {
        let params = HashMap::from([
            ("id".into(), Value::String(format!("block:edit-{edit}"))),
            (
                "parent_id".into(),
                Value::String("block:store-close-page".into()),
            ),
            ("content".into(), Value::String(format!("edit {edit}"))),
        ]);
        self.injector
            .resolve::<BackendEngine>()
            .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::User)
            .await
            .unwrap_or_else(|e| panic!("create edit {edit}: {e}"));
    }

    async fn stop(self) {
        let database = self.database();
        holon_app::shutdown_session(&self.injector)
            .await
            .expect("shut the session down");
        drop(self);
        freed(&database).await;
    }
}

async fn freed(database: &SessionDatabase) {
    database
        .freed(FREE_WITHIN)
        .await
        .unwrap_or_else(|e| panic!("{e:#}"));
}

async fn boot(vault: &Path, state: &Path) -> Booted {
    boot_on(vault, state, state.join(DB_FILE)).await
}

async fn boot_on(vault: &Path, state: &Path, database: PathBuf) -> Booted {
    let (session, _engine, injector) = crate::isolated_boot::new_from_config_with_di(
        HolonConfig {
            db_path: Some(database),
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
        |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the session boots");
    Booted {
        injector,
        _session: session,
    }
}

fn vault_with_page() -> tempfile::TempDir {
    let vault = tempfile::tempdir().expect("create the vault dir");
    std::fs::write(vault.path().join("page.org"), VAULT_ORG).expect("write the vault page");
    vault
}

/// With the slowest close there is: the database actor stands at its end.
#[test]
fn the_actor_of_a_session_that_is_shut_down_holds_the_store_no_longer() {
    let vault = vault_with_page();
    let state = tempfile::tempdir().expect("state dir");
    let hold = Hold::default();
    ActorEnd::Holds(hold.clone()).runtime().block_on(async {
        let first = boot(vault.path(), state.path()).await;
        let store = Arc::downgrade(
            &TursoBackend::open_database(state.path().join(DB_FILE)).expect("the open store"),
        );
        assert!(store.strong_count() > 1, "the container and the actor");

        let (answer, _held) = hold
            .around(holon_app::shutdown_session(&first.injector))
            .await;
        answer.expect("shut the first session down");
        assert_eq!(
            store.strong_count(),
            1,
            "the container alone holds the store"
        );
        drop(first);

        let second = boot(vault.path(), state.path()).await;
        holon_app::shutdown_session(&second.injector)
            .await
            .expect("shut the second session down");
    });
}

#[test]
fn a_store_that_does_not_close_ends_the_session_with_an_error() {
    let vault = vault_with_page();
    let state = tempfile::tempdir().expect("state dir");
    ActorEnd::Panics.runtime().block_on(async {
        let booted = boot(vault.path(), state.path()).await;
        let answer = tokio::time::timeout(
            Duration::from_secs(60),
            holon_app::shutdown_session(&booted.injector),
        )
        .await
        .expect("the shutdown of the session ends");
        let error = format!("{:#}", answer.expect_err("the store did not close"));
        assert!(error.contains("Turso actor shutdown failed"), "{error}");
    });
}

// The ends below are a closed list, so each has a test of its own.

#[tokio::test(flavor = "multi_thread")]
async fn a_session_stopped_with_work_running_frees_its_database() {
    let vault = vault_with_page();
    let state = tempfile::tempdir().expect("state dir");
    let session = boot(vault.path(), state.path()).await;
    for edit in 0..20 {
        session.write(edit).await;
    }
    session.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_stop_is_refused_and_the_database_is_free() {
    let vault = vault_with_page();
    let state = tempfile::tempdir().expect("state dir");
    let session = boot(vault.path(), state.path()).await;
    let database = session.database();
    holon_app::shutdown_session(&session.injector)
        .await
        .expect("the first stop");
    let second = AssertUnwindSafe(holon_app::shutdown_session(&session.injector))
        .catch_unwind()
        .await;
    let refusal = second.expect_err("a session stops once");
    assert_eq!(
        refusal.downcast_ref::<String>().map(String::as_str),
        Some("the share workers stop once")
    );
    drop(session);
    freed(&database).await;
}

/// Its tasks run on without a stop, so the runtime ends them.
#[test]
fn a_session_dropped_without_a_stop_frees_its_database_with_its_runtime() {
    let vault = vault_with_page();
    let state = tempfile::tempdir().expect("state dir");
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let session = runtime.block_on(boot(vault.path(), state.path()));
    let database = session.database();
    drop(session);
    drop(runtime);
    assert_eq!(database.owners(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_ends_leaves_the_database_of_another_open() {
    let vaults = [vault_with_page(), vault_with_page()];
    let states = [(); 2].map(|()| tempfile::tempdir().expect("state dir"));
    let ends = boot(vaults[0].path(), states[0].path()).await;
    let stays = boot(vaults[1].path(), states[1].path()).await;
    ends.stop().await;
    assert!(stays.database().owners() > 0);
    stays.write(0).await;
    stays.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_on_memory_frees_its_database() {
    let vault = vault_with_page();
    let state = tempfile::tempdir().expect("state dir");
    for _ in 0..2 {
        boot_on(vault.path(), state.path(), PathBuf::from(":memory:"))
            .await
            .stop()
            .await;
    }
}
