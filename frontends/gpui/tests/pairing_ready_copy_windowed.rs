//! A copy of another device that waits for the next start of Holon is shown in
//! the Settings "Devices" section, with a button that restarts Holon and a
//! Cancel that takes the copy back, in REAL windows over REAL sessions.
//!
//! @pbt kind windowed
//! @pbt covers pairing-ready-copy — the line and its two buttons are painted ⇔
//! a copy waits on the disk, in each window of the session; the bar of the
//! window that joined says it too, and nothing painted says it after a cancel;
//! the button asks for a restart and changes nothing itself; Cancel removes the
//! copy; a phone's process saves and ends, and its next start names its steps
//! and holds the text of both devices

use std::cell::Cell;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::ClipboardItem;
use gpui::TestApp;
use holon_api::EntityName;
use holon_api::Value;
use holon_frontend::geometry::ElementInfo;
use holon_frontend::starting::StartStep;
use holon_gpui::running_session::RunningSession;
use holon_gpui::running_session::SessionSlot;
use holon_gpui::running_session::process_start;
use holon_loro::pairing_swap::MARKER_NAME;
use holon_loro::pairing_swap::STAGING_PREFIX;
use holon_mcp::server::InteractionEvent;
use proptest::prelude::*;

use crate::window_joins_session_windowed_pbt::EndAfter;
use crate::window_joins_session_windowed_pbt::Vault;
use crate::window_joins_session_windowed_pbt::boot;
use crate::window_joins_session_windowed_pbt::boot_in;
use crate::window_joins_session_windowed_pbt::end;
use crate::window_joins_session_windowed_pbt::mcp;
use crate::window_joins_session_windowed_pbt::mcp_before_the_peer;
use crate::window_joins_session_windowed_pbt::open;
use crate::window_joins_session_windowed_pbt::record_steps;
use crate::window_joins_session_windowed_pbt::seed;
use crate::window_joins_session_windowed_pbt::wait_for;
use crate::window_joins_session_windowed_pbt::wait_without_window;

/// Bounds ids of the section, spelled out so that the test compiles, and goes
/// red, on a build without the line.
const SETTINGS_GEAR: &str = "settings-gear";
const PASTE: &str = "pairing-paste";
const CONFIRM_ADOPT: &str = "pairing-confirm-adopt";
const STATUS: &str = "pairing-status";
const COPYING: &str = "pairing-copying";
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
    /// An agent takes the copy back before the window hears that it is ready.
    CancelBeforeTheWindowHears,
    /// The disk cannot say whether a copy waits: an error, never "no copy".
    UnreadableMarker,
    ReopenSettings,
    NextWindow,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        2 => Just(Step::Join),
        2 => Just(Step::Restart),
        1 => Just(Step::Cancel),
        1 => Just(Step::CancelElsewhere),
        1 => Just(Step::CancelBeforeTheWindowHears),
        1 => Just(Step::UnreadableMarker),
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

fn invite_of(owner: &RunningSession) -> String {
    let offer = device_op(owner, "pair_offer", &[("capability", "write")]);
    let Value::String(json) = offer.expect("the owner offers an invite") else {
        panic!("pair_offer answers with no text");
    };
    let offer: serde_json::Value = serde_json::from_str(&json).expect("the offer is JSON");
    offer["invite"].as_str().expect("the invite").to_string()
}

fn write_block(on: &RunningSession, content: &str) {
    let id = format!("block:{}", content.replace(' ', "-"));
    let params = HashMap::from([
        ("id".to_string(), Value::String(id)),
        ("content".to_string(), Value::String(content.to_string())),
        (
            "content_type".to_string(),
            holon_api::ContentType::Text.into(),
        ),
        ("parent_id".to_string(), Value::String("block:gpage".into())),
    ]);
    let create = on
        .session
        .execute_operation(&EntityName::new("block"), "create", params);
    on.rt_handle.block_on(create).expect("the create");
}

/// All that lies below `dir`. A folder that goes away during the read is one
/// of a store that works.
fn paths_below(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut paths = vec![];
    for entry in entries.flatten() {
        paths.push(entry.path());
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            paths.extend(paths_below(&entry.path()));
        }
    }
    paths
}

/// The path below `dir` whose name is the wanted one.
fn path_below(dir: &Path, wanted: impl Fn(&str) -> bool) -> Option<PathBuf> {
    paths_below(dir).into_iter().find(|p| {
        let name = p.file_name().expect("an entry has a name");
        wanted(&name.to_string_lossy())
    })
}

/// Whether a marker and the copy that it names lie below `root`.
fn waits_on_disk(root: &Path) -> bool {
    let marker = path_below(root, |n| n == MARKER_NAME).is_some();
    let copy = path_below(root, |n| n.starts_with(STAGING_PREFIX)).is_some();
    assert_eq!(marker, copy, "a marker without its copy, or a copy alone");
    marker
}

fn window_size(app: &mut TestApp) -> (f32, f32) {
    app.update(|cx| {
        let window = cx.windows()[0];
        let size = window.update(cx, |_, w, _| w.viewport_size());
        let size = size.expect("the window lives");
        (f32::from(size.width), f32::from(size.height))
    })
}

struct Screen<'a> {
    joiner: &'a Arc<RunningSession>,
    owner: &'a RunningSession,
    vault: &'a Vault,
    /// `None` only between two windows.
    app: Option<TestApp>,
    restarts: Rc<Cell<usize>>,
    waits: bool,
    /// The bar of this window said that a copy waits, and nobody took it back.
    told: bool,
    offered: bool,
}

impl Screen<'_> {
    fn element(&self, id: &str) -> Option<ElementInfo> {
        let geometry = self.joiner.debug.geometry.get()?;
        let mut all = geometry.all_elements().into_iter();
        all.find(|(known, _)| known.as_str() == id).map(|(_, e)| e)
    }

    /// The painted elements, without the section's own line, that say that a
    /// copy waits.
    fn said_beside_the_section(&self) -> Vec<String> {
        let Some(geometry) = self.joiner.debug.geometry.get() else {
            return vec![];
        };
        let mut said = vec![];
        for (id, e) in geometry.all_elements() {
            let says = e.displayed_text.is_some_and(|t| t.contains(TEXT));
            if says && id.as_str() != READY {
                said.push(id.to_string());
            }
        }
        said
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
        let click = self.click_on(id);
        let app = self.app.as_mut().expect("a window is open");
        mcp(app, self.joiner, click);
    }

    /// Scrolls `id` into the window; the click on it.
    fn click_on(&mut self, id: &str) -> InteractionEvent {
        self.wait(&format!("{id} is painted"), |s| s.element(id).is_some());
        let app = self.app.as_mut().expect("a window is open");
        let (width, height) = window_size(app);
        for _ in 0..40 {
            let info = self.element(id).expect("painted above");
            let app = self.app.as_mut().expect("a window is open");
            if info.shows_full_line() {
                return InteractionEvent::MouseClick {
                    position: info.center(),
                    button: "left".into(),
                    modifiers: vec![],
                };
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
        // Beside the panel: a click on the gear closes Settings and opens it
        // again.
        let app = self.app.as_mut().expect("a window is open");
        let beside = InteractionEvent::MouseClick {
            position: (4.0, window_size(app).1 - 4.0),
            button: "left".into(),
            modifiers: vec![],
        };
        mcp(app, self.joiner, beside);
        self.wait("Settings is closed", |s| s.element(PASTE).is_none());
        self.click(SETTINGS_GEAR);
        self.wait("Settings is open", |s| s.element(PASTE).is_some());
    }

    fn next_window(&mut self) {
        let app = self.app.take().expect("a window is open");
        end(app, EndAfter::Rest, self.joiner);
        self.told = false;
        self.open_window();
    }

    fn paste_an_invite(&mut self) {
        if self.offered {
            device_op(self.owner, "pair_cancel", &[]).expect("withdraw the last offer");
        }
        let invite = invite_of(self.owner);
        self.offered = true;
        let app = self.app.as_ref().expect("a window is open");
        app.write_to_clipboard(ClipboardItem::new_string(invite));
        self.click(PASTE);
    }

    fn marker_is_on_the_disk(&self) -> bool {
        let root = self.vault.root.parent().expect("the device's folder");
        path_below(root, |n| n == MARKER_NAME).is_some()
    }

    fn act(&mut self, step: Step) {
        match step {
            Step::Join if !self.waits => {
                self.paste_an_invite();
                self.click(CONFIRM_ADOPT);
                self.wait("the copy is on the disk", Self::marker_is_on_the_disk);
                self.waits = true;
                self.told = true;
            }
            Step::CancelBeforeTheWindowHears if !self.waits => {
                self.paste_an_invite();
                let confirm = self.click_on(CONFIRM_ADOPT);
                let mut app = self.app.take().expect("a window is open");
                mcp_before_the_peer(&mut app, self.joiner, self.owner, confirm, || {
                    self.element(COPYING).is_some()
                });
                self.app = Some(app);
                let came = wait_without_window(|| self.marker_is_on_the_disk());
                assert!(came, "the copy is on the disk");
                device_op(self.joiner, "pair_cancel_join", &[]).expect("the cancel");
                self.wait("the window heard the end of the join", |s| {
                    s.element(COPYING).is_none()
                });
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
                self.told = false;
            }
            Step::CancelElsewhere if self.waits => {
                device_op(self.joiner, "pair_cancel_join", &[]).expect("the cancel");
                self.waits = false;
                self.told = false;
                self.reopen_settings();
            }
            Step::ReopenSettings => self.reopen_settings(),
            Step::UnreadableMarker if self.waits => {
                let root = self.vault.root.parent().expect("the device's folder");
                let marker = path_below(root, |n| n == MARKER_NAME).expect("a copy waits");
                let kept = std::fs::read(&marker).expect("read the marker");
                std::fs::write(&marker, "no marker").expect("spoil the marker");
                self.next_window();
                self.wait("the section says why it cannot know", |s| {
                    s.text(STATUS).is_some()
                });
                std::fs::write(&marker, kept).expect("put the marker back");
                self.next_window();
            }
            Step::NextWindow => self.next_window(),
            Step::Join
            | Step::Restart
            | Step::Cancel
            | Step::CancelElsewhere
            | Step::CancelBeforeTheWindowHears
            | Step::UnreadableMarker => return,
        }
        self.check(step);
    }

    fn check(&mut self, after: Step) {
        let waits = self.waits;
        self.wait(
            &format!("after {after:?} the section says that a copy waits: {waits}"),
            |s| s.element(READY).is_some() == waits,
        );
        let told = self.told;
        self.wait(
            &format!("after {after:?} the bar says that a copy waits: {told}"),
            |s| s.said_beside_the_section().is_empty() != told,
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
    let (_owner_vault, owner) = boot(Box::leak(Box::new(SessionSlot::new(
        process_start().clone(),
    ))));
    let (vault, joiner) = boot(Box::leak(Box::new(SessionSlot::new(
        process_start().clone(),
    ))));
    let (owner, joiner): (Arc<RunningSession>, Arc<RunningSession>) = (owner, joiner);
    let mut screen = Screen {
        joiner: &joiner,
        owner: &owner,
        vault: &vault,
        app: None,
        restarts: Rc::default(),
        waits: false,
        told: false,
        offered: false,
    };
    screen.open_window();
    let fixed = [
        Step::Join,
        Step::Restart,
        Step::ReopenSettings,
        Step::NextWindow,
        Step::Restart,
        Step::UnreadableMarker,
        Step::Cancel,
        Step::NextWindow,
        Step::Join,
        Step::Cancel,
        Step::Join,
        Step::CancelElsewhere,
        Step::CancelBeforeTheWindowHears,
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

/// The folder of the phone, for the child process that is the phone.
const PHONE: &str = "HOLON_TEST_PHONE_FOLDER";
const OF_THE_OWNER: &str = "text of the owner";
const BEFORE_THE_COPY: &str = "text from before the copy";
const AFTER_THE_COPY: &str = "text from after the copy";

/// Joins, writes on, and ends its process as the button on a phone does.
fn phone(root: PathBuf) -> ! {
    let (_owner_vault, owner) = boot(Box::leak(Box::new(SessionSlot::new(
        process_start().clone(),
    ))));
    write_block(&owner, OF_THE_OWNER);
    seed(&root);
    let started = holon_gpui::running_session::session_slot()
        .join_or_boot(move || boot_in(&root, Default::default()));
    let phone = futures::executor::block_on(started).unwrap_or_else(|e| panic!("start: {e}"));
    write_block(&phone, BEFORE_THE_COPY);
    let join = phone.session.join_device(invite_of(&owner));
    let end = phone.rt_handle.block_on(join).expect("the join runs");
    assert_eq!(end, holon_api::JoinEnd::Ready);
    write_block(&phone, AFTER_THE_COPY);
    holon_gpui::running_session::save_and_end_process()
}

/// One fixed sequence: a process ends only once, so a drawn one would cost two
/// starts and a child for each case. No window: the button of a phone is not
/// compiled here, and what it calls is.
#[test]
fn a_phone_saves_and_ends_and_its_next_start_joins() {
    keep_keys_in_memory();
    if let Some(root) = std::env::var_os(PHONE) {
        phone(root.into());
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical tempdir");
    let child = std::process::Command::new(std::env::current_exe().expect("this program"))
        .args([
            "--exact",
            "pairing_ready_copy_windowed::a_phone_saves_and_ends_and_its_next_start_joins",
            "--nocapture",
        ])
        .env(PHONE, &root)
        .output()
        .expect("the phone starts");
    assert!(
        child.status.success(),
        "the phone ended with {}:\n{}",
        child.status,
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(waits_on_disk(&root), "the phone ended with a ready copy");
    for text in [BEFORE_THE_COPY, AFTER_THE_COPY] {
        let in_a_page = paths_below(&root).into_iter().any(|p| {
            p.extension().is_some_and(|e| e == "org")
                && std::fs::read_to_string(&p).is_ok_and(|page| page.contains(text))
        });
        assert!(
            in_a_page,
            "the phone ended before a page file held {text:?}"
        );
    }

    let slot = Box::leak(Box::new(SessionSlot::new(process_start().clone())));
    let (starting, steps) = (slot.starting().clone(), record_steps(slot.starting()));
    let started = slot.join_or_boot({
        let root = root.clone();
        move || boot_in(&root, starting)
    });
    let phone = futures::executor::block_on(started).unwrap_or_else(|e| panic!("next start: {e}"));
    let wanted = [OF_THE_OWNER, BEFORE_THE_COPY, AFTER_THE_COPY];
    let mut missing = vec![];
    wait_without_window(|| {
        let rows = phone
            .rt_handle
            .block_on(phone.session.block_query().snapshot())
            .expect("the rows");
        missing = wanted.to_vec();
        missing.retain(|text| !rows.iter_blocks().any(|b| b.content == *text));
        missing.is_empty()
    });
    assert!(missing.is_empty(), "the next start lost {missing:?}");
    assert!(!waits_on_disk(&root), "the join is finished");
    assert_eq!(
        steps.join().expect("the recorded steps"),
        [
            StartStep::Opening,
            StartStep::Joining,
            StartStep::ReadingFiles,
            StartStep::Joining
        ]
    );
}

/// What an earlier start left of a join that this start does not bring to an
/// end.
#[derive(Clone, Debug)]
enum Left {
    /// The stores are joined; these lines still have no parent.
    LinesWithoutParent(u8),
    /// A copy that is no document, so the join fails.
    CopyThatIsNoDocument(Vec<u8>),
}

fn left() -> impl Strategy<Value = Left> {
    prop_oneof![
        (1..4u8).prop_map(Left::LinesWithoutParent),
        proptest::collection::vec(any::<u8>(), 1..40).prop_map(Left::CopyThatIsNoDocument),
    ]
}

fn write_document(dir: &Path, lines: &[(Option<&str>, String)]) {
    use holon_api::EntityUri;
    use holon_loro::loro_backend::LoroBackend;
    use holon_loro::loro_backend::NewBlockWithProperties;
    std::fs::create_dir_all(dir).expect("the folder of a document");
    let blocks = lines
        .iter()
        .map(|(parent, id)| NewBlockWithProperties {
            parent_id: parent.map_or_else(EntityUri::no_parent, EntityUri::block),
            id: EntityUri::block(id),
            content: holon_api::BlockContent::text(id),
            properties: HashMap::new(),
            edges: holon_api::BlockEdges::default(),
        })
        .collect();
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(async {
        let store = holon_loro::LoroDocumentStore::new(dir.to_path_buf());
        let doc = store
            .get_doc(holon_loro::DocScope::Global)
            .await
            .expect("the document");
        LoroBackend::from_document(doc, Arc::new(holon_api::SystemClock))
            .create_blocks_with_properties(blocks)
            .await
            .expect("the lines");
        store.save_all().await.expect("the document is saved");
    });
}

fn steps_of_a_start_after(left: &Left) -> Vec<StartStep> {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical tempdir");
    seed(&root);
    let store = root.join("vault").join(".loro");
    write_document(&store, &[(None, "owner-root".to_string())]);
    let marker = holon_loro::pairing_swap::PairingMarker {
        archive: store.join("archive").join("20260905T101500Z"),
        staging: store.join(format!("{STAGING_PREFIX}20260905T101500Z")),
        owner: "owner-endpoint".to_string(),
        started_at: "2026-09-05T10:15:00Z".to_string(),
    };
    match left {
        Left::LinesWithoutParent(count) => {
            let mut lines = vec![(None, "root-layout".to_string())];
            lines.extend((0..*count).map(|n| (Some("root-layout"), format!("owed-{n}"))));
            write_document(&marker.archive, &lines);
        }
        Left::CopyThatIsNoDocument(bytes) => {
            std::fs::create_dir_all(&marker.staging).expect("the copy's folder");
            std::fs::write(
                holon_loro::pairing_swap::global_snapshot(&marker.staging),
                bytes,
            )
            .expect("the copy");
        }
    }
    holon_loro::pairing_swap::write_marker(&store, &marker).expect("the marker");
    let slot = Box::leak(Box::new(SessionSlot::new(process_start().clone())));
    let (starting, steps) = (slot.starting().clone(), record_steps(slot.starting()));
    let started = slot.join_or_boot({
        let root = root.clone();
        move || boot_in(&root, starting)
    });
    let _phone = futures::executor::block_on(started).unwrap_or_else(|e| panic!("start: {e}"));
    assert!(
        holon_loro::pairing_swap::read_marker(&store)
            .expect("the marker is readable")
            .is_some(),
        "this start did not bring the join to an end"
    );
    steps.join().expect("the recorded steps")
}

/// After the scan a start says "joining" only when it writes joined pages.
#[test]
fn a_start_that_joins_no_pages_does_not_say_so_after_the_scan() {
    use proptest::strategy::ValueTree;
    keep_keys_in_memory();
    let mut wrong = vec![];
    let mut check = |left: Left| {
        let steps = steps_of_a_start_after(&left);
        eprintln!("left {left:?}: {steps:?}");
        if steps.last() != Some(&StartStep::ReadingFiles) {
            wrong.push((left, steps));
        }
    };
    check(Left::LinesWithoutParent(1));
    check(Left::CopyThatIsNoDocument(b"no document".to_vec()));
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    for _ in 0..4 {
        check(left().new_tree(&mut runner).expect("a case").current());
    }
    assert!(
        wrong.is_empty(),
        "joined nothing and said so last: {wrong:#?}"
    );
}
