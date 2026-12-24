//! The native-window backend of the renderer: `Gfx` over a blit-desktop
//! context. The window lays the view model out on a grid of fixed-size cells,
//! so one cell of the terminal layout is `CELL_W` × `CELL_H` pixels here.

use blit::Paint;
use blit::Rect;
use blit::Ui;
use blit::Widget;
use blit::state::Local;
use blit_desktop::DesktopContext;
use blit_desktop::GraphicsBackend;
use blit_gui::color::Color;
use blit_gui::rectangle::FrameRectangle;
use blit_gui::rectangle::Rectangle;
use blit_gui::style::Border;
use blit_gui::text::FontId;
use blit_gui::text::FrameText;
use blit_gui::text::Text;
use blit_gui::text::TextOptions;
use blit_gui::text::TextStyle;
use blit_gui::text::TextWrap;
use blit_gui_widget::text_input::TextInput;
use blit_text_parley::parley::FontFamilyName;
use blit_text_parley::parley::GenericFamily;

use crate::gfx::CellRect;
use crate::gfx::FG;
use crate::gfx::Gfx;
use crate::gfx::Rgb;
use crate::gfx::Style;
use crate::gfx::TextInputState;

pub const CELL_W: f32 = 9.0;
pub const CELL_H: f32 = 20.0;
const FONT_SIZE: f32 = 15.0;

/// The window's text system: the platform's monospace family only.
pub fn text_system() -> blit_text_parley::Backend {
    blit_text_parley::Backend::default().font(
        FontId::default(),
        [FontFamilyName::Generic(GenericFamily::Monospace)],
    )
}

fn color(c: Rgb) -> Color {
    let [r, g, b] = c.channels();
    Color::rgb(r, g, b)
}

fn style(c: Rgb) -> TextStyle<'static> {
    TextStyle::new().size(FONT_SIZE).color(color(c))
}

fn cells_of(px: f32, cell: f32) -> usize {
    (px / cell).round().max(0.0) as usize
}

impl<G> Gfx for DesktopContext<G>
where
    G: GraphicsBackend + Paint<FrameText> + Paint<FrameRectangle>,
{
    // ALLOW(fallback): discloses the missing glyph substitution to the user.
    const GAPS: &'static str = "window: no accessibility, no IME pre-edit, no font fallback | ";

    fn cols(n: usize) -> f32 {
        n as f32 * CELL_W
    }

    fn rows(n: usize) -> f32 {
        n as f32 * CELL_H
    }

    fn cells(area: Rect<f32>) -> CellRect {
        CellRect {
            start_row: cells_of(area.y, CELL_H),
            start_col: cells_of(area.x, CELL_W),
            rows: cells_of(area.height, CELL_H),
            cols: cells_of(area.width, CELL_W),
        }
    }

    fn text<S: Local>(ui: &mut Ui<'_, Self, S>, text: &str, s: Style) {
        if let Some(bg) = s.background {
            ui.insert(Rectangle::new().background(color(bg)));
        }
        let weight = if s.bold { 700 } else { 400 };
        let wrap = if s.wrap {
            TextWrap::Word
        } else {
            TextWrap::None
        };
        ui.insert(
            Text::new(text)
                .style(style(s.color).weight(weight))
                .options(TextOptions::new().wrap(wrap)),
        );
    }

    fn border<S: Local>(ui: &mut Ui<'_, Self, S>, c: Rgb) {
        ui.insert(Rectangle::new().border(Border::solid(1.0, color(c))));
    }

    fn text_input(mut ui: Ui<'_, Self>, state: &mut TextInputState<Self>) {
        ui.focus();
        TextInput::new(state)
            .keymap(crate::gfx::draw_only)
            .style(style(FG))
            .build(ui);
    }
}
