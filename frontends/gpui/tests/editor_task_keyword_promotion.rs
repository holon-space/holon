//! Windowed rung for the editable surface's SOURCE PROJECTION (task #78,
//! arm (d)).
//!
//! The headless keystone pins the STORAGE effect of typing `TODO ` (the block
//! gains `task_state` and loses the keyword from its content). It cannot pin
//! the half the user actually sees: what a real GPUI `InputState` DISPLAYS, and
//! where the caret lands in it. Under arm (d) the surface shows the block's
//! vault syntax — the keyword stays visible and editable — and the commit
//! routes to `set_field("source_text")`, where the STORE's parse is the only
//! thing that reads a keyword.
//!
//! These tests type through `replace_text_in_range`, the same platform entry
//! point the OS calls for a real keystroke, into a real `EditorView` in a real
//! window, in BOTH the no-cell (SqlOnly) and the cell-attached (Loro) arm.
//!
//! Run: cargo test -p holon-gpui --test main editor_task_keyword_promotion::

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use futures_signals::signal::Mutable;
use gpui::EntityInputHandler;
use gpui::TestAppContext;
use gpui::VisualTestContext;
use gpui::prelude::*;
use holon_api::Value;
use holon_api::widget_spec::DataRow;
use holon_frontend::reactive::BuilderServices;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::views::EditorView;
use support::TestServices;

use crate::editor_present_row_windowed::surface;
use crate::pbt_harness::window::Counts;
use crate::pbt_harness::window::run_part;
use crate::support;

const ROW_ID: &str = "block:task-keyword-promotion-test";

fn row(content: &str) -> Arc<DataRow> {
    let mut m = DataRow::new();
    m.insert("content".to_string(), Value::String(content.to_string()));
    m.insert("write_seq".to_string(), Value::Integer(0));
    Arc::new(m)
}

/// A row for a block that is ALREADY a task — the projection column that also
/// renders the row's task affordance.
fn tasked_row(content: &str, keyword: &str) -> Arc<DataRow> {
    let mut m = DataRow::new();
    m.insert("content".to_string(), Value::String(content.to_string()));
    m.insert("task_state".to_string(), Value::String(keyword.to_string()));
    m.insert("write_seq".to_string(), Value::Integer(0));
    Arc::new(m)
}

fn mount_editor<'a>(
    cx: &'a mut TestAppContext,
    data: &Mutable<Arc<DataRow>>,
) -> (
    gpui::Entity<EditorView>,
    &'a mut VisualTestContext,
    Arc<TestServices>,
) {
    mount_editor_with(cx, data, TestServices::new())
}

fn mount_editor_with<'a>(
    cx: &'a mut TestAppContext,
    data: &Mutable<Arc<DataRow>>,
    services_concrete: Arc<TestServices>,
) -> (
    gpui::Entity<EditorView>,
    &'a mut VisualTestContext,
    Arc<TestServices>,
) {
    cx.update(gpui_component::init);
    let services: Arc<dyn BuilderServices> = services_concrete.clone();
    let data_handle = data.read_only();

    // The window's first layer MUST be a `gpui_component::Root`; smuggle the
    // real `EditorView` back out of the Root for assertions.
    let slot: Rc<RefCell<Option<gpui::Entity<EditorView>>>> = Rc::new(RefCell::new(None));
    let slot_for_build = slot.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let editor = cx.new(|cx| {
            EditorView::new(
                "editor-el".to_string(),
                String::new(),
                "content".to_string(),
                ROW_ID.to_string(),
                holon_api::EntityUri::parse(ROW_ID).expect("the test row id is a schemed URI"),
                Vec::new(),
                Vec::new(),
                services,
                NavigationState::new(),
                Some(data_handle),
                BoundsRegistry::new(),
                window,
                cx,
            )
        });
        *slot_for_build.borrow_mut() = Some(editor.clone());
        gpui_component::Root::new(editor, window, cx)
    });
    vcx.run_until_parked();
    let entity = slot
        .borrow()
        .clone()
        .expect("EditorView was built into the Root");
    (entity, vcx, services_concrete)
}

/// Type one character through the platform text-insertion entry point — the
/// same call the OS makes for a keystroke, so the whole
/// `InputEvent::Change` → `apply_local_edit` → dispatch path runs for real.
fn type_char(vcx: &mut VisualTestContext, entity: &gpui::Entity<EditorView>, ch: &str) {
    let input = entity.read_with(vcx, |ev, _| ev.input_entity().clone());
    input.update_in(vcx, |state, window, cx| {
        state.replace_text_in_range(None, ch, window, cx);
    });
    vcx.run_until_parked();
}

fn type_text(vcx: &mut VisualTestContext, entity: &gpui::Entity<EditorView>, text: &str) {
    for ch in text.chars() {
        type_char(vcx, entity, &ch.to_string());
    }
}

fn visible(vcx: &mut VisualTestContext, entity: &gpui::Entity<EditorView>) -> String {
    entity.read_with(vcx, |ev, cx| ev.input_entity().read(cx).value().to_string())
}

fn caret(vcx: &mut VisualTestContext, entity: &gpui::Entity<EditorView>) -> usize {
    entity.read_with(vcx, |ev, cx| ev.input_entity().read(cx).cursor())
}

// ── The editable surface ─────────────────────────────────────────────────

/// PRIMARY RUNG. Typing a leading keyword commits the WHOLE raw text through
/// the source channel and leaves it on screen. The old behaviour — strip the
/// keyword out of the visible field — is what produced the doubling shape: the
/// chip rendered `TODO` in front of a field the next focus re-seeded with
/// `TODO milk` again.
#[gpui::test]
fn typing_a_keyword_commits_the_source_and_keeps_it_visible(cx: &mut TestAppContext) {
    let data = Mutable::new(row(""));
    let (entity, vcx, services) = mount_editor(cx, &data);

    type_text(vcx, &entity, "TODO milk");

    assert_eq!(
        visible(vcx, &entity),
        "TODO milk",
        "the surface shows vault syntax; the keyword is text the user can edit"
    );
    assert_eq!(
        caret(vcx, &entity),
        9,
        "the caret is where the user typed it"
    );
    let last = services
        .recorded_intents()
        .into_iter()
        .last()
        .expect("the keystroke commits");
    assert_eq!(last.op_name, "set_field");
    assert_eq!(
        last.params["field"],
        Value::String(holon_api::SOURCE_TEXT_FIELD.into()),
        "keyword-headed text commits on the SOURCE channel, where the store parses it"
    );
    assert_eq!(last.params["value"], Value::String("TODO milk".into()));
    assert!(
        services
            .recorded_intents()
            .iter()
            .all(|i| i.op_name != "promote_task_keyword"),
        "the promotion compound is gone; recorded: {:?}",
        services.recorded_intents()
    );
}

/// Ordinary prose never touches the source channel — it commits `content`,
/// which by contract never re-derives the task state (the #64 lock).
#[gpui::test]
fn ordinary_prose_commits_the_content_channel(cx: &mut TestAppContext) {
    let data = Mutable::new(row(""));
    let (entity, vcx, services) = mount_editor(cx, &data);

    type_text(vcx, &entity, "milk");

    let last = services
        .recorded_intents()
        .into_iter()
        .last()
        .expect("the keystroke commits");
    assert_eq!(last.params["field"], Value::String("content".into()));
    assert_eq!(visible(vcx, &entity), "milk");
}

/// FOCUS SEED + CARET MAPPING (Inc 2). An editor mounted on a block that is
/// already a task shows its vault syntax, and a caret placed against the
/// DISPLAYED content crosses the keyword prefix with it — without the mapping a
/// mid-word click lands `keyword.len() + 1` bytes to the left.
#[gpui::test]
fn focus_seeds_the_keyword_and_maps_the_caret(cx: &mut TestAppContext) {
    let data = Mutable::new(row("milk"));
    let (entity, vcx, _services) = mount_editor(cx, &data);

    // Click mid-word in the displayed `milk`, between `mi` and `lk`.
    let input = entity.read_with(vcx, |ev, _| ev.input_entity().clone());
    input.update_in(vcx, |state, window, cx| {
        use gpui_component::input::RopeExt;
        state.set_value("milk", window, cx);
        let pos = state.text().offset_to_position(2);
        state.set_cursor_position(pos, window, cx);
    });
    vcx.run_until_parked();

    // The block becomes a task under the open editor and the surface re-seeds.
    data.set(tasked_row("milk", "TODO"));
    vcx.run_until_parked();

    assert_eq!(
        visible(vcx, &entity),
        "TODO milk",
        "the surface must show the block's vault syntax once it is a task"
    );
    assert_eq!(
        caret(vcx, &entity),
        7,
        "the caret still sits between `mi` and `lk` — it crossed the keyword prefix"
    );
}

/// DELETING the keyword is the demotion gesture and must reach the only channel
/// that can clear a task state. A content write here would leave the block a
/// task whose keyword the user can no longer see.
#[gpui::test]
fn deleting_the_keyword_commits_the_source_channel(cx: &mut TestAppContext) {
    let data = Mutable::new(tasked_row("milk", "TODO"));
    let (entity, vcx, services) = mount_editor(cx, &data);
    vcx.run_until_parked();

    let input = entity.read_with(vcx, |ev, _| ev.input_entity().clone());
    input.update_in(vcx, |state, window, cx| {
        state.replace_text_in_range(Some(0..5), "", window, cx);
    });
    vcx.run_until_parked();

    assert_eq!(visible(vcx, &entity), "milk");
    let last = services
        .recorded_intents()
        .into_iter()
        .last()
        .expect("the deletion commits");
    assert_eq!(
        last.params["field"],
        Value::String(holon_api::SOURCE_TEXT_FIELD.into()),
        "a buffer that STOPPED being keyword-headed must reach the demoting channel"
    );
    assert_eq!(last.params["value"], Value::String("milk".into()));
}

/// The staleness case in a window: the row gains `task_state` under an OPEN
/// editor (a task-toggle click, a peer, an agent). The surface is a projection
/// of the LIVE row, so the keyword appears — a value remembered from mount
/// would leave the user editing a surface that no longer describes the block.
#[gpui::test]
fn a_task_state_that_arrives_under_an_open_editor_is_shown(cx: &mut TestAppContext) {
    let data = Mutable::new(row("milk"));
    let (entity, vcx, _services) = mount_editor(cx, &data);

    data.set(tasked_row("milk", "TODO"));
    vcx.run_until_parked();

    assert_eq!(visible(vcx, &entity), "TODO milk");
}

/// A row with "alpha" as its first word, which carries the mark.
fn marked_row(
    content: &str,
    mark: Option<holon_api::InlineMark>,
    keyword: &str,
    write_seq: i64,
) -> Arc<DataRow> {
    let mut m = (*tasked_row(content, keyword)).clone();
    m.insert("write_seq".to_string(), Value::Integer(write_seq));
    let marks: Vec<_> = mark
        .map(|mark| holon_api::MarkSpan::new(0, "alpha".len(), mark))
        .into_iter()
        .collect();
    m.insert(
        "marks".to_string(),
        Value::String(holon_api::marks_to_json(&marks)),
    );
    Arc::new(m)
}

/// What the person does at a version of the row.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Letter {
    None,
    /// A typed letter, then a version that is older than it.
    Typed,
    /// A letter that an input method finishes after the version came.
    Composed,
    /// The same, and the version before comes back in between.
    ComposedAndBack,
}

/// An editor whose row cell changes shows each version of the row, text,
/// marks and keyword, with no builder that binds it again. A version that is
/// older than a typed letter changes nothing. A version that comes while a
/// letter is composed is written with the finished letter in it. A builder that
/// binds the version it already has, from the same cell or from a copy, asks
/// for no paint; the next version comes in the copy.
#[gpui::test]
fn an_editor_follows_each_version_of_its_row(cx: &mut TestAppContext) {
    use holon_api::InlineMark::Bold;
    use holon_api::InlineMark::Italic;
    use proptest::prelude::*;

    let versions = proptest::collection::vec(
        (
            prop::sample::select(vec!["alpha", "alpha beta", "alpha beta gamma"]),
            prop::sample::select(vec![None, Some(Bold), Some(Italic)]),
            prop::sample::select(vec!["", "TODO", "DONE", "LATER"]),
            prop::sample::select(vec![
                Letter::None,
                Letter::Typed,
                Letter::Composed,
                Letter::ComposedAndBack,
            ]),
        ),
        1..6,
    );
    let data = Mutable::new(marked_row("alpha", None, "", 0));
    let (entity, vcx, services) = mount_editor(cx, &data);
    let paints = Rc::new(std::cell::Cell::new(0));
    let seen = paints.clone();
    let _observer = vcx.update(|_, cx| cx.observe(&entity, move |_, _| seen.set(seen.get() + 1)));
    let vcx = RefCell::new(vcx);
    let counts = Counts::new(&[
        "only the text",
        "only the marks",
        "only the keyword",
        "an old version after a letter",
        "a version while a letter is composed",
        "a version comes and goes while a letter is composed",
    ]);
    let cell = RefCell::new(data);
    let last = RefCell::new(("alpha", None, ""));
    let letter_seq = std::cell::Cell::new(0);
    run_part(
        "row cell",
        vec![vec![
            ("alpha", Some(Bold), "", Letter::None),
            ("alpha beta", Some(Bold), "", Letter::None),
            ("alpha beta", Some(Bold), "TODO", Letter::None),
            ("alpha beta", None, "TODO", Letter::Typed),
            ("alpha beta", Some(Italic), "DONE", Letter::Composed),
            ("alpha beta gamma", Some(Italic), "LATER", Letter::Typed),
            ("alpha beta gamma", None, "", Letter::Composed),
            ("alpha beta", Some(Bold), "TODO", Letter::ComposedAndBack),
        ]],
        versions,
        64,
        &counts,
        |versions| {
            for (content, mark, keyword, letter) in versions {
                let mut vcx = vcx.borrow_mut();
                let version = |seq| marked_row(content, mark.clone(), keyword, seq);
                let data = cell.borrow().clone();
                if *letter == Letter::Typed {
                    type_char(&mut vcx, &entity, "x");
                    let sent = services.recorded_intents();
                    let letter = sent.last().expect("a typed letter is written");
                    letter_seq.set(letter.params["write_seq"].as_i64().expect("a number"));
                    let typed = visible(&mut vcx, &entity);
                    data.set(version(letter_seq.get() - 1));
                    vcx.run_until_parked();
                    prop_assert_eq!(visible(&mut vcx, &entity), typed, "an old version is shown");
                    counts.hit("an old version after a letter");
                }
                if matches!(letter, Letter::Composed | Letter::ComposedAndBack) {
                    let before = visible(&mut vcx, &entity);
                    let kept = data.get_cloned();
                    marked(&mut vcx, &entity, "u");
                    let mut comes = version(letter_seq.get());
                    data.set(comes.clone());
                    vcx.run_until_parked();
                    counts.hit("a version while a letter is composed");
                    if *letter == Letter::ComposedAndBack {
                        comes = kept;
                        data.set(comes.clone());
                        vcx.run_until_parked();
                        counts.hit("a version comes and goes while a letter is composed");
                    }
                    let shown = surface(&comes);
                    prop_assert_eq!(visible(&mut vcx, &entity), format!("{before}u"));
                    type_char(&mut vcx, &entity, "\u{fc}");
                    let after = visible(&mut vcx, &entity);
                    prop_assert_eq!(
                        after.matches('\u{fc}').count(),
                        1,
                        "the letter in {:?}",
                        after
                    );
                    prop_assert_eq!(after.replace('\u{fc}', ""), shown);
                    let sent = services.recorded_intents();
                    let write = &sent.last().expect("the finished letter is written").params;
                    prop_assert_eq!(write["value"].as_string(), Some(after.as_str()));
                    if comes["task_state"].as_string() != Some("") {
                        prop_assert_eq!(
                            write["field"].as_string(),
                            Some(holon_api::SOURCE_TEXT_FIELD)
                        );
                    }
                    letter_seq.set(write["write_seq"].as_i64().expect("a number"));
                }
                let now = version(letter_seq.get());
                let was = last.replace((*content, mark.clone(), *keyword));
                match (was.0 != *content, was.1 != *mark, was.2 != *keyword) {
                    (true, false, false) => counts.hit("only the text"),
                    (false, true, false) => counts.hit("only the marks"),
                    (false, false, true) => counts.hit("only the keyword"),
                    _ => {}
                }
                data.set(now.clone());
                vcx.run_until_parked();
                prop_assert_eq!(visible(&mut vcx, &entity), surface(&now));

                paints.set(0);
                let copy = Mutable::new(now.clone());
                for cell in [data.read_only(), copy.read_only()] {
                    entity.update(&mut **vcx, |editor, cx| editor.bind_row(cell, cx));
                    vcx.run_until_parked();
                }
                cell.replace(copy);
                prop_assert_eq!(paints.get(), 0, "a bind of the same row asks for a paint");
            }
            Ok(())
        },
    );
}

/// THE PROD RE-PROJECTION EDGE, pinned. `EditorView` resolves the owning
/// document's vocabulary asynchronously and, when it lands, re-projects the
/// surface and converges — `converge_to("vocabulary_resolved", …)`. That edge
/// is the ONLY thing that closes the window in production: the `task_state`
/// signal is `dedupe_cloned`, so for an idle editor it fires once at mount
/// (while the vocabulary is still unresolved) and never again.
///
/// The window is held open BY THE TEST rather than raced: the fixture's query
/// engine awaits a gate before answering, so "unresolved" is a state this rung
/// can observe and assert against, then close on demand.
#[gpui::test]
fn the_surface_reclassifies_when_the_vocabulary_resolves(cx: &mut TestAppContext) {
    let (engine, release) = support::DeclaresNothingQueryEngine::gated();
    let data = Mutable::new(tasked_row("milk", "TODO"));
    let (entity, vcx, services) =
        mount_editor_with(cx, &data, TestServices::with_query_engine(Arc::new(engine)));

    // Window OPEN: every other signal has fired and settled, and the surface is
    // still unclassified — so it shows the content column, not vault syntax.
    assert_eq!(
        visible(vcx, &entity),
        "milk",
        "an unresolved vocabulary must not classify the surface"
    );

    // Close it.
    release
        .send(())
        .expect("the vocabulary read is still waiting");
    vcx.run_until_parked();

    assert_eq!(
        visible(vcx, &entity),
        "TODO milk",
        "REGRESSION: the vocabulary resolved but nothing re-projected the surface — the \
         feature silently disappears for the whole editing session"
    );
    // And the reclassification reaches the ROUTER, not just the pixels.
    type_text(vcx, &entity, "s");
    let last = services
        .recorded_intents()
        .into_iter()
        .last()
        .expect("the keystroke commits");
    assert_eq!(
        last.params["field"],
        Value::String(holon_api::SOURCE_TEXT_FIELD.into()),
        "a surface classified after the window closed must route as source"
    );
}

/// One event around the late answer about the page's task words.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Late {
    /// A typed letter; it also ends a composition.
    Key(char),
    /// An input method begins a letter.
    Compose,
    /// The store has the last typed write, and its row reaches the editor.
    Stored,
    Answer,
}

/// Letters typed before, around and after the late answer. The editor always
/// shows each letter once and in order; the keyword of a task stands before
/// them as soon as the answer is there and the row holds the typed letters.
#[gpui::test]
fn typed_letters_stay_when_the_answer_about_the_task_words_comes_late(cx: &mut TestAppContext) {
    use Late::*;
    use proptest::prelude::*;

    let cx = RefCell::new(cx);
    let counts = Counts::new(&[
        "nothing typed before the answer",
        "the row is older than the letters at the answer",
        "the row holds the letters at the answer",
        "the answer while a letter is composed",
        "a letter after the answer",
        "the keyword comes with a later row",
        "the keyword comes when the composed letter is finished",
    ]);
    let fixed: Vec<(&str, &str, Vec<Late>)> = vec![
        ("", "", vec![Key('a'), Key('b'), Key('c'), Answer]),
        ("", "", vec![Key('a'), Answer, Key('b'), Key('c')]),
        ("milk", "TODO", vec![Answer, Key('s')]),
        ("milk", "TODO", vec![Key('a'), Answer, Key('b'), Stored]),
        ("milk", "TODO", vec![Key('a'), Stored, Answer, Key('b')]),
        ("milk", "TODO", vec![Compose, Answer, Key('ü')]),
        ("", "", vec![Key('a'), Compose, Answer, Key('ü'), Key('b')]),
    ];
    let event = prop_oneof![
        4 => proptest::char::range('a', 'f').prop_map(Key),
        1 => Just(Compose),
        2 => Just(Stored),
    ];
    let drawn = (
        // Not an empty task line: its editor shows the keyword without a space,
        // and a letter typed there joins the keyword.
        prop::sample::select(vec![("", ""), ("milk", ""), ("milk", "TODO")]),
        proptest::collection::vec(event, 0..7),
        any::<prop::sample::Index>(),
    )
        .prop_map(|((content, keyword), mut events, at)| {
            let at = at.index(events.len() + 1);
            events.insert(at, Answer);
            (content, keyword, events)
        });
    run_part(
        "late answer",
        fixed,
        drawn,
        96,
        &counts,
        |(content, keyword, events)| {
            let mut cx = cx.borrow_mut();
            let (engine, release) = support::DeclaresNothingQueryEngine::gated();
            let mut release = Some(release);
            let data = Mutable::new(tasked_row(content, keyword));
            let services = TestServices::with_query_engine(Arc::new(engine));
            let (entity, vcx, services) = mount_editor_with(&mut cx, &data, services);
            let input = entity.read_with(vcx, |ev, _| ev.input_entity().clone());
            input.update_in(vcx, |s, _, cx| s.set_cursor_offset(content.len(), cx));

            let (mut text, mut composing) = (content.to_string(), false);
            let (mut typed, mut stored) = (0, 0);
            let (mut keyword_shown, mut keyword_waits) = (false, false);
            for event in events {
                match event {
                    Key(c) => {
                        type_char(vcx, &entity, &c.to_string());
                        text.push(*c);
                        composing = false;
                        typed += 1;
                        if release.is_none() {
                            counts.hit("a letter after the answer");
                        }
                    }
                    Compose if !composing => {
                        marked(vcx, &entity, "u");
                        composing = true;
                    }
                    Compose => {}
                    Stored => {
                        if let Some(write) = services.recorded_intents().last() {
                            let value = write.params["value"].as_string().expect("a text");
                            let seq = write.params["write_seq"].as_i64().expect("a number");
                            let value = value.strip_prefix("TODO ").unwrap_or(value);
                            data.set(seq_row(Some(value), keyword, seq));
                            vcx.run_until_parked();
                            stored = typed;
                        }
                    }
                    Answer => {
                        let release = release.take().expect("one answer");
                        release.send(()).expect("the editor waits for the answer");
                        vcx.run_until_parked();
                        counts.hit(match () {
                            _ if composing => "the answer while a letter is composed",
                            _ if typed == 0 => "nothing typed before the answer",
                            _ if stored < typed => {
                                "the row is older than the letters at the answer"
                            }
                            _ => "the row holds the letters at the answer",
                        });
                    }
                }
                let taken = release.is_none() && stored == typed && !keyword.is_empty();
                if !composing && (taken || keyword_waits) {
                    if !keyword_shown && matches!(event, Stored) {
                        counts.hit("the keyword comes with a later row");
                    }
                    if !keyword_shown && keyword_waits {
                        counts.hit("the keyword comes when the composed letter is finished");
                    }
                    keyword_shown = true;
                }
                keyword_waits = composing && (taken || keyword_waits);
                // The person's own letters never take a shown keyword away. A
                // composed letter over an answer that waits brings it along.
                let shown = visible(vcx, &entity);
                let letters = if composing {
                    format!("{text}u")
                } else {
                    text.clone()
                };
                let with_keyword = format!("{keyword} {letters}");
                prop_assert!(
                    shown == letters && !keyword_shown
                        || !keyword.is_empty() && release.is_none() && shown == with_keyword,
                    "after {:?} the editor shows {:?}, typed {:?}, the keyword is due: {}",
                    event,
                    shown,
                    letters,
                    keyword_shown
                );
                keyword_shown |= shown == with_keyword;
                // A letter without a shown keyword must not reach the source
                // channel: the store would read the line as untasked.
                if matches!(event, Key(_)) && shown == letters {
                    let sent = services.recorded_intents();
                    let field = &sent.last().expect("a letter commits").params["field"];
                    prop_assert_eq!(
                        field.as_string(),
                        Some("content"),
                        "the letter {:?} is sent on another channel",
                        event
                    );
                }
            }
            vcx.update(|window, _| window.remove_window());
            vcx.run_until_parked();
            Ok(())
        },
    );
}

// ── Cell-attached (Loro / Full) arm ──────────────────────────────────────

/// A `Cell<String>` over an in-memory string — enough to make `EditorView`
/// take its cell-attached branch, which is the shipped Loro configuration and
/// the one where the per-row CONTENT subscription is deliberately dropped.
fn in_memory_cell(seed: &str) -> holon_core::cell::Cell<String> {
    let value = Arc::new(std::sync::Mutex::new(seed.to_string()));
    let read = value.clone();
    let write = value.clone();
    let backing = Arc::new(holon_core::cell::LwwTextCellBacking::new(
        Arc::new(move || read.lock().unwrap().clone()),
        Arc::new(move |new_value: String| {
            let v = write.clone();
            Box::pin(async move {
                *v.lock().unwrap() = new_value;
                Ok(())
            })
        }),
        Arc::new(|| Box::pin(futures::stream::empty())),
    ));
    holon_core::cell::Cell::from_backing(backing as Arc<dyn holon_core::cell::CellBacking<String>>)
}

fn mount_cell_editor<'a>(
    cx: &'a mut TestAppContext,
    data: &Mutable<Arc<DataRow>>,
    cell_seed: &str,
) -> (
    gpui::Entity<EditorView>,
    &'a mut VisualTestContext,
    Arc<TestServices>,
) {
    cx.update(gpui_component::init);
    let services_concrete = TestServices::with_editable_cell(in_memory_cell(cell_seed));
    let services: Arc<dyn BuilderServices> = services_concrete.clone();
    let data_handle = data.read_only();

    let slot: Rc<RefCell<Option<gpui::Entity<EditorView>>>> = Rc::new(RefCell::new(None));
    let slot_for_build = slot.clone();
    let (_root, vcx) = cx.add_window_view(move |window, cx| {
        let editor = cx.new(|cx| {
            EditorView::new(
                "editor-el".to_string(),
                String::new(),
                "content".to_string(),
                ROW_ID.to_string(),
                holon_api::EntityUri::parse(ROW_ID).expect("the test row id is a schemed URI"),
                Vec::new(),
                Vec::new(),
                services,
                NavigationState::new(),
                Some(data_handle),
                BoundsRegistry::new(),
                window,
                cx,
            )
        });
        *slot_for_build.borrow_mut() = Some(editor.clone());
        gpui_component::Root::new(editor, window, cx)
    });
    vcx.run_until_parked();
    let entity = slot
        .borrow()
        .clone()
        .expect("EditorView was built into the Root");
    assert!(
        entity.read_with(vcx, |ev, _| ev.has_cell()),
        "fixture precondition: this editor must be CELL-ATTACHED"
    );
    (entity, vcx, services_concrete)
}

/// THE CELL-ARM RUNG. A cell-attached editor drops its per-row CONTENT
/// subscription (the CRDT owns content), so `task_state` — which has no second
/// source — must still reach it, or the surface silently stops being the
/// block's vault syntax in the shipped Loro configuration.
#[gpui::test]
fn a_cell_attached_editor_shows_the_blocks_vault_syntax(cx: &mut TestAppContext) {
    let data = Mutable::new(tasked_row("milk", "TODO"));
    let (entity, vcx, _services) = mount_cell_editor(cx, &data, "milk");
    vcx.run_until_parked();

    assert_eq!(
        visible(vcx, &entity),
        "TODO milk",
        "REGRESSION: the cell arm lost sight of task_state, so the surface shows \
         the content column instead of the source projection"
    );
}

/// The cell arm routes a keyword-headed buffer through the SOURCE channel
/// rather than splicing it into the CRDT: the cell holds the CONTENT column,
/// which is not what the buffer says.
#[gpui::test]
fn a_cell_attached_editor_commits_keyword_headed_text_as_source(cx: &mut TestAppContext) {
    let data = Mutable::new(row(""));
    let (entity, vcx, services) = mount_cell_editor(cx, &data, "");

    type_text(vcx, &entity, "TODO milk");

    assert_eq!(visible(vcx, &entity), "TODO milk");
    let last = services
        .recorded_intents()
        .into_iter()
        .last()
        .expect("the cell arm must dispatch a source commit, not only a CRDT delta");
    assert_eq!(
        last.params["field"],
        Value::String(holon_api::SOURCE_TEXT_FIELD.into())
    );
}

/// A live text cell can be ahead of the row. The row's marks belong to the
/// older text, so the editor shows none, and the key must send its letter and
/// nothing about marks. An example: the store reads the marks out of the two
/// texts of this one message, so no other input takes part.
#[gpui::test]
fn a_key_while_the_cell_is_ahead_of_the_row_sends_only_its_letter(cx: &mut TestAppContext) {
    let mut stored = (*tasked_row("alpha beta", "TODO")).clone();
    let bold = holon_api::MarkSpan::new(0, 5, holon_api::InlineMark::Bold);
    stored.insert(
        "marks".to_string(),
        Value::String(holon_api::marks_to_json(&[bold])),
    );
    let data = Mutable::new(Arc::new(stored));
    let (entity, vcx, services) = mount_cell_editor(cx, &data, "alpha beta gamma");
    let before = "TODO alpha beta gamma";
    assert_eq!(visible(vcx, &entity), before);

    type_char(vcx, &entity, "x");

    let after = visible(vcx, &entity);
    assert_eq!(after.replacen('x', "", 1), before, "one letter comes in");
    let sent = services.recorded_intents();
    let key = sent.last().expect("a tasked row commits its source");
    assert_eq!(key.params["value"], Value::String(after));
    assert_eq!(
        key.params[holon_api::BEFORE_TEXT_PARAM],
        Value::String(before.to_string())
    );
}

fn seq_row(content: Option<&str>, keyword: &str, seq: i64) -> Arc<DataRow> {
    let mut m = DataRow::new();
    if let Some(c) = content {
        m.insert("content".to_string(), Value::String(c.to_string()));
    }
    m.insert("task_state".to_string(), Value::String(keyword.to_string()));
    m.insert("write_seq".to_string(), Value::Integer(seq));
    Arc::new(m)
}

fn marked(vcx: &mut VisualTestContext, entity: &gpui::Entity<EditorView>, text: &str) {
    let input = entity.read_with(vcx, |ev, _| ev.input_entity().clone());
    let end = input.read_with(vcx, |s, _| s.value().chars().count());
    input.update_in(vcx, |state, window, cx| {
        state.replace_and_mark_text_in_range(Some(end..end), text, Some(0..1), window, cx);
    });
    vcx.run_until_parked();
}

/// The keyword changes from outside while the person composes a letter, for
/// each pair of keywords. The row carries the number of the last typed write,
/// as the store without Loro gives it. `None`: right.
pub(crate) fn keyword_while_composing(
    cx: &mut TestAppContext,
    from: &str,
    to: &str,
) -> Option<String> {
    let data = Mutable::new(seq_row(Some("alpha"), from, 0));
    let (entity, vcx, services) = mount_editor(cx, &data);
    let input = entity.read_with(vcx, |ev, _| ev.input_entity().clone());
    input.update_in(vcx, |s, _, cx| {
        let end = s.value().len();
        s.set_cursor_offset(end, cx);
    });
    marked(vcx, &entity, "u");
    let sent = services.recorded_intents();
    let seq = sent
        .last()
        .and_then(|i| i.params["write_seq"].as_i64())
        .unwrap_or(0);
    data.set(seq_row(
        Some(if sent.is_empty() { "alpha" } else { "alphau" }),
        to,
        seq,
    ));
    vcx.run_until_parked();
    let during = visible(vcx, &entity);
    type_char(vcx, &entity, "\u{fc}");
    let after = visible(vcx, &entity);
    let last = services
        .recorded_intents()
        .last()
        .cloned()
        .expect("a write");
    let (field, value) = (
        last.params["field"].as_string().unwrap().to_string(),
        last.params["value"].as_string().unwrap().to_string(),
    );
    let head = value.split(' ').next().unwrap();
    let written = if ["TODO", "DONE", "LATER"].contains(&head) {
        head
    } else {
        ""
    };
    // The content channel leaves the stored keyword alone.
    let kept = field == "content" || written == to;
    eprintln!(
        "[mark] ime {from:?} -> {to:?}: writes while composing {}, during {during:?}, after {after:?}, sent {field}={value:?}, keyword kept {kept}",
        sent.len()
    );
    (!kept).then(|| format!("{from:?} -> {to:?}: sent {field}={value:?}"))
}
