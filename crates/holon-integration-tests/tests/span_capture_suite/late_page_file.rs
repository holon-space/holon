//! The file of a page and the file of a page below it come from outside, on the
//! real disk, in each order: `Trip 1/DeleteMe.org` and `Trip 1.org`.
//!
//! @pbt covers late-page-file — the page of a folder is the page of the file
//! with the folder's name; one with an id of its own that comes clearly later
//! than a file in the folder is a second page, and a notice says so at the
//! latest after the next start (#699)
//!
//! Fixed cases: the inputs are the order of two files and one id, and every
//! pair of them is here.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_core::storage::BlockQuery as _;
use holon_core::storage::BlockSnapshot;
use holon_integration_tests::TestEnvironment;

const TAKEN_IN: Duration = Duration::from_secs(30);
const QUIET: Duration = Duration::from_secs(2);
const LATE: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug)]
enum Order {
    /// The second file comes when Holon has the lines of the first.
    SubPageFirst,
    PageFirst,
    /// Nothing waits between the two, the sub-page is first.
    AtOnce,
    /// Both come while Holon is closed.
    Closed,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    order: Order,
    /// The file of the page names the id of its page.
    own_id: bool,
    trips: usize,
}

impl Case {
    /// The page that Holon made for the folder stays beside the one of the
    /// file.
    fn has_two_pages(&self) -> bool {
        self.own_id && matches!(self.order, Order::SubPageFirst)
    }
}

/// The page of the folder that gets a line of the user.
const TYPED_IN: usize = 1;
const TYPED_IN_EMPTY: &str = "after a line in the page of the folder";
const NOT_WRITTEN: &str = "stop_app: shutdown: the text of Holon is not in Trip ";

type Files = BTreeMap<String, String>;

struct Trips {
    app: TestEnvironment,
    case: Case,
    /// What each file has to hold.
    written: Files,
    /// The first letters of the words that every page of a trip holds.
    words: Vec<&'static str>,
    /// The page of the folder of trip [`TYPED_IN`] has its line.
    typed_in_empty: bool,
    broken: Vec<String>,
}

fn line(id: &str, text: &str) -> String {
    format!("* {text}\n:PROPERTIES:\n:ID: {id}\n:END:\n")
}

fn holds(block: &Block, word: &str) -> bool {
    block.content.split_whitespace().any(|w| w == word)
}

impl Trips {
    fn write(&mut self, file: String, text: String) -> Result<()> {
        let path = self.app.org_root().join(&file);
        std::fs::create_dir_all(path.parent().expect("a folder"))?;
        std::fs::write(path, &text)?;
        self.written.insert(file, text);
        Ok(())
    }

    fn write_page(&mut self, trip: usize) -> Result<()> {
        let id = match self.case.own_id {
            true => format!("#+ID: trip-page-{trip}\n"),
            false => String::new(),
        };
        let line = line(
            &format!("trip-line-{trip}"),
            &format!("tripword{trip} text"),
        );
        self.write(format!("Trip {trip}.org"), id + line.as_str())
    }

    fn write_sub_page(&mut self, trip: usize) -> Result<()> {
        let line = line(&format!("sub-line-{trip}"), &format!("subword{trip} text"));
        let text = format!("#+ID: sub-page-{trip}\n{line}");
        self.write(format!("Trip {trip}/DeleteMe.org"), text)
    }

    async fn store(&self) -> Result<BlockSnapshot> {
        let snapshot = self.app.session().block_query().snapshot().await;
        snapshot.map_err(|e| anyhow::anyhow!("read the store: {e}"))
    }

    async fn taken_in(&mut self, word: String) -> Result<()> {
        let start = tokio::time::Instant::now();
        while !self.store().await?.iter_blocks().any(|b| holds(b, &word)) {
            if start.elapsed() > TAKEN_IN {
                self.broken.push(format!("NOT TAKEN IN: {word}"));
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        println!("[late] {word} taken in after {:.1?}", start.elapsed());
        Ok(())
    }

    fn files(&self) -> Result<Files> {
        let root = self.app.org_root();
        let mut files = Files::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let path = entry?.path();
                let name = path.strip_prefix(root)?.to_string_lossy().into_owned();
                if path.is_dir() {
                    dirs.push(path);
                } else if name.ends_with(".org") && !name.starts_with("Journals") {
                    files.insert(name, std::fs::read_to_string(&path)?);
                }
            }
        }
        Ok(files)
    }

    async fn rest(&mut self, when: &str) -> Result<()> {
        let start = tokio::time::Instant::now();
        loop {
            let (files, store) = (self.files()?, self.store().await?);
            tokio::time::sleep(QUIET).await;
            if files == self.files()? && store == self.store().await? {
                break;
            }
            if start.elapsed() > LATE {
                self.broken.push(format!("NO REST {when}"));
                break;
            }
        }
        self.judge(when).await
    }

    async fn judge(&mut self, when: &str) -> Result<()> {
        let store = self.store().await?;
        let files = self.files()?;
        let mut faults = Vec::new();
        let two = self.case.has_two_pages();
        let mut page_ids = BTreeMap::new();
        let bus = self.app.injector().expect("Holon runs");
        let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
        // True by design after a start.
        const NO_FAULT: [&str; 3] = [
            "UndoHistoryClearedAtBoot",
            "OwnerRecoveryCodeNotShown",
            "BearerTicketEnrollment",
        ];
        let notices = bus.current();
        let notices = notices.iter().map(|notice| format!("{notice:?}"));
        let notices = notices.filter(|notice| !NO_FAULT.iter().any(|kind| notice.contains(kind)));
        let (told, notices): (Vec<_>, Vec<_>) =
            notices.partition(|notice| two && notice.contains("cannot get its file name"));
        for trip in 1..=self.case.trips {
            let title = format!("Trip {trip}");
            let pages: BTreeSet<String> = (store.iter_blocks())
                .filter(|block| block.is_page() && block.title() == title)
                .map(|block| block.id.to_string())
                .collect();
            let page_of = |word: String| -> Option<Block> {
                let line = store.iter_blocks().find(|block| holds(block, &word))?;
                store.block_by_id(&line.parent_id)
            };
            let own = page_of(format!("tripword{trip}")).map(|page| page.id.to_string());
            let sub = page_of(format!("subword{trip}"));
            let above = sub.map(|sub| sub.parent_id.to_string());
            let linked = store.block_by_id(&EntityUri::block(&format!("trip-page-{trip}")));
            let linked = linked.map(|page| page.id.to_string());
            println!(
                "[late] {when}, {title}: {} pages {pages:?}, the page of the file {own:?}, the sub-page is below {above:?}, the link finds {linked:?}",
                pages.len()
            );
            if pages.len() != 1 + usize::from(two) {
                faults.push(format!("{} PAGES {title}", pages.len()));
            }
            let lies_right = match two {
                false => own == above,
                true => own != above && above.as_ref().is_some_and(|page| pages.contains(page)),
            };
            if own.is_none() || !lies_right {
                faults.push(format!(
                    "THE SUB-PAGE of {title} IS BELOW {above:?}, not {own:?}"
                ));
            }
            if self.case.own_id && (linked.is_none() || linked != own) {
                faults.push(format!(
                    "THE LINK to {title} FINDS {linked:?}, the text is on {own:?}"
                ));
            }
            if let Some(own) = &own {
                let id = EntityUri::parse(own)?.id().to_string();
                page_ids.insert(format!("Trip {trip}.org"), id);
            }
            let names_both = format!("the page “{title}”: the page “{title}” has its file name");
            // One page that waits is told in the headline, several in a list.
            let alone = format!(
                "The page “{title}” cannot get its file name, because the page “{title}” has it"
            );
            let is_told =
                (told.iter()).any(|notice| notice.contains(&names_both) || notice.contains(&alone));
            let typed_in = self.typed_in_empty && trip == TYPED_IN;
            println!("[late] {when}, {title}: the notice of two pages is there: {is_told}");
            if two && (when != "at rest" && when != TYPED_IN_EMPTY || typed_in) && !is_told {
                faults.push(format!("NO NOTICE names the two pages {title}"));
            }
            if typed_in {
                let word = format!("emptyword{trip}");
                let on = page_of(word.clone()).map(|page| page.id.to_string());
                let has = |text: &str| text.split_whitespace().any(|w| w == word);
                let texts = files.iter().filter(|(_, text)| has(text));
                let in_files: Vec<_> = texts.map(|(name, _)| name).collect();
                println!("[late] {when}: {word} is on {on:?}, in the files {in_files:?}");
                if on.is_none() || on != above || !in_files.is_empty() {
                    faults.push(format!("{word} IS ON {on:?} AND IN {in_files:?}"));
                }
            }
            for word in &self.words {
                let on = page_of(format!("{word}{trip}")).map(|page| page.id.to_string());
                if on.is_none() || on != own {
                    faults.push(format!("{word}{trip} IS ON {on:?}, not {own:?}"));
                }
            }
            for word in self.words.iter().chain(&["subword"]) {
                let word = format!("{word}{trip}");
                let in_store = store.iter_blocks().filter(|b| holds(b, &word)).count();
                let has = |text: &&String| text.split_whitespace().any(|w| w == word);
                let in_files = files.values().filter(has).count();
                if (in_store, in_files) != (1, 1) {
                    faults.push(format!("{word}: {in_store} IN HOLON, {in_files} IN FILES"));
                }
            }
        }
        for name in self
            .written
            .keys()
            .chain(files.keys())
            .collect::<BTreeSet<_>>()
        {
            match (self.written.get(name), files.get(name)) {
                (Some(old), Some(new)) if old == new => {}
                // Holon writes the id of the page into a file that names none.
                (Some(old), Some(new))
                    if !self.case.own_id
                        && !old.starts_with("#+ID:")
                        && page_ids
                            .get(name)
                            .is_some_and(|id| *new == format!("#+ID: {id}\n{old}")) => {}
                (Some(_), None) => faults.push(format!("FILE GONE: {name}")),
                (None, text) => faults.push(format!("NEW FILE: {name} {text:?}")),
                (_, text) => faults.push(format!("OTHER BYTES: {name} {text:?}")),
            }
        }
        faults.extend(notices.iter().map(|notice| format!("NOTICE {notice}")));
        println!("[late] {when}: {} faults {faults:#?}", faults.len());
        self.broken
            .extend(faults.into_iter().map(|fault| format!("{fault} {when}")));
        Ok(())
    }

    /// The page of the folder cannot get a file, so its line is in Holon only,
    /// and the notice has to be there.
    async fn line_in_the_empty_page(&mut self) -> Result<()> {
        let store = self.store().await?;
        let word = format!("subword{TYPED_IN}");
        let line = store.iter_blocks().find(|block| holds(block, &word));
        let sub_page = line.and_then(|line| store.block_by_id(&line.parent_id));
        let sub_page = sub_page.ok_or_else(|| anyhow::anyhow!("no page holds {word}"))?;
        let word = format!("emptyword{TYPED_IN}");
        let page = sub_page.parent_id.to_string();
        self.type_line("typed-in-empty", page, &word).await?;
        self.typed_in_empty = true;
        self.taken_in(word).await?;
        self.rest(TYPED_IN_EMPTY).await
    }

    async fn type_line(&self, id: &str, page: String, content: &str) -> Result<()> {
        let params = [
            ("id", format!("block:{id}")),
            ("parent_id", page),
            ("content", content.to_string()),
            ("content_type", "text".to_string()),
        ];
        let params = params.map(|(key, value)| (key.to_string(), Value::String(value)));
        let params = HashMap::from(params);
        self.app.execute_operation("block", "create", params).await
    }

    /// The user types a line in each page in Holon, and then saves one more
    /// line in its file.
    async fn later_lines(&mut self) -> Result<()> {
        let store = self.store().await?;
        for trip in 1..=self.case.trips {
            let word = format!("tripword{trip}");
            let first = store.iter_blocks().find(|block| holds(block, &word));
            let page = first.map(|line| line.parent_id.to_string());
            let page = page.ok_or_else(|| anyhow::anyhow!("no page holds {word}"))?;
            let (id, content) = (format!("typed-{trip}"), format!("typedword{trip} text"));
            self.type_line(&id, page, &content).await?;
            let file = format!("Trip {trip}.org");
            let text = std::fs::read_to_string(self.app.org_root().join(&file))?;
            println!("[late] {file} before the later lines: {text:?}");
            *self.written.get_mut(&file).expect("written") += line(&id, &content).as_str();
        }
        self.words.push("typedword");
        self.taken_in(format!("typedword{}", self.case.trips))
            .await?;
        self.rest("after a line typed in Holon").await?;
        for trip in 1..=self.case.trips {
            let file = format!("Trip {trip}.org");
            let old = std::fs::read_to_string(self.app.org_root().join(&file))?;
            let saved = line(&format!("saved-{trip}"), &format!("savedword{trip} text"));
            self.write(file, old + saved.as_str())?;
        }
        self.words.push("savedword");
        self.taken_in(format!("savedword{}", self.case.trips))
            .await?;
        self.rest("after a line saved outside").await
    }

    async fn stop(&mut self) {
        if let Err(e) = self.app.stop_app().await {
            let said = format!("{e:#}");
            if !(self.case.has_two_pages() && said.starts_with(NOT_WRITTEN)) {
                self.broken.push(format!("THE QUIT SAYS {said}"));
            }
        }
    }

    async fn run(&mut self) -> Result<()> {
        let trips = 1..=self.case.trips;
        let links: String = (trips.clone())
            .map(|trip| {
                let text = format!("see [[id:trip-page-{trip}][the trip]]");
                line(&format!("link-{trip}"), &text)
            })
            .collect();
        self.write("My notes.org".into(), format!("#+ID: my-notes\n{links}"))?;
        self.app.start_app(true).await?;
        // The files of the start come to rest; there is no trip to judge yet.
        tokio::time::sleep(QUIET).await;
        if let Order::Closed = self.case.order {
            self.stop().await;
        }
        for trip in trips.clone() {
            let (page, sub) = (format!("tripword{trip}"), format!("subword{trip}"));
            match self.case.order {
                Order::SubPageFirst => {
                    self.write_sub_page(trip)?;
                    self.taken_in(sub).await?;
                    self.write_page(trip)?;
                    self.taken_in(page).await?;
                }
                Order::PageFirst => {
                    self.write_page(trip)?;
                    self.taken_in(page).await?;
                    self.write_sub_page(trip)?;
                    self.taken_in(sub).await?;
                }
                Order::AtOnce => {
                    self.write_sub_page(trip)?;
                    self.write_page(trip)?;
                    self.taken_in(sub).await?;
                    self.taken_in(page).await?;
                }
                Order::Closed => {
                    self.write_sub_page(trip)?;
                    self.write_page(trip)?;
                }
            }
        }
        if let Order::Closed = self.case.order {
            self.app.start_app(true).await?;
            for trip in trips {
                self.taken_in(format!("subword{trip}")).await?;
                self.taken_in(format!("tripword{trip}")).await?;
            }
        }
        self.rest("at rest").await?;
        if self.case.has_two_pages() {
            self.line_in_the_empty_page().await?;
        }
        self.stop().await;
        self.app.start_app(true).await?;
        self.rest("after the restart").await?;
        self.later_lines().await?;
        self.stop().await;
        Ok(())
    }
}

fn check(loro: bool, case: Case) {
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    let runtime = runtime.worker_threads(2).enable_all().build();
    let runtime = Arc::new(runtime.expect("a runtime"));
    let app = TestEnvironment::new_on_disk(runtime.clone()).expect("a vault");
    app.set_enable_loro(loro);
    let mut trips = Trips {
        app,
        case,
        written: Files::new(),
        words: vec!["tripword"],
        typed_in_empty: false,
        broken: Vec::new(),
    };
    if let Err(e) = runtime.block_on(trips.run()) {
        trips.broken.push(format!("STOPPED: {e:#}"));
    }
    let broken = &trips.broken;
    println!("[late] loro {loro}, {case:?}: {} faults", broken.len());
    assert!(broken.is_empty(), "loro {loro}, {case:?}: {broken:#?}");
}

macro_rules! rows {
    ($($name:ident: $order:ident, $own_id:expr, $trips:expr;)*) => {
        mod loro {
            use super::*;
            $(#[test] fn $name() {
                check(true, Case { order: Order::$order, own_id: $own_id, trips: $trips });
            })*
        }
        mod store {
            use super::*;
            $(#[test] fn $name() {
                check(false, Case { order: Order::$order, own_id: $own_id, trips: $trips });
            })*
        }
    };
}

rows! {
    row_3_the_page_file_comes_late: SubPageFirst, true, 3;
    row_3_the_page_file_without_an_id_comes_late: SubPageFirst, false, 3;
    row_3_the_page_file_comes_first: PageFirst, true, 3;
    row_3_both_files_at_once_1: AtOnce, true, 10;
    row_3_both_files_at_once_2: AtOnce, true, 10;
    row_3_both_files_at_a_start: Closed, true, 3;
}
