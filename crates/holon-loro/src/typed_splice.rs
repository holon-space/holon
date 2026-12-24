//! The place of typed letters in a stored text that is not the text the person
//! saw: another device can have written in it since.

use std::ops::Range;

use anyhow::Context as _;
use holon_api::MarkSpan;
use holon_core::cell::TextOp;
use holon_core::cell::compute_text_delta;

/// For each char of `from`, its place in `to`, when it is still there.
fn places(from: &str, to: &str) -> Vec<Option<usize>> {
    if from == to {
        return (0..from.chars().count()).map(Some).collect();
    }
    let from: Vec<char> = from.chars().collect();
    let to: Vec<char> = to.chars().collect();
    let mut places = vec![None; from.len()];
    // The raw hook: `similar::capture_diff_slices` compacts the ops, and their
    // positions then disagree with their order when letters repeat.
    let mut diff = similar::algorithms::Capture::new();
    let Ok(()) =
        similar::algorithms::myers::diff(&mut diff, &from, 0..from.len(), &to, 0..to.len());
    for op in diff.into_ops() {
        if let similar::DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for i in 0..len {
                places[old_index + i] = Some(new_index + i);
            }
        }
    }
    places
}

/// What the person changed when `before` became `typed`, as edits of `stored`
/// to apply in this order. Only letters of `before` are deleted, and an insert
/// goes behind the nearest letter to its left that is still stored.
///
/// `trimmed`: the store holds `before` without its outer whitespace, which the
/// editor still shows, so an insert brings back the whitespace to its left.
pub(crate) fn typed_edits(before: &str, typed: &str, stored: &str, trimmed: bool) -> Vec<TextOp> {
    let places = places(before, stored);
    let mut edits = Vec::new();
    for change in compute_text_delta(before, typed) {
        match change {
            TextOp::Delete {
                pos_codepoint,
                len_codepoint,
            } => {
                let gone = places[pos_codepoint..pos_codepoint + len_codepoint]
                    .iter()
                    .flatten();
                let mut runs: Vec<Range<usize>> = Vec::new();
                for &at in gone {
                    match runs.last_mut() {
                        Some(run) if run.end == at => run.end += 1,
                        _ => runs.push(at..at + 1),
                    }
                }
                edits.extend(runs.into_iter().rev().map(|run| TextOp::Delete {
                    pos_codepoint: run.start,
                    len_codepoint: run.len(),
                }));
            }
            TextOp::Insert {
                pos_codepoint,
                text,
            } => {
                let left = places[..pos_codepoint].iter().rposition(Option::is_some);
                let gap = left.map_or(0, |i| i + 1);
                let lost = if trimmed { pos_codepoint - gap } else { 0 };
                edits.push(TextOp::Insert {
                    pos_codepoint: left.map_or(0, |i| places[i].expect("a kept letter") + 1),
                    text: before
                        .chars()
                        .skip(gap)
                        .take(lost)
                        .chain(text.chars())
                        .collect(),
                });
            }
        }
    }
    edits
}

pub(crate) fn apply(text: &loro::LoroText, edits: &[TextOp]) -> anyhow::Result<()> {
    for edit in edits {
        match edit {
            TextOp::Insert {
                pos_codepoint,
                text: typed,
            } => text.insert(*pos_codepoint, typed),
            TextOp::Delete {
                pos_codepoint,
                len_codepoint,
            } => text.delete(*pos_codepoint, *len_codepoint),
        }
        .with_context(|| format!("typed edit {edit:?}"))?;
    }
    Ok(())
}

/// `marks` of the text `from` as marks of the text `to`: each spans what is
/// left of its letters, and is gone when none is left.
pub(crate) fn carry_marks(
    marks: &[MarkSpan],
    from: &str,
    to: &str,
) -> anyhow::Result<Vec<MarkSpan>> {
    let places = places(from, to);
    let mut carried = Vec::new();
    for span in marks {
        let mut kept = places
            .get(span.start..span.end)
            .with_context(|| format!("{span:?} reaches past its text of {} chars", places.len()))?
            .iter()
            .flatten();
        if let Some(first) = kept.next() {
            carried.push(MarkSpan {
                start: *first,
                end: kept.next_back().unwrap_or(first) + 1,
                mark: span.mark.clone(),
            });
        }
    }
    Ok(carried)
}
