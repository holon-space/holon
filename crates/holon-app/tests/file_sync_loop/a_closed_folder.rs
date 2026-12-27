//! A folder in the vault that Holon may not list stops only itself. All cases
//! are run, so there is nothing to draw.

use super::page_and_file_both_go::until;
use super::page_and_file_both_go::until_in;
use super::*;

/// On Linux nobody watches a vault that has a closed folder at the start: a
/// listing each 60 s finds the changes.
const LISTED: Duration = Duration::from_secs(80);
/// Shorter than the time between two of these listings.
const HEARD: Duration = Duration::from_secs(10);

fn set_closed(folder: &Path, closed: bool) {
    let mode = if closed { 0o000 } else { 0o755 };
    std::fs::set_permissions(folder, Permissions::from_mode(mode)).expect("set the mode");
    assert_eq!(
        std::fs::read_dir(folder).is_err(),
        closed,
        "the mode does nothing, for example for root"
    );
}

/// `name`: with an ending it looks like a page file.
async fn closes(kind: StoreKind, name: &str, while_it_runs: bool) {
    eprintln!("== {kind:?}, {name}, while it runs: {while_it_runs}");
    let mut world = two_pages(kind).await;
    let folder = world.root().join(name);
    let in_files = [Edit::Word(0, 1), Edit::NewPage];
    if while_it_runs {
        std::fs::create_dir(&folder).expect("make the folder");
        set_closed(&folder, true);
    } else {
        world.stop().await.expect("the first loop stops");
        std::fs::create_dir(&folder).expect("make the folder");
        set_closed(&folder, true);
        world.edit_files(&in_files, &first_page(false)[0]);
        world.app = start_app(&world.root(), &world.db, &world.stored).await;
    }
    let begin = Instant::now();
    let told = |world: &World| world.tells(FileSyncKind::CannotRead);
    until(&world, "told", || told(&world)).await;
    eprintln!(
        "== told after {:?}: {:?}",
        begin.elapsed(),
        world.app.told.current()
    );

    if while_it_runs {
        world.edit_files(&in_files, &first_page(false)[0]);
    }
    world.arrives().await.expect("the files come into Holon");
    world.edit_store(&[Edit::Word(0, 0), Edit::NewPage]).await;
    world
        .arrives()
        .await
        .expect("Holon's text comes into the files");
    assert!(told(&world), "the folder is still closed");

    set_closed(&folder, false);
    let begin = Instant::now();
    let free = || !told(&world) && !world.tells(FileSyncKind::NotWatched);
    until_in(LISTED, &world, "free of the notices", free).await;
    eprintln!("== the notices ended after {:?}", begin.elapsed());
    world.arrives().await.expect("nothing changed");
    world.edit_files(&in_files, &first_page(false)[0]);
    let begin = Instant::now();
    world.arrives().await.expect("the files come into Holon");
    eprintln!("== a change came after {:?}", begin.elapsed());
    assert!(begin.elapsed() < HEARD, "nobody watches the vault");
    world.stop().await.expect("the last loop stops");
}

/// Two pages with the lines that each side should have.
struct Inside {
    folder: PathBuf,
    pages: Pages,
}

impl Inside {
    async fn in_holon(&self, world: &World) -> bool {
        let store = sorted(&world.in_store().await);
        let (beside, inside) = (sorted(&world.expected), sorted(&self.pages));
        let mut all = beside.iter().chain(&inside);
        all.all(|(page, lines)| store.get(page) == Some(lines))
    }

    async fn until_in_holon(&self, world: &World, what: &str) {
        let end = Instant::now() + LISTED;
        while !self.in_holon(world).await {
            let (store, told) = (world.in_store().await, world.app.told.current());
            assert!(
                Instant::now() < end,
                "{what}: not {:?}: {store:?}, told {told:?}",
                self.pages
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn rests(&self, world: &World) {
        let rests = tokio::time::timeout(ARRIVES, world.app.handle.wait_at_rest()).await;
        rests.expect("in time").expect("the loop runs");
    }
}

/// While the folder is closed, Holon changes one page in it, and a program that
/// has the file of the other one open adds a line.
async fn closes_with_pages(kind: StoreKind, while_it_runs: bool) {
    use std::io::Write;
    eprintln!("== {kind:?}, with pages, while it runs: {while_it_runs}");
    let mut world = two_pages(kind).await;
    let folder = world.root().join("Old");
    std::fs::create_dir(&folder).expect("make the folder");
    let mut inside = Inside {
        folder,
        pages: Pages::new(),
    };
    for _ in 0..2 {
        let (page, word) = (world.name('p'), world.name('w'));
        let file = inside.folder.join(format!("{page}.org"));
        std::fs::write(file, format!("* {word}\n")).expect("save");
        let line = Line {
            words: vec![word],
            under: String::new(),
        };
        inside.pages.insert(page, vec![line]);
    }
    inside.until_in_holon(&world, "before").await;
    inside.rests(&world).await;
    let outside = world.on_disk();
    let [changed, open] = [0, 1].map(|n| inside.pages.keys().nth(n).expect("two").clone());
    let open_file = inside.folder.join(format!("{open}.org"));
    let open_file = std::fs::OpenOptions::new().append(true).open(open_file);
    let mut open_file = open_file.expect("open the file");

    if while_it_runs {
        set_closed(&inside.folder, true);
    } else {
        world.stop().await.expect("the first loop stops");
        set_closed(&inside.folder, true);
        world.app = start_app(&world.root(), &world.db, &world.stored).await;
    }
    let begin = Instant::now();
    let told = |world: &World| world.tells(FileSyncKind::CannotRead);
    until(&world, "told", || told(&world)).await;
    eprintln!("== told after {:?}", begin.elapsed());

    let line = inside.pages[&changed][0].words[0].clone();
    let rows = world.rows().await;
    let row = rows
        .iter()
        .find(|row| !row.is_page && words(&row.text)[0] == line);
    world
        .type_word(row.expect("the line is in Holon"), "typed")
        .await;
    inside.pages.get_mut(&changed).expect("a page")[0]
        .words
        .push("typed".into());
    world.stored.settled().await.expect("the edit is stored");
    world.hear().await.expect("the loop hears it");
    inside.rests(&world).await;
    eprintln!("== at rest while closed: {:?}", world.app.told.current());
    assert!(
        inside.in_holon(&world).await,
        "{:?}",
        world.in_store().await
    );
    assert!(told(&world), "the folder is still closed");
    assert_eq!(
        world.on_disk(),
        outside,
        "a file outside the folder changed"
    );
    let no_copy = |world: &World| {
        assert!(!world.tells(FileSyncKind::KeptCopy) && world.copies_not_told().is_empty());
    };
    no_copy(&world);
    open_file
        .write_all(b"* late\n")
        .expect("write the open file");
    world.edit_files(&[Edit::NewPage], &first_page(false)[0]);
    let outside = world.on_disk();

    set_closed(&inside.folder, false);
    let begin = Instant::now();
    let late = Line {
        words: vec!["late".into()],
        under: String::new(),
    };
    inside.pages.get_mut(&open).expect("a page").push(late);
    inside.until_in_holon(&world, "after it opened").await;
    eprintln!(
        "== the edits in the files are in Holon after {:?}",
        begin.elapsed()
    );
    let arrived = || world.in_folder(&inside.folder) == inside.pages && !told(&world);
    until_in(LISTED, &world, "in the files, free of the notice", arrived).await;
    eprintln!("== all is there after {:?}", begin.elapsed());
    inside.rests(&world).await;
    assert!(
        inside.in_holon(&world).await,
        "{:?}",
        world.in_store().await
    );
    assert_eq!(world.in_folder(&inside.folder), inside.pages);
    assert_eq!(
        world.on_disk(),
        outside,
        "a file outside the folder changed"
    );
    no_copy(&world);
    world.stop().await.expect("the last loop stops");
}

fn each_name(kind: StoreKind, while_it_runs: bool) {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for name in ["Old", "Old.org"] {
        rt.block_on(closes(kind, name, while_it_runs));
    }
}

#[test]
fn a_closed_folder_stops_only_itself_at_the_start() {
    each_name(StoreKind::Sql, false);
    each_name(StoreKind::Loro, false);
}

#[test]
fn a_folder_that_closes_stops_only_itself_with_sql() {
    each_name(StoreKind::Sql, true);
}

#[test]
fn a_folder_that_closes_stops_only_itself_with_loro() {
    each_name(StoreKind::Loro, true);
}

#[test]
fn a_closed_folder_keeps_its_pages_with_sql() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for while_it_runs in [false, true] {
        rt.block_on(closes_with_pages(StoreKind::Sql, while_it_runs));
    }
}

#[test]
fn a_closed_folder_keeps_its_pages_with_loro() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for while_it_runs in [false, true] {
        rt.block_on(closes_with_pages(StoreKind::Loro, while_it_runs));
    }
}
