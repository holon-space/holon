//! The keystone's static examples: fixed `(wiring, transitions)` cases the
//! keystone runs through the same properties before its random draws.
//!
//! Unlike a hand-authored replay, a static example passes through the
//! generator's filter: a transition the reference machine's preconditions
//! reject is dropped, exactly as the random draw never offers it. So a case can
//! pin a sequence the model once admitted wrongly, and stays a meaningful case
//! once the model refuses it.

use holon_pbt_core::BootFault;
use holon_pbt_core::TransitionRef;
use holon_pbt_core::capabilities::RefReadOnlyHomes;
use holon_pbt_core::wiring::Wiring;
use proptest_state_machine::ReferenceStateMachine;

use crate::pbt::composed::boot_fault::model_boot_fault;
use crate::pbt::composed::wide_e2e::WideE2EMachine;
use crate::pbt::composed::wide_e2e::wide_e2e_ref_for;
use crate::pbt::reference_state::ReferenceState;
use crate::pbt::transitions::E2ETransition;

pub struct StaticExample {
    pub name: &'static str,
    pub initial_state: ReferenceState,
    /// What the generator admits of the example, applied in order.
    pub transitions: Vec<E2ETransition>,
}

const RECIPE_PAGE: &str = r#"{"NavigateFocus": {"region": "main", "block_id": "block:7abb2e4d-fbd6-ec0a-7f7c-00d2ff055d8b"}}"#;
const BREAK_RECIPE: &str = r#"{"BreakIngestedRecipe": {"file": "Grüne Keystone-Soße.cook"}}"#;
const DELETE_RECIPE: &str = r#"{"DeleteRefusedRecipe": {"file": "Grüne Keystone-Soße.cook"}}"#;

/// Every static example, in run order.
pub fn keystone_static_examples() -> Vec<StaticExample> {
    let sql_only: Wiring = serde_json::from_str(
        r#"{"storage_adapters": ["Turso"], "sync_adapters": [], "actors": []}"#,
    )
    .expect("a valid wiring manifest");
    let every_write_leg: Wiring = serde_json::from_str(
        r#"{"storage_adapters": ["Loro", "Org", "Markdown", "Turso"], "sync_adapters": ["Todoist"], "actors": ["MCPServer", "ActionEngine"]}"#,
    )
    .expect("a valid wiring manifest");
    let org_and_turso: Wiring = serde_json::from_str(
        r#"{"storage_adapters": ["Org", "Turso"], "sync_adapters": [], "actors": ["MCPServer", "ActionEngine"]}"#,
    )
    .expect("a valid wiring manifest");
    let mut examples = vec![
        // Go Home from a focused page lands on the page `:home:` names.
        example(
            "go-home-from-a-page-shows-the-home-page",
            &sql_only,
            &[RECIPE_PAGE, r#"{"NavigateHome": {"region": "main"}}"#],
        ),
        // Go Home follows a changed setting to the new page.
        example(
            "go-home-after-changing-the-home-setting-shows-the-new-page",
            &sql_only,
            &[
                r#"{"SetHome": {"home": "7abb2e4d-fbd6-ec0a-7f7c-00d2ff055d8b"}}"#,
                r#"{"NavigateHome": {"region": "main"}}"#,
            ],
        ),
        // A dangling or removed setting raises `home-not-set`; no fallback
        // page.
        example(
            "go-home-with-a-dangling-home-setting-raises-home-not-set",
            &sql_only,
            &[
                RECIPE_PAGE,
                r#"{"SetHome": {"home": "no-such-home-page"}}"#,
                r#"{"NavigateHome": {"region": "main"}}"#,
            ],
        ),
        example(
            "go-home-without-a-home-setting-raises-home-not-set",
            &sql_only,
            &[
                r#"{"SetHome": {"home": null}}"#,
                r#"{"NavigateHome": {"region": "main"}}"#,
                r#"{"SetHome": {"home": "journals"}}"#,
                r#"{"NavigateHome": {"region": "main"}}"#,
            ],
        ),
        // The write tier refuses a split of a read-only recipe step, so the
        // deleted file's document must hold only what the file declared.
        example(
            "a-split-read-only-step-leaves-the-deleted-recipe-nothing-undeclared",
            &sql_only,
            &[
                RECIPE_PAGE,
                r#"{"SplitBlock": {"block_id": "block:Gr%C3%BCne%20Keystone-So%C3%9Fe.cook::b::0", "position": 23}}"#,
                BREAK_RECIPE,
                DELETE_RECIPE,
            ],
        ),
        // The same for a create under the read-only recipe page.
        example(
            "a-create-under-the-read-only-page-leaves-the-deleted-recipe-nothing-undeclared",
            &sql_only,
            &[
                RECIPE_PAGE,
                r#"{"CreateBlockUnderFocus": {"content": "probe", "id": "block:gen-under-recipe"}}"#,
                BREAK_RECIPE,
                DELETE_RECIPE,
            ],
        ),
        // The deleted recipe page is focused while every write leg runs, so its
        // block departures reach the file controller in several feed batches.
        example(
            "deleting-the-focused-recipe-page-stays-within-its-read-budget",
            &every_write_leg,
            &[RECIPE_PAGE, BREAK_RECIPE, DELETE_RECIPE],
        ),
        example(
            "a-restart-after-deleting-the-recipe-stays-within-its-read-budget",
            &every_write_leg,
            &[
                RECIPE_PAGE,
                BREAK_RECIPE,
                DELETE_RECIPE,
                r#"{"SimulateRestart": null}"#,
            ],
        ),
        // A split at position 0 of a first child puts the empty block above
        // it, in the store and in the shape gate's simulation alike.
        example(
            "a-split-at-the-start-of-a-first-option-puts-the-empty-block-above",
            &org_and_turso,
            &[
                r#"{"NavigateFocus": {"region": "main", "block_id": "block:decision-page"}}"#,
                r#"{"SplitBlock": {"block_id": "block:kd-1-a", "position": 0}}"#,
            ],
        ),
    ];
    examples.extend(outside_edit_of_another_line_of_an_unsaved_block());
    examples.extend(enter_on_every_read_only_step());
    examples.extend(instantiate_under_every_read_only_home());
    examples.push(back_after_a_start_without_a_vault());
    examples
}

/// In Loro mode: the user edits the body line of a block
/// while its write-back is held, then an outside editor retitles the same
/// block's headline in the file. The block must hold both edits.
fn outside_edit_of_another_line_of_an_unsaved_block() -> Vec<StaticExample> {
    use holon_api::EntityUri;
    use holon_pbt_core::types::ExternalFileEdit;
    use holon_pbt_core::types::Mutation;
    use holon_pbt_core::types::MutationEvent;
    use holon_pbt_core::types::MutationSource;

    use crate::pbt::composed::wide_e2e::page_root;
    use crate::pbt::transitions::*;

    let doc = page_root();
    let block = EntityUri::block("outside-edit-probe");
    let title = "probe";
    let steps = [
        E2ETransition::ApplyMutation(ApplyMutation {
            event: MutationEvent {
                source: MutationSource::External,
                mutation: Mutation::Create {
                    id: block.clone(),
                    parent_id: doc.clone(),
                    fields: [
                        (
                            "content".to_string(),
                            holon_api::Value::String(format!("{title}\nbodyline")),
                        ),
                        (
                            "content_type".to_string(),
                            holon_api::ContentType::Text.into(),
                        ),
                    ]
                    .into(),
                },
            },
        }),
        E2ETransition::ArmWriteChurn(ArmWriteChurn { doc: doc.clone() }),
        E2ETransition::FocusEditableText(FocusEditableText {
            block_id: block.clone(),
        }),
        E2ETransition::TypeChars(TypeChars {
            text: "inapp".to_string(),
        }),
        E2ETransition::PressKey(PressKey {
            chord: serde_json::from_str(r#"["escape"]"#).expect("a key chord"),
        }),
        E2ETransition::ExternalLineEdit(ExternalLineEdit {
            doc: doc.clone(),
            edit: ExternalFileEdit::EditLine {
                block: block.clone(),
                disk_text: title.to_string(),
                text: format!("{title} outside"),
            },
        }),
    ]
    .map(|t| serde_json::to_string(&t).expect("a transition serializes"));
    let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
    // shortcut: Loro mode only; SqlOnly lacks `SutLoro`, so `ApplyMutation`
    // cannot seed the two-line block there. Add SqlOnly when it can;
    // `outside_edit_keeps_unsaved_edit` draws both modes.
    [r#"{"storage_adapters": ["Loro", "Org", "Turso"], "sync_adapters": [], "actors": ["UI"]}"#]
        .iter()
        .map(|manifest| {
            let wiring: Wiring = serde_json::from_str(manifest).expect("a valid wiring manifest");
            let example = example(
                "an-outside-edit-of-another-line-keeps-the-unsaved-in-app-edit",
                &wiring,
                &steps,
            );
            assert_eq!(
                example.transitions.len(),
                steps.len(),
                "{manifest} drops a step of the outside-edit example"
            );
            example
        })
        .collect()
}

/// Enter in an editor on each block homed in a read-only file, then the
/// recipe file is retired: the deleted document must hold only what it
/// declared.
fn enter_on_every_read_only_step() -> Vec<StaticExample> {
    let ui: Wiring = serde_json::from_str(
        r#"{"storage_adapters": ["Turso"], "sync_adapters": [], "actors": ["UI"]}"#,
    )
    .expect("a valid wiring manifest");
    wide_e2e_ref_for(&ui)
        .read_only_homed_blocks()
        .into_iter()
        .map(|block| {
            let block = serde_json::to_string(&block).expect("an entity uri serializes");
            let focus = format!(r#"{{"FocusEditableText": {{"block_id": {block}}}}}"#);
            example(
                "enter-on-a-read-only-step-leaves-the-deleted-recipe-nothing-undeclared",
                &ui,
                &[
                    RECIPE_PAGE,
                    &focus,
                    r#"{"PressKey": {"chord": ["enter"]}}"#,
                    BREAK_RECIPE,
                    DELETE_RECIPE,
                ],
            )
        })
        .collect()
}

/// A template instantiated under each block homed in a read-only file, then
/// the recipe file is retired: the deleted document must hold only what it
/// declared.
fn instantiate_under_every_read_only_home() -> Vec<StaticExample> {
    let sql_only: Wiring = serde_json::from_str(
        r#"{"storage_adapters": ["Turso"], "sync_adapters": [], "actors": []}"#,
    )
    .expect("a valid wiring manifest");
    wide_e2e_ref_for(&sql_only)
        .read_only_homed_blocks()
        .into_iter()
        .map(|block| {
            let block = serde_json::to_string(&block).expect("an entity uri serializes");
            let instantiate = format!(
                r#"{{"InstantiateTemplate": {{"parent_id": {block}, "date": "abc", "mood": "def"}}}}"#
            );
            example(
                "a-template-under-a-read-only-step-leaves-the-deleted-recipe-nothing-undeclared",
                &sql_only,
                &[RECIPE_PAGE, &instantiate, BREAK_RECIPE, DELETE_RECIPE],
            )
        })
        .collect()
}

/// The layout of a new vault comes from its `index.org`, and Main shows Home
/// all the same: "back" goes to it.
fn back_after_a_start_without_a_vault() -> StaticExample {
    let wiring: Wiring = serde_json::from_str(
        r#"{"storage_adapters": ["Loro", "Org", "Turso"], "sync_adapters": [], "actors": ["MCPServer"]}"#,
    )
    .expect("a valid wiring manifest");
    let mut state = wide_e2e_ref_for(&wiring);
    model_boot_fault(&mut state, BootFault::MissingVaultDir);
    let back = r#"{"NavigateBack": {"region": "main"}}"#;
    let example = example_from(
        "back-after-a-start-without-a-vault-shows-home",
        state,
        &[back],
    );
    assert_eq!(example.transitions.len(), 1, "the example has its step");
    example
}

fn example(name: &'static str, wiring: &Wiring, transitions: &[&str]) -> StaticExample {
    example_from(name, wide_e2e_ref_for(wiring), transitions)
}

fn example_from(
    name: &'static str,
    initial_state: ReferenceState,
    transitions: &[&str],
) -> StaticExample {
    let mut state = initial_state.clone();
    let mut admitted = Vec::new();
    for json in transitions {
        let transition: E2ETransition = serde_json::from_str(json)
            .unwrap_or_else(|e| panic!("static example {name}: unparsable transition {json}: {e}"));
        if WideE2EMachine::preconditions(&state, &transition) {
            state = WideE2EMachine::apply(state, &transition);
            admitted.push(transition);
        } else {
            eprintln!(
                "[static example] {name}: the generator rejects {json} (wiring and caps admit it: \
                 {}, preconditions: {:?}); dropped",
                crate::pbt::stepper::transition_applicable(&state, &transition),
                transition.preconditions(&state),
            );
        }
    }
    StaticExample {
        name,
        initial_state,
        transitions: admitted,
    }
}
