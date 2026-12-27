//! A page is deleted in Holon and its file is deleted outside at nearly the
//! same time, or Holon is killed or a line of the page changes late. Forced
//! orders of these and of the loop, so there is nothing to draw.

use super::*;

/// Counts who comes, and who has `hold` lets nobody pass.
#[derive(Default)]
pub(super) struct Gate {
    came: AtomicUsize,
    pub(super) hold: tokio::sync::Mutex<()>,
}

impl Gate {
    pub(super) async fn pass(&self) {
        self.came.fetch_add(1, Ordering::SeqCst);
        drop(self.hold.lock().await);
    }

    pub(super) fn came(&self) -> usize {
        self.came.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Order {
    /// The file goes, the loop asks for a listing, and the page goes before the
    /// listing answers.
    FileThenPage,
    /// The page goes, and the file goes before the loop reads it.
    PageThenFile,
    /// The page goes, and the file goes after the open write is saved.
    PageThenFileInTheRemoval,
    /// The loop is killed after the open write is saved, and the file goes
    /// while Holon is closed.
    KilledThenFile,
    /// The loop is killed after the open write is saved, and the file stays.
    KilledFileStays,
    /// The page goes, and a line of it changes before its file went.
    PageThenLateLine,
    /// The page and its file go, and then a line of it changes.
    PageThenFileThenLateLine,
    /// The file goes outside, the page follows, and then a line of it changes.
    FileThenPageThenLateLine,
}

/// The core goes on without a listing that takes 60 s.
const LISTING_HANGS: Duration = Duration::from_secs(60);

pub(super) async fn until(world: &World, what: &str, reached: impl Fn() -> bool) {
    until_in(ARRIVES, world, what, reached).await;
}

pub(super) async fn until_in(
    limit: Duration,
    world: &World,
    what: &str,
    reached: impl Fn() -> bool,
) {
    let end = Instant::now() + limit;
    while !reached() {
        let state = world.app.handle.state().borrow().clone();
        let broken = matches!(state.stage, Stage::Broken(_));
        assert!(!broken && Instant::now() < end, "not {what}: {state:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn delete_page(world: &World, page: &str) {
    let rows = world.rows().await;
    let row = rows.iter().find(|row| row.is_page && row.text == page);
    let id = row.expect("the page is in the store").id.to_string();
    // With Loro `delete` refuses a page that has lines.
    let op = match world.stored.projection {
        Some(_) => "delete_subtree",
        None => "delete",
    };
    world
        .write(op, StorageEntity::from([("id".into(), id.into())]))
        .await;
    world.stored.settled().await.expect("the page is deleted");
    assert!(!world.in_store().await.contains_key(page));
}

async fn line_of(world: &World, page: &str) -> String {
    let rows = world.rows().await;
    let page = rows.iter().find(|row| row.is_page && row.text == page);
    let page = &page.expect("the page is in the store").id;
    let line = rows.iter().find(|row| row.parent == *page);
    line.expect("the page has a line").id.to_string()
}

/// The store may refuse the change of a line that it no longer has.
async fn late_change(world: &World, line: &str) {
    let params = [("id", line), ("field", "content"), ("value", "late")];
    let params = params.map(|(k, v)| (k.into(), Value::from(v.to_string())));
    let entity: EntityName = "block".to_string().into();
    let edits = &world.stored.edits;
    let done = edits.execute_operation(&entity, "set_field", StorageEntity::from(params));
    match done.await {
        Ok(_) => eprintln!("LATE taken"),
        Err(e) => eprintln!("LATE refused: {e}"),
    }
    world.stored.settled().await.expect("the store is at rest");
}

async fn both_go(kind: StoreKind, order: Order) {
    let mut world = two_pages(kind).await;
    let page = world.on_disk().keys().next().expect("a page").clone();
    let path = world.file(&page);
    let line = line_of(&world, &page).await;
    let file_goes = || std::fs::remove_file(&path).expect("the file goes");
    let saves = world.stored.saves.clone();
    let saved = || saves.asked.load(Ordering::SeqCst);
    match order {
        Order::FileThenPage => {
            let listing = saves.lists.hold.lock().await;
            let before = saves.lists.came();
            file_goes();
            let asks = || saves.lists.came() > before;
            until(&world, "asked for a listing", asks).await;
            assert!(world.in_store().await.contains_key(&page));
            let before = (saves.reads.came(), saved(), saves.lists.came());
            delete_page(&world, &page).await;
            // With SQL the take-in asks for a listing of its own and waits too.
            let decided = || match kind {
                StoreKind::Sql => saves.lists.came() > before.2,
                StoreKind::Loro => saves.reads.came() > before.0 && saved() > before.1,
            };
            // The take-in starts when the held listing counts as hung.
            let limit = LISTING_HANGS + Duration::from_secs(20);
            until_in(limit, &world, "that far with the listing held", decided).await;
            drop(listing);
        }
        Order::PageThenFile => {
            let listing = saves.lists.hold.lock().await;
            let read = saves.reads.hold.lock().await;
            let before = (saves.reads.came(), saved());
            delete_page(&world, &page).await;
            until(&world, "read", || saves.reads.came() > before.0).await;
            file_goes();
            drop(read);
            until(&world, "decided without a listing", || saved() > before.1).await;
            drop(listing);
        }
        Order::PageThenFileThenLateLine | Order::FileThenPageThenLateLine => {
            if order == Order::FileThenPageThenLateLine {
                file_goes();
            } else {
                delete_page(&world, &page).await;
            }
            world.expected.remove(&page);
            let came = world.arrives().await;
            came.expect("the page and its file are away before the change");
            late_change(&world, &line).await;
        }
        Order::PageThenFileInTheRemoval
        | Order::KilledThenFile
        | Order::KilledFileStays
        | Order::PageThenLateLine => {
            let change = saves.changes.hold.lock().await;
            let before = saves.changes.came();
            delete_page(&world, &page).await;
            until(&world, "in the removal", || saves.changes.came() > before).await;
            assert!(path.exists(), "the removal did not wait");
            if order == Order::PageThenFileInTheRemoval {
                file_goes();
                drop(change);
            } else if order == Order::PageThenLateLine {
                late_change(&world, &line).await;
                drop(change);
            } else {
                let ended = world.app.shutdown.shutdown(BUDGET).await;
                ended.expect("the loop goes away without a quit");
                drop(change);
                assert!(path.exists(), "the file went before the kill");
                if order == Order::KilledThenFile {
                    file_goes();
                }
                world.app = start_app(&world.root(), &world.db, &world.stored).await;
            }
        }
    }
    world.expected.remove(&page);
    let came = world.arrives().await;
    came.expect("the page and its file are away");
    world.edit_store(&[Edit::Word(0, 0)]).await;
    let came = world.arrives().await;
    came.expect("the other page still syncs");
    let told = world.app.told.current();
    let copies = kept(&world);
    eprintln!("END {order:?} {kind:?}: told {told:?}, kept {copies:?}");
    if order == Order::KilledFileStays {
        // After a kill Holon may keep a copy, and `arrives` wants its notice.
        assert_eq!(told.len(), copies.len(), "told {told:?}, kept {copies:?}");
    } else {
        assert!(
            copies.is_empty() && told.is_empty(),
            "told {told:?}, kept {copies:?}"
        );
    }
    world.stop().await.expect("a stop");
}

fn run(kind: StoreKind, order: Order) {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(both_go(kind, order));
}

macro_rules! orders {
    ($($name:ident $order:ident),* $(,)?) => {
        mod sql {
            $(#[test] fn $name() { super::run(super::StoreKind::Sql, super::Order::$order); })*
        }
        mod loro {
            $(#[test] fn $name() { super::run(super::StoreKind::Loro, super::Order::$order); })*
        }
    };
}

orders! {
    the_file_goes_and_then_the_page FileThenPage,
    the_page_goes_and_then_the_file PageThenFile,
    the_file_goes_in_the_removal PageThenFileInTheRemoval,
    a_kill_in_the_removal_and_then_the_file_goes KilledThenFile,
    a_kill_in_the_removal_and_the_file_stays KilledFileStays,
    a_late_change_in_the_removal PageThenLateLine,
    a_late_change_after_the_page_and_its_file_went PageThenFileThenLateLine,
    a_late_change_after_the_file_took_its_page FileThenPageThenLateLine,
}
