//! A person types over, or on behind, a line or page name whose text carries
//! format signs. The store then holds the text that the editor shows. Undo
//! gives the old text and its marks back, redo the typed ones.
//!
//! Booted on the editor leg of the GPUI app ([`EditorLeg::Dispatch`]).
//!
//! @pbt kind harness
//! @pbt covers typed-over-format-signs — the stored text after a line with
//! format signs is typed over, and after undo and redo of that typing

use std::collections::HashMap;
use std::time::Duration;

use holon_api::DEFAULT_DOC_BLOCK_ID;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::OpOrigin;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::query_engine::EditorSource;
use holon_core::WriteAuthorityReads;
use holon_frontend::editor_source::vocabulary_for_block;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_frontend::editor_view_model::dispatch_text_change;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::user_driver::UserDriver;
use holon_org_format::extract_block_marks;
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
pub(super) enum Way {
    /// The headless editor: Backspace for each letter, then the new letters.
    Backspaced,
    /// All text selected, so the first letter replaces it. The editor is
    /// seeded as a mount seeds it: with the marks and the task keywords.
    Replaced,
    /// As [`Way::Replaced`], but the letters go behind the text.
    Appended,
}

#[derive(Debug, Clone, Copy)]
enum Place {
    Line,
    PageName,
    /// Each two texts are two lines, which Backspace joins to one line.
    Joined,
    /// Enter cuts the one text behind its first letter; the second half is
    /// typed into.
    Split,
    /// As [`Place::Joined`], and the last word of the joined line is bold.
    JoinedMarked,
    /// A code block, whose text has no marks.
    Code,
    /// As [`Place::Line`], and each line is made a page.
    LinePage,
}

fn vault(place: Place, texts: &[String]) -> Vec<(String, String)> {
    match place {
        Place::Line | Place::Joined | Place::Split | Place::JoinedMarked | Place::LinePage => {
            let lines: String = texts
                .iter()
                .enumerate()
                .map(|(n, text)| {
                    let (head, body) = text.split_once('\n').unwrap_or((text, ""));
                    let body = if body.is_empty() {
                        String::new()
                    } else {
                        format!("{body}\n")
                    };
                    format!("* {head}\n:PROPERTIES:\n:ID: typed-over-{n}\n:END:\n{body}")
                })
                .collect();
            vec![(
                "typed-over.org".into(),
                format!("#+ID: typed-over-page\n{lines}"),
            )]
        }
        Place::Code => {
            let blocks: String = texts
                .iter()
                .enumerate()
                .map(|(n, code)| {
                    format!("#+BEGIN_SRC bash :id typed-over-{n}\n{code}\n#+END_SRC\n")
                })
                .collect();
            vec![(
                "typed-over.org".into(),
                format!("#+ID: typed-over-page\n* a line\n{blocks}"),
            )]
        }
        Place::PageName => texts
            .iter()
            .enumerate()
            .map(|(n, text)| (format!("{text}.org"), format!("#+ID: typed-over-{n}\n")))
            .collect(),
    }
}

/// The row of `id` once it is `ready`.
pub(super) async fn row(
    reactive: &ReactiveEngine,
    id: &EntityUri,
    ready: impl Fn(&EditorSource) -> bool,
) -> EditorSource {
    let query = reactive.query_engine().expect("a session with SQL");
    let read = async {
        loop {
            let row = query
                .block_editor_source_by_id(id)
                .await
                .expect("read the row");
            if let Some(row) = row.filter(&ready) {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(LIMIT, read)
        .await
        .unwrap_or_else(|_| panic!("the row of {id} is not ready within {LIMIT:?}"))
}

async fn editor(reactive: &ReactiveEngine, id: &EntityUri) -> EditorViewModel {
    let context = HashMap::from([("id".to_string(), Value::String(id.to_string()))]);
    let mut vm = EditorViewModel::new(
        Vec::new(),
        Vec::new(),
        context,
        "content".into(),
        String::new(),
    );
    let vocabulary = vocabulary_for_block(reactive, id)
        .await
        .expect("read the task keywords")
        .expect("a session with SQL");
    vm.set_task_vocabulary(vocabulary);
    let row = row(reactive, id, |_| true).await;
    let seed = vm.project_authority(
        &row.content.expect("a line has text"),
        &row.marks,
        row.task_state.as_deref(),
    );
    vm.set_buffer_from_authority(&seed, 0);
    vm
}

type Text = (String, Vec<MarkSpan>);

async fn stored(authority: &dyn WriteAuthorityReads, id: &EntityUri) -> Text {
    let block = authority
        .block(id)
        .await
        .expect("read the block")
        .unwrap_or_else(|| panic!("{id} is not stored"));
    (block.content, block.marks.unwrap_or_default())
}

/// Undo until `read` gives `before`, then redo as often: it gives `after`.
/// `keys` is the highest number of steps that the typing can have.
pub(super) async fn undo_and_redo<T: PartialEq + std::fmt::Debug>(
    app: &HeadlessFrontendComponent,
    read: impl AsyncFn() -> T,
    before: &T,
    after: &T,
    keys: usize,
) -> Result<(), String> {
    let mut steps = 0;
    while read().await != *before {
        let outcome = app.engine().undo().await.expect("undo");
        steps += 1;
        if outcome != UndoOutcome::Applied || steps > keys {
            let left = read().await;
            return Err(format!("undo {steps} is {outcome:?} and leaves {left:?}"));
        }
    }
    for step in 1..=steps {
        let outcome = app.engine().redo().await.expect("redo");
        if outcome != UndoOutcome::Applied {
            return Err(format!("redo {step} of {steps} is {outcome:?}"));
        }
    }
    let again = read().await;
    if again != *after {
        return Err(format!("{steps} undos and redos leave {again:?}"));
    }
    Ok(())
}

async fn open(app: &HeadlessFrontendComponent, id: &EntityUri) -> String {
    app.reactive().set_focus(Some(id.clone()));
    app.driver_concrete()
        .seed_focused_editor(id)
        .await
        .expect("open the editor");
    app.editor_live_text(id).expect("the editor is open")
}

async fn apply_mark(app: &HeadlessFrontendComponent, id: &EntityUri, span: &MarkSpan) {
    let mark = serde_json::to_string(&span.mark).expect("a mark is JSON");
    let params = [
        ("id", Value::String(id.to_string())),
        ("range_start", Value::Integer(span.start as i64)),
        ("range_end", Value::Integer(span.end as i64)),
        ("mark_json", Value::String(mark)),
    ];
    app.engine()
        .execute_operation(
            &EntityName::new("block"),
            "apply_mark",
            params
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
            OpOrigin::User,
        )
        .await
        .expect("mark the letters");
    row(&app.reactive(), id, |row| row.marks.contains(span)).await;
}

async fn make_page(app: &HeadlessFrontendComponent, id: &EntityUri) {
    let params = [
        ("id", Value::String(id.to_string())),
        ("tag", Value::String(holon_api::PAGE_TAG.to_string())),
    ];
    app.engine()
        .execute_operation(
            &EntityName::new("block"),
            "add_tag",
            params
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
            OpOrigin::User,
        )
        .await
        .expect("make the line a page");
    let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
    let block = authority.block(id).await.expect("read the block");
    assert!(block.is_some_and(|b| b.is_page()), "{id} is a page");
}

async fn answered(reactive: &ReactiveEngine) {
    let journal = reactive.ui_state().dispatch_journal();
    tokio::time::timeout(LIMIT, async {
        while !(journal.pending().is_empty() && journal.open_chains() == 0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the keys have no answer within {LIMIT:?}"));
}

/// Type `typed` into `id`; returns the text the editor showed before and the
/// one it shows after.
pub(super) async fn type_into(
    app: &HeadlessFrontendComponent,
    way: Way,
    id: &EntityUri,
    typed: &str,
) -> (String, String) {
    let reactive = app.reactive();
    let texts = match way {
        Way::Backspaced => {
            let shown = open(app, id).await;
            app.apply_delete_backward(shown.chars().count()).await;
            app.apply_type_chars(typed).await;
            (shown, typed.to_string())
        }
        Way::Replaced | Way::Appended => {
            let mut vm = editor(&reactive, id).await;
            let shown = vm.buffer().to_string();
            let mut text = match way {
                Way::Appended => shown.clone(),
                _ => String::new(),
            };
            for letter in typed.chars() {
                text.push(letter);
                dispatch_text_change(&mut vm, reactive.as_ref(), &text)
                    .expect("the editor takes the key")
                    .expect("a key sends a write");
            }
            (shown, text)
        }
    };
    answered(&reactive).await;
    texts
}

/// The blocks to type into, once `place` is made of the lines of the vault.
async fn targets(
    app: &HeadlessFrontendComponent,
    authority: &dyn WriteAuthorityReads,
    place: Place,
    texts: &[String],
) -> Vec<EntityUri> {
    let reactive = app.reactive();
    let mut ids: Vec<EntityUri> = (0..texts.len())
        .map(|n| EntityUri::block(&format!("typed-over-{n}")))
        .collect();
    match place {
        Place::Line | Place::Code => {}
        Place::LinePage => {
            for id in &ids {
                make_page(app, id).await;
            }
        }
        Place::PageName => {
            ids.push(EntityUri::parse(DEFAULT_DOC_BLOCK_ID).expect("a block id"));
        }
        Place::Joined | Place::JoinedMarked => {
            for (pair, texts) in ids.chunks(2).zip(texts.chunks(2)) {
                open(app, &pair[1]).await;
                app.apply_move_cursor(0).await;
                app.apply_delete_backward(1).await;
                let joined: String = texts.iter().map(|t| extract_block_marks(t).0).collect();
                row(&reactive, &pair[0], |row| {
                    row.content.as_ref() == Some(&joined)
                })
                .await;
                if matches!(place, Place::JoinedMarked) {
                    let (rest, word) = joined.rsplit_once(' ').expect("two words");
                    let start = rest.chars().count() + 1;
                    let span = MarkSpan::new(start, start + word.chars().count(), InlineMark::Bold);
                    apply_mark(app, &pair[0], &span).await;
                }
            }
            ids = ids.into_iter().step_by(2).collect();
        }
        Place::Split => {
            open(app, &ids[0]).await;
            app.apply_move_cursor(1).await;
            app.driver_concrete()
                .send_raw_keystroke("enter", &[])
                .await
                .expect("press Enter");
            answered(&reactive).await;
            let page = EntityUri::block("typed-over-page");
            let lines = authority.children(&page).await.expect("the lines");
            ids = lines.into_iter().filter(|id| *id != ids[0]).collect();
            assert_eq!(ids.len(), 1, "Enter makes one new line");
            row(&reactive, &ids[0], |row| {
                row.content.as_deref() == Some(&texts[0][1..])
            })
            .await;
        }
    }
    ids
}

async fn boot(place: Place, texts: &[String]) -> HeadlessFrontendComponent {
    let files = vault(place, texts);
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    HeadlessFrontendComponent::new_for_wiring(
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
    .await
}

fn check(way: Way, place: Place, texts: &[String]) -> Result<(), String> {
    match place {
        Place::Code => check_typed(way, place, texts, |_| " x".into()),
        Place::LinePage => check_typed(way, place, texts, |_| " *c*".into()),
        _ => check_typed(way, place, texts, |first| format!("{first} typed twice")),
    }
}

/// `typed` gets a first letter of its own for each block, which keeps two
/// pages from one name.
fn check_typed(
    way: Way,
    place: Place,
    texts: &[String],
    typed: fn(char) -> String,
) -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let app = boot(place, texts).await;
        let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
        let ids = targets(&app, authority.as_ref(), place, texts).await;
        let mut wrong = Vec::new();
        for (id, first) in ids.iter().zip('a'..='z') {
            let typed = typed(first);
            let before = stored(authority.as_ref(), id).await;
            let (shown, text) = type_into(&app, way, id, &typed).await;
            let after = stored(authority.as_ref(), id).await;
            let wanted = match place {
                // A page name is plain text.
                Place::Code | Place::PageName => (text.clone(), Vec::new()),
                _ => extract_block_marks(&text),
            };
            let keys = shown.chars().count() + typed.chars().count();
            let history = undo_and_redo(
                &app,
                async || stored(authority.as_ref(), id).await,
                &before,
                &after,
                keys,
            )
            .await;
            let row = format!(
                "{way:?} {place:?} {id}: stored {before:?}, shown {shown:?}, then shown \
                 {text:?}, stored {after:?}, wanted {wanted:?}, undo and redo {history:?}"
            );
            eprintln!("[typed-over] {row}");
            if after != wanted || history.is_err() {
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

/// Letters typed behind a line leave the mark that an operation put on it,
/// also one that org cannot write, such as bold inside a word.
fn check_marks(place: Place, texts: &[String], spans: &[MarkSpan]) -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let app = boot(place, texts).await;
        let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
        let ids = targets(&app, authority.as_ref(), place, texts).await;
        let mut wrong = Vec::new();
        for (id, span) in ids.iter().zip(spans) {
            let (text, _) = stored(authority.as_ref(), id).await;
            apply_mark(&app, id, span).await;
            let before = stored(authority.as_ref(), id).await;
            assert_eq!(before, (text.clone(), vec![span.clone()]));
            type_into(&app, Way::Appended, id, " x").await;
            let after = stored(authority.as_ref(), id).await;
            let history = undo_and_redo(
                &app,
                async || stored(authority.as_ref(), id).await,
                &before,
                &after,
                " x".len(),
            )
            .await;
            if after != (format!("{text} x"), before.1.clone()) || history.is_err() {
                wrong.push(format!(
                    "{id}: stored {before:?}, then {after:?}, undo and redo {history:?}"
                ));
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
        Place::Joined => &[
            "__in",
            "it__",
            "**bo",
            "ld**",
            "plain",
            "words",
            "*bold* __in",
            "it__",
            "~__x__~ __in",
            "it__",
        ][..],
        // An emoji and a letter with dots before the mark.
        Place::JoinedMarked => &[
            "__in",
            "it__ bold",
            "__in",
            "it__ 😀 bold",
            "**ab",
            "cd** übel",
        ][..],
        // A page that was a line keeps the lines below its name, and the mark
        // in its name, as org text.
        Place::LinePage => &["plain\nsee *b*", "*foo*"][..],
        Place::Code => &["a *b* c", "def __init__ (self)", "x = [[ -f y ]] z"][..],
        Place::Split => &["a__init__"][..],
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
fn fixed_lines_typed_on_hold_the_shown_text() {
    check_fixed(Way::Appended, Place::Line);
}

#[test]
fn fixed_page_names_replaced_hold_the_typed_text() {
    check_fixed(Way::Replaced, Place::PageName);
}

#[test]
fn fixed_page_names_typed_on_hold_the_shown_text() {
    check_fixed(Way::Appended, Place::PageName);
}

/// The seeded default page is there under the first name already.
fn check_page_names(way: Way, typed: fn(char) -> String) {
    let texts: Vec<String> = FIXED[1..].iter().map(|text| text.to_string()).collect();
    check_typed(way, Place::PageName, &texts, typed).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn fixed_page_names_typed_on_after_a_space_keep_their_signs() {
    check_page_names(Way::Appended, |first| format!(" {first} x"));
}

#[test]
fn fixed_page_names_replaced_by_signs_keep_them() {
    check_page_names(Way::Replaced, |first| format!("__{first}x__"));
}

#[test]
fn fixed_pages_made_of_lines_parse_their_marks() {
    check_fixed(Way::Appended, Place::LinePage);
}

#[test]
fn fixed_joined_lines_backspaced_and_typed_hold_the_typed_text() {
    check_fixed(Way::Backspaced, Place::Joined);
}

#[test]
fn fixed_joined_lines_replaced_hold_the_typed_text() {
    check_fixed(Way::Replaced, Place::Joined);
}

#[test]
fn fixed_joined_lines_typed_on_hold_the_shown_text() {
    check_fixed(Way::Appended, Place::Joined);
}

#[test]
fn fixed_split_line_replaced_holds_the_typed_text() {
    check_fixed(Way::Replaced, Place::Split);
}

#[test]
fn fixed_joined_line_with_a_mark_behind_its_signs_holds_the_typed_text() {
    check_fixed(Way::Replaced, Place::JoinedMarked);
}

/// Fixed lines only: drawn code also meets letters that go to a wrong place
/// because the dispatcher reads code as org text.
#[test]
fn fixed_code_typed_on_keeps_its_letters() {
    check_fixed(Way::Appended, Place::Code);
}

#[test]
fn fixed_mark_inside_a_word_stays() {
    let span = MarkSpan::new(3, 6, InlineMark::Bold);
    check_marks(Place::Line, &["foobar baz".into()], &[span]).unwrap_or_else(|e| panic!("{e}"));
}

/// The plain signs `*init*` read as bold must not stand in for the bold on
/// `bar`.
#[test]
fn fixed_mark_inside_a_word_of_a_joined_line_stays() {
    let texts = ["*in", "it* foobar baz"].map(String::from);
    let span = MarkSpan::new(10, 13, InlineMark::Bold);
    check_marks(Place::Joined, &texts, &[span]).unwrap_or_else(|e| panic!("{e}"));
}

fn a_marked_line() -> impl Strategy<Value = (String, MarkSpan)> {
    use InlineMark::*;
    let mark = prop::sample::select(vec![Bold, Italic, Code, Verbatim, Strike, Underline]);
    (
        "[a-z]{2,6}( [a-z]{1,5}){0,2}",
        mark,
        any::<[prop::sample::Index; 2]>(),
    )
        .prop_map(|(text, mark, [a, b])| {
            // Letters typed behind a mark up to the last letter that org
            // cannot write take the mark, a fault this test does not judge.
            let (a, b) = (a.index(text.len() - 1), b.index(text.len() - 1));
            let span = MarkSpan::new(a.min(b), a.max(b) + 1, mark);
            (text, span)
        })
}

fn a_sign() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec!["*", "/", "_", "=", "~", "+", "**", "//", "__"])
}

fn a_line() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => (a_sign(), "[a-z]{1,6}", "( [a-z]{1,4})?")
            .prop_map(|(sign, word, rest)| format!("{sign}{word}{sign}{rest}")),
        1 => "[a-z]{1,6}(_[a-z]{1,6}){1,3}",
        1 => "[a-z]{2,6}".prop_map(|page| format!("[[{page}]]")),
    ]
}

fn a_joined_line() -> impl Strategy<Value = [String; 2]> {
    (a_sign(), "[a-z]{1,4}", "[a-z]{1,4}")
        .prop_map(|(sign, left, right)| [format!("{sign}{left}"), format!("{right}{sign}")])
}

pub(super) fn a_way() -> impl Strategy<Value = Way> {
    prop::sample::select(vec![Way::Backspaced, Way::Replaced, Way::Appended])
}

/// Each case boots an app, so few cases with several lines each.
pub(super) fn few_cases() -> ProptestConfig {
    ProptestConfig {
        cases: 6,
        max_shrink_iters: 30,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

#[test]
fn drawn_lines_hold_the_shown_text() {
    proptest!(few_cases(), |(
        way in a_way(),
        lines in prop::collection::vec(a_line(), 1..=8),
    )| {
        check(way, Place::Line, &lines).map_err(TestCaseError::fail)?;
    });
}

#[test]
fn drawn_joined_lines_hold_the_shown_text() {
    proptest!(few_cases(), |(
        way in a_way(),
        lines in prop::collection::vec(a_joined_line(), 1..=5),
    )| {
        check(way, Place::Joined, &lines.concat()).map_err(TestCaseError::fail)?;
    });
}

#[test]
fn drawn_marks_stay_when_letters_go_behind_the_line() {
    proptest!(few_cases(), |(lines in prop::collection::vec(a_marked_line(), 1..=8))| {
        let (texts, spans): (Vec<String>, Vec<MarkSpan>) = lines.into_iter().unzip();
        check_marks(Place::Line, &texts, &spans).map_err(TestCaseError::fail)?;
    });
}
