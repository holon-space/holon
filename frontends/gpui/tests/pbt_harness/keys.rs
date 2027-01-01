//! What a row of keys made, read from the store and the window.

use holon_api::EntityUri;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use super::window::Win;
use super::window::text_box;

/// The lines below one parent, with depth and text. [`CARET`] stands where the
/// next letter goes.
#[derive(Debug, PartialEq)]
pub(crate) struct Made(pub(crate) Vec<(usize, String)>);

/// Typed at the end of a row of keys.
pub(crate) const CARET: &str = "z";

/// Type [`CARET`], then read the lines below `parent`; each must be painted as
/// it is stored.
pub(crate) fn made(win: &Win<'_>, parent: &str) -> Result<Made, TestCaseError> {
    if win.focused().is_some() {
        win.key(CARET);
        win.settle();
    }
    win.blur();
    win.settle();
    let mut lines = Vec::new();
    lines_below(win, &EntityUri::block(parent), 0, &mut lines);
    for (id, _, text) in &lines {
        let shown = text_box(&win.elements(), id).and_then(|el| el.displayed_text.clone());
        prop_assert_eq!(shown, Some(text.clone()), "{} on the screen, as stored", id);
    }
    Ok(Made(lines.into_iter().map(|(_, d, t)| (d, t)).collect()))
}

pub(crate) fn lines_below(
    win: &Win<'_>,
    parent: &EntityUri,
    depth: usize,
    out: &mut Vec<(EntityUri, usize, String)>,
) {
    let rows = win
        .runtime
        .block_on(win.env.query_sql(&format!(
            "SELECT id, content FROM block_raw WHERE parent_id = '{parent}' ORDER BY sort_key, id"
        )))
        .unwrap_or_else(|e| panic!("read below {parent}: {e:#}"));
    for row in rows {
        let text = |k: &str| {
            row.get(k)
                .and_then(|v| v.as_string())
                .unwrap_or_default()
                .to_string()
        };
        let id = EntityUri::parse(&text("id")).expect("a block id");
        out.push((id.clone(), depth, text("content")));
        lines_below(win, &id, depth + 1, out);
    }
}
