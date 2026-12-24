//! The window draws the notice of a view whose query left out its sort column
//! above the lines, and draws again when only the notice changes.
//!
//! Example-based: which rows owe a notice is a property of
//! `drawn_order_matches_store`. Here each layout has its own paint path, and
//! the closed list of layouts is the input.
//!
//! Run: `cargo test -p holon-gpui --test main sort_notice_windowed::`

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use gpui::TestAppContext;
use gpui::VisualTestContext;
use gpui::point;
use gpui::px;
use gpui::size;
use holon_api::Change;
use holon_api::ChangeOrigin;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::widget_spec::EnrichedRow;
use holon_frontend::RenderContext;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveRowSet;
use holon_frontend::reactive_view::ReactiveView;
use holon_frontend::reactive_view_model::ReactiveViewModel;
use holon_gpui::geometry::BoundsRegistry;
use holon_layout_testing::registry::BlockTreeRegistry;
use support::ReactiveFixtureView;
use support::simulate_wheel_at;

use crate::support;

/// The size of the window of `add_window_view`.
const W: f32 = 1920.0;
const H: f32 = 1080.0;
const GUARD: Duration = Duration::from_secs(20);

/// The view, its number of lines, and whether it scrolls down.
const VIEWS: [(&str, usize, bool); 5] = [
    (
        r#"list(#{sortkey: "sort_key", item_template: text(col("content"))})"#,
        60,
        true,
    ),
    (
        r#"table(#{sortkey: "sort_key", item_template: text(col("content"))})"#,
        60,
        true,
    ),
    (
        r#"table(#{sortkey: "sort_key", columns: [#{header: "Id", cell: text(col("content"))}]})"#,
        60,
        true,
    ),
    // One column per line, side by side.
    (
        r#"columns(#{sortkey: "sort_key", item_template: text(col("content"))})"#,
        5,
        false,
    ),
    (
        r#"board(#{sortkey: "sort_key", item_template: card(text(col("content")))})"#,
        60,
        true,
    ),
];

#[derive(Clone, Copy, Debug)]
enum Column {
    LeftOut,
    /// The order of the ids.
    Rising,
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
    let place = match column {
        Column::LeftOut => None,
        Column::Rising => Some(n),
        Column::Falling => Some(99 - n),
    };
    if let Some(place) = place {
        row.insert("sort_key".to_string(), Value::String(format!("{place:02}")));
    }
    EnrichedRow::from_raw(row, |_| HashMap::new())
}

fn origin() -> ChangeOrigin {
    ChangeOrigin::Remote {
        operation_id: None,
        trace_id: None,
    }
}

/// The painted lines as `(id, x, y)` in reading order, those cut by the edge
/// of the window left out.
fn lines(bounds: &BoundsRegistry) -> Vec<(String, f32, f32)> {
    let mut lines: Vec<(String, f32, f32)> = Vec::new();
    for (_, e) in bounds.all_elements() {
        let Some(text) = e.displayed_text.as_deref() else {
            continue;
        };
        if text.starts_with("block:line-")
            && e.height > 8.0
            && e.y >= 0.0
            && e.y + e.height < H
            && !lines.iter().any(|(id, ..)| id == text)
        {
            lines.push((text.to_string(), e.x, e.y));
        }
    }
    lines.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.1.total_cmp(&b.1)));
    lines
}

/// `(message, y, height)` of the painted notice.
fn notice(bounds: &BoundsRegistry) -> Option<(String, f32, f32)> {
    bounds
        .all_elements()
        .into_iter()
        .find(|(_, e)| &*e.widget_type == "error" && e.height > 0.0)
        .map(|(_, e)| {
            let message = bounds
                .all_elements()
                .into_iter()
                .find(|(_, e)| &*e.widget_type == "error_message")
                .and_then(|(_, e)| e.displayed_text.map(|t| t.to_string()))
                .unwrap_or_default();
            (message, e.y, e.height)
        })
}

/// A window that shows `root`.
fn window(
    cx: &mut TestAppContext,
    root: Arc<ReactiveViewModel>,
    services: Arc<dyn BuilderServices>,
) -> (BoundsRegistry, &mut VisualTestContext) {
    let bounds = BoundsRegistry::new();
    let shown = bounds.clone();
    let (_view, vcx) = cx.add_window_view(move |_, _| {
        ReactiveFixtureView::with_services_and_bounds(root, services, size(px(W), px(H)), shown)
    });
    (bounds, vcx)
}

/// Lets the drivers do what is waiting for them.
fn settle(runtime: &tokio::runtime::Runtime) {
    runtime.block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
}

struct Rig<'a> {
    runtime: tokio::runtime::Runtime,
    source: Arc<ReactiveRowSet>,
    view: Arc<ReactiveView>,
    bounds: BoundsRegistry,
    vcx: &'a mut VisualTestContext,
    count: usize,
}

impl Rig<'_> {
    /// Gives every row `column` and draws what the view then says. The drivers
    /// run on this thread only, as the gpui test scheduler refuses a wake from
    /// another one.
    fn give(&mut self, column: Column) {
        for n in 0..self.count {
            self.source.apply_change(
                Change::Updated {
                    id: id(n),
                    data: row(n, column),
                    origin: origin(),
                },
                1,
            );
        }
        let owes = matches!(column, Column::LeftOut);
        self.runtime.block_on(async {
            let start = Instant::now();
            while self.view.notice.lock_ref().is_some() != owes {
                assert!(
                    start.elapsed() < GUARD,
                    "{column:?}: the notice stays wrong"
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        // The lines follow in a driver of their own.
        settle(&self.runtime);
        self.draw();
    }

    fn draw(&mut self) {
        self.vcx.run_until_parked();
        self.bounds.flush();
    }
}

fn open<'a>(cx: &'a mut TestAppContext, dsl: &str, count: usize) -> Rig<'a> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime of the drivers");
    // The services take the runtime that is entered, not one with its own
    // thread.
    let entered = runtime.enter();
    let source = Arc::new(ReactiveRowSet::new());
    source.set_generation(1);
    for n in 0..count {
        source.apply_change(
            Change::Created {
                data: row(n, Column::Rising),
                origin: origin(),
            },
            1,
        );
    }

    let registry = Arc::new(BlockTreeRegistry::new());
    let services: Arc<dyn BuilderServices> =
        support::TestServices::with_registry_quiescent(registry.clone());
    drop(entered);
    let expr = holon_api::render_dsl::parse_render_dsl(dsl).expect("the view parses");
    let tree = services.interpret(
        &expr,
        &RenderContext {
            data_source: Some(source.clone()),
            ..Default::default()
        },
    );
    let view = tree.collection.clone().unwrap_or_else(|| {
        panic!("{dsl} is a live view, got {:?}", tree.prop_str("message"));
    });
    view.start(services.clone(), runtime.handle());
    // The window opens on a view that has its rows.
    settle(&runtime);
    assert!(!view.items.lock_ref().is_empty(), "{dsl}: has no lines");
    // The block shell is the one that has to follow the notice.
    let props = tree.props.get_cloned();
    let widget = tree.widget_name().expect("a view is a widget");
    let shown = view.clone();
    registry.register(
        "block:page",
        vec![(
            "default".to_string(),
            Arc::new(move || ReactiveViewModel {
                collection: Some(shown.clone()),
                ..ReactiveViewModel::from_widget(&widget, props.clone())
            }),
        )],
        0,
    );

    let root = Arc::new(ReactiveViewModel::live_block(EntityUri::block("page")));
    let (bounds, vcx) = window(cx, root, services);
    Rig {
        runtime,
        source,
        view,
        bounds,
        vcx,
        count,
    }
}

fn check(cx: &mut TestAppContext, dsl: &str, count: usize, scrolls: bool) {
    let mut rig = open(cx, dsl, count);
    let ids = |lines: &[(String, f32, f32)]| lines.iter().map(|l| l.0.clone()).collect::<Vec<_>>();
    let first_ids = |n: usize| (0..n).map(id).collect::<Vec<_>>();

    rig.give(Column::Rising);
    let with_column = lines(&rig.bounds);
    assert!(with_column.len() >= 5, "{dsl}: draws {with_column:?}");
    assert_eq!(notice(&rig.bounds), None, "{dsl}: no notice is owed");

    rig.give(Column::LeftOut);
    let (message, y, height) =
        notice(&rig.bounds).unwrap_or_else(|| panic!("{dsl}: the window draws no notice"));
    assert!(message.contains("sort_key"), "{dsl}: {message}");
    let below = lines(&rig.bounds);
    assert_eq!(ids(&below), first_ids(below.len()), "{dsl}: by id");
    assert!(
        y + height <= below[0].2,
        "{dsl}: the notice ({y} + {height}) stands above the lines {below:?}"
    );
    let shift = below[0].2 - with_column[0].2;

    if scrolls {
        simulate_wheel_at(rig.vcx, point(px(W / 4.0), px(H / 2.0)), px(-200.0));
        rig.draw();
        let place =
            |lines: &[(String, f32, f32)], id: &str| lines.iter().find(|l| l.0 == id).map(|l| l.2);
        let scrolled = lines(&rig.bounds);
        let marked = scrolled[scrolled.len() / 2].0.clone();
        let at = place(&scrolled, &marked).unwrap();
        assert!(
            place(&below, &marked).is_none_or(|before| before > at + 100.0),
            "{dsl}: precondition: the wheel scrolls the lines"
        );
        rig.give(Column::Rising);
        let gone = place(&lines(&rig.bounds), &marked);
        assert!(
            gone.is_some_and(|y| (y + shift - at).abs() < 1.5),
            "{dsl}: the notice goes: {marked} was at {at}, is at {gone:?}, the notice took {shift}"
        );
        rig.give(Column::LeftOut);
        let back = place(&lines(&rig.bounds), &marked);
        assert!(
            back.is_some_and(|y| (y - at).abs() < 1.5),
            "{dsl}: the notice comes back: {marked} was at {at}, is at {back:?}"
        );
        simulate_wheel_at(rig.vcx, point(px(W / 4.0), px(H / 2.0)), px(4000.0));
        rig.draw();
    }

    rig.give(Column::Falling);
    assert_eq!(notice(&rig.bounds), None, "{dsl}: the column is there");
    // An open board keeps its cards while lane titles and counts stay the same:
    // https://github.com/holon-space/holon-work/issues/2136
    if dsl.starts_with("board") {
        return;
    }
    let falling = ids(&lines(&rig.bounds));
    let want: Vec<String> = (0..count).rev().map(id).take(falling.len()).collect();
    assert!(!falling.is_empty(), "{dsl}: draws its lines");
    assert_eq!(falling, want, "{dsl}: in the order of the column");

    rig.give(Column::LeftOut);
    let by_id = ids(&lines(&rig.bounds));
    assert!(!by_id.is_empty(), "{dsl}: draws its lines");
    assert_eq!(by_id, first_ids(by_id.len()), "{dsl}: back by id");
}

/// Draws `dsl` over a snapshot of rows, which has no view to hold the notice.
fn snapshot(cx: &mut TestAppContext, dsl: &str, count: usize, column: Column) -> BoundsRegistry {
    let services: Arc<dyn BuilderServices> =
        support::TestServices::with_registry_quiescent(Arc::new(BlockTreeRegistry::new()));
    let expr = holon_api::render_dsl::parse_render_dsl(dsl).expect("the view parses");
    let rows: Vec<_> = (0..count)
        .map(|n| Arc::new(row(n, column).into_inner()))
        .collect();
    let tree = services.interpret(&expr, &RenderContext::default().with_data_rows(rows));
    let (bounds, vcx) = window(cx, Arc::new(tree), services);
    vcx.run_until_parked();
    bounds.flush();
    bounds
}

fn check_snapshot(cx: &mut TestAppContext, dsl: &str, count: usize) {
    let bounds = snapshot(cx, dsl, count, Column::Rising);
    let with_column = lines(&bounds);
    assert!(with_column.len() >= 5, "{dsl}: draws {with_column:?}");
    assert_eq!(notice(&bounds), None, "{dsl}: no notice is owed");

    let bounds = snapshot(cx, dsl, count, Column::LeftOut);
    let (message, y, height) =
        notice(&bounds).unwrap_or_else(|| panic!("{dsl}: the window draws no notice"));
    assert!(message.contains("sort_key"), "{dsl}: {message}");
    let below = lines(&bounds);
    assert!(!below.is_empty(), "{dsl}: draws its lines");
    assert!(
        y + height <= below[0].2,
        "{dsl}: the notice ({y} + {height}) stands above the lines {below:?}"
    );
    assert_eq!(
        (&below[0].0, below[0].1),
        (&with_column[0].0, with_column[0].1),
        "{dsl}: the notice takes no lane and no column of the lines"
    );
}

#[gpui::test]
fn the_notice_stands_above_a_snapshot_in_every_layout(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    holon_frontend::shadow_builders::register_render_dsl_widget_names();
    let mut red = Vec::new();
    for (dsl, count, _) in VIEWS {
        let case = AssertUnwindSafe(|| check_snapshot(cx, dsl, count));
        if std::panic::catch_unwind(case).is_err() {
            red.push(dsl);
        }
    }
    assert!(red.is_empty(), "red views, each reported above: {red:#?}");
}

#[gpui::test]
fn the_notice_stands_above_the_lines_in_every_layout(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    holon_frontend::shadow_builders::register_render_dsl_widget_names();
    let mut red = Vec::new();
    for (dsl, count, scrolls) in VIEWS {
        let case = AssertUnwindSafe(|| check(cx, dsl, count, scrolls));
        if std::panic::catch_unwind(case).is_err() {
            red.push(dsl);
        }
    }
    assert!(red.is_empty(), "red views, each reported above: {red:#?}");
}
