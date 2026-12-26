//! The windowed rung for dogfood finding F1: an undone content edit must
//! survive the blur that follows it.
//!
//! THE SHAPE (reproduced twice by the dogfood-explorer against a real app):
//! click a row, append two characters, press Cmd-Z — the store AND the render
//! both show the pre-edit text, so nothing looks wrong — then click a DIFFERENT
//! row. The blur commits the open editor's buffer, which still holds the
//! pre-undo text, straight over the restored store. The undo is silently gone
//! and no error is logged anywhere, because every layer agreed right up to the
//! blur.
//!
//! TWIN PAIR, and the pair is the point. A FOCUSED editor is skipped by the
//! render backstop (`converge_on_render`) so in-flight typing is never yanked,
//! which leaves it exactly one convergence channel — and WHICH channel that is
//! depends on the storage mode:
//!   * Loro/cell-attached: the entity `Cell`'s remote-delta subscription, which
//!     survives row-set rebuilds.
//!   * SqlOnly (`crdt.enabled = false`): the per-row data subscription, which
//!     any row-set rebuild orphans, plus the undo/redo `ReseedGesture`.
//!
//! The dogfood ran SqlOnly. `TestEnvironment` defaults to Loro, so
//! a single-arm rung here would have exercised the immune mode and reported a
//! green that means nothing about the finding — hence both arms, with the mode
//! asserted in each.
//!
//! Why this rung and not the headless keystone: the whole defect lives in the
//! seam between the store and a FOCUSED editor's visible buffer, and the
//! headless mirror cannot express either half of it —
//! `HeadlessEditorMirror::converge_editor` is called unconditionally from the
//! harness settle, so it models the data-sync loop as always delivering (a
//! focused editor there can never hold a stale buffer), and the mirror drives
//! no blur commit at all (`vm_commit_edit` commits per keystroke; `on_blur` is
//! never called headlessly). Both absences are the remedy named in the
//! BugFunnel row.
//!
//! Otherwise this is deliberately the GENERIC content-edit twin of
//! `live_promotion_windowed.rs`: same boot, same real click targeting, same
//! real Cmd-Z. What differs is what gets typed (a plain suffix — no keyword, no
//! promotion compound) and the blur click at the end.
//!
//! Run: cargo test -p holon-gpui --features pbt --test
//! main undo_survives_blur_windowed::

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use holon_api::EntityUri;
use holon_api::Key;
use holon_api::KeyChord;
use holon_api::Value;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::user_driver::UserDriver;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::window_key_bindings;
use holon_integration_tests::pbt::window_slice::seed::UNDO_EDIT_CONTENT;
use holon_integration_tests::pbt::window_slice::seed::graft_undo_blur_pair;
use holon_integration_tests::test_environment::TestEnvironment;
use pbt_harness::sim_windowed_replay::SimUserDriver;

use crate::pbt_harness;
use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::HangDeadline;
use crate::pbt_harness::settle::pause;
use crate::pbt_harness::settle::settle_window;
use crate::pbt_harness::settle::wait_until;
use crate::pbt_harness::windowed_wide::SETTLE_DEADLINE;

fn real_text_system() -> Arc<dyn gpui::PlatformTextSystem> {
    gpui_platform::current_text_system()
}

pub(crate) fn settle_frame(
    app: &HeadlessAppContext,
    bounds: &BoundsRegistry,
    env: &TestEnvironment,
    deadline: HangDeadline,
) {
    let engine = env
        .reactive_engine
        .get()
        .expect("reactive engine after start_app");
    settle_window(
        app,
        bounds,
        engine.ui_watermark(),
        &mut || futures::executor::block_on(env.settle()),
        deadline,
    )
    .unwrap_or_else(|e| panic!("window settle: {e}"));
}

/// What the STORE holds for `id`, read straight from `block_raw`. This is the
/// oracle the finding is about: the render and the projection both agreed with
/// the undo, and it is the stored row that silently went backwards.
fn stored_content(env: &TestEnvironment, id: &str) -> String {
    match stored(env, id, "content") {
        Some(Value::String(s)) => s,
        other => panic!("block_raw has no string content for {id}: {other:?}"),
    }
}

fn stored(env: &TestEnvironment, id: &str, column: &str) -> Option<Value> {
    let uri = EntityUri::block(id).to_string();
    let sql = format!("SELECT {column} FROM block_raw WHERE id = '{uri}'");
    let rows = futures::executor::block_on(async {
        env.engine()
            .execute_query(sql, HashMap::new(), None)
            .await
            .unwrap_or_else(|e| panic!("read block_raw.{column}: {e:#}"))
    });
    rows.first().and_then(|r| r.get(column)).cloned()
}

/// Every text the row currently PAINTS. Used to prove the undo was visible —
/// the finding's sting is that nothing looked wrong before the blur.
pub(crate) fn painted_texts(bounds: &BoundsRegistry, entity: &str) -> Vec<String> {
    bounds.flush();
    let mut out: Vec<String> = bounds
        .all_elements()
        .iter()
        .filter(|(_, info)| info.entity_id.as_deref() == Some(entity))
        .filter(|(_, info)| matches!(info.widget_type.as_ref(), "rendered_text" | "editable_text"))
        .filter_map(|(_, info)| info.displayed_text.as_ref().map(|t| t.to_string()))
        .collect();
    out.sort();
    out
}

/// Serializes the arms against each other.
///
/// This binary is the first windowed rung to carry MORE THAN ONE `#[test]`
/// (`live_promotion_windowed.rs`, the template, has exactly one), and two
/// windowed apps must not be alive in one process at the same time: each arm
/// builds its own `HeadlessAppContext` plus its own tokio runtime, and the
/// engine still reaches `tokio::spawn` from paths that assume the entering
/// thread's reactor (the task #74 exposure). Under libtest's default
/// parallelism the arms start together and the process SIGABRTs before
/// libtest prints anything.
///
/// A poisoned lock is deliberately taken anyway: the panic that poisoned it is
/// already a reported failure, and swallowing the remaining arms would hide
/// their real results behind an unrelated arm's red.
static ONE_WINDOWED_APP_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Longer than the text undo merge interval, so the two keystrokes always
/// land in separate undo steps.
const KEY_GAP_PAST_MERGE_WINDOW: Duration = Duration::from_millis(700);

/// Where the editor commits its text.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Editor {
    /// The SQL table, by operations.
    Sql,
    /// The text cell of the Loro document.
    LoroCell,
    /// The Loro document, by operations; the shipped desktop.
    LoroOperations,
}

pub(crate) struct Rig<'a> {
    pub(crate) app: &'a HeadlessAppContext,
    pub(crate) env: &'a TestEnvironment,
    pub(crate) engine: &'a Arc<ReactiveEngine>,
    pub(crate) bounds: &'a BoundsRegistry,
    pub(crate) driver: &'a SimUserDriver,
    pub(crate) edit_id: &'a str,
    pub(crate) blur_id: &'a str,
}

/// Boots the app with one window, runs `body` on its two painted rows, and
/// shuts it down. `suffix` keys the row ids so that no two arms share a
/// `local_edit_epoch` entry.
pub(crate) fn with_two_painted_rows(
    editor: Editor,
    suffix: &str,
    window_title: &'static str,
    body: impl FnOnce(&Rig),
) {
    let loro = editor != Editor::Sql;
    let _serialized = ONE_WINDOWED_APP_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let text_system = real_text_system();
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(text_system, assets, || {
        gpui_platform::current_headless_renderer()
    });

    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    // Writes driven from the gpui thread reach Loro's `emit_change`, which
    // `tokio::spawn`s and therefore needs an entered reactor.
    let _reactor = runtime.enter();
    let env = futures::executor::block_on(async { TestEnvironment::new(runtime.clone()).unwrap() });
    // Mode BEFORE boot: the wiring is read once at `start_app`.
    env.set_enable_loro(loro);
    if editor == Editor::LoroCell {
        env.enable_block_cell_registry();
    }
    futures::executor::block_on(async { env.start_app(true).await.expect("start_app") });
    assert_eq!(
        env.loro_enabled(),
        loro,
        "this arm must boot the storage mode it claims — a rung that silently ran the other \
         mode's convergence channel proves nothing about the finding"
    );
    let (edit_id, blur_id) = futures::executor::block_on(graft_undo_blur_pair(&env, suffix))
        .expect("graft the undo/blur row pair");

    let session = env.session_arc();
    let engine = env
        .reactive_engine
        .get()
        .cloned()
        .expect("reactive engine after start_app");
    let debug_services = env.debug_services().cloned().expect("debug services");

    let bounds = BoundsRegistry::new();
    let nav = NavigationState::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                nav,
                bounds.clone(),
                Some(debug_services.clone()),
                None,
                None,
                window_title,
                cx,
            )
        })
        .expect("window opened");

    // Precondition, not a timing guess: both rows must be PAINTED before a
    // click can seat a caret in one and move focus to the other.
    let edit_element = format!("block:{edit_id}");
    let blur_element = format!("block:{blur_id}");
    let painted = wait_until(
        &app,
        engine.ui_watermark(),
        &mut || settle_frame(&app, &bounds, &env, SETTLE_DEADLINE),
        &mut || {
            let ids: Vec<String> = bounds
                .all_elements()
                .iter()
                .filter_map(|(_, info)| info.entity_id.as_ref().map(|e| e.to_string()))
                .collect();
            let painted =
                ids.iter().any(|e| e == &edit_element) && ids.iter().any(|e| e == &blur_element);
            if !painted {
                eprintln!(
                    "[undo-blur-boot] rows not both painted yet; {} elements",
                    bounds.all_elements().len()
                );
            }
            painted
        },
        HANG_DEADLINE,
    );
    assert!(
        painted,
        "boot precondition: both grafted rows must paint before anything is typed"
    );

    let interaction_tx = debug_services
        .interaction_tx
        .get()
        .expect("interaction_tx set by the window interaction pump")
        .clone();
    // SAFETY: `app` outlives the driver and stays on this (gpui) thread.
    let driver = SimUserDriver::new(
        &app,
        rebind.window(),
        bounds.clone(),
        engine.clone(),
        runtime.handle().clone(),
        interaction_tx,
    );

    body(&Rig {
        app: &app,
        env: &env,
        engine: &engine,
        bounds: &bounds,
        driver: &driver,
        edit_id: &edit_id,
        blur_id: &blur_id,
    });

    drop(driver);
    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
}

/// One arm of the rung. `key_gap` is the pause between the typed keys;
/// `expected_presses` is the number of cmd+z presses the undo takes, where the
/// gap fixes it.
fn undo_then_blur(
    rig: &Rig,
    rebuild_rowset_first: bool,
    key_gap: Duration,
    expected_presses: Option<usize>,
) {
    let Rig {
        app,
        env,
        engine,
        bounds,
        driver,
        edit_id,
        blur_id,
    } = *rig;
    let edit_element = format!("block:{edit_id}");
    // ALLOW(entity_uri_from_raw): the seed grafts these bare ids; schemed here.
    let edit_target = EntityUri::from_raw(edit_id);
    let blur_target = EntityUri::from_raw(blur_id);
    let root_id = holon_api::root_layout_block_uri();
    let root_tree = engine.snapshot_reactive(&root_id);

    assert_eq!(
        stored_content(env, edit_id),
        UNDO_EDIT_CONTENT,
        "precondition: the grafted row starts at its seeded content"
    );

    // Optional provocation: focus the OTHER row first, so the edit row's
    // editor is built (and its per-row data subscription bound) only after the
    // row set has already been rebuilt once. The orphaning that leaves a
    // focused SqlOnly editor without a data-sync channel needs such a rebuild.
    if rebuild_rowset_first {
        futures::executor::block_on(driver.click_entity(&blur_target, "main"))
            .expect("pre-click the sibling row to rebuild the row set");
        settle_frame(app, bounds, env, SETTLE_DEADLINE);
    }

    // ── append `QQ` through a REAL click + REAL keystrokes ────────────────
    futures::executor::block_on(driver.click_entity(&edit_target, "main"))
        .expect("click the edit target row's painted text");
    settle_frame(app, bounds, env, SETTLE_DEADLINE);
    futures::executor::block_on(driver.send_raw_keystroke("end", &[]))
        .expect("caret to the end of the row");
    let keys = ["Q", "Q"];
    for (i, key) in keys.into_iter().enumerate() {
        if i > 0 {
            pause(HANG_DEADLINE.at_most(key_gap));
        }
        futures::executor::block_on(driver.send_raw_keystroke(key, &[]))
            .unwrap_or_else(|e| panic!("typing {key:?} into the edit target row: {e}"));
    }
    settle_frame(app, bounds, env, SETTLE_DEADLINE);

    let typed = format!("{UNDO_EDIT_CONTENT}{}", keys.concat());
    assert_eq!(
        stored_content(env, edit_id),
        typed,
        "the typed suffix must reach the store — otherwise the undo below has nothing to take \
         back and every assertion after it is vacuous"
    );

    // ── REAL Cmd-Z, once per undo step ───────────────────────────────────
    // Keys typed within the text undo merge interval share one step, so the
    // step count depends on typing speed; at most one step per key.
    let mut stored = typed;
    let mut presses = 0;
    while stored != UNDO_EDIT_CONTENT {
        assert!(
            presses < keys.len(),
            "{presses} cmd+z presses (one per typed key) must restore the pre-edit content in \
             the store; it holds {stored:?}"
        );
        futures::executor::block_on(driver.send_key_chord(
            &root_id,
            &root_tree,
            &edit_target,
            &KeyChord::new(&[Key::Cmd, Key::Char('z')]),
            Default::default(),
        ))
        .expect("cmd+z pressed into the edited row");
        settle_frame(app, bounds, env, SETTLE_DEADLINE);
        presses += 1;
        let after = stored_content(env, edit_id);
        assert!(
            after.len() < stored.len()
                && stored.starts_with(&after)
                && after.starts_with(UNDO_EDIT_CONTENT),
            "cmd+z press {presses} must take back typed keys and nothing else: the store went \
             from {stored:?} to {after:?}"
        );
        stored = after;
    }
    if let Some(expected) = expected_presses {
        assert_eq!(
            presses, expected,
            "the undo took {presses} cmd+z presses, the key gap fixes it at {expected}"
        );
    }
    let after_undo = painted_texts(bounds, &edit_element);
    assert!(
        !after_undo.is_empty(),
        "the row painted no text after undo — the next assertion would be vacuous"
    );
    assert!(
        after_undo.iter().all(|t| t == UNDO_EDIT_CONTENT),
        "cmd+z must repaint the pre-edit text; the row paints {after_undo:?}"
    );

    // ── the blur: click a DIFFERENT row ──────────────────────────────────
    // Focus leaves the edited row, so its open editor commits. If that commit
    // carries the pre-undo buffer, the undo is silently thrown away.
    futures::executor::block_on(driver.click_entity(&blur_target, "main"))
        .expect("click the sibling row to blur the edited one");
    settle_frame(app, bounds, env, SETTLE_DEADLINE);

    // NON-VACUITY: the whole finding is about what a blur commits, so a click
    // that never moved focus would make the assertion below pass for the wrong
    // reason. Focus is the engine-level fact the editor's blur edge follows.
    assert_eq!(
        engine.focused_block().as_ref(),
        Some(&blur_target),
        "the blur click must actually move focus off the edited row — otherwise no blur commit \
         ran and the assertion below proves nothing"
    );

    assert_eq!(
        stored_content(env, edit_id),
        UNDO_EDIT_CONTENT,
        "F1: clicking away from an UNDONE row must not resurrect the undone text — the open \
         editor's stale buffer committed over the restored store (the row paints {:?})",
        painted_texts(bounds, &edit_element)
    );
}

#[derive(PartialEq)]
enum Pace {
    /// Keys can wait and go to the store together.
    Burst,
    EachKeyStored,
}

/// Types the last of `steps`, takes it back with cmd+z, brings it back with
/// cmd+shift+z and types one more key. `steps` is the text behind the seeded
/// content after each step.
fn undo_and_redo_typing(rig: &Rig, pace: Pace, steps: &[&str]) {
    let Rig {
        app,
        env,
        engine,
        bounds,
        driver,
        edit_id,
        ..
    } = *rig;
    let edit_element = format!("block:{edit_id}");
    // ALLOW(entity_uri_from_raw): the seed grafts this bare id; schemed here.
    let edit_target = EntityUri::from_raw(edit_id);
    let root_id = holon_api::root_layout_block_uri();
    let root_tree = engine.snapshot_reactive(&root_id);

    futures::executor::block_on(driver.click_entity(&edit_target, "main"))
        .expect("click the row's painted text");
    settle_frame(app, bounds, env, SETTLE_DEADLINE);
    futures::executor::block_on(driver.send_raw_keystroke("end", &[]))
        .expect("caret to the end of the row");
    let last = steps.len() - 1;
    for key in steps[last].chars() {
        let key = match key {
            ' ' => "space".to_string(),
            letter => letter.to_string(),
        };
        futures::executor::block_on(driver.send_raw_keystroke(&key, &[]))
            .unwrap_or_else(|e| panic!("typing {key:?}: {e}"));
        if pace == Pace::EachKeyStored {
            settle_frame(app, bounds, env, SETTLE_DEADLINE);
        }
    }
    settle_frame(app, bounds, env, SETTLE_DEADLINE);

    let holds = |step: &str, after: &str| {
        let text = format!("{UNDO_EDIT_CONTENT}{step}");
        assert_eq!(stored_content(env, edit_id), text, "stored after {after}");
        let painted = painted_texts(bounds, &edit_element);
        assert!(
            !painted.is_empty() && painted.iter().all(|t| t.trim_end() == text),
            "after {after} the row paints {painted:?}, the store holds {text:?}"
        );
    };
    let press = |keys: &[Key]| {
        futures::executor::block_on(driver.send_key_chord(
            &root_id,
            &root_tree,
            &edit_target,
            &KeyChord::new(keys),
            Default::default(),
        ))
        .expect("the chord reaches the row");
        settle_frame(app, bounds, env, SETTLE_DEADLINE);
    };

    holds(steps[last], "typing");
    for (n, step) in steps[..last].iter().rev().enumerate() {
        press(&[Key::Cmd, Key::Char('z')]);
        holds(step, &format!("undo {}", n + 1));
    }
    for (n, step) in steps[1..].iter().enumerate() {
        press(&[Key::Cmd, Key::Shift, Key::Char('z')]);
        holds(step, &format!("redo {}", n + 1));
    }
    futures::executor::block_on(driver.send_raw_keystroke("x", &[])).expect("a key after the redo");
    settle_frame(app, bounds, env, SETTLE_DEADLINE);
    holds(&format!("{}x", steps[last]), "the key x");
}

/// Types a letter into a row with a child, folds the row by a click on its
/// fold mark, and presses undo twice: the first press opens the row again, the
/// second takes the letter back.
fn undo_a_fold_and_the_letter_before_it(rig: &Rig) {
    let Rig {
        app,
        env,
        bounds,
        driver,
        edit_id,
        ..
    } = *rig;
    // ALLOW(entity_uri_from_raw): the seed grafts this bare id; schemed here.
    let edit_target = EntityUri::from_raw(edit_id);
    let row = EntityUri::block(edit_id).to_string();
    let child_id = format!("{edit_id}-child");
    let child = EntityUri::block(&child_id).to_string();

    futures::executor::block_on(env.create_block(&child_id, &row, "gamma four"))
        .expect("a child, so that the row has a fold mark");
    settle_frame(app, bounds, env, SETTLE_DEADLINE);
    futures::executor::block_on(driver.click_entity(&edit_target, "main"))
        .expect("click the row's painted text");
    settle_frame(app, bounds, env, SETTLE_DEADLINE);
    futures::executor::block_on(driver.send_raw_keystroke("end", &[]))
        .expect("caret to the end of the row");
    futures::executor::block_on(driver.send_raw_keystroke("q", &[])).expect("type a letter");
    settle_frame(app, bounds, env, SETTLE_DEADLINE);

    let shows = |letter: &str, folded: bool, after: &str| {
        assert_eq!(
            stored_content(env, edit_id),
            format!("{UNDO_EDIT_CONTENT}{letter}"),
            "text after {after}"
        );
        assert_eq!(
            stored(env, edit_id, "collapsed"),
            Some(Value::Integer(folded.into())),
            "stored fold after {after}"
        );
        assert_eq!(
            painted_texts(bounds, &child).is_empty(),
            folded,
            "the child is hidden exactly while the row is folded, after {after}"
        );
    };
    shows("q", false, "typing");

    futures::executor::block_on(driver.click_expand_toggle(&edit_target))
        .expect("click the fold mark");
    settle_frame(app, bounds, env, SETTLE_DEADLINE);
    shows("q", true, "the click on the fold mark");

    let undo = window_key_bindings()
        .into_iter()
        .find(|row| row.action == "undo")
        .expect("the window binds undo")
        .chord;
    let (modifier, key) = undo.rsplit_once('-').expect("a chord with a modifier");
    for (letter, after) in [("q", "undo 1"), ("", "undo 2")] {
        futures::executor::block_on(driver.send_raw_keystroke(key, &[modifier]))
            .expect("the undo chord reaches the window");
        settle_frame(app, bounds, env, SETTLE_DEADLINE);
        shows(letter, false, after);
    }
}

#[test]
fn undo_after_a_fold_opens_the_row_and_then_takes_the_letter_back_sqlonly() {
    with_two_painted_rows(
        Editor::Sql,
        "fold-sqlonly",
        "Holon-TestPlatform-UndoFold-SqlOnly",
        undo_a_fold_and_the_letter_before_it,
    );
}

#[test]
fn undo_after_a_fold_opens_the_row_and_then_takes_the_letter_back_loro_operations() {
    with_two_painted_rows(
        Editor::LoroOperations,
        "fold-loro",
        "Holon-TestPlatform-UndoFold-Loro",
        undo_a_fold_and_the_letter_before_it,
    );
}

/// THE ARM THE FINDING IS ABOUT: SqlOnly. A focused SqlOnly editor
/// has no cell to converge from — only the row-set-orphanable data
/// subscription and the undo/redo re-seed.
#[test]
fn undone_content_edit_survives_clicking_another_row_sqlonly() {
    with_two_painted_rows(
        Editor::Sql,
        "sqlonly",
        "Holon-TestPlatform-UndoBlur-SqlOnly",
        |rig| undo_then_blur(rig, false, Duration::ZERO, None),
    );
}

/// The same SqlOnly arm with the editor mounted AFTER a row-set rebuild — the
/// state in which the per-row data subscription is orphaned, so the undo
/// re-seed is the row's only remaining convergence channel.
#[test]
fn undone_content_edit_survives_clicking_another_row_sqlonly_after_rebuild() {
    with_two_painted_rows(
        Editor::Sql,
        "sqlonly-rebuilt",
        "Holon-TestPlatform-UndoBlur-SqlOnly-Rebuilt",
        |rig| undo_then_blur(rig, true, Duration::ZERO, None),
    );
}

/// The control. Cell-attached editors converge through the entity `Cell`, which
/// no row-set rebuild orphans — the dogfood observed this arm behaving.
#[test]
fn undone_content_edit_survives_clicking_another_row_loro() {
    with_two_painted_rows(
        Editor::LoroCell,
        "loro",
        "Holon-TestPlatform-UndoBlur-Loro",
        |rig| undo_then_blur(rig, false, Duration::ZERO, None),
    );
}

/// The keys land in separate undo steps.
#[test]
fn undone_content_edit_survives_clicking_another_row_loro_keys_past_merge_window() {
    with_two_painted_rows(
        Editor::LoroCell,
        "loro-gap",
        "Holon-TestPlatform-UndoBlur-Loro-Gap",
        |rig| undo_then_blur(rig, false, KEY_GAP_PAST_MERGE_WINDOW, Some(2)),
    );
}

/// SqlOnly undo does not group by time: one press takes back both keys.
#[test]
fn undone_content_edit_survives_clicking_another_row_sqlonly_keys_past_merge_window() {
    with_two_painted_rows(
        Editor::Sql,
        "sqlonly-gap",
        "Holon-TestPlatform-UndoBlur-SqlOnly-Gap",
        |rig| undo_then_blur(rig, false, KEY_GAP_PAST_MERGE_WINDOW, Some(1)),
    );
}

/// One word comes back in several pieces, and all of them are painted.
#[test]
fn one_typed_word_comes_back_whole_loro_operations() {
    with_two_painted_rows(
        Editor::LoroOperations,
        "word-loro",
        "Holon-TestPlatform-UndoWord-Loro",
        |rig| undo_and_redo_typing(rig, Pace::Burst, &["", "one"]),
    );
}

/// The shipped desktop: each word with its space is one step.
#[test]
fn five_typed_words_come_back_one_by_one_loro_operations() {
    with_two_painted_rows(
        Editor::LoroOperations,
        "words-loro",
        "Holon-TestPlatform-UndoWords-Loro",
        |rig| {
            undo_and_redo_typing(
                rig,
                Pace::Burst,
                &[
                    "",
                    "one",
                    "one two",
                    "one two three",
                    "one two three four",
                    "one two three four five",
                ],
            )
        },
    );
}

/// The table stores no space at the end, so the letter behind a space arrives
/// together with it and is a step of its own. Keys that go to the table in one
/// write are one step, so here each key is stored before the next one.
#[test]
fn five_typed_words_come_back_step_by_step_sqlonly() {
    with_two_painted_rows(
        Editor::Sql,
        "words-sqlonly",
        "Holon-TestPlatform-UndoWords-SqlOnly",
        |rig| {
            undo_and_redo_typing(
                rig,
                Pace::EachKeyStored,
                &[
                    "",
                    "one",
                    "one t",
                    "one two",
                    "one two t",
                    "one two three",
                    "one two three f",
                    "one two three four",
                    "one two three four f",
                    "one two three four five",
                ],
            )
        },
    );
}
