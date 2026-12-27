//! The first window of a mobile process: it says what the start does until the
//! pages, or the error of the start, take its place in the same window. A
//! phone has one native window, so nothing here opens a second one.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use futures::StreamExt;
use futures_signals::signal::SignalExt;
use gpui::*;
use holon_api::Clock;
use holon_api::Mono;
use holon_app::BootComponent;
use holon_app::BootError;
use holon_app::BootStage;
use holon_frontend::starting::StartStep;
use holon_frontend::starting::Starting;

use crate::geometry::BoundsRegistry;
use crate::geometry::TransparentTracker;
use crate::running_session::SessionSlot;

/// A start that ends before this shows no text, so nothing flashes.
pub const QUIET: Duration = Duration::from_secs(1);

/// When the start that runs began: the first one began with the process.
/// Clones share it.
#[derive(Clone, Debug)]
pub struct ProcessStart {
    clock: Arc<dyn Clock>,
    at: Arc<Mutex<Mono>>,
}

impl ProcessStart {
    pub fn now(clock: Arc<dyn Clock>) -> Self {
        let at = Arc::new(Mutex::new(clock.now()));
        Self { clock, at }
    }

    /// A start after a failed one, in the same process, begins now.
    pub(crate) fn begins_again(&self) {
        *self.at.lock().expect("start time poisoned") = self.clock.now();
    }

    fn quiet_left(&self) -> Duration {
        let at = *self.at.lock().expect("start time poisoned");
        QUIET.saturating_sub(self.clock.now() - at)
    }
}

/// What the view says while `step` runs.
pub fn step_text(step: StartStep) -> &'static str {
    match step {
        StartStep::Opening => "Holon is starting…",
        StartStep::Joining => "Joining the pages of your two devices…",
        StartStep::ReadingFiles => "Reading your files…",
    }
}

enum Shown {
    Nothing,
    Step(StartStep),
    Failed(String),
}

pub struct StartView {
    process: ProcessStart,
    bounds: BoundsRegistry,
    /// Keeps the text below the status bar.
    top_inset: fn() -> f32,
    shown: Shown,
    /// Set once the text is due. A next start that this window waits for does
    /// not take the text away.
    speaks: bool,
    _follow_steps: Task<()>,
    end_quiet: Option<Task<()>>,
}

impl StartView {
    fn new(
        starting: &Starting,
        process: ProcessStart,
        bounds: BoundsRegistry,
        top_inset: fn() -> f32,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut steps = starting.signal().to_stream();
        let follow_steps = cx.spawn(async move |this, cx| {
            while let Some(step) = steps.next().await {
                // An empty place keeps the last text: the pages or the error
                // replace it.
                let Some(step) = step else { continue };
                let shown = this.update(cx, |view, cx| {
                    if !matches!(view.shown, Shown::Failed(_)) {
                        view.shown = Shown::Step(step);
                        // Only from here on is the time of this start known.
                        if view.end_quiet.is_none() {
                            view.end_quiet = Some(view.end_quiet(cx));
                        }
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    return;
                }
            }
        });
        Self {
            process,
            bounds,
            top_inset,
            shown: Shown::Nothing,
            speaks: false,
            _follow_steps: follow_steps,
            end_quiet: None,
        }
    }

    fn end_quiet(&self, cx: &mut Context<Self>) -> Task<()> {
        let process = self.process.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let left = process.quiet_left();
                if left.is_zero() {
                    break;
                }
                // ALLOW(physical_time): it only wakes the view, the clock
                // decides. The clock's own sleep needs a tokio runtime; none
                // runs here.
                cx.background_executor().timer(left).await;
            }
            // A window that is gone needs no repaint.
            let _ = this.update(cx, |view, cx| {
                view.speaks = true;
                cx.notify();
            });
        })
    }

    fn fail(&mut self, text: String, cx: &mut Context<Self>) {
        self.shown = Shown::Failed(text);
        cx.notify();
    }
}

impl Render for StartView {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let (background, foreground) = match window.appearance() {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => (black(), white()),
            WindowAppearance::Light | WindowAppearance::VibrantLight => (white(), black()),
        };
        let screen = div()
            .id("start")
            .size_full()
            .bg(background)
            .text_color(foreground)
            .p_4()
            .pt(px((self.top_inset)() + 16.0));
        let text = |widget_type, text: String| {
            TransparentTracker::new(
                "start-status".to_string(),
                widget_type,
                self.bounds.clone(),
                div().child(text.clone()).into_any_element(),
            )
            .with_displayed_text(text)
        };
        match &self.shown {
            Shown::Step(step) if self.speaks => screen
                .flex()
                .items_center()
                .justify_center()
                .child(text("start_step", step_text(*step).to_string())),
            Shown::Nothing | Shown::Step(_) => screen,
            Shown::Failed(why) => screen
                .overflow_y_scroll()
                .child(text("start_failed", why.clone())),
        }
    }
}

/// Opens the window of a start and joins the session of `slot`, or boots it.
/// `open_pages` puts the pages into that window. `on_failure` gets the error
/// of the start and a function that shows a text in that window.
pub fn open_start_window<T: Send + Sync + 'static>(
    cx: &mut App,
    slot: &'static SessionSlot<T>,
    bounds: BoundsRegistry,
    top_inset: fn() -> f32,
    boot: impl FnOnce(Starting) -> Result<T, BootError> + Send + 'static,
    open_pages: impl FnOnce(&mut App, AnyWindowHandle, &T) -> Result<(), BootError> + 'static,
    on_failure: impl FnOnce(BootError, &mut dyn FnMut(String) -> anyhow::Result<()>) + 'static,
) {
    let starting = slot.starting().clone();
    let process = slot.process().clone();
    let joined = slot.join_or_boot({
        let starting = starting.clone();
        move || boot(starting)
    });
    let opened = cx.open_window(WindowOptions::default(), |_, cx| {
        cx.new(|cx| StartView::new(&starting, process, bounds, top_inset, cx))
    });
    let window = match opened {
        Ok(window) => window,
        Err(e) => return on_failure(no_window(e), &mut |_| anyhow::bail!("no window")),
    };
    cx.spawn(async move |cx| {
        let joined = joined.await;
        cx.update(|cx| {
            if let Err(e) = joined.and_then(|started| open_pages(cx, window.into(), &started)) {
                on_failure(e, &mut |text| {
                    window.update(cx, |view, _, cx| view.fail(text, cx))
                });
            }
        })
    })
    .detach();
}

fn no_window(e: anyhow::Error) -> BootError {
    BootError::new(
        BootComponent::Platform,
        BootStage::SessionResolve,
        e.context("open the first window"),
    )
}
