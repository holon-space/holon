//! A person changes the address of a link by one letter, or copies the words
//! of a bold line and pastes them over it without the format, leaves the line
//! and presses the undo key, the redo key and the undo key. Each undo gives
//! the line back with its marks, and no other line changes. The keys go into
//! a real window; the editor saves as the app does.
//!
//! Before the act the person types a letter into another row, so each undo
//! press has a step to take: the act when it changed the store, else that
//! letter. The headless property of the same acts is `typed_over_line`.
//!
//! @pbt kind windowed
//! @pbt covers undo-marks — the undo and redo keys take back a changed link
//! address and words pasted without their format, in both block stores

use std::time::Duration;

use futures::executor::block_on;
use holon::testing::person_undo_page::Page;
use holon::testing::person_undo_page::same;
use holon::testing::person_undo_page::write_page;
use holon_api::Block;
use holon_api::EntityName;
use holon_api::EntityRef;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::OpOrigin;
use holon_frontend::dispatch_journal::DispatchOutcome;
use holon_frontend::dispatch_journal::WINDOW_REGISTRY;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::user_driver::UserDriver;
use holon_gpui::window_key_bindings;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
use proptest::prelude::*;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::pause;
use crate::pbt_harness::windowed_wide::SETTLE_DEADLINE;
use crate::undo_keys_give_the_line_back_windowed::read;
use crate::undo_survives_blur_windowed::Editor;
use crate::undo_survives_blur_windowed::Rig;
use crate::undo_survives_blur_windowed::painted_texts;
use crate::undo_survives_blur_windowed::settle_frame;
use crate::undo_survives_blur_windowed::with_two_painted_rows;

const LINK: &str = "see [[https://example.org/a][one two]]";
const RETARGETED: &str = "see [[https://example.org/ax][one two]]";
const BOLD: &str = "*one two*";
const WORDS: &str = "one two";

/// Longer than the text undo merge interval, so the letter in the other row
/// and the act are two steps.
const PAST_MERGE_WINDOW: Duration = Duration::from_millis(700);

#[derive(Clone, Copy, Debug)]
enum Act {
    /// One letter more at the end of the address of the link.
    Retarget,
    /// The words of the bold line copied and pasted over the whole line.
    PasteWords,
}

#[derive(Clone, Copy, Debug)]
struct Cell {
    act: Act,
    /// The place of the act's line in the page.
    at: usize,
    /// The other two lines, by their number in [`other`].
    others: [usize; 2],
}

fn link(start: usize, end: usize, url: &str, label: &str) -> MarkSpan {
    let target = EntityRef::External { url: url.into() };
    let label = label.into();
    MarkSpan::new(start, end, InlineMark::Link { target, label })
}

fn line(content: &str, marks: Option<Vec<MarkSpan>>) -> Block {
    Block {
        content: content.into(),
        marks,
        ..Block::default()
    }
}

/// A line that no act touches.
fn other(number: usize) -> Block {
    match number {
        0 => line("alpha", None),
        1 => line(
            "beta gamma",
            Some(vec![MarkSpan::new(0, 4, InlineMark::Bold)]),
        ),
        _ => line(
            "delta epsilon",
            Some(vec![link(0, 5, "https://example.org/b", "delta")]),
        ),
    }
}

fn lines(cell: &Cell) -> Vec<Block> {
    let acted = match cell.act {
        Act::Retarget => line(
            "see one two",
            Some(vec![link(4, 11, "https://example.org/a", WORDS)]),
        ),
        Act::PasteWords => line(WORDS, Some(vec![MarkSpan::new(0, 7, InlineMark::Bold)])),
    };
    let mut lines: Vec<Block> = cell.others.iter().map(|n| other(*n)).collect();
    lines.insert(cell.at, acted);
    lines
}

fn cells() -> impl Strategy<Value = Cell> {
    let act = prop_oneof![Just(Act::Retarget), Just(Act::PasteWords)];
    (act, 0..3usize, [0..3usize, 0..3usize]).prop_map(|(act, at, others)| Cell { act, at, others })
}

fn examples() -> [Cell; 2] {
    [
        Cell {
            act: Act::Retarget,
            at: 1,
            others: [0, 2],
        },
        Cell {
            act: Act::PasteWords,
            at: 0,
            others: [1, 0],
        },
    ]
}

/// A key as the window binds it on this machine.
struct Key {
    action: &'static str,
    key: String,
    with: Vec<String>,
}

fn bound(action: &'static str) -> Key {
    let row = window_key_bindings()
        .into_iter()
        .find(|row| row.action == action)
        .unwrap_or_else(|| panic!("the window binds {action}"));
    let mut parts: Vec<String> = row.chord.split('-').map(str::to_string).collect();
    let key = parts.pop().expect("a chord has a key");
    Key {
        action,
        key,
        with: parts,
    }
}

fn settle(rig: &Rig) {
    settle_frame(rig.app, rig.bounds, rig.env, SETTLE_DEADLINE);
}

fn press(rig: &Rig, key: &str, with: &[&str]) {
    block_on(rig.driver.send_raw_keystroke(key, with))
        .unwrap_or_else(|e| panic!("{with:?} {key}: {e:#}"));
}

fn click(rig: &Rig, id: &EntityUri) {
    block_on(rig.driver.click_entity(id, "main")).unwrap_or_else(|e| panic!("click {id}: {e:#}"));
    settle(rig);
}

/// What the focused editor of `id` shows.
fn shown(rig: &Rig, id: &EntityUri) -> Result<String, TestCaseError> {
    let painted = painted_texts(rig.bounds, id.as_str());
    let text = painted.first().map(|t| t.trim_end().to_string());
    prop_assert!(
        text.is_some()
            && painted
                .iter()
                .all(|t| t.trim_end() == text.as_deref().unwrap()),
        "the editor of {id} paints {painted:?}"
    );
    Ok(text.unwrap())
}

/// What every line paints while no line of the page has the focus.
fn painted(rig: &Rig, page: &Page) -> Vec<Vec<String>> {
    page[0][1..]
        .iter()
        .map(|line| painted_texts(rig.bounds, line.id.as_str()))
        .collect()
}

/// One state of the page and of the other row, and what the screen shows in it.
struct State {
    page: Page,
    anchor: String,
    painted: Vec<Vec<String>>,
    editor: String,
}

fn anchor_text(rig: &Rig, anchor: &EntityUri) -> String {
    block_on(read(rig.env, anchor))[0][0].content.clone()
}

/// The screen and the stores hold `want`. The editor is looked at by a click
/// into the line and a click back into the other row, which must write nothing.
fn holds(
    rig: &Rig,
    root: &EntityUri,
    acted: &EntityUri,
    anchor: &EntityUri,
    want: &State,
    when: &str,
) -> Result<(), TestCaseError> {
    same(
        &want.page,
        &block_on(read(rig.env, root)),
        format!("{when}: the page"),
    )?;
    prop_assert_eq!(
        &anchor_text(rig, anchor),
        &want.anchor,
        "{}: the other row",
        when
    );
    prop_assert_eq!(
        &painted(rig, &want.page),
        &want.painted,
        "{}: the painted lines",
        when
    );
    click(rig, acted);
    prop_assert_eq!(&shown(rig, acted)?, &want.editor, "{}: the editor", when);
    click(rig, anchor);
    same(
        &want.page,
        &block_on(read(rig.env, root)),
        format!("{when}: the page after a look into the editor"),
    )?;
    Ok(())
}

fn run(rig: &Rig, cell: &Cell, number: usize) -> Result<(), TestCaseError> {
    let env = rig.env;
    let root = EntityUri::block(&format!("marks{number}"));
    let above = EntityUri::block(GRAFT_PAGE_ID).to_string();
    let before = block_on(write_page(
        env.engine(),
        &above,
        &root,
        &lines(cell),
        &async |root: &EntityUri| {
            env.settle().await;
            read(env, root).await
        },
    ));
    settle(rig);
    let acted = before[0][cell.at + 1].id.clone();
    // ALLOW(entity_uri_from_raw): the seed grafts this bare id; schemed here.
    let anchor = EntityUri::from_raw(rig.blur_id);
    let painted_before = painted(rig, &before);
    prop_assert!(
        painted_before.iter().all(|texts| !texts.is_empty()),
        "every line is on the screen before the keys: {painted_before:?}"
    );

    let anchor_before = anchor_text(rig, &anchor);
    click(rig, &anchor);
    press(rig, "end", &[]);
    press(rig, "q", &[]);
    settle(rig);
    let anchor_typed = anchor_text(rig, &anchor);
    prop_assert_eq!(
        &anchor_typed,
        &format!("{anchor_before}q"),
        "the letter in the other row"
    );
    pause(HANG_DEADLINE.at_most(PAST_MERGE_WINDOW));

    click(rig, &acted);
    let (markup, typed) = match cell.act {
        Act::Retarget => (LINK, RETARGETED),
        Act::PasteWords => (BOLD, WORDS),
    };
    prop_assert_eq!(&shown(rig, &acted)?, markup, "the editor before the act");
    match cell.act {
        Act::Retarget => {
            press(rig, "end", &[]);
            for _ in 0.."][one two]]".chars().count() {
                press(rig, "left", &[]);
            }
            press(rig, "x", &[]);
        }
        Act::PasteWords => {
            press(rig, "home", &[]);
            press(rig, "right", &[]);
            for _ in 0..WORDS.chars().count() {
                press(rig, "right", &["shift"]);
            }
            press(rig, "c", &["secondary"]);
            press(rig, "home", &[]);
            press(rig, "end", &["shift"]);
            press(rig, "v", &["secondary"]);
        }
    }
    settle(rig);
    // The table keeps the format of words that come back unchanged, and the
    // editor shows it at once.
    let now = shown(rig, &acted)?;
    prop_assert!(
        now == typed || now == markup,
        "the editor after the act: {now:?}"
    );
    click(rig, &anchor);
    let focused = rig.engine.focused_block();
    prop_assert_eq!(focused.as_ref(), Some(&anchor), "the click leaves the line");

    let after = block_on(read(env, &root));
    let changed = same(&before, &after, String::new()).is_err();
    if let Act::Retarget = cell.act {
        prop_assert!(changed, "the store holds the new address");
    }
    let beside = |page: &Page| -> Page {
        let mut page = page.clone();
        page.iter_mut()
            .for_each(|copy| drop(copy.remove(cell.at + 1)));
        page
    };
    same(
        &beside(&before),
        &beside(&after),
        "the lines beside the act".into(),
    )?;
    click(rig, &acted);
    let editor_after = shown(rig, &acted)?;
    click(rig, &anchor);
    let kept = if changed { typed } else { markup };
    prop_assert_eq!(
        editor_after.as_str(),
        kept,
        "the editor after the line was left"
    );

    let undone = State {
        page: before,
        anchor: if changed {
            anchor_typed.clone()
        } else {
            anchor_before.clone()
        },
        painted: painted_before,
        editor: markup.to_string(),
    };
    let redone = State {
        painted: painted(rig, &after),
        page: after,
        anchor: anchor_typed,
        editor: editor_after,
    };
    let journal = rig
        .engine
        .dispatch_journal()
        .expect("the engine journals its dispatches");
    let [undo, redo] = [bound("undo"), bound("redo")];
    for (key, want) in [(&undo, &undone), (&redo, &redone), (&undo, &undone)] {
        let mark = journal.mark();
        let with: Vec<&str> = key.with.iter().map(String::as_str).collect();
        press(rig, &key.key, &with);
        settle(rig);
        let ran = journal.since(mark).expect("read the dispatch journal");
        prop_assert!(
            ran.iter().any(|d| d.entity_name == WINDOW_REGISTRY
                && d.op_name == key.action
                && d.outcome == DispatchOutcome::Succeeded),
            "the {} key ran no {}: {:?}",
            key.action,
            key.action,
            ran
        );
        let when = format!("{:?} {} after {cell:?}", key.with, key.key);
        holds(rig, &root, &acted, &anchor, want, &when)?;
        eprintln!(
            "[undo-marks] loro={} {cell:?}: {} ran, took {}",
            env.loro_enabled(),
            key.action,
            if changed { "the act" } else { "the letter" }
        );
    }
    Ok(())
}

fn delete_page(rig: &Rig, number: usize) {
    let root = EntityUri::block(&format!("marks{number}"));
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
    settle(rig);
}

fn undo_gives_the_line_back(editor: Editor, suffix: &str, title: &'static str) {
    with_two_painted_rows(editor, suffix, title, |rig| {
        let number = std::cell::Cell::new(0);
        let next = |cell: &Cell| {
            number.set(number.get() + 1);
            let result = run(rig, cell, number.get());
            delete_page(rig, number.get());
            result
        };
        let red: Vec<String> = examples()
            .iter()
            .filter_map(|cell| Some(format!("{cell:?}: {}", next(cell).err()?)))
            .collect();
        assert!(red.is_empty(), "{}", red.join("\n"));
        let config = ProptestConfig {
            cases: 8,
            max_shrink_iters: 8,
            failure_persistence: None,
            ..ProptestConfig::default()
        };
        proptest!(config, |(cell in cells())| {
            next(&cell)?;
        });
    });
}

#[test]
fn the_undo_key_gives_back_a_changed_address_and_a_lost_format_sqlonly() {
    undo_gives_the_line_back(
        Editor::Sql,
        "marks-sql",
        "Holon-TestPlatform-UndoMarks-SqlOnly",
    );
}

#[test]
fn the_undo_key_gives_back_a_changed_address_and_a_lost_format_loro_operations() {
    undo_gives_the_line_back(
        Editor::LoroOperations,
        "marks-loro",
        "Holon-TestPlatform-UndoMarks-Loro",
    );
}
