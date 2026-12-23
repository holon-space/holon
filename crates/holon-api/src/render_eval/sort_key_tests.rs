//! The order of rows that no single kind of value shows: integers beside
//! floats, rows without the property, rows that stand after all others. The
//! views themselves are the concern of `sort_key_order` in holon-frontend.

use std::cmp::Ordering;

use proptest::prelude::*;

use super::*;

/// The numeric order, without rounding the integer.
fn numeric(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
        (Value::Float(a), Value::Float(b)) => a.partial_cmp(b).expect("finite"),
        (Value::Integer(a), Value::Float(b)) => {
            i128::from(*a)
                .cmp(&(b.floor() as i128))
                .then(if b.fract() == 0.0 {
                    Ordering::Equal
                } else {
                    Ordering::Less
                })
        }
        (Value::Float(_), Value::Integer(_)) => numeric(b, a).reverse(),
        other => panic!("numbers, not {other:?}"),
    }
}

fn number() -> impl Strategy<Value = Value> {
    const EDGE: i64 = 1 << 53;
    prop_oneof![
        (-3i64..4).prop_map(Value::Integer),
        (-6i32..8).prop_map(|half| Value::Float(f64::from(half) / 2.0)),
        (EDGE - 2..EDGE + 3).prop_map(Value::Integer),
        (EDGE - 2..EDGE + 3).prop_map(|i| Value::Float(i as f64)),
        any::<i64>().prop_map(Value::Integer),
        any::<f64>()
            .prop_filter("a stored float is finite", |f| f.is_finite())
            .prop_map(Value::Float),
    ]
}

/// `None` is a row without the column, null a row that states it as empty.
fn rows() -> impl Strategy<Value = Vec<Arc<DataRow>>> {
    let cell = prop_oneof![
        4 => number().prop_map(Some),
        1 => Just(Some(Value::Null)),
        1 => Just(None),
    ];
    let place = prop_oneof![
        4 => "[7-9A]{1,3}".prop_map(Some),
        1 => Just(None),
        1 => "[0-9]{0,2}".prop_map(|rest| Some(format!("{AFTER_ALL_ROWS}{rest}"))),
    ];
    prop::collection::vec((cell, place), 0..8).prop_map(|rows| {
        rows.into_iter()
            .enumerate()
            .map(|(n, (cell, place))| {
                let mut row = DataRow::new();
                row.insert("id".to_string(), Value::String(format!("{:02}", 50 - n)));
                row.extend(cell.map(|cell| ("n".to_string(), cell)));
                row.extend(place.map(|place| ("sort_key".to_string(), Value::String(place))));
                Arc::new(row)
            })
            .collect()
    })
}

/// How the view must order two rows by `n`.
fn asked(a: &DataRow, b: &DataRow, descending: bool) -> Ordering {
    let place = |row: &DataRow| {
        row.get("sort_key")
            .map(|v| v.as_string().unwrap().to_string())
    };
    let last = |row: &DataRow| place(row).is_some_and(|key| key.starts_with(AFTER_ALL_ROWS));
    let value = |row: &DataRow| row.get("n").filter(|v| **v != Value::Null).cloned();
    let by_id = a["id"].as_string().cmp(&b["id"].as_string());
    if last(a) || last(b) {
        return last(a)
            .cmp(&last(b))
            .then_with(|| place(a).cmp(&place(b)))
            .then(by_id);
    }
    match (value(a), value(b)) {
        (Some(a), Some(b)) if descending => numeric(&b, &a).then(by_id),
        (Some(a), Some(b)) => numeric(&a, &b).then(by_id),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => (place(a).is_none(), place(a))
            .cmp(&(place(b).is_none(), place(b)))
            .then(by_id),
    }
}

proptest! {
    #[test]
    fn rows_stand_by_value_then_by_place_then_by_id(rows in rows(), descending in any::<bool>()) {
        let sort_key = SortKey { column: "n".to_string(), descending };
        let sorted = sorted_rows(&rows, Some(&sort_key));
        prop_assert_eq!(sorted.len(), rows.len());
        for (i, a) in sorted.iter().enumerate() {
            for b in &sorted[i + 1..] {
                prop_assert_eq!(asked(a, b, descending), Ordering::Less, "{:?} before {:?}", a, b);
            }
        }
    }

    #[test]
    fn a_sort_key_reads_the_same_in_each_spelling(
        column in "[a-z_]{1,8}",
        descending in any::<bool>(),
        name in prop_oneof![Just("sortkey"), Just("sort_key")],
    ) {
        let spec = format!("{}{column}", if descending { "-" } else { "" });
        for authored in [
            RenderExpr::ColumnRef { name: spec.clone() },
            RenderExpr::Literal { value: Value::String(spec.clone()) },
        ] {
            let read = SortKey::from_args(&args(name, authored));
            prop_assert_eq!(read, Ok(Some(SortKey { column: column.clone(), descending })));
        }
    }
}

fn args(name: &str, expr: RenderExpr) -> ResolvedArgs {
    ResolvedArgs {
        positional: vec![],
        positional_exprs: vec![],
        named: HashMap::new(),
        rows: HashMap::new(),
        templates: HashMap::from([(name.to_string(), expr)]),
        widget: None,
    }
}

/// Every shape that is refused; the set is closed.
#[test]
fn a_sort_key_that_names_no_column_is_refused() {
    let text = |s: &str| RenderExpr::Literal {
        value: Value::String(s.to_string()),
    };
    for refused in [
        text(""),
        text("-"),
        RenderExpr::Literal {
            value: Value::Integer(1),
        },
        RenderExpr::Array { items: vec![] },
    ] {
        assert!(
            SortKey::from_args(&args("sortkey", refused.clone())).is_err(),
            "{refused:?}"
        );
    }
}

/// The types of the drawn rows; only `thing` has a profile, and it declares
/// `n`. The last one is a row without an id.
const TYPES: [Option<&str>; 4] = [Some("block"), Some("thing"), Some("other"), None];

fn profiles() -> ProfileCache {
    let name = crate::EntityName::new("thing");
    ProfileCache::new(HashMap::from([(
        name.clone(),
        crate::entity_profile::EntityProfile {
            entity_name: name,
            variants: Vec::new(),
            computed_fields: Vec::new(),
            virtual_child: None,
            declared_columns: ["n".to_string()].into(),
            render_requirements: Default::default(),
        },
    )]))
}

/// Rows of the given types, each with its cell in `column`.
fn check_verdict(column: &str, cells: &[(Option<&str>, Option<Value>)]) -> SortColumn {
    let rows: Vec<Arc<DataRow>> = cells
        .iter()
        .enumerate()
        .map(|(i, (kind, cell))| {
            let id = kind.map(|kind| ("id".to_string(), Value::String(format!("{kind}:{i}"))));
            let cell = cell.clone().map(|cell| (column.to_string(), cell));
            Arc::new(id.into_iter().chain(cell).collect())
        })
        .collect();
    let missing: Vec<Option<&str>> = cells
        .iter()
        .filter(|(_, cell)| cell.is_none())
        .map(|(kind, _)| *kind)
        .collect();
    let declaring = match column {
        "sort_key" => Some("block"),
        "n" => Some("thing"),
        _ => None,
    };
    let asked = if declaring.is_some() && missing.contains(&declaring) {
        SortColumn::LeftOut
    } else if !cells.is_empty() && missing.len() == cells.len() {
        SortColumn::Unknown
    } else {
        SortColumn::Usable
    };
    let judged = SortColumn::judge(column, &rows, &profiles());
    assert_eq!(judged, asked, "{column} in {cells:?}");
    judged
}

proptest! {
    #[test]
    fn a_sort_column_is_left_out_only_where_a_type_declares_it(
        column in prop::sample::select(vec!["sort_key", "n", "x"]),
        cells in prop::collection::vec(
            (
                prop::sample::select(TYPES.to_vec()),
                prop_oneof![
                    2 => Just(None),
                    1 => Just(Some(Value::Null)),
                    2 => Just(Some(Value::Integer(1))),
                ],
            ),
            0..5,
        ),
    ) {
        check_verdict(column, &cells);
    }
}

/// One case for each verdict and each way to it, through the same check.
#[test]
fn each_verdict_on_a_sort_column() {
    let (block, thing, other) = (Some("block"), Some("thing"), Some("other"));
    let value = || Some(Value::Integer(1));
    for (column, cells, verdict) in [
        ("sort_key", vec![], SortColumn::Usable),
        ("sort_key", vec![(block, None)], SortColumn::LeftOut),
        (
            "sort_key",
            vec![(block, Some(Value::Null))],
            SortColumn::Usable,
        ),
        ("sort_key", vec![(thing, None)], SortColumn::Unknown),
        ("n", vec![(thing, None)], SortColumn::LeftOut),
        (
            "n",
            vec![(other, value()), (thing, None)],
            SortColumn::LeftOut,
        ),
        ("n", vec![(block, None)], SortColumn::Unknown),
        (
            "n",
            vec![(block, None), (block, value())],
            SortColumn::Usable,
        ),
        ("x", vec![(None, None)], SortColumn::Unknown),
    ] {
        assert_eq!(
            check_verdict(column, &cells),
            verdict,
            "{column} in {cells:?}"
        );
    }
}
