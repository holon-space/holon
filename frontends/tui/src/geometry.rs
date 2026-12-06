//! Cell-based [`GeometryProvider`] backed by the TUI's per-frame
//! [`RenderRegistry`].
//!
//! The TUI renderer already discovers every entity-bearing region during the
//! render walk and stores it in `state.last_registry:
//! Arc<Mutex<RenderRegistry>>` (see `app_main`). [`TuiGeometry`] wraps that
//! same `Arc` so PBT consumers (drivers, inv-frontend-engine, the readiness
//! gate) get the latest paint via the standard
//! `holon_frontend::geometry::GeometryProvider` interface.
//!
//! Cell→pixel translation uses fixed [`CELL_W`] / [`CELL_H`] constants so the
//! `f32` rectangles in [`ElementInfo`] stay self-consistent with whatever
//! screenshot painter the harness uses
//! (see `crate::screenshot::OffscreenBufferBackend`).

use std::sync::Arc;
use std::sync::Mutex;

use holon_frontend::geometry::Clip;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::geometry::Rect;

use crate::render::RenderRegistry;
use crate::render::SelectableRegion;

/// Pixel width of a single character cell when projecting to
/// `ElementInfo` coordinates.
pub const CELL_W: f32 = 8.0;

/// Pixel height of a single character cell when projecting to
/// `ElementInfo` coordinates.
pub const CELL_H: f32 = 16.0;

/// Where a registry region was painted, in terminal cells. Reserved slots
/// have `rows = 0` until the inner render returns and the caller back-fills
/// it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellRect {
    pub start_row: usize,
    pub start_col: usize,
    pub rows: usize,
    pub cols: usize,
}

/// Cell-based [`GeometryProvider`] that views the TUI's per-frame
/// [`RenderRegistry`] as `(entity_id, ElementInfo)` pairs.
///
/// The wrapped `Arc<Mutex<RenderRegistry>>` is shared with the renderer
/// (`AppMain` / `CapturingApp`); each frame's `app_render` swaps in a fresh
/// registry, and `TuiGeometry` reads whatever is current at lookup time.
#[derive(Clone, Default)]
pub struct TuiGeometry {
    inner: Arc<Mutex<RenderRegistry>>,
    /// Woken on every [`install`](Self::install) — i.e. whenever a render
    /// pass committed a fresh registry. Backs [`GeometryProvider::changed`]
    /// so test wait-loops wake per frame instead of the 20 ms default tick.
    install_notify: Arc<tokio::sync::Notify>,
}

impl TuiGeometry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wrap an existing shared registry. Use when the renderer needs to write
    /// into the same `Arc<Mutex<_>>` (e.g. `state.last_registry` in
    /// `AppMain`).
    pub fn from_shared(inner: Arc<Mutex<RenderRegistry>>) -> Self {
        Self {
            inner,
            install_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Replace the wrapped registry's contents in-place. Called by the
    /// renderer at the end of each render pass.
    pub fn install(&self, registry: RenderRegistry) {
        *self.inner.lock().unwrap() = registry;
        self.install_notify.notify_waiters();
    }

    /// Borrow access to the underlying shared registry. The renderer uses this
    /// to wire `state.last_registry` and `TuiGeometry` to the same allocation.
    pub fn shared(&self) -> Arc<Mutex<RenderRegistry>> {
        self.inner.clone()
    }

    /// Lock the current registry for reading (keyboard handler, focus
    /// reconciliation). Writers must go through [`install`](Self::install)
    /// so `changed()` waiters wake.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, RenderRegistry> {
        self.inner.lock().unwrap()
    }
}

fn to_element_info(region: &SelectableRegion) -> ElementInfo {
    let cells = region.bounds;
    let cols = cells.cols.max(1);
    let rows = cells.rows.max(1);
    let rect = Rect {
        x: cells.start_col as f32 * CELL_W,
        y: cells.start_row as f32 * CELL_H,
        width: cols as f32 * CELL_W,
        height: rows as f32 * CELL_H,
    };
    ElementInfo {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
        widget_type: std::sync::Arc::from(region.widget_type.as_str()),
        entity_id: Some(std::sync::Arc::from(region.entity_id.as_str())),
        // `has_content` mirrors GPUI's "this tracked element actually got laid
        // out" semantic: any region that completed a render pass with non-zero
        // dimensions is content-bearing. The readiness gate combines this with
        // `entity_id.is_some()` (always true here, since we only register
        // entity-bearing widgets) so it fires once the TUI has painted any
        // tracked row. Inline-text staleness invariants read
        // `displayed_text` directly, separate from this flag.
        has_content: cells.rows > 0 && cells.cols > 0,
        parent_id: None,
        displayed_text: region.displayed_text.as_deref().map(std::sync::Arc::from),
        focused: None,
        styled_runs: None,
        opacity: None,
        expected_size: holon_frontend::size_expectation::SizeBounds::default(),
        vm_node: None,
        painted_fg: None,
        painted_bg: None,
        clip: Clip::unclipped(rect),
    }
}

impl GeometryProvider for TuiGeometry {
    fn element_info(&self, id: &str) -> Option<ElementInfo> {
        self.inner
            .lock()
            .unwrap()
            .selectables
            .iter()
            .find(|r| r.entity_id == id)
            .map(to_element_info)
    }

    fn all_elements(&self) -> Vec<(String, ElementInfo)> {
        self.inner
            .lock()
            .unwrap()
            .selectables
            .iter()
            .map(|r| (r.entity_id.clone(), to_element_info(r)))
            .collect()
    }

    /// Wakes on the next [`TuiGeometry::install`] (a fresh frame's registry is
    /// readable).
    fn changed(&self) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(self.install_notify.clone().notified_owned())
    }

    fn clone_box(&self) -> Box<dyn GeometryProvider> {
        Box::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::SelectableKind;
    use crate::render::SelectableRegion;

    fn make_region(
        entity_id: &str,
        start_row: usize,
        start_col: usize,
        rows: usize,
        cols: usize,
        widget_type: &str,
        displayed_text: Option<&str>,
    ) -> SelectableRegion {
        SelectableRegion {
            entity_id: entity_id.to_string(),
            intent: None,
            kind: SelectableKind::Block,
            region: 0,
            editable: None,
            bounds: CellRect {
                start_row,
                start_col,
                rows,
                cols,
            },
            widget_type: widget_type.to_string(),
            displayed_text: displayed_text.map(|s| s.to_string()),
        }
    }

    #[test]
    fn all_elements_translates_cell_coords_to_pixels() {
        let geometry = TuiGeometry::new();
        geometry.install(RenderRegistry {
            selectables: vec![
                make_region("alpha", 0, 0, 1, 20, "selectable", Some("Files")),
                make_region("beta", 3, 4, 2, 16, "live_block", Some("hello")),
            ],
        });

        let elements = geometry.all_elements();
        assert_eq!(elements.len(), 2);

        let alpha = &elements.iter().find(|(id, _)| id == "alpha").unwrap().1;
        assert_eq!(alpha.x, 0.0);
        assert_eq!(alpha.y, 0.0);
        assert_eq!(alpha.width, 20.0 * CELL_W);
        assert_eq!(alpha.height, CELL_H);
        assert_eq!(alpha.widget_type.as_ref(), "selectable");
        assert_eq!(alpha.entity_id.as_deref(), Some("alpha"));
        assert!(alpha.has_content);

        let beta = &elements.iter().find(|(id, _)| id == "beta").unwrap().1;
        assert_eq!(beta.x, 4.0 * CELL_W);
        assert_eq!(beta.y, 3.0 * CELL_H);
        assert_eq!(beta.width, 16.0 * CELL_W);
        assert_eq!(beta.height, 2.0 * CELL_H);
        assert!(beta.has_content);
    }

    #[test]
    fn zero_rows_means_no_content() {
        let geometry = TuiGeometry::new();
        geometry.install(RenderRegistry {
            selectables: vec![
                // rows=0 represents a slot that was reserved but the inner
                // render returned 0 rows — nothing painted, so no content.
                make_region("placeholder", 0, 0, 0, 10, "selectable", None),
                make_region("zero-cols", 1, 0, 1, 0, "selectable", Some("hello")),
            ],
        });

        for (_, info) in geometry.all_elements() {
            assert!(
                !info.has_content,
                "{:?} should not be content-bearing",
                info
            );
        }
    }

    fn check_changed_wakes_on_every_install_after_the_call(
        steps: &[bool],
    ) -> Result<(), proptest::test_runner::TestCaseError> {
        use futures::FutureExt;
        let geometry = TuiGeometry::new();
        let mut waits = Vec::new();
        for (i, is_wait) in steps.iter().enumerate() {
            if *is_wait {
                waits.push((i, geometry.changed()));
            } else {
                geometry.install(RenderRegistry::default());
            }
        }
        for (made_at, wait) in waits {
            let installed_after = steps[made_at..].iter().any(|is_wait| !is_wait);
            proptest::prop_assert_eq!(
                wait.now_or_never().is_some(),
                installed_after,
                "wait made at step {} of {:?}",
                made_at,
                steps
            );
        }
        Ok(())
    }

    #[test]
    fn changed_wakes_on_every_install_after_the_call_for_the_fixed_examples() {
        let steps = [true, false];
        check_changed_wakes_on_every_install_after_the_call(&steps)
            .unwrap_or_else(|e| panic!("{steps:?}: {e}"));
    }

    proptest::proptest! {
        /// A `changed()` future wakes on every install after the call, also
        /// one before its first poll, and on no install before the call.
        #[test]
        fn changed_wakes_on_every_install_after_the_call(
            steps in proptest::collection::vec(proptest::bool::ANY, 0..12),
        ) {
            check_changed_wakes_on_every_install_after_the_call(&steps)?;
        }
    }
}
