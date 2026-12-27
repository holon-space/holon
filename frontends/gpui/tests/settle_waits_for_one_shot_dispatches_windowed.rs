//! A one-shot dispatch runs its op on tokio and applies the answer to the
//! window on GPUI's executor. Settling the window must not return before the
//! answer is applied, also while every tokio worker is held: a held worker is
//! how a loaded host delays the tokio leg.
//!
//! The drawn dispatches are the ones a test can fire without a focused editor:
//! approving a write the store does not hold, retrying a re-import nothing
//! owes (both answer with a toast), a quick-open search, sharing a block and
//! accepting a ticket (answer into the window's state), and undo/redo (settle
//! their dispatch-journal entry).
//!
//! @pbt kind windowed
//! @pbt covers settle-one-shot-dispatch — `settle_window` returns only after
//! every dispatch fired before it applied its answer, for every drawn tokio
//! hold
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone is headless and
//! has no window dispatches

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use holon_frontend::dispatch_journal::WINDOW_REGISTRY;
use holon_frontend::geometry::GeometryProvider;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::search_ui::run_search;
use holon_gpui::share_ui::DEGRADED_TOAST_STACK;
use holon_gpui::share_ui::dispatch_accept;
use holon_gpui::share_ui::dispatch_approve;
use holon_gpui::share_ui::dispatch_redo;
use holon_gpui::share_ui::dispatch_retry_reimport;
use holon_gpui::share_ui::dispatch_share;
use holon_gpui::share_ui::dispatch_undo;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_seeded;
use holon_integration_tests::pbt::composed::case_budget::cases_or;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_mcp_client::PendingWriteStore;
use holon_pbt_core::ComponentSet;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::hold_tokio_workers_until_released;
use crate::pbt_harness::settle::pause;
use crate::pbt_harness::settle::settle_window;
use crate::pbt_harness::windowed_wide::SETTLE_DEADLINE;
use crate::pbt_harness::windowed_wide::real_text_system;

/// The toast an approval of a write the store does not hold raises.
const APPROVE_REFUSED: &str = "Connector write outcome unknown";

/// The toast a refused device remedy raises.
const REMEDY_REFUSED: &str = "Command failed";

/// What the search state holds before a search answers; every answer replaces
/// it.
const UNANSWERED: &str = "probe: no search answer applied";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dispatch {
    Approve,
    RetryReimport,
    Search,
    Share,
    Accept,
    Undo,
    Redo,
}

fn case(dispatches: &[Dispatch], hold_ms: u64) -> Result<(), TestCaseError> {
    let mut app = HeadlessAppContext::with_platform(
        real_text_system(),
        Arc::new(()) as Arc<dyn AssetSource>,
        gpui_platform::current_headless_renderer,
    );
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let resolver: IdResolver = Arc::new(Mutex::new(BTreeMap::new()));
    let set = ComponentSet::full_headless();
    let bundle = runtime
        .block_on(async { compose_sut_windowed_base_seeded(&set, &resolver, &[], &[]).await });
    let session = bundle
        .session
        .clone()
        .expect("full_headless -> booted FrontendSession");
    let engine = bundle
        .reactive
        .clone()
        .expect("full_headless -> booted ReactiveEngine");
    let bus = bundle
        .frontend
        .clone()
        .expect("full_headless -> booted frontend component")
        .degraded_bus()
        .expect("the booted session's degraded bus");

    let bounds = BoundsRegistry::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                NavigationState::new(),
                bounds.clone(),
                None,
                Some(bus.clone()),
                None,
                "Holon-SettleOneShotDispatches-Windowed",
                cx,
            )
        })
        .expect("window opened over the booted session");
    let settle = |app: &HeadlessAppContext| {
        settle_window(
            app,
            &bounds,
            engine.ui_watermark(),
            &mut || {},
            SETTLE_DEADLINE,
        )
        .unwrap_or_else(|e| panic!("window settle: {e}"))
    };
    settle(&app);

    let window = rebind.window();
    let search = rebind.search_state();
    let store = Arc::new(PendingWriteStore::new());
    let journal = engine.ui_state().dispatch_journal();
    let held = hold_tokio_workers_until_released(runtime.handle());
    let release = std::thread::spawn(move || {
        pause(HANG_DEADLINE.at_most(Duration::from_millis(hold_ms)));
        drop(held);
    });
    let mut search_generation = None;
    for (n, dispatch) in dispatches.iter().enumerate() {
        app.update(|cx| {
            let async_cx = cx.to_async();
            let share = rebind.share_state(cx);
            let watermark = engine.ui_watermark().clone();
            match dispatch {
                Dispatch::Approve => dispatch_approve(
                    session.clone(),
                    store.clone(),
                    runtime.handle().clone(),
                    watermark,
                    share,
                    window,
                    &async_cx,
                    format!("probe-unknown-intent-{n}"),
                ),
                Dispatch::RetryReimport => dispatch_retry_reimport(
                    session.clone(),
                    runtime.handle().clone(),
                    watermark,
                    share,
                    window,
                    &async_cx,
                ),
                Dispatch::Share => {
                    share.update(cx, |s, _| {
                        s.share_error = None;
                        s.share_modal = None;
                    });
                    dispatch_share(
                        session.clone(),
                        runtime.handle().clone(),
                        watermark,
                        share,
                        window,
                        &async_cx,
                        format!("probe-missing-block-{n}"),
                    )
                }
                Dispatch::Accept => {
                    share.update(cx, |s, _| s.open_accept());
                    dispatch_accept(
                        session.clone(),
                        runtime.handle().clone(),
                        watermark,
                        share,
                        window,
                        &async_cx,
                        format!("probe-missing-parent-{n}"),
                        format!("probe-invalid-ticket-{n}"),
                    )
                }
                Dispatch::Undo | Dispatch::Redo => {
                    let undo = if *dispatch == Dispatch::Undo {
                        dispatch_undo
                    } else {
                        dispatch_redo
                    };
                    undo(
                        session.clone(),
                        runtime.handle().clone(),
                        watermark,
                        share,
                        window,
                        journal.clone(),
                        engine.ui_state().authority_reseed_handle(),
                        &async_cx,
                    )
                }
                Dispatch::Search => {
                    let generation = search.update(cx, |s, _| {
                        s.generation = s.generation.wrapping_add(1);
                        s.error = Some(UNANSWERED.to_string());
                        s.generation
                    });
                    search_generation = Some(generation);
                    run_search(
                        format!("probe {n}"),
                        generation,
                        session.clone(),
                        runtime.handle().clone(),
                        watermark,
                        search.clone(),
                        window,
                        &async_cx,
                    );
                }
            }
        });
    }
    settle(&app);
    let painted = bounds
        .element_info(DEGRADED_TOAST_STACK)
        .and_then(|info| info.displayed_text)
        .unwrap_or_default();
    let search_error = app.update(|cx| search.read(cx).error.clone());
    let (share_answered, accept_answered) = app.update(|cx| {
        let s = rebind.share_state(cx).read(cx);
        (
            s.share_error.is_some() || s.share_modal.is_some(),
            s.accept_error.is_some() || !s.show_accept_modal,
        )
    });
    let unsettled_presses: Vec<_> = journal
        .pending()
        .into_iter()
        .filter(|e| e.entity_name == WINDOW_REGISTRY)
        .collect();
    release.join().expect("the hold's release thread");

    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(bundle);

    for (dispatch, toast) in [
        (Dispatch::Approve, APPROVE_REFUSED),
        (Dispatch::RetryReimport, REMEDY_REFUSED),
    ] {
        let fired = dispatches.contains(&dispatch);
        prop_assert_eq!(
            painted.contains(toast),
            fired,
            "after {:?} with every tokio worker held {} ms, the settled toast stack {} {:?}: {:?}",
            dispatches,
            hold_ms,
            if fired { "lacks" } else { "shows" },
            toast,
            painted
        );
    }
    if dispatches.contains(&Dispatch::Share) {
        prop_assert!(
            share_answered,
            "after {:?} with every tokio worker held {} ms, the settled share state holds no \
             ticket and no error",
            dispatches,
            hold_ms
        );
    }
    if dispatches.contains(&Dispatch::Accept) {
        prop_assert!(
            accept_answered,
            "after {:?} with every tokio worker held {} ms, the settled accept modal is open \
             with no error",
            dispatches,
            hold_ms
        );
    }
    prop_assert!(
        unsettled_presses.is_empty(),
        "after {:?} with every tokio worker held {} ms, undo/redo presses are still pending in \
         the dispatch journal: {:?}",
        dispatches,
        hold_ms,
        unsettled_presses
    );
    if search_generation.is_some() {
        prop_assert_ne!(
            search_error.as_deref(),
            Some(UNANSWERED),
            "after {:?} with every tokio worker held {} ms, the settled search state holds no \
             answer",
            dispatches,
            hold_ms
        );
    }
    Ok(())
}

fn dispatch() -> impl Strategy<Value = Dispatch> {
    prop_oneof![
        Just(Dispatch::Approve),
        Just(Dispatch::RetryReimport),
        Just(Dispatch::Search),
        Just(Dispatch::Share),
        Just(Dispatch::Accept),
        Just(Dispatch::Undo),
        Just(Dispatch::Redo),
    ]
}

#[test]
fn settle_waits_for_one_shot_dispatches() {
    let found: [(&[Dispatch], u64); 6] = [
        (&[Dispatch::Approve], 500),
        (&[Dispatch::RetryReimport], 500),
        (&[Dispatch::Search], 500),
        (&[Dispatch::Share], 500),
        (&[Dispatch::Accept], 500),
        (&[Dispatch::Undo, Dispatch::Redo], 500),
    ];
    for (dispatches, hold_ms) in found {
        if let Err(e) = case(dispatches, hold_ms) {
            panic!("[one-shot-dispatch] static example {dispatches:?}, hold {hold_ms} ms: {e}");
        }
    }
    // Each case boots a window: the static examples and the cases stay under
    // the test's nextest cap at load.
    let mut runner = TestRunner::new(Config {
        cases: cases_or("PROPTEST_CASES", 2),
        max_shrink_iters: 4,
        ..Config::default()
    });
    let strategy = (prop::collection::vec(dispatch(), 1..4), 0u64..800);
    if let Err(e) = runner.run(&strategy, |(dispatches, hold_ms)| {
        case(&dispatches, hold_ms)
    }) {
        panic!("[one-shot-dispatch] {e}");
    }
}
