//! The one way to build a field that takes text. Its soft keyboard comes with
//! it: see [`crate::soft_keyboard`].

use std::ops::Deref;

use gpui::App;
use gpui::AppContext;
use gpui::Context;
use gpui::Div;
use gpui::Entity;
use gpui::Focusable;
use gpui::InteractiveElement;
use gpui::ParentElement;
use gpui::SharedString;
use gpui::Styled;
use gpui::Window;
use gpui::canvas;
use gpui::div;
use gpui_component::input::Input;
use gpui_component::input::InputState;

use crate::soft_keyboard;

/// Declares [`TextFieldKind`] and its `ALL` from one list, so no kind can be
/// left out of `ALL`.
macro_rules! text_field_kinds {
    ($($(#[$doc:meta])* $kind:ident,)*) => {
        /// A kind of field that takes text.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum TextFieldKind {
            $($(#[$doc])* $kind,)*
        }

        impl TextFieldKind {
            pub const ALL: [TextFieldKind; [$(stringify!($kind),)*].len()] =
                [$(TextFieldKind::$kind,)*];
        }
    };
}

text_field_kinds! {
    /// The editor of a line.
    Line,
    Search,
    /// The compose box of a chat.
    Compose,
    /// The text of an answer to an ask.
    Answer,
    /// A text parameter of an operation.
    OpParam,
    /// The invite from the other device, in Settings.
    Invite,
}

/// A field that takes text: its `InputState`, and the soft keyboard while it
/// has the focus.
pub struct TextField {
    state: Entity<InputState>,
    kind: TextFieldKind,
    key: SharedString,
}

impl TextField {
    /// `key` names the field: a field made again in its place takes the same
    /// key, so it does not show the keyboard again.
    #[allow(clippy::disallowed_methods)]
    pub fn new(
        kind: TextFieldKind,
        key: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut App,
        configure: impl FnOnce(InputState, &mut Window, &mut Context<InputState>) -> InputState,
    ) -> Self {
        let handle = window.window_handle();
        let state = cx.new(|cx| {
            let state = configure(InputState::new(window, cx), window, cx);
            cx.on_blur(&state.focus_handle(cx), window, move |_, _, cx| {
                soft_keyboard::check_soon(handle, cx)
            })
            .detach();
            state
        });
        Self {
            state,
            kind,
            key: key.into(),
        }
    }

    pub fn state(&self) -> &Entity<InputState> {
        &self.state
    }

    pub fn element(&self) -> Div {
        self.element_with(|input| input)
    }

    /// The field as drawn in this frame: a tap into it asks for the keyboard,
    /// and its focus decides whether the keyboard stays.
    #[allow(clippy::disallowed_methods)]
    pub fn element_with(&self, style: impl FnOnce(Input) -> Input) -> Div {
        let (state, kind, key) = (self.state.clone(), self.kind, self.key.clone());
        div()
            .w_full()
            .capture_any_mouse_down(soft_keyboard::input_tapped)
            .child(style(Input::new(&self.state)))
            .child(
                canvas(
                    move |_, window, cx| {
                        let focus = state.read(cx).focus_handle(cx);
                        soft_keyboard::field_drawn(kind, &key, &focus, window, cx);
                    },
                    |_, _, _, _| {},
                )
                .absolute(),
            )
    }
}

impl Deref for TextField {
    type Target = Entity<InputState>;

    fn deref(&self) -> &Entity<InputState> {
        &self.state
    }
}
