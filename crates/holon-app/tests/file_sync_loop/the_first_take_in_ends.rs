//! The loop is ready, and the default layout may come, when the text of each
//! file is in the store. A file that cannot be taken in holds this back no
//! longer than its notice needs.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Bad {
    Unreadable,
    CutInALetter,
    /// It has the id of a page that has another file.
    SecondFile,
    /// It waits for an answer of the user.
    Emptied,
    FirstReadHangs,
    /// The one of the take-in.
    SecondReadHangs,
}

const EACH: [Bad; 6] = [
    Bad::Unreadable,
    Bad::CutInALetter,
    Bad::SecondFile,
    Bad::Emptied,
    Bad::FirstReadHangs,
    Bad::SecondReadHangs,
];

async fn starts(kind: StoreKind, good: usize, bad: &[Bad]) -> Result<(), TestCaseError> {
    let mut world = two_pages(kind).await;
    world.stop().await?;
    let old: Vec<String> = world.on_disk().into_keys().collect();
    let good: BTreeSet<String> = (0..good).map(|_| world.name('p')).collect();
    for page in &good {
        let word = world.name('w');
        std::fs::write(world.file(page), format!("* {word}\n")).expect("save");
    }
    let mut texts = world.on_disk();
    texts.retain(|page, _| good.contains(page));
    let saves = world.stored.saves.clone();
    let held = saves.hung.hold.lock().await;
    let mut hung = BTreeSet::new();
    for bad in bad {
        let page = world.name('b');
        let path = world.file(&page);
        let hangs = |reads: usize| {
            let mut left = saves.reads_until_hang.lock().unwrap();
            left.insert(format!("{page}.org"), reads);
        };
        match bad {
            Bad::SecondFile => std::fs::copy(world.file(&old[1]), &path).map(drop),
            Bad::Emptied => std::fs::write(world.file(&old[0]), ""),
            Bad::CutInALetter => std::fs::write(&path, b"* cut\xC3"),
            _ => std::fs::write(&path, "* word\n"),
        }
        .expect("save");
        match bad {
            Bad::Unreadable => std::fs::set_permissions(&path, Permissions::from_mode(0o000))
                .expect("set the mode"),
            Bad::FirstReadHangs => hangs(1),
            Bad::SecondReadHangs => hangs(2),
            _ => {}
        }
        if matches!(bad, Bad::FirstReadHangs | Bad::SecondReadHangs) {
            hung.insert(page);
        }
    }

    let begin = Instant::now();
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    let mut state = world.app.handle.state();
    let ready = state.wait_for(|s| !matches!(s.stage, Stage::Loading | Stage::FirstLooks));
    let ready = tokio::time::timeout(ARRIVES, ready).await;
    let state = match ready {
        Ok(state) => state.expect("the loop runs").clone(),
        Err(_) => {
            let state = world.app.handle.state().borrow().clone();
            return Err(TestCaseError::fail(format!("NEVER READY: {state:?}")));
        }
    };
    eprintln!(
        "== {kind:?}, {} files, {bad:?}: ready after {:?}",
        good.len(),
        begin.elapsed()
    );
    prop_assert_eq!(&state.stage, &Stage::Ready);
    world.stored.settled().await.expect("the store settles");
    let mut store = world.in_store().await;
    store.retain(|page, _| good.contains(page));
    prop_assert_eq!(store, texts, "READY TOO EARLY: {:?}", state.not_at_rest);
    prop_assert_eq!(saves.hung.came(), hung.len(), "each hang was met");
    let mut texts = world.on_disk();
    texts.retain(|page, _| hung.contains(page));
    prop_assert_eq!(texts.len(), hung.len());
    drop(held);
    // A quit before that names the file as one that waits.
    let end = Instant::now() + ARRIVES;
    loop {
        let mut store = world.in_store().await;
        store.retain(|page, _| hung.contains(page));
        if store == texts {
            break;
        }
        prop_assert!(Instant::now() < end, "NOT IN AFTER THE HANG: {store:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    world.stop().await
}

/// Beside each other: most of the time of a case is the wait for a hang.
async fn all_start(cases: &[(StoreKind, usize, Vec<Bad>)]) -> Result<(), TestCaseError> {
    let starts = cases.iter().map(async |(kind, good, bad)| {
        let end = starts(*kind, *good, bad).await;
        end.map_err(|e| format!("{kind:?}, {good} files, {bad:?}: {e}"))
    });
    let ends = futures::future::join_all(starts).await;
    let broken = Vec::from_iter(ends.into_iter().filter_map(Result::err));
    prop_assert!(broken.is_empty(), "{}", broken.join("\n"));
    Ok(())
}

#[test]
fn the_loop_is_ready_when_each_text_is_in_the_store_or_told() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    let mut fixed = vec![(40, EACH.to_vec()), (60, Vec::new())];
    fixed.extend(EACH.map(|bad| (3, vec![bad])));
    let kinds = [StoreKind::Sql, StoreKind::Loro];
    let cases = Vec::from_iter(
        (fixed.iter()).flat_map(|(good, bad)| kinds.map(|kind| (kind, *good, bad.clone()))),
    );
    let ran = std::cell::Cell::new(cases.len());
    rt.block_on(all_start(&cases)).expect("fixed vaults");
    let config = Config {
        cases: 1,
        // A case waits for the real clock.
        max_shrink_iters: 12,
        failure_persistence: None,
        ..Config::default()
    };
    let kind = prop_oneof![Just(StoreKind::Sql), Just(StoreKind::Loro)];
    let bad = prop::sample::subsequence(EACH.to_vec(), 0..=EACH.len());
    let vaults = prop::collection::vec((kind, 0usize..60, bad), 8);
    TestRunner::new(config)
        .run(&vaults, |vaults| {
            ran.set(ran.get() + vaults.len());
            rt.block_on(all_start(&vaults))
        })
        .expect("drawn vaults");
    eprintln!("== {} vaults", ran.get());
}
