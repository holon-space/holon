//! A measurement, not a test: it prints how long the store port and the readers
//! of a shared document take, and asserts nothing about a time. Its numbers
//! mean something only in a release build.
//!
//! The port reads the blocks of the wanted pages. A wanted line that no
//! document holds makes it read every live node: the view after a deletion
//! shows that cost.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::WantedLine;
use holon_file_sync::store_port::Wants;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_loro::CONTENT_RAW;
use holon_loro::LoroDocument;
use holon_loro::TREE_NAME;
use holon_loro::WriteOrigin;
use holon_loro::mergeable_child::ensure_text;
use holon_loro::snapshot_blocks_from_doc;
use loro::ExportMode;
use tempfile::TempDir;

use super::setup::Device;
use super::setup::RecordingSql;
use super::setup::Seen;
use super::setup::open;
use super::setup::runtime;
use super::setup::seed;
use super::setup::uri;

const RUNS: usize = 5;
/// Each run in the largest document reads all of it several times.
const RUNS_IN_THE_LARGEST: usize = 3;
const BLOCKS_OF_ANOTHER_PAGE: usize = 100;

type Nodes = Vec<(String, Option<String>, String, bool)>;

fn page(lines: usize) -> String {
    format!("p{lines}")
}

fn line(lines: usize, i: usize) -> String {
    format!("p{lines}-{i}")
}

fn text(i: usize, change: usize) -> String {
    format!("the text of line {i} as it stands after change {change}")
}

fn add_page(nodes: &mut Nodes, parent: Option<String>, lines: usize) {
    nodes.push((page(lines), parent, page(lines), true));
    nodes.extend((0..lines).map(|i| (line(lines, i), Some(page(lines)), text(i, 0), false)));
}

fn print(name: &str, size: &str, mut times: Vec<Duration>) {
    times.sort();
    let ms = |t: Duration| t.as_secs_f64() * 1000.0;
    println!(
        "TIME {name} | {size} | middle {:.3} ms | largest {:.3} ms | runs {}",
        ms(times[times.len() / 2]),
        ms(times[times.len() - 1]),
        times.len()
    );
}

async fn timed<F: Future>(times: &mut Vec<Duration>, f: F) -> F::Output {
    let start = Instant::now();
    let out = f.await;
    times.push(start.elapsed());
    out
}

fn set_text(doc: &LoroDocument, id: &str, text: &str) {
    let node = doc
        .find_by_stable_id(id)
        .unwrap()
        .unwrap_or_else(|| panic!("the document holds {id}"));
    doc.with_write(WriteOrigin::BlockOps, |txn| {
        let meta = txn.doc().get_tree(TREE_NAME).get_meta(node)?;
        ensure_text(&meta, CONTENT_RAW)?
            .update(text, Default::default())
            .map_err(|e| anyhow::anyhow!("text difference of {id}: {e:?}"))
    })
    .unwrap();
}

// ---- the readers of a share ----

async fn readers_of_a_share(lines: usize) {
    let dir = TempDir::new().unwrap();
    let sql = Arc::new(RecordingSql::default());
    let device = open(dir.path(), &sql, &mut Seen::default(), |_, _, _| ());
    let home = "home".to_string();
    let mut nodes = vec![(home.clone(), None, home.clone(), true)];
    add_page(&mut nodes, Some(home), lines);
    seed(&*device.global().await, &nodes);
    let (shared_tree_id, _) = device.share_page(&page(lines)).await;
    device.settle().await;
    // A copy that no worker of the backend reads, so nothing else runs or
    // exports the change first.
    let copy = device.share(&shared_tree_id).fork_committed().unwrap();
    let share = LoroDocument::from_existing(Arc::new(copy), "copy of the share");
    device.close_shares().await;

    // Each timed read has a change of its own before it: an export of a
    // document without a new change can reuse the bytes of the last one.
    let mut changes = 0;
    let mut one_change = || {
        let before = share
            .with_read(|d| Ok((d.oplog_vv(), d.oplog_frontiers())))
            .unwrap();
        changes += 1;
        let i = changes % lines;
        set_text(&share, &line(lines, i), &text(i, changes));
        before
    };
    let (mut save, mut sync, mut projection) = (vec![], vec![], vec![]);
    for _ in 0..RUNS {
        one_change();
        timed(&mut save, async { share.export_snapshot().unwrap() }).await;

        let (vv, _) = one_change();
        timed(&mut sync, async {
            share
                .with_read(|d| Ok(d.export(ExportMode::updates(&vv))?))
                .unwrap()
        })
        .await;

        let (_, frontiers) = one_change();
        timed(&mut projection, async {
            share
                .with_read(|d| {
                    let before = d.fork_at(&frontiers)?;
                    Ok((
                        snapshot_blocks_from_doc(&before),
                        snapshot_blocks_from_doc(d),
                    ))
                })
                .unwrap()
        })
        .await;
    }
    let size = format!("{lines} lines in the share");
    print("save of a share", &size, save);
    print("sync export", &size, sync);
    print("projection", &size, projection);
}

// ---- the store port over the global document ----

struct Store {
    _dir: TempDir,
    device: Device<LoroStore>,
    /// When the port was between two writes of a batch.
    between_writes: Arc<Mutex<Vec<Instant>>>,
    blocks: usize,
    runs: usize,
}

impl Store {
    async fn set_up(pages: &[usize], other_blocks: usize, runs: usize) -> Self {
        let mut nodes = Nodes::new();
        for &lines in pages {
            add_page(&mut nodes, None, lines);
        }
        for p in 0..other_blocks / BLOCKS_OF_ANOTHER_PAGE {
            let other = format!("other{p}");
            nodes.push((other.clone(), None, other.clone(), true));
            nodes.extend((1..BLOCKS_OF_ANOTHER_PAGE).map(|i| {
                (
                    format!("{other}-{i}"),
                    Some(other.clone()),
                    text(i, 0),
                    false,
                )
            }));
        }

        let dir = TempDir::new().unwrap();
        let between_writes = Arc::new(Mutex::new(Vec::new()));
        let marks = between_writes.clone();
        let device = open(
            dir.path(),
            &Arc::new(RecordingSql::default()),
            &mut Seen::default(),
            |documents, backend, rows| {
                LoroStore::new(
                    documents.clone(),
                    backend.clone(),
                    rows,
                    Arc::new(holon_api::SystemClock),
                )
                .with_hold(Arc::new(move |_| {
                    marks.lock().unwrap().push(Instant::now())
                }))
            },
        );
        seed(&*device.global().await, &nodes);
        let store = Self {
            _dir: dir,
            device,
            between_writes,
            blocks: nodes.len(),
            runs,
        };
        // Later saves append to a log beside this file.
        let mut first_save = vec![];
        timed(&mut first_save, store.save()).await;
        print(
            "first save, the whole document",
            &format!("{} blocks", store.blocks),
            first_save,
        );
        store
    }

    /// The call that the port makes to save the global document.
    async fn save(&self) {
        self.device.documents.read().await.save_all().await.unwrap();
    }

    async fn waited_save(&self, lines: usize) {
        let global = self.device.global().await;
        let mut save = vec![];
        for run in 1..=self.runs {
            set_text(&global, &line(lines, 0), &text(0, 1000 + run));
            timed(&mut save, self.save()).await;
        }
        let size = format!("one changed line in {} blocks", self.blocks);
        print("waited save", &size, save);
    }

    async fn store_change(&self, lines: usize) {
        let page = uri(&page(lines));
        let (mut view, mut apply) = (vec![], vec![]);
        let (mut read, mut write, mut commit) = (vec![], vec![], vec![]);
        for run in 1..=self.runs {
            let seen = timed(
                &mut view,
                self.device.store.view(&Wants {
                    pages: vec![page.clone()],
                    ..Wants::default()
                }),
            )
            .await
            .unwrap();
            let [PageView::Loaded { blocks, .. }] = seen.pages.as_slice() else {
                panic!("page {page} is not loaded: {seen:?}");
            };
            assert_eq!(blocks.len(), 1 + lines);
            let mut change = StoreChange {
                doc: StoreDoc::Global,
                expects: vec![],
                writes: vec![],
            };
            for (i, stored) in blocks[1..].iter().enumerate() {
                let block = &stored.block;
                change.expects.push((
                    StoreDoc::Global,
                    Expect::Field {
                        block: block.id.clone(),
                        field: BlockWriteField::Content,
                        value: Some(Value::String(block.content.clone())),
                    },
                ));
                change.writes.push(BlockWrite::SetField {
                    block: block.id.clone(),
                    field: BlockWriteField::Content,
                    value: Some(Value::String(text(i, run))),
                });
            }

            self.between_writes.lock().unwrap().clear();
            let start = Instant::now();
            let applied = self.device.store.apply(change).await.unwrap();
            let end = Instant::now();
            assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
            apply.push(end - start);
            let marks = self.between_writes.lock().unwrap();
            assert_eq!(marks.len(), lines - 1);
            if let (Some(&first), Some(&last)) = (marks.first(), marks.last()) {
                read.push(first - start);
                write.push(last - first);
                commit.push(end - last);
            }
        }
        let size = format!("page of {lines} lines in {} blocks", self.blocks);
        print("store change, view", &size, view);
        print("store change, apply", &size, apply);
        if lines > 1 {
            print("  apply: read, compare, first write", &size, read);
            print("  apply: the writes between", &size, write);
            print("  apply: last write, commit, save", &size, commit);
        }
    }
}

impl Store {
    /// A view of one page that wants one deleted line of another page.
    async fn view_after_a_deletion(&self, lines: usize) {
        let page = uri(&page(lines));
        let mut views = vec![];
        for run in 0..self.runs {
            let gone = uri(&format!("other{run}-1"));
            let wants = |known| Wants {
                pages: vec![page.clone()],
                lines: vec![WantedLine {
                    line: gone.clone(),
                    in_base: true,
                }],
                known,
            };
            let known = self.device.store.view(&wants(None)).await.unwrap().version;
            let applied = self
                .device
                .store
                .apply(StoreChange {
                    doc: StoreDoc::Global,
                    expects: vec![],
                    writes: vec![BlockWrite::Delete(gone.clone())],
                })
                .await
                .unwrap();
            assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
            let seen = timed(&mut views, self.device.store.view(&wants(Some(known))))
                .await
                .unwrap();
            assert_eq!(seen.lines[&gone], LineNow::Deleted, "{gone}");
        }
        let size = format!("page of {lines} lines in {} blocks", self.blocks);
        print("view with one deleted line", &size, views);
    }
}

#[test]
#[ignore = "a measurement: it prints times and asserts nothing about them"]
fn how_long_the_store_takes() {
    let pages = [1, 100, 2_000];
    runtime().block_on(async {
        for lines in [100, 2_000, 20_000] {
            readers_of_a_share(lines).await;
        }
        for lines in pages {
            let small = Store::set_up(&[lines], 0, RUNS).await;
            small.store_change(lines).await;
        }
        let small = Store::set_up(&[1], 1_000, RUNS).await;
        small.waited_save(1).await;
        let large = Store::set_up(&pages, 100_000, RUNS_IN_THE_LARGEST).await;
        large.waited_save(1).await;
        for lines in pages {
            large.store_change(lines).await;
        }
        let deleted = Store::set_up(&[100], 30_000, RUNS).await;
        deleted.view_after_a_deletion(100).await;
    });
}

/// Run it a second time with the planted fault `value-not-proved`: the
/// difference is the time of the proof.
#[test]
#[ignore = "a measurement: it prints times and asserts nothing about them"]
fn how_much_of_a_change_is_its_proof() {
    runtime().block_on(async {
        for lines in [1, 200, 2_000] {
            let (mut paste, mut fields, mut states) = (vec![], vec![], vec![]);
            for run in 0..RUNS {
                let store = Store::set_up(&[1], 0, 1).await;
                let page = uri(&page(1));
                let ids: Vec<EntityUri> = (0..lines).map(|i| uri(&format!("new{i}"))).collect();
                let creates = (0..lines).map(|i| {
                    let mut block = Block::new_text(ids[i].clone(), page.clone(), text(i, run));
                    for key in ["a", "b", "c"] {
                        block.set_property(key, Value::String("v".into()));
                    }
                    BlockWrite::Create {
                        block: Box::new(StoredBlock {
                            block,
                            place: Place {
                                parent: page.clone(),
                                after: i.checked_sub(1).map(|before| ids[before].clone()),
                            },
                        }),
                        moved_from: None,
                    }
                });
                let one_field = |name: &str| -> Vec<BlockWrite> {
                    let writes = ids.iter().map(|id| BlockWrite::SetField {
                        block: id.clone(),
                        field: BlockWriteField::parse(name).unwrap(),
                        value: Some(Value::String("DONE".into())),
                    });
                    writes.collect()
                };
                for (times, writes) in [
                    (&mut paste, creates.collect::<Vec<_>>()),
                    (&mut fields, one_field("a")),
                    (&mut states, one_field("task_state")),
                ] {
                    let change = StoreChange {
                        doc: StoreDoc::Global,
                        expects: vec![],
                        writes,
                    };
                    let applied = timed(times, store.device.store.apply(change)).await;
                    assert!(matches!(applied, Ok(Applied::Done(_))), "{applied:?}");
                }
            }
            print(
                "paste, 3 properties a line",
                &format!("{lines} lines"),
                paste,
            );
            print("one property a line", &format!("{lines} lines"), fields);
            print("a task state a line", &format!("{lines} lines"), states);
        }
    });
}
