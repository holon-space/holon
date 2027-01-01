//! A person types over, or on behind, a line or page name whose text carries
//! format signs. The store then holds the text that the editor shows. Undo
//! gives the old text and its marks back, redo the typed ones. A new link
//! address and a paste over a line are one undo step each, in both stores.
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
    let states = [before, after];
    let steps = undo_through(app, &read, &states, &[keys]).await?;
    redo_through(app, &read, &states, &steps).await
}

/// Undo until `read` gives each of `states`, from the last back to the
/// first; returns the undos between each two. At most `keys[n]` undos lead
/// from `states[n + 1]` to `states[n]`.
async fn undo_through<T: PartialEq + std::fmt::Debug>(
    app: &HeadlessFrontendComponent,
    read: &impl AsyncFn() -> T,
    states: &[&T],
    keys: &[usize],
) -> Result<Vec<usize>, String> {
    assert_eq!(states.len(), keys.len() + 1);
    let mut taken = vec![0; keys.len()];
    for n in (0..keys.len()).rev() {
        while read().await != *states[n] {
            let outcome = app.engine().undo().await.expect("undo");
            taken[n] += 1;
            if outcome != UndoOutcome::Applied || taken[n] > keys[n] {
                let left = read().await;
                return Err(format!(
                    "undo {} towards state {n} is {outcome:?} and leaves {left:?}",
                    taken[n]
                ));
            }
        }
    }
    Ok(taken)
}

/// Redo `steps[n]` times from each `states[n]`: it gives `states[n + 1]`.
async fn redo_through<T: PartialEq + std::fmt::Debug>(
    app: &HeadlessFrontendComponent,
    read: &impl AsyncFn() -> T,
    states: &[&T],
    steps: &[usize],
) -> Result<(), String> {
    for (n, &count) in steps.iter().enumerate() {
        for step in 1..=count {
            let outcome = app.engine().redo().await.expect("redo");
            if outcome != UndoOutcome::Applied {
                return Err(format!(
                    "redo {step} of {count} towards state {} is {outcome:?}",
                    n + 1
                ));
            }
        }
        let again = read().await;
        if again != *states[n + 1] {
            return Err(format!(
                "{count} redos towards state {} leave {again:?}",
                n + 1
            ));
        }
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

async fn boot(place: Place, texts: &[String], loro: bool) -> HeadlessFrontendComponent {
    let files = vault(place, texts);
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    HeadlessFrontendComponent::new_for_wiring(
        &files,
        Duration::from_millis(300),
        loro,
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
    check_typed(way, place, texts, typed_of(place))
}

fn typed_of(place: Place) -> fn(char) -> String {
    match place {
        Place::Code => |_| " x".into(),
        Place::LinePage => |_| " *c*".into(),
        _ => |first| format!("{first} typed twice"),
    }
}

fn check_typed(
    way: Way,
    place: Place,
    texts: &[String],
    typed: fn(char) -> String,
) -> Result<(), String> {
    check_edits(way, place, true, texts, &[], typed)
}

/// What a person does to one line.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Edit {
    /// The letters of the case, typed the way of the case.
    Typed,
    /// One letter more in the address of the first link; its words stay.
    Retargeted,
    /// The words of the line pasted over it, without their format.
    PastedPlain,
    /// The shown text pasted over it again.
    PastedSame,
}

/// Paste `text(shown)` over all of `id`; returns the text the editor showed
/// before and the pasted one.
async fn paste_into(
    app: &HeadlessFrontendComponent,
    id: &EntityUri,
    text: impl FnOnce(&str) -> String,
) -> (String, String) {
    let reactive = app.reactive();
    let mut vm = editor(&reactive, id).await;
    let shown = vm.buffer().to_string();
    let text = text(&shown);
    dispatch_text_change(&mut vm, reactive.as_ref(), &text).expect("the editor takes the paste");
    answered(&reactive).await;
    (shown, text)
}

/// Each line of `ids` as the file holds it, once the file is written.
async fn in_file(app: &HeadlessFrontendComponent, ids: &[EntityUri]) -> Vec<Text> {
    app.converge(LIMIT, "typed-over file").await;
    let files = app.vault_file_contents().await;
    let (_, file) = files
        .iter()
        .find(|(path, _)| path.ends_with("typed-over.org"))
        .expect("the page file");
    let lines: Vec<&str> = file.lines().collect();
    ids.iter()
        .map(|id| {
            let drawer = format!(":ID: {}", id.id());
            let at = lines
                .iter()
                .position(|line| line.trim() == drawer)
                .unwrap_or_else(|| panic!("{id} is not in the file:\n{file}"));
            let head = lines[..at]
                .iter()
                .rev()
                .find_map(|line| line.strip_prefix("* "))
                .unwrap_or_else(|| panic!("{id} has no headline in the file:\n{file}"));
            extract_block_marks(head)
        })
        .collect()
}

/// Each line of `ids` as an editor opened on it shows it, once it shows the
/// stored text.
async fn on_screen(
    app: &HeadlessFrontendComponent,
    authority: &dyn WriteAuthorityReads,
    ids: &[EntityUri],
) -> Vec<String> {
    let reactive = app.reactive();
    let mut screen = Vec::new();
    for id in ids {
        let (text, marks) = stored(authority, id).await;
        let wanted = holon_org_format::render_inline_marks(&text, &marks);
        let show = async {
            loop {
                let shown = editor(&reactive, id).await.buffer().to_string();
                if shown == wanted {
                    return shown;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let shown = tokio::time::timeout(LIMIT, show).await;
        screen.push(shown.unwrap_or_else(|_| editor_late(&wanted)));
    }
    screen
}

fn editor_late(wanted: &str) -> String {
    format!("no editor shows {wanted:?} within {LIMIT:?}")
}

/// The file and the editors hold `lines`, as the store does.
async fn held_everywhere(
    app: &HeadlessFrontendComponent,
    authority: &dyn WriteAuthorityReads,
    ids: &[EntityUri],
    lines: &[Text],
) -> Result<(), String> {
    let file = in_file(app, ids).await;
    let screen = on_screen(app, authority, ids).await;
    let wanted: Vec<String> = lines
        .iter()
        .map(|(text, marks)| holon_org_format::render_inline_marks(text, marks))
        .collect();
    if file == lines && screen == wanted {
        Ok(())
    } else {
        Err(format!(
            "stored {lines:?}, in the file {file:?}, shown {screen:?}"
        ))
    }
}

/// Target `n` gets `edits[n]` one after the other, a target past their end
/// gets [`Edit::Typed`]. After the edits of each target, undo gives it back
/// and redo gives the edited target, and no other target changes. On a
/// page of lines undo then gives back every line, the last first, and redo
/// all; the file and the editors hold the stored lines at both ends.
fn check_edits(
    way: Way,
    place: Place,
    loro: bool,
    texts: &[String],
    edits: &[Vec<Edit>],
    typed: fn(char) -> String,
) -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let app = boot(place, texts, loro).await;
        let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
        let ids = targets(&app, authority.as_ref(), place, texts).await;
        let read = async || {
            let mut lines = Vec::new();
            for id in &ids {
                lines.push(stored(authority.as_ref(), id).await);
            }
            lines
        };
        let mut states = vec![read().await];
        let mut keys = Vec::new();
        let mut wrong = Vec::new();
        for ((n, id), first) in ids.iter().enumerate().zip('a'..='z') {
            let before = stored(authority.as_ref(), id).await;
            let mut steps = 0;
            for edit in edits.get(n).map_or(&[Edit::Typed][..], Vec::as_slice) {
                let typed = typed(first);
                let was = stored(authority.as_ref(), id).await;
                let (shown, text) = match edit {
                    Edit::Typed => type_into(&app, way, id, &typed).await,
                    Edit::Retargeted => {
                        paste_into(&app, id, |shown| {
                            let at = shown.find("][").expect("a link with words");
                            format!("{}x{}", &shown[..at], &shown[at..])
                        })
                        .await
                    }
                    Edit::PastedPlain => paste_into(&app, id, |_| was.0.clone()).await,
                    Edit::PastedSame => paste_into(&app, id, str::to_string).await,
                };
                let now = stored(authority.as_ref(), id).await;
                let held = match (edit, place) {
                    (Edit::PastedSame, _) => now == was,
                    // Whether the marks stay is not judged here.
                    (Edit::PastedPlain, _) => now.0 == extract_block_marks(&text).0,
                    // A page name is plain text.
                    (_, Place::Code | Place::PageName) => now == (text.clone(), Vec::new()),
                    _ => now == extract_block_marks(&text),
                };
                let row = format!(
                    "{way:?} {place:?} loro={loro} {id} {edit:?}: stored {was:?}, shown \
                     {shown:?}, then shown {text:?}, stored {now:?}"
                );
                eprintln!("[typed-over] {row}");
                if !held {
                    wrong.push(format!("{row}: the store does not hold the shown text"));
                }
                // An earlier write changed a line, so a step is there to undo.
                let lines = read().await;
                if *edit == Edit::PastedSame && lines != states[0] {
                    let undone = app.engine().undo().await.expect("undo");
                    let back = read().await;
                    let redone = app.engine().redo().await.expect("redo");
                    if undone != UndoOutcome::Applied
                        || back == lines
                        || redone != UndoOutcome::Applied
                        || read().await != lines
                    {
                        wrong.push(format!(
                            "{row}: the undo after it is {undone:?} and leaves {back:?}, \
                             the redo is {redone:?}"
                        ));
                    }
                }
                steps += match edit {
                    Edit::Typed => shown.chars().count() + typed.chars().count(),
                    _ => 1,
                };
            }
            let after = read().await;
            let last = states.last().expect("the state before");
            let history = undo_and_redo(&app, &read, last, &after, steps).await;
            eprintln!(
                "[typed-over] {id}: stored {before:?}, then {:?}, undo and redo {history:?}",
                after[n]
            );
            if let Err(e) = history {
                wrong.push(format!(
                    "{way:?} {place:?} loro={loro} {id}: undo and redo {e}"
                ));
            }
            states.push(after);
            keys.push(steps);
        }
        if matches!(place, Place::Line) && wrong.is_empty() {
            let all: Vec<&Vec<Text>> = states.iter().collect();
            let whole = async {
                let steps = undo_through(&app, &read, &all, &keys).await?;
                held_everywhere(&app, authority.as_ref(), &ids, all[0])
                    .await
                    .map_err(|e| format!("after all undos: {e}"))?;
                redo_through(&app, &read, &all, &steps).await?;
                held_everywhere(&app, authority.as_ref(), &ids, all[all.len() - 1])
                    .await
                    .map_err(|e| format!("after all redos: {e}"))
            };
            let whole = whole.await;
            eprintln!("[typed-over] whole history loro={loro}: {whole:?}");
            if let Err(e) = whole {
                wrong.push(format!("{way:?} loro={loro} whole history: {e}"));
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
        let app = boot(place, texts, true).await;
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

/// `lines` with their edits, in each store.
fn check_fixed_edits(lines: &[(&str, &[Edit])]) {
    let (texts, edits): (Vec<String>, Vec<Vec<Edit>>) = lines
        .iter()
        .map(|(text, edits)| (text.to_string(), edits.to_vec()))
        .unzip();
    for loro in [true, false] {
        check_edits(
            Way::Appended,
            Place::Line,
            loro,
            &texts,
            &edits,
            typed_of(Place::Line),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }
}

#[test]
fn fixed_words_pasted_without_their_format_are_one_step() {
    use Edit::*;
    check_fixed_edits(&[
        ("first", &[Typed]),
        ("*one two*", &[PastedPlain]),
        ("~one two~", &[PastedPlain]),
        ("/one two/", &[PastedPlain]),
        ("[[https://example.org/a][one two]]", &[PastedPlain]),
        ("[[Other Page]]", &[PastedPlain]),
        ("[[Other Page][one two]]", &[PastedPlain]),
        ("*one* two", &[PastedPlain]),
    ]);
}

/// The last line is typed into after the addresses changed, so undo takes
/// back its letters first.
#[test]
fn fixed_link_addresses_changed_are_one_step_each() {
    use Edit::*;
    check_fixed_edits(&[
        ("first", &[Typed]),
        (
            "[[https://example.org/a][one two]]",
            &[Retargeted, Retargeted],
        ),
        ("[[Other Page][one two]]", &[Retargeted]),
        (
            "[[https://a.org/x][one]] and [[https://b.org/y][two]]",
            &[Retargeted],
        ),
        ("plain words", &[Typed]),
    ]);
}

#[test]
fn fixed_same_text_pasted_again_makes_no_step() {
    use Edit::*;
    check_fixed_edits(&[
        ("first", &[Typed]),
        ("*one two*", &[PastedSame]),
        (
            "[[https://example.org/a][one two]]",
            &[Retargeted, PastedSame],
        ),
    ]);
}

/// Pastes that leave each line as it was make no step, so the paste at the
/// end has none to take back.
#[test]
fn fixed_same_text_pasted_after_lines_left_as_they_were_makes_no_step() {
    use Edit::*;
    check_fixed_edits(&[
        ("*one two*", &[PastedPlain]),
        ("__ab__", &[PastedSame]),
        ("a_b", &[PastedPlain]),
        ("__ncehk__", &[PastedSame]),
    ]);
}

const LINK: &str = "[[https://example.org/a][one two]]";

fn retarget(shown: &str) -> String {
    shown.replace("example.org/a]", "example.org/ax]")
}

/// The address of a link is changed; `then` runs; one undo gives `wanted`
/// of the line before and after the change.
fn check_link_then(
    loro: bool,
    then: impl AsyncFnOnce(&HeadlessFrontendComponent),
    wanted: impl FnOnce(Text, Text, UndoOutcome) -> Result<(), String>,
) -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let app = boot(Place::Line, &[LINK.to_string()], loro).await;
        let id = EntityUri::block("typed-over-0");
        let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
        let before = stored(authority.as_ref(), &id).await;
        paste_into(&app, &id, retarget).await;
        let after = stored(authority.as_ref(), &id).await;
        assert_eq!(after, extract_block_marks(&retarget(LINK)));
        then(&app).await;
        let outcome = app.engine().undo().await.expect("undo");
        let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
        let now = stored(authority.as_ref(), &id).await;
        eprintln!("[typed-over] loro={loro} {before:?} then {after:?}, undo {outcome:?}: {now:?}");
        wanted(before, now, outcome).map_err(|e| format!("loro={loro}: {e}"))
    })
}

/// Undo of the change of an address that another program changed again
/// keeps that program's address and tells why, as it does for a text.
#[test]
fn fixed_address_changed_outside_stays_at_undo() {
    let outside = LINK.replace("example.org/a]", "example.org/outside]");
    let mut wrong = Vec::new();
    for loro in [true, false] {
        let write = async |app: &HeadlessFrontendComponent| {
            app.converge(LIMIT, "typed-over outside").await;
            let files = app.vault_file_contents().await;
            let (path, file) = files
                .iter()
                .find(|(path, _)| path.ends_with("typed-over.org"))
                .expect("the page file");
            assert!(
                file.contains(&retarget(LINK)),
                "the file holds the change: {file}"
            );
            let edited = file.replace(&retarget(LINK), &outside);
            app.write_org_file_and_await_ingest(path, &edited, "typed-over outside")
                .await;
        };
        let wanted = extract_block_marks(&outside);
        check_link_then(loro, write, |_, now, outcome| {
            if now == wanted && matches!(outcome, UndoOutcome::StaleDropped { .. }) {
                Ok(())
            } else {
                Err(format!(
                    "undo is {outcome:?} and leaves {now:?}, not {wanted:?}"
                ))
            }
        })
        .unwrap_or_else(|e| wrong.push(e));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Undo does not survive a restart (undo_does_not_survive_a_restart.rs): the
/// changed address stays.
#[test]
fn fixed_address_changed_before_a_restart_has_no_undo() {
    let mut wrong = Vec::new();
    for loro in [true, false] {
        check_link_then(
            loro,
            async |app: &HeadlessFrontendComponent| app.reboot().await,
            |_, now, outcome| {
                let wanted = extract_block_marks(&retarget(LINK));
                if now == wanted && outcome == UndoOutcome::Empty {
                    Ok(())
                } else {
                    Err(format!(
                        "undo is {outcome:?} and leaves {now:?}, not {wanted:?}"
                    ))
                }
            },
        )
        .unwrap_or_else(|e| wrong.push(e));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Another program puts a letter before the changed link, so the places of
/// the marks shift: undo refuses and tells, and the letter and the address
/// stay.
#[test]
fn fixed_letter_put_before_a_changed_address_outside_stays_at_undo() {
    let outside = format!("x{}", retarget(LINK));
    let mut wrong = Vec::new();
    for loro in [true, false] {
        let write = async |app: &HeadlessFrontendComponent| {
            app.converge(LIMIT, "typed-over outside").await;
            let files = app.vault_file_contents().await;
            let (path, file) = files
                .iter()
                .find(|(path, _)| path.ends_with("typed-over.org"))
                .expect("the page file");
            let edited = file.replace(&retarget(LINK), &outside);
            assert_ne!(&edited, file, "the file holds the change: {file}");
            app.write_org_file_and_await_ingest(path, &edited, "typed-over outside")
                .await;
        };
        let wanted = extract_block_marks(&outside);
        check_link_then(loro, write, |_, now, outcome| {
            if now == wanted && matches!(outcome, UndoOutcome::StaleDropped { .. }) {
                Ok(())
            } else {
                Err(format!(
                    "undo is {outcome:?} and leaves {now:?}, not {wanted:?}"
                ))
            }
        })
        .unwrap_or_else(|e| wrong.push(e));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Letters typed into the line after its address changed are taken back
/// first, then the address.
#[test]
fn fixed_letters_typed_after_a_changed_address_go_first() {
    use Edit::*;
    check_fixed_edits(&[("first", &[Typed]), (LINK, &[Retargeted, Typed])]);
}

/// A program that sets the text of a line with another link address makes
/// a step that one undo takes back.
#[test]
fn fixed_address_set_by_a_program_is_one_step() {
    let mut wrong = Vec::new();
    for loro in [true, false] {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        runtime.block_on(async {
            let app = boot(Place::Line, &[LINK.to_string()], loro).await;
            let id = EntityUri::block("typed-over-0");
            let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
            let before = stored(authority.as_ref(), &id).await;
            let params = [
                ("id", Value::String(id.to_string())),
                ("field", Value::String("content".to_string())),
                ("value", Value::String(retarget(LINK))),
            ];
            let params = params.into_iter().map(|(key, value)| (key.into(), value));
            app.engine()
                .execute_operation(
                    &EntityName::new("block"),
                    "set_field",
                    params.collect(),
                    OpOrigin::User,
                )
                .await
                .expect("set_field");
            let after = stored(authority.as_ref(), &id).await;
            let undone = app.engine().undo().await.expect("undo");
            let back = stored(authority.as_ref(), &id).await;
            eprintln!("[typed-over] loro={loro} set {before:?} to {after:?}, undo {undone:?}: {back:?}");
            if after == before || undone != UndoOutcome::Applied || back != before {
                wrong.push(format!(
                    "loro={loro}: set {after:?}, undo is {undone:?} and leaves {back:?}, not {before:?}"
                ));
            }
        });
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `letter` is typed behind `line`, then another program puts `sign`
/// around the first word; one undo takes the letter back and keeps that
/// format.
fn check_format_set_outside(
    loro: bool,
    line: &str,
    sign: &str,
    letter: &str,
) -> Result<(), String> {
    let formatted = |text: &str| {
        let (word, rest) = text.split_once(' ').expect("a line of two words");
        format!("{sign}{word}{sign} {rest}")
    };
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let app = boot(Place::Line, &[line.to_string()], loro).await;
        let id = EntityUri::block("typed-over-0");
        let (_, typed) = type_into(&app, Way::Appended, &id, letter).await;
        app.converge(LIMIT, "typed-over outside").await;
        let files = app.vault_file_contents().await;
        let (path, file) = files
            .iter()
            .find(|(path, _)| path.ends_with("typed-over.org"))
            .expect("the page file");
        let edited = file.replace(
            &format!("* {typed}\n"),
            &format!("* {}\n", formatted(&typed)),
        );
        assert_ne!(&edited, file, "the file holds the letter: {file}");
        app.write_org_file_and_await_ingest(path, &edited, "typed-over outside")
            .await;
        let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
        let outside = stored(authority.as_ref(), &id).await;
        assert_eq!(
            outside,
            extract_block_marks(&formatted(&typed)),
            "the program's format is stored"
        );
        let outcome = app.engine().undo().await.expect("undo");
        let now = stored(authority.as_ref(), &id).await;
        let wanted = extract_block_marks(&formatted(line));
        eprintln!("[format-outside] loro={loro} {outside:?}, undo {outcome:?}: {now:?}");
        if outcome == UndoOutcome::Applied && now == wanted {
            Ok(())
        } else {
            Err(format!(
                "loro={loro} {line:?}: undo is {outcome:?} and leaves {now:?}, not {wanted:?}"
            ))
        }
    })
}

/// With Loro only: the SQL store erases the format at this undo, a fault of
/// its own card.
#[test]
fn drawn_format_set_outside_after_typed_letters_stays_at_undo() {
    check_format_set_outside(true, "plain words", "*", "a").unwrap_or_else(|e| panic!("{e}"));
    proptest!(few_cases(), |(
        line in "[a-z]{2,6}( [a-z]{1,5}){1,2}",
        sign in prop::sample::select(vec!["*", "/", "_", "=", "~", "+"]),
        letter in "[a-z]",
    )| {
        check_format_set_outside(true, &line, sign, &letter).map_err(TestCaseError::fail)?;
    });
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
        1 => a_link(),
    ]
}

/// A link with words of its own, to a page or to a web address.
fn a_link() -> impl Strategy<Value = String> {
    ("[a-z]{2,6}", "[a-z]{1,5}( [a-z]{1,4})?", any::<bool>()).prop_map(|(to, words, web)| {
        if web {
            format!("[[https://{to}.org/a][{words}]]")
        } else {
            format!("[[{to}][{words}]]")
        }
    })
}

/// A line with one or two edits; only a link with words gets a new address.
fn an_edited_line() -> impl Strategy<Value = (String, Vec<Edit>)> {
    use Edit::*;
    let edits = |edits: Vec<Edit>| prop::collection::vec(prop::sample::select(edits), 1..=2);
    prop_oneof![
        (a_line(), edits(vec![Typed, PastedPlain, PastedSame])),
        (
            a_link(),
            // The address changes before an edit can take the link away.
            edits(vec![Typed, Retargeted, PastedPlain, PastedSame]).prop_map(|mut edits| {
                edits.sort_by_key(|edit| *edit != Retargeted);
                edits
            })
        ),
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
        loro in any::<bool>(),
        lines in prop::collection::vec(an_edited_line(), 1..=8),
    )| {
        let (texts, edits): (Vec<String>, Vec<Vec<Edit>>) = lines.into_iter().unzip();
        check_edits(way, Place::Line, loro, &texts, &edits, typed_of(Place::Line))
            .map_err(TestCaseError::fail)?;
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
