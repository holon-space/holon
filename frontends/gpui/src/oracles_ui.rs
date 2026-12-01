//! Live-oracle UI wiring: banner + status bridge + engine snapshot access.
//!
//! Debug builds run a subset of the keystone PBT invariants as background
//! oracles (see `holon-oracles`). This module contains the GPUI-specific
//! pieces:
//!
//! - [`EngineOracleAccess`] — `OracleStateAccess` over `BackendEngine` (the
//!   same concurrency-safe SQL read path the embedded MCP server uses).
//! - [`spawn_oracle_runner`] — starts the background cheap-tier loop on the
//!   tokio runtime (called from `main.rs`, off the GPUI thread).
//! - [`spawn_oracle_bridge`] — global-status → GPUI-entity pump.
//! - [`render_banner`] — the impossible-to-miss top banner (fail loud, never
//!   fake): red for violations, amber when every finding is a warning.

use std::sync::Arc;

use gpui::AnyElement;
use gpui::AnyWindowHandle;
use gpui::AsyncApp;
use gpui::Entity;
use gpui::EventEmitter;
use gpui::IntoElement;
use gpui::MouseButton;
use gpui::SharedString;
use gpui::div;
use gpui::prelude::*;
use gpui::px;
use holon::api::backend_engine::BackendEngine;
use holon::storage::BLOCK_READ_TABLE;
use holon::storage::BLOCK_WRITE_TABLE;
use holon_api::EntityUri;
use holon_oracles::OracleMode;
use holon_oracles::checks::ParentRow;
use holon_oracles::checks::SourceLanguageRow;
use holon_oracles::runner::OracleRunnerConfig;
use holon_oracles::runner::OracleStateAccess;
use holon_oracles::runner::run_oracle_loop;
use holon_oracles::status::Finding;
use holon_oracles::status::OracleStatus;
use holon_oracles::status::Severity;

// ─── Engine snapshot access ─────────────────────────────────────────────────

pub struct EngineOracleAccess {
    engine: Arc<BackendEngine>,
}

fn parse_uri(row: &holon_api::StorageEntity, column: &str) -> anyhow::Result<EntityUri> {
    // A NULL/missing `parent_id` is a top-level block — semantically
    // `no_parent()` (same coalescing as the keystone's `parse_block_row`).
    match row.get(column).and_then(|v| v.as_string()) {
        Some(s) => EntityUri::parse(s)
            .map_err(|e| anyhow::anyhow!("oracle row column '{column}' is not a URI: {e}")),
        None if column == "parent_id" => Ok(EntityUri::no_parent()),
        None => anyhow::bail!("oracle row missing column '{column}': {row:?}"),
    }
}

impl EngineOracleAccess {
    pub fn new(engine: Arc<BackendEngine>) -> Self {
        Self { engine }
    }

    async fn parent_rows_from(&self, table: &str) -> anyhow::Result<Vec<ParentRow>> {
        let sql = format!("SELECT id, parent_id FROM {table}");
        let rows = self
            .engine
            .execute_query(sql, std::collections::HashMap::new(), None)
            .await?;
        rows.iter()
            .map(|r| {
                Ok(ParentRow {
                    id: parse_uri(r, "id")?,
                    parent_id: parse_uri(r, "parent_id")?,
                })
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl OracleStateAccess for EngineOracleAccess {
    async fn matview_parent_rows(&self) -> anyhow::Result<Vec<ParentRow>> {
        self.parent_rows_from(BLOCK_READ_TABLE).await
    }

    async fn raw_parent_rows(&self) -> anyhow::Result<Vec<ParentRow>> {
        self.parent_rows_from(BLOCK_WRITE_TABLE).await
    }

    async fn source_language_rows(&self) -> anyhow::Result<Vec<SourceLanguageRow>> {
        let sql = format!("SELECT id, content_type, source_language FROM {BLOCK_WRITE_TABLE}");
        let rows = self
            .engine
            .execute_query(sql, std::collections::HashMap::new(), None)
            .await?;
        rows.iter()
            .map(|r| {
                let content_type = r
                    .get("content_type")
                    .and_then(|v| v.as_string())
                    .unwrap_or("text")
                    .to_string();
                Ok(SourceLanguageRow {
                    id: parse_uri(r, "id")?,
                    is_source: content_type == "source",
                    source_language: r
                        .get("source_language")
                        .and_then(|v| v.as_string())
                        .map(|s| s.to_string()),
                })
            })
            .collect()
    }
}

/// Start the background cheap-tier oracle loop. Call from `main.rs` after
/// bootstrap, under `cfg(debug_assertions)`.
pub fn spawn_oracle_runner(
    engine: Arc<BackendEngine>,
    rt_handle: &tokio::runtime::Handle,
    mode: OracleMode,
) {
    let access: Arc<dyn OracleStateAccess> = Arc::new(EngineOracleAccess::new(engine));
    rt_handle.spawn(run_oracle_loop(access, mode, OracleRunnerConfig::default()));
}

// ─── GPUI status entity + bridge ────────────────────────────────────────────

/// Per-window mirror of the global [`OracleStatus`] snapshot.
#[derive(Default)]
pub struct OracleUiState {
    pub violations: Vec<Finding>,
}

pub struct NotifyOracleUi;
impl EventEmitter<NotifyOracleUi> for OracleUiState {}

/// Spawn the global-status → GPUI-entity pump: a task on GPUI's executor
/// awaits the status watch channel, handed off to `watermark`, and mutates the
/// entity with each snapshot.
pub fn spawn_oracle_bridge(
    watermark: Arc<holon_frontend::render_epoch::UiWatermark>,
    oracle_state: Entity<OracleUiState>,
    window_handle: AnyWindowHandle,
    async_cx: &AsyncApp,
) {
    use futures::StreamExt;

    let snapshots =
        futures::stream::unfold(OracleStatus::global().watch(), |mut watch| async move {
            // ALLOW(ok): the status sender drops only at process exit, which
            // ends the stream.
            watch.changed().await.ok()?;
            Some((OracleStatus::global().snapshot(), watch))
        });
    let mut rx = holon_frontend::render_epoch::hand_off(
        Some(watermark),
        "oracle status",
        Box::pin(snapshots),
    );

    async_cx
        .spawn(async move |cx| {
            while let Some(violations) = rx.next().await {
                let updated = cx.update_window(window_handle, |_, window, cx| {
                    oracle_state.update(cx, |s, cx| {
                        s.violations = violations.clone();
                        cx.emit(NotifyOracleUi);
                        cx.notify();
                    });
                    window.refresh();
                });
                if let Err(e) = updated {
                    // Fail loud: a broken bridge means violations are
                    // invisible in the UI channel — never swallow that.
                    tracing::error!(
                        target: "holon_oracles",
                        "oracle UI bridge failed to update window ({} violations pending): {e}",
                        violations.len()
                    );
                }
            }
        })
        .detach();
}

// ─── Banner ─────────────────────────────────────────────────────────────────

/// The element id the oracle banner records in the bounds registry.
pub const ORACLE_BANNER: &str = "oracle-banner";
pub const ORACLE_BANNER_HEADLINE: &str = "oracle-banner-headline";
pub const ORACLE_BANNER_COPY: &str = "oracle-banner-copy";
/// Prefix of the tracked message lines; the line index follows it.
pub const ORACLE_BANNER_LINE: &str = "oracle-banner-line-";

/// Render the oracle banner: a full-width bar pinned to the top of the window,
/// red when any finding is a violation and amber when all are warnings.
/// Returns `None` when there is nothing to report.
pub fn render_banner(
    state: &OracleUiState,
    oracle_state: Entity<OracleUiState>,
    bounds: crate::geometry::BoundsRegistry,
) -> Option<AnyElement> {
    if state.violations.is_empty() {
        return None;
    }

    const MAX_LINES: usize = 4;
    let total = state.violations.len();
    let violations = state
        .violations
        .iter()
        .filter(|f| f.severity == Severity::Violation)
        .count();
    let warnings = total - violations;
    let (background, border) = if violations > 0 {
        (0xb91c1cee, 0x7f1d1dff)
    } else {
        (0xb45309ee, 0x78350fff)
    };
    let headline = match (violations, warnings) {
        (0, w) => format!(
            "ORACLE WARNING{} ({w}) — a disclosure, not a failed check",
            plural(w)
        ),
        (v, 0) => format!(
            "ORACLE VIOLATION{} ({v}) — live invariant check failed",
            plural(v)
        ),
        (v, w) => format!(
            "ORACLE VIOLATION{} ({v}) — live invariant check failed · WARNING{} ({w})",
            plural(v),
            plural(w)
        ),
    };
    let copy_text = std::iter::once(headline.clone())
        .chain(state.violations.iter().map(|v| v.message.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    let mut lines = div().flex().flex_col().gap_1();
    for (i, v) in state.violations.iter().take(MAX_LINES).enumerate() {
        // Messages are already self-tagged with their oracle id.
        lines = lines.child(crate::share_ui::banner_text(
            &format!("{ORACLE_BANNER_LINE}{i}"),
            &bounds,
            div().text_size(px(12.0)),
            &v.message,
        ));
    }
    if total > MAX_LINES {
        lines = lines.child(
            div()
                .text_size(px(12.0))
                .child(format!("… and {} more (see log)", total - MAX_LINES)),
        );
    }

    let banner = div()
        .id(SharedString::from(ORACLE_BANNER))
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .px_3()
        .py_2()
        .bg(gpui::rgba(background))
        .border_b_2()
        .border_color(gpui::rgba(border))
        .text_color(gpui::rgba(0xffffffff))
        .flex()
        .flex_row()
        .items_start()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(crate::share_ui::banner_text(
                    ORACLE_BANNER_HEADLINE,
                    &bounds,
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::BOLD),
                    &headline,
                ))
                .child(lines),
        )
        .child(crate::share_ui::copy_button(
            ORACLE_BANNER_COPY.to_string(),
            copy_text,
            &bounds,
        ))
        .child(
            div()
                .id(SharedString::from("oracle-banner-dismiss"))
                .flex_none()
                .cursor_pointer()
                .pl_3()
                .text_size(px(12.0))
                .child("dismiss ✕")
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    // Latency findings are sticky → clear them. Structural
                    // violations are NOT dismissible (loud, never fake) — so
                    // reflect the true post-dismissal state (global snapshot)
                    // rather than blanking the banner: if only latency
                    // violations were showing it disappears; if structural
                    // ones remain, the banner stays, honestly.
                    OracleStatus::global().dismiss_latency();
                    let remaining = OracleStatus::global().snapshot();
                    oracle_state.update(cx, |s, cx| {
                        s.violations = remaining;
                        cx.emit(NotifyOracleUi);
                        cx.notify();
                    });
                    cx.stop_propagation();
                }),
        );

    Some(
        crate::geometry::TransparentTracker::new(
            ORACLE_BANNER.to_string(),
            "oracle_banner",
            bounds,
            banner.into_any_element(),
        )
        .into_any_element(),
    )
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "S" }
}
