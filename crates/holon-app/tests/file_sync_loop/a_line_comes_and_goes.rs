//! A line is made in Holon and deleted so soon that the loop sees it once or
//! never.

use super::page_and_file_both_go::until;
use super::*;

const PAGES: usize = 8;
const STAYS: Duration = Duration::from_secs(2);
const UNTOUCHED: &str = "untouched";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Shape {
    /// All pages at the top and at the same time.
    Flat,
    /// Four pages and a sub-page of each. One page after the other is made and
    /// edited, without a pause between them.
    SubPagesInARow,
    /// The same pages, each with its sub-page at the same time as the others.
    SubPagesAtOnce,
}

#[derive(Debug, Clone)]
struct PagePlan {
    /// The page is made directly before its lines, else it has its file. Below
    /// a new page each page is new.
    new: bool,
    /// Its new lines: K stays, R gets another text, D goes, C goes with a line
    /// below it.
    lines: String,
    /// Between the last new line and the first line that goes.
    pause: u64,
}

#[derive(Debug, Clone)]
struct Case {
    shape: Shape,
    pages: Vec<PagePlan>,
    /// The lines go while a file is being written, and no write ends before the
    /// loop heard that they went.
    in_a_write: bool,
}

impl Case {
    fn parent(&self, n: usize) -> Option<usize> {
        n.checked_sub(PAGES / 2)
            .filter(|_| self.shape != Shape::Flat)
    }

    fn is_new(&self, n: usize) -> bool {
        self.pages[n].new || self.parent(n).is_some_and(|above| self.is_new(above))
    }

    /// The pages of one row are edited one after the other, the rows at the
    /// same time.
    fn rows(&self) -> Vec<Vec<usize>> {
        let half = PAGES / 2;
        match self.shape {
            Shape::Flat => (0..PAGES).map(|n| vec![n]).collect(),
            Shape::SubPagesInARow => vec![(0..PAGES).collect()],
            Shape::SubPagesAtOnce => (0..half).map(|n| vec![n, n + half]).collect(),
        }
    }
}

fn case() -> impl Strategy<Value = Case> {
    let shape = prop_oneof![
        Just(Shape::Flat),
        Just(Shape::SubPagesInARow),
        Just(Shape::SubPagesAtOnce),
    ];
    let page = (any::<bool>(), "[KRDC]{0,4}", 0..=100u64);
    let page = page.prop_map(|(new, lines, pause)| PagePlan { new, lines, pause });
    let pages = prop::collection::vec(page, PAGES);
    (shape, pages, prop::bool::weighted(0.3)).prop_map(|(shape, pages, in_a_write)| Case {
        shape,
        pages,
        in_a_write,
    })
}

fn flat() -> Vec<Case> {
    let of = |pause, in_a_write| {
        let page = |n: usize| PagePlan {
            new: n & 1 == 0,
            lines: if n & 2 == 0 { "D" } else { "C" }.to_string(),
            pause,
        };
        Case {
            shape: Shape::Flat,
            pages: (0..PAGES).map(page).collect(),
            in_a_write,
        }
    };
    vec![of(0, false), of(5, false), of(50, false), of(0, true)]
}

fn sub_pages_in_a_row(pause: u64) -> Case {
    let lines = ["D", "KKD", "KRRD", "DD", "D", "RKKD", "KRKD", "RD"];
    let page = |lines: &str| PagePlan {
        new: true,
        lines: lines.to_string(),
        pause,
    };
    Case {
        shape: Shape::SubPagesInARow,
        pages: lines.map(page).to_vec(),
        in_a_write: false,
    }
}

/// No page keeps a line.
fn sub_pages_go_empty(pause: u64) -> Case {
    let mut case = sub_pages_in_a_row(pause);
    for page in &mut case.pages {
        page.lines = "D".repeat(page.lines.len());
    }
    case
}

/// The first write has the line of the first page, and nothing else can be
/// written before it.
fn sub_pages_in_a_write() -> Case {
    let mut case = sub_pages_in_a_row(0);
    case.pages[0].new = false;
    case.in_a_write = true;
    case
}

/// The first page of the row changes nothing, so no write comes before the
/// second one.
fn first_page_is_left_alone() -> Case {
    let page = |(new, lines, pause): (_, &str, _)| PagePlan {
        new,
        lines: lines.to_string(),
        pause,
    };
    let pages = [
        (false, "", 15),
        (false, "KC", 92),
        (false, "RCK", 26),
        (true, "R", 89),
        (true, "RR", 56),
        (true, "", 0),
        (false, "RDK", 50),
        (false, "CC", 53),
    ];
    Case {
        shape: Shape::SubPagesInARow,
        pages: pages.map(page).to_vec(),
        in_a_write: true,
    }
}

fn id(name: &str) -> EntityUri {
    EntityUri::block(&format!("id-{name}"))
}

fn page_name(n: usize) -> String {
    format!("page{n}")
}

async fn new_page(world: &World, page: &str, above: Option<usize>) {
    let above = above.map_or(EntityUri::no_parent(), |n| id(&page_name(n)));
    let mut block = Block::new_text(id(page), above, page);
    block.set_page(true);
    world.create(block, None).await;
}

async fn new_line(world: &World, line: &str, parent: &str, after: Option<&Row>) -> Row {
    let block = Block::new_text(id(line), id(parent), line);
    let row = Row {
        id: block.id.clone(),
        parent: id(parent),
        text: line.to_string(),
        is_page: false,
        sort_key: key_after(after),
    };
    world.create(block, after).await;
    row
}

async fn delete_line(world: &World, line: &str, child: bool) {
    // With Loro `delete` refuses a line that has a child.
    let op = match world.stored.projection {
        Some(_) if child => "delete_subtree",
        _ => "delete",
    };
    let params = StorageEntity::from([("id".into(), id(line).to_string().into())]);
    world.write(op, params).await;
}

async fn edit_page(world: &World, case: &Case, n: usize, writes_before: usize) {
    let (page, plan) = (page_name(n), &case.pages[n]);
    if case.is_new(n) {
        new_page(world, &page, case.parent(n)).await;
    }
    let line = |at: usize| format!("{page}-line{at}");
    let mut last = None;
    for (at, what) in plan.lines.chars().enumerate() {
        last = Some(new_line(world, &line(at), &page, last.as_ref()).await);
        if what == 'C' {
            new_line(world, &format!("{page}-child{at}"), &line(at), None).await;
        }
    }
    if case.in_a_write && !plan.lines.is_empty() {
        let changes = &world.stored.saves.changes;
        until(world, "in a write", || changes.came() > writes_before).await;
    }
    tokio::time::sleep(Duration::from_millis(plan.pause)).await;
    for (at, what) in plan.lines.chars().enumerate() {
        match what {
            'K' => {}
            'R' => {
                let (id, text) = (id(&line(at)).to_string(), format!("{} again", line(at)));
                let params = [
                    ("id", id),
                    ("field", "content".to_string()),
                    ("value", text),
                ];
                let params = params.map(|(k, v)| (k.into(), Value::from(v)));
                world.write("set_field", StorageEntity::from(params)).await;
            }
            'D' | 'C' => delete_line(world, &line(at), what == 'C').await,
            other => panic!("no line is {other}"),
        }
    }
}

/// What the store and the folder have at rest.
#[derive(Debug, Default, PartialEq)]
struct Wanted {
    pages: Pages,
    /// The text of each file, by its name without the folder.
    files: BTreeMap<String, String>,
}

impl Wanted {
    /// `like` is the file of the page `UNTOUCHED`, which has one line.
    fn page(&mut self, like: &str, page: &str, lines: &[Vec<String>]) {
        let (header, block) = like.split_at(like.find("* ").expect("a line"));
        let first = format!("{UNTOUCHED}-line");
        let mut file = header.replace(UNTOUCHED, page);
        for words in lines {
            let headline = block.replacen(&first, &words.join(" "), 1);
            file += &headline.replace(&first, &words[0]);
        }
        let line = |words: &Vec<String>| Line {
            words: words.clone(),
            under: String::new(),
        };
        self.pages
            .insert(page.to_string(), lines.iter().map(line).collect());
        self.files.insert(format!("{page}.org"), file);
    }
}

fn lines_that_stay(page: &str, plan: &PagePlan) -> Vec<Vec<String>> {
    let lines = plan.lines.chars().enumerate();
    lines
        .filter_map(|(at, what)| match what {
            'K' => Some(vec![format!("{page}-line{at}")]),
            'R' => Some(vec![format!("{page}-line{at}"), "again".to_string()]),
            _ => None,
        })
        .collect()
}

/// How many lines went, and how many of them a write had.
#[derive(Debug)]
struct Gone {
    #[expect(dead_code, reason = "for the text of a red")]
    all: usize,
    in_a_write: usize,
}

fn gone(world: &World, case: &Case) -> Gone {
    let lines = case.pages.iter().enumerate().flat_map(|(n, plan)| {
        let lines = plan.lines.chars().enumerate();
        let lines = lines.filter(|(_, what)| matches!(what, 'D' | 'C'));
        lines.map(move |(at, _)| format!("{}-line{at}", page_name(n)))
    });
    let lines: Vec<String> = lines.collect();
    let texts = world.stored.saves.texts.lock().unwrap();
    let written = |line: &&String| texts.iter().any(|text| text.contains(line.as_str()));
    Gone {
        all: lines.len(),
        in_a_write: lines.iter().filter(written).count(),
    }
}

async fn has(world: &World, wanted: &Wanted) -> Result<(), String> {
    let files = files_below(&world.root()).into_iter();
    let files = files.filter(|file| file.extension().is_some_and(|ext| ext == "org"));
    let files = files.filter_map(|file| {
        let name = file.file_name().expect("a name").to_str().expect("a text");
        // An exchange can take the name away for a moment.
        let text = std::fs::read_to_string(&file).ok()?;
        Some((name.to_string(), text))
    });
    let seen = Wanted {
        pages: world.in_store().await,
        files: files.collect(),
    };
    let mut wrong = Vec::new();
    for (name, text) in &wanted.files {
        let is = seen.files.get(name);
        if is != Some(text) {
            wrong.push(format!("FILE {name} is {is:?}, wanted {text:?}"));
        }
    }
    if seen.files.len() != wanted.files.len() {
        wrong.push(format!("FILES {:?}", seen.files.keys()));
    }
    if seen.pages != wanted.pages {
        wrong.push(format!("STORE {:?}\nwanted {:?}", seen.pages, wanted.pages));
    }
    let (copies, told) = (kept(world), world.app.told.current());
    if !copies.is_empty() || !told.is_empty() {
        wrong.push(format!("KEPT {copies:?}, TOLD {told:?}"));
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(wrong.join("\n"))
    }
}

async fn hears_each_edit(world: &World) {
    let settled = world.stored.settled().await;
    settled.expect("the edits are in the database");
    let told = world.db.cdc_emitted_watermark();
    let heard = &world.app.heard;
    let all = || heard.applied() >= told.min(heard.sent());
    until(world, "heard", all).await;
}

async fn comes_to_rest(world: &World, wanted: &Wanted) -> Result<(), String> {
    hears_each_edit(world).await;
    let end = Instant::now() + ARRIVES;
    let mut seen = Err("never at rest".to_string());
    while Instant::now() < end {
        if world.app.handle.wait_at_rest().now_or_never_ok() {
            seen = has(world, wanted).await;
            if seen.is_ok() {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let state = world.app.handle.state().borrow().clone();
    seen.map_err(|e| format!("not after {ARRIVES:?}: {e}\n{state:?}"))
}

/// The number of writes that came before the rest.
async fn stays_at_rest(world: &World, wanted: &Wanted) -> Result<usize, String> {
    comes_to_rest(world, wanted).await?;
    let changes = &world.stored.saves.changes;
    let at_rest = changes.came();
    tokio::time::sleep(STAYS).await;
    let still = has(world, wanted).await;
    still.map_err(|e| format!("{STAYS:?} after the rest: {e}"))?;
    let later = changes.came() - at_rest;
    if later > 0 {
        return Err(format!("{later} writes after the rest"));
    }
    Ok(at_rest)
}

async fn comes_and_goes(kind: StoreKind, case: &Case) -> Result<(usize, Gone), String> {
    let mut world = World::new(kind).await;
    let line = format!("{UNTOUCHED}-line");
    new_page(&world, UNTOUCHED, None).await;
    new_line(&world, &line, UNTOUCHED, None).await;
    let only = Line {
        words: vec![line.clone()],
        under: String::new(),
    };
    world.expected.insert(UNTOUCHED.to_string(), vec![only]);
    let came = world.arrives().await;
    came.map_err(|e| format!("the untouched page: {e}"))?;
    let like = std::fs::read_to_string(world.file(UNTOUCHED)).expect("read");
    let mut wanted = Wanted::default();
    wanted.page(&like, UNTOUCHED, &[vec![line]]);

    for n in (0..PAGES).filter(|n| !case.is_new(*n)) {
        new_page(&world, &page_name(n), case.parent(n)).await;
        wanted.page(&like, &page_name(n), &[]);
    }
    let came = comes_to_rest(&world, &wanted).await;
    came.map_err(|e| format!("the old pages: {e}"))?;

    let changes = &world.stored.saves.changes;
    let before = changes.came();
    let held = if case.in_a_write {
        Some(changes.hold.lock().await)
    } else {
        None
    };
    let rows = case.rows().into_iter().map(|row| {
        let world = &world;
        async move {
            for n in row {
                edit_page(world, case, n, before).await;
            }
        }
    });
    futures::future::join_all(rows).await;
    hears_each_edit(&world).await;
    drop(held);
    for (n, plan) in case.pages.iter().enumerate() {
        let page = page_name(n);
        wanted.page(&like, &page, &lines_that_stay(&page, plan));
    }
    let at_rest = stays_at_rest(&world, &wanted).await?;
    world.stop().await.map_err(|e| format!("the stop: {e}"))?;
    if case.shape != Shape::Flat {
        world.app = start_app(&world.root(), &world.db, &world.stored).await;
        let again = stays_at_rest(&world, &wanted).await;
        again.map_err(|e| format!("after a restart: {e}"))?;
        let stopped = world.stop().await;
        stopped.map_err(|e| format!("the stop after a restart: {e}"))?;
    }
    Ok((at_rest - before, gone(&world, case)))
}

fn run(kind: StoreKind, case: &Case) -> Result<Gone, String> {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    let done = rt.block_on(comes_and_goes(kind, case));
    match &done {
        Ok((writes, gone)) => eprintln!("GREEN {kind:?}: {writes} writes, {gone:?} for {case:?}"),
        Err(e) => eprintln!("RED {kind:?}: {e}\nof {case:?}"),
    }
    done.map(|(_, gone)| gone)
}

fn run_flat(kind: StoreKind) {
    for case in flat() {
        run(kind, &case).expect("the files are the store");
    }
}

/// Several vaults side by side make the load.
fn side_by_side(kind: StoreKind, case: &Case, check: fn(&Gone)) {
    const VAULTS: usize = 10;
    std::thread::scope(|threads| {
        for _ in 0..VAULTS {
            threads.spawn(|| check(&run(kind, case).expect("the files are the store")));
        }
    });
}

fn run_go_empty(kind: StoreKind, pause: u64) {
    side_by_side(kind, &sub_pages_go_empty(pause), |_| {});
}

fn run_in_a_write(kind: StoreKind) {
    side_by_side(kind, &sub_pages_in_a_write(), |gone| {
        assert!(
            gone.in_a_write > 0,
            "no write had a line that goes: {gone:?}"
        );
    });
}

fn run_drawn(kind: StoreKind) {
    run(kind, &first_page_is_left_alone()).expect("the files are the store");
    let config = Config {
        cases: 8,
        // A red case waits so long that no smaller one fits the time limit.
        max_shrink_iters: 0,
        failure_persistence: None,
        ..Config::default()
    };
    TestRunner::new(config)
        .run(&case(), |case| {
            run(kind, &case).map(drop).map_err(TestCaseError::fail)
        })
        .expect("the files are the store");
}

macro_rules! each_store {
    ($($name:ident $run:expr),* $(,)?) => {
        mod sql {
            $(#[test] fn $name() { $run(super::StoreKind::Sql) })*
        }
        mod loro {
            $(#[test] fn $name() { $run(super::StoreKind::Loro) })*
        }
    };
}

each_store! {
    flat_pages super::run_flat,
    drawn_pages super::run_drawn,
    sub_pages_in_a_write super::run_in_a_write,
    sub_pages_go_empty_after_0_ms (|kind| super::run_go_empty(kind, 0)),
    sub_pages_go_empty_after_5_ms (|kind| super::run_go_empty(kind, 5)),
    sub_pages_go_empty_after_50_ms (|kind| super::run_go_empty(kind, 50)),
}
