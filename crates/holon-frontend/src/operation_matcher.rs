use std::collections::HashMap;

use holon_api::EntityName;
use holon_api::MenuExposure;
use holon_api::NonMenuSurface;
use holon_api::ParamEntryKind;
use holon_api::ParamRole;
use holon_api::Value;
use holon_api::render_types::OperationDescriptor;
use holon_api::render_types::OperationParam;
use holon_api::render_types::OperationWiring;
use holon_api::render_types::TypeHint;

/// The context key of a drop position: an object with `parent` and, when the
/// drop lands after a sibling, `after`.
pub const TREE_POSITION: &str = "tree_position";
/// The context key of the selected block, which prefills a picker ask.
pub const SELECTED_ID: &str = "selected_id";

/// Result of matching an operation against available parameters.
#[derive(Debug, Clone)]
pub struct MatchedOperation {
    pub descriptor: OperationDescriptor,
    pub resolved_params: HashMap<String, Value>,
    pub missing_params: Vec<OperationParam>,
    /// Suggested answers for missing picker params: shown in the ask, never
    /// bound without the person seeing them.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no ask renderer shows a prefill yet")
    )]
    pub prefill: HashMap<String, Value>,
}

impl MatchedOperation {
    pub fn is_fully_satisfied(&self) -> bool {
        self.missing_params.is_empty()
    }

    pub fn operation_name(&self) -> &str {
        &self.descriptor.name
    }

    pub fn entity_name(&self) -> &EntityName {
        &self.descriptor.entity_name
    }

    /// Missing params that need entity search (EntityId type hint).
    /// Returns (param_name, entity_name) pairs.
    pub fn entity_params_needed(&self) -> Vec<(&str, &str)> {
        self.missing_params
            .iter()
            .filter_map(|p| match &p.type_hint {
                TypeHint::EntityId { entity_name } => Some((p.name.as_str(), entity_name.as_str())),
                _ => None,
            })
            .collect()
    }
}

/// Find operations satisfiable with the given available params.
///
/// Intent filtering: when `operations` holds a drop operation, a drop position
/// in the context keeps only the drop operations, so e.g. `delete` does not
/// match during a drag just because it only needs `id`. When it holds none,
/// the drop position is ignored.
pub fn find_satisfiable(
    operations: &[OperationWiring],
    available_params: &HashMap<String, Value>,
) -> Vec<MatchedOperation> {
    let drop_listed = operations.iter().any(|ow| is_drop_op(&ow.descriptor));
    let mut ctx = available_params.clone();
    if !drop_listed {
        ctx.remove(TREE_POSITION);
    }
    let mut results: Vec<MatchedOperation> = operations
        .iter()
        .map(|ow| &ow.descriptor)
        .filter(|op| !ctx.contains_key(TREE_POSITION) || is_drop_op(op))
        .map(|op| try_match_from_context(op, &ctx))
        // Only keep an op that resolved at least something useful.
        .filter(|m| !m.resolved_params.is_empty() || m.descriptor.required_params.is_empty())
        .collect();

    results.sort_by(|a, b| {
        // Fully satisfied first
        match (a.is_fully_satisfied(), b.is_fully_satisfied()) {
            (true, false) => return std::cmp::Ordering::Less,
            (false, true) => return std::cmp::Ordering::Greater,
            _ => {}
        }
        // More resolved params = better
        let resolved_cmp = b.resolved_params.len().cmp(&a.resolved_params.len());
        if resolved_cmp != std::cmp::Ordering::Equal {
            return resolved_cmp;
        }
        // Fewer missing params = better
        a.missing_params.len().cmp(&b.missing_params.len())
    });

    results
}

/// A drop is the pointer gesture that gives a placement. Taking a placement
/// alone is not enough: undo inverses and programmatic moves take one too.
fn is_drop_op(op: &OperationDescriptor) -> bool {
    matches!(
        op.menu_exposure,
        MenuExposure::NotListed {
            surface: NonMenuSurface::PointerGesture
        }
    ) && op
        .required_params
        .iter()
        .any(|p| p.role == ParamRole::Placement)
}

/// Match an operation against `ctx_params`, always returning a
/// `MatchedOperation`. An op with zero resolvable params still produces a
/// `MatchedOperation` with all params in `missing_params`. Used by
/// `present_op` to decide between direct dispatch and param-collection popup.
pub fn try_match_from_context(
    op: &OperationDescriptor,
    ctx_params: &HashMap<String, Value>,
) -> MatchedOperation {
    let mut resolved = HashMap::new();
    let mut missing = Vec::new();
    let mut prefill = HashMap::new();
    for param in &op.required_params {
        if let Some(value) = resolve_param(param, "parent", op, ctx_params) {
            resolved.insert(param.name.clone(), value);
        } else {
            let pickable = matches!(
                param.entry,
                ParamEntryKind::BlockPicker | ParamEntryKind::PlacementPicker
            );
            if let (true, Some(selected)) = (pickable, ctx_params.get(SELECTED_ID)) {
                prefill.insert(param.name.clone(), selected.clone());
            }
            missing.push(param.clone());
        }
    }
    for param in op
        .optional_params
        .iter()
        .filter(|p| p.role == ParamRole::Placement)
    {
        if let Some(value) = resolve_param(param, "after", op, ctx_params) {
            resolved.insert(param.name.clone(), value);
        }
    }
    MatchedOperation {
        descriptor: op.clone(),
        resolved_params: resolved,
        missing_params: missing,
        prefill,
    }
}

/// A param's value from the context: by its own name, by its role (the
/// subject from the context's id, a placement half from the drop position).
fn resolve_param(
    param: &OperationParam,
    placement_field: &str,
    op: &OperationDescriptor,
    available: &HashMap<String, Value>,
) -> Option<Value> {
    if let Some(value) = available.get(&param.name) {
        return Some(value.clone());
    }
    match param.role {
        ParamRole::Subject => available.get(&op.id_column).cloned(),
        ParamRole::Placement => match available.get(TREE_POSITION) {
            Some(Value::Object(position)) => position.get(placement_field).cloned(),
            _ => None,
        },
        ParamRole::Ask => None,
    }
}

#[cfg(test)]
mod tests {
    use holon_api::types::EntityName;
    use proptest::prelude::*;

    use super::*;

    fn make_op(name: &str, params: Vec<OperationParam>) -> OperationWiring {
        OperationWiring {
            modified_param: String::new(),
            descriptor: OperationDescriptor {
                entity_name: EntityName::new("block"),
                entity_short_name: "block".into(),
                name: name.into(),
                display_name: name.into(),
                required_params: params,
                optional_params: vec![],
                id_column: "id".to_string(),
                description: String::new(),
                affected_fields: vec![],
                target_scope: holon_api::TargetScope::Block,
                boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
                menu_exposure: holon_api::MenuExposure::NotListed {
                    surface: holon_api::NonMenuSurface::Test,
                },
                trigger: None,
                bound_params: Default::default(),
                marking_delta: holon_api::marking::MarkingDelta::Undeclared,
                guard: holon_api::pattern::OpGuard::None,
                arcs: holon_api::arcs::TransitionArcs::Undeclared,
            },
        }
    }

    fn param(name: &str, hint: TypeHint) -> OperationParam {
        OperationParam::from_hint(name, hint, "")
    }

    /// The real block catalog plus hand-built ops: a subject not named `id`,
    /// as the engine's `convert_block_to_page` has, and a pointer gesture
    /// with no params, as a selectable's click is.
    fn catalog() -> Vec<OperationWiring> {
        let mut ops: Vec<OperationWiring> =
            holon_core::__operations_block_operations::block_operations(
                "block", "block", "block", "id",
            )
            .into_iter()
            .chain(holon_core::__operations_crud_operations::crud_operations(
                "block", "block", "block", "id",
            ))
            .chain(holon_core::__operations_task_operations::task_operations(
                "block", "block", "block", "id",
            ))
            .map(|d| d.to_default_wiring())
            .collect();
        ops.push(make_op(
            "convert_block_to_page",
            vec![OperationParam {
                role: ParamRole::Subject,
                ..param(
                    "target",
                    TypeHint::EntityId {
                        entity_name: EntityName::new("block"),
                    },
                )
            }],
        ));
        let mut click = make_op("select_row", vec![]);
        click.descriptor.menu_exposure = MenuExposure::NotListed {
            surface: NonMenuSurface::PointerGesture,
        };
        ops.push(click);
        ops
    }

    fn text(s: &str) -> Value {
        Value::String(s.into())
    }

    /// A context as a surface marks it: the focused block's id, maybe a drop
    /// position, maybe a selection, maybe row columns named like op params.
    fn context() -> impl Strategy<Value = HashMap<String, Value>> {
        (
            any::<bool>(),
            prop::option::of(prop::option::of("[a-z]{1,4}")),
            prop::option::of("[a-z]{1,4}"),
            prop::sample::subsequence(
                vec!["title", "task_state", "priority", "field", "value"],
                0..=5,
            ),
        )
            .prop_map(|(focused, position, selected, columns)| {
                let mut ctx = HashMap::new();
                if focused {
                    ctx.insert("id".to_string(), text("block:focused"));
                }
                if let Some(after) = position {
                    let mut drop =
                        HashMap::from([("parent".to_string(), text("block:drop-parent"))]);
                    if let Some(after) = after {
                        drop.insert("after".to_string(), text(&format!("block:{after}")));
                    }
                    ctx.insert(TREE_POSITION.to_string(), Value::Object(drop));
                }
                if let Some(selected) = selected {
                    ctx.insert(SELECTED_ID.to_string(), text(&format!("block:{selected}")));
                }
                for column in columns {
                    ctx.insert(column.to_string(), text(&format!("{column}-value")));
                }
                ctx
            })
    }

    #[derive(Clone, Copy)]
    enum Source {
        Focused,
        DropParent,
        DropAfter,
    }

    /// The params the context fills under another name than their own: the
    /// subject, and every parent/after pair as a placement. Every other param
    /// is filled by its own name or not at all.
    const FILLS: &[(&str, &str, Source)] = &[
        ("convert_block_to_page", "target", Source::Focused),
        ("move_block", "parent_id", Source::DropParent),
        ("move_block", "after_block_id", Source::DropAfter),
        ("move_to_position", "parent_id", Source::DropParent),
        ("move_to_position", "after_block_id", Source::DropAfter),
        ("restore_split", "block_parent", Source::DropParent),
        ("restore_split", "after_id", Source::DropAfter),
    ];

    fn expected_fill(op: &str, param: &str, ctx: &HashMap<String, Value>) -> Option<Value> {
        if let Some(v) = ctx.get(param) {
            return Some(v.clone());
        }
        let (_, _, source) = FILLS.iter().find(|(o, p, _)| *o == op && *p == param)?;
        let drop_half = |half: &str| match ctx.get(TREE_POSITION) {
            Some(Value::Object(drop)) => drop.get(half).cloned(),
            _ => None,
        };
        match source {
            Source::Focused => ctx.get("id").cloned(),
            Source::DropParent => drop_half("parent"),
            Source::DropAfter => drop_half("after"),
        }
    }

    /// The expected offers, written down apart from the matcher: a present
    /// key keeps only its ops, and only when the list holds one of them, as
    /// the base took its intent sources from the listed ops. The selection and
    /// the column keys filter nothing: they only prefill an ask or match a
    /// param by name.
    const INTENT: &[(&str, &[&str])] = &[
        (TREE_POSITION, &["move_block"]),
        (SELECTED_ID, &["move_block", "embed_entity"]),
        ("title", &["set_title"]),
        ("task_state", &["set_state"]),
        ("priority", &["set_priority"]),
    ];
    const UNFILTERED: &[&str] = &[SELECTED_ID, "title", "task_state", "priority"];

    fn intent_rows<'a>(
        listed: &'a [&str],
        ctx: &'a HashMap<String, Value>,
    ) -> impl Iterator<Item = &'static (&'static str, &'static [&'static str])> + 'a {
        INTENT.iter().filter(move |(key, ops)| {
            ctx.contains_key(*key)
                && !UNFILTERED.contains(key)
                && ops.iter().any(|op| listed.contains(op))
        })
    }

    fn intended(op: &str, listed: &[&str], ctx: &HashMap<String, Value>) -> bool {
        let mut rows = intent_rows(listed, ctx).peekable();
        rows.peek().is_none() || rows.any(|(_, ops)| ops.contains(&op))
    }

    /// An operation list as an entity serves it: the whole catalog, or any
    /// sub-list of it.
    fn op_list() -> impl Strategy<Value = Vec<OperationWiring>> {
        let all = catalog();
        let n = all.len();
        prop_oneof![Just(all.clone()), prop::sample::subsequence(all, 0..=n)]
    }

    fn listed_ops(names: &[&str]) -> Vec<OperationWiring> {
        let ops: Vec<OperationWiring> = catalog()
            .into_iter()
            .filter(|w| names.contains(&w.descriptor.name.as_str()))
            .collect();
        assert_eq!(
            ops.len(),
            names.len(),
            "every name is in the catalog: {names:?}"
        );
        ops
    }

    fn check_offers(
        list: &[OperationWiring],
        ctx: &HashMap<String, Value>,
    ) -> Result<(), TestCaseError> {
        let listed: Vec<&str> = list.iter().map(|w| w.descriptor.name.as_str()).collect();
        let mut seen = ctx.clone();
        if !intent_rows(&listed, ctx).any(|(key, _)| *key == TREE_POSITION) {
            seen.remove(TREE_POSITION);
        }
        let matches = find_satisfiable(list, ctx);
        let names: Vec<&str> = matches.iter().map(|m| m.operation_name()).collect();

        for wiring in list {
            let op = &wiring.descriptor;
            let m = try_match_from_context(op, ctx);
            for p in &op.required_params {
                prop_assert_eq!(
                    m.resolved_params.get(&p.name).cloned(),
                    expected_fill(&op.name, &p.name, ctx),
                    "{}.{}",
                    op.name,
                    p.name
                );
                let picker = matches!(
                    p.entry,
                    ParamEntryKind::BlockPicker | ParamEntryKind::PlacementPicker
                );
                let missing = !m.resolved_params.contains_key(&p.name);
                prop_assert_eq!(
                    m.prefill.get(&p.name).cloned(),
                    (missing && picker)
                        .then(|| ctx.get(SELECTED_ID).cloned())
                        .flatten(),
                    "{}.{}: the selection prefills a missing picker and never binds",
                    op.name,
                    p.name
                );
            }
            for p in &op.optional_params {
                let fill = FILLS.iter().any(|(o, n, _)| *o == op.name && *n == p.name);
                prop_assert_eq!(
                    m.resolved_params.get(&p.name).cloned(),
                    fill.then(|| expected_fill(&op.name, &p.name, ctx))
                        .flatten(),
                    "{}.{}",
                    op.name,
                    p.name
                );
            }

            let m = try_match_from_context(op, &seen);
            let useful = !m.resolved_params.is_empty() || op.required_params.is_empty();
            prop_assert_eq!(
                names.contains(&op.name.as_str()),
                useful && intended(&op.name, &listed, &seen),
                "{} offered from {:?}",
                op.name,
                listed
            );
        }

        if seen.contains_key(TREE_POSITION) {
            let mv = matches
                .iter()
                .find(|m| m.operation_name() == "move_block")
                .expect("a drop offers move_block");
            prop_assert_eq!(
                mv.resolved_params.get("parent_id"),
                Some(&text("block:drop-parent"))
            );
        }
        if seen.contains_key("id") && !seen.contains_key(TREE_POSITION) {
            for expected in [
                "indent",
                "outdent",
                "move_up",
                "move_down",
                "convert_block_to_page",
            ] {
                prop_assert!(
                    !listed.contains(&expected) || names.contains(&expected),
                    "{expected} offered on a focused block: {names:?}"
                );
            }
            if let Some(convert) = matches
                .iter()
                .find(|m| m.operation_name() == "convert_block_to_page")
            {
                prop_assert_eq!(
                    convert.resolved_params.get("target"),
                    Some(&text("block:focused"))
                );
            }
        }
        Ok(())
    }

    fn with_drop(mut ctx: HashMap<String, Value>) -> HashMap<String, Value> {
        ctx.insert(
            TREE_POSITION.to_string(),
            Value::Object(HashMap::from([(
                "parent".to_string(),
                text("block:drop-parent"),
            )])),
        );
        ctx
    }

    #[test]
    fn offers_on_fixed_lists() {
        let cases: Vec<(Vec<OperationWiring>, HashMap<String, Value>)> = vec![
            (
                listed_ops(&["set_state"]),
                with_drop(HashMap::from([(
                    "task_state".to_string(),
                    text("task_state-value"),
                )])),
            ),
            (
                listed_ops(&["delete"]),
                with_drop(HashMap::from([("id".to_string(), text("block:focused"))])),
            ),
            (listed_ops(&["select_row"]), with_drop(HashMap::new())),
            (
                catalog(),
                with_drop(HashMap::from([("id".to_string(), text("block:focused"))])),
            ),
        ];
        for (list, ctx) in &cases {
            check_offers(list, ctx).unwrap();
        }
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        #[test]
        fn context_fills_params_by_role_and_prefills_asks(list in op_list(), ctx in context()) {
            check_offers(&list, &ctx)?;
        }
    }

    #[test]
    fn direct_param_resolution() {
        let ops = vec![make_op(
            "set_field",
            vec![
                param("id", TypeHint::String),
                param("field", TypeHint::String),
                param("value", TypeHint::String),
            ],
        )];

        let available: HashMap<String, Value> = [
            ("id".into(), text("block-1")),
            ("field".into(), text("content")),
            ("value".into(), text("hello")),
        ]
        .into();

        let matches = find_satisfiable(&ops, &available);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].is_fully_satisfied());
    }

    #[test]
    fn missing_params_identified() {
        let ops = vec![make_op(
            "embed_entity",
            vec![
                param("id", TypeHint::String),
                param(
                    "target_uri",
                    TypeHint::EntityId {
                        entity_name: EntityName::new("block"),
                    },
                ),
            ],
        )];

        let available: HashMap<String, Value> = [("id".into(), text("block-1"))].into();

        let matches = find_satisfiable(&ops, &available);
        assert_eq!(matches.len(), 1);
        assert!(!matches[0].is_fully_satisfied());
        assert_eq!(matches[0].missing_params.len(), 1);
        assert_eq!(matches[0].missing_params[0].name, "target_uri");

        let entity_params = matches[0].entity_params_needed();
        assert_eq!(entity_params.len(), 1);
        assert_eq!(entity_params[0], ("target_uri", "block"));
    }

    #[test]
    fn sorted_by_satisfaction() {
        let fully_satisfied = make_op("simple", vec![param("id", TypeHint::String)]);
        let partially_satisfied = make_op(
            "complex",
            vec![
                param("id", TypeHint::String),
                param("target", TypeHint::String),
            ],
        );

        let ops = vec![partially_satisfied, fully_satisfied];
        let available: HashMap<String, Value> = [("id".into(), text("x"))].into();

        let matches = find_satisfiable(&ops, &available);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].operation_name(), "simple"); // fully satisfied first
        assert_eq!(matches[1].operation_name(), "complex");
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        /// On a drop the base offered only the ops that mapped the drop or a
        /// present context key (`move_block`, plus the selection and identity
        /// maps): never an undo inverse or a second move op.
        #[test]
        fn a_drop_offers_only_the_ops_the_base_offered(
            ctx in context(),
            after in prop::option::of("[a-z]{1,4}"),
        ) {
            let mut ctx = ctx;
            let mut drop = HashMap::from([("parent".to_string(), text("block:drop-parent"))]);
            if let Some(after) = after {
                drop.insert("after".to_string(), text(&format!("block:{after}")));
            }
            ctx.insert(TREE_POSITION.to_string(), Value::Object(drop));
            let base_offers = ["move_block", "embed_entity", "set_title", "set_state", "set_priority"];
            for m in find_satisfiable(&catalog(), &ctx) {
                prop_assert!(
                    base_offers.contains(&m.operation_name()),
                    "{} is offered on a drop; the base offered only {:?}",
                    m.operation_name(),
                    base_offers
                );
            }
        }
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        /// The base narrowed a drop only when an op of the list mapped the
        /// drop: over a list with no drop op, a drop offers what the same
        /// context offers without it.
        #[test]
        fn a_drop_over_a_list_without_a_drop_op_offers_what_no_drop_offers(
            ctx in context(),
            keep in prop::collection::vec(any::<bool>(), 1..64),
        ) {
            let list: Vec<OperationWiring> = catalog()
                .into_iter()
                .enumerate()
                .filter(|(i, ow)| ow.descriptor.name != "move_block" && keep[i % keep.len()])
                .map(|(_, ow)| ow)
                .collect();
            let mut without = ctx;
            without.remove(TREE_POSITION);
            let mut with = without.clone();
            with.insert(
                TREE_POSITION.to_string(),
                Value::Object(HashMap::from([("parent".to_string(), text("block:drop-parent"))])),
            );
            let names = |c: &HashMap<String, Value>| {
                let mut n: Vec<String> = find_satisfiable(&list, c)
                    .iter()
                    .map(|m| m.operation_name().to_string())
                    .collect();
                n.sort();
                n
            };
            prop_assert_eq!(names(&with), names(&without), "a drop over a list without move_block");
        }
    }
}
