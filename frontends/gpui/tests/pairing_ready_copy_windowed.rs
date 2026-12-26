//! A copy of another device that waits for the next start of Holon is shown in
//! the Settings "Devices" section, with a button that restarts Holon and a
//! Cancel that takes the copy back, in REAL windows over REAL sessions.
//!
//! @pbt kind windowed
//! @pbt covers pairing-ready-copy — the line and its two buttons are painted ⇔
//! a copy waits on the disk, in each window of the session; the button asks
//! for a restart and changes nothing itself; Cancel removes the copy

use std::cell::Cell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use gpui::ClipboardItem;
use gpui::TestApp;
use holon_api::EntityName;
use holon_api::Value;
use holon_frontend::geometry::ElementInfo;
use holon_gpui::running_session::RunningSession;
use holon_gpui::running_session::SessionSlot;
use holon_loro::pairing_swap::MARKER_NAME;
use holon_loro::pairing_swap::STAGING_PREFIX;
use holon_mcp::server::InteractionEvent;
use proptest::prelude::*;

use crate::window_joins_session_windowed_pbt::EndAfter;
use crate::window_joins_session_windowed_pbt::Vault;
use crate::window_joins_session_windowed_pbt::boot;
use crate::window_joins_session_windowed_pbt::end;
use crate::window_joins_session_windowed_pbt::mcp;
use crate::window_joins_session_windowed_pbt::open;
use crate::window_joins_session_windowed_pbt::wait_for;

/// Bounds ids of the section, spelled out so that the test compiles, and goes
/// red, on a build without the line.
const SETTINGS_GEAR: &str = "settings-gear";
const PASTE: &str = "pairing-paste";
const CONFIRM_ADOPT: &str = "pairing-confirm-adopt";
const STATUS: &str = "pairing-status";
const READY: &str = "pairing-ready";
const RESTART: &str = "pairing-restart";
const CANCEL_JOIN: &str = "pairing-cancel-join";
const TEXT: &str = "The copy is here. Holon finishes it at the next start.";

/// A step that the present state does not offer is skipped.
#[derive(Clone, Copy, Debug)]
enum Step {
    Join,
    Restart,
    Cancel,
    /// An agent takes the copy back; the section says so when it opens again.
    CancelElsewhere,
    ReopenSettings,
    NextWindow,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        2 => Just(Step::Join),
        2 => Just(Step::Restart),
        1 => Just(Step::Cancel),
        1 => Just(Step::CancelElsewhere),
        1 => Just(Step::ReopenSettings),
        2 => Just(Step::NextWindow),
    ]
}

fn device_op(on: &RunningSession, op: &str, params: &[(&str, &str)]) -> anyhow::Result<Value> {
    let params: HashMap<String, Value> = params
        .iter()
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
        .collect();
    let run = on
        .session
        .execute_operation(&EntityName::new("device"), op, params);
    let outcome = on.rt_handle.block_on(run)?;
    Ok(outcome.response.unwrap_or(Value::Null))
}

/// The names of all that lies below `dir`. A folder that goes away during the
/// read is one of a store that works.
fn names_below(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut names = vec![];
    for entry in entries.flatten() {
        names.push(entry.file_name().to_string_lossy().into_owned());
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            names.extend(names_below(&entry.path()));
        }
    }
    names
}

/// Whether a marker and the copy that it names lie below `root`.
fn waits_on_disk(root: &Path) -> bool {
    let names = names_below(root);
    let marker = names.iter().any(|n| n == MARKER_NAME);
    let copy = names.iter().any(|n| n.starts_with(STAGING_PREFIX));
    assert_eq!(marker, copy, "a marker without its copy, or a copy alone");
    marker
}

struct Screen<'a> {
    joiner: &'a RunningSession,
    owner: &'a RunningSession,
    vault: &'a Vault,
    /// `None` only between two windows.
    app: Option<TestApp>,
    restarts: Rc<Cell<usize>>,
    waits: bool,
    offered: bool,
}

impl Screen<'_> {
    fn element(&self, id: &str) -> Option<ElementInfo> {
        let geometry = self.joiner.debug.geometry.get()?;
        let mut all = geometry.all_elements().into_iter();
        all.find(|(known, _)| known.as_str() == id).map(|(_, e)| e)
    }

    fn text(&self, id: &str) -> Option<String> {
        self.element(id)?.displayed_text.map(|t| t.to_string())
    }

    fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let mut app = self.app.take().expect("a window is open");
        wait_for(&mut app, self.joiner, what, || done(self));
        self.app = Some(app);
    }

    fn open_window(&mut self) {
        let mut app = open(self.joiner);
        let restarts = self.restarts.clone();
        app.update(|cx| {
            cx.on_app_restart(move |_| restarts.set(restarts.get() + 1))
                .detach()
        });
        self.app = Some(app);
        self.click(SETTINGS_GEAR);
        self.wait("Settings is open", |s| s.element(PASTE).is_some());
    }

    /// Clicks `id`, after a scroll of the modal until it lies in the window.
    fn click(&mut self, id: &str) {
        self.wait(&format!("{id} is painted"), |s| s.element(id).is_some());
        let app = self.app.as_mut().expect("a window is open");
        let (width, height) = app.update(|cx| {
            let window = cx.windows()[0];
            let size = window.update(cx, |_, w, _| w.viewport_size());
            let size = size.expect("the window lives");
            (f32::from(size.width), f32::from(size.height))
        });
        for _ in 0..40 {
            let info = self.element(id).expect("painted above");
            let app = self.app.as_mut().expect("a window is open");
            if info.shows_full_line() {
                let click = InteractionEvent::MouseClick {
                    position: info.center(),
                    button: "left".into(),
                    modifiers: vec![],
                };
                mcp(app, self.joiner, click);
                return;
            }
            let above = info.clip.layout.y < info.clip.content_area.y;
            let middle = (width / 2.0, height / 2.0);
            let over_the_modal = InteractionEvent::MouseMove {
                position: middle,
                pressed_button: None,
                modifiers: vec![],
            };
            mcp(app, self.joiner, over_the_modal);
            let scroll = InteractionEvent::ScrollWheel {
                position: middle,
                delta: (0.0, if above { 3.0 } else { -3.0 }),
                modifiers: vec![],
            };
            mcp(app, self.joiner, scroll);
            app.run_until_parked();
        }
        let geometry = self.element(id).map(|e| e.visibility_geometry());
        panic!("no scroll brings {id} into the window: {geometry:?}");
    }

    fn reopen_settings(&mut self) {
        // The gear of an open Settings closes it.
        self.click(SETTINGS_GEAR);
        self.wait("Settings is closed", |s| s.element(PASTE).is_none());
        self.click(SETTINGS_GEAR);
        self.wait("Settings is open", |s| s.element(PASTE).is_some());
    }

    fn join(&mut self) {
        if self.offered {
            device_op(self.owner, "pair_cancel", &[]).expect("withdraw the last offer");
        }
        let offer = device_op(self.owner, "pair_offer", &[("capability", "write")]);
        self.offered = true;
        let Value::String(json) = offer.expect("the owner offers an invite") else {
            panic!("pair_offer answers with no text");
        };
        let offer: serde_json::Value = serde_json::from_str(&json).expect("the offer is JSON");
        let invite = offer["invite"].as_str().expect("the invite").to_string();
        let app = self.app.as_ref().expect("a window is open");
        app.write_to_clipboard(ClipboardItem::new_string(invite));
        self.click(PASTE);
        self.click(CONFIRM_ADOPT);
        let root = self.vault.root.parent().expect("the device's folder");
        let root = root.to_path_buf();
        self.wait("the copy is on the disk", |_| {
            names_below(&root).iter().any(|n| n == MARKER_NAME)
        });
    }

    fn act(&mut self, step: Step) {
        match step {
            Step::Join if !self.waits => {
                self.join();
                self.waits = true;
            }
            Step::Restart if self.waits => {
                let before = self.restarts.get();
                self.click(RESTART);
                self.wait("the button asks for a restart", |s| {
                    s.restarts.get() == before + 1
                });
            }
            Step::Cancel if self.waits => {
                self.click(CANCEL_JOIN);
                self.waits = false;
            }
            Step::CancelElsewhere if self.waits => {
                device_op(self.joiner, "pair_cancel_join", &[]).expect("the cancel");
                self.waits = false;
                self.reopen_settings();
            }
            Step::ReopenSettings => self.reopen_settings(),
            Step::NextWindow => {
                let app = self.app.take().expect("a window is open");
                end(app, EndAfter::Rest, self.joiner);
                self.open_window();
            }
            Step::Join | Step::Restart | Step::Cancel | Step::CancelElsewhere => return,
        }
        self.check(step);
    }

    fn check(&mut self, after: Step) {
        let waits = self.waits;
        self.wait(
            &format!("after {after:?} the section says that a copy waits: {waits}"),
            |s| s.element(READY).is_some() == waits,
        );
        for id in [RESTART, CANCEL_JOIN] {
            assert_eq!(self.element(id).is_some(), waits, "{id} after {after:?}");
        }
        if let Some(line) = self.text(READY) {
            assert!(line.contains(TEXT), "the line after {after:?}: {line}");
        }
        assert_eq!(self.text(STATUS), None, "no error after {after:?}");
        let root = self.vault.root.parent().expect("the device's folder");
        assert_eq!(waits_on_disk(root), waits, "the disk after {after:?}");
    }
}

/// A test program has no grant for the keychain, and a device without its key
/// offers no invite.
fn keep_keys_in_memory() {
    // SAFETY: the test's first act, before a session or a window has a thread.
    unsafe { std::env::set_var(holon_secrets::BACKEND_ENV, "memory") };
}

#[test]
fn a_ready_copy_is_shown_until_it_is_cancelled() {
    keep_keys_in_memory();
    let (_owner_vault, owner) = boot(Box::leak(Box::new(SessionSlot::new())));
    let (vault, joiner) = boot(Box::leak(Box::new(SessionSlot::new())));
    let (owner, joiner): (Arc<RunningSession>, Arc<RunningSession>) = (owner, joiner);
    let mut screen = Screen {
        joiner: &joiner,
        owner: &owner,
        vault: &vault,
        app: None,
        restarts: Rc::default(),
        waits: false,
        offered: false,
    };
    screen.open_window();
    let fixed = [
        Step::Join,
        Step::Restart,
        Step::ReopenSettings,
        Step::NextWindow,
        Step::Restart,
        Step::Cancel,
        Step::NextWindow,
        Step::Join,
        Step::CancelElsewhere,
    ];
    for step in fixed {
        screen.act(step);
    }

    // The cases go on in the state that the last one left: a boot of two
    // devices costs more than a case.
    let screen = std::cell::RefCell::new(screen);
    proptest!(ProptestConfig {
        cases: 6,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..ProptestConfig::default()
    },
    |(steps in prop::collection::vec(step(), 1..=6))| {
        eprintln!("ready copy case: {steps:?}");
        for step in steps {
            screen.borrow_mut().act(step);
        }
    });
    let app = screen.into_inner().app.expect("a window is open");
    end(app, EndAfter::Rest, &joiner);
}
