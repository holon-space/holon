//! The screen shows the notice of a view whose query left out its sort column
//! above the lines of the view.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;

use holon_blit::app_main::HeadlessScreen;
use holon_blit::app_main::TuiState;
use holon_frontend::ReactiveViewModel;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::sort_notice::every_layout_draws_its_notice;
use holon_tui::geometry::TuiGeometry;

#[test]
fn the_notice_stands_above_the_lines_in_every_layout() {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("runtime of the engine"));
    runtime.clone().block_on(async move {
        let env = TestEnvironment::new_running(runtime.clone())
            .await
            .expect("start a running environment");
        let engine = env.reactive_engine.get().expect("a running engine").clone();
        let shown = Arc::new(Mutex::new(Arc::new(ReactiveViewModel::empty())));
        let mut state = TuiState {
            session: engine.session().clone(),
            engine: engine.clone(),
            rt_handle: runtime.handle().clone(),
            status_message: "Ready".to_string(),
            current_model: shown.clone(),
            // The test sets the model, not the layout of the vault.
            watch_started: Arc::new(AtomicBool::new(true)),
            last_registry: TuiGeometry::new(),
            focus_index: Arc::new(AtomicUsize::new(0)),
            focus_pin: Arc::new(Mutex::new(None)),
            edit_state: Arc::new(Mutex::new(None)),
            leader_pending: Arc::new(AtomicBool::new(false)),
            wake: Arc::new(|| {}),
        };
        every_layout_draws_its_notice(&engine, |model, width| {
            *shown.lock().unwrap() = model;
            let mut screen = HeadlessScreen::new(width as u16, 40);
            screen.frame(&mut state, blit::input::Input::None);
            screen.plain_text()
        })
        .await;
    });
}
