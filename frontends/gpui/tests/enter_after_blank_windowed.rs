//! Probe: Enter after a blank typed at the end of a new line.

use std::time::Duration;
use std::time::Instant;

use holon_api::EntityUri;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
use holon_integration_tests::pbt::window_slice::seed::graft_displayed_text_tree;

use crate::pbt_harness::window::Booted;
use crate::pbt_harness::window::Win;
use crate::pbt_harness::window::boot;
use crate::pbt_harness::window::painted;
use crate::pbt_harness::window::text_box;

const WIDTH: f32 = 700.0;
const HEIGHT: f32 = 800.0;

fn key(win: &Win<'_>, k: &str) {
    let ks = gpui::Keystroke::parse(k).unwrap_or_else(|e| panic!("key {k:?}: {e:?}"));
    let window = win.window;
    win.app.borrow_mut().update(|cx| {
        window
            .update(cx, |_, window, cx| {
                window.dispatch_keystroke(ks.clone(), cx)
            })
            .expect("the window is alive for a key")
    });
}

fn rows(win: &Win<'_>) -> usize {
    win.runtime
        .block_on(win.env.query_sql("SELECT id FROM block_raw"))
        .expect("count the rows")
        .len()
}

fn stored(win: &Win<'_>, id: &EntityUri) -> Option<String> {
    win.runtime
        .block_on(
            win.env
                .query_sql(&format!("SELECT content FROM block_raw WHERE id = '{id}'")),
        )
        .unwrap_or_else(|e| panic!("read {id}: {e:#}"))
        .first()
        .map(|row| {
            row.get("content")
                .and_then(|v| v.as_string())
                .unwrap_or_default()
                .to_string()
        })
}

fn settle_all(win: &Win<'_>) {
    win.settle();
    win.runtime.block_on(win.env.settle());
    win.settle();
}

/// A focused editor of a line other than `other`, within 10 s.
fn new_editor(win: &Win<'_>, other: &EntityUri) -> Option<EntityUri> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        win.settle();
        let focused = win.focused().filter(|id| id != other).filter(|id| {
            painted(&win.elements(), id, "editable_text").is_some_and(|el| el.focused == Some(true))
        });
        if focused.is_some() {
            return focused;
        }
        if Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn enter_after(win: &Win<'_>, n: usize, typed: &str, part: &str) -> bool {
    let name = format!("blank-{n}");
    win.runtime
        .block_on(win.env.create_block(&name, GRAFT_PAGE_ID, "alpha"))
        .unwrap_or_else(|e| panic!("graft {name}: {e:#}"));
    settle_all(win);
    win.edit(&name, WIDTH);
    key(win, "end");
    win.settle();
    key(win, "enter");
    let first = EntityUri::block(&name);
    let line = new_editor(win, &first)
        .unwrap_or_else(|| panic!("the first Enter on {name} gave no new editor"));
    for c in typed.chars() {
        match c {
            ' ' => key(win, "space"),
            c => key(win, &c.to_string()),
        }
    }
    settle_all(win);
    std::thread::sleep(Duration::from_millis(300));
    settle_all(win);
    let shown = text_box(&win.elements(), &line).and_then(|t| t.displayed_text.clone());
    let stored_before = stored(win, &line);
    let before = rows(win);
    key(win, "enter");
    let next = new_editor(win, &line);
    settle_all(win);
    eprintln!(
        "[main enter] {part}, typed {typed:?}: editor showed {shown:?}, store {stored_before:?}; \
         rows {before} -> {}; new editor with focus {next:?}; focused {:?}; line stored {:?}; \
         new line stored {:?}",
        rows(win),
        win.focused(),
        stored(win, &line),
        next.as_ref().map(|id| stored(win, id)),
    );
    win.blur();
    next.is_some()
}

fn run(title: &'static str, loro: bool) {
    let Booted {
        mut app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    } = boot(title, loro);
    runtime
        .block_on(graft_displayed_text_tree(&env))
        .expect("graft the main-panel tree");
    runtime.block_on(env.settle());
    let part = if loro { "with Loro" } else { "without Loro" };
    let lost = {
        let win = Win {
            app: std::cell::RefCell::new(&mut app),
            window,
            bounds: &bounds,
            runtime: &runtime,
            env: &env,
        };
        win.resize(WIDTH, HEIGHT);
        [" ", "word "]
            .iter()
            .enumerate()
            .filter(|(n, typed)| !enter_after(&win, *n, typed, part))
            .map(|(_, typed)| *typed)
            .collect::<Vec<_>>()
    };
    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
    .shutdown();
    assert!(lost.is_empty(), "{part}: Enter lost after {lost:?}");
}

#[test]
fn enter_after_a_blank_with_loro() {
    run("Holon-Enter-After-Blank-Loro", true);
}

#[test]
fn enter_after_a_blank_without_loro() {
    run("Holon-Enter-After-Blank-Sql", false);
}
