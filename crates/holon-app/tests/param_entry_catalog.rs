//! Every operation parameter says how a person enters it and where its value
//! comes from, and a macro-derived parameter takes both from its declared Rust
//! type.
//!
//! The oracle is the table of declared Rust types below, read through each
//! type's own `ParamEntry` impl — never the descriptor's `TypeHint`, which the
//! macro derives too.

use std::collections::BTreeSet;
use std::collections::HashMap;

use chrono::DateTime;
use chrono::Utc;
use holon_api::EntityUri;
use holon_api::FromParam;
use holon_api::OperationDescriptor;
use holon_api::OperationParam;
use holon_api::ParamEntry;
use holon_api::ParamEntryKind;
use holon_api::ParamRole;
use holon_api::Secret;
use holon_api::StorageEntity;
use holon_api::TypeHint;
use holon_api::Value;
use holon_api::render_types::Placement;
use holon_loro::loro_share_backend::Retention;
use proptest::prelude::*;

const ENTITY: &str = "block";

fn macro_catalog() -> Vec<OperationDescriptor> {
    let mut ops =
        holon_core::__operations_crud_operations::crud_operations(ENTITY, ENTITY, ENTITY, "id");
    ops.extend(holon_core::__operations_block_operations::block_operations(
        ENTITY, ENTITY, ENTITY, "id",
    ));
    ops.extend(holon_core::__operations_task_operations::task_operations(
        ENTITY, ENTITY, ENTITY, "id",
    ));
    ops.extend(
        holon_core::__operations_rename_operations::rename_operations(ENTITY, ENTITY, ENTITY, "id"),
    );
    ops.extend(holon_core::__operations_move_operations::move_operations(
        ENTITY, ENTITY, ENTITY, "id",
    ));
    ops.extend(holon_core::__operations_text_operations::text_operations(
        ENTITY, ENTITY, ENTITY, "id",
    ));
    ops.extend(holon_core::__operations_mark_operations::mark_operations(
        ENTITY, ENTITY, ENTITY, "id",
    ));
    ops.extend(
        holon_loro::loro_share_backend::__operations_subtree_share_operations::subtree_share_operations(
            ENTITY, ENTITY, ENTITY, "id",
        ),
    );
    ops.extend(
        holon_loro::device_pairing_op::__operations_device_pairing_operations::device_pairing_operations(
            ENTITY, ENTITY, ENTITY, "id",
        ),
    );
    ops
}

/// What a Rust type's own impl says about a parameter of that type.
#[derive(Debug, Clone, PartialEq)]
struct Declared {
    entry: ParamEntryKind,
    role: ParamRole,
    type_hint: TypeHint,
    secret: bool,
}

fn of<T: ParamEntry + ?Sized>() -> Declared {
    Declared {
        entry: T::entry(),
        role: T::role(),
        type_hint: T::type_hint(ENTITY),
        secret: T::secret(),
    }
}

/// The declared Rust type of every macro-catalog parameter, as the trait
/// signatures spell it (`&` and `Option` dropped).
fn declared_type(op: &str, param: &str) -> Option<Declared> {
    Some(match (op, param) {
        ("set_field", "id" | "field") => of::<str>(),
        ("set_field", "value") => of::<Value>(),
        ("create", "fields") => of::<StorageEntity>(),
        ("delete", "id") => of::<str>(),
        (
            "indent"
            | "outdent"
            | "move_up"
            | "move_down"
            | "delete_subtree"
            | "delete_keep_children"
            | "split_block"
            | "join_block"
            | "embed_entity"
            | "move_to_position"
            | "move_block",
            "id",
        ) => of::<EntityUri>(),
        ("move_to_position" | "move_block", "parent_id" | "after_block_id") => of::<Placement>(),
        ("split_block" | "join_block", "position") => of::<i64>(),
        ("restore_split", "target_id" | "block_id") => of::<EntityUri>(),
        ("restore_split", "target_content" | "block_content") => of::<String>(),
        ("restore_split", "block_parent" | "after_id") => of::<Placement>(),
        ("restore_join", "target_id" | "deleted_id") => of::<EntityUri>(),
        ("restore_join", "target_content") => of::<String>(),
        ("embed_entity", "target_uri") => of::<EntityUri>(),
        ("rename", "id") => of::<str>(),
        ("rename", "name") => of::<String>(),
        ("move_entity", "id") => of::<str>(),
        ("move_entity", "parent_id" | "after_id") => of::<Placement>(),
        ("insert_text" | "delete_text" | "apply_mark" | "remove_mark", "id") => of::<str>(),
        ("insert_text" | "delete_text", "pos") => of::<i64>(),
        ("insert_text", "text") => of::<String>(),
        ("delete_text", "len") => of::<i64>(),
        ("apply_mark" | "remove_mark", "range_start" | "range_end") => of::<i64>(),
        ("apply_mark", "mark_json") => of::<String>(),
        ("remove_mark", "key") => of::<String>(),
        ("set_title", "id") => of::<str>(),
        ("set_title", "title") => of::<str>(),
        ("set_state" | "cycle_task_state" | "set_priority" | "set_due_date", "id") => of::<str>(),
        ("set_state", "task_state") => of::<String>(),
        ("set_priority", "priority") => of::<i64>(),
        ("set_due_date", "due_date") => of::<DateTime<Utc>>(),
        ("share_subtree" | "unshare", "id") => of::<str>(),
        ("share_subtree", "retention") => of::<Retention>(),
        ("accept_shared_subtree", "parent_id") => of::<str>(),
        ("accept_shared_subtree", "ticket") => of::<Secret<String>>(),
        ("pair_offer", "capability") => of::<String>(),
        ("pair_exchange", "copy") => of::<String>(),
        ("pair_with_owner", "invite") => of::<Secret<String>>(),
        _ => return None,
    })
}

fn is_reference(hint: &TypeHint) -> bool {
    matches!(
        hint,
        TypeHint::EntityId { .. } | TypeHint::EntityIdOrRoot { .. }
    )
}

/// The entry kind a parameter of `declared` type must carry. A text-typed
/// parameter that its attributes or the reference name rule declare a
/// reference (or a row key) is entered as that, not as text.
fn expected_entry(declared: &Declared, param: &OperationParam) -> ParamEntryKind {
    match (&declared.entry, &param.type_hint) {
        (ParamEntryKind::Text, hint) if is_reference(hint) => ParamEntryKind::BlockPicker,
        (ParamEntryKind::Text, TypeHint::RowKey) => ParamEntryKind::SystemOnly,
        (entry, _) => entry.clone(),
    }
}

fn params(op: &OperationDescriptor) -> impl Iterator<Item = &OperationParam> {
    op.required_params.iter().chain(op.optional_params.iter())
}

/// The macro catalog against the declared-type table, every parameter of
/// every op. Exhaustive rather than sampled: the catalog is finite and small.
#[test]
fn every_macro_parameter_takes_entry_and_role_from_its_declared_type() {
    let catalog = macro_catalog();
    let mut seen = BTreeSet::new();
    for op in &catalog {
        for param in params(op) {
            let declared = declared_type(&op.name, &param.name).unwrap_or_else(|| {
                panic!(
                    "{}.{} is in the catalog but not in the declared-type table",
                    op.name, param.name
                )
            });
            seen.insert((op.name.clone(), param.name.clone()));

            assert_eq!(
                param.entry,
                expected_entry(&declared, param),
                "{}.{}: entry kind",
                op.name,
                param.name
            );
            let role = if param.name == "id" {
                ParamRole::Subject
            } else {
                declared.role.clone()
            };
            assert_eq!(param.role, role, "{}.{}: role", op.name, param.name);
            assert_eq!(
                param.secret, declared.secret,
                "{}.{}: secret",
                op.name, param.name
            );
            // An unmarked param serializes as it did before the mark existed:
            // every frontend digest of a descriptor stays the same.
            let json = serde_json::to_value(param).expect("serialize OperationParam");
            assert_eq!(
                json.get("secret").is_some(),
                param.secret,
                "{}.{}: a `secret` key in {json}",
                op.name,
                param.name
            );
            let back: OperationParam = serde_json::from_value(json).expect("deserialize");
            assert_eq!(&back, param, "{}.{}: serde round trip", op.name, param.name);
            if matches!(declared.entry, ParamEntryKind::Choice { .. }) {
                assert_eq!(
                    param.type_hint, declared.type_hint,
                    "{}.{}: a closed set keeps its type's hint",
                    op.name, param.name
                );
            }
            if !is_reference(&param.type_hint) && param.type_hint != TypeHint::RowKey {
                assert_eq!(
                    param.type_hint, declared.type_hint,
                    "{}.{}: hint",
                    op.name, param.name
                );
            }
        }
    }
    assert!(
        seen.iter().any(|(op, _)| op == "share_subtree"),
        "the share ops are part of the drawn catalog"
    );
    assert!(
        catalog.iter().flat_map(params).any(|p| p.secret),
        "the catalog holds a marked param"
    );
}

/// Static example: the share retention is a choice of exactly the values the
/// boundary parser accepts.
#[test]
fn share_retention_is_a_choice_of_the_parser_values() {
    let catalog = macro_catalog();
    let share = catalog
        .iter()
        .find(|op| op.name == "share_subtree")
        .expect("share_subtree in the catalog");
    let retention = params(share)
        .find(|p| p.name == "retention")
        .expect("share_subtree.retention");
    let ParamEntryKind::Choice {
        type_name,
        variants,
    } = &retention.entry
    else {
        panic!(
            "retention is entered as {:?}, not a choice",
            retention.entry
        );
    };
    assert_eq!(type_name, "Retention");
    assert_eq!(variants, &vec!["none".to_string()]);
    for variant in variants {
        Retention::from_param("retention", &Value::String(variant.clone()))
            .unwrap_or_else(|e| panic!("offered variant {variant:?} is refused: {e}"));
    }
    assert_eq!(retention.role, ParamRole::Ask);
}

/// Placement-role parameters are filled together: a descriptor carries either
/// none or exactly one parent (required) and one anchor (optional).
#[test]
fn placement_parameters_come_as_a_parent_and_an_anchor() {
    let placed = HashMap::from([
        ("move_block", ("parent_id", "after_block_id")),
        ("move_to_position", ("parent_id", "after_block_id")),
        ("restore_split", ("block_parent", "after_id")),
        ("move_entity", ("parent_id", "after_id")),
    ]);
    let mut seen = BTreeSet::new();
    for op in macro_catalog() {
        let names = |list: &[OperationParam]| -> Vec<String> {
            list.iter()
                .filter(|p| p.role == ParamRole::Placement)
                .map(|p| p.name.clone())
                .collect()
        };
        let (required, optional) = (names(&op.required_params), names(&op.optional_params));
        match placed.get(op.name.as_str()) {
            Some((parent, after)) => {
                seen.insert(op.name.clone());
                assert_eq!(required, [*parent], "{}: the placement parent", op.name);
                assert_eq!(optional, [*after], "{}: the placement anchor", op.name);
            }
            None => assert!(
                required.is_empty() && optional.is_empty(),
                "{}: no placement",
                op.name
            ),
        }
    }
    assert_eq!(
        seen.len(),
        placed.len(),
        "every placement op is in the catalog: {seen:?}"
    );
}

/// The entry kind and role a parameter can carry given its hint. Holds for
/// every descriptor, macro-derived or built at runtime.
fn assert_consistent(op: &OperationDescriptor) {
    let subjects = params(op).filter(|p| p.role == ParamRole::Subject).count();
    assert!(subjects <= 1, "{}: {subjects} subject parameters", op.name);
    for param in params(op) {
        let ok = match (&param.entry, &param.type_hint) {
            (ParamEntryKind::BlockPicker, hint) => {
                is_reference(hint) || matches!(hint, TypeHint::PlaceId { .. })
            }
            (ParamEntryKind::PlacementPicker, hint) => {
                is_reference(hint) && param.role == ParamRole::Placement
            }
            (
                ParamEntryKind::Choice {
                    type_name,
                    variants,
                },
                TypeHint::Enum {
                    type_name: t,
                    variants: v,
                },
            ) => type_name == t && variants == v,
            (ParamEntryKind::Choice { type_name, .. }, TypeHint::Bool) => type_name == "bool",
            (ParamEntryKind::Number, TypeHint::Number) => true,
            (
                ParamEntryKind::Text,
                TypeHint::String | TypeHint::Newtype { .. } | TypeHint::FieldValue { .. },
            ) => true,
            (ParamEntryKind::SystemOnly, hint) => !is_reference(hint),
            _ => false,
        };
        assert!(
            ok,
            "{}.{}: entry {:?} contradicts hint {:?}",
            op.name, param.name, param.entry, param.type_hint
        );
        assert_eq!(
            param.role == ParamRole::Placement,
            param.entry == ParamEntryKind::PlacementPicker,
            "{}.{}: placement role and entry go together",
            op.name,
            param.name
        );
    }
}

#[test]
fn every_macro_descriptor_is_consistent() {
    for op in macro_catalog() {
        assert_consistent(&op);
    }
}

/// The descriptors a live block advertises, hand-built ones included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_advertised_block_descriptor_is_consistent() {
    let engine = crate::catalog_totality::block_engine().await;
    let ops = engine.available_operations(ENTITY).await;
    assert!(!ops.is_empty());
    for op in &ops {
        assert_consistent(op);
    }
    let convert = ops
        .iter()
        .find(|op| op.name == "convert_block_to_page")
        .expect("the engine advertises convert_block_to_page");
    assert_eq!(
        convert.required_params[0].role,
        ParamRole::Subject,
        "the block to convert is the subject"
    );
}

fn json_schema() -> impl Strategy<Value = (serde_json::Value, HashMap<String, serde_json::Value>)> {
    let prop_schema = prop_oneof![
        Just(serde_json::json!({"type": "string"})),
        Just(serde_json::json!({"type": "boolean"})),
        Just(serde_json::json!({"type": "integer"})),
        Just(serde_json::json!({"type": "number"})),
        Just(serde_json::json!({"type": "array", "items": {"type": "string"}})),
        Just(serde_json::json!({"type": "object", "properties": {"x": {"type": "string"}}})),
        prop::collection::vec("[a-z]{1,6}", 1..4).prop_map(
            |variants| serde_json::json!({"type": "string", "title": "Pick", "enum": variants})
        ),
    ];
    let name = prop_oneof![
        Just("id".to_string()),
        Just("ids".to_string()),
        Just("projectId".to_string()),
        "[a-z]{1,8}",
    ];
    prop::collection::hash_map(name, (prop_schema, any::<bool>()), 1..6).prop_map(|props| {
        let required: Vec<_> = props
            .iter()
            .filter(|(_, (_, required))| *required)
            .map(|(name, _)| name.clone())
            .collect();
        let properties: serde_json::Map<_, _> = props
            .iter()
            .map(|(name, (schema, _))| (name.clone(), schema.clone()))
            .collect();
        let by_name = props.into_iter().map(|(n, (s, _))| (n, s)).collect();
        (
            serde_json::json!({"type": "object", "properties": properties, "required": required}),
            by_name,
        )
    })
}

/// A connector tool has no Rust parameter type: its schema boundary sets the
/// entry kind from the parsed hint, a schema `enum` is a choice of exactly its
/// labels, and the subject is the `id` parameter.
fn connector_params_follow_their_schema(
    schema: serde_json::Value,
    by_name: HashMap<String, serde_json::Value>,
) -> Result<(), TestCaseError> {
    let schema = schema.as_object().expect("object schema").clone();
    let params = holon_mcp_client::mcp_schema_mapping::input_schema_to_params(&schema, None);
    prop_assert_eq!(params.len(), by_name.len());
    for param in &params {
        prop_assert_eq!(&param.entry, &ParamEntryKind::of_hint(&param.type_hint));
        let role = if param.name == "id" {
            ParamRole::Subject
        } else {
            ParamRole::Ask
        };
        prop_assert_eq!(&param.role, &role);
        // A reference-named parameter is a row key whatever its schema says.
        if let (TypeHint::Enum { .. }, Some(serde_json::Value::Array(labels))) =
            (&param.type_hint, by_name[&param.name].get("enum"))
        {
            let labels: Vec<String> = labels
                .iter()
                .map(|l| l.as_str().unwrap().to_string())
                .collect();
            prop_assert_eq!(
                &param.entry,
                &ParamEntryKind::Choice {
                    type_name: "Pick".into(),
                    variants: labels
                }
            );
        }
    }
    Ok(())
}

#[test]
fn connector_tool_parameters_fixed_cases() {
    let enum_id = serde_json::json!({"type": "string", "title": "Pick", "enum": ["a"]});
    let schema = serde_json::json!({
        "type": "object", "properties": {"id": enum_id}, "required": []
    });
    connector_params_follow_their_schema(schema, HashMap::from([("id".into(), enum_id)])).unwrap();
}

proptest! {
    #![proptest_config(proptest::test_runner::Config {
        failure_persistence: None,
        ..proptest::test_runner::Config::default()
    })]

    #[test]
    fn connector_tool_parameters_take_entry_from_the_parsed_schema(
        (schema, by_name) in json_schema()
    ) {
        connector_params_follow_their_schema(schema, by_name)?;
    }
}
