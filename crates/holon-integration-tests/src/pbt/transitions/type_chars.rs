//! Transition: type characters into the active editor.
//!
//! @pbt rung input-pipeline
//!   `apply_type_chars` drives editor keystrokes through the production
//!   ReactiveEngineDriver -> HeadlessEditorMirror.
//! @pbt covers editor-typing — character keystrokes -> MutableText edit
//!
//! Mirrors the legacy logic split across `state_machine.rs:1650-1662`
//! (generator), `state_machine.rs:3552-3556` (precondition, shared arm),
//! `state_machine.rs:2961-2964` (ref-state apply),
//! `sut.rs:4409-4418` (SUT apply), and
//! `transition_budgets.rs:368-377` (expected SQL).

use holon_api::EntityUri;
use holon_frontend::row_origin::RowOrigin;
use holon_pbt_core::TransitionFactory;
use holon_pbt_core::TransitionRef;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::RefBlockTreeMut;
use holon_pbt_core::capabilities::RefEditorMirror;
use holon_pbt_core::capabilities::RefEditorMirrorMut;
use holon_pbt_core::capabilities::RefFocus;
use holon_pbt_core::capabilities::RefGlobalFocus;
use holon_pbt_core::capabilities::RefLifecycle;
use holon_pbt_core::capabilities::SutEditorMirrorWrite;
use holon_pbt_core::capabilities::commit_active_editor_if_changed;
use holon_pbt_core::validation::Reason;
use holon_pbt_core::validation::check;
use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use validated::Validated;

#[cfg(feature = "otel-testing")]
use crate::pbt::transition_budgets::ExpectedSql;
#[cfg(feature = "otel-testing")]
use crate::pbt::transition_budgets::REACTIVE_BASE;

/// Hops the vocabulary resolver walks for a block sitting directly under its
/// page: the block itself, then the page.
const VOCABULARY_RESOLVE_READS: usize = 2;

/// Extra reads charged once when the draw turns an untasked block into a task.
///
/// Measured on the promoting keystroke in isolation: `m` after `? ` costs 22
/// dedup reads where the same keystroke as prose costs 17, and
/// [`VOCABULARY_RESOLVE_READS`] accounts for 2 of the 5.
const PROMOTION_READS: usize = 3;

/// Extra reads charged when the keystroke ALSO created the block it wrote to.
///
/// A keystroke whose target was created in the same gesture reads the
/// newborn's row set on first write (measured 20 dedup / 35 raw); tracked for
/// reduction by the redundant-read roster (task #15).
///
/// The RESIDUAL of the measurement, not an independent derivation: the ordinary
/// formula grants `REACTIVE_BASE(5) + 2*1 + 0 = 7` and the measured dedup count
/// is 20, so this is `20 - 7`. The case therefore sits AT its cap with zero
/// headroom before the tolerance — any added read on this shape reds it.
/// Charged ONLY on this shape, so the ordinary ceiling keeps its full
/// protection for every keystroke into an existing block.
const NEWBORN_FIRST_WRITE_READS: usize = 13;

/// Type a short ASCII string into the active editor.
/// Gated to `PBT_ATOMIC_EDITOR=1` runs.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, holon_macros::StepVocabulary)]
#[step_template("I type {text}")]
pub struct TypeChars {
    pub text: String,
}

// ── Capability-bound free functions (Phase 3) ─────────────────────
//
// These are the canonical logic; the `TransitionImpl` below just delegates.
// The pure slice can call these directly without `TransitionImpl`.

/// The creation affordance the caret is seated on, if it is on one.
///
/// A navigation into an EMPTY page seats the caret on that page's
/// `:__virtual:` affordance (D97.a), which is not a block and mounts no ref
/// editor — but prod DOES mount an editable_text over it, so a keystroke is
/// legal there and births a block under the returned parent.
pub fn caret_creation_slot_parent<R: RefGlobalFocus>(state: &R) -> Option<EntityUri> {
    match RowOrigin::from_id(state.global_focused_block()?.as_str()) {
        RowOrigin::CreationPlaceholder { parent, .. } => Some(parent),
        _ => None,
    }
}

/// Preconditions for `TypeChars`, bound only on the capability traits it reads.
pub fn type_chars_preconditions<R: RefEditorMirror + RefFocus + RefLifecycle + RefGlobalFocus>(
    state: &R,
) -> Validated<(), Reason> {
    let checks: Vec<Validated<(), Reason>> = vec![
        check(state.has_editor_buffer(), Reason::NoEditorBuffer),
        check(state.app_started(), Reason::AppNotStarted),
        check(state.is_properly_setup(), Reason::NotProperlySetup),
        check(
            state.current_focus(CapRegion::Main).is_some(),
            Reason::NoFocusInMain,
        ),
        check(
            state.active_editor_block().is_some() || caret_creation_slot_parent(state).is_some(),
            Reason::NoActiveEditor,
        ),
    ];
    checks
        .into_iter()
        .collect::<Validated<Vec<()>, _>>()
        .map(|_| ())
}

/// Weighted generator for `TypeChars`, capability-bound.
pub fn type_chars_weighted_generator<
    R: RefEditorMirror + RefFocus + RefLifecycle + RefGlobalFocus,
>(
    state: &R,
) -> Validated<(u32, BoxedStrategy<TypeChars>), Reason> {
    type_chars_preconditions(state).map(|_| {
        let last = state.last_transition_kind();
        // A seated creation slot is the rare state (a jump into an EMPTY page)
        // where typing is the whole point; at weight 1 the random walk almost
        // always left it before any multi-character draw reached it.
        // With `FocusEditableText`'s weights this holds
        // `MIN_SQLONLY_TYPING_CASE_SHARE`.
        let tc_weight = match last {
            _ if caret_creation_slot_parent(state).is_some() => 54,
            Some("FocusEditableText") | Some("MoveCursor") => 54,
            Some("TypeChars") => 36,
            _ => 9,
        };
        let strat = crate::pbt::generators::typing_text_strategy()
            .prop_map(|text: String| TypeChars { text })
            .boxed();
        (tc_weight, strat)
    })
}

/// Ref-state apply for `TypeChars`, capability-bound: type into the active
/// editor, then commit through to block content.
///
/// ONE KEYSTROKE AT A TIME, deliberately. Prod delivers `text` as N separate
/// keystrokes, each of which runs the whole sink (`apply_local_edit` → commit)
/// and each of which the store canonicalizes, so a model that applied `text` as
/// one edit would judge a state prod never held.
pub fn type_chars_apply_to_ref<R>(text: &str, state: &mut R)
where
    R: RefEditorMirrorMut + RefBlockTreeMut + RefFocus + RefLifecycle + RefGlobalFocus,
{
    if let Some(parent) = caret_creation_slot_parent(state) {
        state.type_into_creation_slot(&parent, text);
        return;
    }
    type_keystrokes_to_ref(text, state);
}

/// `text` as keystrokes into the active editor, noting whether the draw
/// turned an untasked block into a task.
pub(crate) fn type_keystrokes_to_ref<R>(text: &str, state: &mut R)
where
    R: RefEditorMirrorMut + RefBlockTreeMut + RefFocus + RefLifecycle,
{
    let tasked = |state: &R| {
        state
            .active_editor_block()
            .and_then(|id| state.block_task_state(&id))
            .is_some_and(|k| !k.is_empty())
    };
    let tasked_before = tasked(state);
    for ch in text.chars() {
        type_one_char_to_ref(&ch.to_string(), state);
    }
    let promoted = !tasked_before && tasked(state);
    state.note_draw_promoted(promoted);
}

/// One keystroke: insert it into the editable surface, then commit that
/// surface. There is no promotion step — the surface holds vault syntax and the
/// STORE's convergence is the parse, which is the whole shape of arm (d).
fn type_one_char_to_ref<R>(ch: &str, state: &mut R)
where
    R: RefEditorMirrorMut + RefBlockTreeMut + RefFocus + RefLifecycle,
{
    state.type_chars(ch);
    // The GPUI editor commits every typed keystroke: to `source_text` when the
    // buffer is (or has just stopped being) keyword-headed, to `content`
    // otherwise. `commit_active_editor_if_changed` runs that same routing, so
    // the ref sees the same two columns the SUT does in either storage mode.
    commit_active_editor_if_changed(state);
}

// ── E2E trait impls (wide PBT entry point; delegate to _cap fns) ──

impl<R: RefEditorMirror + RefFocus + RefLifecycle + RefGlobalFocus> TransitionFactory<R>
    for TypeChars
{
    fn required_caps() -> Vec<::holon_pbt_core::composition::CapId> {
        Self::declared_caps()
    }

    type Reason = Reason;
    fn required_wiring() -> ::holon_pbt_core::RequiredWiring {
        // ADR 0009 asymmetry #1: "edit content" works on any block store (under
        // Turso-only via the on-blur `set_field` path), so gate to
        // `AnyStorageOf({Loro, Turso})` — bisectable across the storage axis.
        // Headless Turso-only slices stay unaffected: `preconditions` still
        // requires `enable_loro() || real_editor_enabled()`.
        ::holon_pbt_core::RequiredWiring::any_storage_of([
            ::holon_pbt_core::StorageAdapter::Loro,
            ::holon_pbt_core::StorageAdapter::Turso,
        ])
    }

    fn weighted_generator(state: &R) -> Validated<(u32, BoxedStrategy<Self>), Reason> {
        type_chars_weighted_generator(state)
    }
}

impl<
    R: RefEditorMirror
        + RefEditorMirrorMut
        + RefBlockTreeMut
        + RefFocus
        + RefLifecycle
        + RefGlobalFocus,
> TransitionRef<R> for TypeChars
{
    type Reason = Reason;

    fn preconditions(&self, state: &R) -> Validated<(), Reason> {
        type_chars_preconditions(state)
    }

    fn apply_to_ref(&self, state: &mut R) {
        type_chars_apply_to_ref(&self.text, state);
    }
}

crate::cap_transition! {
    TypeChars: SutEditorMirrorWrite,
    where R: [ RefEditorMirror + RefFocus + RefLifecycle + RefGlobalFocus ],
    |me, _state, sut| {
        sut.apply_type_chars(&me.text).await;
    }
    sql_budget: |me, state| {
        // TypeChars is N keystrokes and EVERY keystroke commits through the
        // editor VM, so the cost is linear in the text — the former flat
        // `REACTIVE_BASE + 10` was measured on short strings only.
        //
        // Dedup reads, samples (chars → reads): Loro 1→7, 5→14, 9→19;
        // SqlOnly 3→12, 9→19; and the promoting draw ("TODO milk") 9→24 in
        // both arms — its middle keystroke reads the block's task keyword,
        // then runs the guard and the compound's two constituents.
        // `REACTIVE_BASE + 2·chars` covers every one with the tolerance
        // UNCHANGED at 5.
        //
        // Writes fork on who holds block CRUD: in Loro the content lands in
        // the CRDT and only the undo journal reaches SQL (chars), in SqlOnly
        // both do (2·chars). The promoting keystroke adds one more write in
        // the SqlOnly arm (measured 19 vs 18) — inside the untouched
        // tolerance, not a widening of it.
        //
        // Every keystroke whose buffer is keyword-SHAPED commits through the
        // source channel, and each of those costs the store one read per hop
        // from the block to its nearest page ancestor to resolve the owning
        // document's `#+TODO:` vocabulary. Counted per keystroke rather than
        // per transition — the budget still bites on ordinary prose, which
        // never opens the channel at all.
        let chars = me.text.chars().count();
        let source_keystrokes = (1..=chars)
            .filter(|n| {
                let prefix: String = me.text.chars().take(*n).collect();
                holon_org_format::could_converge(&prefix)
            })
            .count();
        let vocabulary_reads = VOCABULARY_RESOLVE_READS * source_keystrokes;
        let promotion_reads = if state.last_draw_promoted() {
            PROMOTION_READS
        } else {
            0
        };
        let newborn_reads = if state.last_keystroke_created_its_target() {
            NEWBORN_FIRST_WRITE_READS
        } else {
            0
        };
        ExpectedSql {
            reads: REACTIVE_BASE + 2 * chars + vocabulary_reads + promotion_reads + newborn_reads,
            // A source-channel keystroke lands TWO columns (content and
            // task_state) where a content keystroke lands one. Charged for
            // every keystroke the channel admits — an OVER-approximation,
            // because the task_state write is skipped while the block carries
            // no keyword to clear; over-charging only loosens a ceiling, and
            // the shape (linear in the keyword-headed prefix) is the point.
            // Plus one `watch_context` delete per keystroke: the render
            // re-opens about one watch per keystroke and every ended watch
            // owes its membership row a delete (D168.b).
            writes: chars
                + if state.content_writes_reach_sql() {
                    2 * chars + source_keystrokes
                } else {
                    chars + source_keystrokes
                },
            ddl: 0,
            tolerance: 5,
        }
    }
}
#[cfg(test)]
mod slot_typing_tests {
    use std::collections::BTreeSet;

    use holon_org_format::OrgDocumentExt;
    use holon_pbt_core::capabilities::RefBlockTree;
    use holon_pbt_core::capabilities::RefDocumentsMut;
    use holon_pbt_core::capabilities::RefFocusMut;
    use holon_pbt_core::capabilities::RefSqlCardinality;
    use proptest::prelude::*;

    use super::*;
    use crate::pbt::composed::wide_e2e::wide_e2e_ref_for;
    use crate::pbt::generators::TodoKeywordSet;
    use crate::pbt::generators::todo_keyword_set_strategy;
    use crate::pbt::generators::typing_text_strategy;
    use crate::pbt::reference_state::ReferenceState;

    /// A text to type, with its state word named by position in the page's
    /// declared vocabulary so the word is read from the page, not from here.
    #[derive(Debug, Clone)]
    enum Typed {
        Free(String),
        StateWord { index: usize, tail: String },
    }

    fn typed_strategy() -> impl Strategy<Value = Typed> {
        let tail = prop_oneof![
            Just(String::new()),
            Just(" ".to_string()),
            "[a-z]{1,5}".prop_map(|w| format!(" {w}")),
        ];
        prop_oneof![
            2 => typing_text_strategy().prop_map(Typed::Free),
            3 => (any::<usize>(), tail).prop_map(|(index, tail)| Typed::StateWord { index, tail }),
        ]
    }

    /// A fresh reference with the caret on the creation slot of an empty page
    /// that declares `keywords`, or no `#+TODO:` line when `None`.
    fn seated_on_empty_page(keywords: &Option<TodoKeywordSet>) -> (ReferenceState, EntityUri) {
        let wiring = serde_json::from_str(
            r#"{"storage_adapters": ["Turso"], "sync_adapters": [], "actors": ["UI"]}"#,
        )
        .expect("a valid wiring manifest");
        let mut state = wide_e2e_ref_for(&wiring);
        let before: BTreeSet<EntityUri> = state.domain.block_state.blocks.keys().cloned().collect();
        state.insert_document("typed_slot.org");
        let page = state
            .domain
            .block_state
            .blocks
            .keys()
            .find(|id| !before.contains(*id))
            .cloned()
            .expect("insert_document adds the page block");
        if let Some(declared) = keywords {
            state
                .domain
                .block_state
                .blocks
                .get_mut(&page)
                .expect("the page just inserted")
                .set_todo_keywords(Some(declared.0.clone()));
        }
        state.ui.tab.focused_block = Some(state.caret_seat_for_navigation(&page));
        assert!(caret_creation_slot_parent(&state).is_some());
        (state, page)
    }

    fn resolve(
        typed: &Typed,
        state: &ReferenceState,
        page: &EntityUri,
    ) -> (String, Option<String>) {
        match typed {
            Typed::Free(text) => (text.clone(), None),
            Typed::StateWord { index, tail } => {
                let words = state.block_task_vocabulary(page).all_keywords();
                let word = words[index % words.len()].clone();
                (format!("{word}{tail}"), Some(word))
            }
        }
    }

    /// The newborn's stored text, task state and marks.
    fn newborn(state: &ReferenceState, page: &EntityUri) -> (String, Option<String>, String) {
        let children = state.sorted_children_of(page);
        assert_eq!(children.len(), 1, "the slot births exactly one block");
        let block = &children[0];
        (
            block.content.clone(),
            state.block_task_state(&block.id).filter(|k| !k.is_empty()),
            format!("{:?}", block.marks),
        )
    }

    proptest! {
        /// Typing a text into the slot in one draw leaves the block that typing
        /// its first letter into the slot, then the rest into the newborn's
        /// editor, leaves: the first keystroke births the block and every
        /// keystroke commits as ordinary typing.
        #[test]
        fn slot_typing_equals_a_birth_by_the_first_letter_then_ordinary_typing(
            keywords in proptest::option::of(todo_keyword_set_strategy()),
            typed in typed_strategy(),
        ) {
            let (mut whole, page) = seated_on_empty_page(&keywords);
            let (text, _) = resolve(&typed, &whole, &page);
            type_chars_apply_to_ref(&text, &mut whole);

            let (mut split, _) = seated_on_empty_page(&keywords);
            let mut chars = text.chars();
            let first = chars.next().expect("typed texts are never empty").to_string();
            let rest: String = chars.collect();
            type_chars_apply_to_ref(&first, &mut split);
            if !rest.is_empty() {
                let id = split.sorted_children_of(&page)[0].id.clone();
                let surface = split.editor_surface_text(&id);
                let caret = surface.len();
                split.open_active_editor(id, surface, caret);
                type_chars_apply_to_ref(&rest, &mut split);
            }

            prop_assert_eq!(newborn(&whole, &page), newborn(&split, &page), "text {:?}", text);
        }

        /// A state word of the page, then a space and a word, typed into the
        /// slot, is the task state and leaves the word as the text.
        #[test]
        fn a_state_word_typed_into_the_slot_becomes_the_task_state(
            keywords in proptest::option::of(todo_keyword_set_strategy()),
            index in any::<usize>(),
            word in "[a-z]{1,5}",
        ) {
            let (mut state, page) = seated_on_empty_page(&keywords);
            let typed = Typed::StateWord { index, tail: format!(" {word}") };
            let (text, state_word) = resolve(&typed, &state, &page);
            type_chars_apply_to_ref(&text, &mut state);
            let (content, task_state, _) = newborn(&state, &page);
            prop_assert_eq!(task_state, state_word, "text {:?}", text);
            prop_assert_eq!(content, word);
            prop_assert!(state.last_draw_promoted(), "a promoting slot draw is charged as one");
            prop_assert!(
                state.last_keystroke_created_its_target(),
                "a slot draw is charged the newborn's first write"
            );
            prop_assert!(
                state.active_editor_block().is_none(),
                "the slot birth leaves no ref editor open"
            );
        }
    }

    const LEGS: [&str; 3] = [
        r#"{"storage_adapters": ["Loro", "Org", "Turso"], "sync_adapters": [], "actors": ["UI"]}"#,
        r#"{"storage_adapters": ["Loro", "Org", "Turso"], "sync_adapters": [], "actors": ["UI"], "editor_leg": "Dispatch"}"#,
        r#"{"storage_adapters": ["Turso"], "sync_adapters": [], "actors": ["UI"]}"#,
    ];

    /// Whether the slot typing counts as an undoable step of its transition;
    /// then, after one undo, whether the step before it stands and how many
    /// blocks the typed page has.
    fn one_undo_after_slot_typing(leg: &str, text: &str) -> (bool, bool, usize) {
        let mut state = wide_e2e_ref_for(&serde_json::from_str(leg).expect("a valid wiring"));
        let page_of = |state: &mut ReferenceState, name: &str| {
            let before: BTreeSet<EntityUri> =
                state.domain.block_state.blocks.keys().cloned().collect();
            state.insert_document(name);
            let blocks = &state.domain.block_state.blocks;
            blocks
                .keys()
                .find(|id| !before.contains(*id))
                .cloned()
                .expect("a page")
        };
        let other = page_of(&mut state, "earlier.org");
        let page = page_of(&mut state, "typed_slot.org");
        let earlier = EntityUri::block("earlier-step");
        state.create_block_under_with_id(&other, "earlier", earlier.clone());
        state.ui.tab.focused_block = Some(state.caret_seat_for_navigation(&page));
        type_chars_apply_to_ref(text, &mut state);
        state.end_transition("TypeChars");
        let undoable = state.undo_pushed_by_last_transition();
        state.undo_last_and_reset_cursors();
        (
            undoable,
            state.domain.block_state.blocks.contains_key(&earlier),
            state.sorted_children_of(&page).len(),
        )
    }

    #[test]
    fn one_undo_after_slot_typing_leaves_the_earlier_step_fixed() {
        for leg in LEGS {
            assert_eq!(
                one_undo_after_slot_typing(leg, "ab"),
                (true, true, 1),
                "leg {leg}"
            );
        }
    }

    proptest! {
        /// One undo after typing into the slot takes back typed text only:
        /// the step before the gesture and the newborn stand.
        #[test]
        fn one_undo_after_slot_typing_leaves_the_earlier_step(
            leg in proptest::sample::select(LEGS.to_vec()),
            text in typing_text_strategy().prop_filter("prints", |t| !t.trim().is_empty()),
        ) {
            let outcome = one_undo_after_slot_typing(leg, &text);
            prop_assert_eq!(outcome, (true, true, 1), "leg {} text {:?}", leg, text);
        }
    }
}
