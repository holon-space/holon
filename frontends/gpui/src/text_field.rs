//! The one way to build a field that takes text.

use gpui::App;
use gpui::AppContext;
use gpui::Context;
use gpui::Div;
use gpui::Entity;
use gpui::ParentElement;
use gpui::SharedString;
use gpui::Styled;
use gpui::Window;
use gpui::div;
use gpui_component::input::Input;
use gpui_component::input::InputState;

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

/// A field that takes text. It asks for no soft keyboard.
pub struct TextField {
    state: Entity<InputState>,
}

impl TextField {
    pub fn new(
        _: TextFieldKind,
        _: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut App,
        configure: impl FnOnce(InputState, &mut Window, &mut Context<InputState>) -> InputState,
    ) -> Self {
        let state = cx.new(|cx| configure(InputState::new(window, cx), window, cx));
        Self { state }
    }

    pub fn state(&self) -> &Entity<InputState> {
        &self.state
    }

    pub fn element(&self) -> Div {
        div().w_full().child(Input::new(&self.state))
    }
}
