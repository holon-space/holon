//! The real app booted in one headless window, and the gestures window tests
//! drive it with.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use holon_api::EntityUri;
use holon_api::Value;
use holon_frontend::geometry::GeometryProvider;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_integration_tests::pbt::window_slice::builders::window_wide;
use holon_integration_tests::test_environment::TestEnvironment;
use holon_pbt_core::capabilities::RenderedElement;
use holon_pbt_core::capabilities::SutLayout;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use super::settle::HANG_DEADLINE;
use super::settle::settle_window;
use super::windowed_wide::real_text_system;
use super::windowed_wide::resize_window;

const ACTIVE_MAIN_ROOT_SQL: &str = "SELECT fr.root_id FROM focus_roots fr JOIN navigation_cursor \
                                    nc ON nc.history_id = fr.history_id WHERE fr.region = 'main' \
                                    AND nc.region = 'main'";

/// `rendered_text`'s inner left padding (rendered_text.rs): the glyphs start
/// this far right of the tracked box.
pub(crate) const TEXT_PAD: f32 = 12.0;

pub(crate) fn settle_frame(
    app: &HeadlessAppContext,
    bounds: &BoundsRegistry,
    runtime: &tokio::runtime::Runtime,
    env: &TestEnvironment,
) {
    let engine = env
        .reactive_engine
        .get()
        .expect("reactive engine after start_app");
    settle_window(
        app,
        bounds,
        engine.ui_watermark(),
        &mut || runtime.block_on(env.settle()),
        HANG_DEADLINE,
    )
    .unwrap_or_else(|e| panic!("window settle: {e}"));
}

/// The one painted element of `widget_type` bound to `entity`; `None` when it
/// is not painted. Two painted boxes make the x ambiguous: a fixture error.
pub(crate) fn painted<'a>(
    elements: &'a [RenderedElement],
    entity: &EntityUri,
    widget_type: &str,
) -> Option<&'a RenderedElement> {
    let hits: Vec<&RenderedElement> = elements
        .iter()
        .filter(|e| e.entity_id.as_ref() == Some(entity) && e.widget_type == widget_type)
        .collect();
    assert!(
        hits.len() <= 1,
        "{entity} paints {} {widget_type} boxes: {:?}",
        hits.len(),
        hits.iter().map(|e| (&e.el_id, e.x)).collect::<Vec<_>>()
    );
    hits.first().copied()
}

/// The real app in one headless window, booted and settled.
pub(crate) struct Booted {
    pub(crate) app: HeadlessAppContext,
    pub(crate) runtime: Arc<tokio::runtime::Runtime>,
    pub(crate) env: TestEnvironment,
    pub(crate) rebind: holon_gpui::RebindHandle,
    pub(crate) window: gpui::AnyWindowHandle,
    pub(crate) bounds: BoundsRegistry,
}

impl Booted {
    pub(crate) fn shutdown(self) {
        let Booted {
            mut app,
            env,
            rebind,
            ..
        } = self;
        drop(rebind);
        app.update(|cx| cx.shutdown());
        app.run_until_parked();
        std::mem::forget(app);
        std::mem::forget(env);
    }
}

/// `loro: false` boots the store without the Loro CRDT layer.
pub(crate) fn boot(title: &'static str, loro: bool) -> Booted {
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(real_text_system(), assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let env = runtime
        .block_on(async { TestEnvironment::new(runtime.clone()) })
        .expect("test environment");
    env.set_enable_loro(loro);
    runtime.block_on(async { env.start_app(true).await.expect("start_app") });

    let session = env.session_arc();
    let engine = env.reactive_engine.get().cloned().expect("reactive engine");
    let debug_services = env.debug_services().cloned().expect("debug services");
    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                Some(debug_services.clone()),
                None,
                None,
                title,
                cx,
            )
        })
        .expect("window opened");
    let window = rebind.window();
    settle_frame(&app, &bounds, &runtime, &env);
    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
}

pub(crate) fn set_block_field(
    runtime: &tokio::runtime::Runtime,
    env: &TestEnvironment,
    id: &str,
    field: &str,
    value: &str,
) {
    let mut params: holon_api::StorageEntity = HashMap::new();
    params.insert("id".into(), Value::String(EntityUri::block(id).to_string()));
    params.insert("field".into(), Value::String(field.to_string()));
    params.insert("value".into(), Value::String(value.to_string()));
    runtime
        .block_on(env.test_ctx().execute_op("block", "set_field", params))
        .unwrap_or_else(|e| panic!("set {field} of {id} to {value:?}: {e:#}"));
}

/// The block's text box: `rendered_text` in read mode, `editable_text` while
/// it edits.
pub(crate) fn text_box<'a>(
    elements: &'a [RenderedElement],
    entity: &EntityUri,
) -> Option<&'a RenderedElement> {
    match (
        painted(elements, entity, "rendered_text"),
        painted(elements, entity, "editable_text"),
    ) {
        (Some(read), None) => Some(read),
        (None, Some(edit)) => Some(edit),
        (None, None) => None,
        (Some(_), Some(_)) => panic!("{entity} paints a rendered_text AND an editable_text box"),
    }
}

/// The box `id` was laid out in. `RenderedElement`'s rect is cut at the clip
/// edge, so it cannot show text that runs past a row ending at the window edge.
pub(crate) fn layout_box(bounds: &BoundsRegistry, id: &str) -> holon_frontend::geometry::Rect {
    bounds
        .element_info(id)
        .unwrap_or_else(|| panic!("{id} is painted but has no bounds entry"))
        .clip
        .layout
}

/// One booted window and the gestures the properties of this file drive it
/// with.
pub(crate) struct Win<'a> {
    pub(crate) app: std::cell::RefCell<&'a mut HeadlessAppContext>,
    pub(crate) window: gpui::AnyWindowHandle,
    pub(crate) bounds: &'a BoundsRegistry,
    pub(crate) runtime: &'a tokio::runtime::Runtime,
    pub(crate) env: &'a TestEnvironment,
}

impl Win<'_> {
    /// Resize the window and settle until the engine lays out for `width`.
    pub(crate) fn resize(&self, width: f32, height: f32) {
        let reported = resize_window(&mut self.app.borrow_mut(), self.window, width, height);
        assert_eq!(
            reported, width,
            "the window reports {reported}px after a resize to {width}px"
        );
        self.settle();
        let viewport = self
            .env
            .reactive_engine
            .get()
            .expect("reactive engine")
            .ui_state()
            .viewport()
            .expect("the window pushed a viewport into UiState");
        assert_eq!(
            viewport.width_px, width,
            "UiState viewport is {}px but the window is {width}px",
            viewport.width_px
        );
    }

    pub(crate) fn elements(&self) -> Vec<RenderedElement> {
        let engine = self
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine");
        let sut = window_wide(Box::new(self.bounds.clone()), engine);
        self.runtime
            .block_on(async { sut.rendered_elements().await })
    }

    pub(crate) fn settle(&self) {
        settle_frame(&self.app.borrow(), self.bounds, self.runtime, self.env);
    }

    /// Settle until `ready` holds on the painted elements. Each retry waits for
    /// a watermark change or a window task; the deadline is a hang guard.
    pub(crate) fn frame_until(
        &self,
        what: impl FnOnce() -> String,
        ready: impl Fn(&[RenderedElement]) -> bool,
    ) -> Vec<RenderedElement> {
        const HANG_GUARD: Duration = Duration::from_secs(45);
        let engine = self
            .env
            .reactive_engine
            .get()
            .cloned()
            .expect("reactive engine");
        let app = self.app.borrow();
        let mut painted = None;
        let reached = crate::pbt_harness::settle::wait_until(
            &**app,
            engine.ui_watermark(),
            &mut || self.settle(),
            &mut || {
                let elements = self.elements();
                let ok = ready(&elements);
                painted = Some(elements);
                ok
            },
            HANG_DEADLINE.at_most(HANG_GUARD),
        );
        assert!(reached, "hang guard: after {HANG_GUARD:?} {}", what());
        painted.expect("wait_until tried ready at least once")
    }

    pub(crate) fn click(&self, x: f32, y: f32) {
        self.click_without_settle(x, y);
        self.settle();
    }

    pub(crate) fn click_without_settle(&self, x: f32, y: f32) {
        use gpui::InputEvent;
        let position = gpui::Point {
            x: gpui::px(x),
            y: gpui::px(y),
        };
        let window = self.window;
        self.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| {
                    window.dispatch_event(
                        gpui::MouseDownEvent {
                            position,
                            button: gpui::MouseButton::Left,
                            modifiers: Default::default(),
                            click_count: 1,
                            first_mouse: false,
                        }
                        .to_platform_input(),
                        cx,
                    );
                    window.dispatch_event(
                        gpui::MouseUpEvent {
                            position,
                            button: gpui::MouseButton::Left,
                            modifiers: Default::default(),
                            click_count: 1,
                        }
                        .to_platform_input(),
                        cx,
                    );
                })
                .expect("window alive for a click")
        });
    }

    pub(crate) fn key(&self, k: &str) {
        let ks = gpui::Keystroke::parse(k).unwrap_or_else(|e| panic!("key {k:?}: {e:?}"));
        let window = self.window;
        self.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| {
                    window.dispatch_keystroke(ks.clone(), cx)
                })
                .expect("the window is alive for a key")
        });
    }

    pub(crate) fn layout(&self, el: &RenderedElement) -> holon_frontend::geometry::Rect {
        layout_box(self.bounds, &el.el_id)
    }

    pub(crate) fn focused(&self) -> Option<EntityUri> {
        self.env
            .reactive_engine
            .get()
            .expect("reactive engine")
            .ui_state()
            .focused_block()
    }

    /// End every edit: the start state "nothing edited".
    pub(crate) fn blur(&self) {
        self.env
            .reactive_engine
            .get()
            .expect("reactive engine")
            .ui_state()
            .focused_block_mutable()
            .set(None);
        self.settle();
    }

    /// Settle until each of `ids` paints a text box, read mode unless it is
    /// `editing`.
    pub(crate) fn rows_painted(
        &self,
        ids: &[&str],
        editing: Option<&str>,
        width: f32,
    ) -> Vec<RenderedElement> {
        self.frame_until(
            || format!("at {width}px the rows {ids:?} (editing {editing:?}) do not all paint"),
            |els| {
                ids.iter().all(|id| {
                    let want = if Some(*id) == editing {
                        "editable_text"
                    } else {
                        "rendered_text"
                    };
                    painted(els, &EntityUri::block(id), want).is_some()
                })
            },
        )
    }

    /// The laid-out text box of `id`; a row that paints none is a fixture
    /// error.
    pub(crate) fn text_rect(
        &self,
        els: &[RenderedElement],
        id: &str,
        width: f32,
    ) -> holon_frontend::geometry::Rect {
        let uri = EntityUri::block(id);
        self.layout(
            text_box(els, &uri)
                .unwrap_or_else(|| panic!("vacuity: at {width}px {uri} paints no text box")),
        )
    }

    pub(crate) fn main_root(&self) -> EntityUri {
        let rows = self
            .runtime
            .block_on(self.env.query_sql(ACTIVE_MAIN_ROOT_SQL))
            .expect("read the active Main root");
        let raw = rows
            .first()
            .and_then(|row| row.get("root_id"))
            .and_then(|v| v.as_string())
            .expect("the main region has a root");
        EntityUri::parse(raw).expect("focus_roots.root_id is a block URI")
    }

    /// Click `id` and wait until it edits. The click lands in the padding above
    /// the first text line: a link takes a click only on its glyphs.
    pub(crate) fn edit(&self, id: &str, width: f32) -> Vec<RenderedElement> {
        let uri = EntityUri::block(id);
        let els = self.elements();
        let read = self.text_rect(&els, id, width);
        let page = self.main_root();
        self.click(read.x + TEXT_PAD + 4.0, read.y + 2.0);
        assert_eq!(
            self.main_root(),
            page,
            "at {width}px the click that edits {uri} opened another page"
        );
        self.frame_until(
            || format!("at {width}px a click on {uri} painted no editable_text"),
            |els| painted(els, &uri, "editable_text").is_some(),
        )
    }
}

/// Runs every fixed example and then `cases` drawn ones, and panics at the
/// end with every red, so one run shows each failing example of the part.
pub(crate) fn run_part<T: std::fmt::Debug>(
    part: &str,
    examples: Vec<T>,
    strategy: impl proptest::strategy::Strategy<Value = T>,
    cases: u32,
    counts: &Counts,
    check: impl Fn(&T) -> Result<(), TestCaseError>,
) {
    let mut reds = Vec::new();
    // Drawn cases alone need not reach each situation.
    let judged_each = !examples.is_empty();
    for (i, example) in examples.into_iter().enumerate() {
        match check(&example) {
            Ok(()) => eprintln!("[case ok] {part}: {i} {example:?}"),
            Err(e) => {
                eprintln!("[red] {part}: static example {i} {example:?}: {e}");
                reds.push(format!("static example {i} {example:?}: {e}"));
            }
        }
    }
    let mut runner = TestRunner::new(Config {
        cases,
        failure_persistence: None,
        // Each case drives the window; a long shrink adds minutes, not
        // information.
        max_shrink_iters: 8,
        ..Config::default()
    });
    if let Err(e) = runner.run(&strategy, |v| check(&v)) {
        eprintln!("[red] {part}: drawn: {e}");
        reds.push(format!("drawn: {e}"));
    }
    eprintln!("[counts] {part}: {:?}", counts.0.borrow());
    assert!(
        reds.is_empty(),
        "{part}: {} red:\n{}",
        reds.len(),
        reds.join("\n")
    );
    if judged_each {
        counts.assert_each(part);
    }
}

/// How many cases judged each situation; a situation no case reached fails
/// the run.
pub(crate) struct Counts(std::cell::RefCell<std::collections::BTreeMap<&'static str, u32>>);

impl Counts {
    pub(crate) fn new(situations: &[&'static str]) -> Self {
        Counts(std::cell::RefCell::new(
            situations.iter().map(|s| (*s, 0)).collect(),
        ))
    }

    pub(crate) fn hit(&self, situation: &'static str) {
        *self
            .0
            .borrow_mut()
            .get_mut(situation)
            .unwrap_or_else(|| panic!("{situation} is not a counted situation")) += 1;
    }

    pub(crate) fn assert_each(&self, part: &str) {
        let counts = self.0.borrow();
        eprintln!("[counts] {part}: {counts:?}");
        let empty: Vec<&&str> = counts
            .iter()
            .filter(|(_, n)| **n == 0)
            .map(|(s, _)| s)
            .collect();
        assert!(
            empty.is_empty(),
            "vacuity: {part}: no case judged {empty:?}; counts {counts:?}"
        );
    }
}
