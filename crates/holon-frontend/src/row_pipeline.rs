//! Unified per-row interpretation pipeline.
//!
//! Three sites used to iterate `(rows × tmpl) → items`, each duplicating
//! parts of the per-row work:
//!
//! - `shared_tree_build` (eager, hierarchical) — applied `rules:` but skipped
//!   profile/ops resolution.
//! - The macro-generated static arm in `widget_builder.rs:270-291` (eager,
//!   flat) — resolved profile/ops but had no `rules:` support.
//! - The streaming `signal_vec` driver in `reactive_view.rs` (lazy, flat or
//!   hierarchical) — resolved profile/ops via `row_render_context` but had no
//!   `rules:` support.
//!
//! This module is the single per-row pipeline. It composes:
//!
//! 1. row context binding (`with_row`)
//! 2. profile resolution + ops wiring
//! 3. positional context (builder-specific: level/depth for tree,
//!    position/count/is_first/is_last for list, lane for board, ...)
//! 4. `rules:` evaluation against (row columns ∪ positional)
//! 5. flag merge (`overrides → ctx.flags`)
//! 6. interpret + attach_entity
//!
//! Builders pick their iteration shape (flat/hierarchical/grouped) and feed
//! each row through `apply_full_row_pipeline` (when they own context
//! construction) or `apply_rules_and_interpret_with_ctx` (when the caller
//! has already prepared a row context — e.g. the streaming driver wires
//! `parent_space` and the row mutability handle before calling).

use std::collections::HashMap;
use std::sync::Arc;

use holon_api::Value;
use holon_api::render_eval::SortKey;
use holon_api::render_types::OperationWiring;
use holon_api::render_types::RenderExpr;
use holon_api::render_types::RuleSpec;
use holon_api::widget_spec::DataRow;

use crate::RenderContext;
use crate::reactive::BuilderServices;
use crate::render_interpreter::WithEntity;

/// Parse a `rules:` argument value into a `Vec<RuleSpec>` — empty when the
/// call site names no `rules:`.
///
/// The DSL passes the rules array as `Value::Array(Vec<Value::Object>)`;
/// each Object has `when` (a Predicate-shaped Object) and `override`
/// (a flat HashMap). Anything else is refused: a dropped rule leaves the row
/// drawn the default way with nothing said.
pub fn parse_rules_arg(value: Option<&Value>) -> Result<Vec<RuleSpec>, String> {
    let items = match value {
        None => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(other) => {
            return Err(format!(
                "`rules:` takes an array of `#{{when: …, override: …}}` maps, and this call site \
                 gave {other:?}."
            ));
        }
    };
    items
        .iter()
        .map(|item| {
            let json = serde_json::to_value(item)
                .map_err(|e| format!("`rules:` entry {item:?} has no JSON form: {e}"))?;
            serde_json::from_value::<RuleSpec>(json).map_err(|e| {
                format!("`rules:` entry {item:?} is not a `#{{when: …, override: …}}` rule: {e}")
            })
        })
        .collect()
}

/// Extract the ROOT-level sort-key spec a `tree(..)` render declares via its
/// `rules:` (RULING C1'). The root key rides the SAME per-level override
/// mechanism as the level-0 `role: "page_title"` / `show_bullet` rules — a
/// `sortkey` (or `sort_key`) key inside a rule that fires for roots. The spec
/// is a plain sort-key string (`"added_ts"` / `"-added_ts"`, `-` = DESC), the
/// same grammar `sortkey:` accepts elsewhere.
///
/// Evaluated against a synthetic level-0 probe (`{level:0, depth:0}`) so only
/// rules that fire on ROOTS contribute — a `when: gt("depth", 1)` rule never
/// sets the root key. Row-column predicates are absent from the probe, so a
/// data-dependent rule cannot set a single global root key (correct: the root
/// order is one decision for the whole bucket). Last matching override wins,
/// matching `evaluate_rules_with_positional`'s declaration-order semantics.
///
/// `None` (no rule declares a root key) leaves roots in the order of their
/// siblings.
pub fn extract_root_sort_key(rules: &[RuleSpec]) -> Result<Option<SortKey>, String> {
    let probe: HashMap<String, Value> = HashMap::from([
        ("level".to_string(), Value::Integer(0)),
        ("depth".to_string(), Value::Integer(0)),
    ]);
    let declared = rules
        .iter()
        .filter(|rule| rule.when.evaluate(&probe))
        .filter_map(|rule| {
            rule.overrides
                .get("sortkey")
                .or_else(|| rule.overrides.get("sort_key"))
        })
        .next_back();
    match declared {
        None => Ok(None),
        Some(Value::String(spec)) => SortKey::parse(spec).map(Some),
        Some(other) => Err(format!(
            "the sortkey of a level-0 rule is \"name\" or \"-name\", not {other:?}"
        )),
    }
}

/// Evaluate every rule's `when` predicate against the per-row context and
/// merge matching `override` maps in declaration order (later wins per key).
///
/// `positional` injects builder-specific keys (`level`/`depth` for tree,
/// `position`/`count`/`is_first`/`is_last` for list, etc.) alongside the
/// row's own columns. Predicates can reference either via `eq("level", 0)`
/// or `eq("status", "done")` interchangeably.
pub fn evaluate_rules_with_positional(
    rules: &[RuleSpec],
    positional: &HashMap<String, Value>,
    row: &Arc<DataRow>,
) -> HashMap<String, Value> {
    let mut ctx_map: HashMap<String, Value> = (**row).clone();
    for (k, v) in positional {
        ctx_map.insert(k.clone(), v.clone());
    }
    let mut merged = HashMap::new();
    for rule in rules {
        if rule.when.evaluate(&ctx_map) {
            for (k, v) in &rule.overrides {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    merged
}

/// Lower-level: apply rules + flags + interpret to an *already-built* row
/// context. Used by the streaming driver, where `parent_space` and the
/// row-mutability handle are wired into the context before this is called.
///
/// Returns `(node, overrides)` — the interpreted widget plus the
/// rule-override map (empty when no rules matched). Tree-style builders
/// thread the overrides into wrapper props (e.g. `tree_item.show_bullet`).
pub fn apply_rules_and_interpret_with_ctx<F, W>(
    row_ctx: RenderContext,
    template: &RenderExpr,
    rules: &[RuleSpec],
    row: &Arc<DataRow>,
    positional: HashMap<String, Value>,
    interpret: F,
) -> (W, HashMap<String, Value>)
where
    F: Fn(&RenderExpr, &RenderContext) -> W,
    W: WithEntity,
{
    // The row's identity is resolved once, here, before the template sees the
    // row: the `id` column is read again by `live_block`, by every value fn and
    // by navigation, so a row whose column forms no URI is answered now
    // instead of at each of those conversions.
    let row_id = holon_api::row_id_of(row);
    if let holon_api::RowId::Unusable(refusal) = row_id {
        return (W::refused_row(&refusal), HashMap::new());
    }

    let merged = if rules.is_empty() {
        HashMap::new()
    } else {
        evaluate_rules_with_positional(rules, &positional, row)
    };

    let row_ctx = if merged.is_empty() {
        row_ctx
    } else {
        let mut flags = row_ctx.flags.clone();
        flags.extend(merged.clone());
        row_ctx.with_flags(flags)
    };

    let mut node = interpret(template, &row_ctx);
    node.attach_entity(Arc::clone(row), row_id.entity());

    (node, merged)
}

/// Higher-level: build the standard row context (with_row + profile + ops)
/// and apply rules + interpret. Used by builders that don't need
/// streaming-specific context wiring (parent_space, row mutability).
pub fn apply_full_row_pipeline<F, W>(
    services: &dyn BuilderServices,
    base_ctx: &RenderContext,
    template: &RenderExpr,
    rules: &[RuleSpec],
    row: &Arc<DataRow>,
    positional: HashMap<String, Value>,
    interpret: F,
) -> (W, HashMap<String, Value>)
where
    F: Fn(&RenderExpr, &RenderContext) -> W,
    W: WithEntity,
{
    let row_ctx = base_ctx.with_row(Arc::clone(row), services);
    let ops: Vec<OperationWiring> = services
        .resolve_profile_shared(row_ctx.row())
        .map(|p| {
            p.operations
                .iter()
                .cloned()
                .map(|d| d.to_default_wiring())
                .collect()
        })
        .unwrap_or_default();
    let row_ctx = if ops.is_empty() {
        row_ctx
    } else {
        row_ctx.with_operations(ops, services)
    };

    apply_rules_and_interpret_with_ctx(row_ctx, template, rules, row, positional, interpret)
}

#[cfg(test)]
mod tests {
    use holon_api::predicate::Predicate;
    use holon_api::render_types::RuleSpec;

    use super::*;

    fn row_with(pairs: &[(&str, Value)]) -> Arc<DataRow> {
        Arc::new(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    /// FU-6 regression: list-style positional context (`position`/`count`/
    /// `is_first`/`is_last`) is visible to predicates and drives per-row
    /// `override` merges. Mirrors what the macro static arm computes.
    #[test]
    fn list_positional_rules_fire_on_first_and_last() {
        let rules: Vec<RuleSpec> = vec![
            RuleSpec {
                when: Predicate::Eq {
                    field: "is_first".into(),
                    value: Value::Boolean(true),
                },
                overrides: HashMap::from([(
                    "role".to_string(),
                    Value::String("header".to_string()),
                )]),
            },
            RuleSpec {
                when: Predicate::Eq {
                    field: "is_last".into(),
                    value: Value::Boolean(true),
                },
                overrides: HashMap::from([(
                    "role".to_string(),
                    Value::String("footer".to_string()),
                )]),
            },
        ];

        let positional_for = |i: i64, count: i64| -> HashMap<String, Value> {
            HashMap::from([
                ("position".to_string(), Value::Integer(i)),
                ("count".to_string(), Value::Integer(count)),
                ("is_first".to_string(), Value::Boolean(i == 0)),
                ("is_last".to_string(), Value::Boolean(i + 1 == count)),
            ])
        };

        let row_first = row_with(&[("id", Value::String("a".into()))]);
        let row_middle = row_with(&[("id", Value::String("b".into()))]);
        let row_last = row_with(&[("id", Value::String("c".into()))]);

        let m_first = evaluate_rules_with_positional(&rules, &positional_for(0, 3), &row_first);
        assert_eq!(
            m_first.get("role"),
            Some(&Value::String("header".to_string()))
        );

        let m_middle = evaluate_rules_with_positional(&rules, &positional_for(1, 3), &row_middle);
        assert!(
            m_middle.is_empty(),
            "middle row should match neither is_first nor is_last; got {m_middle:?}"
        );

        let m_last = evaluate_rules_with_positional(&rules, &positional_for(2, 3), &row_last);
        assert_eq!(
            m_last.get("role"),
            Some(&Value::String("footer".to_string()))
        );
    }

    /// Tree-style positional context (`level`/`depth`) — same evaluator,
    /// different keys. This is the path `shared_tree_build` takes.
    #[test]
    fn tree_positional_rules_fire_on_level() {
        let rules: Vec<RuleSpec> = vec![RuleSpec {
            when: Predicate::Eq {
                field: "level".into(),
                value: Value::Integer(0),
            },
            overrides: HashMap::from([(
                "role".to_string(),
                Value::String("page_title".to_string()),
            )]),
        }];

        let row = row_with(&[("id", Value::String("doc".into()))]);

        let positional_root = HashMap::from([
            ("level".to_string(), Value::Integer(0)),
            ("depth".to_string(), Value::Integer(0)),
        ]);
        let merged_root = evaluate_rules_with_positional(&rules, &positional_root, &row);
        assert_eq!(
            merged_root.get("role"),
            Some(&Value::String("page_title".to_string()))
        );

        let positional_child = HashMap::from([
            ("level".to_string(), Value::Integer(1)),
            ("depth".to_string(), Value::Integer(1)),
        ]);
        let merged_child = evaluate_rules_with_positional(&rules, &positional_child, &row);
        assert!(merged_child.is_empty());
    }

    /// Rules can also reference the row's own columns (the union of row
    /// data + positional). Predicates like `eq("status", "done")` work
    /// the same as `eq("position", 0)`.
    #[test]
    fn rules_can_match_row_columns() {
        let rules: Vec<RuleSpec> = vec![RuleSpec {
            when: Predicate::Eq {
                field: "status".into(),
                value: Value::String("done".into()),
            },
            overrides: HashMap::from([(
                "role".to_string(),
                Value::String("completed".to_string()),
            )]),
        }];

        let row_done = row_with(&[
            ("id", Value::String("a".into())),
            ("status", Value::String("done".into())),
        ]);
        let row_open = row_with(&[
            ("id", Value::String("b".into())),
            ("status", Value::String("todo".into())),
        ]);

        let positional = HashMap::new();
        let m_done = evaluate_rules_with_positional(&rules, &positional, &row_done);
        assert_eq!(
            m_done.get("role"),
            Some(&Value::String("completed".to_string()))
        );

        let m_open = evaluate_rules_with_positional(&rules, &positional, &row_open);
        assert!(m_open.is_empty());
    }

    /// RULING C1': a level-0 rule carrying `sortkey` yields the root key; the
    /// SAME rule that sets `role: "page_title"` (the right-sidebar precedent)
    /// declares it. A render with no such rule yields `None` (roots keep
    /// `sort_key` order — no global flip).
    #[test]
    fn extract_root_sort_key_reads_level0_rule_override() {
        // No rules → None.
        assert_eq!(extract_root_sort_key(&[]), Ok(None));

        // Level-0 rule with a `sortkey` override → that spec.
        let rules = vec![RuleSpec {
            when: Predicate::Eq {
                field: "level".into(),
                value: Value::Integer(0),
            },
            overrides: HashMap::from([
                ("role".to_string(), Value::String("page_title".to_string())),
                (
                    "sortkey".to_string(),
                    Value::String("-added_ts".to_string()),
                ),
            ]),
        }];
        assert_eq!(
            extract_root_sort_key(&rules),
            Ok(Some(SortKey::parse("-added_ts").unwrap()))
        );

        // A rule that does NOT fire on roots (depth > 1) must not set the key.
        let deep_rules = vec![RuleSpec {
            when: Predicate::Gt {
                field: "depth".into(),
                value: Value::Integer(1),
            },
            overrides: HashMap::from([(
                "sortkey".to_string(),
                Value::String("content".to_string()),
            )]),
        }];
        assert_eq!(extract_root_sort_key(&deep_rules), Ok(None));

        // Level-0 rules WITHOUT a sortkey override → None (the common case:
        // role/bullet-only rules leave roots in sort_key order).
        let role_only = vec![RuleSpec {
            when: Predicate::Eq {
                field: "level".into(),
                value: Value::Integer(0),
            },
            overrides: HashMap::from([(
                "role".to_string(),
                Value::String("page_title".to_string()),
            )]),
        }];
        assert_eq!(extract_root_sort_key(&role_only), Ok(None));
    }

    /// Last matching override wins, matching declaration-order semantics: a
    /// later level-0 rule's `sortkey` beats an earlier one (the explicit
    /// override beating a would-be default).
    #[test]
    fn extract_root_sort_key_last_matching_override_wins() {
        let rules = vec![
            RuleSpec {
                when: Predicate::Always,
                overrides: HashMap::from([(
                    "sortkey".to_string(),
                    Value::String("content".to_string()),
                )]),
            },
            RuleSpec {
                when: Predicate::Eq {
                    field: "level".into(),
                    value: Value::Integer(0),
                },
                overrides: HashMap::from([(
                    "sortkey".to_string(),
                    Value::String("-added_ts".to_string()),
                )]),
            },
        ];
        assert_eq!(
            extract_root_sort_key(&rules),
            Ok(Some(SortKey::parse("-added_ts").unwrap()))
        );
    }

    /// Last rule wins per key when multiple rules match — declaration order
    /// matters. Mirrors the original `shared_tree_build` semantics.
    #[test]
    fn later_rule_wins_per_override_key() {
        let rules: Vec<RuleSpec> = vec![
            RuleSpec {
                when: Predicate::Always,
                overrides: HashMap::from([(
                    "role".to_string(),
                    Value::String("first".to_string()),
                )]),
            },
            RuleSpec {
                when: Predicate::Always,
                overrides: HashMap::from([(
                    "role".to_string(),
                    Value::String("second".to_string()),
                )]),
            },
        ];

        let row = row_with(&[("id", Value::String("x".into()))]);
        let merged = evaluate_rules_with_positional(&rules, &HashMap::new(), &row);
        assert_eq!(
            merged.get("role"),
            Some(&Value::String("second".to_string()))
        );
    }
}
