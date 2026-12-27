//! Persistent reactive ViewModel — the primary representation for all
//! frontends.
//!
//! Each node owns reactive inputs (`Mutable<RenderExpr>`,
//! `Mutable<Arc<DataRow>>`) and self-interprets when any input changes. Changes
//! push DOWN the tree — no external tree walks, no reconciliation.
//!
//! ```text
//! (expr, data) → interpret → display → frontend subscribes
//!                  ↓
//!            children receive push-down updates
//! ```

use std::collections::HashMap;
use std::sync::Arc;

use futures_signals::signal::Mutable;
use futures_signals::signal::ReadOnlyMutable;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::RowId;
use holon_api::Value;
use holon_api::effect_id::ComposeId;
use holon_api::render_types::OperationWiring;
use holon_api::render_types::RenderExpr;
use holon_api::widget_spec::DataRow;

use crate::input_trigger::InputTrigger;
use crate::render_context::LayoutHint;
use crate::view_model::DrawerMode;
use crate::view_model::LazyChildren;
use crate::view_model::ViewKind;
use crate::view_model::ViewModel;
use crate::view_model::naming_the_builder;

/// Self-interpretation function stored on each node.
///
/// Takes `(expr, data)` and returns the recomputed props. Captured by the
/// collection driver at node-creation time — it closes over `BuilderServices`
/// and the current container-query `Mutable<Option<AvailableSpace>>`, so the
/// node can recompute its own props when data (or later, expr) changes without
/// the driver having to call `services.interpret()`.
pub type InterpretFn = Arc<
    dyn Fn(&RenderExpr, &Arc<DataRow>) -> Result<HashMap<String, Value>, NotAPropsUpdate>
        + Send
        + Sync,
>;

/// The expression renders this row as an error node, which props on the
/// existing node cannot express: the node must be re-interpreted whole.
#[derive(Debug)]
pub struct NotAPropsUpdate {
    /// What the error node says.
    pub reason: String,
}

impl NotAPropsUpdate {
    pub fn because(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

// ── CollectionData (builder-time helper) ───────────────────────────────

/// Builder-time helper for the `widget_builder!` macro's Collection extraction.
/// NOT part of the persistent node structure — just plumbing between the
/// macro's extraction code and the manual builder body.
pub enum CollectionData {
    Streaming {
        item_template: RenderExpr,
        data_source: std::sync::Arc<dyn holon_api::ReactiveRowProvider>,
        sort_key: Option<holon_api::render_eval::SortKey>,
        /// Optional `rules:` arg parsed by the macro and threaded through to
        /// the streaming driver, which evaluates each rule's predicate per
        /// row and merges matching `override` maps into the row's
        /// `ctx.flags`. Empty = no rules: arg supplied; pipeline applies
        /// no overrides.
        ///
        /// Streaming rules currently see only the row's own columns —
        /// position/count/is_first/is_last (knowable for `Static` rows)
        /// are NOT injected because the driver receives rows incrementally
        /// via `VecDiff` and the collection size shifts with each event.
        rules: Vec<holon_api::render_types::RuleSpec>,
    },
    Static {
        items: Vec<ReactiveViewModel>,
        /// The order of `items`, when they are rows.
        sort_key: Option<holon_api::render_eval::SortKey>,
    },
}

impl CollectionData {
    pub fn into_static_items(self) -> Vec<ReactiveViewModel> {
        match self {
            Self::Static { items, .. } => items,
            Self::Streaming { .. } => panic!(
                "CollectionData::into_static_items called on a Streaming variant — this builder \
                 does not support streaming collections."
            ),
        }
    }
}

// ── CollectionVariant ──────────────────────────────────────────────────

/// Layout descriptor for a collection-shaped widget.
///
/// Carries the registered `LayoutSpec` (driving the streaming runtime's
/// flat/hierarchical decision and surfacing the layout's name) plus the `gap`
/// the call site stated. New layouts register without touching shared infra;
/// see `crate::collection_layout` for the registry.
#[derive(Clone, Debug, PartialEq)]
pub struct CollectionVariant {
    pub spec: crate::collection_layout::LayoutSpec,
    /// The `gap:` the call site stated, in px; `None` when it stated none.
    /// Renderers draw [`Self::gap_at`].
    pub gap: Option<f32>,
    /// How the items are laid along the container's main axis.
    pub flow: ItemFlow,
}

/// How a collection lays its items out.
///
/// One value rather than a `horizontal` flag beside a `wrap` flag: wrapping is
/// only a question for items placed side by side — a stacked collection already
/// gives every item its own line — so the pair `(horizontal: false, wrap:
/// true)` is a state that must not be representable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ItemFlow {
    /// Stacked full-width, one item per line. A page tree, an outline, a feed.
    #[default]
    Stacked,
    /// Side by side on one baseline, whatever the container's width. An
    /// integration row's operation buttons read as belonging to their row
    /// because they share it.
    Row,
    /// Side by side, continuing on a new line when the line is full. What a
    /// container whose item count is not fixed needs: the Settings Setup
    /// column holds one button per operation the entity advertises, and no
    /// column width covers every count.
    WrappingRow,
}

impl ItemFlow {
    /// The flow a call site of `widget` named, from the `horizontal:` and
    /// `wrap:` values the interpreter resolved — `None` for a keyword the call
    /// site did not name.
    ///
    /// Every value that is not understood is refused, including one of the
    /// wrong TYPE: downstream cannot tell a dropped keyword from an absent one,
    /// so quietly taking the default would lay the collection out the other
    /// way and say nothing.
    pub fn parse(
        widget: &str,
        horizontal: Option<&Value>,
        wrap: Option<&Value>,
    ) -> Result<Self, String> {
        let horizontal = match horizontal {
            None => false,
            Some(Value::Boolean(b)) => *b,
            Some(other) => {
                return Err(format!(
                    "{widget}(#{{horizontal: …}}) takes a boolean, and this call site gave \
                     {other:?}. Use `true` or `false` (the default)."
                ));
            }
        };
        let Some(wrap) = wrap else {
            return Ok(if horizontal { Self::Row } else { Self::Stacked });
        };
        let Some(keyword) = wrap.as_string() else {
            return Err(format!(
                "{widget}(#{{wrap: …}}) takes a keyword, and this call site gave {wrap:?}. Use \
                 \"wrap\" or \"nowrap\" (the default)."
            ));
        };
        if !horizontal {
            return Err(format!(
                "{widget}(#{{wrap: {keyword:?}}}) without `horizontal: true` names nothing: a \
                 stacked collection already gives every item its own line."
            ));
        }
        match keyword {
            "wrap" => Ok(Self::WrappingRow),
            "nowrap" => Ok(Self::Row),
            other => Err(format!(
                "{widget}(#{{wrap: {other:?}}}) names no wrapping mode. Use \"wrap\" or \
                 \"nowrap\" (the default)."
            )),
        }
    }

    /// Are the items placed side by side rather than stacked?
    pub fn is_horizontal(self) -> bool {
        matches!(self, Self::Row | Self::WrappingRow)
    }
}

impl CollectionVariant {
    /// The registered `layout` as a call site of `widget` names it: its
    /// `gap:`, `horizontal:` and `wrap:`, as the interpreter resolved them
    /// against the row. The ONE parse of a collection's layout keywords — the
    /// first paint and a view-mode click both build through it.
    pub fn parse(
        widget: &str,
        layout: &str,
        named: &HashMap<String, Value>,
    ) -> Result<Self, String> {
        let spec = crate::collection_layout::lookup_layout(layout)
            .unwrap_or_else(|| panic!("`{layout}` is a registered layout"));
        let gap = parse_gap(widget, named.get("gap"))?;
        let flow_keyword = ["horizontal", "wrap"]
            .into_iter()
            .find(|k| named.contains_key(*k));
        if let Some(keyword) = flow_keyword.filter(|_| !spec.flows) {
            return Err(format!(
                "{widget}(#{{{keyword}: …}}): a `{layout}` lays its items out one way only; it \
                 takes no `horizontal:` or `wrap:`."
            ));
        }
        let flow = ItemFlow::parse(widget, named.get("horizontal"), named.get("wrap"))?;
        Ok(Self { spec, gap, flow })
    }

    /// The space (px) between two items in a window `window_width` px wide:
    /// the stated `gap:`, else the layout's default for that width.
    pub fn gap_at(&self, window_width: Option<f32>) -> f32 {
        self.gap
            .unwrap_or_else(|| self.spec.default_gap_at(window_width))
    }

    pub fn new(spec: crate::collection_layout::LayoutSpec, gap: f32) -> Self {
        Self {
            spec,
            gap: Some(gap),
            flow: ItemFlow::Stacked,
        }
    }

    /// Look up a registered layout by name and pair it with a stated gap, or
    /// with `None` for the layout's default. `None` when the name isn't
    /// registered.
    pub fn from_name(name: &str, gap: impl Into<Option<f32>>) -> Option<Self> {
        crate::collection_layout::lookup_layout(name).map(|spec| Self {
            spec,
            gap: gap.into(),
            flow: ItemFlow::Stacked,
        })
    }

    /// Builtin convenience constructors. Each one panics if the named
    /// layout isn't registered — only callable for layouts the registry
    /// is guaranteed to contain (e.g. `list`, `tree`, …) at startup.
    fn builtin(name: &'static str, gap: f32) -> Self {
        Self::from_name(name, gap)
            .unwrap_or_else(|| panic!("`{name}` layout is registered as a builtin"))
    }

    pub fn tree() -> Self {
        Self::builtin("tree", 0.0)
    }
    pub fn outline() -> Self {
        Self::builtin("outline", 0.0)
    }
    pub fn table() -> Self {
        Self::builtin("table", 0.0)
    }
    pub fn list(gap: f32) -> Self {
        Self::builtin("list", gap)
    }
    pub fn columns(gap: f32) -> Self {
        Self::builtin("columns", gap)
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    pub fn shape(&self) -> crate::collection_layout::LayoutShape {
        self.spec.shape
    }

    pub fn is_hierarchical(&self) -> bool {
        matches!(
            self.spec.shape,
            crate::collection_layout::LayoutShape::Hierarchical
        )
    }
}

/// The `gap:` a call site of `widget` named, in pixels, or `None` when it named
/// none. A value of the wrong type is refused rather than taken for no `gap:`.
fn parse_gap(widget: &str, gap: Option<&Value>) -> Result<Option<f32>, String> {
    match gap {
        None => Ok(None),
        Some(Value::Float(f)) => Ok(Some(*f as f32)),
        Some(Value::Integer(i)) => Ok(Some(*i as f32)),
        Some(other) => Err(format!(
            "{widget}(#{{gap: …}}) takes a number, and this call site gave {other:?}."
        )),
    }
}

/// A `view_mode_switcher` node's props, slot and build context: what a click
/// on its bar needs.
#[derive(Clone)]
pub struct ViewModeSwitch {
    props: Mutable<HashMap<String, Value>>,
    slot: Mutable<Arc<ReactiveViewModel>>,
    ctx: crate::render_context::RenderContext,
}

/// One entry of a `view_mode_switcher`'s `modes:` list.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewMode {
    pub name: String,
    pub icon: String,
}

/// A `view_mode_switcher`'s `modes:` JSON: a list of `{name, icon}` maps.
pub fn parse_view_modes(json: &str) -> Result<Vec<ViewMode>, String> {
    serde_json::from_str(json).map_err(|e| {
        format!("`modes:` must be a JSON list of {{\"name\", \"icon\"}} maps, got {json:?}: {e}")
    })
}

impl ViewModeSwitch {
    /// Switch to mode `mode`, built from the `tmpl_mode_*` prop the builder
    /// stored for it. A mode with no usable template draws an error node in
    /// the slot. The mode the slot already draws stays as it is.
    pub fn switch_mode(&self, mode: &str, services: &Arc<dyn crate::reactive::BuilderServices>) {
        let active = self.props.lock_ref().get("active_mode").cloned();
        if active == Some(Value::String(mode.to_string())) {
            return;
        }
        match self.mode_template(mode) {
            Ok(template) => self.switch(mode, &template, services),
            Err(message) => {
                let refused = ReactiveViewModel::error("view_mode_switcher", message);
                mark_active_mode(&mut self.props.lock_mut(), mode, &refused);
                self.slot.set(Arc::new(refused));
            }
        }
    }

    fn mode_template(&self, mode: &str) -> Result<RenderExpr, String> {
        let key = format!("tmpl_mode_{mode}");
        let json = match self.props.lock_ref().get(&key) {
            Some(Value::String(json)) => json.clone(),
            other => {
                return Err(format!(
                    "mode `{mode}` has no template: `{key}` is {other:?}"
                ));
            }
        };
        let template: RenderExpr = serde_json::from_str(&json)
            .map_err(|e| format!("mode `{mode}`'s template does not decode: {e}"))?;
        holon_api::render_dsl::validate_render_expr(&template)
            .map_err(|e| format!("mode `{mode}`'s template: {e}"))?;
        Ok(template)
    }

    /// Switch to mode `mode`. Its `template` is built exactly as the first
    /// paint builds it, so the click and the first paint give one answer for
    /// one source.
    fn switch(
        &self,
        mode: &str,
        template: &RenderExpr,
        services: &Arc<dyn crate::reactive::BuilderServices>,
    ) {
        let built = services.interpret(template, &self.ctx);
        mark_active_mode(&mut self.props.lock_mut(), mode, &built);
        crate::reactive_view::start_reactive_views(&built, services, &services.runtime_handle());
        self.slot.set(Arc::new(built));
    }
}

/// A `view_mode_switcher`'s bar marks `mode` active only while its slot draws
/// that mode; over an error node no mode is active.
pub fn mark_active_mode(props: &mut HashMap<String, Value>, mode: &str, slot: &ReactiveViewModel) {
    if slot.is_error() {
        props.remove("active_mode");
    } else {
        props.insert("active_mode".to_string(), Value::String(mode.to_string()));
    }
}

/// Extract the `item_template` (or `item`) named arg from a collection
/// expression.
pub fn extract_item_template(collection_expr: &RenderExpr) -> Option<RenderExpr> {
    match collection_expr {
        RenderExpr::FunctionCall { args, .. } => args
            .iter()
            .find(|a| {
                a.name.as_deref() == Some("item_template") || a.name.as_deref() == Some("item")
            })
            .map(|a| a.value.clone()),
        _ => None,
    }
}

// ── ReactiveSlot ───────────────────────────────────────────────────────

/// Reactive content slot — content changes over time.
///
/// Used by `LiveBlock`, `LiveQuery`, and `ViewModeSwitcher` to hold content
/// that is populated asynchronously. The frontend subscribes to the `Mutable`
/// and re-renders when content changes.
pub struct ReactiveSlot {
    pub content: Mutable<Arc<ReactiveViewModel>>,
}

impl ReactiveSlot {
    pub fn new(content: ReactiveViewModel) -> Self {
        Self {
            content: Mutable::new(Arc::new(content)),
        }
    }

    pub fn empty() -> Self {
        Self::new(ReactiveViewModel::empty())
    }

    pub fn snapshot(&self) -> ViewModel {
        self.content.lock_ref().snapshot()
    }

    pub fn snapshot_resolved(&self, resolve_block: &dyn Fn(&EntityUri) -> ViewModel) -> ViewModel {
        self.content.lock_ref().snapshot_resolved(resolve_block)
    }
}

// ── LazyReactiveSlot ───────────────────────────────────────────────────

/// Deferred reactive content — built on demand the first time `gate` is true.
///
/// Sibling of `ReactiveSlot`. Used by widgets that should not pay the cost of
/// materialising their content until a user-controlled gate opens
/// (expand_toggle's `expanded`, tabs' "this tab is active", drawer's "open").
///
/// Lifecycle:
/// - Built with `gate` + `thunk`. Cache starts empty. No work runs.
/// - First snapshot with `gate == true` invokes `thunk`, stores the result in
///   `cache`, and returns it.
/// - Later snapshots reuse the cache while the gate is open; a closed gate
///   shows nothing and keeps the cache, so re-expand is instant. A new making
///   of the owner keeps the cache only while `keeps` holds.
///
/// The thunk must be `Send + Sync` and is typically built by capturing
/// `BuilderServices::clone_arc()`, the widget's `content_template`, and the
/// `RenderContext` it was constructed in. The captured services then provide
/// `interpret(&template, &ctx)` for the deferred call.
pub struct LazyReactiveSlot {
    pub thunk: Arc<dyn Fn() -> ReactiveViewModel + Send + Sync>,
    pub cache: Mutable<Option<Arc<ReactiveViewModel>>>,
    pub gate: futures_signals::signal::ReadOnlyMutable<bool>,
    /// The reads of the making that filled `cache`; they travel with the
    /// cache.
    reads: crate::reactive::ReadSink,
    /// The frame of the making that built this slot: content reads wake its
    /// views too, because only their making knows the space the content gets.
    owners: crate::reactive::ReadFrame,
    changes: Option<crate::reactive::ViewChanges>,
    inputs: Option<LateInputs>,
    /// The space the content gets; it counts only for content that read it.
    space: Option<crate::render_context::AvailableSpace>,
}

/// What late content is made from; a new making keeps the old content only
/// when these are equal.
#[derive(Clone, PartialEq)]
pub struct LateInputs {
    pub template: holon_api::render_types::RenderExpr,
    pub row: holon_api::widget_spec::DataRow,
}

impl LazyReactiveSlot {
    pub fn new(
        gate: futures_signals::signal::ReadOnlyMutable<bool>,
        thunk: Arc<dyn Fn() -> ReactiveViewModel + Send + Sync>,
    ) -> Self {
        Self {
            thunk,
            cache: Mutable::new(None),
            gate,
            reads: Default::default(),
            owners: crate::reactive::current_frame(),
            changes: None,
            inputs: None,
            space: None,
        }
    }

    /// Content whose reads change is made again; `inputs` decide whether a
    /// new making of the owner keeps it.
    pub fn watching(
        mut self,
        changes: Option<crate::reactive::ViewChanges>,
        inputs: LateInputs,
        space: Option<crate::render_context::AvailableSpace>,
    ) -> Self {
        self.changes = changes;
        self.inputs = Some(inputs);
        self.space = space;
        self
    }

    /// Whether a new making `fresh` of this slot may keep this content; if
    /// so and it is shown, its reads count for that making, so a change of
    /// one wakes its owners. A slot without content will read the space.
    fn kept_by(&self, fresh: &LazyReactiveSlot) -> bool {
        let reads = self.reads.lock().unwrap();
        let reads_space = self.cache.lock_ref().is_none()
            || reads.contains_key(&crate::reactive::ViewInput::WindowSize);
        let kept = self.inputs == fresh.inputs
            && !self
                .changes
                .as_ref()
                .is_some_and(|changes| changes.outdated_by(&reads, 0).is_some())
            && (self.space == fresh.space || !reads_space);
        if kept && self.gate.get() {
            for owner in &fresh.owners.sinks {
                for (input, &at) in reads.iter() {
                    crate::reactive::note_into(owner, input.clone(), at);
                }
            }
        }
        kept
    }

    /// Return the materialised content if the gate is open. Materialises on
    /// first call; a closed gate makes nothing. Returns `None` while the gate
    /// is closed — callers should treat this as "render nothing for the slot."
    pub fn materialize_if_gated(&self) -> Option<Arc<ReactiveViewModel>> {
        if !self.gate.get() {
            return None;
        }
        if let Some(cached) = self.cache.get_cloned() {
            return Some(cached);
        }
        let mut frame = self.owners.clone();
        frame.sinks.push(self.reads.clone());
        let materialised = Arc::new(crate::reactive::reading_into(frame, || (self.thunk)()));
        self.cache.set(Some(materialised.clone()));
        if let Some(changes) = &self.changes {
            changes.look_again_if_outdated(&self.reads);
        }
        Some(materialised)
    }

    pub fn is_materialised(&self) -> bool {
        self.cache.lock_ref().is_some()
    }
}

// ── ReactiveViewModel ──────────────────────────────────────────────────

/// The ViewModel of Holon's MVVM UI — a persistent reactive node.
///
/// @c4 code
///
/// Each node owns its render expression and data row as reactive Mutables.
/// When either changes, the node self-interprets and pushes updates to
/// children. The **View** layer — the GPUI and TUI render functions in the
/// frontend crates — observes these Mutables and rebuilds the platform widgets,
/// so the same ViewModel tree drives every frontend.
///
/// This replaces the old snapshot-based `ReactiveViewModel` +
/// `ReactiveViewKind` enum. Widget type is determined by the `expr` function
/// name, not an enum tag.
/// One message of a compose box: its text and which SUBMISSION it is. The id
/// rides into the wired operation's params, where it becomes part of the
/// connector's intent key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposedMessage {
    pub id: ComposeId,
    pub text: String,
}

/// What the wired operation came back with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendAnswer {
    Proven,
    Refused(Refusal),
    /// Dispatched, delivery NOT proven. Distinct from both neighbours on
    /// purpose: calling it success fabricates a message that may never have
    /// arrived, and calling it failure invites the resend a `retry_safe:false`
    /// transport cannot make safe.
    Unconfirmed(Unconfirmed),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The provider's own words.
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unconfirmed {
    /// When the send happened, so a strip that stays on screen says how stale
    /// it is.
    pub at: String,
    /// The provider's wording for why delivery is unproven.
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kept {
    Refused(ComposedMessage, Refusal),
    Unconfirmed(ComposedMessage, Unconfirmed),
}

impl Kept {
    fn message(&self) -> &ComposedMessage {
        match self {
            Kept::Refused(message, _) | Kept::Unconfirmed(message, _) => message,
        }
    }
}

/// Where the messages of one compose box are once they have left it. Together
/// with the box it holds every text the person has typed and not seen
/// delivered or dismissed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outbox {
    /// Room for one: the wired operation is an irreversible external effect,
    /// so two fast Enters must not become two messages.
    on_its_way: Option<ComposedMessage>,
    /// Refused or not confirmed, oldest first. Only the person takes one out.
    kept: Vec<Kept>,
    /// The entry of `kept` whose refusal the box has not looked at yet.
    just_refused: Option<ComposeId>,
    /// The refused message whose text is back in the box. Sent again
    /// unchanged it is the same submission, so it keeps its id.
    returned: Option<(ComposedMessage, Refusal)>,
}

impl Outbox {
    /// Take `text` out of the box and put it on its way; `None` when there is
    /// nothing to send or another message is on its way.
    pub fn send(&mut self, text: &str) -> Option<ComposedMessage> {
        if text.is_empty() || self.on_its_way.is_some() {
            return None;
        }
        self.just_refused = None;
        let message = match self.returned.take() {
            Some((message, _)) if message.text == text => message,
            _ => ComposedMessage {
                id: ComposeId::mint(),
                text: text.to_string(),
            },
        };
        self.on_its_way = Some(message.clone());
        Some(message)
    }

    pub fn answer(&mut self, answer: SendAnswer) {
        let message = self
            .on_its_way
            .take()
            .expect("an answer belongs to the message on its way");
        match answer {
            SendAnswer::Proven => {}
            SendAnswer::Refused(refusal) => {
                self.just_refused = Some(message.id.clone());
                self.kept.push(Kept::Refused(message, refusal));
            }
            SendAnswer::Unconfirmed(unconfirmed) => {
                self.kept.push(Kept::Unconfirmed(message, unconfirmed));
            }
        }
    }

    pub fn has_new_refusal(&self) -> bool {
        self.just_refused.is_some()
    }

    /// The box looks at a new refusal: an empty box gets the text back, a box
    /// with text leaves it in the strip.
    pub fn return_to_box(&mut self, boxed: &str) -> Option<String> {
        let id = self.just_refused.take()?;
        if !boxed.is_empty() {
            return None;
        }
        self.put_back(&id, boxed)
    }

    /// The new text of a box that holds `boxed` when the refused message `id`
    /// goes back into it. `None` when it is no longer kept: a double click acts
    /// twice on a strip that the screen still shows.
    pub fn put_back(&mut self, id: &ComposeId, boxed: &str) -> Option<String> {
        let at = self.kept.iter().position(|kept| kept.message().id == *id)?;
        let Kept::Refused(message, refusal) = self.kept.remove(at) else {
            panic!("an unconfirmed message may have arrived and is never put back");
        };
        if !boxed.is_empty() {
            return Some(format!("{}\n{boxed}", message.text));
        }
        let text = message.text.clone();
        self.returned = Some((message, refusal));
        Some(text)
    }

    pub fn dismiss(&mut self, id: &ComposeId) {
        self.kept.retain(|kept| kept.message().id != *id);
    }

    /// What the box shows above itself, from top to bottom.
    pub fn strips(&self) -> Vec<SendStrip> {
        let kept = self.kept.iter().map(|kept| match kept {
            Kept::Refused(message, refusal) => SendStrip {
                kind: SendStripKind::Refused,
                id: message.id.clone(),
                headline: "not sent".to_string(),
                detail: format!("{}\n{}", message.text, refusal.reason),
            },
            Kept::Unconfirmed(message, unconfirmed) => SendStrip {
                kind: SendStripKind::Unconfirmed,
                id: message.id.clone(),
                headline: format!("sent, not acknowledged — {}", unconfirmed.at),
                detail: format!("{}\n{}", message.text, unconfirmed.detail),
            },
        });
        let returned = self.returned.iter().map(|(message, refusal)| SendStrip {
            kind: SendStripKind::Returned,
            id: message.id.clone(),
            headline: "not sent".to_string(),
            detail: refusal.reason.clone(),
        });
        let sending = self.on_its_way.iter().map(|message| SendStrip {
            kind: SendStripKind::Sending,
            id: message.id.clone(),
            headline: "sending…".to_string(),
            detail: message.text.clone(),
        });
        kept.chain(returned).chain(sending).collect()
    }
}

/// What a strip reports about its message. The view must render these
/// differently — a user who cannot tell them apart cannot tell a delivered
/// message from one that may not exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendStripKind {
    Sending,
    Unconfirmed,
    /// Refused, and the strip is the only place of the text.
    Refused,
    /// Refused, and the text is back in the box.
    Returned,
}

impl SendStripKind {
    /// The tag the platform layer records for this strip, so a test can prove
    /// WHICH state reached the screen rather than that something did.
    pub fn widget_type(self) -> &'static str {
        match self {
            SendStripKind::Sending => "send_status_sending",
            SendStripKind::Unconfirmed => "send_status_unconfirmed",
            SendStripKind::Refused => "send_status_refused",
            SendStripKind::Returned => "send_status_returned",
        }
    }
}

/// One entry of what a compose box shows above itself about its messages.
/// Deliberately not a chat bubble — an unproven message rendered as one is a
/// fabricated record of a conversation that may not have happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendStrip {
    pub kind: SendStripKind,
    pub id: ComposeId,
    /// Names the state in the user's words.
    pub headline: String,
    /// The message, where the box does not hold it, and the provider's own
    /// text. Never paraphrased.
    pub detail: String,
}

/// The `expand_toggle` node a chevron click acts on, as located by
/// [`ReactiveViewModel::find_expand_toggle`]: the view-local gate plus the
/// wiring inputs of [`crate::expand_toggle::expand_toggle_effects`].
pub struct ExpandToggleTarget {
    pub gate: Mutable<bool>,
    pub operations: Vec<OperationWiring>,
    pub entity_name: Option<EntityName>,
    pub row_id: Option<EntityUri>,
}

/// The `tree_item` chevron a caret click acts on, as located by
/// [`ReactiveViewModel::find_tree_chevron`]: the per-row `expanded` gate plus
/// the row id [`crate::expand_toggle::tree_chevron_persist_intent`] needs.
/// Tree rows draw their own chevron instead of dispatching an `expand_toggle`
/// node, so `find_expand_toggle` cannot see them.
pub struct TreeChevronTarget {
    pub expanded: Mutable<bool>,
    pub row_id: EntityUri,
    /// The full data row the tree_item interprets — profile resolution for
    /// the persist leg needs the declared columns, not just the id.
    pub row: Arc<DataRow>,
}

pub struct ReactiveViewModel {
    /// The render expression this node was built from.
    /// For leaf nodes: `text(...)`, `badge(...)`, etc.
    /// For containers: `row(...)`, `column(...)`, etc.
    pub expr: Mutable<RenderExpr>,

    /// The data row this node is interpreting.
    ///
    /// `ReadOnlyMutable` — by design. The only writable handle to a row's
    /// cell lives inside `ReactiveRowSet.data` (private to that struct);
    /// `apply_change` is the sole writer. Every node downstream — including
    /// every leaf widget — holds a `ReadOnlyMutable` clone, so attempts to
    /// `.set()` row data from a leaf are a **compile error**. This is the
    /// type-system enforcement of the one-writer rule. UI-local state
    /// (expand, focus, view mode, scroll) lives in separate fields and
    /// stays freely mutable.
    pub data: ReadOnlyMutable<Arc<DataRow>>,

    /// The entity this node's row names, resolved once where the row was bound
    /// ([`crate::row_pipeline::apply_rules_and_interpret_with_ctx`] refuses a
    /// row whose column names no entity before any node is built). `None` for a
    /// node with no row and for one that was never bound. Kept as a field so
    /// [`Self::entity_id`] need not re-parse the row's `id` column, whose text
    /// is authored outside Holon.
    pub bound_id: Option<EntityUri>,

    /// Static children (layout containers, expand toggle header).
    pub children: Vec<Arc<ReactiveViewModel>>,

    /// Reactive collection backing this node's children, if any.
    /// When present, the frontend subscribes to the view's MutableVec.
    pub collection: Option<Arc<crate::reactive_view::ReactiveView>>,

    /// Deferred content slot (live_block, live_query, view_mode_switcher).
    pub slot: Option<ReactiveSlot>,

    /// Gated lazy content slot. Sibling of `slot` — content is interpreted
    /// only when `gate` opens for the first time, cached thereafter for the
    /// VM lifetime. Used by `expand_toggle` and (planned) tabs/drawer.
    pub lazy_slot: Option<LazyReactiveSlot>,

    /// Expand/collapse state — shared handle from the engine's cache.
    pub expanded: Option<Mutable<bool>>,

    /// Per-render-slot hover state for the `on_hover` widget. A live
    /// `Mutable<bool>` owned by this node (never a `Cell`, never keyed by
    /// `(uri, field)`), so two same-id rows in different panes hover
    /// independently (Model.md "Cell vs Mutable", FU-1 lesson). The GPUI
    /// builder's `.on_hover` handler flips it; the builder reveals the
    /// content children only while it is `true`.
    pub hovered: Option<Mutable<bool>>,

    /// Ephemeral compose buffer owned by this node (`input_box`): the text
    /// that is in the box. Unlike `editable_text`, which re-derives its content
    /// from a row column on every CDC write, a draft tracks no row and survives
    /// the churn of the list beneath it.
    pub draft: Option<Mutable<String>>,

    /// The messages that have left the compose box (`input_box`). Carried
    /// across structural rebuilds exactly like `draft`: with a fresh one a
    /// message on its way could be sent twice, and a refused one would be lost.
    pub outbox: Option<Mutable<Outbox>>,

    /// The live words of a `row_notice()`; its badge shows them, not a prop.
    pub notice: Option<Arc<crate::row_notices::RowNotice>>,

    /// Operations available at this node.
    pub operations: Vec<OperationWiring>,

    /// Input triggers.
    pub triggers: Vec<InputTrigger>,

    /// Layout hint.
    pub layout_hint: LayoutHint,

    /// Additional typed properties extracted during interpretation.
    /// Reactive so data-only updates can refresh props without replacing
    /// the Arc<ReactiveViewModel> in the MutableVec.
    pub props: Mutable<HashMap<String, Value>>,

    /// Captured render context for deferred re-interpretation
    /// (expand_toggle content, view_mode_switcher mode switching).
    pub render_ctx: Option<crate::render_context::RenderContext>,

    /// Self-interpretation closure. When set, `set_data()` recomputes `props`
    /// automatically — the collection driver only needs to push new data,
    /// not re-run the full interpret pipeline.
    pub interpret_fn: Option<InterpretFn>,

    /// Tasks owned by this node (e.g. signal subscriptions that update
    /// `props` on `data` changes). Aborted when the node is dropped so
    /// removed rows don't leak background work.
    pub subscriptions: Vec<DropTask>,

    /// Which display occurrence of the row this node renders (ADR 0015 rule 4:
    /// node metadata, NEVER an id-infix). `Canonical` for every real row; the
    /// collection drivers stamp `Placed` onto the display-placed occurrence a
    /// row's key carries so GPUI can suffix its per-row identity keys without
    /// the occurrence ever touching the `EntityUri`.
    pub occurrence: holon_api::Occurrence,
}

/// A `tokio::task::JoinHandle<()>` that aborts the task on drop.
///
/// Used by leaf builders that spawn signal subscriptions (e.g.
/// `state_toggle` watching its row's `data` Mutable). Storing the handle
/// inside the `ReactiveViewModel` ties task lifetime to node lifetime —
/// when the collection driver removes the row, the VM is dropped, the
/// `DropTask` field is dropped, and the task is aborted.
pub struct DropTask(tokio::task::AbortHandle);

impl DropTask {
    pub fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(handle.abort_handle())
    }
}

impl Drop for DropTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl std::fmt::Debug for DropTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DropTask")
    }
}

// ── Accessors ──────────────────────────────────────────────────────────

impl ReactiveViewModel {
    /// Widget name derived from the expression's function name.
    pub fn widget_name(&self) -> Option<String> {
        match &*self.expr.lock_ref() {
            RenderExpr::FunctionCall { name, .. } => Some(name.clone()),
            _ => None,
        }
    }

    /// The data row this node represents.
    pub fn entity(&self) -> Arc<DataRow> {
        self.data.get_cloned()
    }

    /// Find the `expand_toggle` node whose `target_id` prop equals `target_id`,
    /// walking children + slot + materialised lazy slot, and return everything
    /// a chevron click needs: the view-local gate plus the node's operation
    /// wiring.
    ///
    /// `target_id` is SCHEMED (`block:…`) — the comparison is a plain string
    /// equality against the prop the `expand_toggle` builder writes, and that
    /// builder takes it from the row's `id` column, which carries the scheme.
    /// Passing a stripped id matches nothing.
    ///
    /// Block expansion has no engine representation — it is per-widget view
    /// state (the GPUI chevron's `on_mouse_down` flips this very gate, and
    /// `Block` documents "collapsed is NOT stored ... kept locally"). The
    /// wiring travels with the gate so
    /// `ReactiveEngineDriver::set_block_expanded`
    /// feeds `expand_toggle::expand_toggle_effects` the same inputs the GPUI
    /// builder reads off the node it renders — the driver decides nothing about
    /// the writes itself. Handles are cheap clones (`Mutable` is `Arc`-backed).
    pub fn find_expand_toggle(&self, target_id: &str) -> Option<ExpandToggleTarget> {
        if matches!(self.widget_name().as_deref(), Some("expand_toggle")) {
            let props = self.props.lock_ref();
            let is_match = props
                .get("target_id")
                .and_then(|v| v.as_string())
                .map(|s| s == target_id)
                .unwrap_or(false);
            drop(props);
            if is_match {
                if let Some(gate) = self.expanded.as_ref() {
                    return Some(ExpandToggleTarget {
                        gate: gate.clone(),
                        operations: self.operations.clone(),
                        entity_name: self.entity_name(),
                        row_id: self.row_id(),
                    });
                }
            }
        }
        for child in &self.children {
            if let Some(found) = child.find_expand_toggle(target_id) {
                return Some(found);
            }
        }
        if let Some(slot) = self.slot.as_ref() {
            let content = slot.content.lock_ref();
            if let Some(found) = content.find_expand_toggle(target_id) {
                return Some(found);
            }
        }
        if let Some(lazy) = self.lazy_slot.as_ref() {
            if let Some(materialised) = lazy.cache.get_cloned() {
                if let Some(found) = materialised.find_expand_toggle(target_id) {
                    return Some(found);
                }
            }
        }
        None
    }

    /// Locate the `tree_item` whose chevron a caret click on `target_id`
    /// hits — the row-drawn twin of [`Self::find_expand_toggle`]. Matches the
    /// identity the GPUI builder registers the chevron under (the explicit
    /// `target_id` prop when stamped, otherwise the row id), scheme-insensitive
    /// because geometry handles carry bare ids while rows carry schemed ones.
    /// Rows without a chevron (leaves, `show_chevron: false`) never match — a
    /// caret that isn't rendered cannot be clicked. Walks collections (via
    /// [`crate::focus_path::walk_tree`]) because production tree rows arrive
    /// through a `live_query`'s collection.
    pub fn find_tree_chevron(&self, target_id: &str) -> Option<TreeChevronTarget> {
        fn bare(s: &str) -> &str {
            s.strip_prefix("block:").unwrap_or(s)
        }
        let mut found: Option<TreeChevronTarget> = None;
        crate::focus_path::walk_tree(self, &mut |node| {
            if found.is_some() || !matches!(node.widget_name().as_deref(), Some("tree_item")) {
                return;
            }
            let has_children = node.prop_bool("has_children").unwrap_or(false);
            let show_chevron = node.prop_bool("show_chevron").unwrap_or(has_children);
            if !(has_children && show_chevron) {
                return;
            }
            let identity = match node.prop_str("target_id") {
                Some(target) => holon_api::row_id_of_str(&target),
                None => node.row_identity(),
            };
            let Some(id) = identity.entity() else {
                return;
            };
            if bare(id.as_str()) != bare(target_id) {
                return;
            }
            let Some(expanded) = node.expanded.as_ref() else {
                return;
            };
            found = Some(TreeChevronTarget {
                expanded: expanded.clone(),
                row_id: id,
                row: node.entity(),
            });
        });
        found
    }

    /// Update this node's *structural* mutables (expr, props) in place from
    /// a freshly-interpreted node.
    ///
    /// `data` is **not** patched — it's a `ReadOnlyMutable` cloned from the
    /// shared per-row cell in `ReactiveRowSet`. Row-level updates flow
    /// through the per-row signal automatically; nothing needs to push them
    /// down. Only structural fields (which can change without a row update,
    /// e.g. variant switching) are copied here.
    ///
    /// NOTE: Does NOT copy `interpret_fn` from `fresh` — the existing node's
    /// self-interpretation closure is preserved (it captures the right services
    /// and space handles for THIS node's position in the tree).
    pub fn patch_mutables(&self, fresh: &ReactiveViewModel) {
        self.expr.set(fresh.expr.get_cloned());
        self.props.set(fresh.props.get_cloned());
    }

    /// Receive a structural update and apply it in place.
    ///
    /// The node handles its own update: refreshes data/expr/props, then
    /// pushes changes down to children. Matching children (same widget name
    /// at the same position) are updated in place — their Mutable handles,
    /// expand states, and GPUI entity caches survive. Non-matching children
    /// are adopted from the fresh tree.
    ///
    /// Use this when you own the root node (e.g.
    /// `ReactiveShell::current_tree`). For the `Arc<Self>` case use
    /// `with_update`.
    pub fn apply_update(&mut self, fresh: &ReactiveViewModel) {
        self.patch_mutables(fresh);
        self.notice = fresh.notice.clone();
        self.children = Self::push_down_children(&self.children, &fresh.children);
        self.collection = fresh.collection.clone();
        self.slot = Self::push_down_slot(&self.slot, &fresh.slot);
        self.lazy_slot = Self::push_down_lazy_slot(&self.lazy_slot, &fresh.lazy_slot);
        self.operations = fresh.operations.clone();
        self.triggers = fresh.triggers.clone();
        self.layout_hint = fresh.layout_hint;
        self.render_ctx = fresh.render_ctx.clone();
    }

    /// Produce an updated copy of this node, preserving Mutable handles.
    ///
    /// Same semantics as `apply_update` but returns a new `ReactiveViewModel`
    /// instead of modifying `self`. Use when the node is behind an `Arc`.
    pub fn with_update(&self, fresh: &ReactiveViewModel) -> ReactiveViewModel {
        self.patch_mutables(fresh);
        ReactiveViewModel {
            expr: Mutable::new(self.expr.get_cloned()),
            // Share the existing per-row signal cell — `data` is a
            // `ReadOnlyMutable` clone of the cell owned by `ReactiveRowSet`.
            // Cloning preserves the shared `Arc<MutableState>` so the new
            // node sees CDC updates through the same signal.
            data: self.data.clone(),
            bound_id: self.bound_id.clone(),
            children: Self::push_down_children(&self.children, &fresh.children),
            collection: fresh.collection.clone(),
            slot: Self::push_down_slot(&self.slot, &fresh.slot),
            lazy_slot: Self::push_down_lazy_slot(&self.lazy_slot, &fresh.lazy_slot),
            expanded: self.expanded.clone(),
            hovered: self.hovered.clone(),
            draft: self.draft.clone(),
            outbox: self.outbox.clone(),
            notice: fresh.notice.clone(),
            operations: fresh.operations.clone(),
            triggers: fresh.triggers.clone(),
            layout_hint: fresh.layout_hint,
            props: Mutable::new(self.props.get_cloned()),
            render_ctx: fresh.render_ctx.clone(),
            interpret_fn: self.interpret_fn.clone(),
            subscriptions: Vec::new(),
            // Occurrence is stable node identity — preserve across data
            // updates.
            occurrence: self.occurrence.clone(),
        }
    }

    /// Push updates down to children, preserving matching nodes.
    ///
    /// At each position: same widget name AND same logical node → update in
    /// place + recurse; otherwise adopt fresh. Extra fresh → adopt. Extra old →
    /// drop.
    fn push_down_children(
        old: &[Arc<ReactiveViewModel>],
        fresh: &[Arc<ReactiveViewModel>],
    ) -> Vec<Arc<ReactiveViewModel>> {
        let mut result = Vec::with_capacity(fresh.len());

        for (i, fresh_child) in fresh.iter().enumerate() {
            if let Some(old_child) = old.get(i) {
                if old_child.widget_name() == fresh_child.widget_name()
                    && Self::same_logical_node(old_child, fresh_child)
                {
                    old_child.patch_mutables(fresh_child);

                    let pushed =
                        Self::push_down_children(&old_child.children, &fresh_child.children);
                    let late_content_changed = match (&old_child.lazy_slot, &fresh_child.lazy_slot)
                    {
                        (Some(old), Some(fresh)) => !old.kept_by(fresh),
                        _ => false,
                    };
                    // `take_over_lists` gave the fresh child the old list when
                    // that one is still right.
                    let other_list = match (&old_child.collection, &fresh_child.collection) {
                        (Some(old), Some(fresh)) => !Arc::ptr_eq(old, fresh),
                        (None, None) => false,
                        _ => true,
                    };
                    if late_content_changed
                        || other_list
                        || pushed.len() != old_child.children.len()
                        || pushed
                            .iter()
                            .zip(old_child.children.iter())
                            .any(|(a, b)| !Arc::ptr_eq(a, b))
                    {
                        result.push(Arc::new(ReactiveViewModel {
                            expr: Mutable::new(old_child.expr.get_cloned()),
                            // Share the existing per-row signal cell — see
                            // `with_update` for rationale.
                            data: old_child.data.clone(),
                            bound_id: old_child.bound_id.clone(),
                            children: pushed,
                            collection: fresh_child.collection.clone(),
                            slot: Self::push_down_slot(&old_child.slot, &fresh_child.slot),
                            lazy_slot: Self::push_down_lazy_slot(
                                &old_child.lazy_slot,
                                &fresh_child.lazy_slot,
                            ),
                            expanded: old_child.expanded.clone(),
                            hovered: old_child.hovered.clone(),
                            draft: old_child.draft.clone(),
                            outbox: old_child.outbox.clone(),
                            notice: fresh_child.notice.clone(),
                            operations: fresh_child.operations.clone(),
                            triggers: fresh_child.triggers.clone(),
                            layout_hint: fresh_child.layout_hint,
                            props: Mutable::new(old_child.props.get_cloned()),
                            render_ctx: fresh_child.render_ctx.clone(),
                            interpret_fn: old_child.interpret_fn.clone(),
                            subscriptions: Vec::new(),
                            occurrence: old_child.occurrence.clone(),
                        }));
                    } else {
                        // Children unchanged structurally — keep original Arc.
                        // Still update slot and collection through interior
                        // mutability so VMS, live_block, and other slot-bearing
                        // nodes see fresh content.
                        if let (Some(old_slot), Some(fresh_slot)) =
                            (&old_child.slot, &fresh_child.slot)
                        {
                            old_slot.content.set(fresh_slot.content.get_cloned());
                        }
                        result.push(old_child.clone());
                    }
                } else {
                    result.push(fresh_child.clone());
                }
            } else {
                result.push(fresh_child.clone());
            }
        }

        result
    }

    /// Whether two same-widget nodes at one position are the same LOGICAL node,
    /// and may therefore hand their state Mutables (`expanded`, `draft`,
    /// `outbox`) from old to fresh.
    ///
    /// Position alone cannot answer it: reordering siblings puts a different
    /// section at an index, and carrying state there shows the reader the wrong
    /// section expanded — worse than losing the expand. Nodes carrying no
    /// discriminator keep the positional bargain.
    fn same_logical_node(old: &ReactiveViewModel, fresh: &ReactiveViewModel) -> bool {
        for key in ["id", "block_id", "title"] {
            let (o, f) = (old.props.lock_ref(), fresh.props.lock_ref());
            match (o.get(key), f.get(key)) {
                (Some(a), Some(b)) => return a == b,
                (None, None) => continue,
                _ => return false,
            }
        }
        match (
            // ALLOW(raw_row_id_column): key — identity-preservation check
            // across an update; the two values are compared, not parsed
            old.data.lock_ref().get("id"),
            // ALLOW(raw_row_id_column): key — identity-preservation check
            // across an update; the two values are compared, not parsed
            fresh.data.lock_ref().get("id"),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }

    fn push_down_slot(
        old: &Option<ReactiveSlot>,
        fresh: &Option<ReactiveSlot>,
    ) -> Option<ReactiveSlot> {
        match (old, fresh) {
            (Some(old_slot), Some(fresh_slot)) => {
                // The slot root gets EXACTLY the child rules — identity match,
                // in-place update, and the keep-the-original-Arc fast path that
                // lets a live subscription outlive the rebuild — by running as
                // a one-element list.
                let old_content = old_slot.content.get_cloned();
                let fresh_content = fresh_slot.content.get_cloned();
                let merged = Self::push_down_children(
                    std::slice::from_ref(&old_content),
                    std::slice::from_ref(&fresh_content),
                )
                .pop()
                .expect("one child in, one child out");
                old_slot.content.set(merged);
                Some(ReactiveSlot {
                    content: old_slot.content.clone(),
                })
            }
            (_, Some(fresh_slot)) => Some(ReactiveSlot {
                content: fresh_slot.content.clone(),
            }),
            (_, None) => None,
        }
    }

    /// Push-down for `LazyReactiveSlot`. The old content is kept only when
    /// none of its inputs changed; its reads then go to the fresh owners.
    /// Everything else is adopted fresh (it carries the latest captured
    /// context); gone-from-fresh drops the lazy_slot.
    fn push_down_lazy_slot(
        old: &Option<LazyReactiveSlot>,
        fresh: &Option<LazyReactiveSlot>,
    ) -> Option<LazyReactiveSlot> {
        let fresh_lazy = fresh.as_ref()?;
        let kept = old.as_ref().filter(|old| old.kept_by(fresh_lazy));
        let made = kept.unwrap_or(fresh_lazy);
        let gate = old.as_ref().unwrap_or(fresh_lazy).gate.clone();
        Some(LazyReactiveSlot {
            thunk: fresh_lazy.thunk.clone(),
            cache: made.cache.clone(),
            // The node keeps the old `expanded`, so its gate stays the old one.
            gate,
            reads: made.reads.clone(),
            owners: fresh_lazy.owners.clone(),
            changes: fresh_lazy.changes.clone(),
            inputs: fresh_lazy.inputs.clone(),
            space: fresh_lazy.space,
        })
    }

    /// The entity the data row belongs to; see
    /// [`crate::view_model::row_entity_name`].
    pub fn entity_name(&self) -> Option<EntityName> {
        crate::view_model::row_entity_name(&self.data.get_cloned())
    }

    /// The row's `id` column, classified. A caller that only needs the entity
    /// reads [`Self::row_id`]; one that must disclose an unusable id asks here.
    pub fn row_identity(&self) -> RowId {
        holon_api::row_id_of(&self.data.get_cloned())
    }

    /// The entity this node's data row names. `None` both when the row carries
    /// no `id` and when the id forms no URI — a caller that must tell those
    /// apart reads [`Self::row_identity`].
    pub fn row_id(&self) -> Option<EntityUri> {
        self.row_identity().entity()
    }

    /// Entity ID — for `live_block` and `drawer` nodes, the `block_id` prop.
    ///
    /// Every writer of that prop takes an [`EntityUri`] ([`Self::live_block`],
    /// [`Self::drawer`]), so a non-URI value here is a programming error — fail
    /// loud. Nodes without the prop answer from [`Self::bound_id`], the row's
    /// id as resolved when the row was bound.
    pub fn entity_id(&self) -> Option<EntityUri> {
        let props = self.props.lock_ref();
        if let Some(Value::String(block_id)) = props.get("block_id") {
            return Some(
                EntityUri::parse(block_id)
                    .expect("live_block props[\"block_id\"] must be a schemed EntityUri"),
            );
        }
        drop(props);
        self.bound_id
            .clone()
            .or_else(|| holon_api::data_row_entity_uri(&self.data.get_cloned()))
    }

    /// Get a string property (owned — reads through Mutable lock).
    /// The parsed `appearance` of a `state_toggle` leaf.
    ///
    /// The builder already refused an unknown word, so an unparseable value
    /// here is this crate's own bug rather than a layout author's — it panics
    /// with the same message instead of quietly painting the task glyph.
    pub fn state_toggle_appearance(&self) -> crate::view_model::StateToggleAppearance {
        match self.prop_str("appearance") {
            Some(raw) => crate::view_model::StateToggleAppearance::parse(&raw)
                .unwrap_or_else(|e| panic!("{e}")),
            None => crate::view_model::StateToggleAppearance::default(),
        }
    }

    /// The parsed `binding` of a `state_toggle` leaf. Refuses for the same
    /// reason [`Self::state_toggle_appearance`] does.
    pub fn state_toggle_binding(&self) -> crate::view_model::StateToggleBinding {
        match self.prop_str("binding") {
            Some(raw) => {
                crate::view_model::StateToggleBinding::parse(&raw).unwrap_or_else(|e| panic!("{e}"))
            }
            None => crate::view_model::StateToggleBinding::default(),
        }
    }

    /// The bound value of a bool-bound `state_toggle` leaf.
    pub fn state_toggle_bool(&self, field: &str) -> bool {
        crate::view_model::bool_from_row_value(field, self.props.lock_ref().get("current"))
            .unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn prop_str(&self, key: &str) -> Option<String> {
        self.props
            .lock_ref()
            .get(key)
            .and_then(|v| v.as_string())
            .map(|s| s.to_string())
    }

    /// Names a `live_query` node in an error a user reads: the block it runs
    /// in, else what it reads from.
    fn live_query_identity(&self) -> String {
        if let Some(id) = self.prop_str("query_context_id") {
            return format!("in block {id}");
        }
        if let Some(query) = self.prop_str("query") {
            return format!("over query {query:?}");
        }
        match self.prop_str("source") {
            Some(source) => format!("over source {source:?}"),
            None => "with no context, query or source".to_string(),
        }
    }

    /// Get a bool property.
    pub fn prop_bool(&self, key: &str) -> Option<bool> {
        self.props.lock_ref().get(key).and_then(|v| v.as_bool())
    }

    /// Get an f64 property.
    pub fn prop_f64(&self, key: &str) -> Option<f64> {
        self.props.lock_ref().get(key).and_then(|v| match v {
            Value::Float(f) => Some(*f),
            Value::Integer(i) => Some(*i as f64),
            _ => None,
        })
    }

    /// Get a Value property (cloned).
    pub fn prop_value(&self, key: &str) -> Option<Value> {
        self.props.lock_ref().get(key).cloned()
    }

    /// Find the click intent bound to this exact modifier set.
    ///
    /// Walks `operations` for a `Trigger::Click { modifiers: <m> }` entry
    /// where `m == modifiers` and returns an `OperationIntent` built from
    /// the descriptor's entity/op name and `bound_params`. Returns `None`
    /// for nodes without a matching click action.
    ///
    /// Pure read — no services, no dispatch. The caller (GPUI click handler,
    /// test driver, headless click simulator) decides what to do with the
    /// returned intent. This separation lets unit tests assert the click
    /// binding is correct without spinning up a dispatch pipeline.
    pub fn intent_for_modifiers(
        &self,
        modifiers: holon_api::ClickModifiers,
    ) -> Option<crate::operations::OperationIntent> {
        crate::operations::click_intent_for(&self.operations, modifiers)
    }

    /// Convenience: the intent for a primary (no-modifier) click.
    pub fn click_intent(&self) -> Option<crate::operations::OperationIntent> {
        self.intent_for_modifiers(holon_api::ClickModifiers::none())
    }

    /// Convenience: the intent for shift+click. Frontends `stop_propagation`
    /// on the shift path so the row-level click handler doesn't also fire.
    pub fn shift_click_intent(&self) -> Option<crate::operations::OperationIntent> {
        self.intent_for_modifiers(holon_api::ClickModifiers::shift())
    }
}

// ── Snapshot ───────────────────────────────────────────────────────────

impl ReactiveViewModel {
    /// Materialize into a static `ViewModel` by reading all current signal
    /// values.
    pub fn snapshot(&self) -> ViewModel {
        let expr = self.expr.get_cloned();
        let data = self.data.get_cloned();
        let kind = self.to_view_kind(&expr, &data, None);
        ViewModel {
            entity: data,
            kind,
            operations: self.operations.clone(),
            triggers: self.triggers.clone(),
            layout_hint: self.layout_hint,
            occurrence: self.occurrence.clone(),
        }
    }

    /// Materialize into a static `ViewModel`, resolving `LiveBlock`
    /// placeholders.
    pub fn snapshot_resolved(&self, resolve_block: &dyn Fn(&EntityUri) -> ViewModel) -> ViewModel {
        let expr = self.expr.get_cloned();
        let data = self.data.get_cloned();
        let kind = self.to_view_kind(&expr, &data, Some(resolve_block));
        ViewModel {
            entity: data,
            kind,
            operations: self.operations.clone(),
            triggers: self.triggers.clone(),
            layout_hint: self.layout_hint,
            occurrence: self.occurrence.clone(),
        }
    }

    /// What a badge paints now, one line for each notice; `None` = no badge.
    pub fn badge_words(&self) -> Option<String> {
        match &self.notice {
            Some(notice) => Some(notice.words.get_cloned()).filter(|words| !words.is_empty()),
            None => Some(self.prop_str("label").unwrap_or_default()),
        }
    }

    /// A prop this rejects is a node whose producer skipped a typed
    /// boundary. The snapshot feeds every frontend, so such a node becomes
    /// [`ViewKind::Error`] here: one blank node, not an unwind that blanks
    /// all of them.
    fn to_view_kind(
        &self,
        expr: &RenderExpr,
        // ALLOW(unused_param): retained for snapshot input shape; current code
        // reads self.data
        _data: &DataRow,
        resolve_block: Option<&dyn Fn(&EntityUri) -> ViewModel>,
    ) -> ViewKind {
        let snap = |rvm: &ReactiveViewModel| -> ViewModel {
            match resolve_block {
                Some(rb) => rvm.snapshot_resolved(rb),
                None => rvm.snapshot(),
            }
        };
        let snap_children = || -> LazyChildren {
            let items: Vec<ViewModel> = self.children.iter().map(|c| snap(c)).collect();
            LazyChildren::fully_materialized(items)
        };

        let name = match expr {
            RenderExpr::FunctionCall { name, .. } => name.as_str(),
            _ => return ViewKind::Empty,
        };
        // TODO: Does this duplicate render_interpreter
        match name {
            // Leaf nodes
            "text" => ViewKind::Text {
                content: self.prop_str("content").unwrap_or_default(),
                bold: self.prop_bool("bold").unwrap_or(false),
                size: self.prop_f64("size").unwrap_or(14.0) as f32,
                color: self.prop_str("color"),
                style: self.prop_str("style"),
            },
            "badge" => match self.badge_words() {
                Some(label) => ViewKind::Badge { label },
                None => ViewKind::Empty,
            },
            "icon" => ViewKind::Icon {
                name: self
                    .prop_str("name")
                    .unwrap_or_else(|| "circle".to_string()),
                size: self.prop_f64("size").unwrap_or(16.0) as f32,
            },
            "checkbox" => ViewKind::Checkbox {
                checked: self.prop_bool("checked").unwrap_or(false),
            },
            "divider" => ViewKind::Divider,
            "spacer" => ViewKind::Spacer {
                width: self.prop_f64("width").unwrap_or(0.0) as f32,
                height: self.prop_f64("height").unwrap_or(0.0) as f32,
                color: self.prop_str("color"),
            },
            "editable_text" => ViewKind::EditableText {
                content: self.prop_str("content").unwrap_or_default(),
                field: self
                    .prop_str("field")
                    .unwrap_or_else(|| "content".to_string()),
            },
            "rendered_text" => ViewKind::RenderedText {
                content: self.prop_str("content").unwrap_or_default(),
                field: self
                    .prop_str("field")
                    .unwrap_or_else(|| "content".to_string()),
            },
            "image" => ViewKind::Image {
                path: self.prop_str("path").unwrap_or_default(),
                alt: self.prop_str("alt").unwrap_or_default(),
                width: self.prop_f64("width").map(|v| v as f32),
                height: self.prop_f64("height").map(|v| v as f32),
            },

            // Layout containers
            "row" => ViewKind::Row {
                gap: self.prop_f64("gap").unwrap_or(8.0) as f32,
                children: snap_children(),
            },
            "section" => ViewKind::Section {
                title: self.prop_str("title").unwrap_or_default(),
                children: snap_children(),
            },
            "board_lane" => ViewKind::BoardLane {
                title: self
                    .prop_str("title")
                    .expect("board_lane always writes its `title` prop"),
                children: snap_children(),
            },
            "column" => ViewKind::Column {
                gap: self.prop_f64("gap").unwrap_or(0.0) as f32,
                children: snap_children(),
            },
            "query_result" => ViewKind::QueryResult {
                children: snap_children(),
            },
            "tree_item" => {
                let has_children = self.prop_bool("has_children").unwrap_or(false);
                // Same reading as the platform builders' `collapse_state`: a
                // missing `expanded` handle means the row was built outside
                // `wrap_tree_item` and renders expanded.
                let expanded = self.expanded.as_ref().is_none_or(|m| m.get());
                ViewKind::TreeItem {
                    depth: self.prop_f64("depth").unwrap_or(0.0) as usize,
                    has_children,
                    collapsed: has_children && !expanded,
                    children: snap_children(),
                }
            }

            // Collections — the registered layout name selects which
            // `ViewKind` variant we serialize to. Layouts whose name doesn't
            // match a built-in `ViewKind` variant route to a generic
            // `Column` snapshot; that's a serialization-only path (the
            // streaming runtime + platform renderers still see the real
            // layout via `view.layout()`).
            n if crate::collection_layout::is_layout(n) => {
                if let Some(ref view) = self.collection {
                    let children = match resolve_block {
                        Some(rb) => view.snapshot_resolved(rb),
                        None => view.snapshot(),
                    };
                    match view.layout().as_ref().map(|v| v.name()) {
                        Some("tree") => ViewKind::Tree { children },
                        Some("outline") => ViewKind::Outline { children },
                        Some("table") => ViewKind::Table { children },
                        Some("board") => ViewKind::Board {
                            lane_field: self.prop_str("lane_field").expect(
                                "board node must carry the `lane_field` prop                                  (shadow_builders/board.rs always writes it)",
                            ),
                            children,
                        },
                        Some("list") => ViewKind::List {
                            gap: view.layout().as_ref().map(|v| v.gap_at(None)).unwrap_or(0.0),
                            children,
                        },
                        Some("columns") => ViewKind::Columns {
                            gap: view.layout().as_ref().map(|v| v.gap_at(None)).unwrap_or(0.0),
                            children,
                        },
                        _ => ViewKind::Column { gap: 0.0, children },
                    }
                } else if n == "board" {
                    // Inline-rows board (Shape 1/3): children are materialized
                    // directly, no ReactiveView collection. Still a board.
                    ViewKind::Board {
                        lane_field: self.prop_str("lane_field").expect(
                            "board node must carry the `lane_field` prop \
                             (shadow_builders/board.rs always writes it)",
                        ),
                        children: snap_children(),
                    }
                } else {
                    ViewKind::Column {
                        gap: 0.0,
                        children: snap_children(),
                    }
                }
            }

            // Elements
            "source_block" => ViewKind::SourceBlock {
                language: self
                    .prop_str("language")
                    .unwrap_or_else(|| "text".to_string()),
                content: self.prop_str("content").unwrap_or_default(),
                name: self.prop_str("name").unwrap_or_default(),
                editable: self.prop_bool("editable").unwrap_or(false),
            },
            "source_editor" => ViewKind::SourceEditor {
                language: self
                    .prop_str("language")
                    .unwrap_or_else(|| "text".to_string()),
                content: self.prop_str("content").unwrap_or_default(),
            },
            "block_operations" => ViewKind::BlockOperations {
                operations: self.prop_str("operations").unwrap_or_default(),
            },
            "state_toggle" => {
                let field = self
                    .prop_str("field")
                    .unwrap_or_else(|| "task_state".to_string());
                let binding = self.state_toggle_binding();
                ViewKind::StateToggle {
                    current: match binding {
                        crate::view_model::StateToggleBinding::Bool => {
                            self.state_toggle_bool(&field).to_string()
                        }
                        crate::view_model::StateToggleBinding::Words => {
                            self.prop_str("current").unwrap_or_default()
                        }
                    },
                    field,
                    label: self.prop_str("label").unwrap_or_default(),
                    states: self.prop_str("states").unwrap_or_default(),
                    appearance: self.state_toggle_appearance(),
                    binding,
                }
            }
            "expand_toggle" => {
                let target_id = self.prop_str("target_id").unwrap_or_default();
                let is_expanded = self.expanded.as_ref().is_some_and(|m| m.get());
                let header_children = snap_children();
                // Gated lazy content. `materialize_if_gated()` fires the thunk
                // exactly once (cache lives on the lazy_slot for the VM
                // lifetime). Collapsed and not-yet-materialised → None →
                // header-only render. Expanded → cache hit → snapshot the
                // materialised VM and append after the header.
                let (all_children, content_deferred) = match self
                    .lazy_slot
                    .as_ref()
                    .and_then(|s| s.materialize_if_gated())
                {
                    Some(content_vm) => {
                        let snapshot = match resolve_block {
                            Some(rb) => content_vm.snapshot_resolved(rb),
                            None => content_vm.snapshot(),
                        };
                        let mut items = header_children.items;
                        items.push(snapshot);
                        (LazyChildren::fully_materialized(items), false)
                    }
                    None => (header_children, self.lazy_slot.is_some()),
                };
                ViewKind::ExpandToggle {
                    target_id,
                    expanded: is_expanded,
                    content_deferred,
                    children: all_children,
                }
            }
            "pref_field" => ViewKind::PrefField {
                key: self.prop_str("key").unwrap_or_default(),
                pref_type: self.prop_str("pref_type").unwrap_or_default(),
                value: self.prop_value("value").unwrap_or(Value::Null),
                requires_restart: self.prop_bool("requires_restart").unwrap_or(false),
                locked: self.prop_bool("locked").unwrap_or(false),
                options: match self.prop_value("options") {
                    Some(Value::Array(arr)) => arr.clone(),
                    _ => vec![],
                },
                children: snap_children(),
            },
            "table_row" => ViewKind::TableRow {
                data: self.data.get_cloned(),
            },

            // Wrappers
            "focusable" => ViewKind::Focusable {
                child: Box::new(self.children.first().map(|c| snap(c)).unwrap_or_default()),
            },
            "selectable" => ViewKind::Selectable {
                child: Box::new(self.children.first().map(|c| snap(c)).unwrap_or_default()),
            },
            "draggable" => ViewKind::Draggable {
                child: Box::new(self.children.first().map(|c| snap(c)).unwrap_or_default()),
                op: self.prop_str("op").expect("draggable stamps its `op`"),
            },
            "pie_menu" => ViewKind::PieMenu {
                fields: self.prop_str("fields").unwrap_or_default(),
                child: Box::new(self.children.first().map(|c| snap(c)).unwrap_or_default()),
            },
            "drop_zone" => ViewKind::DropZone {
                op: self.prop_str("op").expect("drop_zone stamps its `op`"),
            },
            "view_mode_switcher" => {
                let entity_uri = self
                    .prop_str("entity_uri")
                    // ALLOW(entity_uri_from_raw): render-spec 'entity_uri' node prop value
                    .map(|s| EntityUri::from_raw(&s))
                    // ALLOW(entity_uri_from_raw): hardcoded 'unknown' sentinel default literal
                    .unwrap_or_else(|| EntityUri::from_raw("unknown"));
                let modes = self.prop_str("modes").unwrap_or_else(|| "[]".to_string());
                let content = if let Some(ref slot) = self.slot {
                    match resolve_block {
                        Some(rb) => slot.snapshot_resolved(rb),
                        None => slot.snapshot(),
                    }
                } else {
                    ViewModel::default()
                };
                ViewKind::ViewModeSwitcher {
                    entity_uri,
                    modes,
                    child: Box::new(content),
                }
            }
            "drawer" => {
                let mode =
                    DrawerMode::from_str(self.prop_str("mode").as_deref().unwrap_or("shrink"));
                ViewKind::Drawer {
                    block_id: self.prop_str("block_id").unwrap_or_default(),
                    mode,
                    // The `drawer` builder always stamps `open` from the view
                    // store; the mode default covers a node built without it
                    // and means what `BuilderServices::drawer_open` means for
                    // an untracked drawer.
                    open: self
                        .prop_bool("open")
                        .unwrap_or_else(|| mode.default_open()),
                    width: self.prop_f64("width").unwrap_or(300.0) as f32,
                    child: Box::new(self.children.first().map(|c| snap(c)).unwrap_or_default()),
                }
            }
            "card" => ViewKind::Card {
                accent: self.prop_str("accent").unwrap_or_default(),
                children: snap_children(),
            },
            "chat_bubble" => ViewKind::ChatBubble {
                sender: self.prop_str("sender").unwrap_or_default(),
                time: self.prop_str("time").unwrap_or_default(),
                children: snap_children(),
            },
            "collapsible" => ViewKind::Collapsible {
                header: self.prop_str("header").unwrap_or_default(),
                icon: self.prop_str("icon").unwrap_or_default(),
                children: snap_children(),
            },
            // `children[0]` is the always-visible trigger; `children[1..]`
            // is the content revealed only while hovered. The snapshot
            // carries both — hover is a per-frontend view concern, so the
            // static ViewModel holds the full tree.
            "on_hover" => ViewKind::OnHover {
                children: snap_children(),
            },
            "bottom_dock" => ViewKind::BottomDock {
                children: snap_children(),
            },
            "op_button" => ViewKind::OpButton {
                op_name: self.prop_str("op_name").unwrap_or_default(),
                target_id: self.prop_str("target_id").unwrap_or_default(),
                display_name: self.prop_str("display_name").unwrap_or_default(),
            },

            // Block boundary — deferred to slot
            "live_block" => {
                let block_id_str = self.prop_str("block_id").unwrap_or_default();
                let Some(block_id) = holon_api::row_id_of_str(&block_id_str).entity() else {
                    return ViewKind::Error {
                        message: format!("live_block: block_id {block_id_str:?} names no entity"),
                    };
                };
                match resolve_block {
                    Some(resolve) => ViewKind::LiveBlock {
                        block_id: block_id.to_string(),
                        content: Box::new(resolve(&block_id)),
                    },
                    None => ViewKind::LiveBlock {
                        block_id: block_id.to_string(),
                        content: Box::new(
                            self.slot.as_ref().map(|s| s.snapshot()).unwrap_or_default(),
                        ),
                    },
                }
            }
            "live_query" => {
                // The template every `live_query` builder writes: without it
                // no consumer can resolve the node's rows, so its absence is
                // as much a broken node as an unreadable one.
                let render_expr = match self.prop_str("render_expr") {
                    None => Err(format!(
                        "live_query {}: no readable render_expr prop, so its rows cannot be \
                         resolved",
                        self.live_query_identity()
                    )),
                    Some(json) => serde_json::from_str::<RenderExpr>(&json).map_err(|e| {
                        format!(
                            "live_query {}: render_expr prop {json:?} is no render expression \
                             ({e})",
                            self.live_query_identity()
                        )
                    }),
                };
                match render_expr {
                    Err(message) => ViewKind::Error { message },
                    Ok(render_expr) => ViewKind::LiveQuery {
                        content: Box::new(
                            self.slot
                                .as_ref()
                                .map(|s| match resolve_block {
                                    Some(rb) => s.snapshot_resolved(rb),
                                    None => s.snapshot(),
                                })
                                .unwrap_or_default(),
                        ),
                        query: self.prop_str("query"),
                        query_lang: self.prop_str("query_lang"),
                        query_context_id: self.prop_str("query_context_id"),
                        render_expr: Some(render_expr),
                    },
                }
            }
            "render_entity" => ViewKind::RenderBlock {
                content: Box::new(
                    self.slot
                        .as_ref()
                        .map(|s| match resolve_block {
                            Some(rb) => s.snapshot_resolved(rb),
                            None => s.snapshot(),
                        })
                        .unwrap_or_default(),
                ),
            },
            "error" => ViewKind::Error {
                message: self.prop_str("message").unwrap_or_default(),
            },
            "loading" => ViewKind::Loading,

            _ => ViewKind::Empty,
        }
    }
}

// ── Constructors ───────────────────────────────────────────────────────

impl Default for ReactiveViewModel {
    fn default() -> Self {
        Self {
            expr: Mutable::new(RenderExpr::FunctionCall {
                name: "empty".to_string(),
                args: vec![],
            }),
            // One-shot read-only handle for nodes built outside a CDC
            // pipeline (defaults, tests, snapshot fixtures). The wrapping
            // Mutable is dropped immediately; the cell stays alive via the
            // Arc inside `ReadOnlyMutable`. No upstream writer means no
            // updates — fine for a default-empty node.
            data: Mutable::new(Arc::new(HashMap::new())).read_only(),
            bound_id: None,
            children: vec![],
            collection: None,
            slot: None,
            lazy_slot: None,
            expanded: None,
            hovered: None,
            draft: None,
            outbox: None,
            notice: None,
            operations: vec![],
            triggers: vec![],
            layout_hint: LayoutHint::default(),
            props: Mutable::new(HashMap::new()),
            render_ctx: None,
            interpret_fn: None,
            subscriptions: Vec::new(),
            occurrence: holon_api::Occurrence::Canonical,
        }
    }
}

impl ReactiveViewModel {
    /// Create a node from a widget name and properties.
    pub fn from_widget(name: &str, props: HashMap<String, Value>) -> Self {
        Self {
            expr: Mutable::new(RenderExpr::FunctionCall {
                name: name.to_string(),
                args: vec![],
            }),
            props: Mutable::new(props),
            ..Default::default()
        }
    }

    /// Construct a new node with `data` backed by a fresh one-shot
    /// read-only cell holding `entity`. No upstream writer means no
    /// updates — used by snapshot-style call sites (focus_path tests,
    /// shadow tree builders) that don't participate in the live CDC
    /// pipeline.
    pub fn with_entity(mut self, entity: Arc<DataRow>) -> Self {
        self.bound_id = holon_api::row_id_of(&entity).entity();
        self.data = Mutable::new(entity).read_only();
        self
    }

    pub fn with_children(mut self, children: Vec<ReactiveViewModel>) -> Self {
        self.children = children.into_iter().map(Arc::new).collect();
        self
    }

    /// Stamp the display-occurrence coordinate this node renders (ADR 0015
    /// rule 4). Canonical nodes leave this at its default.
    pub fn with_occurrence(mut self, occurrence: holon_api::Occurrence) -> Self {
        self.occurrence = occurrence;
        self
    }

    /// The display occurrence this node renders. `Canonical` unless a driver
    /// stamped a display placement.
    pub fn occurrence(&self) -> &holon_api::Occurrence {
        &self.occurrence
    }

    pub fn with_layout_hint(mut self, hint: LayoutHint) -> Self {
        self.layout_hint = hint;
        self
    }

    pub fn text(content: impl Into<String>) -> Self {
        let mut props = HashMap::new();
        props.insert("content".to_string(), Value::String(content.into()));
        props.insert("bold".to_string(), Value::Boolean(false));
        props.insert("size".to_string(), Value::Float(14.0));
        Self::from_widget("text", props)
    }

    pub fn live_block(block_id: EntityUri) -> Self {
        let mut props = HashMap::new();
        props.insert("block_id".to_string(), Value::String(block_id.to_string()));
        Self {
            slot: Some(ReactiveSlot::empty()),
            ..Self::from_widget("live_block", props)
        }
    }

    /// An error node whose message names `widget`, the builder that drew it.
    pub fn error(widget: impl Into<String>, message: impl Into<String>) -> Self {
        let mut props = HashMap::new();
        props.insert(
            "message".to_string(),
            Value::String(naming_the_builder(&widget.into(), message.into())),
        );
        Self::from_widget("error", props)
    }

    /// The handle a click on this `view_mode_switcher` node's bar switches
    /// modes through.
    pub fn view_mode_switch(&self) -> ViewModeSwitch {
        ViewModeSwitch {
            props: self.props.clone(),
            slot: self
                .slot
                .as_ref()
                .expect("a view_mode_switcher node has a slot")
                .content
                .clone(),
            ctx: self
                .render_ctx
                .clone()
                .expect("a view_mode_switcher node carries the context it was built in"),
        }
    }

    pub fn is_error(&self) -> bool {
        self.widget_name().as_deref() == Some("error")
    }

    /// This freshly interpreted node's props, for applying onto the existing
    /// node of the same widget.
    pub fn props_update(&self) -> Result<HashMap<String, Value>, NotAPropsUpdate> {
        if self.is_error() {
            let message = self.props.get_cloned().get("message").cloned();
            Err(NotAPropsUpdate::because(match message {
                Some(Value::String(message)) => message,
                other => panic!("an error node carries a text `message`, got {other:?}"),
            }))
        } else {
            Ok(self.props.get_cloned())
        }
    }

    pub fn empty() -> Self {
        Self::default()
    }

    /// `block_id` is the block whose collapse state this drawer controls, or
    /// `None` for a drawer over a row that names no entity. Typed, because
    /// [`Self::entity_id`] answers from the `block_id` prop alone wherever the
    /// prop is present.
    pub fn drawer(
        block_id: Option<EntityUri>,
        mode: DrawerMode,
        open: bool,
        width: f32,
        child: ReactiveViewModel,
    ) -> Self {
        let mut props = HashMap::new();
        if let Some(block_id) = block_id {
            props.insert("block_id".to_string(), Value::String(block_id.to_string()));
        }
        props.insert("mode".to_string(), Value::String(mode.as_str().to_string()));
        props.insert("open".to_string(), Value::Boolean(open));
        props.insert("width".to_string(), Value::Float(width as f64));
        Self {
            children: vec![Arc::new(child)],
            ..Self::from_widget("drawer", props)
        }
    }

    /// Create a leaf node.
    pub fn leaf(widget: impl Into<String>, value: Value) -> Self {
        let widget = widget.into();
        let mut props = HashMap::new();
        match widget.as_str() {
            "text" => {
                props.insert(
                    "content".to_string(),
                    Value::String(value.to_display_string()),
                );
                props.insert("bold".to_string(), Value::Boolean(false));
                props.insert("size".to_string(), Value::Float(14.0));
            }
            "badge" => {
                props.insert(
                    "label".to_string(),
                    Value::String(value.to_display_string()),
                );
            }
            "icon" => {
                props.insert(
                    "name".to_string(),
                    Value::String(value.as_string().unwrap_or("circle").to_string()),
                );
                props.insert("size".to_string(), Value::Float(16.0));
            }
            "checkbox" => {
                props.insert(
                    "checked".to_string(),
                    Value::Boolean(value.as_bool().unwrap_or(false)),
                );
            }
            "editable_text" | "rendered_text" => {
                props.insert(
                    "content".to_string(),
                    Value::String(value.to_display_string()),
                );
                props.insert("field".to_string(), Value::String("content".to_string()));
            }
            _ => {
                props.insert(
                    "content".to_string(),
                    Value::String(value.to_display_string()),
                );
                props.insert("bold".to_string(), Value::Boolean(false));
                props.insert("size".to_string(), Value::Float(14.0));
            }
        }
        Self::from_widget(&widget, props)
    }

    /// Create an element node from a widget name and data row.
    pub fn element(
        widget: impl Into<String>,
        data: Arc<DataRow>,
        children: Vec<ReactiveViewModel>,
    ) -> Self {
        let widget = widget.into();
        let mut props = HashMap::new();

        // Extract properties from data row based on widget type
        match widget.as_str() {
            "source_block" => {
                props.insert(
                    "language".to_string(),
                    data.get("language")
                        .cloned()
                        .unwrap_or(Value::String("text".to_string())),
                );
                props.insert(
                    "content".to_string(),
                    data.get("content")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                );
                props.insert(
                    "name".to_string(),
                    data.get("name")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                );
                props.insert(
                    "editable".to_string(),
                    data.get("editable")
                        .cloned()
                        .unwrap_or(Value::Boolean(false)),
                );
            }
            "source_editor" => {
                props.insert(
                    "language".to_string(),
                    data.get("language")
                        .cloned()
                        .unwrap_or(Value::String("text".to_string())),
                );
                props.insert(
                    "content".to_string(),
                    data.get("content")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                );
            }
            "block_operations" => {
                props.insert(
                    "operations".to_string(),
                    data.get("operations")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                );
            }
            "state_toggle" => {
                props.insert(
                    "field".to_string(),
                    data.get("field")
                        .cloned()
                        .unwrap_or(Value::String("task_state".to_string())),
                );
                props.insert(
                    "current".to_string(),
                    data.get("current")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                );
                props.insert(
                    "label".to_string(),
                    data.get("label")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                );
                props.insert(
                    "states".to_string(),
                    data.get("states")
                        .cloned()
                        .unwrap_or(Value::String(String::new())),
                );
            }
            "expand_toggle" => {
                let target_id = data
                    .get("target_id")
                    .and_then(|v| v.as_string())
                    .unwrap_or("")
                    .to_string();
                let is_expanded = data
                    .get("expanded")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                props.insert("target_id".to_string(), Value::String(target_id));
                return Self {
                    expanded: Some(Mutable::new(is_expanded)),
                    children: children.into_iter().map(Arc::new).collect(),
                    ..Self::from_widget("expand_toggle", props)
                };
            }
            "pref_field" => {
                // An ALLOWLIST, so a row field the builder needs must be named
                // here as well as emitted by `preferences_to_rows` — a field
                // added in one place and not the other reaches the row data
                // and silently never reaches the screen.
                for key in [
                    "key",
                    "pref_type",
                    "value",
                    "requires_restart",
                    "locked",
                    "options",
                    "secret_stored",
                    "secret_unreadable",
                ] {
                    if let Some(v) = data.get(key) {
                        props.insert(key.to_string(), v.clone());
                    }
                }
            }
            _ => {}
        }

        let bound_id = holon_api::row_id_of(&data).entity();
        Self {
            data: Mutable::new(data).read_only(),
            bound_id,
            children: children.into_iter().map(Arc::new).collect(),
            ..Self::from_widget(&widget, props)
        }
    }

    /// Create a streaming collection node.
    ///
    /// `props` land on the collection NODE itself (not on its items) — a
    /// layout whose geometry is authored once and applied to every row, such
    /// as `table`'s column-width vector, carries it here.
    #[allow(clippy::too_many_arguments)]
    pub fn streaming_collection(
        widget: &str,
        item_template: RenderExpr,
        data_source: std::sync::Arc<dyn holon_api::ReactiveRowProvider>,
        gap: impl Into<Option<f32>>,
        flow: ItemFlow,
        sort_key: Option<holon_api::render_eval::SortKey>,
        parent_space: Option<crate::render_context::AvailableSpace>,
        child_space_fn: Option<std::sync::Arc<crate::reactive_view::ChildSpaceFn>>,
        virtual_child: Option<crate::reactive_view::VirtualChildSlot>,
        rules: Vec<holon_api::render_types::RuleSpec>,
        context_root_id: Option<String>,
        props: HashMap<String, Value>,
    ) -> Self {
        if widget == "query_result" {
            return Self::from_widget("query_result", props);
        }
        let layout = Self::widget_layout(widget, gap, flow);
        let view = crate::reactive_view::ReactiveView::new_collection(
            crate::reactive_view::CollectionConfig {
                layout,
                item_template,
                sort_key,
                virtual_child,
                rules,
                context_root_id,
            },
            data_source,
            parent_space,
            child_space_fn,
        );
        Self {
            collection: Some(std::sync::Arc::new(view)),
            ..Self::from_widget(widget, props)
        }
    }

    /// Create a static collection node laid out as the registered layout of
    /// the same name. `props` land on the node itself, as in
    /// [`Self::streaming_collection`].
    pub fn static_collection(
        widget: &str,
        items: Vec<ReactiveViewModel>,
        gap: impl Into<Option<f32>>,
        flow: ItemFlow,
        props: HashMap<String, Value>,
    ) -> Self {
        Self::static_collection_laid_out(widget, widget, items, gap, flow, props)
    }

    /// A static collection node named `widget`, laid out as the registered
    /// `layout`.
    pub fn static_collection_laid_out(
        widget: &str,
        layout: &str,
        items: Vec<ReactiveViewModel>,
        gap: impl Into<Option<f32>>,
        flow: ItemFlow,
        props: HashMap<String, Value>,
    ) -> Self {
        if widget == "query_result" {
            return Self {
                children: items.into_iter().map(Arc::new).collect(),
                ..Self::from_widget("query_result", props)
            };
        }
        let layout = Self::widget_layout(layout, gap, flow);
        let view = crate::reactive_view::ReactiveView::new_static_with_layout(items, layout);
        Self {
            collection: Some(std::sync::Arc::new(view)),
            ..Self::from_widget(widget, props)
        }
    }

    fn widget_layout(
        layout: &str,
        gap: impl Into<Option<f32>>,
        flow: ItemFlow,
    ) -> CollectionVariant {
        let mut variant = CollectionVariant::from_name(layout, gap)
            .unwrap_or_else(|| panic!("`{layout}` is not a registered collection layout"));
        variant.flow = flow;
        variant
    }

    /// Create a layout node from a widget name and children.
    pub fn layout(widget: &str, children: Vec<ReactiveViewModel>) -> Self {
        if widget == "columns" {
            return Self::static_collection(
                "columns",
                children,
                16.0,
                ItemFlow::Stacked,
                Default::default(),
            );
        }
        let mut props = HashMap::new();
        match widget {
            "row" => {
                props.insert("gap".to_string(), Value::Float(8.0));
            }
            "column" => {
                props.insert("gap".to_string(), Value::Float(0.0));
            }
            "bottom_dock" => {
                assert_eq!(
                    children.len(),
                    2,
                    "bottom_dock requires exactly 2 slots; got {}",
                    children.len()
                );
            }
            _ => {}
        }
        Self {
            children: children.into_iter().map(Arc::new).collect(),
            ..Self::from_widget(widget, props)
        }
    }

    /// Create a flat tree item with depth metadata.
    ///
    /// Seeds the fold gate from the row's `collapsed` column exactly like
    /// the streaming twin (`wrap_tree_item` in `mutable_tree.rs`) — collapse
    /// is document state, and a gate-less tree_item would render a chevron
    /// no driver can read or flip. Stored as SQLite INTEGER 0/1 on the read
    /// path; Boolean accepted for synthetic rows.
    pub fn tree_item(content: ReactiveViewModel, depth: usize, has_children: bool) -> Self {
        let mut props = HashMap::new();
        props.insert("depth".to_string(), Value::Integer(depth as i64));
        props.insert("has_children".to_string(), Value::Boolean(has_children));
        let collapsed = match content.entity().get("collapsed") {
            Some(Value::Integer(i)) => *i != 0,
            Some(Value::Boolean(b)) => *b,
            _ => false,
        };
        Self {
            children: vec![Arc::new(content)],
            expanded: Some(Mutable::new(!collapsed)),
            ..Self::from_widget("tree_item", props)
        }
    }
}

impl crate::render_interpreter::WithEntity for ReactiveViewModel {
    fn attach_entity(&mut self, entity: Arc<DataRow>, entity_id: Option<EntityUri>) {
        // Replace the data field with a fresh one-shot read-only cell.
        // `attach_entity` is called by `shared_tree_build` for nested
        // children where no shared CDC handle is available — so the new
        // node carries a snapshot, not a shared signal source. Live data
        // sources should construct via `for_row_mutable` on the
        // `RenderContext` instead.
        self.data = Mutable::new(entity).read_only();
        self.bound_id = entity_id;
    }

    fn refused_row(refusal: &holon_api::RowIdUnusable) -> Self {
        Self::error("refused_row", refusal.to_string())
    }

    fn eval_error(message: String) -> Self {
        Self::error("eval_error", message)
    }

    fn builder_panicked(widget: &str, message: String) -> Self {
        Self::error(widget, message)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use futures_signals::signal::Mutable;
    use holon_api::RenderExpr;
    use holon_api::Value;

    use super::*;

    #[test]
    fn a_row_text_that_names_no_entity_gives_no_entity_name() {
        let named = |key: &str, text: &str| {
            let row = DataRow::from([(key.to_string(), Value::String(text.to_string()))]);
            ReactiveViewModel::leaf("text", Value::Null)
                .with_entity(Arc::new(row))
                .entity_name()
        };
        assert_eq!(named("id", "has space:1"), None);
        assert_eq!(named("entity_name", "has space"), None);
        assert_eq!(
            named("id", "todoist_task:1"),
            Some(EntityName::parse_named("todoist-task").unwrap())
        );
    }

    #[test]
    #[should_panic(expected = "not a registered collection layout")]
    fn a_collection_over_an_unregistered_layout_is_a_programming_error() {
        ReactiveViewModel::static_collection(
            "question_options",
            Vec::new(),
            8.0,
            ItemFlow::Stacked,
            HashMap::new(),
        );
    }

    fn make_data(task_state: &str) -> Arc<DataRow> {
        Arc::new(
            [
                ("id".to_string(), Value::String("block:1".to_string())),
                ("content".to_string(), Value::String("hello".to_string())),
                (
                    "task_state".to_string(),
                    Value::String(task_state.to_string()),
                ),
            ]
            .into_iter()
            .collect(),
        )
    }

    fn state_toggle_expr() -> RenderExpr {
        RenderExpr::FunctionCall {
            name: "state_toggle".to_string(),
            args: vec![],
        }
    }

    fn row_expr() -> RenderExpr {
        RenderExpr::FunctionCall {
            name: "row".to_string(),
            args: vec![],
        }
    }

    /// Architectural regression guard for the task-state-toggle bug.
    ///
    /// The bug used to be: a row's `state_toggle` child snapshotted the
    /// row data at build time, so CDC updates to the row never made it
    /// into the child's `data`/`props`. The fix is the one-writer
    /// architecture: `ReactiveRowSet` owns the only writable `Mutable`,
    /// every node holds a `ReadOnlyMutable` clone of the same cell, and
    /// leaves spawn signal subscriptions that re-derive their props on
    /// every per-row write.
    ///
    /// This test reproduces the contract at the data-cell level (no full
    /// builder pipeline): one writable cell shared by parent + child, a
    /// signal subscription on the child that updates its props, then
    /// flush the runtime and assert the child sees the new value.
    #[tokio::test(flavor = "current_thread")]
    async fn shared_data_cell_updates_propagate_to_state_toggle_child() {
        use futures_signals::signal::SignalExt;

        let old_data = make_data("TODO");

        // The CDC writer's cell. Only this `Mutable` ever calls `.set()`.
        let cell = Mutable::new(old_data.clone());
        let row_data = cell.read_only();
        let toggle_data = cell.read_only();

        // Build a state_toggle child whose `data` is a read-only clone of
        // the cell. Initial props mirror the row's current task_state.
        let state_toggle = Arc::new(ReactiveViewModel {
            expr: Mutable::new(state_toggle_expr()),
            data: toggle_data.clone(),
            props: Mutable::new(
                [
                    ("field".to_string(), Value::String("task_state".to_string())),
                    ("current".to_string(), Value::String("TODO".to_string())),
                    ("label".to_string(), Value::String("TODO".to_string())),
                ]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        });

        // The leaf's signal subscription — re-derives `current` and
        // `label` from the row signal on every emission. In production
        // this lives inside the `state_toggle` builder; here we set it up
        // by hand so the test stays self-contained. The `_subscription`
        // local owns the task and aborts it when the test scope ends.
        let _subscription = {
            let props = state_toggle.props.clone();
            let task = tokio::spawn(toggle_data.signal_cloned().for_each(move |row| {
                let new_state = row
                    .get("task_state")
                    .and_then(|v| v.as_string())
                    .unwrap_or("")
                    .to_string();
                let mut p = props.lock_mut();
                p.insert("current".to_string(), Value::String(new_state.clone()));
                p.insert("label".to_string(), Value::String(new_state));
                async {}
            }));
            DropTask::new(task)
        };

        // Build the parent row, sharing the same cell.
        let row = ReactiveViewModel {
            expr: Mutable::new(row_expr()),
            data: row_data,
            children: vec![state_toggle.clone()],
            ..Default::default()
        };

        // Simulate a CDC write — the `Mutable` is the sole writer.
        let new_data = make_data("DONE");
        cell.set(new_data.clone());

        // Yield the runtime so the subscription task gets to run.
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        // Parent's data reflects the CDC write — same Arc<MutableState>.
        assert_eq!(
            row.data
                .get_cloned()
                .get("task_state")
                .and_then(|v| v.as_string())
                .unwrap(),
            "DONE",
            "parent data must reflect the CDC update via shared cell"
        );

        // Child's data also reflects it — same shared cell, no tree walk.
        let child_data = state_toggle.data.get_cloned();
        assert_eq!(
            child_data
                .get("task_state")
                .and_then(|v| v.as_string())
                .unwrap_or(""),
            "DONE",
            "child data must reflect the CDC update via shared cell"
        );

        // Child's derived props reflect it via the signal subscription.
        let child_props = state_toggle.props.get_cloned();
        assert_eq!(
            child_props
                .get("current")
                .and_then(|v| v.as_string())
                .unwrap_or(""),
            "DONE",
            "child's signal subscription must re-derive `current` from new data"
        );
    }

    #[test]
    fn click_intent_returns_none_for_node_without_click_op() {
        let node = ReactiveViewModel::default();
        assert!(node.click_intent().is_none());
    }

    #[test]
    fn click_intent_builds_from_click_triggered_op() {
        use holon_api::render_types::ClickModifiers;
        use holon_api::render_types::OperationDescriptor;
        use holon_api::render_types::OperationWiring;
        use holon_api::render_types::Trigger;

        let mut bound = HashMap::new();
        bound.insert("region".to_string(), Value::String("main".into()));
        bound.insert("block_id".to_string(), Value::String("block:doc-42".into()));

        let mut node = ReactiveViewModel::default();
        node.operations.push(OperationWiring {
            modified_param: String::new(),
            descriptor: OperationDescriptor {
                entity_name: holon_api::EntityName::new("navigation"),
                name: "focus".into(),
                trigger: Some(Trigger::Click {
                    modifiers: ClickModifiers::none(),
                }),
                bound_params: bound.clone(),
                entity_short_name: String::new(),
                id_column: "id".to_string(),
                display_name: String::new(),
                description: String::new(),
                required_params: vec![],
                optional_params: vec![],
                affected_fields: vec![],
                target_scope: holon_api::TargetScope::Block,
                boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
                menu_exposure: holon_api::MenuExposure::NotListed {
                    surface: holon_api::NonMenuSurface::Test,
                },
                marking_delta: holon_api::marking::MarkingDelta::Undeclared,
                guard: holon_api::pattern::OpGuard::None,
                arcs: holon_api::arcs::TransitionArcs::Undeclared,
            },
        });

        let intent = node
            .click_intent()
            .expect("click_intent should return Some for a click-bound node");
        assert_eq!(intent.entity_name.as_str(), "navigation");
        assert_eq!(intent.op_name, "focus");
        assert_eq!(intent.params, bound);
    }

    #[test]
    fn intent_for_modifiers_disambiguates_shift_from_plain() {
        use holon_api::render_types::ClickModifiers;
        use holon_api::render_types::OperationDescriptor;
        use holon_api::render_types::OperationWiring;
        use holon_api::render_types::Trigger;

        let mut node = ReactiveViewModel::default();
        node.operations.push(OperationWiring {
            modified_param: String::new(),
            descriptor: OperationDescriptor {
                entity_name: holon_api::EntityName::new("navigation"),
                name: "focus".into(),
                trigger: Some(Trigger::Click {
                    modifiers: ClickModifiers::none(),
                }),
                entity_short_name: String::new(),
                id_column: "id".to_string(),
                display_name: String::new(),
                description: String::new(),
                required_params: vec![],
                optional_params: vec![],
                affected_fields: vec![],
                bound_params: Default::default(),
                target_scope: holon_api::TargetScope::Block,
                boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
                menu_exposure: holon_api::MenuExposure::NotListed {
                    surface: holon_api::NonMenuSurface::Test,
                },
                marking_delta: holon_api::marking::MarkingDelta::Undeclared,
                guard: holon_api::pattern::OpGuard::None,
                arcs: holon_api::arcs::TransitionArcs::Undeclared,
            },
        });
        node.operations.push(OperationWiring {
            modified_param: String::new(),
            descriptor: OperationDescriptor {
                entity_name: holon_api::EntityName::new("navigation"),
                name: "focus_pin".into(),
                trigger: Some(Trigger::Click {
                    modifiers: ClickModifiers::shift(),
                }),
                entity_short_name: String::new(),
                id_column: "id".to_string(),
                display_name: String::new(),
                description: String::new(),
                required_params: vec![],
                optional_params: vec![],
                affected_fields: vec![],
                bound_params: Default::default(),
                target_scope: holon_api::TargetScope::Block,
                boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
                menu_exposure: holon_api::MenuExposure::NotListed {
                    surface: holon_api::NonMenuSurface::Test,
                },
                marking_delta: holon_api::marking::MarkingDelta::Undeclared,
                guard: holon_api::pattern::OpGuard::None,
                arcs: holon_api::arcs::TransitionArcs::Undeclared,
            },
        });

        let plain = node
            .intent_for_modifiers(ClickModifiers::none())
            .expect("plain click resolves");
        assert_eq!(plain.op_name, "focus");

        let shift = node
            .intent_for_modifiers(ClickModifiers::shift())
            .expect("shift+click resolves");
        assert_eq!(shift.op_name, "focus_pin");

        // No alt-bound op; alt-click yields None.
        assert!(node.intent_for_modifiers(ClickModifiers::alt()).is_none());
    }

    #[test]
    fn click_intent_ignores_keychord_triggered_ops() {
        use holon_api::render_types::OperationDescriptor;
        use holon_api::render_types::OperationWiring;
        use holon_api::render_types::Trigger;

        let mut node = ReactiveViewModel::default();
        node.operations.push(OperationWiring {
            modified_param: String::new(),
            descriptor: OperationDescriptor {
                entity_name: holon_api::EntityName::new("block"),
                name: "cycle_task_state".into(),
                trigger: Some(Trigger::KeyChord {
                    chord: holon_api::KeyChord::new(&[holon_api::Key::Cmd, holon_api::Key::Enter]),
                }),
                entity_short_name: String::new(),
                id_column: "id".to_string(),
                display_name: String::new(),
                description: String::new(),
                required_params: vec![],
                optional_params: vec![],
                affected_fields: vec![],
                bound_params: Default::default(),
                target_scope: holon_api::TargetScope::Block,
                boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
                menu_exposure: holon_api::MenuExposure::Listed {
                    surfaces: holon_api::SurfaceSet {
                        slash_menu: true,
                        action_bar: false,
                    },
                },
                marking_delta: holon_api::marking::MarkingDelta::Undeclared,
                guard: holon_api::pattern::OpGuard::None,
                arcs: holon_api::arcs::TransitionArcs::Undeclared,
            },
        });

        assert!(
            node.click_intent().is_none(),
            "key-chord-only op must not be treated as a click action"
        );
    }

    // ── LazyReactiveSlot semantics ─────────────────────────────────────
    //
    // These tests pin the lifecycle decisions from
    // `devlog/2026-05-15-lazy-expand-toggle-plan.md`:
    //   1. Closed gate → no materialisation.
    //   2. First open → thunk fires exactly once.
    //   3. Re-snapshot while open → cache hit, thunk does not re-fire.
    //   4. Close again → cache preserved (subscriptions stay live; this is the
    //      conscious "no suspend-on-collapse" choice).
    //   5. Re-open → cache hit, still no thunk re-fire.

    fn counting_thunk() -> (
        Arc<dyn Fn() -> ReactiveViewModel + Send + Sync>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = counter.clone();
        let thunk: Arc<dyn Fn() -> ReactiveViewModel + Send + Sync> = Arc::new(move || {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ReactiveViewModel::text("materialised")
        });
        (thunk, counter)
    }

    #[test]
    fn lazy_slot_closed_gate_does_not_materialise() {
        let (thunk, counter) = counting_thunk();
        let gate = Mutable::new(false);
        let slot = LazyReactiveSlot::new(gate.read_only(), thunk);

        assert!(slot.materialize_if_gated().is_none());
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!slot.is_materialised());
    }

    #[test]
    fn lazy_slot_open_gate_materialises_once_and_caches() {
        let (thunk, counter) = counting_thunk();
        let gate = Mutable::new(false);
        let slot = LazyReactiveSlot::new(gate.read_only(), thunk);

        gate.set(true);
        let first = slot.materialize_if_gated().expect("gate open → Some");
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);

        let second = slot.materialize_if_gated().expect("cache hit → Some");
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "thunk must not re-fire on cached read"
        );
        assert!(Arc::ptr_eq(&first, &second), "cache returns the same Arc");
    }

    #[test]
    fn lazy_slot_cache_survives_gate_close_and_reopen() {
        let (thunk, counter) = counting_thunk();
        let gate = Mutable::new(true);
        let slot = LazyReactiveSlot::new(gate.read_only(), thunk);

        let first = slot.materialize_if_gated().expect("gate open → Some");
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);

        gate.set(false);
        assert!(
            slot.materialize_if_gated().is_none(),
            "a closed gate shows nothing"
        );
        assert!(slot.is_materialised(), "cache preserved across close");
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);

        gate.set(true);
        let after_reopen = slot.materialize_if_gated().expect("re-open → Some");
        assert!(Arc::ptr_eq(&first, &after_reopen));
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "thunk fires at most once across the slot's lifetime"
        );
    }

    #[test]
    fn push_down_lazy_slot_preserves_cache_across_rebuild() {
        let (old_thunk, old_counter) = counting_thunk();
        let old_gate = Mutable::new(true);
        let old_slot = Some(LazyReactiveSlot::new(old_gate.read_only(), old_thunk));
        old_slot
            .as_ref()
            .unwrap()
            .materialize_if_gated()
            .expect("old materialised");
        let old_cached = old_slot.as_ref().unwrap().cache.get_cloned();
        assert!(old_cached.is_some());
        assert_eq!(old_counter.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Fresh build produces an unmaterialised slot (typical: builder
        // creates a brand-new Mutable<bool> = false on every rebuild).
        let (fresh_thunk, fresh_counter) = counting_thunk();
        let fresh_gate = Mutable::new(false);
        let fresh_slot = Some(LazyReactiveSlot::new(fresh_gate.read_only(), fresh_thunk));

        let merged = ReactiveViewModel::push_down_lazy_slot(&old_slot, &fresh_slot)
            .expect("merged slot present");
        // Cache must carry forward — push_down_lazy_slot's contract.
        assert!(
            merged.cache.get_cloned().is_some(),
            "merged slot must keep the old cache"
        );
        // Reading the merged slot must NOT re-fire either thunk; cache wins.
        let post_merge_gate = Mutable::new(true);
        let merged_with_open_gate = LazyReactiveSlot {
            cache: merged.cache.clone(),
            ..LazyReactiveSlot::new(post_merge_gate.read_only(), merged.thunk.clone())
        };
        merged_with_open_gate.materialize_if_gated().unwrap();
        assert_eq!(
            fresh_counter.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "fresh thunk must not be invoked when cache carries content forward"
        );
        assert_eq!(old_counter.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    fn expand_toggle_node(
        row_id: &str,
        operations: Vec<OperationWiring>,
    ) -> Arc<ReactiveViewModel> {
        let data: Arc<DataRow> = Arc::new(
            [("id".to_string(), Value::String(row_id.to_string()))]
                .into_iter()
                .collect(),
        );
        Arc::new(ReactiveViewModel {
            expr: Mutable::new(RenderExpr::FunctionCall {
                name: "expand_toggle".to_string(),
                args: vec![],
            }),
            data: Mutable::new(data).read_only(),
            // `target_id` IS the row id, scheme and all — the shadow builder
            // writes `row["id"]` verbatim. Deriving it here (rather than taking
            // it as a second argument) keeps the fixture from expressing a node
            // the real builder cannot produce.
            props: Mutable::new(
                [("target_id".to_string(), Value::String(row_id.to_string()))]
                    .into_iter()
                    .collect(),
            ),
            expanded: Some(Mutable::new(false)),
            operations,
            ..Default::default()
        })
    }

    /// The walk carries the node's WIRING out with the gate, not just the gate.
    ///
    /// This is what lets `ReactiveEngineDriver::set_block_expanded` hand the
    /// node's own `operations`/entity/row id to `expand_toggle_effects` instead
    /// of hardcoding `("block", "set_field")`: a wired node yields the document
    /// write, and an UNWIRED one yields none, which is the case a hardcoded
    /// driver dispatched a write production would never have sent.
    #[test]
    fn find_expand_toggle_carries_the_nodes_wiring() {
        let wired = ReactiveViewModel {
            expr: Mutable::new(row_expr()),
            children: vec![expand_toggle_node(
                "block:a",
                vec![crate::expand_toggle::test_set_field_wiring()],
            )],
            ..Default::default()
        };
        let found = wired
            .find_expand_toggle("block:a")
            .expect("nested expand_toggle must be found");
        assert_eq!(found.row_id, Some(EntityUri::block("a")));
        assert_eq!(found.entity_name, Some(EntityName::new("block")));

        let fx = crate::expand_toggle::expand_toggle_effects(
            "block:a",
            true,
            &found.operations,
            found.entity_name.as_ref(),
            found.row_id.as_ref(),
        );
        assert_eq!(fx.view_store, ("block:a".to_string(), true));
        let intent = fx.intent.expect("wired node must yield the document write");
        assert_eq!(
            intent.params.get("value"),
            Some(&Value::Boolean(false)),
            "expanding clears `collapsed`"
        );

        let unwired = ReactiveViewModel {
            expr: Mutable::new(row_expr()),
            children: vec![expand_toggle_node("block:b", vec![])],
            ..Default::default()
        };
        let found = unwired
            .find_expand_toggle("block:b")
            .expect("unwired expand_toggle must still be found");
        assert!(found.operations.is_empty());
        let fx = crate::expand_toggle::expand_toggle_effects(
            "block:b",
            true,
            &found.operations,
            found.entity_name.as_ref(),
            found.row_id.as_ref(),
        );
        assert_eq!(fx.view_store, ("block:b".to_string(), true));
        assert!(
            fx.intent.is_none(),
            "an unwired node folds view-locally — no document write"
        );
    }

    /// A `target_id` no node carries resolves to nothing, so the driver takes
    /// its embedded-page branch instead of poking an unrelated gate.
    #[test]
    fn find_expand_toggle_misses_on_unknown_target() {
        let tree = ReactiveViewModel {
            expr: Mutable::new(row_expr()),
            children: vec![expand_toggle_node("block:a", vec![])],
            ..Default::default()
        };
        assert!(tree.find_expand_toggle("block:zzz").is_none());
    }

    /// The lookup key is the SCHEMED id, and a stripped one matches nothing.
    ///
    /// Stripping `block:` before the lookup made the driver's mounted-gate
    /// branch dead for every real node — it silently fell through to the
    /// embedded-page branch and wrote no document field. Nothing caught it
    /// because the store keys scheme-agnostically, so only this comparison ever
    /// saw the difference.
    #[test]
    fn find_expand_toggle_requires_the_schemed_id() {
        let tree = ReactiveViewModel {
            expr: Mutable::new(row_expr()),
            children: vec![expand_toggle_node("block:a", vec![])],
            ..Default::default()
        };
        assert!(
            tree.find_expand_toggle("block:a").is_some(),
            "the schemed id — what the builder stores — must match"
        );
        assert!(
            tree.find_expand_toggle("a").is_none(),
            "a stripped id must NOT match; a caller that strips is looking up a key no \
             expand_toggle node ever carries"
        );
    }

    /// `ViewModel::live_block` takes a typed `EntityUri`, so a `block_id`
    /// prop that names no entity means something skipped that boundary. The
    /// snapshot feeds every frontend, so it refuses in the snapshot's own
    /// error node rather than unwinding and blanking all of them.
    #[test]
    fn a_live_block_snapshot_with_an_unusable_block_id_is_an_error_node() {
        let mut props: HashMap<String, Value> = HashMap::new();
        props.insert("block_id".to_string(), Value::String("my task".to_string()));
        let node = ReactiveViewModel::from_widget("live_block", props);

        match node.snapshot().kind {
            ViewKind::Error { message } => assert!(
                message.contains("my task"),
                "the error must name the block_id, got {message:?}"
            ),
            other => panic!("expected an error node, got {other:?}"),
        }
    }

    /// The `live_query` builder always writes the template into the props, so
    /// a node without a readable one came from somewhere that skipped it — and
    /// the silently-absent template is the defect this arm exists to refuse
    /// (`2026-09-20-snapshot-conversion-drops-live-query-render-expr`).
    #[test]
    fn a_live_query_snapshot_without_a_readable_render_expr_is_an_error_node() {
        for missing in [None, Some(Value::Integer(5))] {
            let mut props: HashMap<String, Value> = HashMap::new();
            props.insert(
                "query_context_id".to_string(),
                Value::String("block:42".to_string()),
            );
            if let Some(value) = missing.clone() {
                props.insert("render_expr".to_string(), value);
            }
            let node = ReactiveViewModel::from_widget("live_query", props);

            match node.snapshot().kind {
                ViewKind::Error { message } => assert!(
                    message.contains("render_expr") && message.contains("block:42"),
                    "the error must name the prop and the node, got {message:?}"
                ),
                other => panic!("{missing:?}: expected an error node, got {other:?}"),
            }
        }
    }
}
