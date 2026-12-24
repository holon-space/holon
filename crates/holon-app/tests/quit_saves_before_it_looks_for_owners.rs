//! A quit saves everything first and looks for owners of the database last, so
//! a service that keeps the database costs a log line and never an edit.
//!
//! Example-based: a kept and a free database are the two members of the input.
//!
//! @pbt kind harness
//! @pbt covers quit-saves-then-looks — `quit_session` with unwritten edits, a
//! session task that stops slower than the owner wait, and with or without a
//! service that keeps the container

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use fluxdi::Injector;
use fluxdi::Module;
use fluxdi::ModuleLifecycleFuture;
use fluxdi::Provider;
use fluxdi::Shared;
use holon::api::BackendEngine;
use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_api::lifecycle::SessionShutdown;
use holon_app::HolonFrontendModule;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use tracing_subscriber::layer::SubscriberExt;

use crate::session_shutdown::harness::ErrorLog;

const PAGE: &str = "* Quit page\n:PROPERTIES:\n:ID: quit-page\n:END:\n";
const EDITS: usize = 20;
/// Longer than two waits for owners, so a quit that cuts its saving at that
/// limit ends before this task, even when it then waits for an owner.
const SLOW_STOP: Duration = Duration::from_millis(2500);
const QUIT_HANGS_AFTER: Duration = Duration::from_secs(60);

struct App {
    frontend: HolonFrontendModule,
    database: PathBuf,
}

impl Module for App {
    fn configure(&self, injector: &Injector) -> Result<(), fluxdi::Error> {
        let config = &self.frontend.holon_config;
        let vault = holon_app::vault_lock::SessionVault::acquire(config.vault.root.as_deref())
            .expect("take the vault");
        holon::di::open_and_register_core(
            injector,
            self.database.clone(),
            holon::di::StorageSelector::Turso,
            holon::di::DatabaseRole::for_crdt_enabled(config.crdt_enabled()),
            Arc::new(holon_conditions::ConditionBus::new()),
            Default::default(),
            self.frontend.session_config.clock.clone(),
        )
        .expect("open the database");
        vault.register(injector);
        self.frontend.configure(injector)?;
        let store = holon_loro::device_key_custody::testing::shared_store(
            &self.frontend.config_dir.to_string_lossy(),
        );
        injector.override_provider::<holon_secrets::DeviceKeychain>(Provider::root(move |_| {
            Arc::new(holon_secrets::DeviceKeychain(store.clone()))
        }));
        Ok(())
    }

    fn on_start(&self, injector: Shared<Injector>) -> ModuleLifecycleFuture {
        self.frontend.on_start(injector)
    }
}

/// A service that its own container keeps, and that keeps its container.
struct Keeper(#[allow(dead_code)] Injector);

/// The errors about owners that the quit logged.
async fn quit_with_unwritten_edits(kept: bool) -> Vec<String> {
    let dir = tempfile::tempdir().expect("create the folder");
    let vault = dir.path().join("vault");
    let config_dir = dir.path().join("config");
    std::fs::create_dir(&vault).expect("create the vault");
    std::fs::create_dir(&config_dir).expect("create the config folder");
    std::fs::write(vault.join("page.org"), PAGE).expect("write the page");
    let mut app = fluxdi::Application::new(App {
        database: dir.path().join("holon.db"),
        frontend: HolonFrontendModule {
            holon_config: HolonConfig {
                vault: VaultConfig {
                    root: Some(vault.clone()),
                },
                ..Default::default()
            },
            session_config: SessionConfig::new(
                holon_api::UiInfo::permissive(),
                Arc::new(holon_api::SystemClock),
            ),
            config_dir,
            locked_keys: HashSet::new(),
        },
    });
    app.bootstrap().await.expect("boot the app");

    let injector = app.injector();
    if kept {
        injector.provide::<Keeper>(Provider::root(|injector| {
            Shared::new(Keeper(injector.clone()))
        }));
        injector.resolve::<Keeper>();
    }
    let shutdown = injector.resolve::<SessionShutdown>();
    let stopped = shutdown.token();
    let slow_stop = Arc::new(AtomicBool::new(false));
    let ended = slow_stop.clone();
    shutdown.spawn("slow-stop", async move {
        stopped.cancelled().await;
        tokio::time::sleep(SLOW_STOP).await;
        ended.store(true, Ordering::SeqCst);
    });
    let engine = injector.resolve_async::<BackendEngine>().await;
    for edit in 0..EDITS {
        let params = HashMap::from([
            (
                "id".into(),
                Value::String(format!("block:quit-edit-{edit}")),
            ),
            ("parent_id".into(), Value::String("block:quit-page".into())),
            ("content".into(), Value::String(format!("edit {edit}"))),
        ]);
        engine
            .execute_operation(&EntityName::new("block"), "create", params, OpOrigin::User)
            .await
            .unwrap_or_else(|e| panic!("create edit {edit}: {e}"));
    }
    drop((injector, shutdown, engine));

    // On this thread, which also polls the quit.
    let errors = ErrorLog::default();
    let listening =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(errors.clone()));
    tokio::time::timeout(QUIT_HANGS_AFTER, holon_app::quit_session(app))
        .await
        .expect("the quit ends")
        .expect("a kept database does not fail the quit");
    drop(listening);
    assert!(
        slow_stop.load(Ordering::SeqCst),
        "the quit ended before a task of its session"
    );

    let page = std::fs::read_to_string(vault.join("page.org")).expect("read the page");
    let lost: Vec<usize> = (0..EDITS)
        .filter(|edit| !page.contains(&format!(":ID: quit-edit-{edit}\n")))
        .collect();
    assert!(
        lost.is_empty(),
        "edits {lost:?} are not in the file:\n{page}"
    );

    errors
        .take()
        .into_iter()
        .filter(|error| error.contains("owner(s) of the database"))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_that_leaves_an_owner_saves_every_edit_and_logs_the_owner() {
    let errors = quit_with_unwritten_edits(true).await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains(" 1s after the end of its session"),
        "{errors:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_that_leaves_no_owner_logs_none() {
    let errors = quit_with_unwritten_edits(false).await;
    assert!(errors.is_empty(), "{errors:?}");
}
