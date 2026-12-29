//! A person types over a whole line or page name whose text carries format
//! signs. The store then holds the typed text and no letter of the old one.
//!
//! Booted on the editor leg of the GPUI app ([`EditorLeg::Dispatch`]).
//!
//! @pbt kind harness
//! @pbt covers typed-over-format-signs — the stored text after a line with
//! format signs is typed over

use std::collections::HashMap;
use std::time::Duration;

use holon_api::DEFAULT_DOC_BLOCK_ID;
use holon_api::EntityUri;
use holon_api::Value;
use holon_core::WriteAuthorityReads;
use holon_frontend::editor_source::vocabulary_for_block;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_frontend::editor_view_model::dispatch_text_change;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_pbt_core::BootFault;
use holon_pbt_core::EditorLeg;
use holon_pbt_core::capabilities::IntegrationConnectTiming;
use holon_pbt_core::capabilities::SutEditorMirrorRead;
use holon_pbt_core::capabilities::SutEditorMirrorWrite;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::pbt::frontend_slice::components::HeadlessFrontendComponent;
use crate::pbt::frontend_slice::components::keystone_boot_clock;

const LIMIT: Duration = Duration::from_secs(30);
const FIXED: [&str; 4] = ["__default__", "__init__", "**bold**", "plain words"];

#[derive(Debug, Clone, Copy)]
enum Way {
    /// The headless editor: Backspace for each letter, then the new letters.
    Backspaced,
    /// All text selected, so the first letter replaces it. The editor is
    /// seeded as a mount seeds it: with the marks and the task keywords.
    Replaced,
    /// As [`Way::Replaced`], but the editor knows neither marks nor keywords.
    ReplacedInBareEditor,
}

#[derive(Debug, Clone, Copy)]
enum Place {
    Line,
    PageName,
}

fn vault(place: Place, texts: &[String]) -> Vec<(String, String)> {
    match place {
        Place::Line => {
            let lines: String = texts
                .iter()
                .enumerate()
                .map(|(n, text)| format!("* {text}\n:PROPERTIES:\n:ID: typed-over-{n}\n:END:\n"))
                .collect();
            vec![(
                "typed-over.org".into(),
                format!("#+ID: typed-over-page\n{lines}"),
            )]
        }
        Place::PageName => texts
            .iter()
            .enumerate()
            .map(|(n, text)| (format!("{text}.org"), format!("#+ID: typed-over-{n}\n")))
            .collect(),
    }
}

async fn editor(
    reactive: &ReactiveEngine,
    authority: &dyn WriteAuthorityReads,
    way: Way,
    id: &EntityUri,
) -> EditorViewModel {
    let context = HashMap::from([("id".to_string(), Value::String(id.to_string()))]);
    let mut vm = EditorViewModel::new(
        Vec::new(),
        Vec::new(),
        context,
        "content".into(),
        String::new(),
    );
    let seed = match way {
        Way::ReplacedInBareEditor => {
            let content = stored(authority, id).await;
            vm.project_authority(&content, &[], None)
        }
        Way::Replaced => {
            let source = reactive
                .query_engine()
                .expect("a session with SQL")
                .block_editor_source_by_id(id)
                .await
                .expect("read the row")
                .expect("the row is there");
            let vocabulary = vocabulary_for_block(reactive, id)
                .await
                .expect("read the task keywords")
                .expect("a session with SQL");
            vm.set_task_vocabulary(vocabulary);
            vm.project_authority(
                &source.content.expect("a line has text"),
                &source.marks,
                source.task_state.as_deref(),
            )
        }
        Way::Backspaced => unreachable!("the headless editor has its own view model"),
    };
    vm.set_buffer_from_authority(&seed, 0);
    vm
}

async fn stored(authority: &dyn WriteAuthorityReads, id: &EntityUri) -> String {
    authority
        .block(id)
        .await
        .expect("read the block")
        .unwrap_or_else(|| panic!("{id} is not stored"))
        .content
}

/// Type `typed` over the text of `id`; returns the text the editor showed.
async fn type_over(
    app: &HeadlessFrontendComponent,
    authority: &dyn WriteAuthorityReads,
    way: Way,
    id: &EntityUri,
    typed: &str,
) -> String {
    let reactive = app.reactive();
    let shown = match way {
        Way::Backspaced => {
            reactive.set_focus(Some(id.clone()));
            app.driver_concrete()
                .seed_focused_editor(id)
                .await
                .expect("open the editor");
            let shown = app.editor_live_text(id).expect("the editor is open");
            app.apply_delete_backward(shown.chars().count()).await;
            app.apply_type_chars(typed).await;
            shown
        }
        Way::Replaced | Way::ReplacedInBareEditor => {
            let mut vm = editor(&reactive, authority, way, id).await;
            let shown = vm.buffer().to_string();
            for (at, letter) in typed.char_indices() {
                dispatch_text_change(&mut vm, reactive.as_ref(), &typed[..at + letter.len_utf8()])
                    .expect("the editor takes the key")
                    .expect("a key sends a write");
            }
            shown
        }
    };
    let journal = reactive.ui_state().dispatch_journal();
    tokio::time::timeout(LIMIT, async {
        while !(journal.pending().is_empty() && journal.open_chains() == 0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the keys in {id} have no answer within {LIMIT:?}"));
    shown
}

fn check(way: Way, place: Place, texts: &[String]) -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let files = vault(place, texts);
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(name, text)| (name.as_str(), text.as_str()))
            .collect();
        let app = HeadlessFrontendComponent::new_for_wiring(
            &files,
            Duration::from_millis(300),
            true,
            EditorLeg::Dispatch,
            keystone_boot_clock(),
            None,
            IntegrationConnectTiming::Instant,
            &BootFault::None,
            None,
        )
        .await;
        let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
        let mut ids: Vec<EntityUri> = (0..texts.len())
            .map(|n| EntityUri::block(&format!("typed-over-{n}")))
            .collect();
        if matches!(place, Place::PageName) {
            ids.push(EntityUri::parse(DEFAULT_DOC_BLOCK_ID).expect("a block id"));
        }
        let mut wrong = Vec::new();
        for (id, first) in ids.iter().zip('a'..='z') {
            // A first letter of its own keeps two pages from one name.
            let typed = format!("{first} typed twice");
            let before = stored(authority.as_ref(), id).await;
            let shown = type_over(&app, authority.as_ref(), way, id, &typed).await;
            let after = stored(authority.as_ref(), id).await;
            let row = format!(
                "{way:?} {place:?} {id}: stored {before:?}, shown {shown:?}, typed {typed:?}, \
                 then stored {after:?}"
            );
            eprintln!("[typed-over] {row}");
            if after != typed {
                wrong.push(row);
            }
        }
        if wrong.is_empty() {
            Ok(())
        } else {
            Err(format!("{} wrong:\n{}", wrong.len(), wrong.join("\n")))
        }
    })
}

fn check_fixed(way: Way, place: Place) {
    let texts = match place {
        Place::Line => &FIXED[..],
        // The seeded default page is there under this name already.
        Place::PageName => &FIXED[1..],
    };
    let texts: Vec<String> = texts.iter().map(|text| text.to_string()).collect();
    check(way, place, &texts).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn fixed_lines_backspaced_and_typed_hold_the_typed_text() {
    check_fixed(Way::Backspaced, Place::Line);
}

#[test]
fn fixed_lines_replaced_hold_the_typed_text() {
    check_fixed(Way::Replaced, Place::Line);
}

#[test]
fn fixed_lines_replaced_in_a_bare_editor_hold_the_typed_text() {
    check_fixed(Way::ReplacedInBareEditor, Place::Line);
}

#[test]
fn fixed_page_names_replaced_hold_the_typed_text() {
    check_fixed(Way::Replaced, Place::PageName);
}

#[test]
fn fixed_page_names_replaced_in_a_bare_editor_hold_the_typed_text() {
    check_fixed(Way::ReplacedInBareEditor, Place::PageName);
}

fn a_line() -> impl Strategy<Value = String> {
    let signs = prop::sample::select(vec!["*", "/", "_", "=", "~", "+", "**", "//", "__"]);
    prop_oneof![
        4 => (signs, "[a-z]{1,6}", "( [a-z]{1,4})?")
            .prop_map(|(sign, word, rest)| format!("{sign}{word}{sign}{rest}")),
        1 => "[a-z]{1,6}(_[a-z]{1,6}){1,3}",
        1 => "[a-z]{2,6}".prop_map(|page| format!("[[{page}]]")),
    ]
}

/// Each case boots an app, so few cases with several lines each.
#[test]
fn drawn_lines_typed_over_hold_the_typed_text() {
    let config = ProptestConfig {
        cases: 6,
        max_shrink_iters: 30,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(
        way in prop::sample::select(vec![Way::Backspaced, Way::Replaced]),
        lines in prop::collection::vec(a_line(), 1..=8),
    )| {
        check(way, Place::Line, &lines).map_err(TestCaseError::fail)?;
    });
}
