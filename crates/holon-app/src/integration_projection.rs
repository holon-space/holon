//! Queryable mirror of the integration enablement store — D5.b §4.1a.
//!
//! [`IntegrationConfigStore`] owns integration state and keeps it in filesystem
//! `.state.toml` files with atomic writes (ADR 0030 D3). Nothing can query a
//! set of signals, though, and the left-sidebar Integrations section is a
//! `live_query` — so the store is mirrored into the `integration_state` table
//! and the section reads that.
//!
//! [`IntegrationStateProjector`] is the table's SOLE writer. It re-derives
//! every row from the store on each run rather than accumulating deltas — the
//! stateful-regrouping law of the derived-data contract — so a mirror that
//! drifted for any reason (a missed signal, a file hand-edited between boots)
//! re-converges on the next projection instead of staying wrong.
//!
//! Only the DISPLAY half of the configuration axis is projected
//! ([`ConfigStatus`], via [`IntegrationsSettingsVm`]). `Configuration` itself
//! carries credential LOCATIONS and must never reach a user-queryable,
//! MCP-readable table (§8 R1). `TABLE_COLUMNS` pins the column set so a later
//! field addition is a failing test rather than a silent leak.

use std::sync::Arc;

use futures::Stream;
use futures::StreamExt;
use futures::stream::BoxStream;
use futures_signals::signal::SignalExt;
use holon::storage::DbHandle;
use holon::storage::now_utc;
use holon_api::Value;

use crate::integrations_settings::ConfigStatus;
use crate::integrations_settings::IntegrationsSettingsVm;

/// Every column of `integration_state`, in DDL order.
///
/// Asserted by the projection tests: adding a column here is a deliberate act
/// with a test to update, which is what keeps a credential field from arriving
/// unnoticed in a table any user query can read.
pub const TABLE_COLUMNS: &[&str] = &[
    "id",
    "provider_name",
    "enabled",
    "status",
    "config_status",
    "configurable",
    "configure_progress",
    "display_name",
    "icon",
    "default_view",
    "origin",
    "hosts",
    "updated_at",
    "_change_origin",
];

/// The mirror's status column and the render path's table attribution must
/// agree on the words, so both read the one enum in `holon-core`.
pub use holon_core::integration_attribution::IntegrationStatus;

/// The row id for `provider` — the `integration:` entity scheme.
pub fn integration_row_id(provider: &str) -> String {
    format!("integration:{provider}")
}

/// The stored form of the configuration axis: the display enum, lowercased.
fn config_status_value(status: ConfigStatus) -> &'static str {
    match status {
        ConfigStatus::Unconfigured => "unconfigured",
        ConfigStatus::Configured => "configured",
    }
}

/// Mirrors the enablement store into `integration_state`.
///
/// The projector reads the view model rather than the store directly: `rows()`
/// is already the projection that drops credential locations, so the leak in
/// §8 R1 is prevented by construction instead of by remembering to map here.
///
/// Consent-flow progress lives in the view model's own cells rather than the
/// store's files, so this must be the SAME view model the settings surface
/// drives.
pub struct IntegrationStateProjector {
    db: DbHandle,
    vm: Arc<IntegrationsSettingsVm>,
    feed: holon_api::latency_e2e::Feed,
}

impl IntegrationStateProjector {
    pub fn new(db: DbHandle, vm: Arc<IntegrationsSettingsVm>) -> Self {
        Self {
            db,
            vm,
            feed: holon_api::latency_e2e::Feed::fresh(),
        }
    }

    /// What `provider`'s consent flow has to say, or `""` while it has
    /// nothing.
    fn configure_progress(&self, provider: &str) -> String {
        self.vm
            .configure_progress(provider)
            .get_cloned()
            .message()
            .unwrap_or_default()
    }

    /// Re-derive every row from the store.
    ///
    /// Writes one row per BUNDLED provider — enabled or not — so the table
    /// carries the presence axis in full and a disabled provider is
    /// `enabled = 0` rather than an absence that cannot be told from "never
    /// projected". Rows for providers this build no longer bundles are dropped,
    /// which is the mirror-repair leg.
    pub async fn project(&self) -> anyhow::Result<()> {
        let read_at = std::time::Instant::now();
        let rows = self.vm.rows();
        let updated_at = now_utc();

        for row in &rows {
            self.db
                .execute_values(
                    // `status` is set on insert only. Re-projection runs on
                    // every enablement change, and clobbering a resolved
                    // `Connected` back to `Pending` because an unrelated
                    // integration was toggled would make the column lie. The
                    // registry owns that column after the row exists.
                    "INSERT INTO integration_state \
                     (id, provider_name, enabled, status, config_status, configurable, \
                     configure_progress, display_name, icon, default_view, origin, hosts, \
                     updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                     ON CONFLICT(id) DO UPDATE SET \
                     enabled = excluded.enabled, \
                     config_status = excluded.config_status, \
                     configurable = excluded.configurable, \
                     configure_progress = excluded.configure_progress, \
                     display_name = excluded.display_name, \
                     icon = excluded.icon, \
                     default_view = excluded.default_view, \
                     origin = excluded.origin, \
                     hosts = excluded.hosts, \
                     updated_at = excluded.updated_at",
                    vec![
                        Value::String(integration_row_id(&row.provider)),
                        Value::String(row.provider.to_string()),
                        Value::Integer(i64::from(row.enabled)),
                        Value::String(IntegrationStatus::Pending.label().to_string()),
                        Value::String(config_status_value(row.status).to_string()),
                        Value::Integer(i64::from(row.configurable)),
                        Value::String(self.configure_progress(&row.provider)),
                        Value::String(row.display_name.clone()),
                        Value::String(row.icon.as_str().to_string()),
                        row.default_view.clone().map_or(Value::Null, Value::String),
                        // Empty, not NULL, for a bundled connection — the
                        // surface reads "no origin" as "shipped with this
                        // build", and one spelling of nothing is enough.
                        Value::String(row.origin.clone().unwrap_or_default()),
                        Value::String(row.hosts.join(", ")),
                        Value::String(updated_at.clone()),
                    ],
                )
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "projecting integration '{}' into integration_state: {e}",
                        row.provider
                    )
                })?;
        }

        // Built by position rather than interpolation so a provider name can
        // never reach the statement as sql.
        let projected_ids: Vec<String> = rows
            .iter()
            .map(|r| integration_row_id(&r.provider))
            .collect();
        let placeholders = vec!["?"; projected_ids.len()].join(", ");
        self.db
            .execute_values(
                &format!("DELETE FROM integration_state WHERE id NOT IN ({placeholders})"),
                projected_ids.iter().cloned().map(Value::String).collect(),
            )
            .await
            .map_err(|e| {
                anyhow::anyhow!("pruning unbundled providers from integration_state: {e}")
            })?;

        // This mirror IS the projection-visible surface for integrations: the
        // Settings `live_query` and the sidebar read it, and nothing else makes
        // an enablement change visible. Report the projected rows to the e2e
        // latency correlator so a `set_field` interaction closes here, the same
        // way a block mirror closes its interactions from
        // `LiveData::subscribe`. Absent this, a settings `set_field` never sees
        // a block-row delivery for its `integration:` target and expires as
        // `e2e_expired`.
        holon_api::latency_e2e::rows_delivered(
            "integration_state",
            self.feed,
            read_at,
            projected_ids.iter().map(|id| {
                (
                    id.as_str(),
                    holon_api::latency_e2e::Observable::BlockRow(None),
                )
            }),
            // Integration rows are no cell edit's target.
            &[],
        );

        // The boot log carried NOT ONE line from this projector while the
        // Integrations section was visibly wrong, so the only way to tell
        // whether it had run was to infer it from the rows. One line, naming
        // what landed, is what makes the next occurrence readable.
        tracing::info!(
            providers = rows.len(),
            enabled = rows.iter().filter(|r| r.enabled).count(),
            "[IntegrationStateProjector] projected the enablement store into integration_state"
        );
        Ok(())
    }

    /// Project now, then keep the mirror in step with the store.
    ///
    /// Returns once the first projection has finished; after that the mirror is
    /// written only when the store or a consent flow changes, and by
    /// `set_integration_status`.
    ///
    /// One task follows every cell and re-projects the WHOLE store on any
    /// change, rather than patching the row that moved: routing every change
    /// through the same full re-derivation is what makes the mirror
    /// self-repairing. It runs one projection at a time, so a run that read old
    /// rows cannot write after a run that read newer ones.
    ///
    /// A projection failure after boot is logged, not fatal — the section goes
    /// stale rather than the app going down, and the next change repairs it.
    /// The INITIAL projection propagates its error, because a mirror that was
    /// never built at all would leave the section silently empty, which is the
    /// escape this table replaces.
    pub async fn start(
        self: Arc<Self>,
        shutdown: &holon_api::lifecycle::SessionShutdown,
    ) -> anyhow::Result<()> {
        let mut changes = self.changes();
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let follow = async move {
            // The cells' current values are taken before the store is read, so
            // a change during the first projection causes another one.
            changes.next().await;
            let first = self.project().await;
            let built = first.is_ok();
            if first_tx.send(first).is_err() || !built {
                return;
            }
            while changes.next().await.is_some() {
                if let Err(e) = self.project().await {
                    tracing::warn!(
                        "[IntegrationStateProjector] re-projection after a state change failed; \
                         the Integrations section is stale until the next change: {e:#}"
                    );
                }
            }
        };
        // Session-scoped: a re-projection writes into the store, so it must not
        // outlive it.
        let cancelled = shutdown.cancelled();
        let spawned = shutdown.try_spawn("integration-reprojector", async move {
            tokio::select! {
                biased;
                () = cancelled => {}
                () = follow => {}
            }
        });
        if spawned.is_ok() {
            if let Ok(first) = first_rx.await {
                return first;
            }
        }
        // Without a result the task was refused or cut short: by a quit, which
        // must not fail boot, or by a panic, which must.
        anyhow::ensure!(
            shutdown.token().is_cancelled(),
            "the first projection into integration_state ended without a result"
        );
        tracing::info!(
            "[IntegrationStateProjector] session shut down before the first projection finished"
        );
        Ok(())
    }

    /// Yields when a store cell or a consent-flow cell changed, and once at
    /// first. Changes that are ready together arrive as one item.
    fn changes(&self) -> impl Stream<Item = Vec<()>> + Send + Unpin {
        let cells: Vec<BoxStream<'static, ()>> = self
            .vm
            .signals()
            .into_iter()
            .flat_map(|(provider, state)| {
                let progress = self.vm.configure_progress(&provider);
                [
                    state.signal_cloned().map(|_| ()).to_stream().boxed(),
                    progress.signal_cloned().map(|_| ()).to_stream().boxed(),
                ]
            })
            .collect();
        // Every cell yields its current value at once: one full chunk.
        let all = cells.len();
        futures::stream::select_all(cells).ready_chunks(all)
    }
}

/// The statement that records an integration's status. Its own text, so a
/// per-interaction write budget can tell this background write from the
/// interaction's own.
pub const SET_INTEGRATION_STATUS_SQL: &str =
    "UPDATE integration_state SET status = ? WHERE id = ? AND enabled = 1";

/// Record the boot outcome of an integration the projector has already placed
/// in the mirror.
///
/// Fails when `provider` has no enabled row: the registry only ever connects
/// what the store enabled, so a status for anybody else means the two have
/// diverged — a wiring bug that must be loud rather than an unattached row.
pub async fn set_integration_status(
    db: &DbHandle,
    provider: &str,
    status: IntegrationStatus,
) -> anyhow::Result<()> {
    let updated = db
        .execute_values(
            SET_INTEGRATION_STATUS_SQL,
            vec![
                Value::String(status.label().to_string()),
                Value::String(integration_row_id(provider)),
            ],
        )
        .await
        .map_err(|e| anyhow::anyhow!("recording status for integration '{provider}': {e}"))?;

    if updated == 0 {
        anyhow::bail!(
            "integration '{provider}' has no enabled row in the integration_state mirror, so its \
             boot status ({}) cannot be recorded — the connect registry and the enablement store \
             have diverged",
            status.label()
        );
    }
    Ok(())
}
