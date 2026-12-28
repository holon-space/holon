//! A start with a new database shows Home when the layout comes from the
//! `index.org` of the vault.
//!
//! Examples, not a PBT: the input is who made the vault times the two stores,
//! and each case starts the real app.
//!
//! @pbt kind harness
//! @pbt covers nav-home — Home comes at the latest when the take-in of the
//! vault ends, also with a file that cannot be taken in

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon_api::Value;
use holon_app::file_sync::Stage;
use holon_conditions::ConditionKind;
use holon_file_sync::file_port::FilePort;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_orgmode::di::OrgModeConfig;

use crate::waiting_notices_pbt::HELD;
use crate::waiting_notices_pbt::HeldFiles;

const OTHER_FILES: usize = 20;
const LINES: usize = 20;
pub(crate) const JOURNALS: &str = "block:journals";
pub(crate) const LATE: &str = "block:late-page";
pub(crate) const LATE_TEXT: &str = "* Late\n:PROPERTIES:\n:ID: late-page\n:END:\n";
const TOLD_LATE: Duration = Duration::from_secs(60);

async fn count(engine: &holon::api::BackendEngine, sql: &str) -> i64 {
    let rows = engine.db_handle().query(sql, HashMap::new()).await;
    let rows = rows.unwrap_or_else(|e| panic!("{sql}: {e}"));
    rows[0]
        .get("n")
        .and_then(|n| n.as_i64())
        .unwrap_or_else(|| panic!("{sql} gives no number"))
}

pub(crate) async fn main_shows(engine: &holon::api::BackendEngine) -> Option<Value> {
    let sql = "SELECT h.block_id AS block_id FROM navigation_cursor c \
               JOIN navigation_history h ON h.id = c.history_id WHERE c.region = 'main'";
    let rows = engine.db_handle().query(sql, HashMap::new()).await;
    let rows = rows.expect("read what Main shows");
    rows.first().and_then(|row| row.get("block_id")).cloned()
}

pub(crate) struct App {
    pub(crate) engine: Arc<holon::api::BackendEngine>,
    pub(crate) injector: fluxdi::Injector,
    pub(crate) conditions: Arc<holon_conditions::ConditionBus>,
    _session: Arc<holon_frontend::FrontendSession>,
}

impl App {
    /// From now on each pass from the documents to the database that brings the
    /// new block [`LATE`] fails as a whole.
    pub(crate) async fn refuse_late(&self) {
        let sql = format!(
            "CREATE TRIGGER late_is_refused BEFORE INSERT ON block_raw WHEN NEW.id = '{LATE}' \
             BEGIN SELECT RAISE(ABORT, 'late is refused'); END"
        );
        let made = self.engine.db_handle().execute_ddl(&sql).await;
        made.expect("make the trigger");
    }

    pub(crate) async fn until_told(&self, kind: &str) {
        let began = Instant::now();
        loop {
            let told = self.conditions.current();
            if told.iter().any(|c| c.condition_key().kind == kind) {
                return;
            }
            assert!(began.elapsed() < TOLD_LATE, "no {kind}, told {told:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Ends what [`Self::refuse_late`] began, so that the quit does not wait
    /// for the database.
    pub(crate) async fn stop_after_refusal(self) {
        let passes = self
            .injector
            .resolve_async::<holon_loro::LoroSyncControllerHandle>()
            .await;
        let settled = passes.is_settled().await.expect("read the documents");
        assert!(!settled, "the refused pass settled");
        let db = self.engine.db_handle();
        let gone = db.execute_ddl("DROP TRIGGER late_is_refused").await;
        gone.expect("drop the trigger");
        passes.wake();
        let settled = tokio::time::timeout(TOLD_LATE, passes.wait_settled()).await;
        settled.expect("in time").expect("the database follows");
        drop(passes);
        self.stop().await;
    }

    pub(crate) async fn stop(self) {
        holon_app::shutdown_session(&self.injector)
            .await
            .expect("the app stops");
    }
}

/// `waits`: returns when the boot is done, else as in the shipped app, before
/// the files are read.
pub(crate) async fn start(vault: &Path, state: &Path, crdt: bool, waits: bool) -> App {
    start_with(vault, state, crdt, waits, None).await
}

/// `released`: the read of [`HELD`] hangs until it says so.
async fn start_with(
    vault: &Path,
    state: &Path,
    crdt: bool,
    waits: bool,
    released: Option<tokio::sync::watch::Receiver<bool>>,
) -> App {
    let config = HolonConfig {
        db_path: Some(state.join("holon.db")),
        vault: VaultConfig {
            root: Some(vault.to_path_buf()),
        },
        crdt: CrdtPreferences {
            enabled: Some(crdt),
            ..Default::default()
        },
        ..Default::default()
    };
    let conditions = Arc::new(holon_conditions::ConditionBus::new());
    let session_config = SessionConfig::new(
        holon_api::UiInfo::permissive(),
        Arc::new(holon_api::SystemClock),
    );
    let (session, engine, injector) = crate::isolated_boot::new_from_config_with_di(
        config,
        match waits {
            true => session_config,
            false => session_config.without_wait(),
        },
        state.to_path_buf(),
        HashSet::new(),
        conditions.clone(),
        move |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            if let Some(released) = released {
                injector.override_provider::<dyn FilePort>(fluxdi::Provider::root(move |r| {
                    let root = &r.resolve::<OrgModeConfig>().root_directory;
                    Arc::new(HeldFiles::new(root, released.clone())) as Arc<dyn FilePort>
                }));
            }
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the app starts");
    App {
        engine,
        injector,
        conditions,
        _session: session,
    }
}

async fn home_shows(vault: &Path, state: &Path, crdt: bool, home: &str) {
    let app = start(vault, state, crdt, true).await;
    let main = main_shows(&app.engine).await;
    let told: Vec<String> = app
        .conditions
        .current()
        .iter()
        .map(|c| c.condition_key().kind.to_string())
        .collect();
    app.stop().await;
    assert_eq!(
        main,
        Some(Value::String(home.into())),
        "crdt {crdt}: Main is not on Home, told {told:?}"
    );
    assert!(
        !told.contains(&ConditionKind::HOME_NOT_SET.to_string()),
        "crdt {crdt}: {told:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_starts_first_shows_home() {
    for crdt in [true, false] {
        let ground = tempfile::tempdir().expect("a folder");
        let vault = ground.path().join("vault");
        holon_app::vault_lock::ensure_vault_dir(&vault).expect("the entry makes the vault");
        home_shows(&vault, ground.path(), crdt, JOURNALS).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_database_over_a_used_vault_shows_home() {
    for crdt in [true, false] {
        let ground = tempfile::tempdir().expect("a folder");
        let vault = ground.path().join("vault");
        holon_app::vault_lock::ensure_vault_dir(&vault).expect("the vault");
        for state in ["first", "second"] {
            let state = ground.path().join(state);
            std::fs::create_dir(&state).expect("a state folder");
            home_shows(&vault, &state, crdt, JOURNALS).await;
        }
    }
}

fn many_files(vault: &Path, files: usize) {
    holon_app::vault_lock::ensure_vault_dir(vault).expect("the vault");
    for n in 0..files {
        // Half of the names sort before `index.org`.
        let side = if n % 2 == 0 { "a" } else { "z" };
        let mut text = format!("* Page {n}\n:PROPERTIES:\n:ID: late-page-{n}\n:END:\n");
        for line in 0..LINES {
            text.push_str(&format!(
                "** Line {line}\n:PROPERTIES:\n:ID: line-{n}-{line}\n:END:\n"
            ));
        }
        std::fs::write(vault.join(format!("{side}{n:03}.org")), text).expect("write a page");
    }
}

/// A vault whose Home is the page [`LATE`] in the file [`HELD`].
fn home_is_in_the_held_file(vault: &Path) {
    holon_app::vault_lock::ensure_vault_dir(vault).expect("the vault");
    std::fs::write(vault.join(HELD), LATE_TEXT).expect("write a page");
    let index = vault.join("index.org");
    let layout = std::fs::read_to_string(&index).expect("read the layout");
    let late = layout.replace(":home: journals", ":home: late-page");
    assert_ne!(late, layout, "the layout names Home");
    std::fs::write(&index, late).expect("name another Home");
}

/// The page that Home names is in a file whose read hangs until the quit runs,
/// so Home waits when the quit comes. The quit names each task that does not
/// end within its bound.
async fn a_quit_while_home_waits(crdt: bool) {
    let ground = tempfile::tempdir().expect("a folder");
    let vault = ground.path().join("vault");
    home_is_in_the_held_file(&vault);

    let (release, released) = tokio::sync::watch::channel(false);
    let app = start_with(&vault, ground.path(), crdt, false, Some(released)).await;
    assert_eq!(
        main_shows(&app.engine).await,
        None,
        "Home does not wait any more"
    );
    let began = Instant::now();
    // The read ends after the file sync was told to stop. With Loro that comes
    // after half of the write-back's time: the projection does not run yet.
    let told = match crdt {
        true => holon_app::session::WRITEBACK_SETTLE_BUDGET / 2,
        false => Duration::ZERO,
    };
    tokio::join!(app.stop(), async {
        tokio::time::sleep(told + Duration::from_secs(2)).await;
        release.send_replace(true);
    });
    eprintln!("[home] crdt {crdt}: the quit took {:?}", began.elapsed());

    home_shows(&vault, ground.path(), crdt, LATE).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_while_home_waits_ends_loro() {
    a_quit_while_home_waits(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_while_home_waits_ends_sql() {
    a_quit_while_home_waits(false).await;
}

/// The row of Home cannot reach the database, so the start ends with the notice
/// that Home is not set. An example, not a PBT: the input is one state.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_ends_when_the_database_refuses_home() {
    let ground = tempfile::tempdir().expect("a folder");
    let vault = ground.path().join("vault");
    home_is_in_the_held_file(&vault);
    let (release, released) = tokio::sync::watch::channel(false);
    let app = start_with(&vault, ground.path(), true, false, Some(released)).await;
    app.refuse_late().await;
    release.send_replace(true);
    app.until_told(ConditionKind::SQL_PROJECTION_FAILED).await;
    app.until_told(ConditionKind::HOME_NOT_SET).await;
    assert_eq!(main_shows(&app.engine).await, None);
    app.stop_after_refusal().await;
}

#[derive(Clone, Copy, Debug)]
enum Other {
    AllGood,
    NoText,
    Unreadable,
    Hangs,
}

const BAD_WORD: &str = "from the bad file";
/// From the end of the take-in to Home.
const HOME_LATE: Duration = Duration::from_secs(30);

/// Home may come before the take-in of the vault ends, and it comes at the
/// latest with that end. As in the shipped app, the start does not wait.
async fn home_comes_with_the_take_in(crdt: bool, other: Other) {
    let ground = tempfile::tempdir().expect("a folder");
    let vault = ground.path().join("vault");
    many_files(&vault, OTHER_FILES);
    let text = format!("* {BAD_WORD}\n");
    let file = vault.join(match other {
        Other::Hangs => HELD,
        _ => "bad.org",
    });
    match other {
        Other::AllGood => {}
        Other::NoText => {
            std::fs::write(&file, [text.as_bytes(), &[0xff, 0xfe]].concat()).expect("write");
        }
        Other::Unreadable => {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&file, text).expect("write");
            let none = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(&file, none).expect("take the right");
        }
        Other::Hangs => std::fs::write(&file, text).expect("write"),
    }

    let (release, released) = tokio::sync::watch::channel(!matches!(other, Other::Hangs));
    let began = Instant::now();
    let app = start_with(&vault, ground.path(), crdt, false, Some(released)).await;
    let sync = app
        .injector
        .resolve_async::<holon_app::file_sync::FileSyncStarted>()
        .await;
    let mut ended: Option<Instant> = None;
    let home = loop {
        if let Some(home) = main_shows(&app.engine).await {
            break home;
        }
        if ended.is_none() && sync.handle.state().borrow().stage == Stage::Ready {
            ended = Some(Instant::now());
        }
        assert!(
            ended.is_none_or(|ended| ended.elapsed() < HOME_LATE),
            "crdt {crdt}, {other:?}: NO HOME {HOME_LATE:?} after the end of the take-in"
        );
        assert!(
            began.elapsed() < Duration::from_secs(100),
            "crdt {crdt}, {other:?}: the take-in does not end"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let late = "SELECT count(*) AS n FROM block WHERE id LIKE 'block:late-page-%'";
    let late = count(&app.engine, late).await;
    eprintln!(
        "[home] crdt {crdt}, {other:?}: Home came after {:.1?} with {late} of {OTHER_FILES} other \
         pages, the take-in ended before: {}",
        began.elapsed(),
        ended.is_some()
    );
    assert_eq!(home, Value::String(JOURNALS.into()));
    let bad = format!("SELECT count(*) AS n FROM block WHERE content = '{BAD_WORD}'");
    assert_eq!(
        count(&app.engine, &bad).await,
        0,
        "the bad file was no bad one"
    );
    release.send_replace(true);
    app.stop().await;
}

macro_rules! home_comes {
    ($($name:ident: $crdt:expr, $other:ident;)*) => {
        $(#[tokio::test(flavor = "multi_thread")]
        async fn $name() { home_comes_with_the_take_in($crdt, Other::$other).await; })*
    };
}

home_comes! {
    home_comes_with_the_take_in_all_good_sql: false, AllGood;
    home_comes_with_the_take_in_all_good_loro: true, AllGood;
    home_comes_with_the_take_in_no_text_sql: false, NoText;
    home_comes_with_the_take_in_no_text_loro: true, NoText;
    home_comes_with_the_take_in_unreadable_sql: false, Unreadable;
    home_comes_with_the_take_in_unreadable_loro: true, Unreadable;
    home_comes_with_the_take_in_hangs_sql: false, Hangs;
    home_comes_with_the_take_in_hangs_loro: true, Hangs;
}
