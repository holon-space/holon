//! Each view that sorts draws one order for one sort key, live and as a
//! snapshot: the values in their own order or its exact reverse, and null last
//! in both. The stores and their keys are the concern
//! of `drawn_order_matches_store`; here the values are free.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use holon_api::Change;
use holon_api::ChangeOrigin;
use holon_api::Value;
use holon_api::widget_spec::DataRow;
use holon_api::widget_spec::EnrichedRow;
use holon_frontend::ReactiveViewModel;
use holon_frontend::RenderContext;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveRowSet;
use holon_frontend::reactive::StubBuilderServices;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

const VIEWS: [&str; 6] = ["list", "table", "columns", "tree", "outline", "board"];

/// The values of the sort column, one row each.
type Column = Vec<Value>;

fn text(s: &str) -> Value {
    Value::String(s.to_string())
}

/// One kind of value in a column, with nulls. Texts are often the start of each
/// other, as fractional keys are. U+0000 and U+10FFFF are no characters of a
/// key: the tree uses the last one for its own rows.
fn column() -> impl Strategy<Value = Column> {
    fn of(value: impl Strategy<Value = Value> + 'static) -> BoxedStrategy<Column> {
        prop::collection::vec(prop_oneof![6 => value, 1 => Just(Value::Null)], 1..7).boxed()
    }
    prop_oneof![
        4 => of("[078F]{0,4}".prop_map(Value::String)),
        2 => of("[^\u{0}\u{10FFFF}]{0,4}".prop_map(Value::String)),
        1 => of((-3i64..12).prop_map(Value::Integer)),
        1 => of(any::<i64>().prop_map(Value::Integer)),
        1 => of(any::<f64>()
            .prop_filter("a stored float is finite", |f| f.is_finite())
            .prop_map(Value::Float)),
    ]
}

fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
        (Value::Float(a), Value::Float(b)) => a.partial_cmp(b).expect("finite"),
        other => panic!("one kind of value in a column, not {other:?}"),
    }
}

/// The ids fall as the rows are given, so neither the order of arrival nor the
/// order of the ids is the order of the values by chance.
fn rows(column: &Column) -> Vec<DataRow> {
    column
        .iter()
        .enumerate()
        .map(|(n, value)| {
            HashMap::from([
                ("id".to_string(), text(&format!("block:{:02}", 99 - n))),
                ("parent_id".to_string(), text("block:page")),
                ("key".to_string(), value.clone()),
            ])
        })
        .collect()
}

fn asked(column: &Column, descending: bool) -> Vec<String> {
    let mut rows = rows(column);
    rows.sort_by(|a, b| {
        let (a_key, b_key) = (&a["key"], &b["key"]);
        let by_value = match (a_key, b_key) {
            (Value::Null, _) | (_, Value::Null) => {
                (*a_key == Value::Null).cmp(&(*b_key == Value::Null))
            }
            _ if descending => compare(b_key, a_key),
            _ => compare(a_key, b_key),
        };
        by_value.then_with(|| a["id"].as_string().cmp(&b["id"].as_string()))
    });
    rows.iter()
        .map(|row| row["id"].as_string().expect("an id").to_string())
        .collect()
}

/// The ids drawn in `node`, top to bottom.
fn drawn(node: &ReactiveViewModel, out: &mut Vec<String>) {
    out.extend(
        node.prop_str("content")
            .filter(|content| content.starts_with("block:")),
    );
    for child in &node.children {
        drawn(child, out);
    }
    if let Some(view) = &node.collection {
        for item in view.children_snapshot() {
            drawn(&item, out);
        }
    }
    if let Some(slot) = &node.slot {
        drawn(&slot.content.get_cloned(), out);
    }
}

fn shown(tree: &ReactiveViewModel) -> Vec<String> {
    let mut out = Vec::new();
    drawn(tree, &mut out);
    out
}

/// Every view that does not draw `column` in the order asked for.
async fn wrong_views(column: &Column) -> Vec<String> {
    holon_frontend::shadow_builders::register_render_dsl_widget_names();
    let services: Arc<dyn BuilderServices> = Arc::new(StubBuilderServices::new());
    let mut wrong = Vec::new();
    for view in VIEWS {
        for descending in [false, true] {
            let want = asked(column, descending);
            let spec = if descending { "-key" } else { "key" };
            let expr = holon_api::render_dsl::parse_render_dsl(&format!(
                r#"{view}(#{{parent_id: col("parent_id"), sortkey: "{spec}", item_template: text(col("id"))}})"#
            ))
            .expect("the view parses");

            let snapshot = services.interpret(
                &expr,
                &RenderContext::default()
                    .with_data_rows(rows(column).into_iter().map(Arc::new).collect::<Vec<_>>()),
            );

            let source = ReactiveRowSet::new();
            source.set_generation(1);
            for row in rows(column) {
                source.apply_change(
                    Change::Created {
                        data: EnrichedRow::from_raw(row, |_| HashMap::new()),
                        origin: ChangeOrigin::Remote {
                            operation_id: None,
                            trace_id: None,
                        },
                    },
                    1,
                );
            }
            let live = services.interpret(
                &expr,
                &RenderContext {
                    data_source: Some(Arc::new(source)),
                    ..Default::default()
                },
            );
            holon_frontend::reactive_view::start_reactive_views(
                &live,
                &services,
                &tokio::runtime::Handle::current(),
            );
            let start = tokio::time::Instant::now();
            while shown(&live).len() < want.len() && start.elapsed() < Duration::from_secs(20) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }

            for (path, tree) in [("live", &live), ("snapshot", &snapshot)] {
                let got = shown(tree);
                if got != want {
                    let keys = |ids: &[String]| {
                        ids.iter()
                            .map(|id| {
                                rows(column)
                                    .iter()
                                    .find(|row| row["id"].as_string() == Some(id))
                                    .map(|row| row["key"].clone())
                            })
                            .collect::<Vec<_>>()
                    };
                    wrong.push(format!(
                        "{view} ({path}, {spec})\n   asked: {:?}\n   drawn: {:?}",
                        keys(&want),
                        keys(&got)
                    ));
                }
            }
        }
    }
    wrong
}

#[test]
fn every_view_sorts_by_the_values_and_descending_is_the_exact_reverse() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fixed: [Column; 6] = [
        // One key is the start of the other, as fractional keys are.
        vec![text("8080"), text("80")],
        vec![text(""), text("a"), Value::Null],
        vec![Value::Integer(-5), Value::Integer(-10), Value::Integer(3)],
        vec![Value::Float(-1.5), Value::Float(2.5), Value::Null],
        // Neighbours of the gap in the code points.
        vec![text("\u{E000}"), text("\u{D7FF}"), text("\u{102000}")],
        vec![text("80"), text("80"), text("80")],
    ];
    let red: Vec<String> = fixed
        .iter()
        .map(|column| (column, runtime.block_on(wrong_views(column))))
        .filter(|(_, wrong)| !wrong.is_empty())
        .map(|(column, wrong)| format!("{column:?}\n{}", wrong.join("\n")))
        .collect();
    assert!(
        red.is_empty(),
        "{} of {} fixed columns are drawn in another order than asked:\n{}",
        red.len(),
        fixed.len(),
        red.join("\n")
    );

    TestRunner::new(Config {
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&column(), |column| {
        let wrong = runtime.block_on(wrong_views(&column));
        prop_assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        Ok(())
    })
    .unwrap();
}
