//! `LoroBlockOrdering::update_in_tree` is the whole org→block write path of a
//! no-Turso session, so an edge field it leaves in the param bag is an
//! authored drawer lost: it is stored as a property, and the Loro read
//! boundary strips edge columns out of properties.
//!
//! @pbt kind harness
//! @pbt covers loro-seam-edge-fields — every `EdgeField` a create/update
//! param bag carries reaches the block's typed junction slot, and an update
//! leaves every field it does not name as it is

use std::sync::Arc;

use holon_api::EdgeField;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_api::repository::CoreOperations;
use holon_app::loro_seams::LoroBlockOrdering;
use holon_core::block_ordering::BlockOrdering;
use holon_loro::loro_backend::LoroBackend;
use holon_loro::loro_document::LoroDocument;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

async fn seam() -> (Arc<LoroBackend>, String, LoroBlockOrdering) {
    let doc = LoroDocument::new("seam-test".to_string()).expect("loro doc");
    let backend = Arc::new(LoroBackend::from_document(
        Arc::new(doc),
        std::sync::Arc::new(holon_api::SystemClock),
    ));
    let root = backend.create_placeholder_root("root").await.expect("root");
    let seam = LoroBlockOrdering::new(backend.clone());
    (backend, root, seam)
}

#[tokio::test]
async fn update_in_tree_routes_every_edge_field_to_its_junction() {
    let (backend, root, seam) = seam().await;

    let mut params: StorageEntity = StorageEntity::new();
    params.insert("id".into(), Value::String("block:step".into()));
    params.insert("parent_id".into(), Value::String(root.clone()));
    params.insert("content".into(), Value::String("a step".into()));
    params.insert(
        "tags".into(),
        Value::Array(vec![Value::String("task".into())]),
    );
    params.insert(
        "requires".into(),
        Value::Array(vec![Value::String("block:dep".into())]),
    );
    params.insert(
        "advice_suppressed".into(),
        Value::Array(vec![Value::String("block:lesson".into())]),
    );
    params.insert(
        "contributes_to".into(),
        Value::Array(vec![Value::String("block:goal".into())]),
    );
    seam.update_in_tree(params).await.expect("update_in_tree");

    let block = backend.get_block("block:step").await.expect("read back");
    assert_eq!(block.tags.to_vec(), vec!["task".to_string()]);
    assert_eq!(uris(&block.requires), vec!["block:dep".to_string()]);
    assert_eq!(
        uris(&block.advice_suppressed),
        vec!["block:lesson".to_string()]
    );
    assert_eq!(uris(&block.contributes_to), vec!["block:goal".to_string()]);

    for field in EdgeField::ALL {
        assert!(
            !block.properties.contains_key(field.column()),
            "edge field {} was written into the properties bag: {:?}",
            field.column(),
            block.properties
        );
    }
}

fn uris(targets: &[EntityUri]) -> Vec<String> {
    targets.iter().map(|u| u.to_string()).collect()
}

fn strings(items: &[&str]) -> Value {
    Value::Array(items.iter().map(|s| Value::String(s.to_string())).collect())
}

/// One update of a block that holds `authored`, a subset of the optional
/// fields.
#[derive(Debug, Clone)]
struct Update {
    source: bool,
    authored: Vec<(&'static str, Value)>,
    names: Named,
}

/// The only fields an update names.
#[derive(Debug, Clone)]
enum Named {
    Tags(Vec<&'static str>),
    ClearedTaskState,
}

fn optional_fields() -> Vec<(&'static str, Value)> {
    vec![
        ("tags", strings(&["old"])),
        ("requires", strings(&["block:dep"])),
        ("advice_suppressed", strings(&["block:lesson"])),
        ("contributes_to", strings(&["block:goal"])),
        ("task_state", Value::String("TODO".into())),
        ("task_state_category", Value::String("active".into())),
        ("priority", Value::Integer(2)),
        ("scheduled", Value::String("<2026-01-05 Mon>".into())),
        ("owner", Value::String("ann".into())),
    ]
}

fn update_strategy() -> impl Strategy<Value = Update> {
    let optional = optional_fields();
    let len = optional.len();
    (
        any::<bool>(),
        proptest::sample::subsequence(optional, 0..=len),
        prop_oneof![
            proptest::sample::subsequence(vec!["new", "old", "task"], 0..=3).prop_map(Named::Tags),
            Just(Named::ClearedTaskState),
        ],
    )
        .prop_map(|(source, authored, names)| Update {
            source,
            authored,
            names,
        })
}

async fn an_update_changes_only_what_it_names(update: Update) -> Result<(), TestCaseError> {
    let (backend, root, seam) = seam().await;
    let id = || ("id".into(), Value::String("block:step".into()));
    let mut create = StorageEntity::from_iter([
        id(),
        ("parent_id".into(), Value::String(root)),
        ("content".into(), Value::String("a step".into())),
    ]);
    if update.source {
        create.insert("content_type".into(), Value::String("source".into()));
        create.insert("source_language".into(), Value::String("python".into()));
    }
    create.extend(
        update
            .authored
            .iter()
            .map(|(k, v)| ((*k).into(), v.clone())),
    );
    seam.update_in_tree(create).await.expect("create");
    let mut want = backend
        .get_block("block:step")
        .await
        .expect("read the new block");
    prop_assert_eq!(want.source_language.is_some(), update.source);
    for (key, value) in &update.authored {
        if !EdgeField::is_edge_column(key) {
            prop_assert_eq!(
                want.properties.get(*key),
                Some(value),
                "{} was not created",
                key
            );
        }
    }

    let mut params = StorageEntity::from_iter([id()]);
    match update.names {
        Named::Tags(tags) => {
            params.insert("tags".into(), strings(&tags));
            want.tags = tags
                .iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .into();
        }
        Named::ClearedTaskState => {
            for key in ["task_state", "task_state_category"] {
                params.insert(key.into(), Value::REMOVED);
                want.properties.remove(key);
            }
        }
    }
    seam.update_in_tree(params).await.expect("update");

    let got = backend
        .get_block("block:step")
        .await
        .expect("read the updated block");
    want.updated_at = got.updated_at;
    prop_assert_eq!(got, want);
    Ok(())
}

#[test]
fn an_update_in_tree_keeps_every_field_it_does_not_name() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let check = |update| runtime.block_on(an_update_changes_only_what_it_names(update));
    for source in [false, true] {
        for names in [Named::Tags(vec!["new"]), Named::ClearedTaskState] {
            let update = Update {
                source,
                authored: optional_fields(),
                names,
            };
            check(update.clone()).unwrap_or_else(|e| panic!("{update:?}: {e}"));
        }
    }
    TestRunner::new(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&update_strategy(), check)
    .unwrap();
}
