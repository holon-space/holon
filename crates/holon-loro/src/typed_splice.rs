//! The place of typed letters in a stored text that is not the text the person
//! saw: another device can have written in it since.

use std::ops::Range;

use anyhow::Context as _;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::MarkedText;
use holon_core::cell::TextOp;

fn diff(from: &[char], to: &[char]) -> Vec<similar::DiffOp> {
    // The raw hook: `similar::capture_diff_slices` compacts the ops, and their
    // positions then disagree with their order when letters repeat.
    let mut diff = similar::algorithms::Capture::new();
    let Ok(()) = similar::algorithms::myers::diff(&mut diff, from, 0..from.len(), to, 0..to.len());
    diff.into_ops()
}

/// For each char of `from`, its place in `to`, when it is still there.
pub fn places(from: &str, to: &str) -> Vec<Option<usize>> {
    if from == to {
        return (0..from.chars().count()).map(Some).collect();
    }
    let from: Vec<char> = from.chars().collect();
    let to: Vec<char> = to.chars().collect();
    let mut places = vec![None; from.len()];
    for op in diff(&from, &to) {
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

/// What changed when the stored text `from` became the stored text `to`, last
/// change first. A letter of another device between two changes is in none.
pub(crate) fn stored_changes(from: &str, to: &str) -> Vec<TextOp> {
    let from: Vec<char> = from.chars().collect();
    let to: Vec<char> = to.chars().collect();
    let mut changes = Vec::new();
    for op in diff(&from, &to).into_iter().rev() {
        let (gone, new) = (op.old_range(), op.new_range());
        if matches!(op, similar::DiffOp::Equal { .. }) {
            continue;
        }
        if !gone.is_empty() {
            changes.push(TextOp::Delete {
                pos_codepoint: gone.start,
                len_codepoint: gone.len(),
            });
        }
        if !new.is_empty() {
            changes.push(TextOp::Insert {
                pos_codepoint: gone.start,
                text: to[new].iter().collect(),
            });
        }
    }
    changes
}

/// `changes` of the text `before`, last one first, as edits of `stored` to
/// apply in this order. Only letters of `before` are deleted, and an insert
/// goes behind the nearest letter to its left that is still stored.
///
/// `trimmed`: the store holds `before` without its outer whitespace, which the
/// editor still shows, so an insert brings back the whitespace to its left.
pub(crate) fn typed_edits(
    changes: Vec<TextOp>,
    before: &str,
    stored: &str,
    trimmed: bool,
) -> Vec<TextOp> {
    let places = places(before, stored);
    let mut edits = Vec::new();
    for change in changes {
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

/// The mark of kind `key` on each char of `of`.
fn mark_row<'a>(of: &'a MarkedText, key: &str) -> anyhow::Result<Vec<Option<&'a InlineMark>>> {
    let mut row = vec![None; of.text.chars().count()];
    for span in of.marks.iter().filter(|span| span.mark.loro_key() == key) {
        row.get_mut(span.start..span.end)
            .with_context(|| format!("{span:?} reaches past its text {:?}", of.text))?
            .fill(Some(&span.mark));
    }
    Ok(row)
}

/// The marks of the stored text `new`, which was `old` before the letters of
/// `typed` over `before` went in. A mark that the person set or took away
/// counts; every other mark stays as it is stored.
pub(crate) fn typed_marks(
    before: &MarkedText,
    typed: &MarkedText,
    old: &MarkedText,
    new: &MarkedText,
) -> anyhow::Result<Vec<MarkSpan>> {
    if old == before && new.text == typed.text {
        let mut marks = typed.marks.clone();
        holon_api::canonicalize_marks(&mut marks);
        return Ok(marks);
    }
    if [before, typed, new].iter().all(|t| t.marks.is_empty()) {
        return Ok(Vec::new());
    }
    let from = places(&typed.text, &before.text);
    let to = places(&typed.text, &new.text);
    let mut marks = Vec::new();
    for key in InlineMark::all_loro_keys() {
        let shown = mark_row(before, key)?;
        let wanted = mark_row(typed, key)?;
        let mut held = mark_row(new, key)?;
        // Per stored letter that the person wrote on: was its mark changed?
        let mut written = vec![None; held.len()];
        for (i, &mark) in wanted.iter().enumerate() {
            let Some(at) = to[i] else { continue };
            let of_the_person = match from[i] {
                Some(b) => shown[b] != mark,
                None => {
                    let left = from[..i].iter().flatten().next_back().copied();
                    let right = from[i..].iter().flatten().next().copied();
                    let beside = left.unwrap_or(0)..right.map_or(shown.len(), |r| r + 1);
                    let kept = |j: &usize| from[*j].is_some() && to[*j].is_some();
                    let near = (0..i).rev().find(kept).or((i..to.len()).find(kept));
                    if let Some(near) = near
                        && wanted[near] == mark
                        && shown[beside].iter().all(|m| *m == mark)
                    {
                        // Typed with the mark around it: with the one stored
                        // there.
                        held[at] = held[to[near].expect("a kept letter")];
                        written[at] = Some(false);
                        continue;
                    }
                    true
                }
            };
            if of_the_person {
                held[at] = mark;
                written[at] = Some(from[i].is_some());
            }
        }
        // A letter of the other device inside a range whose mark the person
        // changed goes with that range.
        let shown_there: Vec<usize> = to.iter().flatten().copied().collect();
        for pair in shown_there.windows(2) {
            let (left, right) = (pair[0], pair[1]);
            if let (Some(a), Some(b)) = (written[left], written[right])
                && (a || b)
                && held[left] == held[right]
            {
                let mark = held[left];
                held[left..right].fill(mark);
            }
        }
        let mut at = 0;
        for run in held.chunk_by(|a, b| a == b) {
            if let Some(mark) = run[0] {
                marks.push(MarkSpan::new(at, at + run.len(), mark.clone()));
            }
            at += run.len();
        }
    }
    holon_api::canonicalize_marks(&mut marks);
    Ok(marks)
}
