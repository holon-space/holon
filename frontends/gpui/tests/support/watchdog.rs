//! The hang watchdog of the holon-gpui test processes. Nextest runs each test
//! in its own process, so one arm per process bounds every test of the binary
//! by the clock, whatever it waits on: a test that outlives its budget aborts
//! with a `HANG WATCHDOG:` line that names it, before the nextest cap kills it
//! with a bare TIMEOUT.
//!
//! The lib tests (`src/lib.rs`, `#[cfg(test)]`) and `tests/main.rs` arm it from
//! a `#[ctor]`; each `harness = false` target arms it as the first statement of
//! its own `main`. Each arm appends a record to `$HOLON_WATCHDOG_RECORD`, and
//! scripts/windowed-gate.py fails every test that ran without one, and every
//! budget that is not below the cap nextest gives its test.

#![allow(dead_code)] // each binary reads a different subset

use std::fmt::Write as _;
use std::io::Write as _;
use std::os::fd::FromRawFd as _;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// The budget of every test that no other row names.
pub const DEFAULT_BUDGET: u64 = 105;

/// `(nextest binary id or "*", test-name prefix or "*", budget s)`: the first
/// row that matches a test sets its budget. The one place that sets a budget.
pub const BUDGETS: &[(&str, &str, u64)] = &[
    ("holon-gpui::main", "watchdog_probe::", 5),
    ("holon-gpui::main", "gpui_composed_windowed_loop::", 570),
    (
        "holon-gpui::main",
        "window_joins_session_windowed_pbt::",
        270,
    ),
    // Each of its ~35 cases takes up to ~22 s on the builder.
    (
        "holon-gpui::main",
        "editor_present_row_windowed_late_answer::",
        900,
    ),
    // Each step waits for a write, and a much-edited page gets one a second.
    ("holon-gpui::main", "editor_present_row_windowed", 400),
    ("*", "*", DEFAULT_BUDGET),
];

/// What the last harness wait waited for. The watchdog only `try_lock`s it, so
/// a test that holds it cannot stop the abort.
pub static LAST_STEP: Mutex<String> = Mutex::new(String::new());

/// Record that the harness now waits for `target`, at most `deadline`.
pub fn step(target: &str, deadline: Duration) {
    let mut slot = LAST_STEP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    slot.clear();
    write!(slot, "{target} (hang deadline {deadline:?})").expect("a String takes every write");
}

/// The budget of `test` in `binary`.
pub fn budget(binary: &str, test: &str) -> u64 {
    BUDGETS
        .iter()
        .find(|(b, prefix, _)| {
            (*b == "*" || *b == binary) && (*prefix == "*" || test.starts_with(prefix))
        })
        .map(|(_, _, secs)| *secs)
        .expect("BUDGETS ends with a (\"*\", \"*\", ..) row")
}

/// The test of this process: the filter of nextest's `--exact <name>`.
fn test_name() -> String {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().any(|a| a == "--exact") {
        true => args
            .into_iter()
            .find(|a| !a.starts_with('-'))
            .unwrap_or_else(|| "<unknown test>".to_string()),
        false => "<unknown test>".to_string(),
    }
}

/// Start the watchdog of this process. Outside nextest's process-per-test a
/// budget would bound a whole binary, not one test, so it does not arm there
/// and says so.
pub fn arm() {
    if std::env::var("NEXTEST_EXECUTION_MODE").as_deref() != Ok("process-per-test") {
        eprintln!("HANG WATCHDOG: not armed (not under nextest process-per-test)");
        return;
    }
    let binary = std::env::var("NEXTEST_BINARY_ID")
        .expect("nextest sets NEXTEST_BINARY_ID in every process-per-test process");
    let test = test_name();
    let budget = budget(&binary, &test);
    let record = format!("{binary}\t{test}\t{budget}\n");
    let started = Instant::now();
    std::thread::Builder::new()
        .name("hang-watchdog".to_string())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(budget));
            let step = match LAST_STEP.try_lock() {
                Ok(slot) if slot.is_empty() => "none recorded".to_string(),
                Ok(slot) => slot.clone(),
                Err(std::sync::TryLockError::Poisoned(slot)) => slot.into_inner().clone(),
                Err(std::sync::TryLockError::WouldBlock) => "unreadable (the slot is locked)".to_string(),
            };
            let line = format!(
                "HANG WATCHDOG: {test} exceeded {budget} s (elapsed {} s); last harness step: {step}\n\
                 HANG WATCHDOG: no thread backtraces taken (std reads no other thread's stack)\n",
                started.elapsed().as_secs()
            );
            // Straight to fd 2: `eprintln!` takes the stderr lock, which a hung
            // test thread may hold.
            let mut stderr = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(2) });
            stderr.write_all(line.as_bytes()).unwrap_or_else(|_| std::process::abort());
            std::process::abort();
        })
        .expect("spawn the hang watchdog thread");
    if let Some(path) = std::env::var_os("HOLON_WATCHDOG_RECORD") {
        // One append write per process: the gate runs several units at once.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(record.as_bytes()))
            .unwrap_or_else(|e| {
                panic!("HANG WATCHDOG: cannot append the arm record to {path:?}: {e}")
            });
    }
}
