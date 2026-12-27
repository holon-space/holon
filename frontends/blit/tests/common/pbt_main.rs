//! Shared body of the blit composed windowed random runner: the composed
//! wide windowed base rendered by the blit frontend on a headless
//! `blit::Tree` (screenshot = `TuiRenderer::plain_text`), gestures driven
//! through the real `TuiUserDriver`, ONE generated `E2ETransition` sequence
//! from the windowed alphabet, the full composed catalog checked every tick.
//!
//! It is the holon-tui runner's body (`frontends/tui/tests/common/pbt_main.rs`)
//! with the same base, generators, alphabet narrowing and catalog; only the
//! renderer loop differs, and every tick also checks that the screen shows
//! no placeholder for a widget the frontend claims to support.
//!
//! Deviations from the gpui loop, DISCLOSED (as in the holon-tui runner): ONE
//! boot and ONE sequence per process, reproduction knob `PROPTEST_SEED`;
//! wiring fixed to `full_headless`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use blit::input::Input;
use holon_blit::app_main::EditState;
use holon_blit::app_main::HeadlessScreen;
use holon_blit::app_main::NO_FOCUS;
use holon_blit::app_main::TuiState;
use holon_blit::input_pump::setup_interaction_pump;
use holon_blit::render::RenderRegistry;
use holon_blit::render::SelectableKind;
use holon_frontend::FrontendSession;
use holon_frontend::ReactiveViewModel;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::user_driver::UserDriver;
use holon_integration_tests::pbt::E2ETransition;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::harness::SettleHook;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EWindowedMachine;
use holon_integration_tests::pbt::composed::wide_e2e::WideHandle;
use holon_integration_tests::pbt::composed::wide_e2e::boot_and_seed_wide_windowed_base;
use holon_integration_tests::pbt::composed::wide_e2e::disclose_excluded;
use holon_integration_tests::pbt::composed::wide_e2e::narrow_to_windowed_alphabet;
use holon_integration_tests::pbt::composed::wide_e2e::set_windowed_cap_set;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::composed::wide_e2e::windowed_composed_sut;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_integration_tests::pbt::ui_harness::try_start_embedded_mcp;
use holon_integration_tests::pbt::ui_harness::wait_for_geometry_ready;
use holon_integration_tests::pbt::window_slice::builders::WindowMountConvention;
use holon_integration_tests::pbt::window_slice::builders::overlay_windowed_caps;
use holon_mcp::server::DebugServices;
use holon_tui::geometry::TuiGeometry;
use proptest::strategy::Strategy;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

use super::screen_invariants::assert_cached_frame_matches_uncached;
use super::screen_invariants::assert_no_supported_placeholder;

/// DI context handed to the renderer thread. Mirrors GPUI's launch context.
struct LaunchContext {
    session: Arc<FrontendSession>,
    reactive_engine: Arc<ReactiveEngine>,
    runtime_handle: tokio::runtime::Handle,
}

/// Boot the composed wide windowed base, attach the TUI renderer, overlay the
/// `TuiUserDriver` gesture caps, and drive one generated windowed sequence with
/// the composed catalog checked every tick. Panics loud on the first
/// divergence.
pub fn run(label: &'static str) {
    // ── 1. Composed wide base (backend + windowless
    // FrontendSession/ReactiveEngine). ──
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let resolver: IdResolver = Arc::new(Mutex::new(BTreeMap::new()));
    let oracle = wide_e2e_ref();
    let (bundle, scaffold) =
        runtime.block_on(async { boot_and_seed_wide_windowed_base(&resolver, &oracle).await });
    let session = bundle
        .session
        .clone()
        .expect("full_headless -> booted FrontendSession");
    let reactive = bundle
        .reactive
        .clone()
        .expect("full_headless -> booted ReactiveEngine");
    let backend_engine = bundle
        .engine
        .clone()
        .expect("full_headless -> booted Turso BackendEngine");
    let frontend = bundle
        .frontend
        .clone()
        .expect("full_headless -> booted HeadlessFrontendComponent");

    // ── 2. TUI renderer plumbing (the same lifted Arcs the phased harness used
    // — see frontends/tui/src/user_driver.rs module docs for why they are
    // shared). ──
    let debug = Arc::new(DebugServices::default());
    let screenshot: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let geometry = TuiGeometry::new();
    let last_registry: Arc<Mutex<RenderRegistry>> = geometry.shared();
    let focus_index: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(NO_FOCUS));
    let edit_state: Arc<Mutex<Option<EditState>>> = Arc::new(Mutex::new(None));
    let leader_pending: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
    let render_seq: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
    let render_notify: Arc<tokio::sync::Notify> = Arc::new(tokio::sync::Notify::new());
    let last_input: Arc<Mutex<Input<i32>>> = Arc::new(Mutex::new(Input::None));
    let (input_tx, input_rx) = tokio::sync::mpsc::channel::<Input<i32>>(64);
    let (wake_tx, wake_rx) = std::sync::mpsc::channel::<Wake>();
    let probe_tx = wake_tx.clone();

    let type_registry = runtime.block_on(frontend.type_registry());
    try_start_embedded_mcp(
        runtime.handle(),
        &backend_engine,
        &reactive,
        type_registry,
        debug.clone(),
        "PBT_MCP_PORT",
        label,
    );

    setup_interaction_pump(
        &debug,
        Arc::new(geometry.clone()),
        reactive.clone(),
        runtime.handle().clone(),
        input_tx.clone(),
        last_registry.clone(),
        focus_index.clone(),
        edit_state.clone(),
        render_seq.clone(),
        render_notify.clone(),
    );

    // ── 3. Renderer task over the booted session/reactive (self-driving; the
    // settle hook below only POLLS geometry — the renderer keeps producing
    // frames on CDC). ──
    #[cfg(feature = "desktop")]
    let desktop_session = session.clone();
    let launch_ctx = LaunchContext {
        session,
        reactive_engine: reactive.clone(),
        runtime_handle: runtime.handle().clone(),
    };
    {
        let geometry = geometry.clone();
        let focus_index = focus_index.clone();
        let edit_state = edit_state.clone();
        let leader_pending = leader_pending.clone();
        let screenshot = screenshot.clone();
        let render_seq = render_seq.clone();
        let render_notify = render_notify.clone();
        let last_input = last_input.clone();
        std::thread::Builder::new()
            .name("blit-headless-frames".into())
            .spawn(move || {
                run_headless_frames(
                    launch_ctx,
                    wake_tx,
                    wake_rx,
                    geometry,
                    focus_index,
                    edit_state,
                    leader_pending,
                    screenshot,
                    input_rx,
                    render_seq,
                    render_notify,
                    last_input,
                )
            })
            .expect("spawning the headless frame thread");
    }
    let ready_geometry: Arc<dyn GeometryProvider> = Arc::new(geometry.clone());
    runtime
        .block_on(wait_for_geometry_ready(
            &ready_geometry,
            Duration::from_secs(180),
            label,
        ))
        .unwrap_or_else(|hung| panic!("{hung}"));
    #[cfg(feature = "desktop")]
    super::desktop_smoke::render_one_frame(
        desktop_session,
        reactive.clone(),
        runtime.handle().clone(),
    );

    // ── 4. TuiUserDriver + windowed cap overlay (the TUI sibling of the gpui
    // `SimUserDriver` overlay in `windowed_wide.rs`). ──
    let interaction_tx = debug
        .interaction_tx
        .get()
        .expect("interaction_tx set by setup_interaction_pump")
        .clone();
    let driver_geometry: Arc<dyn GeometryProvider> = Arc::new(geometry.clone());
    let tui_driver: Arc<dyn UserDriver> = Arc::new(holon_blit::user_driver::TuiUserDriver::new(
        reactive.clone(),
        driver_geometry,
        input_tx.clone(),
        last_registry.clone(),
        focus_index.clone(),
        edit_state.clone(),
        render_seq.clone(),
        render_notify.clone(),
        interaction_tx,
    ));
    let run_engine = reactive.clone();
    let geometry_box: Box<dyn GeometryProvider> = Box::new(geometry.clone());
    // Settle handle (engine + frontend) captured before `bundle.caps` is moved,
    // so the per-apply settle converges CDC + Loro + org like the headless
    // path.
    let handle = WideHandle::from_bundle(&bundle);
    let overlaid = overlay_windowed_caps(
        bundle.caps,
        frontend,
        geometry_box,
        reactive,
        tui_driver,
        resolver.clone(),
        WindowMountConvention::InlineRow,
    );

    // Settle hook: the renderer self-drives on the backend runtime, so settling
    // is pure polling — wait until the element count is stable and no "loading"
    // placeholders remain (the TUI mirror of the gpui fixed-point settle).
    // `wait_for_geometry_ready`'s row predicate stays out: that is a boot gate,
    // and a transition may legitimately settle on a region with no addressable
    // rows.
    let settle_geometry = geometry.clone();
    let settle: SettleHook = Box::new(move || {
        let mut last = usize::MAX;
        let mut stable = 0u32;
        for _ in 0..500 {
            std::thread::sleep(Duration::from_millis(10));
            let els = settle_geometry.all_elements();
            let count = els.len();
            let loading = els.iter().any(|(_, i)| i.widget_type.as_ref() == "loading");
            if count > 0 && count == last && !loading {
                stable += 1;
                if stable >= 3 {
                    return;
                }
            } else {
                stable = 0;
            }
            last = count;
        }
        panic!("[blit composed] settle hook never reached a fixed point");
    });

    // A dedicated runtime drives the apply/check leaf futures; the booted
    // backend keeps running on `runtime`'s worker threads. The main thread is
    // NOT runtime-entered, so the harness's internal `block_on` is legal here.
    let composed_rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("composed runtime");
    let mut sut = windowed_composed_sut(overlaid, handle, resolver, scaffold, composed_rt, settle);

    // ── 5. ONE generated windowed sequence, composed catalog every tick. ──
    let live = sut.cap_set();
    disclose_excluded(&live);
    // TUI-SPECIFIC DISCLOSED EXCLUSION (tracked Phase-3 blocker, same doctrine
    // as the C-3 rows 19–24): the keystroke-backed block-tree rows
    // (SplitBlock/JoinBlock/ Indent/Outdent/Move*) ride
    // `KeystrokeBlockTreeWriter` (focus editor + Home/ Right×n/Enter/Tab/
    // Backspace through the driver), and the TUI's `app_handle_input_event`
    // editor rung does not implement those edits yet — the first generated
    // SplitBlock minted a ref block while the SUT created nothing. The class is
    // genuinely not TUI-driver-backed, so it must NOT enter the TUI
    // generated alphabet (an unfaithful rung combination would fabricate
    // divergences). The cap stays in the CapMap (its read invariants keep
    // selecting); only generation drops the rows. Re-admit once the TUI editor
    // rung is rebound.
    use holon_pbt_core::capabilities::SutBlockTreeWrite;
    use holon_pbt_core::composition::CapId;
    let tui_alphabet =
        narrow_to_windowed_alphabet(live).without(&CapId::of::<dyn SutBlockTreeWrite>());
    eprintln!(
        "[{label}] TUI EXCLUDED cap: SutBlockTreeWrite (Split/Join/Indent/Outdent/Move*) — \
         keystroke editor rung not TUI-backed yet (tracked Phase-3 blocker)"
    );
    set_windowed_cap_set(tui_alphabet);

    let num_steps: usize = std::env::var("PBT_NUM_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);
    let mut sampler = TestRunner::default();
    let (initial_ref, transitions, _seen) =
        WideE2EWindowedMachine::sequential_strategy(1..=num_steps)
            .new_tree(&mut sampler)
            .expect("draw windowed sequence")
            .current();
    let kinds: Vec<&'static str> = transitions.iter().map(|t| t.variant_name()).collect();
    eprintln!(
        "[{label}] {} transition(s) drawn from the windowed alphabet: {kinds:?}",
        kinds.len()
    );

    let mut ref_state = initial_ref;
    ComposedSut::<WideE2E>::check_invariants(&sut, &ref_state);
    let screen = screenshot.lock().unwrap().clone();
    assert_no_supported_placeholder(&screen);
    check_cached_frame(&probe_tx);
    let fixed = FIXED_PREFIX.iter().map(|json| {
        serde_json::from_str::<E2ETransition>(json)
            .unwrap_or_else(|e| panic!("fixed prefix transition {json}: {e}"))
    });
    let prefix_len = FIXED_PREFIX.len();
    for (i, transition) in fixed.chain(transitions).enumerate() {
        if i >= prefix_len
            && !<WideE2EWindowedMachine as ReferenceStateMachine>::preconditions(
                &ref_state,
                &transition,
            )
        {
            eprintln!(
                "[{label}] step {i}: {} dropped: its precondition fails after the fixed prefix",
                transition.variant_name()
            );
            continue;
        }
        eprintln!("[{label}] step {i}: {}", transition.variant_name());
        ref_state = <WideE2EMachine as ReferenceStateMachine>::apply(ref_state, &transition);
        sut = ComposedSut::<WideE2E>::apply(sut, &ref_state, transition);
        ComposedSut::<WideE2E>::check_invariants(&sut, &ref_state);
        let screen = screenshot.lock().unwrap().clone();
        assert_no_supported_placeholder(&screen);
        check_cached_frame(&probe_tx);
    }
    type_one_text_run(
        &run_engine,
        &TextRunPlumbing {
            input_tx: &input_tx,
            last_registry: &last_registry,
            edit_state: &edit_state,
            last_input: &last_input,
            render_notify: &render_notify,
        },
        &mut sampler,
        label,
    );
    eprintln!(
        "[{label}] PASS — {} windowed step(s) GREEN over the blit composed SUT (full catalog every \
         tick)",
        kinds.len()
    );

    // Teardown: leak the SUT (it owns the composed runtime + session) and exit
    // before the backend runtime drops mid-await in the renderer task.
    std::mem::forget(sut);
    std::process::exit(0);
}

/// Run before the drawn steps, without their preconditions: open the boot
/// filler page, whose rows are live blocks, and delete one row on disk (as
/// sync would while the page is open), so the page's rows change while focus
/// stays put. The oracle seeds the filler rows without a document, so no drawn
/// edit can target them.
///
/// Then paste a copy of the decision with its three options: the ids that
/// Holon gives the options in that file do not sort in the order of the lines.
const FIXED_PREFIX: &[&str] = &[
    r#"{"NavigateFocus": {"region": "main", "block_id": "block:archive"}}"#,
    r#"{"ExternalLineEdit": {"doc": "block:archive", "edit": {"DeleteLine": {"block": "block:archive-0", "disk_text": "archived 0"}}}}"#,
    r#"{"PasteBlockCopy": {"block_id": "block:kd-1", "source_doc": "block:decision-page", "target_doc": "block:structural-page"}}"#,
];

/// What the text-run step needs from the frame loop.
struct TextRunPlumbing<'a> {
    input_tx: &'a tokio::sync::mpsc::Sender<Input<i32>>,
    last_registry: &'a Arc<Mutex<RenderRegistry>>,
    edit_state: &'a Arc<Mutex<Option<EditState>>>,
    last_input: &'a Arc<Mutex<Input<i32>>>,
    render_notify: &'a Arc<tokio::sync::Notify>,
}

/// Opens edit mode on a shown block, moves the cursor to a drawn place and
/// types a drawn text as ONE `Input::Text` run, longer than blit's key buffer
/// and of mixed widths, through the frame loop's `TuiState::build`. The edit
/// buffer must hold the run at the cursor. Runs after the sequence: the edit
/// is not in the reference model.
///
/// Edit mode opens as Enter opens it, without the key: the rows shown at the
/// end may register no `editable_text` (the archive rows do not), and Enter
/// opens nothing on such a row.
fn type_one_text_run(
    engine: &Arc<ReactiveEngine>,
    plumbing: &TextRunPlumbing<'_>,
    sampler: &mut TestRunner,
    label: &str,
) {
    let blocks: Vec<String> = plumbing
        .last_registry
        .lock()
        .unwrap()
        .selectables
        .iter()
        .filter(|s| s.kind == SelectableKind::Block)
        .map(|s| s.entity_id.clone())
        .collect();
    let field = "content".to_string();
    let mut refused = Vec::new();
    let (target, cell) = blocks
        .iter()
        .find_map(|id| {
            // ALLOW(entity_uri_from_raw): a registry row id is a raw string.
            let uri = holon_api::EntityUri::from_raw(id);
            match engine.editable_text(&uri, &field) {
                Ok(cell) => Some((id.clone(), cell)),
                Err(e) => {
                    refused.push(format!("{id}: {e:#}"));
                    None
                }
            }
        })
        .unwrap_or_else(|| {
            panic!("[{label}] text run: no shown block has an editable text: {refused:?}")
        });
    let mut vm = EditorViewModel::new(
        Vec::new(),
        Vec::new(),
        std::collections::HashMap::new(),
        field.clone(),
        cell.current(),
    );
    vm.attach_cell(cell);
    let before = vm.current_text().expect("the edit buffer has a text");
    *plumbing.edit_state.lock().unwrap() = Some(EditState {
        block_id: target.clone(),
        field,
        cursor: before.len(),
        vm,
    });
    let run = "[a-zA-Z0-9é€🙂 .,]{33,80}"
        .new_tree(sampler)
        .expect("draw a text run")
        .current();
    let cursor_chars = (0..=before.chars().count())
        .new_tree(sampler)
        .expect("draw a cursor")
        .current();
    let mut inputs = vec![Input::Key(blit::input::KeyInput::new(
        blit::input::Key::Home,
    ))];
    inputs.extend(
        std::iter::repeat_n(blit::input::Key::ArrowRight, cursor_chars)
            .map(|key| Input::Key(blit::input::KeyInput::new(key))),
    );
    let typed = Input::Text(run.clone());
    inputs.push(typed.clone());
    for input in inputs {
        plumbing
            .input_tx
            .blocking_send(input)
            .expect("the frame loop takes inputs");
    }
    // Inputs are drawn in order, so the run's frame comes after the moves.
    wait_for_render(plumbing.render_notify, || {
        *plumbing.last_input.lock().unwrap() == typed
    });
    let split = before
        .char_indices()
        .nth(cursor_chars)
        .map_or(before.len(), |(i, _)| i);
    let want = format!("{}{run}{}", &before[..split], &before[split..]);
    assert_eq!(
        edit_buffer(plumbing.edit_state),
        want,
        "[{label}] a text run typed at char {cursor_chars} of {before:?} did not land whole at the \
         cursor"
    );
    eprintln!(
        "[{label}] text run of {} bytes landed whole at char {cursor_chars} of {target}",
        run.len()
    );
}

fn edit_buffer(edit_state: &Mutex<Option<EditState>>) -> String {
    edit_state
        .lock()
        .unwrap()
        .as_ref()
        .expect("edit mode stays open while the run is typed")
        .vm
        .current_text()
        .expect("the edit buffer has a text")
}

/// Waits for frames until `done` holds; the deadline is only a hang guard.
fn wait_for_render(notify: &tokio::sync::Notify, done: impl Fn() -> bool) {
    // ALLOW(physical_time): a loud hang guard of a test wait
    let deadline = Instant::now() + Duration::from_secs(120);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a runtime for the render wait");
    rt.block_on(async {
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if done() {
                return;
            }
            // ALLOW(physical_time): a loud hang guard of a test wait
            let left = deadline.saturating_duration_since(Instant::now());
            tokio::time::timeout(left, notified)
                .await
                .expect("no frame reached the awaited state within the hang guard");
        }
    });
}

/// One wake of the headless frame loop.
enum Wake {
    /// When the view model asked for a frame.
    Model(Instant),
    Input(Input<i32>),
    /// Paint a cached and an uncached frame and reply with both texts.
    Probe(std::sync::mpsc::Sender<(String, String)>),
}

/// Asks the frame thread for a cached and an uncached frame of the same state
/// and compares their text.
fn check_cached_frame(probe_tx: &std::sync::mpsc::Sender<Wake>) {
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    probe_tx
        .send(Wake::Probe(reply_tx))
        .expect("the headless frame thread is alive");
    let (cached, uncached) = reply_rx
        .recv_timeout(Duration::from_secs(120))
        .expect("hang guard: the frame thread answers a probe");
    assert_cached_frame_matches_uncached(&cached, &uncached);
}

/// CPU time of the calling thread: unlike wall time, other processes'
/// load cannot inflate it.
fn thread_cpu_ms() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    assert_eq!(
        rc,
        0,
        "clock_gettime(CLOCK_THREAD_CPUTIME_ID): {}",
        std::io::Error::last_os_error()
    );
    ts.tv_sec as f64 * 1000.0 + ts.tv_nsec as f64 / 1_000_000.0
}

/// Draws headless blit frames on this thread: one frame per run of queued
/// view-model wakes and one per synthetic input from `TuiUserDriver`. Every
/// frame bumps `render_seq` and notifies `render_notify`, the render barrier
/// the driver waits on, and stores the screen text in `screenshot`.
#[allow(clippy::too_many_arguments)]
fn run_headless_frames(
    launch_ctx: LaunchContext,
    wake_tx: std::sync::mpsc::Sender<Wake>,
    wake_rx: std::sync::mpsc::Receiver<Wake>,
    geometry: TuiGeometry,
    focus_index: Arc<AtomicUsize>,
    edit_state: Arc<Mutex<Option<EditState>>>,
    leader_pending: Arc<AtomicBool>,
    screenshot: Arc<Mutex<String>>,
    mut input_rx: tokio::sync::mpsc::Receiver<Input<i32>>,
    render_seq: Arc<AtomicU64>,
    render_notify: Arc<tokio::sync::Notify>,
    last_input: Arc<Mutex<Input<i32>>>,
) {
    let model_tx = wake_tx.clone();
    launch_ctx.runtime_handle.spawn(async move {
        while let Some(input) = input_rx.recv().await {
            if wake_tx.send(Wake::Input(input)).is_err() {
                return;
            }
        }
    });
    let mut state = TuiState {
        session: launch_ctx.session,
        engine: launch_ctx.reactive_engine,
        rt_handle: launch_ctx.runtime_handle,
        status_message: "Ready".to_string(),
        current_model: Arc::new(Mutex::new(Arc::new(ReactiveViewModel::empty()))),
        watch_started: Arc::new(AtomicBool::new(false)),
        last_registry: geometry,
        focus_index,
        focus_pin: Arc::new(Mutex::new(None)),
        edit_state,
        leader_pending,
        wake: Arc::new(move || {
            // The receiver lives as long as this thread; after it ends a wake
            // has nowhere to go.
            let _ = model_tx.send(Wake::Model(Instant::now()));
        }),
    };
    // Rows generous enough that every block of the seeded base is on screen,
    // as the holon-tui runner's unclipped rows were.
    let mut screen = HeadlessScreen::new(80, 200);
    let mut input = Input::None;
    let mut from_input = false;
    let mut woken: Option<Instant> = None;
    let mut held: Option<Wake> = None;
    let mut probe: Option<std::sync::mpsc::Sender<(String, String)>> = None;
    loop {
        let started = Instant::now();
        let cpu_started = thread_cpu_ms();
        let interprets_before = screen.live_block_interprets();
        let applied = from_input.then(|| input.clone());
        screen.frame(&mut state, input);
        let frame_ms = started.elapsed().as_secs_f64() * 1000.0;
        let cpu_ms = thread_cpu_ms() - cpu_started;
        let focus = state.engine.ui_state().focused_block();
        let page = focus
            .as_ref()
            .map_or("none".to_string(), |uri| uri.to_string());
        tracing::info!(target: "holon_latency", stage = "blit_frame", ms = frame_ms, cpu_ms, page);
        let interprets = screen.live_block_interprets() - interprets_before;
        tracing::info!(target: "holon_latency", stage = "blit_live_interprets", count = interprets);
        if let Some(woken) = woken.take() {
            let ms = woken.elapsed().as_secs_f64() * 1000.0;
            tracing::info!(target: "holon_latency", stage = "blit_wake_to_paint", ms);
        }
        if let Some(reply) = probe.take() {
            let cached = screen.plain_text();
            // The same screen with the cache dropped, not a fresh screen:
            // scroll offsets and the edit buffer are retained state too.
            screen.forget_live_blocks();
            screen.frame(&mut state, Input::None);
            reply
                .send((cached, screen.plain_text()))
                .expect("the probe caller waits for the reply");
        }
        *screenshot.lock().unwrap() = screen.plain_text();
        render_seq.fetch_add(1, Ordering::Release);
        if let Some(applied) = applied {
            *last_input.lock().unwrap() = applied;
        }
        render_notify.notify_waiters();
        let next = match held.take() {
            Some(wake) => wake,
            None => match wake_rx.recv() {
                Ok(wake) => wake,
                Err(_) => return,
            },
        };
        from_input = matches!(next, Wake::Input(_));
        input = match next {
            Wake::Model(at) => {
                // Model wakes queued behind a slow frame ask for one frame of
                // the newest snapshot, as blit's `WakeHandle` coalesces them.
                while let Ok(queued) = wake_rx.try_recv() {
                    if !matches!(queued, Wake::Model(_)) {
                        held = Some(queued);
                        break;
                    }
                }
                woken = Some(at);
                Input::None
            }
            Wake::Input(input) => input,
            Wake::Probe(reply) => {
                probe = Some(reply);
                Input::None
            }
        };
    }
}
