//! A collection driver over a delivering row provider holds the UI watermark
//! (`UiWatermark::owed`) until its `items` show every delivered batch and the
//! inputs it re-interprets for. A drawn schedule of engine batches (also with
//! a repeated or zero seq), profile, focus and space changes, and view
//! starts and drops, some of them while every tokio worker is held, must leave
//! `owed()` empty with no further input, and an empty `owed()` must mean the
//! items already show the rows. A partitioned view (`columns`) does the same
//! for drawn resizes of its parent space.
//!
//! Run: `cargo nextest run -p holon-frontend driver_settle_schedule::`

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use futures_signals::signal::Mutable;
use futures_signals::signal_vec::MutableVec;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::entity_profile::ProfileCache;
use holon_api::render_types::Arg;
use holon_api::render_types::RenderExpr;
use holon_api::render_types::RenderProfile;
use holon_api::streaming::Change;
use holon_api::streaming::ChangeOrigin;
use holon_api::wake_witness::WakeWitness;
use holon_api::widget_spec::DataRow;
use holon_api::widget_spec::EnrichedRow;
use holon_frontend::AvailableSpace;
use holon_frontend::LayoutHint;
use holon_frontend::ReactiveViewModel;
use holon_frontend::RenderContext;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveRenderedRows;
use holon_frontend::reactive_view::CollectionConfig;
use holon_frontend::reactive_view::ReactiveView;
use holon_frontend::reactive_view_model::CollectionVariant;
use holon_frontend::render_epoch::UiWatermark;
use holon_frontend::render_interpreter::RenderInterpreter;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

const PROVIDERS: usize = 2;
const ROWS: u8 = 4;
const CONTENTS: [&str; 3] = ["", "x", "y z"];
/// Status words too, so an `integration_status` row paints a status symbol.
const LANES: [&str; 3] = ["", "Connected", "Pending"];
/// Longer than any drawn schedule needs on a loaded host; a driver still owed
/// after it with no input pending is stuck.
const QUIET_DEADLINE: Duration = Duration::from_secs(10);

/// Services with a watermark, a profile cache the test changes, and an
/// interpret that takes `interpret_delay`, so batches arrive while a driver
/// is still applying the previous one.
#[derive(Clone)]
struct WatchedServices {
    interpreter: Arc<RenderInterpreter<ReactiveViewModel>>,
    watermark: Arc<UiWatermark>,
    profiles: Mutable<Arc<ProfileCache>>,
    /// Every cache ever published; a cache's generation is its index, so a row
    /// names the generation of the one cache it read.
    published: Arc<Mutex<Vec<Arc<ProfileCache>>>>,
    focus: Mutable<Option<EntityUri>>,
    /// The row whose next interpret runs with an input moved away and back,
    /// as another thread can do while a worker interprets that row.
    trip: Arc<Mutex<Option<(EntityUri, ArmedTrip)>>>,
    interpret_delay: Duration,
    rt_handle: tokio::runtime::Handle,
    link_classifier: Arc<holon_api::link_parser::LinkTargetClassifier>,
}

#[derive(Clone)]
enum ArmedTrip {
    Space(Mutable<Option<AvailableSpace>>, Option<AvailableSpace>),
    Profile,
    Focus(Option<EntityUri>),
}

impl WatchedServices {
    fn new(interpret_delay: Duration, rt_handle: &tokio::runtime::Handle) -> Self {
        Self {
            interpreter: Arc::new(holon_frontend::shadow_builders::build_shadow_interpreter()),
            watermark: UiWatermark::new(None),
            profiles: Mutable::new(Arc::new(ProfileCache::empty())),
            published: Arc::default(),
            focus: Mutable::new(None),
            trip: Arc::default(),
            interpret_delay,
            rt_handle: rt_handle.clone(),
            link_classifier: Arc::new(holon_api::link_parser::LinkTargetClassifier::default()),
        }
    }

    fn take_trip(&self, ctx: &RenderContext) -> Option<ArmedTrip> {
        let Some(Value::String(id)) = ctx.row().get("id") else {
            return None;
        };
        let id = EntityUri::parse(id).expect("a drawn row id parses");
        let mut armed = self.trip.lock().unwrap();
        if armed.as_ref().is_some_and(|(row, _)| *row == id) {
            armed.take().map(|(_, trip)| trip)
        } else {
            None
        }
    }

    fn generation_of(&self, cache: &Arc<ProfileCache>) -> u64 {
        let mut published = self.published.lock().unwrap();
        let index = match published.iter().position(|p| Arc::ptr_eq(p, cache)) {
            Some(index) => index,
            None => {
                published.push(cache.clone());
                published.len() - 1
            }
        };
        index as u64
    }
}

impl BuilderServices for WatchedServices {
    fn interpret(&self, expr: &RenderExpr, ctx: &RenderContext) -> ReactiveViewModel {
        std::thread::sleep(self.interpret_delay);
        match self.take_trip(ctx) {
            None => self.interpreter.interpret(expr, ctx, self),
            Some(ArmedTrip::Space(space, to)) => {
                let before = space.replace(to);
                let model = self.interpreter.interpret(expr, ctx, self);
                space.set(before);
                model
            }
            Some(ArmedTrip::Profile) => {
                // Production publishes a fresh cache per rebuild, never the
                // one it left; a trip leaves the empty start cache.
                self.profiles.set(Arc::new(ProfileCache::empty()));
                let model = self.interpreter.interpret(expr, ctx, self);
                self.profiles.set(Arc::new(ProfileCache::empty()));
                model
            }
            Some(ArmedTrip::Focus(to)) => {
                let before = self.focus.replace(to);
                let model = self.interpreter.interpret(expr, ctx, self);
                self.focus.set(before);
                model
            }
        }
    }

    fn value_fn_lookup<'a>(
        &'a self,
        ctx: &'a RenderContext,
    ) -> Box<dyn holon_api::render_eval::ValueFnLookup + 'a> {
        self.interpreter.value_fn_lookup(self, ctx)
    }

    fn clone_arc(&self) -> Arc<dyn BuilderServices> {
        Arc::new(self.clone())
    }

    fn ui_watermark(&self) -> Option<Arc<UiWatermark>> {
        Some(self.watermark.clone())
    }

    fn profile_signal(&self) -> Mutable<Arc<ProfileCache>> {
        self.profiles.clone()
    }

    fn focused_block_mutable(&self) -> Option<Mutable<Option<EntityUri>>> {
        Some(self.focus.clone())
    }

    /// Every row resolves to one profile whose render names the profile
    /// generation and whether the row is focused, read when the row is
    /// interpreted, as a production `is_focused` variant is.
    fn resolve_profile(&self, row: &DataRow) -> Option<RenderProfile> {
        let id = match row.get("id") {
            Some(Value::String(id)) => EntityUri::parse(id).expect("a drawn row id parses"),
            other => panic!("a drawn row carries a string id, got {other:?}"),
        };
        let focused = self.focus.get_cloned().as_ref() == Some(&id);
        Some(RenderProfile {
            name: "drawn".to_string(),
            render: profile_render(self.generation_of(&self.profiles.get_cloned()), focused),
            operations: Vec::new(),
            variants: Vec::new(),
        })
    }

    fn write_tier_admits(&self, _: &EntityUri) -> bool {
        true
    }

    fn get_block_data(&self, _: &EntityUri) -> (RenderExpr, Vec<Arc<DataRow>>) {
        (call("table", Vec::new()), Vec::new())
    }

    fn link_classifier(&self) -> &holon_api::link_parser::LinkTargetClassifier {
        &self.link_classifier
    }

    fn watch_query(
        &self,
        _: &str,
        _: holon_api::QueryLanguage,
        _: Option<holon_frontend::QueryContext>,
    ) -> anyhow::Result<holon_api::EnrichedChangeStream> {
        anyhow::bail!("WatchedServices drives row providers directly, no query is watched")
    }

    fn widget_state(&self, _: &str) -> holon_frontend::WidgetState {
        holon_frontend::WidgetState::default()
    }

    fn dispatch_intent(&self, _: holon_frontend::operations::OperationIntent) {}

    fn dispatch_intent_awaitable(
        &self,
        _: holon_frontend::operations::OperationIntent,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = anyhow::Result<holon_core::Delivery>> + Send + 'static,
        >,
    > {
        Box::pin(std::future::ready(Ok(holon_core::Delivery::Unproven {
            detail: "WatchedServices: test double, no delivery to prove".to_string(),
        })))
    }

    fn present_op(
        &self,
        _: holon_api::render_types::OperationDescriptor,
        _: HashMap<String, Value>,
    ) {
    }

    fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.rt_handle.clone()
    }

    fn search_link_candidates(
        &self,
        _: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = anyhow::Result<Vec<holon_api::LinkCandidate>>>
                + Send
                + 'static,
        >,
    > {
        Box::pin(async { anyhow::bail!("WatchedServices searches no links") })
    }
}

fn call(name: &str, args: Vec<RenderExpr>) -> RenderExpr {
    RenderExpr::FunctionCall {
        name: name.to_string(),
        args: args
            .into_iter()
            .map(|value| Arg { name: None, value })
            .collect(),
    }
}

fn text_of(value: RenderExpr) -> RenderExpr {
    call("text", vec![value])
}

fn content_column() -> RenderExpr {
    RenderExpr::ColumnRef {
        name: "content".to_string(),
    }
}

fn profile_label(generation: u64, focused: bool) -> String {
    format!("p{generation}{}", if focused { "*" } else { "" })
}

fn profile_render(generation: u64, focused: bool) -> RenderExpr {
    call(
        "row",
        vec![
            text_of(RenderExpr::Literal {
                value: Value::String(profile_label(generation, focused)),
            }),
            text_of(content_column()),
        ],
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Flat,
    Grouped,
    /// A `tree` layout of rows without parents: the tree driver.
    Tree,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Template {
    /// `text(col("content"))`: the row's content only.
    Content,
    /// `text(col("lane"))`: the same widget as `Content`, other props.
    Lane,
    /// `render_entity()`: the row through its profile.
    Entity,
    /// `row(render_entity(), input_box(..))`: the same with a compose box.
    Compose,
    /// `if_space(600, text("narrow"), text("wide"))`: the space the row was
    /// interpreted for.
    Width,
    /// `editable_text(col("content"))`.
    EditableText,
    /// `rendered_text(col("content"))`.
    RenderedText,
    /// `state_toggle(col("content"))`: the content as its current state word.
    StateToggle,
    /// `integration_status(col("lane"))`: the lane's status symbol.
    Status,
    /// `expand_toggle(#{header: text(col("content"))})`: the header only.
    ExpandToggle,
}

const NARROW_BELOW: u16 = 600;

impl Template {
    fn expr(self) -> RenderExpr {
        match self {
            Template::Content => text_of(content_column()),
            Template::Lane => text_of(RenderExpr::ColumnRef {
                name: "lane".to_string(),
            }),
            Template::Entity => call("render_entity", Vec::new()),
            Template::Compose => call(
                "row",
                vec![
                    call("render_entity", Vec::new()),
                    RenderExpr::FunctionCall {
                        name: "input_box".to_string(),
                        args: vec![Arg {
                            name: Some("action".to_string()),
                            value: call("set_content", Vec::new()),
                        }],
                    },
                ],
            ),
            Template::Width => {
                let literal = |text: &str| {
                    text_of(RenderExpr::Literal {
                        value: Value::String(text.to_string()),
                    })
                };
                call(
                    "if_space",
                    vec![
                        RenderExpr::Literal {
                            value: Value::Float(f64::from(NARROW_BELOW)),
                        },
                        literal("narrow"),
                        literal("wide"),
                    ],
                )
            }
            Template::EditableText => call("editable_text", vec![content_column()]),
            Template::RenderedText => call("rendered_text", vec![content_column()]),
            Template::StateToggle => call("state_toggle", vec![content_column()]),
            Template::Status => call(
                "integration_status",
                vec![RenderExpr::ColumnRef {
                    name: "lane".to_string(),
                }],
            ),
            // Named as production profiles name it; a positional header is
            // not read, and the toggle shows its empty default header.
            Template::ExpandToggle => RenderExpr::FunctionCall {
                name: "expand_toggle".to_string(),
                args: vec![Arg {
                    name: Some("header".to_string()),
                    value: text_of(content_column()),
                }],
            },
        }
    }

    fn texts(
        self,
        row: &ModelRow,
        profile_generation: u64,
        focused: bool,
        width: Option<u16>,
    ) -> Vec<String> {
        match self {
            Template::Content => vec![row.content.to_string()],
            Template::Lane => vec![row.lane.to_string()],
            Template::Entity | Template::Compose => vec![
                profile_label(profile_generation, focused),
                row.content.to_string(),
            ],
            Template::Width if width.is_some_and(|w| w < NARROW_BELOW) => {
                vec!["narrow".to_string()]
            }
            Template::Width => vec!["wide".to_string()],
            Template::EditableText
            | Template::RenderedText
            | Template::StateToggle
            | Template::ExpandToggle => vec![row.content.to_string()],
            Template::Status => vec![
                holon_frontend::shadow_builders::status_symbol_and_color(row.lane)
                    .map_or("?", |(symbol, _)| symbol)
                    .to_string(),
            ],
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Seq {
    /// A seq above every seq delivered so far.
    Next,
    /// The seq this provider delivered last: a batch with no new seq.
    Repeat,
    /// A snapshot batch of a query watcher.
    Zero,
}

#[derive(Clone, Copy, Debug)]
enum RowChange {
    Upsert { row: u8, content: u8, lane: u8 },
    Delete { row: u8 },
}

#[derive(Clone, Debug)]
enum Step {
    Batch {
        provider: u8,
        changes: Vec<RowChange>,
        seq: Seq,
    },
    /// A new profile cache: every row resolves a new profile.
    ProfileChange,
    /// The same profile cache Arc published again.
    ProfileRepublish,
    /// The cache and generation from before the last `ProfileChange`, published
    /// again.
    ProfileRevert,
    /// The focused block becomes row `row` of every provider, or none.
    SetFocus {
        row: Option<u8>,
    },
    /// Text is typed into the compose box of every row, then the focus moves.
    TypeThenFocus {
        row: Option<u8>,
    },
    /// Text is typed into the compose box of every row, then the profile cache
    /// changes. Drawn for tree views only: a flat view and a board interpret
    /// every row again.
    TypeThenProfile,
    /// A tree view keeps the space it started with, so it takes none.
    SetSpace {
        view: u8,
        width: Option<u16>,
    },
    /// While row `row` is next interpreted, the input moves to `to` and back.
    TripInsideRow {
        row: u8,
        to: Trip,
    },
    StartView(ViewSpec),
    DropView(u8),
    HoldWorkers,
    ReleaseWorkers,
    /// The test thread sleeps through `interprets` interprets and half of the
    /// next, so the next input lands inside a started driver's interpret pass.
    Pause {
        interprets: u8,
    },
}

#[derive(Clone, Copy, Debug)]
enum Trip {
    Space {
        view: u8,
        width: Option<u16>,
    },
    /// A new profile cache, then the one from before.
    Profile,
    Focus {
        row: Option<u8>,
    },
}

#[derive(Clone, Copy, Debug)]
struct ViewSpec {
    kind: Kind,
    provider: u8,
    template: Template,
}

#[derive(Clone, Debug)]
struct Case {
    workers: usize,
    interpret_delay: Duration,
    views: Vec<ViewSpec>,
    steps: Vec<Step>,
}

fn kind() -> impl Strategy<Value = Kind> {
    prop_oneof![Just(Kind::Flat), Just(Kind::Grouped), Just(Kind::Tree)]
}

fn template() -> impl Strategy<Value = Template> {
    prop_oneof![
        Just(Template::Content),
        Just(Template::Lane),
        Just(Template::Entity),
        Just(Template::Compose),
        Just(Template::Width),
        Just(Template::EditableText),
        Just(Template::RenderedText),
        Just(Template::StateToggle),
        Just(Template::Status),
        Just(Template::ExpandToggle),
    ]
}

fn view_spec() -> impl Strategy<Value = ViewSpec> {
    (kind(), 0..PROVIDERS as u8, template()).prop_map(|(kind, provider, template)| ViewSpec {
        kind,
        provider,
        template,
    })
}

fn row_change() -> impl Strategy<Value = RowChange> {
    prop_oneof![
        3 => (0..ROWS, 0..CONTENTS.len() as u8, 0..LANES.len() as u8)
            .prop_map(|(row, content, lane)| RowChange::Upsert { row, content, lane }),
        1 => (0..ROWS).prop_map(|row| RowChange::Delete { row }),
    ]
}

fn seq() -> impl Strategy<Value = Seq> {
    prop_oneof![
        3 => Just(Seq::Next),
        1 => Just(Seq::Repeat),
        1 => Just(Seq::Zero),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (0..PROVIDERS as u8, prop::collection::vec(row_change(), 0..4), seq())
            .prop_map(|(provider, changes, seq)| Step::Batch { provider, changes, seq }),
        1 => Just(Step::ProfileChange),
        1 => Just(Step::ProfileRepublish),
        1 => prop::option::of(0..ROWS).prop_map(|row| Step::SetFocus { row }),
        1 => (any::<u8>(), prop::option::of(prop_oneof![Just(320u16), Just(800), Just(1400)]))
            .prop_map(|(view, width)| Step::SetSpace { view, width }),
        1 => view_spec().prop_map(Step::StartView),
        1 => any::<u8>().prop_map(Step::DropView),
        2 => Just(Step::HoldWorkers),
        2 => Just(Step::ReleaseWorkers),
        1 => (1u8..=3).prop_map(|interprets| Step::Pause { interprets }),
    ]
}

fn case() -> impl Strategy<Value = Case> {
    (
        1usize..=3,
        prop_oneof![Just(0u64), Just(300), Just(3_000)],
        prop::collection::vec(view_spec(), 1..=3),
        prop::collection::vec(step(), 1..=24),
    )
        .prop_map(|(workers, delay_us, views, steps)| Case {
            workers,
            interpret_delay: Duration::from_micros(delay_us),
            views,
            steps,
        })
}

/// Every worker of the runtime blocks in a task until the hold drops, so no
/// driver runs and no aborted driver is dropped meanwhile.
struct Hold {
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl Hold {
    fn all_workers(rt: &tokio::runtime::Runtime, workers: usize) -> Self {
        let released = Arc::new((Mutex::new(false), Condvar::new()));
        let entered = Arc::new((Mutex::new(0usize), Condvar::new()));
        let spawn_one = || {
            let released = released.clone();
            let entered = entered.clone();
            rt.spawn(async move {
                *entered.0.lock().unwrap() += 1;
                entered.1.notify_all();
                let (lock, cvar) = &*released;
                let mut done = lock.lock().unwrap();
                while !*done {
                    done = cvar.wait(done).unwrap();
                }
            });
        };
        for _ in 0..workers {
            spawn_one();
        }
        let deadline = Instant::now() + QUIET_DEADLINE;
        let mut count = entered.0.lock().unwrap();
        while *count < workers {
            assert!(
                Instant::now() < deadline,
                "only {} of {workers} tokio workers entered the hold",
                *count
            );
            // A worker that took a hold task can carry the next one in its own
            // queue; a fresh spawn wakes an idle worker.
            let (next, waited) = entered
                .1
                .wait_timeout(count, Duration::from_millis(20))
                .unwrap();
            count = next;
            if waited.timed_out() {
                drop(count);
                spawn_one();
                count = entered.0.lock().unwrap();
            }
        }
        drop(count);
        Self { released }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.released;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
}

struct LiveView {
    view: ReactiveView,
    spec: ViewSpec,
    /// Names the view in [`Painted`].
    id: usize,
    width: Option<u16>,
    /// The width the driver last rebuilt for, while the test knows it: from
    /// the start or a settled check until a space change with a free worker.
    rebuilt_width: Option<Option<u16>>,
}

/// The items of each live view, by [`LiveView::id`].
type Painted = Arc<Mutex<BTreeMap<usize, (Kind, MutableVec<Arc<ReactiveViewModel>>)>>>;

/// What a waiter on `UiWatermark::changed` reads inside the waking call.
#[derive(Clone)]
struct Wake {
    owed: Vec<String>,
    shown: BTreeMap<usize, Vec<Vec<String>>>,
}

fn row_nodes(
    kind: Kind,
    items: &MutableVec<Arc<ReactiveViewModel>>,
) -> Vec<Arc<ReactiveViewModel>> {
    let items = items.lock_ref();
    match kind {
        Kind::Flat | Kind::Tree => items.to_vec(),
        Kind::Grouped => items
            .iter()
            .flat_map(|lane| lane.children.clone())
            .collect(),
    }
}

/// The texts of each row of a view, sorted.
fn shown_rows(kind: Kind, items: &MutableVec<Arc<ReactiveViewModel>>) -> Vec<Vec<String>> {
    let mut shown: Vec<Vec<String>> = row_nodes(kind, items).iter().map(|n| texts(n)).collect();
    shown.sort();
    shown
}

/// The draft of the compose box under `node`, by the id of its row.
fn drafts(node: &ReactiveViewModel) -> Vec<(String, Mutable<String>)> {
    let own = node.draft.clone().map(|draft| {
        let id = node.entity()["id"]
            .as_string()
            .expect("a row id is a string")
            .to_string();
        (id, draft)
    });
    own.into_iter()
        .chain(node.children.iter().flat_map(|c| drafts(c)))
        .collect()
}

/// A tree row keeps the profile it was interpreted with until it is
/// interpreted again, as on main. `Step::TypeThenProfile` is red once a tree
/// shows a profile edit.
fn keeps_old_profile(kind: Kind) -> bool {
    kind == Kind::Tree
}

/// A [`profile_label`] reduced to its focus mark.
fn without_generation(label: &str) -> String {
    label
        .trim_start_matches(|c: char| c == 'p' || c.is_ascii_digit())
        .to_string()
}

#[derive(Clone, Debug, PartialEq)]
struct ModelRow {
    content: &'static str,
    lane: &'static str,
}

/// Field order is drop order: the hold releases the workers before the views
/// stop and the runtime shuts down.
struct Run {
    hold: Option<Hold>,
    views: Vec<LiveView>,
    services: WatchedServices,
    providers: Vec<Arc<ReactiveRenderedRows>>,
    model: Vec<BTreeMap<u8, ModelRow>>,
    last_seq: Vec<u64>,
    next_seq: u64,
    profile_before_change: Option<Arc<ProfileCache>>,
    /// A space trip armed before any view exists: the next started view
    /// takes it.
    pending_space_trip: Option<(EntityUri, Option<AvailableSpace>)>,
    /// The focus the drivers last re-interpreted for, while the test knows
    /// it: from the start or a settled check until a focus change with a
    /// free worker.
    applied_focus: Option<Option<u8>>,
    workers: usize,
    painted: Painted,
    next_view: usize,
    wake: WakeWitness<Wake>,
    rt: tokio::runtime::Runtime,
}

fn label(provider: usize) -> String {
    format!("rows-{provider}")
}

fn row_id(row: u8) -> String {
    format!("block:r{row}")
}

fn remote() -> ChangeOrigin {
    ChangeOrigin::Remote {
        operation_id: None,
        trace_id: None,
    }
}

fn space(width: u16) -> AvailableSpace {
    AvailableSpace {
        width_px: f32::from(width),
        height_px: 600.0,
        width_physical_px: f32::from(width) * 2.0,
        height_physical_px: 1200.0,
        scale_factor: 2.0,
    }
}

/// Every text leaf under `node`, in tree order.
fn texts(node: &ReactiveViewModel) -> Vec<String> {
    match node.widget_name().as_deref() {
        Some("text" | "editable_text" | "rendered_text") => {
            return vec![node.prop_str("content").unwrap_or_default()];
        }
        Some("state_toggle") => return vec![node.prop_str("current").unwrap_or_default()],
        _ => {}
    }
    let mut out: Vec<String> = node.children.iter().flat_map(|c| texts(c)).collect();
    if let Some(view) = &node.collection {
        out.extend(view.items.lock_ref().iter().flat_map(|c| texts(c)));
    }
    if let Some(slot) = &node.slot {
        out.extend(texts(&slot.content.lock_ref()));
    }
    out
}

impl Run {
    fn new(case: &Case) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(case.workers)
            .enable_all()
            .build()
            .expect("test runtime");
        let services = WatchedServices::new(case.interpret_delay, rt.handle());
        let services_watermark = services.watermark.clone();
        let providers = (0..PROVIDERS)
            .map(|p| {
                let rows = ReactiveRenderedRows::labeled(label(p));
                rows.set_generation(1);
                Arc::new(rows)
            })
            .collect();
        let painted = Painted::default();
        let mut run = Self {
            hold: None,
            views: Vec::new(),
            services,
            providers,
            model: vec![BTreeMap::new(); PROVIDERS],
            last_seq: vec![0; PROVIDERS],
            next_seq: 0,
            profile_before_change: None,
            pending_space_trip: None,
            applied_focus: Some(None),
            workers: case.workers,
            painted: painted.clone(),
            next_view: 0,
            wake: {
                let arm = services_watermark.clone();
                WakeWitness::new(
                    move || Box::pin(arm.changed()),
                    move || Wake {
                        owed: services_watermark.owed(),
                        shown: painted
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|(id, (kind, items))| (*id, shown_rows(*kind, items)))
                            .collect(),
                    },
                )
            },
            rt,
        };
        for spec in &case.views {
            run.start_view(*spec);
        }
        run
    }

    fn start_view(&mut self, spec: ViewSpec) {
        let source: Arc<dyn holon_api::ReactiveRowProvider> =
            self.providers[spec.provider as usize].clone();
        let view = match spec.kind {
            Kind::Flat | Kind::Tree => ReactiveView::new_collection(
                CollectionConfig {
                    layout: CollectionVariant::from_name(
                        if spec.kind == Kind::Tree {
                            "tree"
                        } else {
                            "list"
                        },
                        0.0,
                    )
                    .expect("`list` and `tree` are registered layouts"),
                    item_template: spec.template.expr(),
                    sort_key: None,
                    virtual_child: None,
                    rules: Vec::new(),
                    context_root_id: None,
                },
                source,
                None,
                None,
            ),
            Kind::Grouped => ReactiveView::new_grouped(
                CollectionVariant::from_name("board", 0.0).expect("`board` is a registered layout"),
                source,
                spec.template.expr(),
                "lane".to_string(),
                "No lane".to_string(),
                Vec::new(),
                None,
                None,
                Vec::new(),
            ),
        };
        if let Some((row, to)) = self.pending_space_trip.take() {
            let mutable = view.space_mutable().expect("a collection has a space");
            *self.services.trip.lock().unwrap() =
                Some((row, ArmedTrip::Space(mutable.clone(), to)));
        }
        let id = self.next_view;
        self.next_view += 1;
        self.painted
            .lock()
            .unwrap()
            .insert(id, (spec.kind, view.items.clone()));
        view.start(Arc::new(self.services.clone()), self.rt.handle());
        self.views.push(LiveView {
            view,
            spec,
            id,
            width: None,
            rebuilt_width: Some(None),
        });
    }

    /// While the workers are held, `owed()` names the driver of each view that
    /// `takes` the input.
    fn require_owed_while_held(
        &self,
        what: &str,
        takes: impl Fn(&LiveView) -> bool,
    ) -> Result<(), String> {
        if self.hold.is_none() {
            return Ok(());
        }
        let owed = self.services.watermark.owed();
        for v in self.views.iter().filter(|v| takes(v)) {
            let driver = match v.spec.kind {
                Kind::Flat => "flat",
                Kind::Grouped => "grouped",
                Kind::Tree => "tree",
            };
            let needle = format!("{driver} driver of {}", label(v.spec.provider as usize));
            if !owed.iter().any(|line| line.contains(&needle)) {
                return Err(format!(
                    "{what} while every tokio worker is held, but owed() names no {needle}: \
                     {owed:?}"
                ));
            }
        }
        Ok(())
    }

    fn apply(&mut self, step: &Step) -> Result<(), String> {
        match step {
            Step::Batch {
                provider,
                changes,
                seq,
            } => {
                let p = *provider as usize;
                self.providers[p].begin_batch();
                for change in changes {
                    self.apply_row_change(p, *change);
                }
                let seq = match seq {
                    Seq::Next => {
                        self.next_seq += 1;
                        self.last_seq[p] = self.next_seq;
                        self.next_seq
                    }
                    Seq::Repeat => self.last_seq[p],
                    Seq::Zero => 0,
                };
                self.providers[p].delivered(seq);
                self.require_owed_while_held(
                    &format!("a batch with seq {seq} was delivered"),
                    |v| v.spec.provider == *provider,
                )?;
            }
            Step::ProfileChange | Step::ProfileRepublish | Step::ProfileRevert => {
                let cache = match step {
                    Step::ProfileChange => {
                        self.profile_before_change = Some(self.services.profiles.get_cloned());
                        Arc::new(ProfileCache::empty())
                    }
                    Step::ProfileRevert => match self.profile_before_change.take() {
                        Some(cache) => cache,
                        None => return Ok(()),
                    },
                    _ => self.services.profiles.get_cloned(),
                };
                self.services.profiles.set(cache);
                // A republish of the same cache rebuilds too, but owes nothing.
                if !matches!(step, Step::ProfileRepublish) {
                    self.require_owed_while_held("the profile cache changed", |v| {
                        !keeps_old_profile(v.spec.kind)
                    })?;
                }
            }
            Step::SetFocus { row } => {
                self.services
                    .focus
                    .set(row.map(|r| EntityUri::parse(&row_id(r)).expect("a drawn row id parses")));
                let owes = self.applied_focus.is_some_and(|applied| applied != *row);
                if self.hold.is_none() {
                    self.applied_focus = None;
                }
                if owes {
                    self.require_owed_while_held("the focused block changed", |_| true)?;
                }
            }
            Step::TypeThenFocus { row } => {
                let flipped = [self.focused_row(), *row].map(|r| r.map(row_id));
                self.type_then(&Step::SetFocus { row: *row }, &flipped)?;
            }
            Step::TypeThenProfile => {
                self.settled("before the profile edit")?;
                let shown = |run: &Self| -> Vec<Vec<Vec<String>>> {
                    run.views
                        .iter()
                        .map(|v| shown_rows(v.spec.kind, &v.view.items))
                        .collect()
                };
                let before = shown(self);
                let typed = self.type_then(&Step::ProfileChange, &[]);
                let after = shown(self);
                let kept = if after == before {
                    Ok(())
                } else {
                    Err(format!(
                        "an open tree shows the new profile, so `keeps_old_profile` must go: \
                         {before:?} became {after:?}"
                    ))
                };
                let errors: Vec<String> =
                    [typed, kept].into_iter().filter_map(Result::err).collect();
                if !errors.is_empty() {
                    return Err(errors.join("; "));
                }
            }
            Step::SetSpace { view, width } => {
                if self.views.is_empty() {
                    return Ok(());
                }
                let i = *view as usize % self.views.len();
                let v = &mut self.views[i];
                if v.spec.kind == Kind::Tree {
                    return Ok(());
                }
                v.view.set_space(width.map(space));
                v.width = *width;
                if self.hold.is_none() {
                    v.rebuilt_width = None;
                }
                let owes = v.rebuilt_width.is_some_and(|rebuilt| rebuilt != *width);
                let id = v.id;
                if owes {
                    self.require_owed_while_held("a view's space changed", |v| v.id == id)?;
                }
            }
            Step::TripInsideRow { row, to } => {
                let id = EntityUri::parse(&row_id(*row)).expect("a drawn row id parses");
                let armed = match *to {
                    Trip::Space { width, .. } if self.views.is_empty() => {
                        self.pending_space_trip = Some((id, width.map(space)));
                        return Ok(());
                    }
                    Trip::Space { view, width } => {
                        let v = &self.views[view as usize % self.views.len()];
                        let mutable = v.view.space_mutable().expect("a collection has a space");
                        ArmedTrip::Space(mutable.clone(), width.map(space))
                    }
                    Trip::Profile => ArmedTrip::Profile,
                    Trip::Focus { row } => ArmedTrip::Focus(
                        row.map(|r| EntityUri::parse(&row_id(r)).expect("a drawn row id parses")),
                    ),
                };
                *self.services.trip.lock().unwrap() = Some((id, armed));
            }
            Step::StartView(spec) => self.start_view(*spec),
            Step::DropView(view) => {
                if !self.views.is_empty() {
                    let i = *view as usize % self.views.len();
                    let dropped = self.views.remove(i);
                    self.painted.lock().unwrap().remove(&dropped.id);
                }
            }
            Step::HoldWorkers => {
                if self.hold.is_none() {
                    self.hold = Some(Hold::all_workers(&self.rt, self.workers));
                }
            }
            Step::ReleaseWorkers => {
                if self.hold.take().is_some() {
                    self.settled("after the tokio workers were released")?;
                }
            }
            Step::Pause { interprets } => std::thread::sleep(
                self.services.interpret_delay * u32::from(*interprets)
                    + self.services.interpret_delay / 2,
            ),
        }
        Ok(())
    }

    /// Types into the compose box of every row, applies `change`, and demands
    /// that every row outside `flipped` keeps its text.
    fn type_then(&mut self, change: &Step, flipped: &[Option<String>]) -> Result<(), String> {
        self.settled("before the typing")?;
        let typed = |v: &LiveView| -> Vec<(String, Mutable<String>)> {
            row_nodes(v.spec.kind, &v.view.items)
                .iter()
                .flat_map(|n| drafts(n))
                .collect()
        };
        for (id, draft) in self.views.iter().flat_map(typed) {
            draft.set(format!("typed into {id}"));
        }
        self.apply(change)?;
        self.settled("after the change")?;
        for (id, draft) in self.views.iter().flat_map(typed) {
            let text = draft.get_cloned();
            if !flipped.contains(&Some(id.clone())) && text != format!("typed into {id}") {
                return Err(format!(
                    "after {change:?}, which flips {flipped:?}, the text typed into {id} is now {text:?}"
                ));
            }
        }
        Ok(())
    }

    fn apply_row_change(&mut self, provider: usize, change: RowChange) {
        let rows = &self.providers[provider];
        match change {
            RowChange::Upsert { row, content, lane } => {
                let data = ModelRow {
                    content: CONTENTS[content as usize],
                    lane: LANES[lane as usize],
                };
                let raw: DataRow = HashMap::from([
                    ("id".to_string(), Value::String(row_id(row))),
                    (
                        "content".to_string(),
                        Value::String(data.content.to_string()),
                    ),
                    ("lane".to_string(), Value::String(data.lane.to_string())),
                ]);
                let enriched = EnrichedRow::from_raw(raw, |_| HashMap::new());
                let change = match self.model[provider].insert(row, data) {
                    Some(_) => Change::Updated {
                        id: row_id(row),
                        data: enriched,
                        origin: remote(),
                    },
                    None => Change::Created {
                        data: enriched,
                        origin: remote(),
                    },
                };
                rows.apply_change(change, 1);
            }
            RowChange::Delete { row } => {
                self.model[provider].remove(&row);
                rows.apply_change(
                    Change::Deleted {
                        id: row_id(row),
                        origin: remote(),
                    },
                    1,
                );
            }
        }
    }

    /// With no input pending, `owed()` empties and the change that emptied it
    /// wakes a waiter on `changed()`. Once it is empty, and already inside that
    /// wake, every live view shows its provider's rows under the current
    /// profile, focus and space; see [`keeps_old_profile`] for the exception.
    fn settled(&mut self, when: &str) -> Result<(), String> {
        let deadline = Instant::now() + QUIET_DEADLINE;
        loop {
            let wakes = self.wake.wakes();
            let seen = self.wake.seen();
            let owed = self.services.watermark.owed();
            let mut late = None;
            if owed.is_empty() {
                let now = |v: &LiveView| Some(shown_rows(v.spec.kind, &v.view.items));
                if let Some(m) = self.mismatch(now) {
                    return Err(format!("{when}: owed() is empty, but {m}"));
                }
                // The last wake can predate this step's input: it must see the
                // empty debt and the rows that a fresh read shows.
                late = self.mismatch(|v| seen.shown.get(&v.id).cloned());
                if seen.owed.is_empty() && late.is_none() {
                    break;
                }
            }
            if !self
                .wake
                .wait_past(wakes, deadline.saturating_duration_since(Instant::now()))
            {
                return Err(match (owed.is_empty(), late) {
                    (true, Some(m)) if seen.owed.is_empty() => {
                        format!("{when}: owed() is empty at the last wake, but there {m}")
                    }
                    (true, _) => format!(
                        "{when}: owed() emptied, but nothing woke a waiter on changed(); its last wake saw {:?}",
                        seen.owed
                    ),
                    (false, _) => {
                        format!("{when}: owed() never emptied with no further input: {owed:?}")
                    }
                });
            }
        }
        self.applied_focus = Some(self.focused_row());
        for v in &mut self.views {
            v.rebuilt_width = Some(v.width);
        }
        Ok(())
    }

    fn focused_row(&self) -> Option<u8> {
        let focus = self.services.focus.get_cloned()?;
        Some(
            (0..ROWS)
                .find(|r| EntityUri::parse(&row_id(*r)).expect("a drawn row id parses") == focus)
                .expect("the test focuses only drawn rows"),
        )
    }

    /// The first view whose rows, as `shown` read them, are not the model's.
    fn mismatch(&self, shown: impl Fn(&LiveView) -> Option<Vec<Vec<String>>>) -> Option<String> {
        let generation = self
            .services
            .generation_of(&self.services.profiles.get_cloned());
        let focus = self.focused_row();
        self.views.iter().find_map(|v| {
            let mut shown = shown(v)?;
            let mut expected: Vec<Vec<String>> = self.model[v.spec.provider as usize]
                .iter()
                .map(|(r, row)| {
                    v.spec
                        .template
                        .texts(row, generation, focus == Some(*r), v.width)
                })
                .collect();
            if keeps_old_profile(v.spec.kind)
                && matches!(v.spec.template, Template::Entity | Template::Compose)
            {
                for row in shown.iter_mut().chain(&mut expected) {
                    row[0] = without_generation(&row[0]);
                }
                shown.sort();
            }
            expected.sort();
            (shown != expected).then(|| {
                format!(
                    "the {:?} view over {} ({:?}) shows {shown:?}; \
                     its rows under profile p{generation}, focus {focus:?} are {expected:?}",
                    v.spec.kind,
                    label(v.spec.provider as usize),
                    v.spec.template,
                )
            })
        })
    }
}

fn run_case(case: &Case) -> Result<(), String> {
    let mut run = Run::new(case);
    for (i, step) in case.steps.iter().enumerate() {
        run.apply(step)
            .map_err(|e| format!("step {i} {step:?}: {e}"))?;
    }
    run.hold = None;
    run.settled("after the last step")?;
    let unrun = run.services.trip.lock().unwrap().take();
    match unrun {
        Some((row, _)) => Err(format!(
            "the case never interprets {row}, so its trip never ran"
        )),
        None => Ok(()),
    }
}

fn one_flat(template: Template) -> Vec<ViewSpec> {
    vec![ViewSpec {
        kind: Kind::Flat,
        provider: 0,
        template,
    }]
}

fn upsert(row: u8, content: u8, lane: u8) -> Step {
    Step::Batch {
        provider: 0,
        changes: vec![RowChange::Upsert { row, content, lane }],
        seq: Seq::Next,
    }
}

/// A flat view started over `rows` delivered rows, and `change` after
/// `interprets` interprets of its first pass.
fn first_pass(
    workers: usize,
    interpret_delay: Duration,
    rows: u8,
    template: Template,
    interprets: u8,
    change: Step,
) -> Case {
    let changes = (0..rows)
        .map(|row| RowChange::Upsert {
            row,
            content: row % CONTENTS.len() as u8,
            lane: 0,
        })
        .collect();
    Case {
        workers,
        interpret_delay,
        views: Vec::new(),
        steps: vec![
            Step::Batch {
                provider: 0,
                changes,
                seq: Seq::Next,
            },
            Step::StartView(ViewSpec {
                kind: Kind::Flat,
                provider: 0,
                template,
            }),
            Step::Pause { interprets },
            change,
        ],
    }
}

/// The interpret delay is long enough that the pause lands inside the first
/// pass on a loaded host too; later, the change only turns the case green.
fn first_pass_case() -> impl Strategy<Value = Case> {
    let change = prop_oneof![
        Just(Step::ProfileChange),
        prop_oneof![Just(320u16), Just(800), Just(1400)].prop_map(|width| Step::SetSpace {
            view: 0,
            width: Some(width)
        }),
    ];
    (
        1usize..=3,
        prop_oneof![Just(30u64), Just(60)],
        3u8..=ROWS,
        prop_oneof![Just(Template::Entity), Just(Template::Width)],
        1u8..=2,
        change,
    )
        .prop_map(|(workers, delay_ms, rows, template, interprets, change)| {
            first_pass(
                workers,
                Duration::from_millis(delay_ms),
                rows,
                template,
                interprets,
                change,
            )
        })
}

#[derive(Clone, Copy, Debug)]
enum RoundTrip {
    Space { from: Option<u16>, to: Option<u16> },
    Profile,
    Focus { from: Option<u8>, to: Option<u8> },
}

/// How long the input stays away before it returns.
#[derive(Clone, Copy, Debug)]
enum Gap {
    /// The test thread sleeps through `interprets` interprets and a half.
    Interprets(u8),
    /// It leaves and returns inside the interpret of row `row`.
    InsideRow(u8),
}

/// One view and one batch of `rows` rows, delivered before the view starts
/// (its first pass) or after (a later pass); `offset` interprets into that
/// pass the input goes from its value to another and returns after `gap`.
#[derive(Clone, Copy, Debug)]
struct RoundTripCase {
    kind: Kind,
    workers: usize,
    delay_ms: u64,
    rows: u8,
    rows_first: bool,
    input: RoundTrip,
    offset: u8,
    gap: Gap,
}

fn input_round_trip(c: RoundTripCase) -> Case {
    let changes = (0..c.rows)
        .map(|row| RowChange::Upsert {
            row,
            content: row % CONTENTS.len() as u8,
            lane: 0,
        })
        .collect();
    let batch = Step::Batch {
        provider: 0,
        changes,
        seq: Seq::Next,
    };
    let set = |width| Step::SetSpace { view: 0, width };
    let (template, start, there, back, trip) = match c.input {
        RoundTrip::Space { from, to } => (
            Template::Width,
            set(from),
            set(to),
            set(from),
            Trip::Space { view: 0, width: to },
        ),
        RoundTrip::Profile => (
            Template::Entity,
            Step::Pause { interprets: 0 },
            Step::ProfileChange,
            Step::ProfileRevert,
            Trip::Profile,
        ),
        RoundTrip::Focus { from, to } => {
            let focus = |row| Step::SetFocus { row };
            (
                Template::Entity,
                focus(from),
                focus(to),
                focus(from),
                Trip::Focus { row: to },
            )
        }
    };
    let view = Step::StartView(ViewSpec {
        kind: c.kind,
        provider: 0,
        template,
    });
    let steps = match c.gap {
        Gap::Interprets(gap) => {
            let mut steps = Vec::new();
            if c.rows_first {
                steps.push(batch.clone());
            }
            steps.extend([view, start, Step::Pause { interprets: 1 }]);
            if !c.rows_first {
                steps.push(batch);
            }
            steps.extend([
                Step::Pause {
                    interprets: c.offset,
                },
                there,
                Step::Pause { interprets: gap },
                back,
            ]);
            steps
        }
        Gap::InsideRow(row) => {
            let arm = Step::TripInsideRow { row, to: trip };
            match (c.rows_first, c.input) {
                // A view's space is set once the view exists, so its first
                // pass runs under no space and the trip leaves from there.
                (true, RoundTrip::Space { .. }) => vec![batch, arm, view, start],
                (true, _) => vec![batch, start, arm, view],
                (false, _) => vec![view, start, Step::Pause { interprets: 1 }, arm, batch],
            }
        }
    };
    Case {
        workers: c.workers,
        interpret_delay: Duration::from_millis(c.delay_ms),
        views: Vec::new(),
        steps,
    }
}

fn round_trip_input() -> impl Strategy<Value = RoundTrip> {
    let width = || prop::option::of(prop_oneof![Just(320u16), Just(800), Just(1400)]);
    let narrow = |w: Option<u16>| w.is_some_and(|w| w < NARROW_BELOW);
    // Rows 0..3 are in every drawn batch, so each focus value shows on a row.
    let focus_row = || prop::option::of(0u8..3);
    prop_oneof![
        (width(), width())
            .prop_filter("the two widths render differently", move |(a, b)| {
                narrow(*a) != narrow(*b)
            })
            .prop_map(|(from, to)| RoundTrip::Space { from, to }),
        Just(RoundTrip::Profile),
        (focus_row(), focus_row())
            .prop_filter("the focus moves", |(a, b)| a != b)
            .prop_map(|(from, to)| RoundTrip::Focus { from, to }),
    ]
}

fn round_trip_case(
    kind: impl Strategy<Value = Kind>,
    input: impl Strategy<Value = RoundTrip>,
) -> impl Strategy<Value = Case> {
    (
        kind,
        1usize..=3,
        prop_oneof![Just(0u64), Just(30), Just(60)],
        3u8..=ROWS,
        any::<bool>(),
        input,
        0u8..=1,
        // Rows 0..3 are in every drawn batch, so the trip's row is interpreted.
        prop_oneof![
            (0u8..=2).prop_map(Gap::Interprets),
            (0u8..3).prop_map(Gap::InsideRow),
        ],
    )
        .prop_map(
            |(kind, workers, delay_ms, rows, rows_first, input, offset, gap)| {
                input_round_trip(RoundTripCase {
                    kind,
                    workers,
                    delay_ms,
                    rows,
                    rows_first,
                    input,
                    offset,
                    gap,
                })
            },
        )
}

fn input_round_trip_case() -> impl Strategy<Value = Case> {
    round_trip_case(
        prop_oneof![Just(Kind::Flat), Just(Kind::Grouped)],
        round_trip_input(),
    )
}

/// Focus only: the tree driver reads the space and the profile at interpret
/// time.
fn tree_round_trip_case() -> impl Strategy<Value = Case> {
    round_trip_case(
        Just(Kind::Tree),
        round_trip_input().prop_filter("a tree view takes the focus only", |input| {
            matches!(input, RoundTrip::Focus { .. })
        }),
    )
}

/// Runs every case, so one red case does not hide the others.
fn run_found(found: &[Case]) {
    let failures: Vec<String> = found
        .iter()
        .enumerate()
        .filter_map(|(i, case)| run_case(case).err().map(|e| format!("case {i}: {e}")))
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn case_of(views: Vec<ViewSpec>, steps: Vec<Step>) -> Case {
    Case {
        workers: 1,
        interpret_delay: Duration::ZERO,
        views,
        steps,
    }
}

/// Cases the generator found, run through the same property.
#[test]
fn every_owed_driver_settles_on_found_cases() {
    let found = [
        case_of(
            one_flat(Template::Content),
            vec![
                Step::StartView(ViewSpec {
                    kind: Kind::Flat,
                    provider: 0,
                    template: Template::Entity,
                }),
                Step::HoldWorkers,
                upsert(0, 0, 0),
                Step::ReleaseWorkers,
                Step::ProfileChange,
            ],
        ),
        case_of(
            one_flat(Template::Content),
            vec![
                Step::HoldWorkers,
                Step::SetSpace {
                    view: 0,
                    width: Some(320),
                },
                Step::SetSpace {
                    view: 0,
                    width: None,
                },
            ],
        ),
        first_pass(
            1,
            Duration::from_millis(60),
            3,
            Template::Entity,
            1,
            Step::ProfileChange,
        ),
        first_pass(
            1,
            Duration::from_millis(60),
            3,
            Template::Width,
            1,
            Step::SetSpace {
                view: 0,
                width: Some(320),
            },
        ),
        input_round_trip(RoundTripCase {
            kind: Kind::Flat,
            workers: 1,
            delay_ms: 30,
            rows: 3,
            rows_first: false,
            input: RoundTrip::Space {
                from: Some(800),
                to: Some(320),
            },
            offset: 0,
            gap: Gap::Interprets(1),
        }),
        input_round_trip(RoundTripCase {
            kind: Kind::Flat,
            workers: 1,
            delay_ms: 30,
            rows: 3,
            rows_first: false,
            input: RoundTrip::Profile,
            offset: 0,
            gap: Gap::Interprets(1),
        }),
        input_round_trip(RoundTripCase {
            kind: Kind::Flat,
            workers: 1,
            delay_ms: 30,
            rows: 3,
            rows_first: true,
            input: RoundTrip::Profile,
            offset: 0,
            gap: Gap::Interprets(1),
        }),
        input_round_trip(RoundTripCase {
            kind: Kind::Flat,
            workers: 1,
            delay_ms: 30,
            rows: 3,
            rows_first: false,
            input: RoundTrip::Focus {
                from: Some(0),
                to: Some(1),
            },
            offset: 0,
            gap: Gap::Interprets(1),
        }),
        input_round_trip(RoundTripCase {
            kind: Kind::Flat,
            workers: 1,
            delay_ms: 30,
            rows: 4,
            rows_first: true,
            input: RoundTrip::Profile,
            offset: 0,
            gap: Gap::Interprets(1),
        }),
        input_round_trip(RoundTripCase {
            kind: Kind::Flat,
            workers: 2,
            delay_ms: 30,
            rows: 4,
            rows_first: true,
            input: RoundTrip::Focus {
                from: Some(0),
                to: Some(1),
            },
            offset: 0,
            gap: Gap::Interprets(1),
        }),
        input_round_trip(RoundTripCase {
            kind: Kind::Flat,
            workers: 1,
            delay_ms: 0,
            rows: 3,
            rows_first: false,
            input: RoundTrip::Focus {
                from: None,
                to: Some(0),
            },
            offset: 0,
            gap: Gap::InsideRow(0),
        }),
        input_round_trip(RoundTripCase {
            kind: Kind::Tree,
            workers: 1,
            delay_ms: 0,
            rows: 3,
            rows_first: false,
            input: RoundTrip::Focus {
                from: None,
                to: Some(0),
            },
            offset: 0,
            gap: Gap::InsideRow(0),
        }),
        case_of(
            vec![ViewSpec {
                kind: Kind::Grouped,
                provider: 0,
                template: Template::Width,
            }],
            vec![
                upsert(0, 0, 0),
                Step::SetSpace {
                    view: 0,
                    width: Some(320),
                },
            ],
        ),
        case_of(
            vec![ViewSpec {
                kind: Kind::Grouped,
                provider: 0,
                template: Template::Width,
            }],
            vec![
                upsert(0, 0, 0),
                Step::HoldWorkers,
                Step::SetSpace {
                    view: 0,
                    width: Some(320),
                },
                Step::ReleaseWorkers,
            ],
        ),
        // A board under a profile edit, held and free.
        case_of(
            vec![ViewSpec {
                kind: Kind::Grouped,
                provider: 0,
                template: Template::Entity,
            }],
            vec![upsert(0, 0, 0), Step::HoldWorkers, Step::ProfileChange],
        ),
        case_of(
            vec![ViewSpec {
                kind: Kind::Grouped,
                provider: 0,
                template: Template::Entity,
            }],
            vec![
                upsert(0, 1, 0),
                Step::HoldWorkers,
                Step::ReleaseWorkers,
                Step::ProfileChange,
            ],
        ),
        // A board whose focused card changes.
        case_of(
            vec![ViewSpec {
                kind: Kind::Grouped,
                provider: 0,
                template: Template::Entity,
            }],
            vec![
                upsert(0, 1, 0),
                upsert(1, 2, 1),
                Step::SetFocus { row: Some(0) },
                Step::HoldWorkers,
                Step::ReleaseWorkers,
                Step::SetFocus { row: Some(1) },
            ],
        ),
        // A board with no card owes nothing after a profile edit.
        case_of(
            vec![ViewSpec {
                kind: Kind::Grouped,
                provider: 0,
                template: Template::Entity,
            }],
            vec![Step::HoldWorkers, Step::ProfileChange],
        ),
        // A row change and a profile edit at one time.
        case_of(
            vec![ViewSpec {
                kind: Kind::Grouped,
                provider: 0,
                template: Template::Entity,
            }],
            vec![
                upsert(0, 1, 0),
                Step::HoldWorkers,
                upsert(0, 2, 1),
                Step::ProfileChange,
            ],
        ),
        case_of(
            vec![ViewSpec {
                kind: Kind::Grouped,
                provider: 0,
                template: Template::Width,
            }],
            vec![
                upsert(0, 0, 0),
                Step::HoldWorkers,
                Step::ReleaseWorkers,
                Step::SetSpace {
                    view: 0,
                    width: Some(320),
                },
            ],
        ),
        // A profile edit while a card is interpreted.
        input_round_trip(RoundTripCase {
            kind: Kind::Grouped,
            workers: 1,
            delay_ms: 0,
            rows: 3,
            rows_first: true,
            input: RoundTrip::Profile,
            offset: 0,
            gap: Gap::InsideRow(1),
        }),
        // The focus leaves and returns while a card is interpreted.
        input_round_trip(RoundTripCase {
            kind: Kind::Grouped,
            workers: 1,
            delay_ms: 0,
            rows: 3,
            rows_first: true,
            input: RoundTrip::Focus {
                from: Some(0),
                to: Some(1),
            },
            offset: 0,
            gap: Gap::InsideRow(1),
        }),
    ];
    run_found(&found);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        // A stuck driver costs a quiet deadline per shrink step; report within the test timeout.
        max_shrink_time: 60_000,
        ..ProptestConfig::default()
    })]

    #[test]
    fn every_owed_driver_settles_and_an_empty_watermark_means_the_rows_are_shown(case in case()) {
        run_case(&case).map_err(TestCaseError::fail)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn an_input_change_inside_a_first_interpret_pass_is_owed_until_shown(case in first_pass_case()) {
        run_case(&case).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn an_input_that_returns_to_its_value_inside_an_interpret_pass_is_owed_until_shown(case in input_round_trip_case()) {
        run_case(&case).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn an_input_that_returns_to_its_value_under_a_tree_view_is_owed_until_shown(case in tree_round_trip_case()) {
        run_case(&case).map_err(TestCaseError::fail)?;
    }
}

/// A view whose focus moves between settled frames: each move shows on the row
/// that lost the focus and on the row that gained it, and every other row keeps
/// the text that is typed into it.
fn focus_moves(kind: Kind, workers: usize, rows: u8, moves: Vec<Option<u8>>) -> Case {
    let steps = (0..rows)
        .map(|r| upsert(r, r % CONTENTS.len() as u8, r % LANES.len() as u8))
        .chain(moves.into_iter().map(|row| Step::TypeThenFocus { row }))
        .collect();
    Case {
        workers,
        interpret_delay: Duration::ZERO,
        views: vec![ViewSpec {
            kind,
            provider: 0,
            template: Template::Compose,
        }],
        steps,
    }
}

fn focus_moves_case() -> impl Strategy<Value = Case> {
    (
        prop_oneof![Just(Kind::Grouped), Just(Kind::Tree)],
        1usize..=3,
        3u8..=ROWS,
        prop::collection::vec(prop::option::of(0u8..3), 2..=4),
    )
        .prop_map(|(kind, workers, rows, moves)| focus_moves(kind, workers, rows, moves))
}

#[test]
fn a_settled_focus_move_rebuilds_only_the_rows_it_flips() {
    run_found(
        &[Kind::Tree, Kind::Grouped].map(|kind| focus_moves(kind, 1, 3, vec![Some(0), Some(1)])),
    );
    TestRunner::new(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&focus_moves_case(), |case| {
        run_case(&case).map_err(TestCaseError::fail)
    })
    .unwrap();
}

/// An open tree whose rows are written, focused and typed into between profile
/// edits.
fn tree_under_profile_edits(workers: usize, rows: u8, edits: Vec<Step>) -> Case {
    let mut case = focus_moves(Kind::Tree, workers, rows, Vec::new());
    case.steps.extend(edits);
    case
}

fn tree_under_profile_edits_case() -> impl Strategy<Value = Case> {
    let edit = prop_oneof![
        3 => Just(Step::TypeThenProfile),
        1 => prop::option::of(0u8..3).prop_map(|row| Step::TypeThenFocus { row }),
        1 => (0u8..ROWS, 0..CONTENTS.len() as u8).prop_map(|(row, content)| upsert(row, content, 0)),
    ];
    (1usize..=3, 1u8..=ROWS, prop::collection::vec(edit, 1..=5))
        .prop_map(|(workers, rows, edits)| tree_under_profile_edits(workers, rows, edits))
}

#[test]
fn a_profile_edit_keeps_the_text_typed_into_an_open_tree() {
    run_found(&[
        tree_under_profile_edits(1, 1, vec![Step::TypeThenProfile]),
        tree_under_profile_edits(
            1,
            3,
            vec![Step::TypeThenFocus { row: Some(0) }, Step::TypeThenProfile],
        ),
    ]);
    TestRunner::new(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&tree_under_profile_edits_case(), |case| {
        run_case(&case).map_err(TestCaseError::fail)
    })
    .unwrap();
}

// ── Partitioned views ───────────────────────────────────────────────────

/// One `columns` child: its layout hint and the width below which it reads
/// "narrow".
#[derive(Clone, Copy, Debug)]
struct Column {
    hint: LayoutHint,
    narrow_below: u16,
}

impl Column {
    fn expr(self, index: usize) -> RenderExpr {
        let literal = |text: String| {
            text_of(RenderExpr::Literal {
                value: Value::String(text),
            })
        };
        call(
            "if_space",
            vec![
                RenderExpr::Literal {
                    value: Value::Float(f64::from(self.narrow_below)),
                },
                literal(format!("{index} narrow")),
                literal(format!("{index} wide")),
            ],
        )
    }
}

/// The texts the columns show for a parent `width`: the partition rule of
/// `columns` (fixed widths first, flex weights share the rest after the gaps
/// between the children that take space).
fn column_texts(columns: &[Column], gap: f32, width: Option<u16>) -> Vec<String> {
    let widths: Vec<Option<f32>> = match width {
        None => vec![None; columns.len()],
        Some(width) => {
            let takes_space = columns
                .iter()
                .filter(|c| !matches!(c.hint, LayoutHint::Fixed { px } if px == 0.0))
                .count();
            let gaps = gap * takes_space.saturating_sub(1) as f32;
            let fixed: f32 = columns.iter().filter_map(|c| c.hint.fixed_px()).sum();
            let weights: f32 = columns.iter().filter_map(|c| c.hint.flex_weight()).sum();
            let remaining = (f32::from(width) - fixed - gaps).max(0.0);
            columns
                .iter()
                .map(|c| match c.hint {
                    LayoutHint::Flex { weight } => Some(remaining * weight / weights),
                    LayoutHint::Fixed { px } => Some(px),
                    other => unreachable!("the generator draws no {other:?}"),
                })
                .collect()
        }
    };
    columns
        .iter()
        .zip(widths)
        .enumerate()
        .map(|(i, (c, w))| match w {
            Some(w) if w < f32::from(c.narrow_below) => format!("{i} narrow"),
            _ => format!("{i} wide"),
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
struct Resize {
    width: Option<u16>,
    /// Every tokio worker is held from before the write until the check that
    /// the watermark owes it.
    held: bool,
}

#[derive(Clone, Debug)]
struct PartitionedCase {
    workers: usize,
    interpret_delay: Duration,
    gap: f32,
    columns: Vec<Column>,
    initial: Option<u16>,
    resizes: Vec<Resize>,
}

fn column() -> impl Strategy<Value = Column> {
    (
        prop_oneof![
            prop::sample::select(vec![0.0f32, 40.0, 150.0]).prop_map(|px| LayoutHint::Fixed { px }),
            prop::sample::select(vec![1.0f32, 2.0]).prop_map(|weight| LayoutHint::Flex { weight }),
        ],
        prop::sample::select(vec![60u16, 200, 500]),
    )
        .prop_map(|(hint, narrow_below)| Column { hint, narrow_below })
}

fn partition_width() -> impl Strategy<Value = Option<u16>> {
    prop::option::of(prop::sample::select(vec![120u16, 300, 700, 1400]))
}

fn partitioned_case() -> impl Strategy<Value = PartitionedCase> {
    (
        1usize..=2,
        0u64..=3,
        prop::sample::select(vec![0.0f32, 16.0]),
        prop::collection::vec(column(), 1..=4),
        partition_width(),
        prop::collection::vec(
            (partition_width(), any::<bool>()).prop_map(|(width, held)| Resize { width, held }),
            1..=5,
        ),
    )
        .prop_map(
            |(workers, delay_ms, gap, columns, initial, resizes)| PartitionedCase {
                workers,
                interpret_delay: Duration::from_millis(delay_ms),
                gap,
                columns,
                initial,
                resizes,
            },
        )
}

/// Each resize of a started partitioned view: while the driver cannot run,
/// the watermark owes the new space; once `owed()` empties, the columns show
/// the partition for it, and the next turn of every worker replaces nothing.
fn run_partitioned(case: &PartitionedCase) -> Result<(), String> {
    let carrier = Case {
        workers: case.workers,
        interpret_delay: case.interpret_delay,
        views: Vec::new(),
        steps: Vec::new(),
    };
    let mut run = Run::new(&carrier);
    let services: Arc<dyn BuilderServices> = Arc::new(run.services.clone());
    let config: Vec<(RenderExpr, LayoutHint)> = case
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.expr(i), c.hint))
        .collect();
    let initial_texts = column_texts(&case.columns, case.gap, case.initial);
    let initial_items = config
        .iter()
        .zip(&initial_texts)
        .map(|((_, _), text)| {
            services.interpret(
                &text_of(RenderExpr::Literal {
                    value: Value::String(text.clone()),
                }),
                &RenderContext::default(),
            )
        })
        .collect();
    let view = ReactiveView::new_partitioned_static(
        initial_items,
        config,
        case.gap,
        case.initial.map(space),
        CollectionVariant::from_name("columns", case.gap)
            .expect("`columns` is a registered layout"),
    );
    view.start(services, run.rt.handle());
    let shown = |view: &ReactiveView| -> Vec<String> {
        view.items
            .lock_ref()
            .iter()
            .flat_map(|c| texts(c))
            .collect()
    };
    let mut width = case.initial;
    for (i, resize) in case.resizes.iter().enumerate() {
        let when = format!("resize {i} {resize:?}");
        if resize.held {
            run.hold = Some(Hold::all_workers(&run.rt, run.workers));
        }
        let changed = resize.width != width;
        width = resize.width;
        view.set_space(width.map(space));
        if resize.held && changed && run.services.watermark.owed().is_empty() {
            return Err(format!(
                "{when}: the space changed while no worker can rebuild the columns, \
                 yet owed() is empty"
            ));
        }
        run.hold = None;
        run.settled(&when)?;
        let expected = column_texts(&case.columns, case.gap, width);
        let settled = shown(&view);
        if settled != expected {
            return Err(format!(
                "{when}: owed() is empty, but the columns show {settled:?}, not {expected:?}"
            ));
        }
        let items: Vec<*const ReactiveViewModel> =
            view.items.lock_ref().iter().map(Arc::as_ptr).collect();
        drop(Hold::all_workers(&run.rt, run.workers));
        let after: Vec<*const ReactiveViewModel> =
            view.items.lock_ref().iter().map(Arc::as_ptr).collect();
        if after != items {
            return Err(format!(
                "{when}: the columns were replaced after owed() emptied: now {:?}",
                shown(&view)
            ));
        }
    }
    Ok(())
}

/// A case the generator found.
fn found_partitioned_case() -> PartitionedCase {
    let flex = |weight| Column {
        hint: LayoutHint::Flex { weight },
        narrow_below: 500,
    };
    let overlay = Column {
        hint: LayoutHint::Fixed { px: 0.0 },
        narrow_below: 200,
    };
    let resize = |width, held| Resize {
        width: Some(width),
        held,
    };
    PartitionedCase {
        workers: 1,
        interpret_delay: Duration::ZERO,
        gap: 16.0,
        columns: vec![flex(1.0), overlay, flex(2.0), overlay],
        initial: None,
        resizes: vec![resize(1400, false), resize(700, true), resize(300, false)],
    }
}

#[test]
fn a_partitioned_view_settles_on_each_resize() {
    let settles = |case: &PartitionedCase| {
        eprintln!("{case:?}");
        run_partitioned(case).inspect_err(|e| eprintln!("red: {e}"))
    };
    settles(&found_partitioned_case()).unwrap();
    TestRunner::new(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&partitioned_case(), |case| {
        settles(&case).map_err(TestCaseError::fail)
    })
    .unwrap();
}

/// What comes in one engine batch of a view that sorts by `weight`.
#[derive(Clone, Copy, Debug)]
enum InBatch {
    /// A row arrives or changes; `None`: it does not have the column.
    Row(u8, Option<i64>),
    /// The profiles are published again between two rows.
    Profiles,
}

fn in_batch() -> impl Strategy<Value = InBatch> {
    prop_oneof![
        4 => (0..ROWS, prop::option::of(0i64..3)).prop_map(|(row, weight)| InBatch::Row(row, weight)),
        1 => Just(InBatch::Profiles),
    ]
}

/// How many warnings came that a view sorts by a column no row has.
#[derive(Clone, Default)]
struct UnknownColumns(Arc<std::sync::atomic::AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for UnknownColumns {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Message(bool);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0 |= field.name() == "message"
                    && format!("{value:?}").contains("sorts by a column that no row has");
            }
        }
        let mut message = Message(false);
        event.record(&mut message);
        if message.0 {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// One thread, and every task runs until it waits after each part of a batch:
/// so each part is seen by the drivers, in each run.
fn run_whole_batches(batches: &[Vec<InBatch>]) -> Result<(), String> {
    use tracing_subscriber::layer::SubscriberExt as _;
    async fn all_tasks_wait() {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
    }
    static CASES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let case = CASES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let warnings = UnknownColumns::default();
    let _capture =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(warnings.clone()));
    let warned = || warnings.0.load(std::sync::atomic::Ordering::SeqCst);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let services = WatchedServices::new(Duration::ZERO, rt.handle());
    let rows = Arc::new(ReactiveRenderedRows::labeled(format!(
        "whole batches {case}"
    )));
    rows.set_generation(1);
    let view = ReactiveView::new_collection(
        CollectionConfig {
            layout: CollectionVariant::from_name("list", 0.0).expect("`list` is registered"),
            item_template: text_of(content_column()),
            sort_key: Some(holon_api::render_eval::SortKey::parse("weight").expect("a sort key")),
            virtual_child: None,
            rules: Vec::new(),
            context_root_id: None,
        },
        rows.clone(),
        None,
        None,
    );
    rt.block_on(async {
        view.start(Arc::new(services.clone()), rt.handle());
        all_tasks_wait().await;
        let mut model: BTreeMap<u8, Option<i64>> = BTreeMap::new();
        let mut asked = 0;
        for (n, batch) in batches.iter().enumerate() {
            rows.begin_batch();
            for part in batch {
                match *part {
                    InBatch::Row(row, weight) => {
                        let mut data: DataRow = HashMap::from([
                            ("id".to_string(), Value::String(row_id(row))),
                            ("content".to_string(), Value::String("x".to_string())),
                        ]);
                        data.extend(weight.map(|w| ("weight".to_string(), Value::Integer(w))));
                        let data = EnrichedRow::from_raw(data, |_| HashMap::new());
                        let change = match model.insert(row, weight) {
                            Some(_) => Change::Updated {
                                id: row_id(row),
                                data,
                                origin: remote(),
                            },
                            None => Change::Created {
                                data,
                                origin: remote(),
                            },
                        };
                        rows.apply_change(change, 1);
                    }
                    InBatch::Profiles => {
                        services.profiles.set(Arc::new(ProfileCache::empty()));
                    }
                }
                all_tasks_wait().await;
                if warned() != asked {
                    return Err(format!("batch {n}: warned at {part:?}, before its end"));
                }
            }
            rows.delivered(n as u64 + 1);
            all_tasks_wait().await;
            if !model.is_empty() && model.values().all(Option::is_none) {
                asked = 1;
            }
            let owed = services.watermark.owed();
            if warned() != asked || !owed.is_empty() {
                return Err(format!(
                    "after batch {n}, rows {model:?}: {} warnings, asked for {asked}; owed: \
                     {owed:?}",
                    warned()
                ));
            }
        }
        Ok(())
    })
}

/// The rows of a batch come one by one, so a part of it can lack a column that
/// the batch has.
#[test]
fn a_sort_column_is_judged_on_whole_batches() {
    use InBatch::Profiles;
    use InBatch::Row;
    for fixed in [
        vec![vec![Row(0, None), Row(1, Some(1))]],
        vec![vec![Row(0, None), Profiles, Row(1, Some(1))]],
        vec![vec![Row(0, Some(1))], vec![Row(0, None), Row(1, Some(1))]],
        vec![vec![], vec![Row(0, None)], vec![Row(0, Some(1))]],
    ] {
        run_whole_batches(&fixed).unwrap_or_else(|e| panic!("fixed case {fixed:?}: {e}"));
    }
    TestRunner::new(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(
        &prop::collection::vec(prop::collection::vec(in_batch(), 0..5), 1..5),
        |batches| run_whole_batches(&batches).map_err(TestCaseError::fail),
    )
    .unwrap();
}
