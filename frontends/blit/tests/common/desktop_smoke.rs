//! Renders the booted view model through the desktop window's `Gfx` into an
//! in-memory pixel buffer: the window's renderer without a window.

use std::ops::Range;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use std::time::Instant;

use blit::Fit;
use blit::LogicalPoint;
use blit::LogicalRect;
use blit::LogicalSize;
use blit::Paint;
use blit::Scratch;
use blit::ScratchBuffer;
use blit::input::Input;
use blit_cpu::Renderer;
use blit_cpu::Scanline;
use blit_cpu::VecBuffer;
use blit_cpu::Xrgb8888;
use blit_desktop::DesktopContext;
use blit_desktop::GraphicsBackend;
use blit_desktop::GraphicsError;
use blit_gui::image::ImageData;
use blit_gui::image::ImageHandle;
use blit_gui::style::BorderRadius;
use blit_gui::text::GlyphImage;
use blit_gui::text::GlyphKey;
use blit_gui::text::PositionedGlyph;
use blit_gui::text::Span;
use blit_gui::text::TextOptions;
use blit_gui::text::TextRequest;
use blit_gui::text::TextRun;
use blit_gui::text::TextStyle;
use blit_gui::text::TextSystem;
use blit_profile::FrameProfiler;
use holon_blit::app_main::NO_FOCUS;
use holon_blit::app_main::Screen;
use holon_blit::app_main::TuiState;
use holon_blit::desktop;
use holon_blit::gfx::STATUS_BG;
use holon_frontend::FrontendSession;
use holon_frontend::ReactiveViewModel;
use holon_frontend::reactive::ReactiveEngine;
use holon_tui::geometry::TuiGeometry;

use super::screen_invariants::assert_no_supported_placeholder;

const WIDTH: usize = 120 * desktop::CELL_W as usize;
const HEIGHT: usize = 60 * desktop::CELL_H as usize;

type Context = DesktopContext<Headless>;

/// blit-desktop's CPU backend minus the window surface.
struct Headless {
    renderer: Renderer<VecBuffer<Xrgb8888>, Scanline>,
}

impl blit::Context for Headless {
    type Scalar = f32;
}

impl blit::HasFrameStore for Headless {
    fn store(&self) -> &blit::FrameStore {
        self.renderer.store()
    }

    fn store_mut(&mut self) -> blit::FrameStoreMut<'_> {
        self.renderer.store_mut()
    }
}

impl<T> Paint<T> for Headless
where
    Renderer<VecBuffer<Xrgb8888>, Scanline>: Paint<T>,
{
    fn paint(&mut self, bounds: LogicalRect, command: &T) {
        self.renderer.paint(bounds, command);
    }
}

impl blit_gui::Context for Headless {
    fn text(&mut self) -> &mut dyn TextSystem {
        self.renderer.text()
    }
}

impl GraphicsBackend for Headless {
    fn create_image(&mut self, data: ImageData) -> Result<ImageHandle, GraphicsError> {
        Ok(self.renderer.create_image(data))
    }

    fn resume(&mut self, _: Arc<winit::window::Window>) -> Result<(), GraphicsError> {
        Ok(())
    }

    fn suspend(&mut self) {}

    fn resize(&mut self, _: winit::dpi::PhysicalSize<u32>) -> Result<(), GraphicsError> {
        Ok(())
    }

    fn set_scale(&mut self, scale: f32) {
        self.renderer.set_scale(scale);
    }

    fn push_clip(&mut self, area: LogicalRect, radius: BorderRadius) {
        self.renderer.push_clip(area, radius);
    }

    fn pop_clip(&mut self) {
        self.renderer.pop_clip();
    }

    fn reset_frame(&mut self) {
        self.renderer.reset_frame();
    }

    fn render(&mut self, _: &mut FrameProfiler, _: Instant) -> Result<bool, GraphicsError> {
        self.renderer.render(0);
        Ok(true)
    }
}

/// The window's text system, recording every string it lays out.
struct RecordingText<T> {
    inner: T,
    texts: Arc<Mutex<Vec<String>>>,
}

impl<T: TextSystem> TextSystem for RecordingText<T> {
    fn rich_text(&mut self, text: &str, spans: &[Span<'_>], style: TextStyle<'_>) -> TextRun {
        self.texts.lock().unwrap().push(text.to_string());
        self.inner.rich_text(text, spans, style)
    }

    fn measure(
        &mut self,
        text: TextRun,
        max_width: Option<f32>,
        options: TextOptions,
    ) -> Fit<LogicalSize> {
        self.inner.measure(text, max_width, options)
    }

    fn offset_at_position(
        &mut self,
        area: LogicalRect,
        request: &TextRequest,
        position: LogicalPoint,
    ) -> usize {
        self.inner.offset_at_position(area, request, position)
    }

    fn caret_rect(
        &mut self,
        area: LogicalRect,
        request: &TextRequest,
        offset: usize,
        upstream: bool,
    ) -> LogicalRect {
        self.inner.caret_rect(area, request, offset, upstream)
    }

    fn range_rects<'a>(
        &mut self,
        area: LogicalRect,
        request: &TextRequest,
        range: Range<usize>,
        scratch: &'a ScratchBuffer,
    ) -> Scratch<'a, LogicalRect> {
        self.inner.range_rects(area, request, range, scratch)
    }

    fn resolve<'a>(
        &mut self,
        area: LogicalRect,
        request: &TextRequest,
        scale: f32,
        scratch: &'a ScratchBuffer,
    ) -> Scratch<'a, PositionedGlyph> {
        self.inner.resolve(area, request, scale, scratch)
    }

    fn rasterize(&mut self, key: GlyphKey) -> GlyphImage {
        self.inner.rasterize(key)
    }

    fn finish_frame(&mut self) {
        self.inner.finish_frame();
    }
}

/// Draws frames of the booted view model, in the frame order of
/// blit-desktop's loop, until one frame registers a selectable region; then
/// checks that frame's text and pixels.
pub fn render_one_frame(
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    rt_handle: tokio::runtime::Handle,
) {
    let (wake_tx, wake_rx) = std::sync::mpsc::channel::<()>();
    let mut state = TuiState {
        session,
        engine,
        rt_handle,
        status_message: "Ready".to_string(),
        current_model: Arc::new(Mutex::new(Arc::new(ReactiveViewModel::empty()))),
        watch_started: Arc::new(AtomicBool::new(false)),
        last_registry: TuiGeometry::new(),
        focus_index: Arc::new(AtomicUsize::new(NO_FOCUS)),
        focus_pin: Arc::new(Mutex::new(None)),
        edit_state: Arc::new(Mutex::new(None)),
        leader_pending: Arc::new(AtomicBool::new(false)),
        wake: Arc::new(move || {
            // The receiver lives until the smoke returns; a later wake has
            // nowhere to go.
            let _ = wake_tx.send(());
        }),
    };
    let texts: Arc<Mutex<Vec<String>>> = Arc::default();
    let text = RecordingText {
        inner: desktop::text_system(),
        texts: texts.clone(),
    };
    let renderer = Renderer::new(
        VecBuffer::new(WIDTH, HEIGHT),
        Box::new(text),
        blit_cpu::RendererConfig::default(),
    )
    .strategy(Scanline::default());
    let mut cx: Context = DesktopContext::new(Headless { renderer });
    let mut tree = blit::Tree::<Context>::default();
    let mut screen = Screen::<Context>::default();
    let info = blit::FrameInfo::new(blit::Size::new(WIDTH as f32, HEIGHT as f32));
    let mut frames = 0u64;
    loop {
        frames += 1;
        texts.lock().unwrap().clear();
        cx.graphics.reset_frame();
        // A frame counter, not the clock: no widget here animates.
        let now = Duration::from_millis(frames * 16);
        tree.build(
            &mut cx,
            info,
            now,
            Input::None,
            |ui: blit::Ui<'_, Context>| state.build(ui, &mut screen),
        );
        tree.layout(&mut cx);
        tree.paint(
            &mut cx,
            |cx, area, radius| cx.graphics.push_clip(area, radius),
            |cx| cx.graphics.pop_clip(),
        );
        // ALLOW(physical_time): the backend's profiler stamp, unused headless
        let started = Instant::now();
        let presented = cx
            .graphics
            .render(&mut cx.profiler, started)
            .expect("rasterizing the desktop frame");
        assert!(presented, "the headless backend presents every frame");
        state.after_paint(&mut screen);
        if !state.last_registry.lock().selectables.is_empty() {
            break;
        }
        wake_rx
            .recv_timeout(Duration::from_secs(120))
            .unwrap_or_else(|e| {
                panic!("hang guard: no view-model wake after desktop frame {frames}: {e}")
            });
    }

    let texts = texts.lock().unwrap().join("\n");
    assert!(
        texts.contains("no accessibility, no IME pre-edit, no font fallback"),
        "the desktop frame lacks the gap note; its text:\n{texts}"
    );
    assert_no_supported_placeholder(&texts);
    let registry = state.last_registry.lock();
    let shown: Vec<&str> = registry
        .selectables
        .iter()
        .filter_map(|r| r.displayed_text.as_deref())
        .filter(|t| !t.is_empty() && texts.contains(*t))
        .collect();
    assert!(
        !shown.is_empty(),
        "no registered region's text was laid out; regions: {:?}; text:\n{texts}",
        registry
            .selectables
            .iter()
            .map(|r| &r.displayed_text)
            .collect::<Vec<_>>()
    );
    let pixels = cx.graphics.renderer.buffer().pixels();
    assert!(
        pixels.iter().any(|p| p.raw() & 0xFF_FFFF == STATUS_BG.0),
        "the status bar's background is not in the desktop frame's pixels"
    );
}
