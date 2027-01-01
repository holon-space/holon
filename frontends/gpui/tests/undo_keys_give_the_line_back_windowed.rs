//! A person's whole way: Backspace at the start of a line or Enter in it, the
//! undo key, the redo key. The keys go into a real window with its real root,
//! which takes Undo and Redo before every view.
//!
//! The page and what each step must leave are those of
//! `holon::testing::person_undo_page`, which calls the engine without a window.
//!
//! @pbt kind windowed
//! @pbt covers undo-keys — the undo and redo keys take back a Backspace that
//! joins two lines and an Enter that splits one, in both block stores

use std::sync::Arc;

use futures::executor::block_on;
use holon::core::sql_write_authority::SqlWriteAuthority;
use holon::testing::person_undo_page::Case;
use holon::testing::person_undo_page::Page;
use holon::testing::person_undo_page::PageStep;
use holon::testing::person_undo_page::join_below_a_blank_of_a_file;
use holon::testing::person_undo_page::key_cases;
use holon::testing::person_undo_page::key_examples;
use holon::testing::person_undo_page::same;
use holon::testing::person_undo_page::write_page;
use holon::testing::person_undo_page::wrote_the_texts;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_core::traits::WriteAuthorityReads;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::user_driver::UserDriver;
use holon_gpui::share_ui::DEGRADED_TOAST_STACK;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
use holon_integration_tests::test_environment::TestEnvironment;
use holon_loro::LoroBlockOperations;
use proptest::prelude::*;

use crate::pbt_harness::windowed_wide::SETTLE_DEADLINE;
use crate::undo_survives_blur_windowed::Editor;
use crate::undo_survives_blur_windowed::Rig;
use crate::undo_survives_blur_windowed::painted_texts;
use crate::undo_survives_blur_windowed::settle_frame;
use crate::undo_survives_blur_windowed::with_two_painted_rows;

/// The page in the Loro document, if the store has one, then in the rows.
pub(crate) async fn read(env: &TestEnvironment, root: &EntityUri) -> Page {
    let mut page = Page::new();
    if env.loro_enabled() {
        let store = env.loro_doc_store().expect("a Loro session").clone();
        let document = LoroBlockOperations::new(store, Arc::new(holon_api::SystemClock));
        let lines = document.subtree(root).await.expect("read the document");
        page.push(lines.expect("the page"));
    }
    let rows = SqlWriteAuthority::new(env.engine().db_handle().clone());
    let lines = rows.subtree(root).await.expect("read the rows");
    page.push(lines.expect("the page"));
    page
}

fn press(rig: &Rig, key: &str, with: &[&str]) {
    block_on(rig.driver.send_raw_keystroke(key, with))
        .unwrap_or_else(|e| panic!("{with:?} {key}: {e:#}"));
}

fn settle(rig: &Rig) {
    settle_frame(rig.app, rig.bounds, rig.env, SETTLE_DEADLINE);
}

type Key = (&'static str, &'static [&'static str]);

/// The undo key and the redo key.
const KEYS: [Key; 2] = if cfg!(target_os = "macos") {
    [("z", &["cmd"]), ("z", &["cmd", "shift"])]
} else {
    [("z", &["ctrl"]), ("y", &["ctrl"])]
};

/// A page on the screen and the step that a key took in it.
struct Taken {
    root: EntityUri,
    line: EntityUri,
    before: Page,
    after: Page,
}

fn take(rig: &Rig, case: &Case, number: usize) -> Result<Taken, TestCaseError> {
    let Rig {
        env,
        bounds,
        driver,
        ..
    } = *rig;
    let settle = || settle(rig);
    let press = |key: &str, with: &[&str]| press(rig, key, with);
    let root = EntityUri::block(&format!("keys{number}"));
    let above = EntityUri::block(GRAFT_PAGE_ID).to_string();
    let engine = env.engine();
    let before = block_on(write_page(
        engine,
        &above,
        &root,
        &case.lines,
        &async |root: &EntityUri| {
            env.settle().await;
            read(env, root).await
        },
    ));
    settle();

    let [step] = &case.steps[..] else {
        panic!("a case of the keys has one step");
    };
    let line = match step {
        PageStep::Join(line) | PageStep::Split { line, .. } => &before[0][line + 1],
        other => panic!("no key for {other:?}"),
    };
    let painted = painted_texts(bounds, line.id.as_str());
    prop_assert!(
        !painted.is_empty(),
        "the line is on the screen before the key"
    );
    block_on(driver.click_entity(&line.id, "main")).expect("click the line");
    settle();
    match step {
        PageStep::Split { at, .. } => {
            press("end", &[]);
            for _ in *at..line.content.chars().count() {
                press("left", &[]);
            }
            press("enter", &[]);
        }
        _ => {
            press("home", &[]);
            press("backspace", &[]);
        }
    }
    settle();
    let after = block_on(read(env, &root));
    wrote_the_texts(step, &before, &after).map_err(|e| {
        let painted = painted_texts(bounds, line.id.as_str());
        let focus = rig.engine.focused_block();
        TestCaseError::fail(format!("{e}; focus {focus:?}, the line paints {painted:?}"))
    })?;
    let line = line.id.clone();
    Ok(Taken {
        root,
        line,
        before,
        after,
    })
}

fn run(rig: &Rig, case: &Case, number: usize) -> Result<(), TestCaseError> {
    let Taken {
        root,
        line,
        before,
        after,
    } = take(rig, case, number)?;
    let step = &case.steps[0];
    let env = rig.env;
    let settle = || settle(rig);
    let press = |key: &str, with: &[&str]| press(rig, key, with);
    let shown = || !painted_texts(rig.bounds, line.as_str()).is_empty();
    let [undo, redo] = KEYS;
    for round in 1..=2 {
        press(undo.0, undo.1);
        settle();
        let page = block_on(read(env, &root));
        same(&before, &page, format!("undo key, round {round}, {step:?}"))?;
        prop_assert!(shown(), "the line is on the screen after the undo key");
        press(redo.0, redo.1);
        settle();
        let page = block_on(read(env, &root));
        same(&after, &page, format!("redo key, round {round}, {step:?}"))?;
    }
    Ok(())
}

fn delete_page(rig: &Rig, number: usize) {
    let root = EntityUri::block(&format!("keys{number}"));
    let gone = [("id".into(), root.to_string().into())]
        .into_iter()
        .collect();
    block_on(rig.env.engine().execute_operation(
        &EntityName::new("block"),
        "delete_subtree",
        gone,
        OpOrigin::Sync,
    ))
    .expect("delete the page of the case");
    settle_frame(rig.app, rig.bounds, rig.env, SETTLE_DEADLINE);
}

fn keys_take_a_step_back(editor: Editor, suffix: &str, title: &'static str) {
    with_two_painted_rows(editor, suffix, title, |rig| {
        let number = std::cell::Cell::new(0);
        let next = |case: &Case| {
            number.set(number.get() + 1);
            let result = run(rig, case, number.get());
            // Rows below the edge of the window are not painted, so a red case
            // must not leave its page to the smaller ones.
            delete_page(rig, number.get());
            result
        };
        let red: Vec<String> = key_examples()
            .iter()
            .filter_map(|case| Some(format!("{}: {}", case.name, next(case).err()?)))
            .collect();
        assert!(red.is_empty(), "{}", red.join("\n"));
        let config = ProptestConfig {
            cases: 8,
            max_shrink_iters: 8,
            failure_persistence: None,
            ..ProptestConfig::default()
        };
        proptest!(config, |(case in key_cases())| {
            next(&case)?;
        });
    });
}

#[test]
fn the_undo_key_takes_back_a_backspace_and_an_enter_sqlonly() {
    keys_take_a_step_back(
        Editor::Sql,
        "keys-sql",
        "Holon-TestPlatform-UndoKeys-SqlOnly",
    );
}

#[test]
fn the_undo_key_takes_back_a_backspace_and_an_enter_loro_operations() {
    keys_take_a_step_back(
        Editor::LoroOperations,
        "keys-loro",
        "Holon-TestPlatform-UndoKeys-Loro",
    );
}

/// The text above ends in a blank that a file left, so the undo of the
/// Backspace cuts it and the redo is refused. The property of
/// `person_undo_page` draws this state; here is only what the window says.
#[test]
fn a_refused_redo_tells_the_person_that_the_line_is_not_joined_again() {
    with_two_painted_rows(
        Editor::Sql,
        "keys-refused",
        "Holon-TestPlatform-UndoKeys-RefusedRedo",
        |rig| {
            let told = || {
                let stack = rig.bounds.element_info(DEGRADED_TOAST_STACK);
                stack.and_then(|stack| stack.displayed_text.map(|text| text.to_string()))
            };
            let taken = take(rig, &join_below_a_blank_of_a_file(), 1);
            let page = taken.unwrap_or_else(|e| panic!("the Backspace: {e}"));
            let [undo, redo] = KEYS;
            press(rig, undo.0, undo.1);
            settle(rig);
            let undone = block_on(read(rig.env, &page.root));
            assert_eq!(undone[0].len(), page.before[0].len(), "the undo key");
            assert_eq!(told(), None, "nothing to tell before the redo key");

            press(rig, redo.0, redo.1);
            settle(rig);
            let now = block_on(read(rig.env, &page.root));
            same(&undone, &now, "the redo key".into()).unwrap_or_else(|e| panic!("{e}"));
            let told = told().expect("a notice on the screen");
            println!("the window says: {told}");
            assert!(told.contains("can no longer be redone"), "{told}");
            assert!(!told.contains("undone"), "the undo did its work: {told}");
        },
    );
}
