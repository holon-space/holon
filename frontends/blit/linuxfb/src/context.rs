use blit::HasFrameStore;
use blit::LogicalRect;
use blit::Paint;
use blit_cpu::PixelBuffer;
use blit_cpu::Renderer;
use blit_cpu::RendererConfig;
use blit_cpu::Scanline;
use blit_gui::blur::BackdropBlur;
use blit_gui::clear::Clear;
use blit_gui::color::Color;
use blit_gui::rectangle::FrameFill;
use blit_gui::rectangle::FrameRectangle;
use blit_gui::shadow::Shadow;
use blit_gui::text::FrameText;
use blit_gui::text::TextSystem;

/// A blit context over a CPU renderer for an e-ink panel. It paints only what
/// the panel shows without dithering: opaque solid fills and text. It has no
/// path, mesh or image paint, so widgets that need them do not build on it,
/// and it panics on a translucent or gradient fill, translucent text, a group
/// opacity, a shadow or a backdrop blur.
pub struct EinkCtx<B: PixelBuffer> {
    pub renderer: Renderer<B, Scanline>,
}

impl<B: PixelBuffer + 'static> EinkCtx<B> {
    pub fn new(buffer: B, text: Box<dyn TextSystem>) -> Self {
        let config = RendererConfig {
            damage_tile_size: 32,
            glyph_cache_capacity: 2 * 1024 * 1024,
        };
        Self {
            renderer: Renderer::new(buffer, text, config).strategy(Scanline::default()),
        }
    }
}

impl<B: PixelBuffer + 'static> blit::Context for EinkCtx<B> {
    type Scalar = f32;
}

impl<B: PixelBuffer + 'static> blit::HasFrameStore for EinkCtx<B> {
    fn store(&self) -> &blit::FrameStore {
        self.renderer.store()
    }
    fn store_mut(&mut self) -> blit::FrameStoreMut<'_> {
        self.renderer.store_mut()
    }
}

impl<B: PixelBuffer + 'static> blit_widget::Context for EinkCtx<B> {
    const SLOP: f32 = 12.0;
    const MOUSE_SLOP: f32 = 4.0;
}

impl<B: PixelBuffer + 'static> blit_gui::Context for EinkCtx<B> {
    fn text(&mut self) -> &mut dyn TextSystem {
        self.renderer.text()
    }
}

fn refuse_fill(fill: FrameFill, part: &str) {
    match fill {
        FrameFill::Solid(Color { alpha: 0 | 255, .. }) => {}
        FrameFill::Solid(color) => panic!("e-ink: a translucent {part} {color:?} would dither"),
        FrameFill::LinearGradient { .. } | FrameFill::ConicGradient { .. } => {
            panic!("e-ink: a gradient {part} would dither")
        }
    }
}

impl<B: PixelBuffer + 'static> Paint<FrameRectangle> for EinkCtx<B> {
    fn paint(&mut self, area: LogicalRect, command: &FrameRectangle) {
        refuse_fill(command.background, "fill");
        refuse_fill(command.border_fill, "border");
        assert!(
            command.opacity == 1.0,
            "e-ink: opacity {} would dither",
            command.opacity
        );
        self.renderer.paint(area, command)
    }
}

impl<B: PixelBuffer + 'static> Paint<Shadow> for EinkCtx<B> {
    fn paint(&mut self, _: LogicalRect, command: &Shadow) {
        panic!("e-ink: a shadow or glow would dither: {command:?}")
    }
}

impl<B: PixelBuffer + 'static> Paint<BackdropBlur> for EinkCtx<B> {
    fn paint(&mut self, _: LogicalRect, command: &BackdropBlur) {
        panic!("e-ink: a backdrop blur would dither: {command:?}")
    }
}

impl<B: PixelBuffer + 'static> Paint<FrameText> for EinkCtx<B> {
    fn paint(&mut self, area: LogicalRect, command: &FrameText) {
        for &color in self.renderer.store().view(command.colors) {
            refuse_fill(FrameFill::Solid(color), "text colour");
        }
        self.renderer.paint(area, command)
    }
}

impl<B: PixelBuffer + 'static> Paint<Clear> for EinkCtx<B> {
    fn paint(&mut self, area: LogicalRect, command: &Clear) {
        self.renderer.paint(area, command)
    }
}
