//! The notice of a view whose query left out its sort column, as a frontend
//! that draws text shows it.
//!
//! Example-based: which rows owe a notice is a property of
//! `drawn_order_matches_store`. Here each layout has its own paint path, and
//! the closed list of layouts is the input.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon_api::Change;
use holon_api::ChangeOrigin;
use holon_api::Value;
use holon_api::widget_spec::EnrichedRow;
use holon_frontend::RenderContext;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::reactive::ReactiveRowSet;
use holon_frontend::reactive_view_model::ReactiveViewModel;

const LINES: usize = 5;
/// Holds all the lines beside each other.
const WIDE: usize = 100;
/// Too narrow for the notice in one line, and for the lines beside each other.
const NARROW: [usize; 2] = [60, 40];
const GUARD: Duration = Duration::from_secs(10);

const VIEWS: [&str; 5] = [
    r#"list(#{sortkey: "sort_key", item_template: text(col("content"))})"#,
    r#"table(#{sortkey: "sort_key", item_template: text(col("content"))})"#,
    r#"table(#{sortkey: "sort_key", columns: [#{header: "Id", cell: text(col("content"))}]})"#,
    r#"columns(#{sortkey: "sort_key", item_template: text(col("content"))})"#,
    r#"board(#{sortkey: "sort_key", item_template: card(text(col("content")))})"#,
];

#[derive(Clone, Copy, Debug)]
enum Column {
    LeftOut,
    /// The reverse of the order of the ids.
    Falling,
}

fn id(n: usize) -> String {
    format!("block:line-{n:02}")
}

fn row(n: usize, column: Column) -> EnrichedRow {
    let mut row = HashMap::from([
        ("id".to_string(), Value::String(id(n))),
        ("content".to_string(), Value::String(id(n))),
        (
            "parent_id".to_string(),
            Value::String("block:page".to_string()),
        ),
    ]);
    if let Column::Falling = column {
        row.insert(
            "sort_key".to_string(),
            Value::String(format!("{:02}", 99 - n)),
        );
    }
    EnrichedRow::from_raw(row, |_| HashMap::new())
}

/// Nothing of the notice is lost, and the name of the column is in one piece.
/// A frontend may break a line at a backquote, so spaces do not count.
fn has_whole_notice(screen: &str) -> bool {
    let notice =
        "the lines are not in the order asked for, because the query does not give `sort_key`";
    let letters = |text: &str| text.split_whitespace().collect::<String>();
    letters(screen).contains(&letters(notice)) && screen.contains("sort_key")
}

/// What is wrong with `screen`: the notice with the name of the column stands
/// above the lines, which are in the order of the ids, or there is no notice
/// and the lines are in the order of the column.
fn fault(screen: &str, column: Column) -> Option<String> {
    let drawn: Vec<&str> = screen
        .match_indices("block:line-")
        .map(|(at, name)| &screen[at..at + name.len() + 2])
        .collect();
    let mut want: Vec<String> = (0..LINES).map(id).collect();
    if let Column::Falling = column {
        want.reverse();
    }
    if drawn != want {
        return Some(format!("the lines are {drawn:?}, not {want:?}"));
    }
    let above = &screen[..screen.find("block:line-").expect("a line is drawn")];
    match column {
        Column::LeftOut if !has_whole_notice(above) => {
            Some("no notice with the name of the column above the lines".to_string())
        }
        Column::Falling if screen.contains("sort_key") => {
            Some("a notice, and the column is there".to_string())
        }
        _ => None,
    }
}

/// Draws every layout with `draw`, which gives the text of a screen of that
/// many cells: over a snapshot of rows, and over live rows that get the column
/// and lose it.
/// Panics with the faults of all layouts.
pub async fn every_layout_draws_its_notice(
    engine: &Arc<ReactiveEngine>,
    mut draw: impl FnMut(Arc<ReactiveViewModel>, usize) -> String,
) {
    let services: Arc<dyn BuilderServices> = engine.clone();
    let mut faults = Vec::new();
    for dsl in VIEWS {
        let expr = holon_api::render_dsl::parse_render_dsl(dsl).expect("the view parses");

        for column in [Column::LeftOut, Column::Falling] {
            let rows: Vec<_> = (0..LINES)
                .map(|n| Arc::new(row(n, column).into_inner()))
                .collect();
            let tree =
                Arc::new(services.interpret(&expr, &RenderContext::default().with_data_rows(rows)));
            let screen = draw(tree.clone(), WIDE);
            if let Some(fault) = fault(&screen, column) {
                faults.push(format!("{dsl}, snapshot, {column:?}: {fault}\n{screen}"));
            }
            if let Column::LeftOut = column {
                for width in NARROW {
                    let screen = draw(tree.clone(), width);
                    if !has_whole_notice(&screen) {
                        faults.push(format!(
                            "{dsl}, {width} cells: the notice is not whole\n{screen}"
                        ));
                    }
                }
            }
        }

        let source = Arc::new(ReactiveRowSet::new());
        source.set_generation(1);
        let tree = Arc::new(services.interpret(
            &expr,
            &RenderContext {
                data_source: Some(source.clone()),
                ..Default::default()
            },
        ));
        let view = tree.collection.clone().expect("live rows give a live view");
        view.start(services.clone(), &tokio::runtime::Handle::current());
        'steps: for (step, column) in [Column::LeftOut, Column::Falling, Column::LeftOut]
            .into_iter()
            .enumerate()
        {
            for n in 0..LINES {
                let data = row(n, column);
                let origin = ChangeOrigin::Remote {
                    operation_id: None,
                    trace_id: None,
                };
                let change = if step == 0 {
                    Change::Created { data, origin }
                } else {
                    Change::Updated {
                        id: id(n),
                        data,
                        origin,
                    }
                };
                source.apply_change(change, 1);
            }
            let start = Instant::now();
            loop {
                let screen = draw(tree.clone(), WIDE);
                let Some(fault) = fault(&screen, column) else {
                    break;
                };
                if start.elapsed() > GUARD {
                    faults.push(format!(
                        "{dsl}, live step {step}, {column:?}: {fault}\n{screen}"
                    ));
                    break 'steps;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n\n"));
}
