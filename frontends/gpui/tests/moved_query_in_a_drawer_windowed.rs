//! A drawer shows a query that looks within a block, and the test holds a
//! second view of the same query. The block moves to another place, and then
//! the one of the two views that was not there yet asks. Only then does the
//! drawer show the rows of the new place, also a row made after the move, and
//! no line outside the block. Without a second view, a person sees no row of
//! the block after the move until the query is asked again; the test
//! prints that state and does not judge it.
//!
//! A query whose first answer is an error shows the error in the drawer, with
//! no "Loading…" beside it. Both drawers.
//!
//! The queries name no `context:`, which the render interpreter drops: an
//! outer `live_query` over the one row of the block gives the inner query that
//! row as its context, as a row of a page does.
//!
//! No wait forces a frame: a refresh draws every view, so it would hide a
//! drawer that missed its change. Each wait follows the UI watermark.
//!
//! Run: `cargo nextest run -p holon-gpui --test main
//! moved_query_in_a_drawer_windowed:: --features holon-gpui/pbt`

use std::cell::Cell;
use std::cell::RefCell;

use gpui::InputEvent;
use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::PAGE_TAG;
use holon_api::QueryLanguage;
use holon_api::Value;
use holon_api::render_dsl::parse_render_dsl;
use holon_frontend::LiveBlock;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::geometry::Rect;
use holon_frontend::reactive::WatchContext;
use proptest::prelude::*;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::wait_until;
use crate::pbt_harness::window::Booted;
use crate::pbt_harness::window::Counts;
use crate::pbt_harness::window::Win;
use crate::pbt_harness::window::boot;
use crate::pbt_harness::window::run_part;
use crate::pbt_harness::window::set_block_field;
use crate::pbt_harness::windowed_wide::resize_window;

const SEED_ORG: &str = include_str!("../../../assets/default/index.org");
const WIDTH: f32 = 1600.0;
const HEIGHT: f32 = 800.0;
const CASES: u32 = 6;
/// Lines above the query when a case scrolls: more than the drawer's height.
const FILLERS: usize = 40;
const PLACE_A: &str = "place-a";
const PLACE_B: &str = "place-b";
const FILL: &str = "fill";
/// Lines below the query when a case scrolls: rows added later stay in sight.
const TAIL: &str = "tail";
const TAILS: usize = 8;
const BELOW: &str = "from descendants";
const ROW_TEMPLATE: &str = "list(#{item_template: text(col(\"content\"))})";

const MOVED: [&str; 9] = [
    "in_sight",
    "scrolled",
    "drawer_first",
    "view_first",
    "to_other_page",
    "deeper",
    "under_other_line",
    "nested_row",
    "watches_within",
];
const FAILED: [&str; 3] = ["failed", "refused", "watches_within"];

#[derive(Clone, Copy, Debug)]
enum Side {
    Left,
    Right,
}

impl Side {
    fn drawer(self) -> &'static str {
        match self {
            Side::Left => "block:default-left-sidebar",
            Side::Right => "block:default-right-sidebar",
        }
    }

    fn source(self) -> &'static str {
        match self {
            Side::Left => "left_sidebar::render::0",
            Side::Right => "default-right-sidebar::render::0",
        }
    }

    /// The drawer's seeded render line with `extra` after its own parts.
    fn render(self, extra: &[String]) -> String {
        let start = format!("#+BEGIN_SRC render :id {}", self.source());
        let seeded = SEED_ORG
            .lines()
            .skip_while(|line| !line.contains(&start))
            .nth(1)
            .unwrap_or_else(|| panic!("the seed has `{start}` with one render line"));
        if extra.is_empty() {
            return seeded.to_string();
        }
        let extra = extra.join(", ");
        match self {
            Side::Left => {
                let body = seeded
                    .strip_suffix(')')
                    .expect("the left drawer's render is a column");
                format!("{body}, {extra})")
            }
            Side::Right => format!("column({seeded}, {extra})"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Target {
    /// The top of another page.
    OtherPage,
    /// Below a sibling on the same page.
    Deeper,
    /// Below a line of another page.
    UnderOtherLine,
}

#[derive(Clone, Debug)]
struct Case {
    /// One row each below the block; `true` puts it below the row before.
    rows: Vec<bool>,
    target: Target,
    /// The drawer shows the query before the block moves and the test's view
    /// asks after the move; else the test's view watches first and the
    /// drawer's view asks after the move.
    drawer_first: bool,
    /// Lines above the query, so that it is out of sight until a scroll.
    scroll: bool,
}

fn cases() -> impl Strategy<Value = Case> {
    (
        prop::collection::vec(any::<bool>(), 1..=3),
        prop_oneof![
            Just(Target::OtherPage),
            Just(Target::Deeper),
            Just(Target::UnderOtherLine)
        ],
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(rows, target, drawer_first, scroll)| Case {
            rows,
            target,
            drawer_first,
            scroll,
        })
}

fn fixed_moves() -> Vec<Case> {
    vec![
        Case {
            rows: vec![false],
            target: Target::OtherPage,
            drawer_first: true,
            scroll: false,
        },
        Case {
            rows: vec![false, true],
            target: Target::Deeper,
            drawer_first: false,
            scroll: true,
        },
        Case {
            rows: vec![false, false, true],
            target: Target::UnderOtherLine,
            drawer_first: true,
            scroll: true,
        },
        Case {
            rows: vec![false],
            target: Target::OtherPage,
            drawer_first: false,
            scroll: false,
        },
    ]
}

#[derive(Clone, Copy, Debug)]
enum FirstAnswer {
    /// A table that is not there: the watcher tries again.
    Failed,
    /// The engine refuses the query: no try follows.
    Refused,
}

impl FirstAnswer {
    fn sql(self) -> &'static str {
        match self {
            FirstAnswer::Failed => "SELECT id FROM no_such_table",
            FirstAnswer::Refused => "SELECT id FROM clock",
        }
    }

    fn shown(self) -> &'static str {
        match self {
            FirstAnswer::Failed => "no_such_table",
            FirstAnswer::Refused => "names no grain",
        }
    }
}

/// The key the engine's registry holds a query's rows under.
fn key_for(query: &str, lang: QueryLanguage, within: &str) -> EntityUri {
    use std::hash::Hash;
    use std::hash::Hasher;
    let ctx = Some(WatchContext::Within(EntityUri::block(within)));
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    query.hash(&mut hasher);
    format!("{lang:?}").hash(&mut hasher);
    ctx.hash(&mut hasher);
    EntityUri::from_raw(&format!("query:{}", hasher.finish()))
}

/// A `live_query` over the one row of `block`, whose rows draw `inner`.
fn within(block: &str, inner: &str) -> String {
    format!(
        "live_query(#{{sql: \"SELECT id FROM block WHERE id = '{}'\", item_template: \
         list(#{{item_template: {inner}}})}})",
        EntityUri::block(block)
    )
}

fn rows_below(block: &str) -> String {
    within(
        block,
        &format!("live_query(#{{prql: \"{BELOW}\", item_template: {ROW_TEMPLATE}}})"),
    )
}

fn fillers(page: &str) -> String {
    format!(
        "live_query(#{{sql: \"SELECT id, content FROM block WHERE parent_id = '{}' ORDER BY \
         content\", item_template: {ROW_TEMPLATE}}})",
        EntityUri::block(page)
    )
}

struct Drawer<'a> {
    win: Win<'a>,
    side: Side,
    counts: &'a Counts,
    made: Cell<usize>,
    /// Lines of earlier cases and of other places: never drawn.
    others: RefCell<Vec<String>>,
}

impl Drawer<'_> {
    fn execute<const N: usize>(&self, op: &str, params: [(&str, Value); N]) {
        let params: holon_api::StorageEntity =
            params.into_iter().map(|(k, v)| (k.into(), v)).collect();
        let context = format!("block.{op} {params:?}");
        self.win
            .runtime
            .block_on(self.win.env.test_ctx().execute_op("block", op, params))
            .unwrap_or_else(|e| panic!("{context}: {e:#}"));
    }

    fn uri(id: &str) -> Value {
        Value::String(EntityUri::block(id).to_string())
    }

    fn create(&self, id: &str, parent: Option<&str>, content: &str) {
        let (parent, tags) = match parent {
            Some(parent) => (Self::uri(parent), Value::Array(vec![])),
            None => (
                Value::String(EntityUri::no_parent().to_string()),
                Value::Array(vec![Value::String(PAGE_TAG.into())]),
            ),
        };
        self.execute(
            "create",
            [
                ("id", Self::uri(id)),
                ("parent_id", parent),
                ("content", Value::String(content.to_string())),
                ("content_type", ContentType::Text.into()),
                ("tags", tags),
            ],
        );
    }

    fn set_render(&self, extra: &[String]) {
        set_block_field(
            self.win.runtime,
            self.win.env,
            self.side.source(),
            "content",
            &self.side.render(extra),
        );
    }

    /// Lets every change reach the window, and forces no frame.
    fn pump(&self) {
        self.win.runtime.block_on(self.win.env.settle());
        self.win.app.borrow().run_until_parked();
        self.win.bounds.flush();
    }

    /// Pumps until `ready` holds; each try waits for a change of the
    /// watermark or a window task.
    fn wait(&self, ready: impl Fn(&Self) -> bool) -> bool {
        let engine = self
            .win
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine");
        let app = self.win.app.borrow();
        wait_until(
            &**app,
            engine.ui_watermark(),
            &mut || self.pump(),
            &mut || ready(self),
            HANG_DEADLINE,
        )
    }

    fn band(&self) -> Rect {
        self.win.bounds.flush();
        self.win
            .bounds
            .all_elements()
            .into_iter()
            .map(|(_, info)| info)
            .find(|info| {
                info.entity_id.as_deref() == Some(self.side.drawer())
                    && &*info.widget_type == "live_block"
            })
            .unwrap_or_else(|| panic!("{} is painted", self.side.drawer()))
            .clip
            .layout
    }

    /// The painted elements inside the drawer.
    fn inside(&self) -> Vec<holon_frontend::geometry::ElementInfo> {
        let band = self.band();
        self.win
            .bounds
            .all_elements()
            .into_iter()
            .map(|(_, info)| info)
            .filter(|info| {
                info.has_visible_area() && info.x >= band.x && info.x < band.x + band.width
            })
            .collect()
    }

    fn drawn(&self, id: &str) -> bool {
        let uri = EntityUri::block(id).to_string();
        self.inside().iter().any(|info| {
            &*info.widget_type == "text" && info.entity_id.as_deref() == Some(uri.as_str())
        })
    }

    fn picture(&self, rows: &[String]) -> String {
        let drawn: Vec<&String> = rows.iter().filter(|id| self.drawn(id)).collect();
        let others: Vec<String> = self
            .others
            .borrow()
            .iter()
            .filter(|id| self.drawn(id))
            .cloned()
            .collect();
        format!("drawn {drawn:?} of {rows:?}; other lines drawn {others:?}")
    }

    fn wheel(&self, by: f32) {
        let band = self.band();
        let window = self.win.window;
        let event = gpui::ScrollWheelEvent {
            position: gpui::point(
                gpui::px(band.x + band.width / 2.0),
                gpui::px(band.y + band.height / 2.0),
            ),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(by))),
            ..Default::default()
        }
        .to_platform_input();
        self.win.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| window.dispatch_event(event, cx))
                .expect("the window is alive for a wheel")
        });
        self.pump();
    }

    /// The drawer shows the query over `moves`; with `scroll`, between the
    /// fillers and the tail lines, out of sight until the wheel brings it in.
    fn show(&self, moves: &str, first: &str, scroll: bool) -> Result<(), TestCaseError> {
        let query = rows_below(moves);
        if !scroll {
            self.set_render(&[query]);
            self.counts.hit("in_sight");
            return Ok(());
        }
        self.set_render(&[fillers(FILL), query, fillers(TAIL)]);
        self.pump();
        self.wheel(20_000.0);
        let top = format!("{FILL}-00");
        prop_assert!(
            self.wait(|d| d.drawn(&top)),
            "{:?}: the fillers are not drawn",
            self.side
        );
        prop_assert!(
            !self.drawn(first),
            "{:?}: the query is in sight below {FILLERS} fillers",
            self.side
        );
        self.wheel(-20_000.0);
        prop_assert!(
            self.wait(|d| d.drawn(first)),
            "{:?}: the scroll to the end does not bring {first} into sight: {}",
            self.side,
            self.picture(&[first.to_string()])
        );
        self.counts.hit("scrolled");
        Ok(())
    }

    /// The test's own view of the query, outside the window.
    fn view(&self, moves: &str) -> LiveBlock {
        let engine = self
            .win
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine");
        let (key, live) = engine.watch_query_live(
            BELOW.into(),
            QueryLanguage::HolonPrql,
            parse_render_dsl(ROW_TEMPLATE).expect("the row template parses"),
            Some(WatchContext::Within(EntityUri::block(moves))),
            engine.clone(),
        );
        assert_eq!(
            key,
            key_for(BELOW, QueryLanguage::HolonPrql, moves),
            "the test's key of a query is the engine's"
        );
        live
    }

    fn watched(&self, query: &str, lang: QueryLanguage, moves: &str) -> Option<Vec<String>> {
        let engine = self.win.env.reactive_engine.get().expect("reactive engine");
        engine
            .registry_row_ids(&key_for(query, lang, moves))
            .map(|rows| rows.into_iter().map(|uri| uri.to_string()).collect())
    }

    fn check_move(&self, case: &Case) -> Result<(), TestCaseError> {
        let n = self.made.get();
        self.made.set(n + 1);
        let moves = format!("c{n}-moves");
        let sibling = format!("c{n}-sibling");
        let other = format!("c{n}-other");
        self.create(&moves, Some(PLACE_A), &moves);
        self.create(&sibling, Some(PLACE_A), &sibling);
        self.create(&other, Some(PLACE_B), &other);
        let mut rows: Vec<String> = Vec::new();
        for (i, nested) in case.rows.iter().enumerate() {
            let id = format!("c{n}-row-{i}");
            let parent = match rows.last() {
                Some(before) if *nested => {
                    self.counts.hit("nested_row");
                    before.clone()
                }
                _ => moves.clone(),
            };
            self.create(&id, Some(&parent), &id);
            rows.push(id);
        }
        self.others
            .borrow_mut()
            .extend([sibling.clone(), other.clone()]);
        let side = self.side;

        let view = if case.drawer_first {
            self.counts.hit("drawer_first");
            self.show(&moves, &rows[0], case.scroll)?;
            prop_assert!(
                self.wait(|d| rows.iter().all(|id| d.drawn(id))),
                "{side:?}: the drawer does not show the rows at the old place: {}",
                self.picture(&rows)
            );
            let watched = self.watched(BELOW, QueryLanguage::HolonPrql, &moves);
            prop_assert!(
                watched.as_ref().is_some_and(|got| rows
                    .iter()
                    .all(|id| got.contains(&EntityUri::block(id).to_string()))),
                "{side:?}: the drawer's view does not watch within {moves}: {watched:?}"
            );
            self.counts.hit("watches_within");
            None
        } else {
            self.counts.hit("view_first");
            self.set_render(&[]);
            let view = self.view(&moves);
            prop_assert!(
                self.wait(|d| d
                    .watched(BELOW, QueryLanguage::HolonPrql, &moves)
                    .is_some_and(|got| got.len() == rows.len())),
                "{side:?}: the test's view has not the rows of the old place"
            );
            Some(view)
        };

        let parent = match case.target {
            Target::OtherPage => {
                self.counts.hit("to_other_page");
                PLACE_B.to_string()
            }
            Target::Deeper => {
                self.counts.hit("deeper");
                sibling.clone()
            }
            Target::UnderOtherLine => {
                self.counts.hit("under_other_line");
                other.clone()
            }
        };
        self.execute(
            "move_block",
            [("id", Self::uri(&moves)), ("parent_id", Self::uri(&parent))],
        );

        let view = match view {
            None => {
                self.pump();
                eprintln!(
                    "[moved] {side:?} {:?}: before a view joins: {}",
                    case.target,
                    self.picture(&rows)
                );
                self.view(&moves)
            }
            Some(view) => {
                self.show(&moves, &rows[0], case.scroll)?;
                view
            }
        };
        let late = format!("c{n}-late");
        self.create(&late, Some(&moves), &late);
        rows.push(late);

        let all_drawn = self.wait(|d| rows.iter().all(|id| d.drawn(id)));
        prop_assert!(
            all_drawn,
            "{side:?}: once a second view asks after the move, the drawer does not show the rows of the new place: {}",
            self.picture(&rows)
        );
        let picture = self.picture(&rows);
        prop_assert!(
            self.others.borrow().iter().all(|id| !self.drawn(id)),
            "{side:?}: the drawer shows a line outside {moves}: {picture}"
        );
        let watched = self.watched(BELOW, QueryLanguage::HolonPrql, &moves);
        prop_assert!(
            watched.as_ref().is_some_and(|got| rows
                .iter()
                .all(|id| got.contains(&EntityUri::block(id).to_string()))),
            "{side:?}: the watcher within {moves} has not the rows of the new place: {watched:?}"
        );
        drop(view);
        self.others.borrow_mut().extend(rows);
        Ok(())
    }

    fn check_first_answer(&self, answer: &FirstAnswer) -> Result<(), TestCaseError> {
        let n = self.made.get();
        self.made.set(n + 1);
        let block = format!("c{n}-failing");
        self.create(&block, Some(PLACE_A), &block);
        let other = format!("c{n}-other");
        self.create(&other, Some(PLACE_B), &other);
        self.others.borrow_mut().push(other);
        let inner = format!(
            "live_query(#{{sql: \"{}\", item_template: {ROW_TEMPLATE}}})",
            answer.sql()
        );
        self.set_render(&[within(&block, &inner)]);
        let side = self.side;
        self.counts.hit(match answer {
            FirstAnswer::Failed => "failed",
            FirstAnswer::Refused => "refused",
        });
        prop_assert!(
            self.wait(|d| d
                .watched(answer.sql(), QueryLanguage::HolonSql, &block)
                .is_some()),
            "{side:?} {answer:?}: the drawer's view does not watch within {block}"
        );
        self.counts.hit("watches_within");
        let error = |d: &Self| {
            d.inside().iter().any(|info| {
                info.widget_type.starts_with("error")
                    && info
                        .displayed_text
                        .as_deref()
                        .is_some_and(|text| text.contains(answer.shown()))
            })
        };
        prop_assert!(
            self.wait(error),
            "{side:?} {answer:?}: the drawer does not show the error; it shows {:?}",
            self.inside()
                .iter()
                .map(|info| (&*info.widget_type, info.displayed_text.clone()))
                .collect::<Vec<_>>()
        );
        self.pump();
        let loading = self
            .inside()
            .iter()
            .filter(|info| &*info.widget_type == "loading")
            .count();
        prop_assert_eq!(
            loading,
            0,
            "{:?} {:?}: a Loading… stays beside the error",
            side,
            answer
        );
        let others = self.others.borrow();
        prop_assert!(
            others.iter().all(|id| !self.drawn(id)),
            "{side:?} {answer:?}: the drawer shows a line of another place"
        );
        Ok(())
    }
}

fn with_drawer(
    title: &'static str,
    side: Side,
    situations: &[&'static str],
    judge: impl FnOnce(&Drawer),
) {
    let Booted {
        mut app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    } = boot(title, true);
    let counts = Counts::new(situations);
    let drawer = Drawer {
        win: Win {
            app: RefCell::new(&mut app),
            window,
            bounds: &bounds,
            runtime: &runtime,
            env: &env,
        },
        side,
        counts: &counts,
        made: Cell::new(0),
        others: RefCell::default(),
    };
    resize_window(&mut drawer.win.app.borrow_mut(), window, WIDTH, HEIGHT);
    drawer.create(PLACE_A, None, "place a");
    drawer.create(PLACE_B, None, "place b");
    drawer.create(FILL, None, "fill");
    drawer.create(TAIL, None, "tail");
    for (page, lines) in [(FILL, FILLERS), (TAIL, TAILS)] {
        for i in 0..lines {
            let id = format!("{page}-{i:02}");
            drawer.create(&id, Some(page), &id);
        }
    }
    drawer.pump();
    judge(&drawer);
    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
    .shutdown();
}

fn moved(title: &'static str, side: Side) {
    with_drawer(title, side, &MOVED, |drawer| {
        run_part(
            title,
            fixed_moves(),
            cases(),
            CASES,
            drawer.counts,
            |case| drawer.check_move(case),
        )
    });
}

/// Fixed examples only: the two kinds of a first answer that is an error are
/// the whole input space.
fn failing(title: &'static str, side: Side) {
    with_drawer(title, side, &FAILED, |drawer| {
        run_part(
            title,
            vec![FirstAnswer::Failed, FirstAnswer::Refused],
            Just(FirstAnswer::Failed),
            0,
            drawer.counts,
            |answer| drawer.check_first_answer(answer),
        )
    });
}

#[test]
fn a_moved_block_in_the_left_drawer_shows_the_rows_of_its_new_place_once_a_second_view_asks() {
    moved("moved block, left drawer", Side::Left);
}

#[test]
fn a_moved_block_in_the_right_drawer_shows_the_rows_of_its_new_place_once_a_second_view_asks() {
    moved("moved block, right drawer", Side::Right);
}

#[test]
fn an_error_as_first_answer_in_the_left_drawer_is_shown_without_loading() {
    failing("first answer an error, left drawer", Side::Left);
}

#[test]
fn an_error_as_first_answer_in_the_right_drawer_is_shown_without_loading() {
    failing("first answer an error, right drawer", Side::Right);
}
