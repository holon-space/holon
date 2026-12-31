//! Probe: "word", Enter, "n" typed at once while the write of "d" waits at
//! the store.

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

fn shown(win: &Win<'_>, id: &EntityUri) -> Option<String> {
    text_box(&win.elements(), id).and_then(|t| t.displayed_text.clone())
}

/// `(old line, new line)` as stored at rest.
fn enter_then_letter(win: &Win<'_>, part: &str) -> (Option<String>, Option<String>) {
    let name = "enter-then-letter";
    win.runtime
        .block_on(win.env.create_block(name, GRAFT_PAGE_ID, "alpha"))
        .unwrap_or_else(|e| panic!("graft {name}: {e:#}"));
    settle_all(win);
    win.edit(name, WIDTH);
    key(win, "end");
    win.settle();
    key(win, "enter");
    let first = EntityUri::block(name);
    let line = new_editor(win, &first)
        .unwrap_or_else(|| panic!("the first Enter on {name} gave no new editor"));
    for c in ["w", "o", "r"] {
        key(win, c);
        settle_all(win);
    }
    let hold = win.env.engine().dispatch_hold().clone();
    hold.hold_next("block", "set_field");
    key(win, "d");
    let deadline = Instant::now() + Duration::from_secs(10);
    while hold.parked() != 1 {
        assert!(
            Instant::now() < deadline,
            "{part}: the write of \"d\" never waited at the store"
        );
        win.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
    key(win, "enter");
    key(win, "n");
    win.runtime
        .block_on(hold.release(1, Duration::from_secs(10)))
        .unwrap_or_else(|e| panic!("{part}: release: {e:#}"));
    let next = new_editor(win, &line);
    settle_all(win);
    std::thread::sleep(Duration::from_millis(300));
    settle_all(win);
    let old = stored(win, &line);
    let new = next.as_ref().and_then(|id| stored(win, id));
    eprintln!(
        "[main enter then letter] {part}: old line stored {old:?} shows {:?}; new line {next:?} \
         stored {new:?} shows {:?}; focused {:?}",
        shown(win, &line),
        next.as_ref().and_then(|id| shown(win, id)),
        win.focused(),
    );
    win.blur();
    (old, new)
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
    let (old, new) = {
        let win = Win {
            app: std::cell::RefCell::new(&mut app),
            window,
            bounds: &bounds,
            runtime: &runtime,
            env: &env,
        };
        win.resize(WIDTH, HEIGHT);
        enter_then_letter(&win, part)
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
    assert_eq!(
        (old.as_deref(), new.as_deref()),
        (Some("word"), Some("n")),
        "{part}: (old line, new line)"
    );
}

#[test]
fn enter_then_letter_with_loro() {
    run("Holon-Enter-Then-Letter-Loro", true);
}

#[test]
fn enter_then_letter_without_loro() {
    run("Holon-Enter-Then-Letter-Sql", false);
}
