//! One interpretation of a live block costs work in proportion to its rows,
//! and builds the view model the reference build built for the same input.
//!
//! The input is a prod-wired session's page of leaf blocks, rendered as the
//! main panel renders it; each case interprets a drawn prefix of its rows.
//! Cost is counted in heap allocations on the interpreting thread: a count
//! that does not move with machine load. The per-row budget and the reference
//! digests are in `interpretation_cost_reference.txt`.

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;

use futures_signals::signal::SignalExt;
use futures_signals::signal_vec::SignalVecExt;
use holon_api::EntityUri;
use holon_api::render_types::RenderExpr;
use holon_api::widget_spec::DataRow;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

struct CountingAlloc;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

const PAGE_ROWS: usize = 120;
const PAGE: &str = "archive";
const REFERENCE: &str = include_str!("interpretation_cost_reference.txt");

fn page_org() -> String {
    let mut body = format!("#+ID: {PAGE}\n");
    for i in 0..PAGE_ROWS {
        body.push_str(&format!(
            "* archived {i}\n:PROPERTIES:\n:ID: {PAGE}-{i}\n:END:\n"
        ));
    }
    body
}

struct Reference {
    allocations_per_row: u64,
    allocations_fixed: u64,
    digests: BTreeMap<usize, u64>,
}

fn reference() -> Reference {
    let mut allocations_per_row = None;
    let mut allocations_fixed = None;
    let mut digests = BTreeMap::new();
    for line in REFERENCE
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        let (key, value) = line.split_once(' ').expect("reference line is `key value`");
        match key {
            "allocations_per_row" => allocations_per_row = Some(value.parse().unwrap()),
            "allocations_fixed" => allocations_fixed = Some(value.parse().unwrap()),
            rows => {
                let prev = digests.insert(rows.parse().unwrap(), value.parse().unwrap());
                assert!(prev.is_none(), "reference names {rows} rows twice");
            }
        }
    }
    Reference {
        allocations_per_row: allocations_per_row.expect("reference sets allocations_per_row"),
        allocations_fixed: allocations_fixed.expect("reference sets allocations_fixed"),
        digests,
    }
}

/// Row columns the store stamps from the wall clock at ingest.
const CLOCK_COLUMNS: [&str; 2] = ["created_at", "updated_at"];

/// The watcher's rows carry `_rowid` as a number or as a numeric string, and
/// which one varies from boot to boot.
const ROWID_COLUMN: &str = "_rowid";

/// JSON with object keys sorted (the view model serializes some maps in hash
/// order), the clock columns masked and `_rowid` written as a number.
fn canonical_json(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                out.push_str(&serde_json::to_string(key).unwrap());
                out.push(':');
                if CLOCK_COLUMNS.contains(&key.as_str()) {
                    out.push_str("\"<clock>\"");
                } else if let (ROWID_COLUMN, serde_json::Value::String(rowid)) =
                    (key.as_str(), &map[key])
                {
                    let rowid: i64 = rowid.parse().expect("a string `_rowid` is numeric");
                    out.push_str(&rowid.to_string());
                } else {
                    canonical_json(&map[key], out);
                }
                out.push(',');
            }
            out.push('}');
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for item in items {
                canonical_json(item, out);
                out.push(',');
            }
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// FNV-1a over the view model's JSON with the vault path masked: stable
/// across processes, unlike `DefaultHasher`.
fn digest(json: &str, vault: &str) -> u64 {
    json.replace(vault, "<vault>")
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
        })
}

struct Booted {
    _dir: tempfile::TempDir,
    vault: String,
    engine: Arc<ReactiveEngine>,
    expr: RenderExpr,
    rows: Vec<Arc<DataRow>>,
    _session: Arc<holon_frontend::FrontendSession>,
}

async fn boot_on_page() -> Booted {
    let guard = std::time::Duration::from_secs(120);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Archive.org"), page_org()).unwrap();
    let config = HolonConfig {
        db_path: Some(dir.path().join("cost.db")),
        vault: VaultConfig {
            root: Some(dir.path().to_path_buf()),
        },
        crdt: CrdtPreferences {
            enabled: Some(false),
            ..Default::default()
        },
        ..Default::default()
    };
    let device_store: Arc<dyn holon_secrets::KeychainStore> =
        Arc::new(holon_secrets::InMemoryKeychainStore::new());
    let (session, _backend, injector) = tokio::time::timeout(
        guard,
        holon_app::new_from_config_with_di(
            config,
            SessionConfig::new(
                holon_api::UiInfo::permissive(),
                Arc::new(holon_api::SystemClock),
            ),
            dir.path().to_path_buf(),
            HashSet::new(),
            Arc::new(holon_conditions::ConditionBus::new()),
            move |injector| {
                injector.override_provider::<holon_secrets::DeviceKeychain>(
                    fluxdi::Provider::root(move |_| {
                        Arc::new(holon_secrets::DeviceKeychain(device_store.clone()))
                    }),
                );
                use holon_frontend::reactive::RenderInterpreterInjectorExt;
                let slot = injector.resolve::<holon_frontend::reactive::BuilderServicesSlot>();
                injector.set_render_interpreter(holon_frontend::reactive::make_interpret_fn(
                    slot.0.clone(),
                ));
                Ok(())
            },
            |injector| injector.clone(),
        ),
    )
    .await
    .expect("boot hang guard")
    .expect("the session must boot");
    let engine = injector.resolve::<ReactiveEngine>();
    let slot = injector.resolve::<holon_frontend::reactive::BuilderServicesSlot>();
    assert!(
        slot.0
            .set(engine.clone() as Arc<dyn BuilderServices>)
            .is_ok()
    );

    tokio::time::timeout(
        guard,
        session.execute_operation(
            &holon_api::EntityName::new("navigation"),
            "focus",
            [
                (
                    "region".to_string(),
                    holon_api::Value::String("main".into()),
                ),
                (
                    "block_id".to_string(),
                    holon_api::Value::String(format!("block:{PAGE}")),
                ),
            ]
            .into_iter()
            .collect(),
        ),
    )
    .await
    .expect("focus hang guard")
    .expect("focus the page");

    let page = EntityUri::block(PAGE);
    let results = engine.ensure_watching(&page);
    tokio::time::timeout(guard, results.wait_until_ready())
        .await
        .expect("ready hang guard");
    tokio::time::timeout(
        guard,
        results
            .row_signal_vec()
            .len()
            .map(|n| n > PAGE_ROWS)
            .wait_for(true),
    )
    .await
    .expect("the page and its children reach the main panel's rows");
    let (expr, rows) = results.snapshot();
    assert_eq!(rows.len(), PAGE_ROWS + 1, "the page row and its children");
    Booted {
        vault: dir.path().to_string_lossy().into_owned(),
        _dir: dir,
        engine,
        expr,
        rows,
        _session: session,
    }
}

struct Interpreted {
    allocations: u64,
    digest: u64,
}

fn interpret(booted: &Booted, rows: usize) -> Interpreted {
    let rows = &booted.rows[..rows];
    let before = ALLOCATIONS.with(Cell::get);
    let vm = holon_frontend::reactive::interpret_pure(&booted.expr, rows, &*booted.engine);
    let allocations = ALLOCATIONS.with(Cell::get) - before;
    let mut json = String::new();
    canonical_json(&serde_json::to_value(vm.snapshot()).unwrap(), &mut json);
    Interpreted {
        allocations,
        digest: digest(&json, &booted.vault),
    }
}

/// Writes the digests the current build produces; run on the reference build
/// only.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "writes the reference digests"]
async fn record_reference_digests() {
    let booted = Arc::new(boot_on_page().await);
    tokio::task::spawn_blocking(move || {
        interpret(&booted, PAGE_ROWS + 1);
        for rows in 0..=PAGE_ROWS + 1 {
            let once = interpret(&booted, rows);
            let again = interpret(&booted, rows);
            assert_eq!(
                once.digest, again.digest,
                "{rows} rows: the view model is not deterministic"
            );
            println!("{rows} {} allocations={}", once.digest, once.allocations);
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn interpretation_cost_is_bounded_per_row_and_the_view_is_unchanged() {
    let reference = reference();
    let booted = Arc::new(boot_on_page().await);
    tokio::task::spawn_blocking(move || {
        // Lazily built statics allocate once, on the first interpretation.
        interpret(&booted, PAGE_ROWS + 1);
        let check = |rows: usize| -> Result<(), TestCaseError> {
            let got = interpret(&booted, rows);
            let budget = reference.allocations_fixed + reference.allocations_per_row * rows as u64;
            prop_assert!(
                got.allocations <= budget,
                "{rows} rows: one interpretation made {} allocations, over the budget of {budget}",
                got.allocations
            );
            prop_assert_eq!(
                Some(&got.digest),
                reference.digests.get(&rows),
                "{} rows: the view model differs from the reference build's",
                rows
            );
            Ok(())
        };
        for rows in [PAGE_ROWS + 1, PAGE_ROWS, 1, 0] {
            check(rows).unwrap_or_else(|e| panic!("fixed case {rows} rows: {e}"));
        }
        TestRunner::new(Config {
            cases: 24,
            failure_persistence: None,
            ..Config::default()
        })
        .run(&(0..=PAGE_ROWS + 1), check)
        .unwrap();
    })
    .await
    .unwrap();
}
