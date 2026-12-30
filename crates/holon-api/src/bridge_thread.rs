//! Synchronous waits on the runtime from code that may itself run on one of
//! its workers.
//!
//! A wait that blocks a worker takes that worker away from every task, timer
//! and IO source the awaited future needs; with as many such waits as workers,
//! nothing is left to drive them and the process hangs at 0 % CPU.
//! [`block_on_runtime`] gives a worker's core to another thread for the time
//! of the wait instead.
//!
//! Every other caller waits on a bridge thread: a fresh OS thread that runs the
//! wait outside the caller's runtime context and joins back at once. The OS and
//! every thread-keyed facility see an anonymous new thread, so observability
//! tooling that attributes work per thread (the PBT harness charges SQL spans
//! to the test scope owning the emitting thread) loses what a bridge does
//! unless [`capture`] carries the spawner's context across.

use std::cell::Cell;
use std::sync::RwLock;

/// Places that still wait on a thread that must not wait; remove each one with
/// its repair.
const KNOWN_WAITS: [&str; 3] = [
    "ReactiveEngine::list_templates",
    "ReactiveEngine::resolve_block",
    "BlockCellRegistry::arm_text_undo",
];

/// Tests only: the rigs judge a tree through this service on the thread that
/// also draws their window. No window uses it.
const WAITS_OF_TEST_RIGS: [&str; 1] = ["HeadlessBuilderServices::watch_query"];

thread_local! {
    static MUST_NOT_WAIT: Cell<bool> = const { Cell::new(false) };
}

/// The calling thread draws a window and takes its keys: from now on
/// [`block_on_runtime`] on it is a programming error.
pub fn forbid_waits_on_this_thread() {
    MUST_NOT_WAIT.set(true);
}

fn check_may_wait(site: &str) {
    if MUST_NOT_WAIT.get() && !KNOWN_WAITS.contains(&site) && !WAITS_OF_TEST_RIGS.contains(&site) {
        let refusal = format!("{site}: the thread of the window must not wait for the runtime");
        if cfg!(debug_assertions) {
            panic!("{refusal}");
        }
        tracing::error!("{refusal}");
    }
}

/// Wait for `fut` on `rt` from synchronous code. `site` names the caller in the
/// panic of a bridge thread.
///
/// On a multi-thread runtime thread the worker's core moves to another thread
/// while the wait runs (`block_in_place`), so the runtime keeps driving the
/// future; this takes one thread of the blocking pool per concurrent wait.
/// Every other caller waits on a bridge thread.
pub fn block_on_runtime<F>(site: &'static str, rt: &tokio::runtime::Handle, fut: F) -> F::Output
where
    F: std::future::Future + Send,
    F::Output: Send,
{
    check_may_wait(site);
    #[cfg(not(target_arch = "wasm32"))]
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|current| current.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        return tokio::task::block_in_place(|| rt.block_on(fut));
    }
    let bridge = capture();
    std::thread::scope(|s| {
        s.spawn(|| bridge.run(|| rt.block_on(fut)))
            .join()
            .unwrap_or_else(|_| panic!("{site}: bridge thread panicked"))
    })
}

/// How an observability system identifies the context a bridge must inherit.
/// Opaque here on purpose: this module knows only that the value names the
/// spawner's context and that the installer can re-enter it.
#[derive(Clone, Copy, Debug)]
pub struct BridgeThreadHook {
    /// The calling thread's context, read on the SPAWNER before the bridge
    /// starts. `None` means the spawner has no context to pass on.
    pub current: fn() -> Option<u64>,
    /// Enter `context` on the calling (bridge) thread.
    pub enter: fn(u64),
    /// Leave the context — the bridge thread is about to exit, and thread ids
    /// are recycled, so a left-behind registration would misattribute whatever
    /// thread the OS hands the id to next.
    pub leave: fn(),
}

static HOOKS: RwLock<Vec<BridgeThreadHook>> = RwLock::new(Vec::new());

/// Add a bridge-thread hook to those of the process.
pub fn install_bridge_thread_hook(hook: BridgeThreadHook) {
    HOOKS.write().unwrap().push(hook);
}

/// Capture the spawner's context. Call on the SPAWNING thread, then
/// [`BridgeContext::run`] the bridge body inside the new thread.
pub fn capture() -> BridgeContext {
    BridgeContext(
        HOOKS
            .read()
            .unwrap()
            .iter()
            .filter_map(|hook| (hook.current)().map(|c| (*hook, c)))
            .collect(),
    )
}

/// The spawner's context of each hook, ready to be entered on a bridge thread.
pub struct BridgeContext(Vec<(BridgeThreadHook, u64)>);

impl BridgeContext {
    /// Run the bridge body with the spawner's context entered.
    pub fn run<T>(self, body: impl FnOnce() -> T) -> T {
        // A panicking bridge body must still leave: the thread id it holds is
        // about to be recycled to an unrelated thread.
        let _leave: Vec<LeaveOnDrop> = self
            .0
            .into_iter()
            .map(|(hook, context)| {
                (hook.enter)(context);
                LeaveOnDrop(hook)
            })
            .collect();
        body()
    }
}

struct LeaveOnDrop(BridgeThreadHook);

impl Drop for LeaveOnDrop {
    fn drop(&mut self) {
        (self.0.leave)();
    }
}
