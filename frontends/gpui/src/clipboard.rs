//! Copy and paste that say why they failed. gpui's own calls cannot: they
//! return nothing for a refused copy and `None` for a refused paste.

use gpui::App;
#[cfg(not(target_os = "android"))]
use gpui::ClipboardItem;
#[cfg(target_os = "android")]
use gpui_mobile::android::clipboard::Sensitivity;
#[cfg(target_os = "android")]
use gpui_mobile::android::clipboard::{self as system};

use crate::share_ui::DegradedToast;
use crate::share_ui::DegradedToastSink;
use crate::share_ui::LocalToastKind;
use crate::share_ui::ToastKind;

/// What [`copy_secret`] writes beside the text where gpui does the copy.
pub const SENSITIVE: &str = "sensitive";

const NO_TEXT: &str = "Nothing pasted: the clipboard holds no text";

/// Copy a text that everybody may see.
pub fn copy(text: String, cx: &mut App) -> Result<(), String> {
    #[cfg(target_os = "android")]
    return system::write_text(text, Sensitivity::Plain).map_err(not_copied);
    #[cfg(not(target_os = "android"))]
    {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        Ok(())
    }
}

/// Copy a text that gives its holder access, such as an invite. Android hides
/// it in the preview of a copy; the other systems show no preview.
pub fn copy_secret(text: String, cx: &mut App) -> Result<(), String> {
    #[cfg(target_os = "android")]
    return system::write_text(text, Sensitivity::Sensitive).map_err(not_copied);
    #[cfg(not(target_os = "android"))]
    {
        let mark = SENSITIVE.to_string();
        cx.write_to_clipboard(ClipboardItem::new_string_with_metadata(text, mark));
        Ok(())
    }
}

/// The text on the clipboard, or a sentence that says why there is none.
pub fn paste(cx: &mut App) -> Result<String, String> {
    #[cfg(target_os = "android")]
    let text = system::read_text().map_err(|reason| format!("Nothing pasted: {reason}"))?;
    #[cfg(not(target_os = "android"))]
    let text = cx.read_from_clipboard().and_then(|item| item.text());
    text.filter(|text| !text.is_empty())
        .ok_or_else(|| NO_TEXT.to_string())
}

/// Show how a copy or a paste went.
pub fn say(outcome: Result<String, String>, cx: &mut App) {
    let (kind, detail) = match outcome {
        Ok(done) => (LocalToastKind::Info, done),
        Err(reason) => (LocalToastKind::CommandFailed, reason),
    };
    DegradedToastSink::push(
        DegradedToast {
            kind: ToastKind::Local(kind),
            subject: "clipboard".into(),
            detail: detail.into(),
            condition: None,
            refusals: None,
            question: None,
        },
        cx,
    );
}

#[cfg(target_os = "android")]
fn not_copied(reason: String) -> String {
    format!("Not copied: {reason}")
}

/// Show each refusal of a copy or a paste that a text field did through gpui.
#[cfg(target_os = "android")]
pub fn show_refusals(cx: &App) {
    use futures::StreamExt;
    let mut refusals = system::refusals();
    cx.spawn(async move |cx| {
        while let Some(reason) = refusals.next().await {
            cx.update(|cx| say(Err(format!("The clipboard refused: {reason}")), cx));
        }
    })
    .detach();
}
