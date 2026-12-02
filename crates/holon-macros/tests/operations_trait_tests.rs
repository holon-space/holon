use std::collections::HashMap;

use async_trait::async_trait;
use holon_api::Value;
use holon_core::traits::CompletionStateInfo;
use holon_core::traits::MaybeSendSync;
use holon_core::traits::OperationResult;
use holon_core::traits::Result;

// ---- Test trait: affects attribute (single field, multiple fields, empty)
// ----

#[holon_macros::operations_trait]
#[async_trait]
pub trait AffectsTestOps<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Single affects field
    #[holon_macros::affects("name")]
    async fn single_affects(&self, id: &str, name: String) -> Result<OperationResult>;

    /// Multiple affects fields
    #[holon_macros::affects("parent_id", "depth", "sort_key")]
    async fn multi_affects(&self, id: &str, parent_id: &str) -> Result<OperationResult>;

    /// No affects attribute
    async fn no_affects(&self, id: &str) -> Result<OperationResult>;
}

// ---- Test trait: a placement parameter ----

#[holon_macros::operations_trait]
#[async_trait]
pub trait PlacementTestOps<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    #[holon_macros::affects("parent_id", "sort_key")]
    async fn place_it(
        &self,
        id: &str,
        #[may_be_root]
        #[placement(parent = "parent_id", after = "after_id")]
        to: holon_api::render_types::Placement,
    ) -> Result<OperationResult>;
}

struct RecordPlacement(std::sync::Mutex<Option<holon_api::render_types::Placement>>);

#[async_trait]
impl PlacementTestOps<()> for RecordPlacement {
    async fn place_it(
        &self,
        _: &str,
        to: holon_api::render_types::Placement,
    ) -> Result<OperationResult> {
        *self.0.lock().unwrap() = Some(to);
        Ok(OperationResult::irreversible(vec![]))
    }
}

// ---- Test trait: enum_from attribute ----

#[holon_macros::operations_trait]
#[async_trait]
pub trait EnumFromTestOps<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    fn get_states(&self) -> Vec<CompletionStateInfo>;

    #[holon_macros::affects("state")]
    #[holon_macros::enum_from(method = "get_states", param = "state")]
    async fn set_state(&self, id: &str, state: String) -> Result<OperationResult>;
}

// ---- Test trait: entity_ref / may_be_root parameter attributes ----

#[holon_macros::operations_trait]
#[async_trait]
pub trait EntityRefAttrsTestOps<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Move a block to a destination that may be the tree root.
    #[holon_macros::affects("parent_id", "sort_key")]
    async fn move_maybe_to_root(
        &self,
        id: &str,
        #[entity_ref("block")]
        #[may_be_root]
        destination: &str,
    ) -> Result<OperationResult>;
}

// ---- Test trait: dispatch with various parameter types ----

#[holon_macros::operations_trait]
#[async_trait]
pub trait DispatchTestOps<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    async fn string_param(&self, id: &str, value: String) -> Result<OperationResult>;
    async fn bool_param(&self, id: &str, flag: bool) -> Result<OperationResult>;
    async fn i64_param(&self, id: &str, count: i64) -> Result<OperationResult>;
    async fn optional_param(&self, id: &str, maybe: Option<&str>) -> Result<OperationResult>;
    async fn value_param(&self, id: &str, data: Value) -> Result<OperationResult>;
    async fn hashmap_param(
        &self,
        fields: holon_api::StorageEntity,
    ) -> Result<(String, OperationResult)>;
}

// ---- Mock implementations ----

struct MockOps;

#[async_trait]
impl DispatchTestOps<()> for MockOps {
    async fn string_param(&self, _: &str, _: String) -> Result<OperationResult> {
        Ok(OperationResult::irreversible(vec![]))
    }
    async fn bool_param(&self, _: &str, _: bool) -> Result<OperationResult> {
        Ok(OperationResult::irreversible(vec![]))
    }
    async fn i64_param(&self, _: &str, _: i64) -> Result<OperationResult> {
        Ok(OperationResult::irreversible(vec![]))
    }
    async fn optional_param(&self, _: &str, _: Option<&str>) -> Result<OperationResult> {
        Ok(OperationResult::irreversible(vec![]))
    }
    async fn value_param(&self, _: &str, _: Value) -> Result<OperationResult> {
        Ok(OperationResult::irreversible(vec![]))
    }
    async fn hashmap_param(
        &self,
        _: holon_api::StorageEntity,
    ) -> Result<(String, OperationResult)> {
        Ok(("new-id".to_string(), OperationResult::irreversible(vec![])))
    }
}

struct MockEnumOps;

#[async_trait]
impl EnumFromTestOps<()> for MockEnumOps {
    fn get_states(&self) -> Vec<CompletionStateInfo> {
        vec![
            CompletionStateInfo {
                state: "TODO".to_string(),
                progress: 0.0,
                is_done: false,
                is_active: false,
            },
            CompletionStateInfo {
                state: "DONE".to_string(),
                progress: 100.0,
                is_done: true,
                is_active: false,
            },
        ]
    }

    async fn set_state(&self, _: &str, _: String) -> Result<OperationResult> {
        Ok(OperationResult::irreversible(vec![]))
    }
}

// ======== #[affects] tests ========

#[test]
fn affects_single_field() {
    let ops = __operations_affects_test_ops::affects_test_ops("test", "t", "tests", "id");
    let op = ops.iter().find(|o| o.name == "single_affects").unwrap();
    assert_eq!(op.affected_fields, vec!["name"]);
}

#[test]
fn affects_multiple_fields() {
    let ops = __operations_affects_test_ops::affects_test_ops("test", "t", "tests", "id");
    let op = ops.iter().find(|o| o.name == "multi_affects").unwrap();
    assert_eq!(op.affected_fields, vec!["parent_id", "depth", "sort_key"]);
}

#[test]
fn affects_empty_when_absent() {
    let ops = __operations_affects_test_ops::affects_test_ops("test", "t", "tests", "id");
    let op = ops.iter().find(|o| o.name == "no_affects").unwrap();
    assert!(op.affected_fields.is_empty());
}

// ======== #[placement] tests ========

#[test]
fn a_placement_is_a_required_parent_and_an_optional_anchor() {
    use holon_api::ParamEntryKind;
    use holon_api::ParamRole;
    use holon_api::TypeHint;
    let ops = __operations_placement_test_ops::placement_test_ops("test", "t", "tests", "id");
    let op = ops.iter().find(|o| o.name == "place_it").unwrap();
    let names =
        |ps: &[holon_api::OperationParam]| ps.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&op.required_params), ["id", "parent_id"]);
    assert_eq!(names(&op.optional_params), ["after_id"]);
    let parent = &op.required_params[1];
    let after = &op.optional_params[0];
    for p in [parent, after] {
        assert_eq!(p.entry, ParamEntryKind::PlacementPicker, "{}", p.name);
        assert_eq!(p.role, ParamRole::Placement, "{}", p.name);
    }
    assert_eq!(
        parent.type_hint,
        TypeHint::EntityIdOrRoot {
            entity_name: "test".into()
        },
        "#[may_be_root] admits the root as the parent"
    );
    assert_eq!(
        after.type_hint,
        TypeHint::EntityId {
            entity_name: "test".into()
        }
    );
}

#[tokio::test]
async fn a_placement_crosses_the_wire_as_flat_keys() {
    use holon_api::EntityUri;
    use holon_api::render_types::Placement;
    let to = Placement::new(
        EntityUri::parse("block:p").unwrap(),
        Some(EntityUri::parse("block:a").unwrap()),
    );
    let op = __operations_placement_test_ops::place_it_op("test", "block:x", to.clone());
    let params: holon_api::StorageEntity =
        op.params.into_iter().map(|(k, v)| (k.into(), v)).collect();
    assert!(params.contains_key("parent_id") && params.contains_key("after_id"));
    let recorder = RecordPlacement(std::sync::Mutex::new(None));
    __operations_placement_test_ops::dispatch_operation(&recorder, "place_it", &params)
        .await
        .unwrap();
    assert_eq!(recorder.0.lock().unwrap().clone(), Some(to));
}

// ======== #[enum_from] tests ========

#[test]
fn enum_from_resolver() {
    let mock = MockEnumOps;
    let ops = __operations_enum_from_test_ops::enum_from_test_ops_with_resolver(
        &mock, "test", "t", "tests", "id",
    );
    let op = ops.iter().find(|o| o.name == "set_state").unwrap();
    let param = op
        .required_params
        .iter()
        .find(|p| p.name == "state")
        .unwrap();
    match &param.type_hint {
        holon_api::TypeHint::Enum {
            type_name,
            variants,
        } => {
            assert_eq!(type_name, "TaskState");
            assert_eq!(
                variants,
                &["TODO", "DONE"],
                "the state labels, in get_states order"
            );
        }
        other => panic!("Expected TypeHint::Enum, got {:?}", other),
    }
    assert_eq!(
        param.entry,
        holon_api::ParamEntryKind::of_hint(&param.type_hint),
        "the resolved states are offered as a choice"
    );
}

/// `TypeHint::Enum::type_name` names the set a refusal talks about. The macro
/// cannot invent that name: it comes from the resolved type's
/// [`holon_api::InputType`] impl, so no parameter name can stand in for it.
#[test]
fn an_enum_refusal_names_the_type_not_the_param() {
    use holon_api::InputType;

    let mock = MockEnumOps;
    let ops = __operations_enum_from_test_ops::enum_from_test_ops_with_resolver(
        &mock, "test", "t", "tests", "id",
    );
    let mut seen = 0;
    for op in &ops {
        for param in &op.required_params {
            if let holon_api::TypeHint::Enum { type_name, .. } = &param.type_hint {
                seen += 1;
                assert_ne!(
                    type_name, &param.name,
                    "{}.{} names the parameter, not its type",
                    op.name, param.name
                );
                assert_eq!(
                    type_name,
                    CompletionStateInfo::TYPE_NAME,
                    "{}.{} must name the resolved type",
                    op.name,
                    param.name
                );
            }
        }
    }
    assert_eq!(seen, 1, "one resolved enum param in this trait");
}

// ======== Dispatch metadata tests ========

#[test]
fn dispatch_operation_metadata() {
    let ops = __operations_dispatch_test_ops::dispatch_test_ops("test", "t", "tests", "id");
    let names: Vec<&str> = ops.iter().map(|o| o.name.as_str()).collect();
    assert!(names.contains(&"string_param"));
    assert!(names.contains(&"bool_param"));
    assert!(names.contains(&"i64_param"));
    assert!(names.contains(&"optional_param"));
    assert!(names.contains(&"value_param"));
    assert!(names.contains(&"hashmap_param"));
}

#[test]
fn dispatch_params_have_correct_types() {
    let ops = __operations_dispatch_test_ops::dispatch_test_ops("test", "t", "tests", "id");

    let op = ops.iter().find(|o| o.name == "bool_param").unwrap();
    let flag_param = op
        .required_params
        .iter()
        .find(|p| p.name == "flag")
        .unwrap();
    assert_eq!(flag_param.type_hint, holon_api::TypeHint::Bool);

    let op = ops.iter().find(|o| o.name == "i64_param").unwrap();
    let count_param = op
        .required_params
        .iter()
        .find(|p| p.name == "count")
        .unwrap();
    assert_eq!(count_param.type_hint, holon_api::TypeHint::Number);
}

/// `#[entity_ref("block")]` and `#[may_be_root]` on ONE parameter are a
/// conjunction, not alternatives: the position names the entity it references
/// AND admits the root. Reading only the first would drop the admission
/// silently, leaving a move-to-root refused at dispatch on a declaration that
/// asked for it.
#[test]
fn entity_ref_beside_may_be_root_names_the_entity_and_admits_the_root() {
    let ops = __operations_entity_ref_attrs_test_ops::entity_ref_attrs_test_ops(
        "test", "t", "tests", "id",
    );
    let op = ops
        .iter()
        .find(|o| o.name == "move_maybe_to_root")
        .expect("the operation is declared");
    let destination = op
        .required_params
        .iter()
        .find(|p| p.name == "destination")
        .expect("`destination` is a required parameter");
    assert_eq!(
        destination.type_hint,
        holon_api::TypeHint::EntityIdOrRoot {
            entity_name: holon_api::EntityName::new("block"),
        },
        "the pair must name the entity AND admit the root"
    );

    holon_api::validate_entity_references(&ops).expect("the declaration is complete");
    let parsed = holon_api::entity_reference_params(&ops, "test", "move_maybe_to_root", |_| None)
        .expect("the declaration parses");
    let found = parsed
        .iter()
        .find(|p| p.name == "destination")
        .expect("`destination` is parsed as a reference");
    assert!(found.admits_root, "the declaration admits the root");
    assert_eq!(found.entity_name.as_str(), "block");
}

#[test]
fn operation_descriptor_has_description_from_doc_comment() {
    let ops = __operations_affects_test_ops::affects_test_ops("test", "t", "tests", "id");
    let op = ops.iter().find(|o| o.name == "single_affects").unwrap();
    assert!(
        op.description.contains("Single affects field"),
        "Description should come from doc comment: '{}'",
        op.description
    );
}

// ======== Dispatch runtime tests ========

#[tokio::test]
async fn dispatch_string_param() {
    let mock = MockOps;
    let mut params: holon_api::StorageEntity = holon_api::StorageEntity::new();
    params.insert("id".into(), Value::String("test-1".to_string()));
    params.insert("value".into(), Value::String("hello".to_string()));
    let result =
        __operations_dispatch_test_ops::dispatch_operation(&mock, "string_param", &params).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn dispatch_bool_param() {
    let mock = MockOps;
    let mut params: holon_api::StorageEntity = holon_api::StorageEntity::new();
    params.insert("id".into(), Value::String("test-1".to_string()));
    params.insert("flag".into(), Value::Boolean(true));
    let result =
        __operations_dispatch_test_ops::dispatch_operation(&mock, "bool_param", &params).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn dispatch_i64_param() {
    let mock = MockOps;
    let mut params: holon_api::StorageEntity = holon_api::StorageEntity::new();
    params.insert("id".into(), Value::String("test-1".to_string()));
    params.insert("count".into(), Value::Integer(42));
    let result =
        __operations_dispatch_test_ops::dispatch_operation(&mock, "i64_param", &params).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn dispatch_optional_param_present() {
    let mock = MockOps;
    let mut params: holon_api::StorageEntity = holon_api::StorageEntity::new();
    params.insert("id".into(), Value::String("test-1".to_string()));
    params.insert("maybe".into(), Value::String("here".to_string()));
    let result =
        __operations_dispatch_test_ops::dispatch_operation(&mock, "optional_param", &params).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn dispatch_optional_param_absent() {
    let mock = MockOps;
    let mut params: holon_api::StorageEntity = holon_api::StorageEntity::new();
    params.insert("id".into(), Value::String("test-1".to_string()));
    let result =
        __operations_dispatch_test_ops::dispatch_operation(&mock, "optional_param", &params).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn dispatch_missing_required_param_errors() {
    let mock = MockOps;
    let params: holon_api::StorageEntity = HashMap::new();
    let result =
        __operations_dispatch_test_ops::dispatch_operation(&mock, "string_param", &params).await;
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("id"),
        "Error should mention missing 'id' param: {err_msg}"
    );
}

#[tokio::test]
async fn dispatch_unknown_operation_errors() {
    let mock = MockOps;
    let params: holon_api::StorageEntity = HashMap::new();
    let result =
        __operations_dispatch_test_ops::dispatch_operation(&mock, "nonexistent", &params).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn dispatch_hashmap_param() {
    let mock = MockOps;
    let mut params: holon_api::StorageEntity = holon_api::StorageEntity::new();
    params.insert("name".into(), Value::String("test".to_string()));
    let result =
        __operations_dispatch_test_ops::dispatch_operation(&mock, "hashmap_param", &params).await;
    assert!(result.is_ok());
}
