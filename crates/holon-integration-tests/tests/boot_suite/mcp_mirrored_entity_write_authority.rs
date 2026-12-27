//! Who writes an entity a connector mirrors, on every boot.
//!
//! An entity the connector writes has the connector as its only writer: a
//! second, derived writer would put rows into the mirror that the system of
//! record never sees. An entity the connector only reads has no writer: the
//! next refresh would replace a local edit, so the edit is refused with words
//! that name the connector.
//!
//! Both boots are asserted because a declaration that survived in the database
//! only shows up the second time.
//!
//! @pbt kind harness
//! @pbt covers mcp-mirrored-entity-write-authority — write authority for
//! mirrored entities is decided by what the connector writes, across a restart
//! @pbt covers mcp-read-only-mirror-refusal — a write to a mirror the connector
//! only reads is refused naming the connector, and its rows stay the peer's
//! @pbt overlaps general_e2e_composed_pbt — kept: the composed keystone boots
//! the same connector but asserts only its first boot; this file asserts the
//! authority survives the restart over a persisted database

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use holon::api::operation_dispatcher::OperationDispatcher;
use holon_api::EntityName;
use holon_api::Value;
use holon_core::integration_attribution::IntegrationAttribution;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::fake_mcp_module::DISPLAY_NAME;
use holon_integration_tests::fake_mcp_module::FakeConnector;
use holon_integration_tests::fake_mcp_module::FakeEntity;
use holon_integration_tests::fake_mcp_module::FakeMcpPeer;
use holon_integration_tests::fake_mcp_module::FakeRows;
use holon_integration_tests::fake_mcp_module::FakeTool;
use holon_integration_tests::fake_mcp_module::PROVIDER_NAME;
use holon_integration_tests::polling::Probe;
use holon_integration_tests::polling::wait_until;
use holon_pbt_core::capabilities::IntegrationConnectTiming;
use proptest::prelude::*;

const HANG: Duration = Duration::from_secs(60);
const LOCAL_WRITES: [&str; 3] = ["set_field", "create", "delete"];

#[derive(Debug, Clone)]
struct Case {
    connector: FakeConnector,
    /// Per boot: whether writes arrive while the peer has not answered yet.
    held: [bool; 2],
}

/// The op names each registered provider advertises for `entity`, one entry per
/// provider that claims it.
async fn authorities_for(env: &TestEnvironment, entity: &str) -> Vec<Vec<String>> {
    let entity = EntityName::new(entity);
    env.injector()
        .expect("session must be running")
        .resolve_async::<OperationDispatcher>()
        .await
        .providers()
        .iter()
        .filter_map(|provider| {
            let ops: Vec<String> = provider
                .operations()
                .iter()
                .filter(|op| op.entity_name == entity)
                .map(|op| op.name.clone())
                .collect();
            (!ops.is_empty()).then_some(ops)
        })
        .collect()
}

/// The words `op` on row `a` of `table` is refused with.
async fn refusal_of(env: &TestEnvironment, table: &str, op: &str) -> String {
    let text = |v: &str| Value::String(v.to_string());
    let params = HashMap::from([
        (
            "id".to_string(),
            text(&format!("{}:a", EntityName::new(table))),
        ),
        ("field".to_string(), text("title")),
        ("value".to_string(), text("mine")),
        ("title".to_string(), text("mine")),
    ]);
    match env.execute_operation(table, op, params).await {
        Ok(()) => panic!("{table}.{op} was accepted, but nothing local may write a mirror"),
        Err(refusal) => format!("{refusal:#}"),
    }
}

async fn wait_live(env: &TestEnvironment, table: &str) {
    let attribution = env
        .injector()
        .expect("session must be running")
        .resolve::<IntegrationAttribution>();
    wait_until("the connector is live", HANG, || async {
        let owner = attribution
            .owner_of(table)
            .expect("a mirrored table is declared at boot");
        if owner.status.serves_operations() {
            Probe::Reached(())
        } else {
            Probe::NotYet(owner.status.label().to_string())
        }
    })
    .await
    .unwrap_or_else(|hung| panic!("{hung}"));
}

async fn rows_of(env: &TestEnvironment, table: &str) -> FakeRows {
    let column = |row: &holon_api::widget_spec::DataRow, name: &str| {
        row.get(name)
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| panic!("a row of {table} has no {name}: {row:?}"))
            .to_string()
    };
    env.query_sql(&format!("SELECT id, title FROM {table} ORDER BY id"))
        .await
        .unwrap_or_else(|e| panic!("reading {table}: {e:#}"))
        .iter()
        .map(|row| {
            let id = column(row, "id");
            let (_, local) = id.split_once(':').expect("a mirrored id names its entity");
            (local.to_string(), column(row, "title"))
        })
        .collect()
}

/// What the peer serves for `entity` in `round`: a refresh changes one row and
/// adds one.
fn feed(entity: &FakeEntity, round: usize) -> FakeRows {
    if !entity.synced {
        return Vec::new();
    }
    let mut rows = vec![("a".to_string(), format!("remote {round}"))];
    rows.extend((0..=round).map(|n| (format!("b{n}"), "remote".to_string())));
    rows
}

async fn assert_writers(env: &TestEnvironment, connector: &FakeConnector, at: &str) {
    for entity in &connector.entities {
        let table = connector.table(entity);
        let claimed = authorities_for(env, &table).await;
        let expected: Vec<Vec<String>> = entity.op_name().map(|op| vec![op]).into_iter().collect();
        assert_eq!(
            claimed, expected,
            "[{at}] '{table}' may be served by the connector's own tool and by nothing else"
        );
        // A sidecar entity that stays routable under its raw key is a second
        // identity for one entity: writes aimed at the prefixed name never
        // reach the connector.
        if connector.prefixed {
            let raw = format!("fake_{}", entity.name);
            let stray = authorities_for(env, &raw).await;
            assert!(
                stray.is_empty(),
                "[{at}] '{raw}' is the sidecar's internal key, yet it is routable: {stray:?}"
            );
        }

        for op in LOCAL_WRITES {
            let refusal = refusal_of(env, &table, op).await;
            if entity.tool == FakeTool::Write {
                assert!(
                    refusal.contains("No provider registered for entity"),
                    "[{at}] the connector writes '{table}', so its missing '{op}' is a wiring \
                     error: {refusal}"
                );
            } else {
                assert!(
                    refusal.ends_with(&format!(
                        ": This comes from {DISPLAY_NAME}. Change it there."
                    )),
                    "[{at}] the connector only reads '{table}', so '{op}' must be refused with \
                     words that say where to change it: {refusal}"
                );
            }
        }
    }
}

async fn boots_twice(rt: Arc<tokio::runtime::Runtime>, case: Case) {
    let Case { connector, held } = case;
    let mut env = TestEnvironment::new(rt).expect("TestEnvironment::new");
    env.set_enable_loro(false);

    // One refresh while the first session runs, one while Holon is closed.
    for (boot, rounds) in [0..2, 2..3].into_iter().enumerate() {
        let held = held[boot];
        let timing = if held {
            IntegrationConnectTiming::AfterSessionResolve
        } else {
            IntegrationConnectTiming::Instant
        };
        let peer = FakeMcpPeer::start_serving(timing, connector.clone()).await;
        for entity in &connector.entities {
            peer.publish(entity, feed(entity, rounds.start)).await;
        }
        peer.install(env.temp_dir.path());
        env.start_app(true).await.expect("start_app");

        if held {
            for entity in &connector.entities {
                let table = connector.table(entity);
                for op in LOCAL_WRITES {
                    let refusal = refusal_of(&env, &table, op).await;
                    assert!(
                        refusal.contains(PROVIDER_NAME) && refusal.contains("status: Connecting"),
                        "[boot {boot}] a write before the connector answers must be refused \
                         naming it and its state: {refusal}"
                    );
                }
            }
            peer.release();
        }
        wait_live(&env, &connector.table(&connector.entities[0])).await;

        for round in rounds.clone() {
            if round > rounds.start {
                for entity in connector.entities.iter().filter(|e| e.synced) {
                    peer.publish(entity, feed(entity, round)).await;
                }
            }
            for entity in &connector.entities {
                let table = connector.table(entity);
                let served = feed(entity, round);
                wait_until(
                    &format!("[boot {boot}, round {round}] {table} holds {served:?}"),
                    HANG,
                    || async {
                        let rows = rows_of(&env, &table).await;
                        if rows == served {
                            Probe::Reached(())
                        } else {
                            Probe::NotYet(format!("{rows:?}"))
                        }
                    },
                )
                .await
                .unwrap_or_else(|hung| panic!("{hung}"));
            }
            assert_writers(&env, &connector, &format!("boot {boot}, round {round}")).await;
            for entity in &connector.entities {
                let table = connector.table(entity);
                assert_eq!(
                    rows_of(&env, &table).await,
                    feed(entity, round),
                    "[boot {boot}, round {round}] a refused write changed '{table}'"
                );
            }
        }
        env.stop_app().await.expect("stop_app");
    }
}

fn check(case: Case) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime"),
    );
    rt.block_on(boots_twice(rt.clone(), case));
}

/// Every kind of mirror at once.
fn every_kind(prefixed: bool, held: [bool; 2]) -> Case {
    let mut connector = FakeConnector {
        prefixed,
        ..FakeConnector::default()
    };
    connector.entities.push(FakeEntity {
        name: "feed",
        tool: FakeTool::None,
        synced: true,
    });
    Case { connector, held }
}

fn any_case() -> impl Strategy<Value = Case> {
    let tool = prop_oneof![
        Just(FakeTool::None),
        Just(FakeTool::Read),
        Just(FakeTool::Write)
    ];
    (
        proptest::sample::subsequence(vec!["probe", "shadow", "readonly", "feed"], 1..=4),
        proptest::collection::vec((tool, any::<bool>()), 4),
        any::<bool>(),
        any::<[bool; 2]>(),
    )
        .prop_map(|(names, kinds, prefixed, held)| Case {
            connector: FakeConnector {
                prefixed,
                entities: names
                    .into_iter()
                    .zip(kinds)
                    .map(|(name, (tool, synced))| FakeEntity { name, tool, synced })
                    .collect(),
            },
            held,
        })
}

#[test]
fn mirrored_entity_keeps_the_connector_as_its_only_write_authority() {
    check(every_kind(true, [false, true]));
    check(every_kind(false, [true, false]));
    if let Err(e) = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 4,
        max_shrink_iters: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&any_case(), |case| {
        check(case);
        Ok(())
    }) {
        panic!("generated: {e}");
    }
}
