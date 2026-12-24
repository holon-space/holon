//! Pages with their files, of which Holon turns some into lines of another
//! page while the old file stays on the disk, and an editor that saves
//! readable and unreadable texts in these files. After each step a change in
//! Holon of ANOTHER page is in its file and a file of another page is read
//! in. Holon writes nothing over the old file of a line; each text the user
//! saved there stands in a file; the user has a notice.
//!
//! @pbt kind harness
//! @pbt covers one-page-never-stops-the-sync — a page that cannot go on holds
//! back no other page, also over a restart

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_filesystem::BlockDelta;
use holon_filesystem::fs_port::walk_directory;
use org_vault_double::DOC_ID;
use org_vault_double::Vault;
use org_vault_double::vault;
use proptest::prelude::*;

use crate::org_vault_double;

const PAGES: usize = 2;
const WITNESS_LINE: &str = "20260908T090001";
const USUAL: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
enum Text {
    /// A `WIDGET_ONLY` value the org format refuses.
    Unreadable,
    /// The words of the page's line.
    Line(u8),
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Save(usize, Text),
    /// Holon turns the page into a line of the page `Notes`.
    MakeLine(usize),
    Restart,
}

/// What the test knows about one page and its file.
struct Page {
    id: EntityUri,
    path: PathBuf,
    on_disk: String,
    is_line: bool,
    /// The words of the last text of the page that Holon read in.
    words: String,
    /// The readable texts the user saved since the page is a line.
    saved_as_line: Vec<String>,
}

fn page_id(n: usize) -> String {
    format!("2026122{n}T120000")
}

fn text(n: usize, text: Text) -> String {
    let id = page_id(n);
    let (words, extra) = match text {
        Text::Unreadable => ("refused".to_string(), ":WIDGET_ONLY: no\n"),
        Text::Line(w) => (words(w), ""),
    };
    format!(
        ":PROPERTIES:\n:ID: {id}\n:END:\n#+TITLE: Old{n}\n* {words}\n:PROPERTIES:\n:ID: \
         {id}c\n{extra}:END:\n"
    )
}

fn words(w: u8) -> String {
    format!("words {w}")
}

/// Fails when `work` does not end in the usual time.
async fn usual<T>(what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(USUAL, work)
        .await
        .unwrap_or_else(|_| panic!("{what}: the sync stands still"))
}

async fn boot(v: &mut Vault) {
    v.controller = v.restart();
    v.controller.initialize().await.expect("initialize");
    v.controller.begin_initial_scan();
    let formats = holon_orgmode::file_sync_controller::org_only_format_registry();
    let root = v.path.parent().unwrap().to_path_buf();
    for path in walk_directory(&root)
        .files
        .into_iter()
        .filter(|p| formats.handles(p))
    {
        read(v, &path).await;
    }
    v.controller
        .finish_initial_scan(30_000)
        .await
        .expect("finish the scan");
}

/// The file changed; false when Holon refused its text.
async fn read(v: &mut Vault, path: &std::path::Path) -> bool {
    match v.controller.on_file_changed(path).await {
        Ok(_) => true,
        Err(e) if e.is::<holon_filesystem::AdapterRefusal>() => false,
        Err(e) => panic!("{}: {e:#}", path.display()),
    }
}

/// A change in Holon of the page `Notes` is in its file, and a file the user
/// saves for the page `Other` is read in.
async fn other_pages_go_on(v: &mut Vault, n: usize) {
    let notes = EntityUri::block(DOC_ID);
    let in_holon = format!("in Holon {n}");
    let mut line = v.store.lock().unwrap()[&EntityUri::block(WITNESS_LINE)].clone();
    line.content = in_holon.clone();
    v.store
        .lock()
        .unwrap()
        .insert(line.id.clone(), line.clone());
    v.controller
        .seed_holder_from_authority(&notes)
        .await
        .unwrap();
    v.controller
        .on_block_changed(
            &notes,
            &BlockDelta::Upsert {
                block: line,
                prev: None,
            },
        )
        .await
        .expect("a change in Holon");
    v.controller.drive_writeback_net().await.unwrap();
    let file = std::fs::read_to_string(&v.path).unwrap();
    assert!(
        file.contains(&in_holon),
        "{in_holon:?} is not in the file of its page: {file}"
    );

    let other = v.path.with_file_name("Other.org");
    let in_file = format!("in the file {n}");
    std::fs::write(
        &other,
        format!(
            ":PROPERTIES:\n:ID: 20261225T120000\n:END:\n#+TITLE: Other\n* \
             {in_file}\n:PROPERTIES:\n:ID: 20261225T120000c\n:END:\n"
        ),
    )
    .unwrap();
    assert!(read(v, &other).await, "the file of another page is refused");
    let stored = v.store.lock().unwrap()[&EntityUri::block("20261225T120000c")]
        .content
        .clone();
    assert_eq!(stored, in_file, "the file of another page is not read in");
}

impl Page {
    async fn save(&mut self, v: &mut Vault, n: usize, saved: Text) {
        let known = std::mem::replace(&mut self.on_disk, text(n, saved));
        std::fs::write(&self.path, &self.on_disk).unwrap();
        let before = v.disclosures.calls().len();
        let readable = read(v, &self.path).await;
        let notices = v.disclosures.calls().split_off(before);
        // Holon does not read the same text a second time.
        if known == self.on_disk {
            return;
        }
        match saved {
            Text::Unreadable => {
                assert!(!readable, "Holon read the unreadable text");
            }
            Text::Line(w) => {
                assert!(readable, "Holon refused {:?}", self.on_disk);
                if self.is_line {
                    assert!(
                        notices.contains(&format!("overruled {}", self.id)),
                        "no notice for the old file of a line: {notices:?}"
                    );
                    self.saved_as_line.push(self.on_disk.clone());
                } else {
                    self.words = words(w);
                }
            }
        }
    }

    async fn make_line(&mut self, v: &mut Vault) {
        let notes = EntityUri::block(DOC_ID);
        let line = Block::new_text(self.id.clone(), notes.clone(), "a line now");
        v.put(line.clone());
        self.is_line = true;
        v.controller
            .seed_holder_from_authority(&notes)
            .await
            .unwrap();
        v.controller
            .on_block_changed(
                &notes,
                &BlockDelta::Upsert {
                    block: line,
                    prev: None,
                },
            )
            .await
            .expect("the page becomes a line");
        v.controller.drive_writeback_net().await.unwrap();
    }

    /// Nothing the user or Holon wrote is lost.
    fn check(&self, v: &Vault) {
        let store = v.store.lock().unwrap();
        let row = &store[&self.id];
        assert_eq!(row.is_page(), !self.is_line, "{row:?}");
        let child = &store[&EntityUri::block(&format!("{}c", self.id.id()))];
        assert_eq!(child.content, self.words, "the line of the page in Holon");
        assert_eq!(
            std::fs::read_to_string(&self.path).unwrap(),
            self.on_disk,
            "Holon wrote over the user's text"
        );
        let copies: Vec<String> = std::fs::read_dir(self.path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| holon_core::conflict_copy::is_copy_of(p, &self.path))
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect();
        for saved in &self.saved_as_line {
            assert!(
                copies.contains(saved),
                "a saved text stands in no copy: {saved:?}, copies {copies:?}"
            );
        }
    }
}

async fn run(steps: &[Step]) {
    let mut v = vault();
    let notes = v.path.clone();
    read(&mut v, &notes).await;
    let mut pages = Vec::new();
    for n in 0..PAGES {
        let id = EntityUri::block(&page_id(n));
        let mut row = Block::new_text(id.clone(), EntityUri::no_parent(), format!("Old{n}"));
        row.set_page(true);
        v.put(row);
        let mut page = Page {
            id,
            path: v.path.with_file_name(format!("Old{n}.org")),
            on_disk: String::new(),
            is_line: false,
            words: String::new(),
            saved_as_line: Vec::new(),
        };
        page.save(&mut v, n, Text::Line(0)).await;
        pages.push(page);
    }
    for (n, step) in steps.iter().enumerate() {
        let what = format!("step {n}, {step:?}");
        usual(&what, async {
            match *step {
                Step::Save(p, text) => pages[p].save(&mut v, p, text).await,
                Step::MakeLine(p) if pages[p].is_line => {}
                Step::MakeLine(p) => pages[p].make_line(&mut v).await,
                Step::Restart => boot(&mut v).await,
            }
        })
        .await;
        usual(
            &format!("the other pages after {what}"),
            other_pages_go_on(&mut v, n),
        )
        .await;
        for page in &pages {
            page.check(&v);
        }
    }
}

fn check(steps: &[Step]) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run(steps));
}

fn step() -> impl Strategy<Value = Step> {
    let text = prop_oneof![Just(Text::Unreadable), (0u8..3).prop_map(Text::Line),];
    prop_oneof![
        5 => (0..PAGES, text).prop_map(|(p, t)| Step::Save(p, t)),
        2 => (0..PAGES).prop_map(Step::MakeLine),
        1 => Just(Step::Restart),
    ]
}

#[test]
fn an_old_page_file_that_reads_again_stops_no_other_page() {
    check(&[
        Step::MakeLine(0),
        Step::Save(0, Text::Unreadable),
        Step::Save(0, Text::Line(1)),
    ]);
}

#[test]
fn an_old_page_file_that_reads_again_after_a_restart_stops_no_other_page() {
    check(&[
        Step::MakeLine(0),
        Step::Save(0, Text::Unreadable),
        Step::Restart,
        Step::Save(0, Text::Line(1)),
        Step::Restart,
    ]);
}

#[test]
fn a_refused_page_that_becomes_a_line_stops_no_other_page() {
    check(&[
        Step::Save(0, Text::Unreadable),
        Step::MakeLine(0),
        Step::Save(0, Text::Line(1)),
    ]);
}

#[test]
fn no_page_stops_the_sync_of_the_others() {
    proptest!(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    }, |(steps in prop::collection::vec(step(), 1..10))| check(&steps));
}
