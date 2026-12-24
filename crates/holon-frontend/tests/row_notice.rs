//! From org text to the row: a task that waits for what nobody can do says so
//! on its own row, for as long as it is so.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use futures_signals::signal::SignalExt;
use futures_signals::signal_vec::SignalVecExt;
use holon_api::EntityUri;
use holon_api::Value;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::BuilderServicesSlot;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::reactive::RenderInterpreterInjectorExt;
use holon_frontend::reactive_view_model::ReactiveViewModel;

const DEADLINE: Duration = Duration::from_secs(60);

const PAGE: &str = "#+ID: waits
* TODO waiter
:PROPERTIES:
:ID: waiter
:REQUIRES: target
:END:
* TODO ready
:PROPERTIES:
:ID: ready
:END:
";
const TARGET: &str = "#+ID: other
* TODO target
:PROPERTIES:
:ID: target
:END:
";

fn collect_badges(node: &serde_json::Value, labels: &mut Vec<String>) {
    match node {
        serde_json::Value::Object(map) => {
            if map.get("widget").and_then(|w| w.as_str()) == Some("badge") {
                labels.push(map["label"].as_str().unwrap().to_string());
            }
            map.values().for_each(|v| collect_badges(v, labels));
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| collect_badges(v, labels)),
        _ => {}
    }
}

fn badges(tree: &ReactiveViewModel) -> Vec<String> {
    let mut labels = Vec::new();
    collect_badges(&serde_json::to_value(tree.snapshot()).unwrap(), &mut labels);
    labels
}

async fn wait_for_badges(tree: &ReactiveViewModel, expected: &[&str]) -> Duration {
    let start = Instant::now();
    while badges(tree) != expected {
        assert!(
            start.elapsed() < DEADLINE,
            "the page shows the notices {:?}, not {expected:?}",
            badges(tree)
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    start.elapsed()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_task_says_why_until_its_target_comes_in_another_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Waits.org"), PAGE).unwrap();
    let bus = Arc::new(holon_conditions::ConditionBus::new());
    let store: Arc<dyn holon_secrets::KeychainStore> =
        Arc::new(holon_secrets::InMemoryKeychainStore::new());
    let (session, _backend, injector) = holon_app::new_from_config_with_di(
        HolonConfig {
            db_path: Some(dir.path().join("row-notice.db")),
            vault: VaultConfig {
                root: Some(dir.path().to_path_buf()),
            },
            ..Default::default()
        },
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            Arc::new(holon_api::SystemClock),
        ),
        dir.path().to_path_buf(),
        HashSet::new(),
        Arc::clone(&bus),
        move |injector| {
            injector.override_provider::<holon_secrets::DeviceKeychain>(fluxdi::Provider::root(
                move |_| Arc::new(holon_secrets::DeviceKeychain(store.clone())),
            ));
            let slot = injector.resolve::<BuilderServicesSlot>();
            injector.set_render_interpreter(holon_frontend::reactive::make_interpret_fn(
                slot.0.clone(),
            ));
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the session boots");
    let engine = injector.resolve::<ReactiveEngine>();
    let slot = injector.resolve::<BuilderServicesSlot>();
    let services: Arc<dyn BuilderServices> = engine.clone();
    assert!(slot.0.set(services).is_ok());

    let focus = [
        ("region".to_string(), Value::String("main".into())),
        ("block_id".to_string(), Value::String("block:waits".into())),
    ];
    session
        .execute_operation(
            &holon_api::EntityName::new("navigation"),
            "focus",
            focus.into_iter().collect(),
        )
        .await
        .expect("focus the page");
    let results = engine.ensure_watching(&EntityUri::block("waits"));
    let three_rows = results.row_signal_vec().len().map(|n| n == 3);
    tokio::time::timeout(DEADLINE, three_rows.wait_for(true))
        .await
        .expect("the page and its two tasks are rows");
    let (expr, rows) = results.snapshot();
    let tree = holon_frontend::reactive::interpret_pure(&expr, &rows, &*engine);
    let json = serde_json::to_string(&tree.snapshot()).unwrap();
    assert!(json.contains("waiter") && json.contains("ready"), "{json}");

    let start = Instant::now();
    while !bus.current().iter().any(|c| c.subject == "block:waiter") {
        assert!(start.elapsed() < DEADLINE, "no notice was raised");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    wait_for_badges(&tree, &["Waits for a task that does not exist"]).await;
    std::fs::write(dir.path().join("Other.org"), TARGET).unwrap();
    let time = wait_for_badges(&tree, &[]).await;
    println!("from the write of the target's file to the row without its notice: {time:?}");
}
