//! A live share reaches disk at the first write-back settle after it: every
//! block is in exactly one org file, and a block share's container file equals
//! the store's render of the container. A restart over a store that holds a
//! share mount keeps org write-back running: after every boot, edits under the
//! mount and outside it reach their org files, wherever the share rehydration
//! falls in the boot order. When the share's document fails to load, edits
//! under the mount are refused, and edits outside it still reach disk.
//!
//! @pbt kind harness
//! @pbt covers share-live-container-write — a live share of a page or of a
//! block in a drawn page shape (siblings, nesting under a block, subtree depth
//! and fan), then an optional edit of a subtree block: each block in exactly
//! one org file, and the container file equal to the store's render
//! @pbt covers share-mount-boot-writeback — restarts over a store with a share
//! mount, the share rehydration released at a generated point of the boot,
//! then edits under and outside the mount: every org file equals the store's
//! render, the text of every accepted edit is a line of some org file, and
//! org-writeback never gives up
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone draws SharePage
//! only through SutTwoInstance, and Reboot is off by default and replaces the
//! whole CapMap, so it cannot draw a boot over a store with a mount

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use holon_api::EntityUri;
use holon_conditions::ConditionBus;
use holon_conditions::condition_bus::ConditionKind;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::NextBoot;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_integration_tests::pbt::known_reds::KnownReds;
use holon_integration_tests::pbt::known_reds::Sample;
use holon_integration_tests::pbt::known_reds::draw_sample;
use holon_integration_tests::polling::Probe;
use holon_integration_tests::polling::bus_wake;
use holon_integration_tests::polling::wait_woken;
use holon_loro::share_identity::IdentitySlot;
use holon_loro::shared_snapshot_store::SharedSnapshotStore;
use holon_loro_wiring::ShareRehydrationHold;
use proptest::prelude::*;

use super::share_boot_fixtures::PageEdit;
use super::share_boot_fixtures::PageShape;
use super::share_boot_fixtures::ReleasePoint;
use super::share_boot_fixtures::ShareTarget;
use super::share_boot_fixtures::any_page_edit;
use super::share_boot_fixtures::any_page_shape;
use super::share_boot_fixtures::any_release_point;
use super::share_boot_fixtures::any_share_target;
use super::share_boot_fixtures::block_id;
use super::share_boot_fixtures::child_id;
use super::share_boot_fixtures::files_match_store;
use super::share_boot_fixtures::nested_page_file;
use super::share_boot_fixtures::page_id;
use super::share_boot_fixtures::share_id;
use super::share_boot_fixtures::text_on_disk;

const PAGES: usize = 3;
const BOOT_MILLIS: i64 = 1_790_000_000_000;
/// Only detects a hang of an event wait.
const HANG: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
struct Boot {
    release: ReleasePoint,
    /// The share's snapshot is corrupted before this boot, so its load fails
    /// in this boot and every later one.
    fail_load: bool,
    /// Edits after this boot. The first is under the mount, the second
    /// outside it; the rest are drawn over every page.
    edits: Vec<PageEdit>,
}

/// A content edit right after the live share settled.
#[derive(Clone, Copy, Debug)]
enum LiveEdit {
    /// The shared block itself.
    Root,
    /// The shared block's first child.
    Child,
}

#[derive(Clone, Debug)]
struct Case {
    shared: usize,
    target: ShareTarget,
    /// The shape of the shared page; every other page is [`PageShape::nested`].
    shape: PageShape,
    live_edit: Option<LiveEdit>,
    boots: Vec<Boot>,
}

fn any_boot(shared: usize) -> impl Strategy<Value = Boot> {
    (
        any_release_point(),
        prop::bool::weighted(0.25),
        any::<bool>(),
        1..PAGES,
        any::<bool>(),
        prop::collection::vec(any_page_edit(PAGES), 0..3),
    )
        .prop_map(
            move |(release, fail_load, under_child, step, outside_child, rest)| {
                let outside = (shared + step) % PAGES;
                let pick = |page, child| {
                    if child {
                        PageEdit::Child { page }
                    } else {
                        PageEdit::Content { page }
                    }
                };
                let mut edits = vec![pick(shared, under_child), pick(outside, outside_child)];
                edits.extend(rest);
                Boot {
                    release,
                    fail_load,
                    edits,
                }
            },
        )
}

fn any_live_edit() -> impl Strategy<Value = Option<LiveEdit>> {
    prop_oneof![
        Just(None),
        Just(Some(LiveEdit::Root)),
        Just(Some(LiveEdit::Child)),
    ]
}

fn any_case() -> impl Strategy<Value = Case> {
    (
        0..PAGES,
        any_share_target(),
        any_page_shape(),
        any_live_edit(),
    )
        .prop_flat_map(|(shared, target, shape, live_edit)| {
            prop::collection::vec(any_boot(shared), 1..=2).prop_map(move |boots| Case {
                shared,
                target,
                shape: shape.clone(),
                live_edit,
                boots,
            })
        })
}

/// One case per release point and share target, the outcome-gated block
/// share (the device's shape) first, then a failed load of each target.
fn static_cases() -> Vec<Case> {
    let case = |target, release, fail_load| Case {
        shared: 0,
        target,
        shape: PageShape::nested(),
        live_edit: None,
        boots: vec![Boot {
            release,
            fail_load,
            edits: vec![PageEdit::Content { page: 0 }, PageEdit::Content { page: 1 }],
        }],
    };
    let second_boot = Boot {
        release: ReleasePoint::AtOnce,
        fail_load: false,
        edits: vec![PageEdit::Content { page: 0 }, PageEdit::Content { page: 1 }],
    };
    vec![
        // The device's live share: a page whose only block holds two children.
        Case {
            shape: PageShape {
                fan: 2,
                ..PageShape::nested()
            },
            ..case(ShareTarget::Block, ReleasePoint::AtOnce, false)
        },
        case(
            ShareTarget::Block,
            ReleasePoint::AfterWritebackOutcome,
            false,
        ),
        case(
            ShareTarget::Page,
            ReleasePoint::AfterWritebackOutcome,
            false,
        ),
        case(ShareTarget::Block, ReleasePoint::AtOnce, false),
        case(ShareTarget::Page, ReleasePoint::AtOnce, false),
        case(ShareTarget::Block, ReleasePoint::AtOnce, true),
        case(ShareTarget::Page, ReleasePoint::AtOnce, true),
        // From the 2nd boot on, a block share's container file is a
        // registered mount file at scan time.
        Case {
            boots: vec![second_boot.clone(), second_boot.clone()],
            ..case(ShareTarget::Block, ReleasePoint::AtOnce, false)
        },
        // A block share whose load fails, booted twice: the 2nd boot still
        // refuses edits under the mount.
        Case {
            shared: 1,
            shape: PageShape {
                before: 0,
                after: 1,
                under_block: false,
                depth: 2,
                fan: 1,
            },
            live_edit: Some(LiveEdit::Child),
            boots: vec![
                Boot {
                    edits: vec![PageEdit::Content { page: 1 }, PageEdit::Content { page: 2 }],
                    fail_load: true,
                    ..second_boot.clone()
                },
                Boot {
                    edits: vec![PageEdit::Content { page: 1 }, PageEdit::Content { page: 2 }],
                    ..second_boot
                },
            ],
            ..case(ShareTarget::Block, ReleasePoint::AtOnce, false)
        },
    ]
}

macro_rules! check {
    ($cond:expr, $($fmt:tt)+) => {
        if !$cond {
            return Err(format!($($fmt)+));
        }
    };
}

fn injector(env: &TestEnvironment) -> &fluxdi::Injector {
    env.injector().expect("a started session has an injector")
}

/// The detail of the condition that discloses the failed share load.
fn load_failure_disclosed(bus: &ConditionBus) -> Option<String> {
    bus.current().into_iter().find_map(|c| match c.reason {
        ConditionKind::RehydrationFailed(detail)
            if c.subject.starts_with("block:") && detail.contains(" mounted at block:") =>
        {
            Some(detail)
        }
        _ => None,
    })
}

/// Make every share snapshot unreadable, as a torn or foreign file would be.
fn corrupt_share_snapshots(snapshots: &SharedSnapshotStore) -> Result<(), String> {
    let ids = snapshots
        .list_snapshots()
        .map_err(|e| format!("list share snapshots: {e:#}"))?;
    check!(
        !ids.is_empty(),
        "no share snapshot to corrupt in {}",
        snapshots.shares_dir().display()
    );
    for id in ids {
        let path = snapshots.shares_dir().join(format!("{id}.loro"));
        std::fs::write(&path, b"not a loro snapshot")
            .map_err(|e| format!("corrupt {}: {e}", path.display()))?;
    }
    Ok(())
}

fn writeback_gave_up(bus: &ConditionBus) -> Option<String> {
    bus.current().into_iter().find_map(|c| match c.reason {
        ConditionKind::WritebackDegraded(detail) if c.subject == "org-writeback" => Some(detail),
        _ => None,
    })
}

/// The test's side of the hold: let the rehydration go at `point`. Releases
/// on every path, so a failed wait never leaves the boot parked.
async fn release_at(
    point: ReleasePoint,
    hold: &ShareRehydrationHold,
    bus: &ConditionBus,
    boot_injector: &OnceLock<fluxdi::Injector>,
) -> Result<(), String> {
    hold.reached().await;
    let waited = match point {
        ReleasePoint::AtOnce => Ok(()),
        ReleasePoint::AfterWritebackOutcome => {
            let spawned = boot_injector
                .get()
                .expect("the boot's container exists before it reaches the rehydration")
                .resolve::<holon_orgmode::OrgSyncIdleSignal>()
                .writeback_spawned();
            if spawned {
                wait_woken("org-writeback gave up", HANG, bus_wake(bus), || async {
                    match writeback_gave_up(bus) {
                        Some(detail) => Probe::Reached(detail),
                        None => Probe::NotYet("no WritebackDegraded condition".into()),
                    }
                })
                .await
                .map(|_| ())
                .map_err(|hung| format!("release point after the outcome: {hung}"))
            } else {
                Ok(())
            }
        }
    };
    hold.release();
    waited
}

async fn apply_edit(
    env: &TestEnvironment,
    boot: usize,
    i: usize,
    edit: &PageEdit,
) -> Result<(), String> {
    let content = format!("boot {boot} edit {i}");
    match edit {
        PageEdit::Content { page } => env.update_block_content(&child_id(*page), &content).await,
        PageEdit::Child { page } => {
            env.create_block(&format!("block:sb-{boot}-{i}"), &block_id(*page), &content)
                .await
        }
    }
    .map_err(|e| format!("boot {boot} edit {i} {edit:?}: {e:#}"))
}

async fn run_case(rt: Arc<tokio::runtime::Runtime>, case: &Case) -> Result<(), String> {
    let mut builder =
        TestEnvironmentBuilder::new().with_clock(Arc::new(holon_api::TestClock::new(BOOT_MILLIS)));
    for n in 0..PAGES {
        let (file, content) = if n == case.shared {
            case.shape.page_file(n)
        } else {
            nested_page_file(n)
        };
        builder = builder.with_org_file(file, content);
    }
    let mut env = builder
        .build(rt)
        .await
        .map_err(|e| format!("first boot: {e:#}"))?;
    injector(&env)
        .resolve::<Arc<IdentitySlot>>()
        .loaded()
        .await
        .map_err(|e| format!("the first boot mints a key: {e}"))?;
    env.settle().await;
    let mount = match case.target {
        ShareTarget::Page => format!("block:{}", page_id(case.shared)),
        ShareTarget::Block => block_id(case.shared),
    };
    share_id(&env, &mount)
        .await
        .map_err(|e| format!("share {mount}: {e:#}"))?;
    // The first settle after the share: no later event may heal a lost write.
    env.settle().await;
    share_on_disk(&env, case)
        .await
        .map_err(|e| format!("after the live share of {mount}: {e}"))?;
    if let Some(edit) = case.live_edit {
        let id = match edit {
            LiveEdit::Root => block_id(case.shared),
            LiveEdit::Child => child_id(case.shared),
        };
        env.update_block_content(&id, "live edit")
            .await
            .map_err(|e| format!("live edit of {id}: {e:#}"))?;
        env.settle().await;
        share_on_disk(&env, case)
            .await
            .map_err(|e| format!("after the live edit of {id}: {e}"))?;
    }
    let snapshots = injector(&env).resolve::<Arc<SharedSnapshotStore>>();
    let mut load_failed = false;

    for (b, boot) in case.boots.iter().enumerate() {
        env.stop_app()
            .await
            .map_err(|e| format!("stop before boot {b}: {e:#}"))?;
        if boot.fail_load && !load_failed {
            corrupt_share_snapshots(&snapshots)?;
            load_failed = true;
        }
        let bus = Arc::new(ConditionBus::new());
        let hold = ShareRehydrationHold::default();
        let boot_injector = Arc::new(OnceLock::new());
        env.arm_next_boot(NextBoot {
            bus: bus.clone(),
            share_rehydration_hold: hold.clone(),
            injector: boot_injector.clone(),
        });
        let (started, released) = tokio::join!(
            env.start_app(true),
            release_at(boot.release, &hold, &bus, &boot_injector)
        );
        started.map_err(|e| format!("boot {b}: {e:#}"))?;
        released?;

        let mut accepted = Vec::new();
        for (i, edit) in boot.edits.iter().enumerate() {
            let applied = apply_edit(&env, b, i, edit).await;
            match (load_failed && edit_page(edit) == case.shared, applied) {
                (false, applied) => {
                    applied?;
                    accepted.push((i, edit));
                }
                // Refused by whichever layer meets the unloaded block first;
                // loud means the error names that block.
                (true, Err(refused)) => check!(
                    refused.contains(&edited_block(edit)),
                    "boot {b}: the refusal of an edit under the mount of a failed load does not \
                     name {}: {refused}",
                    edited_block(edit)
                ),
                (true, Ok(())) => {
                    return Err(format!(
                        "boot {b}: edit {i} {edit:?} under the mount of a failed load was accepted"
                    ));
                }
            }
        }
        if let Some(detail) = writeback_gave_up(&bus) {
            return Err(format!("boot {b}: Edits are not reaching disk — {detail}"));
        }
        env.settle().await;
        let skip = if load_failed {
            check!(
                load_failure_disclosed(&bus).is_some(),
                "boot {b}: the failed share load names no mount: {:?}",
                bus.current()
            );
            Some(case.shared)
        } else {
            None
        };
        files_match_store(&env, (0..PAGES).filter(|n| Some(*n) != skip), |n| {
            n == case.shared
        })
        .await
        .map_err(|e| format!("boot {b} ({:?}): {e}", boot.release))?;
        for (n, (i, edit)) in accepted.iter().enumerate() {
            let rewritten_later = accepted[n + 1..].iter().any(|(_, later)| {
                matches!(later, PageEdit::Content { .. })
                    && edited_block(later) == edited_block(edit)
            });
            if !rewritten_later {
                let side = if edit_page(edit) == case.shared {
                    "under"
                } else {
                    "outside"
                };
                text_on_disk(&env, &format!("boot {b} edit {i}"))
                    .await
                    .map_err(|e| {
                        format!(
                            "boot {b} ({:?}): edit {i} {edit:?} {side} the mount: {e}",
                            boot.release
                        )
                    })?;
            }
        }
    }
    Ok(())
}

/// Every authored block of the vault is a headline of exactly one org file,
/// every page file equals the store's render, and a block share's container
/// file `Dk<n>/Shared tree (<stid>).org` equals the store's render of the
/// container.
async fn share_on_disk(env: &TestEnvironment, case: &Case) -> Result<(), String> {
    let mut problems = Vec::new();
    let root = env.org_file_path("");
    let scanned = env
        .org_fs
        .scan_directory(&root)
        .await
        .map_err(|e| format!("scan {}: {e}", root.display()))?;

    if case.target == ShareTarget::Block {
        let shared = block_id(case.shared);
        let rows = env
            .query_sql(&format!(
                "SELECT c.id, c.content FROM block_raw b JOIN block_raw c ON c.id = b.parent_id \
                 WHERE b.id = '{shared}'"
            ))
            .await
            .map_err(|e| format!("read the container of {shared}: {e:#}"))?;
        let [row] = rows.as_slice() else {
            return Err(format!("{shared} has no single parent row: {rows:?}"));
        };
        let field = |key: &str| {
            row.get(key)
                .and_then(|v| v.as_string())
                .map(str::to_string)
                .ok_or_else(|| format!("the container row of {shared} has no {key}: {row:?}"))
        };
        let container = EntityUri::parse(&field("id")?)
            .map_err(|e| format!("container id of {shared}: {e:#}"))?;
        let title = field("content")?;
        let path = env.org_file_path(&format!("Dk{}/{title}.org", case.shared));
        match env.org_fs.read_to_string(&path).await {
            Err(e) => problems.push(format!(
                "the container file {} is MISSING ({e}); vault files: {:?}",
                path.display(),
                scanned.files
            )),
            Ok(disk) => {
                let rendered = injector(env)
                    .resolve::<holon_filesystem::WritebackRenderer>()
                    .render_document(&container, &path)
                    .await
                    .map_err(|e| format!("render {container}: {e:#}"))?;
                if rendered.text != disk {
                    problems.push(format!(
                        "the container file {} differs from the store's render.\n--- disk\n{disk}\n--- store\n{}",
                        path.display(),
                        rendered.text
                    ));
                }
            }
        }
    }

    let mut homes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in &scanned.files {
        let raw = env
            .org_fs
            .read_to_string(file)
            .await
            .map_err(|e| format!("read {}: {e}", file.display()))?;
        let parsed = holon_orgmode::parse_org_file(file, &raw, &EntityUri::no_parent(), &root)
            .map_err(|e| format!("parse {}: {e:#}", file.display()))?;
        for block in parsed.blocks {
            homes
                .entry(block.id.to_string())
                .or_default()
                .push(file.display().to_string());
        }
    }
    for n in 0..PAGES {
        let ids = if n == case.shared {
            case.shape.block_ids(n)
        } else {
            PageShape::nested().block_ids(n)
        };
        for id in ids {
            match homes.get(&id).map(Vec::as_slice) {
                Some([_]) => {}
                files => problems.push(format!(
                    "{id} is in {} org files, not one: {files:?}",
                    files.map_or(0, <[String]>::len)
                )),
            }
        }
    }

    if let Err(e) = files_match_store(env, 0..PAGES, |n| n == case.shared).await {
        problems.push(e);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

/// The block an edit addresses: the one it rewrites, or the parent it adds to.
fn edited_block(edit: &PageEdit) -> String {
    match edit {
        PageEdit::Content { page } => child_id(*page),
        PageEdit::Child { page } => block_id(*page),
    }
}

fn edit_page(edit: &PageEdit) -> usize {
    match edit {
        PageEdit::Content { page } | PageEdit::Child { page } => *page,
    }
}

fn check_case(case: &Case) -> Result<(), String> {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    rt.clone()
        .block_on(run_case(rt, case))
        .map_err(|e| format!("{case:?}: {e}"))
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("error"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_writer(std::io::stderr)
        .with_test_writer()
        .try_init();
}

#[test]
fn share_mount_boot_keeps_writeback_running() {
    init_tracing();
    let known_reds = KnownReds::load().expect("known-reds registry");
    // Every static case runs, so one red names all the shapes it hits.
    let failed: Vec<String> = static_cases()
        .iter()
        .filter_map(|case| check_case(case).err())
        .filter(|failure| match known_reds.classify(failure) {
            Some(key) => {
                eprintln!("[known-red {key}] static case spent, run continued:\n{failure}");
                false
            }
            None => true,
        })
        .collect();
    // The first line of the panic is the first failure's own line, which the
    // known-reds classifier reads as the signature.
    assert!(failed.is_empty(), "{}", failed.join("\n"));

    const CASES: u32 = 8;
    let Sample { result, tally, .. } = draw_sample(
        ProptestConfig {
            cases: CASES,
            failure_persistence: None,
            ..ProptestConfig::default()
        },
        &any_case(),
        &known_reds,
        |case| {
            if let Err(failure) = check_case(&case) {
                panic!("{failure}");
            }
        },
    );
    eprint!("{}", tally.disclose(CASES));
    if let Err(e) = result {
        panic!("{e}");
    }
    if let Err(breach) = tally.check_floor(CASES) {
        panic!("{breach}");
    }
}
