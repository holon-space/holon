//! GPUI UI for subtree sharing: share/accept modals + degraded-event surfacing.
//!
//! Three user-visible entry points:
//! - **Share:** context menu on a block (wired in `lib.rs`) → "Share subtree"
//!   calls `execute_operation("tree", "share_subtree", ...)` and opens a modal
//!   with the returned ticket + a bearer-capability warning quoted from
//!   `docs/Reference/SUBTREE_SHARING.md` + a reserved area for degraded events.
//! - **Accept:** title-bar button "🔗" opens a modal; the current flow uses
//!   "Paste from clipboard + use focused block as parent" because wiring a full
//!   in-modal text-editing form requires gpui_component::input focus plumbing
//!   that's orthogonal to this pass.
//! - **Degraded signals:** a background task drains
//!   `LoroShareBackend::degraded_bus()` and renders toasts / a red modal for
//!   `SnapshotSaveFailed`, `SnapshotLoadFailed`, `RehydrationFailed`.
//!
//! Bridge from the tokio broadcast into GPUI's reactive model: a task on
//! GPUI's executor (`cx.spawn`) reads the broadcast receiver through
//! `render_epoch::hand_off` and calls `cx.update_window` to mutate the
//! `ShareUiState` entity, which emits a `NotifyShareUi` event that triggers the
//! main `HolonApp`'s re-render.

use std::collections::HashSet;
use std::sync::Arc;

use gpui::AnyElement;
use gpui::AnyWindowHandle;
use gpui::AsyncApp;
use gpui::ClipboardItem;
use gpui::Entity;
use gpui::EventEmitter;
use gpui::Hsla;
use gpui::IntoElement;
use gpui::MouseButton;
use gpui::SharedString;
use gpui::Stateful;
use gpui::div;
use gpui::prelude::*;
use gpui::px;
use holon_api::EntityName;
use holon_api::Value;
use holon_app::PendingState;
use holon_app::PendingWriteEvent;
use holon_app::PendingWriteEventKind;
use holon_app::PendingWriteStore;
use holon_app::PendingWriteView;
use holon_conditions::Condition;
use holon_conditions::ConditionChange;
use holon_conditions::ConditionKey;
use holon_conditions::ConditionKind;
use holon_conditions::FileSyncChoice;
use holon_conditions::FileSyncQuestion;
use holon_conditions::IngestRefusals;
use holon_conditions::condition_follower::ConditionFollower;
use holon_conditions::condition_profile::ConditionPlacement;
use holon_conditions::condition_profile::ConditionProfile;
use holon_conditions::condition_profile::ConditionSeverity;
use holon_conditions::condition_profile::OpId;
use holon_frontend::FrontendSession;
use holon_frontend::dispatch_journal::DispatchJournal;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;

/// Threat-model sentences from `docs/Reference/SUBTREE_SHARING.md` (lines
/// 34–35). Quoted verbatim — users of the share UI must see the exact wording
/// so there's no doubt this is a bearer capability.
pub const BEARER_CAPABILITY_WARNING: &str = "A ticket is a bearer capability. Anyone who obtains it can read and write the shared subtree \
     until the share is dropped. There is no authn/authz layer inside iroh — peer identity is the \
     only gate, and the initial handshake does not verify \"who you are\" beyond a cryptographic \
     node id.";

/// Parsed response from `share_subtree` — the op returns a JSON string in
/// `OperationResult::response` with `ticket`, `shared_tree_id`,
/// `mount_block_id`.
#[derive(Clone, Debug)]
pub struct ShareTicket {
    pub ticket: String,
    pub shared_tree_id: String,
    pub mount_block_id: String,
}

impl ShareTicket {
    pub fn from_value(v: &Value) -> anyhow::Result<Self> {
        let Value::String(s) = v else {
            anyhow::bail!("share_subtree response is not a String: {v:?}");
        };
        let parsed: serde_json::Value = serde_json::from_str(s)
            .map_err(|e| anyhow::anyhow!("share_subtree response not valid JSON: {e}; raw={s}"))?;
        let ticket = parsed
            .get("ticket")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("share_subtree response missing `ticket`"))?
            .to_string();
        let shared_tree_id = parsed
            .get("shared_tree_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("share_subtree response missing `shared_tree_id`"))?
            .to_string();
        let mount_block_id = parsed
            .get("mount_block_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("share_subtree response missing `mount_block_id`"))?
            .to_string();
        Ok(ShareTicket {
            ticket,
            shared_tree_id,
            mount_block_id,
        })
    }
}

/// A toast's text, split where the cap may fall.
///
/// A disclosure has two halves and they cannot share one string. The PROSE can
/// be summarised by cutting it, and is, so that one degradation cannot fill the
/// window. A PAYLOAD cannot: half a path is not a path, half a command does not
/// run, and half a remedy reads as complete. Toast text cannot be selected, so
/// what the cap removes is reachable nowhere but the log.
///
/// The split is in the TYPE rather than in a `\n` convention because the
/// convention only held for the kinds whose author remembered it. Every
/// refusal this feature raises is `IntegrationSidecarUnusable`, whose whole
/// disclosure was one sentence, so the cap fell inside it and took the remedy
/// — while the neighbouring `IntegrationNotEnabled`, which did use the
/// convention, painted in full on the same screen
/// (`docs/Testing/bugfunnel/entries/
/// 2026-09-12-a-refused-connection-file-toast-cuts-its-remedy-at-the-detail-cap.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastDetail {
    /// One sentence of prose, capped at [`MAX_DETAIL_CHARS`].
    pub headline: String,
    /// The payloads that must reach the user CHARACTER-EXACT. Each is painted
    /// as its own line, verbatim, and the cap never sees them.
    pub body: Vec<String>,
}

impl ToastDetail {
    /// Prose alone — the shape of a notice that names no path, command or
    /// remedy the reader has to reproduce.
    pub fn prose(headline: impl Into<String>) -> Self {
        Self {
            headline: headline.into(),
            body: Vec::new(),
        }
    }

    /// Prose, then the payloads that must survive whole.
    pub fn with_body(headline: impl Into<String>, body: Vec<String>) -> Self {
        Self {
            headline: headline.into(),
            body: body.into_iter().filter(|l| !l.trim().is_empty()).collect(),
        }
    }

    /// Whether the disclosure says this anywhere — headline or payload.
    ///
    /// The half a string lands in is a rendering decision, so a reader asking
    /// "does this toast mention the file?" must not have to know which.
    pub fn contains(&self, needle: &str) -> bool {
        self.headline.contains(needle) || self.body.iter().any(|l| l.contains(needle))
    }
}

impl std::fmt::Display for ToastDetail {
    /// The whole disclosure as one string, headline first. For a log line or a
    /// test message — the RENDER never goes through this, because painting the
    /// body as part of the headline is what the cap then cuts.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.headline)?;
        for line in &self.body {
            write!(f, "\n{line}")?;
        }
        Ok(())
    }
}

impl From<String> for ToastDetail {
    fn from(headline: String) -> Self {
        Self::prose(headline)
    }
}

impl From<&str> for ToastDetail {
    fn from(headline: &str) -> Self {
        Self::prose(headline)
    }
}

/// A degraded-mode notification to render as a yellow toast.
#[derive(Clone, Debug)]
pub struct DegradedToast {
    pub kind: ToastKind,
    /// What the toast is about — a file, an integration, a share. Named for the
    /// condition's `subject`, because most toasts have no shared tree behind
    /// them at all.
    pub subject: String,
    pub detail: ToastDetail,
    /// The files one vault format refused, for the one kind whose headline is
    /// not fixed ([`ConditionKind::VaultIngestFailed`]). `None` for every
    /// other kind, whose headline is its profile's constant.
    pub refusals: Option<IngestRefusals>,
    /// What the user can answer to a notice of the file sync.
    pub question: Option<FileSyncQuestion>,
    /// Set for toasts sourced from the degraded bus, where every degradation is
    /// a sticky condition — upserted on re-raise, removed on clear. `None` for
    /// UI-local toasts (undo/command/preference failures, info) that have no
    /// bus condition behind them.
    pub condition: Option<ConditionKey>,
}

/// How a toast is drawn, and where that decision comes from.
///
/// A bus condition carries its own `ConditionProfile`, so this frontend keeps
/// no table for those: severity, label and icon are read off the profile. What
/// remains is UI-LOCAL feedback — a failed command, an undo that could not run,
/// an info notice — which has no condition behind it and so must say for
/// itself how it is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Condition(ConditionProfile),
    Local(LocalToastKind),
}

/// Feedback with no bus condition behind it.
///
/// These are NOT degradations of a subject that stays degraded: nothing clears
/// them and nothing upserts them, which is exactly why they are bounded and
/// evicted separately (see [`ShareUiState::push_toast`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalToastKind {
    /// An undo/redo request reached the engine but failed (e.g. no operation
    /// engine wired, or the underlying apply errored). Fail-loud: undo/redo
    /// must never look like a silent no-op when it actually blew up.
    UndoFailed,
    /// A history entry no longer matched the state it was recorded against, so
    /// it was DROPPED: that edit can never be undone again. A data-trust event,
    /// not a failed request, so it says what was lost rather than that the
    /// press did not work.
    UndoStepDropped,
    /// A slash-menu command was selected but failed. Fail-loud: the selection
    /// consumed the key, so it must never look like a silent no-op or a stray
    /// block-split.
    CommandFailed,
    /// A preference write reached the config layer but could not be persisted.
    /// The in-memory value applied for this session but will NOT survive a
    /// restart, and the process must stay alive — never SIGABRT on a failed
    /// settings write.
    PreferenceSaveFailed,
    /// A `once_only` connector write was queued and needs human confirmation.
    /// Disclosed on enqueue; the write never fires unattended.
    ConnectorWritePending,
    /// A dispatched `once_only` connector write's outcome is unknown
    /// (post-dispatch failure / lost ack). Fail-loud: it is NOT auto-retried;
    /// the human must verify on the remote before resending.
    ConnectorWriteOutcomeUnknown,
    /// The pending-write bridge fell behind its bus and lost events, among
    /// them possibly an outcome-unknown notice.
    ConnectorWriteEventsLost,
    /// A plain info notice (used for "ticket copied").
    Info,
    /// The breadcrumb trail could not be resolved; the toast carries the full
    /// error the one-line bar clips.
    BreadcrumbUnavailable,
}

impl LocalToastKind {
    /// How loudly this is drawn, and with what mark and headline — the same
    /// three facts a `ConditionProfile` carries, for the kinds that have no
    /// profile.
    const fn style(self) -> (ConditionSeverity, &'static str, &'static str) {
        use holon_conditions::condition_profile::icons;
        match self {
            Self::UndoFailed => (ConditionSeverity::Error, icons::BLOCKED, "Undo/redo failed"),
            Self::UndoStepDropped => (
                ConditionSeverity::Error,
                icons::BLOCKED,
                "History step dropped — that edit can no longer be undone",
            ),
            Self::CommandFailed => (ConditionSeverity::Error, icons::BLOCKED, "Command failed"),
            Self::PreferenceSaveFailed => (
                ConditionSeverity::Error,
                icons::BLOCKED,
                "Preference not saved",
            ),
            Self::ConnectorWritePending => (
                ConditionSeverity::Warning,
                icons::WARN,
                "Connector write needs approval",
            ),
            Self::ConnectorWriteOutcomeUnknown => (
                ConditionSeverity::Error,
                icons::BLOCKED,
                "Connector write outcome unknown",
            ),
            Self::ConnectorWriteEventsLost => (
                ConditionSeverity::Error,
                icons::BLOCKED,
                "Connector write events lost",
            ),
            Self::Info => (ConditionSeverity::Info, icons::INFO, "Info"),
            Self::BreadcrumbUnavailable => (
                ConditionSeverity::Error,
                icons::BLOCKED,
                "Breadcrumb unavailable",
            ),
        }
    }
}

/// A red-modal quarantine event. Separate from `DegradedToast` because it
/// needs a distinct, persistent, full-screen treatment.
#[derive(Clone, Debug)]
pub struct QuarantineEvent {
    pub subject: String,
    pub quarantine_path: String,
}

/// Per-window share-UI state. Lives as a GPUI `Entity` on the main thread.
pub struct ShareUiState {
    pub share_modal: Option<ShareTicket>,
    pub show_accept_modal: bool,
    pub toasts: Vec<DegradedToast>,
    pub quarantines: Vec<QuarantineEvent>,
    /// The blocks a pair could not re-import, if any are still owed. Its own
    /// field rather than a toast, because the banner it draws carries the
    /// action that lifts it and must not be dismissable.
    pub deferred_reimport: Option<DeferredReimport>,
    /// The device-key condition in effect. A banner for the same reason as
    /// `deferred_reimport`: it carries the remedy.
    pub device_key: Option<DeviceKeyBar>,
    pub share_error: Option<String>,
    pub accept_error: Option<String>,
    /// Modal and banner kinds already logged as drawn in the toast stack.
    surfaceless_as_toasts: HashSet<&'static str>,
    /// The bus that raised a previous-run panic this window has not yet drawn
    /// inside its viewport; the frame after one that did calls
    /// `panic_record::seen_on`.
    pub previous_runs_shown_on: Option<Arc<holon_conditions::ConditionBus>>,
}

/// Blocks written on this device before it was paired that are in the archive
/// and not in the store, because nothing in the store can parent them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeferredReimport {
    pub orphans: usize,
    pub archive: String,
}

/// Why sharing is off for want of the device key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKeyProblem {
    /// The entry is not a key; the remedy replaces it after a confirmation.
    Corrupt,
    /// The keychain failed; the remedy reads it again.
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceKeyBar {
    pub problem: DeviceKeyProblem,
    pub headline: String,
    pub body: Vec<String>,
    /// The user asked for a new key and has not yet confirmed or cancelled.
    pub confirming: bool,
}

impl ShareUiState {
    pub fn new() -> Self {
        Self {
            share_modal: None,
            show_accept_modal: false,
            toasts: Vec::new(),
            quarantines: Vec::new(),
            deferred_reimport: None,
            device_key: None,
            share_error: None,
            accept_error: None,
            surfaceless_as_toasts: HashSet::new(),
            previous_runs_shown_on: None,
        }
    }

    pub fn open_share(&mut self, ticket: ShareTicket) {
        self.share_error = None;
        self.share_modal = Some(ticket);
    }

    pub fn open_accept(&mut self) {
        self.accept_error = None;
        self.show_accept_modal = true;
    }

    pub fn close_share(&mut self) {
        self.share_modal = None;
        self.share_error = None;
    }

    pub fn close_accept(&mut self) {
        self.show_accept_modal = false;
        self.accept_error = None;
    }

    pub fn dismiss_toast(&mut self, index: usize) {
        if index < self.toasts.len() {
            self.toasts.remove(index);
        }
    }

    /// Drop the UI-local toast that says `headline`: it is no longer true.
    pub fn take_back_local_toast(&mut self, headline: &str) {
        self.toasts
            .retain(|t| t.condition.is_some() || t.detail.headline != headline);
    }

    pub fn dismiss_quarantine(&mut self, index: usize) {
        if index < self.quarantines.len() {
            self.quarantines.remove(index);
        }
    }

    /// Route a broadcast event from the degraded bus into the right field.
    ///
    /// Generic: the condition's profile says where it goes and how it is drawn,
    /// and its own `detail` says what it reads. Nothing here is per-kind except
    /// the one kind with a modal of its own, the one with a banner of its own,
    /// and the one kind whose HEADLINE is instance data rather than a constant.
    pub fn apply_degraded(&mut self, event: Condition) {
        let condition = event.condition_key();
        let profile = event.reason.profile();
        let detail = event.reason.detail(&event.subject);

        match profile.placement() {
            // A full-screen modal, not a toast: this names content that is not
            // in the store, and a toast has a ✕.
            ConditionPlacement::Modal => {
                if let ConditionKind::SnapshotLoadFailed(quarantine_path) = event.reason {
                    // Upsert, like `push_toast`: a sticky condition can arrive
                    // twice (once replayed in `current`, once live), and two
                    // identical quarantine modals for one subject is a
                    // dismissal treadmill.
                    let quarantine = QuarantineEvent {
                        subject: event.subject,
                        quarantine_path,
                    };
                    match self
                        .quarantines
                        .iter_mut()
                        .find(|q| q.subject == quarantine.subject)
                    {
                        Some(existing) => *existing = quarantine,
                        None => self.quarantines.push(quarantine),
                    }
                } else {
                    self.push_surfaceless_toast("modal", event, profile, condition, detail);
                }
            }
            // A banner, because the condition offers a remedy the user has to
            // reach: a toast's ✕ would dismiss the only way back.
            ConditionPlacement::Banner => {
                let device_key = match &event.reason {
                    ConditionKind::DeviceKeyCorrupt { .. } => Some(DeviceKeyProblem::Corrupt),
                    ConditionKind::DeviceKeyUnavailable { .. } => {
                        Some(DeviceKeyProblem::Unavailable)
                    }
                    _ => None,
                };
                if let ConditionKind::PairingReimportDeferred { orphans, archive } = event.reason {
                    self.deferred_reimport = Some(DeferredReimport { orphans, archive });
                } else if let Some(problem) = device_key {
                    let confirming = self
                        .device_key
                        .as_ref()
                        .is_some_and(|bar| bar.problem == problem && bar.confirming);
                    self.device_key = Some(DeviceKeyBar {
                        problem,
                        headline: detail.headline,
                        body: detail.body,
                        confirming,
                    });
                } else {
                    self.push_surfaceless_toast("banner", event, profile, condition, detail);
                }
            }
            // The block's own row draws it.
            ConditionPlacement::Row => {}
            ConditionPlacement::Toast | ConditionPlacement::Section(_) => {
                self.push_condition_toast(event, profile, condition, detail);
            }
        }
    }

    /// This window has no `surface` for the condition; ADR 0035 falls back to
    /// a toast and logs the substitution.
    fn push_surfaceless_toast(
        &mut self,
        surface: &str,
        event: Condition,
        profile: ConditionProfile,
        condition: ConditionKey,
        detail: holon_conditions::condition_detail::ConditionDetail,
    ) {
        let kind = event.reason.condition_kind();
        if self.surfaceless_as_toasts.insert(kind) {
            tracing::warn!("[share-ui] no {surface} surface for {kind}; drawing it as a toast");
        }
        self.push_condition_toast(event, profile, condition, detail);
    }

    fn push_condition_toast(
        &mut self,
        event: Condition,
        profile: ConditionProfile,
        condition: ConditionKey,
        detail: holon_conditions::condition_detail::ConditionDetail,
    ) {
        // The one kind whose headline names instance data — the format that
        // refused the files — instead of the profile's constant.
        let refusals = match &event.reason {
            ConditionKind::VaultIngestFailed(refusals) => Some(refusals.clone()),
            _ => None,
        };
        let question = match event.reason {
            ConditionKind::FileSync(notice) => notice.question,
            _ => None,
        };
        self.push_toast(DegradedToast {
            kind: ToastKind::Condition(profile),
            subject: event.subject,
            detail: ToastDetail::with_body(detail.headline, detail.body),
            condition: Some(condition),
            refusals,
            question,
        });
    }

    /// Drop the toast for a condition the bus reports as no longer in effect.
    pub fn apply_degraded_cleared(&mut self, key: &ConditionKey) {
        self.toasts.retain(|t| t.condition.as_ref() != Some(key));
        if key.kind == ConditionKind::PAIRING_REIMPORT_DEFERRED {
            self.deferred_reimport = None;
        }
        let cleared = match key.kind {
            ConditionKind::DEVICE_KEY_CORRUPT => Some(DeviceKeyProblem::Corrupt),
            ConditionKind::DEVICE_KEY_UNAVAILABLE => Some(DeviceKeyProblem::Unavailable),
            _ => None,
        };
        if cleared.is_some() && self.device_key.as_ref().map(|bar| bar.problem) == cleared {
            self.device_key = None;
        }
    }

    /// Hold every raised degradation.
    ///
    /// A KEYED toast — one carrying a bus condition — is never evicted. It
    /// names a file the user has to go and fix, so dropping it silently is the
    /// defect this method was rewritten for; the list stays bounded because
    /// every condition upserts by key, making its length the number of
    /// DISTINCT conditions in effect. The RENDER caps how many are painted and
    /// says how many it left out ([`render_toast_stack`]).
    ///
    /// An UNKEYED toast is UI-local feedback (a failed command, an undo that
    /// could not run, an info notice). Nothing clears it and nothing upserts
    /// it, so it needs its own bound: identical ones coalesce, and the distinct
    /// ones are capped, evicting the oldest UNKEYED only. A keyed refusal is
    /// never what makes room.
    pub fn push_toast(&mut self, toast: DegradedToast) {
        // A condition can arrive twice — once in a subscription's replayed
        // `current`, once as a live `Raised` — so it upserts rather than
        // stacks.
        if let Some(key) = toast.condition.clone() {
            if let Some(existing) = self
                .toasts
                .iter_mut()
                .find(|t| t.condition.as_ref() == Some(&key))
            {
                *existing = toast;
                return;
            }
            // First, so no other toast can push the crash doorbell out of the
            // window.
            if is_previous_run(&toast) {
                self.toasts.insert(0, toast);
            } else {
                self.toasts.push(toast);
            }
            return;
        }

        // Coalesce: the same local failure raised in a loop is one thing to
        // read, not N. Re-raising moves it to the end so it resurfaces.
        if let Some(at) = self
            .toasts
            .iter()
            .position(|t| t.condition.is_none() && t.kind == toast.kind && t.detail == toast.detail)
        {
            self.toasts.remove(at);
        }
        while self.toasts.iter().filter(|t| t.condition.is_none()).count() >= MAX_LOCAL_TOASTS {
            let Some(oldest) = self.toasts.iter().position(|t| t.condition.is_none()) else {
                break;
            };
            self.toasts.remove(oldest);
        }
        self.toasts.push(toast);
    }
}

impl Default for ShareUiState {
    fn default() -> Self {
        Self::new()
    }
}

/// Marker event — consumers call `cx.notify()` when they see it.
pub struct NotifyShareUi;
impl EventEmitter<NotifyShareUi> for ShareUiState {}

/// A toast's remedy asks the window to open a section of Settings.
pub struct OpenSettings(pub holon_conditions::SettingsSection);
impl EventEmitter<OpenSettings> for ShareUiState {}

/// GPUI global that routes a right-click-share event from a block view back
/// into the window-level share-UI wiring. Any GPUI view that knows a row_id
/// and receives a right-click dispatches `ShareTrigger::trigger(block_id, cx)`.
///
/// Set in `launch_holon_window_impl` after the share_backend is wired.
#[derive(Clone)]
pub struct ShareTrigger(Arc<ShareTriggerFn>);

/// Opens the share UI for the given entity id.
type ShareTriggerFn = dyn Fn(String, &mut gpui::App) + Send + Sync;

impl ShareTrigger {
    pub fn new(f: impl Fn(String, &mut gpui::App) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn trigger(block_id: String, cx: &mut gpui::App) {
        if let Some(t) = cx.try_global::<ShareTrigger>().cloned() {
            (t.0)(block_id, cx);
        } else {
            tracing::warn!(
                "[share-ui] ShareTrigger global missing; share context menu is inert (iroh-sync \
                 disabled?)"
            );
        }
    }
}

impl gpui::Global for ShareTrigger {}

/// GPUI global that lets any view surface a [`DegradedToast`] without plumbing
/// the `ShareUiState` entity through every intermediate builder — mirrors
/// [`ShareTrigger`]. Installed in `launch_holon_window_impl`.
#[derive(Clone)]
pub struct DegradedToastSink(Arc<DegradedToastFn>);

/// Shows one degraded-mode toast.
type DegradedToastFn = dyn Fn(DegradedToast, &mut gpui::App) + Send + Sync;

impl DegradedToastSink {
    pub fn new(f: impl Fn(DegradedToast, &mut gpui::App) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// Surface `toast`. If the sink global is missing (a wiring bug), fail loud
    /// in the log rather than silently dropping the failure notice.
    pub fn push(toast: DegradedToast, cx: &mut gpui::App) {
        if let Some(sink) = cx.try_global::<DegradedToastSink>().cloned() {
            (sink.0)(toast, cx);
        } else {
            tracing::error!(
                "[degraded-toast] sink global missing; toast dropped: {}",
                toast.detail.headline
            );
        }
    }
}

impl gpui::Global for DegradedToastSink {}

// ─── Degraded bus bridge ────────────────────────────────────────────────────

/// Spawn the condition-bus → GPUI-entity bridge.
///
/// A task on GPUI's executor reads the bus receiver itself and calls
/// `cx.update_window` to mutate the `ShareUiState`. The read is handed off to
/// `watermark`, so a settle waits for a condition still in the bus.
/// Takes the bus itself, NOT the share backend: degraded conditions are raised
/// by MCP integrations and org ingest as well as by shares, so the subscriber
/// must exist in every consolidator mode — keying it off a Loro-only handle
/// left the shipped SqlOnly build raising conditions nobody listened to.
pub fn spawn_degraded_bus_bridge(
    bus: Arc<holon_conditions::ConditionBus>,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
) {
    use futures::StreamExt;

    // Subscribe SYNCHRONOUSLY, before the pump task is scheduled: a condition
    // raised between this call and the task's first poll would otherwise be
    // lost, and "is anyone listening?" must be true the moment wiring returns.
    let follower = ConditionFollower::new(bus.clone());

    // Gives the conditions already in effect first (they may have been raised
    // during boot DI, long before this window existed), then the live changes.
    let changes = futures::stream::unfold(follower, |mut follower| async move {
        Some((follower.next().await, follower))
    });
    let mut rx =
        holon_frontend::render_epoch::hand_off(Some(watermark), "condition bus", Box::pin(changes));

    async_cx
        .spawn(async move |cx| {
            while let Some(change) = rx.next().await {
                let _ = cx.update_window(window_handle, |_, _window, cx| {
                    share_state.update(cx, |s, cx| {
                        match change.clone() {
                            ConditionChange::Raised(event) => {
                                if event.reason.condition_kind()
                                    == ConditionKind::PREVIOUS_RUN_PANICKED
                                {
                                    s.previous_runs_shown_on = Some(bus.clone());
                                }
                                s.apply_degraded(event)
                            }
                            ConditionChange::Cleared(key) => s.apply_degraded_cleared(&key),
                        }
                        cx.emit(NotifyShareUi);
                        cx.notify();
                    });
                });
            }
        })
        .detach();
}

/// Bridge fire-and-forget op-execution failures (from `dispatch_intent`, which
/// has no awaiting caller) to visible `CommandFailed` toasts. The
/// frontend-agnostic engine holds the returned sink on its `UiState` and calls
/// it — from a spawned tokio task, off the main thread — on every dropped op
/// error; this drains the messages on GPUI's executor and renders a red toast
/// carrying the op's VERBATIM error (e.g. the fail-closed delete's
/// `delete_subtree` / `delete_keep_children` guidance). Mirrors
/// [`spawn_degraded_bus_bridge`]; additive to the engine's `error_tracker` +
/// `tracing::error!` monitoring seams.
pub fn spawn_op_failure_toast_bridge(
    toast_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
) -> Arc<dyn Fn(String) + Send + Sync> {
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<String>();

    // GPUI side: drain mpsc on the main thread, push a CommandFailed toast.
    async_cx
        .spawn(async move |cx| {
            use futures::StreamExt;
            while let Some(detail) = rx.next().await {
                let _ = cx.update_window(window_handle, |_, _window, cx| {
                    toast_state.update(cx, |s, cx| {
                        s.push_toast(DegradedToast {
                            kind: ToastKind::Local(LocalToastKind::CommandFailed),
                            subject: "command".into(),
                            detail: detail.into(),
                            condition: None,
                            refusals: None,
                            question: None,
                        });
                        cx.emit(NotifyShareUi);
                        cx.notify();
                    });
                });
            }
        })
        .detach();

    // The sink the engine calls off-thread: forward into the mpsc channel.
    Arc::new(move |detail: String| {
        let _ = tx.unbounded_send(detail);
    })
}

// ─── Pending connector-write approval (leases/read-write ruling, inc 4c) ────

/// GPUI global holding the shared [`PendingWriteStore`] so the render pass and
/// the approve dispatcher can reach it without threading it through every
/// window-launch signature — mirrors [`DegradedToastSink`]/[`ShareTrigger`].
/// Installed in `main.rs` from the DI-resolved handle when MCP integrations are
/// configured.
#[derive(Clone)]
pub struct PendingWritesGlobal(pub Arc<PendingWriteStore>);

impl gpui::Global for PendingWritesGlobal {}

/// Spawn the pending-write bus → GPUI bridge, read like
/// [`spawn_degraded_bus_bridge`]. Each [`PendingWriteEvent`] pushes a
/// disclosure toast and triggers a re-render; the panel itself reads live state
/// via [`PendingWriteStore::list`], so the event only needs to nudge the UI.
pub fn spawn_pending_writes_bridge(
    store: Arc<PendingWriteStore>,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
) {
    use futures::StreamExt;

    let events = futures::stream::unfold(store.subscribe(), |mut bus_rx| async move {
        match bus_rx.recv().await {
            Ok(event) => Some((pending_event_toast(&event), bus_rx)),
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!("[pending-writes] bus lagged by {n} events");
                Some((pending_events_lost_toast(n), bus_rx))
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                tracing::info!("[pending-writes] bus closed; bridge exiting");
                None
            }
        }
    });
    let mut rx = holon_frontend::render_epoch::hand_off(
        Some(watermark),
        "pending-write bus",
        Box::pin(events),
    );

    async_cx
        .spawn(async move |cx| {
            while let Some(toast) = rx.next().await {
                let _ = cx.update_window(window_handle, |_, _window, cx| {
                    share_state.update(cx, |s, cx| {
                        s.push_toast(toast.clone());
                        cx.emit(NotifyShareUi);
                        cx.notify();
                    });
                });
            }
        })
        .detach();
}

/// Discloses pending-write events the bridge could not read: a lost
/// outcome-unknown notice must not vanish silently.
fn pending_events_lost_toast(n: u64) -> DegradedToast {
    DegradedToast {
        kind: ToastKind::Local(LocalToastKind::ConnectorWriteEventsLost),
        subject: "pending-write bus".to_string(),
        detail: format!(
            "{n} connector write events were lost; check the pending panel and verify outcomes on the remote"
        )
        .into(),
        condition: None,
        refusals: None,
        question: None,
    }
}

/// Build the disclosure toast for a pending-write event.
fn pending_event_toast(event: &PendingWriteEvent) -> DegradedToast {
    match event.kind {
        PendingWriteEventKind::AwaitingConfirmation => DegradedToast {
            kind: ToastKind::Local(LocalToastKind::ConnectorWritePending),
            subject: event.connector.clone(),
            detail: format!(
                "{} ({}) — approve in the pending panel",
                event.display, event.tool
            )
            .into(),
            condition: None,
            refusals: None,
            question: None,
        },
        PendingWriteEventKind::OutcomeUnknown => DegradedToast {
            kind: ToastKind::Local(LocalToastKind::ConnectorWriteOutcomeUnknown),
            subject: event.connector.clone(),
            detail: format!(
                "{} ({}) — {}; verify on the remote",
                event.display, event.tool, event.detail
            )
            .into(),
            condition: None,
            refusals: None,
            question: None,
        },
    }
}

/// Dispatch approval of a queued `once_only` connector write (increment 4c).
/// Compare-and-take on the shared store, then re-dispatch through
/// `session.execute_operation` — the SAME chokepoint — with the stored call.
/// Only the single winning approval re-dispatches (the store's `confirm` is a
/// one-shot); a failed re-dispatch surfaces a loud toast.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_approve(
    session: Arc<FrontendSession>,
    store: Arc<PendingWriteStore>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
    intent_key: String,
) {
    let (tx, rx) = futures::channel::oneshot::channel::<Result<(), String>>();
    let run = if !store.confirm(&intent_key) {
        Err(format!(
            "no once_only write awaiting confirmation for intent '{intent_key}' (already \
             approved, dispatched, or unknown-outcome)"
        ))
    } else {
        match store.stored_call(&intent_key) {
            Some((entity_name, op_name, params)) => {
                // StorageEntity keys are `Arc<str>`; the session API takes
                // `HashMap<String, Value>`. The key/value strings survive the
                // round-trip, so the chokepoint re-mints the SAME intent key.
                let params: std::collections::HashMap<String, Value> = params
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect();
                Ok(session.execute_operation(&entity_name, &op_name, params))
            }
            None => Err(format!(
                "confirmed intent '{intent_key}' has no stored call — cannot re-dispatch"
            )),
        }
    };
    let owed = watermark.register_check("approve result", || true);
    rt_handle.spawn(async move {
        let outcome = match run {
            Ok(run) => run.await.map(|_| ()).map_err(|e| format!("{e:#}")),
            Err(e) => Err(e),
        };
        let _ = tx.send(outcome);
    });

    async_cx
        .spawn(async move |cx| {
            let _owed = owed;
            let outcome = rx.await;
            let _ = cx.update_window(window_handle, |_, _window, cx| {
                share_state.update(cx, |s, cx| {
                    if let Ok(Err(e)) = outcome {
                        s.push_toast(DegradedToast {
                            kind: ToastKind::Local(LocalToastKind::ConnectorWriteOutcomeUnknown),
                            subject: "connector-write".into(),
                            detail: format!("approve failed: {e}").into(),
                            condition: None,
                            refusals: None,
                            question: None,
                        });
                    }
                    // Success is silent here; the panel re-reads store state
                    // (the row leaves AwaitingConfirmation) and disappears.
                    cx.emit(NotifyShareUi);
                    cx.notify();
                });
            });
        })
        .detach();
}

// ─── Op dispatchers (tokio-side + GPUI-side result routing) ─────────────────

pub fn dispatch_share(
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
    block_id: String,
) {
    let (tx, rx) = futures::channel::oneshot::channel::<Result<ShareTicket, String>>();
    let mut params = std::collections::HashMap::new();
    params.insert("id".to_string(), Value::String(block_id));
    // State-only sharing: "full" retention would ship the whole forked
    // oplog (including pruned sibling subtrees' content) to the accepter —
    // a whole-vault history leak. "none" exports current state only.
    // See docs/Reference/SUBTREE_SHARING.md B1.
    params.insert("retention".to_string(), Value::String("none".to_string()));
    let run = session.execute_operation(&EntityName::new("tree"), "share_subtree", params);
    let owed = watermark.register_check("share result", || true);
    rt_handle.spawn(async move {
        let result = run.await;
        let outcome = match result.map(|out| out.response) {
            Ok(Some(v)) => ShareTicket::from_value(&v).map_err(|e| format!("{e:#}")),
            Ok(None) => Err("share_subtree returned no response".to_string()),
            Err(e) => Err(format!("{e:#}")),
        };
        let _ = tx.send(outcome);
    });

    async_cx
        .spawn(async move |cx| {
            let _owed = owed;
            let outcome = rx.await;
            let _ = cx.update_window(window_handle, |_, _window, cx| {
                share_state.update(cx, |s, cx| {
                    match outcome {
                        Ok(Ok(ticket)) => s.open_share(ticket),
                        Ok(Err(e)) => {
                            s.share_modal = None;
                            s.share_error = Some(e);
                        }
                        Err(_cancelled) => {
                            s.share_error =
                                Some("share_subtree task dropped before responding".into());
                        }
                    }
                    cx.emit(NotifyShareUi);
                    cx.notify();
                });
            });
        })
        .detach();
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_accept(
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
    parent_id: String,
    ticket: String,
) {
    let (tx, rx) = futures::channel::oneshot::channel::<Result<(), String>>();
    let mut params = std::collections::HashMap::new();
    params.insert("parent_id".to_string(), Value::String(parent_id));
    params.insert("ticket".to_string(), Value::String(ticket));
    let run = session.execute_operation(&EntityName::new("tree"), "accept_shared_subtree", params);
    let owed = watermark.register_check("accept result", || true);
    rt_handle.spawn(async move {
        let result = run.await;
        let outcome = match result {
            Ok(_) => Ok(()),
            Err(e) => Err(format!("{e:#}")),
        };
        let _ = tx.send(outcome);
    });

    async_cx
        .spawn(async move |cx| {
            let _owed = owed;
            let outcome = rx.await;
            let _ = cx.update_window(window_handle, |_, _window, cx| {
                share_state.update(cx, |s, cx| {
                    match outcome {
                        Ok(Ok(())) => s.close_accept(),
                        Ok(Err(e)) => s.accept_error = Some(e),
                        Err(_) => {
                            s.accept_error = Some("accept_shared_subtree task dropped".into());
                        }
                    }
                    cx.emit(NotifyShareUi);
                    cx.notify();
                });
            });
        })
        .detach();
}

/// What one undo/redo press owes the user, if anything.
struct UndoDisclosure {
    kind: LocalToastKind,
    detail: String,
    /// A consumed no-op entry is a degraded press; a DROPPED step and a failed
    /// request are errors.
    warn_only: bool,
}

/// Map an undo/redo outcome to its disclosure. `None` = nothing to say: the
/// press did its job, and for `Applied` the projection update is the feedback.
///
/// Extracted from the dispatch closure so the ROUTING — which outcome earns
/// which toast kind and which words — is pinned by a test instead of living
/// only inside a GPUI window callback. `StaleDropped` must NOT share a kind
/// with the failure arms: a step that is gone forever and a press that did not
/// work call for different actions from the reader.
fn undo_disclosure(
    label: &str,
    outcome: &Result<Result<holon_api::UndoOutcome, String>, futures::channel::oneshot::Canceled>,
) -> Option<UndoDisclosure> {
    match outcome {
        Ok(Ok(holon_api::UndoOutcome::Applied | holon_api::UndoOutcome::Empty)) => None,
        Ok(Ok(holon_api::UndoOutcome::NoChange)) => Some(UndoDisclosure {
            kind: LocalToastKind::UndoFailed,
            detail: format!("{label}: entry made no change (no-op)"),
            warn_only: true,
        }),
        Ok(Ok(holon_api::UndoOutcome::StaleDropped { reason })) => Some(UndoDisclosure {
            kind: LocalToastKind::UndoStepDropped,
            detail: holon_api::undo_step_dropped_detail(label, reason),
            warn_only: false,
        }),
        Ok(Err(e)) => Some(UndoDisclosure {
            kind: LocalToastKind::UndoFailed,
            detail: format!("{label}: {e}"),
            warn_only: false,
        }),
        Err(_cancelled) => Some(UndoDisclosure {
            kind: LocalToastKind::UndoFailed,
            detail: format!("{label}: task dropped before responding"),
            warn_only: false,
        }),
    }
}

/// Undo/redo dispatch, cmd-z / cmd-shift-z.
///
/// Same tokio-side-compute + oneshot + GPUI-side-toast shape as
/// `dispatch_share`/`dispatch_accept` above: the engine call runs on the
/// tokio runtime (`rt_handle`), the result crosses to the GPUI executor via
/// a oneshot channel, and only a genuine `Err` produces a user-visible
/// toast — `Applied` is silent (the projection update is the feedback) and
/// `Empty` only logs at debug level.
// Renders from many independently-owned pieces of view state; grouping them
// is a view refactor, not a lint fix.
#[allow(clippy::too_many_arguments)]
fn dispatch_undo_redo(
    is_redo: bool,
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    journal: Arc<DispatchJournal>,
    reseed: holon_frontend::reactive::AuthorityReseedHandle,
    async_cx: &AsyncApp,
) {
    // Undo/redo run `FrontendSession::undo` directly — they never reach
    // `dispatch_intent`, so without this the dispatch journal (and every
    // reply reading it) would report a working cmd+z as "nothing ran".
    let journal_seq = journal.record_window_action(if is_redo { "redo" } else { "undo" });
    // Taken HERE, on the press, because the round trip below is a real DB call:
    // the row that holds focus and the buffer state at resolution time are not
    // the ones the replay acted on.
    let reseed_gesture = reseed.capture();
    let (tx, rx) = futures::channel::oneshot::channel::<Result<holon_api::UndoOutcome, String>>();
    let owed = watermark.register_check(
        if is_redo {
            "redo result"
        } else {
            "undo result"
        },
        || true,
    );
    rt_handle.spawn(async move {
        let result = if is_redo {
            session.redo().await
        } else {
            session.undo().await
        };
        let _ = tx.send(result.map_err(|e| format!("{e:#}")));
    });

    async_cx
        .spawn(async move |cx| {
            let _owed = owed;
            let outcome = rx.await;
            let label = if is_redo { "redo" } else { "undo" };
            // The replay rewrote the store under the row that held focus at the
            // press. Its open editor is skipped by every convergence channel
            // while focused, so without this its stale buffer survives — and
            // the next keystroke commits it over the restored content.
            //
            // The outcome is BOUND, not dropped: `ReseedArm` is `#[must_use]`
            // precisely because discarding it is how a skipped re-seed becomes
            // invisible. `arm` discloses it (it holds the target row); this
            // scope adds it to the press's own line so one log entry answers
            // "did the gesture run, and did the row re-seed".
            let reseed = matches!(outcome, Ok(Ok(holon_api::UndoOutcome::Applied)))
                .then(|| reseed_gesture.arm(label));
            let disclosure = undo_disclosure(label, &outcome);
            match &disclosure {
                None => tracing::debug!("[{label}] ran; re-seed {reseed:?}"),
                Some(d) if d.warn_only => tracing::warn!("[{label}] {}", d.detail),
                Some(d) => tracing::error!("[{label}] {}", d.detail),
            }
            // Every press settles the journal entry: no disclosure = the action
            // ran (an empty stack is a legitimate outcome of running it), a
            // disclosure = it did not do its job, verbatim reason attached.
            journal.settle(
                journal_seq,
                match &disclosure {
                    None => Ok(()),
                    Some(d) => Err(d.detail.clone()),
                },
            );
            if let Some(d) = disclosure {
                let _ = cx.update_window(window_handle, |_, _window, cx| {
                    share_state.update(cx, |s, cx| {
                        s.push_toast(DegradedToast {
                            kind: ToastKind::Local(d.kind),
                            subject: "undo".into(),
                            detail: d.detail.into(),
                            condition: None,
                            refusals: None,
                            question: None,
                        });
                        cx.emit(NotifyShareUi);
                        cx.notify();
                    });
                });
            }
        })
        .detach();
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_undo(
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    journal: Arc<DispatchJournal>,
    reseed: holon_frontend::reactive::AuthorityReseedHandle,
    async_cx: &AsyncApp,
) {
    dispatch_undo_redo(
        false,
        session,
        rt_handle,
        watermark,
        share_state,
        window_handle,
        journal,
        reseed,
        async_cx,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_redo(
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    journal: Arc<DispatchJournal>,
    reseed: holon_frontend::reactive::AuthorityReseedHandle,
    async_cx: &AsyncApp,
) {
    dispatch_undo_redo(
        true,
        session,
        rt_handle,
        watermark,
        share_state,
        window_handle,
        journal,
        reseed,
        async_cx,
    );
}

// ─── Rendering ──────────────────────────────────────────────────────────────

/// Theme values needed by the overlays.
#[derive(Clone, Copy)]
pub struct OverlayTheme {
    pub bg: Hsla,
    pub border: Hsla,
    pub fg: Hsla,
    pub muted_fg: Hsla,
}

/// Render every overlay (share/accept/quarantine modals + toast stack) for
/// the current state. Caller stacks these on top of the main content.
#[allow(clippy::too_many_arguments)]
pub fn render_overlays(
    state: &ShareUiState,
    share_state: Entity<ShareUiState>,
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    rt_handle: tokio::runtime::Handle,
    window_handle: AnyWindowHandle,
    async_cx: AsyncApp,
    pending_store: Option<Arc<PendingWriteStore>>,
    bounds: crate::geometry::BoundsRegistry,
    theme: OverlayTheme,
    // Viewport size in px. The toast stack sizes itself to BOTH: a stack taller
    // than the window paints its top entries at zero height, and a box wider
    // than the window starts at a negative x — it is anchored right, so what
    // overflows is the left of every line, headline first.
    viewport_width: f32,
    viewport_height: f32,
) -> Vec<AnyElement> {
    let mut overlays: Vec<AnyElement> = Vec::new();
    let watermark = engine.ui_watermark().clone();

    // Pending connector-write approval panel (leases/read-write ruling, inc
    // 4c). Built first, from clones, so the modal branches below can still
    // consume `session`/`async_cx`/`share_state` by value. Pushed after the
    // modals so it sits above content. Shows writes awaiting confirmation and
    // disclosed outcome-unknown entries; both must be visible.
    let pending_panel: Option<AnyElement> = pending_store.as_ref().and_then(|store| {
        let rows: Vec<PendingWriteView> = store
            .list()
            .into_iter()
            .filter(|r| {
                matches!(
                    r.state,
                    PendingState::AwaitingConfirmation | PendingState::OutcomeUnknown { .. }
                )
            })
            .collect();
        if rows.is_empty() {
            None
        } else {
            Some(render_pending_writes_panel(
                rows,
                session.clone(),
                store.clone(),
                rt_handle.clone(),
                engine.ui_watermark().clone(),
                window_handle,
                async_cx.clone(),
                share_state.clone(),
                theme,
            ))
        }
    });

    if let Some(ticket) = &state.share_modal {
        overlays.push(render_share_modal(ticket, share_state.clone(), theme));
    } else if let Some(e) = &state.share_error {
        overlays.push(render_error_modal(
            "Share failed",
            e,
            share_state.clone(),
            |s| s.share_error = None,
            theme,
        ));
    }

    if state.show_accept_modal {
        overlays.push(render_accept_modal(
            state.accept_error.as_deref(),
            share_state.clone(),
            session.clone(),
            engine,
            rt_handle.clone(),
            window_handle,
            async_cx.clone(),
            theme,
        ));
    }

    for (idx, q) in state.quarantines.iter().enumerate() {
        overlays.push(render_quarantine_modal(idx, q, share_state.clone(), theme));
    }

    if let Some(panel) = pending_panel {
        overlays.push(panel);
    }

    // Last, so nothing paints over the previous-run toast: the window
    // acknowledges its records once it lies inside the viewport.
    if !state.toasts.is_empty() {
        let answer_state = share_state.clone();
        let answer =
            move |choice: FileSyncChoice, subject: String, saw: String, _: &mut gpui::App| {
                dispatch_remedy(
                    choice.op(),
                    std::collections::HashMap::from([
                        ("subject".to_string(), Value::String(subject)),
                        ("saw".to_string(), Value::String(saw)),
                    ]),
                    session.clone(),
                    rt_handle.clone(),
                    watermark.clone(),
                    answer_state.clone(),
                    window_handle,
                    &async_cx,
                );
            };
        overlays.push(render_toast_stack(
            &state.toasts,
            share_state,
            state.previous_runs_shown_on.is_some(),
            answer,
            bounds.clone(),
            theme,
            viewport_width,
            viewport_height,
        ));
    }

    overlays
}

/// The sticky bar for blocks a pair could not re-import (D94.a), for the
/// caller to place directly under the window's title row.
///
/// Without a dismiss control: the archive is the only copy of what it names,
/// and the button beside it is the only thing that brings that content into the
/// store. It therefore stands for as long as blocks are owed, which is why it
/// takes a band of the page's flow instead of a place in the overlay stack.
#[allow(clippy::too_many_arguments)]
pub fn render_deferred_reimport_bar(
    state: &ShareUiState,
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
    bounds: crate::geometry::BoundsRegistry,
    theme: OverlayTheme,
) -> Option<AnyElement> {
    let deferred = state.deferred_reimport.as_ref()?;
    let async_cx = async_cx.clone();
    let headline = deferred_reimport_headline(deferred);
    let where_they_are = deferred_reimport_location(deferred);
    let banner = div()
        .id("deferred-reimport-banner")
        .w_full()
        .flex_shrink_0()
        .px_3()
        .py_2()
        .bg(theme.bg)
        .border_l_4()
        .border_b_1()
        .border_color(gpui::rgba(0xef4444ff))
        .text_color(theme.fg)
        .text_size(px(12.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(banner_text(
                    DEFERRED_REIMPORT_HEADLINE,
                    &bounds,
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(gpui::rgba(0xef4444ff)),
                    &headline,
                ))
                .child(banner_text(
                    DEFERRED_REIMPORT_LOCATION,
                    &bounds,
                    div().text_color(theme.muted_fg),
                    &where_they_are,
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .child(copy_button(
                    DEFERRED_REIMPORT_COPY.to_string(),
                    format!("{headline}\n{where_they_are}"),
                    &bounds,
                ))
                .child(
                    crate::geometry::TransparentTracker::new(
                        DEFERRED_REIMPORT_RETRY.to_string(),
                        "deferred_reimport_retry",
                        bounds.clone(),
                        div()
                            .id("deferred-reimport-retry")
                            .ml_3()
                            .px_3()
                            .py_1()
                            .rounded(px(6.0))
                            .bg(gpui::rgba(0x22c55eff))
                            .text_color(gpui::rgba(0x000000cc))
                            .cursor_pointer()
                            .child(RETRY_LABEL)
                            .on_mouse_down(MouseButton::Left, move |_, _, _| {
                                dispatch_retry_reimport(
                                    session.clone(),
                                    rt_handle.clone(),
                                    watermark.clone(),
                                    share_state.clone(),
                                    window_handle,
                                    &async_cx,
                                );
                            })
                            .into_any_element(),
                    )
                    .with_displayed_text(RETRY_LABEL),
                ),
        )
        .into_any_element();

    Some(
        crate::geometry::TransparentTracker::new(
            DEFERRED_REIMPORT_BANNER.to_string(),
            "deferred_reimport_banner",
            bounds,
            banner,
        )
        .with_displayed_text(format!("{headline} {where_they_are}"))
        .into_any_element(),
    )
}

/// Bounds-tracked ids. The banner has no command and no keybinding, so these
/// are the only handles a window test has on it and on the one action that
/// lifts it.
pub const DEFERRED_REIMPORT_BANNER: &str = "deferred-reimport-banner";
pub const DEFERRED_REIMPORT_RETRY: &str = "deferred-reimport-retry";
pub const DEFERRED_REIMPORT_COPY: &str = "deferred-reimport-copy";
pub const DEFERRED_REIMPORT_HEADLINE: &str = "deferred-reimport-headline";
pub const DEFERRED_REIMPORT_LOCATION: &str = "deferred-reimport-location";

/// The label of every disclosure's copy control.
pub const COPY_LABEL: &str = "Copy";

/// A control that puts `text` on the clipboard and confirms with an info toast.
/// On Android the clipboard is a stub until Android has a clipboard.
pub(crate) fn copy_button(
    id: String,
    text: String,
    bounds: &crate::geometry::BoundsRegistry,
) -> AnyElement {
    crate::geometry::TransparentTracker::new(
        id.clone(),
        "copy_button",
        bounds.clone(),
        div()
            .id(SharedString::from(id))
            .flex_none()
            .ml_3()
            .px_3()
            .py_1()
            .rounded(px(6.0))
            .bg(gpui::rgba(0xa3a3a3ff))
            .text_color(gpui::rgba(0x000000cc))
            .cursor_pointer()
            .child(COPY_LABEL)
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                DegradedToastSink::push(
                    DegradedToast {
                        kind: ToastKind::Local(LocalToastKind::Info),
                        subject: "ui".into(),
                        detail: "Copied to clipboard".into(),
                        condition: None,
                        refusals: None,
                        question: None,
                    },
                    cx,
                );
                cx.stop_propagation();
            })
            .into_any_element(),
    )
    .with_displayed_text(COPY_LABEL)
    .into_any_element()
}

/// One text line of a banner, tracked on its own: the banner box is clipped
/// at the window edge, so only the text's own bounds show where it ends.
pub(crate) fn banner_text(
    id: &str,
    bounds: &crate::geometry::BoundsRegistry,
    el: gpui::Div,
    text: &str,
) -> AnyElement {
    crate::geometry::TransparentTracker::new(
        id.to_string(),
        "banner_text",
        bounds.clone(),
        el.child(text.to_string()).into_any_element(),
    )
    .with_displayed_text(text)
    .into_any_element()
}

/// The words on the button, shared with the tracker so the painted text and
/// the rendered label cannot drift apart.
const RETRY_LABEL: &str = "Retry re-import";

/// What the banner says is wrong. Split out so the text a window test reads
/// back is the text the user sees.
fn deferred_reimport_headline(deferred: &DeferredReimport) -> String {
    format!(
        "{} block(s) from this device are not in the paired store",
        deferred.orphans
    )
}

/// Where the blocks the headline counts actually are.
fn deferred_reimport_location(deferred: &DeferredReimport) -> String {
    format!(
        "Nothing in the store can parent them. They are kept in {}",
        deferred.archive
    )
}

/// Bounds-tracked ids of the device-key banner and its buttons.
pub const DEVICE_KEY_BANNER: &str = "device-key-banner";
/// The scrolled column that holds the deferred-reimport and device-key banners.
pub const BANNER_COLUMN: &str = "banner-column";
pub const DEVICE_KEY_HEADLINE: &str = "device-key-headline";
pub const DEVICE_KEY_BODY: &str = "device-key-body";
pub const DEVICE_KEY_ACTION: &str = "device-key-action";
pub const DEVICE_KEY_CONFIRM: &str = "device-key-confirm";
pub const DEVICE_KEY_CANCEL: &str = "device-key-cancel";
pub const DEVICE_KEY_COPY: &str = "device-key-copy";

const DEVICE_KEY_RETRY_LABEL: &str = "Read the device key again";
const DEVICE_KEY_NEW_LABEL: &str = "Create a new device key…";
const DEVICE_KEY_CONFIRM_LABEL: &str = "Create a new device key";
const DEVICE_KEY_CANCEL_LABEL: &str = "Cancel";
const DEVICE_KEY_CONFIRM_TEXT: &str = "Create a new device key? This device gets a new peer \
     identity: paired devices and share rosters must pair or enroll it again. The unreadable \
     entry is kept in the keychain.";

fn device_key_button(
    id: &'static str,
    label: &'static str,
    color: u32,
    bounds: crate::geometry::BoundsRegistry,
    on_click: impl Fn(&mut gpui::App) + 'static,
) -> AnyElement {
    crate::geometry::TransparentTracker::new(
        id.to_string(),
        "device_key_button",
        bounds,
        div()
            .id(id)
            .ml_3()
            .px_3()
            .py_1()
            .rounded(px(6.0))
            .bg(gpui::rgba(color))
            .text_color(gpui::rgba(0x000000cc))
            .cursor_pointer()
            .child(label)
            .on_mouse_down(MouseButton::Left, move |_, _, cx| on_click(cx))
            .into_any_element(),
    )
    .with_displayed_text(label)
    .into_any_element()
}

/// The banner of a device-key condition. A new key replaces the peer
/// identity, so the corrupt case asks for a confirmation before it runs.
#[allow(clippy::too_many_arguments)]
pub fn render_device_key_bar(
    state: &ShareUiState,
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
    bounds: crate::geometry::BoundsRegistry,
    theme: OverlayTheme,
) -> Option<AnyElement> {
    let bar = state.device_key.as_ref()?;
    let async_cx = async_cx.clone();
    let text = if bar.confirming {
        DEVICE_KEY_CONFIRM_TEXT.to_string()
    } else {
        bar.body.join(" ")
    };
    let set_confirming = |share_state: Entity<ShareUiState>, confirming: bool| {
        move |cx: &mut gpui::App| {
            share_state.update(cx, |s, cx| {
                if let Some(bar) = s.device_key.as_mut() {
                    bar.confirming = confirming;
                }
                cx.notify();
            });
        }
    };
    let remedy_state = share_state.clone();
    let remedy = move |op: OpId| {
        let (session, rt_handle, watermark, share_state, async_cx) = (
            session.clone(),
            rt_handle.clone(),
            watermark.clone(),
            remedy_state.clone(),
            async_cx.clone(),
        );
        move |_: &mut gpui::App| {
            dispatch_remedy(
                op,
                std::collections::HashMap::new(),
                session.clone(),
                rt_handle.clone(),
                watermark.clone(),
                share_state.clone(),
                window_handle,
                &async_cx,
            )
        }
    };
    let buttons: Vec<AnyElement> = match (bar.problem, bar.confirming) {
        (DeviceKeyProblem::Unavailable, _) => vec![device_key_button(
            DEVICE_KEY_ACTION,
            DEVICE_KEY_RETRY_LABEL,
            0x22c55eff,
            bounds.clone(),
            remedy(OpId::LoadDeviceKey),
        )],
        (DeviceKeyProblem::Corrupt, false) => vec![device_key_button(
            DEVICE_KEY_ACTION,
            DEVICE_KEY_NEW_LABEL,
            0x22c55eff,
            bounds.clone(),
            set_confirming(share_state.clone(), true),
        )],
        (DeviceKeyProblem::Corrupt, true) => vec![
            device_key_button(
                DEVICE_KEY_CONFIRM,
                DEVICE_KEY_CONFIRM_LABEL,
                0xef4444ff,
                bounds.clone(),
                remedy(OpId::CreateDeviceKey),
            ),
            device_key_button(
                DEVICE_KEY_CANCEL,
                DEVICE_KEY_CANCEL_LABEL,
                0xa3a3a3ff,
                bounds.clone(),
                set_confirming(share_state.clone(), false),
            ),
        ],
    };
    let banner = div()
        .id(DEVICE_KEY_BANNER)
        .w_full()
        .flex_shrink_0()
        .px_3()
        .py_2()
        .bg(theme.bg)
        .border_l_4()
        .border_b_1()
        .border_color(gpui::rgba(0xef4444ff))
        .text_color(theme.fg)
        .text_size(px(12.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(banner_text(
                    DEVICE_KEY_HEADLINE,
                    &bounds,
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(gpui::rgba(0xef4444ff)),
                    &bar.headline,
                ))
                .child(banner_text(
                    DEVICE_KEY_BODY,
                    &bounds,
                    div().text_color(theme.muted_fg),
                    &text,
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .child(copy_button(
                    DEVICE_KEY_COPY.to_string(),
                    format!("{}\n{text}", bar.headline),
                    &bounds,
                ))
                .children(buttons),
        )
        .into_any_element();
    Some(
        crate::geometry::TransparentTracker::new(
            DEVICE_KEY_BANNER.to_string(),
            "device_key_banner",
            bounds,
            banner,
        )
        .with_displayed_text(format!("{} {text}", bar.headline))
        .into_any_element(),
    )
}

/// Re-run the re-import a boot deferred. The banner clears itself only through
/// the bus (the op clears the condition on success), so a retry that refuses
/// again leaves it standing and adds a toast saying why.
pub fn dispatch_retry_reimport(
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
) {
    dispatch_remedy(
        OpId::PairRetryReimport,
        std::collections::HashMap::new(),
        session,
        rt_handle,
        watermark,
        share_state,
        window_handle,
        async_cx,
    );
}

/// Runs `op` as the user's gesture. Success lifts its condition through the
/// bus; a refusal adds a toast saying why.
#[expect(
    clippy::too_many_arguments,
    reason = "the handles that a click needs, and the operation"
)]
fn dispatch_remedy(
    op: OpId,
    params: std::collections::HashMap<String, Value>,
    session: Arc<FrontendSession>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    share_state: Entity<ShareUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
) {
    let (tx, rx) = futures::channel::oneshot::channel::<Result<(), String>>();
    let run = session.execute_operation(&EntityName::new(op.entity()), op.op(), params);
    let owed = watermark.register_check(format!("{} result", op.op()), || true);
    rt_handle.spawn(async move {
        let result = run.await;
        let _ = tx.send(result.map(|_| ()).map_err(|e| format!("{e:#}")));
    });

    async_cx
        .spawn(async move |cx| {
            let _owed = owed;
            let outcome = rx.await;
            let detail = match outcome {
                Ok(Ok(())) => return,
                Ok(Err(e)) => e,
                Err(_cancelled) => format!("{} task dropped before responding", op.op()),
            };
            let _ = cx.update_window(window_handle, |_, _window, cx| {
                share_state.update(cx, |s, cx| {
                    s.push_toast(DegradedToast {
                        kind: ToastKind::Local(LocalToastKind::CommandFailed),
                        subject: op.entity().into(),
                        detail: detail.into(),
                        condition: None,
                        refusals: None,
                        question: None,
                    });
                    cx.emit(NotifyShareUi);
                    cx.notify();
                });
            });
        })
        .detach();
}

/// Render the pending connector-write approval panel (leases/read-write ruling,
/// increment 4c). One card per `AwaitingConfirmation` intent (with an Approve
/// button that re-dispatches through the chokepoint) and per `OutcomeUnknown`
/// intent (disclosed, no auto-retry — the human verifies on the remote).
#[allow(clippy::too_many_arguments)]
fn render_pending_writes_panel(
    rows: Vec<PendingWriteView>,
    session: Arc<FrontendSession>,
    store: Arc<PendingWriteStore>,
    rt_handle: tokio::runtime::Handle,
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    window_handle: AnyWindowHandle,
    async_cx: AsyncApp,
    share_state: Entity<ShareUiState>,
    theme: OverlayTheme,
) -> AnyElement {
    let mut panel = div()
        .id("pending-writes-panel")
        .absolute()
        .top(px(16.0))
        .right(px(16.0))
        .flex()
        .flex_col()
        .gap_2()
        .min_w(px(300.0))
        .max_w(px(420.0));

    panel = panel.child(
        div()
            .text_size(px(12.0))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(theme.fg)
            .child(format!("Connector writes ({})", rows.len())),
    );

    for row in rows {
        let awaiting = matches!(row.state, PendingState::AwaitingConfirmation);
        let (bar, title) = if awaiting {
            (gpui::rgba(0xfbbf24ff), "Awaiting approval")
        } else {
            (gpui::rgba(0xef4444ff), "Outcome unknown — verify on remote")
        };
        let detail = match &row.state {
            PendingState::OutcomeUnknown { detail } => {
                format!("{} · {} · {}", row.display, row.tool, detail)
            }
            _ => format!("{} · {} · {}", row.display, row.tool, row.connector),
        };

        let mut card = div()
            .id(SharedString::from(format!("pending-{}", row.intent_key)))
            .px_3()
            .py_2()
            .rounded(px(6.0))
            .bg(theme.bg)
            .border_l_4()
            .border_1()
            .border_color(bar)
            .text_color(theme.fg)
            .text_size(px(12.0))
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(bar)
                    .child(title),
            )
            .child(div().text_color(theme.muted_fg).child(detail));

        if awaiting {
            let session = session.clone();
            let store = store.clone();
            let rt_handle = rt_handle.clone();
            let watermark = watermark.clone();
            let share_state = share_state.clone();
            let async_cx = async_cx.clone();
            let key = row.intent_key.clone();
            card = card.child(
                div()
                    .id(SharedString::from(format!("approve-{}", row.intent_key)))
                    .mt_1()
                    .px_3()
                    .py_1()
                    .rounded(px(6.0))
                    .bg(gpui::rgba(0x22c55eff))
                    .text_color(gpui::rgba(0x000000cc))
                    .cursor_pointer()
                    .w(px(96.0))
                    .child("Approve")
                    .on_mouse_down(MouseButton::Left, move |_, _, _| {
                        dispatch_approve(
                            session.clone(),
                            store.clone(),
                            rt_handle.clone(),
                            watermark.clone(),
                            share_state.clone(),
                            window_handle,
                            &async_cx,
                            key.clone(),
                        );
                    }),
            );
        }

        panel = panel.child(card);
    }

    panel.into_any_element()
}

fn overlay_backdrop(id: &str) -> Stateful<gpui::Div> {
    div()
        .id(SharedString::from(format!("{id}-backdrop")))
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .bg(gpui::rgba(0x00000088))
        .flex()
        .items_center()
        .justify_center()
        // Inset so the capped-width panel keeps a margin on narrow (phone)
        // viewports instead of running off both screen edges.
        .p(px(16.0))
}

fn modal_panel(id: &str, width: f32, theme: OverlayTheme) -> Stateful<gpui::Div> {
    div()
        .id(SharedString::from(format!("{id}-panel")))
        // `width` is a MAX, not a demand: on a phone (~402pt) the panel becomes
        // a full-width card; on desktop it caps at `width`. Fixes the accept/
        // share/quarantine/error dialogs overflowing the mobile viewport.
        .w_full()
        .max_w(px(width))
        .max_h(px(720.0))
        .overflow_y_scroll()
        .bg(theme.bg)
        .rounded(px(12.0))
        .border_1()
        .border_color(theme.border)
        .shadow_lg()
        .p(px(24.0))
        .flex()
        .flex_col()
        .gap_3()
}

fn render_share_modal(
    ticket: &ShareTicket,
    share_state: Entity<ShareUiState>,
    theme: OverlayTheme,
) -> AnyElement {
    let ticket_text = ticket.ticket.clone();
    let ticket_for_copy = ticket_text.clone();
    let shared_tree_id = ticket.shared_tree_id.clone();
    let mount_block_id = ticket.mount_block_id.clone();

    let close_a = share_state.clone();
    let close_b = share_state.clone();
    let copy_state = share_state.clone();

    overlay_backdrop("share-modal")
        .child(
            modal_panel("share-modal", 640.0, theme)
                .text_color(theme.fg)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .pb_2()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .text_size(px(18.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child("Subtree shared"),
                        )
                        .child(
                            div()
                                .id("share-modal-close")
                                .cursor_pointer()
                                .px_2()
                                .py_1()
                                .rounded(px(4.0))
                                .hover(|s| s.bg(gpui::rgba(0xffffff18)))
                                .child("✕")
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    close_a.update(cx, |s, cx| {
                                        s.close_share();
                                        cx.emit(NotifyShareUi);
                                        cx.notify();
                                    });
                                }),
                        ),
                )
                .child(
                    div()
                        .p_3()
                        .rounded(px(6.0))
                        .bg(gpui::rgba(0x80000020))
                        .border_1()
                        .border_color(gpui::rgba(0xa02020ff))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .child(BEARER_CAPABILITY_WARNING.to_string()),
                        ),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.muted_fg)
                        .child(format!(
                            "shared_tree_id: {shared_tree_id}   mount_block_id: {mount_block_id}"
                        )),
                )
                .child(
                    div()
                        .id("share-ticket-box")
                        .p_3()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(gpui::rgba(0x0000001a))
                        .text_size(px(11.0))
                        .text_color(theme.fg)
                        .child(ticket_text),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(
                            div()
                                .id("share-copy-button")
                                .cursor_pointer()
                                .px_3()
                                .py_2()
                                .rounded(px(6.0))
                                .bg(gpui::rgba(0x2563ebff))
                                .text_color(gpui::rgba(0xffffffff))
                                .text_size(px(13.0))
                                .hover(|s| s.bg(gpui::rgba(0x1d4ed8ff)))
                                .child("Copy ticket")
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        ticket_for_copy.clone(),
                                    ));
                                    copy_state.update(cx, |s, cx| {
                                        s.push_toast(DegradedToast {
                                            kind: ToastKind::Local(LocalToastKind::Info),
                                            subject: "ui".into(),
                                            detail: "Ticket copied to clipboard".into(),
                                            condition: None,
                                            refusals: None,
                                            question: None,
                                        });
                                        cx.emit(NotifyShareUi);
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            div()
                                .id("share-modal-dismiss")
                                .cursor_pointer()
                                .px_3()
                                .py_2()
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.border)
                                .text_size(px(13.0))
                                .child("Close")
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    close_b.update(cx, |s, cx| {
                                        s.close_share();
                                        cx.emit(NotifyShareUi);
                                        cx.notify();
                                    });
                                }),
                        ),
                )
                // Reserved space for degraded events that fire before dismissal.
                .child(
                    div()
                        .min_h(px(24.0))
                        .mt_2()
                        .text_size(px(12.0))
                        .text_color(gpui::rgba(0xd97706ff)),
                ),
        )
        .into_any_element()
}

// Renders from many independently-owned pieces of view state; grouping them
// is a view refactor, not a lint fix.
#[allow(clippy::too_many_arguments)]
fn render_accept_modal(
    inline_error: Option<&str>,
    share_state: Entity<ShareUiState>,
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    rt_handle: tokio::runtime::Handle,
    window_handle: AnyWindowHandle,
    async_cx: AsyncApp,
    theme: OverlayTheme,
) -> AnyElement {
    let close_a = share_state.clone();
    let close_b = share_state.clone();
    let paste_state = share_state.clone();
    let inline_error_owned = inline_error.map(|s| s.to_string());

    overlay_backdrop("accept-modal")
        .child(
            modal_panel("accept-modal", 640.0, theme)
                .text_color(theme.fg)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .pb_2()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .text_size(px(18.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child("Accept share ticket"),
                        )
                        .child(
                            div()
                                .id("accept-modal-close")
                                .cursor_pointer()
                                .px_2()
                                .py_1()
                                .rounded(px(4.0))
                                .hover(|s| s.bg(gpui::rgba(0xffffff18)))
                                .child("✕")
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    close_a.update(cx, |s, cx| {
                                        s.close_accept();
                                        cx.emit(NotifyShareUi);
                                        cx.notify();
                                    });
                                }),
                        ),
                )
                .child(div().text_size(px(13.0)).text_color(theme.muted_fg).child(
                    "Click 'Paste & accept' to read a ticket from the clipboard and attach the \
                     shared subtree under the currently focused block.",
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(
                            div()
                                .id("accept-paste-button")
                                .cursor_pointer()
                                .px_3()
                                .py_2()
                                .rounded(px(6.0))
                                .bg(gpui::rgba(0x2563ebff))
                                .text_color(gpui::rgba(0xffffffff))
                                .text_size(px(13.0))
                                .hover(|s| s.bg(gpui::rgba(0x1d4ed8ff)))
                                .child("Paste & accept")
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    let clip = cx
                                        .read_from_clipboard()
                                        .and_then(|c| c.text().map(|s| s.to_string()))
                                        .unwrap_or_default();
                                    let focused = engine
                                        .focused_block()
                                        .map(|u| u.as_str().to_string())
                                        .unwrap_or_default();
                                    if clip.trim().is_empty() {
                                        paste_state.update(cx, |s, cx| {
                                            s.accept_error = Some(
                                                "clipboard is empty; copy a ticket first".into(),
                                            );
                                            cx.emit(NotifyShareUi);
                                            cx.notify();
                                        });
                                        return;
                                    }
                                    if focused.is_empty() {
                                        paste_state.update(cx, |s, cx| {
                                            s.accept_error = Some(
                                                "no focused block; click a parent block first"
                                                    .into(),
                                            );
                                            cx.emit(NotifyShareUi);
                                            cx.notify();
                                        });
                                        return;
                                    }
                                    dispatch_accept(
                                        session.clone(),
                                        rt_handle.clone(),
                                        engine.ui_watermark().clone(),
                                        paste_state.clone(),
                                        window_handle,
                                        &async_cx,
                                        focused,
                                        clip.trim().to_string(),
                                    );
                                }),
                        )
                        .child(
                            div()
                                .id("accept-modal-dismiss")
                                .cursor_pointer()
                                .px_3()
                                .py_2()
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.border)
                                .text_size(px(13.0))
                                .child("Close")
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    close_b.update(cx, |s, cx| {
                                        s.close_accept();
                                        cx.emit(NotifyShareUi);
                                        cx.notify();
                                    });
                                }),
                        ),
                )
                .when_some(inline_error_owned, |this, e| {
                    this.child(
                        div()
                            .p_2()
                            .rounded(px(4.0))
                            .bg(gpui::rgba(0x80000030))
                            .text_size(px(12.0))
                            .text_color(gpui::rgba(0xfca5a5ff))
                            .child(format!("Error: {e}")),
                    )
                }),
        )
        .into_any_element()
}

fn render_quarantine_modal(
    idx: usize,
    q: &QuarantineEvent,
    share_state: Entity<ShareUiState>,
    theme: OverlayTheme,
) -> AnyElement {
    let shared_tree_id = q.subject.clone();
    let quarantine_path = q.quarantine_path.clone();
    let quarantine_path_copy = quarantine_path.clone();

    let red_bg: Hsla = gpui::rgba(0x7f1d1dff).into();
    let red_border: Hsla = gpui::rgba(0xef4444ff).into();
    let red_theme = OverlayTheme {
        bg: red_bg,
        border: red_border,
        fg: gpui::rgba(0xffffffff).into(),
        muted_fg: gpui::rgba(0xfecacaff).into(),
    };

    let close_state = share_state.clone();

    overlay_backdrop(&format!("quarantine-{idx}"))
        .child(
            modal_panel(&format!("quarantine-{idx}"), 600.0, red_theme)
                .text_color(red_theme.fg)
                .child(
                    div()
                        .text_size(px(18.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("Share snapshot could not be restored"),
                )
                .child(div().text_size(px(13.0)).child(format!(
                    "Share `{shared_tree_id}` could not be restored. Your edits before the \
                     corruption are quarantined at `{quarantine_path}`. Re-accept the ticket from \
                     the other peer to restore."
                )))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(
                            div()
                                .id(SharedString::from(format!("quarantine-dismiss-{idx}")))
                                .cursor_pointer()
                                .px_3()
                                .py_2()
                                .rounded(px(6.0))
                                .bg(gpui::rgba(0xffffff1a))
                                .border_1()
                                .border_color(theme.border)
                                .text_size(px(13.0))
                                .child("Dismiss")
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    close_state.update(cx, |s, cx| {
                                        s.dismiss_quarantine(idx);
                                        cx.emit(NotifyShareUi);
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("quarantine-copy-path-{idx}")))
                                .cursor_pointer()
                                .px_3()
                                .py_2()
                                .rounded(px(6.0))
                                .bg(gpui::rgba(0xffffff1a))
                                .text_size(px(13.0))
                                .child("Copy path")
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        quarantine_path_copy.clone(),
                                    ));
                                }),
                        ),
                ),
        )
        .into_any_element()
}

/// The stack's inset from the window edge, top and bottom.
const STACK_INSET: f32 = 16.0;
/// Vertical gap between two toast boxes (`gap_2`).
const TOAST_GAP_H: f32 = 8.0;
/// The "and N more" line, which is reserved before any toast is admitted.
const OVERFLOW_LINE_H: f32 = 43.5;

/// How many DISTINCT unkeyed (UI-local) toasts the state holds.
///
/// Unkeyed toasts have no all-clear and no key, so nothing else bounds them:
/// a command failing in a loop would grow the list for the life of the process.
/// Keyed refusals are bounded by their own key set and are never counted or
/// evicted here.
const MAX_LOCAL_TOASTS: usize = 5;

/// How much of a `detail` SENTENCE one toast may spend. Prose can be
/// summarised by cutting it; the cap exists so one degradation cannot fill the
/// window. It counts CHARACTERS, not bytes — `detail` carries paths and error
/// text, and cutting those mid-character panics the render.
const MAX_DETAIL_CHARS: usize = 320;

/// The headline a toast renders — icon, label, and the capped first sentence of
/// its detail.
fn toast_message(toast: &DegradedToast) -> String {
    let (_, icon, label) = toast_style(toast.kind);
    // The one kind whose headline is not a constant: it names the format that
    // refused the files and how many.
    let label = match &toast.refusals {
        Some(refusals) => {
            let count = refusals.count().get();
            let files = if count == 1 { "file" } else { "files" };
            format!("{count} {} {files} not read", refusals.format())
        }
        None => label.to_string(),
    };
    let sentence = toast.detail.headline.as_str();
    let sentence = match sentence.char_indices().nth(MAX_DETAIL_CHARS) {
        Some((cut, _)) => format!("{}…", &sentence[..cut]),
        None => sentence.to_string(),
    };
    // The doorbell's headline says what happened; the label would push the
    // crash site toward the clamp that cuts its end.
    if is_previous_run(toast) {
        return format!("{icon}  {sentence}");
    }
    format!("{icon}  {label} — {sentence}")
}

/// Every line a toast paints, in order: its capped headline, then every line
/// that must reach the user CHARACTER-EXACT.
///
/// A cap and a copyable disclosure cannot share one string: a query cut in half
/// still reads as a query and does not run. So the verbatim lines are their own
/// elements and the cap never sees them.
fn toast_lines(toast: &DegradedToast) -> Vec<String> {
    let mut lines = vec![toast_message(toast)];
    if is_previous_run(toast) {
        return lines;
    }
    lines.extend(toast.detail.body.iter().cloned());
    let reimported = toast
        .condition
        .as_ref()
        .is_some_and(|c| c.kind == ConditionKind::PAIRING_REIMPORTED_LOCAL_CONTENT);
    if reimported {
        lines.push(format!(
            "Find the copies with: {}",
            holon_loro::device_pairing_op::conflict_copies_query()
        ));
    }
    lines
}

/// The crash doorbell: its headline alone, clamped to [`PREVIOUS_RUN_LINES`],
/// so it fits every window; the full records stay on disk.
fn is_previous_run(toast: &DegradedToast) -> bool {
    toast
        .condition
        .as_ref()
        .is_some_and(|c| c.kind == ConditionKind::PREVIOUS_RUN_PANICKED)
}

/// How many wrapped lines the previous-run toast's headline may paint.
const PREVIOUS_RUN_LINES: usize = 3;

/// The colour a severity is painted in. The ONE place severity becomes a
/// pixel value, so a new condition inherits it rather than choosing.
fn severity_color(severity: ConditionSeverity) -> gpui::Rgba {
    match severity {
        ConditionSeverity::Error => gpui::rgba(0xef4444ff),
        ConditionSeverity::Warning => gpui::rgba(0xfbbf24ff),
        ConditionSeverity::Info => gpui::rgba(0x60a5faff),
    }
}

/// Background, icon and headline for a toast kind. Split from the render so
/// [`toast_message`] — the string the user actually reads — is testable.
///
/// A condition reads all three off its profile; only UI-local feedback has a
/// table here, and only because it has no profile to read.
fn toast_style(kind: ToastKind) -> (gpui::Rgba, &'static str, &'static str) {
    let (severity, icon, label) = match kind {
        ToastKind::Condition(profile) => (profile.severity(), profile.icon(), profile.label()),
        ToastKind::Local(local) => local.style(),
    };
    (severity_color(severity), crate::icon(icon), label)
}

/// Every toast the stack is showing, in order. The tracked text is what the
/// user reads, so a window test asserts on the message rather than on a
/// test-only label.
pub const DEGRADED_TOAST_STACK: &str = "degraded-toast-stack";

/// Element-id prefix of one painted toast line — `{TOAST_LINE}-{toast}-{line}`.
/// A toast line carries text the user has to read in full (an archive path, the
/// query that finds the conflict copies), so its rect is what a windowed test
/// judges, not the string it was built from.
pub const TOAST_LINE: &str = "toast-line";

/// Element id of the previous-run toast's box, recorded with its unclipped
/// rect and its headline as laid out: the window acknowledges the records only
/// when that rect lies inside the viewport of a drawn frame and the laid out
/// headline names the newest crash site.
pub const PREVIOUS_RUN_TOAST: &str = "previous-run-toast";

/// Element id of a toast's button that opens `section` of Settings.
pub fn open_settings_id(section: holon_conditions::SettingsSection) -> String {
    format!("toast-open-settings-{section:?}")
}

/// Element id of the control that gives `choice` to the notice about `subject`.
pub fn answer_id(choice: FileSyncChoice, subject: &str) -> String {
    format!("toast-answer-{choice:?}-{subject}")
}

/// The widths a toast box wants when the window lets it have them.
const TOAST_MIN_W: f32 = 280.0;
const TOAST_MAX_W: f32 = 420.0;
/// `px_3` either side of a toast's text.
const TOAST_PAD_W: f32 = 24.0;

/// How wide a toast box may be in a viewport `viewport_width` wide.
///
/// The stack is anchored to the RIGHT edge, so a box wider than the viewport
/// does not overflow on the right where it would be noticed — it starts at a
/// negative x and the left of every line, the icon and the first words of the
/// headline included, is painted off the surface. At `MIN_WIDTH` (300) the
/// window is narrower than the box's own minimum, so the minimum yields too:
/// a disclosure wrapped tighter is readable, and one drawn outside the window
/// is not there at all.
fn toast_box_width(viewport_width: f32) -> f32 {
    let available = viewport_width - 2.0 * STACK_INSET;
    TOAST_MAX_W.min(available).max(0.0)
}

/// The text column inside a box of `box_width`.
fn toast_text_width(box_width: f32) -> f32 {
    (box_width - TOAST_PAD_W).max(1.0)
}
/// Advance per character, MEASURED rather than derived: a toast box holding
/// 1380 characters of absolute path painted 694px tall, which is ~39 characters
/// to a line, not the ~71 a 12px advance would predict. Long unbroken path
/// segments do not wrap where prose does. Rounded UP so the estimate errs high
/// and the stack under-fills rather than clipping.
const TOAST_CHAR_W: f32 = 10.5;
/// One wrapped line, and the chrome around a box (padding + border + gap).
const TOAST_LINE_H: f32 = 19.5;
const TOAST_BOX_CHROME_H: f32 = 24.0;

/// How tall this toast will paint, over-estimated.
///
/// The count has to be decided BEFORE layout, so it is computed from character
/// counts rather than measured. Erring high is the safe direction: it shows one
/// toast fewer, and the one it drops is still COUNTED — whereas erring low
/// paints a refusal at zero height, which is the defect this whole cap exists
/// to prevent.
fn estimated_toast_height(lines: &[String], text_width: f32) -> f32 {
    let wrapped: f32 = lines
        .iter()
        .map(|l| {
            let chars = l.chars().count().max(1) as f32;
            (chars * TOAST_CHAR_W / text_width).ceil().max(1.0)
        })
        .sum();
    wrapped * TOAST_LINE_H + TOAST_BOX_CHROME_H
}

fn toast_height(toast: &DegradedToast, text_width: f32) -> f32 {
    let height = estimated_toast_height(&toast_lines(toast), text_width);
    let text = if is_previous_run(toast) {
        height.min(PREVIOUS_RUN_LINES as f32 * TOAST_LINE_H + TOAST_BOX_CHROME_H)
    } else {
        height
    };
    let remedies = settings_remedies(toast).len() + answers(toast).len();
    text + remedies as f32 * TOAST_LINE_H
}

/// The Settings sections a toast's condition offers to open.
fn settings_remedies(toast: &DegradedToast) -> Vec<holon_conditions::SettingsSection> {
    match toast.kind {
        ToastKind::Condition(profile) => profile
            .remedies()
            .iter()
            .filter_map(|remedy| match remedy {
                holon_conditions::RemedySlot::OpenSettings(section) => Some(*section),
                _ => None,
            })
            .collect(),
        ToastKind::Local(_) => Vec::new(),
    }
}

/// The answers that a toast shows as links. The ✕ of the toast is
/// [`FileSyncChoice::Close`].
fn answers(toast: &DegradedToast) -> Vec<FileSyncChoice> {
    let mut choices = toast
        .question
        .as_ref()
        .map_or_else(Vec::new, |question| question.choices.clone());
    choices.retain(|choice| *choice != FileSyncChoice::Close);
    choices
}

/// How many of `toasts`, from the first, the stack paints in this viewport.
fn painted_toasts(toasts: &[DegradedToast], viewport_width: f32, viewport_height: f32) -> usize {
    let text_w = toast_text_width(toast_box_width(viewport_width));
    // How many boxes FIT, derived from the window rather than fixed. A fixed
    // number is a guess about payload length: the not-enabled disclosure
    // carries two absolute paths on cap-exempt lines, so one refusal can be
    // 250px tall and another 60px. Guessing wrong paints the top of the stack
    // at zero height — a refusal the user never sees, which is the defect this
    // cap exists to prevent, arriving by another route.
    //
    // The overflow line is reserved for FIRST, so the count can never be the
    // thing that gets dropped.
    let budget = viewport_height - 2.0 * STACK_INSET - OVERFLOW_LINE_H;
    let mut used = 0.0f32;
    let mut visible = 0usize;
    for toast in toasts {
        let h = toast_height(toast, text_w) + TOAST_GAP_H;
        if used + h > budget {
            break;
        }
        used += h;
        visible += 1;
    }
    visible
}

/// Gives `choice` with what `toast` shows.
fn press(
    toast: &DegradedToast,
    choice: FileSyncChoice,
    answer: &(impl Fn(FileSyncChoice, String, String, &mut gpui::App) + Clone + 'static),
) -> impl Fn(&mut gpui::App) + 'static {
    let question = toast.question.as_ref().expect("a choice has a question");
    let (subject, saw) = (toast.subject.clone(), question.saw.clone());
    let answer = answer.clone();
    move |cx| answer(choice, subject.clone(), saw.clone(), cx)
}

#[expect(clippy::too_many_arguments, reason = "what one frame shows, and where")]
fn render_toast_stack(
    toasts: &[DegradedToast],
    share_state: Entity<ShareUiState>,
    acknowledge: bool,
    answer: impl Fn(FileSyncChoice, String, String, &mut gpui::App) + Clone + 'static,
    bounds: crate::geometry::BoundsRegistry,
    theme: OverlayTheme,
    viewport_width: f32,
    viewport_height: f32,
) -> AnyElement {
    // Every box in the stack is this wide, so the height estimate below and the
    // boxes it is estimating cannot disagree about how far a line wraps.
    let box_w = toast_box_width(viewport_width);
    let visible = painted_toasts(toasts, viewport_width, viewport_height);
    // ZERO is a legal answer. A window can be too short for even one of these
    // disclosures — they carry two absolute paths — and admitting one anyway is
    // how the COUNT line gets pushed off the top, which loses the only thing
    // telling the user that refusals exist at all. Showing just the count is
    // worse than showing a refusal, and far better than showing neither.
    let hidden = toasts.len() - visible;
    let toasts = &toasts[..visible];

    let messages: Vec<String> = toasts.iter().map(toast_message).collect();
    let mut messages = messages;
    let mut stack = div()
        .absolute()
        .bottom(px(STACK_INSET))
        .right(px(STACK_INSET))
        .flex()
        .flex_col()
        .gap_2();

    // FIRST, so it sits at the TOP of a bottom-anchored column. The count is
    // the one line that must never be the clipped one: it is what tells the
    // user that refusals exist which they cannot see, and a stack that loses it
    // is indistinguishable from a stack with nothing hidden.
    if hidden > 0 {
        let overflow = if visible == 0 {
            format!("{hidden} notices — make the window larger to see them")
        } else {
            format!("and {hidden} more — close or answer a notice to see the next")
        };
        messages.push(overflow.clone());
        stack = stack.child(
            div()
                .px_3()
                .py_2()
                .rounded(px(6.0))
                .bg(theme.border)
                .text_color(gpui::rgba(0x000000cc))
                .text_size(px(12.0))
                .min_w(px(TOAST_MIN_W.min(box_w)))
                .max_w(px(box_w))
                .child(crate::geometry::tracked(
                    format!("{TOAST_LINE}-overflow"),
                    div()
                        .min_w(px(0.0))
                        .child(overflow.clone())
                        .into_any_element(),
                    &bounds,
                    "toast_line",
                    None,
                    true,
                    Some(std::sync::Arc::from(overflow)),
                )),
        );
    }

    for (idx, toast) in toasts.iter().enumerate() {
        let (bg_color, _, _) = toast_style(toast.kind);
        let lines = toast_lines(toast);
        // A toast with verbatim lines is a disclosure the user may need to
        // paste elsewhere (a path, a query, an error).
        let copy_text = (lines.len() > 1).then(|| lines.join("\n"));
        let close_box = || {
            div()
                .id(SharedString::from(format!("toast-close-{idx}")))
                .cursor_pointer()
                .pl_2()
                .child("✕")
        };
        let close = match &toast.question {
            None => {
                let close_state = share_state.clone();
                Some(
                    close_box()
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            close_state.update(cx, |s, cx| {
                                s.dismiss_toast(idx);
                                cx.emit(NotifyShareUi);
                                cx.notify();
                            });
                        })
                        .into_any_element(),
                )
            }
            Some(question) if question.choices.contains(&FileSyncChoice::Close) => {
                let press = press(toast, FileSyncChoice::Close, &answer);
                Some(
                    crate::geometry::tracked(
                        answer_id(FileSyncChoice::Close, &toast.subject),
                        close_box()
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| press(cx))
                            .into_any_element(),
                        &bounds,
                        "toast_remedy",
                        None,
                        true,
                        None,
                    )
                    .into_any_element(),
                )
            }
            // Its toast is the only place that offers the answer.
            Some(_) => None,
        };
        let previous_run = is_previous_run(toast);
        let mut headline = Some(gpui::StyledText::new(lines[0].clone()));
        let probe = previous_run.then(|| {
            previous_run_probe(
                bounds.clone(),
                headline
                    .as_ref()
                    .expect("the headline is not yet a child")
                    .layout()
                    .clone(),
                toast.subject.clone(),
                acknowledge.then(|| share_state.clone()),
            )
        });
        stack = stack.child(
            div()
                .id(SharedString::from(format!("toast-{idx}")))
                .relative()
                .children(probe)
                .px_3()
                .py_2()
                .rounded(px(6.0))
                .bg(bg_color)
                .border_1()
                .border_color(theme.border)
                .text_color(gpui::rgba(0x000000cc))
                .text_size(px(12.0))
                .min_w(px(TOAST_MIN_W.min(box_w)))
                .max_w(px(box_w))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        // A flex item's automatic minimum is its min-content
                        // width, so without this a line as long as the conflict
                        // query keeps its full length and leaves the toast's
                        // `max_w` — and the window — on the right.
                        .min_w(px(0.0))
                        .children(lines.into_iter().enumerate().map(|(line_idx, l)| {
                            let line = match headline.take() {
                                Some(headline) => div().min_w(px(0.0)).child(headline),
                                None => div().min_w(px(0.0)).child(l.clone()),
                            };
                            let line = if previous_run {
                                line.line_clamp(PREVIOUS_RUN_LINES).text_ellipsis()
                            } else {
                                line
                            };
                            crate::geometry::tracked(
                                format!("{TOAST_LINE}-{idx}-{line_idx}"),
                                line.into_any_element(),
                                &bounds,
                                "toast_line",
                                None,
                                true,
                                Some(std::sync::Arc::from(l)),
                            )
                        }))
                        .children(settings_remedies(toast).into_iter().map(|section| {
                            let open_state = share_state.clone();
                            let label = section.open_label();
                            crate::geometry::tracked(
                                open_settings_id(section),
                                div()
                                    .id(SharedString::from(format!(
                                        "toast-{idx}-open-settings-{section:?}"
                                    )))
                                    .cursor_pointer()
                                    .underline()
                                    .child(label)
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        open_state.update(cx, |_, cx| {
                                            cx.emit(OpenSettings(section));
                                        });
                                    })
                                    .into_any_element(),
                                &bounds,
                                "toast_remedy",
                                None,
                                true,
                                Some(std::sync::Arc::from(label)),
                            )
                        }))
                        .children(answers(toast).into_iter().map(|choice| {
                            let press = press(toast, choice, &answer);
                            crate::geometry::tracked(
                                answer_id(choice, &toast.subject),
                                div()
                                    .id(SharedString::from(format!("toast-{idx}-{choice:?}")))
                                    .cursor_pointer()
                                    .underline()
                                    .child(choice.label())
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| press(cx))
                                    .into_any_element(),
                                &bounds,
                                "toast_remedy",
                                None,
                                true,
                                Some(std::sync::Arc::from(choice.label())),
                            )
                        }))
                        .children(copy_text.map(|text| {
                            div().flex().child(copy_button(
                                format!("toast-{idx}-copy"),
                                text,
                                &bounds,
                            ))
                        })),
                )
                .children(close),
        );
    }

    crate::geometry::TransparentTracker::new(
        DEGRADED_TOAST_STACK.to_string(),
        "degraded_toast_stack",
        bounds,
        stack.into_any_element(),
    )
    .with_displayed_text(messages.join(" · "))
    .into_any_element()
}

/// Fills the previous-run toast's box: records the box's unclipped rect as
/// [`PREVIOUS_RUN_TOAST`], with the headline as laid out after its clamp, and,
/// when `acknowledge` is set, the rect lies inside the viewport and the laid
/// out headline names `site`, marks the records seen on the frame after this
/// one.
fn previous_run_probe(
    bounds: crate::geometry::BoundsRegistry,
    headline: gpui::TextLayout,
    site: String,
    acknowledge: Option<Entity<ShareUiState>>,
) -> impl IntoElement {
    gpui::canvas(
        move |rect, window, _| {
            let viewport = window.viewport_size();
            let painted = headline.text();
            let seen = painted.contains(&site)
                && rect.size.width > px(0.0)
                && rect.size.height > px(0.0)
                && rect.origin.x >= px(0.0)
                && rect.origin.y >= px(0.0)
                && rect.right() <= viewport.width
                && rect.bottom() <= viewport.height
                && rect.intersect(&window.content_mask().bounds) == rect;
            bounds.record(
                PREVIOUS_RUN_TOAST.to_string(),
                holon_frontend::geometry::ElementInfo {
                    x: f32::from(rect.origin.x),
                    y: f32::from(rect.origin.y),
                    width: f32::from(rect.size.width),
                    height: f32::from(rect.size.height),
                    widget_type: Arc::from("previous_run_toast"),
                    entity_id: None,
                    has_content: true,
                    parent_id: None,
                    displayed_text: Some(Arc::from(painted)),
                    focused: None,
                    styled_runs: None,
                    opacity: None,
                    expected_size: Default::default(),
                    vm_node: None,
                    painted_fg: None,
                    painted_bg: None,
                    clip: holon_frontend::geometry::Clip {
                        layout: crate::geometry::rect(rect),
                        content_area: crate::geometry::rect(window.content_mask().bounds),
                    },
                },
            );
            if let Some(state) = acknowledge.filter(|_| seen) {
                window.on_next_frame(move |_, cx| {
                    // `None` when an earlier frame's callback already took it.
                    let drawn = state.update(cx, |s, _| s.previous_runs_shown_on.take());
                    if let Some(bus) = drawn {
                        holon_frontend::panic_record::seen_on(&bus);
                    }
                });
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

fn render_error_modal(
    title: &str,
    message: &str,
    share_state: Entity<ShareUiState>,
    clear: fn(&mut ShareUiState),
    theme: OverlayTheme,
) -> AnyElement {
    let title = title.to_string();
    let message = message.to_string();
    let close_state = share_state.clone();

    overlay_backdrop("share-error-modal")
        .child(
            modal_panel("share-error", 520.0, theme)
                .text_color(theme.fg)
                .child(
                    div()
                        .text_size(px(18.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(
                    div()
                        .p_2()
                        .rounded(px(4.0))
                        .bg(gpui::rgba(0x80000030))
                        .text_color(gpui::rgba(0xfca5a5ff))
                        .text_size(px(12.0))
                        .child(message),
                )
                .child(
                    div()
                        .id("share-error-close")
                        .cursor_pointer()
                        .px_3()
                        .py_2()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border)
                        .text_size(px(13.0))
                        .child("Close")
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            close_state.update(cx, |s, cx| {
                                clear(s);
                                cx.emit(NotifyShareUi);
                                cx.notify();
                            });
                        }),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use futures::channel::oneshot;
    use holon_conditions::Condition;
    use holon_conditions::ConditionKind;
    use holon_frontend::geometry::GeometryProvider;

    use super::*;

    /// A UI-local toast carries no bus condition, so nothing ever clears it and
    /// nothing upserts it. Removing the old blanket eviction (so a REFUSAL is
    /// never silently dropped) left these unbounded: a command that fails in a
    /// loop grew `toasts` without limit, and the render's overflow count would
    /// climb forever.
    ///
    /// Keyed refusals must stay untouched by whatever bounds them — that is the
    /// property the eviction was removed for in the first place.
    fn local(detail: &str) -> DegradedToast {
        DegradedToast {
            kind: ToastKind::Local(LocalToastKind::CommandFailed),
            subject: String::new(),
            detail: detail.to_string().into(),
            condition: None,
            refusals: None,
            question: None,
        }
    }

    fn keyed(subject: &str) -> DegradedToast {
        DegradedToast {
            kind: ToastKind::Condition(
                ConditionKind::IntegrationNotEnabled {
                    integration: subject.to_string(),
                    installed_path: String::new(),
                    state_path: String::new(),
                    remedy: String::new(),
                }
                .profile(),
            ),
            subject: subject.to_string(),
            detail: format!("{subject} is switched off").into(),
            condition: Some(holon_conditions::ConditionKey {
                subject: subject.to_string(),
                kind: ConditionKind::INTEGRATION_NOT_ENABLED,
            }),
            refusals: None,
            question: None,
        }
    }

    /// The toast stack alone, with a list of the answers that it gave.
    struct ToastWindow {
        state: Entity<ShareUiState>,
        bounds: crate::geometry::BoundsRegistry,
        given: Arc<std::sync::Mutex<Vec<(FileSyncChoice, String, String)>>>,
    }

    impl gpui::Render for ToastWindow {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            self.bounds
                .begin_pass(holon_frontend::render_epoch::EngineSeq::default());
            let given = self.given.clone();
            let theme = OverlayTheme {
                bg: gpui::white(),
                border: gpui::black(),
                fg: gpui::black(),
                muted_fg: gpui::black(),
            };
            div().size_full().relative().child(render_toast_stack(
                &self.state.read(cx).toasts,
                self.state.clone(),
                false,
                move |choice, subject, saw, _: &mut gpui::App| {
                    given.lock().unwrap().push((choice, subject, saw))
                },
                self.bounds.clone(),
                theme,
                1200.0,
                800.0,
            ))
        }
    }

    /// The toast of a file sync notice shows a control for each answer that the
    /// notice offers and for no other, and a click gives this answer with the
    /// text that the toast shows. Exhaustive over what the file sync can offer,
    /// so not a PBT.
    #[gpui::test]
    fn a_click_on_a_file_sync_toast_gives_the_answer_that_it_offers(cx: &mut gpui::TestAppContext) {
        let all = FileSyncChoice::ALL;
        for choices in [&all[..0], &all[..1], &all[1..2], &all[..2], &all[2..]] {
            let state = cx.new(|_| {
                let mut state = ShareUiState::new();
                state.apply_degraded(Condition {
                    subject: "notes/a.org".into(),
                    reason: ConditionKind::FileSync(holon_conditions::FileSyncNotice {
                        kind: holon_conditions::FileSyncKind::Refused,
                        detail: holon_conditions::condition_detail::ConditionDetail::with_body(
                            "notes/a.org was emptied.".to_string(),
                            vec!["a second line".to_string()],
                        ),
                        question: (!choices.is_empty()).then(|| FileSyncQuestion {
                            choices: choices.to_vec(),
                            saw: "aa/bb".to_string(),
                        }),
                    }),
                });
                state
            });
            let bounds = crate::geometry::BoundsRegistry::new();
            let given = Arc::default();
            let (_, vcx) = cx.add_window_view(|_, _| ToastWindow {
                state,
                bounds: bounds.clone(),
                given: Arc::clone(&given),
            });
            vcx.run_until_parked();
            bounds.flush();
            for choice in all {
                let shown = bounds.element_info(&answer_id(choice, "notes/a.org"));
                assert_eq!(shown.is_some(), choices.contains(&choice), "{choice:?}");
                let Some(shown) = shown else { continue };
                let (x, y) = shown.center();
                vcx.simulate_click(gpui::point(px(x), px(y)), Default::default());
                let want = (choice, "notes/a.org".to_string(), "aa/bb".to_string());
                assert_eq!(std::mem::take(&mut *given.lock().unwrap()), [want]);
            }
        }
    }

    #[test]
    fn a_repeated_local_failure_does_not_grow_the_stack() {
        let mut s = ShareUiState::new();
        for _ in 0..200 {
            s.push_toast(local("save failed: disk full"));
        }
        assert_eq!(
            s.toasts.len(),
            1,
            "the same local failure raised 200 times is ONE condition the user has to read once, \
             not 200 entries: {:#?}",
            s.toasts.iter().map(|t| &t.detail).collect::<Vec<_>>()
        );
    }

    #[test]
    fn distinct_local_failures_are_bounded() {
        let mut s = ShareUiState::new();
        for i in 0..200 {
            s.push_toast(local(&format!("save failed: reason {i}")));
        }
        assert!(
            s.toasts.len() <= MAX_LOCAL_TOASTS,
            "unkeyed toasts must be bounded — nothing clears them and the process can raise them \
             forever. Held {} with a bound of {MAX_LOCAL_TOASTS}",
            s.toasts.len()
        );
        assert!(
            s.toasts.iter().any(|t| t.detail.contains("reason 199")),
            "the bound must keep the NEWEST local failure; the one just raised is the one the \
             user is looking for"
        );
    }

    #[test]
    fn bounding_local_toasts_never_drops_a_refusal() {
        let mut s = ShareUiState::new();
        for i in 0..12 {
            s.push_toast(keyed(&format!("connection-{i}")));
        }
        for i in 0..200 {
            s.push_toast(local(&format!("save failed: reason {i}")));
        }
        let refusals = s.toasts.iter().filter(|t| t.condition.is_some()).count();
        assert_eq!(
            refusals, 12,
            "every refusal names a file the user must go and fix, so a flood of unrelated local \
             failures must not evict one. Held {refusals} of 12"
        );
    }

    #[test]
    fn apply_degraded_routes_save_failed_to_toast() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "abc".into(),
            reason: ConditionKind::SnapshotSaveFailed("disk full".into()),
        });
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].condition.as_ref().map(|c| c.kind),
            Some(ConditionKind::SNAPSHOT_SAVE_FAILED)
        );
        assert_eq!(s.toasts[0].subject, "abc");
        assert!(s.quarantines.is_empty());
    }

    #[test]
    fn apply_degraded_routes_load_failed_to_quarantine() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "xyz".into(),
            reason: ConditionKind::SnapshotLoadFailed("/tmp/x.corrupt-1".into()),
        });
        assert!(s.toasts.is_empty());
        assert_eq!(s.quarantines.len(), 1);
        assert_eq!(s.quarantines[0].quarantine_path, "/tmp/x.corrupt-1");
    }

    /// A modal condition that is no snapshot quarantine has no modal of its
    /// own, so it is drawn as a toast saying what it is.
    #[test]
    fn a_modal_condition_that_is_no_quarantine_is_drawn_as_itself() {
        let mut s = ShareUiState::new();
        let condition = Condition {
            subject: "/vault".into(),
            reason: ConditionKind::VaultSyncNotStarted {
                cause: "the watcher did not start".into(),
            },
        };
        let headline = condition.reason.detail(&condition.subject).headline;
        s.apply_degraded(condition);
        assert!(
            s.quarantines.is_empty(),
            "a vault that is not syncing is no quarantine: {:?}",
            s.quarantines
        );
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].condition.as_ref().map(|c| c.kind),
            Some(ConditionKind::VAULT_SYNC_NOT_STARTED)
        );
        assert_eq!(s.toasts[0].detail.headline, headline);
    }

    /// Every degradation is now a sticky condition, so the bridge can deliver
    /// one twice — replayed in `subscription.current` and again as the live
    /// `Raised`. The quarantine modal must not stack.
    #[test]
    fn a_double_delivered_quarantine_stays_one_modal() {
        let mut s = ShareUiState::new();
        let event = Condition {
            subject: "xyz".into(),
            reason: ConditionKind::SnapshotLoadFailed("/tmp/x.corrupt-1".into()),
        };
        s.apply_degraded(event.clone());
        s.apply_degraded(event);
        assert_eq!(s.quarantines.len(), 1);
    }

    /// The condition a bus raises for one refused file — only the bus builds
    /// a `VaultIngestFailed`.
    fn refused_file_condition(format: &str, path: &str, reason: &str) -> Condition {
        let bus = holon_conditions::ConditionBus::new();
        bus.vault_ingest_refused(
            format,
            holon_conditions::RefusedFile {
                path: path.into(),
                reason: reason.into(),
            },
        );
        bus.subscribe()
            .current
            .pop()
            .expect("the refusal raises its format's condition")
    }

    #[test]
    fn the_ingest_headline_names_the_refusing_format() {
        let mut s = ShareUiState::new();
        s.apply_degraded(refused_file_condition(
            "cooklang",
            "/vault/Resources/Rezepte/Linsensuppe.cook",
            "unknown timer unit",
        ));
        let message = toast_message(&s.toasts[0]);
        assert!(
            message.contains("1 cooklang file not read"),
            "the headline must name the refusing format and count; got: {message}",
        );
        assert!(
            !message.contains("org"),
            "the headline named a format the file is not; got: {message}",
        );
        assert!(
            message.contains("Linsensuppe.cook"),
            "the headline must name the file that needs fixing; got: {message}",
        );
    }

    #[test]
    fn the_ingest_headline_counts_every_refused_file_of_the_format() {
        let bus = holon_conditions::ConditionBus::new();
        for i in 0..4 {
            bus.vault_ingest_refused(
                "cooklang",
                holon_conditions::RefusedFile {
                    path: format!("/vault/Rezepte/r{i}.cook"),
                    reason: "unknown timer unit".into(),
                },
            );
        }
        let mut s = ShareUiState::new();
        for condition in bus.subscribe().current {
            s.apply_degraded(condition);
        }
        assert_eq!(s.toasts.len(), 1, "one toast per refusing format");
        let message = toast_message(&s.toasts[0]);
        assert!(
            message.contains("4 cooklang files not read"),
            "the headline must count every refused file; got: {message}",
        );
    }

    /// A boot-race degradation that a late window learns about via replay must
    /// still render — and must be clearable by key like any other condition.
    #[test]
    fn a_vault_ingest_failure_is_a_clearable_condition() {
        let mut s = ShareUiState::new();
        s.apply_degraded(refused_file_condition(
            "org",
            "/vault/notes.org",
            "unparseable",
        ));
        assert_eq!(s.toasts.len(), 1);
        let key = s.toasts[0]
            .condition
            .clone()
            .expect("every bus-sourced toast carries its condition key");
        s.apply_degraded_cleared(&key);
        assert!(s.toasts.is_empty());
    }

    #[test]
    fn apply_degraded_routes_rehydration_failed_to_toast() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "r".into(),
            reason: ConditionKind::RehydrationFailed("endpoint".into()),
        });
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].condition.as_ref().map(|c| c.kind),
            Some(ConditionKind::REHYDRATION_FAILED)
        );
    }

    /// `dispatch_undo`/`dispatch_redo` (below) route a genuine engine `Err`
    /// through exactly this `push_toast` call — this pins the toast-kind
    /// plumbing on its own (undo/redo never gets a `Condition` broadcast
    /// event, so it can't go through `apply_degraded` like the other kinds).
    #[test]
    fn undo_failed_toast_is_pushed_and_bounded_like_other_kinds() {
        let mut s = ShareUiState::new();
        s.push_toast(DegradedToast {
            kind: ToastKind::Local(LocalToastKind::UndoFailed),
            subject: "undo".into(),
            detail: "undo: this operation requires an operation engine, which is not wired in \
                     this (no-Turso) session"
                .into(),
            condition: None,
            refusals: None,
            question: None,
        });
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].kind,
            ToastKind::Local(LocalToastKind::UndoFailed)
        );
        assert!(s.toasts[0].detail.contains("operation engine"));
    }

    /// A dropped history entry is a data-trust event: the step is gone for
    /// good. Its disclosure must lead with the loss, carry the engine's
    /// verbatim reason, and must NOT reuse the generic "undo/redo failed" kind
    /// — a user who reads that assumes the press simply did not work and
    /// presses again. This drives the ROUTING the dispatcher uses, so changing
    /// the kind at the routing site (not just the words) reds here.
    #[test]
    fn stale_dropped_entry_routes_to_its_own_kind_and_discloses_the_lost_step() {
        let reason = "state changed under undo: block:5260462b.content expected String(\"second \
                      lin\") but found Some(String(\"second li\"))";
        let outcome: Result<Result<holon_api::UndoOutcome, String>, oneshot::Canceled> =
            Ok(Ok(holon_api::UndoOutcome::StaleDropped {
                reason: reason.to_string(),
            }));

        let d = super::undo_disclosure("undo", &outcome).expect("a dropped step must disclose");
        assert_eq!(
            d.kind,
            LocalToastKind::UndoStepDropped,
            "a lost step must not share a toast kind with a failed press"
        );
        assert!(
            d.detail.contains("can no longer be undone"),
            "the disclosure must name the loss, got {:?}",
            d.detail
        );
        assert!(
            d.detail.contains(reason),
            "the disclosure must carry the engine's reason verbatim, got {:?}",
            d.detail
        );
        assert!(!d.warn_only, "a lost step is an error, not a warning");

        // …and the routed disclosure is what reaches the toast stack.
        let mut s = ShareUiState::new();
        s.push_toast(DegradedToast {
            kind: ToastKind::Local(d.kind),
            subject: "undo".into(),
            detail: d.detail.into(),
            condition: None,
            refusals: None,
            question: None,
        });
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].kind,
            ToastKind::Local(LocalToastKind::UndoStepDropped)
        );
    }

    /// The arms that must stay silent, and the arms that must not: a press that
    /// did its job says nothing, everything else discloses. Without this,
    /// moving an outcome into the silent arm would go unnoticed.
    #[test]
    fn only_a_press_that_did_its_job_stays_silent() {
        let silent: Vec<Result<Result<holon_api::UndoOutcome, String>, oneshot::Canceled>> = vec![
            Ok(Ok(holon_api::UndoOutcome::Applied)),
            Ok(Ok(holon_api::UndoOutcome::Empty)),
        ];
        for outcome in &silent {
            assert!(
                super::undo_disclosure("undo", outcome).is_none(),
                "{outcome:?} must not toast"
            );
        }

        let loud: Vec<Result<Result<holon_api::UndoOutcome, String>, oneshot::Canceled>> = vec![
            Ok(Ok(holon_api::UndoOutcome::NoChange)),
            Ok(Err("no operation engine wired".to_string())),
            Err(oneshot::Canceled),
        ];
        for outcome in &loud {
            let d = super::undo_disclosure("undo", outcome)
                .unwrap_or_else(|| panic!("{outcome:?} must disclose"));
            assert_eq!(
                d.kind,
                LocalToastKind::UndoFailed,
                "{outcome:?} is a failed press, not a lost step"
            );
        }
    }

    #[test]
    fn apply_degraded_routes_integration_connect_failed_to_toast() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "todoist".into(),
            reason: ConditionKind::IntegrationConnectFailed {
                integration: "todoist".into(),
                error: "No such file or directory (os error 2)".into(),
            },
        });
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].condition.as_ref().map(|c| c.kind),
            Some(ConditionKind::INTEGRATION_CONNECT_FAILED)
        );
        assert!(
            s.toasts[0].detail.contains("todoist"),
            "detail must name the integration: {}",
            s.toasts[0].detail
        );
        assert!(
            s.toasts[0].detail.contains("os error 2"),
            "detail must carry the connect error: {}",
            s.toasts[0].detail
        );
        assert!(s.quarantines.is_empty());
    }

    /// The boot seam: the bus raises integration conditions during boot DI, so
    /// the window's bridge learns them from the subscription's replayed
    /// `current` — that replay must render a toast just like a live event.
    #[test]
    fn replayed_boot_condition_renders_a_toast() {
        let bus = holon_conditions::ConditionBus::new();
        bus.emit(Condition {
            subject: "todoist".into(),
            reason: ConditionKind::IntegrationConnectFailed {
                integration: "todoist".into(),
                error: "No such file or directory (os error 2)".into(),
            },
        });

        let mut s = ShareUiState::new();
        for event in bus.subscribe().current {
            s.apply_degraded(event);
        }

        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].condition.as_ref().map(|c| c.kind),
            Some(ConditionKind::INTEGRATION_CONNECT_FAILED)
        );
        assert!(s.toasts[0].detail.contains("todoist"));
    }

    /// `subscribe` may deliver a condition twice (replayed `current` + a live
    /// `Raised` racing it). That must upsert, not stack two banners.
    #[test]
    fn replayed_then_live_duplicate_yields_one_toast() {
        let event = Condition {
            subject: "todoist".into(),
            reason: ConditionKind::IntegrationConnectFailed {
                integration: "todoist".into(),
                error: "os error 2".into(),
            },
        };
        let mut s = ShareUiState::new();
        s.apply_degraded(event.clone());
        s.apply_degraded(event);
        assert_eq!(s.toasts.len(), 1);
    }

    #[test]
    fn cleared_condition_removes_its_toast() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "todoist".into(),
            reason: ConditionKind::IntegrationConnectFailed {
                integration: "todoist".into(),
                error: "os error 2".into(),
            },
        });
        // A transient toast alongside it must survive the clear.
        s.apply_degraded(Condition {
            subject: "share".into(),
            reason: ConditionKind::SnapshotSaveFailed("disk full".into()),
        });
        assert_eq!(s.toasts.len(), 2);

        s.apply_degraded_cleared(&ConditionKey {
            subject: "todoist".into(),
            kind: "integration-connect-failed",
        });
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].condition.as_ref().map(|c| c.kind),
            Some(ConditionKind::SNAPSHOT_SAVE_FAILED)
        );
    }

    /// The toast body truncates `detail` at 80 chars, so the integration name
    /// must come first or a long error hides it.
    #[test]
    fn integration_connect_failed_detail_leads_with_the_integration_name() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "todoist".into(),
            reason: ConditionKind::IntegrationConnectFailed {
                integration: "todoist".into(),
                error: "x".repeat(200),
            },
        });
        assert!(s.toasts[0].detail.headline[..80].contains("todoist"));
    }

    #[test]
    fn apply_degraded_routes_integration_needs_auth_to_toast() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "linear".into(),
            reason: ConditionKind::IntegrationNeedsAuth {
                integration: "linear".into(),
                auth_url: "https://linear.app/oauth/authorize?x=1".into(),
            },
        });
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].condition.as_ref().map(|c| c.kind),
            Some(ConditionKind::INTEGRATION_NEEDS_AUTH)
        );
        assert!(s.toasts[0].detail.contains("linear"));
        assert!(s.toasts[0].detail.contains("Settings > Integrations"));
    }

    /// The supersede toast is the ONLY place a user learns that the file they
    /// installed is not the one running, so its detail must carry all four
    /// facts needed to act: which provider, which file was ignored, why, and
    /// what ran instead.
    #[test]
    fn apply_degraded_routes_sidecar_superseded_to_toast() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "claude-history".into(),
            reason: ConditionKind::IntegrationSidecarSuperseded {
                integration: "claude-history".into(),
                installed_path: "/home/u/.config/holon/integrations/claude-history.yaml".into(),
                bundled_source: "assets/integrations/claude-history.yaml".into(),
                incompatibility: "it declares schema_version none but this build's sidecar format \
                                  is schema_version 1"
                    .into(),
            },
        });
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].condition.as_ref().map(|c| c.kind),
            Some(ConditionKind::INTEGRATION_SIDECAR_SUPERSEDED)
        );
        let detail = &s.toasts[0].detail;
        assert!(detail.contains("claude-history"), "provider: {detail}");
        assert!(
            detail.contains("/home/u/.config/holon/integrations/claude-history.yaml"),
            "installed path: {detail}"
        );
        assert!(
            detail.contains("schema_version"),
            "incompatibility: {detail}"
        );
        assert!(
            detail.contains("assets/integrations/claude-history.yaml"),
            "bundled source: {detail}"
        );
        assert!(s.quarantines.is_empty());
    }

    /// A pre-cutover setup — sidecar copied into the integrations directory, no
    /// state file — is the case where the user is most certain the integration
    /// is on. The toast is the only thing that says otherwise, so it must name
    /// the file to write, not just report that something is off.
    #[test]
    fn apply_degraded_routes_integration_not_enabled_to_toast() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "gcal".into(),
            reason: ConditionKind::IntegrationNotEnabled {
                integration: "gcal".into(),
                installed_path: "/home/u/.config/holon/integrations/gcal.yaml".into(),
                state_path: "/home/u/.config/holon/integrations/gcal.state.toml".into(),
                remedy: "scripts/holon-integration-enable.sh gcal".into(),
            },
        });
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].condition.as_ref().map(|c| c.kind),
            Some(ConditionKind::INTEGRATION_NOT_ENABLED)
        );
        let detail = &s.toasts[0].detail;
        assert!(detail.contains("gcal"), "provider: {detail}");
        assert!(
            detail.contains("/home/u/.config/holon/integrations/gcal.state.toml"),
            "the file to write: {detail}"
        );
        assert!(
            detail.contains("scripts/holon-integration-enable.sh gcal"),
            "the remedy: {detail}"
        );
    }

    /// D1. The toast the user SEES is the truncated one. Martin's own paths are
    /// long enough that a cap applied to the whole detail eats the remedy,
    /// which is the only part he has to act on.
    #[test]
    fn the_rendered_not_enabled_toast_still_carries_the_remedy() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "gcal".into(),
            reason: ConditionKind::IntegrationNotEnabled {
                integration: "gcal".into(),
                installed_path: "/Users/martin/.config/holon/integrations/gcal.yaml".into(),
                state_path: "/Users/martin/.config/holon/integrations/gcal.state.toml".into(),
                remedy: "scripts/holon-integration-enable.sh gcal".into(),
            },
        });
        // `toast_lines`, not `toast_message`: the rendered toast is multi-line
        // now, and the file to write is on a line the cap cannot reach. The
        // property D1 pinned is unchanged and asserted more strongly — it must
        // arrive WHOLE, not merely appear in the first line.
        let rendered = toast_lines(&s.toasts[0]).join("\n");
        assert!(
            rendered.contains("/Users/martin/.config/holon/integrations/gcal.state.toml"),
            "the rendered toast must name the file to write: {rendered}"
        );
    }

    /// The pairing disclosure names an absolute archive path, so a query
    /// carried inside the capped detail is cut mid-`json_extract` on any real
    /// store directory — and a fragment that reads as a query but does not run
    /// is worse than no query at all.
    #[test]
    fn the_rendered_pairing_toast_carries_the_whole_query() {
        let archive =
            "/Users/martin/Library/Application Support/holon/loro-store/archive/20260908-011500";
        assert_eq!(archive.chars().count(), 82, "the pinned path length");
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "device".into(),
            reason: ConditionKind::PairingReimportedLocalContent {
                blocks: 4,
                conflict_copies: 1,
                types: vec!["recipe".into()],
                rows: [("person".to_string(), 2)].into(),
                replaced_types: vec![],
                kept_rows: vec!["person:ada".into()],
                archive: archive.into(),
            },
        });
        let lines = toast_lines(&s.toasts[0]);
        let query = holon_loro::device_pairing_op::conflict_copies_query();
        assert!(
            lines.iter().any(|l| l.contains(&query)),
            "the toast must paint the whole query: {lines:?}"
        );
        // On its OWN line, not in the headline: the archive is a path the user
        // opens, so it belongs with the query rather than in the prose the cap
        // may cut. What matters is that it arrives WHOLE.
        assert!(
            lines[1..].iter().any(|l| l.contains(archive)),
            "the toast must paint the whole archive path on a line of its own: {lines:?}"
        );
    }

    /// D2. A remedy that does not work is worse than none: it reads as
    /// complete. The state file needs `schema_version` and `configuration`
    /// too, so the toast must point at the command that writes a whole one.
    #[test]
    fn the_rendered_remedy_is_one_that_actually_works() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "gcal".into(),
            reason: ConditionKind::IntegrationNotEnabled {
                integration: "gcal".into(),
                installed_path: "/Users/martin/.config/holon/integrations/gcal.yaml".into(),
                state_path: "/Users/martin/.config/holon/integrations/gcal.state.toml".into(),
                remedy: "scripts/holon-integration-enable.sh gcal".into(),
            },
        });
        let rendered = toast_lines(&s.toasts[0]).join("\n");
        assert!(
            !rendered.contains("write `enabled = true`"),
            "a bare `enabled = true` file is REJECTED by the state parser, so this \
             advice produces a broken integration: {rendered}"
        );
        assert!(
            rendered.contains("scripts/holon-integration-enable.sh gcal"),
            "the remedy the bus carries must reach the user verbatim: {rendered}"
        );
    }

    /// D6. `detail` is user data — paths, error text, an em dash. Truncating it
    /// by BYTES splits a multi-byte character and panics the render.
    #[test]
    fn no_detail_length_can_panic_the_render() {
        // The sweep has to move the cut ACROSS a multi-byte character, which
        // means varying a field the format places BEFORE one — varying a
        // trailing field slides only ASCII past the boundary and the sweep
        // proves nothing. Two shapes: a multi-byte char the format itself
        // contributes (the em dash after `state_path`), and multi-byte content
        // inside the varied field, which is the general case since these fields
        // are user data. The range spans the cap from both sides.
        for len in 1..400 {
            for state_path in [&"s".repeat(len), &"é".repeat(len)] {
                let mut s = ShareUiState::new();
                s.apply_degraded(Condition {
                    subject: "gcal".into(),
                    reason: ConditionKind::IntegrationNotEnabled {
                        integration: "gcal".into(),
                        installed_path: "/p/gcal.yaml".into(),
                        state_path: state_path.clone(),
                        remedy: "scripts/holon-integration-enable.sh gcal".into(),
                    },
                });
                let rendered = toast_message(&s.toasts[0]);
                assert!(!rendered.is_empty(), "empty render at state length {len}");
            }
        }
    }

    /// A sidecar for a provider the build does not ship must not look like a
    /// broken integration — it is not an integration at all.
    #[test]
    fn apply_degraded_routes_sidecar_not_bundled_to_toast() {
        let mut s = ShareUiState::new();
        s.apply_degraded(Condition {
            subject: "my-own-thing".into(),
            reason: ConditionKind::IntegrationSidecarNotBundled {
                provider: "my-own-thing".into(),
                installed_path: "/home/u/.config/holon/integrations/my-own-thing.yaml".into(),
            },
        });
        assert_eq!(s.toasts.len(), 1);
        assert_eq!(
            s.toasts[0].condition.as_ref().map(|c| c.kind),
            Some(ConditionKind::INTEGRATION_SIDECAR_NOT_BUNDLED)
        );
        let detail = &s.toasts[0].detail;
        assert!(
            detail.contains("/home/u/.config/holon/integrations/my-own-thing.yaml"),
            "the file that does nothing: {detail}"
        );
    }

    /// This used to assert FIFO eviction at five. That eviction WAS the defect
    /// (`2026-09-12-refusal-toasts-push-each-other-off-screen-so-some-refusals-are-never-seen`):
    /// each of these carries a bus condition naming something the user has to
    /// go and fix, and the ones dropped left no trace on screen.
    ///
    /// The contract now: the STATE keeps every keyed condition; the RENDER caps
    /// what it paints and says how many it left out.
    #[test]
    fn every_keyed_condition_is_kept_and_the_render_counts_the_rest() {
        let mut s = ShareUiState::new();
        for i in 0..8 {
            s.apply_degraded(Condition {
                subject: format!("s{i}"),
                reason: ConditionKind::SnapshotSaveFailed(format!("err{i}")),
            });
        }
        assert_eq!(
            s.toasts.len(),
            8,
            "all eight are distinct conditions; none may be dropped in the state"
        );
        assert_eq!(s.toasts[0].subject, "s0", "the oldest is still held");
        assert_eq!(s.toasts[7].subject, "s7");

        // Re-raising a condition upserts rather than stacking, so the list
        // stays bounded by the number of DISTINCT conditions in effect.
        for i in 0..8 {
            s.apply_degraded(Condition {
                subject: format!("s{i}"),
                reason: ConditionKind::SnapshotSaveFailed(format!("err{i} again")),
            });
        }
        assert_eq!(
            s.toasts.len(),
            8,
            "a re-raise upserts: {:?}",
            s.toasts.len()
        );
    }

    #[test]
    fn ticket_parses_from_json_response() {
        let json = serde_json::json!({
            "ticket": "base64-ticket",
            "shared_tree_id": "share-1",
            "mount_block_id": "block:mount-1",
            "shared_root": "42:7",
        });
        let v = Value::String(json.to_string());
        let t = ShareTicket::from_value(&v).unwrap();
        assert_eq!(t.ticket, "base64-ticket");
        assert_eq!(t.shared_tree_id, "share-1");
        assert_eq!(t.mount_block_id, "block:mount-1");
    }

    #[test]
    fn ticket_parse_reports_missing_field() {
        let v = Value::String(r#"{"ticket":"x"}"#.to_string());
        let err = ShareTicket::from_value(&v).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("shared_tree_id"), "msg={msg}");
    }

    #[test]
    fn ticket_parse_rejects_non_string() {
        let v = Value::Integer(42);
        let err = ShareTicket::from_value(&v).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("not a String"), "msg={msg}");
    }

    /// A notice about ending a share, with ids as long as the product makes
    /// them: a share id is a UUID, a mount is `block:` and a UUID, a peer is
    /// the debug form of a key.
    fn notice_about_ending_a_share() -> impl proptest::strategy::Strategy<Value = Condition> {
        use proptest::prelude::*;
        let uuid = "[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-8[0-9a-f]{3}-[0-9a-f]{12}";
        let mount = move || uuid.prop_map(|id| format!("block:{id}"));
        prop_oneof![
            (uuid, mount()).prop_map(|(subject, mount)| Condition {
                subject,
                reason: ConditionKind::NestedShareLoaded { mount },
            }),
            (uuid, "[0-9a-f]{64}").prop_map(|(subject, key)| Condition {
                subject,
                reason: ConditionKind::BearerTicketEnrollment {
                    peer: format!("PublicKey({key})"),
                },
            }),
            (uuid, mount(), prop::collection::vec(mount(), 1..4)).prop_map(
                |(subject, canonical, duplicates)| Condition {
                    subject,
                    reason: ConditionKind::DuplicateMount {
                        canonical,
                        duplicates,
                    },
                }
            ),
        ]
    }

    fn the_toast_shows_the_warning(notice: Condition) {
        let mut s = ShareUiState::new();
        s.apply_degraded(notice);
        let shown = toast_lines(&s.toasts[0]).join("\n");
        assert!(
            shown.contains(holon_conditions::condition_detail::UNSHARING_DELETES_GUEST_COPY),
            "the toast cuts the warning: {shown}"
        );
    }

    const A_SHARE: &str = "0b2f6c1e-3d9a-4d52-9d0e-6f3f5a1f7c11";
    const A_MOUNT: &str = "block:7c1e0b2f-9a3d-4d52-8d0e-1f7c116f3f5a";

    #[test]
    fn the_toast_about_a_share_in_two_places_shows_the_warning() {
        the_toast_shows_the_warning(Condition {
            subject: A_SHARE.into(),
            reason: ConditionKind::DuplicateMount {
                canonical: A_MOUNT.into(),
                duplicates: vec![A_MOUNT.replace("7c1e", "8d2f")],
            },
        });
    }

    #[test]
    fn the_toast_about_a_share_inside_a_share_shows_the_warning() {
        the_toast_shows_the_warning(Condition {
            subject: A_SHARE.into(),
            reason: ConditionKind::NestedShareLoaded {
                mount: A_MOUNT.into(),
            },
        });
    }

    #[test]
    fn the_toast_about_a_ticket_peer_shows_the_warning() {
        the_toast_shows_the_warning(Condition {
            subject: A_SHARE.into(),
            reason: ConditionKind::BearerTicketEnrollment {
                peer: format!("PublicKey({})", "a".repeat(64)),
            },
        });
    }

    proptest::proptest! {
        #[test]
        fn each_toast_about_ending_a_share_shows_the_warning(
            notice in notice_about_ending_a_share()
        ) {
            the_toast_shows_the_warning(notice);
        }
    }
}
