use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context as _;
use fluxdi::Injector;
use fluxdi::Module;
use fluxdi::Provider;
use fluxdi::Shared;
use holon::api::BackendEngine;
use holon_api::EntityName;
use holon_api::lifecycle::SessionShutdown;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKey;
use holon_conditions::ConditionKind;
use holon_core::OperationProvider;
use holon_core::SyncGate;
use holon_core::SyncTokenStore;
use holon_core::integration_attribution::IntegrationAttribution;
use holon_mcp_client::CredentialRoot;
use holon_mcp_client::IgnoredReason;
use holon_mcp_client::IgnoredSidecar;
use holon_mcp_client::InertIntegration;
use holon_mcp_client::IntegrationConfigStore;
use holon_mcp_client::IntegrationFileConfig;
use holon_mcp_client::LoadedIntegrations;
use holon_mcp_client::McpIntegration;
use holon_mcp_client::PendingOAuthFlows;
use holon_mcp_client::PendingWriteStore;
use holon_mcp_client::SupersededSidecar;
use holon_mcp_client::build_mcp_integration;
use holon_mcp_client::integration_config::UnresolvedVar;
use holon_mcp_client::load_integration_configs;
use holon_mcp_client::oauth_bootstrap::BrowserOpener;
use holon_profiles::TypeRegistry;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::integration_projection::IntegrationStatus;
use crate::integrations_settings::IntegrationsSettingsVm;

// arch-gap: PN-SUPERVISOR
/// Record `name`'s boot outcome in the `integration_state` mirror, so the
/// left-sidebar Integrations section shows an enabled-but-broken integration as
/// broken rather than as healthy.
///
/// A failure here is logged, not fatal: the status column going stale must
/// never take down a boot that otherwise succeeded. The row itself is written
/// by `IntegrationStateProjector`, so a miss leaves `Pending` — visibly
/// unresolved rather than a wrong claim.
/// The same call also stamps the verdict onto `name`'s declared tables, so the
/// sidebar row and the render path can never disagree about whether an
/// integration is running.
async fn record_status(
    db: &holon::storage::DbHandle,
    attribution: &holon_core::integration_attribution::IntegrationAttribution,
    name: &str,
    status: crate::integration_projection::IntegrationStatus,
    cause: &str,
) {
    // A cause can be a peer's or a sidecar's own text, and it lands in the
    // Integrations row.
    let cause = &holon_mcp_client::bounded_peer_text(cause);
    attribution.set_status(name, status, cause);
    if let Err(e) = crate::integration_projection::set_integration_status(db, name, status).await {
        warn!(
            "[McpIntegrationsModule] Could not record boot status for '{name}' — the \
             Integrations section will show it as Pending: {e:#}"
        );
    }
}

/// The status word a sync health reading justifies for a CONNECTED provider.
///
/// `Untried` keeps the row at whatever the projector born it as (`Pending`) —
/// the loop has not spoken, and claiming either verdict would be inventing one.
pub(crate) fn status_for_sync_health(
    health: holon_mcp_client::SyncHealth,
) -> Option<crate::integration_projection::IntegrationStatus> {
    use crate::integration_projection::IntegrationStatus;
    match health {
        holon_mcp_client::SyncHealth::Untried => None,
        holon_mcp_client::SyncHealth::Healthy => Some(IntegrationStatus::Connected),
        holon_mcp_client::SyncHealth::Failing => Some(IntegrationStatus::SyncFailing),
    }
}

// arch-gap: PN-SUPERVISOR
/// Follow one connected integration's sync health for the life of the SESSION,
/// writing the status its batches actually justify.
///
/// A task rather than a one-shot write because the verdict is not available at
/// connect: the initial sync is only ENQUEUED there, so the first batch has not
/// run and every status written at that point is a guess.
///
/// Registered on `shutdown` because it holds a `DbHandle` and writes through
/// it — an unregistered task would outlive the store it writes to, the same
/// contract every other integration watcher keeps
/// (`IntegrationStateProjector::start`).
fn spawn_status_from_sync_health(
    db: holon::storage::DbHandle,
    attribution: holon_core::integration_attribution::IntegrationAttribution,
    name: String,
    mut health: tokio::sync::watch::Receiver<holon_mcp_client::SyncHealth>,
    shutdown: &holon_api::lifecycle::SessionShutdown,
) {
    let cancelled = shutdown.cancelled();
    // A batch that finished before this receiver existed is already "seen".
    health.mark_changed();
    let pump = async move {
        while health.changed().await.is_ok() {
            let Some(status) = status_for_sync_health(*health.borrow_and_update()) else {
                continue;
            };
            let cause = match status {
                crate::integration_projection::IntegrationStatus::SyncFailing => {
                    "connected, but at least one list keeps failing — see the log for its error"
                }
                _ => "",
            };
            record_status(&db, &attribution, &name, status, cause).await;
        }
    };
    shutdown.spawn("integration-sync-status", async move {
        tokio::select! {
            biased;
            () = cancelled => {}
            () = pump => {}
        }
    });
}

/// Follow one connected integration's inbound signal bound for the life of the
/// SESSION, disclosing each collapse.
///
/// A task rather than a one-shot read at connect: when a peer floods is the
/// peer's choice, and it is always after the connect.
fn spawn_disclose_signal_loss(
    bus: Arc<ConditionBus>,
    name: String,
    mut signals: tokio::sync::watch::Receiver<Option<String>>,
    shutdown: &holon_api::lifecycle::SessionShutdown,
) {
    let cancelled = shutdown.cancelled();
    let pump = async move {
        // The current value first: a peer can flood during the connect, which
        // is before this task exists, and waiting for the next change would
        // leave that one disclosed in the log only.
        loop {
            let collapsed = signals.borrow_and_update().clone();
            if let Some(reason) = collapsed {
                disclose_signals_collapsed(&name, &reason, &bus);
            }
            if signals.changed().await.is_err() {
                break;
            }
        }
    };
    shutdown.spawn("integration-signal-loss", async move {
        tokio::select! {
            biased;
            () = cancelled => {}
            () = pump => {}
        }
    });
}

// arch-gap: PN-SUPERVISOR
/// Follow one connected integration's transport for the life of the SESSION,
/// recording and disclosing the bound that ends a leg.
///
/// The status is written before the condition: a reader who sees the toast and
/// looks at the Integrations row must not find it still claiming the
/// integration is connected.
fn spawn_disclose_transport_end(
    db: holon::storage::DbHandle,
    attribution: holon_core::integration_attribution::IntegrationAttribution,
    bus: Arc<ConditionBus>,
    name: String,
    mut ended: tokio::sync::watch::Receiver<Option<String>>,
    shutdown: &holon_api::lifecycle::SessionShutdown,
) {
    let cancelled = shutdown.cancelled();
    let pump = async move {
        // The current value first: a bound can end the leg DURING the connect,
        // which is before this task exists.
        loop {
            let trip = ended.borrow_and_update().clone();
            if let Some(reason) = trip {
                record_status(
                    &db,
                    &attribution,
                    &name,
                    crate::integration_projection::IntegrationStatus::Unavailable,
                    &reason,
                )
                .await;
                disclose_connection_ended(&name, &reason, &bus);
            }
            if ended.changed().await.is_err() {
                break;
            }
        }
    };
    shutdown.spawn("integration-transport-end", async move {
        tokio::select! {
            biased;
            () = cancelled => {}
            () = pump => {}
        }
    });
}

/// Declare the tables `provider` owns BEFORE the connect attempt.
///
/// A sidecar names its entities whether or not the remote ever answers, so
/// declaring here is what makes a FAILED connect attributable: without it the
/// matview over `cc_session` fails hours later owned by nobody.
fn declare_entity_tables(
    attribution: &holon_core::integration_attribution::IntegrationAttribution,
    provider: &str,
    display_name: &str,
    config: &holon_mcp_client::IntegrationFileConfig,
) {
    for key in config.sidecar().entities.keys() {
        let table = holon_mcp_client::mcp_sidecar::canonical_entity_name(
            config.sidecar().entity_prefix.as_deref(),
            key,
        )
        .table_name();
        attribution.declare(
            table,
            holon_core::integration_attribution::TableOwner {
                integration: provider.to_string(),
                display_name: display_name.to_string(),
                writes: config.sidecar().write_ownership(key)
                    == holon_mcp_client::mcp_sidecar::WriteOwnership::Connector,
                status: crate::integration_projection::IntegrationStatus::Pending,
                cause: String::new(),
            },
        );
    }
}

/// The boot cause worth showing a user.
///
/// A sidecar whose `command` could not be resolved carries the classification
/// (not installed vs. not on this process's PATH) — the two need different
/// remedies, and the raw `ENOENT` tells them apart for nobody.
fn boot_cause(error: &anyhow::Error) -> String {
    match error.downcast_ref::<holon_mcp_client::command_resolution::SidecarCommandUnavailable>() {
        Some(unavailable) => unavailable.to_string(),
        None => format!("{error:#}"),
    }
}

// arch-gap: PN-SUPERVISOR
/// Disclose that `name` could not be connected at boot. Without this the
/// failure is log-only and every page backed by the integration's `cc_*`
/// tables renders blank as if the remote had no data.
fn disclose_connect_failure(name: &str, error: &anyhow::Error, bus: &ConditionBus) {
    bus.emit(Condition {
        subject: name.to_string(),
        reason: ConditionKind::IntegrationConnectFailed {
            integration: name.to_string(),
            error: holon_mcp_client::bounded_peer_text(&format!("{error:#}")),
        },
    });
}

// arch-gap: PN-SUPERVISOR
/// Disclose that `name`'s config was refused, so the connection does not run.
///
/// Same condition as a file the directory scan refuses
/// ([`disclose_ignored_sidecar`]'s `Unusable` arm) and deliberately the same
/// banner: from the user's side both are "this file names a connection that
/// cannot be used, edit it". The seam differs only in WHEN the rule fires —
/// the scan reads the text, this one resolves the variables.
///
/// `origin` is `None` for a connection this build ships, where the file to fix
/// is not the user's.
fn disclose_unusable_config(
    name: &str,
    origin: Option<&str>,
    error: &anyhow::Error,
    bus: &ConditionBus,
) {
    bus.emit(Condition {
        subject: name.to_string(),
        reason: ConditionKind::IntegrationSidecarUnusable {
            provider: name.to_string(),
            installed_path: origin.unwrap_or("(bundled with this build)").to_string(),
            why: holon_mcp_client::bounded_peer_text(&format!("{error:#}")),
        },
    });
}

// arch-gap: PN-SUPERVISOR
/// Disclose that `name` connected but came up without part of what its peer
/// publishes.
///
/// Not a connect failure: the tool list is the dispatch surface and it came
/// through, so the integration serves its operations and taking those away
/// would be the worse outcome. What is degraded is the auto-discovered
/// entities, whose absence otherwise reads as "this peer has none".
fn disclose_discovery_incomplete(name: &str, error: &str, bus: &ConditionBus) {
    warn!(
        "[IntegrationSupervisor] Provider '{name}' connected with INCOMPLETE discovery: {error}.          Entities its resource templates would have declared are not registered and do not sync."
    );
    bus.emit(Condition {
        subject: name.to_string(),
        reason: ConditionKind::IntegrationDiscoveryIncomplete {
            integration: name.to_string(),
            error: holon_mcp_client::bounded_peer_text(error),
        },
    });
}

// arch-gap: PN-SUPERVISOR
/// Disclose that `name`'s peer pushed more resource-change signals than one
/// connection may hold.
///
/// Not a sync failure and not a lost update: every signal that did not fit was
/// widened into a full re-sync, so the rows are current. What the user is told
/// is that this peer's freshness is coarse, because a peer doing this
/// repeatedly turns every notice into a full re-sync of everything it syncs.
fn disclose_signals_collapsed(name: &str, reason: &str, bus: &ConditionBus) {
    warn!(
        "[IntegrationSupervisor] Provider '{name}' pushed more resource-change signals than one \
         connection may hold: {reason}. Every entity it syncs is re-synced once instead of the \
         resources it named."
    );
    bus.emit(Condition {
        subject: name.to_string(),
        reason: ConditionKind::IntegrationChangeSignalsCollapsed {
            integration: name.to_string(),
            reason: holon_mcp_client::bounded_peer_text(reason),
        },
    });
}

// arch-gap: PN-SUPERVISOR
/// Disclose that a bound ended `name`'s transport, so it serves nothing for
/// the rest of the session.
///
/// Not a connect failure: it connected and worked. What the user is told is
/// that the pages backed by it are blank from now on and that a restart is the
/// only way back, because nothing in the process reconnects a dead leg.
fn disclose_connection_ended(name: &str, reason: &str, bus: &ConditionBus) {
    error!(
        "[IntegrationSupervisor] Provider '{name}' lost its transport to a bound: {reason}. It \
         serves no operations and syncs nothing until Holon restarts."
    );
    bus.emit(Condition {
        subject: name.to_string(),
        reason: ConditionKind::IntegrationConnectionEnded {
            integration: name.to_string(),
            reason: holon_mcp_client::bounded_peer_text(reason),
        },
    });
}

// arch-gap: PN-SUPERVISOR
/// Disclose that `name` is connectable but waiting on an OAuth grant — same
/// blank-page consequence as a failed connect, different remedy.
fn disclose_needs_auth(name: &str, auth_url: &str, bus: &ConditionBus) {
    bus.emit(Condition {
        subject: name.to_string(),
        reason: ConditionKind::IntegrationNeedsAuth {
            integration: name.to_string(),
            auth_url: auth_url.to_string(),
        },
    });
}

/// Clear `name`'s needs-authorization condition once `state` reports the
/// integration switched off: the sign-in cannot complete in this build, so
/// switching off is the only way the user can resolve it.
async fn clear_needs_auth_when_switched_off<S>(name: String, state: S, bus: Arc<ConditionBus>)
where
    S: futures_signals::signal::Signal<
            Item = holon_mcp_client::integration_state::IntegrationState,
        >,
{
    use futures::StreamExt;
    use futures_signals::signal::SignalExt;
    let mut states = std::pin::pin!(state.to_stream());
    while let Some(s) = states.next().await {
        if !s.enabled {
            break;
        }
    }
    bus.clear(&ConditionKey {
        subject: name,
        kind: ConditionKind::INTEGRATION_NEEDS_AUTH,
    });
}

// arch-gap: PN-SUPERVISOR
/// Disclose that an installed sidecar was ignored in favour of the bundled
/// one. The integration works, so nothing else in the boot path would ever say
/// that the file on disk is not what is running.
fn disclose_superseded_sidecar(s: &SupersededSidecar, bus: &ConditionBus) {
    bus.emit(Condition {
        subject: s.provider.clone(),
        reason: ConditionKind::IntegrationSidecarSuperseded {
            integration: s.provider.clone(),
            installed_path: s.installed_path.display().to_string(),
            bundled_source: s.bundled_source.to_string(),
            incompatibility: s.incompatibility.clone(),
        },
    });
}

// arch-gap: PN-SUPERVISOR
/// Disclose that an installed sidecar produced no provider at all. Its pages
/// render blank exactly like a failed connect, but nothing else in the boot
/// path would say why — the file is present, so from the user's side it looks
/// like the integration should be running.
fn disclose_ignored_sidecar(s: &IgnoredSidecar, bus: &ConditionBus) {
    let reason = match &s.reason {
        IgnoredReason::NotEnabled {
            state_path, remedy, ..
        } => ConditionKind::IntegrationNotEnabled {
            integration: s.provider.clone(),
            installed_path: s.installed_path.display().to_string(),
            state_path: state_path.display().to_string(),
            remedy: remedy.clone(),
        },
        IgnoredReason::NotBundled => ConditionKind::IntegrationSidecarNotBundled {
            provider: s.provider.clone(),
            installed_path: s.installed_path.display().to_string(),
        },
        IgnoredReason::Unusable { why } => ConditionKind::IntegrationSidecarUnusable {
            provider: s.provider.clone(),
            installed_path: s.installed_path.display().to_string(),
            why: why.clone(),
        },
    };
    bus.emit(Condition {
        subject: s.provider.clone(),
        reason,
    });
}

/// The boot log line for an installed sidecar that enabled nothing. The bus
/// carries the paths; the remedy is spelled out here, where a multi-line state
/// file fits.
fn log_ignored_sidecar(s: &IgnoredSidecar) {
    match &s.reason {
        IgnoredReason::NotEnabled {
            state_path,
            remedy,
            enabling_state_file,
        } => warn!(
            "[McpIntegrationsModule] Provider '{}' is NOT enabled, so '{}' does nothing — a \
             sidecar file is no longer the switch. To switch it on, run `{remedy}`, or write \
             '{}' yourself — ALL of it, a partial file is rejected:\n{}",
            s.provider,
            s.installed_path.display(),
            state_path.display(),
            enabling_state_file
        ),
        IgnoredReason::NotBundled => warn!(
            "[McpIntegrationsModule] '{}' refers to connection '{}', which nothing provides — \
             this build ships no sidecar for it and no usable file introduces one. Delete the \
             leftover file, or add a '{}.yaml' that declares this build's schema_version.",
            s.installed_path.display(),
            s.provider,
            s.provider
        ),
        IgnoredReason::Unusable { why } => warn!(
            "[McpIntegrationsModule] '{}' names connection '{}' but cannot be used, so that \
             connection does not exist: {why}",
            s.installed_path.display(),
            s.provider
        ),
    }
}

/// Log and disclose a provider that is switched on but has no credentials in
/// this profile.
///
/// Its pages render blank exactly like a failed connect, and from the user's
/// side the switch is ON — so saying nothing here is the silent-degradation
/// this module exists to refuse. It reads as `Unavailable` rather than
/// `Connected`, because nothing was connected.
fn log_inert_integration(i: &InertIntegration) {
    warn!(
        "[McpIntegrationsModule] {} It stays inert until it is configured: {}. Its state file is \
         '{}'.",
        i.reason,
        i.remedy,
        i.state_path.display()
    );
}

// arch-gap: PN-SUPERVISOR
fn disclose_inert_integration(i: &InertIntegration, bus: &ConditionBus) {
    bus.emit(Condition {
        subject: i.provider.clone(),
        reason: ConditionKind::IntegrationConnectFailed {
            integration: i.provider.clone(),
            error: format!("{} Remedy: {}", i.reason, i.remedy),
        },
    });
}

// arch-gap: PN-SUPERVISOR
/// An enabled integration whose sidecar declares a datatype its home cannot
/// carry. Refused as ONE unit at load: syncing the entities that pass would be
/// a silent subset, and nothing of it is built, so there is nothing to undo.
#[derive(Debug, Clone)]
struct RefusedIntegration {
    provider: String,
    refusals: Vec<crate::type_admission::TypeRefusal>,
}

impl RefusedIntegration {
    fn cause(&self) -> String {
        format!(
            "its sidecar declares {} datatype(s) their home cannot carry: {}",
            self.refusals.len(),
            self.refusals
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        )
    }
}

// arch-gap: PN-SUPERVISOR
/// Admit every enabled sidecar's datatypes; a refused integration leaves
/// `configs`, so nothing connects, builds or registers for it.
///
/// A sidecar that does not parse stays in `configs`: its connect parses it
/// again and discloses the error as a connect failure.
fn refuse_inadmissible(
    configs: &mut Vec<(String, IntegrationFileConfig)>,
) -> anyhow::Result<Vec<RefusedIntegration>> {
    let profiles = holon_capability::registry::shipped_profiles()
        .map_err(|e| anyhow::anyhow!("the shipped capability profiles must parse: {e}"))?;
    let mut refused = Vec::new();
    configs.retain(|(provider, config)| {
        let refusals =
            crate::type_admission::sidecar_refusals(&profiles, provider, config.sidecar());
        if refusals.is_empty() {
            return true;
        }
        refused.push(RefusedIntegration {
            provider: provider.clone(),
            refusals,
        });
        false
    });
    Ok(refused)
}

// arch-gap: PN-SUPERVISOR
fn disclose_refused_integration(r: &RefusedIntegration, bus: &ConditionBus) {
    bus.emit(Condition {
        subject: r.provider.clone(),
        reason: ConditionKind::IntegrationTypeRefused {
            types: r
                .refusals
                .iter()
                .map(|t| holon_conditions::condition_bus::RefusedType {
                    type_name: t.type_name.clone(),
                    field: t.field.clone(),
                    home: t.home.clone(),
                    reason: t.reason.clone(),
                })
                .collect(),
        },
    });
}

/// A `${VAR}` resolution still running after this long is waiting on the
/// keychain: the environment and the preferences answer at once.
const KEYCHAIN_SLOW: Duration = Duration::from_secs(2);

/// A connect still running after this long is disclosed, not cancelled: a
/// first-run `npx` sidecar can legitimately take that long.
const CONNECT_SLOW: Duration = Duration::from_secs(30);

/// Connects the session's integrations, each in its own session-scoped task,
/// and registers each one into the running engine when IT connects.
///
/// The session factory starts it and does not wait for any connect, so no
/// remote system is on the boot path. On connect an integration's types,
/// FDW tables, clock grains and matview hook are installed BEFORE its
/// operations reach the dispatcher: the catalog change is what re-renders
/// pages over its tables (`UiWatcher` follows the profile signal).
pub struct IntegrationSupervisor {
    configs: Arc<Vec<(String, IntegrationFileConfig)>>,
    superseded: Arc<Vec<SupersededSidecar>>,
    ignored: Arc<Vec<IgnoredSidecar>>,
    inert: Arc<Vec<InertIntegration>>,
    refused: Arc<Vec<RefusedIntegration>>,
    settings_vm: Arc<IntegrationsSettingsVm>,
    credential_root: CredentialRoot,
    pending_flows: Arc<PendingOAuthFlows>,
    pending_writes: Arc<PendingWriteStore>,
    db: holon::storage::DbHandle,
    attribution: IntegrationAttribution,
    bus: Arc<ConditionBus>,
    shutdown: Arc<SessionShutdown>,
    cache_factory: Arc<dyn holon_core::CacheFactory>,
    token_store: Arc<dyn SyncTokenStore>,
    type_registry: Arc<TypeRegistry>,
    type_write_authority: Arc<dyn holon_core::TypeWriteAuthority>,
    clock: Arc<dyn holon_api::Clock>,
    sync_gate: SyncGate,
    keychain: Arc<dyn holon_secrets::KeychainStore>,
    /// Its `preferences` are the last place a `${VAR}` is looked up.
    holon_config: Arc<holon_frontend::config::HolonConfig>,
    started: AtomicBool,
    /// Held so each connected integration's services stay alive.
    connected: Mutex<Vec<Arc<McpIntegration>>>,
}

// arch-gap: PN-SUPERVISOR
impl IntegrationSupervisor {
    /// Disclose what the integrations directory enabled, record every
    /// integration's first status, and spawn one connect task per integration.
    ///
    /// Awaits only the local store; never a connect.
    pub async fn start(self: &Arc<Self>, engine: Arc<BackendEngine>) {
        assert!(
            !self.started.swap(true, Ordering::SeqCst),
            "[IntegrationSupervisor] started twice — every integration would connect twice and \
             its operations would be refused as duplicates"
        );
        for s in self.superseded.iter() {
            disclose_superseded_sidecar(s, &self.bus);
        }
        for s in self.ignored.iter() {
            disclose_ignored_sidecar(s, &self.bus);
        }
        for i in self.inert.iter() {
            disclose_inert_integration(i, &self.bus);
        }
        for r in self.refused.iter() {
            disclose_refused_integration(r, &self.bus);
        }

        // The status writes below are refused for a provider with no enabled
        // row, and the session factory's projector runs after this.
        crate::integration_projection::IntegrationStateProjector::new(
            self.db.clone(),
            self.settings_vm.clone(),
        )
        .project()
        .await
        .unwrap_or_else(|e| {
            panic!(
                "[IntegrationSupervisor] Could not populate the integration_state mirror before \
                 connecting ({e:#}) — every provider's status would be refused and the \
                 Integrations section would read Pending forever."
            )
        });

        for i in self.inert.iter() {
            self.record_status(&i.provider, IntegrationStatus::Unavailable, &i.reason)
                .await;
        }
        for r in self.refused.iter() {
            self.record_status(&r.provider, IntegrationStatus::Unavailable, &r.cause())
                .await;
        }

        let presentation: HashMap<String, (String, Option<String>)> = self
            .settings_vm
            .rows()
            .into_iter()
            .map(|row| (row.provider.to_string(), (row.display_name, row.origin)))
            .collect();

        for (name, config) in self.configs.iter() {
            let (display_name, origin) = presentation.get(name).cloned().unwrap_or_else(|| {
                warn!(
                    "[IntegrationSupervisor] provider '{name}' has no row in the enablement \
                     store — its banners use the raw provider name"
                );
                (name.clone(), None)
            });
            declare_entity_tables(&self.attribution, name, &display_name, config);
            self.record_status(name, IntegrationStatus::Connecting, "")
                .await;

            let supervisor = self.clone();
            let engine = engine.clone();
            let name = name.clone();
            let config = config.clone();
            let cancelled = self.shutdown.cancelled();
            let bus = self.bus.clone();
            let shutdown = self.shutdown.clone();
            let db = self.db.clone();
            let attribution = self.attribution.clone();
            let panicked = name.clone();
            self.shutdown.spawn_disclosing_panic(
                format!("integration-connect:{name}"),
                async move {
                    tokio::select! {
                        biased;
                        () = cancelled => {}
                        () = supervisor.connect(engine, name, config, origin) => {}
                    }
                },
                move |panic| {
                    let cause = format!("its connect task panicked: {panic}");
                    bus.emit(Condition {
                        subject: panicked.clone(),
                        reason: ConditionKind::IntegrationConnectFailed {
                            integration: panicked.clone(),
                            error: cause.clone(),
                        },
                    });
                    shutdown.spawn(format!("integration-unavailable:{panicked}"), async move {
                        record_status(
                            &db,
                            &attribution,
                            &panicked,
                            IntegrationStatus::Unavailable,
                            &cause,
                        )
                        .await;
                    });
                },
            );
        }
    }

    async fn connect(
        self: Arc<Self>,
        engine: Arc<BackendEngine>,
        name: String,
        config: IntegrationFileConfig,
        origin: Option<String>,
    ) {
        let mcp_config = match self.resolve_vars(&name, config).await {
            Ok(c) => c,
            Err(e) if e.downcast_ref::<UnresolvedVar>().is_some() => {
                warn!(
                    "[IntegrationSupervisor] Provider '{name}' is not configured — skipping: {e}"
                );
                disclose_connect_failure(&name, &e, &self.bus);
                self.record_status(&name, IntegrationStatus::Unavailable, &format!("{e}"))
                    .await;
                return;
            }
            // The file names a connection this build will not run. Installed
            // files are user-supplied, so the session stays up (D94.a) and the
            // file and the reason are disclosed.
            Err(e) => {
                warn!(
                    "[IntegrationSupervisor] Provider '{name}' is NOT running: {e:#}. Fix the \
                     file and restart; the rest of the app is unaffected."
                );
                disclose_unusable_config(&name, origin.as_deref(), &e, &self.bus);
                self.record_status(&name, IntegrationStatus::Unavailable, &format!("{e}"))
                    .await;
                return;
            }
        };

        let connect = build_mcp_integration(
            mcp_config,
            self.db.clone(),
            self.cache_factory.clone(),
            self.token_store.clone(),
            &self.pending_flows,
            self.sync_gate.clone(),
        );
        let result = self.disclosing_slow(&name, connect).await;

        match result {
            Ok(holon_mcp_client::McpConnectionResult::Connected(mut integration)) => {
                info!(
                    "[IntegrationSupervisor] Provider '{name}' connected ({} operations)",
                    integration.operation_provider.operations().len()
                );
                if let Some(why) = integration.discovery_incomplete.clone() {
                    disclose_discovery_incomplete(&name, &why, &self.bus);
                }
                integration.set_pending_store(self.pending_writes.clone());
                if let Err(e) = self
                    .go_live(&engine, &name, origin.as_deref(), Arc::new(integration))
                    .await
                {
                    error!(
                        "[IntegrationSupervisor] Provider '{name}' connected but could not go live: {e:#}"
                    );
                    disclose_connect_failure(&name, &e, &self.bus);
                    self.record_status(&name, IntegrationStatus::Unavailable, &format!("{e:#}"))
                        .await;
                }
            }
            Ok(holon_mcp_client::McpConnectionResult::NeedsAuth {
                auth_url,
                provider_name,
            }) => {
                warn!(
                    "[IntegrationSupervisor] Provider '{provider_name}' needs OAuth — auth_url: {auth_url}"
                );
                assert_eq!(
                    provider_name, name,
                    "the connect result named provider '{provider_name}' for the config keyed \
                     '{name}' — the attribution and status keys have diverged and this \
                     integration's tables would never be marked"
                );
                disclose_needs_auth(&name, &auth_url, &self.bus);
                let (_, state) = self
                    .settings_vm
                    .signals()
                    .into_iter()
                    .find(|(provider, _)| provider.to_string() == name)
                    .unwrap_or_else(|| panic!("provider '{name}' has no state cell"));
                let cancelled = self.shutdown.cancelled();
                let clear = clear_needs_auth_when_switched_off(
                    name.clone(),
                    state.signal_cloned(),
                    self.bus.clone(),
                );
                self.shutdown
                    .spawn(format!("needs-auth-clear:{name}"), async move {
                        tokio::select! {
                            biased;
                            () = cancelled => {}
                            () = clear => {}
                        }
                    });
                self.record_status(
                    &name,
                    IntegrationStatus::NeedsAuth,
                    "needs a sign-in that this build cannot complete yet",
                )
                .await;
            }
            Err(e) => {
                warn!("[IntegrationSupervisor] Failed to connect provider '{name}': {e}");
                disclose_connect_failure(&name, &e, &self.bus);
                self.record_status(&name, IntegrationStatus::Unavailable, &boot_cause(&e))
                    .await;
            }
        }
    }

    /// Expand `config`'s `${VAR}`s on a blocking thread: the keychain read is a
    /// synchronous OS call that can wait on the user's answer to an access
    /// prompt for any length of time.
    async fn resolve_vars(
        &self,
        name: &str,
        config: IntegrationFileConfig,
    ) -> anyhow::Result<holon_mcp_client::McpIntegrationConfig> {
        let keychain = self.keychain.clone();
        let holon_config = self.holon_config.clone();
        let root = self.credential_root.clone();
        let provider = name.to_string();
        let mut resolving = tokio::task::spawn_blocking(move || {
            let lookup = holon_frontend::integration_vars::preference_var_lookup(
                &holon_config.preferences,
                |var| std::env::var(var).ok(),
                keychain.as_ref(),
            );
            config.into_mcp_config_with(provider, &lookup, &root)
        });
        let joined = match tokio::time::timeout(KEYCHAIN_SLOW, &mut resolving).await {
            Ok(joined) => joined,
            Err(_) => {
                self.record_status(name, IntegrationStatus::WaitingOnKeychain, "")
                    .await;
                self.bus.emit(Condition {
                    subject: name.to_string(),
                    reason: ConditionKind::IntegrationWaitingOnKeychain {
                        integration: name.to_string(),
                    },
                });
                let joined = resolving.await;
                self.bus.clear(&ConditionKey {
                    subject: name.to_string(),
                    kind: ConditionKind::INTEGRATION_WAITING_ON_KEYCHAIN,
                });
                self.record_status(name, IntegrationStatus::Connecting, "")
                    .await;
                joined
            }
        };
        joined.unwrap_or_else(|e| {
            panic!("[IntegrationSupervisor] resolving '{name}'s `${{VAR}}`s panicked: {e}")
        })
    }

    /// Await `connect`, raising `IntegrationConnectSlow` while it runs past
    /// [`CONNECT_SLOW`].
    async fn disclosing_slow<T>(&self, name: &str, connect: impl Future<Output = T>) -> T {
        tokio::pin!(connect);
        match tokio::time::timeout(CONNECT_SLOW, &mut connect).await {
            Ok(done) => done,
            Err(_) => {
                self.bus.emit(Condition {
                    subject: name.to_string(),
                    reason: ConditionKind::IntegrationConnectSlow {
                        integration: name.to_string(),
                        elapsed_secs: CONNECT_SLOW.as_secs(),
                    },
                });
                let done = connect.await;
                self.bus.clear(&ConditionKey {
                    subject: name.to_string(),
                    kind: ConditionKind::INTEGRATION_CONNECT_SLOW,
                });
                done
            }
        }
    }

    /// Install a connected integration into the running engine. Its operations
    /// reach the dispatcher last: that catalog change re-renders the pages over
    /// its tables, which must exist and be primed by then.
    async fn go_live(
        &self,
        engine: &BackendEngine,
        name: &str,
        origin: Option<&str>,
        integration: Arc<McpIntegration>,
    ) -> anyhow::Result<()> {
        integration
            .register_entity_types(&self.type_registry)
            .with_context(|| format!("registering the entity types of '{name}'"))?;

        // Every refusal comes before the first effect: the dispatcher is
        // append-only, so an operation routed before a failure stays routed.
        let dispatcher = engine.get_dispatcher();
        let connector: Arc<dyn OperationProvider> =
            Arc::new(ConnectedOperations(integration.clone()));
        dispatcher
            .check_provider(connector.as_ref())
            .map_err(|e| anyhow::anyhow!("registering the operations of '{name}': {e}"))?;
        let connector_serves: std::collections::HashSet<EntityName> = connector
            .operations()
            .into_iter()
            .map(|op| op.entity_name)
            .collect();
        let mut derived = Vec::new();
        for type_def in self.type_registry.all() {
            if type_def.owning_integration() != Some(name) {
                continue;
            }
            let deriving = |e: Box<dyn std::error::Error + Send + Sync>| {
                anyhow::anyhow!(
                    "deriving the write authority of '{}', mirrored by '{name}': {e}",
                    type_def.name
                )
            };
            let authority = holon::core::type_declaration::derived_write_authority(
                &type_def,
                &holon::core::type_declaration::SqlTypeWriteAuthority(
                    self.db.clone(),
                    self.clock.clone(),
                ),
                |entity| {
                    dispatcher.has_provider(entity)
                        || connector_serves.contains(&EntityName::new(entity))
                },
            )
            .map_err(deriving)?;
            if let Some(authority) = authority {
                dispatcher
                    .check_provider(authority.as_ref())
                    .map_err(deriving)?;
                derived.push((type_def, authority));
            }
        }
        anyhow::ensure!(
            !integration.sync_event_task.is_finished(),
            "the sync loop of '{name}' has stopped, so it cannot take its initial sync"
        );
        for grain in &integration.clock_grains {
            engine.hold_clock_grain(*grain).await.with_context(|| {
                format!(
                    "starting the '{}' clock grain '{name}' reads",
                    grain.as_str()
                )
            })?;
        }

        for table in &integration.fdw_backed_tables {
            engine.register_fdw_table(table).await;
        }
        engine
            .add_matview_hook(integration.sync_engine.clone() as Arc<dyn holon_core::MatviewHook>)
            .await;
        dispatcher
            .register_provider(connector)
            .map_err(|e| anyhow::anyhow!("registering the operations of '{name}': {e}"))?;
        for (type_def, authority) in derived {
            holon::core::type_declaration::install_write_authority(
                &type_def,
                authority,
                &dispatcher,
            )
            .map_err(|e| {
                anyhow::anyhow!(
                    "deriving the write authority of '{}', mirrored by '{name}': {e}",
                    type_def.name
                )
            })?;
        }
        if let Err(e) = self.register_list(&dispatcher, name, &integration) {
            warn!("[IntegrationSupervisor] Provider '{name}' runs without its remote list: {e:#}");
            disclose_unusable_config(name, origin, &e, &self.bus);
        }

        // Enqueued through the integration's serialized sync loop, so it never
        // overlaps a notification resync.
        integration
            .request_initial_sync()
            .with_context(|| format!("enqueuing the initial sync of '{name}'"))?;
        // Connecting proves the peer answers, not that its rows land: an
        // integration that syncs earns `Connected` from its first batch.
        let syncs = integration.sync_engine.has_sync_entities();
        self.record_status(
            name,
            if syncs {
                IntegrationStatus::Syncing
            } else {
                IntegrationStatus::Connected
            },
            "",
        )
        .await;
        if let Some(signals) = integration.signal_loss.clone() {
            spawn_disclose_signal_loss(self.bus.clone(), name.to_string(), signals, &self.shutdown);
        }
        if let Some(ended) = integration.transport_ended.clone() {
            spawn_disclose_transport_end(
                self.db.clone(),
                self.attribution.clone(),
                self.bus.clone(),
                name.to_string(),
                ended,
                &self.shutdown,
            );
        }
        if syncs {
            spawn_status_from_sync_health(
                self.db.clone(),
                self.attribution.clone(),
                name.to_string(),
                integration.sync_engine.health().subscribe(),
                &self.shutdown,
            );
        }
        self.connected
            .lock()
            .expect("connected-integration list poisoned")
            .push(integration);
        Ok(())
    }

    /// Serve the remote list `name`'s sidecar declares, if it declares one.
    fn register_list(
        &self,
        dispatcher: &holon::api::operation_dispatcher::OperationDispatcher,
        name: &str,
        integration: &McpIntegration,
    ) -> anyhow::Result<()> {
        let Some(spec) = self
            .configs
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, config)| config.holon.as_ref()?.list_sync.clone())
        else {
            return Ok(());
        };
        let list = crate::remote_list::configured_list(
            name,
            spec,
            integration,
            self.type_write_authority.clone(),
            &self.type_registry,
            self.clock.clone(),
        )
        .map_err(|why| anyhow::anyhow!("its `holon.list_sync` cannot be served: {why}"))?;
        dispatcher
            .register_provider(Arc::new(holon_connections::ConfiguredRemoteLists::new(
                Arc::new(holon_connections::SystemRoundClock),
                holon_connections::ConfiguredLists::new(vec![list], Vec::new()),
            )))
            .map_err(|e| anyhow::anyhow!("registering the remote list of '{name}': {e}"))
    }

    async fn record_status(&self, name: &str, status: IntegrationStatus, cause: &str) {
        record_status(&self.db, &self.attribution, name, status, cause).await;
    }
}

/// A connected integration's operations, as the dispatcher routes to them.
struct ConnectedOperations(Arc<McpIntegration>);

#[async_trait::async_trait]
impl OperationProvider for ConnectedOperations {
    fn operations(&self) -> Vec<holon_api::OperationDescriptor> {
        self.0.operation_provider.operations()
    }

    async fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: holon_core::storage::types::StorageEntity,
    ) -> holon_core::traits::Result<holon_core::traits::OperationResult> {
        self.0
            .operation_provider
            .execute_operation(entity_name, op_name, params)
            .await
    }
}

/// DI module that registers MCP provider integrations from config files.
///
/// Registers the [`IntegrationSupervisor`] that connects them; the session
/// factory starts it.
pub struct McpIntegrationsModule {
    /// The enablement authority plus the scan of the integrations directory, or
    /// the enriched load error (e.g. malformed YAML for a provider this build
    /// does not ship). The error is surfaced in `configure()` so it propagates
    /// through the module-registration `Result` instead of being swallowed
    /// here.
    loaded: Result<
        (
            Arc<IntegrationConfigStore>,
            LoadedIntegrations,
            Vec<RefusedIntegration>,
        ),
        String,
    >,
    /// The active profile's config directory — the only place a sidecar's
    /// credential files may live. Established here, at the one boot site that
    /// knows which profile is running, and passed to every surface that
    /// resolves a credential.
    root: CredentialRoot,
    /// Where `integration.begin_oauth` sends the user to consent. The default
    /// is the desktop's own URL handler; a test supplies one that opens
    /// nothing.
    browser: Arc<dyn BrowserOpener>,
}

impl McpIntegrationsModule {
    /// Create a module for the integrations in `dir`.
    ///
    /// Which ones run is the state store's call — `dir` supplies the store's
    /// files and any content overrides, never the enablement. A directory that
    /// cannot be read, or that holds two files for one provider, is a hard
    /// error: it is captured here and returned from `configure()` (fail loud,
    /// never boot on a half-read integrations directory).
    pub fn from_dir(dir: &Path, config_dir: &Path) -> Self {
        let root = CredentialRoot::new(config_dir);
        let loaded = IntegrationConfigStore::load(dir)
            .map(Arc::new)
            .and_then(|store| load_integration_configs(dir, &store, &root).map(|l| (store, l)))
            .and_then(|(store, mut loaded)| {
                let refused = refuse_inadmissible(&mut loaded.configs)?;
                Ok((store, loaded, refused))
            })
            .map_err(|e| format!("{e:#}"));
        if let Ok((_, loaded, refused)) = &loaded {
            // Logged here, not at disclosure time: the registry singleton is
            // resolved lazily, so the bus signal may never fire in a container
            // that never touches an integration — the log must not depend on
            // it.
            for s in &loaded.superseded {
                warn!(
                    "[McpIntegrationsModule] Installed sidecar '{}' for provider '{}' was NOT \
                     used: {}. Running the sidecar bundled with this build ('{}') instead. To \
                     silence this, delete the installed file, or re-author it against this \
                     build's schema_version.",
                    s.installed_path.display(),
                    s.provider,
                    s.incompatibility,
                    s.bundled_source
                );
            }
            for s in &loaded.ignored {
                log_ignored_sidecar(s);
            }
            for i in &loaded.inert {
                log_inert_integration(i);
            }
            for r in refused {
                warn!(
                    "[McpIntegrationsModule] Provider '{}' is NOT running: {}. Fix its sidecar \
                     and restart; the rest of the app is unaffected.",
                    r.provider,
                    r.cause()
                );
            }
            info!(
                "[McpIntegrationsModule] {} integration(s) enabled from '{}' ({} installed \
                 sidecar(s) superseded by the bundled copy, {} enabling nothing)",
                loaded.configs.len(),
                dir.display(),
                loaded.superseded.len(),
                loaded.ignored.len()
            );
        }
        Self {
            loaded,
            root,
            browser: Arc::new(holon_mcp_client::oauth_bootstrap::SystemBrowser),
        }
    }

    /// Run consent flows through `browser` instead of the desktop's handler.
    pub fn with_browser(mut self, browser: Arc<dyn BrowserOpener>) -> Self {
        self.browser = browser;
        self
    }
}

impl Module for McpIntegrationsModule {
    // arch-gap: PN-DI-READS
    fn configure(&self, injector: &Injector) -> std::result::Result<(), fluxdi::Error> {
        let (store, loaded, refused) = self.loaded.as_ref().map_err(|msg| {
            fluxdi::Error::module_lifecycle_failed("McpIntegrationsModule", "configure", msg)
        })?;

        // The enablement authority and the settings list it backs are
        // registered BEFORE the nothing-to-run early return below: a vault with
        // every integration switched off produces no config and no ignored
        // sidecar, and that is exactly the container in which the settings
        // surface is the user's only way to switch one on.
        let store_di = store.clone();
        injector.provide::<IntegrationConfigStore>(Provider::root(move |_| store_di.clone()));
        let settings_vm = Arc::new(IntegrationsSettingsVm::new(
            store.clone(),
            self.root.clone(),
        ));
        let settings_vm_di = settings_vm.clone();
        injector.provide::<IntegrationsSettingsVm>(Provider::root(move |_| settings_vm_di.clone()));

        // The `integration` entity's own operation provider, registered beside
        // the store for the same reason: a vault with every integration off
        // still needs the op, because dispatching it is how one gets switched
        // on.
        let ops_store = store.clone();
        let ops_vm = settings_vm.clone();
        let ops_browser = self.browser.clone();
        injector.provide_into_set::<dyn OperationProvider>(Provider::root_async(move |inj| {
            let store = ops_store.clone();
            let vm = ops_vm.clone();
            let browser = ops_browser.clone();
            async move {
                Arc::new(
                    crate::integrations_operations::IntegrationsOperationProvider::new(
                        store,
                        vm,
                        browser,
                        Arc::new(holon_api::spawner::TokioSpawner::new(
                            tokio::runtime::Handle::try_current().expect(
                                "[McpIntegrationsModule] the operation provider is resolved off a \
                             tokio runtime, so `integration.begin_oauth` would have nowhere to \
                             run its consent flow",
                            ),
                        )),
                        holon_core::resolve_if_bound_async::<
                            dyn holon_filesystem::sync_ports::BlockReader,
                        >(&inj, "[McpIntegrationsModule] block reader")
                        .await,
                        inj.resolve_async::<holon::navigation::NavigationProvider>()
                            .await,
                    ),
                ) as Arc<dyn OperationProvider>
            }
        }));

        let configs = &loaded.configs;
        let superseded = Arc::new(loaded.superseded.clone());
        let ignored = Arc::new(loaded.ignored.clone());
        let inert = Arc::new(loaded.inert.clone());
        let refused = Arc::new(refused.clone());
        // Nothing to run AND nothing to say: leave the container untouched, so
        // a build with no integrations directory keeps resolving no MCP
        // services at all. Files that enabled nothing are the opposite
        // case — the registry factory is where the disclosure reaches
        // the bus, so it must be registered even when no integration
        // runs.
        if configs.is_empty() && ignored.is_empty() && inert.is_empty() && refused.is_empty() {
            return Ok(());
        }

        // Cross-connector identity check, before anything connects: the case
        // no single sidecar can see, since an entity name is the identity
        // ACROSS integrations.
        holon_mcp_client::assert_no_cross_sidecar_entity_collisions(configs.iter().map(
            |(name, cfg)| {
                (
                    name.as_str(),
                    cfg.sidecar().entity_prefix.as_deref(),
                    cfg.sidecar().entities.keys().map(String::as_str),
                )
            },
        ))
        .map_err(|e| {
            fluxdi::Error::module_lifecycle_failed(
                "McpIntegrationsModule",
                "configure",
                &format!(
                    "integration configuration is ambiguous ({e:#}) — continuing would route one \
                     entity's writes to whichever connector the scan reached first."
                ),
            )
        })?;

        let configs = Arc::new(configs.clone());
        let pending_flows = Arc::new(PendingOAuthFlows::new());
        let pending_flows_di = pending_flows.clone();
        injector.provide::<PendingOAuthFlows>(Provider::root(move |_| pending_flows_di.clone()));

        // ONE shared pending-write store for all MCP providers (leases/read-
        // write ruling, increment 4c). Installed on every integration below so
        // all once_only chokepoints and the frontend approve panel coordinate
        // through the same at-most-once state machine. Registered as a DI
        // singleton so the GPUI layer resolves the same handle to
        // render/approve.
        let pending_writes = Arc::new(PendingWriteStore::new());
        let pending_writes_di = pending_writes.clone();
        // fluxdi treats an `Arc<T>`-returning root closure as the shared
        // instance of `T`, so `provide::<PendingWriteStore>` + a closure
        // cloning this Arc registers ONE shared store;
        // `resolve::<PendingWriteStore>` returns that same
        // `Arc<PendingWriteStore>` (mirrors PendingOAuthFlows).
        injector.provide::<PendingWriteStore>(Provider::root(move |_| pending_writes_di.clone()));

        let settings_vm = settings_vm.clone();
        let credential_root = self.root.clone();
        injector.provide::<IntegrationSupervisor>(Provider::root_async(move |resolver| {
            let configs = configs.clone();
            let superseded = superseded.clone();
            let ignored = ignored.clone();
            let inert = inert.clone();
            let refused = refused.clone();
            let settings_vm = settings_vm.clone();
            let credential_root = credential_root.clone();
            let pending_flows = pending_flows.clone();
            let pending_writes = pending_writes.clone();
            async move {
                Shared::new(IntegrationSupervisor {
                    configs,
                    superseded,
                    ignored,
                    inert,
                    refused,
                    settings_vm,
                    credential_root,
                    pending_flows,
                    pending_writes,
                    db: resolver
                        .resolve_async::<dyn holon::di::DbHandleProvider>()
                        .await
                        .handle(),
                    attribution: (*resolver.resolve::<IntegrationAttribution>()).clone(),
                    bus: (*resolver.resolve_async::<Arc<ConditionBus>>().await).clone(),
                    shutdown: resolver.resolve::<SessionShutdown>(),
                    cache_factory: resolver
                        .resolve_async::<dyn holon_core::CacheFactory>()
                        .await,
                    token_store: resolver.resolve_async::<dyn SyncTokenStore>().await,
                    type_registry: resolver.resolve::<TypeRegistry>(),
                    type_write_authority: resolver
                        .resolve_async::<dyn holon_core::TypeWriteAuthority>()
                        .await,
                    clock: resolver.resolve::<holon_api::InjectedClock>().0.clone(),
                    sync_gate: (*resolver.resolve::<SyncGate>()).clone(),
                    // The session's ONE secret store: a session on the
                    // in-memory backend must not have this reader talking to
                    // the login keychain instead.
                    keychain: resolver
                        .resolve_async::<dyn holon_secrets::KeychainStore>()
                        .await,
                    holon_config: resolver.resolve::<holon_frontend::config::HolonConfig>(),
                    started: AtomicBool::new(false),
                    connected: Mutex::new(Vec::new()),
                })
            }
        }));

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use holon_conditions::ConditionBus;
    use holon_conditions::ConditionKind;

    use super::*;

    /// Drives the REAL sidecar-spawn failure (a `command` that is not on disk)
    /// through the same disclosure the registry factory uses, and asserts the
    /// degraded bus carries the integration name and the connect error.
    #[tokio::test(flavor = "current_thread")]
    async fn dead_sidecar_command_is_disclosed_on_the_degraded_bus() {
        let Err(err) = holon_mcp_client::connect_mcp_child(
            "/nonexistent/holon-test-sidecar",
            &[],
            &HashMap::new(),
        )
        .await
        else {
            panic!("spawning a nonexistent sidecar binary must fail");
        };

        // Disclose BEFORE subscribing — the registry factory runs in boot DI,
        // the only consumer subscribes at window launch.
        let bus = ConditionBus::new();
        disclose_connect_failure("todoist", &err, &bus);

        let mut current = bus.subscribe().current;
        assert_eq!(current.len(), 1);
        let ev = current.remove(0);
        assert_eq!(ev.subject, "todoist");
        let ConditionKind::IntegrationConnectFailed { integration, error } = ev.reason else {
            panic!("expected IntegrationConnectFailed, got {:?}", ev.reason);
        };
        assert_eq!(integration, "todoist");
        assert!(
            error.contains("/nonexistent/holon-test-sidecar"),
            "error must name the binary it could not run: {error}"
        );
        assert_eq!(
            boot_cause(&err),
            "binary not found at /nonexistent/holon-test-sidecar",
            "a configured path that does not exist is a MISSING binary — distinct from a bare \
             name this process cannot see, which needs the opposite remedy"
        );
    }

    /// A connected integration that came up without part of what the peer
    /// publishes must say so with the reason — the entities its resource
    /// templates would have discovered simply do not exist, and a page backed
    /// by one renders blank exactly like a healthy empty result.
    #[tokio::test(flavor = "current_thread")]
    async fn incomplete_discovery_is_disclosed_on_the_degraded_bus() {
        let bus = ConditionBus::new();
        let current = bus.subscribe().current;
        assert!(current.is_empty());

        disclose_discovery_incomplete(
            "todoist",
            "list_resource_templates offered another page after MAX_LIST_PAGES (256) pages and 0 \
             items",
            &bus,
        );

        let mut current = bus.subscribe().current;
        assert_eq!(current.len(), 1);
        let ev = current.remove(0);
        assert_eq!(ev.subject, "todoist");
        let ConditionKind::IntegrationDiscoveryIncomplete { integration, error } = ev.reason else {
            panic!(
                "expected IntegrationDiscoveryIncomplete, got {:?}",
                ev.reason
            );
        };
        assert_eq!(integration, "todoist");
        assert!(
            error.contains("MAX_LIST_PAGES"),
            "the disclosure must carry the reason, bound included: {error}"
        );
    }

    /// A peer picks its own error text, and it lands in a toast and in the
    /// integration's row. A megabyte of it is not a disclosure — and cutting it
    /// silently would hide that there was more.
    #[tokio::test(flavor = "current_thread")]
    async fn peer_error_text_is_bounded_in_what_is_disclosed() {
        let bus = ConditionBus::new();
        disclose_connect_failure("todoist", &anyhow::anyhow!("{}", "A".repeat(1 << 20)), &bus);

        let mut current = bus.subscribe().current;
        let ev = current.remove(0);
        let ConditionKind::IntegrationConnectFailed { error, .. } = ev.reason else {
            panic!("expected IntegrationConnectFailed, got {:?}", ev.reason)
        };
        assert!(
            error.len() <= 8192,
            "a peer's error text must be bounded; got {} bytes",
            error.len()
        );
        assert!(
            error.contains("bytes cut"),
            "what was cut must be visible, not silent: {}",
            &error[..error.len().min(200)]
        );
    }

    /// A peer that floods its change signals must say so with the reason: the
    /// rows are current, but every notice it sends now costs a full re-sync of
    /// everything that integration syncs.
    #[tokio::test(flavor = "current_thread")]
    async fn collapsed_change_signals_are_disclosed_on_the_degraded_bus() {
        let bus = ConditionBus::new();
        let current = bus.subscribe().current;
        assert!(current.is_empty());

        disclose_signals_collapsed(
            "todoist",
            "MAX_PENDING_SYNC_URIS (256) resource URIs of this connection are already waiting \
             for a re-sync",
            &bus,
        );

        let mut current = bus.subscribe().current;
        assert_eq!(current.len(), 1);
        let ev = current.remove(0);
        assert_eq!(ev.subject, "todoist");
        let ConditionKind::IntegrationChangeSignalsCollapsed {
            integration,
            reason,
        } = ev.reason
        else {
            panic!(
                "expected IntegrationChangeSignalsCollapsed, got {:?}",
                ev.reason
            );
        };
        assert_eq!(integration, "todoist");
        assert!(
            reason.contains("MAX_PENDING_SYNC_URIS"),
            "the disclosure must carry the reason, bound included: {reason}"
        );
    }

    /// The Finder-launch failure: a bare `command` the user has installed, but
    /// not anywhere launchd's minimal `PATH` reaches. The recorded cause must
    /// say so, and say where it looked.
    #[tokio::test(flavor = "current_thread")]
    async fn a_sidecar_command_missing_from_path_is_recorded_as_a_path_failure() {
        let Err(err) = holon_mcp_client::connect_mcp_child(
            "holon-definitely-not-installed-sidecar",
            &[],
            &HashMap::new(),
        )
        .await
        else {
            panic!("spawning an unresolvable sidecar command must fail");
        };

        let cause = boot_cause(&err);
        assert!(
            cause.starts_with("binary 'holon-definitely-not-installed-sidecar' not found on PATH"),
            "the cause must distinguish PATH from a missing file: {cause}"
        );
        assert!(
            cause.contains("searched"),
            "the cause must say where it looked, or a packaging failure is undiagnosable: {cause}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_oauth_is_disclosed_on_the_degraded_bus() {
        let bus = ConditionBus::new();
        disclose_needs_auth("linear", "https://linear.app/oauth/authorize", &bus);

        let mut current = bus.subscribe().current;
        assert_eq!(current.len(), 1);
        let ev = current.remove(0);
        assert_eq!(ev.subject, "linear");
        let ConditionKind::IntegrationNeedsAuth {
            integration,
            auth_url,
        } = ev.reason
        else {
            panic!("expected IntegrationNeedsAuth, got {:?}", ev.reason);
        };
        assert_eq!(integration, "linear");
        assert_eq!(auth_url, "https://linear.app/oauth/authorize");
    }

    /// The user's only remedy for a sign-in this build cannot complete is to
    /// switch the integration off; that must remove the message.
    #[tokio::test(flavor = "current_thread")]
    async fn switching_a_needs_auth_integration_off_clears_its_condition() {
        use futures_signals::signal::Mutable;
        use holon_mcp_client::integration_state::Configuration;
        use holon_mcp_client::integration_state::IntegrationState;

        let bus = Arc::new(ConditionBus::new());
        disclose_needs_auth("linear", "https://linear.app/oauth/authorize", &bus);
        let state = Mutable::new(IntegrationState {
            enabled: true,
            configuration: Configuration::Unconfigured,
        });
        let watcher = tokio::spawn(clear_needs_auth_when_switched_off(
            "linear".to_string(),
            state.signal_cloned(),
            bus.clone(),
        ));

        tokio::task::yield_now().await;
        assert_eq!(bus.subscribe().current.len(), 1, "still enabled: stays");

        state.set(IntegrationState {
            enabled: false,
            configuration: Configuration::Unconfigured,
        });
        tokio::time::timeout(Duration::from_secs(5), watcher)
            .await
            .expect("the watcher ends once the integration is off")
            .expect("the watcher does not panic");
        assert!(bus.subscribe().current.is_empty());
    }

    struct NoopTokenStore;

    #[async_trait::async_trait]
    impl SyncTokenStore for NoopTokenStore {
        async fn load_token(
            &self,
            _: &str,
        ) -> holon_core::Result<Option<holon_api::StreamPosition>> {
            Ok(None)
        }
        async fn save_token(
            &self,
            _: &str,
            _: holon_api::StreamPosition,
        ) -> holon_core::Result<()> {
            Ok(())
        }
        async fn clear_all_tokens(&self) -> holon_core::Result<()> {
            Ok(())
        }
    }

    /// A sidecar that answers the connect and then, once `trigger` exists,
    /// writes one line it never terminates — a message past the connection's
    /// shared allowance. The trigger keeps the flood out of the connect, so
    /// what is under test is a CONNECTED integration losing its transport.
    fn flooding_sidecar(trigger: &Path) -> (String, Vec<String>) {
        let script = r#"
import sys, json, os, time, threading

trigger = sys.argv[1]

def flood():
    while not os.path.exists(trigger):
        time.sleep(0.02)
    sys.stdout.write("x" * (68 * 1024 * 1024))
    sys.stdout.flush()

threading.Thread(target=flood, daemon=True).start()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("id") is None:
        continue
    result = {
        "initialize": {"protocolVersion": "2025-03-26",
                       "capabilities": {"tools": {}, "resources": {}},
                       "serverInfo": {"name": "flooder", "version": "0"}},
        "tools/list": {"tools": []},
        "resources/templates/list": {"resourceTemplates": []},
    }.get(msg.get("method"), {})
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}) + "\n")
    sys.stdout.flush()
"#;
        (
            "/usr/bin/python3".to_string(),
            vec![
                "-c".to_string(),
                script.to_string(),
                trigger.display().to_string(),
            ],
        )
    }

    /// The mirror with `provider` enabled and already carrying `status`, which
    /// is what the watcher under test has to overwrite.
    async fn mirror_with(provider: &str, status: IntegrationStatus) -> holon::storage::DbHandle {
        let (backend, db) = holon_turso::turso::TursoBackend::new_in_memory()
            .await
            .expect("an in-memory database");
        std::mem::forget(backend);
        holon_turso::schema_module::SchemaModule::ensure_schema(
            &holon_turso::schema_modules::CoreSchemaModule,
            &db,
        )
        .await
        .expect("the core schema");
        holon_turso::schema_module::SchemaModule::ensure_schema(
            &holon_turso::schema_modules::IntegrationStateSchemaModule,
            &db,
        )
        .await
        .expect("the integration mirror");
        db.execute_values(
            "INSERT INTO integration_state (id, provider_name, enabled, status, config_status, \
             configurable, configure_progress, updated_at) VALUES (?, ?, 1, ?, '', 0, '', ?)",
            vec![
                holon_api::Value::String(crate::integration_projection::integration_row_id(
                    provider,
                )),
                holon_api::Value::String(provider.to_string()),
                holon_api::Value::String(status.label().to_string()),
                holon_api::Value::String(holon::storage::now_utc()),
            ],
        )
        .await
        .expect("the enabled row the registry records a status on");
        db
    }

    async fn recorded_status(db: &holon::storage::DbHandle, provider: &str) -> String {
        let rows = db
            .query(
                &format!(
                    "SELECT status FROM integration_state WHERE id = '{}'",
                    crate::integration_projection::integration_row_id(provider)
                ),
                HashMap::new(),
            )
            .await
            .expect("read the mirror");
        rows.first()
            .and_then(|r| r.get("status"))
            .and_then(|v| v.as_string())
            .expect("the enabled row carries a status")
            .to_string()
    }

    /// A bound that ENDS a sidecar's stdio leg takes every operation of the
    /// integration with it, and nothing reconnects in process. The row must
    /// read `Unavailable` and the disclosure must name the bound — otherwise
    /// the integration's pages render blank while the sidebar still claims it
    /// is connected.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bound_that_ends_a_sidecars_leg_marks_the_integration_unavailable() {
        const PROVIDER: &str = "flooder";
        let db = mirror_with(PROVIDER, IntegrationStatus::Connected).await;
        let home = tempfile::tempdir().expect("a temp dir");
        let trigger = home.path().join("flood-now");
        let (command, args) = flooding_sidecar(&trigger);

        let built = build_mcp_integration(
            holon_mcp_client::McpIntegrationConfig {
                provider_name: PROVIDER.to_string(),
                transport: holon_mcp_client::McpTransport::ChildProcess {
                    command,
                    args,
                    env: HashMap::new(),
                },
                sidecar_yaml: format!(
                    "schema_version: {}\ndisplay_name: \"Flooder\"\nentities: {{}}\ntools: {{}}\n",
                    holon_mcp_client::SIDECAR_SCHEMA_VERSION
                ),
                auth_mode: holon_mcp_client::AuthMode::None,
            },
            db.clone(),
            Arc::new(holon::di::DbHandleCacheFactory::new(db.clone())),
            Arc::new(NoopTokenStore) as Arc<dyn SyncTokenStore>,
            &PendingOAuthFlows::new(),
            SyncGate::opened(),
        )
        .await
        .expect("a sidecar that answers the connect connects");
        let holon_mcp_client::McpConnectionResult::Connected(integration) = built else {
            panic!("a sidecar that answers initialize and both enumerations must connect");
        };

        let bus = Arc::new(ConditionBus::new());
        let attribution = IntegrationAttribution::new();
        let shutdown = holon_api::lifecycle::SessionShutdown::new();
        spawn_disclose_transport_end(
            db.clone(),
            attribution.clone(),
            bus.clone(),
            PROVIDER.to_string(),
            integration
                .transport_ended
                .clone()
                .expect("a sidecar connection follows the bounds that can end its leg"),
            &shutdown,
        );

        std::fs::write(&trigger, b"flood").expect("the trigger is writable");

        for _ in 0..200 {
            if let Some(ended) = bus.current().into_iter().find(|c| c.subject == PROVIDER) {
                assert_eq!(
                    ended.reason.condition_kind(),
                    ConditionKind::INTEGRATION_CONNECTION_ENDED,
                    "a leg ended by a bound is not a connect failure and not a sync failure: {:?}",
                    ended.reason
                );
                let detail = ended.reason.detail(PROVIDER);
                assert!(
                    detail
                        .body
                        .iter()
                        .any(|line| line.contains("MAX_RESPONSE_BODY_BYTES")),
                    "the disclosure must name the bound that ended the leg: {detail:?}"
                );
                assert_eq!(
                    recorded_status(&db, PROVIDER).await,
                    IntegrationStatus::Unavailable.label(),
                    "an integration whose transport is gone serves nothing, so its row may not \
                     keep claiming it is connected"
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "the sidecar's stdio leg was ended by the response-body allowance and nothing said \
             so: no condition for '{PROVIDER}', status still {}",
            recorded_status(&db, PROVIDER).await
        );
    }

    /// Poll the mirror until `provider` reads `want`, returning the last status
    /// seen. The pump writes on its own task, so a single read would race it.
    async fn status_reaches(
        db: &holon::storage::DbHandle,
        provider: &str,
        want: IntegrationStatus,
    ) -> Result<(), String> {
        for _ in 0..100 {
            if recorded_status(db, provider).await == want.label() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(recorded_status(db, provider).await)
    }

    /// `go_live` writes `Syncing` and only then subscribes to the health. A
    /// batch that lands in between must still reach the row, or it reads
    /// `Syncing` for the whole session.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_that_lands_before_the_status_pump_subscribes_still_reaches_the_row() {
        const PROVIDER: &str = "early-batch";
        let db = mirror_with(PROVIDER, IntegrationStatus::Syncing).await;
        let health = holon_mcp_client::SyncHealthSignal::default();
        health.record("items", true);
        let shutdown = SessionShutdown::new();

        spawn_status_from_sync_health(
            db.clone(),
            IntegrationAttribution::new(),
            PROVIDER.to_string(),
            health.subscribe(),
            &shutdown,
        );

        if let Err(seen) = status_reaches(&db, PROVIDER, IntegrationStatus::Connected).await {
            panic!(
                "the first sync batch succeeded before the status pump subscribed, so the row must \
                 read `Connected` — it still reads {seen:?}: the outcome was lost"
            );
        }
    }

    /// The pump follows the health both ways: a connection whose batches fail
    /// reads `Sync failing`, and its next successful batch reads `Connected`.
    /// When a failure after a success counts as failing is `SyncHealthSignal`'s
    /// rule, pinned in holon-mcp-client.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_status_pump_follows_sync_failing_and_its_recovery() {
        const PROVIDER: &str = "went-bad";
        let db = mirror_with(PROVIDER, IntegrationStatus::Syncing).await;
        let health = holon_mcp_client::SyncHealthSignal::default();
        let shutdown = SessionShutdown::new();
        spawn_status_from_sync_health(
            db.clone(),
            IntegrationAttribution::new(),
            PROVIDER.to_string(),
            health.subscribe(),
            &shutdown,
        );

        health.record("items", false);
        if let Err(seen) = status_reaches(&db, PROVIDER, IntegrationStatus::SyncFailing).await {
            panic!(
                "a failed batch with no success before it must read `Sync failing` — got {seen:?}"
            );
        }
        health.record("items", true);
        if let Err(seen) = status_reaches(&db, PROVIDER, IntegrationStatus::Connected).await {
            panic!("a successful batch must recover the row to `Connected` — got {seen:?}");
        }
    }

    /// The row of a connection whose threads are refused says so, although its
    /// labels are read each time, and it recovers with the threads.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_list_keeps_the_row_at_sync_failing_while_another_is_read() {
        const PROVIDER: &str = "half-refused";
        let db = mirror_with(PROVIDER, IntegrationStatus::Syncing).await;
        let health = holon_mcp_client::SyncHealthSignal::default();
        let shutdown = SessionShutdown::new();
        spawn_status_from_sync_health(
            db.clone(),
            IntegrationAttribution::new(),
            PROVIDER.to_string(),
            health.subscribe(),
            &shutdown,
        );

        health.record_full_sync(&[("label", true), ("thread", false)]);
        health.record("label", true);
        assert_eq!(
            status_for_sync_health(health.get()),
            Some(IntegrationStatus::SyncFailing),
            "a good read of the labels says nothing about the threads"
        );
        if let Err(seen) = status_reaches(&db, PROVIDER, IntegrationStatus::SyncFailing).await {
            panic!("the threads were never read, so the row must say so — got {seen:?}");
        }

        health.record("thread", true);
        if let Err(seen) = status_reaches(&db, PROVIDER, IntegrationStatus::Connected).await {
            panic!("every list is read again, so the row must read `Connected` — got {seen:?}");
        }
    }

    /// A sidecar that answers the connect and lists one tool, `rename-item`.
    fn one_tool_sidecar() -> (String, Vec<String>) {
        let script = r#"
import sys, json
tool = {"name": "rename-item", "description": "",
        "inputSchema": {"type": "object",
                        "properties": {"id": {"type": "string"}, "title": {"type": "string"}}}}
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("id") is None:
        continue
    result = {
        "initialize": {"protocolVersion": "2025-03-26",
                       "capabilities": {"tools": {}, "resources": {}},
                       "serverInfo": {"name": "one-tool", "version": "0"}},
        "tools/list": {"tools": [tool]},
        "resources/templates/list": {"resourceTemplates": []},
    }.get(msg.get("method"), {})
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}) + "\n")
    sys.stdout.flush()
"#;
        (
            "/usr/bin/python3".to_string(),
            vec!["-c".to_string(), script.to_string()],
        )
    }

    /// A connected integration that fails to go live leaves no operation in
    /// the dispatcher. Its row reads `Unavailable`, and the dispatcher is
    /// append-only, so an operation routed before the failure stays routed.
    ///
    /// The failure is the last fallible step of going live: a sync loop that
    /// is gone (a panicked batch, in a build that unwinds) refuses the initial
    /// sync.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_integration_that_cannot_go_live_routes_no_operation() {
        const PROVIDER: &str = "half-live";
        const ENTITY: &str = "halflive_items";
        let home = tempfile::tempdir().expect("a temp dir");
        let (engine, type_registry) = bare_engine(home.path()).await;
        let db = engine.db_handle().clone();
        let (command, args) = one_tool_sidecar();
        let built = build_mcp_integration(
            holon_mcp_client::McpIntegrationConfig {
                provider_name: PROVIDER.to_string(),
                transport: holon_mcp_client::McpTransport::ChildProcess {
                    command,
                    args,
                    env: HashMap::new(),
                },
                sidecar_yaml: format!(
                    "schema_version: {}\ndisplay_name: \"Half Live\"\nentities:\n  {ENTITY}:\n    \
                     id_column: id\n    schema:\n      - {{ name: id, sql_type: TEXT, primary_key: \
                     true }}\n      - {{ name: title, sql_type: TEXT }}\ntools:\n  rename-item:\n    \
                     entity: {ENTITY}\n    effect: idempotent\n    affected_fields: [title]\n",
                    holon_mcp_client::SIDECAR_SCHEMA_VERSION
                ),
                auth_mode: holon_mcp_client::AuthMode::None,
            },
            db.clone(),
            Arc::new(holon::di::DbHandleCacheFactory::new(db.clone())),
            Arc::new(NoopTokenStore) as Arc<dyn SyncTokenStore>,
            &PendingOAuthFlows::new(),
            SyncGate::opened(),
        )
        .await
        .expect("a sidecar that answers the connect connects");
        let holon_mcp_client::McpConnectionResult::Connected(integration) = built else {
            panic!("a sidecar that answers initialize and both enumerations must connect");
        };
        assert!(
            integration
                .operation_provider
                .operations()
                .iter()
                .any(|op| op.entity_name == EntityName::new(ENTITY)),
            "the connector must serve '{ENTITY}', or a dispatcher without it proves nothing"
        );
        integration.sync_event_task.abort();
        while !integration.sync_event_task.is_finished() {
            tokio::task::yield_now().await;
        }

        let supervisor = bare_supervisor(
            home.path(),
            &engine,
            type_registry,
            Vec::new(),
            Arc::new(holon_secrets::InMemoryKeychainStore::new()),
        );

        let err = supervisor
            .go_live(&engine, PROVIDER, None, Arc::new(integration))
            .await
            .expect_err("an integration whose sync loop is gone cannot take its initial sync");
        assert!(
            !engine.get_dispatcher().has_provider(ENTITY),
            "going live failed ({err:#}), yet the dispatcher routes '{ENTITY}' for an \
             integration whose row reads Unavailable"
        );
    }

    /// An engine with no frontend module, and its type registry.
    async fn bare_engine(home: &Path) -> (Arc<BackendEngine>, Arc<TypeRegistry>) {
        holon::di::create_backend_engine_with_extras(
            home.join("supervisor.db"),
            holon::di::DatabaseRole::DurableStore,
            Arc::new(ConditionBus::new()),
            Default::default(),
            std::sync::Arc::new(holon_api::SystemClock),
            |_| Ok(()),
            |injector| async move { injector.resolve::<TypeRegistry>() },
        )
        .await
        .expect("the engine builds")
    }

    /// A supervisor over `engine` for `configs`, with the integrations
    /// directory `home`.
    fn bare_supervisor(
        home: &Path,
        engine: &BackendEngine,
        type_registry: Arc<TypeRegistry>,
        configs: Vec<(String, IntegrationFileConfig)>,
        keychain: Arc<dyn holon_secrets::KeychainStore>,
    ) -> IntegrationSupervisor {
        let db = engine.db_handle().clone();
        let store = Arc::new(IntegrationConfigStore::load(home).expect("the store loads"));
        IntegrationSupervisor {
            configs: Arc::new(configs),
            superseded: Arc::new(Vec::new()),
            ignored: Arc::new(Vec::new()),
            inert: Arc::new(Vec::new()),
            refused: Arc::new(Vec::new()),
            settings_vm: Arc::new(IntegrationsSettingsVm::new(
                store,
                CredentialRoot::new(home),
            )),
            credential_root: CredentialRoot::new(home),
            pending_flows: Arc::new(PendingOAuthFlows::new()),
            pending_writes: Arc::new(PendingWriteStore::new()),
            db: db.clone(),
            type_write_authority: Arc::new(holon::core::type_declaration::SqlTypeWriteAuthority(
                db.clone(),
                std::sync::Arc::new(holon_api::SystemClock),
            )),
            clock: std::sync::Arc::new(holon_api::SystemClock),
            attribution: IntegrationAttribution::new(),
            bus: Arc::new(ConditionBus::new()),
            shutdown: Arc::new(SessionShutdown::new()),
            cache_factory: Arc::new(holon::di::DbHandleCacheFactory::new(db)),
            token_store: Arc::new(NoopTokenStore),
            type_registry,
            sync_gate: SyncGate::opened(),
            keychain,
            holon_config: Arc::new(holon_frontend::config::HolonConfig::default()),
            started: AtomicBool::new(false),
            connected: Mutex::new(Vec::new()),
        }
    }

    /// A keychain whose backend panics on every read.
    struct PanickingKeychain;

    impl holon_secrets::KeychainStore for PanickingKeychain {
        fn store(&self, _: &str, _: &[u8]) -> anyhow::Result<()> {
            unreachable!("connecting stores no secret")
        }
        fn load(&self, account: &str) -> anyhow::Result<Option<Vec<u8>>> {
            panic!("the keychain backend panicked reading '{account}'")
        }
        fn delete(&self, _: &str) -> anyhow::Result<()> {
            unreachable!("connecting deletes no secret")
        }
    }

    /// A connect task that panics serves nothing for the rest of the session,
    /// so the integration's row must read `Unavailable`, not `Connecting`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_panicked_connect_marks_the_integration_unavailable() {
        const PROVIDER: &str = "panicky";
        let home = tempfile::tempdir().expect("a temp dir");
        std::fs::write(
            home.path().join(format!("{PROVIDER}.yaml")),
            format!(
                "schema_version: {}\ndisplay_name: \"Panicky\"\ntransport:\n  child_process:\n    \
                 command: /usr/bin/python3\n    args: [\"${{PANICKY_PROBE_ARG}}\"]\n\
                 entities: {{}}\ntools: {{}}\n",
                holon_mcp_client::SIDECAR_SCHEMA_VERSION
            ),
        )
        .expect("install the connection");
        let store = IntegrationConfigStore::load(home.path()).expect("the store loads");
        store
            .set(
                PROVIDER,
                holon_mcp_client::integration_state::IntegrationState {
                    enabled: true,
                    configuration: holon_mcp_client::integration_state::Configuration::Unconfigured,
                },
            )
            .expect("enable the connection");
        let loaded =
            load_integration_configs(home.path(), &store, &CredentialRoot::new(home.path()))
                .expect("the integrations directory loads");
        assert!(
            loaded.configs.iter().any(|(name, _)| name == PROVIDER),
            "'{PROVIDER}' must be enabled with a config, or its connect never runs: {:?}",
            loaded.ignored
        );

        let (engine, type_registry) = bare_engine(home.path()).await;
        let db = engine.db_handle().clone();
        holon_turso::schema_module::SchemaModule::ensure_schema(
            &holon_turso::schema_modules::IntegrationStateSchemaModule,
            &db,
        )
        .await
        .expect("the integration mirror");
        let supervisor = Arc::new(bare_supervisor(
            home.path(),
            &engine,
            type_registry,
            loaded.configs,
            Arc::new(PanickingKeychain),
        ));
        supervisor.start(engine.clone()).await;

        if let Err(seen) = status_reaches(&db, PROVIDER, IntegrationStatus::Unavailable).await {
            panic!("a connect task that panicked serves nothing, yet the row reads {seen:?}");
        }
    }
}
