//! Device A splits a line and the new line reaches device B. A undoes and
//! redoes the split while the person on B types in the new line. In the end
//! each device has the new line once, with the text that the split gave it.
//! Letters typed on B can be lost: the test does not judge them.
//!
//! With Loro a sync exchanges the documents. Without it a sync copies the page
//! file, as a file syncing tool does: the later version wins.
//!
//! @pbt kind harness
//! @pbt covers two-device-redo-of-a-split

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use holon::core::sql_write_authority::SqlWriteAuthority;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_core::traits::WriteAuthorityReads;
use holon_filesystem::FileSystem;
use holon_integration_tests::TestEnvironment;
use holon_loro::DocScope;
use holon_loro::LoroDocument;
use holon_loro::STABLE_ID;
use holon_loro::TREE_NAME;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

const A: usize = 0;
const B: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Event {
    /// The person on B types one letter in the new line, at this place.
    Type(usize),
    Sync,
    Undo,
    Redo,
}

#[derive(Debug, Clone)]
struct Case {
    text: String,
    split_at: usize,
    events: Vec<Event>,
}

/// A line of the page: its id and its text.
type Lines = Vec<(String, String)>;

/// The line that the split made: the one below the first line.
fn new_line(lines: &Lines) -> Option<&(String, String)> {
    lines.get(1).filter(|_| lines.len() == 3)
}

struct Devices {
    apps: [TestEnvironment; 2],
    loro: bool,
    number: Cell<usize>,
}

impl Devices {
    async fn start(runtime: Arc<tokio::runtime::Runtime>, loro: bool) -> Self {
        let mut apps = Vec::new();
        for _ in [A, B] {
            let app = TestEnvironment::new(runtime.clone()).expect("environment");
            app.set_enable_loro(loro);
            app.start_app(true).await.expect("start_app");
            apps.push(app);
        }
        Self {
            apps: apps.try_into().unwrap_or_else(|_| panic!("two devices")),
            loro,
            number: Cell::new(0),
        }
    }

    async fn document(&self, device: usize) -> Arc<LoroDocument> {
        let store = self.apps[device].loro_doc_store().expect("a Loro session");
        let store = store.read().await;
        store.get_doc(DocScope::Global).await.expect("global doc")
    }

    /// Empty as long as the page did not reach the device.
    async fn file(&self, device: usize, page: &str) -> String {
        let app = &self.apps[device];
        app.settle().await;
        let path = app.org_root().join(format!("{page}.org"));
        if !app.org_fs.exists(&path) {
            return String::new();
        }
        FileSystem::read_to_string(app.org_fs.as_ref(), &path)
            .await
            .expect("the page file")
    }

    async fn save(&self, device: usize, page: &str, text: &str) {
        let app = &self.apps[device];
        app.write_org_file(&format!("{page}.org"), text)
            .await
            .expect("save the page file");
        let seq = app.org_fs.last_change_seq();
        app.wait_for_org_change_processed(seq, Duration::from_secs(60))
            .await;
        app.settle().await;
    }

    async fn op(&self, device: usize, name: &str, params: &[(&str, Value)]) {
        let params = params
            .iter()
            .map(|(key, value)| (Arc::from(*key), value.clone()))
            .collect();
        self.apps[device]
            .engine()
            .execute_operation(&EntityName::new("block"), name, params, OpOrigin::User)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e:#}"));
        self.apps[device].settle().await;
    }

    /// The lines of the page in each copy that the device holds. A node of the
    /// document is a line, also when two nodes have one id.
    async fn copies(&self, device: usize, page: &str) -> Vec<Lines> {
        let app = &self.apps[device];
        app.settle().await;
        let root = EntityUri::block(page);
        let rows = SqlWriteAuthority::new(app.engine().db_handle().clone());
        let rows = rows.subtree(&root).await.expect("read the rows");
        let mut copies = vec![
            rows.expect("the page")
                .into_iter()
                .skip(1)
                .map(|block| (block.id.id().to_string(), block.content))
                .collect(),
        ];
        if self.loro {
            let nodes = self.document(device).await.with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let ids = tree.get_nodes(false).into_iter().filter_map(|node| {
                    let meta = tree.get_meta(node.id).expect("the meta map of a node");
                    let id = meta.get(STABLE_ID)?.into_value().ok()?.into_string().ok()?;
                    Some(id.to_string())
                });
                Ok(ids.collect::<Vec<_>>())
            });
            let nodes = nodes.expect("read the document");
            let lines: &Lines = &copies[0];
            for (id, _) in lines {
                let count = nodes
                    .iter()
                    .filter(|node| node.ends_with(id.as_str()))
                    .count();
                assert_eq!(count, 1, "device {device}: nodes with the id {id}");
            }
        }
        copies.dedup();
        copies
    }

    async fn lines(&self, device: usize, page: &str) -> Lines {
        self.copies(device, page).await.remove(0)
    }

    async fn sync(&self, page: &str, files: &mut Files) {
        if self.loro {
            let [a, b] = [self.document(A).await, self.document(B).await];
            let (from_a, from_b) = (a.export_snapshot(), b.export_snapshot());
            a.apply_update(&from_b.expect("snapshot")).expect("import");
            b.apply_update(&from_a.expect("snapshot")).expect("import");
        } else {
            let now = [self.file(A, page).await, self.file(B, page).await];
            let changed = [now[A] != files.synced, now[B] != files.synced];
            let from = match changed {
                [false, false] => return,
                [true, false] => A,
                [false, true] => B,
                [true, true] => files.last_writer,
            };
            self.save(1 - from, page, &now[from]).await;
            files.synced = now[from].clone();
        }
        for app in &self.apps {
            app.settle().await;
        }
    }

    /// Gives a word for what the case met.
    async fn run(&self, case: &Case) -> Result<&'static str, TestCaseError> {
        self.number.set(self.number.get() + 1);
        let page = format!("rp{}", self.number.get());
        let block = |id: &str, text: &str| format!("* {text}\n:PROPERTIES:\n:ID: {id}\n:END:\n");
        let (first, below) = (format!("{page}-first"), format!("{page}-below"));
        let seed = format!(
            "#+TITLE: {page}\n#+ID: {page}\n{}{}",
            block(&first, &case.text),
            block(&below, "below"),
        );
        let mut files = Files::default();
        self.save(A, &page, &seed).await;
        self.sync(&page, &mut files).await;

        let position = Value::Integer(case.split_at as i64);
        let split = [
            ("id", format!("block:{first}").into()),
            ("position", position),
        ];
        self.op(A, "split_block", &split).await;
        let after_split = self.lines(A, &page).await;
        prop_assert_eq!(after_split.len(), 3, "after the split: {:?}", after_split);
        files.last_writer = A;
        self.sync(&page, &mut files).await;
        prop_assert_eq!(
            &self.lines(B, &page).await,
            &after_split,
            "B has the new line"
        );

        let mut typed = Vec::new();
        let mut said = Vec::new();
        for event in &case.events {
            match event {
                Event::Type(at) => {
                    let lines = self.lines(B, &page).await;
                    let Some((new, text)) = new_line(&lines) else {
                        continue;
                    };
                    let letter = char::from(b'A' + typed.len() as u8);
                    let mut text = text.clone();
                    text.insert(at % (text.len() + 1), letter);
                    let write = [
                        ("id", format!("block:{new}").into()),
                        ("field", "content".into()),
                        ("value", text.into()),
                    ];
                    self.op(B, "set_field", &write).await;
                    typed.push(letter);
                    files.last_writer = B;
                }
                Event::Sync => self.sync(&page, &mut files).await,
                Event::Undo | Event::Redo => {
                    let engine = self.apps[A].engine();
                    let outcome = match event {
                        Event::Undo => engine.undo().await,
                        _ => engine.redo().await,
                    };
                    let outcome = outcome
                        .map_err(|e| TestCaseError::fail(format!("{event:?} failed: {e:#}")))?;
                    said.push(outcome);
                    files.last_writer = A;
                }
            }
        }
        self.sync(&page, &mut files).await;
        self.sync(&page, &mut files).await;

        let mut wrong = Vec::new();
        for device in [A, B] {
            for lines in self.copies(device, &page).await {
                let new = new_line(&lines).map_or("", |(_, text)| text.as_str());
                let (head, tail) = case.text.split_at(case.split_at);
                let own: String = new.chars().filter(|c| !typed.contains(c)).collect();
                let first_text = lines.first().map(|(_, text)| text.as_str());
                if lines.len() != 3 || first_text != Some(head) || own != tail {
                    wrong.push(format!("device {device}: {lines:?}"));
                }
            }
        }
        prop_assert!(wrong.is_empty(), "{:?}\n    {}", said, wrong.join("\n    "));
        Ok(match said.as_slice() {
            _ if typed.is_empty() => "nothing typed",
            [UndoOutcome::Applied, UndoOutcome::Applied] => "undone and redone",
            [UndoOutcome::StaleDropped { .. }, _] => "undo refused",
            [_, UndoOutcome::StaleDropped { .. }] => "redo refused",
            _ => "other",
        })
    }
}

/// What the file syncing tool knows of a page.
#[derive(Default)]
struct Files {
    synced: String,
    last_writer: usize,
}

fn examples() -> Vec<(&'static str, Case)> {
    use Event::*;
    let case = |events: &[Event]| Case {
        text: "abcdef".into(),
        split_at: 3,
        events: events.to_vec(),
    };
    vec![
        ("nothing typed", case(&[Undo, Sync, Redo])),
        (
            "typed and synced, then undo",
            case(&[Type(1), Sync, Undo, Sync, Redo]),
        ),
        (
            "typed, the undo comes later",
            case(&[Type(1), Undo, Sync, Redo]),
        ),
        (
            "undo, typed before it comes",
            case(&[Undo, Type(1), Sync, Redo]),
        ),
        (
            "undo and redo, typed before both come",
            case(&[Undo, Redo, Type(1), Sync]),
        ),
        ("undo, typed, redo", case(&[Undo, Type(1), Redo, Sync])),
        (
            "typed after the redo",
            case(&[Undo, Sync, Redo, Sync, Type(1)]),
        ),
    ]
}

fn cases() -> impl Strategy<Value = Case> {
    let events = || {
        let event = prop_oneof![2 => (0..9usize).prop_map(Event::Type), 1 => Just(Event::Sync)];
        prop::collection::vec(event, 0..3)
    };
    (
        "[a-m]{2,8}",
        any::<prop::sample::Index>(),
        events(),
        events(),
        events(),
    )
        .prop_map(|(text, at, before, between, after)| Case {
            split_at: 1 + at.index(text.len() - 1),
            text,
            events: [before, vec![Event::Undo], between, vec![Event::Redo], after].concat(),
        })
}

/// Runs `body` with two devices that sync.
fn on_two_devices(
    loro: bool,
    body: impl FnOnce(&dyn Fn(&Case) -> Result<&'static str, TestCaseError>),
) {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let devices = runtime.block_on(Devices::start(runtime.clone(), loro));
    body(&|case| runtime.block_on(devices.run(case)));
}

fn fixed_cases(loro: bool) {
    on_two_devices(loro, |run| {
        let mut red = Vec::new();
        for (name, case) in examples() {
            match run(&case) {
                Ok(met) => println!("CASE loro={loro} {name}: {met}"),
                Err(e) => red.push(format!("{name}: {e:#}")),
            }
        }
        assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
    });
}

/// The part number `part` of the drawn cases. With a fixed seed too, each part
/// draws cases of its own.
fn drawn_cases(loro: bool, part: usize) {
    on_two_devices(loro, |run| {
        let met = std::cell::RefCell::new(HashMap::new());
        let mut runner = TestRunner::new(ProptestConfig {
            cases: 32,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        for _ in 0..part {
            runner.new_rng();
        }
        let result = runner.run(&cases(), |case| {
            *met.borrow_mut().entry(run(&case)?).or_insert(0) += 1;
            Ok(())
        });
        println!("DRAWN loro={loro} part {part} {:?}", met.borrow());
        result.unwrap_or_else(|e| panic!("{e}"));
    });
}

#[test]
fn a_split_redone_on_two_devices_gives_the_line_once_fixed_loro() {
    fixed_cases(true);
}

#[test]
fn a_split_redone_on_two_devices_gives_the_line_once_drawn_0_loro() {
    drawn_cases(true, 0);
}

#[test]
fn a_split_redone_on_two_devices_gives_the_line_once_drawn_1_loro() {
    drawn_cases(true, 1);
}

#[test]
fn a_split_redone_on_two_devices_gives_the_line_once_fixed_sqlonly() {
    fixed_cases(false);
}

#[test]
fn a_split_redone_on_two_devices_gives_the_line_once_drawn_0_sqlonly() {
    drawn_cases(false, 0);
}

#[test]
fn a_split_redone_on_two_devices_gives_the_line_once_drawn_1_sqlonly() {
    drawn_cases(false, 1);
}
