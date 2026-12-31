#![cfg(feature = "pbt")]
//! A keystone case booted from its key's template must be indistinguishable
//! from a fresh boot, whatever ran in the process before it. Only which top
//! page has which place is free.

use std::collections::BTreeSet;

use holon_integration_tests::pbt::composed::boot_phases::print_costs;
use holon_integration_tests::pbt::composed::boot_phases::wait_for_rest;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::snapshot_boot::BootKey;
use holon_integration_tests::pbt::composed::snapshot_boot::BootTemplate;
use holon_integration_tests::pbt::composed::snapshot_boot::Obs;
use holon_integration_tests::pbt::composed::snapshot_boot::assert_obs_eq;
use holon_integration_tests::pbt::composed::snapshot_boot::observe;
use holon_integration_tests::pbt::composed::snapshot_boot::restore_session;
use holon_integration_tests::pbt::composed::snapshot_boot::template_for;
use holon_integration_tests::pbt::composed::snapshot_boot::why_not_restorable;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::composed::wide_e2e::wide_init_state;
use holon_integration_tests::pbt::frontend_slice::components::StoreSnapshot;
use holon_integration_tests::pbt::hand_authored::HandAuthoredCase;
use holon_integration_tests::pbt::hand_authored::load_cases;
use holon_integration_tests::pbt::reference_state::ReferenceState;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_pbt_core::BootFault;
use holon_pbt_core::capabilities::IntegrationConnectTiming;
use proptest::prelude::Just;
use proptest::strategy::Strategy;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

fn restorable(state: &ReferenceState) -> bool {
    why_not_restorable(state).is_none()
}

fn restorable_init_state() -> impl Strategy<Value = ReferenceState> {
    wide_init_state(
        Just(IntegrationConnectTiming::Instant).boxed(),
        Just(BootFault::None).boxed(),
    )
    .prop_filter("a session boot", restorable)
}

fn sidecar_initial_state(case: &HandAuthoredCase) -> ReferenceState {
    match &case.initial_state {
        Some(pinned) => pinned
            .clone()
            .into_reference_state(&format!("snapshot boot example {:?}", case.name)),
        None => wide_e2e_ref(),
    }
}

/// One state per distinct key among the hand-authored cases, built on demand:
/// building the state of every case costs more than the boots of a lane run.
fn sidecar_states() -> impl Iterator<Item = ReferenceState> {
    let mut seen = std::collections::HashSet::new();
    load_cases()
        .into_iter()
        .map(|case| sidecar_initial_state(&case))
        .filter(move |state| seen.insert(BootKey::of(state)))
}

/// A lane run keeps each test under half the 120 s nextest cap at ambient
/// load; a run with `PROPTEST_CASES` set takes every hand-authored key and
/// that many cases.
fn full_run() -> bool {
    std::env::var_os("PROPTEST_CASES").is_some()
}

fn runner(lane_cases: u32) -> TestRunner {
    let config = Config::default();
    TestRunner::new(Config {
        cases: if full_run() { config.cases } else { lane_cases },
        failure_persistence: None,
        ..config
    })
}

/// The template's own first restore is the restored boot compared here; a
/// later restore of the same template matching it is
/// `a_restore_does_not_see_the_cases_before_it`.
fn restore_matches_fresh(state: &ReferenceState) {
    let fresh_obs = tracing::info_span!("boot", phase = "fresh").in_scope(|| {
        let fresh = ComposedSut::<WideE2E>::init_test(state);
        observe(&fresh)
    });
    let template =
        tracing::info_span!("boot", phase = "template and its first restore").in_scope(|| {
            let template = template_for(state);
            ComposedSut::<WideE2E>::init_restored(&template, state);
            template
        });
    assert_obs_eq(
        &fresh_obs.with_free_places_of_top_pages(),
        &template.obs().with_free_places_of_top_pages(),
        &format!("restore of {} vs a fresh boot", BootKey::of(state)),
    );
}

/// Changes the row of a top page (`top`) or of a line.
fn change_row(obs: &mut Obs, top: bool, from: &str, to: &str) {
    let rows = obs.items_mut("block_row").values_mut();
    let row = rows
        .filter(|row| row.starts_with("parent=sentinel:no_parent ") == top)
        .find(|row| row.contains(from))
        .expect("the start has such a row");
    *row = row.replacen(from, to, 1);
}

/// Changes the top pages of the Loro tree, when the start has one.
fn change_tree(obs: &mut Obs, change: impl FnOnce(&mut Vec<serde_json::Value>)) {
    if let Some(tree) = obs.items_mut("loro_tree").get_mut("blocks") {
        let mut pages = serde_json::from_str(tree).expect("the nodes");
        change(&mut pages);
        *tree = serde_json::to_string_pretty(&pages).expect("json prints");
    }
}

const TOP: &str = "parent=sentinel:no_parent order=Some(\"";

fn top_pages(obs: &mut Obs) -> impl Iterator<Item = String> {
    let mut rows = obs.items_mut("block_row").clone();
    rows.retain(|_, row| row.starts_with(TOP));
    rows.into_keys()
}

/// Gives a top page this place, in its row and in the tree. The page
/// `__default__` is not in the tree.
fn place_top_page(obs: &mut Obs, id: &str, place: &str) {
    let row = obs.items_mut("block_row").get_mut(id).expect("the row");
    let shown = row.strip_prefix(TOP).expect("a top page");
    let (_, rest) = shown.split_once('"').expect("the end of the place");
    *row = format!("{TOP}{place}\"{rest}");
    change_tree(obs, |pages| {
        let is_it = |page: &&mut serde_json::Value| {
            page["meta"]["id"].as_str() == id.strip_prefix("block:")
        };
        if let Some(page) = pages.iter_mut().find(is_it) {
            page["fractional_index"] = place.into();
        }
    });
}

fn lines_of(page: &mut serde_json::Value) -> &mut Vec<serde_json::Value> {
    page["children"].as_array_mut().expect("the lines")
}

fn first_line(pages: &mut [serde_json::Value]) -> &mut serde_json::Value {
    let mut lines = pages.iter_mut().flat_map(lines_of);
    lines.next().expect("a page has a line")
}

/// A change, the words of the refusal, and whether only a Loro tree has it.
type Planted = (&'static str, bool, fn(&mut Obs));

const PLANTED: [Planted; 9] = [
    ("content=\\\"changed", false, |obs| {
        change_row(obs, true, "content=\"", "content=\"changed");
    }),
    ("block_row[block:journals]: expected", false, |obs| {
        let rows = obs.items_mut("block_row");
        rows.remove("block:journals").expect("the journals page");
        change_tree(obs, |pages| {
            pages.retain(|page| page["meta"]["id"] != "journals");
        });
    }),
    ("order=Some(\\\"changed", false, |obs| {
        change_row(obs, false, "order=Some(\"", "order=Some(\"changed");
    }),
    ("top_page_places[all]", false, |obs| {
        let id = top_pages(obs).next().expect("a top page");
        place_top_page(obs, &id, "changed");
    }),
    ("the row of block:", true, |obs| {
        change_tree(obs, |pages| pages[0]["fractional_index"] = "changed".into());
    }),
    ("loro_tree[blocks]: expected", true, |obs| {
        change_tree(obs, |pages| {
            first_line(pages)["meta"]["content_type"] = "changed".into()
        });
    }),
    ("loro_tree[blocks]: expected", true, |obs| {
        change_tree(obs, |pages| {
            first_line(pages)["fractional_index"] = "changed".into()
        });
    }),
    ("has two nodes", true, |obs| {
        change_tree(obs, |pages| {
            let mut second = first_line(pages).clone();
            second["id"] = "9@peer9".into();
            let page = pages.iter_mut().find(|page| page["id"] == second["parent"]);
            lines_of(page.expect("the page of the line")).push(second);
        });
    }),
    ("a node names its parent", true, |obs| {
        change_tree(obs, |pages| {
            let other = pages.last().expect("a page")["id"].clone();
            let line = first_line(pages);
            assert_ne!(line["parent"], other, "two pages");
            line["parent"] = other;
        });
    }),
];

/// Gives all top pages the place "80", as two of them have it in some starts.
fn share_one_place(obs: &mut Obs) {
    let ids: Vec<_> = top_pages(obs).collect();
    for id in ids {
        place_top_page(obs, &id, "80");
    }
}

/// Not drawn: each change is one kind of thing that the free places must not
/// hide, on a real start of each kind of store.
#[test]
fn only_the_places_of_the_top_pages_are_free() {
    let mut stores = BTreeSet::new();
    for state in sidecar_states().filter(restorable) {
        let mut real = observe(&ComposedSut::<WideE2E>::init_test(&state));
        let loro = !real.items_mut("loro_tree").is_empty();
        if !stores.insert(loro) {
            continue;
        }
        let mut shared = real.clone();
        share_one_place(&mut shared);
        for real in [&real, &shared] {
            for (words, _, change) in PLANTED
                .iter()
                .filter(|(_, in_a_tree, _)| loro || !in_a_tree)
            {
                let mut changed = real.clone();
                change(&mut changed);
                assert_ne!(&changed, real, "loro {loro}: {words}: nothing is planted");
                let refusal = panic_message(|| {
                    let changed = changed.with_free_places_of_top_pages();
                    assert_obs_eq(&real.with_free_places_of_top_pages(), &changed, "planted");
                });
                assert!(refusal.contains(words), "loro {loro}: {words}: {refusal}");
            }
        }
        if stores.len() == 2 {
            return;
        }
    }
    panic!("only the stores {stores:?} have a start");
}

/// The wall time of each boot phase of this process, read from its spans.
fn boot_phase_report() -> String {
    let mut phases: std::collections::BTreeMap<String, Vec<std::time::Duration>> =
        std::collections::BTreeMap::new();
    for span in holon_integration_tests::test_tracing::case_spans() {
        let Some(phase) = span.attributes.iter().find(|kv| kv.key.as_str() == "phase") else {
            continue;
        };
        let took = span
            .end_time
            .duration_since(span.start_time)
            .expect("span ends after it starts");
        phases
            .entry(phase.value.to_string())
            .or_default()
            .push(took);
    }
    phases
        .iter()
        .map(|(phase, took)| {
            format!(
                "[snapshot boot timing] {phase}: {} boot(s), total {} ms, max {} ms\n",
                took.len(),
                took.iter().sum::<std::time::Duration>().as_millis(),
                took.iter().max().expect("a phase has a span").as_millis()
            )
        })
        .collect()
}

#[test]
fn a_restored_boot_observes_what_a_fresh_boot_observes() {
    holon_integration_tests::test_tracing::SpanCollector::global();
    // Each key costs three boots.
    let keys = if full_run() { usize::MAX } else { 2 };
    for state in sidecar_states().filter(restorable).take(keys) {
        restore_matches_fresh(&state);
    }
    runner(1)
        .run(&restorable_init_state(), |state| {
            restore_matches_fresh(&state);
            Ok(())
        })
        .unwrap();
    eprint!("{}", boot_phase_report());
}

/// Runs `transitions` on a restored SUT, then checks that a second restore of
/// the same key still observes the template.
fn restore_after(init: &ReferenceState, transitions: &[E2ETransition]) {
    let template = template_for(init);
    let mut ref_state = init.clone();
    let mut sut = ComposedSut::<WideE2E>::init_restored(&template, init);
    for transition in transitions {
        ref_state = WideE2EMachine::apply(ref_state, transition);
        sut = ComposedSut::<WideE2E>::apply(sut, &ref_state, transition.clone());
    }
    drop(sut);
    let again = ComposedSut::<WideE2E>::init_restored(&template, init);
    assert_obs_eq(
        template.obs(),
        &observe(&again),
        &format!(
            "restore of {} after {} transition(s)",
            template.key(),
            transitions.len()
        ),
    );
}

fn first_case_with(pick: fn(&E2ETransition) -> bool) -> HandAuthoredCase {
    load_cases()
        .into_iter()
        .find(|case| case.transitions.iter().any(pick))
        .expect("the sidecar holds a case with this transition")
}

#[test]
fn a_restore_does_not_see_the_cases_before_it() {
    for case in [
        first_case_with(|t| matches!(t, E2ETransition::CrashRestart(_))),
        first_case_with(|t| matches!(t, E2ETransition::RebootWhileDatabaseHeld(_))),
    ] {
        restore_after(&sidecar_initial_state(&case), &case.transitions);
    }
    runner(2)
        .run(
            &WideE2EMachine::sequential_strategy(1..6)
                .prop_filter("a session boot", |(init, _, _)| restorable(init)),
            |(init, transitions, _)| {
                restore_after(&init, &transitions);
                Ok(())
            },
        )
        .unwrap();
}

fn panic_message(run: impl FnOnce()) -> String {
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
        .expect_err("the restore must refuse");
    match panic.downcast::<String>() {
        Ok(message) => *message,
        Err(panic) => panic
            .downcast_ref::<&str>()
            .expect("a panic message")
            .to_string(),
    }
}

fn first_restorable_sidecar_state() -> ReferenceState {
    sidecar_states()
        .find(restorable)
        .expect("a hand-authored case boots a restorable session")
}

/// A template restored for a case of another key, an env flag included,
/// fails the key check. A restore always observes its own template, so only
/// property R can catch a key that misses a boot input.
#[test]
fn a_template_of_another_key_is_refused() {
    let state = first_restorable_sidecar_state();
    let template = template_for(&state);
    // SAFETY: nextest runs each test of this target in its own process.
    unsafe { std::env::set_var("HOLON_SOAK_SEED_BLOCKS", "4") };
    let keyed = panic_message(|| {
        ComposedSut::<WideE2E>::init_restored(&template, &state);
    });
    assert!(keyed.contains("template built for"), "{keyed}");
    // SAFETY: as above.
    unsafe { std::env::remove_var("HOLON_SOAK_SEED_BLOCKS") };

    runner(8)
        .run(
            &(restorable_init_state(), restorable_init_state())
                .prop_filter("two keys", |(a, b)| BootKey::of(a) != BootKey::of(b)),
            |(a, b)| {
                let of_a = template_for(&a);
                let keyed = panic_message(|| {
                    ComposedSut::<WideE2E>::init_restored(&of_a, &b);
                });
                assert!(keyed.contains("template built for"), "{keyed}");
                Ok(())
            },
        )
        .unwrap();
}

fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .flat_map(|entry| {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                files_under(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

/// A change the restored boot decodes, so the boot succeeds and only the
/// `Obs` check can see it.
fn change_loro_doc(snapshot: &StoreSnapshot) {
    let path = files_under(snapshot.dir())
        .into_iter()
        .find(|p| p.file_name().is_some_and(|n| n == "holon_tree.loro"))
        .expect("the store holds the Global Loro snapshot");
    let (doc, _) =
        holon_loro::update_log::read_persisted(&path).expect("read the persisted Loro doc");
    // A new peer would fail the boot's peer check before the `Obs` check runs.
    let peers: Vec<u64> = doc.oplog_vv().keys().copied().collect();
    let [peer] = peers[..] else {
        panic!("the template's Loro doc holds ops of one peer, not {peers:?}");
    };
    doc.set_peer_id(peer).expect("write as the template's peer");
    doc.get_map("changed")
        .insert("key", "value")
        .expect("change the Loro doc");
    doc.commit();
    let bytes = doc
        .export(loro::ExportMode::Snapshot)
        .expect("export the Loro doc");
    std::fs::write(&path, bytes).expect("write the Loro snapshot");
    holon_loro::update_log::reset(&holon_loro::update_log::log_path(&path))
        .expect("reset the Loro update log");
}

fn change_org_line(snapshot: &StoreSnapshot) {
    let fs = snapshot.org_fs();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime");
    rt.block_on(async {
        use holon_filesystem::FileSystem;
        let vault_files = files_under_fs(fs, snapshot.org_root())
            .await
            .into_iter()
            .filter(|p| !p.components().any(|c| c.as_os_str() == ".holon"));
        for path in vault_files {
            let text = fs.read_to_string(&path).await.expect("read a vault file");
            if let Some(at) = text.find("\n* ") {
                let line_end = text[at + 1..].find('\n').map_or(text.len(), |n| at + 1 + n);
                let changed = format!("{} changed{}", &text[..line_end], &text[line_end..]);
                fs.write(&path, changed.as_bytes())
                    .await
                    .expect("write a vault file");
                return;
            }
        }
        panic!("no vault file holds a headline");
    });
}

async fn files_under_fs(
    fs: &holon_integration_tests::vault_files::VaultFiles,
    root: &std::path::Path,
) -> Vec<std::path::PathBuf> {
    let formats = holon_orgmode::org_only_format_registry();
    holon_orgmode::scan_directory(fs, root, &formats)
        .await
        .expect("scan the vault copy")
        .files
}

/// A navigation row, not a block row: the cold boot rebuilds every block row
/// from the Loro doc or the vault, so a changed one never reaches the `Obs`.
fn change_navigation_row(snapshot: &StoreSnapshot) {
    let db = holon_turso::turso::TursoBackend::open_database(snapshot.dir().join("test.db"))
        .expect("open the store's database");
    let conn = db
        .connect(holon_turso::turso::ConnectOpts::new())
        .expect("connect to the store's database");
    conn.execute(
        "INSERT INTO navigation_history (region, block_id) \
         SELECT 'changed', id FROM block_raw ORDER BY id LIMIT 1",
    )
    .expect("add one navigation row");
}

/// A template store changed in its Loro doc, one vault line or one
/// navigation row fails the `Obs` check of the restore, which names the field.
#[test]
fn a_changed_template_store_fails_the_obs_check() {
    let state = first_restorable_sidecar_state();
    for (change, store, expected) in [
        (
            change_loro_doc as fn(&StoreSnapshot),
            "Loro",
            ["item(s) differ", "\nloro_tree["],
        ),
        (change_org_line, "vault", ["item(s) differ", "\nblock_row["]),
        (
            change_navigation_row,
            "navigation",
            ["item(s) differ", "\nnav["],
        ),
    ] {
        let template = BootTemplate::build(&state);
        ComposedSut::<WideE2E>::init_restored(&template, &state);
        change(template.snapshot());
        let message = panic_message(|| {
            ComposedSut::<WideE2E>::init_restored(&template, &state);
        });
        assert!(
            expected.iter().all(|part| message.contains(part)),
            "a changed {store} store: {message}"
        );
    }
}

#[test]
fn a_key_with_a_boot_fault_has_no_template() {
    let mut state = first_restorable_sidecar_state();
    state.boot_fault = BootFault::TaskPanic;
    let message = panic_message(|| {
        BootTemplate::build(&state);
    });
    assert!(message.contains("has a boot fault"), "{message}");
}

#[test]
fn a_template_store_that_cannot_be_cloned_is_refused() {
    let state = first_restorable_sidecar_state();
    let template = BootTemplate::build(&state);
    std::fs::remove_dir_all(template.snapshot().dir()).expect("remove the template store");
    let message = panic_message(|| {
        ComposedSut::<WideE2E>::init_restored(&template, &state);
    });
    assert!(message.contains("failed"), "{message}");
}

#[test]
fn a_template_vault_with_a_fault_armed_is_refused() {
    let state = first_restorable_sidecar_state();
    let template = BootTemplate::build(&state);
    template.snapshot().org_fs().fail_next_write_commit();
    let message = panic_message(|| {
        ComposedSut::<WideE2E>::init_restored(&template, &state);
    });
    assert!(message.contains("a fault is armed"), "{message}");
}

/// An edit the disk refuses to write back fails the shutdown, so the template
/// would copy a store whose files miss that edit.
#[test]
fn a_template_whose_shutdown_fails_is_refused() {
    use holon_filesystem::FileSystem;
    let state = first_restorable_sidecar_state();
    let message = panic_message(|| {
        BootTemplate::build_before_shutdown(&state, async |frontend| {
            let path = frontend
                .org_paths()
                .first()
                .expect("the template has an org file")
                .clone();
            let text = frontend
                .org_fs()
                .read_to_string(&path)
                .await
                .expect("read the template's org file");
            let page = text
                .lines()
                .find_map(|line| line.trim().strip_prefix(":ID:"))
                .unwrap_or_else(|| panic!("{} has no :ID: line:\n{text}", path.display()))
                .trim()
                .to_string();
            frontend.org_fs().arm_write_failure(&path);
            frontend
                .create_block("refused-edit", &page, "refused edit")
                .await;
        });
    });
    assert!(
        message.contains("the template's shutdown failed"),
        "{message}"
    );
}

/// The template boot keeps the fresh boot's error check: an error logged
/// while it boots fails the build, so every case of the key goes red.
#[test]
fn a_template_boot_that_logs_an_error_is_refused() {
    let state = first_restorable_sidecar_state();
    let message = panic_message(|| {
        BootTemplate::build_after_boot(&state, || {
            tracing::error!("planted error in the template boot");
        });
    });
    assert!(
        message.contains("[snapshot boot] the template boot of")
            && message.contains("planted error in the template boot"),
        "{message}"
    );
}

/// Prints what each phase of a start costs, for a new store, an unchanged
/// store and the restore of a test case. `HOLON_SOAK_SEED_BLOCKS` sets the
/// size of the vault.
#[test]
#[ignore = "a measurement: run it alone, on a machine with nothing beside it"]
fn boot_phase_costs() {
    let collector = holon_integration_tests::test_tracing::SpanCollector::global();
    let origins = |start: &str| {
        eprintln!(
            "[boot origins] {start}\n{}{}",
            collector.queries_by_origin(),
            collector.sql_breakdown()
        );
    };
    let rest = || wait_for_rest(std::time::Duration::from_millis(500));
    let state = wide_e2e_ref();
    for start in ["new store, first of the process", "new store"] {
        let sut = print_costs(start, || {
            let sut = ComposedSut::<WideE2E>::init_test(&state);
            rest();
            sut
        });
        origins(start);
        drop(sut);
    }

    let template = print_costs("template build", || BootTemplate::build(&state));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let session = print_costs("unchanged store", || {
        let session = runtime.block_on(restore_session(&state, template.snapshot()));
        rest();
        session
    });
    runtime.block_on(session.shut_down_to_snapshot());

    let sut = print_costs("restored case", || {
        let sut = ComposedSut::<WideE2E>::init_restored(&template, &state);
        rest();
        sut
    });
    origins("restored case");
    drop(sut);
}
