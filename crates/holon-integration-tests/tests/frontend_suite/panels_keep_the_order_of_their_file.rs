//! The panels of a layout that a person wrote into a file stand on the screen
//! in the order of that file: at the first start, after a panel moved in the
//! file, after a new one came between two others, and after a start over a
//! store whose rows still hold the `sequence` numbers of an older order.
//!
//! Each step opens the root view again. For the own `index.org` a root view
//! that stays open must follow the file too, while Holon runs. An own
//! perspective is judged only when it opens: the watch of the root view covers
//! the children of `root-layout`, not those of the perspective.
//!
//! @pbt kind harness
//! @pbt covers panels-keep-the-order-of-their-file — the root slot lays the
//! panels of a layout file out in the order of the file

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon_api::RenderExpr;
use holon_api::Value;
use holon_api::WatchHandle;
use holon_filesystem::FileSystem;
use holon_integration_tests::TestEnvironment;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

const ARRIVES: Duration = Duration::from_secs(30);
const DRAWN: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug)]
enum Layout {
    /// The own `index.org`, which takes the place of the bundled layout.
    Index,
    /// An own perspective, chosen as the active one.
    Perspective,
}

impl Layout {
    fn file(self) -> &'static str {
        match self {
            Layout::Index => "index.org",
            Layout::Perspective => "perspectives.org",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Layout::Index => "root-layout",
            Layout::Perspective => "own-perspective",
        }
    }
}

type Panels = Vec<&'static str>;

/// The order of the panels in the file, step by step.
#[derive(Clone, Debug)]
struct Orders {
    first: Panels,
    moved: Panels,
    /// `moved` with one new panel between two others.
    inserted: Panels,
    /// Written while Holon is closed, with one more new panel.
    reopened: Panels,
}

fn orders() -> impl Strategy<Value = Orders> {
    let start = vec!["panel-ant", "panel-cat", "panel-dog"];
    let shuffled = Just(start.clone()).prop_shuffle();
    let all = ["panel-bee", "panel-elk"].into_iter().chain(start.clone());
    (
        shuffled.clone(),
        shuffled,
        1..start.len(),
        Just(all.collect::<Panels>()).prop_shuffle(),
    )
        .prop_filter("the panel moves", |(first, moved, ..)| first != moved)
        .prop_map(|(first, moved, at, reopened)| {
            let mut inserted = moved.clone();
            inserted.insert(at, "panel-bee");
            Orders {
                first,
                moved,
                inserted,
                reopened,
            }
        })
}

/// No order is the one of the ids, nor the one in which the panels came.
fn fixed_case() -> Orders {
    Orders {
        first: vec!["panel-dog", "panel-ant", "panel-cat"],
        moved: vec!["panel-cat", "panel-dog", "panel-ant"],
        inserted: vec!["panel-cat", "panel-bee", "panel-dog", "panel-ant"],
        reopened: vec![
            "panel-ant",
            "panel-elk",
            "panel-dog",
            "panel-cat",
            "panel-bee",
        ],
    }
}

fn section(panel: &str) -> String {
    format!(
        "** {panel}\n:PROPERTIES:\n:ID: {panel}\n:END:\n#+BEGIN_SRC holon_sql :id \
         {panel}::src::0\nSELECT * FROM block WHERE id = 'block:journals'\n#+END_SRC\n"
    )
}

/// `text`, with its panels in `order`; a panel that is not there yet is new.
fn reordered(text: &str, order: &Panels) -> String {
    let mut parts = text.split("\n** ");
    let head = parts.next().expect("the text before the first panel");
    let old: Vec<&str> = parts.collect();
    let mut new = head.trim_end().to_string();
    for panel in order {
        new.push('\n');
        match old.iter().find(|part| part.starts_with(panel)) {
            Some(part) => new.push_str(&format!("** {}", part.trim_end())),
            None => new.push_str(section(panel).trim_end()),
        }
    }
    new.push('\n');
    new
}

async fn write_order(app: &TestEnvironment, layout: Layout, order: &Panels) {
    let path = app.org_root().join(layout.file());
    let text = app
        .org_fs
        .read_to_string(&path)
        .await
        .expect("read the layout file");
    app.write_org_file(layout.file(), &reordered(&text, order))
        .await
        .expect("write the layout file");
}

async fn set_field(app: &TestEnvironment, id: &str, field: &str, value: Value) {
    let params = HashMap::from([
        ("id".to_string(), Value::String(format!("block:{id}"))),
        ("field".to_string(), Value::String(field.to_string())),
        ("value".to_string(), value),
    ]);
    app.execute_operation("block", "set_field", params)
        .await
        .unwrap_or_else(|e| panic!("set {field} of {id}: {e:#}"));
}

/// The panels in the order of the outline.
async fn stored(app: &TestEnvironment, layout: Layout) -> Vec<String> {
    let sql = format!(
        "SELECT id FROM block WHERE parent_id = 'block:{}' AND id LIKE 'block:panel-%' ORDER BY \
         sort_key",
        layout.id()
    );
    let rows = app.query_sql(&sql).await.expect("read the panels");
    rows.iter()
        .map(|row| {
            let id = row["id"].as_string().expect("an id");
            id.strip_prefix("block:").expect("a block id").to_string()
        })
        .collect()
}

/// The panels in the order in which `view` lays them out.
fn laid_out(view: &RenderExpr, known: &Panels) -> Vec<String> {
    let view = format!("{view:?}");
    let mut found: Vec<(usize, String)> = known
        .iter()
        .filter_map(|panel| Some((view.find(panel)?, panel.to_string())))
        .collect();
    found.sort();
    found.into_iter().map(|(_, panel)| panel).collect()
}

/// Compares a root view that was open before the file changed.
async fn compare_open_view(
    view: &mut WatchHandle,
    step: &str,
    order: &Panels,
    wrong: &mut Vec<String>,
) {
    let end = Instant::now() + DRAWN;
    let mut last = Vec::new();
    while let Ok(next) = TestEnvironment::wait_for_next_structure(
        view,
        end.saturating_duration_since(Instant::now()),
    )
    .await
    {
        last = laid_out(&next, order);
        if last == *order {
            return;
        }
    }
    wrong.push(format!("{step}, open view: file {order:?}, view {last:?}"));
}

/// Waits until the outline has the order of the file, then compares the view.
async fn compare(
    app: &TestEnvironment,
    layout: Layout,
    step: &str,
    order: &Panels,
    wrong: &mut Vec<String>,
) {
    let start = Instant::now();
    loop {
        app.settle().await;
        let stored = stored(app, layout).await;
        if stored == *order {
            break;
        }
        assert!(
            start.elapsed() < ARRIVES,
            "{step}: the file did not arrive: file {order:?}, outline {stored:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let start = Instant::now();
    loop {
        let view = app.initial_widget().await.expect("the root view");
        let drawn = laid_out(&view, order);
        if drawn == *order {
            return;
        }
        if start.elapsed() > DRAWN {
            wrong.push(format!("{step}: file {order:?}, view {drawn:?}"));
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Gives each panel the number that an older Holon kept in its row.
async fn keep_old_numbers(app: &TestEnvironment, order: &Panels) {
    for (number, panel) in order.iter().enumerate() {
        set_field(app, panel, "sequence", Value::Integer(number as i64)).await;
    }
    app.settle().await;
    for (number, panel) in order.iter().enumerate() {
        let sql = format!(
            "SELECT json_extract(properties, '$.sequence') AS number FROM block_raw WHERE id = \
             'block:{panel}'"
        );
        let rows = app.query_sql(&sql).await.expect("read the number");
        assert_eq!(
            rows[0]["number"].as_i64(),
            Some(number as i64),
            "the old number of {panel} is not in the store"
        );
    }
}

async fn steps(
    rt: &Arc<tokio::runtime::Runtime>,
    layout: Layout,
    loro: bool,
    orders: &Orders,
) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut app = TestEnvironment::new(rt.clone()).expect("environment");
    app.set_enable_loro(loro);
    let head = format!("* Own layout\n:PROPERTIES:\n:ID: {}\n:END:\n", layout.id());
    app.write_org_file(layout.file(), &reordered(&head, &orders.first))
        .await
        .expect("write the layout file");
    app.start_app(true).await.expect("first start");
    if matches!(layout, Layout::Perspective) {
        let own = Value::String(format!("block:{}", layout.id()));
        set_field(&app, "root-layout", "active_perspective", own).await;
    }
    compare(&app, layout, "first start", &orders.first, &mut wrong).await;

    let mut open = match layout {
        Layout::Index => {
            let root = holon_api::root_layout_block_uri();
            let (_, view) = app
                .watch_ui_first_structure(&root)
                .await
                .expect("open the root view");
            Some(view)
        }
        Layout::Perspective => None,
    };
    for (step, order) in [
        ("panel moved", &orders.moved),
        ("panel inserted", &orders.inserted),
    ] {
        write_order(&app, layout, order).await;
        compare(&app, layout, step, order, &mut wrong).await;
        if let Some(view) = &mut open {
            compare_open_view(view, step, order, &mut wrong).await;
        }
    }
    drop(open);

    keep_old_numbers(&app, &orders.inserted).await;
    app.stop_app().await.expect("stop");
    write_order(&app, layout, &orders.reopened).await;
    app.start_app(true).await.expect("second start");
    compare(&app, layout, "old numbers", &orders.reopened, &mut wrong).await;
    app.stop_app().await.expect("last stop");
    wrong
}

/// Each case starts Holon twice, so few are drawn; a repeated run draws others.
fn check(layout: Layout, loro: bool) {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
    let judge = |orders: Orders| {
        let wrong = rt.block_on(steps(&rt, layout, loro, &orders));
        prop_assert!(
            wrong.is_empty(),
            "{layout:?}, loro {loro}, {orders:?}:\n{}",
            wrong.join("\n")
        );
        Ok(())
    };
    let fixed = judge(fixed_case());
    let drawn = TestRunner::new(ProptestConfig {
        cases: 1,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&orders(), judge);
    assert!(
        fixed.is_ok() && drawn.is_ok(),
        "fixed: {fixed:?}\ndrawn: {drawn:?}"
    );
}

#[test]
fn panels_keep_the_order_of_their_index_file_sql() {
    check(Layout::Index, false);
}

#[test]
fn panels_keep_the_order_of_their_index_file_loro() {
    check(Layout::Index, true);
}

#[test]
fn panels_keep_the_order_of_their_perspective_file_sql() {
    check(Layout::Perspective, false);
}

#[test]
fn panels_keep_the_order_of_their_perspective_file_loro() {
    check(Layout::Perspective, true);
}
