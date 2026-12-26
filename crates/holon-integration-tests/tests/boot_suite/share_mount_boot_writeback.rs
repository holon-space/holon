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
//! and fan), then an optional edit of a subtree block, before or after the
//! first settle: each block in exactly one org file, the edited text on disk,
//! and the container file equal to the store's render
//! @pbt covers share-mount-boot-writeback — restarts over a store with a share
//! mount, the share rehydration released at a generated point of the boot,
//! then edits under and outside the mount: every org file equals the store's
//! render, the text of every accepted edit is a line of some org file, and
//! org-writeback never gives up
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone draws SharePage
//! only through SutTwoInstance, and Reboot is off by default and replaces the
//! whole CapMap, so it cannot draw a boot over a store with a mount

use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use holon_conditions::ConditionBus;
use holon_conditions::condition_bus::ConditionKind;
use holon_integration_tests::NextBoot;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_integration_tests::pbt::known_reds::KnownReds;
use holon_integration_tests::pbt::known_reds::Sample;
use holon_integration_tests::pbt::known_reds::draw_sample;
use holon_integration_tests::polling::Probe;
use holon_integration_tests::polling::bus_wake;
use holon_integration_tests::polling::wait_woken;
use holon_loro::loro_share_backend::LoroShareBackend;
use holon_loro::loro_share_backend::SettleScope;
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
use super::share_boot_fixtures::vault_on_disk;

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
    /// The live edit comes right after the share, before the first settle,
    /// so it races the container's first write. After `boots`, so the
    /// failure's `live_edit: .., boots: [` stays one span for known reds.
    edit_before_settle: bool,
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
        any::<bool>(),
    )
        .prop_flat_map(|(shared, target, shape, live_edit, edit_before_settle)| {
            prop::collection::vec(any_boot(shared), 1..=2).prop_map(move |boots| Case {
                shared,
                target,
                shape: shape.clone(),
                live_edit,
                edit_before_settle,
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
        edit_before_settle: false,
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
    // A live block share whose block is its page's only child, then one
    // content edit of its child with no restart.
    let block_alone_child_edit = Case {
        live_edit: Some(LiveEdit::Child),
        ..case(ShareTarget::Block, ReleasePoint::AtOnce, false)
    };
    vec![
        block_alone_child_edit.clone(),
        Case {
            edit_before_settle: true,
            ..block_alone_child_edit
        },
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
            edit_before_settle: false,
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
        // No edit before the first stop; the load fails from the 2nd boot on,
        // after a boot with edits under the mount.
        Case {
            shared: 1,
            target: ShareTarget::Block,
            shape: PageShape {
                before: 0,
                after: 2,
                under_block: true,
                depth: 1,
                fan: 1,
            },
            live_edit: None,
            edit_before_settle: false,
            boots: vec![
                Boot {
                    release: ReleasePoint::AfterWritebackOutcome,
                    fail_load: false,
                    edits: vec![PageEdit::Content { page: 1 }, PageEdit::Content { page: 2 }],
                },
                Boot {
                    release: ReleasePoint::AtOnce,
                    fail_load: true,
                    edits: vec![
                        PageEdit::Child { page: 1 },
                        PageEdit::Child { page: 0 },
                        PageEdit::Content { page: 1 },
                    ],
                },
            ],
        },
        // A page share with a live edit whose load fails from the 2nd boot on.
        Case {
            shared: 1,
            target: ShareTarget::Page,
            shape: PageShape {
                before: 1,
                after: 0,
                under_block: false,
                depth: 2,
                fan: 1,
            },
            live_edit: Some(LiveEdit::Child),
            edit_before_settle: false,
            boots: vec![
                Boot {
                    release: ReleasePoint::AfterWritebackOutcome,
                    fail_load: false,
                    edits: vec![PageEdit::Content { page: 1 }, PageEdit::Child { page: 2 }],
                },
                Boot {
                    release: ReleasePoint::AfterWritebackOutcome,
                    fail_load: true,
                    edits: vec![PageEdit::Content { page: 1 }, PageEdit::Child { page: 0 }],
                },
            ],
        },
        // The same share failing at the 1st boot, released after the
        // write-back outcome.
        Case {
            shared: 1,
            target: ShareTarget::Page,
            shape: PageShape {
                before: 1,
                after: 0,
                under_block: false,
                depth: 2,
                fan: 1,
            },
            live_edit: Some(LiveEdit::Child),
            edit_before_settle: false,
            boots: vec![Boot {
                release: ReleasePoint::AfterWritebackOutcome,
                fail_load: true,
                edits: vec![PageEdit::Content { page: 1 }, PageEdit::Child { page: 0 }],
            }],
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
    let started = Instant::now();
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
    eprintln!("[case] start took {:.1?}", started.elapsed());
    let mount = match case.target {
        ShareTarget::Page => format!("block:{}", page_id(case.shared)),
        ShareTarget::Block => block_id(case.shared),
    };
    share_id(&env, &mount)
        .await
        .map_err(|e| format!("share {mount}: {e:#}"))?;
    if !(case.edit_before_settle && case.live_edit.is_some()) {
        // The first settle after the share: no later event may heal a lost
        // write.
        env.settle().await;
        share_on_disk(&env, case)
            .await
            .map_err(|e| format!("after the live share of {mount}: {e}"))?;
    }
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
        text_on_disk(&env, "live edit")
            .await
            .map_err(|e| format!("after the live edit of {id}: {e}"))?;
    }
    let snapshots = injector(&env).resolve::<Arc<SharedSnapshotStore>>();
    let mut load_failed = false;

    for (b, boot) in case.boots.iter().enumerate() {
        let stopped_shares = (*injector(&env)
            .try_resolve::<Arc<LoroShareBackend>>()
            .map_err(|e| format!("the share backend before the stop of boot {b}: {e}"))?)
        .clone();
        env.stop_app()
            .await
            .map_err(|e| format!("stop before boot {b}: {e:#}"))?;
        if boot.fail_load && !load_failed {
            corrupt_share_snapshots(&snapshots)?;
            load_failed = true;
        }
        // A worker of the stopped session that still writes lands here, on
        // the snapshot the next boot loads.
        tokio::time::timeout(
            HANG,
            stopped_shares.wait_for_workers_idle(SettleScope::IncludingSync),
        )
        .await
        .map_err(|_| format!("the stopped session's share workers before boot {b}: hung"))?;
        drop(stopped_shares);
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

/// [`vault_on_disk`] for the case's vault: its block share, if any, is the
/// shared page's block.
async fn share_on_disk(env: &TestEnvironment, case: &Case) -> Result<(), String> {
    let block_shares = match case.target {
        ShareTarget::Block => vec![block_id(case.shared)],
        ShareTarget::Page => Vec::new(),
    };
    vault_on_disk(env, 0..PAGES, case.shared, &case.shape, &block_shares).await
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

/// The shape of a case, for the tally of drawn shapes.
fn tally_label(case: &Case) -> String {
    format!(
        "target={:?} alone={} live_edit={:?} edit_before_settle={}",
        case.target,
        case.shape.before == 0 && case.shape.after == 0,
        case.live_edit,
        case.edit_before_settle
    )
}

fn check_case(case: &Case) -> Result<(), String> {
    // Before the run, so that the log of a hang ends with the case that hangs.
    eprintln!("[case] {case:?}");
    let started = Instant::now();
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let checked = rt.clone().block_on(run_case(rt, case));
    eprintln!("[case] took {:.1?}", started.elapsed());
    checked.map_err(|e| format!("{case:?}: {e}"))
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

/// Every name is one part of the static cases and of the draws, and one test,
/// so that no single test needs the time of all cases.
macro_rules! parts {
    ($($part:ident)+) => {
        const PARTS: &[&str] = &[$(stringify!($part)),+];

        mod share_mount_boot_keeps_writeback_running {
            $(#[test]
            fn $part() {
                super::run_part(stringify!($part));
            })+
        }
    };
}

parts!(part_1 part_2 part_3 part_4);

/// The draws of all parts together.
const DRAWN_CASES: u32 = 8;

fn static_part(name: &str) -> Vec<Case> {
    let part = PARTS.iter().position(|part| *part == name);
    static_cases()
        .into_iter()
        .skip(part.expect("a part of the list"))
        .step_by(PARTS.len())
        .collect()
}

fn draws_per_part() -> u32 {
    DRAWN_CASES / PARTS.len() as u32
}

/// A fixed list has no input to draw, so this is no property test.
#[test]
fn the_parts_hold_each_static_case_once_and_all_draws() {
    let sorted = |cases: Vec<Case>| {
        let mut cases: Vec<_> = cases.iter().map(|case| format!("{case:?}")).collect();
        cases.sort();
        cases
    };
    let parts = PARTS.iter().flat_map(|part| static_part(part)).collect();
    assert_eq!(sorted(parts), sorted(static_cases()));
    assert_eq!(draws_per_part() * PARTS.len() as u32, DRAWN_CASES);
}

fn run_part(name: &str) {
    init_tracing();
    let known_reds = KnownReds::load().expect("known-reds registry");
    // Every static case of the part runs, so one red names all the shapes it
    // hits.
    let failed: Vec<String> = static_part(name)
        .iter()
        .filter_map(|case| {
            let checked = check_case(case);
            eprintln!("[static] {} ok={}", tally_label(case), checked.is_ok());
            checked.err()
        })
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

    let cases = draws_per_part();
    let Sample { result, tally, .. } = draw_sample(
        ProptestConfig {
            cases,
            failure_persistence: None,
            ..ProptestConfig::default()
        },
        &any_case(),
        &known_reds,
        |case| {
            eprintln!("[draw] {}", tally_label(&case));
            if let Err(failure) = check_case(&case) {
                panic!("{failure}");
            }
        },
    );
    eprint!("{}", tally.disclose(cases));
    if let Err(e) = result {
        panic!("{e}");
    }
    if let Err(breach) = tally.check_floor(cases) {
        panic!("{breach}");
    }
}
