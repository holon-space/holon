//! A block moves away and back while the write-back reads the sibling list of
//! a parent that just became a page, and then gets a new text. The projection
//! reports all of this as one change, so the only event states the parent that
//! the block had before. The block's subtree must still end in the new page.
//!
//! The mirror is built as the write-back builds it, over the app's own block
//! feed and sibling order; only `children` is wrapped, to place the moves
//! around the one read. The drawn form of this property is `prop_convergence`
//! of `home_by`; these fixed cases assure that the real feed and the real
//! stores send what it draws.
//!
//! @pbt kind harness
//! @pbt covers home-mirror-after-an-undone-move — every block of the app's
//! feed is mirrored in the document that owns it after a move undone before
//! its event, with the Loro store and without it

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::live_data::BlockFeed;
use holon_api::live_data::home_by::HomeByProgress;
use holon_api::live_data::home_by::Homed;
use holon_api::live_data::home_by::HomedDiff;
use holon_api::live_data::home_by::Stated;
use holon_core::block_ordering::BlockOrdering;
use holon_core::traits::Result as OrderingResult;
use holon_filesystem::sync_ports::BlockReader;
use holon_integration_tests::TestEnvironment;
use holon_orgmode::home_authority::BlockHomeAuthority;
use holon_orgmode::home_authority::DocHome;

/// Wide enough that the projection reports the moves and the edit as one
/// change.
const LAG_MS: &str = "1000";

const VAULT_FILE: &str = "#+TITLE: undone
#+ID: undone
* Parent
:PROPERTIES:
:ID: undone-parent
:END:
** Near
:PROPERTIES:
:ID: undone-near
:END:
** Moved
:PROPERTIES:
:ID: undone-moved
:END:
*** Child
:PROPERTIES:
:ID: undone-child
:END:
* Last
:PROPERTIES:
:ID: undone-last
:END:
";

fn block(id: &str) -> EntityUri {
    EntityUri::block(id)
}

/// The app's sibling order. Once armed, the next read of the parent's
/// children sees `undone-moved` under `undone-last`.
struct MovesAroundARead {
    app: Arc<dyn BlockOrdering>,
    armed: AtomicBool,
    undone: AtomicBool,
}

#[async_trait]
impl BlockOrdering for MovesAroundARead {
    async fn children(&self, parent: &EntityUri) -> OrderingResult<Vec<EntityUri>> {
        let moves = *parent == block("undone-parent") && self.armed.swap(false, Ordering::SeqCst);
        if !moves {
            return self.app.children(parent).await;
        }
        let moved = block("undone-moved");
        self.app.place(&moved, &block("undone-last"), None).await?;
        let children = self.app.children(parent).await?;
        assert!(!children.contains(&moved), "the read must see the move");
        self.app
            .place(&moved, parent, Some(&block("undone-near")))
            .await?;
        self.undone.store(true, Ordering::SeqCst);
        Ok(children)
    }
    async fn place(
        &self,
        _: &EntityUri,
        _: &EntityUri,
        _: Option<&EntityUri>,
    ) -> OrderingResult<()> {
        unreachable!("the mirror only reads")
    }
    async fn prev_sibling(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unreachable!("the mirror reads whole sibling lists")
    }
    async fn next_sibling(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unreachable!("the mirror reads whole sibling lists")
    }
    async fn first_child(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unreachable!("the mirror reads whole sibling lists")
    }
    async fn last_child(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unreachable!("the mirror reads whole sibling lists")
    }
    async fn update_in_tree(&self, _: holon_api::StorageEntity) -> OrderingResult<()> {
        unreachable!("the mirror only reads")
    }
    async fn delete_in_tree(&self, _: holon_api::StorageEntity) -> OrderingResult<()> {
        unreachable!("the mirror only reads")
    }
}

fn params<const N: usize>(pairs: [(&str, &str); N]) -> HashMap<String, Value> {
    pairs
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
        .into()
}

type Mirror = Arc<Mutex<BTreeMap<String, DocHome>>>;

fn fold(mirror: &Mirror, diff: HomedDiff<DocHome, holon_api::block::Block>) {
    let mut mirror = mirror.lock().unwrap();
    match diff {
        HomedDiff::Upsert { doc, key, .. } => {
            mirror.insert(key, doc);
        }
        HomedDiff::Remove { doc, key } => {
            assert_eq!(
                mirror.remove(&key),
                Some(doc),
                "{key} leaves its own document"
            );
        }
    }
}

fn the_subtree_ends_in_the_new_page(loro: bool) {
    // SAFETY: single-threaded test entry, before any engine, runtime or
    // projector task exists; nextest gives each test its own process.
    unsafe { std::env::set_var("HOLON_TEST_PROJECTOR_LAG_MS", LAG_MS) };
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime"),
    );
    rt.block_on(async {
        let mut app = TestEnvironment::new(rt.clone()).expect("TestEnvironment::new");
        app.write_org_file("undone.org", VAULT_FILE)
            .await
            .expect("write the vault file");
        app.set_enable_loro(loro);
        app.start_app(true).await.expect("start_app");
        app.settle().await;

        let injector = app.injector().expect("injector");
        let order = Arc::new(MovesAroundARead {
            app: injector.resolve_async::<dyn BlockOrdering>().await,
            armed: AtomicBool::new(false),
            undone: AtomicBool::new(false),
        });
        let reader = injector.resolve_async::<dyn BlockReader>().await;
        let feed = injector.resolve_async::<BlockFeed>().await;
        let progress = Arc::new(HomeByProgress::default());
        let mirror = Mirror::default();
        let mut homed = Box::pin(feed.0.home_by_with_progress(
            Arc::new(BlockHomeAuthority::new(reader, order.clone())),
            |block| {
                Stated {
                    parent: (block.parent_id != EntityUri::no_parent())
                        .then(|| block.parent_id.as_str().to_string()),
                    is_page: block.is_page(),
                }
            },
            progress.clone(),
        ));
        let folded = mirror.clone();
        let folding = tokio::spawn(async move {
            while let Some(item) = homed.next().await {
                if let Homed::Burst(diffs) = item.expect("the mirror holds no error") {
                    diffs.into_iter().for_each(|diff| fold(&folded, diff));
                }
            }
        });
        let mirrored = || {
            let mirror = mirror.lock().unwrap();
            ["parent", "near", "moved", "child", "last"].map(|id| {
                let id = block(&format!("undone-{id}"));
                (id.to_string(), mirror.get(id.as_str()).cloned())
            })
        };
        // The feed and the mirror each take a turn after the projection.
        let at_rest = async |expected: &[(String, Option<DocHome>); 5]| {
            app.settle().await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while (progress.is_folding() || mirrored() != *expected)
                && tokio::time::Instant::now() < deadline
            {
                assert!(!folding.is_finished(), "the mirror stopped");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            mirrored()
        };
        let homes = |docs: [&str; 5]| {
            let ids = ["parent", "near", "moved", "child", "last"];
            std::array::from_fn(|i| {
                (
                    block(&format!("undone-{}", ids[i])).to_string(),
                    Some(DocHome::Resolved(block(docs[i]))),
                )
            })
        };
        let before = homes(["undone"; 5]);
        assert_eq!(at_rest(&before).await, before);

        order.armed.store(true, Ordering::SeqCst);
        app.execute_operation(
            "block",
            "add_tag",
            params([("id", "block:undone-parent"), ("tag", "Page")]),
        )
        .await
        .expect("add_tag");
        tokio::time::timeout(Duration::from_secs(30), async {
            while !order.undone.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a read meets the moves");
        app.execute_operation(
            "block",
            "set_field",
            params([
                ("id", "block:undone-moved"),
                ("field", "content"),
                ("value", "Moved and back"),
            ]),
        )
        .await
        .expect("set_field");
        let new = "undone-parent";
        let after = homes([new, new, new, new, "undone"]);
        assert_eq!(at_rest(&after).await, after);
        folding.abort();
        app.stop_app().await.expect("stop_app");
    });
}

#[test]
fn an_undone_move_leaves_the_subtree_in_the_new_page_loro() {
    the_subtree_ends_in_the_new_page(true);
}

#[test]
fn an_undone_move_leaves_the_subtree_in_the_new_page_sqlonly() {
    the_subtree_ends_in_the_new_page(false);
}
