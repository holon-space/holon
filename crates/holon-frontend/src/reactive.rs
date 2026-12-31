//! Reactive middle layer using futures-signals.
//!
//! Replaces CdcAccumulator + BlockWatchRegistry + AppState with a single
//! reactive cache. Each watched block or live query gets a
//! `ReactiveRenderedRows` that IS the cache, the accumulator, AND the signal
//! source.
//!
//! ```text
//! Turso IVM → UiEvent → ReactiveRenderedRows → Signal<ViewModel> → Stream → Frontend
//!                        (IS the cache)         (IS the join)       (IS the API)
//! ```

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use fluxdi::Injector;
use fluxdi::Provider;
use fluxdi::Shared;
use futures_signals::map_ref;
use futures_signals::signal::Mutable;
use futures_signals::signal::ReadOnlyMutable;
use futures_signals::signal::Signal;
use futures_signals::signal::SignalExt;
use futures_signals::signal_map::MutableBTreeMap;
use futures_signals::signal_vec::SignalVec;
use futures_signals::signal_vec::SignalVecExt;
use holon_api::EntityUri;
use holon_api::NavigationOp;
use holon_api::QueryLanguage;
use holon_api::ReactiveRowProvider;
use holon_api::lifecycle::SessionShutdown;
use holon_api::ptr_identity;
use holon_api::render_types::RenderExpr;
use holon_api::streaming::UiEvent;
use holon_api::widget_spec::DataRow;
use holon_api::widget_spec::EnrichedRow;

use crate::FrontendSession;
use crate::WidgetState;
use crate::dispatch_task::MarkedTask;
use crate::reactive_view_model::ReactiveViewModel;
use crate::render_context::RenderContext;
use crate::render_interpreter::RenderInterpreter;
use crate::view_model::ViewModel;

/// Shared signature for `structural_signal`/`reactive_signal` interpret
/// callbacks.
type InterpretFn = Arc<dyn Fn(&RenderExpr, &[Arc<DataRow>]) -> ReactiveViewModel + Send + Sync>;

/// Callback invoked when a dispatched operation fails, with the error message.
type OpFailureSink = Arc<dyn Fn(String) + Send + Sync>;

/// Cloned `Mutable` handles for the focus signal + pending caret seed.
type FocusHandles = (
    Mutable<Option<EntityUri>>,
    Mutable<Option<(EntityUri, usize)>>,
);

// ── BuilderServices trait ───────────────────────────────────────────────

/// Narrow capabilities available to builders during interpretation.
///
/// `ReactiveEngine` implements this. Builders never see `FrontendSession`
/// or `ReactiveEngine` directly — they call these methods through
/// `ctx.services` (an `Arc<dyn BuilderServices>`).
///
/// On the "headless / stub" defaults below: the E2E PBTs do NOT use a
/// stub. They run windowless (no GPUI surface) but drive the real
/// `ReactiveEngine`, which overrides every method here — focus tracking,
/// provider cache, viewport, keybindings, dispatch. The DI container
/// resolves `ReactiveEngine` and registers it as the `BuilderServices`
/// (see `test_environment.rs`), so PBT fidelity is intact. The
/// stub-returning defaults exist only for the two genuinely
/// non-interactive impls: holon-app's `HeadlessBuilderServices` (the MCP
/// `describe_ui` path) and `StubBuilderServices` (gpui layout/gallery tests).
/// "headless" in the per-method docs is a misnomer for "these two stub impls" —
/// it does not mean the windowless PBT harness.
pub trait BuilderServices: Send + Sync {
    /// Interpret `expr` against `ctx` using this services' shadow interpreter.
    ///
    /// The implementation passes `self` as `&dyn BuilderServices` to the
    /// interpreter so recursive builder calls stay inside the same engine.
    /// This is the one and only entry point for row interpretation in the
    /// reactive pipeline — no caller ever touches `RenderInterpreter` directly.
    fn interpret(&self, expr: &RenderExpr, ctx: &RenderContext) -> ReactiveViewModel;

    /// Every name a render-DSL call evaluated in `ctx` can refer to, from this
    /// services' shadow interpreter: what any argument evaluation in a render
    /// resolves calls through.
    fn value_fn_lookup<'a>(
        &'a self,
        ctx: &'a RenderContext,
    ) -> Box<dyn holon_api::render_eval::ValueFnLookup + 'a>;

    /// The `args` of a call that is no widget (an operation's params),
    /// evaluated against `ctx`'s row through [`Self::value_fn_lookup`]: every
    /// arg needs a value.
    fn resolve_args(
        &self,
        args: &[holon_api::render_types::Arg],
        ctx: &RenderContext,
    ) -> Result<holon_api::render_eval::ResolvedArgs, holon_api::computation::ComputeError> {
        holon_api::render_eval::resolve_args_with(
            args,
            &holon_api::render_eval::EvalEnv::of_row(ctx.row()),
            &*self.value_fn_lookup(ctx),
        )
    }

    /// Return an owned handle to this services instance.
    ///
    /// Needed by widgets that capture services for deferred interpretation
    /// (lazy slots, suspendable subscriptions): `expand_toggle`, tabs,
    /// `view_mode_switcher`.
    ///
    /// REQUIRED on purpose — it used to carry a panicking default, and every
    /// impl that never thought about lazy widgets inherited that panic without
    /// stating it. An impl that genuinely cannot hand out a handle (one whose
    /// per-instance state a copy would silently drop) says so in its own body,
    /// naming itself and the reason.
    fn clone_arc(&self) -> Arc<dyn BuilderServices>;

    /// Get the current (RenderExpr, Vec<Arc<DataRow>>) for a block, ensuring a
    /// watcher is running.
    fn get_block_data(&self, id: &EntityUri) -> (RenderExpr, Vec<Arc<DataRow>>);

    /// The live authority on whether a scheme-shaped link target names a
    /// registered entity. Deliberately has NO default: a built-ins-only default
    /// would silently make every impl report unregistered schemes as broken
    /// forever, which is exactly the bug live classification removes.
    fn link_classifier(&self) -> &holon_api::link_parser::LinkTargetClassifier;

    /// Resolve the entity profile for a data row. Returns `None` when no entity
    /// type could be inferred.
    fn resolve_profile(&self, row: &DataRow) -> Option<holon_api::RenderProfile>;

    /// [`Self::resolve_profile`] without the copy: interpretation resolves a
    /// profile per row, and a profile carries every variant and operation.
    fn resolve_profile_shared(&self, row: &DataRow) -> Option<Arc<holon_api::RenderProfile>> {
        self.resolve_profile(row).map(Arc::new)
    }

    /// Mutable holding the current profile registry snapshot.
    ///
    /// Each rebuild swaps in a fresh `Arc<ProfileCache>`, firing the signal.
    /// `render_entity` reads the current profile inside `interpret`, but
    /// `interpret_row` only re-runs on per-row data changes — so a
    /// profile-only edit otherwise leaves already-rendered items frozen at
    /// the pre-mutation profile. Collection drivers subscribe to this
    /// signal and trigger a full re-interpret when it fires.
    ///
    /// Default: an empty cache that never changes (for stub/headless services).
    fn profile_signal(&self) -> Mutable<Arc<holon_api::entity_profile::ProfileCache>> {
        Mutable::new(Arc::new(holon_api::entity_profile::ProfileCache::empty()))
    }

    /// Get the virtual child config for an entity type, if declared in its
    /// profile.
    fn virtual_child_config(
        &self,
        _: &str,
    ) -> Option<holon_api::entity_profile::VirtualChildConfig> {
        None
    }

    /// Advice rows to weave as read-only children under `anchor` (ADR 0022),
    /// already synthesized (rank-ordered `DataRow`s, `parent_id = anchor`,
    /// occurrence-keyed columns). Empty when no active rule matches / not yet
    /// computed. A SYNCHRONOUS pure read of the pre-populated session sidecar —
    /// mirrors [`Self::virtual_child_config`]; every
    /// stub/headless-without-advice service keeps the default (empty), so
    /// snapshots stay byte-identical.
    // ALLOW(unused_param): trait default; overriding impls bind `anchor`
    fn advice_children(&self, _: &EntityUri) -> Vec<Arc<DataRow>> {
        Vec::new()
    }

    /// Entity-level operations (keyed by id scheme, e.g. `"block"`) — the same
    /// set the renderer attaches to a row of that entity. Used by headless
    /// input paths to build the slash-command menu without a rendered node.
    /// Default: empty (stub/headless services without a resolver).
    fn entity_operations(&self, _: &str) -> Vec<holon_api::render_types::OperationDescriptor> {
        Vec::new()
    }

    /// Whether this frontend starts [`Self::watch_query_live`] for every
    /// `live_query` it shows. That watcher shows a failed query, so the
    /// interpretation does not wait for [`Self::watch_query`] to find it.
    fn watches_live_queries(&self) -> bool {
        false
    }

    /// Compile a query (PRQL/GQL/SQL) and start a live CDC watch, returning
    /// the enriched change stream. SQL compilation happens *behind* this
    /// capability — builders never see SQL strings or the raw Turso stream.
    /// Blocks until the stream is established.
    fn watch_query(
        &self,
        query: &str,
        lang: QueryLanguage,
        ctx: Option<crate::QueryContext>,
    ) -> Result<holon_api::EnrichedChangeStream>;

    /// The one-shot query-execution capability, when a Turso query engine is
    /// wired. `None` for a no-Turso (Loro-only) session. The advice weaver
    /// reaches it via this accessor to run its canonical read as a single
    /// [`holon_api::QueryEngine::execute_query`] — NEVER a watch (see
    /// `crate::advice_weaver`). Default `None` (stub/headless services).
    fn query_engine(&self) -> Option<Arc<dyn holon_api::QueryEngine>> {
        None
    }

    /// Look up widget state by block ID.
    fn widget_state(&self, id: &str) -> WidgetState;

    /// View-local expansion seed for an `expand_toggle` whose `target_id` is
    /// `target_id`: `Some(expanded)` when the user has driven this toggle,
    /// `None` (default) to keep the collapsed-until-clicked default. The
    /// engine-backed impl records the read for fail-loud driver checks. This is
    /// the only mechanism that survives a fresh `snapshot()` for profile-driven
    /// embedded pages (no `collapsed` field). Default `None` keeps every
    /// non-engine `BuilderServices` behaviour-identical.
    fn block_expanded_view(&self, target_id: &str) -> Option<bool> {
        let _ = target_id;
        None
    }

    /// Record the user's expand/collapse intent for `target_id` — the write
    /// side of [`Self::block_expanded_view`], and the ONLY store the
    /// `expand_toggle` gate is seeded from. Every affordance that opens or
    /// closes a toggle (the frontend chevron handler, the test drivers) must
    /// write it, or the next structural rebuild re-seeds from the default and
    /// discards the gesture. Default no-op, paired with the default-`None`
    /// reader: a services impl without a store reads nothing and writes
    /// nowhere.
    fn set_block_expanded_view(&self, target_id: &str, expanded: bool) {
        let _ = (target_id, expanded);
    }

    /// Look up the *explicitly stored* widget state, or `None` when the user
    /// never toggled it. The default treats every widget as explicit (i.e.
    /// preserves the legacy open-by-default semantics); the real session-backed
    /// impl overrides it so [`Self::drawer_open`] can default overlay drawers
    /// closed.
    fn widget_state_explicit(&self, id: &str) -> Option<WidgetState> {
        Some(self.widget_state(id))
    }

    /// Effective open state for a drawer in the given mode.
    ///
    /// An explicit user setting always wins. With no stored state, the default
    /// is mode-dependent: `Shrink` drawers (desktop sidebars that reserve
    /// width) start open, while `Overlay` drawers (narrow/phone layouts
    /// that float over the main panel) start closed — an open-by-default
    /// overlay would obscure the content on first paint.
    fn drawer_open(&self, id: &str, mode: crate::view_model::DrawerMode) -> bool {
        note_read(
            ViewInput::widget_open(id),
            self.view_changes().map_or(0, |changes| changes.now()),
        );
        self.widget_state_explicit(id)
            .map(|s| s.open)
            .unwrap_or_else(|| mode.default_open())
    }

    /// Flip `id`'s drawer open state — the write a plain click on a drawer
    /// handle performs. Single-sourced here so the GPUI handler
    /// (`finalize_sidebar_resize`) and the PBT gesture drivers cannot drift:
    /// the flip inverts [`Self::drawer_open`], so an untracked drawer moves
    /// away from its MODE default rather than from a blanket `open`.
    fn toggle_drawer(&self, id: &str, mode: crate::view_model::DrawerMode) {
        let current = self.drawer_open(id, mode);
        self.set_widget_open(id, !current);
    }

    /// Set a widget's `open` field. Used by self-rendering toggle widgets
    /// (`drawer`, `collapse_toggle`) so the click handler doesn't have to
    /// reach into `FrontendSession` directly. Default impl panics — every
    /// real `BuilderServices` impl must override; the stub providers
    /// (`StubBuilderServices`, ref-state mock) override it as a no-op.
    fn set_widget_open(&self, id: &str, open: bool) {
        let _ = (id, open);
        unimplemented!("BuilderServices::set_widget_open");
    }

    /// Set a widget's stored width. `persist == false` is an in-memory-only
    /// update for live drag-resize; `persist == true` writes through to disk on
    /// release. Default impl panics — every real `BuilderServices` overrides;
    /// the stub providers override it as a no-op.
    fn set_widget_width(&self, id: &str, width: f32, persist: bool) {
        let _ = (id, width, persist);
        unimplemented!("BuilderServices::set_widget_width");
    }

    /// Fire-and-forget operation dispatch.
    ///
    /// Every `dispatch_intent*` method admits its operation at the call
    /// ([`holon_api::OperationEngine::admit`]), so writes land in call order.
    ///
    /// Spawns the operation on the runtime and logs errors. This replaces the
    /// pattern of downcasting to `ReactiveEngine` just to get `session()` +
    /// `runtime_handle()` and calling `dispatch_operation()` manually.
    fn dispatch_intent(&self, intent: crate::operations::OperationIntent);

    /// Persist a single preference synchronously, returning `Err` on a write
    /// failure so the caller (e.g. a GPUI preference field) can surface a
    /// visible degraded-mode toast instead of the process aborting. Preference
    /// writes run inline (blocking file IO) rather than through the async
    /// `dispatch_intent` op path. Default no-ops — stub/headless services do
    /// not persist config.
    fn set_preference(&self, key: &str, value: holon_api::Value) -> Result<()> {
        let _ = (key, value);
        Ok(())
    }

    /// Synchronous operation dispatch — awaits completion and returns the
    /// operation's result.
    ///
    /// Tests, MCP tool handlers, and `ReactiveEngineDriver` want to know when
    /// the operation has actually taken effect (so they can read back state);
    /// they should call this instead of the fire-and-forget `dispatch_intent`.
    /// GPUI click handlers still use `dispatch_intent` because they must not
    /// block the UI thread.
    ///
    /// Default impl delegates to `dispatch_intent` without waiting — only
    /// stub/headless services where the operation has no observable effect
    /// should fall back to the default.
    fn dispatch_intent_sync(
        &self,
        intent: crate::operations::OperationIntent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'static>> {
        self.dispatch_intent(intent);
        Box::pin(std::future::ready(Ok(())))
    }

    /// Disclose a failed fire-and-forget op whose caller has no result to
    /// return. Services without a user-visible surface only log it.
    fn surface_op_failure(&self, entity_name: &str, op_name: &str, err: &anyhow::Error) {
        tracing::error!("Operation {entity_name}.{op_name} failed: {err:#}");
    }

    /// Like [`Self::dispatch_intent`] but returns a `'static` future resolving
    /// to the op's result, so a caller (e.g. the GPUI editor) can await it and
    /// surface a BACKEND failure — template-not-found, missing bindings — as a
    /// visible toast instead of only a log line.
    ///
    /// The `Ok` arm carries [`holon_core::Delivery`] rather than `()`: an
    /// external connector can succeed while telling us it cannot prove the
    /// effect landed, and a caller that collapses that into `Ok(())` reports a
    /// delivery that may never have happened.
    ///
    /// REQUIRED, deliberately. Callers await this to learn when a write landed
    /// and re-read only then; an inherited "instantly proven" would make them
    /// re-read before the write, and the only symptom is the pre-op world
    /// staying on screen. An impl with no backend to await says so explicitly.
    fn dispatch_intent_awaitable(
        &self,
        intent: crate::operations::OperationIntent,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<holon_core::Delivery>> + Send + 'static>,
    >;

    /// Dispatch an intent and await the operation's own RESPONSE PAYLOAD.
    ///
    /// For callers whose optimistic UI must be undone when the engine declines.
    /// The live task-keyword promotion strips the keyword out of the editor
    /// before the write is confirmed; the compound's refusal payload carries
    /// the text it committed verbatim, and that is the only thing that can put
    /// the keyword back. Fire-and-forget dispatch cannot carry it, and no
    /// amount of pre-dispatch freshness checking can replace it: the read and
    /// the engine's guard are not one transaction, so a concurrent writer can
    /// always turn an accepted proposal into a refusal.
    ///
    /// Default: LOUD, not `Ok(None)`. A services impl that cannot return an
    /// operation result must say so — a caller would read a missing payload as
    /// "accepted" and keep its optimistic state.
    fn dispatch_intent_awaiting_result(
        &self,
        intent: crate::operations::OperationIntent,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<holon_api::Value>>> + Send + 'static>,
    > {
        let name = format!("{}.{}", intent.entity_name, intent.op_name);
        Box::pin(std::future::ready(Err(anyhow::anyhow!(
            "dispatch_intent_awaiting_result({name}) is not implemented by this \
             BuilderServices; a caller that needs the operation's payload cannot \
             fall back to fire-and-forget"
        ))))
    }

    /// Follow a click on a *dangling* wiki-link — a `[[Name]]` mark whose
    /// target does not yet resolve to a block. Creates the page chain for
    /// `target` (via the `create_page_from_link` op), then navigates `region`
    /// to the freshly-created leaf page, so the click feels identical to
    /// clicking an already-resolved link (which dispatches `navigation.focus`).
    ///
    /// The leaf page id is a fresh UUID known only from the create op's
    /// response, so the create→navigate step must chain in-process — it cannot
    /// be expressed as two independent fire-and-forget intents. This default
    /// impl fires only the create (stub/headless services have no navigable
    /// `main` region to focus); `ReactiveEngine` overrides it to also navigate.
    fn follow_dangling_link(&self, target: String, region: String) {
        let _ = region;
        self.dispatch_intent(crate::operations::OperationIntent::new(
            holon_api::EntityName::new("block"),
            "create_page_from_link".into(),
            [("target".to_string(), holon_api::Value::String(target))]
                .into_iter()
                .collect(),
        ));
    }

    /// Present an operation at the op_button tap site.
    ///
    /// Routing contract implementers must provide:
    /// - If all of `op.required_params` are satisfied by `ctx_params`
    ///   (typically just `id`): build an `OperationIntent` and dispatch
    ///   immediately.
    /// - If more params are needed: activate a popup param-collection flow
    ///   (same machinery `CommandProvider` drives for the slash menu).
    ///
    /// No default impl — every `BuilderServices` implementer must declare
    /// routing explicitly. Headless / Stub impls **panic** (an `op_button`
    /// should never be interpreted under a non-interactive services
    /// instance, because its YAML branch is gated on `if_space(<600)` in
    /// an interactive session).
    fn present_op(
        &self,
        op: holon_api::render_types::OperationDescriptor,
        ctx_params: HashMap<String, holon_api::Value>,
    );

    /// Get the current UI state for predicate evaluation.
    ///
    /// Returns context variables like `is_focused`, `view_mode` that
    /// `Predicate::evaluate()` can use to pick the active render variant.
    /// Default: empty map (all UI predicates evaluate to false/default).
    fn ui_state(&self, _: &EntityUri) -> HashMap<String, holon_api::Value> {
        HashMap::new()
    }

    /// Current root viewport allocation as an `AvailableSpace`, if known.
    ///
    /// Used by `interpret_pure` / `snapshot_resolved` to seed the root
    /// `RenderContext.available_space` so that top-level `if_space(...)`
    /// and profile-variant `available_*` predicates evaluate against the
    /// live window size. Returns `None` before the platform shell has
    /// pushed an initial viewport.
    fn viewport_snapshot(&self) -> Option<crate::render_context::AvailableSpace> {
        None
    }

    /// Snapshot of the current keybinding registry: operation_name → key chord.
    /// Used by RenderContext::with_operations() to join keybindings into
    /// operations.
    fn key_bindings_snapshot(&self) -> std::collections::BTreeMap<String, holon_api::KeyChord> {
        std::collections::BTreeMap::new()
    }

    /// Journal of the operation intents this services instance dispatched.
    ///
    /// `None` means this instance does not observe its own dispatch (the stub
    /// / headless impls). A caller that needs to report what a gesture DID
    /// must then fail rather than fall back to reporting what a keymap
    /// matched — the two are not the same claim.
    fn dispatch_journal(&self) -> Option<Arc<crate::dispatch_journal::DispatchJournal>> {
        None
    }

    // ── UI state (focus, view mode) ─────────────────────────────────────

    /// Get the currently focused block ID.
    fn focused_block(&self) -> Option<EntityUri> {
        None
    }

    /// The real block an edit applies to, birthing the creation affordance the
    /// caret sits on when that is what it names. `Refused` when the write tier
    /// refuses that birth.
    ///
    /// The ONE place a slot becomes a block. Every edit path resolves through
    /// it — the text sink and the structural-key table alike — so a keystroke
    /// can never reach the backend aimed at an id no block answers to.
    fn caret_block_for_edit(&self) -> Result<crate::creation_slot::EditTarget> {
        use crate::creation_slot::BirthOutcome;
        use crate::creation_slot::EditTarget;
        match crate::row_origin::Caret::from_focus(self.focused_block().as_ref()) {
            crate::row_origin::Caret::Unfocused => Ok(EditTarget::Unfocused),
            crate::row_origin::Caret::Block(id) => Ok(EditTarget::Block(id)),
            crate::row_origin::Caret::Slot(affordance) => {
                Ok(match self.birth_affordance(&affordance)? {
                    BirthOutcome::Born(id) => EditTarget::Block(id),
                    BirthOutcome::Refused(refusal) => EditTarget::Refused(refusal),
                })
            }
        }
    }

    /// Birth the creation affordance `affordance` names, or re-enter the block
    /// already born there.
    ///
    /// The default cannot birth: services with no creation-slot wiring fail
    /// loud rather than hand back an affordance id the backend would reject.
    fn birth_affordance(
        &self,
        affordance: &EntityUri,
    ) -> Result<crate::creation_slot::BirthOutcome> {
        anyhow::bail!("creation affordance {affordance} cannot be birthed by these BuilderServices")
    }

    /// Whether the write tier admits a block write naming `subject`, as its
    /// `id` or `parent_id`. Offer paths ask it so they never offer what the
    /// dispatcher refuses; it discloses nothing, because the write asks again.
    /// Required: services that answer for a tree answer for its offers.
    fn write_tier_admits(&self, subject: &EntityUri) -> bool;

    /// Cloned handle to the focused-block `Mutable`, when this services
    /// instance is backed by a `UiState`. Used by reactive row providers
    /// like `focus_chain` that need a long-lived signal source rather than
    /// a one-shot snapshot.
    ///
    /// `ReactiveEngine` returns `Some` — so the E2E PBTs (which use the real
    /// engine) have full focus tracking. The outer `Option` is NOT
    /// vestigial: it returns `None` for the two non-interactive stub impls
    /// (holon-app's `HeadlessBuilderServices` for MCP, `StubBuilderServices`
    /// for gpui gallery tests), where there is no UI focus to track. The
    /// three callers (`focus_chain`, `chain_ops`, `reactive_view`)
    /// deliberately degrade to empty/suspended on `None` rather than
    /// fabricate a focus.
    fn focused_block_mutable(&self) -> Option<Mutable<Option<EntityUri>>> {
        None
    }

    /// The clock of the view inputs, for services that own a view state;
    /// without one nothing a making reads ever changes.
    fn view_changes(&self) -> Option<ViewChanges> {
        None
    }

    /// Shared handle to the reaper's registry of empty blocks born from a
    /// creation affordance. `None` for stub/headless services, which mount no
    /// affordance and so have nothing to reap.
    fn ephemeral_newborns(&self) -> Option<Arc<crate::creation_slot::EphemeralNewborns>> {
        None
    }

    /// Shared provider cache for reactive value-fn row providers
    /// (`focus_chain`, `ops_of`, ...). Returns `None` for headless /
    /// stub services that don't own a cache; callers must fall back to
    /// constructing providers directly. `ReactiveEngine` returns its
    /// own `provider_cache`.
    fn provider_cache(&self) -> Option<Arc<crate::provider_cache::ProviderCache>> {
        None
    }

    /// Set the currently focused block. Pass `None` to clear focus.
    fn set_focus(&self, _: Option<EntityUri>) {}

    /// Focus `block` and arm a one-shot initial caret offset for the editor
    /// that mounts for it (split → 0, join → boundary, cross-block nav →
    /// placement). The mounting editor reads it via [`peek_caret_seed`]. The
    /// default delegates to `set_focus` (dropping the offset) for services
    /// with no caret to seed.
    fn set_focus_with_caret(&self, block: EntityUri, _: usize) {
        self.set_focus(Some(block));
    }

    /// Read (without consuming) the one-shot initial caret offset armed for
    /// `block` by a split/join/nav focus move. Returns the offset, or `None` —
    /// in which case the mounting editor defaults the caret to end-of-text.
    /// Headless/stub services have no caret to seed.
    fn peek_caret_seed(&self, _: &EntityUri) -> Option<usize> {
        None
    }

    /// Consume (clear) the caret seed armed for `block`, once the mounting
    /// editor has applied it. The seed is a one-shot op-follow-up placement
    /// (split → 0, join → boundary, nav → offset); leaving it armed lets a
    /// LATER user click on the same block re-apply the stale offset, yanking
    /// the caret away from where the click landed (caret-0 → prepend
    /// corruption after split+join, BugFunnel 2026-07-11 row 80). Consuming on
    /// application makes it strictly single-use: a click always derives the
    /// caret from the current buffer. No-op when the armed seed targets a
    /// different block. Headless/stub services have no seed to consume.
    fn consume_caret_seed(&self, _: &EntityUri) {}

    /// Whether an undo/redo armed an authority re-seed for `block`.
    /// A FOCUSED editor is skipped by the render backstop, so this is its only
    /// way to learn that the store changed under it. Headless/stub services
    /// never arm one.
    fn authority_reseed_armed(&self, _: &EntityUri) -> bool {
        false
    }

    /// Clear the armed authority re-seed for `block` when the person changes
    /// the text, which makes the editor the authority.
    fn consume_authority_reseed(&self, _: &EntityUri) {}

    /// Get a [`Cell<String>`] handle for collaborative editing of a block
    /// field. Resolves through the `BlockCellRegistry` (Loro-backed when
    /// LoroModule is loaded). Returns `Err` for headless/stub services
    /// that don't have a LoroDoc, or for blocks not yet present in the
    /// Loro tree.
    /// Whether an editor-cell registry is wired at all.
    ///
    /// Separates the two reasons [`Self::editable_text`] can fail, which a
    /// bare `Err` conflates: no registry in this wiring (a whole leg is
    /// absent), versus this ONE row having no node yet — a creation slot
    /// before its first keystroke, which is ordinary. The first is a wiring
    /// error worth shouting about; the second is expected.
    fn cell_registry_wired(&self) -> bool {
        false
    }

    fn editable_text(&self, _: &EntityUri, _: &str) -> anyhow::Result<crate::cell::Cell<String>> {
        Err(anyhow::anyhow!(
            "editable_text not supported by this BuilderServices implementation"
        ))
    }

    /// Fully-resolved static snapshot of a block's UI tree.
    ///
    /// Interprets the block's render expression against its current data rows,
    /// then recursively resolves every nested `LiveBlock` placeholder by
    /// calling itself for each embedded block. Returns a `ViewModel`
    /// suitable for serialization (MCP `describe_ui`, PBT assertions, TUI
    /// rendering).
    ///
    /// Default implementation composes `get_block_data` +
    /// `interpret_with_source`
    /// + `snapshot_resolved`. Implementors with an optimized watcher path (e.g.
    ///   `ReactiveEngine::ensure_watching`) can override.
    fn snapshot_resolved(&self, block_id: &EntityUri) -> crate::view_model::ViewModel {
        let (expr, rows) = self.get_block_data(block_id);
        let ctx = RenderContext {
            data_rows: rows.into(),
            context_entity: Some(block_id.to_string()),
            ..Default::default()
        }
        .with_optional_space(self.viewport_snapshot());
        let rvm = self.interpret(&expr, &ctx);
        rvm.snapshot_resolved(&|bid| self.snapshot_resolved(bid))
    }

    /// Wait until the first Structure event has been received for a block.
    /// Returns immediately if the block's render expression is already loaded.
    /// Default: returns a ready future (for headless/stub impls that don't
    /// stream).
    fn await_ready(
        &self,
        _: &EntityUri,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::ready(()))
    }

    /// Get a reactive signal for a block's UI. Each call returns an independent
    /// signal that tracks the block's render expression + data.
    fn watch_block_signal(
        &self,
        _: &EntityUri,
    ) -> std::pin::Pin<
        Box<dyn futures_signals::signal::Signal<Item = crate::ReactiveViewModel> + Send>,
    > {
        panic!("watch_block_signal not supported by this BuilderServices implementation")
    }

    /// Watch a block with per-row collection reactivity.
    ///
    /// Returns a `LiveBlock` whose tree has ReactiveView nodes that self-manage
    /// their streaming pipelines. `structural_changes` fires only on render
    /// expression changes.
    fn watch_live(&self, _: &EntityUri, _: Arc<dyn BuilderServices>) -> crate::LiveBlock {
        panic!("watch_live not supported by this BuilderServices implementation")
    }

    /// Stop watching a block and release its reactive state (watchers,
    /// MutableVec items). No-op by default. Implemented by ReactiveEngine.
    fn unwatch(&self, _: &EntityUri) {}

    /// Watch a live query with per-row collection reactivity.
    ///
    /// Returns the engine's watcher key (pass it to [`Self::unwatch`] to
    /// release the query watcher) and a `LiveBlock` whose tree has
    /// ReactiveView nodes that self-manage their streaming pipelines.
    /// `structural_changes` fires only on render-expression / ui-generation
    /// changes — data-only changes update the tree in place. Takes the
    /// source query + language; compilation happens behind the query
    /// capability.
    fn watch_query_live(
        &self,
        _: String,
        _: QueryLanguage,
        _: holon_api::render_types::RenderExpr,
        _: Option<WatchContext>,
        _: Arc<dyn BuilderServices>,
    ) -> (EntityUri, crate::LiveBlock) {
        panic!("watch_query_live not supported by this BuilderServices implementation")
    }

    /// Every named row source a collection in this services tree can be built
    /// over ([`holon_api::row_source`]).
    ///
    /// Default: the empty registry. An impl that registers no named source HAS
    /// none, so `parse_named` refuses every name and says the registered set is
    /// empty — the builder paints that refusal rather than an empty collection,
    /// which would be indistinguishable from a source that matched nothing.
    fn row_sources(&self) -> Arc<holon_api::row_source::RowSourceRegistry> {
        static EMPTY: std::sync::OnceLock<Arc<holon_api::row_source::RowSourceRegistry>> =
            std::sync::OnceLock::new();
        EMPTY
            .get_or_init(|| Arc::new(holon_api::row_source::RowSourceRegistry::new()))
            .clone()
    }

    /// What `row_notice()` listens to. Default: a holder without a feed, so no
    /// row ever shows a notice.
    fn row_notices(&self) -> Arc<crate::row_notices::RowNotices> {
        static EMPTY: std::sync::OnceLock<Arc<crate::row_notices::RowNotices>> =
            std::sync::OnceLock::new();
        EMPTY.get_or_init(Arc::default).clone()
    }

    /// Build a live tree over a named source's rows — the `Named` counterpart
    /// of [`Self::watch_query_live`].
    ///
    /// No watcher key and no `WatchGuard`: the rows come from a holder this
    /// process already owns, so there is nothing to start and nothing to
    /// release. Panics by default for the reason `watch_query_live` does — an
    /// impl that cannot serve a named source must say so rather than hand back
    /// an empty tree.
    fn named_source_live(
        &self,
        _: &holon_api::row_source::NamedSource,
        _: holon_api::render_types::RenderExpr,
        _: Arc<dyn BuilderServices>,
    ) -> crate::LiveBlock {
        panic!("named_source_live not supported by this BuilderServices implementation")
    }

    /// Tokio runtime handle for spawning subscriptions (editor/popup providers,
    /// reactive watchers). Replaces the side-channel `rt_handle` field that
    /// used to live on `GpuiRenderContext`. Impls without a runtime must still
    /// panic loudly (fail loud per CLAUDE.md) — never return a dummy handle.
    fn runtime_handle(&self) -> tokio::runtime::Handle;

    /// The watermark a started collection driver reports to. `None` where no
    /// window settles on it.
    fn ui_watermark(&self) -> Option<Arc<crate::render_epoch::UiWatermark>> {
        None
    }

    /// Optional runtime handle — `Some` for live frontends with a tokio
    /// runtime, `None` for sync-only contexts (PBT reference model, shadow
    /// interpretation). Builders that spawn signal subscriptions to derive
    /// reactive props (e.g. `state_toggle`'s `data` → `current`/`label`
    /// derivation) should consult this *first* and skip the subscription
    /// when no runtime is available — those call sites build a snapshot
    /// once and don't need live updates.
    fn try_runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        Some(self.runtime_handle())
    }

    /// Authority for detached operation dispatch. Defaults to the runtime this
    /// impl already hands out, so an impl overrides it only to take control of
    /// when spawned work runs.
    fn spawner(&self) -> Arc<dyn holon_api::spawner::Spawner> {
        Arc::new(holon_api::spawner::TokioSpawner::new(self.runtime_handle()))
    }

    /// Enumerate the vault's templates (blocks carrying the `template`
    /// property) for the slash-command picker. Default empty — a stub/headless
    /// service without a block projection offers no templates. The engine impl
    /// reads the block snapshot; the result feeds `CommandProvider`'s
    /// per-template entries.
    fn list_templates(&self) -> Vec<crate::template_placement::TemplateChoice> {
        Vec::new()
    }

    /// Resolve a single block's fields (content, parent) by id, out of the
    /// block projection — the picker's placement decision needs the REAL block,
    /// not the editor's id-only `context_params`. Default `None` (stub/headless
    /// service without a projection). The engine impl reads the snapshot.
    fn resolve_block(&self, _: &str) -> Option<holon_api::block::Block> {
        None
    }

    /// Search entities matching `filter` for the `[[` link-autocomplete
    /// popup. Minimal async capability that replaces the
    /// `Arc<FrontendSession>` plumb line through the editor. The search SQL
    /// lives behind the query capability; headless/stub impls without a
    /// backend return `Err`.
    fn search_link_candidates(
        &self,
        filter: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<holon_api::LinkCandidate>>>
                + Send
                + 'static,
        >,
    >;
}

// ── generation-guard drop ledger ─────────────────────────────────────────

/// Process-global ledger of CDC events discarded by a generation guard.
///
/// A discarded event is a permanently lost delta: the delta-driven frontend
/// mirror has no other way to learn about it. This ledger makes the loss
/// observable so a test or a debugging session can correlate a stale-row
/// violation with the exact events that were dropped.
pub mod generation_drops {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    static COUNT: AtomicU64 = AtomicU64::new(0);
    static RECORDS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    const MAX_RECORDS: usize = 64;

    pub fn record(site: &str, label: &str, event_gen: u64, current_gen: u64, detail: String) {
        COUNT.fetch_add(1, Ordering::Relaxed);
        let line = format!(
            "{site} label={label} event_gen={event_gen} current_gen={current_gen} {detail}"
        );
        tracing::warn!("[gen-drop] {line}");
        let mut records = RECORDS.lock().unwrap();
        if records.len() < MAX_RECORDS {
            records.push(line);
        }
    }

    pub fn count() -> u64 {
        COUNT.load(Ordering::Relaxed)
    }

    /// Human-readable report for embedding in a failure message.
    pub fn report() -> String {
        let records = RECORDS.lock().unwrap();
        let n = COUNT.load(Ordering::Relaxed);
        if n == 0 {
            return "[gen-drop] no generation-guard drops recorded".to_string();
        }
        format!(
            "[gen-drop] {n} event(s) discarded by a generation guard (first {} shown):\n  {}",
            records.len(),
            records.join("\n  ")
        )
    }

    pub fn reset() {
        COUNT.store(0, Ordering::Relaxed);
        RECORDS.lock().unwrap().clear();
    }
}

/// Divergences between a tree driver's `row_map` (the rows it was told to
/// render) and the `MutableTree` it renders them into.
///
/// The two sets are maintained under one lock per `VecDiff`, so they must be
/// equal at every diff boundary. A divergence means a row the panel was given
/// renders no node — the dropped-row bug — and recording it AT the diff names
/// the culprit diff, which a later snapshot no longer can.
pub mod tree_desync {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    static COUNT: AtomicU64 = AtomicU64::new(0);
    static RECORDS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    const MAX_RECORDS: usize = 32;

    /// Whether the per-diff consistency probe runs. It walks the whole tree on
    /// every `VecDiff`, so a release build pays nothing unless asked; debug
    /// builds (tests, dev) always probe.
    pub fn enabled() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            cfg!(debug_assertions) || std::env::var_os("HOLON_PROBE_TREE_DESYNC").is_some()
        })
    }

    pub fn record(
        diff: &str,
        upstream_name: &str,
        downstream_name: &str,
        upstream: &std::collections::HashSet<crate::EntityUri>,
        downstream: &std::collections::HashSet<crate::EntityUri>,
    ) {
        COUNT.fetch_add(1, Ordering::Relaxed);
        let fmt = |s: &std::collections::HashSet<crate::EntityUri>| {
            let mut v: Vec<String> = s.iter().map(|u| u.as_str().to_string()).collect();
            v.sort();
            v
        };
        let dropped: std::collections::HashSet<crate::EntityUri> =
            upstream.difference(downstream).cloned().collect();
        let extra: std::collections::HashSet<crate::EntityUri> =
            downstream.difference(upstream).cloned().collect();
        let line = format!(
            "after {diff}: in {upstream_name} but not {downstream_name} {:?}; in \
             {downstream_name} but not {upstream_name} {:?}",
            fmt(&dropped),
            fmt(&extra)
        );
        tracing::error!("[tree-desync] {line}");
        let mut records = RECORDS.lock().unwrap();
        if records.len() < MAX_RECORDS {
            records.push(line);
        }
    }

    /// Number of events this ledger has recorded since the last reset.
    pub fn count() -> u64 {
        COUNT.load(Ordering::Relaxed)
    }

    /// Human-readable report for embedding in a failure message.
    pub fn report() -> String {
        let records = RECORDS.lock().unwrap();
        let n = COUNT.load(Ordering::Relaxed);
        if n == 0 {
            return "[tree-desync] no tree/row_map divergence recorded".to_string();
        }
        format!(
            "[tree-desync] {n} divergence(s) between a tree driver's rows and its rendered nodes \
             (first {} shown):\n  {}",
            records.len(),
            records.join("\n  ")
        )
    }

    pub fn reset() {
        COUNT.store(0, Ordering::Relaxed);
        RECORDS.lock().unwrap().clear();
    }
}

/// Every row that LEAVES a `ReactiveRowSet`, with the reason.
///
/// A row that vanishes from a panel either never arrived or was evicted; the
/// two have completely different culprits (upstream watch vs. the row set's
/// own generation/retain bookkeeping) and no later snapshot can tell them
/// apart. Recording every departure at its source does.
pub mod row_lifecycle {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    static COUNT: AtomicU64 = AtomicU64::new(0);
    static RECORDS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    const MAX_RECORDS: usize = 2000;

    pub fn record(reason: &str, label: &str, id: &crate::EntityUri) {
        note(format!("{reason} label={label} id={id}"));
    }

    /// Append a free-form lifecycle line (generation snapshots, evictions).
    pub fn note(text: String) {
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let line = format!("#{n} {text}");
        tracing::debug!("[row-evict] {line}");
        // Keep the MOST RECENT evictions: a dropped row is diagnosed from what
        // happened just before the check, and the run's early history is noise.
        let mut records = RECORDS.lock().unwrap();
        records.push(line);
        if records.len() > MAX_RECORDS {
            records.remove(0);
        }
    }

    /// Number of events this ledger has recorded since the last reset.
    pub fn count() -> u64 {
        COUNT.load(Ordering::Relaxed)
    }

    /// Human-readable report for embedding in a failure message.
    pub fn report() -> String {
        let records = RECORDS.lock().unwrap();
        let n = COUNT.load(Ordering::Relaxed);
        if n == 0 {
            return "[row-evict] no rows evicted from any reactive row set".to_string();
        }
        format!(
            "[row-evict] {n} row(s) left a reactive row set (last {} shown):\n  {}",
            records.len(),
            records.join("\n  ")
        )
    }

    pub fn reset() {
        COUNT.store(0, Ordering::Relaxed);
        RECORDS.lock().unwrap().clear();
    }
}

// ── ReactiveRowSet ──────────────────────────────────────────────────────

/// Reactive accumulator for CDC row changes.
///
/// Accumulates `Change<DataRow>` diffs into a
/// `MutableBTreeMap<String, Mutable<Arc<DataRow>>>`, keyed by entity ID.
///
/// Per-row storage is `Mutable<Arc<DataRow>>` rather than `Arc<DataRow>` so
/// that field updates don't change the *entry identity* in the outer map.
/// `Updated` and `FieldsChanged` look up the existing cell and call `.set()`,
/// which fires the per-row signal but emits **no** outer `MapDiff`. Subscribers
/// that want per-row updates clone the cell (see `row_mutable`) and subscribe
/// to its signal directly. Subscribers that still want "full set as a Vec on
/// any change" use `data_signal()` / `row_signal_vec()` — those flatten the
/// inner Mutables transparently.
///
/// This is what makes the GPUI render path single-writer: the only writer is
/// `apply_change`; downstream nodes share the same `Arc<MutableState>` via
/// cloned `Mutable` handles. The convention "only `ReactiveRowSet` writes" is
/// not enforced by the type system — code review keeps it.
///
/// Used by `ReactiveRenderedRows` (which adds a RenderExpr for interpretation)
/// and directly by raw CDC watchers.
/// TODO: Please check if `generation` is actually needed. The `MutableBTreeMap`
/// should afaik only trigger if the data really changed. Run a small experiment
/// if unsure.
pub struct ReactiveRowSet {
    data: MutableBTreeMap<EntityUri, Mutable<Arc<DataRow>>>,
    generation: Mutable<u64>,
    /// Which watched block this row set mirrors. Diagnostic only — it makes a
    /// generation-guard drop attributable to a specific panel.
    label: String,
}

impl Default for ReactiveRowSet {
    fn default() -> Self {
        Self::new()
    }
}

impl ReactiveRowSet {
    pub fn new() -> Self {
        Self::labeled("<unlabeled>".to_string())
    }

    pub fn labeled(label: String) -> Self {
        Self {
            data: MutableBTreeMap::new(),
            generation: Mutable::new(0),
            label,
        }
    }

    /// Set the generation (invalidation token). Stale changes are discarded.
    pub fn set_generation(&self, generation: u64) {
        self.generation.set(generation);
    }

    /// Current generation.
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// Apply a single enriched row-level CDC change. Ignores stale generations.
    ///
    /// Accepts `Change<EnrichedRow>` — the caller must have gone through
    /// `enrich_row()` / `enrich_stream()` to obtain enriched data.
    /// This prevents accidentally feeding raw storage data into the reactive
    /// pipeline.
    pub fn apply_change(&self, change: holon_api::Change<EnrichedRow>, generation: u64) {
        if std::env::var_os("HOLON_TRACE_ROW_LIFECYCLE").is_some() {
            let kind = match &change {
                holon_api::Change::Created { data, .. } => format!(
                    "Created {}",
                    // ALLOW(raw_row_id_column): label — row-lifecycle trace
                    // line
                    data.get("id")
                        .and_then(|v| v.as_string())
                        .unwrap_or("<none>")
                ),
                holon_api::Change::Updated { id, .. } => format!("Updated {id}"),
                holon_api::Change::Deleted { id, .. } => format!("Deleted {id}"),
                holon_api::Change::FieldsChanged { entity_id, .. } => {
                    format!("FieldsChanged {entity_id}")
                }
            };
            row_lifecycle::note(format!("CDC {kind} label={}", self.label));
        }
        let current = self.generation.get();
        if generation != current {
            let detail = match &change {
                holon_api::Change::Created { data, .. } => format!(
                    "Created id={}",
                    // ALLOW(raw_row_id_column): label — row-lifecycle trace
                    // line
                    data.get("id")
                        .and_then(|v| v.as_string())
                        .unwrap_or("<none>")
                ),
                holon_api::Change::Updated { id, .. } => format!("Updated id={id}"),
                holon_api::Change::Deleted { id, .. } => format!("Deleted id={id}"),
                holon_api::Change::FieldsChanged { entity_id, .. } => {
                    format!("FieldsChanged id={entity_id}")
                }
            };
            generation_drops::record(
                "ReactiveRowSet::apply_change",
                &self.label,
                generation,
                current,
                detail,
            );
            return;
        }
        match change {
            holon_api::Change::Created { data, .. } => {
                let row = Arc::new(data.into_inner());
                // A Created row is either entity-shaped (real `id`) or
                // value-shaped (aggregate / rule-trigger result / future table
                // row — no `id`). Both are legal display cases: an id-less row
                // is keyed on its deterministic content hash, NOT panicked on
                // (a `.expect("... 'id' column")` here blanked the whole page
                // by killing the render worker — dogfood 2026-07-10).
                let key = holon_api::RowIdentity::of_row(&row).to_store_key();
                let mut lock = self.data.lock_mut();
                if let Some(existing) = lock.get(&key) {
                    // Defensive: a Created arriving for a row we already know
                    // about — treat as Updated to avoid losing the cell
                    // identity.
                    existing.set_neq(row);
                } else {
                    lock.insert_cloned(key, Mutable::new(row));
                }
            }
            holon_api::Change::Updated { id, data, .. } => {
                let row = Arc::new(data.into_inner());
                let key = holon_api::RowIdentity::of_id_str(&id).to_store_key();
                let mut lock = self.data.lock_mut();
                if let Some(existing) = lock.get(&key) {
                    // set_neq: CDC echoes of locally-applied writes arrive with
                    // identical content — suppress them here so they don't fan
                    // out into per-row widget re-interpretation downstream.
                    existing.set_neq(row);
                } else {
                    // Out-of-order: Updated before Created. Insert so we don't
                    // drop the row.
                    lock.insert_cloned(key, Mutable::new(row));
                }
            }
            holon_api::Change::Deleted { id, .. } => {
                let key = holon_api::RowIdentity::of_id_str(&id).to_store_key();
                if self.data.lock_mut().remove(&key).is_some() {
                    row_lifecycle::record("CDC Deleted", &self.label, &key);
                }
            }
            holon_api::Change::FieldsChanged {
                entity_id, fields, ..
            } => {
                let key = holon_api::RowIdentity::of_id_str(&entity_id).to_store_key();
                let lock = self.data.lock_ref();
                if let Some(existing) = lock.get(&key) {
                    let mut patched = existing.get_cloned();
                    let map = Arc::make_mut(&mut patched);
                    for (name, _old, new) in fields {
                        map.insert(name, new);
                    }
                    existing.set_neq(patched);
                }
            }
        }
    }

    /// Drop every row whose key is not in `keys`. Used when a re-render's
    /// initial snapshot batch arrives: the snapshot is authoritative for the
    /// (possibly changed) query, so rows it doesn't contain are stale.
    pub fn retain_keys(&self, keys: &[EntityUri]) {
        let stale: Vec<EntityUri> = {
            let lock = self.data.lock_ref();
            lock.keys().filter(|k| !keys.contains(k)).cloned().collect()
        };
        if !stale.is_empty() {
            let mut lock = self.data.lock_mut();
            for key in stale {
                row_lifecycle::record("generation-snapshot retain_keys", &self.label, &key);
                lock.remove(&key);
            }
        }
    }

    /// The keys currently in the set, without materializing the rows.
    /// Read-only: takes the shared lock, allocates the key set, writes nothing.
    pub fn row_ids(&self) -> BTreeSet<EntityUri> {
        self.data.lock_ref().keys().cloned().collect()
    }

    /// Number of rows, without materializing them.
    pub fn len(&self) -> usize {
        self.data.lock_ref().len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.lock_ref().is_empty()
    }

    /// Synchronous snapshot of current rows (Arc-wrapped, cheap to clone).
    pub fn snapshot_rows(&self) -> Vec<Arc<DataRow>> {
        self.data
            .lock_ref()
            .values()
            .map(|cell| cell.get_cloned())
            .collect()
    }

    /// Get a shared `ReadOnlyMutable` handle to the per-row cell for `id`.
    ///
    /// The cell's writable `Mutable` lives only inside `self.data` —
    /// `apply_change` is the only writer. Consumers receive a read-only
    /// clone of the same `Arc<MutableState>`, so they observe every CDC
    /// update via signal subscription, but the type system makes leaf-side
    /// `.set()` impossible (no method exists on `ReadOnlyMutable`).
    /// Returns `None` if the row hasn't been seen yet.
    pub fn row_mutable(&self, id: &EntityUri) -> Option<ReadOnlyMutable<Arc<DataRow>>> {
        self.data.lock_ref().get(id).map(|m| m.read_only())
    }

    /// Per-row `SignalVec`. Each item is the **current value** of an
    /// `Arc<DataRow>` cell. Flattens the per-row `Mutable` so the SignalVec
    /// emits `UpdateAt` on per-row writes (preserving the previous external
    /// contract where data updates surface as `VecDiff::UpdateAt`).
    pub fn row_signal_vec(&self) -> impl SignalVec<Item = Arc<DataRow>> {
        self.data
            .entries_cloned()
            .map_signal(|(_, cell)| cell.signal_cloned())
    }

    /// Signal that fires the full row set whenever any row changes.
    pub fn data_signal(&self) -> impl Signal<Item = Vec<(EntityUri, Arc<DataRow>)>> {
        self.data
            .entries_cloned()
            .map_signal(|(k, cell)| cell.signal_cloned().map(move |v| (k.clone(), v)))
            .to_signal_cloned()
    }

    /// Per-row `SignalVec` with keys. Each item is `(entity_id, Arc<DataRow>)`.
    ///
    /// Used by `MutableTree` to translate keyed VecDiff into tree operations.
    /// Unlike `row_signal_vec()`, preserves the entity ID for `RemoveAt`
    /// tracking.
    pub fn keyed_signal_vec(&self) -> impl SignalVec<Item = (holon_api::RowKey, Arc<DataRow>)> {
        // The store is `EntityUri`-keyed; every canonical row carries
        // `Occurrence::Canonical`. Display-placed occurrences are injected by
        // `AppendedRowsProvider`, never by the store.
        self.data.entries_cloned().map_signal(|(k, cell)| {
            cell.signal_cloned()
                .map(move |v| ((k.clone(), holon_api::Occurrence::Canonical), v))
        })
    }
}

// ── ReactiveRowProvider impls ────────────────────────────────────────────
//
// Exposes `ReactiveRowSet` and `ReactiveRenderedRows` through the trait
// object that streaming-collection widgets consume. Synthetic providers
// (focus_chain, ops_of, chain_ops — added in Step 8) implement the trait
// directly without backing an engine query.

impl ReactiveRowProvider for ReactiveRowSet {
    fn rows_snapshot(&self) -> Vec<Arc<DataRow>> {
        self.snapshot_rows()
    }
    fn rows_signal_vec(&self) -> Pin<Box<dyn SignalVec<Item = Arc<DataRow>> + Send>> {
        Box::pin(self.row_signal_vec())
    }
    fn keyed_rows_signal_vec(
        &self,
    ) -> Pin<Box<dyn SignalVec<Item = (holon_api::RowKey, Arc<DataRow>)> + Send>> {
        Box::pin(self.keyed_signal_vec())
    }
    fn cache_identity(&self) -> u64 {
        ptr_identity(self)
    }
    fn row_mutable(&self, id: &EntityUri) -> Option<ReadOnlyMutable<Arc<DataRow>>> {
        self.row_mutable(id)
    }
}

// ── ReactiveRenderedRows ─────────────────────────────────────────────────

/// Reactive state for one query's result set + how to render it.
///
/// Composes a `ReactiveRowSet` (data accumulation) with a `RenderExpr`
/// (how to visualize it). Signals combine both into
/// `Signal<ReactiveViewModel>`.
pub struct ReactiveRenderedRows {
    render_expr: Mutable<RenderExpr>,
    /// Set when the query watcher failed. The failure is ALSO published into
    /// `render_expr` as an `error(message:)` sentinel so it is visible in the
    /// UI instead of an eternal spinner.
    error: Mutable<Option<String>>,
    /// `Some` exactly while an error sentinel occupies `render_expr`: the
    /// expression to display once the error clears. A query watcher never
    /// re-delivers a Structure event, so without this the block would keep
    /// rendering `error(...)` after its rows arrive.
    expr_pending_restore: std::sync::Mutex<Option<RenderExpr>>,
    rows: ReactiveRowSet,
    structure_ready: tokio::sync::Notify,
    /// Generation whose data currently populates `rows`. Each re-render
    /// (generation bump) starts a fresh data stream whose FIRST batch is a
    /// full authoritative snapshot (`prepend_initial_data`) — when it
    /// arrives we drop rows the new query no longer returns (see
    /// `apply_event`). Without this, a structural change that alters the
    /// underlying query (e.g. an org-file swap replacing the layout) leaves
    /// ghost rows from the old query in the set forever.
    data_generation: std::sync::atomic::AtomicU64,
    /// Second readiness barrier: the first `UiEvent::Data` batch of any
    /// generation. `data_generation` cannot stand in for it — generation 0 is
    /// a legal generation, so "still zero" does not mean "nothing arrived".
    first_data_seen: std::sync::atomic::AtomicBool,
    data_ready: tokio::sync::Notify,
    /// Sort-key spec (`col` / `-col`) derived from the watched query's
    /// `ORDER BY`. Set by [`ReactiveEngine::ensure_query_watching`] before the
    /// watcher spawns; a block watcher (`watch_ui`) leaves it `None` so
    /// outline children keep their fractional-index order.
    ordering_spec: std::sync::RwLock<Option<String>>,
    /// The watched query; `None` for a block watcher, as for the order.
    query_text: std::sync::RwLock<Option<String>>,
    /// Set when this query's shape is NOT IVM-maintainable and is therefore
    /// served by eager re-execution rather than an incrementally-maintained
    /// matview. Unlike [`Self::error`] it COEXISTS with rows (the data is
    /// correct, only the maintenance path is degraded), so the render shows the
    /// rows AND discloses the degraded mode. Observable so the disclosure is
    /// testable headlessly and paintable as a banner.
    degraded: Mutable<Option<String>>,
    delivery: Arc<holon_api::live_data::RowDelivery>,
}

impl Default for ReactiveRenderedRows {
    fn default() -> Self {
        Self::new()
    }
}

impl ReactiveRenderedRows {
    pub fn new() -> Self {
        Self::labeled("<unlabeled>".to_string())
    }

    pub fn labeled(label: String) -> Self {
        Self {
            render_expr: Mutable::new(loading_expr()),
            error: Mutable::new(None),
            expr_pending_restore: std::sync::Mutex::new(None),
            delivery: Arc::new(holon_api::live_data::RowDelivery::new(label.clone())),
            rows: ReactiveRowSet::labeled(label),
            structure_ready: tokio::sync::Notify::new(),
            data_generation: std::sync::atomic::AtomicU64::new(0),
            first_data_seen: std::sync::atomic::AtomicBool::new(false),
            data_ready: tokio::sync::Notify::new(),
            ordering_spec: std::sync::RwLock::new(None),
            query_text: std::sync::RwLock::new(None),
            degraded: Mutable::new(None),
        }
    }

    /// The rows of an engine batch follow: until [`Self::delivered`] nothing
    /// is judged on them.
    pub fn begin_batch(&self) {
        self.delivery.begin();
    }

    /// The rows hold engine batch `seq`: the collections built from them owe
    /// it until their drivers wrote it.
    pub fn delivered(&self, seq: u64) {
        self.delivery.delivered(seq);
    }

    /// Ends with the first engine batch or the first error; `None` when one of
    /// them is there. A view that `joined` a running watcher shows the rows
    /// that are there; without any it waits for rows or for the lookup of its
    /// place.
    fn first_delivery(
        &self,
        joined: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Option<Pin<Box<dyn std::future::Future<Output = ()> + Send>>> {
        if self.error().is_some() {
            return None;
        }
        if let Some(placed) = joined {
            if !self.rows.is_empty() {
                return None;
            }
            return Some(Box::pin(async move {
                // The watcher sends nothing: it drops its end.
                let _ = placed.await;
            }));
        }
        if self.delivery.delivered_so_far().batches > 0 {
            return None;
        }
        let shown = map_ref! {
            let delivered = self.delivery.delivered_signal(),
            let failed = self.error.signal_ref(Option::is_some)
            => delivered.batches > 0 || *failed
        };
        Some(Box::pin(async move {
            shown.wait_for(true).await;
        }))
    }

    /// Disclose that this query is served by eager re-execution, not an
    /// incrementally-maintained matview (its shape is not IVM-maintainable).
    /// The note coexists with the rows.
    pub fn set_degraded(&self, note: impl Into<String>) {
        self.degraded.set(Some(note.into()));
    }

    /// The degraded-mode disclosure, if this query is served eagerly.
    pub fn degraded(&self) -> Option<String> {
        self.degraded.get_cloned()
    }

    /// Reactive signal of the degraded-mode disclosure, for a banner to render.
    pub fn degraded_signal(&self) -> impl Signal<Item = Option<String>> {
        self.degraded.signal_cloned()
    }

    /// Declare the row order this query's `ORDER BY` asks for. Collections
    /// rendering these rows adopt it unless the template names its own
    /// `sortkey:`.
    pub fn set_ordering_spec(&self, spec: Option<String>) {
        *self.ordering_spec.write().unwrap() = spec;
    }

    fn set_query_text(&self, query: String) {
        *self.query_text.write().unwrap() = Some(query);
    }

    /// Set the render expression directly.
    ///
    /// While a failure is disclosed the error sentinel owns `render_expr` for
    /// the whole degraded window, so a re-subscribe (a second block watching
    /// the same query) becomes what recovery restores instead.
    pub fn set_render_expr(&self, expr: RenderExpr) {
        let mut pending = self.expr_pending_restore.lock().unwrap();
        if pending.is_some() {
            *pending = Some(expr);
            return;
        }
        drop(pending);
        self.render_expr.set(expr);
    }

    /// Get the current render expression.
    pub fn get_render_expr(&self) -> RenderExpr {
        self.render_expr.get_cloned()
    }

    /// Publish a watcher failure: the message becomes visible state AND
    /// replaces the loading sentinel, so the block renders the error instead
    /// of spinning forever.
    pub fn set_error(&self, msg: impl Into<String>) {
        let msg = msg.into();
        let mut pending = self.expr_pending_restore.lock().unwrap();
        if pending.is_none() {
            *pending = Some(self.render_expr.get_cloned());
        }
        drop(pending);
        self.render_expr.set(error_expr(&msg));
        self.error.set(Some(msg));
        self.structure_ready.notify_waiters();
    }

    /// Leave the disclosed error state: the watcher that failed has since
    /// succeeded, so the block renders its real expression again. Only legal
    /// after a [`Self::set_error`].
    pub fn clear_error(&self) {
        let expr = self
            .expr_pending_restore
            .lock()
            .unwrap()
            .take()
            .expect("clear_error without a preceding set_error");
        self.render_expr.set(expr);
        self.error.set(None);
        self.structure_ready.notify_waiters();
    }

    /// The watcher failure message, if this query's watcher failed.
    pub fn error(&self) -> Option<String> {
        self.error.get_cloned()
    }

    /// True if the first Structure event hasn't arrived yet.
    pub fn is_loading(&self) -> bool {
        matches!(
            &*self.render_expr.lock_ref(),
            RenderExpr::FunctionCall { name, .. } if name == "loading"
        )
    }

    /// True when the render expression reads at least one data column, i.e.
    /// there is a data stream whose first batch decides what renders.
    fn is_data_driven(&self) -> bool {
        !self.render_expr.lock_ref().visible_columns().is_empty()
    }

    /// Wait until this block can be rendered without fabricating an empty
    /// result.
    ///
    /// Two barriers, not one: the first Structure event delivers the render
    /// expression, and — when that expression reads any column — the first
    /// Data batch. A cold probe that stopped at Structure saw a data-driven
    /// list render zero rows and reported it as genuinely empty, because the
    /// first batch lands a few hundred microseconds later. The data barrier is
    /// bounded: `prepend_initial_data` always emits a first batch, empty
    /// result set included. An expression reading no column has no data stream
    /// to wait for and returns after the structure barrier.
    pub async fn wait_until_ready(&self) {
        // `notified()` only registers a waiter once polled, so enable it
        // BEFORE the state check — otherwise an event landing in between is
        // missed and the wait runs to its caller's timeout.
        {
            let mut structure = std::pin::pin!(self.structure_ready.notified());
            structure.as_mut().enable();
            if self.is_loading() {
                structure.await;
            }
        }
        if !self.is_data_driven() {
            return;
        }
        let mut data = std::pin::pin!(self.data_ready.notified());
        data.as_mut().enable();
        if self
            .first_data_seen
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        data.await;
    }

    /// Set the generation (invalidation token) on the inner row set.
    pub fn set_generation(&self, generation: u64) {
        self.rows.set_generation(generation);
    }

    /// Apply a UiEvent directly. Single entry point for all CDC events.
    ///
    /// Structure → sets render_expr + generation. Does NOT clear data — the new
    /// data stream will overwrite when it arrives, avoiding flash of empty
    /// content. Data → row-level diffs into the row set. Stale generations
    /// are discarded, and only then is the result false.
    pub fn apply_event(&self, event: UiEvent) -> bool {
        match event {
            UiEvent::Structure {
                render_expr,
                candidates: _,
                generation,
                seq: _,
            } => {
                self.rows.set_generation(generation);
                if *self.render_expr.lock_ref() != render_expr {
                    self.render_expr.set(render_expr);
                }
                self.structure_ready.notify_waiters();
                true
            }
            UiEvent::Data {
                batch,
                generation,
                seq: _,
            } => {
                let current = self.rows.generation();
                if generation != current {
                    generation_drops::record(
                        "ReactiveRenderedRows::apply_event",
                        &self.rows.label,
                        generation,
                        current,
                        format!(
                            "relation={} items={}",
                            batch.metadata.relation_name,
                            batch.inner.items.len()
                        ),
                    );
                    return false;
                }
                // First batch of a new generation = the full authoritative
                // snapshot of the (possibly different) query. Apply it, then
                // retain only its keys so rows the new query no longer
                // returns are dropped (apply-then-retain: surviving rows keep
                // their Mutable cell identity and the set is never empty
                // in between).
                let is_first_batch_of_generation = self
                    .data_generation
                    .swap(generation, std::sync::atomic::Ordering::AcqRel)
                    != generation;
                // UiEvent::Data carries Change<DataRow> (MapChange) for FFI
                // compat, but the data was enriched by forward_data_stream
                // → enrich_batch before being packed into the UiEvent.
                //
                // Re-wrap via from_raw with no-op computed fields since
                // enrichment already happened. This is the ONE remaining
                // seam — eliminating it requires changing UiEvent::Data to
                // carry EnrichedChange directly.
                let enriched = batch.inner.items.into_iter().map(|change| {
                    change.map(|data| {
                        EnrichedRow::from_raw(data, |_| std::collections::HashMap::new())
                    })
                });
                self.apply_batch(enriched, generation, is_first_batch_of_generation);
                self.first_data_seen
                    .store(true, std::sync::atomic::Ordering::Release);
                self.data_ready.notify_waiters();
                true
            }
        }
    }

    /// Apply the changes of one batch. The first batch of a stream is a
    /// `snapshot`: rows it does not hold are dropped, after its own rows are
    /// in, so the set is never empty in between.
    fn apply_batch(
        &self,
        changes: impl IntoIterator<Item = holon_api::Change<EnrichedRow>>,
        generation: u64,
        snapshot: bool,
    ) {
        let mut snapshot_keys: Vec<EntityUri> = Vec::new();
        self.begin_batch();
        for change in changes {
            if snapshot {
                if let holon_api::Change::Created { data, .. } = &change {
                    // Retain BOTH entity- and value-shaped rows: the
                    // snapshot key is the row's `RowIdentity` store key
                    // (content hash for id-less value rows), so an
                    // aggregate / rule-trigger row is not dropped by
                    // the post-snapshot `retain_keys`.
                    snapshot_keys.push(holon_api::RowIdentity::of_row(data).to_store_key());
                }
            }
            self.rows.apply_change(change, generation);
        }
        if snapshot {
            row_lifecycle::note(format!(
                "generation {generation} snapshot for {}: {} rows {:?}",
                self.rows.label,
                snapshot_keys.len(),
                snapshot_keys.iter().map(|k| k.as_str()).collect::<Vec<_>>()
            ));
            self.rows.retain_keys(&snapshot_keys);
        }
    }

    /// Apply a single enriched row-level CDC change. Delegates to the inner row
    /// set.
    pub fn apply_change(&self, change: holon_api::Change<EnrichedRow>, generation: u64) {
        self.rows.apply_change(change, generation);
    }

    /// Keys currently held by the inner row set. Read-only passthrough.
    pub fn row_ids(&self) -> BTreeSet<EntityUri> {
        self.rows.row_ids()
    }

    /// Synchronous snapshot of current state (Arc-wrapped rows, cheap).
    pub fn snapshot(&self) -> (RenderExpr, Vec<Arc<DataRow>>) {
        let expr = self.render_expr.get_cloned();
        (expr, self.rows.snapshot_rows())
    }

    /// Per-row `SignalVec`. Delegates to the inner row set.
    pub fn row_signal_vec(&self) -> impl SignalVec<Item = Arc<DataRow>> {
        self.rows.row_signal_vec()
    }

    /// Signal that fires the full row set whenever any row changes.
    pub fn data_signal(&self) -> impl Signal<Item = Vec<(EntityUri, Arc<DataRow>)>> {
        self.rows.data_signal()
    }

    /// Per-row keyed `SignalVec`. Delegates to the inner row set.
    pub fn keyed_signal_vec(&self) -> impl SignalVec<Item = (holon_api::RowKey, Arc<DataRow>)> {
        self.rows.keyed_signal_vec()
    }

    /// Signal that emits a new `ReactiveViewModel` whenever render_expr or data
    /// changes.
    ///
    /// `interpret_fn` transforms `(&RenderExpr, &[Arc<DataRow>]) →
    /// ReactiveViewModel`.
    ///
    /// **Note**: This re-interprets the ENTIRE tree on every change (structural
    /// OR data). For per-row collection updates, use `structural_signal()`
    /// + `ReactiveCollection`.
    pub fn reactive_signal<F>(&self, interpret_fn: Arc<F>) -> impl Signal<Item = ReactiveViewModel>
    where
        F: ?Sized + Fn(&RenderExpr, &[Arc<DataRow>]) -> ReactiveViewModel + Send + Sync + 'static,
    {
        self.reactive_signal_with_ui_gen(interpret_fn, futures_signals::signal::always(0u64))
    }

    /// Like `reactive_signal` but also re-interprets when `ui_gen_signal`
    /// fires.
    ///
    /// Used by `ReactiveEngine` to include `UiState.ui_generation` in the
    /// signal graph so that focus/view-mode changes trigger re-interpretation.
    pub fn reactive_signal_with_ui_gen<F>(
        &self,
        interpret_fn: Arc<F>,
        ui_gen_signal: impl Signal<Item = u64> + Send + 'static,
    ) -> impl Signal<Item = ReactiveViewModel>
    where
        F: ?Sized + Fn(&RenderExpr, &[Arc<DataRow>]) -> ReactiveViewModel + Send + Sync + 'static,
    {
        let expr_signal = self.render_expr.signal_cloned();
        let data_signal = self.rows.data_signal();
        let degraded_signal = self.degraded.signal_cloned();

        map_ref! {
            let expr = expr_signal,
            let entries = data_signal,
            let degraded = degraded_signal,
            let _ui_gen = ui_gen_signal
            => {
                let rows: Vec<Arc<DataRow>> = entries.iter().map(|(_, v)| Arc::clone(v)).collect();
                annotate_degraded(interpret_fn(expr, &rows), degraded)
            }
        }
    }

    /// Signal that fires ONLY on structural changes (render_expr).
    ///
    /// Data-only changes do NOT trigger re-interpretation. Instead, the caller
    /// sets up a `ReactiveCollection` subscribed to `row_signal_vec()` for
    /// per-row updates to the tree's `MutableVec` items.
    ///
    /// The current data snapshot is read at interpretation time, so the initial
    /// tree is correct. Subsequent data changes are handled by the collection.
    pub fn structural_signal<F>(
        &self,
        interpret_fn: Arc<F>,
    ) -> impl Signal<Item = ReactiveViewModel>
    where
        F: ?Sized + Fn(&RenderExpr, &[Arc<DataRow>]) -> ReactiveViewModel + Send + Sync + 'static,
    {
        let rows = &self.rows;
        let data = rows.data.clone();
        let expr_signal = self.render_expr.signal_cloned();
        let degraded_signal = self.degraded.signal_cloned();
        map_ref! {
            let expr = expr_signal,
            let degraded = degraded_signal
            => {
                let rows: Vec<Arc<DataRow>> = data
                    .lock_ref()
                    .values()
                    .map(|cell| cell.get_cloned())
                    .collect();
                annotate_degraded(interpret_fn(expr, &rows), degraded)
            }
        }
    }

    /// Like `structural_signal` but also re-interprets when `ui_gen_signal`
    /// fires.
    ///
    /// Fires on render_expr change OR ui_state change (focus, view mode).
    /// Data-only changes do NOT trigger — those are handled by ReactiveView
    /// drivers.
    pub fn structural_signal_with_ui_gen<F>(
        &self,
        interpret_fn: Arc<F>,
        ui_gen_signal: impl Signal<Item = u64> + Send + 'static,
    ) -> impl Signal<Item = ReactiveViewModel>
    where
        F: ?Sized + Fn(&RenderExpr, &[Arc<DataRow>]) -> ReactiveViewModel + Send + Sync + 'static,
    {
        let expr_signal = self.render_expr.signal_cloned();
        let data = self.rows.data.clone();
        let degraded_signal = self.degraded.signal_cloned();

        map_ref! {
            let expr = expr_signal,
            let degraded = degraded_signal,
            let _ui_gen = ui_gen_signal
            => {
                let rows: Vec<Arc<DataRow>> = data
                    .lock_ref()
                    .values()
                    .map(|cell| cell.get_cloned())
                    .collect();
                INTERPRETATION_PASSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                annotate_degraded(interpret_fn(expr, &rows), degraded)
            }
        }
    }
}

/// Stamp the degraded-mode disclosure onto a freshly-interpreted view model so
/// it surfaces in the rendered tree (and thus `describe_ui` and the platform
/// renderers) instead of dying as an unread field. Non-destructive: it adds a
/// `degraded_disclosure` prop to the node and never restructures or hides the
/// content, so a renderer that does not yet paint a banner still shows correct
/// rows. `None` leaves the view model untouched.
fn annotate_degraded(vm: ReactiveViewModel, degraded: &Option<String>) -> ReactiveViewModel {
    if let Some(note) = degraded {
        vm.props.lock_mut().insert(
            "degraded_disclosure".to_string(),
            holon_api::Value::String(note.clone()),
        );
    }
    vm
}

/// Re-interpretation passes driven by a ui-state generation bump.
///
/// Every navigation bumps the generation, which re-interprets the render tree
/// of EVERY cached page shell — not just the visible one. Sampling this
/// separates "growth from re-interpretation garbage" from "growth from the
/// watch layer" when reading a memory profile.
static INTERPRETATION_PASSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Diagnostic: total [`INTERPRETATION_PASSES`] so far in this process.
pub fn interpretation_passes() -> u64 {
    INTERPRETATION_PASSES.load(std::sync::atomic::Ordering::Relaxed)
}

impl ReactiveRowProvider for ReactiveRenderedRows {
    fn rows_snapshot(&self) -> Vec<Arc<DataRow>> {
        self.rows.snapshot_rows()
    }
    fn rows_signal_vec(&self) -> Pin<Box<dyn SignalVec<Item = Arc<DataRow>> + Send>> {
        Box::pin(self.rows.row_signal_vec())
    }
    fn keyed_rows_signal_vec(
        &self,
    ) -> Pin<Box<dyn SignalVec<Item = (holon_api::RowKey, Arc<DataRow>)> + Send>> {
        Box::pin(self.rows.keyed_signal_vec())
    }
    fn row_mutable(&self, id: &EntityUri) -> Option<ReadOnlyMutable<Arc<DataRow>>> {
        self.rows.row_mutable(id)
    }
    fn cache_identity(&self) -> u64 {
        // Inner row-set pointer — two `ReactiveRenderedRows` wrapping
        // the same rows would share identity, which is what the cache
        // wants.
        ptr_identity(&self.rows)
    }
    fn ordering_spec(&self) -> Option<String> {
        self.ordering_spec.read().unwrap().clone()
    }
    fn query_text(&self) -> Option<String> {
        self.query_text.read().unwrap().clone()
    }
    fn delivery(&self) -> Option<Arc<holon_api::live_data::RowDelivery>> {
        Some(self.delivery.clone())
    }
}

// ── ReactiveRegistry ─────────────────────────────────────────────────────

/// Internal registry of ReactiveRenderedRows, keyed by EntityUri.
///
/// Thread-safe: the HashMap is behind a Mutex, but individual
/// ReactiveRenderedRows fields use futures-signals' lock-free primitives.
struct ReactiveRegistry {
    entries: Mutex<HashMap<EntityUri, Arc<ReactiveRenderedRows>>>,
}

impl ReactiveRegistry {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn get_or_create(&self, id: &EntityUri) -> Arc<ReactiveRenderedRows> {
        self.entries
            .lock()
            .unwrap()
            .entry(id.clone())
            .or_insert_with(|| Arc::new(ReactiveRenderedRows::labeled(id.as_str().to_string())))
            .clone()
    }

    fn remove(&self, id: &EntityUri) {
        self.entries.lock().unwrap().remove(id);
    }
}

// ── WatcherState ─────────────────────────────────────────────────────────

/// A view that joined a running query watcher. Dropped when the rows are those
/// of the block's place, or when the lookup failed.
struct JoinedView {
    /// Its drop ends the "Loading…" of the view: rows that arrive end it too.
    loads: Option<tokio::sync::oneshot::Sender<()>>,
    _owed: crate::render_epoch::UiCheck,
}

struct WatcherState {
    task: tokio::task::JoinHandle<()>,
    command_tx: tokio::sync::mpsc::Sender<holon_api::WatcherCommand>,
    /// Set on the watcher of a query that looks from [`WatchContext::Within`]
    /// a block: a new view makes it look up the place of the block again.
    joins: Option<tokio::sync::mpsc::UnboundedSender<JoinedView>>,
    /// Number of live [`WatchGuard`]s pinning this watcher. Read-only paths
    /// ([`ReactiveEngine::ensure_watching`]) never touch this — a watcher
    /// started by a read alone sits at 0 (warm cache) and is only reclaimed
    /// once an acquired count drops back to 0.
    refcount: usize,
}

// ── WatchGuard ───────────────────────────────────────────────────────────

/// RAII pin on a block/query watcher.
///
/// Acquired via [`ReactiveEngine::acquire_watch`], or carried inside the
/// [`LiveBlock`] returned by [`ReactiveEngine::watch_live`] /
/// [`ReactiveEngine::watch_query_live`]. Dropping the last guard for a key
/// aborts the watcher task and releases its reactive state. Long-lived
/// subscribers (shells, views) hold the guard for as long as they consume
/// the watch; one-shot readers must NOT acquire one — they use the
/// non-counting [`ReactiveEngine::ensure_watching`] read path instead.
#[must_use = "dropping the guard releases the watcher; hold it for the lifetime of the subscription"]
pub struct WatchGuard {
    key: EntityUri,
    services: Arc<dyn BuilderServices>,
}

impl WatchGuard {
    fn new(key: EntityUri, services: Arc<dyn BuilderServices>) -> Self {
        Self { key, services }
    }

    /// The watcher key this guard pins (a block URI, or a synthetic
    /// `query:<hash>` key for query watchers).
    pub fn key(&self) -> &EntityUri {
        &self.key
    }
}

impl std::fmt::Debug for WatchGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("WatchGuard").field(&self.key).finish()
    }
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.services.unwatch(&self.key);
    }
}

// ── UiState ──────────────────────────────────────────────────────────────

/// Frontend-local UI state for predicate evaluation.
///
/// Tracks which block is focused and per-block view modes. Changes to these
/// values trigger re-interpretation of affected blocks — no backend round-trip.
///
/// All fields use futures-signals `Mutable` types so that signal graph
/// consumers can react to changes automatically.
/// Frontend-owned viewport information, pushed in by the platform shell
/// whenever the root drawing area changes: window resize (desktop), keyboard
/// show/hide (mobile), orientation change, split-screen, safe-area changes.
///
/// `width_px` / `height_px` are **logical pixels** — already DPI-normalized
/// by the UI framework. `scale_factor` is the device pixel ratio, so
/// `width_px * scale_factor` gives physical pixels for density-aware
/// decisions. No physical-size (cm/inch) measurement: logical px is
/// sufficient for "phone vs tablet vs desktop" breakpoints and is
/// trivially available on every platform.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ViewportInfo {
    pub width_px: f32,
    pub height_px: f32,
    pub scale_factor: f32,
}

/// Owned handles for arming an authority re-seed from a task that cannot
/// borrow [`UiState`] (the undo/redo dispatch runs spawned). `Mutable` clones
/// share state.
#[derive(Clone)]
pub struct AuthorityReseedHandle {
    pending: Mutable<Option<EntityUri>>,
    focus: Mutable<Option<EntityUri>>,
}

impl AuthorityReseedHandle {
    /// Take the gesture's re-seed intent AT PRESS TIME: the row the replay is
    /// about to rewrite, plus the local-edit epoch it was undisturbed at.
    /// Both are unknowable once the round trip has resolved.
    pub fn capture(&self) -> ReseedGesture {
        let captured = self.focus.get_cloned().map(|target| {
            let epoch = crate::local_edit_epoch::current(&target);
            (target, epoch)
        });
        ReseedGesture {
            handle: self.clone(),
            captured,
        }
    }
}

/// One undo/redo gesture's re-seed intent, taken at press time and armed only
/// if the round trip that follows left its target undisturbed. A target row
/// and the epoch it was undisturbed at are captured together, so an epoch
/// belonging to no row is unrepresentable.
pub struct ReseedGesture {
    handle: AuthorityReseedHandle,
    captured: Option<(EntityUri, crate::local_edit_epoch::LocalEditEpoch)>,
}

/// What [`ReseedGesture::arm`] did. Every refusal is a named variant so a
/// silently skipped re-seed is unrepresentable.
///
/// `#[must_use]` because a DISCARDED outcome is exactly how the variants stop
/// meaning anything: the enum's whole job is that a skipped re-seed leaves a
/// trace, and a call site that drops it deletes that trace at the last step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a discarded re-seed outcome is a silently skipped re-seed — log it \
              (see ReseedArm::disclose)"]
pub enum ReseedArm {
    Armed,
    NoTargetRow,
    LocalEditRaced,
    FocusMoved,
}

/// How loudly a [`ReseedArm`] outcome must be reported. A re-seed that did NOT
/// happen leaves a live editor holding a buffer the store no longer agrees
/// with, so the two outcomes that mean "nothing was re-seeded and nobody else
/// is going to" are warnings, not debug noise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReseedSeverity {
    /// The re-seed is owed to some other channel, or it was armed. Reported,
    /// but not a problem.
    Informational,
    /// Nothing re-seeded the row and nothing else is expected to.
    Warn,
}

impl std::fmt::Display for ReseedArm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Armed => f.write_str("ARMED: the row will re-seed on its next render"),
            Self::NoTargetRow => f.write_str(
                "REFUSED: no row held focus when the gesture was pressed, so there is no editor \
                 to re-seed",
            ),
            Self::LocalEditRaced => f.write_str(
                "REFUSED: a local write raced the replay; the row keeps its typed buffer",
            ),
            Self::FocusMoved => f.write_str(
                "REFUSED: focus left the replayed row; the render backstop converges it",
            ),
        }
    }
}

impl ReseedArm {
    /// Total, wildcard-free: a new variant must state its severity here or the
    /// crate stops compiling. That is what keeps "every outcome is disclosed"
    /// true as the enum grows.
    pub fn severity(self) -> ReseedSeverity {
        match self {
            // Armed: the re-seed is owed and will happen. FocusMoved: the
            // render backstop takes the row, because it only skips a FOCUSED
            // editor — focus having left is precisely what re-enables it.
            Self::Armed | Self::FocusMoved => ReseedSeverity::Informational,
            // Nothing converges the row: LocalEditRaced deliberately keeps the
            // typed buffer (stale is recoverable, destroyed text is not), and
            // NoTargetRow means the gesture never found an editor at all.
            Self::LocalEditRaced | Self::NoTargetRow => ReseedSeverity::Warn,
        }
    }

    /// Emit this outcome. `gesture` names the pressed action ("undo"/"redo")
    /// and `row` the target when there was one — the caller cannot log without
    /// choosing both, which is why disclosure lives here and not at the call
    /// site.
    pub fn disclose(self, gesture: &str, row: Option<&EntityUri>) {
        let row = row
            .map(|r| r.to_string())
            .unwrap_or_else(|| "-".to_string());
        match self.severity() {
            ReseedSeverity::Warn => tracing::warn!(
                target: "editor.undo_reseed",
                gesture, row, outcome = %self, "undo re-seed outcome"
            ),
            ReseedSeverity::Informational => tracing::info!(
                target: "editor.undo_reseed",
                gesture, row, outcome = %self, "undo re-seed outcome"
            ),
        }
    }
}

impl ReseedGesture {
    /// Arm the captured row and re-notify focus, so the row re-renders and its
    /// open editor converges to the restored store text. The re-notification is
    /// what guarantees a render even when the store write has already been
    /// projected.
    ///
    /// A re-seed is a hard `set_value` plus a view-model re-baseline, so it is
    /// only sound while the buffer is NOT a pending user edit. Two disturbances
    /// break that, and both refuse: a local edit into the captured row during
    /// the round trip (its buffer now holds text the replay never saw), and a
    /// focus move (the captured row is no longer focused, so the ordinary
    /// render backstop converges it and nothing is owed). Refusing costs at
    /// most a stale buffer; arming wrongly destroys committed text.
    ///
    /// `gesture` names the pressed action ("undo" / "redo") for the disclosure.
    /// EVERY outcome — including the two that do nothing observable to the UI —
    /// is disclosed here via [`ReseedArm::disclose`], because this is the only
    /// scope that holds both the outcome and the target row.
    pub fn arm(self, gesture: &str) -> ReseedArm {
        let outcome = self.decide();
        outcome.1.disclose(gesture, outcome.0.as_ref());
        outcome.1
    }

    /// The decision, separated from its disclosure so the outcome and the row
    /// it concerns are produced together — a disclosure that names the wrong
    /// row (or no row) is then unrepresentable.
    fn decide(self) -> (Option<EntityUri>, ReseedArm) {
        let Some((target, epoch)) = self.captured else {
            return (None, ReseedArm::NoTargetRow);
        };
        if crate::local_edit_epoch::current(&target) != epoch {
            return (Some(target), ReseedArm::LocalEditRaced);
        }
        if self.handle.focus.get_cloned().as_ref() != Some(&target) {
            return (Some(target), ReseedArm::FocusMoved);
        }
        self.handle.pending.set(Some(target.clone()));
        self.handle.focus.set(Some(target.clone()));
        (Some(target), ReseedArm::Armed)
    }
}

/// How the caret came to sit where it does.
///
/// The two are not distinguishable from `focused_block` alone: seating can
/// land on the very row the user then clicks, and a click on the row the caret
/// already holds moves no id. Chrome that must tell the two apart (the
/// breadcrumb, which yields the bar to the navigation root until the user
/// takes the caret themselves) reads
/// [`UiState::user_caret_generation`] instead of diffing the id.
///
/// One case stays invisible on purpose: a click INSIDE the editor the caret
/// already holds fires no engine seam at all, so it is no placement — the
/// breadcrumb keeps showing the navigation root until the caret really moves
/// (arrow-nav, a click on another row, Enter).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CaretPlacement {
    /// An explicit user caret action — a click, arrow-nav, Enter on a row.
    UserPlacement,
    /// The engine placed the caret on the user's behalf — navigation seating,
    /// a birth follow-up, focus cleanup after a delete.
    Seating,
}

/// Which move the caret follows: the newest one by the person, else the answer
/// to the newest operation.
#[derive(Default)]
struct CaretOrder {
    /// See [`UiState::person_moves`].
    person_moves: u64,
    /// Operations sent so far.
    sent: u64,
    /// The place in `sent` of the newest operation whose answer moved the
    /// caret.
    answered: u64,
    /// Blocks whose create is not answered: the store may not hold them yet.
    unborn: HashSet<EntityUri>,
}

/// Taken when an operation is sent, for [`apply_structural_focus`] when its
/// answer arrives.
struct FocusAtDispatch {
    focused_block: Mutable<Option<EntityUri>>,
    caret_seed: Mutable<Option<(EntityUri, usize)>>,
    order: Arc<Mutex<CaretOrder>>,
    person_moves: u64,
    sent: u64,
}

pub struct UiState {
    /// Currently focused block (receives `is_focused = true` in predicate
    /// context).
    ///
    /// This is the CARET. The `main` region's navigation ROOT is a different
    /// notion and lives in SQL (`navigation_history` → the `focus_roots`
    /// matview, read back through `QueryEngine::region_view_root`); the two
    /// differ after every navigation into `main`, which seats this on the
    /// destination's first editable row rather than on the destination.
    focused_block: Mutable<Option<EntityUri>>,
    /// Monotonic count of [`CaretPlacement::UserPlacement`] caret moves.
    /// Bumped even when the placement lands on the row the caret already
    /// holds, and never by seating — this is the only signal that separates
    /// the two.
    user_caret_generation: Mutable<u64>,
    caret_order: Arc<Mutex<CaretOrder>>,
    /// Monotonically increasing counter, bumped when the viewport changes.
    /// Included in `ReactiveRenderedRows::reactive_signal` so that viewport
    /// changes trigger re-interpretation of affected blocks (breakpoint
    /// updates). View mode and expand state are now handled by node-owned
    /// `Mutable`s (no engine-level caches).
    view_changes: ViewChanges,
    /// Root viewport allocation. The platform shell pushes updates here on
    /// resize / keyboard / rotation events; the root `ReactiveView`'s
    /// `space` Mutable mirrors this, which starts the container-query
    /// cascade down through partitioning layout containers.
    viewport: Mutable<Option<ViewportInfo>>,
    /// One-shot initial caret offset for the *next* editor to mount for a
    /// given block. Set alongside `focused_block` by focus moves that need a
    /// non-default caret position (split → 0, join → join boundary,
    /// cross-block nav → placement offset). Consumed and cleared by the
    /// mounting editor; if absent, the editor defaults to end-of-text. This
    /// is how the initial caret reaches a backend-driven mount in-process,
    /// replacing the old `editor_cursor` round-trip.
    pending_caret_seed: Mutable<Option<(EntityUri, usize)>>,
    /// "Re-seed this row's open editor from the store" permission.
    ///
    /// A FOCUSED SqlOnly editor has no other convergence channel: its per-row
    /// data subscription is orphaned by any row-set rebuild, and the render
    /// backstop deliberately skips a focused editor so in-flight typing is
    /// never yanked. An undo therefore restores the store while the visible
    /// buffer keeps the pre-undo text — and the next keystroke commits that
    /// stale buffer over the restored content. Armed by the undo/redo
    /// dispatch and applied by each render of that row, because the restored
    /// text can arrive in several pieces. Cleared when the person changes the
    /// text (which makes the editor the authority again).
    pending_authority_reseed: Mutable<Option<EntityUri>>,
    /// SPIKE (Phase 1b — display-placement de-risk): which *occurrence* of
    /// `focused_block` holds focus. `None` = the block's canonical occurrence
    /// (every existing `set_focus` path leaves this `None`, so behaviour is
    /// unchanged — this is deliberately ADDITIVE). `Some(n)` = a display-placed
    /// occurrence. This proves the focus authority can carry `(id, occurrence)`
    /// WITHOUT widening `focused_block`'s type (which would ripple through ~10
    /// readers + all four frontends — ADR 0010's reserved graduation).
    focused_occurrence: Mutable<Option<u32>>,
    /// Monotonic counter bumped ONLY when navigation opens a *different page*
    /// in the `main` region (`navigation.focus` region=main, or
    /// `navigation.go_home`). Read by the GPUI frontend to reset the main
    /// panel's scroll to the top on page change — distinct from
    /// `focused_block`, which also moves on same-page block clicks (which
    /// must NOT reset scroll). Not a render signal; polled during render.
    main_nav_generation: Mutable<u64>,
    /// Bumped once a `main`-region navigation op has committed — including
    /// `go_back`/`go_forward`/`activate`/`close`, which move the cursor WITHOUT
    /// a page change — so a reader woken by it reads the new view root. Chrome
    /// that mirrors the view root (the breadcrumb) keys on this; scroll reset
    /// must not, or a tab switch would lose the tab's scroll.
    main_view_generation: Mutable<u64>,
    /// View-local expansion state for `expand_toggle` widgets, keyed by the
    /// widget's `target_id` (bare block id). Purely a VIEW concern (RATIFIED
    /// 2026-07-16, Option B): never persisted, never written to the document,
    /// no `collapsed` column involved. The `expand_toggle` shadow builder seeds
    /// its `expanded` gate from this on (re)build when an entry exists,
    /// otherwise keeps the collapsed-until-clicked default. This is the ONLY
    /// mechanism that survives a fresh `snapshot()` for profile-driven embedded
    /// pages (whose `expand_toggle` is synthesized during recursive resolve and
    /// carries no `collapsed` field). NB this deliberately reintroduces a small
    /// engine-level view cache for expand state, which an earlier note above
    /// ("no engine-level caches") had removed — see the ruling.
    expanded_view: Mutex<HashMap<String, bool>>,
    /// Fail-loud companion to [`Self::expanded_view`]: every `target_id` an
    /// `expand_toggle` builder has read a seed for since the last write. Lets a
    /// driver detect a view-state write for a target that renders no
    /// `expand_toggle` (the write would otherwise be silently absorbed).
    expanded_view_observed: Mutex<std::collections::HashSet<String>>,
    /// Sink for user-facing op-execution failure messages, installed by the
    /// frontend shell (GPUI wires it to a `CommandFailed` toast bridge). Absent
    /// in headless/test paths. Fire-and-forget `dispatch_intent` already
    /// mutates the visible UI to reflect the user's gesture, so a dropped
    /// op error reads as success — this is the fail-loud seam that turns it
    /// into a visible toast. Additive to `error_tracker` +
    /// `tracing::error!`, never a replacement.
    op_failure_sink: Arc<Mutex<Option<OpFailureSink>>>,
    /// What this engine actually dispatched, for observers that must not
    /// confuse a keymap match with an executed operation (see
    /// [`crate::dispatch_journal`]).
    dispatch_journal: Arc<crate::dispatch_journal::DispatchJournal>,
    /// Empty blocks born by a creation affordance that have never carried
    /// content — the only blocks the reaper may delete. See
    /// [`crate::creation_slot`].
    ephemeral_newborns: Arc<crate::creation_slot::EphemeralNewborns>,
    /// Which dispatch door the UI-adjacent commit seams
    /// ([`crate::headless_editor_mirror`] and the PBT op writer) take:
    /// `false` (always, outside an armed PBT run) = `dispatch_intent_sync`,
    /// which awaits the operation; `true` = `dispatch_intent`, the
    /// fire-and-forget door production GPUI handlers use, so two writes of one
    /// gesture can be in flight together. Per-engine, never process-global, so
    /// two composed cases running side by side cannot arm each other.
    detached_dispatch: std::sync::atomic::AtomicBool,
}

/// A value of the view state that the making of a view reads.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ViewInput {
    WindowSize,
    /// A drawer or other widget, by its id without the `block:` scheme.
    WidgetOpen(String),
    /// The fold of an `expand_toggle`, by its target id without the scheme.
    Expanded(String),
}

impl ViewInput {
    pub fn widget_open(id: &str) -> Self {
        Self::WidgetOpen(id.strip_prefix("block:").unwrap_or(id).to_string())
    }

    pub fn expanded(id: &str) -> Self {
        Self::Expanded(id.strip_prefix("block:").unwrap_or(id).to_string())
    }
}

/// The view inputs one view, or the rows of one list, read, each with the
/// tick of [`ViewChanges`] up to which the value read is current.
pub type ReadSink = Arc<Mutex<BTreeMap<ViewInput, u64>>>;

/// Notes a read current up to tick `at`; of two reads of one input the older
/// one counts.
pub fn note_into(sink: &ReadSink, input: ViewInput, at: u64) {
    sink.lock()
        .unwrap()
        .entry(input)
        .and_modify(|tick| *tick = (*tick).min(at))
        .or_insert(at);
}

/// The sinks a making notes into, and the tick at which its context took the
/// space.
#[derive(Clone, Default)]
pub struct ReadFrame {
    pub sinks: Vec<ReadSink>,
    pub space_at: u64,
}

thread_local! {
    static READ_FRAMES: std::cell::RefCell<Vec<ReadFrame>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Notes `input`, read at tick `at`, into the sinks of the making that runs
/// on this thread. A read outside any making (a snapshot) is noted nowhere:
/// nothing wakes it.
pub fn note_read(input: ViewInput, at: u64) {
    READ_FRAMES.with(|frames| {
        if let Some(top) = frames.borrow().last() {
            for sink in &top.sinks {
                note_into(sink, input.clone(), at);
            }
        }
    });
}

/// Notes a read of the space the making's context holds: it is as old as
/// that context.
pub fn note_space_read() {
    let at = READ_FRAMES.with(|frames| frames.borrow().last().map(|top| top.space_at));
    if let Some(at) = at {
        note_read(ViewInput::WindowSize, at);
    }
}

/// Runs `make` with every read noted into the frame's sinks, and into no
/// outer frame.
pub fn reading_into<R>(frame: ReadFrame, make: impl FnOnce() -> R) -> R {
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            READ_FRAMES.with(|frames| frames.borrow_mut().pop());
        }
    }
    READ_FRAMES.with(|frames| frames.borrow_mut().push(frame));
    let _pop = Pop;
    make()
}

/// The frame of the making on this thread; no sinks outside a making.
pub fn current_frame() -> ReadFrame {
    READ_FRAMES.with(|frames| frames.borrow().last().cloned().unwrap_or_default())
}

/// One clock over all view inputs, and the tick at which each last changed.
#[derive(Clone, Default)]
pub struct ViewChanges {
    clock: Mutable<u64>,
    changed: Arc<Mutex<HashMap<ViewInput, u64>>>,
}

impl ViewChanges {
    /// Call after the new value is stored: a making that runs after the tick
    /// reads it.
    fn changed(&self, input: ViewInput) {
        let mut changed = self.changed.lock().unwrap();
        let now = self.clock.get() + 1;
        changed.insert(input, now);
        self.clock.set(now);
    }

    /// Ticks on every change of any view input.
    pub fn signal(&self) -> impl Signal<Item = u64> + Send + 'static {
        self.clock.signal()
    }

    pub fn now(&self) -> u64 {
        self.clock.get()
    }

    /// The latest change of an input in `reads` that came after its read
    /// and after tick `since`; `None` when every read is current.
    pub fn outdated_by(&self, reads: &BTreeMap<ViewInput, u64>, since: u64) -> Option<u64> {
        let changed = self.changed.lock().unwrap();
        reads
            .iter()
            .filter_map(|(input, &read_at)| {
                changed
                    .get(input)
                    .copied()
                    .filter(|&at| at > read_at.max(since))
            })
            .max()
    }

    /// Makes every view look at its reads again, as after a change: a read
    /// noted late can be outdated already.
    pub fn look_again(&self) {
        let _one_writer = self.changed.lock().unwrap();
        self.clock.set(self.clock.get() + 1);
    }

    /// Calls [`Self::look_again`] when a read in `sink` is outdated.
    pub fn look_again_if_outdated(&self, sink: &ReadSink) {
        if self.outdated_by(&sink.lock().unwrap(), 0).is_some() {
            self.look_again();
        }
    }
}

/// What the latest making of one view read, and whether a change since then
/// owes a new making.
pub struct ViewReads {
    changes: ViewChanges,
    sink: ReadSink,
}

impl ViewReads {
    pub fn new(changes: ViewChanges, sink: ReadSink) -> Arc<Self> {
        Arc::new(Self { changes, sink })
    }

    /// A whole making: what it reads replaces what the last one read. Build
    /// the context inside `make`, so its space is no older than the making.
    pub fn making<R>(&self, make: impl FnOnce() -> R) -> R {
        self.sink.lock().unwrap().clear();
        let frame = ReadFrame {
            sinks: vec![self.sink.clone()],
            space_at: self.changes.now(),
        };
        let made = reading_into(frame, make);
        self.changes.look_again_if_outdated(&self.sink);
        made
    }

    /// Counts the changes that outdate a read of the view, each once; the
    /// view is made again on each new count.
    pub fn wakes(self: &Arc<Self>) -> impl Signal<Item = u64> + Send + 'static {
        self.wakes_after(0)
    }

    /// [`Self::wakes`] for reads whose changes up to tick `answered` are
    /// already answered.
    pub fn wakes_after(
        self: &Arc<Self>,
        mut answered: u64,
    ) -> impl Signal<Item = u64> + Send + 'static {
        let reads = self.clone();
        let mut wakes = 0u64;
        self.changes
            .signal()
            .map(move |_| {
                let latest = reads
                    .changes
                    .outdated_by(&reads.sink.lock().unwrap(), answered);
                if let Some(latest) = latest {
                    answered = latest;
                    wakes += 1;
                }
                wakes
            })
            .dedupe()
    }
}

impl UiState {
    fn new() -> Self {
        Self {
            focused_block: Mutable::new(None),
            user_caret_generation: Mutable::new(0),
            caret_order: Arc::default(),
            view_changes: ViewChanges::default(),
            viewport: Mutable::new(None),
            pending_caret_seed: Mutable::new(None),
            pending_authority_reseed: Mutable::new(None),
            focused_occurrence: Mutable::new(None),
            main_nav_generation: Mutable::new(0),
            main_view_generation: Mutable::new(0),
            expanded_view: Mutex::new(HashMap::new()),
            expanded_view_observed: Mutex::new(std::collections::HashSet::new()),
            op_failure_sink: Arc::new(Mutex::new(None)),
            dispatch_journal: Arc::new(crate::dispatch_journal::DispatchJournal::new()),
            ephemeral_newborns: Arc::new(crate::creation_slot::EphemeralNewborns::new()),
            detached_dispatch: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Shared handle to the ephemeral-newborn registry (birth-on-focus).
    pub fn ephemeral_newborns(&self) -> Arc<crate::creation_slot::EphemeralNewborns> {
        self.ephemeral_newborns.clone()
    }

    /// Shared handle to this engine's dispatch journal.
    pub fn dispatch_journal(&self) -> Arc<crate::dispatch_journal::DispatchJournal> {
        self.dispatch_journal.clone()
    }

    /// Whether the UI-adjacent commit seams take the fire-and-forget door. See
    /// the field's docs; `false` outside an armed PBT run.
    pub fn detached_dispatch(&self) -> bool {
        self.detached_dispatch
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Arm/disarm the fire-and-forget door for this engine. The composed
    /// keystone's masked arm sets it around ONE transition and clears it again,
    /// so the door choice is scoped to the transitions the mask names.
    pub fn set_detached_dispatch(&self, on: bool) {
        self.detached_dispatch
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Install the op-execution failure sink (frontend shell wiring). Each
    /// failure message is routed VERBATIM so the caller sees, e.g., the
    /// fail-closed delete's `delete_subtree` / `delete_keep_children` guidance.
    pub fn set_op_failure_sink(&self, sink: Arc<dyn Fn(String) + Send + Sync>) {
        *self.op_failure_sink.lock().unwrap() = Some(sink);
    }

    /// Cloned handle to the op-failure sink for use inside a spawned dispatch
    /// task (which can't borrow `&UiState`). `None` when no shell installed
    /// one.
    fn op_failure_sink_handle(&self) -> Option<Arc<dyn Fn(String) + Send + Sync>> {
        self.op_failure_sink.lock().unwrap().clone()
    }

    /// Seed value for an `expand_toggle` whose `target_id` is `target_id`, or
    /// `None` when the user has never driven this toggle (builder then keeps
    /// its collapsed-until-clicked default). Records the read so a driver
    /// can tell the toggle actually rendered (fail-loud companion to
    /// [`Self::set_block_expanded_view`]).
    pub(crate) fn block_expanded_view(&self, target_id: &str) -> Option<bool> {
        // Scheme-agnostic key, so a caller holding either spelling of a block
        // id reaches the same entry. Node LOOKUP is not: `find_expand_toggle`
        // compares against the builder's schemed `target_id` prop verbatim.
        let key = target_id.strip_prefix("block:").unwrap_or(target_id);
        note_read(ViewInput::expanded(key), self.view_changes.now());
        self.expanded_view_observed
            .lock()
            .unwrap()
            .insert(key.to_string());
        self.expanded_view.lock().unwrap().get(key).copied()
    }

    /// Record view-local expansion intent for `target_id` and wake the views
    /// that read it. Clears the observed flag
    /// so a subsequent re-render can confirm the toggle actually re-rendered.
    pub(crate) fn set_block_expanded_view(&self, target_id: &str, expanded: bool) {
        let key = target_id.strip_prefix("block:").unwrap_or(target_id);
        self.expanded_view
            .lock()
            .unwrap()
            .insert(key.to_string(), expanded);
        self.expanded_view_observed.lock().unwrap().remove(key);
        self.view_changed(ViewInput::expanded(key));
    }

    /// Wakes the views that read `input`; call after storing its new value.
    pub(crate) fn view_changed(&self, input: ViewInput) {
        self.view_changes.changed(input);
    }

    pub fn view_changes(&self) -> &ViewChanges {
        &self.view_changes
    }

    /// Whether an `expand_toggle` builder has read a seed for `target_id` since
    /// the last [`Self::set_block_expanded_view`] — i.e. the target's toggle
    /// actually (re)rendered.
    pub(crate) fn expand_toggle_observed(&self, target_id: &str) -> bool {
        let key = target_id.strip_prefix("block:").unwrap_or(target_id);
        self.expanded_view_observed.lock().unwrap().contains(key)
    }

    /// Current main-region navigation generation. Bumped on each page change in
    /// the `main` region; see [`Self::bump_main_nav`].
    pub fn main_nav_generation(&self) -> u64 {
        self.main_nav_generation.get()
    }

    /// Record that a *page navigation* was dispatched into the `main` region,
    /// so the frontend resets main-panel scroll.
    fn bump_main_nav(&self) {
        self.main_nav_generation
            .set(self.main_nav_generation.get() + 1);
    }

    /// Current main-region view generation; see [`Self::main_view_generation`].
    pub fn main_view_generation(&self) -> u64 {
        self.main_view_generation.get()
    }

    /// Signal over [`Self::main_view_generation`], for consumers that must act
    /// on a `main`-region cursor move rather than poll for one.
    pub fn main_view_signal(&self) -> impl Signal<Item = u64> {
        self.main_view_generation.signal()
    }

    /// The [`Self::main_view_generation`] handle to bump once `intent` has
    /// committed, if it is a navigation of the `main` region. `close` names no
    /// region and counts as one, so a bump means the root MAY have moved.
    fn main_view_bump_on_commit(
        &self,
        intent: &crate::operations::OperationIntent,
    ) -> Option<Mutable<u64>> {
        if intent.entity_name != "navigation" || NavigationOp::from_str(&intent.op_name).is_err() {
            return None;
        }
        let region = intent
            .params
            .get("region")
            .and_then(|v| v.as_string())
            .unwrap_or("main");
        (region == "main").then(|| self.main_view_generation.clone())
    }

    /// SPIKE: set the focused occurrence alongside the focused block. `None`
    /// restores canonical focus. Additive — no effect on `focused_block`.
    pub(crate) fn set_focus_occurrence(&self, occ: Option<u32>) {
        if self.focused_occurrence.get_cloned() != occ {
            self.focused_occurrence.set(occ);
        }
    }

    /// SPIKE: read the currently focused occurrence (`None` = canonical).
    pub(crate) fn focused_occurrence(&self) -> Option<u32> {
        self.focused_occurrence.get_cloned()
    }

    /// Get a signal that fires when the viewport changes. Include in reactive
    /// signal combinators to trigger re-interpretation on window resize and
    /// breakpoint changes.
    pub fn generation_signal(&self) -> impl Signal<Item = u64> {
        self.view_changes.signal()
    }

    /// Set the currently focused block. Pass `None` to clear focus.
    ///
    /// Does NOT bump `ui_generation`. Focus is pure UI state that GPUI
    /// handles via `window.focus()` — the old editor's `on_blur` stops its
    /// blink cursor, the new editor's `on_focus` starts it. Bumping
    /// `ui_generation` would cause live-query shells to replace their entire
    /// tree (re-creating editors for all 269 rows), producing multiple
    /// cursors. Mutate the focused-block signal directly. Crate-private:
    /// external callers (test code, frontend impls) MUST go through the
    /// `navigation.focus` / `navigation.editor_focus` / `navigation.go_home`
    /// intent so that `seat_caret_for_navigation` keeps the SQL
    /// nav-history table in sync. Test-side direct calls were removed
    /// in `frontends/tui/TODO.md` items A2–A5; this visibility change
    /// (item B1) closes the door so it can't be reopened by accident.
    pub(crate) fn set_focus(&self, block_id: Option<EntityUri>) {
        self.set_focus_placed(block_id, CaretPlacement::Seating);
    }

    /// [`Self::set_focus`], saying whether this is the user taking the caret or
    /// the engine placing it for them. The user half bumps
    /// [`Self::user_caret_generation`] BEFORE the no-op guard, so re-placing
    /// the caret on the row it already holds still registers as the user
    /// taking it.
    pub(crate) fn set_focus_placed(&self, block_id: Option<EntityUri>, placement: CaretPlacement) {
        self.note_placement(placement);
        self.move_focus(block_id);
    }

    fn note_placement(&self, placement: CaretPlacement) {
        if placement == CaretPlacement::UserPlacement {
            self.user_caret_generation
                .set(self.user_caret_generation.get() + 1);
            self.person_moved();
        }
    }

    fn move_focus(&self, block_id: Option<EntityUri>) {
        // Drop a stale caret seed unless it targets the block we're focusing
        // (so a plain click defaults that block's caret to end-of-text, while
        // a `set_focus_with_caret` that pre-armed the seed for this same block
        // keeps it). The seed is read non-destructively, so this set/clear is
        // the only thing that ages it out.
        if let Some((ref seed_block, _)) = self.pending_caret_seed.get_cloned() {
            if Some(seed_block) != block_id.as_ref() {
                self.pending_caret_seed.set(None);
            }
        }
        if self.focused_block.get_cloned() == block_id {
            return;
        }
        self.focused_block.set(block_id);
    }

    /// Move focus to `block` and arm a one-shot initial caret offset for the
    /// editor that mounts for it. Used by focus moves whose caret must NOT
    /// default to end-of-text — split (offset 0), join (join boundary),
    /// cross-block nav (placement offset). The mounting editor reads the seed
    /// via [`peek_caret_seed`](Self::peek_caret_seed) (non-destructively, so
    /// both the synchronous first-mount grab and the focus subscription can
    /// apply it idempotently). `placement` says who moved the caret; see
    /// [`Self::set_focus_placed`].
    pub(crate) fn set_focus_with_caret_placed(
        &self,
        block: EntityUri,
        offset: usize,
        placement: CaretPlacement,
    ) {
        self.note_placement(placement);
        self.pending_caret_seed.set(Some((block.clone(), offset)));
        self.move_focus(Some(block)); // keeps the seed (same block)
    }

    /// Goes up with each move by the person: a click, an arrow into another
    /// line, a new line in an empty row, a navigation of `main`. The answer to
    /// an operation leaves it as it is, so an equal count means that the person
    /// stayed.
    ///
    /// [`Self::user_caret_generation`] does not count navigations.
    pub fn person_moves(&self) -> u64 {
        self.caret_order.lock().unwrap().person_moves
    }

    fn person_moved(&self) {
        self.caret_order.lock().unwrap().person_moves += 1;
    }

    fn focus_at_dispatch(&self) -> FocusAtDispatch {
        let mut order = self.caret_order.lock().unwrap();
        order.sent += 1;
        FocusAtDispatch {
            focused_block: self.focused_block.clone(),
            caret_seed: self.pending_caret_seed.clone(),
            order: self.caret_order.clone(),
            person_moves: order.person_moves,
            sent: order.sent,
        }
    }

    /// Monotonic count of explicit user caret placements; see
    /// [`CaretPlacement`].
    pub fn user_caret_generation(&self) -> u64 {
        self.user_caret_generation.get()
    }

    /// Cloned handle to the user-placement counter, for the spawned caret seat
    /// (which cannot borrow `&self`). `Mutable` clones share state.
    fn user_caret_generation_handle(&self) -> Mutable<u64> {
        self.user_caret_generation.clone()
    }

    /// Cloned `Mutable` handles for the focus signal + pending caret seed.
    /// Used by the spawned caret seat, which can't borrow `&self`. `Mutable`
    /// clones share state.
    fn focus_handles(&self) -> FocusHandles {
        (self.focused_block.clone(), self.pending_caret_seed.clone())
    }

    /// Cloned handles a spawned task mirrors an ordinary `navigation.focus`
    /// into; see [`ReactiveEngine::follow_dangling_link`], whose
    /// create→navigate chain cannot borrow `&self`.
    fn nav_focus_handles(&self) -> NavFocusHandles {
        NavFocusHandles {
            focused_block: self.focused_block.clone(),
            main_nav: self.main_nav_generation.clone(),
            main_view: self.main_view_generation.clone(),
        }
    }

    /// Read the pending caret seed for `block` without consuming it. Returns
    /// the armed offset, or `None` (caller defaults the caret to end-of-text).
    /// Non-destructive so the first-mount grab and the focus subscription can
    /// both apply it without racing; the seed is aged out by [`set_focus`]
    /// when focus moves to a different block.
    pub fn peek_caret_seed(&self, block: &EntityUri) -> Option<usize> {
        match self.pending_caret_seed.get_cloned() {
            Some((ref b, offset)) if b == block => Some(offset),
            _ => None,
        }
    }

    /// Consume (clear) the caret seed if it targets `block`. Called by the
    /// mounting editor the moment it applies the seed, making the seed strictly
    /// single-use so a later click cannot re-apply the stale op-follow-up
    /// offset (the caret-0/prepend corruption after split+join, BugFunnel
    /// 2026-07-11 row 80). A no-op when the armed seed targets a different
    /// block — that block's mount will consume its own seed. Unlike
    /// [`set_focus`]'s aging (which only clears on a focus MOVE to a
    /// different block), this clears even while focus stays put, closing
    /// the window where a "failed click elsewhere" leaves the seed armed
    /// for a re-click.
    pub fn consume_caret_seed(&self, block: &EntityUri) {
        if let Some((ref seed_block, _)) = self.pending_caret_seed.get_cloned() {
            if seed_block == block {
                self.pending_caret_seed.set(None);
            }
        }
    }

    /// Whether an authority re-seed is armed for `block`.
    pub fn authority_reseed_armed(&self, block: &EntityUri) -> bool {
        self.pending_authority_reseed.get_cloned().as_ref() == Some(block)
    }

    /// Clear the armed authority re-seed if it targets `block`. Called before
    /// the row's next local edit is sent: that edit makes the editor the
    /// authority again, so a still-armed re-seed must never reach it.
    pub fn consume_authority_reseed(&self, block: &EntityUri) {
        if self.authority_reseed_armed(block) {
            self.pending_authority_reseed.set(None);
        }
    }

    /// Cloned handles for arming an authority re-seed from a spawned task.
    pub fn authority_reseed_handle(&self) -> AuthorityReseedHandle {
        AuthorityReseedHandle {
            pending: self.pending_authority_reseed.clone(),
            focus: self.focused_block.clone(),
        }
    }

    /// Get the currently focused block ID.
    ///
    /// This is the CARET, not the navigation root: the root of the main
    /// region lives in SQL (`navigation_history` → the `focus_roots` matview,
    /// read back through `QueryEngine::region_view_root`). The two differ
    /// after any navigation into `main`, which seats the caret on the
    /// destination's first editable row rather than on the destination itself.
    ///
    /// The value can name a creation affordance rather than a block; use
    /// [`Self::caret`] rather than re-sniffing the id.
    pub fn focused_block(&self) -> Option<EntityUri> {
        self.focused_block.get_cloned()
    }

    /// The caret, parsed. The single place the focus authority's raw value is
    /// classified as block-or-affordance.
    pub fn caret(&self) -> crate::row_origin::Caret {
        crate::row_origin::Caret::from_focus(self.focused_block.get_cloned().as_ref())
    }

    /// Cloned handle to the focused-block `Mutable`. Used by reactive
    /// row providers (`focus_chain`) that need both a synchronous
    /// snapshot and a long-lived signal source. `Mutable` clones share
    /// state.
    pub fn focused_block_mutable(&self) -> Mutable<Option<EntityUri>> {
        self.focused_block.clone()
    }

    /// Update the root viewport. Called by the platform shell on window
    /// resize, keyboard show/hide, orientation change, etc.
    ///
    /// Wakes the views that read the window size. An equal value wakes none.
    pub fn set_viewport(&self, info: ViewportInfo) {
        if self.viewport.get_cloned() == Some(info) {
            return;
        }
        self.viewport.set(Some(info));
        self.view_changed(ViewInput::WindowSize);
    }

    /// Get a snapshot of the current viewport.
    pub fn viewport(&self) -> Option<ViewportInfo> {
        self.viewport.get_cloned()
    }

    /// Put the viewport back to a previously captured [`Self::viewport`]
    /// snapshot, INCLUDING the "no viewport known yet" state. `set_viewport`
    /// cannot express that state, so a caller that restores only a `Some`
    /// leaves its own viewport in place for every later render on the shared
    /// engine — which silently changes every downstream `if_space` breakpoint
    /// (the default layout renders the sidebars `overlay` below 600 px).
    pub fn restore_viewport(&self, previous: Option<ViewportInfo>) {
        if self.viewport.get_cloned() == previous {
            return;
        }
        self.viewport.set(previous);
        self.view_changed(ViewInput::WindowSize);
    }

    /// Get a signal for the current viewport — used by the root
    /// `ReactiveView` to mirror viewport changes into its `space` Mutable.
    pub fn viewport_signal(&self) -> impl Signal<Item = Option<ViewportInfo>> {
        self.viewport.signal()
    }

    /// Build a predicate evaluation context for a given block.
    ///
    /// Returns a `HashMap<String, Value>` with:
    /// - `is_focused`: true if this block is the focused block
    /// - viewport variables (viewport_width_px, etc.)
    ///
    /// Note: `view_mode` and `is_expanded` are added by
    /// `ReactiveEngine::ui_state()` from the engine's keyed caches, not
    /// here.
    pub fn context_for(&self, block_id: &EntityUri) -> HashMap<String, holon_api::Value> {
        let mut ctx = HashMap::new();

        let is_focused = self.focused_block.get_cloned().as_ref() == Some(block_id);
        ctx.insert(
            "is_focused".to_string(),
            holon_api::Value::Boolean(is_focused),
        );

        // ALLOW(fallback): the seeded global viewport is intentionally
        // emitted as a default-value baseline that per-subtree writes from
        // `pick_active_variant` then shadow — see CLAUDE.md "Falls back
        // visibly — clearly signals degraded mode" — so blocks not reached
        // by any partitioning container's space cascade still have a
        // viewport context to evaluate `viewport_*` predicates against.
        // Global viewport baseline: emitted so blocks not reached by any
        // partitioning container's space cascade still have something to
        // evaluate their `viewport_*` predicates against. Per-subtree
        // `available_*` values written by `pick_active_variant` shadow
        // these (they're merged *after* `context_for`).
        note_read(ViewInput::WindowSize, self.view_changes.now());
        if let Some(vp) = self.viewport.get_cloned() {
            ctx.insert(
                "viewport_width_px".to_string(),
                holon_api::Value::Float(vp.width_px as f64),
            );
            ctx.insert(
                "viewport_height_px".to_string(),
                holon_api::Value::Float(vp.height_px as f64),
            );
            ctx.insert(
                "viewport_width_physical_px".to_string(),
                holon_api::Value::Float((vp.width_px * vp.scale_factor) as f64),
            );
            ctx.insert(
                "viewport_height_physical_px".to_string(),
                holon_api::Value::Float((vp.height_px * vp.scale_factor) as f64),
            );
            ctx.insert(
                "scale_factor".to_string(),
                holon_api::Value::Float(vp.scale_factor as f64),
            );
        }

        ctx
    }
}

// ── ReactiveEngine ───────────────────────────────────────────────────────

/// The reactive middle layer.
///
/// Manages per-block `ReactiveRenderedRows` instances. Each block's UiEvent
/// stream feeds its ReactiveRenderedRows; the signal graph produces ViewModels
/// on demand. Frontends consume via `watch()` (stream) or `snapshot()`
/// (polling). TODO: This looks like a god-class heavily violating SRP
pub struct ReactiveEngine {
    registry: Arc<ReactiveRegistry>,
    session: Arc<FrontendSession>,
    pub runtime_handle: tokio::runtime::Handle,
    interpret_fn: InterpretFn,
    /// The shared shadow interpreter, built once by
    /// `HolonFrontendModule::configure()` and injected here via DI. Used by
    /// `BuilderServices::interpret`.
    interpreter: Arc<RenderInterpreter<ReactiveViewModel>>,
    watchers: Arc<Mutex<HashMap<EntityUri, WatcherState>>>,
    ui_watermark: Arc<crate::render_epoch::UiWatermark>,
    ui_state: UiState,
    /// Reactive keybinding registry: operation_name → key chord.
    /// Keybindings are joined into OperationDescriptors during ViewModel
    /// construction.
    key_bindings: MutableBTreeMap<String, holon_api::KeyChord>,
    /// Shared Weak-ref cache of `ReactiveRowProvider`s produced by
    /// value functions like `focus_chain()` / `ops_of(uri)`. Reused
    /// across render passes so identical `(name, args)` calls share an
    /// Arc instead of each building a fresh provider.
    provider_cache: Arc<crate::provider_cache::ProviderCache>,
    /// Optional entity-cell registry (e.g. holon's Loro-backed
    /// `BlockCellRegistry`). When `Some`, `BuilderServices::editable_text()`
    /// resolves `live_field::<String>(EntityUri::block(id), "content")`
    /// through it. Set by frontend DI factories that want CRDT-backed editors.
    pub block_cell_registry: Mutex<Option<Arc<dyn crate::cell::EntityCellRegistry>>>,
    /// The dispatcher's write-tier authority, asked before a creation-slot
    /// birth mints anything.
    write_tier: Arc<dyn holon_core::WriteTierAuthority>,
    /// Shared slot used to recover an owned `Arc<dyn BuilderServices>` from
    /// inside `&self` methods. Populated by the owning frontend right after
    /// the engine is wrapped in an Arc; `clone_arc()` reads it.
    pub services_slot: Arc<std::sync::OnceLock<Arc<dyn BuilderServices>>>,

    /// The session-level advice weave sidecar (ADR 0022): anchor → synthesized
    /// advice rows, read synchronously and purely by
    /// [`BuilderServices::advice_children`] during interpretation. Populated by
    /// [`Self::refresh_advice_sidecar`] (deterministic settle) and by the
    /// lazily spawned reactive weaver
    /// ([`crate::advice_weaver::spawn_session_weaver`]), both writing this
    /// same map. Empty when no active rule matches — the snapshot then
    /// stays byte-identical to a pre-advice render.
    advice_sidecar: crate::advice_weaver::AdviceSidecar,
    /// Guards the one-time lazy spawn of the reactive advice weaver (spawned on
    /// first `advice_children` call, once a query engine is wired).
    advice_weaver_started: std::sync::atomic::AtomicBool,

    /// The named row sources collections in this engine may be built over.
    ///
    /// Filled in after construction, because the holders behind the sources
    /// (the condition bus, integration state) are wired later than the engine
    /// itself. Until then the registry is absent and every `source:` argument
    /// is refused by name — the disclosure a silently-empty collection would
    /// not give.
    row_sources: Arc<std::sync::OnceLock<Arc<holon_api::row_source::RowSourceRegistry>>>,

    row_notices: Arc<crate::row_notices::RowNotices>,

    watches_live_queries: std::sync::atomic::AtomicBool,
}

impl ReactiveEngine {
    pub fn new(
        session: Arc<FrontendSession>,
        runtime_handle: tokio::runtime::Handle,
        interpreter: Arc<RenderInterpreter<ReactiveViewModel>>,
        interpret_fn: impl Fn(&RenderExpr, &[Arc<DataRow>]) -> ReactiveViewModel + Send + Sync + 'static,
        services_slot: Arc<std::sync::OnceLock<Arc<dyn BuilderServices>>>,
        write_tier: Arc<dyn holon_core::WriteTierAuthority>,
    ) -> Self {
        use holon_api::input_types::Key;

        let key_bindings = MutableBTreeMap::new();
        {
            let mut bindings = key_bindings.lock_mut();
            bindings.insert_cloned(
                "cycle_task_state".into(),
                holon_api::KeyChord::new(&[Key::Cmd, Key::Enter]),
            );
            bindings.insert_cloned(
                "split_block".into(),
                holon_api::KeyChord::new(&[Key::Enter]),
            );
            bindings.insert_cloned(
                "join_block".into(),
                holon_api::KeyChord::new(&[Key::Backspace]),
            );
            bindings.insert_cloned("indent".into(), holon_api::KeyChord::new(&[Key::Tab]));
            bindings.insert_cloned(
                "outdent".into(),
                holon_api::KeyChord::new(&[Key::Shift, Key::Tab]),
            );
            bindings.insert_cloned(
                "move_up".into(),
                holon_api::KeyChord::new(&[Key::Alt, Key::Up]),
            );
            bindings.insert_cloned(
                "move_down".into(),
                holon_api::KeyChord::new(&[Key::Alt, Key::Down]),
            );
        }

        let engine = Self {
            registry: Arc::new(ReactiveRegistry::new()),
            ui_watermark: crate::render_epoch::UiWatermark::new(session.query_engine()),
            session,
            runtime_handle,
            interpret_fn: Arc::new(interpret_fn),
            interpreter,
            watchers: Arc::new(Mutex::new(HashMap::new())),
            ui_state: UiState::new(),
            key_bindings,
            provider_cache: Arc::new(crate::provider_cache::ProviderCache::new()),
            block_cell_registry: Mutex::new(None),
            write_tier,
            services_slot,
            advice_sidecar: Arc::new(Mutex::new(HashMap::new())),
            advice_weaver_started: std::sync::atomic::AtomicBool::new(false),
            row_sources: Arc::new(std::sync::OnceLock::new()),
            row_notices: Arc::default(),
            watches_live_queries: std::sync::atomic::AtomicBool::new(false),
        };
        engine.register_memstats();
        engine.show_typed_notices();
        engine.leave_blocks_with_the_focus();
        engine
    }

    /// Call before the first drawing of a frontend that
    /// [watches its live queries](BuilderServices::watches_live_queries).
    pub fn watch_live_queries(&self) {
        self.watches_live_queries
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Show failures of operations through `sink`, first of all that an
    /// earlier session left typed text outside the store.
    pub fn set_op_failure_sink(&self, sink: OpFailureSink) {
        let file = self.session.unsaved_text_file();
        if file.exists() {
            sink(format!(
                "Text of an earlier session was not saved. It is in {}",
                file.display()
            ));
        }
        self.ui_state.set_op_failure_sink(sink);
    }

    /// Text that a person typed and the store did not take must be seen.
    fn show_typed_notices(&self) {
        let tracker = self.session.error_tracker().clone();
        let sink = Arc::clone(&self.ui_state.op_failure_sink);
        self.session
            .show_typed_notices(self.runtime_handle.clone(), move |notice| {
                tracker.record_error();
                tracing::error!("{notice}");
                let sink = sink.lock().unwrap().clone();
                if let Some(sink) = sink {
                    sink(notice.to_string());
                }
            });
    }

    /// Focus moves in several places, so its signal says when a block is left.
    fn leave_blocks_with_the_focus(&self) {
        use futures::StreamExt;
        let session = Arc::downgrade(&self.session);
        let mut focus = self
            .ui_state
            .focused_block_mutable()
            .signal_cloned()
            .to_stream();
        self.runtime_handle.spawn(async move {
            // The signal can skip a block that had the focus for a moment.
            while let Some(focused) = focus.next().await {
                let Some(session) = session.upgrade() else {
                    return;
                };
                tokio::spawn(session.leave_blocks(focused.as_ref()));
            }
        });
    }

    /// Register the session-scoped task that tears down every UI watch on
    /// shutdown.
    ///
    /// The teardown lives here, not in `watch_ui`, because this map is the only
    /// thing that can reach the watchers. `Weak`, so the registration cannot
    /// keep the engine alive.
    pub fn stop_watchers_on_shutdown(&self, shutdown: &SessionShutdown) {
        let watchers = Arc::downgrade(&self.watchers);
        let cancelled = shutdown.cancelled();
        shutdown.spawn("ui-watchers", async move {
            cancelled.await;
            let Some(watchers) = watchers.upgrade() else {
                return;
            };
            let states = std::mem::take(&mut *watchers.lock().expect("watchers mutex poisoned"));
            for (block_id, state) in states {
                // Joined, not merely aborted: an abort only schedules
                // cancellation, and the store closes as soon as this task
                // returns. The join is also what drops the task's
                // `WatchHandle`, whose `ActorAbortGuard` stops the rest of the
                // pipeline.
                state.task.abort();
                let _ = state.task.await;
                tracing::debug!(%block_id, "session shutdown: UI watcher stopped");
            }
        });
    }

    /// Publish the frontend-side memory counters to the process sampler.
    ///
    /// Reads the live maps rather than mirroring them, so the numbers cannot
    /// drift from the state they describe — but only through `Weak`, because a
    /// reader parked in a process-global map must not keep watcher tasks and
    /// reactive state alive past their engine.
    fn register_memstats(&self) {
        let watchers = Arc::downgrade(&self.watchers);
        let registry = Arc::downgrade(&self.registry);
        holon_core::memstats::register(
            "reactive",
            Arc::new(move || {
                let (Some(watchers), Some(registry)) = (watchers.upgrade(), registry.upgrade())
                else {
                    return Vec::new();
                };
                let active_watchers =
                    watchers.lock().expect("watchers mutex poisoned").len() as u64;
                let registry_entries = registry
                    .entries
                    .lock()
                    .expect("reactive registry mutex poisoned")
                    .len() as u64;
                vec![
                    ("active_watchers", active_watchers),
                    ("registry_entries", registry_entries),
                    ("interpretation_passes", interpretation_passes()),
                ]
            }),
        );
    }

    /// Recompute the advice weave sidecar from the current SQL state (one-shot
    /// canonical read over every anchor the active rule produces). Called by
    /// the composed settle to converge the weave deterministically before a
    /// snapshot; also the recompute the reactive weaver runs on each
    /// trigger. A no-Turso (Loro-only) session has no query engine → the
    /// sidecar stays empty.
    pub async fn refresh_advice_sidecar(&self) {
        match self.session.query_engine() {
            Some(query_engine) => {
                crate::advice_weaver::recompute_sidecar(query_engine.as_ref(), &self.advice_sidecar)
                    .await
            }
            None => self.advice_sidecar.lock().unwrap().clear(),
        }
    }

    /// Lazily start the reactive advice weaver exactly once, as soon as a query
    /// engine is wired. Idempotent and cheap on the hot path (an
    /// already-started atomic load). A session that never wires a query
    /// engine never spawns it.
    fn ensure_advice_weaver(&self) {
        use std::sync::atomic::Ordering;
        if self.advice_weaver_started.load(Ordering::Relaxed) {
            return;
        }
        let Some(query_engine) = self.session.query_engine() else {
            return;
        };
        if self.advice_weaver_started.swap(true, Ordering::SeqCst) {
            return;
        }
        crate::advice_weaver::spawn_session_weaver(
            &self.runtime_handle,
            query_engine,
            self.advice_sidecar.clone(),
        );
    }

    /// Access the shared `ReactiveRowProvider` cache. Value functions
    /// that construct providers (`focus_chain`, `ops_of`, ...) route
    /// through this cache via `get_or_create` so callers that produce
    /// the same `(name, args)` share an Arc.
    pub fn provider_cache(&self) -> &crate::provider_cache::ProviderCache {
        &self.provider_cache
    }

    /// Access the UI state for focus/view-mode management.
    pub fn ui_state(&self) -> &UiState {
        &self.ui_state
    }

    /// Access the reactive keybinding registry.
    pub fn key_bindings(&self) -> &MutableBTreeMap<String, holon_api::KeyChord> {
        &self.key_bindings
    }

    /// Start watching a block and return a `Signal<ReactiveViewModel>`.
    ///
    /// The signal re-evaluates when the block's render expression or data
    /// changes. Poll this directly from a GPUI `cx.spawn` — no intermediate
    /// channel needed. CDC writes from tokio wake the signal cross-thread.
    pub fn watch_signal(
        &self,
        block_id: &EntityUri,
    ) -> Pin<Box<dyn Signal<Item = ReactiveViewModel> + Send>> {
        let results = self.ensure_watching(block_id);
        let reads = ViewReads::new(self.ui_state.view_changes().clone(), ReadSink::default());
        let interpret = self.interpret_fn.clone();
        let wakes = reads.wakes();
        results
            .reactive_signal_with_ui_gen(
                Arc::new(move |expr: &RenderExpr, rows: &[Arc<DataRow>]| {
                    reads.making(|| interpret(expr, rows))
                }),
                wakes,
            )
            .boxed()
    }

    /// Watch a block's data and structure, but NOT ui_generation.
    ///
    /// Unlike `watch_signal`, this does NOT react to `ui_generation` changes
    /// (focus, view_mode). Use for the root layout and other containers whose
    /// interpretation doesn't depend on UI state — avoids the full re-render
    /// cascade that `watch_signal` triggers on every focus change.
    pub fn watch_data_signal(
        &self,
        block_id: &EntityUri,
    ) -> Pin<Box<dyn Signal<Item = ReactiveViewModel> + Send>> {
        let results = self.ensure_watching(block_id);
        results.reactive_signal(self.interpret_fn.clone()).boxed()
    }

    /// Start watching a block and return a `Stream<Item = ReactiveViewModel>`.
    ///
    /// Convenience wrapper over `watch_signal()` for consumers that need a
    /// Stream (non-GPUI frontends, tests). Prefer `watch_signal()` +
    /// `for_each` for GPUI.
    pub fn watch(
        &self,
        block_id: &EntityUri,
    ) -> Pin<Box<dyn futures::Stream<Item = ReactiveViewModel> + Send>> {
        Box::pin(self.watch_signal(block_id).to_stream())
    }

    /// Watch a block for snapshot-pipeline frontends (the wasm worker → web
    /// page path): unlike [`Self::watch`], the stream ALSO re-fires when
    /// editor focus moves. `is_focused` is baked into every interpretation
    /// (`UiState::context_for`), and a snapshot consumer has no live widget
    /// tree with a focus driver to patch the `rendered_text` ⇄
    /// `editable_text` variant in place — re-interpreting is its only way
    /// to observe a focus change. GPUI must NOT use this: re-interpreting
    /// per focus change would recreate its editors (see the
    /// [`UiState::set_focus`] doc on multiple cursors).
    pub fn watch_snapshot_stream(
        &self,
        block_id: &EntityUri,
    ) -> Pin<Box<dyn futures::Stream<Item = ReactiveViewModel> + Send>> {
        let results = self.ensure_watching(block_id);
        let vp_gen = self.ui_state.generation_signal();
        let focus = self.ui_state.focused_block_mutable().signal_cloned();
        let combined = map_ref! {
            let g = vp_gen,
            let f = focus
            => {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                g.hash(&mut h);
                f.hash(&mut h);
                h.finish()
            }
        };
        Box::pin(
            results
                .reactive_signal_with_ui_gen(self.interpret_fn.clone(), combined)
                .to_stream(),
        )
    }

    /// Watch a block with per-row collection reactivity.
    ///
    /// Returns a `LiveBlock` whose `tree` contains `ReactiveChildren` with
    /// `MutableVec`s that are updated per-row in the background. The
    /// `structural_changes` stream emits only when the render expression
    /// changes — data-only changes update the tree in-place via the MutableVec.
    ///
    /// `services` must be `Arc<ReactiveEngine>` cast to `Arc<dyn
    /// BuilderServices>`. (Passed explicitly to avoid self-referential
    /// `Arc<Self>` inside the engine.)
    pub fn watch_live(
        &self,
        block_id: &EntityUri,
        services: Arc<dyn BuilderServices>,
    ) -> LiveBlock {
        let (results, watch_guard) = self.acquire_watch(block_id, services.clone());

        // Interpret the initial tree from current snapshot.
        // If render_expr is Loading (watcher hasn't delivered yet), return a
        // Interpret the initial tree from current snapshot.
        // If render_expr is still loading (watcher hasn't delivered yet), the
        // "loading" builder produces a simple empty widget — no collection
        // drivers to wire. The structural_changes stream delivers the real
        // tree when the first Structure event arrives.
        let (expr, rows) = results.snapshot();
        let expr_name = match &expr {
            holon_api::render_types::RenderExpr::FunctionCall { name, .. } => name.as_str(),
            _ => "non-function",
        };
        tracing::debug!(
            "[watch_live] block={block_id}, expr={expr_name}, rows={}",
            rows.len()
        );
        let ctx = RenderContext {
            data_rows: rows.into(),
            data_source: Some(results.clone()),
            // Width-derived defaults (the accordion's collapse rule,
            // `if_space`) resolve here too, so this path needs the same
            // measured space `snapshot_resolved` reads.
            context_entity: Some(block_id.to_string()),
            ..Default::default()
        };
        let reads = ViewReads::new(self.ui_state.view_changes().clone(), ReadSink::default());
        let tree = reads.making(|| {
            services.interpret(
                &expr,
                &ctx.with_optional_space(services.viewport_snapshot()),
            )
        });
        // ReactiveView nodes inside the tree self-manage their drivers
        crate::reactive_view::start_reactive_views(&tree, &services, &self.runtime_handle);

        // Structural signal — fires when render_expr OR ui_state changes.
        // Builds a RenderContext with the live data_source so the macro
        // produces Streaming collections (not Static snapshots).
        let results_for_signal = results.clone();
        let services_for_signal = services.clone();
        let block_id_for_signal = block_id.clone();
        let wakes = reads.wakes();
        let structural = results.structural_signal_with_ui_gen(
            Arc::new(move |expr: &RenderExpr, rows: &[Arc<DataRow>]| {
                let ctx = RenderContext {
                    data_rows: rows.to_vec().into(),
                    data_source: Some(results_for_signal.clone()),
                    context_entity: Some(block_id_for_signal.to_string()),
                    ..Default::default()
                };
                reads.making(|| {
                    let ctx = ctx.with_optional_space(services_for_signal.viewport_snapshot());
                    services_for_signal.interpret(expr, &ctx)
                })
            }),
            wakes,
        );
        let structural_stream = Box::pin(structural.to_stream());

        LiveBlock {
            tree,
            structural_changes: structural_stream,
            watch_guard: Some(watch_guard),
            first_delivery: None,
        }
    }

    /// Synchronous snapshot with resolved LiveBlock content.
    ///
    /// Interprets to `ReactiveViewModel`, then recursively resolves `LiveBlock`
    /// placeholders by calling `snapshot()` for each embedded block.
    /// Returns a fully-resolved static `ViewModel` for serialization consumers
    /// (MCP, PBT, TUI).
    ///
    /// Cycle detection via a thread-local visited set prevents stack overflow
    /// when block references form a cycle (e.g. A→B→A) or when the resolution
    /// chain exceeds the safe depth.
    pub fn snapshot(&self, block_id: &EntityUri) -> ViewModel {
        thread_local! {
            static VISITED: std::cell::RefCell<std::collections::HashSet<EntityUri>> =
                std::cell::RefCell::new(std::collections::HashSet::new());
            // Ordered call-stack alongside VISITED so we can log the full
            // resolution chain on cycle detection.
            static STACK: std::cell::RefCell<Vec<EntityUri>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }

        // Try to enter: fail if already visiting this block_id (cycle
        // detected).
        let entered = VISITED.with(|v| {
            let mut set = v.borrow_mut();
            if set.contains(block_id) {
                false
            } else {
                set.insert(block_id.clone());
                true
            }
        });

        if !entered {
            let stack: Vec<String> =
                STACK.with(|s| s.borrow().iter().map(|u| u.to_string()).collect());
            tracing::warn!(
                block_id = %block_id,
                stack = ?stack,
                "snapshot: self-reference in LiveBlock resolution; returning placeholder"
            );
            // Hitting an ancestor on the resolution stack is the legitimate
            // result of an unanchored query (e.g. GQL `MATCH (root:block) ...`
            // returns every block, including this one). Render a static
            // placeholder so the cycle terminates without breaking the
            // no-error-widget invariant. Outer `LiveBlock` wrapper is preserved
            // so structural consumers (focus, ancestor tracking, layout) still
            // see a live-block slot; the inner `Badge` is a leaf, so
            // `snapshot_resolved` does not recurse.
            return ViewModel::live_block(
                block_id.clone(),
                ViewModel {
                    kind: crate::view_model::ViewKind::Badge {
                        label: format!("↺ self-reference: {block_id}"),
                    },
                    ..Default::default()
                },
            );
        }

        STACK.with(|s| s.borrow_mut().push(block_id.clone()));

        // Ensure we always remove from visited on exit (even on panic).
        struct Guard(EntityUri);
        impl Drop for Guard {
            fn drop(&mut self) {
                VISITED.with(|v| {
                    v.borrow_mut().remove(&self.0);
                });
                STACK.with(|s| {
                    let mut stack = s.borrow_mut();
                    if stack.last() == Some(&self.0) {
                        stack.pop();
                    }
                });
            }
        }
        let _guard = Guard(block_id.clone());

        let rvm = self.snapshot_reactive(block_id);
        rvm.snapshot_resolved(&|bid| self.snapshot(bid))
    }

    /// Synchronous reactive snapshot (placeholder LiveBlocks, not resolved).
    pub fn snapshot_reactive(&self, block_id: &EntityUri) -> crate::ReactiveViewModel {
        let results = self.ensure_watching(block_id);
        let (expr, rows) = results.snapshot();
        (self.interpret_fn)(&expr, &rows)
    }

    /// Get the ReactiveRenderedRows for a block, ensuring a watcher is running.
    ///
    /// **Non-counting read path**: starts the watcher if absent but does NOT
    /// pin it. The refcount tracks live [`WatchGuard`]s only, so one-shot
    /// readers (`snapshot_reactive`, `get_block_data`, `await_ready`, MCP /
    /// PBT / TUI snapshots) can call this arbitrarily often without leaking
    /// the watcher. A watcher started by a read alone stays warm at
    /// refcount 0 until a guard cycle reclaims it. Long-lived subscribers
    /// must pin the watcher via [`Self::acquire_watch`] (or hold the
    /// [`LiveBlock`] from [`Self::watch_live`], which carries the guard).
    pub fn ensure_watching(&self, block_id: &EntityUri) -> Arc<ReactiveRenderedRows> {
        let results = self.registry.get_or_create(block_id);
        let mut watchers = self.watchers.lock().unwrap();
        if !watchers.contains_key(block_id) {
            let state = self.spawn_block_watcher(block_id, results.clone(), 0);
            watchers.insert(block_id.clone(), state);
        }
        results
    }

    /// Shared handle to the ephemeral-newborn registry — the editors this
    /// engine mounts wire it into their keystroke sink.
    pub fn ephemeral_newborns_handle(&self) -> Arc<crate::creation_slot::EphemeralNewborns> {
        self.ui_state.ephemeral_newborns()
    }

    /// Focus reaching a creation affordance means: **be born**. Mints the id
    /// frontend-side (ADR 0029: the minter is whoever authors the create),
    /// seats the caret in the newborn, and fires ONE atomic `block.create`
    /// with empty content — a valid contract value, so ADR 0030 D1's birth
    /// contract is satisfied in a single firing.
    ///
    /// The caret is seated BEFORE the create resolves, and the affordance
    /// itself mounts no editor, so no keystroke in that window can be
    /// misrouted into another block.
    ///
    /// No caret offset is armed: the newborn's editor mounts AFTER the edit
    /// that births it has landed, so its only correct caret is end-of-text —
    /// the mount's default. An armed 0 put every later keystroke in front of
    /// the first one.
    ///
    /// A parent the write tier refuses yields `Refused`, disclosed, decided
    /// before the id is minted and before the caret or the newborn registry is
    /// touched — on both legs, so neither can create inside a read-only
    /// document.
    ///
    /// Fails loud on a non-affordance id — reaching here with anything else is
    /// a frontend routing bug, not user input.
    fn birth_creation_affordance(
        &self,
        affordance_id: &str,
    ) -> Result<crate::creation_slot::BirthOutcome> {
        use crate::creation_slot::BirthOutcome;
        let crate::row_origin::RowOrigin::CreationPlaceholder {
            entity_type,
            parent,
        } = crate::row_origin::RowOrigin::from_id(affordance_id)
        else {
            anyhow::bail!(
                "birth_creation_affordance called with {affordance_id:?}, which is not a \
                 creation affordance"
            );
        };
        let refusal = self
            .write_tier
            .refusal_for(parent.as_str())
            .map_err(|e| anyhow::anyhow!("write-tier lookup for birth parent {parent}: {e}"))?;
        if let Some(refusal) = refusal {
            self.write_tier.disclose(&refusal);
            return Ok(BirthOutcome::Refused(refusal));
        }
        self.ui_state.person_moved();
        // Idempotent: a second focus on the same affordance re-enters the block
        // the first one brought into existence. Without this, every re-click,
        // focus restore and re-render that touches the affordance would mint
        // another empty block.
        if let Some(already) = self
            .ui_state
            .ephemeral_newborns
            .already_born_at(affordance_id)
        {
            self.reap_untouched_newborns(Some(&already));
            self.ui_state.set_focus(Some(already.clone()));
            return Ok(BirthOutcome::Born(already));
        }

        let id = EntityUri::parse(&format!("{entity_type}:{}", uuid::Uuid::new_v4()))
            .context("minting a creation-slot newborn id")?;

        // Any newborn we are leaving behind goes now — this focus move is the
        // blur the reaper waits for.
        self.reap_untouched_newborns(Some(&id));
        // ALLOW(direct_focus_mutation): seating the caret in the block this
        // very call is bringing into existence.
        self.ui_state.set_focus(Some(id.clone()));

        // The node is created HERE, synchronously, before this returns — so
        // the keystroke that follows writes into a block that exists. Creating
        // a Loro node is synchronous work (a resolve and a tree write under a
        // `parking_lot` lock), so this neither blocks on I/O nor yields.
        //
        // It is not dispatched as `block.create`: this IS a text edit, whose
        // first character happens to also create the node (ADR 0032 §3). The
        // SQL row follows through the outbound projector, exactly as it does
        // for `split_block`, which creates its new block the same way.
        //
        // The previous shape spawned the create and let the keystroke race it.
        // Both effects belong to one gesture, and a gesture is not two tasks.
        if let Some(registry) = self.block_cell_registry.lock().unwrap().clone() {
            let created = registry
                .create_entity_sync(
                    &parent,
                    None,
                    &id,
                    holon_api::BlockContent::Text { raw: String::new() },
                    &HashMap::new(),
                    &holon_api::BlockEdges::default(),
                )
                .with_context(|| format!("creating the slot's newborn {id}"))?;
            if created {
                // Only a block that EXISTS can be reaped, and only now does
                // one.
                self.ui_state
                    .ephemeral_newborns
                    .record(affordance_id, id.clone());
                return Ok(BirthOutcome::Born(id));
            }
        }

        // Reached when no cell registry is installed or it declines the create;
        // GPUI production runs this leg too (D113.a).
        tracing::warn!(
            newborn = %id,
            "creation-slot birth falls back to a dispatched create: no cell route took the \
             create. It is admitted before the gesture's keystroke, so the keystroke waits for it."
        );
        let mut params: HashMap<String, holon_api::Value> = HashMap::new();
        params.insert("id".into(), holon_api::Value::String(id.to_string()));
        params.insert(
            "parent_id".into(),
            holon_api::Value::String(parent.as_str().to_string()),
        );
        params.insert("content".into(), holon_api::Value::String(String::new()));
        self.ui_state
            .ephemeral_newborns
            .record(affordance_id, id.clone());

        self.spawn_journaled_rule_op(
            holon_api::EntityName::new(&entity_type),
            "create",
            params,
            crate::creation_slot::BIRTH_TRANSITION_ID,
        );
        Ok(BirthOutcome::Born(id))
    }

    /// Fire-and-forget a rule-originated op: journaled before the spawn,
    /// settled when it lands, surfaced when it fails.
    fn spawn_journaled_rule_op(
        &self,
        entity: holon_api::EntityName,
        op_name: &'static str,
        params: HashMap<String, holon_api::Value>,
        transition_id: &str,
    ) {
        let session = self.session.clone();
        let sink = self.ui_state.op_failure_sink_handle();
        let journal = self.ui_state.dispatch_journal.clone();
        let journal_seq = journal.record(&crate::operations::OperationIntent::new(
            entity.clone(),
            op_name.to_string(),
            params.clone(),
        ));
        let origin = holon_api::OpOrigin::Rule {
            transition_id: transition_id.to_string(),
        };
        let owed = self.owe_settle(format!("dispatch {}.{op_name}", entity.as_str()));
        let order = self.ui_state.caret_order.clone();
        let born = (op_name == "create").then(|| {
            holon_api::row_id_of(&params)
                .entity()
                .expect("a create names its block")
        });
        order.lock().unwrap().unborn.extend(born.clone());
        let run = session.execute_operation_with_origin(&entity, op_name, params, origin);
        self.runtime_handle.spawn(async move {
            let _owed = owed;
            let outcome = run.await;
            if let Some(born) = born {
                order.lock().unwrap().unborn.remove(&born);
            }
            match outcome {
                Ok(_) => journal.settle(journal_seq, Ok(())),
                Err(e) => {
                    journal.settle(journal_seq, Err(format!("{e:#}")));
                    surface_op_failure(
                        session.error_tracker(),
                        &sink,
                        entity.as_str(),
                        op_name,
                        &e,
                    );
                }
            }
        });
    }

    /// A window settle owes `task` until the returned check drops: a spawned
    /// task changes UI state after its op left the engine's in-flight count.
    fn owe_settle(&self, task: String) -> crate::render_epoch::UiCheck {
        self.ui_watermark.register_check(task, || true)
    }

    /// Seat the caret in `destination`'s first editable row.
    ///
    /// Spawned, because that row is a query away: the destination itself
    /// renders through the editor-less `page_title` variant, so seating the
    /// caret on it would leave the keyboard dead — the whole point of D97.a.
    /// An empty destination renders only its creation affordance, which takes
    /// the caret without being born (`caret_block_for_edit` births on the
    /// first keystroke).
    ///
    /// Two last-writer guards: a newer navigation wins (main-nav generation),
    /// and so does the user taking the caret themselves while the query ran
    /// ([`CaretPlacement::UserPlacement`]).
    fn spawn_caret_seat(&self, destination: EntityUri) {
        let session = self.session.clone();
        let nav = self.ui_state.nav_focus_handles();
        let (focused_block, caret_seed) = self.ui_state.focus_handles();
        let sink = self.ui_state.op_failure_sink_handle();
        let generation_at_dispatch = nav.main_nav.get();
        let user_caret_at_dispatch = self.ui_state.user_caret_generation();
        let user_caret = self.ui_state.user_caret_generation_handle();
        let write_tier = self.write_tier.clone();
        let owed = self.owe_settle(format!("caret seat in {destination}"));
        self.runtime_handle.spawn(async move {
            let _owed = owed;
            let Some(qe) = session.query_engine() else {
                tracing::debug!("no query backend in this session; navigation seats no caret");
                return;
            };
            let first_child = match qe.first_caret_target(&destination).await {
                Ok(child) => child,
                Err(e) => {
                    surface_op_failure(session.error_tracker(), &sink, "navigation", "focus", &e);
                    return;
                }
            };
            if nav.main_nav.get() != generation_at_dispatch {
                tracing::info!(
                    %destination,
                    "caret seating superseded by a newer navigation"
                );
                return;
            }
            // A click bumps no NAV generation, so the guard above cannot see
            // it. Seat only while the user has not taken the caret themselves:
            // their placement is the more specific intent than "put the caret
            // somewhere in the new root".
            if user_caret.get() != user_caret_at_dispatch {
                tracing::info!(
                    %destination,
                    "caret seating superseded: the caret moved while the first child was resolving"
                );
                return;
            }
            let Some(target) = navigation_caret_target(first_child, &destination, &*write_tier)
            else {
                tracing::info!(
                    %destination,
                    "empty destination offers no creation slot; navigation seats no caret"
                );
                return;
            };
            // ALLOW(direct_focus_mutation): this IS the navigation caret seat;
            // it runs in a spawned task that cannot borrow `&UiState`.
            caret_seed.set(Some((target.clone(), 0)));
            focused_block.set(Some(target));
        });
    }

    /// Delete every ephemeral newborn focus has genuinely left. `keep` is the
    /// block focus moved TO — the caret is sitting in it, so it is never
    /// reaped even while empty.
    ///
    /// Two independent proofs must agree before a delete goes out: membership
    /// in [`crate::creation_slot::EphemeralNewborns`] (retired synchronously by
    /// the keystroke sink, so any processed keystroke has already saved the
    /// block) and the content last delivered from the store (so a write that
    /// never passed through this frontend's editor — MCP, a peer, a rule —
    /// also saves it).
    pub(crate) fn reap_untouched_newborns(&self, keep: Option<&EntityUri>) {
        for id in self.ui_state.ephemeral_newborns.take_all_except(keep) {
            if let Some(content) = self.observed_content(&id) {
                if !crate::creation_slot::reap_is_licensed_by_store(&content) {
                    continue;
                }
            }
            let mut params: HashMap<String, holon_api::Value> = HashMap::new();
            params.insert("id".into(), holon_api::Value::String(id.to_string()));
            self.spawn_journaled_rule_op(
                holon_api::EntityName::new("block"),
                "delete",
                params,
                crate::creation_slot::REAP_TRANSITION_ID,
            );
        }
    }

    /// The `content` most recently delivered for `id` by any live watcher, or
    /// `None` when no watcher has seen the row yet (a newborn blurred before
    /// its create landed). `None` leaves the ephemeral-set proof to stand
    /// alone — the block was created empty by this engine milliseconds ago and
    /// no keystroke reached the sink.
    fn observed_content(&self, id: &EntityUri) -> Option<String> {
        let watched: Vec<EntityUri> = self.watchers.lock().unwrap().keys().cloned().collect();
        for root in watched {
            if let Some(row) = self.registry.get_or_create(&root).row_mutable(id) {
                return Some(
                    row.get_cloned()
                        .get("content")
                        .and_then(|v| v.as_string())
                        .unwrap_or_default()
                        .to_string(),
                );
            }
        }
        None
    }

    /// Counting acquisition: ensure the watcher is running AND pin it with an
    /// RAII [`WatchGuard`]. Dropping the last guard aborts the watcher task
    /// and releases the block's reactive state. `services` must resolve
    /// [`BuilderServices::unwatch`] to this engine — it is what the guard's
    /// `Drop` calls.
    pub fn acquire_watch(
        &self,
        block_id: &EntityUri,
        services: Arc<dyn BuilderServices>,
    ) -> (Arc<ReactiveRenderedRows>, WatchGuard) {
        let results = self.registry.get_or_create(block_id);
        let mut watchers = self.watchers.lock().unwrap();
        match watchers.get_mut(block_id) {
            Some(state) => state.refcount += 1,
            None => {
                let state = self.spawn_block_watcher(block_id, results.clone(), 1);
                watchers.insert(block_id.clone(), state);
            }
        }
        drop(watchers);
        (results, WatchGuard::new(block_id.clone(), services))
    }

    /// Test/diagnostic introspection: the number of live [`WatchGuard`]s
    /// pinning `block_id`'s watcher (`Some(0)` = read-warmed, unpinned;
    /// `None` = no watcher running).
    pub fn watcher_refcount(&self, block_id: &EntityUri) -> Option<usize> {
        self.watchers
            .lock()
            .unwrap()
            .get(block_id)
            .map(|s| s.refcount)
    }

    /// Test/diagnostic introspection: how many watcher tasks are running.
    pub fn active_watcher_count(&self) -> usize {
        self.watchers.lock().unwrap().len()
    }

    /// Test/diagnostic introspection: `ReactiveRenderedRows` entries held by
    /// the registry. Diverges from [`Self::active_watcher_count`] when reactive
    /// state outlives its watcher.
    pub fn watcher_registry_len(&self) -> usize {
        self.registry.entries.lock().unwrap().len()
    }

    /// Test/diagnostic introspection: the row ids the registry CURRENTLY holds
    /// for `block_id`'s collection, or `None` when the registry has no entry
    /// for it. This is what the collection was last delivered — the truth a
    /// rendered row must correspond to.
    ///
    /// Read-only and NON-CREATING by contract: unlike every other registry
    /// path it does not go through `get_or_create`, so observing a block
    /// neither mints a `ReactiveRenderedRows` nor starts a watcher. `None`
    /// therefore means "nothing is watching this" and must not be read as
    /// "delivered no rows" — the two are different facts and the caller has to
    /// distinguish them.
    pub fn registry_row_ids(&self, block_id: &EntityUri) -> Option<BTreeSet<EntityUri>> {
        let entry = self.registry.entries.lock().unwrap().get(block_id).cloned();
        entry.map(|rows| rows.row_ids())
    }

    /// The engine seq this engine's block and query watchers have applied.
    pub fn ui_watermark(&self) -> &Arc<crate::render_epoch::UiWatermark> {
        &self.ui_watermark
    }

    /// Spawn the CDC watcher task for `block_id`, feeding `reactive`.
    /// Callers hold the `watchers` lock and insert the returned state.
    fn spawn_block_watcher(
        &self,
        block_id: &EntityUri,
        reactive: Arc<ReactiveRenderedRows>,
        refcount: usize,
    ) -> WatcherState {
        let session = self.session.clone();
        let bid = block_id.clone();

        let (proxy_cmd_tx, mut proxy_cmd_rx) =
            tokio::sync::mpsc::channel::<holon_api::WatcherCommand>(16);

        let subscription = self.ui_watermark.register(bid.as_str());
        let task = self.runtime_handle.spawn(async move {
            let watched = holon_api::live_data::reporting_to(
                subscription.cursor().clone(),
                session.watch_ui(&bid),
            )
            .await;
            match watched {
                Ok(watch) => {
                    // `_aborts` keeps the watcher's actor pipeline alive for as
                    // long as this task holds the receiver — dropping the guard
                    // cancels the merge_triggers actors, so it must outlive the
                    // recv loop.
                    let (mut event_rx, cmd_tx, _aborts) = watch.into_parts();

                    // Forward variant commands from engine → WatchHandle
                    tokio::spawn(async move {
                        while let Some(cmd) = proxy_cmd_rx.recv().await {
                            if cmd_tx.send(cmd).await.is_err() {
                                break;
                            }
                        }
                    });

                    while let Some(event) = event_rx.recv().await {
                        // Diagnostic: log every UiEvent for default-main-panel
                        // so we can see whether Data events arrive after focus
                        // changes.
                        if bid.as_str() == "block:default-main-panel" {
                            match &event {
                                UiEvent::Structure {
                                    render_expr,
                                    generation,
                                    ..
                                } => {
                                    let name = match render_expr {
                                        RenderExpr::FunctionCall { name, .. } => name.as_str(),
                                        _ => "non-fn",
                                    };
                                    tracing::trace!(
                                        "[mp_event] Structure gen={generation} expr={name}"
                                    );
                                }
                                UiEvent::Data {
                                    batch, generation, ..
                                } => {
                                    let cur_gen = reactive.rows.generation();
                                    let n = batch.inner.items.len();
                                    let dropped = *generation != cur_gen;
                                    tracing::trace!(
                                        "[mp_event] Data gen={generation} (current={cur_gen}) \
                                         items={n}{}",
                                        if dropped { " DROPPED-stale-gen" } else { "" }
                                    );
                                    // Per-change detail. Lets the next
                                    // debugging session confirm whether the
                                    // matview CDC layer surfaces an
                                    // `Updated` for the modified block after
                                    // split_block / set_field — see
                                    // HANDOFF_TUI_RENDER.md "third pass".
                                    for (i, change) in batch.inner.items.iter().enumerate() {
                                        let snippet =
                                            |row: &holon_api::widget_spec::DataRow| -> String {
                                                row.get("content")
                                                    .and_then(|v| v.as_string())
                                                    .map(|s| {
                                                        let s = s.replace('\n', "\\n");
                                                        if s.len() > 40 {
                                                            format!("{}…", &s[..40])
                                                        } else {
                                                            s
                                                        }
                                                    })
                                                    .unwrap_or_else(|| "<no content>".into())
                                            };
                                        match change {
                                            holon_api::Change::Created { data, .. } => {
                                                let id = data
                                                    // ALLOW(raw_row_id_column): label — a CDC
                                                    // row's id in a trace line
                                                    .get("id")
                                                    .and_then(|v| v.as_string())
                                                    .unwrap_or("<no id>");
                                                tracing::trace!(
                                                    "[mp_event]   change[{i}]: Created id={id} \
                                                     content={:?}",
                                                    snippet(data)
                                                );
                                            }
                                            holon_api::Change::Updated { id, data, .. } => {
                                                tracing::trace!(
                                                    "[mp_event]   change[{i}]: Updated id={id} \
                                                     content={:?}",
                                                    snippet(data)
                                                );
                                            }
                                            holon_api::Change::Deleted { id, .. } => {
                                                tracing::trace!(
                                                    "[mp_event]   change[{i}]: Deleted id={id}"
                                                );
                                            }
                                            holon_api::Change::FieldsChanged {
                                                entity_id,
                                                fields,
                                                ..
                                            } => {
                                                let names: Vec<&str> = fields
                                                    .iter()
                                                    .map(|(n, _, _)| n.as_str())
                                                    .collect();
                                                tracing::trace!(
                                                    "[mp_event]   change[{i}]: FieldsChanged \
                                                     id={entity_id} fields={:?}",
                                                    names
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // Diagnostic for HANDOFF_DATA_CDC_SCOPE_LEAK.md: log
                        // each row applied to a tracked block's row set so we
                        // can see *which* data ids are flowing into which
                        // watcher. Gated by HOLON_TRACE_BLOCK_DATA=<substring>.
                        if let Ok(needle) = std::env::var("HOLON_TRACE_BLOCK_DATA") {
                            if !needle.is_empty() && bid.as_str().contains(&needle) {
                                if let UiEvent::Data {
                                    batch,
                                    generation: ev_gen,
                                    ..
                                } = &event
                                {
                                    let cur_gen = reactive.rows.generation();
                                    let ids: Vec<String> = batch
                                        .inner
                                        .items
                                        .iter()
                                        .filter_map(|c| match c {
                                            holon_api::Change::Created { data, .. } => data
                                                // ALLOW(raw_row_id_column): label — CDC row ids
                                                // collected for a trace line
                                                .get("id")
                                                .and_then(|v| v.as_string())
                                                .map(|s| s.to_string()),
                                            holon_api::Change::Updated { id, .. } => {
                                                Some(id.clone())
                                            }
                                            holon_api::Change::Deleted { id, .. } => {
                                                Some(format!("DEL:{id}"))
                                            }
                                            holon_api::Change::FieldsChanged {
                                                entity_id, ..
                                            } => Some(format!("FC:{entity_id}")),
                                        })
                                        .collect();
                                    tracing::warn!(
                                        block = %bid,
                                        relation = %batch.metadata.relation_name,
                                        ev_gen = ev_gen,
                                        cur_gen = cur_gen,
                                        n = batch.inner.items.len(),
                                        ids = ?ids,
                                        "[diag-cdc-leak] data batch"
                                    );
                                }
                            }
                        }
                        let seq = event.seq();
                        if reactive.apply_event(event) {
                            reactive.delivered(seq);
                            subscription.applied(seq);
                        }
                        if bid.as_str() == "block:default-main-panel"
                            && tracing::enabled!(tracing::Level::TRACE)
                        {
                            let rows_n = reactive.rows.len();
                            tracing::trace!("[mp_event] post-apply rows.len={rows_n}");
                        }
                        static TRACE_BLOCK_DATA: std::sync::LazyLock<Option<String>> =
                            std::sync::LazyLock::new(|| {
                                std::env::var("HOLON_TRACE_BLOCK_DATA")
                                    .ok()
                                    .filter(|s| !s.is_empty())
                            });
                        if let Some(needle) = TRACE_BLOCK_DATA.as_ref() {
                            if bid.as_str().contains(needle.as_str()) {
                                let rows_n = reactive.rows.snapshot_rows().len();
                                let ids: Vec<String> = reactive
                                    .rows
                                    .snapshot_rows()
                                    .iter()
                                    .filter_map(|r| {
                                        // ALLOW(raw_row_id_column): label —
                                        // snapshot row ids for a trace line
                                        r.get("id")
                                            .and_then(|v| v.as_string())
                                            .map(|s| s.to_string())
                                    })
                                    .collect();
                                tracing::warn!(
                                    block = %bid,
                                    rows_n = rows_n,
                                    ids = ?ids,
                                    "[diag-cdc-leak] post-apply row set"
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("watch_ui({bid}) failed: {e}");
                }
            }
        });

        WatcherState {
            task,
            command_tx: proxy_cmd_tx,
            joins: None,
            refcount,
        }
    }

    /// Declare the named row sources for this engine. Called once by the
    /// frontend's DI, after the holders behind them exist.
    ///
    /// A second call is a wiring bug — two registries answering one engine
    /// makes which sources a collection can see depend on call order — so it is
    /// an `Err` rather than a replacement.
    pub fn set_row_sources(
        &self,
        registry: Arc<holon_api::row_source::RowSourceRegistry>,
    ) -> Result<(), &'static str> {
        self.row_sources
            .set(registry)
            .map_err(|_| "row sources were already declared for this engine")
    }

    /// Build the live tree for a named source. See
    /// [`BuilderServices::named_source_live`].
    ///
    /// No structural-change stream: a named source's render expression is
    /// fixed at build time, and its ROWS change through the collection's own
    /// per-row streaming off `data_source`. A structural stream here would
    /// re-interpret the whole tree per row change — the cost the streaming
    /// collection exists to avoid.
    pub fn named_source_live(
        &self,
        named: &holon_api::row_source::NamedSource,
        render_expr: RenderExpr,
        services: Arc<dyn BuilderServices>,
    ) -> LiveBlock {
        let provider = named.provider();
        let ctx = RenderContext {
            data_rows: provider.rows_snapshot().into(),
            data_source: Some(provider),
            ..Default::default()
        }
        .with_optional_space(services.viewport_snapshot());
        let tree = services.interpret(&render_expr, &ctx);
        crate::reactive_view::start_reactive_views(&tree, &services, &self.runtime_handle);
        LiveBlock {
            tree,
            structural_changes: Box::pin(futures::stream::pending()),
            watch_guard: None,
            first_delivery: None,
        }
    }

    /// Watch a live query with per-row collection reactivity.
    ///
    /// Mirrors [`Self::watch_live`]: the tree is interpreted once with a live
    /// `data_source`, so collections inside it stream per-row diffs through
    /// their own `ReactiveView` pipelines. `structural_changes` fires only on
    /// render-expression or ui-generation changes. Returns the watcher key so
    /// the consumer can `unwatch` it on drop.
    pub fn watch_query_live(
        &self,
        query: String,
        lang: QueryLanguage,
        render_expr: RenderExpr,
        query_context: Option<WatchContext>,
        services: Arc<dyn BuilderServices>,
    ) -> (EntityUri, LiveBlock) {
        let context_entity = query_context
            .as_ref()
            .and_then(|c| c.entity().map(|u| u.to_string()));
        let (key, results, joined) =
            self.ensure_query_watching(query, lang, render_expr, query_context);
        // `ensure_query_watching` counted +1 for this call; the guard owns
        // that count and releases it on drop.
        let watch_guard = WatchGuard::new(key.clone(), services.clone());

        let (expr, rows) = results.snapshot();
        let ctx = RenderContext {
            data_rows: rows.into(),
            data_source: Some(results.clone()),
            context_entity: context_entity.clone(),
            ..Default::default()
        };
        let reads = ViewReads::new(self.ui_state.view_changes().clone(), ReadSink::default());
        let tree = reads.making(|| {
            services.interpret(
                &expr,
                &ctx.with_optional_space(services.viewport_snapshot()),
            )
        });
        crate::reactive_view::start_reactive_views(&tree, &services, &self.runtime_handle);

        let results_for_signal = results.clone();
        let services_for_signal = services.clone();
        let wakes = reads.wakes();
        let structural = results.structural_signal_with_ui_gen(
            Arc::new(move |expr: &RenderExpr, rows: &[Arc<DataRow>]| {
                let ctx = RenderContext {
                    data_rows: rows.to_vec().into(),
                    data_source: Some(results_for_signal.clone()),
                    context_entity: context_entity.clone(),
                    ..Default::default()
                };
                reads.making(|| {
                    let ctx = ctx.with_optional_space(services_for_signal.viewport_snapshot());
                    services_for_signal.interpret(expr, &ctx)
                })
            }),
            wakes,
        );
        let structural_stream = Box::pin(structural.to_stream());

        (
            key,
            LiveBlock {
                tree,
                structural_changes: structural_stream,
                watch_guard: Some(watch_guard),
                first_delivery: results.first_delivery(joined),
            },
        )
    }

    /// Ensure a query watcher is running and return its watcher key plus
    /// ReactiveRenderedRows, and for a view that joined a running watcher the
    /// end of the lookup of its place. Every call counts +1 on the watcher
    /// refcount; [`Self::watch_query_live`] (the only caller) wraps that count
    /// in a [`WatchGuard`] whose drop releases it.
    fn ensure_query_watching(
        &self,
        query: String,
        lang: QueryLanguage,
        render_expr: RenderExpr,
        query_context: Option<WatchContext>,
    ) -> (
        EntityUri,
        Arc<ReactiveRenderedRows>,
        Option<tokio::sync::oneshot::Receiver<()>>,
    ) {
        // ALLOW(entity_uri_from_raw): synthetic 'query:<hash>' registry cache
        // key (no upstream EntityUri)
        let key = EntityUri::from_raw(&format!(
            "query:{}",
            hash_query(&query, lang, &query_context)
        ));
        let results = self.registry.get_or_create(&key);
        let renderer = holon_api::render_requirements::requirements_for_template(
            &render_expr,
            &std::collections::BTreeMap::new(),
        );
        results.set_render_expr(render_expr);
        results.set_generation(1);

        let mut watchers = self.watchers.lock().unwrap();
        if let Some(state) = watchers.get_mut(&key) {
            state.refcount += 1;
            let joined = state.joins.as_ref().map(|joins| {
                let (placed_tx, placed) = tokio::sync::oneshot::channel();
                let owed = self
                    .ui_watermark
                    .register_check(format!("{key}: place of a new view"), || true);
                // A refused query has no task that listens; its error shows.
                let _ = joins.send(JoinedView {
                    loads: Some(placed_tx),
                    _owed: owed,
                });
                placed
            });
            return (key, results, joined);
        }
        // Derived only when this key gets its watcher, never on a refcount
        // bump: it costs a full query compile, and `key` hashes (query, lang,
        // context) so the spec is invariant for the lifetime of the entry. Must
        // precede the return — the caller builds the collection synchronously
        // after, and the flat driver latches `sort_key.is_some()` at
        // construction.
        results.set_ordering_spec(self.query_ordering_spec(&query, lang));
        results.set_query_text(query.clone());
        // A query whose shape the IVM engine cannot maintain is served by eager
        // re-execution (decided in the backend, either up-front by shape or as
        // a backstop when a matview CREATE refuses). The backend stamps the
        // disclosure onto the batch metadata; the consumer loop below lifts it
        // onto `results.set_degraded` so the render shows a degraded banner.
        // One source of truth (the backend), so disclosure never disagrees with
        // what is actually served.
        // The query prefix classifies a watcher offline (sidebar-shaped vs
        // main-panel-shaped SQL) when reading a memory profile.
        tracing::debug!(
            watcher_key = %key,
            query_prefix = query.chars().take(120).collect::<String>(),
            "spawning query watcher"
        );
        {
            let (joins_tx, mut joins) = tokio::sync::mpsc::unbounded_channel::<JoinedView>();
            let looks_within = matches!(query_context, Some(WatchContext::Within(_)));
            let session = self.session.clone();
            let reactive = results.clone();
            let watermark = self.ui_watermark.clone();
            let watcher_key = key.to_string();
            let mut subscription = watermark.register(watcher_key.as_str());
            let task = self.runtime_handle.spawn(async move {
                // A watch target can be missing merely because it has not been
                // BUILT yet — an MCP integration creating its tables takes
                // minutes — so a failure is disclosed and then retried forever,
                // unless the engine refused the query itself, which no retry
                // changes. `unwatch` aborts this task at either await.
                let mut backoff = Duration::from_millis(250);
                let mut waiting: Vec<JoinedView> = Vec::new();
                // The place that a lookup for a joined view found.
                let mut moved_to: Option<crate::QueryContext> = None;
                loop {
                    let watched = async {
                        let context = match (moved_to.take(), &query_context) {
                            (Some(context), _) => Some(context),
                            (None, Some(context)) => {
                                waiting.extend(std::iter::from_fn(|| joins.try_recv().ok())); // ALLOW(ok): empty ends the drain
                                Some(context.resolve(&session).await?)
                            }
                            (None, None) => None,
                        };
                        let stream = session
                            .watch_query(
                                &query,
                                lang,
                                HashMap::new(),
                                context.clone(),
                                renderer.clone(),
                            )
                            .await?;
                        anyhow::Ok((context, stream))
                    };
                    match holon_api::live_data::reporting_to(subscription.cursor().clone(), watched)
                        .await
                    {
                        Ok((context, stream)) => {
                            if reactive.error().is_some() {
                                reactive.clear_error();
                            }
                            let mut rx = stream.into_inner();
                            let mut snapshot = true;
                            let mut lookup: Option<futures::future::BoxFuture<'_, _>> = None;
                            loop {
                                if !snapshot && lookup.is_none() {
                                    waiting.clear();
                                }
                                // Rows show, also while the lookup for a new
                                // view runs or fails.
                                if !reactive.rows.is_empty() {
                                    waiting.iter_mut().for_each(|view| view.loads = None);
                                    if reactive.error().is_some() {
                                        reactive.clear_error();
                                    }
                                }
                                tokio::select! {
                                    batch = rx.recv() => {
                                        let Some(batch) = batch else { return };
                                        let seq = batch.metadata.seq;
                                        // Lift a backend degraded-mode
                                        // disclosure (eager re-execution) onto
                                        // the reactive state so the render
                                        // surfaces it. Idempotent: the backend
                                        // stamps it on every eager batch.
                                        if let Some(note) = &batch.metadata.degraded {
                                            if reactive.degraded().as_deref()
                                                != Some(note.as_str())
                                            {
                                                reactive.set_degraded(note.clone());
                                            }
                                        }
                                        reactive.apply_batch(batch.inner.items, 1, snapshot);
                                        snapshot = false;
                                        reactive.delivered(seq);
                                        subscription.applied(seq);
                                    }
                                    Some(view) = joins.recv() => {
                                        waiting.push(view);
                                        // Replaces a running lookup, which can
                                        // hold a place from before this view.
                                        lookup = Some(Box::pin(look_up(
                                            &query_context,
                                            &session,
                                            Duration::ZERO,
                                        )));
                                    }
                                    found = async { lookup.as_mut().expect("guarded").await },
                                        if lookup.is_some() =>
                                    {
                                        lookup = None;
                                        match found {
                                            Ok(place) if Some(&place) == context.as_ref() => {
                                                if reactive.error().is_some() {
                                                    reactive.clear_error();
                                                }
                                            }
                                            Ok(place) => {
                                                moved_to = Some(place);
                                                break;
                                            }
                                            Err(e) => {
                                                tracing::warn!(
                                                    "the place of a new view is unknown, looking \
                                                     again in {backoff:?}: {e:#}"
                                                );
                                                if reactive.rows.is_empty() {
                                                    reactive
                                                        .set_error(format!("query failed: {e:#}"));
                                                }
                                                waiting.clear();
                                                lookup = Some(Box::pin(look_up(
                                                    &query_context,
                                                    &session,
                                                    backoff,
                                                )));
                                                backoff = (backoff * 2).min(Duration::from_secs(5));
                                            }
                                        }
                                    }
                                }
                            }
                            // The new subscription owes from its own start;
                            // what the old one still held is void.
                            subscription = watermark.register(watcher_key.as_str());
                        }
                        Err(e) if e.downcast_ref::<holon_api::QueryRefused>().is_some() => {
                            tracing::warn!("watch_query refused: {e:#}");
                            reactive.set_error(format!("query refused: {e:#}"));
                            // No batch will come: the error is what the drivers
                            // show.
                            reactive.delivered(0);
                            drop(subscription);
                            return;
                        }
                        Err(e) => {
                            tracing::warn!("watch_query failed, retrying in {backoff:?}: {e:#}");
                            reactive.set_error(format!("query failed: {e:#}"));
                            // Until the next try the error is the answer, and
                            // no delivery is owed.
                            waiting.clear();
                            drop(subscription);
                            pause_before_next_try(backoff).await;
                            subscription = watermark.register(watcher_key.as_str());
                            backoff = (backoff * 2).min(Duration::from_secs(5));
                        }
                    }
                }
            });

            let (dummy_tx, _) = tokio::sync::mpsc::channel(1);
            watchers.insert(
                key.clone(),
                WatcherState {
                    task,
                    command_tx: dummy_tx,
                    joins: looks_within.then_some(joins_tx),
                    refcount: 1,
                },
            );
        }

        (key, results, None)
    }

    /// The row order this query declares, for the collection rendering it to
    /// adopt. `None` in a no-Turso session (no compiler, hence no clause to
    /// read) and on a query that names no `ORDER BY`.
    ///
    /// A compile failure is disclosed here and reported again — as the actual
    /// error — by the watcher task, which fails on the same compile moments
    /// later. Sinking it into a `Result` this method's callers cannot return
    /// would only duplicate that report.
    fn query_ordering_spec(&self, query: &str, lang: QueryLanguage) -> Option<String> {
        let engine = self.session.query_engine()?;
        match engine.ordering_spec(query, lang) {
            Ok(spec) => spec,
            Err(e) => {
                tracing::error!(
                    query_prefix = query.chars().take(120).collect::<String>(),
                    "query does not compile, so its declared row order is unknown; the collection \
                     renders in its default order: {e}"
                );
                None
            }
        }
    }

    /// Send a variant switch command to a block's watcher.
    pub async fn set_variant(&self, block_id: &EntityUri, variant: String) -> anyhow::Result<()> {
        let command_tx = {
            let watchers = self.watchers.lock().unwrap();
            let state = watchers
                .get(block_id)
                .ok_or_else(|| anyhow::anyhow!("No active watcher for {block_id}"))?;
            state.command_tx.clone()
        };
        command_tx
            .send(holon_api::WatcherCommand::SetVariant(variant))
            .await
            .map_err(|_| anyhow::anyhow!("Watcher channel closed"))
    }

    /// Release one [`WatchGuard`]'s pin on a block's watcher. When the last
    /// guard drops, the watcher task is aborted and reactive state is
    /// released. Called by `WatchGuard::drop` — do not call manually; pair
    /// every count with a guard from [`Self::acquire_watch`] instead.
    pub fn unwatch(&self, block_id: &EntityUri) {
        let mut watchers = self.watchers.lock().unwrap();
        let should_remove = match watchers.get_mut(block_id) {
            Some(state) => {
                debug_assert!(
                    state.refcount > 0,
                    "unwatch({block_id}) without a matching acquire_watch — guard bookkeeping bug"
                );
                state.refcount = state.refcount.saturating_sub(1);
                state.refcount == 0
            }
            None => {
                // A guard outliving its (already reclaimed) watcher is a
                // bookkeeping bug — surface it, don't silently ignore.
                tracing::error!(
                    %block_id,
                    "unwatch for a block with no active watcher (guard/acquire mismatch)"
                );
                false
            }
        };
        if should_remove {
            if let Some(state) = watchers.remove(block_id) {
                tracing::debug!(%block_id, "unwatch: last consumer dropped, aborting watcher");
                state.task.abort();
            }
            drop(watchers); // release lock before registry.remove
            self.registry.remove(block_id);
        }
    }
}

// ── BuilderServices impl ────────────────────────────────────────────────

/// Default render expression for blocks whose watcher hasn't delivered data
/// yet.
pub fn loading_expr() -> RenderExpr {
    RenderExpr::FunctionCall {
        name: "loading".to_string(),
        args: vec![],
    }
}

/// Render expression for a block whose query watcher failed.
pub fn error_expr(message: &str) -> RenderExpr {
    use holon_api::render_types::Arg;
    RenderExpr::FunctionCall {
        name: "error".to_string(),
        args: vec![Arg {
            name: Some("message".to_string()),
            value: RenderExpr::Literal {
                value: holon_api::Value::String(message.to_string()),
            },
        }],
    }
}

/// Default collection render expression for builder stubs that have no real
/// block data (`HeadlessBuilderServices` in holon-app, `StubBuilderServices`).
pub fn table_expr() -> RenderExpr {
    use holon_api::render_types::Arg;
    RenderExpr::FunctionCall {
        name: "table".to_string(),
        args: vec![Arg {
            name: Some("item_template".to_string()),
            value: RenderExpr::FunctionCall {
                name: "render_entity".to_string(),
                args: vec![],
            },
        }],
    }
}

impl ReactiveEngine {
    /// Access the FrontendSession (for operation dispatch in frontend-specific
    /// builders).
    pub fn session(&self) -> &Arc<FrontendSession> {
        &self.session
    }

    /// Access the tokio runtime handle.
    pub fn runtime_handle(&self) -> &tokio::runtime::Handle {
        &self.runtime_handle
    }

    /// SPIKE (Phase 1b): which occurrence of the focused block holds focus
    /// (`None` = canonical). The headless editor mirror keys its cursor map by
    /// `(block_id, occurrence)` so two display occurrences of one block get
    /// independent carets while edits still resolve to the canonical block.
    pub fn focused_occurrence(&self) -> Option<u32> {
        self.ui_state.focused_occurrence()
    }

    /// SPIKE (Phase 1b): set the focused occurrence (`None` = canonical).
    /// Additive to `set_focus`; leaves `focused_block` untouched. `pub` so the
    /// integration-tests crate's end-to-end occurrence test can drive it.
    pub fn set_focus_occurrence(&self, occ: Option<u32>) {
        self.ui_state.set_focus_occurrence(occ);
    }
}

impl BuilderServices for ReactiveEngine {
    fn surface_op_failure(&self, entity_name: &str, op_name: &str, err: &anyhow::Error) {
        surface_op_failure(
            self.session.error_tracker(),
            &self.ui_state.op_failure_sink_handle(),
            entity_name,
            op_name,
            err,
        );
    }

    fn interpret(&self, expr: &RenderExpr, ctx: &RenderContext) -> ReactiveViewModel {
        self.interpreter.interpret(expr, ctx, self)
    }

    fn value_fn_lookup<'a>(
        &'a self,
        ctx: &'a RenderContext,
    ) -> Box<dyn holon_api::render_eval::ValueFnLookup + 'a> {
        self.interpreter.value_fn_lookup(self, ctx)
    }

    fn clone_arc(&self) -> Arc<dyn BuilderServices> {
        self.services_slot
            .get()
            .expect(
                "services_slot not yet populated — frontend bootstrap must call \
                 services_slot.set(engine.clone()) before any lazy-widget interpretation",
            )
            .clone()
    }

    #[tracing::instrument(level = "debug", skip_all, fields(%id))]
    fn get_block_data(&self, id: &EntityUri) -> (RenderExpr, Vec<Arc<DataRow>>) {
        let results = self.ensure_watching(id);
        results.snapshot()
    }

    fn link_classifier(&self) -> &holon_api::link_parser::LinkTargetClassifier {
        self.session.link_classifier()
    }

    /// Override the trait default to delegate to the inherent `snapshot`,
    /// which has thread-local cycle detection for `LiveBlock` resolution.
    /// Without this, `live_block(A) → live_block(B) → live_block(A)` (or
    /// any block that transitively embeds itself) blows the stack.
    fn snapshot_resolved(&self, block_id: &EntityUri) -> crate::view_model::ViewModel {
        self.snapshot(block_id)
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn resolve_profile(&self, row: &DataRow) -> Option<holon_api::RenderProfile> {
        self.resolve_profile_shared(row).map(|p| p.as_ref().clone())
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn resolve_profile_shared(&self, row: &DataRow) -> Option<Arc<holon_api::RenderProfile>> {
        self.session.resolve_row_profile(row)
    }

    fn profile_signal(&self) -> Mutable<Arc<holon_api::entity_profile::ProfileCache>> {
        self.session.profiles().profile_signal()
    }

    fn virtual_child_config(
        &self,
        entity_name: &str,
    ) -> Option<holon_api::entity_profile::VirtualChildConfig> {
        self.session.profiles().virtual_child_config(entity_name)
    }

    fn advice_children(&self, anchor: &EntityUri) -> Vec<Arc<DataRow>> {
        // Lazily bring the reactive weaver up on first read so a live session
        // keeps the sidecar fresh; the composed settle refreshes it explicitly.
        self.ensure_advice_weaver();
        self.advice_sidecar
            .lock()
            .unwrap()
            .get(anchor)
            .cloned()
            .unwrap_or_default()
    }

    fn entity_operations(
        &self,
        entity_name: &str,
    ) -> Vec<holon_api::render_types::OperationDescriptor> {
        self.session.profiles().operations_for(entity_name)
    }

    fn watches_live_queries(&self) -> bool {
        self.watches_live_queries
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn watch_query(
        &self,
        query: &str,
        lang: QueryLanguage,
        ctx: Option<crate::QueryContext>,
    ) -> Result<holon_api::EnrichedChangeStream> {
        let engine = self
            .session
            .query_engine()
            .ok_or_else(|| anyhow::anyhow!("no query engine in this (no-Turso) session"))?;
        holon_api::bridge_thread::block_on_runtime(
            "ReactiveEngine::watch_query",
            &self.runtime_handle,
            engine.watch_query(
                query,
                lang,
                HashMap::new(),
                ctx,
                holon_api::render_requirements::RenderRequirements::none(),
            ),
        )
    }

    fn query_engine(&self) -> Option<Arc<dyn holon_api::QueryEngine>> {
        self.session.query_engine()
    }

    fn widget_state(&self, id: &str) -> WidgetState {
        self.session.widget_state(id)
    }

    fn block_expanded_view(&self, target_id: &str) -> Option<bool> {
        self.ui_state.block_expanded_view(target_id)
    }

    fn set_block_expanded_view(&self, target_id: &str, expanded: bool) {
        self.ui_state.set_block_expanded_view(target_id, expanded);
    }

    fn widget_state_explicit(&self, id: &str) -> Option<WidgetState> {
        self.session.widget_state_explicit(id)
    }

    fn set_widget_open(&self, id: &str, open: bool) {
        self.session.set_widget_open(id, open);
        // The snapshot's `ViewKind::Drawer.open` is stamped at interpretation
        // time, so a store write that does not invalidate leaves every
        // snapshot-driven frontend rendering the pre-toggle state forever.
        self.ui_state.view_changed(ViewInput::widget_open(id));
    }

    fn set_widget_width(&self, id: &str, width: f32, persist: bool) {
        self.session.set_widget_width(id, width, persist);
    }

    fn set_preference(&self, key: &str, value: holon_api::Value) -> Result<()> {
        let pref_key = crate::preferences::PrefKey::new(key);
        let toml_value = crate::preferences::value_to_toml(&value);
        self.session.set_preference(&pref_key, toml_value)
    }

    fn dispatch_intent(&self, intent: crate::operations::OperationIntent) {
        let journal = self.ui_state.dispatch_journal.clone();
        let journal_seq = journal.record(&intent);
        // Focus reaching a creation affordance is not a navigation, it is a
        // birth: the affordance has no row of its own, so the backend
        // `navigation.focus` would have nothing to focus. The newborn takes
        // the focus instead.
        if let Some(affordance) = affordance_focus_target(&intent) {
            match self.birth_creation_affordance(&affordance) {
                Ok(crate::creation_slot::BirthOutcome::Born(_)) => {
                    journal.settle(journal_seq, Ok(()))
                }
                // Expected, and already disclosed by the authority: not an
                // operation failure, so it is not surfaced as one.
                Ok(crate::creation_slot::BirthOutcome::Refused(refusal)) => {
                    journal.settle(journal_seq, Err(refusal.to_string()))
                }
                Err(e) => {
                    journal.settle(journal_seq, Err(format!("{e:#}")));
                    surface_op_failure(
                        self.session.error_tracker(),
                        &self.ui_state.op_failure_sink_handle(),
                        "block",
                        "create",
                        &e,
                    );
                }
            }
            return;
        }
        if intent.entity_name == "preferences" && intent.op_name == "set" {
            if let (Some(key), Some(value)) = (
                intent.params.get("key").and_then(|v| v.as_string()),
                intent.params.get("value"),
            ) {
                let pref_key = crate::preferences::PrefKey::new(key);
                let toml_value = crate::preferences::value_to_toml(value);
                // Fail-loud, not fatal: a failed preference persist (e.g. a
                // read-only config dir on Android) must be disclosed, never
                // abort the process. Callers with a UI seam (GPUI pref fields)
                // use the fallible `set_preference` trait method to also toast.
                match self.session.set_preference(&pref_key, toml_value) {
                    Ok(()) => journal.settle(journal_seq, Ok(())),
                    Err(e) => {
                        self.session.error_tracker().record_error();
                        tracing::error!("Failed to persist preference {key}: {e:#}");
                        journal.settle(journal_seq, Err(format!("{e:#}")));
                    }
                }
            }
            return;
        }

        // A `main` navigation must leave the keyboard live: seat the caret in
        // the destination's first editable row (D97.a). The root itself
        // renders through the editor-less `page_title` variant.
        let main_view_bump = self.ui_state.main_view_bump_on_commit(&intent);
        let owed = self.owe_settle(format!(
            "dispatch {}.{}",
            intent.entity_name.as_str(),
            intent.op_name
        ));
        if let Some(destination) = seat_caret_for_navigation(&self.ui_state, &intent) {
            self.spawn_caret_seat(destination);
        }
        // Focus is cleared only AFTER a delete SUCCEEDS (see the Ok arm below):
        // a bare `delete` is fail-closed on a non-leaf, so an optimistic pre-op
        // clear would orphan the caret on a block that stays.
        let clear_focus_target = focus_clear_on_delete_target(&self.ui_state, &intent);
        // User-visible surface for a dropped op error (fail-loud). Captured
        // before the spawn because the task can't borrow `&self`.
        let op_failure_sink = self.ui_state.op_failure_sink_handle();

        // Fire-and-forget execute. The result-hook projects a structural
        // op's focus result (`split_block`/`join_block`) straight onto the
        // in-memory authority — no Turso `editor_cursor` round-trip. Focus
        // handles are cloned in because the spawned task can't borrow `self`.
        let session = self.session.clone();
        let focus = self.ui_state.focus_at_dispatch();
        let entity_name = intent.entity_name.clone();
        let op_name = intent.op_name.clone();
        let keystroke = intent.keystroke();
        let params = intent.params;
        // End-to-end latency: start the interaction clock at the dispatch
        // entry point; `holon_api::latency_e2e` closes it when the target's
        // row lands in a LiveData mirror (stage="e2e").
        let latency_target = params
            // ALLOW(raw_row_id_column): param-map — an op intent's params, read to start the
            // latency clock
            .get("id")
            .and_then(|v| v.as_string())
            .map(String::from);
        let dispatch_span =
            interaction_span(entity_name.as_str(), &op_name, latency_target.as_deref());
        if let Some(target) = &latency_target {
            dispatch_span.in_scope(|| {
                holon_api::latency_e2e::interaction_dispatched(
                    &op_name,
                    target,
                    holon_api::latency_e2e::Observable::of_block_op(&op_name, &params),
                    holon_api::latency_e2e::ClockOrigin::Ui,
                )
            });
        }
        // The op's subject for the stage line: the entity it addresses, or the
        // entity NAME when it addresses none.
        let latency_block = latency_target
            .clone()
            .unwrap_or_else(|| entity_name.as_str().to_string());
        // The `dispatch` half of the measurement, which `dispatch_intent_sync`
        // has emitted all along and this path did not — so every gesture that
        // reaches the backend through a CLICK (the settings switch, an
        // op_button) reported its end-to-end sample and nothing about where the
        // time went. `scripts/measure_latency.py` reads both.
        let stage_block = latency_block.clone();
        let stage_action = op_name.clone();
        let t_dispatch = std::time::Instant::now();
        let run = dispatch_span
            .in_scope(|| session.execute_intent_parts(keystroke, &entity_name, &op_name, params));
        self.runtime_handle.spawn(
            MarkedTask::new(dispatch_span, async move {
                let _owed = owed;
                match run.await {
                    Ok(response) => {
                        tracing::info!(
                            target: "holon_latency",
                            stage = "dispatch",
                            action = %stage_action,
                            block = %stage_block,
                            ms = t_dispatch.elapsed().as_millis() as u64,
                            "holon_latency",
                        );
                        apply_structural_focus(&session, &focus, &op_name, &response.response)
                            .await;
                        // The delete succeeded: now it is safe to drop focus
                        // from the gone block (a refused delete never reaches
                        // this arm).
                        if let Some(target) = &clear_focus_target {
                            clear_focus_after_delete(&focus.focused_block, target);
                        }
                        if let Some(view) = &main_view_bump {
                            *view.lock_mut() += 1;
                        }
                        journal.settle(journal_seq, Ok(()));
                    }
                    Err(e) => {
                        journal.settle(journal_seq, Err(format!("{e:#}")));
                        // A refused/failed op writes nothing: retire its
                        // latency entry so no later unrelated delivery for the
                        // row closes it as a phantom sample.
                        if let Some(target) = &latency_target {
                            holon_api::latency_e2e::interaction_failed(
                                &op_name,
                                target,
                                holon_api::latency_e2e::ClockOrigin::Ui,
                            );
                        }
                        // Disclose the failed write: the UI already reflects
                        // the user's gesture, so a dropped error would silently
                        // look like success. Records + logs (PBT/monitoring
                        // seam) AND routes the verbatim message to a
                        // CommandFailed toast.
                        surface_op_failure(
                            session.error_tracker(),
                            &op_failure_sink,
                            entity_name.as_str(),
                            &op_name,
                            &e,
                        );
                    }
                }
            })
            .into_dispatch_future(),
        );
    }

    fn present_op(
        &self,
        op: holon_api::render_types::OperationDescriptor,
        ctx_params: HashMap<String, holon_api::Value>,
    ) {
        let matched = crate::operation_matcher::try_match_from_context(&op, &ctx_params);
        if matched.missing_params.is_empty() {
            self.dispatch_intent(crate::operations::OperationIntent::new(
                op.entity_name.clone(),
                op.name.clone(),
                matched.resolved_params,
            ));
            return;
        }
        // op_button sites gather still-missing params through their own inline
        // param-collection popup (`render/builders/op_button.rs`) and only
        // reach `present_op` once every param is resolved, so a click never
        // lands here unsatisfied. This stays as a fail-loud guard: a caller
        // that hands `present_op` unresolved params has no collection UI, and a
        // silent no-op would hide that gap.
        panic!(
            "present_op({}.{}): {} required param(s) unresolved and this call site has no \
             param-collection popup to gather them",
            op.entity_name,
            op.name,
            matched.missing_params.len()
        );
    }

    // TODO: I've seen other `dispatch_intent...` methods. How do these relate
    // to each other? Anything to DRY?
    fn dispatch_intent_sync(
        &self,
        intent: crate::operations::OperationIntent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'static>> {
        let entry = self.ui_state.dispatch_journal.record_pending(&intent);
        // Preference sets run inline — no async execute_operation path.
        // TODO: The extra handling of "preferences" is not nice
        if intent.entity_name == "preferences" && intent.op_name == "set" {
            if let (Some(key), Some(value)) = (
                intent.params.get("key").and_then(|v| v.as_string()),
                intent.params.get("value"),
            ) {
                let pref_key = crate::preferences::PrefKey::new(key);
                let toml_value = crate::preferences::value_to_toml(value);
                // Surface a persist failure to the sync caller instead of
                // aborting — this path awaits the result (MCP/tests/driver).
                let persisted = self.session.set_preference(&pref_key, toml_value);
                entry.settle(persisted.as_ref().map(|_| ()).map_err(|e| format!("{e:#}")));
                return Box::pin(std::future::ready(persisted));
            }
            entry.settle(Ok(()));
            return Box::pin(std::future::ready(Ok(())));
        }

        let main_view_bump = self.ui_state.main_view_bump_on_commit(&intent);
        let owed = self.owe_settle(format!(
            "dispatch {}.{}",
            intent.entity_name.as_str(),
            intent.op_name
        ));
        if let Some(destination) = seat_caret_for_navigation(&self.ui_state, &intent) {
            self.spawn_caret_seat(destination);
        }
        // Deferred to op success (the `?` below returns early on failure, so a
        // refused delete never clears focus).
        let clear_focus_target = focus_clear_on_delete_target(&self.ui_state, &intent);

        let session = self.session.clone();
        let focus = self.ui_state.focus_at_dispatch();
        let keystroke = intent.keystroke();
        let crate::operations::OperationIntent {
            entity_name,
            op_name,
            params,
            ..
        } = intent;
        // Latency stage (dispatch->op-applied): a user action enters the
        // pipeline here. `block` is the entity the op targets; `action` the
        // op name (split_block, indent, outdent, cycle_state, ...). The push
        // pipeline (Loro commit -> projection -> CDC rows) runs downstream and
        // is measured by the `projection`/`rows` stages. Greppable via
        // target="holon_latency".
        let block = params
            // ALLOW(raw_row_id_column): param-map — an op intent's params, read to start
            // the latency clock
            .get("id")
            .and_then(|v| v.as_string())
            .map(|s| s.to_string())
            .unwrap_or_else(|| entity_name.as_str().to_string());
        // End-to-end latency: start the interaction clock here;
        // `holon_api::latency_e2e` closes it when the target's row lands
        // in a LiveData mirror (stage="e2e").
        let latency_target = params
            // ALLOW(raw_row_id_column): param-map — an op intent's params, read to start
            // the latency clock
            .get("id")
            .and_then(|v| v.as_string())
            .map(String::from);
        let dispatch_span =
            interaction_span(entity_name.as_str(), &op_name, latency_target.as_deref());
        if let Some(target) = &latency_target {
            dispatch_span.in_scope(|| {
                holon_api::latency_e2e::interaction_dispatched(
                    &op_name,
                    target,
                    holon_api::latency_e2e::Observable::of_block_op(&op_name, &params),
                    holon_api::latency_e2e::ClockOrigin::Ui,
                )
            });
        }
        let t_dispatch = std::time::Instant::now();
        let run = dispatch_span
            .in_scope(|| session.execute_intent_parts(keystroke, &entity_name, &op_name, params));
        MarkedTask::new(dispatch_span, async move {
            let _owed = owed;
            let outcome = run.await;
            match &outcome {
                Ok(_) => entry.settle(Ok(())),
                Err(e) => {
                    entry.settle(Err(format!("{e:#}")));
                    // A refused/failed op writes nothing: retire its
                    // latency entry so no later unrelated delivery for the
                    // row closes it as a phantom sample.
                    if let Some(target) = &latency_target {
                        holon_api::latency_e2e::interaction_failed(
                            &op_name,
                            target,
                            holon_api::latency_e2e::ClockOrigin::Ui,
                        );
                    }
                }
            }
            let response = outcome.with_context(|| {
                format!("dispatch_intent_sync: {}.{} failed", entity_name, op_name)
            })?;
            tracing::info!(
                target: "holon_latency",
                stage = "dispatch",
                action = %op_name,
                block = %block,
                ms = t_dispatch.elapsed().as_millis() as u64,
                "holon_latency",
            );
            // Same in-process structural-focus projection as
            // `dispatch_intent`.
            apply_structural_focus(&session, &focus, &op_name, &response.response).await;
            if let Some(target) = &clear_focus_target {
                clear_focus_after_delete(&focus.focused_block, target);
            }
            if let Some(view) = &main_view_bump {
                *view.lock_mut() += 1;
            }
            Ok(())
        })
        .into_dispatch_future()
    }

    fn dispatch_intent_awaitable(
        &self,
        intent: crate::operations::OperationIntent,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<holon_core::Delivery>> + Send + 'static>,
    > {
        let journal = self.ui_state.dispatch_journal.clone();
        let journal_seq = journal.record(&intent);
        let main_view_bump = self.ui_state.main_view_bump_on_commit(&intent);
        let owed = self.owe_settle(format!(
            "dispatch {}.{}",
            intent.entity_name.as_str(),
            intent.op_name
        ));
        if let Some(destination) = seat_caret_for_navigation(&self.ui_state, &intent) {
            self.spawn_caret_seat(destination);
        }
        // Deferred to op success (the Err arm returns without clearing, so a
        // refused delete keeps focus).
        let clear_focus_target = focus_clear_on_delete_target(&self.ui_state, &intent);
        let session = self.session.clone();
        let focus = self.ui_state.focus_at_dispatch();
        let entity_name = intent.entity_name.clone();
        let op_name = intent.op_name.clone();
        let keystroke = intent.keystroke();
        let params = intent.params;
        let latency_target = params
            // ALLOW(raw_row_id_column): param-map — an op intent's params, read to start the
            // latency clock
            .get("id")
            .and_then(|v| v.as_string())
            .map(String::from);
        let dispatch_span =
            interaction_span(entity_name.as_str(), &op_name, latency_target.as_deref());
        if let Some(target) = &latency_target {
            dispatch_span.in_scope(|| {
                holon_api::latency_e2e::interaction_dispatched(
                    &op_name,
                    target,
                    holon_api::latency_e2e::Observable::of_block_op(&op_name, &params),
                    holon_api::latency_e2e::ClockOrigin::Ui,
                )
            });
        }
        let run = dispatch_span
            .in_scope(|| session.execute_intent_parts(keystroke, &entity_name, &op_name, params));
        MarkedTask::new(dispatch_span, async move {
            let _owed = owed;
            match run.await {
                Ok(response) => {
                    apply_structural_focus(&session, &focus, &op_name, &response.response).await;
                    if let Some(target) = &clear_focus_target {
                        clear_focus_after_delete(&focus.focused_block, target);
                    }
                    if let Some(view) = &main_view_bump {
                        *view.lock_mut() += 1;
                    }
                    journal.settle(journal_seq, Ok(()));
                    Ok(response.delivery)
                }
                Err(e) => {
                    journal.settle(journal_seq, Err(format!("{e:#}")));
                    // A refused/failed op writes nothing: retire its
                    // latency entry so no later unrelated delivery for the
                    // row closes it as a phantom sample.
                    if let Some(target) = &latency_target {
                        holon_api::latency_e2e::interaction_failed(
                            &op_name,
                            target,
                            holon_api::latency_e2e::ClockOrigin::Ui,
                        );
                    }
                    // Disclose the failed write (same seam as
                    // `dispatch_intent`); the caller ALSO surfaces it as a
                    // visible toast.
                    disclose_op_failure(
                        session.error_tracker(),
                        &format!("dispatch_intent_awaitable: {entity_name}.{op_name}"),
                        &e,
                    );
                    Err(e)
                }
            }
        })
        .into_dispatch_future()
    }

    fn dispatch_intent_awaiting_result(
        &self,
        intent: crate::operations::OperationIntent,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<holon_api::Value>>> + Send + 'static>,
    > {
        let journal = self.ui_state.dispatch_journal.clone();
        let journal_seq = journal.record(&intent);
        let main_view_bump = self.ui_state.main_view_bump_on_commit(&intent);
        let owed = self.owe_settle(format!(
            "dispatch {}.{}",
            intent.entity_name.as_str(),
            intent.op_name
        ));
        if let Some(destination) = seat_caret_for_navigation(&self.ui_state, &intent) {
            self.spawn_caret_seat(destination);
        }
        let session = self.session.clone();
        let focus = self.ui_state.focus_at_dispatch();
        let entity_name = intent.entity_name.clone();
        let op_name = intent.op_name.clone();
        let keystroke = intent.keystroke();
        let params = intent.params;
        let latency_target = params
            // ALLOW(raw_row_id_column): param-map — an op intent's params, read to start the
            // latency clock
            .get("id")
            .and_then(|v| v.as_string())
            .map(String::from);
        let dispatch_span =
            interaction_span(entity_name.as_str(), &op_name, latency_target.as_deref());
        if let Some(target) = &latency_target {
            dispatch_span.in_scope(|| {
                holon_api::latency_e2e::interaction_dispatched(
                    &op_name,
                    target,
                    holon_api::latency_e2e::Observable::of_block_op(&op_name, &params),
                    holon_api::latency_e2e::ClockOrigin::Ui,
                )
            });
        }
        let run = dispatch_span
            .in_scope(|| session.execute_intent_parts(keystroke, &entity_name, &op_name, params));
        MarkedTask::new(dispatch_span, async move {
            let _owed = owed;
            match run.await {
                Ok(outcome) => {
                    apply_structural_focus(&session, &focus, &op_name, &outcome.response).await;
                    if let Some(view) = &main_view_bump {
                        *view.lock_mut() += 1;
                    }
                    journal.settle(journal_seq, Ok(()));
                    Ok(outcome.response)
                }
                Err(e) => {
                    journal.settle(journal_seq, Err(format!("{e:#}")));
                    if let Some(target) = &latency_target {
                        holon_api::latency_e2e::interaction_failed(
                            &op_name,
                            target,
                            holon_api::latency_e2e::ClockOrigin::Ui,
                        );
                    }
                    disclose_op_failure(
                        session.error_tracker(),
                        &format!("dispatch_intent_awaiting_result: {entity_name}.{op_name}"),
                        &e,
                    );
                    Err(e)
                }
            }
        })
        .into_dispatch_future()
    }

    fn follow_dangling_link(&self, target: String, region: String) {
        if region == "main" {
            self.ui_state.person_moved();
        }
        let session = self.session.clone();
        let nav_handles = self.ui_state.nav_focus_handles();
        // Capture focus at CLICK time to guard the last-writer race: the create
        // is async, so if the user navigates elsewhere during that window the
        // stale task must NOT stomp the newer focus. (Resolved-link clicks
        // mirror focus synchronously and have no such window.)
        let focus_at_click = nav_handles.focused_block.get_cloned();
        // User-visible surface for a refused create (fail-loud). Captured
        // before the spawn because the task can't borrow `&self`. Without this
        // a collision-refused create (interim identity policy §5) would only
        // log, and the user clicking a dangling link whose page name is taken
        // would see nothing open AND no error — indistinguishable from a dead
        // link.
        let op_failure_sink = self.ui_state.op_failure_sink_handle();
        let journal = self.ui_state.dispatch_journal.clone();
        let journal_seq = journal.record(&crate::operations::OperationIntent::new(
            holon_api::EntityName::new("block"),
            "create_page_from_link".to_string(),
            [(
                "target".to_string(),
                holon_api::Value::String(target.clone()),
            )]
            .into_iter()
            .collect(),
        ));
        let create = create_page_from_link(&session, &target);
        let owed = self.owe_settle("dispatch block.create_page_from_link".to_string());
        self.runtime_handle.spawn(async move {
            let _owed = owed;
            // ALLOW(admit-in-spawn): the navigation follows the create it
            // awaits.
            let followed = navigate_to_created_page(
                &session,
                &nav_handles,
                create,
                &target,
                &region,
                focus_at_click,
            )
            .await;
            journal.settle(
                journal_seq,
                followed.as_ref().map(|_| ()).map_err(|e| format!("{e:#}")),
            );
            if let Err(e) = followed {
                // Disclose the failed follow: the user clicked a dangling link
                // and nothing opened, so a dropped error would look like a dead
                // link. The tracker is the PBT/monitoring seam; the sink routes
                // the verbatim message to a CommandFailed toast.
                surface_op_failure(
                    session.error_tracker(),
                    &op_failure_sink,
                    "block",
                    "create_page_from_link",
                    &e,
                );
            }
        });
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn ui_state(&self, block_id: &EntityUri) -> HashMap<String, holon_api::Value> {
        self.ui_state.context_for(block_id)
    }

    fn viewport_snapshot(&self) -> Option<crate::render_context::AvailableSpace> {
        self.ui_state
            .viewport()
            .map(|vp| crate::render_context::AvailableSpace {
                width_px: vp.width_px,
                height_px: vp.height_px,
                width_physical_px: vp.width_px * vp.scale_factor,
                height_physical_px: vp.height_px * vp.scale_factor,
                scale_factor: vp.scale_factor,
            })
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn key_bindings_snapshot(&self) -> std::collections::BTreeMap<String, holon_api::KeyChord> {
        self.key_bindings.lock_ref().clone()
    }

    fn dispatch_journal(&self) -> Option<Arc<crate::dispatch_journal::DispatchJournal>> {
        Some(self.ui_state.dispatch_journal())
    }

    fn focused_block(&self) -> Option<EntityUri> {
        self.ui_state.focused_block()
    }

    fn birth_affordance(
        &self,
        affordance: &EntityUri,
    ) -> Result<crate::creation_slot::BirthOutcome> {
        self.birth_creation_affordance(affordance.as_str())
    }

    fn write_tier_admits(&self, subject: &EntityUri) -> bool {
        tier_admits(&*self.write_tier, subject)
    }

    fn view_changes(&self) -> Option<ViewChanges> {
        Some(self.ui_state.view_changes().clone())
    }

    fn focused_block_mutable(&self) -> Option<Mutable<Option<EntityUri>>> {
        Some(self.ui_state.focused_block_mutable())
    }

    fn set_focus_with_caret(&self, block: EntityUri, offset: usize) {
        self.reap_untouched_newborns(Some(&block));
        self.ui_state
            .set_focus_with_caret_placed(block, offset, CaretPlacement::UserPlacement);
    }

    fn peek_caret_seed(&self, block: &EntityUri) -> Option<usize> {
        self.ui_state.peek_caret_seed(block)
    }

    fn consume_caret_seed(&self, block: &EntityUri) {
        self.ui_state.consume_caret_seed(block);
    }

    fn authority_reseed_armed(&self, block: &EntityUri) -> bool {
        self.ui_state.authority_reseed_armed(block)
    }

    fn consume_authority_reseed(&self, block: &EntityUri) {
        self.ui_state.consume_authority_reseed(block);
    }

    fn provider_cache(&self) -> Option<Arc<crate::provider_cache::ProviderCache>> {
        Some(self.provider_cache.clone())
    }

    fn ephemeral_newborns(&self) -> Option<Arc<crate::creation_slot::EphemeralNewborns>> {
        Some(self.ui_state.ephemeral_newborns())
    }

    fn set_focus(&self, block_id: Option<EntityUri>) {
        // A creation affordance may hold the caret: focus alone creates
        // nothing, and the first edit births through
        // `caret_block_for_edit` → `birth_creation_affordance`. Seating the
        // caret here is what makes the affordance render its editor, so the
        // keyboard is live in an empty destination.
        //
        // This trait method is the frontends' user-gesture door — every click,
        // arrow-nav and Enter-on-a-row lands here — so it is where the caret
        // counts as USER-placed; the engine's own seating goes to
        // `UiState::set_focus` directly and stays `Seating`.
        self.reap_untouched_newborns(block_id.as_ref());
        // ALLOW(direct_focus_mutation): this IS the legitimate
        // BuilderServices::set_focus setter.
        self.ui_state
            .set_focus_placed(block_id, CaretPlacement::UserPlacement);
    }

    fn await_ready(
        &self,
        id: &EntityUri,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let results = self.ensure_watching(id);
        Box::pin(async move { results.wait_until_ready().await })
    }

    fn watch_block_signal(
        &self,
        block_id: &EntityUri,
    ) -> std::pin::Pin<
        Box<dyn futures_signals::signal::Signal<Item = crate::ReactiveViewModel> + Send>,
    > {
        self.watch_signal(block_id)
    }

    fn watch_live(
        &self,
        block_id: &EntityUri,
        services: Arc<dyn BuilderServices>,
    ) -> crate::LiveBlock {
        ReactiveEngine::watch_live(self, block_id, services)
    }

    fn watch_query_live(
        &self,
        query: String,
        lang: QueryLanguage,
        render_expr: holon_api::render_types::RenderExpr,
        query_context: Option<WatchContext>,
        services: Arc<dyn BuilderServices>,
    ) -> (EntityUri, crate::LiveBlock) {
        ReactiveEngine::watch_query_live(self, query, lang, render_expr, query_context, services)
    }

    fn named_source_live(
        &self,
        named: &holon_api::row_source::NamedSource,
        render_expr: holon_api::render_types::RenderExpr,
        services: Arc<dyn BuilderServices>,
    ) -> crate::LiveBlock {
        ReactiveEngine::named_source_live(self, named, render_expr, services)
    }

    fn row_sources(&self) -> Arc<holon_api::row_source::RowSourceRegistry> {
        self.row_sources
            .get()
            .cloned()
            .unwrap_or_else(|| Arc::new(holon_api::row_source::RowSourceRegistry::new()))
    }

    fn row_notices(&self) -> Arc<crate::row_notices::RowNotices> {
        Arc::clone(&self.row_notices)
    }

    fn unwatch(&self, block_id: &EntityUri) {
        ReactiveEngine::unwatch(self, block_id);
    }

    fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.runtime_handle.clone()
    }

    fn ui_watermark(&self) -> Option<Arc<crate::render_epoch::UiWatermark>> {
        Some(self.ui_watermark.clone())
    }

    fn list_templates(&self) -> Vec<crate::template_placement::TemplateChoice> {
        let snapshot = holon_api::bridge_thread::block_on_runtime(
            "ReactiveEngine::list_templates",
            &self.runtime_handle,
            self.session.block_query().snapshot(),
        );
        let snapshot = match snapshot {
            Ok(snap) => snap,
            Err(e) => {
                // Fail loud in the log — an unreadable projection means the
                // picker silently offers nothing, which we disclose rather
                // than pretend is "no templates exist".
                tracing::error!("list_templates: block snapshot failed: {e}");
                return Vec::new();
            }
        };
        // Enumeration logic is a pure, unit-tested function driven over the
        // real block snapshot — its case-insensitive marker lookup is what
        // makes org-authored templates (uppercase `:TEMPLATE:`) appear.
        crate::template_placement::templates_from_blocks(snapshot.iter_blocks())
    }

    fn resolve_block(&self, id: &str) -> Option<holon_api::block::Block> {
        let snapshot = holon_api::bridge_thread::block_on_runtime(
            "ReactiveEngine::resolve_block",
            &self.runtime_handle,
            self.session.block_query().snapshot(),
        );
        let snapshot = match snapshot {
            Ok(snap) => snap,
            Err(e) => {
                tracing::error!("resolve_block('{id}'): block snapshot failed: {e}");
                return None;
            }
        };
        for block in snapshot.iter_blocks() {
            if block.id.as_str() == id {
                return Some(block.clone());
            }
        }
        None
    }

    fn search_link_candidates(
        &self,
        filter: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<holon_api::LinkCandidate>>>
                + Send
                + 'static,
        >,
    > {
        let session = self.session.clone();
        let filter = filter.to_string();
        Box::pin(async move {
            session
                .query_engine()
                .ok_or_else(|| anyhow::anyhow!("no query engine in this (no-Turso) session"))?
                .search_link_candidates(&filter)
                .await
        })
    }

    fn cell_registry_wired(&self) -> bool {
        self.block_cell_registry.lock().unwrap().is_some()
    }

    fn editable_text(
        &self,
        block_id: &EntityUri,
        field: &str,
    ) -> anyhow::Result<crate::cell::Cell<String>> {
        let guard = self.block_cell_registry.lock().unwrap();
        match &*guard {
            Some(reg) => {
                use crate::cell::EntityCellRegistryExt;
                let reg_dyn: &dyn crate::cell::EntityCellRegistry = reg.as_ref();
                // The editor's seam, not the store's: a keystroke originates in
                // the store, so it is judged by the same write-tier authority
                // the dispatcher holds (Model.md invariant 4).
                reg_dyn.editable_field::<String>(block_id, field)
            }
            None => Err(anyhow::anyhow!(
                "editable_text not configured for this ReactiveEngine (BlockCellRegistry not \
                 wired)"
            )),
        }
    }
}

/// Zero-dependency stub for design galleries and standalone examples.
///
/// Returns empty/default data for everything. No BackendEngine, no database,
/// no DI — just enough to drive the shadow interpreter and produce ViewModels.
///
/// Owns a process-wide single-threaded tokio runtime for callers that need
/// a `runtime_handle()` (reactive shell spawn paths). Sync unit tests that
/// only call `interpret_pure` never touch the runtime and don't pay for it.
pub struct StubBuilderServices {
    interpreter: Arc<RenderInterpreter<ReactiveViewModel>>,
    rt_handle: tokio::runtime::Handle,
    /// No registry is wired into a stub, so it resolves the built-in schemes
    /// only.
    link_classifier: holon_api::link_parser::LinkTargetClassifier,
    /// Explicitly-set widget state, keyed by block id. Empty by default, so an
    /// unset id keeps reading `WidgetState::default()` exactly as before; tests
    /// that need a CLOSED drawer set one entry.
    widget_states: std::collections::HashMap<String, WidgetState>,
    /// The view state a test of what wakes a view changes; `None` keeps the
    /// stub stateless.
    view_state: Option<StubViewState>,
    /// The profile `resolve_profile` answers with, so a test can drive the
    /// profile/variant path (`render_entity`) that a profile-less stub leaves
    /// unreachable. `None` keeps the stub's documented "no profile" answer.
    profile: Option<holon_api::RenderProfile>,
    /// Subjects `write_tier_admits` refuses, standing in for a write tier.
    write_refused: std::collections::HashSet<EntityUri>,
    provider_cache: Option<Arc<crate::provider_cache::ProviderCache>>,
    /// The caret `focused_block` answers with.
    focused: Option<EntityUri>,
    /// The virtual-child config `virtual_child_config("block")` answers with.
    block_virtual_child: Option<holon_api::entity_profile::VirtualChildConfig>,
}

fn stub_runtime_handle() -> tokio::runtime::Handle {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        // wasm32 tokio only supports current_thread (no rt-multi-thread)
        #[cfg(target_arch = "wasm32")]
        let mut builder = tokio::runtime::Builder::new_current_thread();
        #[cfg(not(target_arch = "wasm32"))]
        let mut builder = {
            let mut b = tokio::runtime::Builder::new_multi_thread();
            b.worker_threads(1).thread_name("stub-builder-services");
            b
        };
        builder.enable_all().build().expect("stub runtime build")
    })
    .handle()
    .clone()
}

/// The view state of a stub: the window, the drawers and the folds.
#[derive(Clone)]
pub struct StubViewState {
    pub ui: Arc<UiState>,
    widgets: Arc<Mutex<HashMap<String, bool>>>,
}

impl StubBuilderServices {
    /// A stub whose window, drawers and folds a test can change.
    pub fn with_view_state(mut self) -> Self {
        self.view_state = Some(StubViewState {
            ui: Arc::new(UiState::new()),
            widgets: Arc::default(),
        });
        self
    }

    pub fn view_state(&self) -> &StubViewState {
        self.view_state.as_ref().expect("a stub with a view state")
    }

    pub fn new() -> Self {
        let rt_handle =
            tokio::runtime::Handle::try_current().unwrap_or_else(|_| stub_runtime_handle());
        Self {
            interpreter: Arc::new(crate::shadow_builders::build_shadow_interpreter()),
            rt_handle,
            link_classifier: holon_api::link_parser::LinkTargetClassifier::default(),
            widget_states: std::collections::HashMap::new(),
            profile: None,
            write_refused: std::collections::HashSet::new(),
            provider_cache: None,
            focused: None,
            block_virtual_child: None,
            view_state: None,
        }
    }

    pub fn with_handle(rt_handle: tokio::runtime::Handle) -> Self {
        Self {
            interpreter: Arc::new(crate::shadow_builders::build_shadow_interpreter()),
            rt_handle,
            link_classifier: holon_api::link_parser::LinkTargetClassifier::default(),
            widget_states: std::collections::HashMap::new(),
            profile: None,
            write_refused: std::collections::HashSet::new(),
            provider_cache: None,
            focused: None,
            block_virtual_child: None,
            view_state: None,
        }
    }

    /// Interpret with `interpreter` instead of the shipped builders.
    pub fn with_interpreter(mut self, interpreter: RenderInterpreter<ReactiveViewModel>) -> Self {
        self.interpreter = Arc::new(interpreter);
        self
    }

    /// Answer `resolve_profile` with `profile`, so the profile/variant path
    /// (`render_entity` → `pick_active_variant`) is reachable from a test.
    pub fn with_profile(mut self, profile: holon_api::RenderProfile) -> Self {
        self.profile = Some(profile);
        self
    }

    /// Seat the caret on `uri`, as `BuilderServices::set_focus` does.
    pub fn with_focused_block(mut self, uri: EntityUri) -> Self {
        self.focused = Some(uri);
        self
    }

    /// Declare a `block` virtual child, so a `creation_slot: true` tree can
    /// offer its slot on the snapshot path.
    pub fn with_block_virtual_child(
        mut self,
        config: holon_api::entity_profile::VirtualChildConfig,
    ) -> Self {
        self.block_virtual_child = Some(config);
        self
    }

    /// Refuse writes naming `subject`, as a read-only page does.
    pub fn with_write_refused(mut self, subject: EntityUri) -> Self {
        self.write_refused.insert(subject);
        self
    }

    /// Share `cache` as this stub's provider cache, so two stubs answering
    /// differently can be judged against one cache, as one engine over time.
    pub fn with_provider_cache(mut self, cache: Arc<crate::provider_cache::ProviderCache>) -> Self {
        self.provider_cache = Some(cache);
        self
    }

    /// Record an explicit stored open state for `block_id`, the way a user's
    /// persisted `ui.widgets` entry does.
    pub fn with_widget_open(mut self, block_id: impl Into<String>, open: bool) -> Self {
        self.widget_states.insert(
            block_id.into(),
            WidgetState {
                open,
                ..WidgetState::default()
            },
        );
        self
    }
}

impl Default for StubBuilderServices {
    fn default() -> Self {
        Self::new()
    }
}

impl BuilderServices for StubBuilderServices {
    fn interpret(&self, expr: &RenderExpr, ctx: &RenderContext) -> ReactiveViewModel {
        self.interpreter.interpret(expr, ctx, self)
    }

    fn value_fn_lookup<'a>(
        &'a self,
        ctx: &'a RenderContext,
    ) -> Box<dyn holon_api::render_eval::ValueFnLookup + 'a> {
        self.interpreter.value_fn_lookup(self, ctx)
    }

    /// A stub carries no engine state, so a handle is just a second stub over
    /// the same interpreter — enough for the lazy widgets (`expand_toggle`,
    /// tabs, `view_mode_switcher`) that gpui layout and unit tests drive.
    fn clone_arc(&self) -> Arc<dyn BuilderServices> {
        Arc::new(Self {
            interpreter: self.interpreter.clone(),
            rt_handle: self.rt_handle.clone(),
            link_classifier: holon_api::link_parser::LinkTargetClassifier::default(),
            widget_states: self.widget_states.clone(),
            profile: self.profile.clone(),
            write_refused: self.write_refused.clone(),
            provider_cache: self.provider_cache.clone(),
            focused: self.focused.clone(),
            block_virtual_child: self.block_virtual_child.clone(),
            view_state: self.view_state.clone(),
        })
    }

    fn widget_state_explicit(&self, id: &str) -> Option<WidgetState> {
        match &self.view_state {
            Some(state) => state
                .widgets
                .lock()
                .unwrap()
                .get(id)
                .map(|&open| WidgetState {
                    open,
                    ..WidgetState::default()
                }),
            None => Some(self.widget_state(id)),
        }
    }

    fn block_expanded_view(&self, target_id: &str) -> Option<bool> {
        self.view_state
            .as_ref()
            .and_then(|state| state.ui.block_expanded_view(target_id))
    }

    fn set_block_expanded_view(&self, target_id: &str, expanded: bool) {
        let state = self.view_state.as_ref().expect("a stub with a view state");
        state.ui.set_block_expanded_view(target_id, expanded);
    }

    fn viewport_snapshot(&self) -> Option<crate::render_context::AvailableSpace> {
        let state = self.view_state.as_ref()?;
        state
            .ui
            .viewport()
            .map(|v| crate::render_context::AvailableSpace {
                width_px: v.width_px,
                height_px: v.height_px,
                width_physical_px: v.width_px * v.scale_factor,
                height_physical_px: v.height_px * v.scale_factor,
                scale_factor: v.scale_factor,
            })
    }

    fn ui_state(&self, block_id: &EntityUri) -> HashMap<String, holon_api::Value> {
        match &self.view_state {
            Some(state) => state.ui.context_for(block_id),
            None => HashMap::new(),
        }
    }

    fn view_changes(&self) -> Option<ViewChanges> {
        self.view_state
            .as_ref()
            .map(|state| state.ui.view_changes().clone())
    }

    fn focused_block(&self) -> Option<EntityUri> {
        self.focused.clone()
    }

    fn virtual_child_config(
        &self,
        entity_name: &str,
    ) -> Option<holon_api::entity_profile::VirtualChildConfig> {
        (entity_name == "block")
            .then(|| self.block_virtual_child.clone())
            .flatten()
    }

    fn provider_cache(&self) -> Option<Arc<crate::provider_cache::ProviderCache>> {
        self.provider_cache.clone()
    }

    fn write_tier_admits(&self, subject: &EntityUri) -> bool {
        !self.write_refused.contains(subject)
    }

    fn get_block_data(&self, _: &EntityUri) -> (RenderExpr, Vec<Arc<DataRow>>) {
        (table_expr(), vec![])
    }

    fn link_classifier(&self) -> &holon_api::link_parser::LinkTargetClassifier {
        &self.link_classifier
    }

    fn resolve_profile(&self, _: &DataRow) -> Option<holon_api::RenderProfile> {
        self.profile.clone()
    }

    fn entity_operations(&self, _: &str) -> Vec<holon_api::render_types::OperationDescriptor> {
        self.profile
            .as_ref()
            .map(|p| p.operations.clone())
            .unwrap_or_default()
    }

    fn watch_query(
        &self,
        _: &str,
        _: QueryLanguage,
        _: Option<crate::QueryContext>,
    ) -> Result<holon_api::EnrichedChangeStream> {
        anyhow::bail!("StubBuilderServices does not support live queries")
    }

    fn widget_state(&self, id: &str) -> WidgetState {
        // Not an error path: an unset id keeps the stub's documented "every
        // widget is explicit, open by default" semantics that its
        // gallery/layout consumers rely on.
        // ALLOW(stub-widget-default): map miss is the documented default, not a
        // failure
        self.widget_states.get(id).cloned().unwrap_or_default()
    }

    fn set_widget_open(&self, id: &str, open: bool) {
        if let Some(state) = &self.view_state {
            state.widgets.lock().unwrap().insert(id.to_string(), open);
            state.ui.view_changed(ViewInput::widget_open(id));
        }
    }

    fn set_widget_width(&self, _: &str, _: f32, _: bool) {
        // Stub services don't persist widget state.
    }

    fn dispatch_intent(&self, intent: crate::operations::OperationIntent) {
        tracing::info!(
            "StubBuilderServices.dispatch_intent({}.{}) — no-op in stub mode",
            intent.entity_name,
            intent.op_name
        );
    }

    /// A stub writes nothing, so there is nothing to await and nothing was
    /// delivered. `Unproven` rather than `Proven`: a caller must not take a
    /// no-op for a completed write.
    fn dispatch_intent_awaitable(
        &self,
        intent: crate::operations::OperationIntent,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<holon_core::Delivery>> + Send + 'static>,
    > {
        self.dispatch_intent(intent);
        Box::pin(std::future::ready(Ok(holon_core::Delivery::Unproven {
            detail: "stub services write nothing; no delivery to prove".to_string(),
        })))
    }

    fn present_op(
        &self,
        op: holon_api::render_types::OperationDescriptor,
        _: HashMap<String, holon_api::Value>,
    ) {
        panic!(
            "StubBuilderServices::present_op({}.{}) — op_button must not be reached under a stub \
             services instance. If a gallery/example renders the mobile action bar it should swap \
             in a real ReactiveEngine, not route through the stub.",
            op.entity_name, op.name
        );
    }

    fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.rt_handle.clone()
    }

    fn search_link_candidates(
        &self,
        _: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<holon_api::LinkCandidate>>>
                + Send
                + 'static,
        >,
    > {
        Box::pin(async {
            anyhow::bail!("StubBuilderServices does not support search_link_candidates")
        })
    }
}

/// Where a watched query looks from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WatchContext {
    /// The context is complete.
    Given(crate::QueryContext),
    /// This entity. Its watcher looks up the path that `from descendants`
    /// matches on.
    Within(EntityUri),
}

impl WatchContext {
    fn entity(&self) -> Option<&EntityUri> {
        match self {
            Self::Given(context) => context.current_block_id.as_ref(),
            Self::Within(id) => Some(id),
        }
    }

    async fn resolve(&self, session: &FrontendSession) -> Result<crate::QueryContext> {
        match self {
            Self::Given(context) => Ok(context.clone()),
            Self::Within(id) => {
                let path = session
                    .lookup_block_path(id)
                    .await
                    .with_context(|| format!("the path of {id}, which the query looks from"))?;
                Ok(crate::QueryContext::for_block_with_path(
                    id,
                    Some(id.clone()),
                    path,
                ))
            }
        }
    }
}

async fn pause_before_next_try(backoff: Duration) {
    tokio::time::sleep(backoff).await;
}

async fn look_up(
    context: &Option<WatchContext>,
    session: &FrontendSession,
    after: Duration,
) -> Result<crate::QueryContext> {
    pause_before_next_try(after).await;
    let context = context
        .as_ref()
        .expect("only a query within a block is joined");
    context.resolve(session).await
}

/// Stable watcher-registry key for a live query: source query + language +
/// context ids. Including the context fixes a latent collision where two
/// nodes with the same query but different contexts shared one watcher.
fn hash_query(query: &str, lang: QueryLanguage, ctx: &Option<WatchContext>) -> u64 {
    use std::hash::Hash;
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    query.hash(&mut hasher);
    format!("{lang:?}").hash(&mut hasher);
    ctx.hash(&mut hasher);
    hasher.finish()
}

// ── DI integration ──────────────────────────────────────────────────────

/// Slot for BuilderServices, stored in DI.
///
/// Breaks the circular dependency: interpret_fn needs BuilderServices,
/// but BuilderServices IS the ReactiveEngine which needs interpret_fn.
/// The slot is registered in DI, and populated after ReactiveEngine creation.
pub struct BuilderServicesSlot(pub Arc<std::sync::OnceLock<Arc<dyn BuilderServices>>>);

/// Newtype wrapper for the render interpreter function, stored in DI.
///
/// Registered via `set_render_interpreter()`. Resolved by the ReactiveEngine
/// factory.
pub struct RenderInterpreterFn(pub InterpretFn);

/// Extension trait for registering the render interpreter in DI.
///
/// The render interpreter is the one frontend-specific dependency. Everything
/// else is resolved from DI automatically.
pub trait RenderInterpreterInjectorExt {
    /// Register a render interpreter function in DI.
    ///
    /// Call this before resolving `ReactiveEngine`.
    fn set_render_interpreter(
        &self,
        interpret_fn: impl Fn(&RenderExpr, &[Arc<DataRow>]) -> ReactiveViewModel + Send + Sync + 'static,
    );
}

impl RenderInterpreterInjectorExt for Injector {
    fn set_render_interpreter(
        &self,
        interpret_fn: impl Fn(&RenderExpr, &[Arc<DataRow>]) -> ReactiveViewModel + Send + Sync + 'static,
    ) {
        let f: InterpretFn = Arc::new(interpret_fn);
        let shared = Shared::new(RenderInterpreterFn(f));
        self.provide::<RenderInterpreterFn>(Provider::root(move |_| shared.clone()));
    }
}

fn tier_admits(tier: &dyn holon_core::WriteTierAuthority, subject: &EntityUri) -> bool {
    tier.refusal_for(subject.as_str())
        .unwrap_or_else(|e| panic!("write-tier lookup of the parsed uri {subject}: {e}"))
        .is_none()
}

/// Where navigation into `destination` seats the caret: its first child, else
/// its creation affordance — unless the tier refuses a create there, which
/// offers no slot and so seats nothing.
fn navigation_caret_target(
    first_child: Option<EntityUri>,
    destination: &EntityUri,
    tier: &dyn holon_core::WriteTierAuthority,
) -> Option<EntityUri> {
    match first_child {
        Some(child) => Some(child),
        None if !tier_admits(tier, destination) => None,
        // ALLOW(entity_uri_from_raw): the destination's creation affordance
        // id, whose `:__virtual:` infix is what makes the first keystroke
        // birth a block under `destination`.
        None => Some(EntityUri::from_raw(
            &crate::row_origin::RowOrigin::creation_placeholder_id(destination),
        )),
    }
}

/// Apply a navigation intent's synchronous UI effects and report where the
/// caret must land.
///
/// The scroll/generation bookkeeping happens here; seating the caret does not,
/// because the destination's first row is a query away. The returned
/// destination is the main region's new root, for which the caller resolves
/// [`QueryEngine::first_caret_target`] and seats the caret — a `main`
/// navigation must leave the keyboard live, and the root itself renders
/// through the editor-less `page_title` variant.
///
/// Returns `None` for every intent that seats no caret: non-navigation ops,
/// other regions, and `go_home`/`new_tab` (their Home target is a
/// `navigation_history` read away).
fn seat_caret_for_navigation(
    ui_state: &UiState,
    intent: &crate::operations::OperationIntent,
) -> Option<EntityUri> {
    if intent.entity_name != "navigation" {
        return None;
    }
    let region = intent
        .params
        .get("region")
        .and_then(|v| v.as_string())
        .unwrap_or("main");
    if region == "main" {
        ui_state.person_moved();
    }
    match NavigationOp::from_str(&intent.op_name) {
        // `open_tab` (modifier-click) is a page navigation like `focus` — it
        // shows a new page (new content → scroll reset is correct) and carries
        // the target `block_id` — so it seats a caret identically. It differs
        // from `focus` only in the SQL layer (it does NOT close the region's
        // other open rows).
        Ok(NavigationOp::Focus | NavigationOp::OpenTab) => {
            let block_id = intent.params.get("block_id").and_then(|v| v.as_string());
            // End-to-end latency: navigation is a first-class interaction.
            // Start the interaction clock keyed on the focused block; the
            // `latency_e2e` correlator closes it (stage="e2e",
            // action="navigate") when this block lands as the region's focus
            // root — the delivery that IS the navigation. Block rows for the
            // same id are a different observable and must never close it.
            if let Some(target) = block_id {
                holon_api::latency_e2e::interaction_dispatched(
                    "navigate",
                    target,
                    holon_api::latency_e2e::Observable::FocusRoot,
                    holon_api::latency_e2e::ClockOrigin::Ui,
                );
            }
            // ALLOW(entity_uri_from_raw): block_id from intent.params Value map
            // (operation-intent ingest)
            let block_id = block_id.map(EntityUri::from_raw);
            // A page navigation into the main region resets main-panel scroll
            // (LogSeq parity). Region-scoped so a right-sidebar pin
            // (region=right) leaves the main scroll alone. An absent region
            // defaults to main (the sidebar/journal nav actions all target
            // region=main).
            if region != "main" {
                return None;
            }
            ui_state.bump_main_nav();
            block_id
        }
        // Both land the region on the Home page, which the intent does not
        // name, so neither carries a target to mirror, and the panel shows new
        // content — scroll resets. `new_tab` differs from `go_home` only in
        // the SQL layer (it closes no other open row). Region-gated like the
        // arm above: only main's focus and scroll live in this mirror.
        Ok(NavigationOp::GoHome | NavigationOp::NewTab) => {
            if region == "main" {
                // ALLOW(direct_focus_mutation): the intent does not name the
                // Home page, so no row to hold a caret is known here.
                ui_state.set_focus(None);
                ui_state.bump_main_nav();
            }
            None
        }
        // These move the region's cursor within the existing open set without
        // naming a target, so `focused_block` cannot be mirrored here (knowing
        // the target needs a `navigation_history` read) and
        // `main_nav_generation` must NOT move (the switched-to tab keeps its
        // scroll).
        Ok(
            NavigationOp::FocusPin
            | NavigationOp::Close
            | NavigationOp::GoBack
            | NavigationOp::GoForward
            | NavigationOp::Activate,
        ) => None,
        // A non-navigation op; the `entity_name` guard above keeps it out here.
        Err(_) => None,
    }
}

/// The creation-affordance id a `navigation.focus` intent targets, if any.
/// Such an intent must never reach the backend: an affordance is a rendered
/// row, not a block, so there is nothing to focus until one is born.
fn affordance_focus_target(intent: &crate::operations::OperationIntent) -> Option<String> {
    if intent.entity_name != "navigation" || intent.op_name != "focus" {
        return None;
    }
    let id = intent.params.get("block_id").and_then(|v| v.as_string())?;
    crate::row_origin::RowOrigin::from_id(id)
        .is_creation_placeholder()
        .then(|| id.to_string())
}

/// Whether `op_name` removes its target block from the tree, so a focus sitting
/// on that block must be cleared once the op SUCCEEDS. `delete` removes the
/// block; `delete_subtree` removes it plus its descendants;
/// `delete_keep_children` reparents the children but still deletes the target.
/// All three orphan a focus that sat on the target.
fn op_deletes_target(op_name: &str) -> bool {
    matches!(
        op_name,
        "delete" | "delete_subtree" | "delete_keep_children"
    )
}

/// If `intent` deletes the currently-focused block, return that block so the
/// caller can clear focus AFTER the op succeeds. `None` otherwise.
///
/// Editor focus is in-memory UI state (ADR 0010), so the signal owner must keep
/// it consistent with the store — a dangling focus on a deleted block would
/// mis-route chord ops and keep the render-variant switch pointed at a gone
/// block. Mirrors the PBT reference model's `clear_focus_if_deleted`.
///
/// DECISION-ONLY — never mutates. A bare `delete` is fail-closed on a non-leaf
/// (returns `Err`, block stays), so clearing focus before the op runs would
/// orphan the caret on a block that still exists. The clear is applied by
/// [`clear_focus_after_delete`] in each dispatch path's success arm.
fn focus_clear_on_delete_target(
    ui_state: &UiState,
    intent: &crate::operations::OperationIntent,
) -> Option<EntityUri> {
    if !op_deletes_target(&intent.op_name) {
        return None;
    }
    let deleted = holon_api::row_id_of(&intent.params).entity()?;
    (ui_state.focused_block().as_ref() == Some(&deleted)).then_some(deleted)
}

/// Apply the deferred focus clear after a delete op SUCCEEDS. No-op if focus
/// has since moved off `target` (a concurrent navigation must win over a stale
/// clear). Operates on the cloned focus `Mutable` so it runs inside a spawned
/// dispatch task that can't borrow `&UiState`.
fn clear_focus_after_delete(focused_block: &Mutable<Option<EntityUri>>, target: &EntityUri) {
    if focused_block.get_cloned().as_ref() == Some(target) {
        // ALLOW(direct_focus_mutation): clear focus of a deleted block (ref
        // model)
        focused_block.set(None);
    }
}

/// Root span for one user interaction. Every `dispatch_intent*` variant hands
/// its detached future this span, so the operation, the Turso writes it causes,
/// and the `ChangeOrigin` trace context that rides the CDC hop all share one
/// trace id instead of each becoming a disconnected root.
fn interaction_span(entity_name: &str, op_name: &str, block: Option<&str>) -> tracing::Span {
    tracing::span!(
        tracing::Level::INFO,
        "interaction.dispatch",
        "operation.entity" = entity_name,
        "operation.name" = op_name,
        block
    )
}

/// Log an op failure under `what`. An expected refusal the user is told about
/// is a WARN; any other failure is an app error on `tracker`.
fn disclose_op_failure(tracker: &holon_core::PublishErrorTracker, what: &str, err: &anyhow::Error) {
    if err.is::<holon_core::PageBoundaryRefused>() || err.is::<holon_core::JoinRefused>() {
        tracing::warn!("{what}: {err:#}");
    } else {
        tracker.record_error();
        tracing::error!("{what}: {err:#}");
    }
}

/// Surface a fire-and-forget op-execution failure. Records it on the monitoring
/// tracker and logs it (the PBT/monitoring seam), then — if the shell installed
/// a sink — routes the op error's VERBATIM message to a user-visible
/// `CommandFailed` toast. Additive fail-loud: a dropped `dispatch_intent` error
/// would otherwise read as success because the UI already reflects the gesture
/// (e.g. a refused non-leaf delete whose error names `delete_subtree` /
/// `delete_keep_children` must reach the user, not just the log).
fn surface_op_failure(
    tracker: &holon_core::PublishErrorTracker,
    sink: &Option<Arc<dyn Fn(String) + Send + Sync>>,
    entity_name: &str,
    op_name: &str,
    err: &anyhow::Error,
) {
    disclose_op_failure(
        tracker,
        &format!("Operation {entity_name}.{op_name} failed"),
        err,
    );
    if let Some(sink) = sink {
        sink(format!("{err:#}"));
    }
}

/// Extract the post-op focus target from a structural focus-mover's response.
///
/// `split_block` / `join_block` return `Value::Object{block_id, cursor_offset}`
/// (split → 0, join → join boundary). This replaces the old backend
/// `editor_focus` follow-up: instead of routing focus back through the Turso
/// `current_editor_focus` CDC stream, the frontend reads it straight off the
/// operation result and moves the in-memory authority in-process.
fn structural_focus_target(
    op_name: &str,
    response: &Option<holon_api::Value>,
) -> Option<(EntityUri, usize)> {
    if op_name != "split_block" && op_name != "join_block" {
        return None;
    }
    let Some(holon_api::Value::Object(map)) = response.as_ref() else {
        return None;
    };
    let block_id = map.get("block_id").and_then(|v| v.as_string())?;
    let offset = map
        .get("cursor_offset")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    // ALLOW(entity_uri_from_raw): block_id from a structural op response
    // (operation-result ingest boundary)
    Some((EntityUri::from_raw(block_id), offset.max(0) as usize))
}

/// Apply a structural op's focus result to the in-memory authority + caret
/// seed, unless the person or the answer to an operation sent later has moved
/// the caret since the op was sent. If the caret's line is gone meanwhile, the
/// result applies all the same.
async fn apply_structural_focus(
    session: &FrontendSession,
    focus: &FocusAtDispatch,
    op_name: &str,
    response: &Option<holon_api::Value>,
) {
    let Some((block, offset)) = structural_focus_target(op_name, response) else {
        return;
    };
    let mut gone: Option<EntityUri> = None;
    loop {
        let line = {
            // Held over both writes: a move by the person counts itself first,
            // so it comes either before the check or after the writes.
            let mut order = focus.order.lock().unwrap();
            let superseded =
                order.person_moves != focus.person_moves || order.answered > focus.sent;
            let line = focus.focused_block.get_cloned();
            if !superseded || (gone.is_some() && gone == line) {
                order.answered = order.answered.max(focus.sent);
                seat_structural_focus(focus, block, offset);
                return;
            }
            line.filter(|line| !order.unborn.contains(line))
        };
        // A creation slot and a row of another entity are no stored blocks.
        let line = match crate::row_origin::Caret::from_focus(line.as_ref()) {
            crate::row_origin::Caret::Block(line) if line.is_block() => line,
            _ => break,
        };
        match session.block_exists(&line).await {
            Ok(true) => break,
            Ok(false) => gone = Some(line),
            Err(e) => {
                disclose_op_failure(
                    session.error_tracker(),
                    &format!("the answer to {op_name} leaves the caret: is {line} still there?"),
                    &e,
                );
                return;
            }
        }
    }
    tracing::info!(%block, op_name, "the caret has moved since: the answer leaves it there");
}

fn seat_structural_focus(focus: &FocusAtDispatch, block: EntityUri, offset: usize) {
    let _focus =
        tracing::info_span!("interaction.focus_new_block", block = block.as_str()).entered();
    focus.caret_seed.set(Some((block.clone(), offset)));
    // Re-notify even when the target is ALREADY focused. A position-0
    // split's focus response names the block the caret is in (the id
    // follows the text), and the seed is applied on focus ARRIVAL — the
    // GPUI editor re-seats from `grab_focus_and_seed_caret` in its focus
    // subscription. Suppressing the duplicate notification swallowed the
    // caret move, leaving the caret at end-of-text after Enter-at-start.
    // Only `split_block` / `join_block` reach here
    // (`structural_focus_target` returns `None` for every other op), so the
    // extra notification is confined to the ops whose whole point is to
    // move the caret.
    focus.focused_block.set(Some(block));
}

/// The `UiState` mirrors a spawned navigation writes to.
struct NavFocusHandles {
    focused_block: Mutable<Option<EntityUri>>,
    main_nav: Mutable<u64>,
    main_view: Mutable<u64>,
}

/// Admit the page-chain create for a *dangling* wiki-link `target`.
fn create_page_from_link(
    session: &FrontendSession,
    target: &str,
) -> futures::future::BoxFuture<'static, Result<holon_api::OpOutcome>> {
    let create_params = [(
        "target".to_string(),
        holon_api::Value::String(target.to_string()),
    )]
    .into_iter()
    .collect();
    session.execute_operation(
        &holon_api::EntityName::new("block"),
        "create_page_from_link",
        create_params,
    )
}

/// Await the admitted `create`, then navigate `region` to the freshly-created
/// leaf page, whose id only the create op's response carries. The
/// response→nav-target decision is unit-testable via
/// [`dangling_link_nav_target`].
///
/// Navigation seats the caret in `UiState` (so value-fn providers like
/// `focus_chain` observe it) and is then persisted through the backend
/// `navigation.focus` op, exactly as `seat_caret_for_navigation` +
/// `NavigationProvider` do for an ordinary click on a resolved link.
async fn navigate_to_created_page(
    session: &Arc<FrontendSession>,
    nav: &NavFocusHandles,
    create: futures::future::BoxFuture<'static, Result<holon_api::OpOutcome>>,
    target: &str,
    region: &str,
    focus_at_click: Option<EntityUri>,
) -> Result<()> {
    let response = create
        .await
        .with_context(|| format!("create_page_from_link({target})"))?;

    let (leaf, reset_scroll) = dangling_link_nav_target(&response.response, region)
        .with_context(|| format!("create_page_from_link({target}) response"))?;

    // Last-writer guard: the page CREATE always happened (and the healed link
    // makes the next click resolve), but only navigate if no newer navigation
    // landed during the async create window — otherwise a stale task would
    // stomp the user's newer focus in both UiState and persisted nav-history.
    let focus_now = nav.focused_block.get_cloned();
    if dangling_nav_superseded(&focus_at_click, &focus_now) {
        tracing::info!(
            "dangling-link navigation superseded by newer navigation \
             (target={target}); page created, skipping focus"
        );
        return Ok(());
    }

    // Mirror the navigation into UiState before persisting it, matching the
    // synchronous click-time mirror of an ordinary `navigation.focus`.
    if focus_now.as_ref() != Some(&leaf) {
        nav.focused_block.set(Some(leaf.clone()));
    }
    if reset_scroll {
        nav.main_nav.set(nav.main_nav.get() + 1);
    }

    let nav_params = [
        (
            "region".to_string(),
            holon_api::Value::String(region.to_string()),
        ),
        (
            "block_id".to_string(),
            holon_api::Value::String(leaf.to_string()),
        ),
    ]
    .into_iter()
    .collect();
    session
        .execute_operation(
            &holon_api::EntityName::new("navigation"),
            "focus",
            nav_params,
        )
        .await
        .context("navigation.focus after create_page_from_link")?;
    if region == "main" {
        *nav.main_view.lock_mut() += 1;
    }
    Ok(())
}

/// Decide the post-create navigation target from a `create_page_from_link`
/// response. The op returns the fresh leaf-page id as `Value::String`;
/// navigation focuses that page and, for `region == "main"`, resets the
/// main-panel scroll. Any other response shape is a fail-loud contract
/// violation (the op's response type changed out from under this caller).
fn dangling_link_nav_target(
    response: &Option<holon_api::Value>,
    region: &str,
) -> Result<(EntityUri, bool)> {
    match response {
        Some(holon_api::Value::String(leaf_id)) => {
            // Operation-result ingest boundary (as in structural_focus_target).
            // ALLOW(entity_uri_from_raw): leaf page id from
            // create_page_from_link response
            let leaf = EntityUri::from_raw(leaf_id);
            Ok((leaf, region == "main"))
        }
        other => Err(anyhow::anyhow!(
            "create_page_from_link must return the leaf page id as Value::String, got: {other:?}"
        )),
    }
}

/// Whether a pending dangling-link navigation has been superseded: `true` when
/// focus moved between the click that started the async page-create and the
/// moment the create completed. A stale task must not stomp the newer focus —
/// the page create still stands, only the focus move is skipped.
fn dangling_nav_superseded(
    focus_at_click: &Option<EntityUri>,
    focus_now: &Option<EntityUri>,
) -> bool {
    focus_at_click != focus_now
}

/// Dispatch one intent through the door `engine` is currently armed for.
///
/// Outside an armed PBT run this is exactly `dispatch_intent_sync(intent)
/// .await` — the awaiting door every UI-adjacent test seam has always used.
/// When the composed keystone arms a transition kind
/// (`HOLON_PBT_SCHED_KINDS`), it becomes `dispatch_intent`, the fire-and-forget
/// door production GPUI keystroke/click handlers use, so the writes of one
/// gesture can be in flight together and the harness can order them.
///
/// The detached arm returns `Ok(())` before the operation runs: its failure is
/// surfaced by the same `op_failure_sink` + `error_tracker` path production
/// uses (`dispatch_intent`'s `Err` arm), and observed by the keystone's
/// `inv-no-observed-errors` — not swallowed.
pub async fn dispatch_intent_through_armed_door(
    engine: &Arc<ReactiveEngine>,
    intent: crate::operations::OperationIntent,
) -> Result<()> {
    if engine.ui_state().detached_dispatch() {
        let services: &dyn BuilderServices = engine.as_ref();
        services.dispatch_intent(intent);
        return Ok(());
    }
    engine.dispatch_intent_sync(intent).await
}

/// Dispatch `intents` as ONE ordered fire-and-forget chain: every intent is
/// admitted at the call, then a single spawned task awaits each in sequence,
/// aborting on the first failure (loudly — the remaining intents must not run
/// against state the failed one was supposed to establish).
///
/// This is the dispatch primitive for "structural ops are commit points"
/// (docs/Architecture/UI.md): an editor flushing pending text before a
/// split/join MUST order the flush before the structural op. UI callers (GPUI
/// handlers) stay non-blocking — the chain runs on the services' runtime.
pub fn dispatch_intent_chain(
    services: &Arc<dyn BuilderServices>,
    intents: Vec<crate::operations::OperationIntent>,
) {
    let open = services.dispatch_journal().map(|j| j.open_chain());
    let runs: Vec<_> = intents
        .into_iter()
        .map(|intent| {
            let entity_name = intent.entity_name.clone();
            let op_name = intent.op_name.clone();
            (entity_name, op_name, services.dispatch_intent_sync(intent))
        })
        .collect();
    let owed = services
        .ui_watermark()
        .map(|w| w.register_check("dispatch chain".to_string(), || true));
    let services = services.clone();
    services.clone().runtime_handle().spawn(async move {
        let _open = open;
        let _owed = owed;
        for (entity_name, op_name, run) in runs {
            if let Err(e) = run.await {
                services.surface_op_failure(entity_name.as_str(), &op_name, &e);
                return;
            }
        }
    });
}

/// Pure ViewModel construction: render expression + data rows + services →
/// ViewModel tree.
///
/// Thin free-function wrapper that forwards to
/// `services.interpret_with_source`. Retained so external callers (PBT
/// reference model, widget gallery, tests) can keep their existing call-site
/// shape.
#[tracing::instrument(level = "debug", skip_all)]
pub fn interpret_pure(
    expr: &RenderExpr,
    rows: &[Arc<DataRow>],
    services: &dyn BuilderServices,
) -> ReactiveViewModel {
    let ctx = RenderContext {
        data_rows: rows.to_vec().into(),
        ..Default::default()
    }
    .with_optional_space(services.viewport_snapshot());
    services.interpret(expr, &ctx)
}

/// Build the default interpret function for the ReactiveEngine.
///
/// Uses a `OnceLock<Arc<dyn BuilderServices>>` to break the circular
/// dependency: engine needs interpret_fn, interpret_fn needs services, services
/// IS the engine. The services are set after engine construction.
///
/// Shared by all frontends (GPUI, PBT, etc.) — the shadow interpreter is
/// platform-agnostic and produces `ReactiveViewModel`, not UI widgets.
pub fn make_interpret_fn(
    services_slot: Arc<std::sync::OnceLock<Arc<dyn BuilderServices>>>,
) -> impl Fn(&RenderExpr, &[Arc<DataRow>]) -> ReactiveViewModel + Send + Sync {
    move |expr, rows| {
        let services = services_slot
            .get()
            .expect("BuilderServices not yet initialized")
            .clone();
        interpret_pure(expr, rows, &*services)
    }
}

// ── LiveBlock ───────────────────────────────────────────────────────────

/// A live watched block with per-row collection reactivity.
///
/// `tree` is the current `ReactiveViewModel`. Collection children within
/// it have `MutableVec`s that are updated in-place by background tasks
/// when individual rows change. `structural_changes` emits only when the
/// render expression changes — requiring a full rebuild (get a new
/// `LiveBlock`).
pub struct LiveBlock {
    pub tree: ReactiveViewModel,
    /// Emits a new tree when the render expression changes (structural
    /// rebuild). Data-only changes do NOT emit — they update the existing
    /// tree in-place.
    pub structural_changes: Pin<Box<dyn futures::Stream<Item = ReactiveViewModel> + Send>>,
    /// RAII pin on the underlying watcher — dropping it (with the LiveBlock,
    /// or after `take()`ing it out) releases the engine's watcher when this
    /// was the last consumer. `None` only for stub/test constructors that
    /// don't own a real engine watcher (e.g. layout-testing fixtures).
    pub watch_guard: Option<WatchGuard>,
    /// Ends when the watched query has delivered its rows or its error. Until
    /// then `tree` holds no rows, which is not an empty result. `None`: there
    /// is nothing to wait for.
    pub first_delivery: Option<Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use holon_api::Value;

    use super::*;

    /// A tick given twice hides the second change from a view that noted the
    /// first. No generator: the input is the order of two threads.
    #[test]
    fn the_clock_of_the_view_changes_never_goes_back() {
        const EACH: u64 = 100_000;
        let changes = ViewChanges::default();
        std::thread::scope(|threads| {
            threads.spawn(|| (0..EACH).for_each(|_| changes.changed(ViewInput::WindowSize)));
            threads.spawn(|| (0..EACH).for_each(|_| changes.look_again()));
        });
        assert_eq!(changes.now(), 2 * EACH);
    }

    fn focus_intent(op: &str, id: &str) -> crate::operations::OperationIntent {
        let mut params = HashMap::new();
        params.insert("id".to_string(), Value::String(id.to_string()));
        crate::operations::OperationIntent::new("block".into(), op.to_string(), params)
    }

    struct RefusingTier;

    #[async_trait::async_trait]
    impl holon_core::WriteTierAuthority for RefusingTier {
        fn any_read_only_documents(&self) -> bool {
            true
        }
        fn refusal_for(&self, _: &str) -> holon_core::Result<Option<holon_core::EditRefused>> {
            Ok(Some(holon_core::EditRefused::ReadOnlyFormat {
                format: "cooklang".into(),
                path: std::path::PathBuf::from("/vault/Pancakes.cook"),
            }))
        }
        async fn adopt_sync_import(&self, _: &str, _: &str) -> holon_core::Result<bool> {
            Ok(false)
        }
        fn disclose(&self, refusal: &holon_core::EditRefused) {
            panic!("asking where the caret goes disclosed {refusal}");
        }
    }

    #[test]
    fn navigation_into_an_empty_read_only_page_seats_no_caret() {
        let page = EntityUri::block("recipe-page");
        assert_eq!(navigation_caret_target(None, &page, &RefusingTier), None);
        let step = EntityUri::block("step-1");
        assert_eq!(
            navigation_caret_target(Some(step.clone()), &page, &RefusingTier),
            Some(step),
            "a read-only page's existing rows still take the caret"
        );
        assert!(
            navigation_caret_target(None, &page, &holon_core::NoReadOnlyDocuments)
                .is_some_and(|slot| crate::row_origin::RowOrigin::from_id(slot.as_str())
                    .is_creation_placeholder()),
            "an empty writable page seats the caret on its creation slot"
        );
    }

    #[test]
    fn regeneration_initial_snapshot_drops_rows_the_new_query_no_longer_returns() {
        use holon_api::streaming::Batch;
        use holon_api::streaming::BatchMetadata;
        use holon_api::streaming::Change;
        use holon_api::streaming::ChangeOrigin;
        use holon_api::streaming::UiEvent;
        use holon_api::streaming::WithMetadata;

        fn row(id: &str, content: &str) -> HashMap<String, Value> {
            HashMap::from([
                ("id".to_string(), Value::String(id.to_string())),
                ("content".to_string(), Value::String(content.to_string())),
            ])
        }
        fn data_event(generation: u64, rows: Vec<HashMap<String, Value>>) -> UiEvent {
            UiEvent::Data {
                batch: WithMetadata {
                    inner: Batch {
                        items: rows
                            .into_iter()
                            .map(|data| Change::Created {
                                data,
                                origin: ChangeOrigin::Local {
                                    operation_id: None,
                                    trace_id: None,
                                },
                            })
                            .collect(),
                    },
                    metadata: BatchMetadata {
                        relation_name: "t".into(),
                        trace_context: None,
                        linked_contexts: Vec::new(),
                        sync_token: None,
                        seq: 0,
                        degraded: None,
                    },
                },
                generation,
                seq: 0,
            }
        }
        fn structure_event(generation: u64) -> UiEvent {
            UiEvent::Structure {
                render_expr: RenderExpr::Literal {
                    value: holon_api::Value::String(format!("expr-{generation}")),
                },
                candidates: Vec::new(),
                generation,
                seq: 0,
            }
        }
        fn ids(rqr: &ReactiveRenderedRows) -> Vec<String> {
            let (_, rows) = rqr.snapshot();
            let mut v: Vec<String> = rows
                .iter()
                .filter_map(|r| r.get("id").and_then(|x| x.as_string()).map(String::from))
                .collect();
            v.sort();
            v
        }

        let rqr = ReactiveRenderedRows::new();
        // Generation 1: query returns A + B.
        rqr.apply_event(structure_event(1));
        rqr.apply_event(data_event(
            1,
            vec![row("block:a", "1"), row("block:b", "1")],
        ));
        assert_eq!(ids(&rqr), vec!["block:a", "block:b"]);

        // Generation 2 (query changed, e.g. layout swap): snapshot returns B +
        // C. A must be dropped — it would otherwise live on as a ghost row.
        rqr.apply_event(structure_event(2));
        rqr.apply_event(data_event(
            2,
            vec![row("block:b", "2"), row("block:c", "2")],
        ));
        assert_eq!(ids(&rqr), vec!["block:b", "block:c"]);

        // A second Data batch in the SAME generation is an incremental CDC
        // delta, NOT a snapshot — it must not drop unmentioned rows.
        rqr.apply_event(data_event(2, vec![row("block:d", "2")]));
        assert_eq!(ids(&rqr), vec!["block:b", "block:c", "block:d"]);

        // Stale-generation data is still discarded.
        rqr.apply_event(data_event(1, vec![row("block:z", "stale")]));
        assert_eq!(ids(&rqr), vec!["block:b", "block:c", "block:d"]);
    }

    /// The degraded-mode disclosure (render-unblock for the Now.org anti-join
    /// bug) must COEXIST with rows — unlike `error`, which replaces content.
    /// This is the headless-observable surface a live_query served by eager
    /// re-execution sets so the render can show rows AND a banner.
    #[test]
    fn degraded_disclosure_coexists_with_rows_and_is_observable() {
        use holon_api::streaming::Batch;
        use holon_api::streaming::BatchMetadata;
        use holon_api::streaming::Change;
        use holon_api::streaming::ChangeOrigin;
        use holon_api::streaming::UiEvent;
        use holon_api::streaming::WithMetadata;

        let rqr = ReactiveRenderedRows::new();
        assert_eq!(rqr.degraded(), None, "a fresh query is not degraded");

        // Rows arrive (as they do on the eager path's initial snapshot).
        rqr.apply_event(UiEvent::Structure {
            render_expr: RenderExpr::Literal {
                value: Value::String("expr".into()),
            },
            candidates: Vec::new(),
            generation: 1,
            seq: 0,
        });
        rqr.apply_event(UiEvent::Data {
            batch: WithMetadata {
                inner: Batch {
                    items: vec![Change::Created {
                        data: HashMap::from([("id".to_string(), Value::String("block:r0".into()))]),
                        origin: ChangeOrigin::Local {
                            operation_id: None,
                            trace_id: None,
                        },
                    }],
                },
                metadata: BatchMetadata {
                    relation_name: "t".into(),
                    trace_context: None,
                    linked_contexts: Vec::new(),
                    sync_token: None,
                    seq: 0,
                    degraded: None,
                },
            },
            generation: 1,
            seq: 0,
        });

        rqr.set_degraded("served by re-execution (correlated NOT EXISTS)");

        let (_, rows) = rqr.snapshot();
        assert_eq!(rows.len(), 1, "degraded mode must not drop the served rows");
        assert!(
            rqr.degraded().is_some_and(|d| d.contains("re-execution")),
            "the degraded disclosure must be observable alongside the rows"
        );
        assert_eq!(
            rqr.error(),
            None,
            "degraded mode is NOT an error state — rows are correct, only maintenance is degraded"
        );

        // The disclosure must REACH THE RENDERED TREE — the emitted view model
        // (what `describe_ui` and the platform renderers read) carries a
        // `degraded_disclosure` prop. Without this the field is a dead Mutable.
        use futures::StreamExt;
        use futures_signals::signal::SignalExt;
        let interpret = Arc::new(|_: &RenderExpr, _: &[Arc<DataRow>]| {
            ReactiveViewModel::from_widget("table", std::collections::HashMap::new())
        });
        let vm = futures::executor::block_on(rqr.reactive_signal(interpret).to_stream().next())
            .expect("reactive signal emits a view model");
        let note = vm
            .props
            .lock_ref()
            .get("degraded_disclosure")
            .and_then(|v| v.as_string().map(str::to_string));
        assert!(
            note.as_deref().is_some_and(|d| d.contains("re-execution")),
            "emitted view model must carry the degraded_disclosure prop; got {note:?}"
        );

        // A non-degraded query's view model must NOT carry the prop.
        let plain = ReactiveRenderedRows::new();
        let interpret2 = Arc::new(|_: &RenderExpr, _: &[Arc<DataRow>]| {
            ReactiveViewModel::from_widget("table", std::collections::HashMap::new())
        });
        let vm2 = futures::executor::block_on(plain.reactive_signal(interpret2).to_stream().next())
            .expect("reactive signal emits");
        assert!(
            !vm2.props.lock_ref().contains_key("degraded_disclosure"),
            "a maintainable query must not be annotated as degraded"
        );
    }

    /// Regression (dogfood 2026-07-10, crash chain: focus `block:journals` →
    /// render the journals day-list collection): a Created row that carries NO
    /// entity-shaped `id` (the day-list `SELECT date('now') AS name` row
    /// `{_rowid:1, name:2026-07-10}`) used to hit
    /// `data_row_entity_uri(..).expect("Created event must have 'id' column")`
    /// and PANIC the tokio render worker (`reactive.rs:485`), taking down the
    /// page. It must now degrade: keyed on `_rowid` under a `degraded:` scheme,
    /// stored and rendered (mirroring the profile resolver's visible degrade),
    /// and it must survive the first-batch `retain_keys` sweep.
    #[test]
    fn id_less_created_row_degrades_instead_of_panicking_the_worker() {
        use holon_api::streaming::Batch;
        use holon_api::streaming::BatchMetadata;
        use holon_api::streaming::Change;
        use holon_api::streaming::ChangeOrigin;
        use holon_api::streaming::UiEvent;
        use holon_api::streaming::WithMetadata;

        let rqr = ReactiveRenderedRows::new();
        rqr.apply_event(UiEvent::Structure {
            render_expr: RenderExpr::Literal {
                value: Value::String("day-list".into()),
            },
            candidates: Vec::new(),
            generation: 1,
            seq: 0,
        });

        // The exact id-less row from the crash log.
        let id_less: DataRow = HashMap::from([
            ("_rowid".to_string(), Value::Integer(1)),
            ("name".to_string(), Value::String("2026-07-10".to_string())),
        ]);
        rqr.apply_event(UiEvent::Data {
            batch: WithMetadata {
                inner: Batch {
                    items: vec![Change::Created {
                        data: id_less,
                        origin: ChangeOrigin::Local {
                            operation_id: None,
                            trace_id: None,
                        },
                    }],
                },
                metadata: BatchMetadata {
                    relation_name: "journals".into(),
                    trace_context: None,
                    linked_contexts: Vec::new(),
                    sync_token: None,
                    seq: 0,
                    degraded: None,
                },
            },
            generation: 1,
            seq: 0,
        });

        // No panic, and the degraded row is retained (survives the first-batch
        // retain sweep) and still carries its content for display.
        let (_, rows) = rqr.snapshot();
        assert_eq!(rows.len(), 1, "id-less row must be stored, not dropped");
        assert_eq!(
            rows[0].get("name").and_then(|v| v.as_string()),
            Some("2026-07-10"),
            "degraded row must keep its content for visible rendering",
        );
    }

    #[test]
    fn structural_focus_target_parses_split_join_response() {
        let resp = Some(Value::Object(HashMap::from([
            ("block_id".to_string(), Value::String("block:abc".into())),
            ("cursor_offset".to_string(), Value::Integer(7)),
        ])));
        let (uri, off) = structural_focus_target("split_block", &resp).expect("parses");
        assert_eq!(uri, EntityUri::block("abc"));
        assert_eq!(off, 7);
        // Non-structural ops are ignored.
        assert!(structural_focus_target("set_field", &resp).is_none());
        // Negative offsets clamp to 0 (never panics on `as usize`).
        let neg = Some(Value::Object(HashMap::from([
            ("block_id".to_string(), Value::String("block:x".into())),
            ("cursor_offset".to_string(), Value::Integer(-3)),
        ])));
        assert_eq!(structural_focus_target("join_block", &neg).unwrap().1, 0);
    }

    #[test]
    fn caret_seed_peek_is_non_destructive_and_aged_by_set_focus() {
        let ui = UiState::new();
        let a = EntityUri::block("a");
        let b = EntityUri::block("b");
        ui.set_focus_with_caret_placed(a.clone(), 5, CaretPlacement::Seating);
        // Peek twice: same answer both times (non-destructive).
        assert_eq!(ui.peek_caret_seed(&a), Some(5));
        assert_eq!(ui.peek_caret_seed(&a), Some(5));
        // Re-focusing the same block keeps the seed.
        ui.set_focus(Some(a.clone()));
        assert_eq!(ui.peek_caret_seed(&a), Some(5));
        // Focusing a different block ages the seed out.
        ui.set_focus(Some(b.clone()));
        assert_eq!(ui.peek_caret_seed(&a), None);
        assert_eq!(ui.peek_caret_seed(&b), None);
    }

    /// Regression (BugFunnel 2026-07-11 row 80): the click-places-caret
    /// contract broke after a split→join sequence. The structural op armed a
    /// one-shot caret seed (split → 0, join → boundary); the mounting editor
    /// applied it, but the seed was NEVER consumed — it lingered in
    /// `pending_caret_seed`, aged only by a focus MOVE to a *different* block.
    /// After a "failed click elsewhere" (window blur without a focused-block
    /// change) the seed stayed armed for the same block, and the next click on
    /// it re-applied the stale offset (0 after an undone/redone split), yanking
    /// the caret to 0 so typing PREPENDED.
    ///
    /// `consume_caret_seed` makes the seed strictly single-use: once the mount
    /// applies it, `peek` returns `None` even while focus stays put, so a later
    /// click derives its caret from the current buffer (click position / end),
    /// never the stale op-follow-up offset. This models the exact sequence GPUI
    /// `grab_focus_and_seed_caret` drives at the seed-lifecycle seam (the caret
    /// APPLY itself needs a GPUI window; the lifecycle is the bug).
    fn focus_intent_on(block_id: &str) -> crate::operations::OperationIntent {
        crate::operations::OperationIntent::new(
            holon_api::EntityName::new("navigation"),
            "focus".to_string(),
            HashMap::from([(
                "block_id".to_string(),
                holon_api::Value::String(block_id.to_string()),
            )]),
        )
    }

    /// A `navigation.focus` aimed at a creation affordance must never reach the
    /// backend: the affordance has no row, so the op would look up an id that
    /// does not exist. It is diverted into a birth instead.
    #[test]
    fn focusing_a_creation_affordance_is_diverted_from_navigation() {
        let intent = focus_intent_on("block:__virtual:page-1");
        assert_eq!(
            affordance_focus_target(&intent),
            Some("block:__virtual:page-1".to_string()),
            "focus on an affordance must be recognised as a birth, not a navigation"
        );
    }

    /// ... and an ordinary focus is left completely alone.
    #[test]
    fn focusing_a_real_block_is_an_ordinary_navigation() {
        assert_eq!(
            affordance_focus_target(&focus_intent_on("block:page-1")),
            None
        );
    }

    /// The diversion keys on the OP, not merely on the id: an affordance id
    /// arriving in some other operation is not silently turned into a create.
    #[test]
    fn only_navigation_focus_is_diverted() {
        let mut delete = focus_intent_on("block:__virtual:page-1");
        delete.op_name = "close".to_string();
        assert_eq!(affordance_focus_target(&delete), None);
    }

    #[test]
    fn caret_seed_is_single_use_so_a_later_click_is_not_yanked() {
        let ui = UiState::new();
        let a = EntityUri::block("a");
        let b = EntityUri::block("b");

        // split(a) → new block b focused, seed (b, 0).
        ui.set_focus_with_caret_placed(b.clone(), 0, CaretPlacement::Seating);
        assert_eq!(ui.peek_caret_seed(&b), Some(0));

        // join(b) → merges back into a at the join boundary; seed (a, 5).
        ui.set_focus_with_caret_placed(a.clone(), 5, CaretPlacement::Seating);
        assert_eq!(ui.peek_caret_seed(&a), Some(5));
        // The split's (b, 0) seed was overwritten by the join, not left behind.
        assert_eq!(ui.peek_caret_seed(&b), None);

        // The merged editor mounts / gains focus and APPLIES the seed once.
        // The mount consumes it — this is the fix.
        assert_eq!(ui.peek_caret_seed(&a), Some(5));
        ui.consume_caret_seed(&a);

        // "Failed click elsewhere": window focus leaves the editor but the
        // focused-block signal stays on `a` (no `set_focus`), so the OLD aging
        // path would NOT have cleared the seed. With single-use consumption it
        // is already gone.
        assert_eq!(ui.focused_block(), Some(a.clone()));
        assert_eq!(
            ui.peek_caret_seed(&a),
            None,
            "consumed seed must not survive to be re-applied on a re-click"
        );

        // Subsequent fresh click on `a`: the editor sees no seed and derives
        // the caret from the click / buffer end — no yank to 0, no prepend.
        ui.set_focus(Some(a.clone()));
        assert_eq!(ui.peek_caret_seed(&a), None);
    }

    /// Consuming a seed armed for one block must not clear a seed armed for
    /// another — each block's mount consumes only its own.
    #[test]
    fn consume_caret_seed_is_scoped_to_its_block() {
        let ui = UiState::new();
        let a = EntityUri::block("a");
        let b = EntityUri::block("b");
        ui.set_focus_with_caret_placed(a.clone(), 3, CaretPlacement::Seating);
        // A no-op for a block that doesn't own the seed.
        ui.consume_caret_seed(&b);
        assert_eq!(ui.peek_caret_seed(&a), Some(3));
        // Consuming the owner clears it.
        ui.consume_caret_seed(&a);
        assert_eq!(ui.peek_caret_seed(&a), None);
    }

    /// `session.undo()` is a DB round trip: the press and the arming are tens
    /// of milliseconds apart, and a keystroke can land in between. That
    /// keystroke is already committed, and the buffer holding it is the
    /// authority — arming a re-seed for it makes the next render `set_value`
    /// the pre-keystroke text over it and re-baseline the view model, so the
    /// following keystroke commits the reverted buffer. Losing committed user
    /// text is strictly worse than leaving a stale buffer, so a raced gesture
    /// must not arm at all.
    #[test]
    fn a_keystroke_racing_the_undo_round_trip_disarms_the_reseed() {
        let ui = UiState::new();
        let a = EntityUri::block("sql-row");
        ui.set_focus(Some(a.clone()));
        let mut vm = sql_mode_editor("sql-row", "orig");
        assert!(!vm.has_cell(), "fixture must exercise the SqlOnly arm");

        let gesture = ui.authority_reseed_handle().capture();
        // The user types into the focused row while the replay is in flight.
        // The editor commits the keystroke and clears any armed re-seed.
        ui.consume_authority_reseed(&a);
        vm.apply_local_edit("origx")
            .expect("SqlOnly keystroke commits through set_field");

        // Only now does the oneshot resolve `Applied`.
        assert_eq!(gesture.arm("undo"), ReseedArm::LocalEditRaced);
        assert!(
            !ui.authority_reseed_armed(&a),
            "a re-seed armed after a racing keystroke clobbers committed text",
        );
    }

    /// An in-memory text-rich cell, the Loro arm's stand-in: `apply_text_op`
    /// mutates a shared `String`, so a cell-mode keystroke commits through the
    /// CRDT writer exactly as it does with Loro attached.
    fn in_memory_text_cell(seed: &str) -> holon_core::cell::Cell<String> {
        use std::sync::Arc;
        use std::sync::Mutex;

        use holon_core::cell::CellBacking;
        use holon_core::cell::CursorAnchor;
        use holon_core::cell::CursorBias;
        use holon_core::cell::TextCellBacking;
        use holon_core::cell::TextDelta;
        use holon_core::cell::TextOp;

        struct InMemoryText(Mutex<String>);

        impl CellBacking<String> for InMemoryText {
            fn current(&self) -> String {
                self.0.lock().unwrap().clone()
            }
            fn signal(&self) -> futures::stream::BoxStream<'static, String> {
                Box::pin(futures::stream::empty())
            }
            fn apply_replace(
                &self,
                v: String,
            ) -> futures::future::BoxFuture<'static, anyhow::Result<()>> {
                *self.0.lock().unwrap() = v;
                Box::pin(async { Ok(()) })
            }
            fn as_text_backing(&self) -> Option<&dyn TextCellBacking> {
                Some(self)
            }
        }

        impl TextCellBacking for InMemoryText {
            fn apply_text_op(&self, op: TextOp) -> anyhow::Result<()> {
                let mut text = self.0.lock().unwrap();
                let mut chars: Vec<char> = text.chars().collect();
                match op {
                    TextOp::Insert {
                        pos_codepoint,
                        text: inserted,
                    } => {
                        let tail = chars.split_off(pos_codepoint);
                        chars.extend(inserted.chars());
                        chars.extend(tail);
                    }
                    TextOp::Delete {
                        pos_codepoint,
                        len_codepoint,
                    } => {
                        chars.drain(pos_codepoint..pos_codepoint + len_codepoint);
                    }
                }
                *text = chars.into_iter().collect();
                Ok(())
            }
            fn anchor_cursor(&self, char_offset: usize, bias: CursorBias) -> CursorAnchor {
                CursorAnchor::new(Box::new(char_offset), bias)
            }
            fn resolve_cursor(&self, anchor: &CursorAnchor) -> usize {
                *anchor.inner.downcast_ref::<usize>().expect("offset anchor")
            }
            fn remote_deltas(&self) -> futures::stream::BoxStream<'static, TextDelta> {
                Box::pin(futures::stream::empty())
            }
        }

        holon_core::cell::Cell::from_backing(
            Arc::new(InMemoryText(Mutex::new(seed.to_string()))) as Arc<dyn CellBacking<String>>
        )
    }

    /// A view model editing `row`, in the no-cell (SqlOnly) arm.
    fn sql_mode_editor(row: &str, seed: &str) -> crate::editor_view_model::EditorViewModel {
        let id = EntityUri::block(row);
        let context = HashMap::from([("id".into(), Value::String(id.as_str().into()))]);
        crate::editor_view_model::EditorViewModel::new(
            Vec::new(),
            Vec::new(),
            context,
            "content".into(),
            seed.into(),
        )
    }

    /// The same view model in the CELL arm — the mode the shipped Loro wiring
    /// puts every editor in.
    fn cell_mode_editor(row: &str, seed: &str) -> crate::editor_view_model::EditorViewModel {
        let mut vm = sql_mode_editor(row, seed);
        vm.attach_cell(in_memory_text_cell(seed));
        vm
    }

    /// The same race, driven through the REAL keystroke sink of a CELL-mode
    /// editor. The guard must hold in the arm the shipped Loro wiring selects,
    /// where the keystroke commits through the CRDT and never touches the SQL
    /// write path — a guard that reads a SQL-only side effect is inert exactly
    /// where the clobber destroys committed CRDT text.
    #[test]
    fn a_cell_mode_keystroke_racing_the_undo_round_trip_disarms_the_reseed() {
        let ui = UiState::new();
        let a = EntityUri::block("cell-row");
        ui.set_focus(Some(a.clone()));
        let mut vm = cell_mode_editor("cell-row", "orig");
        assert!(
            vm.has_cell(),
            "fixture must exercise the cell arm, not degrade to SqlOnly",
        );

        let gesture = ui.authority_reseed_handle().capture();
        // The user types into the focused row while the replay is in flight.
        ui.consume_authority_reseed(&a);
        vm.apply_local_edit("origx")
            .expect("cell-mode keystroke commits through the CRDT");
        assert_eq!(vm.buffer(), "origx");

        assert_eq!(gesture.arm("undo"), ReseedArm::LocalEditRaced);
        assert!(
            !ui.authority_reseed_armed(&a),
            "a re-seed armed after a racing keystroke clobbers committed text",
        );
    }

    /// The undisturbed gesture must still arm — the refusals above are not
    /// allowed to disable the fix they guard.
    #[test]
    fn an_undisturbed_undo_gesture_reseeds_the_row_it_captured() {
        let ui = UiState::new();
        let a = EntityUri::block("undisturbed-row");
        ui.set_focus(Some(a.clone()));
        let gesture = ui.authority_reseed_handle().capture();
        assert_eq!(gesture.arm("undo"), ReseedArm::Armed);
        assert!(ui.authority_reseed_armed(&a));
    }

    /// Focus read at RESOLUTION time names whatever row focus happens to sit
    /// on, not the row the replay rewrote. A gesture whose focus moved during
    /// the round trip must not arm the new row: that row was never undone, and
    /// a re-seed on it is the same clobber under a different name.
    #[test]
    fn focus_moving_during_the_undo_round_trip_disarms_the_reseed() {
        let ui = UiState::new();
        let a = EntityUri::block("moved-from-row");
        let b = EntityUri::block("moved-to-row");
        ui.set_focus(Some(a.clone()));
        let gesture = ui.authority_reseed_handle().capture();
        ui.set_focus(Some(b.clone()));
        assert_eq!(gesture.arm("undo"), ReseedArm::FocusMoved);
        assert!(
            !ui.authority_reseed_armed(&b),
            "the token must never land on a row the replay did not rewrite",
        );
        assert!(
            !ui.authority_reseed_armed(&a),
            "an unfocused row converges through the render backstop",
        );
    }

    /// Dogfood finding F1's ENABLING defect: two of the four outcomes used to
    /// emit nothing at all (`Armed` and `NoTargetRow`), so a live session could
    /// not tell "the re-seed refused" from "the re-seed never ran". The enum
    /// exists so a silently skipped re-seed is unrepresentable; disclosure is
    /// what makes that true outside the type system.
    ///
    /// Asserts the PURE classification rather than captured tracing events:
    /// this unit harness installs no subscriber, so an event assertion here
    /// would pass vacuously against an empty capture. `severity` and `Display`
    /// are total matches with no wildcard arm, so a new variant cannot be added
    /// without answering both — that is the property under test, and the
    /// call sites are covered by the windowed rung.
    #[test]
    fn every_reseed_outcome_discloses_itself() {
        let all = [
            ReseedArm::Armed,
            ReseedArm::NoTargetRow,
            ReseedArm::LocalEditRaced,
            ReseedArm::FocusMoved,
        ];

        let mut texts: Vec<String> = all.iter().map(|o| o.to_string()).collect();
        for (outcome, text) in all.iter().zip(texts.iter()) {
            assert!(
                text.len() > 20,
                "{outcome:?} discloses {text:?} — too terse to explain the outcome to a reader \
                 of a live log",
            );
        }
        let distinct = {
            texts.sort();
            texts.dedup();
            texts.len()
        };
        assert_eq!(
            distinct,
            all.len(),
            "two outcomes share disclosure text, so a log line cannot identify which one fired",
        );

        // The severity split IS the finding: an outcome after which nothing
        // converges the row must be a warning, because the editor is now
        // holding a buffer the store disagrees with.
        assert_eq!(ReseedArm::NoTargetRow.severity(), ReseedSeverity::Warn);
        assert_eq!(ReseedArm::LocalEditRaced.severity(), ReseedSeverity::Warn);
        // Armed re-seeds on the next render; FocusMoved re-enables the render
        // backstop (it only skips a FOCUSED editor). Both are owed to a channel
        // that will run, so neither is a warning.
        assert_eq!(ReseedArm::Armed.severity(), ReseedSeverity::Informational);
        assert_eq!(
            ReseedArm::FocusMoved.severity(),
            ReseedSeverity::Informational
        );
    }

    #[test]
    fn delete_decision_must_not_clear_focus_before_the_op_runs() {
        // The pre-op decision must NOT mutate focus. A fail-closed (refused)
        // non-leaf delete leaves the block in place, so clearing focus
        // optimistically would orphan the caret on a block that still exists.
        // (RED against base: the old `maybe_clear_focus_on_delete` cleared
        // synchronously here — see red_delete_… run in the fix report.)
        let ui = UiState::new();
        let a = EntityUri::block("a");
        ui.set_focus(Some(a.clone()));
        let target = focus_clear_on_delete_target(&ui, &focus_intent("delete", "block:a"));
        assert_eq!(
            target,
            Some(a.clone()),
            "the decision must identify the focused block as the clear target",
        );
        assert_eq!(
            ui.focused_block(),
            Some(a.clone()),
            "focus must survive the delete DECISION; cleared only on op success",
        );
    }

    #[test]
    fn focus_clear_on_delete_target_only_targets_the_focused_block() {
        let ui = UiState::new();
        let a = EntityUri::block("a");
        ui.set_focus(Some(a.clone()));
        // Deleting a different block is not a clear target.
        assert_eq!(
            focus_clear_on_delete_target(&ui, &focus_intent("delete", "block:b")),
            None,
        );
        // A non-delete op is never a clear target.
        assert_eq!(
            focus_clear_on_delete_target(&ui, &focus_intent("set_field", "block:a")),
            None,
        );
        // The explicit destructive-delete variants also target the focused
        // block.
        for op in ["delete", "delete_subtree", "delete_keep_children"] {
            assert_eq!(
                focus_clear_on_delete_target(&ui, &focus_intent(op, "block:a")),
                Some(a.clone()),
                "{op} deletes its target, so a focus on it must be cleared on success",
            );
        }
        // Decision never mutates focus.
        assert_eq!(ui.focused_block(), Some(a.clone()));
    }

    #[test]
    fn clear_focus_after_delete_clears_on_success_and_respects_a_moved_focus() {
        let a = EntityUri::block("a");
        let b = EntityUri::block("b");
        // A successful delete of the focused block clears focus.
        let handle = Mutable::new(Some(a.clone()));
        clear_focus_after_delete(&handle, &a);
        assert_eq!(handle.get_cloned(), None);
        // A concurrent focus move off the target wins: the stale clear is a
        // no-op.
        let handle = Mutable::new(Some(b.clone()));
        clear_focus_after_delete(&handle, &a);
        assert_eq!(handle.get_cloned(), Some(b));
    }

    #[test]
    fn op_failure_routes_verbatim_message_to_the_command_failed_sink() {
        use holon_core::PublishErrorTracker;
        // The fail-closed non-leaf delete's error names the alternative ops; it
        // must reach the user verbatim, not just the log (a dropped error would
        // read as success because the UI already reflects the gesture).
        let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_captured = captured.clone();
        let sink: Arc<dyn Fn(String) + Send + Sync> =
            Arc::new(move |m| sink_captured.lock().unwrap().push(m));

        let tracker = PublishErrorTracker::new();
        let err = anyhow::anyhow!(
            "delete: block block:a has 2 child(ren); refusing to cascade. Use \
             `delete_subtree` to delete the whole subtree, or \
             `delete_keep_children` to reparent the children first."
        );
        surface_op_failure(&tracker, &Some(sink), "block", "delete", &err);

        // Additive monitoring seam preserved.
        assert_eq!(tracker.errors(), 1);
        let msgs = captured.lock().unwrap();
        assert_eq!(msgs.len(), 1, "exactly one CommandFailed surface");
        assert!(
            msgs[0].contains("delete_subtree") && msgs[0].contains("delete_keep_children"),
            "the verbatim alternative-op guidance must reach the user: {}",
            msgs[0],
        );
    }

    #[test]
    fn op_failure_without_a_sink_still_records_but_surfaces_nothing() {
        use holon_core::PublishErrorTracker;
        // Headless/test paths install no sink: the monitoring seam still fires,
        // and nothing panics on the absent surface.
        let tracker = PublishErrorTracker::new();
        let err = anyhow::anyhow!("boom");
        surface_op_failure(&tracker, &None, "block", "indent", &err);
        assert_eq!(tracker.errors(), 1);
    }

    #[test]
    fn ui_state_op_failure_sink_round_trips() {
        let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_captured = captured.clone();
        let ui = UiState::new();
        // No sink installed → handle is None.
        assert!(ui.op_failure_sink_handle().is_none());
        ui.set_op_failure_sink(Arc::new(move |m| sink_captured.lock().unwrap().push(m)));
        let handle = ui.op_failure_sink_handle().expect("sink installed");
        handle("surfaced".to_string());
        assert_eq!(captured.lock().unwrap().as_slice(), ["surfaced"]);
    }

    /// Build a `navigation.focus` intent targeting `region` at page `block_id`.
    fn nav_focus_intent(region: &str, block_id: &str) -> crate::operations::OperationIntent {
        let mut params = HashMap::new();
        params.insert("region".to_string(), Value::String(region.to_string()));
        params.insert("block_id".to_string(), Value::String(block_id.to_string()));
        crate::operations::OperationIntent::new("navigation".into(), "focus".to_string(), params)
    }

    /// The real navigation wiring must start the end-to-end latency clock:
    /// driving a `navigation.focus` intent through
    /// `seat_caret_for_navigation` (the path both `dispatch_intent` and
    /// `dispatch_intent_sync` take) must enroll a `navigate` interaction
    /// for the focused `block_id` in the process-global `latency_e2e`
    /// registry. A unique target keeps this hermetic under the parallel
    /// runner. Guards against a regression where nav ops carry `block_id`
    /// (not `id`) and so slip past the clock.
    #[test]
    fn navigation_focus_starts_latency_clock() {
        let ui = UiState::new();
        let target = "block:nav-latency-clock-probe";
        let _ = seat_caret_for_navigation(&ui, &nav_focus_intent("main", target));
        assert!(
            holon_api::latency_e2e::pending_targets()
                .iter()
                .any(|t| t == target),
            "navigation.focus must enroll a latency interaction for its block_id"
        );
    }

    /// The main-panel scroll-reset signal (dogfood #5 row 146): a page
    /// navigation into the `main` region bumps `main_nav_generation`; a
    /// right-sidebar pin (region=right) leaves it alone so the main scroll is
    /// preserved. `go_home` bumps it (returns to the home page).
    #[test]
    fn main_nav_generation_bumps_only_on_main_region_navigation() {
        let ui = UiState::new();
        assert_eq!(ui.main_nav_generation(), 0);

        // Navigating a page into the main region bumps the counter.
        let dest = seat_caret_for_navigation(&ui, &nav_focus_intent("main", "block:page-a"));
        assert_eq!(ui.main_nav_generation(), 1);
        assert_eq!(
            dest.as_ref().map(EntityUri::as_str),
            Some("block:page-a"),
            "a main navigation reports its destination so the caller can seat the caret in it"
        );
        assert_eq!(
            ui.focused_block(),
            None,
            "the destination is the navigation root, never the caret: seating it here would \
             park the caret on the editor-less `page_title` row (D97.a)"
        );

        // Every subsequent main navigation advances it.
        let _ = seat_caret_for_navigation(&ui, &nav_focus_intent("main", "block:page-b"));
        assert_eq!(ui.main_nav_generation(), 2);

        // A right-sidebar pin must NOT reset the main panel's scroll.
        let pinned = seat_caret_for_navigation(&ui, &nav_focus_intent("right", "block:page-c"));
        assert_eq!(ui.main_nav_generation(), 2);
        assert_eq!(
            pinned, None,
            "a right-sidebar pin must not steal the caret from the main region"
        );

        // go_home returns to the main region's home page → bump.
        let go_home = crate::operations::OperationIntent::new(
            "navigation".into(),
            "go_home".to_string(),
            HashMap::new(),
        );
        let _ = seat_caret_for_navigation(&ui, &go_home);
        assert_eq!(ui.main_nav_generation(), 3);
    }

    /// Tab semantics (ADR-0026, risk register #1): `open_tab` shows a NEW page
    /// in main, so it bumps `main_nav_generation` (scroll reset, like `focus`);
    /// `activate` only switches which already-open tab renders, so it must NOT
    /// bump it — the switched-to tab keeps its scroll position.
    #[test]
    fn open_tab_bumps_main_nav_but_activate_does_not() {
        let ui = UiState::new();
        assert_eq!(ui.main_nav_generation(), 0);

        // open_tab into main = a new page → bump (mirrors `focus`).
        let mut params = HashMap::new();
        params.insert("region".to_string(), Value::String("main".to_string()));
        params.insert(
            "block_id".to_string(),
            Value::String("block:page-a".to_string()),
        );
        let open_tab = crate::operations::OperationIntent::new(
            "navigation".into(),
            "open_tab".to_string(),
            params,
        );
        let _ = seat_caret_for_navigation(&ui, &open_tab);
        assert_eq!(
            ui.main_nav_generation(),
            1,
            "open_tab shows a new page → bump"
        );

        // activate (tab switch) carries only history_id and must NOT bump —
        // preserving the switched-to tab's scroll.
        let mut params = HashMap::new();
        params.insert("region".to_string(), Value::String("main".to_string()));
        params.insert("history_id".to_string(), Value::Integer(7));
        let activate = crate::operations::OperationIntent::new(
            "navigation".into(),
            "activate".to_string(),
            params,
        );
        let _ = seat_caret_for_navigation(&ui, &activate);
        assert_eq!(
            ui.main_nav_generation(),
            1,
            "activate is a cursor-only tab switch → must NOT reset main scroll"
        );
    }

    fn make_row(id: &str, content: &str) -> DataRow {
        let mut row = DataRow::new();
        row.insert("id".to_string(), Value::String(id.to_string()));
        row.insert("content".to_string(), Value::String(content.to_string()));
        row
    }

    /// Test helper: enrich a DataRow (with no-op computed fields).
    fn enriched(row: DataRow) -> EnrichedRow {
        EnrichedRow::from_raw(row, |_| HashMap::new())
    }

    fn test_interpret(expr: &RenderExpr, rows: &[Arc<DataRow>]) -> ReactiveViewModel {
        let name = match expr {
            RenderExpr::FunctionCall { name, .. } => name.clone(),
            _ => "other".to_string(),
        };
        let mut m = HashMap::new();
        m.insert(
            "debug".to_string(),
            Value::String(format!("{}:{}", name, rows.len())),
        );
        ReactiveViewModel::from_widget("empty", HashMap::new()).with_entity(Arc::new(m))
    }

    /// A ui-gen bump re-interprets EVERY cached page shell, not just the
    /// visible one — the confound the interpretation-pass counter exists to
    /// separate from watch-layer growth. Two cached shells, one bump, +2.
    #[tokio::test]
    async fn ui_gen_bump_counts_one_interpretation_pass_per_cached_shell() {
        use futures::StreamExt;

        let ui_gen = Mutable::new(0u64);
        let interpret = Arc::new(test_interpret);
        let shells = [ReactiveRenderedRows::new(), ReactiveRenderedRows::new()];
        let mut streams: Vec<_> = shells
            .iter()
            .map(|shell| {
                Box::pin(
                    shell
                        .structural_signal_with_ui_gen(interpret.clone(), ui_gen.signal())
                        .to_stream(),
                )
            })
            .collect();

        // Drain each shell's initial emission so the baseline is quiescent.
        for stream in &mut streams {
            stream.next().await.expect("initial interpretation");
        }
        let baseline = interpretation_passes();

        ui_gen.set(1);
        for stream in &mut streams {
            stream
                .next()
                .await
                .expect("re-interpretation after ui bump");
        }

        assert_eq!(
            interpretation_passes() - baseline,
            2,
            "one ui-gen bump must re-interpret both cached shells"
        );
    }

    fn remote_origin() -> holon_api::ChangeOrigin {
        holon_api::ChangeOrigin::Remote {
            operation_id: None,
            trace_id: None,
        }
    }

    fn debug_tag(vm: &ReactiveViewModel) -> String {
        let entity = vm.entity();
        entity
            .get("debug")
            .unwrap()
            .as_string()
            .unwrap()
            .to_string()
    }

    macro_rules! poll_signal {
        ($signal:expr) => {{
            use futures::StreamExt;
            use futures_signals::signal::SignalExt;
            let stream = $signal.to_stream();
            futures::pin_mut!(stream);
            stream.next().await.unwrap()
        }};
    }

    #[tokio::test]
    async fn initial_state_is_loading() {
        let rq = ReactiveRenderedRows::new();
        let interpret = Arc::new(test_interpret);
        let vm = poll_signal!(rq.reactive_signal(interpret));
        let debug = debug_tag(&vm);
        assert_eq!(debug, "loading:0");
    }

    #[tokio::test]
    async fn watch_failure_is_visible_and_not_loading() {
        let rq = ReactiveRenderedRows::new();
        assert_eq!(rq.error(), None);

        rq.set_error("query failed: no such table: blocks_with_paths");

        assert_eq!(
            rq.error().as_deref(),
            Some("query failed: no such table: blocks_with_paths")
        );
        assert!(
            !rq.is_loading(),
            "a block whose watch_query failed must stop reporting as loading"
        );

        let interpret = Arc::new(test_interpret);
        let vm = poll_signal!(rq.reactive_signal(interpret));
        assert_eq!(debug_tag(&vm), "error:0");

        let RenderExpr::FunctionCall { name, args } = rq.get_render_expr() else {
            panic!("error state must render through an `error(message:)` call");
        };
        assert_eq!(name, "error");
        let message = args
            .iter()
            .find(|a| a.name.as_deref() == Some("message"))
            .expect("error expr carries a `message` arg");
        assert_eq!(
            message.value,
            RenderExpr::Literal {
                value: Value::String("query failed: no such table: blocks_with_paths".to_string())
            }
        );
    }

    #[tokio::test]
    async fn clearing_a_failure_restores_the_displaced_render_expression() {
        let rq = ReactiveRenderedRows::new();
        rq.set_render_expr(table_expr());

        rq.set_error("query failed: no such table: cc_sessions");
        rq.set_error("query failed: no such table: cc_sessions");

        rq.clear_error();

        assert_eq!(rq.error(), None);
        assert_eq!(
            rq.get_render_expr(),
            table_expr(),
            "recovery must restore the block's own expression, not a second error sentinel"
        );
    }

    /// Two blocks watching the SAME query share one `ReactiveRenderedRows`, so
    /// the second block's subscribe lands mid-failure on the first block's
    /// disclosed error.
    #[tokio::test]
    async fn a_resubscribe_during_a_failure_keeps_the_error_and_wins_the_restore() {
        let rq = ReactiveRenderedRows::new();
        rq.set_render_expr(table_expr());
        rq.set_error("query failed: no such table: cc_sessions");

        let second_subscriber_expr = RenderExpr::FunctionCall {
            name: "list".to_string(),
            args: vec![],
        };
        rq.set_render_expr(second_subscriber_expr.clone());

        assert_eq!(
            rq.error().as_deref(),
            Some("query failed: no such table: cc_sessions"),
            "a re-subscribe must not un-disclose a live failure"
        );
        let RenderExpr::FunctionCall { name, .. } = rq.get_render_expr() else {
            panic!("degraded window must keep rendering the error sentinel");
        };
        assert_eq!(
            name, "error",
            "a re-subscribe must not clobber the visible error sentinel"
        );
        assert!(!rq.is_loading());

        rq.clear_error();

        assert_eq!(rq.error(), None);
        assert_eq!(
            rq.get_render_expr(),
            second_subscriber_expr,
            "recovery must restore the LATEST requested expression, not the pre-error one"
        );
    }

    #[tokio::test]
    async fn structure_event_sets_render_expr() {
        let rq = ReactiveRenderedRows::new();
        rq.apply_event(UiEvent::Structure {
            render_expr: RenderExpr::FunctionCall {
                name: "table".to_string(),
                args: vec![],
            },
            candidates: vec![],
            generation: 1,
            seq: 0,
        });

        let interpret = Arc::new(test_interpret);
        let vm = poll_signal!(rq.reactive_signal(interpret));
        assert_eq!(debug_tag(&vm), "table:0");
    }

    #[tokio::test]
    async fn data_event_adds_rows() {
        let rq = ReactiveRenderedRows::new();
        rq.apply_event(UiEvent::Structure {
            render_expr: RenderExpr::FunctionCall {
                name: "table".to_string(),
                args: vec![],
            },
            candidates: vec![],
            generation: 1,
            seq: 0,
        });
        rq.apply_event(UiEvent::Data {
            batch: holon_api::streaming::BatchMapChangeWithMetadata {
                inner: holon_api::streaming::Batch {
                    items: vec![holon_api::Change::Created {
                        data: make_row("r1", "hello"),
                        origin: remote_origin(),
                    }],
                },
                metadata: holon_api::streaming::BatchMetadata {
                    relation_name: String::new(),
                    trace_context: None,
                    linked_contexts: Vec::new(),
                    sync_token: None,
                    seq: 0,
                    degraded: None,
                },
            },
            generation: 1,
            seq: 0,
        });

        let interpret = Arc::new(test_interpret);
        let vm = poll_signal!(rq.reactive_signal(interpret));
        assert_eq!(debug_tag(&vm), "table:1");
    }

    #[tokio::test]
    async fn stale_data_ignored() {
        let rq = ReactiveRenderedRows::new();
        rq.apply_event(UiEvent::Structure {
            render_expr: RenderExpr::FunctionCall {
                name: "table".to_string(),
                args: vec![],
            },
            candidates: vec![],
            generation: 2,
            seq: 0,
        });
        // Stale generation=1
        rq.apply_event(UiEvent::Data {
            batch: holon_api::streaming::BatchMapChangeWithMetadata {
                inner: holon_api::streaming::Batch {
                    items: vec![holon_api::Change::Created {
                        data: make_row("r1", "stale"),
                        origin: remote_origin(),
                    }],
                },
                metadata: holon_api::streaming::BatchMetadata {
                    relation_name: String::new(),
                    trace_context: None,
                    linked_contexts: Vec::new(),
                    sync_token: None,
                    seq: 0,
                    degraded: None,
                },
            },
            generation: 1,
            seq: 0,
        });

        let interpret = Arc::new(test_interpret);
        let vm = poll_signal!(rq.reactive_signal(interpret));
        assert_eq!(debug_tag(&vm), "table:0");
    }

    #[tokio::test]
    async fn structure_does_not_clear_data() {
        let rq = ReactiveRenderedRows::new();
        rq.apply_event(UiEvent::Structure {
            render_expr: RenderExpr::FunctionCall {
                name: "table".to_string(),
                args: vec![],
            },
            candidates: vec![],
            generation: 1,
            seq: 0,
        });
        rq.apply_event(UiEvent::Data {
            batch: holon_api::streaming::BatchMapChangeWithMetadata {
                inner: holon_api::streaming::Batch {
                    items: vec![holon_api::Change::Created {
                        data: make_row("r1", "hello"),
                        origin: remote_origin(),
                    }],
                },
                metadata: holon_api::streaming::BatchMetadata {
                    relation_name: String::new(),
                    trace_context: None,
                    linked_contexts: Vec::new(),
                    sync_token: None,
                    seq: 0,
                    degraded: None,
                },
            },
            generation: 1,
            seq: 0,
        });

        // New structure event — data should NOT be cleared
        rq.apply_event(UiEvent::Structure {
            render_expr: RenderExpr::FunctionCall {
                name: "list".to_string(),
                args: vec![],
            },
            candidates: vec![],
            generation: 2,
            seq: 0,
        });

        let interpret = Arc::new(test_interpret);
        let vm = poll_signal!(rq.reactive_signal(interpret));
        // Data persists: still 1 row, but render changed to "list"
        assert_eq!(debug_tag(&vm), "list:1");
    }

    #[tokio::test]
    async fn snapshot_returns_current_state() {
        let rq = ReactiveRenderedRows::new();
        rq.apply_event(UiEvent::Structure {
            render_expr: RenderExpr::FunctionCall {
                name: "table".to_string(),
                args: vec![],
            },
            candidates: vec![],
            generation: 1,
            seq: 0,
        });
        rq.apply_event(UiEvent::Data {
            batch: holon_api::streaming::BatchMapChangeWithMetadata {
                inner: holon_api::streaming::Batch {
                    items: vec![
                        holon_api::Change::Created {
                            data: make_row("r1", "a"),
                            origin: remote_origin(),
                        },
                        holon_api::Change::Created {
                            data: make_row("r2", "b"),
                            origin: remote_origin(),
                        },
                    ],
                },
                metadata: holon_api::streaming::BatchMetadata {
                    relation_name: String::new(),
                    trace_context: None,
                    linked_contexts: Vec::new(),
                    sync_token: None,
                    seq: 0,
                    degraded: None,
                },
            },
            generation: 1,
            seq: 0,
        });

        let (expr, rows) = rq.snapshot();
        assert!(matches!(expr, RenderExpr::FunctionCall { .. }));
        assert_eq!(rows.len(), 2);
    }

    #[tokio::test]
    async fn registry_returns_same_instance() {
        let registry = ReactiveRegistry::new();
        let id = EntityUri::block("test-1");
        let a = registry.get_or_create(&id);
        let b = registry.get_or_create(&id);
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[tokio::test]
    async fn row_signal_vec_emits_per_row() {
        let rq = ReactiveRenderedRows::new();
        rq.set_generation(1);

        rq.apply_change(
            holon_api::Change::Created {
                data: enriched(make_row("a", "alpha")),
                origin: remote_origin(),
            },
            1,
        );
        rq.apply_change(
            holon_api::Change::Created {
                data: enriched(make_row("b", "beta")),
                origin: remote_origin(),
            },
            1,
        );

        // Verify rows are in the BTreeMap (row_signal_vec tested via
        // ReactiveCollection)
        let (_, rows) = rq.snapshot();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get("id").unwrap().as_string().unwrap(), "a");
        assert_eq!(rows[1].get("id").unwrap().as_string().unwrap(), "b");
    }

    /// Regression / A-B proof (dogfood 2026-07-10, Martin ruling 2026-07-11):
    /// an id-less VALUE row (an aggregate / rule-trigger result — e.g. the
    /// journals `SELECT today AS name FROM clock` machinery) flowing through
    /// the reactive row set must NOT panic the render worker. Before the
    /// fix, `apply_change`'s `Created` arm did
    /// `data_row_entity_uri(&row).expect(...)` and killed the worker
    /// (blanking the page with a silent -32603). Now the row is keyed on
    /// its deterministic content hash and accumulated. Reverting
    /// the `RowIdentity`-based keying in `apply_change` makes THIS test panic —
    /// the same signal `inv-no-observed-errors` observes in the keystone.
    #[test]
    fn id_less_value_row_does_not_panic_apply_change() {
        let rq = ReactiveRenderedRows::new();
        rq.set_generation(1);

        // A value row: only `name`, NO `id` column (journals trigger shape).
        let mut value_row = DataRow::new();
        value_row.insert("name".to_string(), Value::String("2026-07-10".to_string()));

        rq.apply_change(
            holon_api::Change::Created {
                data: enriched(value_row.clone()),
                origin: remote_origin(),
            },
            1,
        );

        let (_, rows) = rq.snapshot();
        assert_eq!(rows.len(), 1, "value row must be accumulated, not dropped");
        assert_eq!(
            rows[0].get("name").unwrap().as_string().unwrap(),
            "2026-07-10"
        );

        // Recompute re-emits the same content → same content-hash key → still
        // one row (stable identity across incremental matview recompute).
        rq.apply_change(
            holon_api::Change::Created {
                data: enriched(value_row),
                origin: remote_origin(),
            },
            1,
        );
        let (_, rows) = rq.snapshot();
        assert_eq!(
            rows.len(),
            1,
            "identical value row on recompute must reuse identity, not duplicate"
        );
    }

    /// Snapshot path regression test: a root-layout-shaped tree with a
    /// streaming-style template (`columns(item_template: live_block())`) must
    /// still render its children when interpreted through the snapshot path
    /// (no live `data_source`).
    ///
    /// Before PR2, the macro's `(Some template, Some data_source)` arm
    /// discarded eagerly-interpreted items and created an empty streaming
    /// `ReactiveView`; the `(Some, None)` snapshot arm worked by accident.
    /// After PR2, both arms are structurally distinct via `CollectionData`,
    /// and the snapshot arm must still eagerly materialize items from
    /// `ctx.data_rows`.
    ///
    /// This test exercises the full path:
    ///   `interpret_pure → macro Collection → Static arm → static_collection
    ///    → ReactiveView.items populated`.
    #[test]
    fn snapshot_path_populates_collection_items() {
        use holon_api::render_types::Arg;
        use holon_api::render_types::RenderExpr;

        // columns(#{item_template: live_block()}) — same shape the root layout
        // uses. When data_source is None (snapshot path), the macro falls into
        // the `(Some tmpl, None ds)` arm and eagerly interprets.
        let expr = RenderExpr::FunctionCall {
            name: "columns".to_string(),
            args: vec![Arg {
                name: Some("item_template".to_string()),
                value: RenderExpr::FunctionCall {
                    name: "live_block".to_string(),
                    args: vec![],
                },
            }],
        };

        // Three fake region rows — roughly matches the shape the root layout
        // passes into columns: each has an id and a content.
        let rows: Vec<Arc<DataRow>> = ["left", "main", "right"]
            .iter()
            .map(|name| {
                let mut row = DataRow::new();
                row.insert("id".to_string(), Value::String(format!("block:{name}")));
                row.insert("content".to_string(), Value::String(name.to_string()));
                Arc::new(row)
            })
            .collect();

        let services = StubBuilderServices::new();
        let tree = interpret_pure(&expr, &rows, &services);

        // Expect a collection-backed node whose `items` MutableVec holds
        // exactly three LiveBlock children — one per row. If this asserts
        // length zero, the macro is routing snapshot-path calls through the
        // Streaming arm by mistake (which has no items until a driver runs).
        let view = tree
            .collection
            .as_ref()
            .unwrap_or_else(|| panic!("expected collection, got {:?}", tree.widget_name()));
        let items = view.items.lock_ref();
        assert_eq!(
            items.len(),
            3,
            "snapshot path should eagerly materialize 3 items from ctx.data_rows, got {}",
            items.len()
        );
        for (i, item) in items.iter().enumerate() {
            assert_eq!(
                item.widget_name().as_deref(),
                Some("live_block"),
                "item[{i}] should be live_block, got {:?}",
                item.widget_name()
            );
        }
    }

    // ── follow_dangling_link: create-response → navigation target ────────────

    #[test]
    fn dangling_link_nav_target_focuses_leaf_page_and_resets_main_scroll() {
        let response = Some(Value::String("block:leaf-123".to_string()));
        let (leaf, reset_scroll) =
            dangling_link_nav_target(&response, "main").expect("well-formed leaf id");
        assert_eq!(leaf.to_string(), "block:leaf-123");
        assert!(
            reset_scroll,
            "a main-region page open must reset the main-panel scroll"
        );
    }

    #[test]
    fn dangling_link_nav_target_non_main_region_leaves_scroll_alone() {
        let response = Some(Value::String("block:leaf-9".to_string()));
        let (_leaf, reset_scroll) =
            dangling_link_nav_target(&response, "right").expect("well-formed leaf id");
        assert!(
            !reset_scroll,
            "a non-main region (e.g. a right-sidebar pin) must not reset main scroll"
        );
    }

    #[test]
    fn dangling_link_nav_target_fails_loud_on_unexpected_response() {
        // The op contract is a `Value::String` leaf id; anything else (a None,
        // an Object, a number) is a fail-loud contract violation, not a
        // silently-dropped navigation.
        for bad in [
            None,
            Some(Value::Object(HashMap::new())),
            Some(Value::Integer(7)),
        ] {
            let err = dangling_link_nav_target(&bad, "main")
                .expect_err("unexpected response shape must fail loud");
            assert!(
                err.to_string().contains("create_page_from_link"),
                "error must name the offending op, got: {err}"
            );
        }
    }

    #[test]
    fn dangling_nav_applied_when_focus_unchanged_since_click() {
        // ALLOW(entity_uri_from_raw): test literal.
        let at_click = Some(EntityUri::from_raw("block:src"));
        let now = at_click.clone();
        assert!(
            !dangling_nav_superseded(&at_click, &now),
            "focus unchanged since click → navigation is still current, must apply"
        );
        // Also holds when nothing was focused at click and still isn't.
        assert!(!dangling_nav_superseded(&None, &None));
    }

    #[test]
    fn dangling_nav_skipped_when_focus_moved_during_create() {
        // ALLOW(entity_uri_from_raw): test literal.
        let at_click = Some(EntityUri::from_raw("block:src"));
        // ALLOW(entity_uri_from_raw): test literal.
        let now = Some(EntityUri::from_raw("block:elsewhere"));
        assert!(
            dangling_nav_superseded(&at_click, &now),
            "user navigated during the async create → stale task must NOT stomp newer focus"
        );
        // A clear→focus or focus→clear move is likewise a supersession.
        assert!(dangling_nav_superseded(&at_click, &None));
        assert!(dangling_nav_superseded(&None, &at_click));
    }
}
