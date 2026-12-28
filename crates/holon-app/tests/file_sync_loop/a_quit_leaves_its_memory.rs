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

use super::page_and_file_both_go::until;
use super::*;

thread_local! {
    static OF_THE_RUNTIME: Cell<bool> = const { Cell::new(false) };
    /// The old blocks that this thread gave back in this [`ERA`].
    static OLD_GIVEN: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    /// If it was born in a quit. `None` before its first block.
    static BORN_IN_QUIT: Cell<Option<bool>> = const { Cell::new(None) };
    /// The blocks of [`GIVEN`] that this thread gave back.
    static GIVEN_HERE: Cell<usize> = const { Cell::new(0) };
    static AT_ITS_END: TellsGiven = const { TellsGiven };
}

struct TellsGiven;

impl Drop for TellsGiven {
    fn drop(&mut self) {
        if !OF_THE_RUNTIME.get() {
            GIVEN_AFTER.fetch_max(GIVEN_HERE.get(), Ordering::SeqCst);
        }
    }
}

/// Blocks of memory that threads of the runtime took and did not give back.
static HELD_BLOCKS: AtomicI64 = AtomicI64::new(0);

/// Odd: as if the memory from before were in the swap. A thread that gives back
/// more than [`QUICK`] of these old blocks waits for each further one. Newer
/// blocks are never slow: the loop still works in a quit.
static ERA: AtomicUsize = AtomicUsize::new(0);
/// The most old blocks that one thread of the runtime gave back.
static MOST_OLD: AtomicUsize = AtomicUsize::new(0);
static WAITED: AtomicUsize = AtomicUsize::new(0);
/// Blocks made before this [`ERA`] count in [`GIVEN`].
static LAST_REST: AtomicUsize = AtomicUsize::new(0);
/// By all threads.
static GIVEN: AtomicUsize = AtomicUsize::new(0);
/// The part of [`GIVEN`] of the thread that nobody waits for, told when that
/// thread ends. It is born in the quit and is not of the runtime.
static GIVEN_AFTER: AtomicUsize = AtomicUsize::new(0);
static QUITTING: AtomicBool = AtomicBool::new(false);
/// Of the threads of the runtime: where some of the waits were.
static WHERE: Mutex<Vec<Backtrace>> = Mutex::new(Vec::new());
/// The numbers above are of the whole program.
static ALONE: Mutex<()> = Mutex::new(());
const QUICK: usize = 500;

struct Counts;

fn count(blocks: i64) {
    if BORN_IN_QUIT.get().is_none() {
        let born_in_quit = QUITTING.load(Ordering::SeqCst);
        BORN_IN_QUIT.set(Some(born_in_quit));
        if born_in_quit {
            AT_ITS_END.with(|_| {});
        }
    }
    if OF_THE_RUNTIME.get() {
        HELD_BLOCKS.fetch_add(blocks, Ordering::SeqCst);
    }
}

fn gives_back(made_in: usize) {
    if made_in < LAST_REST.load(Ordering::SeqCst) {
        GIVEN.fetch_add(1, Ordering::SeqCst);
        GIVEN_HERE.set(GIVEN_HERE.get() + 1);
    }
    let era = ERA.load(Ordering::SeqCst);
    if era % 2 == 0 || made_in == era {
        return;
    }
    let (of, given) = OLD_GIVEN.get();
    let given = if of == era { given + 1 } else { 1 };
    OLD_GIVEN.set((era, given));
    if OF_THE_RUNTIME.get() {
        MOST_OLD.fetch_max(given, Ordering::SeqCst);
    }
    if given > QUICK {
        WAITED.fetch_add(1, Ordering::SeqCst);
        if OF_THE_RUNTIME.get() && given % 50 == 0 {
            let at = Backtrace::force_capture();
            WHERE.lock().unwrap().push(at);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Before each block lies the [`ERA`] in which it was made. Gives the layout
/// with it, and where the block begins.
fn with_era(layout: Layout) -> (Layout, usize) {
    let era = Layout::new::<usize>();
    era.extend(layout).expect("a size with the era")
}

unsafe fn write_era(at: *mut u8, begins: usize) -> *mut u8 {
    if at.is_null() {
        return at;
    }
    unsafe {
        at.cast::<usize>().write(ERA.load(Ordering::SeqCst));
        at.add(begins)
    }
}

unsafe impl GlobalAlloc for Counts {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(1);
        let (both, begins) = with_era(layout);
        unsafe { write_era(System.alloc(both), begins) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(1);
        let (both, begins) = with_era(layout);
        unsafe { write_era(System.alloc_zeroed(both), begins) }
    }
    /// The block keeps its era.
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let (both, begins) = with_era(layout);
        unsafe {
            let new = System.realloc(at.sub(begins), both, begins + size);
            if new.is_null() { new } else { new.add(begins) }
        }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        count(-1);
        let (both, begins) = with_era(layout);
        unsafe {
            let at = at.sub(begins);
            gives_back(at.cast::<usize>().read());
            System.dealloc(at, both)
        }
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

fn turn_slow() {
    MOST_OLD.store(0, Ordering::SeqCst);
    assert_eq!(ERA.fetch_add(1, Ordering::SeqCst) % 2, 0);
}

fn turn_quick(quit: &str) {
    assert_eq!(ERA.fetch_add(1, Ordering::SeqCst) % 2, 1);
    let most = MOST_OLD.load(Ordering::SeqCst);
    eprintln!("== {quit}: COUNT one thread of the runtime gave back {most} old blocks");
    assert!(
        most <= QUICK,
        "{quit}: a thread of the runtime gave back {most} old blocks: a quit waits for these when \
         they are in the swap\n{}",
        frees_in_the_runtime()
    );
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

/// What the loop hears so late that its work for it falls into the quit.
#[derive(Debug, Clone, Copy)]
enum Late {
    Nothing,
    /// The folder changed: the vault is listed again. macOS often tells the
    /// lock of the folder this late.
    AListing,
    /// As after a sync program or a checkout.
    EveryFile,
}

fn touch(root: &Path, files: usize) {
    let all = std::fs::read_dir(root).expect("the vault");
    let all = all.map(|file| file.expect("a file").path());
    let pages = all.filter(|file| file.extension().is_some_and(|ending| ending == "org"));
    let pages: Vec<_> = pages.take(files).collect();
    assert_eq!(pages.len(), files);
    for file in pages {
        let file = std::fs::File::options().append(true).open(file);
        let changed = file.and_then(|file| file.set_modified(std::time::SystemTime::now()));
        changed.expect("touch the file");
    }
}

/// A quit while the folder is locked: the edit of a line is not written, and
/// the quit says so.
async fn quits_while_locked(kind: StoreKind, late: Late) {
    const PAGES: usize = 60;
    /// The core looks at no more files at once.
    const LOOKS_AT_ONCE: usize = 8;
    let case = format!("{kind:?}, locked, late: {late:?}");
    let mut world = at_rest(kind, PAGES, 3).await.expect("at rest");
    LAST_REST.store(ERA.fetch_add(2, Ordering::SeqCst) + 2, Ordering::SeqCst);
    let saves = world.stored.saves.clone();
    let reads = saves.reads.hold.lock().await;
    let lists = saves.lists.hold.lock().await;
    let (read, listed) = (saves.reads.came(), saves.lists.came());
    // A quit waits for a look but not for a listing. So one look goes on until
    // the listing ended.
    let (touched, lists_too) = match late {
        Late::Nothing => (0, false),
        Late::AListing => (1, true),
        Late::EveryFile => (PAGES, false),
    };
    if lists_too {
        std::fs::create_dir(world.root().join("folder")).expect("a new folder");
    }
    world.set_locked(true);
    world.acts(Act::Word).await;
    world.stored.settled().await.expect("the edit is stored");
    world.hear().await.expect("the edit is heard");
    touch(&world.root(), touched);
    // The other looks come in the quit.
    let looks_run = || saves.reads.came() >= read + touched.min(LOOKS_AT_ONCE);
    until(&world, "the first looks", looks_run).await;
    let reported = || {
        let owed = world.app.handle.state().borrow().not_at_rest.clone();
        let file = |owed: &String| match owed.split_once(" of ")? {
            ("Look" | "FileHint", file) => file.split(' ').next().map(str::to_string),
            _ => None,
        };
        owed.iter().filter_map(file).collect::<BTreeSet<_>>().len() >= touched
    };
    until(&world, "a report of each touched file", reported).await;
    let listing_runs = || !lists_too || saves.lists.came() > listed;
    until(&world, "a listing", listing_runs).await;
    if lists_too {
        saves.known.lock().unwrap().clear();
    }
    GIVEN.store(0, Ordering::SeqCst);
    GIVEN_AFTER.store(0, Ordering::SeqCst);
    QUITTING.store(true, Ordering::SeqCst);

    let goes_on = async {
        drop(lists);
        let listing_ended = || !lists_too || !saves.known.lock().unwrap().is_empty();
        until(&world, "the end of the listing", listing_ended).await;
        drop(reads);
    };
    // The loop is told to stop before anything goes on.
    let (stopped, ()) = tokio::join!(biased; world.app.handle.stop(SHORT), goes_on);
    let ended = world.app.shutdown.shutdown(DEFAULT_SHUTDOWN_TIMEOUT).await;
    // The quit also works for each reported file, which frees old memory too.
    let part = if matches!(late, Late::EveryFile) {
        2
    } else {
        10
    };
    leaves_the_old_memory(&case, PAGES, part).await;
    QUITTING.store(false, Ordering::SeqCst);
    LAST_REST.store(0, Ordering::SeqCst);
    world.set_locked(false);
    ended.unwrap_or_else(|e| panic!("{case}: {e}"));
    let Err(StopError::NotWritten { files }) = stopped else {
        panic!("{case}, a file is not written: {stopped:?}");
    };
    assert_eq!(pages_of(&files), world.lacking(), "{case}");
}

async fn leaves_the_old_memory(case: &str, pages: usize, part: usize) {
    // Each page has more blocks than this.
    let least = pages * 100;
    let end = Instant::now() + Duration::from_secs(10);
    while GIVEN_AFTER.load(Ordering::SeqCst) <= least && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let after = GIVEN_AFTER.load(Ordering::SeqCst);
    let waited_for = GIVEN.load(Ordering::SeqCst) - after;
    let share = 100.0 * waited_for as f64 / (waited_for + after) as f64;
    eprintln!(
        "== {case}: COUNT old blocks, quit waits for {waited_for}, thread that nobody waits for \
         {after}, share of the quit {share:.1} %"
    );
    assert!(
        after > least && waited_for * part < after,
        "{case}: a quit waits for {waited_for} old blocks, and the thread that nobody waits for \
         gave back {after}"
    );
}

/// Only memory from before the last rest counts: what the quit itself takes and
/// gives back is new, so it is not in the swap. The loop still works in such a
/// quit, for example it lists the vault again, and that frees some old memory.
///
/// Not drawn: these cases are the whole input, and each takes seconds.
fn quit_while_locked(kind: StoreKind) {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    let rt = runtime();
    for late in [Late::Nothing, Late::AListing, Late::EveryFile] {
        rt.block_on(quits_while_locked(kind, late));
    }
}

#[test]
fn a_quit_while_locked_leaves_the_old_memory_to_a_thread_that_nobody_waits_for_sql() {
    quit_while_locked(StoreKind::Sql);
}

#[test]
fn a_quit_while_locked_leaves_the_old_memory_to_a_thread_that_nobody_waits_for_loro() {
    quit_while_locked(StoreKind::Loro);
}

/// The ends of a stop are the whole input. Each true failure stays an error.
#[test]
fn slow_freeing_fails_no_quit_and_hides_no_failure() {
    let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
    // The watch task holds the global ignore rules of who runs the test, and a
    // quit frees these: many rules are more than [`QUICK`] blocks.
    let git = tempfile::NamedTempFile::new().expect("a file");
    std::fs::write(&git, "[core]\nexcludesFile = /dev/null\n").expect("no global rules");
    // SAFETY: nextest gives the test its own process, and no other thread of it
    // reads the environment yet.
    unsafe { std::env::set_var("GIT_CONFIG_GLOBAL", git.path()) };
    let rt = runtime();
    for kind in [StoreKind::Sql, StoreKind::Loro] {
        rt.block_on(async {
            let world = at_rest(kind, 60, 3).await.expect("at rest");
            turn_slow();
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
            turn_quick(&format!("{kind:?}, at rest"));
            stopped.unwrap_or_else(|e| panic!("{kind:?}, at rest: {e:#}"));
            ended.unwrap_or_else(|e| panic!("{kind:?}, at rest: {e}\n{}", frees_in_the_runtime()));
            still_frees.expect("the freeing was over before the quit, so this shows nothing");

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
