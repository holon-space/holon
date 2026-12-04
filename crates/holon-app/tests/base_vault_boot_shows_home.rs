//! Home in a session with prod wiring: a database from before the Home
//! setting boots onto Home, and a missing Home setting reaches the panel text
//! through the registered `conditions` row source.
//!
//! Example tests, not PBTs: each input is one fixed database state, and the
//! boot over a real file is too slow to draw many cases. The keystone draws
//! the Home settings; these pin what only a prod-wired boot can show.
//!
//! Gate step: the `nextest` lane step (package `holon-app`).
//!
//! @pbt kind harness
//! @pbt covers nav-home — a base database (cursor on a NULL row) boots onto
//! Home @pbt overlaps general_e2e_composed_pbt — kept: the keystone never boots
//! a   database that an older binary wrote

use std::collections::HashSet;
use std::sync::Arc;

use holon_api::Value;
use holon_frontend::FrontendSession;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;

const DB_FILE: &str = "first.db";
const BASE_DB_FILE: &str = "base.db";
const HOME: &str = "block:journals";

struct Booted {
    engine: Arc<holon::api::BackendEngine>,
    injector: fluxdi::Injector,
    session: Arc<FrontendSession>,
}

async fn boot(dir: &std::path::Path, db_file: &str) -> Booted {
    let config = HolonConfig {
        db_path: Some(dir.join(db_file)),
        vault: VaultConfig {
            root: Some(dir.to_path_buf()),
        },
        crdt: CrdtPreferences {
            enabled: Some(false),
            ..Default::default()
        },
        ..Default::default()
    };
    let (session, engine, injector) = crate::isolated_boot::new_from_config_with_di(
        config,
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            std::sync::Arc::new(holon_api::SystemClock),
        ),
        dir.to_path_buf(),
        HashSet::new(),
        Arc::new(holon_conditions::ConditionBus::new()),
        |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            // The render stack a frontend installs; the `ReactiveEngine` needs
            // it.
            use holon_frontend::reactive::RenderInterpreterInjectorExt;
            let slot = injector.resolve::<holon_frontend::reactive::BuilderServicesSlot>();
            injector.set_render_interpreter(holon_frontend::reactive::make_interpret_fn(
                slot.0.clone(),
            ));
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the session must boot");
    Booted {
        engine,
        injector,
        session,
    }
}

async fn main_cursor_block(booted: &Booted) -> Value {
    let rows = booted
        .engine
        .db_handle()
        .query(
            "SELECT h.block_id AS block_id FROM navigation_cursor c \
             JOIN navigation_history h ON h.id = c.history_id WHERE c.region = 'main'",
            Default::default(),
        )
        .await
        .expect("read the Main cursor row");
    match rows.as_slice() {
        [row] => row.get("block_id").cloned().unwrap_or(Value::Null),
        other => panic!(
            "the Main cursor resolves to {} rows: {other:?}",
            other.len()
        ),
    }
}

fn raised_kinds(booted: &Booted) -> Vec<String> {
    booted
        .injector
        .resolve::<Arc<holon_conditions::ConditionBus>>()
        .subscribe()
        .current
        .iter()
        .map(|c| c.condition_key().kind.to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_base_database_with_the_cursor_on_a_blank_row_boots_onto_home() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let first = boot(dir.path(), DB_FILE).await;
        holon_app::shutdown_session(&first.injector)
            .await
            .expect("shut the first session down");
    }
    for suffix in ["", "-wal"] {
        let from = dir.path().join(format!("{DB_FILE}{suffix}"));
        if from.exists() {
            std::fs::copy(&from, dir.path().join(format!("{BASE_DB_FILE}{suffix}")))
                .expect("copy the first session's database");
        }
    }
    {
        let db = holon::storage::turso::TursoBackend::open_database(dir.path().join(BASE_DB_FILE))
            .expect("open between the sessions");
        let conn = db.connect(turso_core::ConnectOpts::new()).expect("connect");
        for sql in [
            "INSERT INTO navigation_history (region, block_id) VALUES ('main', NULL)",
            "INSERT OR REPLACE INTO navigation_cursor (region, history_id) \
             SELECT 'main', max(id) FROM navigation_history",
        ] {
            conn.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    let base = boot(dir.path(), BASE_DB_FILE).await;
    assert_eq!(
        main_cursor_block(&base).await,
        Value::String(HOME.into()),
        "booting a base database must move the Main cursor off its blank row onto Home"
    );
    let raised = raised_kinds(&base);
    assert!(
        !raised
            .iter()
            .any(|kind| kind == holon_conditions::ConditionKind::HOME_NOT_SET),
        "the default layout sets :home:, so no home-not-set may stand: {raised:?}"
    );
}

async fn run(booted: &Booted, entity: &str, op: &str, params: &[(&str, Value)]) {
    booted
        .session
        .execute_operation(
            &holon_api::EntityName::new(entity),
            op,
            params
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
        .await
        .unwrap_or_else(|e| panic!("{entity}.{op}: {e:#}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn go_home_without_a_home_setting_shows_a_conditions_row() {
    use holon_frontend::reactive::BuilderServices;
    let dir = tempfile::tempdir().expect("tempdir");
    let booted = boot(dir.path(), DB_FILE).await;
    let engine = booted
        .injector
        .resolve::<holon_frontend::reactive::ReactiveEngine>();
    let spec = engine
        .row_sources()
        .parse_named(
            "conditions",
            Some(("kind", holon_conditions::ConditionKind::HOME_NOT_SET)),
        )
        .unwrap_or_else(|e| panic!("the prod session must declare the conditions source: {e}"));
    let holon_api::row_source::RowSourceSpec::Named(named) = spec else {
        panic!("parse_named returns a Named spec");
    };
    let provider = named.provider();
    assert!(
        provider.rows_snapshot().is_empty(),
        "the default layout sets :home:"
    );

    run(
        &booted,
        "block",
        "update",
        &[
            ("id", Value::String("block:default-main-panel".into())),
            ("home", Value::REMOVED),
        ],
    )
    .await;
    run(
        &booted,
        "navigation",
        "go_home",
        &[("region", Value::String("main".into()))],
    )
    .await;

    let kinds: Vec<Value> = provider
        .rows_snapshot()
        .iter()
        .map(|row| row.get("kind").cloned().unwrap_or(Value::Null))
        .collect();
    assert_eq!(
        kinds,
        vec![Value::String(
            holon_conditions::ConditionKind::HOME_NOT_SET.into()
        )],
        "Go Home without :home: must put one home-not-set row into the conditions source"
    );
}
