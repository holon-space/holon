//! A condition raised or cleared on the session bus reaches the toast stack
//! through the window's condition bridge. Settling the window must not return
//! before a frame shows every raise and clear, also while every tokio worker
//! is held: a held worker is how a loaded host delays a tokio hop. After more
//! changes than the bus keeps for the bridge, the stack shows exactly the
//! conditions in effect, each with its latest text, and no toast about lost
//! changes. The pending-write and oracle-status bridges are drawn the same way.
//!
//! The row bridges have the same property in
//! `settle_waits_for_late_row_bridge`; this one holds the condition bridge.
//!
//! @pbt kind windowed
//! @pbt covers settle-condition-bridge — `settle_window` returns only after
//! the toast stack shows every condition change raised before it, for every
//! drawn tokio hold
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone is headless and
//! paints no toast

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use holon_conditions::Condition;
use holon_conditions::ConditionKind;
use holon_frontend::geometry::GeometryProvider;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_gpui::oracles_ui::ORACLE_BANNER;
use holon_gpui::share_ui::DEGRADED_TOAST_STACK;
use holon_gpui::share_ui::PendingWritesGlobal;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_seeded;
use holon_integration_tests::pbt::composed::case_budget::cases_or;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_mcp_client::PendingWriteStore;
use holon_mcp_client::write_authorization::PendingState;
use holon_mcp_client::write_authorization::PendingWrite;
use holon_oracles::status::Finding;
use holon_oracles::status::OracleStatus;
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

/// Two subjects fit the toast stack of the default window, so each shown
/// subject is named on screen rather than counted.
const SUBJECTS: [&str; 2] = ["probe-alpha", "probe-bravo"];

/// More changes than the bus holds for a reader that falls behind.
const BUS_OVERFLOW: usize = 70;

/// More pending-write events than their bus holds for a reader that falls
/// behind.
const PENDING_OVERFLOW: usize = 300;

/// The toast that discloses pending-write events the bridge could not read.
const WRITE_EVENTS_LOST: &str = "Connector write events lost";

/// The toast label a pending connector write shows.
const WRITE_PENDING: &str = "Connector write needs approval";

#[derive(Clone, Copy, Debug)]
enum Change {
    Raise(usize),
    Clear(usize),
    /// A raise from a thread outside GPUI, started before the settle and
    /// emitted once the settle has started (before its first pump turn).
    RaiseOffThread(usize),
    /// `BUS_OVERFLOW` raise-clear pairs of a subject, with no frame between.
    Flood(usize),
    /// The window settles, so the stack shows what is raised so far.
    Settle,
    /// A connector write queued for approval on the pending-write store.
    PendingWrite,
    /// `PENDING_OVERFLOW` writes queued, with no frame between.
    PendingFlood,
    /// The oracle status holds one violation (`true`) or none.
    Violation(bool),
}

fn pending_write() -> PendingWrite {
    PendingWrite {
        entity_name: holon_api::EntityName::from("items"),
        op_name: "write_item".to_string(),
        params: holon_core::storage::types::StorageEntity::new(),
        connector: "probe-connector".to_string(),
        tool: "write-item".to_string(),
        display: "Write item".to_string(),
        state: PendingState::AwaitingConfirmation,
        dispatch_count: 0,
    }
}

fn oracle_violations(on: bool) -> Vec<Finding> {
    if on {
        vec![Finding::violation(
            "settle-probe",
            "probe violation".to_string(),
            std::time::UNIX_EPOCH,
        )]
    } else {
        Vec::new()
    }
}

/// `version` makes the text of a repeated raise differ from the one before.
fn condition(subject: usize, version: usize) -> Condition {
    Condition {
        subject: format!("integration:{}", SUBJECTS[subject]),
        reason: ConditionKind::IntegrationConnectFailed {
            integration: SUBJECTS[subject].to_string(),
            error: format!("sidecar {version} not found"),
        },
    }
}

fn toast(subject: usize, version: usize) -> String {
    format!(
        "⛔  Integration unavailable — {}: sidecar {version} not found",
        SUBJECTS[subject]
    )
}

/// One window booted, settled, then every worker blocked until `hold_ms`
/// after `changes` start to go onto the bus; one settle after them must show
/// the stack the changes leave. The drawn hold is the input, not a wait.
fn case(changes: &[Change], hold_ms: u64) -> Result<(), TestCaseError> {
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

    OracleStatus::global().set_structural(Vec::new());
    let pending = Arc::new(PendingWriteStore::new());
    app.update(|cx| cx.set_global(PendingWritesGlobal(pending.clone())));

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
                "Holon-SettleConditionBridge-Windowed",
                cx,
            )
        })
        .expect("window opened over the booted session");
    let settle = || {
        settle_window(
            &app,
            &bounds,
            engine.ui_watermark(),
            &mut || {},
            SETTLE_DEADLINE,
        )
        .unwrap_or_else(|e| panic!("window settle: {e}"))
    };
    settle();

    let held = hold_tokio_workers_until_released(runtime.handle());
    let release = std::thread::spawn(move || {
        pause(HANG_DEADLINE.at_most(Duration::from_millis(hold_ms)));
        drop(held);
    });
    let mut raised = BTreeMap::new();
    let mut during_settle = Vec::new();
    let mut writes = 0;
    let mut violation = false;
    for (version, change) in changes.iter().enumerate() {
        match *change {
            Change::Raise(s) => {
                bus.emit(condition(s, version));
                raised.insert(s, version);
            }
            Change::Clear(s) => {
                bus.clear(&condition(s, version).condition_key());
                raised.remove(&s);
            }
            Change::RaiseOffThread(s) => {
                let bus = bus.clone();
                let (go, started) = std::sync::mpsc::channel::<()>();
                let emitter = std::thread::spawn(move || {
                    started.recv().expect("the settle signals its start");
                    bus.emit(condition(s, version));
                });
                during_settle.push((s, version, go, emitter));
            }
            Change::Flood(s) => {
                for _ in 0..BUS_OVERFLOW {
                    bus.emit(condition(s, version));
                    bus.clear(&condition(s, version).condition_key());
                }
                raised.remove(&s);
            }
            Change::Settle => {
                settle();
            }
            Change::PendingWrite => {
                writes += 1;
                pending.enqueue_pending(&format!("probe-write-{writes}"), pending_write());
            }
            Change::PendingFlood => {
                for _ in 0..PENDING_OVERFLOW {
                    writes += 1;
                    pending.enqueue_pending(&format!("probe-write-{writes}"), pending_write());
                }
            }
            Change::Violation(on) => {
                OracleStatus::global().set_structural(oracle_violations(on));
                violation = on;
            }
        }
    }
    // Every in-order change precedes the off-thread raises.
    raised.extend(
        during_settle
            .iter()
            .map(|(s, version, _, _)| (*s, *version)),
    );
    let mut emitters = Some(during_settle);
    settle_window(
        &app,
        &bounds,
        engine.ui_watermark(),
        &mut || {
            for (_, _, go, emitter) in emitters.take().into_iter().flatten() {
                go.send(()).expect("the emitter waits for the settle");
                emitter.join().expect("the emitting thread");
            }
        },
        SETTLE_DEADLINE,
    )
    .unwrap_or_else(|e| panic!("window settle: {e}"));
    let painted = bounds
        .element_info(DEGRADED_TOAST_STACK)
        .and_then(|info| info.displayed_text)
        .unwrap_or_default();
    let banner = bounds.element_info(ORACLE_BANNER).is_some();
    OracleStatus::global().set_structural(Vec::new());
    release.join().expect("the hold's release thread");

    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(bundle);

    let writes_lost = changes.iter().any(|c| matches!(c, Change::PendingFlood));
    prop_assert_eq!(
        painted.contains(WRITE_EVENTS_LOST),
        writes_lost,
        "after {:?} in one frame, the settled toast stack {} the lost-write-events toast: {:?}",
        changes,
        if writes_lost { "lacks" } else { "shows" },
        painted
    );
    prop_assert_eq!(
        painted.contains(WRITE_PENDING),
        writes > 0,
        "after {:?} with every tokio worker held {} ms, the settled toast stack {} the pending write: {:?}",
        changes,
        hold_ms,
        if writes > 0 { "lacks" } else { "shows" },
        painted
    );
    prop_assert_eq!(
        banner,
        violation,
        "after {:?} with every tokio worker held {} ms, the settled window {} the oracle banner",
        changes,
        hold_ms,
        if violation { "lacks" } else { "paints" }
    );
    let shown: BTreeSet<String> = painted
        .split(" · ")
        .filter(|t| !t.is_empty() && !t.contains(WRITE_PENDING) && !t.contains(WRITE_EVENTS_LOST))
        .map(str::to_string)
        .collect();
    let in_effect: BTreeSet<String> = raised.iter().map(|(s, v)| toast(*s, *v)).collect();
    prop_assert_eq!(
        shown,
        in_effect,
        "after {:?} with every tokio worker held {} ms, the settled toast stack (left) is not \
         the conditions in effect (right)",
        changes,
        hold_ms
    );
    Ok(())
}

fn change() -> impl Strategy<Value = Change> {
    prop_oneof![
        (0..SUBJECTS.len()).prop_map(Change::Raise),
        (0..SUBJECTS.len()).prop_map(Change::Clear),
        (0..SUBJECTS.len()).prop_map(Change::RaiseOffThread),
        (0..SUBJECTS.len()).prop_map(Change::Flood),
        Just(Change::Settle),
    ]
}

#[test]
fn settle_waits_for_the_condition_bridge() {
    let found: [(&[Change], u64); 9] = [
        (&[Change::Raise(0)], 500),
        (&[Change::Raise(0), Change::Raise(1), Change::Clear(0)], 300),
        (&[Change::Raise(0), Change::Flood(1)], 0),
        (
            &[
                Change::Raise(0),
                Change::Settle,
                Change::Clear(0),
                Change::Flood(1),
            ],
            0,
        ),
        (
            &[
                Change::Raise(0),
                Change::Settle,
                Change::Raise(0),
                Change::Flood(1),
            ],
            0,
        ),
        (&[Change::PendingWrite], 500),
        (&[Change::Violation(true)], 500),
        (&[Change::RaiseOffThread(0)], 0),
        (&[Change::PendingFlood], 0),
    ];
    for (changes, hold_ms) in found {
        if let Err(e) = case(changes, hold_ms) {
            panic!("[condition-bridge] static example {changes:?}, hold {hold_ms} ms: {e}");
        }
    }
    // Each case boots a window: the static examples and the cases stay under
    // the test's nextest cap at load.
    let mut runner = TestRunner::new(Config {
        cases: cases_or("PROPTEST_CASES", 2),
        max_shrink_iters: 4,
        ..Config::default()
    });
    let strategy = (prop::collection::vec(change(), 1..5), 0u64..800);
    if let Err(e) = runner.run(&strategy, |(changes, hold_ms)| case(&changes, hold_ms)) {
        panic!("[condition-bridge] {e}");
    }
}
