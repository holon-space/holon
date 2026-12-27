//! Two real devices share a page with pages below it, and the file sync of one
//! of them takes the page away because its file is gone. The other device keeps
//! each letter, whoever shared the page.
//!
//! What no other test assures: a page that a missing file takes away never goes
//! from the text that others have too.

use std::collections::BTreeMap;
use std::time::Duration;

use holon_api::Secret;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::WantedLine;
use holon_file_sync::store_port::Wants;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_loro::loro_share_backend::SubtreeShareOperations;
use holon_loro::shared_tree::SharedTreeId;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use tempfile::TempDir;

use super::setup::Device;
use super::setup::RecordingSql;
use super::setup::Seen;
use super::setup::open;
use super::setup::runtime;
use super::setup::seed;
use super::setup::uri;
use super::setup::word;

type Dev = Device<LoroStore>;
/// The blocks of each page.
type Text = BTreeMap<String, Vec<StoredBlock>>;

#[derive(Clone, Debug)]
struct Case {
    /// The device whose file goes made the share.
    own: bool,
    /// A line with all below it is shared, not a page: it has a page of its
    /// own on each device.
    section: bool,
    lines: usize,
    below: usize,
    /// The jobs of the pages below run before the one of the top page.
    below_first: bool,
    /// The store decides under its lock.
    under_lock: bool,
    /// The page above holds nothing else and goes with it, as the page of a
    /// folder without a file does.
    folder: bool,
    /// The program is killed after the page went.
    killed: bool,
}

fn open_dir(dir: &TempDir) -> Dev {
    open(
        dir.path(),
        &std::sync::Arc::new(RecordingSql::default()),
        &mut Seen::default(),
        |documents, shares, rows| {
            LoroStore::new(
                documents.clone(),
                shares.clone(),
                rows,
                std::sync::Arc::new(holon_api::SystemClock),
            )
        },
    )
}

async fn view(device: &Dev, pages: &[String], known: Option<StoreVersion>) -> StoreView {
    let wants = Wants {
        pages: pages.iter().map(|p| uri(p)).collect(),
        lines: vec![WantedLine {
            line: uri("l0"),
            in_base: true,
        }],
        known,
    };
    device.store.view(&wants).await.unwrap()
}

/// The one page directly below `above`.
async fn page_below(device: &Dev, above: &str) -> String {
    let seen = view(device, &[above.to_string()], None).await;
    let Some(PageView::Loaded { below, .. }) = seen.pages.first() else {
        panic!("{above} is {:?}", seen.pages);
    };
    let [page] = &below[..] else {
        panic!("{above} has {below:?}");
    };
    page.page.id().to_string()
}

async fn text(device: &Dev, pages: &[String]) -> Text {
    let seen = view(device, pages, None).await.pages;
    pages
        .iter()
        .zip(seen)
        .map(|(page, seen)| match seen {
            PageView::Loaded { blocks, .. } => (page.clone(), blocks),
            other => panic!("{page} is {other:?}"),
        })
        .collect()
}

/// As the core takes a page away: the pages below it take its place.
async fn removal(device: &Dev, page: &str) -> StoreChange {
    let seen = view(device, &[page.to_string()], None).await;
    let Some(PageView::Loaded {
        doc, blocks, below, ..
    }) = seen.pages.into_iter().next()
    else {
        panic!("{page} is there");
    };
    let mut after = uri(page);
    let mut writes = Vec::new();
    for b in &below {
        writes.push(BlockWrite::Move {
            block: b.page.clone(),
            place: Place {
                parent: blocks[0].place.parent.clone(),
                after: Some(std::mem::replace(&mut after, b.page.clone())),
            },
        });
    }
    writes.push(BlockWrite::Delete(uri(page)));
    StoreChange {
        doc: doc.clone(),
        expects: vec![(
            doc,
            Expect::Subtree {
                blocks,
                pages: below,
            },
        )],
        writes,
    }
}

/// The page `above` goes in the change that takes its only page away.
async fn with_folder(device: &Dev, mut change: StoreChange, above: &str) -> StoreChange {
    let seen = view(device, &[above.to_string()], None).await;
    let Some(PageView::Loaded {
        doc, blocks, below, ..
    }) = seen.pages.into_iter().next()
    else {
        panic!("{above} is there");
    };
    change.writes.push(BlockWrite::Delete(uri(above)));
    let whole = Expect::Subtree {
        blocks,
        pages: below,
    };
    change.expects.push((doc, whole));
    change
}

async fn apply(device: &Dev, change: StoreChange, under_lock: bool) -> Applied {
    if !under_lock {
        return device.store.apply(change).await.unwrap();
    }
    let wants = Wants {
        pages: vec![],
        lines: vec![],
        known: None,
    };
    let decided = device
        .store
        .apply_decided(&wants, Box::new(move |_| Some(change)))
        .await;
    decided.unwrap().expect("the store decided")
}

/// What the device that lost the file still sends reaches the other one.
async fn send(from: &Dev, share: &str) {
    if from.backend.shared_doc(share).is_some() {
        let id = SharedTreeId::try_from(share.to_string()).unwrap();
        assert_eq!(from.backend.sync_with_peers(&id).await.unwrap(), 1);
    }
}

async fn page_goes(case: &Case) {
    let dirs = [TempDir::new().unwrap(), TempDir::new().unwrap()];
    let owner = open_dir(&dirs[0]);
    let mut nodes = vec![
        ("home".to_string(), None, word("home"), true),
        (
            "top".to_string(),
            Some("home".to_string()),
            word("top"),
            !case.section,
        ),
    ];
    for i in 0..case.lines {
        let id = format!("l{i}");
        nodes.push((id.clone(), Some("top".to_string()), word(&id), false));
    }
    let mut pages = Vec::new();
    for i in 0..case.below {
        let (id, line) = (format!("s{i}"), format!("m{i}"));
        nodes.push((id.clone(), Some("top".to_string()), word(&id), true));
        nodes.push((line.clone(), Some(id.clone()), word(&line), false));
        pages.push(id);
    }
    seed(&*owner.global().await, &nodes);
    let (share, ticket) = owner.share_page("top").await;
    owner.settle().await;
    let guest = open_dir(&dirs[1]);
    let home = ("home-b".to_string(), None, word("home-b"), true);
    seed(&*guest.global().await, &[home]);
    guest
        .backend
        .accept_shared_subtree(&uri("home-b").to_string(), Secret::new(ticket.clone()))
        .await
        .unwrap();
    guest.settle().await;
    tokio::time::timeout(Duration::from_secs(60), async {
        while owner.backend.known_peers_for_test(&share).await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("hang guard: the owner learns the guest");

    let (mut loses, keeps, dir, above, other) = if case.own {
        (owner, guest, &dirs[0], "home", "home-b")
    } else {
        (guest, owner, &dirs[1], "home-b", "home")
    };
    let top = page_below(&loses, above).await;
    let mut kept = pages.clone();
    kept.insert(0, page_below(&keeps, other).await);
    pages.insert(0, top.clone());
    let before = text(&keeps, &kept).await;
    let known = view(&loses, &pages[..1], None).await.version;
    if case.below_first {
        for page in &pages[1..] {
            let refused = apply(&loses, removal(&loses, page).await, case.under_lock).await;
            assert_eq!(
                refused,
                Applied::Never(StoreRefusal::SharedPage {
                    page: uri(page),
                    top: uri(&pages[0]),
                }),
                "{case:?}"
            );
        }
        send(&loses, &share).await;
        assert_eq!(text(&keeps, &kept).await, before, "{case:?}");
    }
    let mut change = removal(&loses, &top).await;
    if case.folder {
        change = with_folder(&loses, change, above).await;
    }
    let mut older = change.clone();
    let (_, Expect::Subtree { blocks, .. }) = &mut older.expects[0] else {
        unreachable!("a removal expects its page");
    };
    blocks[0].block.content = "older".to_string();
    let stale = apply(&loses, older, case.under_lock).await;
    assert!(matches!(stale, Applied::Stale(_)), "{case:?}: {stale:?}");
    let doc = StoreDoc::Share(share.clone());
    let docs = loses.store.docs_now().await.unwrap();
    let told = docs.iter().find(|now| now.doc == doc).unwrap().no;
    let gone = apply(&loses, change.clone(), case.under_lock).await;
    let saved = loses.store.save(&doc).await;
    assert!(
        saved.as_ref().is_ok_and(|no| *no >= told),
        "{case:?}: a save of the share that left, {told:?}: {saved:?}"
    );
    send(&loses, &share).await;
    assert_eq!(text(&keeps, &kept).await, before, "{case:?}");
    assert!(matches!(gone, Applied::Done(_)), "{case:?}: {gone:?}");
    let again = apply(&loses, change, false).await;
    let missing = StoreRefusal::NoSuchDocument(StoreDoc::Share(share.clone()));
    assert_eq!(again, Applied::Never(missing), "{case:?}");
    if case.killed {
        loses.close_shares().await;
        loses.backend.kill_workers().await.unwrap();
        drop(loses);
        loses = open_dir(dir);
        loses.rehydrate().await;
    }
    for page in &pages {
        let seen = view(&loses, std::slice::from_ref(page), Some(known.clone())).await;
        assert_eq!(seen.pages[0], PageView::Absent, "{case:?}: {page}");
        assert!(!seen.older_than_known, "{case:?}: {page}");
        assert_eq!(seen.lines[&uri("l0")], LineNow::Deleted, "{case:?}");
    }
    let seen = view(&loses, &[above.to_string()], Some(known)).await;
    let folder_went = seen.pages[0] == PageView::Absent;
    assert_eq!(folder_went, case.folder, "{case:?}: {:?}", seen.pages);
    assert_eq!(text(&keeps, &kept).await, before, "{case:?}");
    if !case.own && !case.killed && !case.folder {
        let accepted = loses
            .backend
            .accept_shared_subtree(&uri(above).to_string(), Secret::new(ticket))
            .await;
        accepted.unwrap();
        loses.settle().await;
        let saved = loses.store.save(&doc).await.unwrap();
        assert!(saved >= told, "{case:?}: it is back, {told:?}: {saved:?}");
    }
    loses.close_shares().await;
    keeps.close_shares().await;
}

fn case() -> impl Strategy<Value = Case> {
    (
        any::<bool>(),
        any::<bool>(),
        1..4usize,
        0..3usize,
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(own, section, lines, below, below_first, under_lock, folder, killed)| Case {
                own,
                section,
                lines,
                below,
                below_first,
                under_lock,
                folder,
                killed,
            },
        )
}

#[test]
fn a_shared_page_whose_file_goes_stays_whole_on_the_other_device() {
    let rt = runtime();
    for (own, section) in [(false, false), (true, false), (false, true), (true, true)] {
        for (below, below_first, under_lock, folder, killed) in [
            (0, false, false, false, false),
            (0, false, true, true, true),
            (2, true, false, true, true),
            (2, false, true, false, false),
        ] {
            rt.block_on(page_goes(&Case {
                own,
                section,
                lines: 2,
                below,
                below_first,
                under_lock,
                folder,
                killed,
            }));
        }
    }
    let mut runner = TestRunner::new(Config {
        cases: 12,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&case(), |case| {
            rt.block_on(page_goes(&case));
            Ok(())
        })
        .unwrap();
}
