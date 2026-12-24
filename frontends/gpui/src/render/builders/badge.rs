use std::sync::Arc;
use std::sync::Weak;

use futures::StreamExt;
use futures_signals::signal::SignalExt;
use gpui::AnyElement;
use gpui::Task;
use holon_frontend::ReactiveViewModel;
use holon_frontend::render_epoch::hand_off;
use holon_frontend::row_notices::RowNotice;

use super::prelude::*;
use crate::entity_view_registry::CacheKey;
use crate::geometry::BoundsRegistry;

pub fn render(node: &ReactiveViewModel, ctx: &GpuiRenderContext) -> AnyElement {
    // A badge whose label is a literal has no row binding of its own, so it
    // names the block it marks through `#{block_id: col("id")}` — a mark nobody
    // can attribute to a block is not a mark anything can judge.
    let block_id = node.entity_id().map(|uri| uri.to_string());
    let color = tc(ctx, |t| t.accent);
    let Some(notice) = &node.notice else {
        let label = node.prop_str("label").unwrap_or_default();
        return paint(label, color, block_id.as_deref(), &ctx.bounds_registry);
    };
    // The view's `Weak` keeps the allocation, so no later notice gets this
    // address while the entry stands.
    let key = CacheKey::Ephemeral(format!("row-notice:{:p}", Arc::as_ptr(notice)));
    let view = ctx.local.get_or_create_typed(key, || {
        ctx.with_gpui(|_window, cx| {
            cx.new(|cx| RowNoticeView::new(notice, block_id.clone(), color, ctx, cx))
        })
    });
    ctx.with_gpui(|_window, cx| {
        view.update(cx, |view, _| view.color = color);
    });
    view.into_any_element()
}

/// A badge exposes the words it paints through `BoundsRegistry` the way `text`
/// exposes its own.
fn paint(
    label: String,
    color: gpui::Hsla,
    block_id: Option<&str>,
    bounds: &BoundsRegistry,
) -> AnyElement {
    let el = div()
        .px(px(8.0))
        .py(px(2.0))
        .text_size(px(11.0))
        .text_color(color)
        .child(label.clone())
        .into_any_element();
    crate::geometry::tracked(
        format!("badge#{}", bounds.next_seq()),
        el,
        bounds,
        "badge",
        block_id,
        !label.is_empty(),
        Some(Arc::from(label)),
    )
    .into_any_element()
}

/// Paints the words of one row and paints again when they change, which the
/// row's own signals do not tell. `Weak`: the row ends the listening, not a
/// cached view.
struct RowNoticeView {
    notice: Weak<RowNotice>,
    block_id: Option<String>,
    color: gpui::Hsla,
    bounds: BoundsRegistry,
    _repaint: Task<()>,
}

impl RowNoticeView {
    fn new(
        notice: &Arc<RowNotice>,
        block_id: Option<String>,
        color: gpui::Hsla,
        ctx: &GpuiRenderContext,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let mut words = hand_off(
            ctx.services.ui_watermark(),
            format!("notice of {block_id:?}"),
            notice.words.signal_cloned().to_stream(),
        );
        let repaint = cx.spawn(async move |this, cx| {
            while words.next().await.is_some() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            notice: Arc::downgrade(notice),
            block_id,
            color,
            bounds: ctx.bounds_registry.clone(),
            _repaint: repaint,
        }
    }
}

impl gpui::Render for RowNoticeView {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        let words = self
            .notice
            .upgrade()
            .map(|notice| notice.words.get_cloned())
            .filter(|words| !words.is_empty());
        div().children(
            words.map(|words| paint(words, self.color, self.block_id.as_deref(), &self.bounds)),
        )
    }
}
