//! A write of a shared page that a stop or a crash cut off after its exchange
//! ends the same way in a new process, which reads its record from the
//! database file, as in a restart inside one process, which may get the open
//! `Database` object of the session before it. One more start finds nothing
//! left to do.
//!
//! @pbt kind harness
//! @pbt covers open-write-new-process — the recorded exchange, the empty hash
//! and the Intent of a page that waits, read back from the database file
//!
//! Example-based: the input space is the two ways to end times the two ways to
//! start, and the test runs all of them. The length and the spelling of the
//! title are drawn in holon-filesystem (`a_long_title_is_written`); here are
//! the two that change the name of the slot.

use std::collections::HashMap;
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_api::capability::Consolidator;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionChange;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_filesystem::crash_injection as inject;
use holon_filesystem::crash_injection::ExchangeMoment;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_loro::owner_identity::OwnerCustody;
use holon_loro::share_credentials::ShareCredentials;
use holon_secrets::KeychainStore;

const SHARED: &str = "#+ID: rs-shared\n* First\n:PROPERTIES:\n:ID: \
                      rs-first\n:END:\n* Second\n:PROPERTIES:\n:ID: rs-second\n:END:\n";
const WAITING: &str = "#+TITLE: Waiting\n#+ID: rs-waiting\n* Third\n:PROPERTIES:\n:ID: \
                       rs-third\n:END:\n";
const HANG: Duration = Duration::from_secs(90);

/// The keychain outlives a process; here it is a folder.
struct FolderKeychain(PathBuf);

impl FolderKeychain {
    fn at(&self, account: &str) -> PathBuf {
        self.0.join(account.replace('/', "_"))
    }
}

impl KeychainStore for FolderKeychain {
    fn store(&self, account: &str, secret: &[u8]) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.0)?;
        Ok(std::fs::write(self.at(account), secret)?)
    }
    fn load(&self, account: &str) -> anyhow::Result<Option<Vec<u8>>> {
        match std::fs::read(self.at(account)) {
            Ok(secret) => Ok(Some(secret)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    fn delete(&self, account: &str) -> anyhow::Result<()> {
        match std::fs::remove_file(self.at(account)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
    fn reaches_machine_keychain(&self) -> bool {
        false
    }
}

#[derive(Clone)]
struct Place(PathBuf, String);

impl Place {
    fn vault(&self) -> PathBuf {
        self.0.join("vault")
    }
    fn state(&self) -> PathBuf {
        self.0.join("state")
    }
    fn page(&self) -> PathBuf {
        self.vault().join(format!("{}.org", self.1))
    }
    fn page_row(&self) -> String {
        holon_api::EntityUri::file(&format!("{}.org", self.1)).to_string()
    }
    fn waiting(&self) -> PathBuf {
        self.vault().join("waiting").join("Waiting.org")
    }
    fn waiting_folder_mode(&self, mode: u32) {
        let folder = self.vault().join("waiting");
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    fn slot(&self) -> PathBuf {
        holon_filesystem::fs_port::swap_temp_path(&self.page()).unwrap()
    }
    fn aside(&self) -> PathBuf {
        self.0.join("aside")
    }
    fn cut_off(&self) -> PathBuf {
        self.0.join("cut-off")
    }
}

struct Booted {
    engine: Arc<holon::api::BackendEngine>,
    injector: fluxdi::Injector,
    notices: holon_conditions::ConditionSubscription,
    _session: Arc<holon_frontend::FrontendSession>,
}

async fn boot(place: &Place) -> Booted {
    let state = place.state();
    let keys: Arc<dyn KeychainStore> = Arc::new(FolderKeychain(place.0.join("keys")));
    let bus = Arc::new(ConditionBus::new());
    let notices = bus.subscribe();
    let (session, engine, injector) = holon_app::new_from_config_with_di(
        HolonConfig {
            db_path: Some(state.join("holon.db")),
            vault: VaultConfig {
                root: Some(place.vault()),
            },
            ..Default::default()
        },
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            Arc::new(holon_api::SystemClock),
        ),
        state,
        HashSet::new(),
        bus,
        move |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            let credentials = Arc::new(ShareCredentials::with_stores(
                keys.clone(),
                OwnerCustody::with_keychain(keys.clone(), "owner/rs"),
            ));
            injector.override_provider::<ShareCredentials>(fluxdi::Provider::root(move |_| {
                credentials.clone()
            }));
            injector.override_provider::<holon_secrets::DeviceKeychain>(fluxdi::Provider::root(
                move |_| Arc::new(holon_secrets::DeviceKeychain(keys.clone())),
            ));
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the shared wiring boots a session");
    injector
        .resolve::<holon_orgmode::VaultBacklogDrained>()
        .wait_drained()
        .await
        .expect("the vault is read in");
    Booted {
        engine,
        injector,
        notices,
        _session: session,
    }
}

async fn op(booted: &Booted, entity: &str, op: &str, params: &[(&str, &str)]) {
    let params = params
        .iter()
        .map(|(k, v)| ((*k).into(), Value::String((*v).to_string())))
        .collect::<HashMap<_, _>>();
    booted
        .engine
        .execute_operation(&EntityName::new(entity), op, params, OpOrigin::User)
        .await
        .unwrap_or_else(|e| panic!("{entity}.{op}: {e:#}"));
}

async fn edit(booted: &Booted, id: &str, value: &str) {
    let params = [("id", id), ("field", "content"), ("value", value)];
    op(booted, "block", "set_field", &params).await;
}

async fn wait_for(what: &str, mut reached: impl FnMut() -> bool) {
    let began = Instant::now();
    while !reached() {
        assert!(began.elapsed() < HANG, "never reached: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| format!("<{:?}>", e.kind()))
}

/// The `file` rows and the block texts as a fresh open of the database file
/// gives them. A copy has another inode, so no object of this process answers.
async fn stored(place: &Place) -> String {
    let rows = query(
        place,
        &[
            &format!(
                "SELECT id, document_id, content_hash = '', base_hash, exchange_inode FROM file \
                 WHERE id = '{}' OR id LIKE '%Waiting.org' ORDER BY id",
                place.page_row()
            ),
            "SELECT id, content FROM block_raw WHERE id LIKE 'block:rs-%' ORDER BY id",
        ],
    );
    rows.iter().map(|row| format!("{row}\n")).collect()
}

fn query(place: &Place, sql: &[&str]) -> Vec<String> {
    let copy = tempfile::tempdir().unwrap();
    for name in ["holon.db", "holon.db-wal"] {
        let from = place.state().join(name);
        if from.exists() {
            std::fs::copy(from, copy.path().join(name)).unwrap();
        }
    }
    let db = holon::storage::turso::TursoBackend::open_database(copy.path().join("holon.db"))
        .expect("open the copy");
    let conn = db
        .connect(holon::storage::turso::ConnectOpts::new())
        .unwrap();
    sql.iter()
        .flat_map(|sql| conn.prepare(*sql).unwrap().run_collect_rows().unwrap())
        .map(|row| format!("{row:?}"))
        .collect()
}

/// The open write is ended for good: each page row holds the hash and the base
/// of the file and no exchange, and no Intent file is left.
fn assert_nothing_open(place: &Place) {
    for (row, path) in [
        (place.page_row().as_str(), place.page()),
        ("file:waiting/Waiting.org", place.waiting()),
    ] {
        let page = text(&path);
        let read_in = format!(
            "{}\0{:?}\0{page}",
            holon_filesystem::RENDERER_VERSION,
            Consolidator::Upstream
        );
        let found = query(
            place,
            &[&format!(
                "SELECT content_hash = '{}', base_hash = '{}', exchange_inode IS NULL \
                 FROM file WHERE id = '{row}'",
                BaseSidecars::hash(&read_in),
                BaseSidecars::hash(&page),
            )],
        );
        assert_eq!(
            found,
            ["[Numeric(Integer(1)), Numeric(Integer(1)), Numeric(Integer(1))]"],
            "{row}: hash of the page, base of the page, no exchange\n{page}"
        );
    }
    let mut bases = Vec::new();
    files_below(&place.vault().join(".holon/bases"), &mut bases);
    assert!(!bases.is_empty(), "no merge base is stored");
    bases.retain(|f| f.extension().is_some_and(|e| e == "intent"));
    assert!(bases.is_empty(), "an Intent is left: {bases:?}");
}

/// Each page, merge base and kept copy with what a write of it changes. Not
/// the writer lock and `.loro`, which each session writes for itself.
fn vault_files(place: &Place) -> Vec<String> {
    let mut files = Vec::new();
    files_below(&place.vault(), &mut files);
    files.retain(|f| !f.ends_with("writer.lock") && !f.starts_with(place.vault().join(".loro")));
    files.sort();
    files
        .iter()
        .map(|f| {
            let meta = std::fs::metadata(f).unwrap();
            let (ino, s, ns) = (meta.ino(), meta.mtime(), meta.mtime_nsec());
            format!("{} inode {ino} written {s}.{ns}: {}", f.display(), text(f))
        })
        .collect()
}

/// The session up to the point where the exchange of the shared page is
/// recorded and done and its slot is not read. `stays` keeps the write there
/// for a kill of the process; without it a folder takes the place of the slot,
/// so this session cannot end the write.
async fn first_session(place: &Place, stays: bool) -> Booted {
    let booted = boot(place).await;
    let share = [("id", "block:rs-shared"), ("retention", "none")];
    op(&booted, "tree", "share_subtree", &share).await;
    edit(&booted, "block:rs-first", "First before").await;
    wait_for("the first write of the shared page", || {
        text(&place.page()).contains("First before")
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;

    // No new file can come into the folder, so the write of its page fails and
    // stays open.
    place.waiting_folder_mode(0o555);
    assert!(
        std::fs::write(place.waiting().with_extension("probe"), "").is_err(),
        "this user writes into a read-only folder, so no page waits"
    );
    edit(&booted, "block:rs-third", "Third edited").await;
    let intents = || {
        std::fs::read_dir(place.vault().join(".holon/bases")).is_ok_and(|entries| {
            entries
                .filter_map(|e| std::fs::read_to_string(e.unwrap().path()).ok())
                .any(|t| t.contains("Third edited"))
        })
    };
    wait_for("the Intent of the page that waits", intents).await;

    inject::act_in_exchanges_of(
        place.page(),
        ExchangeMoment::BeforeTheExchange,
        Arc::new(|page| {
            let saved = text(page).replace("* Second\n", "* Second saved by the user\n");
            std::fs::write(page, saved).unwrap();
        }),
    );
    let at = place.clone();
    let once = AtomicBool::new(false);
    inject::act_in_exchanges_of(
        place.page(),
        ExchangeMoment::BeforeTheRead,
        Arc::new(move |_| {
            if once.swap(true, Ordering::SeqCst) {
                return;
            }
            if !stays {
                std::fs::rename(at.slot(), at.aside()).unwrap();
                std::fs::create_dir(at.slot()).unwrap();
            }
            std::fs::write(at.cut_off(), "").unwrap();
            if stays {
                loop {
                    std::thread::park();
                }
            }
        }),
    );
    edit(&booted, "block:rs-first", "First edited").await;
    wait_for("the exchange", || place.cut_off().exists()).await;
    booted
}

/// Put the slot back and make the folder writable: what stays is what the
/// cut-off write left.
async fn between(place: &Place, tag: &str) {
    if place.aside().exists() {
        std::fs::remove_dir(place.slot()).unwrap();
        std::fs::rename(place.aside(), place.slot()).unwrap();
    }
    place.waiting_folder_mode(0o755);
    println!(
        "RS {tag} BETWEEN slot inode {}\nstore:\n{}page:\n{}slot:\n{}waiting:\n{}",
        std::fs::metadata(place.slot()).unwrap().ino(),
        stored(place).await,
        text(&place.page()),
        text(&place.slot()),
        text(&place.waiting()),
    );
}

/// Start, settle, stop. The notices that it raised.
async fn later_session(place: &Place) -> Vec<String> {
    let mut booted = boot(place).await;
    let mut before = String::new();
    let mut same = 0;
    let began = Instant::now();
    while same < 6 {
        assert!(began.elapsed() < HANG, "the session does not settle");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = format!("{}{}", text(&place.page()), text(&place.waiting()));
        same = if now == before { same + 1 } else { 0 };
        before = now;
    }
    holon_app::shutdown_session(&booted.injector)
        .await
        .expect("the session shuts down");
    let mut raised = Vec::new();
    loop {
        match booted.notices.changes.try_recv() {
            Ok(ConditionChange::Raised(notice)) => raised.push(format!("{notice:?}")),
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                panic!("{n} notices were not read")
            }
            Err(_) => break,
        }
    }
    println!("RS notices: {raised:?}");
    raised
}

fn files_below(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_below(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// What the second session left. The share id and the hashes are of the run,
/// so the rows give only whether a hash and a record are there.
async fn outcome(place: &Place) -> String {
    let mut files = Vec::new();
    files_below(&place.0, &mut files);
    let mut holders: Vec<String> = files
        .iter()
        .filter(|f| {
            let is_text = f.extension().is_some_and(|e| e == "org") || f.starts_with(place.vault());
            is_text && !f.components().any(|c| c.as_os_str() == "bases")
        })
        .filter(|f| text(f).contains("saved by the user"))
        .map(|f| match *f == place.page() {
            true => "the page".to_string(),
            false => format!("a copy: {}", text(f).replace('\n', " | ")),
        })
        .collect();
    holders.sort();
    let mut kept = Vec::new();
    files_below(&place.vault().join(".holon/kept"), &mut kept);
    let kept: Vec<String> = kept.iter().map(|f| text(f)).collect();
    let lines = |path: &Path| {
        text(path)
            .lines()
            .filter(|l| !l.contains("shared-tree-id"))
            .map(|l| format!("{l}\n"))
            .collect::<String>()
    };
    let store: String = stored(place)
        .await
        .lines()
        .filter(|l| l.contains("block:rs-") && !l.contains(".org"))
        .map(|l| format!("{l}\n"))
        .collect();
    format!(
        "page:\n{}slot: {}\nwaiting:\n{}save in: {holders:?}\nkept copies: {kept:?}\nstore:\n{store}",
        lines(&place.page()),
        text(&place.slot()),
        lines(&place.waiting()),
    )
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
}

/// Not a check of its own: the sessions of the test below, each in a process
/// that the test starts.
#[test]
fn session_process() {
    let Ok(dir) = std::env::var("RS_DIR") else {
        return;
    };
    let role = std::env::var("RS_ROLE").unwrap();
    let place = Place(PathBuf::from(dir), std::env::var("RS_TITLE").unwrap());
    runtime().block_on(async {
        match role.as_str() {
            "stop" => {
                let first = first_session(&place, false).await;
                let stopped = holon_app::shutdown_session(&first.injector).await;
                println!("RS stop: {:?}", stopped.map_err(|e| format!("{e:#}")));
            }
            "crash" => {
                let _first = first_session(&place, true).await;
                std::future::pending::<()>().await;
            }
            "second" => {
                later_session(&place).await;
            }
            "third" => assert_eq!(later_session(&place).await, Vec::<String>::new()),
            "stop-inside" | "crash-inside" => {
                let first = first_session(&place, false).await;
                let ended = match role.as_str() {
                    "stop-inside" => holon_app::shutdown_session(&first.injector).await,
                    _ => holon_app::kill_session(&first.injector).await,
                };
                println!("RS {role}: {:?}", ended.map_err(|e| format!("{e:#}")));
                drop(first);
                inject::stop_acting_in_exchanges_of(&place.page());
                between(&place, &role).await;
                later_session(&place).await;
            }
            other => panic!("no role {other}"),
        }
    });
}

fn process(place: &Place, role: &str) -> Child {
    let log = std::fs::File::create(place.0.join(format!("{role}.log"))).unwrap();
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "real_new_start_reads_the_open_write::session_process",
        ])
        .arg("--nocapture")
        .env("RS_DIR", &place.0)
        .env("RS_TITLE", &place.1)
        .env("RS_ROLE", role)
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap()
}

fn log_of(place: &Place, role: &str) -> String {
    let log = text(&place.0.join(format!("{role}.log")));
    let from = log.len().saturating_sub(6000);
    let from = (from..).find(|i| log.is_char_boundary(*i)).unwrap();
    log[from..].to_string()
}

fn ends_well(place: &Place, role: &str) {
    let status = process(place, role).wait().unwrap();
    println!("RS process {role} ended: {status}");
    for line in log_of(place, role).lines().filter(|l| l.starts_with("RS ")) {
        println!("{line}");
    }
    assert!(status.success(), "{role}: {}", log_of(place, role));
}

fn new_place(title: &str) -> (tempfile::TempDir, Place) {
    let dir = tempfile::tempdir().unwrap();
    let place = Place(std::fs::canonicalize(dir.path()).unwrap(), title.into());
    std::fs::create_dir_all(place.waiting().parent().unwrap()).unwrap();
    std::fs::create_dir_all(place.state()).unwrap();
    std::fs::write(place.page(), format!("#+TITLE: {title}\n{SHARED}")).unwrap();
    std::fs::write(place.waiting(), WAITING).unwrap();
    (dir, place)
}

fn new_process_ends_the_write_as_a_restart_inside_does(end: &str, title: &str) {
    let rt = runtime();
    let (_dir, place) = new_place(title);
    if end == "crash" {
        let mut first = process(&place, "crash");
        let began = Instant::now();
        while !place.cut_off().exists() {
            assert!(
                first.try_wait().unwrap().is_none() && began.elapsed() < HANG * 2,
                "the first process did not reach the exchange: {}",
                log_of(&place, "crash")
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        first.kill().unwrap();
        let status = first.wait().unwrap();
        println!("RS process crash ended: {status}");
        assert_eq!(status.signal(), Some(9));
    } else {
        ends_well(&place, "stop");
    }
    rt.block_on(between(&place, end));
    let slot = std::fs::metadata(place.slot()).unwrap().ino();
    let left = rt.block_on(stored(&place));
    assert!(
        left.contains(&slot.to_string()),
        "no row records the file at the slot, inode {slot}:\n{left}"
    );
    ends_well(&place, "second");
    let new = rt.block_on(outcome(&place));
    println!("RS {end}, NEW PROCESS:\n{new}");
    assert!(
        new.contains("save in: [\"the page\"]")
            && new.contains("kept copies: []")
            && new.contains("slot: <NotFound>"),
        "the save is not back on the page only:\n{new}"
    );
    assert_nothing_open(&place);
    let files = vault_files(&place);
    ends_well(&place, "third");
    assert_eq!(vault_files(&place), files, "a start without a change wrote");
    assert_eq!(rt.block_on(outcome(&place)), new);
    assert_nothing_open(&place);

    let (_dir, place) = new_place(title);
    let inside = format!("{end}-inside");
    ends_well(&place, &inside);
    println!("RS {inside} log:\n{}", log_of(&place, &inside));
    let old = rt.block_on(outcome(&place));
    println!("RS {end}, INSIDE ONE PROCESS:\n{old}");
    assert_nothing_open(&place);

    assert_eq!(new, old, "the new process and the restart inside differ");
    for part in [
        "* First edited\n",
        "* Second saved by the user\n",
        "* Third edited\n",
    ] {
        assert!(new.contains(part), "{part:?} is in no file:\n{new}");
    }
}

#[test]
fn after_a_stop() {
    new_process_ends_the_write_as_a_restart_inside_does("stop", "Shared");
}

#[test]
fn after_a_kill() {
    new_process_ends_the_write_as_a_restart_inside_does("crash", "Shared");
}

/// The name of the page fits the file system, that of its exchange slot does
/// not when it holds the whole title.
#[test]
fn after_a_kill_with_a_long_title() {
    new_process_ends_the_write_as_a_restart_inside_does("crash", &"a".repeat(245));
}

/// A Mac names one file by the composed and the decomposed letters, and only
/// the composed title leaves room for the full name of the slot there.
#[test]
fn after_a_kill_with_a_long_title_in_two_spellings() {
    let title = format!(
        "{}{}{}",
        "a".repeat(230),
        "\u{e4}".repeat(2),
        "a\u{308}".repeat(3)
    );
    new_process_ends_the_write_as_a_restart_inside_does("crash", &title);
}
