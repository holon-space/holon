//! A letter reaches the row that holds the caret, also when that row lies out
//! of sight: the page was scrolled away from it, or Down or Enter took the
//! caret past the edge. The rows are the result of a query inside a page.
//!
//! Run: `cargo nextest run -p holon-gpui --test main
//! typed_row_out_of_sight_windowed:: --features holon-gpui/pbt`

use std::cell::RefCell;
use std::time::Duration;

use gpui::InputEvent;
use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::PAGE_TAG;
use holon_api::QueryLanguage;
use holon_api::SourceLanguage;
use holon_api::Value;
use proptest::prelude::*;

use crate::pbt_harness::window::Counts;
use crate::pbt_harness::window::Win;
use crate::pbt_harness::window::boot;
use crate::pbt_harness::window::run_part;

const WIDTH: f32 = 1200.0;
const HEIGHT: f32 = 420.0;
const ROWS: usize = 30;
const CASES: u32 = 3;

/// How the row with the caret comes to lie out of sight.
#[derive(Clone, Debug)]
enum Way {
    Wheel { by: u16 },
    Down { times: u8 },
    Enter { times: u8 },
}

#[derive(Clone, Debug)]
struct Case {
    /// Which of the rows in sight takes the caret first.
    row: usize,
    way: Way,
}

fn cases() -> impl Strategy<Value = Case> {
    let way = prop_oneof![
        (400..800u16).prop_map(|by| Way::Wheel { by }),
        (8..15u8).prop_map(|times| Way::Down { times }),
        (8..13u8).prop_map(|times| Way::Enter { times }),
    ];
    (0..8usize, way).prop_map(|(row, way)| Case { row, way })
}

fn uri(id: &str) -> Value {
    Value::String(EntityUri::block(id).to_string())
}

fn exec<const N: usize>(win: &Win, entity: &str, op: &str, params: [(&str, Value); N]) {
    let params: holon_api::StorageEntity = params.into_iter().map(|(k, v)| (k.into(), v)).collect();
    win.runtime
        .block_on(win.env.test_ctx().execute_op(entity, op, params))
        .unwrap_or_else(|e| panic!("{entity}.{op}: {e:#}"));
}

fn page(win: &Win, id: &str) {
    exec(
        win,
        "block",
        "create",
        [
            ("id", uri(id)),
            (
                "parent_id",
                Value::String(EntityUri::no_parent().to_string()),
            ),
            ("content", Value::String(id.to_string())),
            ("content_type", ContentType::Text.into()),
            ("tags", Value::Array(vec![Value::String(PAGE_TAG.into())])),
        ],
    );
}

fn pump(win: &Win) {
    win.runtime.block_on(win.env.settle());
    win.app.borrow().run_until_parked();
}

fn key(win: &Win, name: &str) {
    let key = gpui::Keystroke::parse(name).expect("a key name");
    let window = win.window;
    win.app.borrow_mut().update(|cx| {
        window
            .update(cx, |_, window, cx| window.dispatch_keystroke(key, cx))
            .expect("the window is alive")
    });
    pump(win);
    // The caret moves only when the operation of the key has run.
    win.settle();
}

fn wheel(win: &Win, by: f32) {
    let window = win.window;
    let position = gpui::point(gpui::px(WIDTH * 0.6), gpui::px(HEIGHT * 0.6));
    for event in [
        gpui::MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers: Default::default(),
        }
        .to_platform_input(),
        gpui::ScrollWheelEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(by))),
            ..Default::default()
        }
        .to_platform_input(),
    ] {
        win.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| window.dispatch_event(event, cx))
                .expect("the window is alive")
        });
        pump(win);
    }
    win.settle();
}

/// The stored text of `uri`, read after the editor had time to save.
fn stored(win: &Win, uri: &EntityUri) -> String {
    win.app.borrow().advance_clock(Duration::from_secs(3));
    pump(win);
    win.settle();
    let rows = win
        .runtime
        .block_on(
            win.env
                .query_sql(&format!("SELECT content FROM block_raw WHERE id = '{uri}'")),
        )
        .expect("the row is read");
    rows[0]
        .get("content")
        .and_then(|v| v.as_string())
        .expect("a row has a text")
        .to_string()
}

fn in_sight(win: &Win, uri: &EntityUri) -> bool {
    win.elements()
        .iter()
        .filter(|e| e.entity_id.as_ref() == Some(uri))
        .any(|e| (0.0..HEIGHT).contains(&win.layout(e).y))
}

/// The rows that a person can click now, from the top.
fn rows_in_sight(win: &Win) -> Vec<String> {
    let elements = win.rows_painted(&["typed-0"], None, WIDTH);
    let first = win.text_rect(&elements, "typed-0", WIDTH);
    let mut rows: Vec<_> = elements
        .iter()
        .filter(|e| e.widget_type == "rendered_text")
        .filter_map(|e| Some((win.layout(e), e.entity_id.as_ref()?)))
        .filter(|(at, _)| at.x == first.x && (first.y..HEIGHT - at.height).contains(&at.y))
        .collect();
    rows.sort_by(|(a, _), (b, _)| a.y.total_cmp(&b.y));
    rows.into_iter()
        .map(|(_, id)| id.id().to_string())
        .collect()
}

fn check(win: &Win, counts: &Counts, case: &Case) -> Result<(), TestCaseError> {
    win.blur();
    wheel(win, 20_000.0);
    let rows = rows_in_sight(win);
    let row = rows[case.row % rows.len()].clone();
    let empty = stored(win, &EntityUri::block(&row)).is_empty();
    win.edit(&row, WIDTH);
    // Enter at the start of a line puts the new line above it, and the caret
    // stays with its row: in an empty row each Enter does that.
    let (way, stays) = match case.way {
        Way::Wheel { by } => {
            wheel(win, -f32::from(by));
            ("wheel", true)
        }
        Way::Down { times } => {
            for _ in 0..times {
                key(win, "down");
            }
            ("down", false)
        }
        Way::Enter { times } => {
            for _ in 0..times {
                key(win, "end");
                key(win, "enter");
            }
            if empty {
                ("enter in an empty row", true)
            } else {
                ("enter", false)
            }
        }
    };
    let at = win.focused().expect("the caret is in a row");
    prop_assert_eq!(at == EntityUri::block(&row), stays, "caret at {}", at);
    let before = stored(win, &at);
    if !in_sight(win, &at) {
        counts.hit(way);
    }
    key(win, "z");
    let after = stored(win, &at);
    prop_assert_eq!(
        after.matches('z').count(),
        before.matches('z').count() + 1,
        "{} holds {:?} before the letter and {:?} after it",
        at,
        before,
        after
    );
    Ok(())
}

#[test]
fn a_letter_reaches_a_row_out_of_sight() {
    let mut booted = boot("Holon-Typed-Row", true);
    {
        let win = Win {
            app: RefCell::new(&mut booted.app),
            window: booted.window,
            bounds: &booted.bounds,
            runtime: &booted.runtime,
            env: &booted.env,
        };
        page(&win, "typed-data");
        page(&win, "typed-page");
        for i in 0..ROWS {
            win.runtime
                .block_on(win.env.create_block(
                    &format!("typed-{i}"),
                    "typed-data",
                    &format!("row {i}"),
                ))
                .expect("a row is stored");
        }
        win.runtime
            .block_on(win.env.create_block("typed-head", "typed-page", "All rows"))
            .expect("the head is stored");
        for (id, language, text) in [
            (
                "typed-head::src::0",
                SourceLanguage::Query(QueryLanguage::HolonSql),
                "SELECT * FROM block WHERE parent_id = 'block:typed-data'",
            ),
            (
                "typed-head::render::0",
                SourceLanguage::Render,
                r#"tree(#{parent_id: col("parent_id"), sortkey: col("sort_key"), item_template: render_entity()})"#,
            ),
        ] {
            win.runtime
                .block_on(
                    win.env
                        .create_source_block(id, "typed-head", language, text),
                )
                .expect("the query is stored");
        }
        win.resize(WIDTH, HEIGHT);
        exec(
            &win,
            "navigation",
            "focus",
            [
                ("region", Value::from(holon_api::Region::Main)),
                ("block_id", uri("typed-page")),
            ],
        );
        win.settle();
        win.rows_painted(&["typed-0"], None, WIDTH);

        let counts = Counts::new(&["wheel", "down", "enter", "enter in an empty row"]);
        // The Enter case on row 3 leaves empty rows below it for the last one.
        let fixed = [
            (3, Way::Wheel { by: 600 }),
            (3, Way::Down { times: 12 }),
            (3, Way::Enter { times: 10 }),
            (4, Way::Enter { times: 10 }),
        ];
        run_part(
            "a letter reaches a row out of sight",
            fixed.map(|(row, way)| Case { row, way }).into(),
            cases(),
            CASES,
            &counts,
            |case| check(&win, &counts, case),
        );
    }
    booted.shutdown();
}
