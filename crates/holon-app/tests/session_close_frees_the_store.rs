//! What a session leaves of its store when `shutdown_session` answers.
//!
//! @pbt kind harness
//! @pbt covers session-close-frees-store — the database actor of a session
//! that is shut down holds the store no longer, the next session boots on the
//! same file, and a close that fails is an error of the shutdown

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use holon::storage::turso::TursoBackend;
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

async fn boot(vault: &Path, state: &Path) -> Booted {
    let (session, _engine, injector) = crate::isolated_boot::new_from_config_with_di(
        HolonConfig {
            db_path: Some(state.join(DB_FILE)),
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
