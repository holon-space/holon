//! Holon keeps the old version of a file for ten minutes. A quit in the minutes
//! after many edits leaves the versions that are due to the next start.

use holon_api::TestClock;

use super::a_quit_leaves_its_memory::at_rest;
use super::page_and_file_both_go::until;
use super::*;

/// As if the vault were large: each state that the loop publishes costs it so
/// long.
const COST: Duration = Duration::from_millis(500);
const REMOVAL: Duration = Duration::from_millis(20);
/// The looks at an old version come 1, 300 and 600 seconds after its write.
const TO_THE_NEXT_LOOK: Duration = Duration::from_secs(301);

#[derive(Debug, Clone, Copy)]
struct Quit {
    kind: StoreKind,
    /// How many old versions are due.
    due: usize,
    /// How many of them are removed before the quit.
    removed: usize,
    /// So the loop is never idle.
    a_listing_runs: bool,
    /// On so many pages the person types just before the quit.
    typed: usize,
    new_pages: usize,
}

/// How many states the loop publishes until it is stopped. A reader that keeps
/// a state holds the next one back.
fn slow_reader(world: &World) -> tokio::task::JoinHandle<usize> {
    let mut state = world.app.handle.state();
    state.mark_unchanged();
    let rt = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let mut published = 0;
        while rt.block_on(state.changed()).is_ok() {
            let now = state.borrow_and_update();
            if now.stage == Stage::Stopped {
                break;
            }
            published += 1;
            std::thread::sleep(COST);
        }
        published
    })
}

/// The files with the old versions that Holon still has.
fn old_versions(world: &World) -> BTreeSet<PathBuf> {
    let entries = std::fs::read_dir(world.root().join(".holon/slots")).expect("the folder");
    entries.map(|e| e.expect("an entry").path()).collect()
}

async fn at_rest_with_a_clock(
    kind: StoreKind,
    pages: usize,
) -> Result<(World, Arc<TestClock>), TestCaseError> {
    let mut world = at_rest(kind, pages, 1).await?;
    world.stop().await?;
    let clock = Arc::new(TestClock::new(SystemClock.now_millis()));
    world.stored.clock = clock.clone();
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    world.arrives().await?;
    Ok((world, clock))
}

fn removals_in(turns: &[Turn]) -> usize {
    let removals = turns.iter().filter(|turn| matches!(turn, Turn::Removal(_)));
    removals.count()
}

/// The page that the person typed on loses an old version as the quit begins.
/// Its write waits for the record of that, so the next removal gets the turn.
fn a_write_could_not_go(turns: &[Turn]) -> bool {
    // The name of a slot is that of the file, then a point and its own part.
    let file = |slot: &SlotName| slot.0.rsplit_once('.').expect("a slot").0.to_owned();
    match turns {
        [
            Turn::Removal(first),
            Turn::Removal(_),
            Turn::Write(page),
            ..,
        ] => file(first) == file(page),
        _ => false,
    }
}

/// How many quits had such a write.
static SECOND_REMOVALS: AtomicUsize = AtomicUsize::new(0);

/// So many old versions get a look.
async fn five_minutes_go_by(world: &World, clock: &TestClock, looked_at: usize) {
    let saves = &world.stored.saves;
    let looks = || saves.slot_looks.load(Ordering::SeqCst);
    let (looked, listed) = (looks(), saves.lists.came());
    clock.advance(TO_THE_NEXT_LOOK.as_millis() as i64);
    clock.jump(TO_THE_NEXT_LOOK);
    until(world, "the next looks", || looks() >= looked + looked_at).await;
    until(world, "the next listing", || saves.lists.came() > listed).await;
    tokio::time::sleep(HELD).await;
}

/// The old versions that the quit leaves.
async fn quits(
    world: &mut World,
    clock: &TestClock,
    quit: Quit,
) -> Result<BTreeSet<PathBuf>, TestCaseError> {
    let due = quit.due;
    let saves = world.stored.saves.clone();
    let looks = || saves.slot_looks.load(Ordering::SeqCst);
    let turns_from = |from: usize| saves.removals.ended.lock().unwrap()[from..].to_vec();
    let removals = || removals_in(&turns_from(0));

    let before = looks();
    let words: Vec<_> = (0..due).map(|page| Edit::Word(page, 0)).collect();
    world.edit_store(&words).await;
    world.arrives().await?;
    until(world, "the first looks", || looks() >= before + due).await;
    saves.removals.turns.forget_permits(Semaphore::MAX_PERMITS);
    let gone = removals();
    let mut listing = None;
    // A job that runs over a jump counts as one that hangs.
    tokio::time::sleep(HELD).await;
    for last in [false, true] {
        if last && quit.a_listing_runs {
            listing = Some(saves.lists.hold.lock().await);
        }
        // The one whose removal has the turn gets no last look.
        five_minutes_go_by(world, clock, due - usize::from(last)).await;
    }
    saves.removals.turns.add_permits(quit.removed);
    let begun = gone + quit.removed;
    until(world, "the first removals", || removals() == begun).await;
    let before_the_quit = turns_from(0).len();
    // A removal has the turn, so none of them is written before the quit.
    let typed = (0..quit.typed).map(|page| Edit::Word(page, 0));
    let new_pages = std::iter::repeat_n(Edit::NewPage, quit.new_pages);
    let late: Vec<_> = typed.chain(new_pages).collect();
    world.edit_store(&late).await;
    let settled = world.stored.settled().await;
    settled.map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
    world.hear().await?;

    let published = slow_reader(world);
    let turns = saves.clone();
    let turns = tokio::spawn(async move {
        loop {
            tokio::time::sleep(REMOVAL).await;
            turns.removals.turns.add_permits(1);
        }
    });
    let begin = Instant::now();
    // An error after 20 s, so only a hang is red: a loaded machine is slow too.
    let stopped = world.app.handle.stop(BUDGET).await;
    let took = begin.elapsed();
    let ended = world.app.shutdown.shutdown(BUDGET).await;
    turns.abort();
    let published = published.await.expect("the reader ends");
    let ended_in_it = turns_from(before_the_quit);
    let in_the_quit = removals_in(&ended_in_it);
    let second = usize::from(a_write_could_not_go(&ended_in_it));
    let seconds = SECOND_REMOVALS.fetch_add(second, Ordering::SeqCst) + second;
    let left = old_versions(world);
    eprintln!(
        "== {quit:?}: {took:?}, {published} states, {in_the_quit} removed in the quit, {} left, \
         {seconds} quits so far may remove a second one",
        left.len()
    );
    prop_assert!(stopped.is_ok(), "{quit:?}: {stopped:?}");
    prop_assert!(ended.is_ok(), "{quit:?}: {ended:?}");
    let (disk, expected) = (sorted(&world.on_disk()), sorted(&world.expected));
    prop_assert_eq!(disk, expected, "{:?}: the files after it", quit);
    let most = 4 + took.as_secs() as usize;
    prop_assert!(
        published <= most,
        "{quit:?}: {published} states in {took:?}, {stopped:?}"
    );
    // One ran before the quit.
    prop_assert!(
        in_the_quit <= 1 + second,
        "{quit:?}: {in_the_quit} removed in it"
    );
    let last = world.app.handle.state().borrow().clone();
    for owed in &last.not_at_rest {
        let slot = owed.strip_prefix("RemoveSlot of ");
        let slot = slot.and_then(|rest| rest.split(' ').next());
        let is_left = slot.is_some_and(|slot| world.root().join(slot).exists());
        prop_assert!(is_left, "{quit:?}: the last state names {owed}");
    }

    drop(listing);
    saves.removals.turns.add_permits(Semaphore::MAX_PERMITS / 2);
    Ok(left)
}

async fn quits_once(quit: Quit) -> Result<(), TestCaseError> {
    let (mut world, clock) = at_rest_with_a_clock(quit.kind, quit.due).await?;
    quits(&mut world, &clock, quit).await?;
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    world.arrives().await?;
    prop_assert_eq!(kept(&world), Vec::<String>::new());
    world.stop().await
}

/// A program that still has the old file open saves one more line into it.
fn saves_into(world: &mut World, slot: &Path) {
    let text = std::fs::read_to_string(slot).expect("read the old version");
    let first = text.lines().find_map(|line| line.strip_prefix("* "));
    let first = first.and_then(|line| line.split(' ').next());
    let page = world.page_of(first.expect("a line of the page"));
    let word = world.name('z');
    std::fs::write(slot, format!("{text}* {word}\n")).expect("save into the old version");
    let lines = world.expected.get_mut(&page).expect("the page");
    lines.push(Line {
        words: vec![word],
        under: String::new(),
    });
}

async fn quits_three_times(
    kind: StoreKind,
    due: usize,
    saved_into: usize,
) -> Result<(), TestCaseError> {
    let (mut world, clock) = at_rest_with_a_clock(kind, due).await?;
    for _ in 0..3 {
        let quit = Quit {
            kind,
            due,
            removed: 0,
            a_listing_runs: false,
            typed: 1,
            new_pages: 0,
        };
        let left = quits(&mut world, &clock, quit).await?;
        // Those of the edits, and in the first quit those of the first files.
        let some = due - 1..=2 * due + 4;
        prop_assert!(some.contains(&left.len()), "{quit:?}: {} left", left.len());
        let slot = left.iter().nth(saved_into % left.len()).cloned();
        let slot = slot.expect("one of them");
        saves_into(&mut world, &slot);

        world.app = start_app(&world.root(), &world.db, &world.stored).await;
        world.arrives().await?;
        prop_assert!(slot.exists(), "{quit:?}: the text of the program is gone");
        // After ten minutes a removal can come before the last look.
        for looked_at in [left.len(), 0] {
            five_minutes_go_by(&world, &clock, looked_at).await;
        }
        // Also what came off since the start: a removal that runs over the next
        // jump counts as one that hangs.
        let gone = || old_versions(&world).is_empty();
        until(&world, "the removal of the old versions", gone).await;
        world.arrives().await?;
    }
    world.stop().await
}

fn the_next_start_removes_what_a_quit_left(kind: StoreKind) {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    let config = Config {
        // A case has three quits and waits for the real clock.
        cases: 1,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..Config::default()
    };
    let drawn = (5..=12usize, any::<usize>());
    let judged = TestRunner::new(config).run(&drawn, |(due, saved_into)| {
        rt.block_on(quits_three_times(kind, due, saved_into))
    });
    judged.unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn the_next_start_removes_what_a_quit_left_sql() {
    the_next_start_removes_what_a_quit_left(StoreKind::Sql);
}

#[test]
fn the_next_start_removes_what_a_quit_left_loro() {
    the_next_start_removes_what_a_quit_left(StoreKind::Loro);
}

#[test]
fn a_quit_while_many_old_versions_are_due_is_short() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    let many = |kind, a_listing_runs| Quit {
        kind,
        due: 45,
        removed: 0,
        a_listing_runs,
        typed: 10,
        new_pages: 3,
    };
    // The first old version that goes is that of the page with the late edit.
    let of_its_page = Quit {
        due: 5,
        typed: 1,
        new_pages: 0,
        ..many(StoreKind::Loro, false)
    };
    let fixed = [
        many(StoreKind::Sql, true),
        many(StoreKind::Loro, false),
        of_its_page,
    ];
    let failed: Vec<_> = (fixed.into_iter())
        .filter_map(|quit| rt.block_on(quits_once(quit)).err())
        .map(|e| e.to_string())
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    let config = Config {
        cases: 4,
        // A case waits for the real clock.
        max_shrink_iters: 0,
        failure_persistence: None,
        ..Config::default()
    };
    let kind = prop_oneof![Just(StoreKind::Sql), Just(StoreKind::Loro)];
    let late = (1..=10usize, 0..=3usize);
    let drawn = (kind, 1..=45usize, 0..=100usize, any::<bool>(), late).prop_map(
        |(kind, due, percent, a_listing_runs, (typed, new_pages))| Quit {
            kind,
            due,
            removed: due * percent / 100,
            a_listing_runs,
            typed: typed.min(due),
            new_pages,
        },
    );
    let judged = TestRunner::new(config).run(&drawn, |quit| rt.block_on(quits_once(quit)));
    judged.unwrap_or_else(|e| panic!("{e}"));
}
