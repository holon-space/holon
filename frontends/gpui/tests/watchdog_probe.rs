//! The oracle of the hang watchdog (support/watchdog.rs). With
//! `HOLON_WATCHDOG_PROBE=1` each test hangs past its `watchdog_probe::` budget
//! in one form a hang can take; under nextest each must end with SIGABRT and a
//! `HANG WATCHDOG:` line that names it, never with a TIMEOUT and never green.
//! Without the flag each returns at once.

use std::time::Duration;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::HangDeadline;
use crate::pbt_harness::settle::pause;

const PAST_THE_CAP: Duration = Duration::from_secs(500);

fn probing() -> bool {
    std::env::var_os("HOLON_WATCHDOG_PROBE").is_some()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build the probe's tokio runtime")
}

#[test]
fn linked_wait_until_past_the_cap() {
    if !probing() {
        return;
    }
    let ended = runtime().block_on(holon_integration_tests::polling::wait_until(
        "a target no probe reaches",
        PAST_THE_CAP,
        || async { holon_integration_tests::polling::Probe::<()>::NotYet("never".to_string()) },
    ));
    panic!("the wait ended: {ended:?}");
}

#[test]
fn retry_until_ok_past_the_cap() {
    if !probing() {
        return;
    }
    let ended = runtime().block_on(holon_pbt_core::retry::retry_until_ok(
        PAST_THE_CAP,
        Duration::from_millis(50),
        async || Err::<(), _>("never"),
    ));
    panic!("the retry ended: {ended:?}");
}

#[test]
fn wait_for_element_bounds_past_the_cap() {
    if !probing() {
        return;
    }
    let bounds = holon_gpui::geometry::BoundsRegistry::new();
    let ended = runtime().block_on(holon_integration_tests::polling::wait_for_element_bounds(
        &bounds,
        "an entity no frame draws",
        PAST_THE_CAP,
    ));
    panic!("the wait ended: {ended:?}");
}

#[test]
fn park_through_an_alias() {
    if !probing() {
        return;
    }
    use std::thread::park as hold;
    loop {
        hold();
    }
}

#[test]
fn park_through_a_fn_pointer() {
    if !probing() {
        return;
    }
    let hold: fn() = std::thread::park;
    loop {
        hold();
    }
}

#[test]
fn duration_under_a_type_alias() {
    if !probing() {
        return;
    }
    type Span = Duration;
    fn hold(span: Span) {
        std::thread::sleep(span);
    }
    hold(PAST_THE_CAP);
    panic!("the hold ended");
}

#[test]
fn wait_length_as_a_number() {
    if !probing() {
        return;
    }
    fn hold_secs(secs: u64) {
        std::thread::sleep(Duration::from_secs(secs));
    }
    hold_secs(500);
    panic!("the hold ended");
}

#[test]
fn hang_deadline_by_transmute() {
    if !probing() {
        return;
    }
    let long = unsafe { std::mem::transmute::<Duration, HangDeadline>(PAST_THE_CAP) };
    pause(long);
    panic!("the pause ended");
}

#[test]
fn sleep_in_a_loop() {
    if !probing() {
        return;
    }
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[test]
fn spin() {
    if !probing() {
        return;
    }
    loop {
        std::hint::spin_loop();
    }
}

/// Each wait is below the budget; their sum is not, like a test whose settles
/// add up past its cap. With no watchdog this test passes.
#[test]
fn sum_of_waits_each_below_the_budget() {
    if !probing() {
        return;
    }
    for _ in 0..10 {
        pause(HANG_DEADLINE.at_most(Duration::from_secs(1)));
    }
}

#[test]
fn hold_the_step_slot() {
    if !probing() {
        return;
    }
    std::mem::forget(
        crate::watchdog::LAST_STEP
            .lock()
            .expect("the step slot is not poisoned"),
    );
    loop {
        std::thread::park();
    }
}
