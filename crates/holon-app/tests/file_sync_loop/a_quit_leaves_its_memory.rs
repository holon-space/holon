//! A quit waits for the task of the loop, and the memory of the loop can be in
//! the swap. So the task leaves it to a thread that nobody waits for.

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::backtrace::Backtrace;
use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::AtomicI64;

use holon_api::lifecycle::DEFAULT_SHUTDOWN_TIMEOUT;

use super::*;

thread_local! {
    static OF_THE_RUNTIME: Cell<bool> = const { Cell::new(false) };
    /// As [`HELD_BLOCKS`], of this thread since the freeing is slow.
    static SINCE_SLOW: Cell<i64> = const { Cell::new(0) };
}

/// Blocks of memory that threads of the runtime took and did not give back.
static HELD_BLOCKS: AtomicI64 = AtomicI64::new(0);

/// As if the memory were in the swap: a thread that gives back more than
/// [`QUICK`] blocks waits for each further one.
static SLOW: AtomicBool = AtomicBool::new(false);
static WAITED: AtomicUsize = AtomicUsize::new(0);
/// Of the threads of the runtime: where some of the waits were.
static WHERE: Mutex<Vec<Backtrace>> = Mutex::new(Vec::new());
/// The numbers above are of the whole program.
static ALONE: Mutex<()> = Mutex::new(());
const QUICK: i64 = 500;

struct Counts;

fn count(blocks: i64) {
    if OF_THE_RUNTIME.get() {
        HELD_BLOCKS.fetch_add(blocks, Ordering::SeqCst);
    }
    if SLOW.load(Ordering::SeqCst) {
        SINCE_SLOW.set(SINCE_SLOW.get() + blocks);
        if blocks < 0 && SINCE_SLOW.get() < -QUICK {
            WAITED.fetch_add(1, Ordering::SeqCst);
            if OF_THE_RUNTIME.get() && SINCE_SLOW.get() % 50 == 0 {
                // Its own blocks do not count.
                let since = SINCE_SLOW.replace(i64::MAX / 2);
                let at = Backtrace::force_capture();
                WHERE.lock().unwrap().push(at);
                SINCE_SLOW.set(since);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

unsafe impl GlobalAlloc for Counts {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(1);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(1);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        unsafe { System.realloc(at, layout, size) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        count(-1);
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTS: Counts = Counts;

/// The frames of our own code and of its drops, for each wait in [`WHERE`].
fn frees_in_the_runtime() -> String {
    let all = std::mem::take(&mut *WHERE.lock().unwrap());
    let ours = |at: Backtrace| {
        let at = at.to_string();
        let ours = at
            .lines()
            .filter(|l| l.contains("holon_") && !l.contains(" at "));
        let ours: Vec<_> = ours.map(|l| format!("{:.140}", l.trim())).take(8).collect();
        ours.join("\n")
    };
    let all: BTreeSet<_> = all.into_iter().map(ours).collect();
    all.into_iter().collect::<Vec<_>>().join("\n--\n")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .on_thread_start(|| OF_THE_RUNTIME.set(true))
        .enable_all()
        .build()
        .expect("a runtime")
}

pub(super) async fn at_rest(
    kind: StoreKind,
    pages: usize,
    lines: usize,
) -> Result<World, TestCaseError> {
    let mut world = World::new(kind).await;
    for _ in 0..pages {
        let page = world.name('p');
        let text: Vec<_> = (0..lines)
            .map(|_| format!("* {}", world.name('w')))
            .collect();
        world.save(&page, &text, false);
    }
    world.expected = world.on_disk();
    world.arrives().await?;
    world.hear().await?;
    Ok(world)
}

/// How many blocks of memory a quit at rest gives back, for a vault with so
/// many pages.
async fn given_back(kind: StoreKind, pages: usize, lines: usize) -> Result<i64, TestCaseError> {
    let mut world = at_rest(kind, pages, lines).await?;
    let before = HELD_BLOCKS.load(Ordering::SeqCst);
    world.stop().await?;
    Ok(before - HELD_BLOCKS.load(Ordering::SeqCst))
}

#[test]
fn a_quit_at_rest_does_not_wait_until_the_memory_of_each_page_is_free() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    let rt = runtime();
    let kind = prop_oneof![Just(StoreKind::Sql), Just(StoreKind::Loro)];
    let config = Config {
        cases: 4,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..Config::default()
    };
    let vaults = (kind, 1..20usize, 40..80usize, 1..4usize);
    let judged = TestRunner::new(config).run(&vaults, |(kind, few, more, lines)| {
        let small = rt.block_on(given_back(kind, few, lines))?;
        let large = rt.block_on(given_back(kind, few + more, lines))?;
        eprintln!("== {kind:?}, {lines} lines: {few} pages {small}, {more} more {large}");
        // A page has a block in the feed, and so has each line.
        let blocks = (more * (1 + lines)) as i64;
        prop_assert!(
            large - small < blocks,
            "{blocks} more blocks of text: the quit gave back {small}, then {large}"
        );
        Ok(())
    });
    judged.unwrap_or_else(|e| panic!("{e}"));
}

/// The ends of a stop are the whole input. Each true failure stays an error.
#[test]
fn slow_freeing_fails_no_quit_and_hides_no_failure() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    let rt = runtime();
    for kind in [StoreKind::Sql, StoreKind::Loro] {
        rt.block_on(async {
            let world = at_rest(kind, 60, 3).await.expect("at rest");
            SLOW.store(true, Ordering::SeqCst);
            let stopped = world.app.handle.stop(BUDGET).await;
            let ended = world.app.shutdown.shutdown(DEFAULT_SHUTDOWN_TIMEOUT).await;
            let waited = WAITED.load(Ordering::SeqCst);
            let goes_on = || WAITED.load(Ordering::SeqCst) > waited;
            let still_frees = tokio::time::timeout(SHORT, async {
                while !goes_on() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            let still_frees = still_frees.await;
            SLOW.store(false, Ordering::SeqCst);
            stopped.unwrap_or_else(|e| panic!("{kind:?}, at rest: {e:#}"));
            ended.unwrap_or_else(|e| panic!("{kind:?}, at rest: {e}\n{}", frees_in_the_runtime()));
            still_frees.expect("the freeing was over before the quit, so this shows nothing");

            let mut world = at_rest(kind, 60, 3).await.expect("at rest");
            world.set_locked(true);
            world.acts(Act::Word).await;
            world.stored.settled().await.expect("the edit is stored");
            world.hear().await.expect("the edit is heard");
            SLOW.store(true, Ordering::SeqCst);
            let stopped = world.app.handle.stop(SHORT).await;
            let ended = world.app.shutdown.shutdown(DEFAULT_SHUTDOWN_TIMEOUT).await;
            SLOW.store(false, Ordering::SeqCst);
            world.set_locked(false);
            ended.unwrap_or_else(|e| panic!("{kind:?}, locked: {e}\n{}", frees_in_the_runtime()));
            let Err(StopError::NotWritten { files }) = stopped else {
                panic!("{kind:?}, a file is not written: {stopped:?}");
            };
            assert_eq!(pages_of(&files), world.lacking(), "{kind:?}");

            let mut world = two_pages(kind).await;
            let change = world.stored.saves.clone();
            let change = change.changes.hold.lock().await;
            world.acts(Act::Word).await;
            world.stored.settled().await.expect("the edit is stored");
            world.hear().await.expect("the edit is heard");
            let stopped = world.app.handle.stop(SHORT).await;
            let Err(StopError::NotEnded(why)) = stopped else {
                panic!("{kind:?}, a write hangs: {stopped:?}");
            };
            let why = why.to_string();
            eprintln!("== {kind:?}, a write hangs: {why}");
            assert!(!why.contains("it does not answer"), "no name: {why}");
            drop(change);
            let ended = world.app.shutdown.shutdown(BUDGET).await;
            ended.expect("the loop goes away");
        });
    }
    rt.block_on(async {
        let mut world = World::new(StoreKind::Sql).await;
        world.stop().await.expect("the first loop ends");
        let gate = Arc::new(Barrier::new(2));
        world.stored.numbers = Arc::new(HeldNumbers {
            gate: gate.clone(),
            held: AtomicBool::new(false),
        });
        world.app = start_app(&world.root(), &world.db, &world.stored).await;
        let rests = world.app.handle.wait_at_rest().await;
        rests.expect("it starts");
        world.edit_store(&[Edit::NewPage]).await;
        meet(&gate).await;
        let stopped = world.app.handle.stop(SHORT).await;
        let ended = world.app.shutdown.shutdown(SHORT).await;
        meet(&gate).await;
        assert!(
            matches!(stopped, Err(StopError::NotEnded(_))),
            "{stopped:?}"
        );
        let late = ended.expect_err("the loop hangs").still_running;
        assert_eq!(late, ["file-sync"]);
    });
}
