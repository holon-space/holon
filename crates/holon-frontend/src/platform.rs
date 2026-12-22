//! Platform capabilities and boot-step disclosure.
//!
//! Two boot paths assemble a Holon session: the shared DI wiring
//! (`holon_app::wiring::add_frontend`, every native frontend) and the
//! hand-mirrored browser-worker assembly (`holon-worker`'s
//! `build_engine_state`). The worker exists because `holon-app` is not
//! wasm-buildable; until that dependency split lands, the two paths drift, and
//! every drift so far degraded SILENTLY — an omitted step announces itself only
//! as a runtime failure someone eventually debugs.
//!
//! This module makes the divergence a log line. A boot path records each step
//! it performs on a [`BootDisclosure`]; [`BootDisclosure::finish`] then reports
//! every step that never ran, separating the three reasons one can be missing:
//!
//! - the platform cannot host it ([`SkipReason::MissingCapability`], `warn!`) —
//!   a disclosed degradation, which is what CLAUDE.md's error-handling policy
//!   asks for;
//! - this session is not configured for it ([`SkipReason::ConfigAbsent`],
//!   `info!`) — expected and quiet at warn level, but never invisible;
//! - nothing stopped it ([`SkipReason::NoPlatformReason`], `warn!`) — drift
//!   between the two paths, i.e. a bug waiting to be found.
//!
//! A step that runs in a background task ([`BootDisclosure::in_background`])
//! is none of these: the report records it as performed or failed when the
//! task ends.
//!
//! **`finish()` cannot be forgotten.** It CONSUMES the disclosure and returns a
//! [`BootReport`] that `SessionParts` requires, so a boot path that skips the
//! disclosure does not compile. An earlier design returned the report through a
//! query method that answered "empty" both when nothing was skipped and when
//! the terminator was never called — deleting the `finish()` call left every
//! gate green while disarming the whole ledger.
//!
//! `finish` both logs and returns the list, so tests assert on the returned
//! value and need no tracing subscriber (the wasm log sink routes every level
//! to `console.error`, so a level-based assertion would be meaningless anyway).

use std::sync::Arc;
use std::sync::Mutex;

use futures_signals::signal::Mutable;
use futures_signals::signal::MutableSignal;

/// A platform facility a boot step can need.
///
/// Only facilities some boot step actually gates on appear here. Notably absent
/// is a "background tasks" capability: the worker's current-thread runtime IS a
/// real constraint, but no boot step turned out to require detached execution —
/// the one candidate (`PostReady`) has an inline `await` arm and runs fine
/// without it. An unused capability is a fake excuse waiting to be handed out.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PlatformCapability {
    /// A host filesystem reachable through `tokio::fs` and `notify` watches.
    /// OPFS does not count: the org layer cannot watch or traverse it.
    Filesystem,
    /// Spawning child processes (MCP integration servers, post-write hooks).
    ProcessSpawn,
}

impl PlatformCapability {
    pub fn label(self) -> &'static str {
        match self {
            Self::Filesystem => "filesystem",
            Self::ProcessSpawn => "process-spawn",
        }
    }
}

impl std::fmt::Display for PlatformCapability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// What a platform offers. Constructed only from the named shapes below, so a
/// caller cannot invent a set that no real target has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PlatformCapabilities(&'static [PlatformCapability]);

impl PlatformCapabilities {
    /// Desktop / CLI / test hosts: everything.
    pub const NATIVE: Self = Self(&[
        PlatformCapability::Filesystem,
        PlatformCapability::ProcessSpawn,
    ]);

    /// `holon-worker` on `wasm32-wasip1-threads`: neither. Storage is an OPFS
    /// shim the org layer cannot use, and there are no processes.
    pub const BROWSER_WORKER: Self = Self(&[]);

    /// The capabilities of the target this code is compiled for.
    ///
    /// A boot path that IS the browser worker names [`Self::BROWSER_WORKER`]
    /// directly instead — the worker keeps the same reduced shape when it is
    /// compiled natively for a `cargo check`.
    pub const fn current() -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            Self::BROWSER_WORKER
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self::NATIVE
        }
    }

    pub fn has(self, capability: PlatformCapability) -> bool {
        self.0.contains(&capability)
    }
}

/// A step of the session boot sequence that at least one boot path skips.
///
/// Steps both paths always perform are deliberately absent — this enum exists
/// to name divergences, not to mirror the wiring.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum BootStep {
    /// Model.md invariant 10: reject a vault consolidated under another mode.
    ConsolidatorEpochGuard,
    /// Tells the frontend that edits stopped reaching disk. Needs no
    /// filesystem itself — it is a plain provider that emits on the bus.
    WritebackDisclosure,
    /// `ThemeRegistry` + `PreferenceDef`s — pure data, no platform need.
    ThemeAndPreferences,
    /// `UiInfo` (window/viewport description) into DI.
    UiInfo,
    /// The org vault: parser, file-sync controller, watcher.
    OrgModeIngest,
    /// External MCP providers configured from `{config_dir}/integrations`.
    McpIntegrations,
    /// Registering MCP-backed FDW tables + the matview hook on the engine.
    McpFdwTables,
    /// Mirroring the integrations enablement store into `integration_state`,
    /// which the seeded Integrations sidebar section queries.
    IntegrationStateProjection,
    /// `PublishErrorTracker`, the session's publish-failure record.
    PublishErrorTracker,
    /// The org initial-scan readiness signal handed to the session.
    FileWatcherReadySignal,
    /// `DbHandle::transition_to_ready` — the actor stays in boot mode without
    /// it.
    TransitionDbToReady,
    /// Declaring again every type an earlier boot declared at runtime.
    RedeclareStoredTypes,
    /// Seeding the bundled default layout so the shell has something to render.
    SeedDefaultLayout,
    /// Rule/action discovery. Without it seeded rules never fire.
    StartActionWatchers,
    /// A registry-backed `LinkTargetClassifier`; its absence leaves built-in
    /// schemes only, so links to registered entity types stop resolving.
    RegistryLinkClassifier,
    /// Post-readiness work: await the org scan, open the `SyncGate`, resolve
    /// the Loro sync controller. Its `wait_for_ready` arm awaits inline, so
    /// it needs no detached execution; on the worker its body would be
    /// largely vacuous (no scan signal, no Loro controller), but "vacuous"
    /// is not "impossible", so skipping it reads as drift rather than as a
    /// platform excuse.
    PostReady,
}

impl BootStep {
    pub const ALL: [BootStep; 16] = [
        Self::ConsolidatorEpochGuard,
        Self::WritebackDisclosure,
        Self::ThemeAndPreferences,
        Self::UiInfo,
        Self::OrgModeIngest,
        Self::McpIntegrations,
        Self::McpFdwTables,
        Self::IntegrationStateProjection,
        Self::PublishErrorTracker,
        Self::FileWatcherReadySignal,
        Self::TransitionDbToReady,
        Self::RedeclareStoredTypes,
        Self::SeedDefaultLayout,
        Self::StartActionWatchers,
        Self::RegistryLinkClassifier,
        Self::PostReady,
    ];

    /// The capability without which this step cannot run ANYWHERE. `None` means
    /// the step is portable — so skipping it is drift, never degradation.
    ///
    /// The bar is "cannot run", not "would not do anything useful". A step
    /// whose body is merely empty on some platform still returns `None`:
    /// handing it a capability excuse would silence a real divergence on
    /// content grounds.
    pub fn requires(self) -> Option<PlatformCapability> {
        match self {
            Self::ConsolidatorEpochGuard | Self::OrgModeIngest | Self::FileWatcherReadySignal => {
                Some(PlatformCapability::Filesystem)
            }
            Self::McpIntegrations | Self::McpFdwTables | Self::IntegrationStateProjection => {
                Some(PlatformCapability::ProcessSpawn)
            }
            Self::WritebackDisclosure
            | Self::ThemeAndPreferences
            | Self::UiInfo
            | Self::PublishErrorTracker
            | Self::TransitionDbToReady
            | Self::RedeclareStoredTypes
            | Self::SeedDefaultLayout
            | Self::StartActionWatchers
            | Self::RegistryLinkClassifier
            | Self::PostReady => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ConsolidatorEpochGuard => "consolidator-epoch-guard",
            Self::WritebackDisclosure => "writeback-disclosure",
            Self::ThemeAndPreferences => "theme-and-preferences",
            Self::UiInfo => "ui-info",
            Self::OrgModeIngest => "orgmode-ingest",
            Self::McpIntegrations => "mcp-integrations",
            Self::McpFdwTables => "mcp-fdw-tables",
            Self::IntegrationStateProjection => "integration-state-projection",
            Self::PublishErrorTracker => "publish-error-tracker",
            Self::FileWatcherReadySignal => "file-watcher-ready-signal",
            Self::TransitionDbToReady => "transition-db-to-ready",
            Self::RedeclareStoredTypes => "redeclare-stored-types",
            Self::SeedDefaultLayout => "seed-default-layout",
            Self::StartActionWatchers => "start-action-watchers",
            Self::RegistryLinkClassifier => "registry-link-classifier",
            Self::PostReady => "post-ready",
        }
    }
}

impl std::fmt::Display for BootStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Why a boot step did not run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SkipReason {
    /// Disclosed degradation: the platform cannot host this step.
    MissingCapability(PlatformCapability),
    /// This session is not configured for the step (no vault root, no
    /// integrations directory). Expected, so it discloses at `info!`.
    ConfigAbsent(&'static str),
    /// Drift: the platform could have run it and the boot path did not.
    NoPlatformReason,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SkippedStep {
    pub step: BootStep,
    pub reason: SkipReason,
}

/// Proof that a boot path finished its disclosure, and the result.
///
/// `SessionParts` requires one, which is what stops a boot path from quietly
/// dropping the ledger: there is no way to build a session without having
/// called [`BootDisclosure::finish`].
#[derive(Clone)]
pub struct BootReport {
    capabilities: PlatformCapabilities,
    skipped: Vec<SkippedStep>,
    state: Arc<Mutex<State>>,
}

impl std::fmt::Debug for BootReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootReport")
            .field("capabilities", &self.capabilities)
            .field("skipped", &self.skipped)
            .field("in_background", &self.in_background())
            .field("failed", &self.failed())
            .finish()
    }
}

impl BootReport {
    /// Every step that did not run, with the reason it did not.
    pub fn skipped(&self) -> &[SkippedStep] {
        &self.skipped
    }

    /// The steps that were skipped with no platform or config excuse — the
    /// drift set. This is the list that should be empty on every boot path.
    pub fn drift(&self) -> Vec<BootStep> {
        self.skipped
            .iter()
            .filter(|s| s.reason == SkipReason::NoPlatformReason)
            .map(|s| s.step)
            .collect()
    }

    pub fn capabilities(&self) -> PlatformCapabilities {
        self.capabilities
    }

    /// The background steps that have not ended yet. Read live: a step leaves
    /// this list when it ends, after the report was built.
    pub fn in_background(&self) -> Vec<BootStep> {
        lock(&self.state).in_background()
    }

    /// The steps that ran and failed, with why. Read live, like
    /// [`Self::in_background`].
    pub fn failed(&self) -> Vec<(BootStep, String)> {
        lock(&self.state)
            .steps
            .iter()
            .filter_map(|(step, result)| match result {
                StepResult::Failed(why) => Some((*step, why.clone())),
                _ => None,
            })
            .collect()
    }

    /// Ticks each time a background step ends, so a view of
    /// [`Self::in_background`] and [`Self::failed`] knows to read them again.
    pub fn background_step_ended(&self) -> MutableSignal<u64> {
        lock(&self.state).ended.signal()
    }
}

/// Records which boot steps a path performed and discloses the rest.
///
/// Cloneable and internally shared so the shared wiring can record its
/// registration-phase steps and then hand the same ledger to the
/// `FrontendSession` factory closure, which records the remaining steps and
/// calls [`Self::finish`].
///
/// A step has one result. Recording it as performed, or as absent, again
/// changes nothing; every other second call for a step panics.
#[derive(Clone)]
pub struct BootDisclosure {
    capabilities: PlatformCapabilities,
    state: Arc<Mutex<State>>,
}

#[derive(Clone, Debug)]
enum StepResult {
    Performed,
    AbsentByConfig(&'static str),
    InBackground,
    Failed(String),
}

impl std::fmt::Display for StepResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Performed => f.write_str("performed"),
            Self::AbsentByConfig(why) => write!(f, "absent by config ({why})"),
            Self::InBackground => f.write_str("in background"),
            Self::Failed(why) => write!(f, "failed ({why})"),
        }
    }
}

struct State {
    /// At most one entry per step, in the order the results came in.
    steps: Vec<(BootStep, StepResult)>,
    ended: Mutable<u64>,
}

impl State {
    fn result(&self, step: BootStep) -> Option<&StepResult> {
        self.steps
            .iter()
            .find(|(s, _)| *s == step)
            .map(|(_, result)| result)
    }

    fn in_background(&self) -> Vec<BootStep> {
        self.steps
            .iter()
            .filter(|(_, result)| matches!(result, StepResult::InBackground))
            .map(|(step, _)| *step)
            .collect()
    }
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state
        .lock()
        .expect("BootDisclosure mutex poisoned — a boot step panicked while recording")
}

impl BootDisclosure {
    pub fn new(capabilities: PlatformCapabilities) -> Self {
        Self {
            capabilities,
            state: Arc::new(Mutex::new(State {
                steps: Vec::new(),
                ended: Mutable::new(0),
            })),
        }
    }

    pub fn capabilities(&self) -> PlatformCapabilities {
        self.capabilities
    }

    fn record(&self, step: BootStep, new: StepResult) {
        let mut state = self.lock();
        let Some(recorded) = state.result(step).cloned() else {
            state.steps.push((step, new));
            return;
        };
        // A panic under the lock poisons it, and the drop of a live
        // `BackgroundStep` would then abort the process.
        drop(state);
        match (&recorded, &new) {
            (StepResult::Performed, StepResult::Performed)
            | (StepResult::AbsentByConfig(_), StepResult::AbsentByConfig(_)) => {}
            _ => panic!("boot step `{step}` is recorded as {recorded}, not also as {new}"),
        }
    }

    /// Record that `step` ran. Call it at the step's site, so deleting the step
    /// deletes its mark and the disclosure goes loud on the next boot.
    pub fn performed(&self, step: BootStep) {
        self.record(step, StepResult::Performed);
    }

    /// Record that `step` was skipped because this session is not configured
    /// for it — no vault root, no integrations directory. Keeps an expected
    /// absence out of the drift set without making it invisible.
    pub fn absent_by_config(&self, step: BootStep, reason: &'static str) {
        self.record(step, StepResult::AbsentByConfig(reason));
    }

    /// Record that `step` ran and failed: the boot goes on without what the
    /// step provides, and the report names the step with `why`.
    pub fn failed(&self, step: BootStep, why: impl std::fmt::Display) {
        let why = why.to_string();
        self.record(step, StepResult::Failed(why.clone()));
        log_failure(step, &why);
    }

    /// Record that `step` runs in a task that may outlive the boot. The step
    /// counts as performed only when that task reports success through the
    /// returned handle; a failure, or a task that ends without reporting,
    /// records it as failed.
    pub fn in_background(&self, step: BootStep) -> BackgroundStep {
        self.record(step, StepResult::InBackground);
        BackgroundStep {
            state: self.state.clone(),
            step,
        }
    }

    /// Close the ledger: log every step that did not run and return the report.
    ///
    /// Consumes the disclosure, and the returned [`BootReport`] is required to
    /// build a session — that is what makes forgetting this call a compile
    /// error instead of a silently disarmed ledger.
    pub fn finish(self) -> BootReport {
        let state = self.lock();
        let skipped: Vec<SkippedStep> = BootStep::ALL
            .into_iter()
            .filter_map(|step| {
                let reason = match state.result(step) {
                    Some(StepResult::AbsentByConfig(why)) => SkipReason::ConfigAbsent(why),
                    Some(_) => return None,
                    None => match step.requires() {
                        Some(capability) if !self.capabilities.has(capability) => {
                            SkipReason::MissingCapability(capability)
                        }
                        _ => SkipReason::NoPlatformReason,
                    },
                };
                Some(SkippedStep { step, reason })
            })
            .collect();
        for skip in &skipped {
            match skip.reason {
                SkipReason::MissingCapability(capability) => tracing::warn!(
                    "boot [component=platform-capabilities]: step `{}` SKIPPED — this platform \
                     has no `{capability}`. The feature it provides is unavailable for this \
                     session.",
                    skip.step
                ),
                SkipReason::ConfigAbsent(why) => tracing::info!(
                    "boot [component=platform-capabilities]: step `{}` skipped — {why}. Expected \
                     for this configuration; the feature is simply not in use.",
                    skip.step
                ),
                SkipReason::NoPlatformReason => tracing::warn!(
                    "boot [component=platform-capabilities]: step `{}` SKIPPED with NO platform \
                     reason — this boot path has drifted from the shared wiring \
                     (crates/holon-app/src/wiring.rs) and the feature is silently missing.",
                    skip.step
                ),
            }
        }
        for step in state.in_background() {
            tracing::info!(
                "boot [component=platform-capabilities]: step `{step}` still runs in the \
                 background; its outcome is recorded when it ends"
            );
        }
        drop(state);
        BootReport {
            capabilities: self.capabilities,
            skipped,
            state: self.state,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.state)
    }
}

/// A boot step that runs in a background task: see
/// [`BootDisclosure::in_background`].
pub struct BackgroundStep {
    state: Arc<Mutex<State>>,
    step: BootStep,
}

impl BackgroundStep {
    pub fn performed(self) {
        self.end(StepResult::Performed);
    }

    pub fn failed(self, why: impl Into<String>) {
        self.fail(why.into());
    }

    fn fail(&self, why: String) {
        if self.end(StepResult::Failed(why.clone())) {
            log_failure(self.step, &why);
        }
    }

    /// Whether this call ended the step: the drop after an outcome does not.
    fn end(&self, result: StepResult) -> bool {
        let mut state = lock(&self.state);
        if !matches!(state.result(self.step), Some(StepResult::InBackground)) {
            return false;
        }
        state.steps.retain(|(step, _)| *step != self.step);
        state.steps.push((self.step, result));
        state.ended.replace_with(|n| *n + 1);
        true
    }
}

fn log_failure(step: BootStep, why: &str) {
    tracing::error!("boot [component=platform-capabilities]: step `{step}` FAILED: {why}");
}

impl Drop for BackgroundStep {
    fn drop(&mut self) {
        self.fail("its task ended without reporting an outcome".to_string());
    }
}

#[cfg(test)]
mod tests {
    use std::panic::AssertUnwindSafe;
    use std::panic::catch_unwind;

    use proptest::prelude::*;

    use super::*;

    fn steps_of(report: &BootReport, reason: SkipReason) -> Vec<BootStep> {
        report
            .skipped()
            .iter()
            .filter(|s| s.reason == reason)
            .map(|s| s.step)
            .collect()
    }

    #[test]
    fn all_lists_every_step_exactly_once() {
        let mut seen = Vec::new();
        for step in BootStep::ALL {
            assert!(
                !seen.contains(&step),
                "{step} listed twice in BootStep::ALL"
            );
            seen.push(step);
        }
    }

    #[test]
    fn native_boot_that_performs_every_step_discloses_nothing() {
        let disclosure = BootDisclosure::new(PlatformCapabilities::NATIVE);
        for step in BootStep::ALL {
            disclosure.performed(step);
        }
        assert_eq!(disclosure.finish().skipped(), &[]);
    }

    /// The worker's shape: it seeds, starts watchers, and gets theme /
    /// preferences / error tracker for free from `SessionParts`. Every skip
    /// must be classified, and the steps with no platform excuse must be
    /// named as drift — that partition is the whole point.
    #[test]
    fn browser_worker_shape_separates_degradation_from_drift() {
        let disclosure = BootDisclosure::new(PlatformCapabilities::BROWSER_WORKER);
        for step in [
            BootStep::SeedDefaultLayout,
            BootStep::StartActionWatchers,
            BootStep::ThemeAndPreferences,
            BootStep::PublishErrorTracker,
        ] {
            disclosure.performed(step);
        }

        let report = disclosure.finish();
        assert_eq!(report.skipped().len(), BootStep::ALL.len() - 4);
        assert_eq!(
            report.drift(),
            vec![
                BootStep::WritebackDisclosure,
                BootStep::UiInfo,
                BootStep::TransitionDbToReady,
                BootStep::RedeclareStoredTypes,
                BootStep::RegistryLinkClassifier,
                BootStep::PostReady,
            ]
        );
        assert_eq!(
            steps_of(
                &report,
                SkipReason::MissingCapability(PlatformCapability::Filesystem)
            ),
            vec![
                BootStep::ConsolidatorEpochGuard,
                BootStep::OrgModeIngest,
                BootStep::FileWatcherReadySignal,
            ]
        );
        assert_eq!(
            steps_of(
                &report,
                SkipReason::MissingCapability(PlatformCapability::ProcessSpawn)
            ),
            vec![
                BootStep::McpIntegrations,
                BootStep::McpFdwTables,
                BootStep::IntegrationStateProjection,
            ]
        );
    }

    /// A capability-gated step skipped on a platform that HAS the capability is
    /// drift, not degradation — otherwise a native regression would hide behind
    /// the excuse the wasm target earned.
    #[test]
    fn capability_present_but_step_skipped_reads_as_drift() {
        let disclosure = BootDisclosure::new(PlatformCapabilities::NATIVE);
        for step in BootStep::ALL {
            if step != BootStep::OrgModeIngest {
                disclosure.performed(step);
            }
        }
        assert_eq!(
            disclosure.finish().skipped(),
            &[SkippedStep {
                step: BootStep::OrgModeIngest,
                reason: SkipReason::NoPlatformReason,
            }]
        );
    }

    /// A vault-less native session must not report org ingest as drift, and
    /// must not stay silent about it either.
    #[test]
    fn config_absence_is_disclosed_without_counting_as_drift() {
        let disclosure = BootDisclosure::new(PlatformCapabilities::NATIVE);
        for step in BootStep::ALL {
            if step != BootStep::OrgModeIngest {
                disclosure.performed(step);
            }
        }
        disclosure.absent_by_config(BootStep::OrgModeIngest, "no vault root configured");

        let report = disclosure.finish();
        assert_eq!(report.drift(), Vec::new());
        assert_eq!(
            report.skipped(),
            &[SkippedStep {
                step: BootStep::OrgModeIngest,
                reason: SkipReason::ConfigAbsent("no vault root configured"),
            }]
        );
    }

    /// A step still running when the ledger closes is neither skipped nor
    /// performed; the report learns its outcome when the task ends.
    #[test]
    fn a_background_step_counts_only_once_it_succeeds() {
        let disclosure = BootDisclosure::new(PlatformCapabilities::NATIVE);
        let seed = disclosure.in_background(BootStep::SeedDefaultLayout);
        let report = disclosure.finish();
        assert!(
            !report
                .skipped()
                .iter()
                .any(|s| s.step == BootStep::SeedDefaultLayout)
        );
        assert_eq!(report.in_background(), vec![BootStep::SeedDefaultLayout]);

        seed.performed();
        assert_eq!(report.in_background(), Vec::new());
        assert_eq!(report.failed(), Vec::new());
    }

    #[test]
    fn a_background_step_that_fails_is_recorded_as_failed() {
        let disclosure = BootDisclosure::new(PlatformCapabilities::NATIVE);
        let seed = disclosure.in_background(BootStep::SeedDefaultLayout);
        let report = disclosure.finish();
        seed.failed("the scan could not run");
        assert_eq!(report.in_background(), Vec::new());
        assert_eq!(
            report.failed(),
            vec![(
                BootStep::SeedDefaultLayout,
                "the scan could not run".to_string()
            )]
        );
    }

    /// A view of the live lists learns that a step ended without polling.
    #[test]
    fn a_background_step_ending_ticks_the_report_signal() {
        use futures::StreamExt;
        use futures::executor::block_on;
        use futures_signals::signal::SignalExt;

        let disclosure = BootDisclosure::new(PlatformCapabilities::NATIVE);
        let seed = disclosure.in_background(BootStep::SeedDefaultLayout);
        let report = disclosure.finish();
        let mut ended = report.background_step_ended().to_stream();
        assert_eq!(block_on(ended.next()), Some(0));
        seed.failed("the scan could not run");
        assert_eq!(block_on(ended.next()), Some(1));
    }

    /// A task that panics or is aborted drops its handle unreported.
    #[test]
    fn a_background_step_dropped_without_an_outcome_is_recorded_as_failed() {
        let disclosure = BootDisclosure::new(PlatformCapabilities::NATIVE);
        drop(disclosure.in_background(BootStep::SeedDefaultLayout));
        let report = disclosure.finish();
        assert_eq!(
            report
                .failed()
                .into_iter()
                .map(|(s, _)| s)
                .collect::<Vec<_>>(),
            vec![BootStep::SeedDefaultLayout]
        );
        assert!(
            !report
                .skipped()
                .iter()
                .any(|s| s.step == BootStep::SeedDefaultLayout)
        );
    }

    /// A missing capability outranks nothing: a step the platform cannot host
    /// stays a disclosed degradation even on a path that never reached the
    /// config check.
    #[test]
    fn missing_capability_outranks_drift_for_the_same_step() {
        let disclosure = BootDisclosure::new(PlatformCapabilities::BROWSER_WORKER);
        let report = disclosure.finish();
        assert_eq!(
            steps_of(
                &report,
                SkipReason::MissingCapability(PlatformCapability::Filesystem)
            ),
            vec![
                BootStep::ConsolidatorEpochGuard,
                BootStep::OrgModeIngest,
                BootStep::FileWatcherReadySignal,
            ]
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum Call {
        Performed,
        Absent(&'static str),
        InBackground,
        Failed(&'static str),
        HandlePerformed,
        HandleFailed(&'static str),
        HandleDropped,
    }

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Demanded {
        Performed,
        Absent(&'static str),
        InBackground,
        Failed(&'static str),
    }

    impl Demanded {
        fn word(self) -> &'static str {
            match self {
                Self::Performed => "performed",
                Self::Absent(_) => "absent by config",
                Self::InBackground => "in background",
                Self::Failed(_) => "failed",
            }
        }
    }

    /// What the report demands of a step, and the call that decided it.
    type Model = [Option<(usize, Demanded)>; 2];

    #[derive(PartialEq, Debug)]
    struct Observed {
        skipped: Vec<SkippedStep>,
        failed: Vec<(BootStep, String)>,
        in_background: Vec<BootStep>,
        ended: u64,
    }

    fn demanded_report(
        capabilities: PlatformCapabilities,
        steps: [BootStep; 2],
        model: &Model,
        ended: u64,
    ) -> Observed {
        let mut recorded: Vec<(usize, BootStep, Demanded)> = steps
            .into_iter()
            .zip(model)
            .filter_map(|(step, entry)| entry.map(|(call, result)| (call, step, result)))
            .collect();
        recorded.sort_by_key(|(call, ..)| *call);
        let skipped = BootStep::ALL
            .into_iter()
            .filter_map(|step| {
                let reason = match recorded.iter().find(|(_, s, _)| *s == step) {
                    Some((_, _, Demanded::Absent(why))) => SkipReason::ConfigAbsent(why),
                    Some(_) => return None,
                    None => match step.requires() {
                        Some(capability) if !capabilities.has(capability) => {
                            SkipReason::MissingCapability(capability)
                        }
                        _ => SkipReason::NoPlatformReason,
                    },
                };
                Some(SkippedStep { step, reason })
            })
            .collect();
        Observed {
            skipped,
            failed: recorded
                .iter()
                .filter_map(|(_, step, result)| match result {
                    Demanded::Failed(why) => Some((*step, why.to_string())),
                    _ => None,
                })
                .collect(),
            in_background: recorded
                .iter()
                .filter(|(_, _, result)| *result == Demanded::InBackground)
                .map(|(_, step, _)| *step)
                .collect(),
            ended,
        }
    }

    /// Runs `calls`, each on one of the two `steps`, against the model. A
    /// handle call on a step without a live handle is no call.
    fn check_calls(
        capabilities: PlatformCapabilities,
        steps: [BootStep; 2],
        calls: &[(usize, Call)],
    ) -> Result<(), String> {
        let disclosure = BootDisclosure::new(capabilities);
        // Closed before the first call, so its live lists must follow each one.
        let early = disclosure.clone().finish();
        let mut handles: [Option<BackgroundStep>; 2] = [None, None];
        let mut model: Model = [None, None];
        let mut ended = 0;

        let mut run = || {
            for (n, &(i, call)) in calls.iter().enumerate() {
                let step = steps[i];
                let red = |what: String| Err(format!("call {n} {call:?} on `{step}`: {what}"));
                let (new, ends_handle) = match call {
                    Call::Performed => (Demanded::Performed, false),
                    Call::Absent(why) => (Demanded::Absent(why), false),
                    Call::InBackground => (Demanded::InBackground, false),
                    Call::Failed(why) => (Demanded::Failed(why), false),
                    Call::HandlePerformed => (Demanded::Performed, true),
                    Call::HandleFailed(why) => (Demanded::Failed(why), true),
                    Call::HandleDropped => (
                        Demanded::Failed("its task ended without reporting an outcome"),
                        true,
                    ),
                };
                if ends_handle && handles[i].is_none() {
                    continue;
                }
                let handle = ends_handle.then(|| handles[i].take()).flatten();
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    match call {
                        Call::Performed => disclosure.performed(step),
                        Call::Absent(why) => disclosure.absent_by_config(step, why),
                        Call::InBackground => return Some(disclosure.in_background(step)),
                        Call::Failed(why) => disclosure.failed(step, why),
                        Call::HandlePerformed => handle.unwrap().performed(),
                        Call::HandleFailed(why) => handle.unwrap().failed(why),
                        Call::HandleDropped => drop(handle),
                    }
                    None
                }));

                let refused = match (model[i], new) {
                    _ if ends_handle => None,
                    (None, _)
                    | (Some((_, Demanded::Performed)), Demanded::Performed)
                    | (Some((_, Demanded::Absent(_))), Demanded::Absent(_)) => None,
                    (Some((_, recorded)), _) => Some(recorded),
                };
                match (outcome, refused) {
                    (Ok(handle), None) => {
                        if handle.is_some() {
                            handles[i] = handle;
                        }
                        if ends_handle || model[i].is_none() {
                            model[i] = Some((n, new));
                        }
                        ended += u64::from(ends_handle);
                    }
                    (Err(payload), Some(recorded)) => {
                        let text = payload
                            .downcast_ref::<String>()
                            .expect("a formatted panic text");
                        for part in [step.label(), recorded.word(), new.word()] {
                            if !text.contains(part) {
                                return red(format!("the panic {text:?} does not name {part:?}"));
                            }
                        }
                    }
                    (Ok(handle), Some(recorded)) => {
                        std::mem::forget(handle);
                        return red(format!("no panic, but the step is already {recorded:?}"));
                    }
                    (Err(_), None) => return red("a panic, but the call is legal".to_string()),
                }

                let demanded = demanded_report(capabilities, steps, &model, ended);
                for (name, report) in [("early", None), ("new", Some(disclosure.clone()))] {
                    let observed = catch_unwind(AssertUnwindSafe(|| {
                        let new = report.map(BootDisclosure::finish);
                        let live = new.as_ref().unwrap_or(&early);
                        let ended = lock(&live.state).ended.get();
                        Observed {
                            skipped: match &new {
                                Some(new) => new.skipped().to_vec(),
                                None => demanded.skipped.clone(),
                            },
                            failed: live.failed(),
                            in_background: live.in_background(),
                            ended,
                        }
                    }));
                    match observed {
                        Ok(observed) if observed == demanded => {}
                        Ok(observed) => {
                            return red(format!(
                                "the {name} report says {observed:?}, demanded {demanded:?}"
                            ));
                        }
                        Err(_) => return red(format!("the {name} report cannot be read")),
                    }
                }
            }
            Ok(())
        };
        let result = run();
        if result.is_err() {
            // A handle dropped on a broken ledger can abort the process and
            // take the red with it.
            for handle in handles {
                std::mem::forget(handle);
            }
        }
        result
    }

    /// Each step has one result: the first call decides it, only the live
    /// handle of a background step changes it, and a different second call
    /// panics and leaves the ledger readable.
    #[test]
    fn each_boot_step_has_exactly_one_result() {
        const STEPS: [BootStep; 2] = [BootStep::SeedDefaultLayout, BootStep::OrgModeIngest];
        let first = [
            Call::Performed,
            Call::Absent("no vault root"),
            Call::InBackground,
            Call::Failed("disk full"),
        ];
        let second = [
            Call::Performed,
            Call::Absent("no integrations"),
            Call::InBackground,
            Call::Failed("no network"),
        ];
        let mut fixed: Vec<Vec<Call>> = first
            .iter()
            .flat_map(|a| second.iter().map(|b| vec![*a, *b]))
            .collect();
        fixed.extend([
            vec![],
            vec![Call::InBackground, Call::HandlePerformed, Call::Performed],
            vec![Call::InBackground, Call::HandleFailed("disk full")],
            vec![Call::InBackground, Call::HandleDropped],
            vec![
                Call::InBackground,
                Call::Failed("no network"),
                Call::HandlePerformed,
            ],
        ]);

        let mut reds = Vec::new();
        for calls in fixed {
            println!("fixed case {calls:?}");
            let on_first_step: Vec<_> = calls.iter().map(|call| (0, *call)).collect();
            if let Err(why) = check_calls(PlatformCapabilities::NATIVE, STEPS, &on_first_step) {
                println!("RED {calls:?}: {why}");
                reds.push(format!("{calls:?}: {why}"));
            }
        }
        assert!(reds.is_empty(), "red fixed cases:\n{}", reds.join("\n"));

        let why = || prop::sample::select(vec!["no vault root", "disk full"]);
        let call = prop_oneof![
            Just(Call::Performed),
            why().prop_map(Call::Absent),
            Just(Call::InBackground),
            why().prop_map(Call::Failed),
            Just(Call::HandlePerformed),
            why().prop_map(Call::HandleFailed),
            Just(Call::HandleDropped),
        ];
        let config = ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        };
        proptest!(config, |(
            capabilities in prop::sample::select(vec![
                PlatformCapabilities::NATIVE,
                PlatformCapabilities::BROWSER_WORKER,
            ]),
            steps in prop::sample::subsequence(BootStep::ALL.to_vec(), 2),
            calls in prop::collection::vec((0..2usize, call), 0..=8),
        )| {
            println!("drawn case {capabilities:?} {steps:?} {calls:?}");
            if let Err(why) = check_calls(capabilities, [steps[0], steps[1]], &calls) {
                println!("RED {why}");
                return Err(TestCaseError::fail(why));
            }
        });
    }
}
