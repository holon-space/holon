use std::sync::Arc;

use anyhow::Result;
use holon_api::EntityUri;
use holon_api::live_data::DeliveryCursor;
use holon_api::live_data::OwedChild;
use holon_api::live_data::reporting_cursor;
use holon_api::live_data::reporting_to;
use holon_api::render_requirements::RenderRequirements;
use holon_api::render_types::Arg;
use holon_api::render_types::RenderExpr;
use holon_api::streaming::ActorAbortGuard;
use holon_api::streaming::BatchMapChange;
use holon_api::streaming::BatchMapChangeWithMetadata;
use holon_api::streaming::Change;
use holon_api::streaming::UiEvent;
use holon_api::streaming::WatchHandle;
use holon_api::streaming::WatcherCommand;
use holon_api::widget_spec::EnrichedRow;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use super::backend_engine::BackendEngine;
use super::layout_seed::LayoutSeedPhase;
use crate::entity_profile::ProfileResolving;
use crate::storage::turso::RowChangeStream;

/// Internal trigger that causes a re-render.
///
/// Structural CDC, variant commands and profile changes come merged into a
/// single stream, which [`draw_in_turn`] turns into drawings.
#[derive(Clone, Debug)]
enum RenderTrigger {
    /// Block or children changed in the database — increment generation.
    StructuralChange,
    /// The block became, or stopped being, a region's focus root, which
    /// decides whether it renders as its subtree or as a leaf — increment
    /// generation.
    FocusRootChange,
    /// The boot seed finished writing the default layout, which decides
    /// whether a perspective without displayable panels is pending or an
    /// error — increment generation.
    LayoutSeedSettled,
    /// The error on this advice-rule block came, changed or went — increment
    /// generation.
    AdviceErrorChange,
    /// User requested a different entity profile variant — same generation,
    /// but the data forwarder restarts with the updated profile context
    /// (fixing the stale-context bug in the previous implementation).
    VariantChange(String),
    /// Entity profile blocks changed — re-render with new profiles without
    /// incrementing generation (data matview is unchanged, only rendering
    /// and computed fields may differ).
    ProfileChange,
    /// Initial render on startup — treated like a structural change.
    Initial,
}

/// The delivery cursors of one [`watch_ui`]. `data` is the consumer's cursor
/// from the enclosing [`reporting_to`]. The trigger subscriptions report to
/// `triggers` and each render's data subscription to its own cursor, all owed
/// children of `data`: a superseded render's batches stop counting once it
/// ends, since its events are never applied.
#[derive(Clone)]
struct Delivery {
    data: Arc<DeliveryCursor>,
    triggers: Arc<OwedChild>,
    reported: bool,
}

impl Delivery {
    fn enclosing() -> Self {
        let reporting = reporting_cursor();
        let reported = reporting.is_some();
        let data = reporting.unwrap_or_default();
        let triggers = Arc::new(data.owed_child());
        Self {
            data,
            triggers,
            reported,
        }
    }

    async fn subscribe<F: std::future::Future>(
        &self,
        cursor: &Arc<DeliveryCursor>,
        subscribe: F,
    ) -> F::Output {
        if self.reported {
            reporting_to(cursor.clone(), subscribe).await
        } else {
            subscribe.await
        }
    }

    /// The seq a render that reads the store after this call reflects: every
    /// batch routed so far was committed before it. The render owes it on the
    /// returned child of `data`, so a render superseded before its successor
    /// begins takes the claim with it when it ends.
    fn begin_render(&self) -> (u64, OwedChild) {
        let seq = self.data.sent_with_children();
        let claim = self.data.owed_child();
        claim.cursor().routed(seq);
        (seq, claim)
    }

    /// The seq a render that `begun` at that seq reflects once its own
    /// subscription is registered: the predecessor's batches routed so far are
    /// in its read, unless batches routed to the render itself already follow
    /// that read. The render owes it on its own cursor, so the predecessor can
    /// end: a successor that takes over later reads the claim from there, and a
    /// render superseded before any successor read it takes the claim with it.
    fn take_over(
        &self,
        begun: u64,
        render: &DeliveryCursor,
        predecessor: Option<&DeliveryCursor>,
    ) -> u64 {
        let handed = predecessor.map_or(0, DeliveryCursor::sent);
        // shortcut: a batch the router hands to both cursors between these two
        // loads is claimed one apply early; close it with a seq from the
        // router.
        if render.sent() > 0 || handed <= begun {
            return begun;
        }
        render.routed(handed);
        handed
    }

    /// The seq that an event of a drawing begun at `begun` settles. A trigger
    /// that the drawing did not read stays owed until the next drawing, even
    /// when the rows already hold that change.
    fn settled_by(&self, begun: u64, seq: u64) -> u64 {
        if self.triggers.cursor().sent() > begun {
            seq.min(begun)
        } else {
            seq
        }
    }
}

/// Start watching a block's UI, returning a stream of UiEvents and a command
/// channel.
///
/// Creates a structural matview that detects when the block or its children
/// change, then re-renders via `BlockDomain::render_entity()`. The output
/// stream carries both structural updates (new WidgetSpec) and data deltas (CDC
/// batches).
#[tracing::instrument(skip(engine), fields(block_id = %block_id, is_root))]
pub async fn watch_ui(engine: Arc<BackendEngine>, block_id: EntityUri) -> Result<WatchHandle> {
    let structural_sql = format!(
        "SELECT * FROM {table} WHERE id = '{id}' OR parent_id = '{id}'",
        table = crate::storage::BLOCK_READ_TABLE,
        id = block_id,
    );

    let delivery = Delivery::enclosing();
    let struct_stream = delivery
        .subscribe(
            delivery.triggers.cursor(),
            engine.subscribe_sql(&structural_sql),
        )
        .await?;
    let focus_stream = delivery
        .subscribe(
            delivery.triggers.cursor(),
            engine.subscribe_sql_keyed(
                crate::api::block_domain::FOCUS_ROOT_MEMBERSHIP_SQL,
                block_id.as_str(),
            ),
        )
        .await?;

    let (output_tx, output_rx) = mpsc::channel(64);
    let (command_tx, command_rx) = mpsc::channel(16);

    // Track every spawned actor so dropping the WatchHandle aborts the whole
    // pipeline immediately. Without this the merge_triggers struct/profile
    // actors stay parked on engine-scoped streams until the engine itself
    // drops, leaking work onto a shared runtime — the historical source of
    // PBT non-determinism with `general_e2e_pbt`.
    let mut aborts = ActorAbortGuard::new();

    // Merge structural CDC + commands into a single trigger stream.
    let profile_resolver = engine.profile_resolver().clone();
    let profile_signal = profile_resolver.profile_signal();
    let layout_seed =
        (block_id == holon_api::root_layout_block_uri()).then(|| engine.layout_seed().subscribe());
    let trigger_stream = merge_triggers(
        struct_stream,
        focus_stream,
        engine.advice_status().clone(),
        &block_id,
        layout_seed,
        command_rx,
        profile_signal,
        &mut aborts,
    );

    let watcher_handle = tokio::spawn(run_reactive_watcher(
        trigger_stream,
        engine,
        profile_resolver,
        block_id,
        output_tx,
        delivery,
    ));
    aborts.push(watcher_handle.abort_handle());

    Ok(WatchHandle::with_aborts(output_rx, command_tx, aborts))
}

pub use holon_api::ui_watcher::UiWatcher;

#[async_trait::async_trait]
impl UiWatcher for BackendEngine {
    async fn watch_ui(self: Arc<Self>, block_id: EntityUri) -> Result<WatchHandle> {
        // Call the free function (path resolution → not the trait method).
        self::watch_ui(self, block_id).await
    }
}

/// Merge structural CDC events, focus-root membership CDC, WatcherCommands, and
/// profile cache changes into a single `RenderTrigger` stream, prepended with
/// an `Initial` trigger.
///
/// Every input `render_entity` reads must be one of these triggers: an input
/// that changes without one leaves the watcher rendering a stale decision.
///
/// All spawned actors register their abort handles with `aborts` so that
/// dropping the owning `WatchHandle` cancels them immediately rather than
/// waiting for their (possibly long-lived) source streams to terminate.
#[allow(clippy::too_many_arguments)] // one source of triggers each
fn merge_triggers(
    struct_stream: RowChangeStream,
    focus_stream: RowChangeStream,
    advice_status: holon_advice::AdviceRuleStatusHandle,
    block_id: &EntityUri,
    layout_seed: Option<tokio::sync::watch::Receiver<LayoutSeedPhase>>,
    command_rx: mpsc::Receiver<WatcherCommand>,
    profile_signal: futures_signals::signal::Mutable<Arc<crate::entity_profile::ProfileCache>>,
    aborts: &mut ActorAbortGuard,
) -> ReceiverStream<RenderTrigger> {
    let (tx, rx) = mpsc::channel(64);

    // Read before the initial render: an error that comes after it is a change.
    let mut advice_changes = advice_status.changes();
    let mut advice_error = advice_status.error(block_id.as_str());
    let advice_block = block_id.clone();
    let tx_advice = tx.clone();
    let advice_handle = tokio::spawn(async move {
        while advice_changes.changed().await.is_ok() {
            let now = advice_status.error(advice_block.as_str());
            if now == advice_error {
                continue;
            }
            advice_error = now;
            if tx_advice
                .send(RenderTrigger::AdviceErrorChange)
                .await
                .is_err()
            {
                break;
            }
        }
    });
    aborts.push(advice_handle.abort_handle());

    // Initial trigger
    let tx_init = tx.clone();
    let init_handle = tokio::spawn(async move {
        let _ = tx_init.send(RenderTrigger::Initial).await;
    });
    aborts.push(init_handle.abort_handle());

    // Structural CDC → RenderTrigger::StructuralChange
    let tx_struct = tx.clone();
    let struct_handle = tokio::spawn(async move {
        tokio::pin!(struct_stream);
        while let Some(_batch) = struct_stream.next().await {
            if tx_struct
                .send(RenderTrigger::StructuralChange)
                .await
                .is_err()
            {
                break;
            }
        }
    });
    aborts.push(struct_handle.abort_handle());

    let tx_focus = tx.clone();
    let focus_handle = tokio::spawn(async move {
        tokio::pin!(focus_stream);
        while let Some(_batch) = focus_stream.next().await {
            if tx_focus.send(RenderTrigger::FocusRootChange).await.is_err() {
                break;
            }
        }
    });
    aborts.push(focus_handle.abort_handle());

    if let Some(mut phase) = layout_seed {
        let tx_seed = tx.clone();
        let seed_handle = tokio::spawn(async move {
            while phase.changed().await.is_ok() {
                if *phase.borrow_and_update() == LayoutSeedPhase::Settled
                    && tx_seed
                        .send(RenderTrigger::LayoutSeedSettled)
                        .await
                        .is_err()
                {
                    break;
                }
            }
        });
        aborts.push(seed_handle.abort_handle());
    }

    // Commands → RenderTrigger::VariantChange
    let tx_cmd = tx.clone();
    let cmd_handle = tokio::spawn(async move {
        let mut command_rx = command_rx;
        while let Some(cmd) = command_rx.recv().await {
            let trigger = match cmd {
                WatcherCommand::SetVariant(v) => RenderTrigger::VariantChange(v),
            };
            if tx_cmd.send(trigger).await.is_err() {
                break;
            }
        }
    });
    aborts.push(cmd_handle.abort_handle());

    // Profile cache changes → RenderTrigger::ProfileChange
    let tx_profile = tx;
    let profile_handle = tokio::spawn(async move {
        use futures_signals::signal::SignalExt;
        // signal_cloned fires the initial value first; skip it so we only
        // react to subsequent profile rebuilds.
        let mut stream = profile_signal.signal_cloned().to_stream();
        let _initial = futures::StreamExt::next(&mut stream).await;
        while futures::StreamExt::next(&mut stream).await.is_some() {
            if tx_profile.send(RenderTrigger::ProfileChange).await.is_err() {
                break;
            }
        }
    });
    aborts.push(profile_handle.abort_handle());

    ReceiverStream::new(rx)
}

/// The triggers that no drawing has taken up yet, joined into one.
#[derive(Default)]
struct Kept {
    structural: bool,
    variant: Option<String>,
}

impl Kept {
    fn join(&mut self, trigger: RenderTrigger) {
        match trigger {
            RenderTrigger::Initial
            | RenderTrigger::StructuralChange
            | RenderTrigger::FocusRootChange
            | RenderTrigger::LayoutSeedSettled
            | RenderTrigger::AdviceErrorChange => self.structural = true,
            RenderTrigger::VariantChange(variant) => self.variant = Some(variant),
            RenderTrigger::ProfileChange => {}
        }
    }
}

/// What a drawing hands to its watcher.
enum Drawn {
    Event(Box<UiEvent>),
    /// The page shows this drawing: its structure and its first rows, or its
    /// error, were sent before this.
    Finished,
}

/// Lets each drawing finish before the next one takes its place.
///
/// Triggers that arrive meanwhile are kept, and one drawing answers all of
/// them. Ending the drawing under way instead would leave a page empty for as
/// long as its lines change faster than it draws. `draw` starts the drawing of
/// a generation with a variant; the drawing ends when its receiver is dropped.
async fn draw_in_turn(
    block_id: EntityUri,
    mut triggers: ReceiverStream<RenderTrigger>,
    output_tx: mpsc::Sender<UiEvent>,
    mut draw: impl FnMut(u64, Option<String>) -> mpsc::Receiver<Drawn>,
) {
    let mut generation = 0;
    let mut variant = None;
    let mut kept: Option<Kept> = None;
    let mut drawing: Option<mpsc::Receiver<Drawn>> = None;
    let mut finished = true;
    loop {
        if finished && let Some(kept) = kept.take() {
            generation += u64::from(kept.structural);
            variant = kept.variant.or(variant);
            drawing = Some(draw(generation, variant.clone()));
            finished = false;
        }
        tokio::select! {
            trigger = triggers.next() => {
                let Some(trigger) = trigger else { return };
                tracing::info!("[UiWatcher] {trigger:?} for block '{block_id}', drawn: {finished}");
                kept.get_or_insert_default().join(trigger);
            }
            () = output_tx.closed() => {
                tracing::debug!("[UiWatcher] Output channel closed, stopping");
                return;
            }
            // The slot comes first: an event taken from the drawing is never
            // dropped when a trigger wins the race.
            (slot, drawn) = async {
                let slot = output_tx.reserve().await;
                (slot, drawing.as_mut().expect("a drawing").recv().await)
            }, if drawing.is_some() => match (slot, drawn) {
                (Err(_), _) => return,
                (Ok(slot), Some(Drawn::Event(event))) => slot.send(*event),
                (Ok(_), Some(Drawn::Finished)) => finished = true,
                (Ok(_), None) => {
                    drawing = None;
                    finished = true;
                }
            },
        }
    }
}

/// The reactive watcher core: draws the block again for its triggers.
async fn run_reactive_watcher(
    trigger_stream: ReceiverStream<RenderTrigger>,
    engine: Arc<BackendEngine>,
    profile_resolver: Arc<dyn ProfileResolving>,
    block_id: EntityUri,
    output_tx: mpsc::Sender<UiEvent>,
    delivery: Delivery,
) {
    // Dropped by the next generation once its watch is registered, which is
    // what lets the current one go.
    let mut release_current: Option<oneshot::Sender<std::convert::Infallible>> = None;
    let mut current_render: Option<Arc<DeliveryCursor>> = None;
    let drawn_block = block_id.clone();

    draw_in_turn(
        block_id,
        trigger_stream,
        output_tx,
        |generation, variant| {
            let engine = engine.clone();
            let resolver = profile_resolver.clone();
            let delivery = delivery.clone();
            let block_id = drawn_block.clone();
            let (inner_tx, inner_rx) = mpsc::channel(64);
            let (release_tx, release_rx) = oneshot::channel();
            let release_predecessor = release_current.replace(release_tx);
            let render_cursor = delivery.data.owed_child();
            let predecessor = current_render.replace(render_cursor.cursor().clone());
            crate::util::spawn_actor(async move {
                render_and_forward(
                    inner_tx,
                    engine,
                    resolver,
                    &block_id,
                    &variant,
                    generation,
                    Handover {
                        release_predecessor,
                        released: release_rx,
                        predecessor,
                    },
                    render_cursor,
                    &delivery,
                )
                .await;
            });
            inner_rx
        },
    )
    .await;
}

/// How one render generation hands its place to the next: make before break.
///
/// A generation's data stream owns its claim on the watched place, so it keeps
/// that stream until the generation after it has registered its own claim. A
/// re-render of the same place then never leaves the place unwatched, and so
/// never deletes its membership row only to insert it again; a re-render onto
/// another place releases the old one exactly once, in the action that moved.
struct Handover {
    /// Held until this generation's own claim is registered.
    release_predecessor: Option<oneshot::Sender<std::convert::Infallible>>,
    /// Resolves when the next generation holds its claim, or when no next
    /// generation can come because the watcher ended.
    released: oneshot::Receiver<std::convert::Infallible>,
    /// The data cursor of the generation this one supersedes.
    predecessor: Option<Arc<DeliveryCursor>>,
}

/// Render a block and forward the result + data stream into the inner channel.
///
/// On success: emits Structure event, then forwards data CDC as Data events.
/// On failure: emits Structure event with error WidgetSpec (stream stays open).
#[allow(clippy::too_many_arguments)] // one generation's inputs; each arg is a distinct concern
async fn render_and_forward(
    tx: mpsc::Sender<Drawn>,
    engine: Arc<BackendEngine>,
    profile_resolver: Arc<dyn ProfileResolving>,
    block_id: &EntityUri,
    variant: &Option<String>,
    generation: u64,
    handover: Handover,
    render_cursor: OwedChild,
    delivery: &Delivery,
) {
    let Handover {
        mut release_predecessor,
        released,
        predecessor,
    } = handover;
    let (begun, begin_claim) = delivery.begin_render();
    let mut held_stream = None;
    'rendered: {
        // Advice-rule status surface (ADR 0022 "rule blocks render their own
        // status"): a rule block whose id carries a NON-Active status has its
        // render replaced by the error surface, so parse errors and async DDL
        // failures are visible in place (v1 replaces, like the existing
        // render-failure path; over-cap banner comes later).
        if let Some(status) = engine.advice_status().error(block_id.as_str()) {
            let _ = tx
                .send(Drawn::Event(Box::new(UiEvent::Structure {
                    render_expr: error_render_expr(&format!("advice rule: {status}")),
                    candidates: Vec::new(),
                    generation,
                    seq: begun,
                })))
                .await;
            break 'rendered;
        }

        match delivery
            .subscribe(
                render_cursor.cursor(),
                engine.blocks().render_entity(block_id, variant),
            )
            .await
        {
            Ok((render_expr, mut data_stream)) => {
                let rendered =
                    delivery.take_over(begun, render_cursor.cursor(), predecessor.as_deref());
                drop(release_predecessor.take());
                tracing::info!(
                    "[UiWatcher] render_entity('{}') OK: gen={}, render={:?}",
                    block_id,
                    generation,
                    match &render_expr {
                        RenderExpr::FunctionCall { name, .. } => name.as_str(),
                        _ => "non-function",
                    },
                );

                if tx
                    .send(Drawn::Event(Box::new(UiEvent::Structure {
                        render_expr,
                        candidates: Vec::new(),
                        generation,
                        seq: 0,
                    })))
                    .await
                    .is_ok()
                {
                    forward_data_stream(
                        &mut data_stream,
                        &tx,
                        profile_resolver,
                        generation,
                        |seq| delivery.settled_by(begun, seq.max(rendered)),
                    )
                    .await;
                }
                held_stream = Some(data_stream);
            }
            Err(e) => {
                if e.downcast_ref::<crate::api::block_domain::NoBlockRow>()
                    .is_some()
                {
                    // WARN, not ERROR: a block with no row is a watch STATE,
                    // not a failed render — the watcher discloses it with the
                    // same visible error widget and recovers on its own when a
                    // row appears.
                    tracing::warn!(
                        block_id = %block_id,
                        "[UiWatcher] render_entity found no block row — nothing to render until one \
                         appears"
                    );
                    let _ = tx
                        .send(Drawn::Event(Box::new(UiEvent::Structure {
                            render_expr: error_render_expr(&format!("{e:#}")),
                            candidates: Vec::new(),
                            generation,
                            seq: begun,
                        })))
                        .await;
                    break 'rendered;
                }
                if let Some(unparseable) =
                    e.downcast_ref::<crate::api::block_domain::UnparseableRenderSource>()
                {
                    // WARN, not ERROR: the author's render source is wrong, and
                    // the error widget below discloses that on the block
                    // itself.
                    tracing::warn!(block_id = %block_id, "[UiWatcher] {unparseable}");
                    let _ = tx
                        .send(Drawn::Event(Box::new(UiEvent::Structure {
                            render_expr: error_render_expr(&format!("{e:#}")),
                            candidates: Vec::new(),
                            generation,
                            seq: begun,
                        })))
                        .await;
                    break 'rendered;
                }
                let verdict = missing_table_verdict(engine.integration_attribution(), &e);
                if let Some(verdict) = verdict.as_ref().filter(|v| v.is_fully_explained()) {
                    // WARN, not ERROR: every one of these tables belongs to an
                    // integration whose failure was already disclosed at boot
                    // with its real cause. Raising it again per block is the
                    // flood, not the signal.
                    tracing::warn!(
                        "[UiWatcher] render_entity('{}') reads tables of integrations that are not \
                     connected: {}",
                        block_id,
                        verdict.disclosures().join(" · ")
                    );
                    let _ = tx
                        .send(Drawn::Event(Box::new(UiEvent::Structure {
                            render_expr: disclosed_render_expr(verdict),
                            candidates: Vec::new(),
                            generation,
                            seq: begun,
                        })))
                        .await;
                    break 'rendered;
                }

                // Anything the inert half does not fully explain stays loud,
                // and carries BOTH the unexplained owners and any inert
                // integrations that co-occurred — dropping either would hide
                // the half the user can act on.
                let notes = verdict.map(|v| v.notes()).unwrap_or_default();
                let attribution = if notes.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", notes.join("; "))
                };
                // ERROR, not WARN: WARN is the disclosed-degradation tier and
                // is deliberately not read by `inv-no-observed-errors`. A block
                // that failed to render is a real failure, so it must reach the
                // error-capture oracles. The error widget below stays: it is
                // the visible, disclosed surface for the same failure.
                //
                // `{:#}`, not `{}`: the matview error chains its cause rather
                // than spelling it in, and plain Display prints only the
                // outermost context — which would drop the missing table names
                // entirely.
                tracing::error!(
                    "[UiWatcher] render_entity('{}') failed: {:#}{}",
                    block_id,
                    e,
                    attribution
                );
                let _ = tx
                    .send(Drawn::Event(Box::new(UiEvent::Structure {
                        render_expr: error_render_expr(&format!("{e:#}{attribution}")),
                        candidates: Vec::new(),
                        generation,
                        seq: begun,
                    })))
                    .await;
            }
        }
    }
    let _ = tx.send(Drawn::Finished).await;
    drop(release_predecessor);
    // The data stream and the begin claim end only once a successor holds its
    // claim or the watcher ended.
    let Err(oneshot::error::RecvError { .. }) = released.await;
    drop((held_stream, begin_claim));
}

/// Forward a data CDC stream as UiEvent::Data events.
async fn forward_data_stream(
    stream: &mut RowChangeStream,
    output_tx: &mpsc::Sender<Drawn>,
    profile_resolver: Arc<dyn ProfileResolving>,
    generation: u64,
    settled_by: impl Fn(u64) -> u64,
) {
    let mut first = true;
    loop {
        // A superseded generation's output closes while its data stream is
        // quiet; waiting only for the next batch would hold its watch until
        // some later, unrelated write.
        let batch_with_metadata = tokio::select! {
            () = output_tx.closed() => return,
            next = stream.next() => match next {
                Some(batch) => batch,
                None => return,
            },
        };
        tracing::info!(
            "[UiWatcher] forward_data_stream: received batch with {} items for gen={}",
            batch_with_metadata.inner.items.len(),
            generation
        );
        let metadata = batch_with_metadata.metadata.clone();
        // `watch_ui` renders each row through its own entity profile
        // (`BlockDomain::render_entity`), so the profile answers for itself.
        let enriched = enrich_batch(
            batch_with_metadata.inner.items,
            &profile_resolver,
            &RenderRequirements::entity_dispatch(),
        );
        // Convert Change<EnrichedRow> → Change<DataRow> at the UiEvent
        // boundary. UiEvent::Data uses MapChange (= Change<DataRow>) — the FFI
        // boundary requires this shape.
        let map_changes: Vec<holon_api::MapChange> = enriched
            .into_iter()
            .map(|c| c.map(EnrichedRow::into_inner))
            .collect();

        let seq = settled_by(metadata.seq);
        let batch = BatchMapChangeWithMetadata {
            inner: BatchMapChange { items: map_changes },
            metadata,
        };

        if output_tx
            .send(Drawn::Event(Box::new(UiEvent::Data {
                batch,
                generation,
                seq,
            })))
            .await
            .is_err()
        {
            tracing::debug!("[UiWatcher] Output channel closed, stopping data forwarder");
            break;
        }
        if std::mem::take(&mut first) && output_tx.send(Drawn::Finished).await.is_err() {
            return;
        }
    }
}

/// Convert a batch of RowChange items to enriched changes.
///
/// Returns `Change<EnrichedRow>` — the type-safe proof that enrichment
/// happened. Used by `enrich_stream` and `forward_data_stream`.
pub fn enrich_batch(
    items: Vec<crate::storage::turso::RowChange>,
    profile_resolver: &Arc<dyn ProfileResolving>,
    renderer: &RenderRequirements,
) -> Vec<Change<EnrichedRow>> {
    items
        .into_iter()
        .map(|row_change| match row_change.change {
            Change::Created { data, origin } => {
                let data = enrich_row(data, profile_resolver, renderer);
                Change::Created { data, origin }
            }
            Change::Updated { id, data, origin } => {
                let data = enrich_row(data, profile_resolver, renderer);
                Change::Updated { id, data, origin }
            }
            Change::Deleted { id, origin } => Change::Deleted { id, origin },
            Change::FieldsChanged {
                entity_id,
                fields,
                origin,
            } => Change::FieldsChanged {
                entity_id,
                fields,
                origin,
            },
        })
        .collect()
}

/// Enrich a raw storage row into an `EnrichedRow`.
///
/// Delegates to `EnrichedRow::from_storage` — the enrichment constructor.
pub fn enrich_row(
    data: holon_api::StorageEntity,
    resolver: &Arc<dyn ProfileResolving>,
    renderer: &RenderRequirements,
) -> EnrichedRow {
    let resolver = resolver.clone();
    let renderer = renderer.clone();
    EnrichedRow::from_storage(data, |row| {
        // Computed fields only — do NOT resolve the render profile here. The
        // profile was discarded anyway, and resolving it evaluated UI-bearing
        // variant conditions against this raw storage row (no UI-state
        // bindings), emitting spurious `eval_bool_source` errors. See
        // `ProfileResolving::resolve_computed_only`.
        resolver.resolve_computed_only(row, &renderer)
    })
}

use holon_api::EnrichedChangeStream;

/// Wrap a raw `RowChangeStream` with enrichment (flatten_properties + computed
/// fields).
///
/// Spawns a forwarding task that enriches each batch before delivering it.
/// Returns an `EnrichedChangeStream` carrying `Change<EnrichedRow>` — the type
/// proves enrichment happened.  No trust boundaries needed downstream.
///
/// This is the canonical enrichment boundary — call this once at the point
/// where raw storage data enters the frontend.
pub fn enrich_stream(
    raw: RowChangeStream,
    profile_resolver: Arc<dyn ProfileResolving>,
    renderer: RenderRequirements,
) -> EnrichedChangeStream {
    use holon_api::streaming::Batch;
    use holon_api::streaming::WithMetadata;
    use tokio::sync::mpsc;
    use tokio_stream::StreamExt;

    let (tx, rx) = mpsc::channel(64);
    crate::util::spawn_actor(async move {
        tokio::pin!(raw);
        loop {
            // A quiet stream must still end with its consumer: it holds the
            // view's lease.
            let batch = tokio::select! {
                () = tx.closed(), if !planted_faults::fault!(
                    "holon::a-closed-page-is-seen-only-at-the-next-change",
                    false,
                    true
                ) => break,
                next = raw.next() => match next {
                    Some(batch) => batch,
                    None => break,
                },
            };
            let enriched = enrich_batch(batch.inner.items, &profile_resolver, &renderer);
            let enriched_batch = WithMetadata {
                inner: Batch { items: enriched },
                metadata: batch.metadata,
            };
            if tx.send(enriched_batch).await.is_err() {
                break;
            }
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(rx)
}

// Tests for the old flatten_properties function were removed — the behavior
// is now part of EnrichedRow::from_raw and tested at that level.

/// How a render failure's missing tables split across integration ownership,
/// or `None` when the failure names no tables at all.
fn missing_table_verdict(
    attribution: &holon_core::integration_attribution::IntegrationAttribution,
    error: &anyhow::Error,
) -> Option<holon_core::integration_attribution::MissingTableVerdict> {
    let holon_core::storage::types::StorageError::MissingDependencies { missing, .. } =
        error.downcast_ref::<holon_core::storage::types::StorageError>()?
    else {
        return None;
    };
    Some(attribution.classify_missing(missing.iter().map(String::as_str)))
}

/// The disclosure for a failure fully explained by integrations that are not
/// running.
///
/// Deliberately the `error` widget, not a new widget kind: every frontend
/// already renders `error`, and a kind none of them knows falls through to
/// `ViewKind::Empty` — which paints NOTHING on dioxus-web and is invisible to
/// every headless oracle. The `degraded_disclosure` prop follows
/// `annotate_degraded`'s convention so a renderer can style it calmly, and the
/// message carries the same sentence for the ones that do not.
fn disclosed_render_expr(
    verdict: &holon_core::integration_attribution::MissingTableVerdict,
) -> holon_api::RenderExpr {
    let disclosure = verdict.disclosures().join(" · ");
    let integrations = verdict
        .inert
        .iter()
        .map(|o| o.integration.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    RenderExpr::FunctionCall {
        name: "error".to_string(),
        args: vec![
            string_arg("message", &disclosure),
            string_arg("degraded_disclosure", &disclosure),
            string_arg("integration", &integrations),
        ],
    }
}

fn string_arg(name: &str, value: &str) -> Arg {
    Arg {
        name: Some(name.to_string()),
        value: RenderExpr::Literal {
            value: holon_api::Value::String(value.to_string()),
        },
    }
}

/// Create an error RenderExpr for render failures.
fn error_render_expr(message: &str) -> holon_api::RenderExpr {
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

#[cfg(test)]
mod tests {
    use holon_core::integration_attribution::IntegrationAttribution;
    use holon_core::integration_attribution::IntegrationStatus;
    use holon_core::integration_attribution::TableOwner;
    use holon_core::storage::types::StorageError;

    use super::*;

    fn owner(integration: &str, display: &str, status: IntegrationStatus) -> TableOwner {
        TableOwner {
            integration: integration.to_string(),
            display_name: display.to_string(),
            writes: false,
            status,
            cause: "binary 'claude-history-mcp' not found on PATH".to_string(),
        }
    }

    fn claude_history(status: IntegrationStatus) -> IntegrationAttribution {
        let attribution = IntegrationAttribution::new();
        for table in ["cc_session", "cc_message"] {
            attribution.declare(table, owner("claude-history", "Claude History", status));
        }
        attribution
    }

    /// The real shape: `MatviewManager::ensure_view` wraps the actor's typed
    /// error in a context layer before the watcher ever sees it.
    fn missing_tables(tables: &[&str]) -> anyhow::Error {
        anyhow::Error::new(StorageError::MissingDependencies {
            sql_preview: "CREATE MATERIALIZED VIEW watch_view_2ed15df4 AS SELECT …".to_string(),
            missing: tables.iter().map(|t| t.to_string()).collect(),
        })
        .context("Failed to create materialized view watch_view_2ed15df4")
    }

    fn arg_str(expr: &RenderExpr, name: &str) -> Option<String> {
        let RenderExpr::FunctionCall { args, .. } = expr else {
            panic!("expected a function call, got {expr:?}");
        };
        let arg = args.iter().find(|a| a.name.as_deref() == Some(name))?;
        let RenderExpr::Literal {
            value: holon_api::Value::String(s),
        } = &arg.value
        else {
            panic!("`{name}` is not a string literal in {expr:?}");
        };
        Some(s.clone())
    }

    fn widget_name(expr: &RenderExpr) -> &str {
        let RenderExpr::FunctionCall { name, .. } = expr else {
            panic!("expected a function call");
        };
        name
    }

    #[test]
    fn a_view_over_a_dead_integrations_tables_discloses_it_on_a_node_every_frontend_renders() {
        let attribution = claude_history(IntegrationStatus::Unavailable);
        let verdict =
            missing_table_verdict(&attribution, &missing_tables(&["cc_session", "cc_message"]))
                .expect("a MissingDependencies failure must be classified");
        assert!(verdict.is_fully_explained());

        let expr = disclosed_render_expr(&verdict);

        // `error`, not a bespoke kind: an unknown widget name falls through to
        // ViewKind::Empty, which paints nothing on dioxus-web and is invisible
        // to every headless oracle.
        assert_eq!(widget_name(&expr), "error");
        assert_eq!(
            arg_str(&expr, "integration").as_deref(),
            Some("claude-history")
        );
        let expected = "Claude History is not connected — status: Unavailable (binary \
                        'claude-history-mcp' not found on PATH)";
        assert_eq!(arg_str(&expr, "message").as_deref(), Some(expected));
        assert_eq!(
            arg_str(&expr, "degraded_disclosure").as_deref(),
            Some(expected),
            "the disclosure prop is what lets a renderer style this calmly"
        );
    }

    /// The masking bug: a dead integration sharing the failure with a genuine
    /// one must not turn the genuine one into a calm banner.
    #[test]
    fn a_mixed_failure_stays_loud_and_names_every_owner() {
        let attribution = claude_history(IntegrationStatus::Unavailable);
        attribution.declare(
            "td_task",
            owner("todoist", "Todoist", IntegrationStatus::Connected),
        );

        let error = missing_tables(&["cc_session", "td_task", "blocks"]);
        let verdict = missing_table_verdict(&attribution, &error).expect("classified");

        assert!(
            !verdict.is_fully_explained(),
            "a connected owner and an unowned table must keep this loud"
        );
        assert_eq!(
            verdict.notes(),
            vec![
                "td_task belongs to integration 'todoist' (status: Connected)".to_string(),
                "blocks belongs to no integration".to_string(),
                "Claude History is not connected — status: Unavailable (binary \
                 'claude-history-mcp' not found on PATH)"
                    .to_string(),
            ],
            "the loud error must name the connected owner, the unowned table, AND still carry \
             the inert disclosure"
        );
    }

    #[test]
    fn a_failure_that_names_no_tables_is_left_alone() {
        let attribution = claude_history(IntegrationStatus::Unavailable);
        let unrelated = anyhow::anyhow!("block 'x' has no query source child");
        assert!(missing_table_verdict(&attribution, &unrelated).is_none());
    }

    /// The regression the chained-source fix introduced: plain `Display` on an
    /// anyhow chain prints only the outermost context, dropping the missing
    /// table names that are the whole point of the message.
    #[test]
    fn the_alternate_format_is_required_to_keep_the_cause() {
        let error = missing_tables(&["cc_session"]);
        assert!(
            !format!("{error}").contains("cc_session"),
            "plain Display drops the chained cause — the log MUST use {{:#}}"
        );
        assert!(format!("{error:#}").contains("cc_session"));
    }
}

/// The claims one `watch_ui` puts on its consumer's data cursor, under every
/// interleaving of re-render triggers, router batches and hand-overs between
/// render generations. The model only orders the calls; the cursors and the
/// claims are the real `Delivery` and `DeliveryCursor`.
#[cfg(test)]
mod handover {
    use std::collections::VecDeque;

    use proptest::prelude::*;
    use proptest::test_runner::Config;
    use proptest::test_runner::TestCaseError;
    use proptest::test_runner::TestRunner;

    use super::*;

    #[derive(Clone, Debug)]
    enum Op {
        /// A trigger is on its way to the watcher. A structural one first
        /// routes its batch to the trigger cursor.
        Trigger {
            structural: bool,
        },
        /// The watcher takes the next trigger. It keeps it until the current
        /// generation is finished, then a new generation starts.
        Arrive,
        Begin(usize),
        /// The router hands its next batch to the subscribed generations
        /// among `to`, and first to the triggers when it changes the block.
        Route {
            structural: bool,
            to: Vec<usize>,
            gap: u64,
        },
        TakeOver(usize),
        /// The render fails: the generation sends its error structure and
        /// ends, which releases its predecessor.
        Fail(usize),
        /// The watcher hands on the next event of the current generation. The
        /// first one finishes it.
        Forward,
        /// The consumer applies the next event that was handed on.
        Deliver,
        /// A superseded generation that took over or failed ends once its
        /// successor released it.
        End(usize),
    }

    struct Generation {
        render: Option<OwedChild>,
        begin_claim: Option<OwedChild>,
        cursor: Arc<DeliveryCursor>,
        predecessor: Option<Arc<DeliveryCursor>>,
        begun: Option<u64>,
        rendered: Option<u64>,
        /// Batches routed before the hand-over, forwarded after it.
        backlog: Vec<u64>,
        events: VecDeque<u64>,
        handed_over: bool,
        released: bool,
        finished: bool,
    }

    struct Watcher {
        delivery: Delivery,
        generations: Vec<Generation>,
        last_seq: u64,
        /// Triggers on their way to the watcher.
        coming: usize,
        kept: bool,
        /// Events handed on: the seq that each settles, and the seq that its
        /// generation began at.
        output: VecDeque<(u64, u64)>,
        /// Where the newest generation that the consumer shows began.
        shown: u64,
    }

    impl Watcher {
        fn new() -> Self {
            Self {
                delivery: Delivery::enclosing(),
                generations: Vec::new(),
                last_seq: 0,
                coming: 0,
                kept: false,
                output: VecDeque::new(),
                shown: 0,
            }
        }

        /// Counted from the newest.
        fn pick(&self, i: usize) -> Option<usize> {
            (!self.generations.is_empty())
                .then(|| self.generations.len() - 1 - i % self.generations.len())
        }

        fn apply(&mut self, op: &Op) {
            match op {
                Op::Trigger { structural } => {
                    if *structural {
                        self.last_seq += 1;
                        self.delivery.triggers.cursor().routed(self.last_seq);
                    }
                    self.coming += 1;
                }
                Op::Arrive => self.arrive(),
                Op::Begin(i) => {
                    if let Some(g) = self.pick(*i) {
                        self.begin(g);
                    }
                }
                Op::Route {
                    structural,
                    to,
                    gap,
                } => self.route(*structural, to, *gap),
                Op::TakeOver(i) => {
                    if let Some(g) = self.pick(*i) {
                        self.take_over(g);
                    }
                }
                Op::Fail(i) => {
                    if let Some(g) = self.pick(*i) {
                        self.fail(g);
                    }
                }
                Op::Forward => self.forward(),
                Op::Deliver => self.deliver(),
                Op::End(i) => {
                    if let Some(g) = self.pick(*i) {
                        self.end(g);
                    }
                }
            }
        }

        fn arrive(&mut self) {
            if self.coming > 0 {
                self.coming -= 1;
                self.kept = true;
                self.start_the_next();
            }
        }

        fn start_the_next(&mut self) {
            let free = self.generations.last().is_none_or(|g| g.finished);
            if !free || !std::mem::take(&mut self.kept) {
                return;
            }
            let render = self.delivery.data.owed_child();
            let cursor = render.cursor().clone();
            let predecessor = self.generations.last().map(|g| g.cursor.clone());
            self.generations.push(Generation {
                render: Some(render),
                begin_claim: None,
                cursor,
                predecessor,
                begun: None,
                rendered: None,
                backlog: Vec::new(),
                events: VecDeque::new(),
                handed_over: false,
                released: false,
                finished: false,
            });
        }

        fn begin(&mut self, g: usize) {
            if self.generations[g].begun.is_none() {
                let (begun, claim) = self.delivery.begin_render();
                let generation = &mut self.generations[g];
                generation.begun = Some(begun);
                generation.begin_claim = Some(claim);
            }
        }

        fn route(&mut self, structural: bool, to: &[usize], gap: u64) {
            let mut targets: Vec<usize> = to
                .iter()
                .filter_map(|i| self.pick(*i))
                .filter(|g| {
                    let generation = &self.generations[*g];
                    generation.begun.is_some() && generation.render.is_some()
                })
                .collect();
            targets.sort_unstable();
            targets.dedup();
            if targets.is_empty() && !structural {
                return;
            }
            self.last_seq += 1 + gap;
            let seq = self.last_seq;
            if structural {
                self.delivery.triggers.cursor().routed(seq);
                self.coming += 1;
            }
            for g in targets {
                let generation = &mut self.generations[g];
                generation.cursor.routed(seq);
                match generation.rendered {
                    Some(rendered) => generation.events.push_back(seq.max(rendered)),
                    None => generation.backlog.push(seq),
                }
            }
        }

        fn take_over(&mut self, g: usize) {
            let generation = &mut self.generations[g];
            let Some(begun) = generation.begun else {
                return;
            };
            if generation.handed_over || generation.render.is_none() {
                return;
            }
            let rendered = self.delivery.take_over(
                begun,
                &generation.cursor,
                generation.predecessor.as_deref(),
            );
            generation.rendered = Some(rendered);
            generation.handed_over = true;
            generation.events.push_back(rendered);
            let backlog = std::mem::take(&mut generation.backlog);
            generation
                .events
                .extend(backlog.into_iter().map(|seq| seq.max(rendered)));
            self.release_predecessor_of(g);
        }

        fn fail(&mut self, g: usize) {
            let generation = &mut self.generations[g];
            let Some(begun) = generation.begun else {
                return;
            };
            if generation.handed_over || generation.render.is_none() {
                return;
            }
            generation.events = VecDeque::from([begun]);
            generation.backlog.clear();
            generation.render = None;
            self.release_predecessor_of(g);
        }

        fn release_predecessor_of(&mut self, g: usize) {
            if g > 0 {
                self.generations[g - 1].released = true;
            }
        }

        fn forward(&mut self) {
            let Some(current) = self.generations.last_mut() else {
                return;
            };
            if let Some(seq) = current.events.pop_front() {
                let begun = current.begun.expect("an event follows the begin");
                let settled = self.delivery.settled_by(begun, seq);
                self.output.push_back((settled, begun));
                current.finished = true;
                self.start_the_next();
            }
        }

        fn deliver(&mut self) {
            if let Some((seq, begun)) = self.output.pop_front() {
                self.delivery.data.applied_through(seq);
                self.shown = begun;
            }
        }

        fn end(&mut self, g: usize) {
            let superseded = g + 1 < self.generations.len();
            let generation = &mut self.generations[g];
            let finished = generation.handed_over || generation.render.is_none();
            if superseded && finished && generation.released {
                generation.render = None;
                generation.begin_claim = None;
            }
        }

        /// Every trigger arrives and is drawn, and the consumer applies every
        /// event.
        fn drain(&mut self) {
            loop {
                while self.coming > 0 {
                    self.arrive();
                }
                for g in 0..self.generations.len() {
                    self.begin(g);
                    self.take_over(g);
                }
                for g in 0..self.generations.len() {
                    self.end(g);
                }
                if self.generations.last().is_none_or(|g| g.events.is_empty()) {
                    break;
                }
                self.forward();
            }
            while !self.output.is_empty() {
                self.deliver();
            }
        }
    }

    fn settles(ops: &[Op]) -> Result<(), String> {
        let mut watcher = Watcher::new();
        for op in ops {
            watcher.apply(op);
            owes_what_the_current_generation_still_sends(&watcher)?;
            owes_the_triggers_that_nothing_shown_has_read(&watcher)?;
        }
        watcher.drain();
        owes_the_triggers_that_nothing_shown_has_read(&watcher)?;
        let data = &watcher.delivery.data;
        if data.is_lagging() {
            return Err(format!(
                "data owed: applied {} sent {}",
                data.applied(),
                data.sent_with_children()
            ));
        }
        Ok(())
    }

    /// Every seq the current generation still sends keeps `data` owed, so a
    /// settle cannot accept a frame before it. A begun render that has not
    /// handed over sends at least `begun`.
    fn owes_what_the_current_generation_still_sends(watcher: &Watcher) -> Result<(), String> {
        let Some(current) = watcher.generations.last() else {
            return Ok(());
        };
        let begun = current
            .begun
            .filter(|_| !current.handed_over && current.render.is_some());
        let Some(pending) = current
            .events
            .iter()
            .chain(&current.backlog)
            .copied()
            .chain(begun)
            .max()
        else {
            return Ok(());
        };
        let data = &watcher.delivery.data;
        if pending > data.applied() && !data.is_lagging() {
            return Err(format!(
                "data settled early: applied {} while the current generation still sends {pending}",
                data.applied()
            ));
        }
        Ok(())
    }

    /// A trigger that came after the shown generation began can change what the
    /// block draws, so a settle cannot accept what is shown.
    fn owes_the_triggers_that_nothing_shown_has_read(watcher: &Watcher) -> Result<(), String> {
        let data = &watcher.delivery.data;
        let trigger = watcher.delivery.triggers.cursor().sent();
        if trigger > watcher.shown && !data.is_lagging() {
            return Err(format!(
                "data settled at {} while trigger {trigger} is not drawn: the shown generation \
                 began at {}",
                data.applied(),
                watcher.shown
            ));
        }
        Ok(())
    }

    fn op() -> impl Strategy<Value = Op> {
        // Only the newest two generations can still act.
        let generation = 0..2usize;
        prop_oneof![
            2 => any::<bool>().prop_map(|structural| Op::Trigger { structural }),
            3 => Just(Op::Arrive),
            3 => generation.clone().prop_map(Op::Begin),
            3 => (any::<bool>(), prop::collection::vec(generation.clone(), 1..3), 0..3u64)
                .prop_map(|(structural, to, gap)| Op::Route { structural, to, gap }),
            3 => generation.clone().prop_map(Op::TakeOver),
            1 => generation.clone().prop_map(Op::Fail),
            3 => Just(Op::Forward),
            2 => Just(Op::Deliver),
            2 => generation.prop_map(Op::End),
        ]
    }

    /// Interleavings stored as explicit schedules.
    fn found() -> Vec<(&'static str, Vec<Op>)> {
        use Op::*;
        let first_generation_shows_68 = [
            Trigger { structural: false },
            Arrive,
            Begin(0),
            TakeOver(0),
            Route {
                structural: false,
                to: vec![0],
                gap: 67,
            },
            Forward,
            Forward,
            Deliver,
            Deliver,
        ];
        vec![
            (
                "the predecessor gets a batch while its successor renders",
                [
                    &first_generation_shows_68[..],
                    &[
                        Trigger { structural: false },
                        Arrive,
                        Begin(0),
                        Route {
                            structural: false,
                            to: vec![1],
                            gap: 0,
                        },
                        TakeOver(0),
                        End(1),
                    ],
                ]
                .concat(),
            ),
            (
                "a batch changes the block and its rows while a generation renders",
                [
                    &first_generation_shows_68[..],
                    &[
                        Trigger { structural: false },
                        Arrive,
                        Begin(0),
                        Route {
                            structural: true,
                            to: vec![1],
                            gap: 0,
                        },
                        TakeOver(0),
                        Arrive,
                        Forward,
                        Deliver,
                    ],
                ]
                .concat(),
            ),
            (
                "a new generation reflects a batch that only its predecessor sent",
                vec![
                    Trigger { structural: false },
                    Arrive,
                    Begin(0),
                    TakeOver(0),
                    Route {
                        structural: false,
                        to: vec![0],
                        gap: 0,
                    },
                    Forward,
                    Trigger { structural: false },
                    Arrive,
                    Begin(0),
                    TakeOver(0),
                    End(1),
                    Deliver,
                ],
            ),
            (
                "a generation fails while its successor is kept",
                vec![
                    Trigger { structural: false },
                    Arrive,
                    Begin(0),
                    Route {
                        structural: false,
                        to: vec![0],
                        gap: 0,
                    },
                    Trigger { structural: false },
                    Arrive,
                    Fail(0),
                    Forward,
                    Begin(0),
                    Fail(0),
                ],
            ),
        ]
    }

    #[test]
    fn every_claim_on_the_data_cursor_is_applied_once_the_watcher_settles() {
        let mut failures = Vec::new();
        for (name, ops) in found() {
            if let Err(e) = settles(&ops) {
                failures.push(format!("{name}: {e}"));
            }
        }
        // An under-claim shows only in a few schedules, so the case count is
        // high.
        let mut runner = TestRunner::new(Config {
            cases: 2048,
            failure_persistence: None,
            ..Config::default()
        });
        if let Err(e) = runner.run(&prop::collection::vec(op(), 0..40), |ops| {
            settles(&ops).map_err(TestCaseError::fail)
        }) {
            failures.push(format!("generated: {e}"));
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}

#[cfg(test)]
mod turns {
    use std::sync::Mutex;

    use proptest::prelude::*;
    use proptest::test_runner::TestCaseError;

    use super::*;

    #[derive(Clone, Debug)]
    enum Op {
        Trigger(RenderTrigger),
        /// The drawing goes on after its hold: it sends its structure.
        Structure,
        /// It sends rows; the first ones finish it.
        Rows,
        /// It ends with an error, which it shows.
        Fail,
        /// It ends and shows nothing.
        Vanish,
        Close,
    }

    struct Started {
        generation: u64,
        variant: Option<String>,
        tx: Option<mpsc::Sender<Drawn>>,
    }

    /// The watched page as it has to be.
    #[derive(Default)]
    struct Page {
        /// Generation and variant of each drawing.
        drawings: Vec<(u64, Option<String>)>,
        kept: Vec<RenderTrigger>,
        structure: bool,
        finished: bool,
        shown: Vec<u64>,
        closed: bool,
    }

    impl Page {
        fn start_the_next(&mut self) {
            let free = self.drawings.is_empty() || self.finished;
            if self.closed || !free || self.kept.is_empty() {
                return;
            }
            let (mut generation, mut variant) = self.drawings.last().cloned().unwrap_or_default();
            let mut structural = false;
            for trigger in self.kept.drain(..) {
                match trigger {
                    RenderTrigger::VariantChange(newer) => variant = Some(newer),
                    RenderTrigger::ProfileChange => {}
                    _ => structural = true,
                }
            }
            if structural {
                generation += 1;
            }
            self.drawings.push((generation, variant));
            (self.structure, self.finished) = (false, false);
        }
    }

    fn structure(generation: u64) -> Drawn {
        Drawn::Event(Box::new(UiEvent::Structure {
            render_expr: error_render_expr("drawn"),
            candidates: Vec::new(),
            generation,
            seq: 0,
        }))
    }

    async fn each_drawing_finishes(ops: Vec<Op>) -> Result<(), TestCaseError> {
        let (trigger_tx, trigger_rx) = mpsc::channel(64);
        let (output_tx, output_rx) = mpsc::channel(64);
        let mut output = Some(output_rx);
        let started: Arc<Mutex<Vec<Started>>> = Arc::default();
        let drawings = started.clone();
        let watcher = tokio::spawn(draw_in_turn(
            EntityUri::block("page"),
            ReceiverStream::new(trigger_rx),
            output_tx,
            move |generation, variant| {
                let (tx, rx) = mpsc::channel(64);
                drawings.lock().expect("the drawings").push(Started {
                    generation,
                    variant,
                    tx: Some(tx),
                });
                rx
            },
        ));
        let mut page = Page::default();
        let mut shown = Vec::new();
        // Whatever is still held comes to its end after the drawn part.
        let end = [Op::Structure, Op::Rows, Op::Structure, Op::Rows];
        for op in ops.into_iter().chain(end) {
            let current = |started: &mut Vec<Started>| started.last_mut().and_then(|d| d.tx.take());
            let tx = current(&mut started.lock().expect("the drawings"));
            let mut keep = true;
            match (&op, &tx) {
                (Op::Trigger(trigger), _) if !page.closed => {
                    trigger_tx.send(trigger.clone()).await.expect("a watcher");
                    page.kept.push(trigger.clone());
                }
                (Op::Close, _) => {
                    output = None;
                    page.closed = true;
                }
                (Op::Structure, Some(tx)) if !page.structure && !page.finished => {
                    let generation = page.drawings.last().expect("a drawing").0;
                    let sent = tx.send(structure(generation)).await;
                    prop_assert_eq!(sent.is_err(), page.closed);
                    page.structure = true;
                    page.shown.push(generation);
                }
                (Op::Rows, Some(tx)) if page.structure => {
                    let sent = tx.send(Drawn::Finished).await;
                    prop_assert_eq!(sent.is_err(), page.closed);
                    page.finished = true;
                }
                (Op::Fail, Some(tx)) if !page.structure && !page.finished => {
                    let generation = page.drawings.last().expect("a drawing").0;
                    let sent = tx.send(structure(generation)).await;
                    prop_assert_eq!(sent.is_err(), page.closed);
                    let _ = tx.send(Drawn::Finished).await;
                    page.finished = true;
                    page.shown.push(generation);
                }
                (Op::Vanish, Some(_)) => {
                    keep = false;
                    page.finished = true;
                }
                _ => {}
            }
            if let Some(tx) = tx.filter(|_| keep) {
                let mut started = started.lock().expect("the drawings");
                started.last_mut().expect("a drawing").tx = Some(tx);
            }
            page.start_the_next();
            // The clock is paused: it moves only once the watcher has nothing
            // left to do.
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;

            let started = started.lock().expect("the drawings");
            let drawn: Vec<_> = started
                .iter()
                .map(|d| (d.generation, d.variant.clone()))
                .collect();
            prop_assert_eq!(&drawn, &page.drawings, "after {:?}", op);
            for (i, drawing) in started.iter().enumerate() {
                if let Some(tx) = &drawing.tx {
                    let ended = page.closed || i + 1 < started.len();
                    prop_assert_eq!(tx.is_closed(), ended, "drawing {} after {:?}", i, op);
                }
            }
            if let Some(output) = &mut output {
                while let Ok(event) = output.try_recv() {
                    let UiEvent::Structure { generation, .. } = event else {
                        return Err(TestCaseError::fail("only structures are sent"));
                    };
                    shown.push(generation);
                }
                prop_assert_eq!(&shown, &page.shown, "after {:?}", op);
            }
        }
        prop_assert!(page.closed || page.kept.is_empty(), "a trigger is left");
        prop_assert_eq!(watcher.is_finished(), page.closed);
        watcher.abort();
        Ok(())
    }

    fn trigger() -> impl Strategy<Value = RenderTrigger> {
        prop_oneof![
            4 => Just(RenderTrigger::StructuralChange),
            1 => Just(RenderTrigger::FocusRootChange),
            1 => Just(RenderTrigger::LayoutSeedSettled),
            1 => Just(RenderTrigger::AdviceErrorChange),
            2 => Just(RenderTrigger::ProfileChange),
            3 => "[a-c]".prop_map(RenderTrigger::VariantChange),
        ]
    }

    fn ops() -> impl Strategy<Value = Vec<Op>> {
        let op = prop_oneof![
            10 => trigger().prop_map(Op::Trigger),
            6 => Just(Op::Structure),
            6 => Just(Op::Rows),
            2 => Just(Op::Fail),
            1 => Just(Op::Vanish),
            1 => Just(Op::Close),
        ];
        prop::collection::vec(op, 0..40).prop_map(|mut ops| {
            ops.insert(0, Op::Trigger(RenderTrigger::Initial));
            ops
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::with_cases(512) })]

        #[test]
        fn each_drawing_finishes_and_one_more_answers_all_kept_triggers(ops in ops()) {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .expect("a runtime")
                .block_on(each_drawing_finishes(ops))?;
        }
    }
}
