//! The left-sidebar **Integrations** discovery section lists the integrations
//! the user has switched ON, with the status each one reached at boot.
//!
//! Entry `2026-08-18-integrations-discovery-section-lists-only-orgmode`: the
//! section used to query `sync_states`, the sync-CURSOR table. Only a provider
//! that persists a cursor ever lands there, under a `provider.entity` token
//! key — so `claude-history` (resource-only), `gcal` and `gmail` (no `cursor:`
//! config) could never appear at all, and `todoist` would have appeared as two
//! entity rows. The one provider that wrote a bare provider name was `orgmode`,
//! which is exactly what the live app showed.
//!
//! The fix projects [`IntegrationConfigStore`] — the enablement authority —
//! into a queryable `integration_state` table, and points the section at that.
//! The projection is a MIRROR, never a second authority: it is rebuilt from the
//! store, so a torn or stale row is repaired by the next re-projection.
//!
//! These tests drive the section's OWN sql, extracted from the seeded render
//! block rather than restated here. A test carrying its own copy of the query
//! would keep passing after the seed drifted — which is the shape of the
//! original escape.
//!
//! @pbt kind harness
//! @pbt covers integrations-enablement-projection — the seeded Integrations
//! section lists exactly the enabled integrations, each with its boot status
//! @pbt overlaps integrations_section_seed — kept: that file pins the section's
//! PLACEMENT (below the hierarchy, behind a divider) and its deletion
//! stickiness; this one pins what the section RESOLVES TO

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;
use std::time::Instant;

use fluxdi::Module;
use fluxdi::Provider;
use holon::storage::BLOCK_READ_TABLE;
use holon_app::integration_projection::IntegrationStateProjector;
use holon_app::integration_projection::IntegrationStatus;
use holon_app::integration_projection::TABLE_COLUMNS;
use holon_app::integration_projection::integration_row_id;
use holon_app::integration_projection::set_integration_status;
use holon_app::integrations_settings::ConfigureProgress;
use holon_app::integrations_settings::IntegrationsSettingsVm;
use holon_loro_wiring::EventInfraModule;
use holon_mcp_client::BUNDLED_SIDECARS;
use holon_mcp_client::BundledSidecar;
use holon_mcp_client::IntegrationConfigStore;
use holon_mcp_client::IntegrationFileConfig;
use holon_mcp_client::integration_state::Configuration;
use holon_mcp_client::integration_state::CredentialRef;
use holon_mcp_client::integration_state::Credentials;
use holon_mcp_client::integration_state::IntegrationState;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::layer::SubscriberExt;

const LEFT_SIDEBAR_ID: &str = "block:default-left-sidebar";

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("Failed to create runtime"),
    )
}

/// Fresh file-backed SqlOnly engine + `BlockOrdering` through the lazy-DI entry
/// the gpui frontend uses — the same fixture as `integrations_section_seed.rs`.
/// `integration_state` is an eager schema root of the `BackendEngine` factory,
/// so the seeded section's `live_query` has a real table to read.
async fn fresh_engine(
    db_path: std::path::PathBuf,
) -> (
    Arc<holon::api::BackendEngine>,
    Arc<dyn holon_core::block_ordering::BlockOrdering>,
) {
    holon::di::create_backend_engine_with_extras(
        db_path,
        holon::di::DatabaseRole::DurableStore,
        std::sync::Arc::new(holon_conditions::ConditionBus::new()),
        Default::default(),
        std::sync::Arc::new(holon_api::SystemClock),
        |injector| {
            EventInfraModule.configure(injector).map_err(|e| {
                anyhow::anyhow!("configure EventInfraModule for integrations-projection test: {e}")
            })?;
            injector.provide_into_set::<dyn holon_core::OperationProvider>(Provider::root(
                |resolver| {
                    let db = resolver
                        .resolve::<dyn holon::di::DbHandleProvider>()
                        .handle();
                    Arc::new(holon::core::SqlOperationProvider::new(
                        db,
                        holon::storage::BLOCK_WRITE_TABLE.to_string(),
                        "block".to_string(),
                        "block".to_string(),
                        std::sync::Arc::new(holon_api::SystemClock),
                    )) as Arc<dyn holon_core::OperationProvider>
                },
            ));
            Ok(())
        },
        |injector| async move {
            injector
                .resolve_async::<dyn holon_core::block_ordering::BlockOrdering>()
                .await
        },
    )
    .await
    .expect("fresh-db lazy DI graph must build (BackendEngine + BlockOrdering)")
}

/// The left-sidebar render block's content — the sole `render`-language child
/// of `block:default-left-sidebar`.
async fn left_sidebar_render(db: &holon::storage::DbHandle) -> String {
    let rows = db
        .query(
            &format!(
                "SELECT content FROM {BLOCK_READ_TABLE} \
                 WHERE parent_id = '{LEFT_SIDEBAR_ID}' AND source_language = 'render'"
            ),
            HashMap::new(),
        )
        .await
        .expect("query left-sidebar render block");
    rows.first()
        .and_then(|r| r.get("content"))
        .and_then(|v| v.as_string())
        .expect("left sidebar must have a seeded render block")
        .to_string()
}

/// The sql the seeded Integrations section actually carries.
///
/// Extracted from the render rather than restated, so these tests exercise the
/// query the app runs. The section is the LAST `live_query` in the left-sidebar
/// render (the page-hierarchy `tree(...)` above it is not a `live_query`), and
/// its sql is a plain double-quoted literal.
fn integrations_section_sql(render: &str) -> String {
    let header = render
        .find("Integrations")
        .expect("render must contain the Integrations section header");
    let lq = render[header..]
        .find("live_query(#{sql: \"")
        .map(|i| header + i + "live_query(#{sql: \"".len())
        .expect("Integrations section must be a live_query");
    let end = render[lq..]
        .find('"')
        .map(|i| lq + i)
        .expect("live_query sql literal must be terminated");
    render[lq..end].to_string()
}

/// Run `sql` and return its `provider_name` column, in row order.
async fn providers_of(db: &holon::storage::DbHandle, sql: &str) -> Vec<String> {
    db.query(sql, HashMap::new())
        .await
        .unwrap_or_else(|e| panic!("the seeded Integrations query must run: {sql}\n{e}"))
        .iter()
        .map(|r| {
            r.get("provider_name")
                .and_then(|v| v.as_string())
                .expect("Integrations query must project provider_name")
                .to_string()
        })
        .collect()
}

/// Run `sql` and return its `(provider_name, status)` pairs, in row order.
async fn providers_and_statuses(db: &holon::storage::DbHandle, sql: &str) -> Vec<(String, String)> {
    db.query(sql, HashMap::new())
        .await
        .unwrap_or_else(|e| panic!("the seeded Integrations query must run: {sql}\n{e}"))
        .iter()
        .map(|r| {
            let provider = r
                .get("provider_name")
                .and_then(|v| v.as_string())
                .expect("Integrations query must project provider_name")
                .to_string();
            let status = r
                .get("status")
                .and_then(|v| v.as_string())
                .expect("the Integrations section must project a status column")
                .to_string();
            (provider, status)
        })
        .collect()
}

/// Run `sql` and return its `(provider_name, enabled)` pairs, in row order.
/// `enabled` is parsed through the widget's own strict read.
async fn providers_and_switches(db: &holon::storage::DbHandle, sql: &str) -> Vec<(String, bool)> {
    db.query(sql, HashMap::new())
        .await
        .unwrap_or_else(|e| panic!("the seeded Integrations query must run: {sql}\n{e}"))
        .iter()
        .map(|r| {
            let provider = r
                .get("provider_name")
                .and_then(|v| v.as_string())
                .expect("Integrations query must project provider_name")
                .to_string();
            let enabled =
                holon_frontend::view_model::bool_from_row_value("enabled", r.get("enabled"))
                    .unwrap_or_else(|e| panic!("{e}"));
            (provider, enabled)
        })
        .collect()
}

/// The providers this build bundles, alphabetically — the order the section
/// lists them in. Spelled out so the assertions state what a user must see.
const BUNDLED: &[&str] = &[
    "claude-history",
    "gcal",
    "gmail",
    "ics-calendar",
    "jsonplaceholder",
    "shopping",
    "todoist",
];

/// Every bundled provider paired with its expected switch position.
fn all_switches(on: &[&str]) -> Vec<(String, bool)> {
    BUNDLED
        .iter()
        .map(|p| (p.to_string(), on.contains(p)))
        .collect()
}

/// The projector over `store`, through a view model of its own — these rungs
/// drive the store, not a consent flow.
fn projector_over(
    db: holon::storage::DbHandle,
    store: Arc<IntegrationConfigStore>,
) -> IntegrationStateProjector {
    IntegrationStateProjector::new(
        db,
        Arc::new(IntegrationsSettingsVm::new(
            store.clone(),
            holon_mcp_client::CredentialRoot::new(store.dir()),
        )),
    )
}

/// A store over `dir` with exactly `enabled` switched on.
fn store_with(dir: &std::path::Path, enabled: &[&str]) -> Arc<IntegrationConfigStore> {
    let store = IntegrationConfigStore::load(dir).expect("store loads");
    for provider in enabled {
        store
            .set(
                provider,
                IntegrationState {
                    enabled: true,
                    configuration: Configuration::Unconfigured,
                },
            )
            .expect("enable provider");
    }
    Arc::new(IntegrationConfigStore::load(dir).expect("store reloads"))
}

/// The sidebar is the DISCOVERY surface: the integrations that are on.
#[test]
fn seeded_section_lists_exactly_the_enabled_integrations() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed_default_layout must complete on a fresh file DB");
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist", "claude-history", "gcal", "gmail"]);

        projector_over(db.clone(), store)
            .project()
            .await
            .expect("projecting the enablement store must succeed");

        let sql = integrations_section_sql(&left_sidebar_render(db).await);
        assert_eq!(
            providers_of(db, &sql).await,
            vec![
                "claude-history".to_string(),
                "gmail".to_string(),
                "gcal".to_string(),
                "todoist".to_string(),
            ],
            "the seeded Integrations section must list exactly the enabled integrations, \
             ordered by the name a person READS (so `gmail` precedes `gcal`: \"Gmail\" before \
             \"Google Calendar\") — query was: {sql}"
        );
    });
}

/// The other half: switching one OFF removes it from the sidebar. Re-projection
/// is a full mirror rebuild, so a provider that was listed and is no longer
/// enabled must not linger as a stale row.
#[test]
fn disabling_an_integration_removes_it_from_the_section() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed");
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist", "gcal"]);
        let projector = projector_over(db.clone(), store.clone());
        projector.project().await.expect("first projection");

        let sql = integrations_section_sql(&left_sidebar_render(db).await);
        assert_eq!(
            providers_of(db, &sql).await,
            vec!["gcal".to_string(), "todoist".to_string()],
            "sanity: both enabled integrations listed"
        );

        store
            .set(
                "gcal",
                IntegrationState {
                    enabled: false,
                    configuration: Configuration::Unconfigured,
                },
            )
            .expect("disable gcal");
        projector.project().await.expect("re-projection");

        assert_eq!(
            providers_of(db, &sql).await,
            vec!["todoist".to_string()],
            "a disabled integration must leave the sidebar — re-projection rebuilds the mirror"
        );
    });
}

/// The Settings modal is the CONTROL surface: every bundled provider with its
/// switch word, enabled or not. Filtered to the enabled ones it would offer no
/// way to switch a first integration on — which is exactly the state a clean
/// vault is in.
#[test]
fn the_settings_query_lists_every_provider_with_its_switch_state() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, _ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist", "gcal"]);
        projector_over(db.clone(), store)
            .project()
            .await
            .expect("projection");

        assert_eq!(
            providers_and_switches(db, holon_app::integrations_section::SETTINGS_SQL).await,
            all_switches(&["todoist", "gcal"]),
            "the Settings list must carry every bundled provider, each with its own switch state"
        );
    });
}

/// The Settings row carries the SETUP axis too: whether the provider has a
/// consent flow at all, and what a flow currently has to say. `gcal`
/// authenticates with OAuth2 and `todoist` does not, so the flag separates
/// them.
#[test]
fn the_settings_query_carries_the_setup_columns() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, _ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["gcal"]);
        projector_over(db.clone(), store)
            .project()
            .await
            .expect("projection");

        let sql = holon_app::integrations_section::SETTINGS_SQL;
        let rows = db
            .query(sql, HashMap::new())
            .await
            .unwrap_or_else(|e| panic!("the Settings query must run: {sql}\n{e}"));

        let setup: Vec<(String, bool, String)> = rows
            .iter()
            .map(|r| {
                let provider = r
                    .get("provider_name")
                    .and_then(|v| v.as_string())
                    .expect("the Settings query must project provider_name")
                    .to_string();
                let configurable = holon_frontend::view_model::bool_from_row_value(
                    "configurable",
                    r.get("configurable"),
                )
                .unwrap_or_else(|e| panic!("{e}"));
                let progress = r
                    .get("configure_progress")
                    .and_then(|v| v.as_string())
                    .expect("the Settings query must project configure_progress")
                    .to_string();
                (provider, configurable, progress)
            })
            .collect();

        assert!(
            setup.contains(&("gcal".to_string(), true, String::new())),
            "gcal has an OAuth2 consent flow, so its Settings row must say so: {setup:?}"
        );
        assert!(
            setup.contains(&("todoist".to_string(), false, String::new())),
            "todoist authenticates without a consent flow, so its Settings row must NOT offer \
             one: {setup:?}"
        );
    });
}

/// Nothing enabled ⇒ an empty sidebar section. The list is never fabricated,
/// and a vault with every integration off renders no rows rather than all of
/// them. Switching a first one on is the Settings modal's job.
#[test]
fn nothing_enabled_lists_nothing() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed");
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &[]);
        projector_over(db.clone(), store)
            .project()
            .await
            .expect("projection");

        let sql = integrations_section_sql(&left_sidebar_render(db).await);
        assert!(
            providers_of(db, &sql).await.is_empty(),
            "no integration enabled ⇒ the sidebar section lists nothing"
        );
    });
}

/// The recreate path an EXISTING vault needs, pinned so the instructions given
/// to a user cannot silently stop working.
///
/// Layout is seeded fresh-only, and `integrations_section_seed.rs` pins that
/// deleting the section itself STICKS across a reseed. So a vault seeded before
/// this change does not pick the new section up by deleting the section — the
/// re-seed condition is the ROOT LAYOUT being absent
/// (`seed.rs:50`: `fresh = !user_index_org_exists && root-layout not in the
/// db`), with the default layout re-seeding from the bundled asset as long as
/// the user has not materialized it (no `__default__.org`, no vault
/// `index.org`).
///
/// Removing `block:root-layout` is therefore the whole gesture: the next boot
/// re-seeds the layout from the CURRENT bundled `index.org`, new section
/// included.
#[test]
fn removing_the_root_layout_reseeds_the_current_section_form() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering.clone(), false, false)
            .await
            .expect("first seed");
        let db = engine.db_handle();
        assert!(
            left_sidebar_render(db).await.contains("integration_state"),
            "sanity: the first seed carries the current section form"
        );

        // A plain reseed changes nothing — the root layout is still present, so
        // the boot is not fresh. This is what makes the gesture necessary.
        holon_app::seed_default_layout(&engine, ordering.clone(), false, false)
            .await
            .expect("reseed with the root layout still present");

        // The gesture: drop the root layout.
        engine
            .execute_operation(
                &holon_api::EntityName::from("block"),
                "delete",
                {
                    let mut p = holon_api::StorageEntity::new();
                    p.insert(
                        "id".into(),
                        holon_api::Value::String(holon_api::ROOT_LAYOUT_BLOCK_ID.to_string()),
                    );
                    p
                },
                holon_api::OpOrigin::User,
            )
            .await
            .expect("delete the root layout block");

        // Next boot: the layout re-seeds from the bundled asset.
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("reseed after the root layout was removed");

        let render = left_sidebar_render(db).await;
        assert!(
            render.contains("integration_state"),
            "removing the root layout must re-seed the CURRENT section form; got: {render}"
        );
        assert!(
            !render.contains("sync_states"),
            "the re-seeded section must not carry the retired sync_states query; got: {render}"
        );
    });
}

/// Increment 2, the REGISTRY axis — the section's second column carries how far
/// each enabled integration's boot connect got.
///
/// Freshly projected it is `Pending` (enabled, not yet resolved) and the
/// registry's outcome replaces it. This is what keeps the section honest under
/// "fail loud, never fake": an integration that is switched on but could not
/// connect stays VISIBLE and is visibly broken, rather than vanishing from the
/// list or rendering identically to a healthy one.
#[test]
fn the_section_carries_each_integrations_boot_status() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed");
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist", "gcal", "gmail"]);
        projector_over(db.clone(), store)
            .project()
            .await
            .expect("projection");

        let sql = integrations_section_sql(&left_sidebar_render(db).await);
        assert_eq!(
            providers_and_statuses(db, &sql).await,
            vec![
                ("gmail".to_string(), "Pending".to_string()),
                ("gcal".to_string(), "Pending".to_string()),
                ("todoist".to_string(), "Pending".to_string()),
            ],
            "a freshly projected, not-yet-connected integration reads as Pending"
        );

        // The three boot outcomes the registry distinguishes.
        set_integration_status(db, "todoist", IntegrationStatus::Connected)
            .await
            .expect("record connected");
        set_integration_status(db, "gcal", IntegrationStatus::NeedsAuth)
            .await
            .expect("record needs-auth");
        set_integration_status(db, "gmail", IntegrationStatus::Unavailable)
            .await
            .expect("record unavailable");

        assert_eq!(
            providers_and_statuses(db, &sql).await,
            vec![
                ("gmail".to_string(), "Unavailable".to_string()),
                ("gcal".to_string(), "Needs auth".to_string()),
                ("todoist".to_string(), "Connected".to_string()),
            ],
            "each enabled integration shows the status its boot connect reached"
        );
    });
}

/// A status write for a provider with no enabled row is a wiring bug, not a
/// row: only the enablement store decides who is in the mirror, so a status
/// arriving for anyone else means the registry and the store have diverged.
#[test]
fn a_status_for_a_disabled_integration_is_refused() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed");
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist"]);
        projector_over(db.clone(), store)
            .project()
            .await
            .expect("projection");

        let err = set_integration_status(db, "gcal", IntegrationStatus::Connected)
            .await
            .expect_err("a status for a non-enabled provider must fail loud");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("gcal"),
            "the error must name the provider: {msg}"
        );
    });
}

/// The STORE axis — `config_status` tracks whether the one-time credential
/// setup has run, independently of both `enabled` and the registry's `status`.
///
/// The three axes are deliberately separate: switched on, credentials set up,
/// and actually connected are different questions, and collapsing any two of
/// them is what made the old section lie.
#[test]
fn config_status_tracks_the_stores_configuration_axis() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, _ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist", "gcal"]);
        let projector = projector_over(db.clone(), store.clone());
        projector.project().await.expect("projection");

        let read = |db: &holon::storage::DbHandle| {
            let db = db.clone();
            async move {
                db.query(
                    "SELECT provider_name, config_status FROM integration_state \
                     WHERE enabled = 1 ORDER BY provider_name ASC",
                    HashMap::new(),
                )
                .await
                .expect("read config_status")
                .iter()
                .map(|r| {
                    (
                        r.get("provider_name")
                            .and_then(|v| v.as_string())
                            .expect("provider_name")
                            .to_string(),
                        r.get("config_status")
                            .and_then(|v| v.as_string())
                            .expect("config_status")
                            .to_string(),
                    )
                })
                .collect::<Vec<_>>()
            }
        };

        assert_eq!(
            read(db).await,
            vec![
                ("gcal".to_string(), "unconfigured".to_string()),
                ("todoist".to_string(), "unconfigured".to_string()),
            ],
            "an enabled integration whose credential setup has not run reads as unconfigured"
        );

        // gcal completes its one-time OAuth bootstrap.
        store
            .set(
                "gcal",
                IntegrationState {
                    enabled: true,
                    configuration: Configuration::Configured(Credentials {
                        client_id: CredentialRef::Env {
                            var: "GCAL_CLIENT_ID".to_string(),
                        },
                        client_secret: CredentialRef::Env {
                            var: "GCAL_CLIENT_SECRET".to_string(),
                        },
                        refresh_token_file: std::path::PathBuf::from("gcal-refresh-token"),
                    }),
                },
            )
            .expect("configure gcal");
        projector.project().await.expect("re-projection");

        assert_eq!(
            read(db).await,
            vec![
                ("gcal".to_string(), "configured".to_string()),
                ("todoist".to_string(), "unconfigured".to_string()),
            ],
            "a completed credential setup must reach the mirror"
        );
    });
}

/// §8 R1 — the column set is pinned, so a later field addition is a FAILING
/// TEST rather than a silent credential leak into a table any user query and
/// the `holon` MCP can read.
#[test]
fn the_mirror_exposes_exactly_the_designed_columns() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, _ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        let db = engine.db_handle();

        let columns: Vec<String> = db
            .query(
                "SELECT name FROM pragma_table_info('integration_state')",
                HashMap::new(),
            )
            .await
            .expect("read integration_state column set")
            .iter()
            .map(|r| {
                r.get("name")
                    .and_then(|v| v.as_string())
                    .expect("pragma_table_info projects name")
                    .to_string()
            })
            .collect();

        assert_eq!(
            columns, TABLE_COLUMNS,
            "integration_state must expose exactly the designed columns. A new column here is a \
             deliberate act: `Configuration` carries credential LOCATIONS and must never reach \
             this table (design §8 R1)."
        );
    });
}

/// The presentation axis: what the sidebar row calls a provider, the glyph it
/// wears, and the page its click opens.
///
/// `claude-history` states all three in its sidecar and `todoist` states none,
/// so one rung pins both the sourced and the derived leg. `default_view` is the
/// only one that stays NULL, because an integration with no view page is a
/// state the operation refuses on rather than guesses at.
#[test]
fn the_mirror_carries_the_presentation_axis() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, _ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["claude-history", "todoist"]);
        projector_over(db.clone(), store)
            .project()
            .await
            .expect("projection");

        let rows = db
            .query(
                "SELECT provider_name, display_name, icon, default_view FROM integration_state \
                 ORDER BY provider_name",
                HashMap::new(),
            )
            .await
            .expect("read the presentation columns");

        let seen: Vec<(String, String, String, Option<String>)> = rows
            .iter()
            .map(|r| {
                let text = |col: &str| {
                    r.get(col)
                        .and_then(|v| v.as_string())
                        .unwrap_or_else(|| panic!("integration_state must project {col}: {r:?}"))
                        .to_string()
                };
                (
                    text("provider_name"),
                    text("display_name"),
                    text("icon"),
                    r.get("default_view")
                        .and_then(|v| v.as_string())
                        .map(str::to_string),
                )
            })
            .collect();

        assert!(
            seen.contains(&(
                "claude-history".to_string(),
                "Claude History".to_string(),
                "robot".to_string(),
                Some("claude-history-view".to_string()),
            )),
            "claude-history states all three in its sidecar, so the mirror must carry them \
             verbatim: {seen:?}"
        );
        assert!(
            seen.contains(&(
                "todoist".to_string(),
                "Todoist".to_string(),
                "checkbox".to_string(),
                Some("todoist-view".to_string()),
            )),
            "todoist states all three too (D53.c: every bundled integration opens a page), so \
             the mirror must carry them verbatim — `checkbox`, not the DEFAULT_ICON derivation: \
             {seen:?}"
        );
    });
}

struct NoBrowser;

impl holon_mcp_client::oauth_bootstrap::BrowserOpener for NoBrowser {
    fn open(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Install the `gcal` sidecar, so the consent flow reads no developer's
/// `~/.config/holon/*` and fails on this rig's own missing credentials rather
/// than on the machine it runs on.
///
/// The sidecar names its credentials `${CONFIG_DIR}/…`, so `dir` being this
/// rig's config dir is what sandboxes them — there is nothing to rewrite.
fn install_sandboxed_gcal(dir: &std::path::Path) {
    let bundled =
        holon_mcp_client::bundled_sidecars::bundled_sidecar("gcal").expect("gcal is bundled");
    std::fs::write(dir.join("gcal.yaml"), bundled.yaml).expect("install sidecar");
}

/// Read one column of `provider`'s mirror row.
async fn row_column(db: &holon::storage::DbHandle, provider: &str, column: &str) -> String {
    let rows = db
        .query(
            &format!("SELECT provider_name, {column} FROM integration_state"),
            HashMap::new(),
        )
        .await
        .unwrap_or_else(|e| panic!("reading {column} from the mirror: {e}"));
    rows.iter()
        .find(|r| r.get("provider_name").and_then(|v| v.as_string()) == Some(provider))
        .and_then(|r| r.get(column))
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| panic!("the mirror must carry {column} for '{provider}'"))
        .to_string()
}

/// A consent flow that fails must say so ON THE ROW. The flow's progress lives
/// in the settings view model's cells, and the row is the only place a
/// `live_query` surface can read it from.
#[test]
fn an_in_flight_consent_flow_reaches_the_projected_row() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed");
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        install_sandboxed_gcal(&state_dir);
        let store = store_with(&state_dir, &["gcal"]);
        let vm = Arc::new(IntegrationsSettingsVm::new(
            store.clone(),
            holon_mcp_client::CredentialRoot::new(store.dir()),
        ));
        Arc::new(IntegrationStateProjector::new(db.clone(), vm.clone()))
            .start(&holon_api::lifecycle::SessionShutdown::new())
            .await
            .expect("the projector must start");

        assert_eq!(
            row_column(db, "gcal", "configure_progress").await,
            "",
            "precondition: no flow has run, so the row says nothing about one"
        );

        // No credentials were provisioned for the sandboxed sidecar, so the
        // flow fails before it ever opens a browser.
        vm.configure("gcal", &NoBrowser, Duration::from_millis(200))
            .await
            .expect_err("an unprovisioned gcal must fail its consent flow");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last = String::new();
        while Instant::now() < deadline {
            last = row_column(db, "gcal", "configure_progress").await;
            if last.starts_with("Configuration failed:") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the failed consent flow never reached the mirror; configure_progress was {last:?}");
    });
}

/// §8 R4 — the convergence contract. A state file edited outside the app (or a
/// mirror that drifted for any other reason) must re-converge on the next
/// projection, because the projector re-derives from the store rather than
/// accumulating deltas. This is the case a naive delta-applying projector
/// fails.
#[test]
fn a_drifted_mirror_reconverges_on_the_next_projection() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed");
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist"]);
        projector_over(db.clone(), store)
            .project()
            .await
            .expect("first projection");

        // Corrupt the mirror behind the projector's back: flip todoist off and
        // invent a row for a provider nobody enabled.
        db.execute_values(
            "UPDATE integration_state SET enabled = 0 WHERE id = ?",
            vec![holon_api::Value::String(integration_row_id("todoist"))],
        )
        .await
        .expect("corrupt the enabled bit");
        db.execute_values(
            "INSERT INTO integration_state \
             (id, provider_name, enabled, status, config_status, configurable, \
             configure_progress, display_name, icon, default_view, updated_at) \
             VALUES ('integration:ghost', 'ghost', 1, 'Connected', 'configured', 0, '', \
             'Ghost', 'link', NULL, '2026-01-01 00:00:00')",
            vec![],
        )
        .await
        .expect("insert a ghost row");

        let sql = integrations_section_sql(&left_sidebar_render(db).await);
        assert_eq!(
            providers_of(db, &sql).await,
            vec!["ghost".to_string()],
            "sanity: the mirror really is wrong before the repair"
        );

        // A fresh store over the same files — the every-boot path — re-derives.
        let reloaded = store_with(&state_dir, &[]);
        projector_over(db.clone(), reloaded)
            .project()
            .await
            .expect("re-projection repairs the mirror");

        assert_eq!(
            providers_of(db, &sql).await,
            vec!["todoist".to_string()],
            "re-projection must restore the store's truth and drop the unbundled ghost row"
        );
    });
}

/// `start` is the boot step after which the mirror is only written in response
/// to a store change. A projection still under way when `start` returns
/// rewrites the mirror (and prunes rows it does not bundle) behind whoever
/// writes next.
#[test]
fn the_mirror_is_quiet_once_start_returns() {
    let rt = runtime();
    rt.clone().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed");
        let db = engine.db_handle();

        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist"]);
        let shutdown = holon_api::lifecycle::SessionShutdown::new();
        Arc::new(projector_over(db.clone(), store))
            .start(&shutdown)
            .await
            .expect("start");

        db.execute_values(
            "INSERT INTO integration_state \
             (id, provider_name, enabled, status, config_status, configurable, \
             configure_progress, updated_at) \
             VALUES ('integration:ghost', 'ghost', 1, 'Pending', 'unconfigured', 0, '', \
             '2026-01-01 00:00:00')",
            vec![],
        )
        .await
        .expect("insert a ghost row");

        tokio::time::sleep(Duration::from_millis(300)).await;
        let rows = db
            .query(
                "SELECT id FROM integration_state WHERE id = 'integration:ghost'",
                HashMap::new(),
            )
            .await
            .expect("query the ghost row");
        assert_eq!(
            rows.len(),
            1,
            "a projection ran after `start` returned and pruned the row"
        );
    });
}

/// A quit as soon as `start` has registered its background work must not fail
/// the boot step: `start` is `.expect`ed at the wiring site.
#[test]
fn a_shutdown_during_start_does_not_fail_it() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Failed to create runtime");
    rt.block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed");
        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist"]);
        let shutdown = Arc::new(holon_api::lifecycle::SessionShutdown::new());

        let canceller = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                while shutdown.registered().is_empty() {
                    tokio::task::yield_now().await;
                }
                shutdown.token().cancel();
            }
        });
        Arc::new(projector_over(engine.db_handle().clone(), store))
            .start(&shutdown)
            .await
            .unwrap_or_else(|e| panic!("start failed on shutdown: {e:#}"));
        canceller.await.expect("canceller");
    });
}

/// A quit that lands while `start` runs its initial projection must not fail
/// the boot step either.
#[test]
fn a_shutdown_during_the_initial_projection_does_not_fail_start() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Failed to create runtime");
    rt.block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed");
        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist"]);
        let shutdown = Arc::new(holon_api::lifecycle::SessionShutdown::new());

        let started = tokio::spawn({
            let shutdown = shutdown.clone();
            let projector = Arc::new(projector_over(engine.db_handle().clone(), store));
            async move { projector.start(&shutdown).await }
        });
        // `start` is polled first, so the cancel lands at its first await,
        // inside the initial projection.
        let canceller = tokio::spawn({
            let shutdown = shutdown.clone();
            async move { shutdown.token().cancel() }
        });
        canceller.await.expect("canceller");
        assert!(shutdown.token().is_cancelled());
        started
            .await
            .unwrap_or_else(|e| panic!("start panicked on shutdown: {e}"))
            .unwrap_or_else(|e| panic!("start failed on shutdown: {e:#}"));
    });
}

/// A quit from another thread while `start` spawns its task must not fail
/// the boot step.
#[test]
fn a_shutdown_from_another_thread_while_the_task_spawns_does_not_fail_start() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("Failed to create runtime");
    rt.block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, ordering) = fresh_engine(dir.path().join("fresh.db")).await;
        holon_app::seed_default_layout(&engine, ordering, false, false)
            .await
            .expect("seed");
        let state_dir = dir.path().join("integrations");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let store = store_with(&state_dir, &["todoist"]);
        for attempt in 0..50 {
            let shutdown = Arc::new(holon_api::lifecycle::SessionShutdown::new());
            let quitter = std::thread::spawn({
                let shutdown = shutdown.clone();
                move || {
                    while shutdown.registered().is_empty() {
                        std::hint::spin_loop();
                    }
                    shutdown.token().cancel();
                }
            });
            let projector = Arc::new(projector_over(engine.db_handle().clone(), store.clone()));
            let started = tokio::spawn({
                let shutdown = shutdown.clone();
                async move { projector.start(&shutdown).await }
            });
            let outcome = started.await;
            quitter.join().expect("quitter");
            outcome
                .unwrap_or_else(|e| panic!("attempt {attempt}: start panicked on shutdown: {e}"))
                .unwrap_or_else(|e| panic!("attempt {attempt}: start failed on shutdown: {e:#}"));
        }
    });
}

// ---------------------------------------------------------------------------
// The mirror follows the store, whatever changes and in whatever order.
// ---------------------------------------------------------------------------

/// How long a held run waits for another run to overtake it. A projector that
/// never runs two projections at once always uses it up.
const OVERTAKE_BOUND: Duration = Duration::from_secs(1);
const SETTLE_BOUND: Duration = Duration::from_secs(10);

const CONSENT_PROVIDERS: [&str; 2] = ["gcal", "gmail"];
const PROVIDER_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// What the projector sends to the database, seen at `DbHandle::execute`.
#[derive(Default)]
struct Statements {
    upserts: usize,
    /// Projections whose last statement, the prune, was answered.
    finished: usize,
    side_by_side: bool,
    /// The row whose next upsert stops its run.
    hold_at: Option<usize>,
    held: bool,
    /// Failed projections that the projector logged.
    failures: usize,
}

/// Counts the statements of the projector, and can stop one projection after it
/// read one row's state and before it writes that row.
#[derive(Default)]
struct StatementWatch {
    statements: Mutex<Statements>,
    released: Condvar,
}

impl StatementWatch {
    fn lock(&self) -> MutexGuard<'_, Statements> {
        self.statements.lock().expect("the statement watch")
    }

    fn upsert_begins(&self) {
        let mut s = self.lock();
        // Projections in turn finish one prune per full set of rows; two at
        // once send the first row of the next set before that prune.
        s.side_by_side |= s.upserts / BUNDLED_SIDECARS.len() != s.finished;
        let row = s.upserts % BUNDLED_SIDECARS.len();
        s.upserts += 1;
        if s.hold_at == Some(row) {
            s.hold_at = None;
            s.held = true;
            // A worker that waits here may be the one that serves the timers
            // and sockets; tokio must hand its duties to another thread.
            tokio::task::block_in_place(|| {
                while s.held {
                    s = self.released.wait(s).expect("the statement watch");
                }
            });
        }
    }

    fn hold_next_run_at(self: &Arc<Self>, row: usize) -> Hold {
        self.lock().hold_at = Some(row);
        Hold(self.clone())
    }

    async fn until(&self, what: &str, seen: impl Fn(&Statements) -> bool) {
        let deadline = Instant::now() + SETTLE_BOUND;
        while !seen(&self.lock()) {
            assert!(Instant::now() < deadline, "never happened: {what}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// Releases the held run when dropped, so a failing assertion cannot leave a
/// worker thread blocked.
struct Hold(Arc<StatementWatch>);

impl Drop for Hold {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        s.hold_at = None;
        s.held = false;
        self.0.released.notify_all();
    }
}

struct Prune;

#[derive(Default)]
struct SqlField(String);

impl tracing::field::Visit for SqlField {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "sql" {
            self.0 = format!("{value:?}");
        }
    }
}

struct WatchLayer(Arc<StatementWatch>);

impl<S> tracing_subscriber::Layer<S> for WatchLayer
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if attrs.metadata().name() != "execute" {
            return;
        }
        let mut sql = SqlField::default();
        attrs.record(&mut sql);
        if sql.0.starts_with("INSERT INTO integration_state") {
            self.0.upsert_begins();
        } else if sql
            .0
            .starts_with("DELETE FROM integration_state WHERE id NOT IN")
        {
            ctx.span(id)
                .expect("a new span is registered")
                .extensions_mut()
                .insert(Prune);
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let meta = event.metadata();
        if *meta.level() == tracing::Level::WARN
            && meta.target() == "holon_app::integration_projection"
        {
            self.0.lock().failures += 1;
        }
    }

    fn on_close(&self, id: tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let span = ctx.span(&id).expect("a closing span is registered");
        if span.extensions().get::<Prune>().is_some() {
            self.0.lock().finished += 1;
        }
    }
}

/// A runtime whose every thread reports to the returned watch. The watch is per
/// thread rather than global: other tests may share this process.
fn watched_runtime(
    workers: usize,
) -> (
    tokio::runtime::Runtime,
    Arc<StatementWatch>,
    tracing::subscriber::DefaultGuard,
) {
    let watch = Arc::new(StatementWatch::default());
    let dispatch = tracing::Dispatch::new(
        tracing_subscriber::registry()
            .with(tracing_subscriber::filter::LevelFilter::INFO)
            .with(WatchLayer(watch.clone())),
    );
    let guard = tracing::dispatcher::set_default(&dispatch);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .on_thread_start(move || std::mem::forget(tracing::dispatcher::set_default(&dispatch)))
        .enable_all()
        .build()
        .expect("runtime");
    (rt, watch, guard)
}

/// The user's own file for a provider that this build ships.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserFile {
    Absent,
    SameText,
    Override,
    OldFormat,
    NewerFormat,
    Broken,
}

impl UserFile {
    /// The file's text. An override sends the code exchange to `token_url`.
    fn text(self, bundled: &BundledSidecar, token_url: &str) -> Option<String> {
        let replaced = |from: &str, to: &str| {
            assert!(
                bundled.yaml.contains(from),
                "the text of '{}' has no {from:?} to replace",
                bundled.provider
            );
            bundled.yaml.replace(from, to)
        };
        let declares = |version: u32| {
            replaced(
                "\nschema_version: 2\n",
                &format!("\nschema_version: {version}\n"),
            )
        };
        match self {
            Self::Absent => None,
            Self::SameText => Some(bundled.yaml.to_string()),
            Self::Override => {
                let renamed = replaced("\ndisplay_name: \"", "\ndisplay_name: \"My ");
                if !CONSENT_PROVIDERS.contains(&bundled.provider) {
                    return Some(renamed);
                }
                assert!(
                    renamed.contains(PROVIDER_TOKEN_URL),
                    "'{}' names another token endpoint",
                    bundled.provider
                );
                Some(renamed.replace(PROVIDER_TOKEN_URL, token_url))
            }
            Self::OldFormat => Some(declares(1)),
            Self::NewerFormat => Some(declares(3)),
            Self::Broken => Some("schema_version: 2\nholon: [".to_string()),
        }
    }

    /// Whether Holon passes the file over and says so.
    fn is_passed_over(self) -> bool {
        matches!(self, Self::OldFormat | Self::NewerFormat | Self::Broken)
    }
}

#[derive(Debug, Clone)]
enum Change {
    Switch {
        provider: &'static str,
        on: bool,
    },
    /// Starts the provider's consent flow, or answers the one that waits.
    /// Consent is given only to a provider whose file is an override: any other
    /// text names the real token endpoint.
    Consent {
        provider: &'static str,
        grant: bool,
    },
}

impl Change {
    fn provider(&self) -> &'static str {
        match self {
            Self::Switch { provider, .. } | Self::Consent { provider, .. } => provider,
        }
    }
}

#[derive(Debug, Clone)]
struct Step {
    changes: Vec<Change>,
    /// Made while the projection that `changes` causes has read this change's
    /// row and not written it.
    while_held: Option<Change>,
    /// The database refuses the projection of this step's one change.
    refused: bool,
}

#[derive(Debug, Clone)]
struct Case {
    on: Vec<bool>,
    files: Vec<UserFile>,
    /// Made while the first projection of `start` has read this change's row
    /// and not written it.
    during_start: Option<Change>,
    steps: Vec<Step>,
}

fn change() -> impl Strategy<Value = Change> {
    let names: Vec<&'static str> = BUNDLED_SIDECARS.iter().map(|b| b.provider).collect();
    prop_oneof![
        (prop::sample::select(names), any::<bool>())
            .prop_map(|(provider, on)| Change::Switch { provider, on }),
        (
            prop::sample::select(CONSENT_PROVIDERS.to_vec()),
            any::<bool>()
        )
            .prop_map(|(provider, grant)| Change::Consent { provider, grant }),
    ]
}

fn case() -> impl Strategy<Value = Case> {
    let n = BUNDLED_SIDECARS.len();
    let file = prop_oneof![
        2 => Just(UserFile::Absent),
        1 => Just(UserFile::SameText),
        2 => Just(UserFile::Override),
        1 => Just(UserFile::OldFormat),
        1 => Just(UserFile::NewerFormat),
        1 => Just(UserFile::Broken),
    ];
    let step = (
        prop::collection::vec(change(), 1..=2),
        prop::option::weighted(0.3, change()),
    )
        .prop_map(|(changes, while_held)| Step {
            changes,
            while_held,
            refused: false,
        });
    (
        prop::collection::vec(any::<bool>(), n),
        prop::collection::vec(file, n),
        prop::option::weighted(0.3, change()),
        prop::collection::vec(step, 0..=4),
    )
        .prop_map(|(on, files, during_start, steps)| Case {
            on,
            files,
            during_start,
            steps,
        })
}

fn fixed_cases() -> Vec<(&'static str, Case)> {
    let n = BUNDLED_SIDECARS.len();
    let untouched = Case {
        on: vec![false; n],
        files: vec![UserFile::Absent; n],
        during_start: None,
        steps: vec![],
    };
    let switch_on = |provider| Change::Switch { provider, on: true };
    let consent = |grant| Change::Consent {
        provider: "gcal",
        grant,
    };
    let alone = |change| Step {
        changes: vec![change],
        while_held: None,
        refused: false,
    };
    vec![
        (
            "a run that read the store before a change is overtaken by the run of that change",
            Case {
                steps: vec![Step {
                    changes: vec![switch_on("todoist")],
                    while_held: Some(switch_on("gcal")),
                    refused: false,
                }],
                ..untouched.clone()
            },
        ),
        (
            "a switch turns on while the first projection of start is under way",
            Case {
                during_start: Some(switch_on("todoist")),
                ..untouched.clone()
            },
        ),
        (
            "a consent flow starts while the first projection of start is under way",
            Case {
                during_start: Some(consent(false)),
                ..untouched.clone()
            },
        ),
        (
            "a consent flow starts and is refused",
            Case {
                steps: vec![alone(consent(false)), alone(consent(false))],
                ..untouched.clone()
            },
        ),
        (
            "a consent flow starts and is granted",
            Case {
                files: vec![UserFile::Override; n],
                steps: vec![alone(consent(true)), alone(consent(true))],
                ..untouched.clone()
            },
        ),
        (
            "a switch turns on while the run that a consent answer causes is held",
            Case {
                steps: vec![
                    alone(consent(false)),
                    Step {
                        while_held: Some(switch_on("todoist")),
                        ..alone(consent(false))
                    },
                ],
                ..untouched.clone()
            },
        ),
        (
            "a later projection fails, and the next change repairs the table",
            Case {
                steps: vec![
                    Step {
                        refused: true,
                        ..alone(switch_on("todoist"))
                    },
                    alone(switch_on("gcal")),
                ],
                ..untouched.clone()
            },
        ),
        (
            "every kind of user file, and nothing changes",
            Case {
                files: [
                    UserFile::Absent,
                    UserFile::SameText,
                    UserFile::Override,
                    UserFile::OldFormat,
                    UserFile::NewerFormat,
                    UserFile::Broken,
                ]
                .into_iter()
                .cycle()
                .take(n)
                .collect(),
                ..untouched
            },
        ),
    ]
}

/// Hands the consent page's address to the test in place of a browser.
struct ConsentPage(Mutex<Option<tokio::sync::oneshot::Sender<String>>>);

impl holon_mcp_client::oauth_bootstrap::BrowserOpener for ConsentPage {
    fn open(&self, url: &str) -> anyhow::Result<()> {
        self.0
            .lock()
            .expect("consent page")
            .take()
            .expect("one flow opens one page")
            .send(url.to_string())
            .map_err(|url| anyhow::anyhow!("nobody waits for the consent page {url}"))
    }
}

struct WaitingFlow {
    page: String,
    outcome: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl WaitingFlow {
    /// The user's answer: the redirect that a browser would follow.
    async fn answer(self, grant: bool) {
        let param = |name: &str| {
            self.page
                .split(['?', '&'])
                .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or_else(|| panic!("the consent page has no {name}: {}", self.page))
        };
        let port: u16 = param("redirect_uri")
            .strip_prefix("http%3A%2F%2F127.0.0.1%3A")
            .expect("a loopback redirect")
            .parse()
            .expect("a port");
        let answer = if grant {
            "code=granted"
        } else {
            "error=access_denied"
        };
        let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("the flow listens for its redirect");
        sock.write_all(
            format!(
                "GET /?{answer}&state={} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                param("state")
            )
            .as_bytes(),
        )
        .await
        .expect("send the redirect");
        let outcome = self.outcome.await.expect("the consent flow must not panic");
        assert_eq!(outcome.is_ok(), grant, "consent flow outcome: {outcome:?}");
    }
}

/// A token endpoint that grants every exchange.
async fn token_endpoint() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the token endpoint");
    let addr = listener.local_addr().expect("token endpoint address");
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut request = vec![0u8; 8192];
            let _read = sock.read(&mut request).await.expect("read the exchange");
            let body = r#"{"access_token":"a","expires_in":3599,"refresh_token":"r"}"#;
            sock.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .expect("grant the exchange");
        }
    });
    format!("http://{addr}/token")
}

fn write_private(path: &std::path::Path, text: &str) {
    std::fs::write(path, text).expect("write credential");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .expect("restrict credential");
    }
}

/// What the user did, kept beside the product's own state.
#[derive(Clone, PartialEq)]
struct Expected {
    enabled: bool,
    configured: bool,
    progress: ConfigureProgress,
}

struct World {
    dir: tempfile::TempDir,
    vm: Arc<IntegrationsSettingsVm>,
    store: Arc<IntegrationConfigStore>,
    files: BTreeMap<&'static str, UserFile>,
    /// The text that governs each provider.
    winners: BTreeMap<&'static str, String>,
    expected: BTreeMap<&'static str, Expected>,
    flows: BTreeMap<&'static str, WaitingFlow>,
}

impl World {
    fn new(case: &Case, token_url: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut files = BTreeMap::new();
        let mut winners = BTreeMap::new();
        let mut expected = BTreeMap::new();
        let mut on = Vec::new();
        for ((bundled, &file), &enabled) in BUNDLED_SIDECARS.iter().zip(&case.files).zip(&case.on) {
            let provider = bundled.provider;
            let text = file.text(bundled, token_url);
            if let Some(text) = &text {
                std::fs::write(dir.path().join(format!("{provider}.yaml")), text)
                    .expect("install the user's file");
            }
            let winner = match file {
                UserFile::Override => text.expect("an override has a text"),
                _ => bundled.yaml.to_string(),
            };
            files.insert(provider, file);
            winners.insert(provider, winner);
            expected.insert(
                provider,
                Expected {
                    enabled,
                    configured: false,
                    progress: ConfigureProgress::Idle,
                },
            );
            if enabled {
                on.push(provider);
            }
        }
        for provider in CONSENT_PROVIDERS {
            for part in ["id", "secret"] {
                write_private(&dir.path().join(format!("{provider}-client-{part}")), "x");
            }
        }
        let store = store_with(dir.path(), &on);
        let vm = Arc::new(IntegrationsSettingsVm::new(
            store.clone(),
            holon_mcp_client::CredentialRoot::new(dir.path()),
        ));
        Self {
            dir,
            vm,
            store,
            files,
            winners,
            expected,
            flows: BTreeMap::new(),
        }
    }

    async fn apply(&mut self, change: &Change) {
        match *change {
            Change::Switch { provider, on } => {
                self.vm.set_enabled(provider, on).expect("switch");
                self.expected.get_mut(provider).expect("bundled").enabled = on;
            }
            Change::Consent { provider, grant } => {
                let grant = grant && self.files[provider] == UserFile::Override;
                let row = self.expected.get_mut(provider).expect("bundled");
                if let Some(flow) = self.flows.remove(provider) {
                    flow.answer(grant).await;
                    row.progress = if grant {
                        row.enabled = true;
                        row.configured = true;
                        ConfigureProgress::Succeeded
                    } else {
                        ConfigureProgress::Failed(String::new())
                    };
                } else {
                    let (page_tx, page_rx) = tokio::sync::oneshot::channel();
                    let vm = self.vm.clone();
                    let outcome = tokio::spawn(async move {
                        let browser = ConsentPage(Mutex::new(Some(page_tx)));
                        vm.configure(provider, &browser, Duration::from_secs(600))
                            .await
                    });
                    let page = page_rx.await.expect("the flow opens the consent page");
                    self.flows.insert(provider, WaitingFlow { page, outcome });
                    row.progress = ConfigureProgress::AwaitingConsent;
                }
            }
        }
    }

    /// Where a projection writes the row of `change`.
    fn row_of(&self, change: &Change) -> usize {
        self.store
            .roster()
            .entries()
            .iter()
            .position(|entry| entry.name.as_str() == change.provider())
            .expect("a change names a provider of the roster")
    }

    /// Each provider's content is the parse of the text that governs it.
    fn content_faults(&self) -> Vec<String> {
        let installed =
            holon_mcp_client::integration_config::scan_installed_sidecars(self.dir.path())
                .expect("scan the user's files");
        let value = |config: &IntegrationFileConfig| {
            (
                serde_yaml::to_value(config).expect("config serializes"),
                serde_yaml::to_value(config.sidecar()).expect("sidecar serializes"),
            )
        };
        let mut faults = Vec::new();
        for entry in self.store.roster().entries() {
            let provider = entry.name.as_str();
            let content = holon_mcp_client::provider_content_from(entry, &installed)
                .unwrap_or_else(|e| panic!("'{provider}' has content: {e:#}"));
            let winner =
                IntegrationFileConfig::from_yaml(&self.winners[provider]).expect("winner parses");
            if value(&content.config) != value(&winner) {
                faults.push(format!(
                    "content: '{provider}' does not carry the text that governs it"
                ));
            }
            if content.superseded.is_some() != self.files[provider].is_passed_over() {
                faults.push(format!(
                    "content: '{provider}' with {:?} discloses {:?}",
                    self.files[provider], content.superseded
                ));
            }
        }
        faults
    }

    /// Where `table` contradicts what the user did.
    fn row_faults(&self, table: &Mirror) -> Vec<String> {
        let mut faults = Vec::new();
        for (provider, expected) in &self.expected {
            let row = &table[&integration_row_id(provider)];
            let winner =
                IntegrationFileConfig::from_yaml(&self.winners[provider]).expect("winner parses");
            let said = row["configure_progress"].as_string().expect("text");
            let progress = expected.progress.message().unwrap_or_default();
            let progress_fits = match expected.progress {
                ConfigureProgress::Failed(_) => said.starts_with(&progress),
                _ => said == progress,
            };
            let config_status = if expected.configured {
                "configured"
            } else {
                "unconfigured"
            };
            if row["enabled"] != holon_api::Value::Integer(i64::from(expected.enabled))
                || row["config_status"].as_string() != Some(config_status)
                || row["display_name"].as_string() != winner.display_name.as_deref()
                || !progress_fits
            {
                faults.push(format!(
                    "at rest: the row of '{provider}' contradicts the user's actions: {row:?}"
                ));
            }
        }
        faults
    }
}

/// The derived columns of `integration_state`, by row id. `status` belongs to
/// the connect tasks and the two stamps are not derived from the store.
type Mirror = BTreeMap<String, BTreeMap<&'static str, holon_api::Value>>;

async fn mirror(db: &holon::storage::DbHandle) -> Mirror {
    let columns: Vec<&'static str> = TABLE_COLUMNS
        .iter()
        .copied()
        .filter(|c| !["status", "updated_at", "_change_origin"].contains(c))
        .collect();
    db.query(
        &format!("SELECT {} FROM integration_state", columns.join(", ")),
        HashMap::new(),
    )
    .await
    .expect("read the mirror")
    .into_iter()
    .map(|row| {
        let id = row["id"].as_string().expect("a row id").to_string();
        (id, columns.iter().map(|&c| (c, row[c].clone())).collect())
    })
    .collect()
}

struct Rig {
    db: holon::storage::DbHandle,
    /// A second database, which only [`Rig::fresh_projection`] writes.
    scratch: holon::storage::DbHandle,
    watch: Arc<StatementWatch>,
    token_url: String,
    /// How often the test got into each of [`SITUATIONS`].
    reached: Mutex<BTreeMap<&'static str, usize>>,
}

/// What the cases must get into, or the properties hold for want of a trial.
const SITUATIONS: [&str; 14] = [
    "file Absent",
    "file SameText",
    "file Override",
    "file OldFormat",
    "file NewerFormat",
    "file Broken",
    "consent asked",
    "consent granted",
    "consent refused",
    "switch while a run is held",
    "consent change while a run is held",
    "change during start",
    "two changes in one step",
    "failed projection",
];

impl Rig {
    fn reach(&self, situation: &'static str) {
        assert!(SITUATIONS.contains(&situation), "unlisted: {situation}");
        *self
            .reached
            .lock()
            .expect("the situation counts")
            .entry(situation)
            .or_default() += 1;
    }

    async fn apply(&self, world: &mut World, change: &Change) {
        world.apply(change).await;
        if let Change::Consent { provider, .. } = change {
            self.reach(match world.expected[provider].progress {
                ConfigureProgress::AwaitingConsent => "consent asked",
                ConfigureProgress::Succeeded => "consent granted",
                ConfigureProgress::Failed(_) => "consent refused",
                ConfigureProgress::Idle => unreachable!("a consent change moves the flow"),
            });
        }
    }

    /// Applies `change` while a run waits between the read and the write of the
    /// row that it touches.
    async fn apply_while_held(&self, world: &mut World, change: &Change) {
        self.watch.until("a projection is held", |s| s.held).await;
        self.apply(world, change).await;
        self.reach(match change {
            Change::Switch { .. } => "switch while a run is held",
            Change::Consent { .. } => "consent change while a run is held",
        });
    }

    /// Applies `change` while the table is away, and brings the table back once
    /// the failure is logged.
    async fn apply_refused(&self, world: &mut World, change: &Change) {
        self.db
            .execute_ddl("ALTER TABLE integration_state RENAME TO integration_state_away")
            .await
            .expect("take the table away");
        self.apply(world, change).await;
        self.watch
            .until("the failed projection is logged", |s| s.failures > 0)
            .await;
        self.db
            .execute_ddl("ALTER TABLE integration_state_away RENAME TO integration_state")
            .await
            .expect("bring the table back");
        // A failed projection sends no prune, so the counts start again.
        let mut s = self.watch.lock();
        *s = Statements {
            side_by_side: s.side_by_side,
            ..Statements::default()
        };
        drop(s);
        self.reach("failed projection");
    }

    /// What one projection writes over the current state.
    async fn fresh_projection(&self, world: &World) -> Mirror {
        IntegrationStateProjector::new(self.scratch.clone(), world.vm.clone())
            .project()
            .with_subscriber(tracing::subscriber::NoSubscriber::default())
            .await
            .expect("fresh projection");
        mirror(&self.scratch).await
    }

    /// Waits until no projection is under way and the table equals the store.
    async fn settles(&self, world: &World, when: &str) -> Vec<String> {
        let expected = self.fresh_projection(world).await;
        let deadline = Instant::now() + SETTLE_BOUND;
        loop {
            let idle = {
                let s = self.watch.lock();
                s.upserts == s.finished * BUNDLED_SIDECARS.len()
            };
            let table = mirror(&self.db).await;
            if idle && table == expected {
                return world.row_faults(&table);
            }
            if Instant::now() > deadline {
                let stale: Vec<_> = expected
                    .iter()
                    .filter(|(id, row)| table.get(*id) != Some(*row))
                    .collect();
                return vec![format!(
                    "at rest: {when} the table never equals a fresh projection (idle: {idle}); \
                     expected {stale:?}"
                )];
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Every property that `case` breaks.
    async fn faults(&self, case: &Case) -> Vec<String> {
        self.db
            .execute_values("DELETE FROM integration_state", vec![])
            .await
            .expect("empty the mirror");
        *self.watch.lock() = Statements::default();

        let mut world = World::new(case, &self.token_url);
        for file in &case.files {
            self.reach(match file {
                UserFile::Absent => "file Absent",
                UserFile::SameText => "file SameText",
                UserFile::Override => "file Override",
                UserFile::OldFormat => "file OldFormat",
                UserFile::NewerFormat => "file NewerFormat",
                UserFile::Broken => "file Broken",
            });
        }
        let mut faults = world.content_faults();
        let shutdown = Arc::new(holon_api::lifecycle::SessionShutdown::new());
        let start = {
            let projector = Arc::new(IntegrationStateProjector::new(
                self.db.clone(),
                world.vm.clone(),
            ));
            let shutdown = shutdown.clone();
            async move { projector.start(&shutdown).await }
        };

        if let Some(change) = &case.during_start {
            let hold = self.watch.hold_next_run_at(world.row_of(change));
            let started = tokio::spawn(start);
            self.apply_while_held(&mut world, change).await;
            self.reach("change during start");
            drop(hold);
            started.await.expect("start panicked").expect("start");
            faults.extend(self.settles(&world, "after start").await);
        } else {
            start.await.expect("start");
            let upserts = self.watch.lock().upserts;
            if mirror(&self.db).await != self.fresh_projection(&world).await {
                faults.push("at rest: the table is not built when start returns".to_string());
            }
            if upserts != BUNDLED_SIDECARS.len() {
                faults.push(format!(
                    "one projection per start: start sent {upserts} upserts for {} rows",
                    BUNDLED_SIDECARS.len()
                ));
            }
        }

        for (nr, step) in case.steps.iter().enumerate() {
            if step.refused {
                let [change] = step.changes.as_slice() else {
                    panic!("a refused step has one change: {step:?}");
                };
                self.apply_refused(&mut world, change).await;
                continue;
            }
            let hold = step
                .while_held
                .as_ref()
                .map(|change| self.watch.hold_next_run_at(world.row_of(change)));
            let before = world.expected.clone();
            for change in &step.changes {
                self.apply(&mut world, change).await;
            }
            if step.changes.len() == 2 {
                self.reach("two changes in one step");
            }
            match &step.while_held {
                // Without a new state, no projection has to follow.
                Some(change) if world.expected == before => self.apply(&mut world, change).await,
                Some(change) => {
                    let finished = self.watch.lock().finished;
                    self.apply_while_held(&mut world, change).await;
                    let deadline = Instant::now() + OVERTAKE_BOUND;
                    while self.watch.lock().finished == finished && Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
                None => {}
            }
            drop(hold);
            let stale = self.settles(&world, &format!("after step {nr}")).await;
            if !stale.is_empty() {
                faults.extend(stale);
                break;
            }
        }

        for flow in world.flows.values() {
            flow.outcome.abort();
        }
        shutdown
            .shutdown(SETTLE_BOUND)
            .await
            .expect("the projector stops");
        if self.watch.lock().side_by_side {
            faults.push("in turn: two projections ran side by side".to_string());
        }
        faults
    }
}

/// After `start`, and after every change of the store or of a consent flow, the
/// table comes to rest equal to the store; `start` projects once; projections
/// run in turn; and each provider's content is the text that governs it.
///
/// Not drawn: connections that a file introduces, and files that change while
/// the app runs — no signal announces either. A refused projection is a fixed
/// case only.
#[test]
fn the_mirror_follows_the_store() {
    let (rt, watch, _guard) = watched_runtime(4);
    let dir = tempfile::tempdir().expect("tempdir");
    // The engines own the databases' actors, so they live as long as the rig.
    let (rig, _engines) = rt.block_on(async {
        let (engine, _) = fresh_engine(dir.path().join("mirror.db")).await;
        let (scratch, _) = fresh_engine(dir.path().join("scratch.db")).await;
        let rig = Rig {
            db: engine.db_handle().clone(),
            scratch: scratch.db_handle().clone(),
            watch,
            token_url: token_endpoint().await,
            reached: Mutex::default(),
        };
        (rig, [engine, scratch])
    });

    let broken: Vec<String> = fixed_cases()
        .into_iter()
        .filter_map(|(name, case)| {
            println!("fixed case: {name}");
            let faults = rt.block_on(rig.faults(&case));
            (!faults.is_empty()).then(|| format!("{} (case: {name})", faults.join("; ")))
        })
        .collect();
    // The known-red classifier reads only the first line.
    assert!(broken.is_empty(), "{}", broken.join("; "));

    TestRunner::new(ProptestConfig {
        cases: 16,
        max_shrink_iters: 40,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&case(), |case| {
        // Printed at once: the search for a smaller case can outlast the test's
        // time limit, and a red must not look like a hang.
        println!("drawn case: {case:?}");
        let faults = rt.block_on(rig.faults(&case));
        if !faults.is_empty() {
            println!("RED: {}", faults.join("; "));
        }
        prop_assert!(faults.is_empty(), "{}", faults.join("; "));
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));

    let reached = rig.reached.lock().expect("the situation counts");
    println!("reached: {reached:?}");
    let missed: Vec<_> = SITUATIONS
        .iter()
        .filter(|situation| !reached.contains_key(*situation))
        .collect();
    assert!(missed.is_empty(), "no case got into {missed:?}");
}

/// A mirror that was never built leaves the section silently empty, so the boot
/// step must hear of it. One case: the refusal has no input to vary.
#[test]
fn start_gives_back_the_error_of_its_first_projection() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, _) = fresh_engine(dir.path().join("fresh.db")).await;
        let db = engine.db_handle();
        db.execute_ddl("DROP TABLE integration_state")
            .await
            .expect("take the table away");
        let store = store_with(dir.path(), &["todoist"]);
        let error = Arc::new(projector_over(db.clone(), store))
            .start(&holon_api::lifecycle::SessionShutdown::new())
            .await
            .expect_err("start must not succeed without its table");
        assert!(
            format!("{error:#}").contains("integration_state"),
            "the error names what failed: {error:#}"
        );
    });
}

/// A quit while the first projection writes: `start` succeeds, and a change
/// after the quit starts no projection. One case: the hold fixes the moment.
#[test]
fn no_projection_starts_after_a_quit() {
    // One worker: a held run that kept it would stop the timers of this test.
    let (rt, watch, _guard) = watched_runtime(1);
    rt.block_on(async {
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, _) = fresh_engine(dir.path().join("fresh.db")).await;
        let store = store_with(dir.path(), &[]);
        let vm = Arc::new(IntegrationsSettingsVm::new(
            store,
            holon_mcp_client::CredentialRoot::new(dir.path()),
        ));
        let shutdown = Arc::new(holon_api::lifecycle::SessionShutdown::new());
        let hold = watch.hold_next_run_at(0);
        let started = tokio::spawn({
            let projector = Arc::new(IntegrationStateProjector::new(
                engine.db_handle().clone(),
                vm.clone(),
            ));
            let shutdown = shutdown.clone();
            async move { projector.start(&shutdown).await }
        });
        watch
            .until("start's first projection is held", |s| s.held)
            .await;
        shutdown.token().cancel();
        vm.set_enabled("todoist", true).expect("switch");
        drop(hold);
        started
            .await
            .expect("start panicked on a quit")
            .expect("start failed on a quit");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let upserts = watch.lock().upserts;
        assert!(
            upserts <= BUNDLED_SIDECARS.len(),
            "a second projection ran after the quit: {upserts} upserts"
        );
    });
}
