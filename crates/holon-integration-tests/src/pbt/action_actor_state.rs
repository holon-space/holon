//! Action-engine actor fragment of the PBT reference model (ADR 0004 / 0006).
//!
//! `ActionActorState` holds the state owned by the action-engine actor:
//! lifecycle flag, the doc-id allocator, the last-applied transition tag, and
//! the undo/redo snapshot stacks. Per ADR 0004 this state must vanish when the
//! action engine isn't wired — isolating it here lets a reduced wiring drop
//! the fragment instead of carrying dead state.
//!
//! @pbt kind ref
//! @pbt covers action-actor-state — lifecycle flag, `next_doc_id` allocator,
//!   last-transition tag (Markov weighting), and the undo/redo `HistoryEntry`
//!   snapshot stacks. FIDELITY: `next_doc_id`/`next_id` are monotonic across
//!   undo/redo by design (prod never reuses a burned id, see
//! `pop_undo_to_redo`).

use std::collections::HashMap;

use holon_api::entity_uri::EntityUri;

use super::block_state::BlockState;

/// Action-engine actor state extracted from `ReferenceState` (ADR 0004 Phase
/// 4).
#[derive(Debug, Clone)]
pub struct ActionActorState {
    /// Whether the application has been started.
    pub app_started: bool,

    /// ID counter for generating unique document IDs.
    pub next_doc_id: usize,

    /// Variant tag of the most recently applied transition. Drives Markov-
    /// style adaptive weighting in `transitions()`.
    pub last_transition_kind: Option<&'static str>,

    /// Undo stack: the state before each UI mutation.
    pub undo_stack: Vec<HistoryEntry>,

    /// Redo stack: the state before each undo.
    pub redo_stack: Vec<HistoryEntry>,

    /// Block text as the write authority holds it, where the stored form in
    /// `block_state` has lost spaces.
    pub held_texts: HashMap<EntityUri, String>,

    /// The run of keystrokes that the next one can join, and its block.
    pub open_run: Option<(EntityUri, TypingRun)>,

    /// The last transition was an undo or redo that the app must refuse.
    pub history_step_refused: bool,
}

/// A run of typed edits that one undo takes back.
#[derive(Debug, Clone, PartialEq)]
pub enum TypingRun {
    /// The text that the last insert left, and every place where it can have
    /// ended.
    Typing {
        text: String,
        ends: Vec<usize>,
    },
    Deleting,
}

/// The grouping rule of `holon_core::undo`: letters typed on where the last
/// ones ended run together, any other character there joins the run and ends
/// it, deletions run together, and every other change is a step of its own.
/// Keys joined in one write count like single keys as long as they stay within
/// one word and its end. Returns whether `before -> after` joins `open`, and
/// the run that stays open behind it.
pub fn typed_step(
    open: Option<&TypingRun>,
    before: &str,
    after: &str,
) -> (bool, Option<TypingRun>) {
    let Some((starts, typed)) = inserted_within_a_word(before, after) else {
        let run = is_one_deletion(before, after).then_some(TypingRun::Deleting);
        return (run.is_some() && open == run.as_ref(), run);
    };
    let goes_on: Vec<usize> = match open {
        Some(TypingRun::Typing { text, ends }) => {
            let carets: Vec<usize> = ends
                .iter()
                .flat_map(|end| caret_beside_other_letters(text, *end, before))
                .collect();
            starts
                .iter()
                .copied()
                .filter(|at| carets.contains(at))
                .collect()
        }
        _ => Vec::new(),
    };
    let joins = !goes_on.is_empty();
    let starts = if joins { goes_on } else { starts };
    let run = typed
        .iter()
        .all(|c| c.is_alphanumeric())
        .then(|| TypingRun::Typing {
            text: after.to_string(),
            ends: starts.iter().map(|at| at + typed.len()).collect(),
        });
    (joins, run)
}

/// Where a caret at `end` of `last` stands in `now`, when another writer
/// changed the text only behind it, or only in front of it.
fn caret_beside_other_letters(last: &str, end: usize, now: &str) -> Vec<usize> {
    let front: String = last.chars().take(end).collect();
    let behind: String = last.chars().skip(end).collect();
    let changed_behind = now.starts_with(&front).then_some(end);
    let changed_in_front = now
        .strip_suffix(behind.as_str())
        .map(|front| front.chars().count());
    changed_behind.into_iter().chain(changed_in_front).collect()
}

/// The typed characters and every place where they can stand, when `after` is
/// `before` with letters or digits, or such and one other character at the
/// end, typed at some place.
fn inserted_within_a_word(before: &str, after: &str) -> Option<(Vec<usize>, Vec<char>)> {
    let (b, a): (Vec<char>, Vec<char>) = (before.chars().collect(), after.chars().collect());
    let added = a.len().checked_sub(b.len()).filter(|n| *n > 0)?;
    let starts: Vec<usize> = (0..=b.len())
        .filter(|at| a[..*at] == b[..*at] && a[at + added..] == b[*at..])
        .filter(|at| a[*at..at + added - 1].iter().all(|c| c.is_alphanumeric()))
        .collect();
    let first = *starts.first()?;
    Some((starts, a[first..first + added].to_vec()))
}

/// `DeleteBackward` commits all its backspaces at once, so a deletion of
/// several neighbouring characters stands for a run of them.
fn is_one_deletion(before: &str, after: &str) -> bool {
    let (removed, added) = split_at_change(before, after);
    !removed.is_empty() && added.is_empty()
}

/// What `before` and `after` hold between their common start and common end.
fn split_at_change(before: &str, after: &str) -> (String, String) {
    let (b, a): (Vec<char>, Vec<char>) = (before.chars().collect(), after.chars().collect());
    let start = b.iter().zip(&a).take_while(|(x, y)| x == y).count();
    let end = b[start..]
        .iter()
        .rev()
        .zip(a[start..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    (
        b[start..b.len() - end].iter().collect(),
        a[start..a.len() - end].iter().collect(),
    )
}

/// One undo/redo step: what a restore puts back.
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub blocks: BlockState,
    pub typed: super::reference_state::TypedEntityRows,
    pub held_texts: HashMap<EntityUri, String>,
    /// The text that the step left in each row whose text it changed and that
    /// another writer wrote afterwards. Empty with Loro.
    pub left: HashMap<EntityUri, String>,
}

/// Another writer replaced `overwritten` in row `id`: record it in each of
/// `steps` that had changed that text. The step that made the row does not
/// guard its text.
pub fn note_left_text(steps: &mut [HistoryEntry], id: &EntityUri, overwritten: &str) {
    let mut after = overwritten.to_string();
    for step in steps.iter_mut().rev() {
        let Some(row) = step.blocks.blocks.get(id) else {
            break;
        };
        let before = row.content.clone();
        if before != after {
            step.left.entry(id.clone()).or_insert(after);
        }
        after = before;
    }
}

impl ActionActorState {
    pub fn new() -> Self {
        Self {
            app_started: false,
            next_doc_id: 0,
            last_transition_kind: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            held_texts: HashMap::new(),
            open_run: None,
            history_step_refused: false,
        }
    }

    /// Generate a synthetic `block:ref-doc-N` URI for a new document and bump
    /// the counter.
    pub fn next_synthetic_doc_uri(&mut self) -> EntityUri {
        let uri = EntityUri::block(&format!("ref-doc-{}", self.next_doc_id));
        self.next_doc_id += 1;
        uri
    }
}

impl Default for ActionActorState {
    fn default() -> Self {
        Self::new()
    }
}
