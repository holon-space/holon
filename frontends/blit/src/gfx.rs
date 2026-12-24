//! The backend-specific surface of the renderer. `render` builds every
//! view-model widget from flex layouts plus the three leaf painters below, so
//! the terminal and the desktop window share one renderer.

use blit::Rect;
use blit::Ui;
use blit::state::Local;

/// 0xRRGGBB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u32);

impl Rgb {
    pub fn channels(self) -> [u8; 3] {
        [(self.0 >> 16) as u8, (self.0 >> 8) as u8, self.0 as u8]
    }
}

pub const FG: Rgb = Rgb(0xCCCCCC);
pub const ACCENT: Rgb = Rgb(0x00AAFF);
pub const MARKER: Rgb = Rgb(0xFFCC00);
pub const MARKER_BG: Rgb = Rgb(0x333333);
pub const BADGE: Rgb = Rgb(0xFFFF00);
pub const DONE: Rgb = Rgb(0x00FF00);
pub const MUTED: Rgb = Rgb(0x888888);
pub const ERROR: Rgb = Rgb(0xFF6666);
pub const STATUS_FG: Rgb = Rgb(0xE9C940);
pub const STATUS_BG: Rgb = Rgb(0x076DEB);

#[derive(Clone, Copy, Debug)]
pub struct Style {
    pub color: Rgb,
    pub background: Option<Rgb>,
    pub bold: bool,
    /// Breaks the text between words at the width of its node, instead of
    /// cutting it there.
    pub wrap: bool,
}

impl Style {
    pub const fn new(color: Rgb) -> Self {
        Self {
            color,
            background: None,
            bold: false,
            wrap: false,
        }
    }

    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    pub const fn wrapped(mut self) -> Self {
        self.wrap = true;
        self
    }

    pub const fn on(mut self, background: Rgb) -> Self {
        self.background = Some(background);
        self
    }
}

pub use holon_tui::geometry::CellRect;

pub type TextInputState<C> = blit_widget::text_input::State<<C as blit::Context>::Scalar>;

pub trait Gfx: blit_widget::Context + Sized + 'static {
    /// What this backend lacks, shown at the start of the status bar; empty
    /// when nothing is missing.
    const GAPS: &'static str;
    /// `n` terminal cells along the horizontal axis, in this backend's unit.
    fn cols(n: usize) -> Self::Scalar;
    /// `n` terminal cells along the vertical axis, in this backend's unit.
    fn rows(n: usize) -> Self::Scalar;
    /// A painted area in terminal cells.
    fn cells(area: Rect<Self::Scalar>) -> CellRect;
    fn text<S: Local>(ui: &mut Ui<'_, Self, S>, text: &str, style: Style);
    /// A border around the node's content.
    fn border<S: Local>(ui: &mut Ui<'_, Self, S>, color: Rgb);
    /// The edit buffer with its caret. The caller applies every edit to
    /// `state`; the widget only draws it.
    fn text_input(ui: Ui<'_, Self>, state: &mut TextInputState<Self>);
}

/// A keymap that maps nothing, so a `TextInput` never edits on its own.
pub fn draw_only(_: blit::KeyboardEvent<'_>, _: bool) -> Option<blit_widget::text_input::Edit> {
    None
}

mod tui {
    use blit::Rect;
    use blit::Ui;
    use blit::Widget;
    use blit::state::Local;
    use blit_tui::TuiContext;
    use blit_tui::color::Color;
    use blit_tui::text::Text;
    use blit_tui::text::TextAttributes;
    use blit_tui::text::TextOptions;
    use blit_tui::text::TextWrap;
    use blit_tui::widgets::block::Block;
    use blit_tui::widgets::block::Border;
    use blit_tui::widgets::text_input::TextInput;

    use super::CellRect;
    use super::Gfx;
    use super::Rgb;
    use super::Style;
    use super::TextInputState;

    fn color(c: Rgb) -> Color {
        let [r, g, b] = c.channels();
        Color::Rgb(r, g, b)
    }

    impl Gfx for TuiContext {
        const GAPS: &'static str = "";

        fn cols(n: usize) -> i32 {
            n as i32
        }

        fn rows(n: usize) -> i32 {
            n as i32
        }

        fn cells(area: Rect<i32>) -> CellRect {
            CellRect {
                start_row: area.y.max(0) as usize,
                start_col: area.x.max(0) as usize,
                rows: area.height.max(0) as usize,
                cols: area.width.max(0) as usize,
            }
        }

        fn text<S: Local>(ui: &mut Ui<'_, Self, S>, text: &str, style: Style) {
            if let Some(bg) = style.background {
                ui.insert(Block::new().background(color(bg)));
            }
            let attributes = if style.bold {
                TextAttributes::BOLD
            } else {
                TextAttributes::NONE
            };
            let wrap = if style.wrap {
                TextWrap::Word
            } else {
                TextWrap::None
            };
            ui.insert(
                Text::new(text)
                    .color(color(style.color))
                    .attributes(attributes)
                    .options(TextOptions::new().wrap(wrap)),
            );
        }

        fn border<S: Local>(ui: &mut Ui<'_, Self, S>, c: Rgb) {
            ui.insert(Block::new().border(Border::new(color(c))));
        }

        fn text_input(mut ui: Ui<'_, Self>, state: &mut TextInputState<Self>) {
            ui.focus();
            TextInput::new(state)
                .keymap(super::draw_only)
                .color(color(super::FG))
                .build(ui);
        }
    }
}
