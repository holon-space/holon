//! An on-screen keyboard for touch screens without keys. A tap on a cap
//! yields the blit input a hardware key would send; the frame loop hands it
//! to the next frame, so typed text takes the hardware-key edit path.

use blit::Ui;
use blit::input::Input;
use blit::input::Key;
use blit::input::KeyInput;
use blit_widget::interact;
use blit_widget::layout::flex;

use crate::gfx::ACCENT;
use crate::gfx::FG;
use crate::gfx::Gfx;
use crate::gfx::Style;

const LETTERS: [&[&str]; 4] = [
    &["q", "w", "e", "r", "t", "y", "u", "i", "o", "p"],
    &["a", "s", "d", "f", "g", "h", "j", "k", "l"],
    &["shift", "z", "x", "c", "v", "b", "n", "m", "del"],
    &["123", "space", "enter"],
];

const SYMBOLS: [&[&str]; 4] = [
    &["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"],
    &["-", "/", ":", ";", "(", ")", "$", "&", "@", "\""],
    &[".", ",", "?", "!", "'", "#", "%", "+", "del"],
    &["abc", "space", "enter"],
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Layer {
    #[default]
    Letters,
    Symbols,
}

/// The keyboard's state between frames: the layer shown and a one-shot shift.
#[derive(Debug, Default)]
pub struct Keyboard {
    layer: Layer,
    shift: bool,
}

impl Keyboard {
    /// Draws the keyboard and returns the keys tapped in this frame, as the
    /// inputs a hardware keyboard sends for them.
    pub fn show<C: Gfx>(&mut self, ui: Ui<'_, C>) -> Vec<Input<C::Scalar>> {
        let rows = match self.layer {
            Layer::Letters => LETTERS,
            Layer::Symbols => SYMBOLS,
        };
        let mut tapped = None;
        let mut column = ui.layout(flex::column().gap(C::rows(1)));
        for caps in rows {
            column.child().item(flex::item()).build(|ui: Ui<'_, C>| {
                let mut row = ui.layout(flex::row().gap(C::cols(1)));
                for &cap in caps {
                    let label = self.label(cap);
                    let style = if cap == "shift" && self.shift {
                        Style::new(ACCENT).bold()
                    } else {
                        Style::new(FG)
                    };
                    row.child()
                        .item(
                            flex::item()
                                .width(C::cols(label.chars().count() + 2))
                                .height(C::rows(1)),
                        )
                        .build(|mut ui: Ui<'_, C>| {
                            if ui.interact(interact::press()).clicked {
                                tapped = Some(cap);
                            }
                            C::text(&mut ui, &label, style);
                        });
                }
            });
        }
        tapped.map_or_else(Vec::new, |cap| self.tap(cap))
    }

    fn label(&self, cap: &str) -> String {
        if self.shift && cap.len() == 1 {
            cap.to_uppercase()
        } else {
            cap.to_string()
        }
    }

    fn tap<T>(&mut self, cap: &str) -> Vec<Input<T>> {
        match cap {
            "shift" => self.shift = !self.shift,
            "123" => {
                self.layer = Layer::Symbols;
                self.shift = false;
            }
            "abc" => self.layer = Layer::Letters,
            "space" => return vec![Input::Text(" ".to_string())],
            "del" => return vec![Input::Key(KeyInput::new(Key::Backspace))],
            "enter" => return vec![Input::Key(KeyInput::new(Key::Enter))],
            _ => {
                let typed = self.label(cap);
                self.shift = false;
                return vec![Input::Text(typed)];
            }
        }
        Vec::new()
    }
}
