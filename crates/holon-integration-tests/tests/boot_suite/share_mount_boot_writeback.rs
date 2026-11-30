//! A restart over a store that holds a share mount keeps org write-back
//! running: after every boot, edits under the mount and outside it reach their
//! org files, wherever the share rehydration falls in the boot order. When the
//! share's document fails to load, edits under the mount are refused, and edits
//! outside it still reach disk.
//!
//! @pbt kind harness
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
use super::share_boot_fixtures::ReleasePoint;
use super::share_boot_fixtures::ShareTarget;
use super::share_boot_fixtures::any_page_edit;
use super::share_boot_fixtures::any_release_point;
use super::share_boot_fixtures::any_share_target;
use super::share_boot_fixtures::block_id;
use super::share_boot_fixtures::child_id;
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

#[derive(Clone, Debug)]
struct Case {
    shared: usize,
    target: ShareTarget,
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

fn any_case() -> impl Strategy<Value = Case> {
    (0..PAGES, any_share_target()).prop_flat_map(|(shared, target)| {
        prop::collection::vec(any_boot(shared), 1..=2).prop_map(move |boots| Case {
            shared,
            target,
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
        boots: vec![Boot {
            release,
            fail_load,
            edits: vec![PageEdit::Content { page: 0 }, PageEdit::Content { page: 1 }],
        }],
    };
    vec![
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
    ]
}

/// Edits under a whole-page share do not reach its org file after a restart:
/// the known-red row of that defect in `docs/Testing/KeystoneKnownReds.md`.
const PAGE_SHARE_KNOWN_RED: &str = "share-boot-page-share-edit-lost-after-restart";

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

/// Every page file but `skip` equals the write-back render of its document.
async fn files_match_store(
    env: &TestEnvironment,
    shared: usize,
    skip: Option<usize>,
) -> Result<(), String> {
    let renderer = injector(env).resolve::<holon_filesystem::WritebackRenderer>();
    for n in (0..PAGES).filter(|n| Some(*n) != skip) {
        let (file, _) = nested_page_file(n);
        let path = env.org_file_path(&file);
        let disk = env
            .org_fs
            .read_to_string(&path)
            .await
            .map_err(|e| format!("read {file}: {e}"))?;
        let doc = EntityUri::parse(&format!("block:{}", page_id(n)))
            .map_err(|e| format!("page uri of {file}: {e:#}"))?;
        let rendered = renderer
            .render_document(&doc, &path)
            .await
            .map_err(|e| format!("render {doc}: {e:#}"))?;
        let role = if n == shared { " (shared)" } else { "" };
        check!(
            rendered.text == disk,
            "{file}{role} differs from the store's render.\n--- disk\n{disk}\n--- store\n{}",
            rendered.text
        );
    }
    Ok(())
}

async fn run_case(rt: Arc<tokio::runtime::Runtime>, case: &Case) -> Result<(), String> {
    let mut builder =
        TestEnvironmentBuilder::new().with_clock(Arc::new(holon_api::TestClock::new(BOOT_MILLIS)));
    for n in 0..PAGES {
        let (file, content) = nested_page_file(n);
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
    env.settle().await;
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
        files_match_store(&env, case.shared, skip)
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
    // Every static case runs, so one red names all the shapes it hits. A
    // whole-page share without a failed load is the registered known red; its
    // reason is printed, never panicked with, so a novel failure cannot wear
    // its words.
    let mut failed = Vec::new();
    for case in static_cases() {
        let known_red = case.target == ShareTarget::Page && !case.boots[0].fail_load;
        match (check_case(&case), known_red) {
            (Ok(()), false) => {}
            (Ok(()), true) => failed.push(format!(
                "{case:?} passed: remove the known-red row {PAGE_SHARE_KNOWN_RED}, its defect is fixed"
            )),
            (Err(reason), true) if known_reds.classify(&reason) == Some(PAGE_SHARE_KNOWN_RED) => {
                println!("KNOWN RED {PAGE_SHARE_KNOWN_RED}, as registered: {reason}");
            }
            (Err(reason), _) => failed.push(reason),
        }
    }
    // The first line of the panic is the first failure's own line, which the
    // known-reds classifier reads as the signature.
    assert!(failed.is_empty(), "{}", failed.join("\n"));

    let cases = 8;
    let Sample {
        runner,
        result,
        tally,
    } = draw_sample(
        ProptestConfig::with_cases(cases),
        &any_case(),
        &known_reds,
        |case| {
            if let Err(reason) = check_case(&case) {
                panic!("{reason}");
            }
        },
    );
    eprint!("{}", tally.disclose(cases));
    if let Err(e) = result {
        panic!("{e}\n{runner}");
    }
    if let Err(breach) = tally.check_floor(cases) {
        panic!("{breach}");
    }
}
