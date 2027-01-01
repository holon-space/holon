//! Rig G: real Holon windows, one after another, on one running session, as
//! a mobile process opens them.
//!
//! @pbt kind windowed
//! @pbt covers window-joins-session — text typed before a window ends is in
//! the org file and in the next window; an edit made while no window exists
//! is in the next window; MCP input, geometry and reset reach the newest
//! window; a real start names its steps and its own window gets the pages
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone opens one
//! window per session

use std::cell::Cell;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures_signals::signal::SignalExt;
use gpui::AssetSource;
use gpui::TestApp;
use holon_app::BootError;
use holon_frontend::starting::StartStep;
use holon_frontend::starting::Starting;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::running_session::RunningSession;
use holon_gpui::running_session::SessionSlot;
use holon_gpui::running_session::process_start;
use holon_mcp::server::InteractionCommand;
use holon_mcp::server::InteractionEvent;
use holon_mcp::server::InteractionResponse;
use proptest::prelude::*;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::hold_tokio_workers_until_released;
use crate::pbt_harness::settle::poll_until;

const INDEX_ORG: &str = include_str!("../../../assets/default/index.org");
const JOURNALS_ORG: &str = include_str!("../../../assets/default/Journals.org");
const PAGE_ORG: &str = "#+ID: gpage\n\
* first block\n:PROPERTIES:\n:ID: g-one\n:END:\n\
* second block\n:PROPERTIES:\n:ID: g-two\n:END:\n\
* third block\n:PROPERTIES:\n:ID: g-three\n:END:\n";
const BLOCKS: [&str; 2] = ["block:g-one", "block:g-two"];
const WAIT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug)]
pub(crate) enum EndAfter {
    Key,
    Frame,
    Rest,
}

#[derive(Clone, Copy, Debug)]
enum Structural {
    Split,
    Move,
}

#[derive(Clone, Debug)]
struct WindowDraw {
    typed: Vec<usize>,
    structural: Option<Structural>,
    undo: bool,
    /// "Go home" closes the open editor before the window ends. The rig's
    /// page is the home page, so it stays on screen.
    go_home: bool,
    end: EndAfter,
    outside_edit_after: bool,
}

fn window_draw() -> impl Strategy<Value = WindowDraw> {
    (
        // Each block at most once per window: after a second insert into the
        // open editor, a later click on that block seats no caret, in one
        // window too (found here, reported apart).
        prop::sample::subsequence(vec![0, 1], 0..=BLOCKS.len()).prop_shuffle(),
        prop_oneof![
            Just(EndAfter::Key),
            Just(EndAfter::Frame),
            Just(EndAfter::Rest)
        ],
        prop_oneof![
            2 => Just(None),
            1 => Just(Some(Structural::Split)),
            1 => Just(Some(Structural::Move))
        ],
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(typed, end, structural, undo, go_home, outside_edit_after)| WindowDraw {
                typed,
                structural,
                undo: undo && structural.is_some(),
                go_home,
                end,
                outside_edit_after,
            },
        )
}

fn undo_only_last(mut windows: Vec<WindowDraw>) -> Vec<WindowDraw> {
    let last = windows.len() - 1;
    for draw in &mut windows[..last] {
        draw.undo = false;
    }
    windows
}

/// Two cases that together hold every required draw.
fn fixed_cases() -> [Vec<WindowDraw>; 2] {
    let quiet = WindowDraw {
        typed: vec![],
        structural: None,
        undo: false,
        go_home: false,
        end: EndAfter::Rest,
        outside_edit_after: false,
    };
    [
        vec![
            WindowDraw {
                typed: vec![1],
                end: EndAfter::Key,
                outside_edit_after: true,
                ..quiet.clone()
            },
            WindowDraw {
                typed: vec![0, 1],
                structural: Some(Structural::Split),
                go_home: true,
                end: EndAfter::Frame,
                ..quiet.clone()
            },
            WindowDraw {
                structural: Some(Structural::Move),
                undo: true,
                ..quiet.clone()
            },
        ],
        vec![
            WindowDraw {
                typed: vec![1],
                go_home: true,
                end: EndAfter::Key,
                ..quiet.clone()
            },
            WindowDraw {
                typed: vec![0],
                structural: Some(Structural::Move),
                ..quiet.clone()
            },
            WindowDraw {
                structural: Some(Structural::Split),
                undo: true,
                go_home: true,
                end: EndAfter::Key,
                ..quiet
            },
        ],
    ]
}

pub(crate) struct Vault {
    _dir: tempfile::TempDir,
    pub(crate) root: PathBuf,
}

pub(crate) fn boot(slot: &'static SessionSlot<RunningSession>) -> (Vault, Arc<RunningSession>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical tempdir");
    seed(&root);
    let running = futures::executor::block_on(slot.join_or_boot({
        let root = root.clone();
        move || boot_in(&root, Default::default())
    }))
    .unwrap_or_else(|e| panic!("boot the session: {e}"));
    let root = root.join("vault");
    (Vault { _dir: dir, root }, running)
}

/// The vault and the config of a first start below `root`.
pub(crate) fn seed(root: &Path) {
    let vault = root.join("vault");
    let config = root.join("config");
    std::fs::create_dir_all(&vault).expect("vault");
    std::fs::create_dir_all(&config).expect("config");
    std::fs::write(config.join("holon.toml"), "[mcp]\nenabled = false\n").expect("holon.toml");
    let index = INDEX_ORG.replace(":home: journals", ":home: gpage");
    assert_ne!(index, INDEX_ORG, "the seed index names its home page");
    for (name, body) in [
        ("index.org", index.as_str()),
        ("Journals.org", JOURNALS_ORG),
        ("gpage.org", PAGE_ORG),
    ] {
        std::fs::write(vault.join(name), body).expect("seed");
    }
}

/// A start of Holon on what lies below `root`.
pub(crate) fn boot_in(root: &Path, starting: Starting) -> Result<RunningSession, BootError> {
    holon_gpui::running_session::boot_session(
        Some(root.join("db").join("holon.db")),
        Some(root.join("vault")),
        root.join("config"),
        starting,
    )
}

/// The steps that the next start names, in their order.
pub(crate) fn record_steps(starting: &Starting) -> std::thread::JoinHandle<Vec<StartStep>> {
    let mut all = starting
        .all_steps()
        .to_stream()
        .filter_map(std::future::ready);
    std::thread::spawn(move || {
        futures::executor::block_on(all.next()).expect("the place of the steps lives")
    })
}

/// One fixed start: the steps and the window do not depend on what the vault
/// holds, and `start_picture_windowed` draws the times and the failures.
#[test]
fn a_real_start_names_its_steps_and_its_window_gets_the_pages() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical tempdir");
    seed(&root);
    let slot: &'static SessionSlot<RunningSession> =
        Box::leak(Box::new(SessionSlot::new(process_start().clone())));
    let steps = record_steps(slot.starting());
    let mut app = TestApp::with_text_system_and_assets(
        gpui_platform::current_text_system(),
        Arc::new(()) as Arc<dyn AssetSource>,
    );
    let has_pages = Rc::new(Cell::new(false));
    app.update(|cx| {
        let has_pages = has_pages.clone();
        holon_gpui::start_view::open_start_window(
            cx,
            slot,
            BoundsRegistry::new(),
            || 0.0,
            move |starting| boot_in(&root, starting),
            move |cx, window, running| {
                holon_gpui::running_session::open_window(cx, window, running)?;
                has_pages.set(true);
                Ok(())
            },
            |e, _| panic!("the start: {e}"),
        )
    });
    let of_the_start = app.windows();
    assert_eq!(of_the_start.len(), 1);
    let met = poll_until(HANG_DEADLINE, || {
        app.run_until_parked();
        has_pages.get()
    });
    assert!(met, "the start gives no pages");
    let running = slot.join_or_boot(|| unreachable!("the session runs"));
    let running = futures::executor::block_on(running).expect("the session runs");
    wait_for(
        &mut app,
        &running,
        "the page's blocks are on screen",
        || BLOCKS.iter().all(|b| block_center(&running, b).is_some()),
    );
    assert_eq!(app.windows(), of_the_start, "the pages opened a window");
    assert_eq!(
        steps.join().expect("the recorded steps"),
        [StartStep::Opening, StartStep::ReadingFiles]
    );
    end(app, EndAfter::Rest, &running);
}

/// Opens a window as a phone does: the window of a start gets the pages.
pub(crate) fn open(running: &Arc<RunningSession>) -> TestApp {
    let mut app = TestApp::with_text_system_and_assets(
        gpui_platform::current_text_system(),
        Arc::new(()) as Arc<dyn AssetSource>,
    );
    let has_pages = Rc::new(Cell::new(false));
    let slot: &'static SessionSlot<()> =
        Box::leak(Box::new(SessionSlot::new(process_start().clone())));
    app.update(|cx| {
        let (running, has_pages) = (running.clone(), has_pages.clone());
        holon_gpui::start_view::open_start_window(
            cx,
            slot,
            BoundsRegistry::new(),
            || 0.0,
            |_| Ok(()),
            move |cx, window, _| {
                holon_gpui::running_session::open_window(cx, window, &running)?;
                has_pages.set(true);
                Ok(())
            },
            |e, _| panic!("open a window on the session: {e}"),
        )
    });
    let met = poll_until(HANG_DEADLINE.at_most(WAIT), || {
        app.run_until_parked();
        has_pages.get()
    });
    assert!(met, "the window has no pages within {WAIT:?}");
    // A phone's only window is the active one.
    app.update(|cx| {
        for window in cx.windows() {
            window
                .update(cx, |_, w, _| w.activate_window())
                .expect("activate the window");
        }
    });
    app
}

fn pump(app: &mut TestApp, rt: &tokio::runtime::Handle) {
    app.run_until_parked();
    rt.block_on(async { tokio::time::sleep(Duration::from_millis(10)).await });
    app.advance_clock(Duration::from_millis(200));
    app.run_until_parked();
}

pub(crate) fn wait_for(
    app: &mut TestApp,
    running: &RunningSession,
    what: &str,
    mut done: impl FnMut() -> bool,
) {
    let met = poll_until(HANG_DEADLINE.at_most(WAIT), || {
        done() || {
            pump(app, &running.rt_handle);
            false
        }
    });
    assert!(met, "not within {WAIT:?}: {what}");
}

/// The answer that the window sends on `response`.
fn answer<T>(
    app: &mut TestApp,
    running: &RunningSession,
    what: &str,
    mut response: tokio::sync::oneshot::Receiver<T>,
) -> T {
    use tokio::sync::oneshot::error::TryRecvError;
    let mut answer = None;
    wait_for(app, running, &format!("a window answers {what}"), || {
        match response.try_recv() {
            Ok(r) => answer = Some(r),
            Err(TryRecvError::Empty) => {}
            Err(e) => panic!("the window dropped {what}: {e}"),
        }
        answer.is_some()
    });
    answer.expect("the wait ends with an answer")
}

/// Waits without a window, for a change that the session makes by itself.
pub(crate) fn wait_without_window(mut done: impl FnMut() -> bool) -> bool {
    poll_until(HANG_DEADLINE.at_most(WAIT), || {
        done() || {
            std::thread::sleep(Duration::from_millis(50));
            false
        }
    })
}

/// Every text on screen, read through the geometry the MCP tools read.
fn shown(running: &RunningSession) -> Vec<String> {
    let geometry = running
        .debug
        .geometry
        .get()
        .expect("a window set its geometry");
    geometry
        .all_elements()
        .into_iter()
        .filter_map(|(_, e)| e.displayed_text.as_deref().map(str::to_string))
        .collect()
}

/// The center of the block's text, where a click seats the caret.
fn block_center(running: &RunningSession, block: &str) -> Option<(f32, f32)> {
    let elements = running.debug.geometry.get()?.all_elements();
    ["editable_text", "rendered_text"]
        .into_iter()
        .find_map(|want| {
            elements
                .iter()
                .find(|(_, e)| {
                    e.entity_id.as_deref() == Some(block)
                        && e.widget_type.as_ref() == want
                        && e.has_visible_area()
                })
                .map(|(_, e)| e.center())
        })
}

fn editing(running: &RunningSession, block: &str) -> bool {
    running
        .debug
        .geometry
        .get()
        .expect("a window set its geometry")
        .all_elements()
        .iter()
        .any(|(_, e)| {
            e.entity_id.as_deref() == Some(block)
                && e.widget_type.as_ref() == "editable_text"
                && e.focused == Some(true)
        })
}

pub(crate) fn mcp(
    app: &mut TestApp,
    running: &RunningSession,
    event: InteractionEvent,
) -> InteractionResponse {
    let (what, response) = send(running, event);
    answer(app, running, &what, response)
}

/// [`mcp`], but `peer`, another device, answers only after the window shows
/// `shown`.
pub(crate) fn mcp_before_the_peer(
    app: &mut TestApp,
    running: &RunningSession,
    peer: &RunningSession,
    event: InteractionEvent,
    shown: impl Fn() -> bool,
) {
    let held = hold_tokio_workers_until_released(&peer.rt_handle);
    let (what, _response) = send(running, event);
    let met = poll_until(HANG_DEADLINE.at_most(WAIT), || {
        app.advance_clock(Duration::from_millis(200));
        app.run_until_parked();
        shown()
    });
    drop(held);
    assert!(
        met,
        "not within {WAIT:?}, with the peer held: the effect of {what}"
    );
}

fn send(
    running: &RunningSession,
    event: InteractionEvent,
) -> (String, tokio::sync::oneshot::Receiver<InteractionResponse>) {
    let what = format!("the MCP input {event:?}");
    let (response_tx, response) = tokio::sync::oneshot::channel();
    running
        .debug
        .interaction_tx
        .get()
        .expect("a window set its MCP input")
        .try_send(InteractionCommand { event, response_tx })
        .unwrap_or_else(|e| panic!("{what} reached no window: {e}"));
    (what, response)
}

/// A click through the MCP tools' user driver, which a window installs.
fn driver_click(app: &mut TestApp, running: &RunningSession, block: &str) -> anyhow::Result<()> {
    let driver = running
        .debug
        .user_driver
        .get()
        .expect("a window set its MCP user driver");
    let uri = holon_api::EntityUri::parse(block).expect("a block uri");
    let clicked = running
        .rt_handle
        .spawn(async move { driver.click_entity(&uri, "main").await });
    wait_for(
        app,
        running,
        &format!("a window answers the MCP user driver's click on {block}"),
        || clicked.is_finished(),
    );
    running
        .rt_handle
        .block_on(clicked)
        .expect("the click task ends")
}

fn reset_reaches_the_window(app: &mut TestApp, running: &RunningSession) {
    let (ack, acked) = tokio::sync::oneshot::channel();
    running
        .debug
        .reset_tx
        .get()
        .expect("a window set its reset channel")
        .try_send(holon_mcp::server::ResetRequest {
            session: running.session.clone(),
            engine: running.engine.clone(),
            ack,
        })
        .unwrap_or_else(|e| panic!("the MCP reset reached no window: {e}"));
    answer(app, running, "the MCP reset", acked).expect("the rebind succeeds");
}

/// Taps `block` until its editor opens. `strict` holds the block the ended
/// window had in focus: the first click on it in this window gets one tap.
fn open_editor(
    app: &mut TestApp,
    running: &RunningSession,
    block: &str,
    strict: &mut Option<&'static str>,
    draws: &mut Draws,
) {
    let first_on_focus = *strict == Some(block);
    if first_on_focus {
        *strict = None;
        draws.focus_clicked_next += 1;
    }
    // A tap that seats no caret is repeated, as a user does.
    let mut repeats = 0;
    while let Err(e) = driver_click(app, running, block) {
        assert!(
            !first_on_focus,
            "the next window's first click on {block}, the ended window's focus, seats no caret: {e:#}"
        );
        assert!(
            repeats < 5,
            "the click on {block} seats no caret in 6 taps: {e:#}"
        );
        repeats += 1;
        eprintln!("rig G: tap {repeats} on {block} repeated: {e:#}");
    }
    draws.click_repeats += repeats;
    // A tap that lands while the row re-renders is lost, as on a phone;
    // the user taps again.
    let mut tries = 0;
    while !editing(running, block) {
        assert!(
            tries < 5,
            "the geometry of the newest window shows no editor of {} after 5 taps",
            block
        );
        tries += 1;
        let at = block_center(running, block).expect("the block is on screen");
        // Only a living window answers.
        mcp(
            app,
            running,
            InteractionEvent::MouseClick {
                position: at,
                button: "left".into(),
                modifiers: vec![],
            },
        );
        for _ in 0..10 {
            if editing(running, block) {
                break;
            }
            pump(app, &running.rt_handle);
        }
    }
    // A fresh editor loses a word that is typed before its task vocabulary is
    // there: a known fault with one window too.
    for _ in 0..5 {
        pump(app, &running.rt_handle);
    }
}

fn type_into(
    app: &mut TestApp,
    running: &RunningSession,
    block: &'static str,
    word: &str,
    strict: &mut Option<&'static str>,
    draws: &mut Draws,
) {
    open_editor(app, running, block, strict, draws);
    let typed = mcp(
        app,
        running,
        InteractionEvent::InsertText {
            text: word.to_string(),
        },
    );
    assert!(
        typed.handled,
        "the text was not handled: {:?}",
        typed.detail
    );
}

/// A key over MCP. Its `handled` flag is false for keys an editor consumes,
/// so callers check the key's effect instead.
fn key(app: &mut TestApp, running: &RunningSession, keystroke: &str, modifiers: &[&str]) {
    mcp(
        app,
        running,
        InteractionEvent::KeyDown {
            keystroke: keystroke.into(),
            modifiers: modifiers.iter().map(|m| m.to_string()).collect(),
        },
    );
}

/// The operation of the home button.
fn go_home(running: &RunningSession) {
    use holon_frontend::reactive::BuilderServices;
    let main = (
        "region".to_string(),
        holon_api::Value::String("main".into()),
    );
    running
        .engine
        .dispatch_intent(holon_frontend::operations::OperationIntent::new(
            holon_api::EntityName::new("navigation"),
            "go_home".to_string(),
            [main].into_iter().collect(),
        ));
}

/// The page's blocks in the store, in document order, as (id, content).
fn store_order(running: &RunningSession) -> Vec<(String, String)> {
    use holon_core::storage::BlockQuery;
    let snapshot = running
        .rt_handle
        .block_on(running.session.block_query().snapshot())
        .expect("a snapshot of the store");
    let one = snapshot
        .block_by_id(&holon_api::EntityUri::parse("block:g-one").expect("a block uri"))
        .expect("g-one is in the store");
    snapshot
        .children_ordered(&one.parent_id)
        .into_iter()
        .map(|b| (b.id.to_string(), b.content))
        .collect()
}

/// The block ids of the store's page in their order on screen, or `None`
/// while one of them is not on screen.
fn screen_order(running: &RunningSession, ids: &[String]) -> Option<Vec<String>> {
    let mut at: Vec<(f32, String)> = ids
        .iter()
        .map(|id| block_center(running, id).map(|(_, y)| (y, id.clone())))
        .collect::<Option<_>>()?;
    at.sort_by(|a, b| a.0.total_cmp(&b.0));
    Some(at.into_iter().map(|(_, id)| id).collect())
}

fn ids(order: &[(String, String)]) -> Vec<String> {
    order.iter().map(|(id, _)| id.clone()).collect()
}

/// The `:ID:`s of gpage.org's blocks, in file order, with the block scheme.
fn file_order(vault: &Path) -> Vec<String> {
    org_file(vault)
        .lines()
        .filter_map(|l| l.trim().strip_prefix(":ID:"))
        .map(|id| format!("block:{}", id.trim()))
        .collect()
}

/// Splits g-one at its end or moves a block that is not first up, then
/// waits until the store holds the change. The editor stays open. Returns the
/// block it clicked, or `None` when that block is in `banned`.
fn structural(
    app: &mut TestApp,
    running: &RunningSession,
    what: Structural,
    banned: &[&'static str],
    strict: &mut Option<&'static str>,
    draws: &mut Draws,
) -> Option<&'static str> {
    let before = store_order(running);
    let target = match what {
        Structural::Split => "block:g-one",
        Structural::Move if before[0].0 == "block:g-two" => "block:g-one",
        Structural::Move => "block:g-two",
    };
    if banned.contains(&target) {
        return None;
    }
    open_editor(app, running, target, strict, draws);
    match what {
        Structural::Split => {
            key(app, running, "end", &[]);
            key(app, running, "enter", &[]);
            wait_for(app, running, "the split is in the store", || {
                store_order(running).len() == before.len() + 1
            });
        }
        Structural::Move => {
            let position = |order: &[(String, String)]| {
                order
                    .iter()
                    .position(|(id, _)| id == target)
                    .expect("the moved block is in the store")
            };
            key(app, running, "up", &["alt"]);
            wait_for(app, running, "the move is in the store", || {
                position(&store_order(running)) + 1 == position(&before)
            });
        }
    }
    draws.count(what);
    Some(target)
}

pub(crate) fn end(mut app: TestApp, how: EndAfter, running: &RunningSession) {
    match how {
        EndAfter::Key => {}
        EndAfter::Frame => app.run_until_parked(),
        EndAfter::Rest => {
            for _ in 0..5 {
                pump(&mut app, &running.rt_handle);
            }
        }
    }
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
}

fn org_file(vault: &Path) -> String {
    std::fs::read_to_string(vault.join("gpage.org")).expect("read gpage.org")
}

fn wait_for_file(vault: &Path, word: &str) {
    assert!(
        wait_without_window(|| org_file(vault).contains(word)),
        "'{word}' is not in gpage.org within {WAIT:?}:\n{}",
        org_file(vault)
    );
}

/// Writes `word` into the headline `title` on disk, as another app would.
fn outside_edit(vault: &Path, title: &str, word: &str) {
    let edited = org_file(vault).replacen(&format!("* {title}"), &format!("* {title} {word}"), 1);
    assert!(edited.contains(word), "the outside edit finds its block");
    std::fs::write(vault.join("gpage.org"), edited).expect("the outside edit");
}

impl Draws {
    fn count(&mut self, what: Structural) {
        match what {
            Structural::Split => self.split += 1,
            Structural::Move => self.moved += 1,
        }
    }
}

#[derive(Default, Debug)]
struct Draws {
    end_after_key_with_text: usize,
    end_with_open_editor: usize,
    end_with_closed_editor: usize,
    closed_after_typed_text: usize,
    split: usize,
    moved: usize,
    undone_with_open_editor: usize,
    undone_with_closed_editor: usize,
    outside_edit: usize,
    third_window: usize,
    split_shown_next: usize,
    move_shown_next: usize,
    click_repeats: usize,
    focus_clicked_next: usize,
}

/// The counts of `Draws` say what the window shows, not which key was sent.
fn editor_is_open(app: &mut TestApp, running: &RunningSession, open: bool) {
    wait_for(app, running, &format!("an editor is open: {open}"), || {
        let shown = running
            .debug
            .geometry
            .get()
            .expect("a window set its geometry");
        open == shown
            .all_elements()
            .iter()
            .any(|(_, e)| e.widget_type.as_ref() == "editable_text" && e.focused == Some(true))
    });
}

/// One window's actions. Returns the block with the last typed text, or
/// `None` after a split or move.
#[allow(clippy::too_many_arguments)]
fn act(
    app: &mut TestApp,
    running: &RunningSession,
    draw: &WindowDraw,
    k: usize,
    case: usize,
    expected: &mut Vec<String>,
    banned: &mut Vec<&'static str>,
    mut strict: Option<&'static str>,
    draws: &mut Draws,
) -> Option<&'static str> {
    let typed_from = expected.len();
    let mut focus = None;
    for (n, block) in draw.typed.iter().map(|b| BLOCKS[*b]).enumerate() {
        if banned.contains(&block) {
            continue;
        }
        let word = format!("zq{case}w{k}t{n}");
        type_into(app, running, block, &word, &mut strict, draws);
        expected.push(word);
        focus = Some(block);
    }
    let mut open = focus.is_some();
    if let Some(what) = draw.structural {
        wait_for(app, running, "the typed words are in the store", || {
            let order = store_order(running);
            expected[typed_from..]
                .iter()
                .all(|w| order.iter().any(|(_, c)| c.contains(w.as_str())))
        });
        let before = store_order(running);
        // Last in the window, and no later window clicks its block: after a
        // split, move or undo, a click can seat no caret, with one window too.
        if let Some(clicked) = structural(app, running, what, banned, &mut strict, draws) {
            banned.push(clicked);
            focus = None;
            open = true;
            if draw.undo {
                if draw.go_home {
                    go_home(running);
                    editor_is_open(app, running, false);
                    draws.undone_with_closed_editor += 1;
                } else {
                    editor_is_open(app, running, true);
                    draws.undone_with_open_editor += 1;
                }
                let undo = if cfg!(target_os = "macos") {
                    "cmd"
                } else {
                    "ctrl"
                };
                key(app, running, "z", &[undo]);
                wait_for(app, running, "undo restores the store", || {
                    store_order(running) == before
                });
                // The undo of a split takes the editor's block away.
                open = false;
            }
        }
    }
    if open && draw.go_home {
        go_home(running);
        editor_is_open(app, running, false);
        draws.end_with_closed_editor += 1;
        draws.closed_after_typed_text += usize::from(focus.is_some());
    } else if open {
        editor_is_open(app, running, true);
        draws.end_with_open_editor += 1;
        if focus.is_some() && matches!(draw.end, EndAfter::Key) {
            draws.end_after_key_with_text += 1;
        }
    }
    focus
}

fn run_case(windows: &[WindowDraw], case: usize, draws: &mut Draws) {
    let slot = Box::leak(Box::new(SessionSlot::new(process_start().clone())));
    let (vault, running) = boot(slot);
    let mut expected: Vec<String> = Vec::new();
    let mut banned = Vec::new();
    let mut focus = None;
    let mut changed: Option<Structural> = None;
    for (k, draw) in windows.iter().enumerate() {
        let mut app = open(&running);
        if k == 2 {
            draws.third_window += 1;
        }
        wait_for(
            &mut app,
            &running,
            "the page's blocks are on screen",
            || BLOCKS.iter().all(|b| block_center(&running, b).is_some()),
        );
        assert_eq!(
            holon_frontend::reactive::BuilderServices::focused_block(&*running.engine),
            None,
            "window {} starts with a block in focus, the ended window had {focus:?}",
            k + 1
        );
        for word in &expected {
            wait_for(
                &mut app,
                &running,
                &format!(
                    "'{word}' is shown; gpage.org now:\n{}",
                    org_file(&vault.root)
                ),
                || shown(&running).iter().any(|t| t.contains(word.as_str())),
            );
        }
        wait_for(
            &mut app,
            &running,
            "the window shows the store's blocks in the store's order",
            || {
                let order = ids(&store_order(&running));
                screen_order(&running, &order).as_ref() == Some(&order)
            },
        );
        match changed.take() {
            Some(Structural::Split) => draws.split_shown_next += 1,
            Some(Structural::Move) => draws.move_shown_next += 1,
            None => {}
        }
        reset_reaches_the_window(&mut app, &running);
        wait_for(&mut app, &running, "the blocks after the reset", || {
            BLOCKS.iter().all(|b| block_center(&running, b).is_some())
        });

        let banned_before = banned.len();
        focus = act(
            &mut app,
            &running,
            draw,
            k,
            case,
            &mut expected,
            &mut banned,
            focus,
            draws,
        );
        if banned.len() > banned_before && !draw.undo {
            changed = draw.structural;
        }
        end(app, draw.end, &running);

        for word in &expected {
            wait_for_file(&vault.root, word);
        }
        assert!(
            wait_without_window(|| file_order(&vault.root) == ids(&store_order(&running))),
            "gpage.org's block order {:?} is not the store's {:?}",
            file_order(&vault.root),
            ids(&store_order(&running))
        );
        if draw.outside_edit_after {
            draws.outside_edit += 1;
            let word = format!("zq{case}x{k}");
            // Only g-three, which the app never writes: an outside edit of a
            // block under an open editor is lost, with one window too.
            outside_edit(&vault.root, "third block", &word);
            expected.push(word);
        }
    }
    std::mem::forget(vault);
}

#[test]
fn windows_one_after_another_on_one_session() {
    let mut draws = Draws::default();
    let mut cases = 0;
    for windows in fixed_cases() {
        cases += 1;
        eprintln!("rig G case {cases}, fixed: {windows:?}");
        run_case(&windows, cases, &mut draws);
    }
    eprintln!("rig G draws of the fixed cases: {draws:?}");
    assert!(
        draws.end_after_key_with_text > 0,
        "required draw: a window that ends right after typed text"
    );
    assert!(
        draws.end_with_open_editor > 0,
        "required draw: a window that ends with an open editor"
    );
    assert!(
        draws.end_with_closed_editor > 0,
        "required draw: a window that ends with a closed editor"
    );
    assert!(
        draws.closed_after_typed_text > 0,
        "required draw: a window that closes its editor right after typed text"
    );
    assert!(
        draws.outside_edit > 0,
        "required draw: an edit while no window exists"
    );
    assert!(draws.third_window > 0, "required draw: a third window");
    assert!(draws.split > 0, "required draw: a split");
    assert!(draws.moved > 0, "required draw: a move");
    assert!(
        draws.undone_with_open_editor > 0,
        "required draw: an undo with an open editor"
    );
    assert!(
        draws.undone_with_closed_editor > 0,
        "required draw: an undo with a closed editor"
    );
    assert!(
        draws.split_shown_next > 0,
        "required draw: a next window shows a split"
    );
    assert!(
        draws.focus_clicked_next > 0,
        "required draw: a next window clicks the block the ended window had in focus"
    );
    assert!(
        draws.move_shown_next > 0,
        "required draw: a next window shows a move"
    );

    let draws = std::cell::RefCell::new(draws);
    let case = std::cell::Cell::new(cases);
    proptest!(ProptestConfig {
        cases: 14,
        max_shrink_iters: 4,
        failure_persistence: None,
        ..ProptestConfig::default()
    },
    |(windows in prop::collection::vec(window_draw(), 2..=3).prop_map(undo_only_last))| {
        case.set(case.get() + 1);
        eprintln!("rig G case {}: {windows:?}", case.get());
        run_case(&windows, case.get(), &mut draws.borrow_mut());
    });
    eprintln!("rig G draws: {:?}", draws.into_inner());
}

fn named_steps() -> impl proptest::strategy::Strategy<Value = Vec<StartStep>> {
    use proptest::prelude::*;
    let step = prop_oneof![
        Just(StartStep::Opening),
        Just(StartStep::Joining),
        Just(StartStep::ReadingFiles)
    ];
    proptest::collection::vec(step, 1..5).prop_map(|mut steps| {
        steps.dedup();
        steps
    })
}

/// The recorder that two tests take their steps from reads each step once,
/// however short the step is.
#[test]
fn the_recorder_reads_each_step_once() {
    use proptest::strategy::Strategy;
    use proptest::strategy::ValueTree;
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let mut cases = vec![vec![
        StartStep::Opening,
        StartStep::Joining,
        StartStep::ReadingFiles,
        StartStep::Joining,
    ]];
    cases.extend((0..60).map(|_| {
        named_steps()
            .new_tree(&mut runner)
            .expect("a case")
            .current()
    }));
    let mut wrong = vec![];
    for (n, case) in cases.iter().enumerate() {
        let pause = [0, 20, 200, 1000][n % 4];
        let starting = Starting::default();
        let read = record_steps(&starting);
        for step in case {
            starting.runs(*step);
            std::thread::sleep(Duration::from_micros(pause));
        }
        starting.ended();
        let ended = poll_until(HANG_DEADLINE.at_most(Duration::from_secs(1)), || {
            read.is_finished()
        });
        // A recorder that met no step waits for ever.
        let read = ended.then(|| read.join().expect("the recorder"));
        if read.as_ref() != Some(case) {
            wrong.push((pause, case, read));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} recorded lists are not the steps that ran, (pause in µs, ran, read) {:?}",
        wrong.len(),
        cases.len(),
        wrong
    );
}

/// What the person does between Enter and its answer.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
    Stay,
    Click(&'static str),
    /// The window ends, and the next one opens before the answer.
    NextWindow,
    /// The window ends, and the answer comes while no window exists.
    NoWindow,
}

/// Enter at the end of g-one once or twice, and then a [`Meanwhile`], all
/// while the session answers nothing. Once it answers, the caret is where the
/// person went, and typed text goes there. A next window gets no caret from
/// the answer.
///
/// Not drawn: these are all the states; `late_answer.rs` draws the moves
/// without a window.
#[test]
fn a_late_answer_to_enter_leaves_the_caret_where_the_person_went() {
    let mut wrong = Vec::new();
    for enters in [1, 2] {
        for then in [
            Meanwhile::Stay,
            Meanwhile::Click("block:g-two"),
            Meanwhile::Click("block:g-three"),
            Meanwhile::NextWindow,
            Meanwhile::NoWindow,
        ] {
            let shown = enter_before_the_answer(enters, then);
            eprintln!("rig G: {enters} Enter, then {then:?}: {shown:?}");
            if let Err(e) = shown {
                wrong.push(format!("{enters} Enter, then {then:?}: {e}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

fn enter_before_the_answer(enters: usize, then: Meanwhile) -> Result<(), String> {
    use holon_frontend::reactive::BuilderServices;
    const WORD: &str = "zebra";
    let slot = Box::leak(Box::new(SessionSlot::new(process_start().clone())));
    let (_vault, running) = boot(slot);
    let mut app = open(&running);
    wait_for(&mut app, &running, "the blocks are on screen", || {
        BLOCKS.iter().all(|b| block_center(&running, b).is_some())
    });
    let start = "block:g-one";
    open_editor(&mut app, &running, start, &mut None, &mut Draws::default());
    key(&mut app, &running, "end", &[]);
    let before = ids(&store_order(&running));
    let errors = running.session.error_tracker().errors();

    let held = hold_tokio_workers_until_released(&running.rt_handle);
    let send_and_wait = |app: &mut TestApp, event, done: &dyn Fn() -> bool| {
        let (what, mut response) = send(&running, event);
        let met = poll_until(HANG_DEADLINE.at_most(WAIT), || {
            app.advance_clock(Duration::from_millis(200));
            app.run_until_parked();
            response.try_recv().is_ok()
        });
        assert!(met, "not within {WAIT:?}, with the session held: {what}");
        let met = poll_until(HANG_DEADLINE.at_most(WAIT), || {
            app.run_until_parked();
            done()
        });
        assert!(met, "not within {WAIT:?}: the effect of {what}");
    };
    let journal = running.engine.ui_state().dispatch_journal();
    for n in 1..=enters {
        let enter = InteractionEvent::KeyDown {
            keystroke: "enter".into(),
            modifiers: vec![],
        };
        send_and_wait(&mut app, enter, &|| journal.pending().len() == n);
    }
    let answered =
        || journal.pending().is_empty() && store_order(&running).len() == before.len() + enters;
    match then {
        Meanwhile::Stay => drop(held),
        Meanwhile::Click(block) => {
            let click = InteractionEvent::MouseClick {
                position: block_center(&running, block).expect("the block is on screen"),
                button: "left".into(),
                modifiers: vec![],
            };
            let caret_is_there = || {
                running
                    .engine
                    .focused_block()
                    .is_some_and(|b| b.as_str() == block)
            };
            send_and_wait(&mut app, click, &caret_is_there);
            drop(held);
        }
        Meanwhile::NextWindow => {
            end(app, EndAfter::Key, &running);
            app = open(&running);
            assert_eq!(journal.pending().len(), enters, "no Enter has its answer");
            drop(held);
        }
        Meanwhile::NoWindow => {
            end(app, EndAfter::Key, &running);
            drop(held);
            assert!(
                wait_without_window(answered),
                "every Enter has its answer, without a window"
            );
            app = open(&running);
        }
    }

    wait_for(&mut app, &running, "every Enter has its answer", answered);
    let after = ids(&store_order(&running));
    let place = match then {
        // Each Enter puts its new line directly below g-one.
        Meanwhile::Stay => {
            after[after.iter().position(|id| id == start).expect("g-one") + 1].clone()
        }
        Meanwhile::Click(block) => block.to_string(),
        Meanwhile::NextWindow | Meanwhile::NoWindow => {
            wait_for(
                &mut app,
                &running,
                "the next window shows the lines",
                || after.iter().all(|b| block_center(&running, b).is_some()),
            );
            if let Some(caret) = running.engine.focused_block() {
                end(app, EndAfter::Rest, &running);
                return Err(format!(
                    "the answer puts the caret of the next window into {caret}"
                ));
            }
            editor_is_open(&mut app, &running, false);
            let place = "block:g-two";
            open_editor(&mut app, &running, place, &mut None, &mut Draws::default());
            place.to_string()
        }
    };
    let edits = poll_until(HANG_DEADLINE.at_most(Duration::from_secs(5)), || {
        pump(&mut app, &running.rt_handle);
        editing(&running, &place)
    });
    let caret = running.engine.focused_block();
    let typed = mcp(
        &mut app,
        &running,
        InteractionEvent::InsertText { text: WORD.into() },
    );
    wait_for(&mut app, &running, "the word is in the store", || {
        store_order(&running)
            .iter()
            .any(|(_, text)| text.contains(WORD))
    });
    let holds: Vec<String> = store_order(&running)
        .into_iter()
        .filter(|(_, text)| text.contains(WORD))
        .map(|(id, _)| id)
        .collect();
    end(app, EndAfter::Rest, &running);
    let errors = running.session.error_tracker().errors() - errors;
    if edits && typed.handled && holds == [place.clone()] && errors == 0 {
        return Ok(());
    }
    Err(format!(
        "the person is in {place}, its editor is open: {edits}, the caret is in {caret:?}, the \
         word stands in {holds:?}, {errors} operations failed"
    ))
}
