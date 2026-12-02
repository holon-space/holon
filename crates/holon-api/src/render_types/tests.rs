use super::*;

fn fc(name: &str, args: Vec<Arg>) -> RenderExpr {
    RenderExpr::FunctionCall {
        name: name.into(),
        args,
    }
}

fn named_arg(name: &str, value: RenderExpr) -> Arg {
    Arg {
        name: Some(name.into()),
        value,
    }
}

#[test]
fn every_type_hint_round_trips_through_json() {
    let block = EntityName::new("block");
    let hints = [
        TypeHint::Bool,
        TypeHint::String,
        TypeHint::Number,
        TypeHint::EntityId {
            entity_name: block.clone(),
        },
        TypeHint::EntityIdOrRoot {
            entity_name: block.clone(),
        },
        TypeHint::RowKey,
        TypeHint::FieldValue {
            field_param: "field".into(),
            fields: vec![OperationParam::from_hint(
                "parent_id",
                TypeHint::EntityIdOrRoot {
                    entity_name: block.clone(),
                },
                String::new(),
            )],
        },
        TypeHint::Enum {
            type_name: "TaskState".into(),
            variants: vec!["TODO".into()],
        },
        TypeHint::Object {
            fields: vec![OperationParam::from_hint(
                "inner",
                TypeHint::RowKey,
                String::new(),
            )],
        },
        TypeHint::Expr,
        TypeHint::Collection,
        TypeHint::Newtype {
            type_name: "FileName".into(),
        },
        TypeHint::PlaceId {
            place: crate::types::PlaceName("Project".into()),
        },
    ];
    // No `_` arm: a new variant does not compile until it gets an index here
    // and a case in `hints`.
    const VARIANTS: usize = 13;
    let index = |h: &TypeHint| match h {
        TypeHint::Bool => 0,
        TypeHint::String => 1,
        TypeHint::Number => 2,
        TypeHint::EntityId { .. } => 3,
        TypeHint::EntityIdOrRoot { .. } => 4,
        TypeHint::FieldValue { .. } => 5,
        TypeHint::RowKey => 6,
        TypeHint::Object { .. } => 7,
        TypeHint::Expr => 8,
        TypeHint::Collection => 9,
        TypeHint::Enum { .. } => 10,
        TypeHint::Newtype { .. } => 11,
        TypeHint::PlaceId { .. } => 12,
    };
    let covered: std::collections::BTreeSet<usize> = hints.iter().map(index).collect();
    assert_eq!(
        covered,
        (0..VARIANTS).collect(),
        "a TypeHint variant has no round-trip case"
    );
    for type_hint in hints {
        let param = OperationParam::from_hint("p", type_hint, String::new());
        let json = serde_json::to_string(&param).expect("serialize OperationParam");
        let back: OperationParam = serde_json::from_str(&json)
            .unwrap_or_else(|e| panic!("{json} did not deserialize: {e}"));
        assert_eq!(back, param);
    }
}

#[test]
fn to_rhai_table() {
    assert_eq!(fc("table", vec![]).to_rhai(), "table()");
}

#[test]
fn to_rhai_list_with_live_block() {
    let expr = fc(
        "list",
        vec![named_arg("item_template", fc("live_block", vec![]))],
    );
    assert_eq!(expr.to_rhai(), r#"list(#{item_template: live_block()})"#);
}

#[test]
fn to_rhai_columns_with_gap() {
    let expr = fc(
        "columns",
        vec![
            named_arg(
                "gap",
                RenderExpr::Literal {
                    value: Value::Integer(4),
                },
            ),
            named_arg("item_template", fc("live_block", vec![])),
        ],
    );
    assert_eq!(
        expr.to_rhai(),
        r#"columns(#{gap: 4, item_template: live_block()})"#,
    );
}

#[test]
fn to_rhai_nested_row_text_col() {
    let expr = fc(
        "list",
        vec![named_arg(
            "item_template",
            fc(
                "row",
                vec![Arg {
                    name: None,
                    value: fc(
                        "text",
                        vec![Arg {
                            name: None,
                            value: RenderExpr::ColumnRef {
                                name: "content".into(),
                            },
                        }],
                    ),
                }],
            ),
        )],
    );
    assert_eq!(
        expr.to_rhai(),
        r#"list(#{item_template: row(text(col("content")))})"#,
    );
}

#[test]
fn to_rhai_column_ref() {
    assert_eq!(
        RenderExpr::ColumnRef { name: "id".into() }.to_rhai(),
        r#"col("id")"#,
    );
}

#[test]
fn visible_columns_extracts_column_refs() {
    let expr = fc(
        "row",
        vec![
            Arg {
                name: None,
                value: fc(
                    "text",
                    vec![Arg {
                        name: None,
                        value: RenderExpr::ColumnRef {
                            name: "content".into(),
                        },
                    }],
                ),
            },
            Arg {
                name: None,
                value: fc(
                    "badge",
                    vec![Arg {
                        name: None,
                        value: RenderExpr::ColumnRef {
                            name: "task_state".into(),
                        },
                    }],
                ),
            },
        ],
    );
    let cols = expr.visible_columns();
    assert_eq!(cols, vec!["content", "task_state"]);
}

#[test]
fn visible_columns_empty_for_live_block() {
    let expr = fc(
        "list",
        vec![named_arg("item_template", fc("live_block", vec![]))],
    );
    assert!(expr.visible_columns().is_empty());
}

mod placement_wire {
    use proptest::prelude::*;

    use super::*;
    use crate::EntityUri;
    use crate::StorageEntity;

    fn block_uri() -> impl Strategy<Value = EntityUri> {
        "[a-z0-9-]{1,8}".prop_map(|id| EntityUri::parse(&format!("block:{id}")).unwrap())
    }

    fn keys() -> impl Strategy<Value = (String, String)> {
        ("[a-z_]{1,10}", "[a-z_]{1,10}").prop_filter("distinct keys", |(p, a)| p != a)
    }

    fn wire(placement: &Placement, parent_key: &str, after_key: &str) -> StorageEntity {
        placement
            .to_params(parent_key, after_key)
            .into_iter()
            .map(|(k, v)| (k.into(), v))
            .collect()
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..proptest::test_runner::Config::default()
        })]

        /// Every placement crosses the wire as its two flat keys and parses back.
        #[test]
        fn flat_keys_round_trip(
            parent in block_uri(),
            after in prop::option::of(block_uri()),
            (parent_key, after_key) in keys(),
        ) {
            let placement = Placement::new(parent, after);
            let params = wire(&placement, &parent_key, &after_key);
            prop_assert_eq!(Placement::from_params(&params, &parent_key, &after_key), Ok(placement));
        }

        /// A missing parent or a malformed half is an error naming its key.
        #[test]
        fn a_missing_or_malformed_key_is_named(
            parent in block_uri(),
            (parent_key, after_key) in keys(),
            broken in prop_oneof![
                Just(None),
                Just(Some(Value::Integer(7))),
                Just(Some(Value::String(String::new()))),
            ],
            break_parent in any::<bool>(),
        ) {
            let mut params = wire(&Placement::new(parent.clone(), Some(parent)), &parent_key, &after_key);
            let key = if break_parent { &parent_key } else { &after_key };
            match &broken {
                None => { params.remove(key.as_str()); }
                Some(value) => { params.insert(key.as_str().into(), value.clone()); }
            }
            let result = Placement::from_params(&params, &parent_key, &after_key);
            if !break_parent && broken.is_none() {
                prop_assert!(result.is_ok(), "the anchor is optional");
            } else {
                let err = result.unwrap_err();
                prop_assert!(err.contains(&format!("'{key}'")), "{err:?} names {key}");
            }
        }
    }
}
