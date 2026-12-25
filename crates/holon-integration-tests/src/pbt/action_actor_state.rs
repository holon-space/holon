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
}

/// A run of typed edits that one undo takes back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TypingRun {
    Typing,
    Deleting,
}

/// The grouping rule of `holon_core::undo`: typed letters run together, any
/// other character joins the run and ends it, deletions run together, and
/// every other change is a step of its own. Keys joined in one write count
/// like single keys as long as they stay within one word and its end. Returns
/// whether `before -> after` joins `open`, and the run that stays open behind
/// it.
pub fn typed_step(open: Option<TypingRun>, before: &str, after: &str) -> (bool, Option<TypingRun>) {
    let added = inserted_within_a_word(before, after);
    let run = match added {
        Some(c) if c.is_alphanumeric() => Some(TypingRun::Typing),
        None if is_one_deletion(before, after) => Some(TypingRun::Deleting),
        _ => None,
    };
    let joins = match open {
        Some(TypingRun::Typing) => added.is_some(),
        Some(TypingRun::Deleting) => run == open,
        None => false,
    };
    (joins, run)
}

/// The last inserted character, when `after` is `before` with letters or
/// digits, or such and one other character at the end, typed at some place.
fn inserted_within_a_word(before: &str, after: &str) -> Option<char> {
    let (b, a): (Vec<char>, Vec<char>) = (before.chars().collect(), after.chars().collect());
    let added = a.len().checked_sub(b.len()).filter(|n| *n > 0)?;
    (0..=b.len())
        .filter(|at| a[..*at] == b[..*at] && a[at + added..] == b[*at..])
        .map(|at| &a[at..at + added])
        .find(|typed| typed[..added - 1].iter().all(|c| c.is_alphanumeric()))
        .map(|typed| typed[added - 1])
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
