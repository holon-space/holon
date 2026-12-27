//! Another writer appends code blocks, images and headlines to a page, and the
//! file sync puts and moves lines there.
//!
//! What no other test assures: the store gives the lines of a page in an order
//! that an org file can show, and a line that goes to a place of this order is
//! seen at that place.

use std::sync::Arc;

use holon_api::BlockEdges;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_file_sync::format::Format;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::FileKey;
use holon_file_sync_ports::adapters::org::OrgFormat;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_loro::TREE_NAME;
use holon_loro::WriteOrigin;
use holon_loro::loro_backend::NewBlockWithProperties;
use holon_loro::loro_backend::write_new_node;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

use super::setup::Device;
use super::setup::RecordingSql;
use super::setup::Seen;
use super::setup::open;
use super::setup::runtime;
use super::setup::seed;
use super::setup::uri;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Act {
    /// The other writer makes a line behind all others of its parent.
    Appended,
    Put,
    /// The sync moves a line below the same parent.
    Moved,
}

/// In the order in which a parse of the file gives them.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
enum Kind {
    Code,
    Image,
    Headline,
    Table,
}

impl Kind {
    fn rank(self) -> u8 {
        match self {
            Kind::Code => 0,
            Kind::Image => 1,
            Kind::Headline | Kind::Table => 2,
        }
    }
}

#[derive(Clone, Debug)]
struct Step {
    act: Act,
    kind: Kind,
    /// Its id is one that a file does not show.
    no_id: bool,
    parent: Index,
    at: Index,
    which: Index,
}

fn step() -> impl Strategy<Value = Step> {
    let act = prop_oneof![
        3 => Just(Act::Appended),
        2 => Just(Act::Put),
        1 => Just(Act::Moved),
    ];
    let kind = prop_oneof![
        Just(Kind::Code),
        Just(Kind::Image),
        Just(Kind::Headline),
        Just(Kind::Table),
    ];
    (
        act,
        kind,
        any::<bool>(),
        any::<Index>(),
        any::<Index>(),
        any::<Index>(),
    )
        .prop_map(|(act, kind, no_id, parent, at, which)| Step {
            act,
            kind,
            no_id,
            parent,
            at,
            which,
        })
}

/// A line of the model and the lines below it in the order of a file.
#[derive(Clone, Debug)]
struct Line {
    id: String,
    kind: Kind,
    kids: Vec<Line>,
}

fn headline(line: &mut Line, n: &mut usize, act: &mut dyn FnMut(&mut Line)) {
    if *n == 0 {
        act(line);
    }
    *n = n.wrapping_sub(1);
    for kid in line.kids.iter_mut().filter(|kid| kid.kind.rank() == 2) {
        headline(kid, n, act);
    }
}

fn headlines(line: &Line) -> usize {
    1 + (line.kids.iter().filter(|kid| kid.kind.rank() == 2))
        .map(headlines)
        .sum::<usize>()
}

fn ids(line: &Line, out: &mut Vec<(String, Option<String>, String)>) {
    let mut after = None;
    for kid in &line.kids {
        out.push((
            line.id.clone(),
            after.replace(kid.id.clone()),
            kid.id.clone(),
        ));
        ids(kid, out);
    }
}

fn block(id: &str, parent: &str, kind: Kind) -> Block {
    let word = format!("w{}", id.replace("::", "-"));
    match kind {
        Kind::Code => Block::new_source(uri(id), uri(parent), "python", word),
        Kind::Image => Block::new_image(uri(id), uri(parent), format!("{word}.png")),
        Kind::Headline => Block::new_text(uri(id), uri(parent), word),
        Kind::Table => Block::new_text(uri(id), uri(parent), format!("{word}\n| a | b |")),
    }
}

/// The id that a parse gives to a line of `parent` without an id.
fn id_of_no_file(taken: &[(String, Option<String>, String)], parent: &str, kind: Kind) -> String {
    let name = if kind == Kind::Code { "src" } else { "img" };
    (0..)
        .map(|n| format!("{parent}::{name}::{n}"))
        .find(|id| taken.iter().all(|(_, _, other)| other != id))
        .expect("a free id")
}

async fn seen(device: &Device<LoroStore>) -> Vec<StoredBlock> {
    let wants = Wants {
        pages: vec![uri("page")],
        ..Wants::default()
    };
    let view = device.store.view(&wants).await.expect("a look");
    match view.pages.into_iter().next() {
        Some(PageView::Loaded { blocks, .. }) => blocks,
        other => panic!("the page is {other:?}"),
    }
}

async fn run(steps: &[Step]) {
    let dir = tempfile::tempdir().expect("a folder");
    let device = open(
        dir.path(),
        &Arc::new(RecordingSql::default()),
        &mut Seen::default(),
        |documents, shares, rows| {
            let clock = Arc::new(holon_api::SystemClock);
            LoroStore::new(documents.clone(), shares.clone(), rows, clock)
        },
    );
    let global = device.global().await;
    seed(&global, &[("page".into(), None, "page".into(), true)]);
    let mut page = Line {
        id: "page".into(),
        kind: Kind::Headline,
        kids: Vec::new(),
    };
    for (n, step) in steps.iter().enumerate() {
        let mut parent = step.parent.index(headlines(&page));
        let mut write = None;
        let mut taken = Vec::new();
        ids(&page, &mut taken);
        headline(&mut page, &mut parent, &mut |line| {
            let is_move = step.act == Act::Moved && !line.kids.is_empty();
            let kid = if is_move {
                line.kids.remove(step.which.index(line.kids.len()))
            } else {
                Line {
                    id: if step.no_id && step.kind.rank() < 2 {
                        id_of_no_file(&taken, &line.id, step.kind)
                    } else {
                        format!("l{n}")
                    },
                    kind: step.kind,
                    kids: Vec::new(),
                }
            };
            let below = |rank| line.kids.iter().filter(|k| k.kind.rank() < rank).count();
            let rank = kid.kind.rank();
            let (from, to) = (below(rank), below(rank + 1));
            let at = match step.act {
                Act::Appended => to,
                Act::Put | Act::Moved => from + step.at.index(to - from + 1),
            };
            let place = Place {
                parent: uri(&line.id),
                after: at.checked_sub(1).map(|before| uri(&line.kids[before].id)),
            };
            let made = block(&kid.id, &line.id, kid.kind);
            line.kids.insert(at, kid);
            write = Some(if is_move {
                BlockWrite::Move {
                    block: made.id,
                    place,
                }
            } else {
                BlockWrite::Create {
                    block: Box::new(StoredBlock { block: made, place }),
                    moved_from: None,
                }
            });
        });
        match (step.act, write.expect("a headline was found")) {
            (Act::Appended, BlockWrite::Create { block, .. }) => {
                let block = block.block;
                let request = NewBlockWithProperties {
                    parent_id: block.parent_id.clone(),
                    id: block.id.clone(),
                    content: block.to_block_content(),
                    properties: Default::default(),
                    edges: BlockEdges::of(&block),
                };
                global
                    .with_write(WriteOrigin::BlockOps, |txn| {
                        let tree = txn.get_tree(TREE_NAME);
                        write_new_node(txn, &tree, &request, 1).map(drop)
                    })
                    .expect("the other writer");
            }
            (_, write) => {
                let change = StoreChange {
                    doc: StoreDoc::Global,
                    expects: Vec::new(),
                    writes: vec![write],
                };
                let applied = device.store.apply(change).await.expect("a write");
                assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
            }
        }
        let blocks = seen(&device).await;
        let mut want = Vec::new();
        ids(&page, &mut want);
        let bare = |id: &EntityUri| id.id().to_string();
        let got: Vec<_> = (blocks[1..].iter())
            .map(|b| {
                let Place { parent, after } = &b.place;
                (bare(parent), after.as_ref().map(bare), bare(&b.block.id))
            })
            .collect();
        assert_eq!(got, want, "the lines of the store after {step:?}");

        let file = FileKey::parse("page.org").expect("a path");
        let format = OrgFormat::default();
        let text = format.render(&file, &blocks).expect("a page").text;
        let shown = format.parse(&file, &text).expect("a page").blocks;
        let words = |blocks: &[StoredBlock]| -> Vec<String> {
            let word = |b: &StoredBlock| b.block.content.trim().to_string();
            blocks[1..].iter().map(word).collect()
        };
        assert_eq!(words(&shown), words(&blocks), "the file is {text}");
    }
}

#[test]
fn the_lines_of_the_store_stand_in_the_order_of_a_file() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: 128,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&prop::collection::vec(step(), 1..12), |steps| {
            rt.block_on(run(&steps));
            Ok(())
        })
        .unwrap();
}
