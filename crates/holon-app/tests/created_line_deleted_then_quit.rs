//! A line created in Holon, written to its page file, deleted in Holon and
//! followed by a clean quit is in neither the file nor the store afterwards,
//! and later lines from Holon and from outside still reach both.
//!
//! @pbt kind harness
//! @pbt covers deleted-line-stays-deleted-over-a-quit

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_conditions::ConditionBus;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;

const PAGE: &str = "\
* A page
:PROPERTIES:
:ID: a-page
:END:
** The line that stays
:PROPERTIES:
:ID: line-that-stays
:END:
";

const AGENT_LINE: &str = "\
** The line of the agent
:PROPERTIES:
:ID: line-of-the-agent
:END:
";

struct Booted {
    engine: Arc<holon::api::BackendEngine>,
    injector: fluxdi::Injector,
    _session: Arc<holon_frontend::FrontendSession>,
}

async fn boot(vault: &Path, state: &Path, loro: bool) -> Booted {
    let config = HolonConfig {
        db_path: Some(state.join("holon.db")),
        vault: VaultConfig {
            root: Some(vault.to_path_buf()),
        },
        crdt: CrdtPreferences {
            enabled: Some(loro),
            ..Default::default()
        },
        ..Default::default()
    };
    let (session, engine, injector) = crate::isolated_boot::new_from_config_with_di(
        config,
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            Arc::new(holon_api::SystemClock),
        ),
        state.to_path_buf(),
        HashSet::new(),
        Arc::new(ConditionBus::new()),
        |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the shared wiring boots a session");
    Booted {
        engine,
        injector,
        _session: session,
    }
}

async fn run(engine: &holon::api::BackendEngine, op: &str, params: &[(&str, &str)]) {
    let params = params
        .iter()
        .map(|(key, value)| ((*key).into(), Value::String(value.to_string())))
        .collect::<HashMap<_, _>>();
    engine
        .execute_operation(&EntityName::new("block"), op, params, OpOrigin::User)
        .await
        .unwrap_or_else(|e| panic!("{op}: {e}"));
}

async fn stored(engine: &holon::api::BackendEngine, id: &str) -> bool {
    let sql = format!("SELECT id FROM block_raw WHERE id = 'block:{id}'");
    let rows = engine.db_handle().query(&sql, HashMap::new()).await;
    !rows.expect("read the lines").is_empty()
}

fn in_file(vault: &Path, id: &str) -> bool {
    std::fs::read_to_string(vault.join("page.org"))
        .expect("read the page file")
        .contains(&format!(":ID: {id}"))
}

async fn wait_stored(engine: &holon::api::BackendEngine, id: &str) {
    let start = Instant::now();
    while !stored(engine, id).await {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "`{id}` is not stored after 20 s"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn new_line(engine: &holon::api::BackendEngine, id: &str) {
    let block = format!("block:{id}");
    let line = [
        ("id", &*block),
        ("parent_id", "block:a-page"),
        ("content", id),
    ];
    run(engine, "create", &line).await;
}

/// Waits up to 30 s; a page that Holon no longer writes stays without the line.
async fn reaches_file(vault: &Path, id: &str) -> bool {
    let start = Instant::now();
    while !in_file(vault, id) {
        if start.elapsed() > Duration::from_secs(30) {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    true
}

fn notices(booted: &Booted, at: &str) {
    let bus = booted.injector.resolve::<Arc<ConditionBus>>();
    for condition in bus.subscribe().current.iter() {
        println!("[quit-notice] {at}: {:?}", condition.condition_key());
    }
}

/// Returns each look at the file and the store; `true` is wrong.
async fn one_case(pause: u64, loro: bool) -> Vec<(&'static str, bool)> {
    let vault = tempfile::tempdir().expect("create the vault dir");
    let state = tempfile::tempdir().expect("state dir");
    let vault = vault.path();
    std::fs::write(vault.join("page.org"), PAGE).expect("write the vault page");
    let mut looks = Vec::new();

    let a = boot(vault, state.path(), loro).await;
    wait_stored(&a.engine, "line-that-stays").await;
    new_line(&a.engine, "line-that-goes").await;
    assert!(
        reaches_file(vault, "line-that-goes").await,
        "the first line never came to the file"
    );
    run(&a.engine, "delete", &[("id", "block:line-that-goes")]).await;
    tokio::time::sleep(Duration::from_millis(pause)).await;
    holon_app::shutdown_session(&a.injector)
        .await
        .expect("the first session shuts down");
    drop(a);
    looks.push((
        "after the quit: deleted line in the file",
        in_file(vault, "line-that-goes"),
    ));

    let b = boot(vault, state.path(), loro).await;
    wait_stored(&b.engine, "line-that-stays").await;
    new_line(&b.engine, "line-after-the-start").await;
    let there = reaches_file(vault, "line-after-the-start").await;
    looks.push(("after the start: new line not in the file", !there));
    looks.push((
        "after the start: deleted line in the file",
        in_file(vault, "line-that-goes"),
    ));
    looks.push((
        "after the start: deleted line in the store",
        stored(&b.engine, "line-that-goes").await,
    ));
    notices(&b, "after the start");

    let page = std::fs::read_to_string(vault.join("page.org")).expect("read the page file");
    std::fs::write(vault.join("page.org"), page + AGENT_LINE).expect("the agent writes");
    wait_stored(&b.engine, "line-of-the-agent").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let lines = [
        "line-that-stays",
        "line-after-the-start",
        "line-of-the-agent",
    ];
    let mut lost_in_store = false;
    for id in &lines {
        lost_in_store |= !stored(&b.engine, id).await;
    }
    looks.push(("at the end: a line is not in the store", lost_in_store));
    looks.push((
        "at the end: deleted line in the store",
        stored(&b.engine, "line-that-goes").await,
    ));
    notices(&b, "at the end");
    holon_app::shutdown_session(&b.injector)
        .await
        .expect("the second session shuts down");
    looks.push((
        "at the end: deleted line in the file",
        in_file(vault, "line-that-goes"),
    ));
    looks.push((
        "at the end: a line is not in the file",
        lines.iter().any(|id| !in_file(vault, id)),
    ));
    looks
}

/// Not a property test: the fault needs a write of Holon that is still on its
/// way when the next one comes, and the pause decides that, not the text. A new
/// line between the delete and the quit would mend the file.
async fn cases(loro: bool, pauses: &[u64]) {
    for pause in pauses {
        let looks = one_case(*pause, loro).await;
        println!("[quit-case] loro={loro} pause={pause} {looks:?}");
        // At the first wrong case: each one waits 30 s, six would meet the time
        // limit.
        assert!(
            looks.iter().all(|(_, wrong)| !wrong),
            "a look is true, so wrong: {looks:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_deleted_before_a_quit_stays_deleted_with_loro() {
    cases(true, &[0, 1, 20, 100, 500, 1000]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_deleted_before_a_quit_stays_deleted_without_loro() {
    cases(false, &[0, 100, 1000]).await;
}
