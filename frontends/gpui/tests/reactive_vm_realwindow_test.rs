//! Real-window test for reactive ViewModel rendering.
//!
//! Uses `Application::run()` on the main thread (real macOS event loop),
//! NOT `TestAppContext::run_until_parked()` which masks frame-timing issues.
//!
//! A background thread mutates data via `Mutable::set()` (thread-safe) and
//! verifies that the GPUI event loop fires the signal, re-renders children,
//! and updates their `display` Mutable — all through natural frame cycles.
//!
//! Run: cargo test -p holon-gpui --test reactive_vm_realwindow_test
#![recursion_limit = "256"]

#[path = "pbt_harness/mod.rs"]
mod pbt_harness;

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc::sync_channel;
use std::time::Duration;

use futures_signals::signal::Mutable;
use gpui::prelude::*;
use gpui::*;
use holon_gpui::reactive_vm_poc::*;
use pbt_harness::settle::HANG_DEADLINE;
use pbt_harness::settle::poll_until;
use pbt_harness::settle::recv_within;
use pbt_harness::windowed_wide::SETTLE_DEADLINE;

struct Handles {
    data_m: Mutable<Arc<DataRow>>,
    child_render_counts: Vec<Arc<AtomicUsize>>,
    child_displays: Vec<Mutable<String>>,
}

unsafe impl Send for Handles {}

struct OpaqueWrapper {
    root: Entity<ReactiveNode>,
}
impl Render for OpaqueWrapper {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.root.clone())
    }
}

fn main() {
    watchdog::arm();
    // QUARANTINE (pre-existing wedge, tracked separately): this `harness =
    // false` binary opens a REAL main-thread GPUI window. A test runner's
    // collection probe (`cargo nextest`'s `--list --format terse`) would
    // otherwise run this whole body and hang at window init, blocking
    // collection of every other binary in the crate. Honor the custom-harness
    // `--list` contract by reporting zero tests so collection proceeds; the
    // test still runs under a direct `cargo test --test
    // reactive_vm_realwindow_test`.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--list") {
        if args.iter().any(|a| a == "--format") {
            // terse/json list format: emit nothing (no tests).
        }
        return;
    }

    eprintln!("\nrunning reactive_vm_realwindow_test\n");

    let (handles_tx, handles_rx) = sync_channel::<Handles>(1);
    let (quit_tx, quit_rx) = futures::channel::oneshot::channel::<()>();

    let test_thread = std::thread::spawn(move || {
        eprint!("  waiting for GPUI window ... ");
        let h = recv_within(&handles_rx, SETTLE_DEADLINE)
            .expect("timed out waiting for GPUI window to create entities");
        eprintln!("ok");

        // Wait for initial render (poll render_count until > 0)
        eprint!("  waiting for initial render ... ");
        let rendered = poll_until(HANG_DEADLINE.at_most(Duration::from_secs(10)), || {
            h.child_render_counts
                .iter()
                .all(|c| c.load(Ordering::Relaxed) >= 1)
        });
        assert!(rendered, "timed out waiting for initial render");
        eprintln!("ok");

        let before: Vec<usize> = h
            .child_render_counts
            .iter()
            .map(|c| c.load(Ordering::Relaxed))
            .collect();

        // Change data via Mutable (thread-safe, no GPUI context needed)
        eprint!("  changing data via Mutable::set ... ");
        h.data_m
            .set(Arc::new(make_row("demo", "RealWindow Updated!", "low")));
        eprintln!("ok");

        // Wait for signal → display update → cx.notify() → render
        // In the real event loop this goes through natural frame cycles,
        // NOT run_until_parked which drains everything synchronously.
        eprint!("  waiting for signal + re-render ... ");
        let all_re_rendered = poll_until(HANG_DEADLINE.at_most(Duration::from_secs(10)), || {
            h.child_render_counts
                .iter()
                .zip(before.iter())
                .all(|(c, b)| c.load(Ordering::Relaxed) > *b)
        });
        assert!(
            all_re_rendered,
            "timed out waiting for re-render after data change — signal→cx.notify()→render \
                 path broken in real event loop. Before: {before:?}, Current: {:?}",
            h.child_render_counts
                .iter()
                .map(|c| c.load(Ordering::Relaxed))
                .collect::<Vec<_>>()
        );
        eprintln!("ok");

        // Verify display Mutables have correct value (signal fired and updated
        // them)
        eprint!("  verifying display Mutable values ... ");
        let d0 = h.child_displays[0].get_cloned();
        assert!(
            d0.contains("RealWindow Updated!"),
            "child[0] display not updated by signal: '{d0}'"
        );
        let d1 = h.child_displays[1].get_cloned();
        assert!(
            d1.contains("low"),
            "child[1] display not updated by signal: '{d1}'"
        );
        eprintln!("ok");

        eprintln!("\n  all real-window assertions passed\n");
        let _ = quit_tx.send(());
    });

    let app = Application::with_platform(gpui_platform::current_platform(false));
    app.run(move |cx| {
        let data = Arc::new(make_row("demo", "Hello World", "high"));
        let root_expr = expr(
            "row",
            vec![
                positional_arg(expr("text", vec![positional_arg(col_ref("content"))])),
                positional_arg(expr("badge", vec![positional_arg(col_ref("priority"))])),
            ],
        );

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(100.0), px(100.0)),
                    size: size(px(400.0), px(200.0)),
                })),
                ..Default::default()
            },
            |_, cx| {
                let root =
                    cx.new(|cx| ReactiveNode::new(root_expr, data, default_interpreter(), cx));

                let child_render_counts: Vec<Arc<AtomicUsize>> = root
                    .read(cx)
                    .children
                    .iter()
                    .map(|c| c.read(cx).render_count.clone())
                    .collect();
                let child_displays: Vec<Mutable<String>> = root
                    .read(cx)
                    .children
                    .iter()
                    .map(|c| c.read(cx).display.clone())
                    .collect();

                handles_tx
                    .send(Handles {
                        data_m: root.read(cx).data.clone(),
                        child_render_counts,
                        child_displays,
                    })
                    .expect("failed to send handles");

                cx.new(|_cx| OpaqueWrapper { root })
            },
        )
        .expect("failed to open window");

        // A panicking test thread drops the sender, which quits too: its
        // panic then surfaces at the join below instead of a hung window.
        cx.spawn(async move |cx| {
            let _sent_or_dropped = quit_rx.await;
            cx.update(|cx| cx.quit());
            Ok::<_, anyhow::Error>(())
        })
        .detach();
    });

    test_thread.join().expect("test thread panicked");
}

// Installs the windowed capturing tracing subscriber before this binary's
// first line of test code (see tests/test_init/mod.rs).
mod test_init;
#[path = "support/watchdog.rs"]
mod watchdog;
