//! A write of a shared page that a stop or a crash cut off after its exchange
//! ends the same way in a new process, which reads its record from the
//! database file, as in a restart inside one process, which may get the open
//! `Database` object of the session before it. One more start finds nothing
//! left to do.
//!
//! @pbt kind harness
//! @pbt covers open-write-new-process — the record of an open write, its slot
//! and the edit of a page that waits, read back from the database file
//!
//! Example-based: the input space is the two ways to end times the two ways to
//! start, and the test runs all of them. Two titles more leave no room in the
//! name of the page for an ending that a write could add to it. On a disk
//! without the exchange a write has four steps more, and a kill comes at each
//! and at the last one. On each kind of disk one kill comes before the first
//! step at the page itself.
//! `HOLON_EXCHANGE_FOLDERS=<folder>=exchanges:<folder>=refuses` names the disks
//! of these vaults; only one that exchanges needs the switch.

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
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionChange;
use holon_file_sync::file_port::FilePort;
use holon_file_sync_ports::disk::DiskFiles;
use holon_file_sync_ports::disk::Seams;
use holon_file_sync_ports::disk::Step;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_loro::owner_identity::OwnerCustody;
use holon_loro::share_credentials::ShareCredentials;
use holon_orgmode::di::OrgModeConfig;
use holon_secrets::KeychainStore;

const SHARED: &str = "#+ID: rs-shared\n* First\n:PROPERTIES:\n:ID: \
                      rs-first\n:END:\n* Second\n:PROPERTIES:\n:ID: rs-second\n:END:\n";
const WAITING: &str = "#+TITLE: Waiting\n#+ID: rs-waiting\n* Third\n:PROPERTIES:\n:ID: \
                       rs-third\n:END:\n";
const SAVED: &str = "* Second saved by the user\n";
const NOTICE: &str = "RS notice: ";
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
struct Place {
    /// What is not in the vault: the store, the keys and the logs.
    dir: PathBuf,
    vault: PathBuf,
    /// Of the shared page.
    title: String,
    /// The step at which its write is cut off.
    cut: Step,
    /// The disk of the vault can exchange, and the port is told not to.
    switched: bool,
}

impl Place {
    fn vault(&self) -> PathBuf {
        self.vault.clone()
    }
    fn state(&self) -> PathBuf {
        self.dir.join("state")
    }
    fn page(&self) -> PathBuf {
        self.vault().join(format!("{}.org", self.title))
    }
    fn page_row(&self) -> String {
        holon_api::EntityUri::file(&format!("{}.org", self.title)).to_string()
    }
    fn waiting(&self) -> PathBuf {
        self.vault().join("waiting").join("Waiting.org")
    }
    fn waiting_folder_mode(&self, mode: u32) {
        let folder = self.vault().join("waiting");
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    /// The slot of the write that was cut off.
    fn slot(&self) -> PathBuf {
        PathBuf::from(std::fs::read_to_string(self.cut_off()).unwrap())
    }
    fn aside(&self) -> PathBuf {
        self.dir.join("aside")
    }
    fn cut_off(&self) -> PathBuf {
        self.dir.join("cut-off")
    }
}

/// Whether `cut` is a step of a write with the exchange.
fn by_exchange(cut: Step) -> bool {
    matches!(cut, Step::Staged | Step::Moved)
}

/// Whether a write that is cut off at `cut` left the page as it was.
fn before_the_page(cut: Step) -> bool {
    matches!(cut, Step::Staged | Step::Spare)
}

/// Cuts off the write that brings "First edited" to the shared page. The user
/// saves the page just before the exchange. After it, `stays` keeps the write
/// there for a kill of the process; else a folder takes the place of the slot,
/// so this session cannot end the write.
struct CutOff {
    place: Place,
    stays: bool,
    now: Mutex<Cut>,
}

enum Cut {
    NotArmed,
    Armed,
    Staged(PathBuf),
}

impl CutOff {
    fn at(&self, step: Step) {
        let mut now = self.now.lock().unwrap();
        let page = self.place.page();
        // Without the exchange the program saves through its open file, which
        // is in the slot now.
        if step == Step::Off && matches!(*now, Cut::Armed) && !page.exists() {
            let mut slots = Vec::new();
            files_below(&self.place.vault().join(".holon/slots"), &mut slots);
            let slot = (slots.into_iter())
                .find(|slot| text(slot).contains("* First before\n"))
                .expect("the page is in a slot");
            let saved = text(&slot).replace("* Second\n", SAVED);
            assert!(saved.contains(SAVED), "no line to edit:\n{saved}");
            std::fs::write(&slot, saved).unwrap();
            *now = Cut::Staged(slot);
        }
        if !matches!(*now, Cut::NotArmed) {
            println!("RS step {step:?}");
        }
        let page_as_it_was = step == self.place.cut && before_the_page(step);
        if (step == Step::Staged || page_as_it_was) && matches!(*now, Cut::Armed) {
            if let Some(slot) = self.save_before_the_write() {
                *now = Cut::Staged(slot);
            }
        }
        match (step, &*now) {
            (step, Cut::Staged(slot))
                if step == self.place.cut && (page_as_it_was || text(slot).contains(SAVED)) =>
            {
                if !self.stays {
                    std::fs::rename(slot, self.place.aside()).unwrap();
                    std::fs::create_dir(slot).unwrap();
                }
                let half = self.place.dir.join("cut-off-half");
                std::fs::write(&half, slot.to_str().unwrap()).unwrap();
                std::fs::rename(half, self.place.cut_off()).unwrap();
                *now = Cut::NotArmed;
                drop(now);
                if self.stays {
                    loop {
                        std::thread::park();
                    }
                }
            }
            _ => {}
        }
    }

    /// The user saves the page when "First edited" is in a slot: this slot.
    fn save_before_the_write(&self) -> Option<PathBuf> {
        let mut slots = Vec::new();
        files_below(&self.place.vault().join(".holon/slots"), &mut slots);
        let slot = (slots.into_iter()).find(|slot| text(slot).contains("* First edited\n"))?;
        let page = self.place.page();
        let saved = text(&page).replace("* Second\n", SAVED);
        assert!(saved.contains(SAVED), "no line to edit:\n{saved}");
        std::fs::write(page, saved).unwrap();
        Some(slot)
    }
}

struct Booted {
    engine: Arc<holon::api::BackendEngine>,
    injector: fluxdi::Injector,
    notices: holon_conditions::ConditionSubscription,
    _session: Arc<holon_frontend::FrontendSession>,
}

async fn boot(place: &Place, cut_off: Option<Arc<CutOff>>) -> Booted {
    let state = place.state();
    let no_exchange = place.switched;
    let keys: Arc<dyn KeychainStore> = Arc::new(FolderKeychain(place.dir.join("keys")));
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
            if cut_off.is_some() || no_exchange {
                injector.override_provider::<dyn FilePort>(fluxdi::Provider::root(move |r| {
                    let cut_off = cut_off.clone();
                    let seams = Seams {
                        no_exchange,
                        at_step: cut_off.map(|c| Box::new(move |step| c.at(step)) as _),
                        ..Seams::default()
                    };
                    let root = &r.resolve::<OrgModeConfig>().root_directory;
                    Arc::new(DiskFiles::with_seams(root, ["org"], seams)) as Arc<dyn FilePort>
                }));
            }
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the shared wiring boots a session");
    injector
        .resolve_async::<holon_app::file_sync::FileSyncStarted>()
        .await
        .handle
        .wait_at_rest()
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

/// The slots of the open writes and the block texts as a fresh open of the
/// database file gives them. A copy has another inode, so no object of this
/// process answers.
async fn stored(place: &Place) -> String {
    let rows = query(
        place,
        &[
            &format!(
                "SELECT id, json_extract(record, '$.row.Record.open_write.slot') FROM file_sync \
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

/// The open write is ended for good: the record of each page has the text of
/// its file as the last sync and no open write, and no Intent file is left.
fn assert_nothing_open(place: &Place) {
    for (row, path) in [
        (place.page_row().as_str(), place.page()),
        ("file:waiting/Waiting.org", place.waiting()),
    ] {
        let page = text(&path);
        let found = query(
            place,
            &[&format!(
                "SELECT json_extract(record, '$.row.Record.base.Known.hash') = '{}', \
                 json_type(record, '$.row.Record.open_write') = 'null' \
                 FROM file_sync WHERE id = '{row}'",
                BaseSidecars::hash(&page),
            )],
        );
        assert_eq!(
            found,
            ["[Numeric(Integer(1)), Numeric(Integer(1))]"],
            "{row}: the page is the last sync, no open write\n{page}"
        );
    }
    let mut bases = Vec::new();
    files_below(&place.vault().join(".holon/bases"), &mut bases);
    assert!(!bases.is_empty(), "no merge base is stored");
    bases.retain(|f| f.extension().is_some_and(|e| e == "intent"));
    assert!(bases.is_empty(), "an Intent is left: {bases:?}");
}

/// Each page, merge base and kept copy with what a write of it changes. Not
/// the writer lock and `.loro`, which each session writes for itself, and not
/// the slots, which go when their time is over.
fn vault_files(place: &Place) -> Vec<String> {
    let mut files = Vec::new();
    files_below(&place.vault(), &mut files);
    files.retain(|f| {
        !f.ends_with("writer.lock")
            && ![".loro", ".holon/slots"]
                .iter()
                .any(|dir| f.starts_with(place.vault().join(dir)))
    });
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

/// The session up to the point where [`CutOff`] has the write of the shared
/// page, while another page waits with an edit.
async fn first_session(place: &Place, stays: bool) -> Booted {
    let cut_off = Arc::new(CutOff {
        place: place.clone(),
        stays,
        now: Mutex::new(Cut::NotArmed),
    });
    let booted = boot(place, Some(cut_off.clone())).await;
    let share = [("id", "block:rs-shared"), ("retention", "none")];
    op(&booted, "tree", "share_subtree", &share).await;
    edit(&booted, "block:rs-first", "First before").await;
    wait_for("the first write of the shared page", || {
        text(&place.page()).contains("First before")
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;

    // No new file can come into the folder, so its page cannot be written.
    place.waiting_folder_mode(0o555);
    assert!(
        std::fs::write(place.waiting().with_extension("probe"), "").is_err(),
        "this user writes into a read-only folder, so no page waits"
    );
    edit(&booted, "block:rs-third", "Third edited").await;
    let sync = booted
        .injector
        .resolve_async::<holon_app::file_sync::FileSyncStarted>()
        .await;
    wait_for("the page that cannot be written is named", || {
        let state = sync.handle.state();
        let state = state.borrow();
        (state.not_written.iter()).any(|page| page.file == "waiting/Waiting.org")
    })
    .await;

    *cut_off.now.lock().unwrap() = Cut::Armed;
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
        "RS {tag} BETWEEN slot {}\nstore:\n{}page:\n{}slot:\n{}waiting:\n{}",
        place.slot().display(),
        stored(place).await,
        text(&place.page()),
        text(&place.slot()),
        text(&place.waiting()),
    );
}

/// Start, settle, stop. The log has each notice that it raised.
async fn later_session(place: &Place) {
    let mut booted = boot(place, None).await;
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
    let mut raised = 0;
    loop {
        match booted.notices.changes.try_recv() {
            Ok(ConditionChange::Raised(notice)) => {
                raised += 1;
                println!("{NOTICE}{notice:?}");
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                panic!("{n} notices were not read")
            }
            Err(_) => break,
        }
    }
    println!("RS notices raised: {raised}");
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
    files_below(&place.dir, &mut files);
    files_below(&place.vault, &mut files);
    let mut holders: Vec<String> = files
        .iter()
        .filter(|f| {
            let is_text = f.extension().is_some_and(|e| e == "org") || f.starts_with(place.vault());
            is_text
                && !f
                    .components()
                    .any(|c| c.as_os_str() == "bases" || c.as_os_str() == "slots")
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
        "page:\n{}waiting:\n{}save in: {holders:?}\nkept copies: {kept:?}\nstore:\n{store}",
        lines(&place.page()),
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
    let cut = match std::env::var("RS_CUT").unwrap().as_str() {
        "Moved" => Step::Moved,
        "Staged" => Step::Staged,
        "Spare" => Step::Spare,
        "Off" => Step::Off,
        "Created" => Step::Created,
        "Written" => Step::Written,
        "Synced" => Step::Synced,
        other => panic!("no cut at {other}"),
    };
    let place = Place {
        dir: PathBuf::from(dir),
        vault: PathBuf::from(std::env::var_os("RS_VAULT").unwrap()),
        title: std::env::var("RS_TITLE").unwrap(),
        cut,
        switched: std::env::var("RS_SWITCHED").unwrap() == "true",
    };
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
            "second" | "third" => later_session(&place).await,
            "stop-inside" | "crash-inside" => {
                let first = first_session(&place, false).await;
                let ended = match role.as_str() {
                    "stop-inside" => holon_app::shutdown_session(&first.injector).await,
                    #[cfg(feature = "crash-injection")]
                    "crash-inside" => holon_app::kill_session(&first.injector).await,
                    other => panic!("{other} needs the feature crash-injection"),
                };
                println!("RS {role}: {:?}", ended.map_err(|e| format!("{e:#}")));
                drop(first);
                between(&place, &role).await;
                later_session(&place).await;
            }
            other => panic!("no role {other}"),
        }
    });
}

fn process(place: &Place, role: &str) -> Child {
    let log = std::fs::File::create(place.dir.join(format!("{role}.log"))).unwrap();
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "real_new_start_reads_the_open_write::session_process",
        ])
        .arg("--nocapture")
        .env("RS_DIR", &place.dir)
        .env("RS_VAULT", &place.vault)
        .env("RS_SWITCHED", place.switched.to_string())
        .env("RS_TITLE", &place.title)
        .env("RS_ROLE", role)
        .env("RS_CUT", format!("{:?}", place.cut))
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap()
}

fn log_of(place: &Place, role: &str) -> String {
    let log = text(&place.dir.join(format!("{role}.log")));
    let from = log.len().saturating_sub(6000);
    let from = (from..).find(|i| log.is_char_boundary(*i)).unwrap();
    log[from..].to_string()
}

/// The notices that the session `role` raised.
fn notices(place: &Place, role: &str) -> Vec<String> {
    let log = text(&place.dir.join(format!("{role}.log")));
    let notices: Vec<String> = (log.lines())
        .filter_map(|line| line.strip_prefix(NOTICE))
        .map(String::from)
        .collect();
    let all = format!("\nRS notices raised: {}\n", notices.len());
    assert!(log.contains(&all), "a notice is not in the log:\n{log}");
    notices
}

fn ends_well(place: &Place, role: &str) {
    let status = process(place, role).wait().unwrap();
    println!("RS process {role} ended: {status}");
    for line in log_of(place, role).lines().filter(|l| l.starts_with("RS ")) {
        println!("{line}");
    }
    assert!(status.success(), "{role}: {}", log_of(place, role));
}

/// A disk for the vault, and whether it can exchange two files.
type Disk = (PathBuf, bool);

#[cfg(feature = "crash-injection")]
fn disks() -> Vec<Disk> {
    let Ok(list) = std::env::var("HOLON_EXCHANGE_FOLDERS") else {
        return vec![(std::env::temp_dir(), true)];
    };
    list.split(':')
        .map(|entry| match entry.rsplit_once('=') {
            Some((path, "exchanges")) => (path.into(), true),
            Some((path, "refuses")) => (path.into(), false),
            _ => panic!("no <folder>=exchanges|refuses: {entry}"),
        })
        .collect()
}

fn new_place(title: &str, cut: Step, disk: &Disk) -> ([tempfile::TempDir; 2], Place) {
    let dir = tempfile::tempdir().unwrap();
    let on_disk = tempfile::tempdir_in(&disk.0).unwrap();
    let place = Place {
        dir: std::fs::canonicalize(dir.path()).unwrap(),
        vault: (std::fs::canonicalize(on_disk.path()).unwrap()).join("vault"),
        title: title.into(),
        cut,
        switched: !by_exchange(cut) && disk.1,
    };
    std::fs::create_dir_all(place.waiting().parent().unwrap()).unwrap();
    std::fs::create_dir_all(place.state()).unwrap();
    std::fs::write(place.page(), format!("#+TITLE: {title}\n{SHARED}")).unwrap();
    std::fs::write(place.waiting(), WAITING).unwrap();
    ([dir, on_disk], place)
}

/// What a new process made of the write that was cut off at `cut`.
fn new_process_ends_the_write(end: &str, title: &str, cut: Step, disk: &Disk) -> String {
    let rt = runtime();
    let (_dirs, place) = new_place(title, cut, disk);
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
        let log = log_of(&place, "crash");
        let steps: Vec<_> = (log.lines())
            .filter_map(|l| l.strip_prefix("RS step "))
            .collect();
        println!(
            "RS vault {}, switched {}, killed at {cut:?}, steps {steps:?}",
            place.vault.display(),
            place.switched
        );
        assert_eq!(!by_exchange(cut), steps.contains(&"Spare"), "the other way");
    } else {
        ends_well(&place, "stop");
    }
    rt.block_on(between(&place, end));
    let at_the_cut = text(&place.page());
    let slot = place.slot();
    let slot = slot.strip_prefix(place.vault()).unwrap().to_str().unwrap();
    let left = rt.block_on(stored(&place));
    assert!(
        left.contains(slot),
        "no record has the open write with the slot {slot}:\n{left}"
    );
    ends_well(&place, "second");
    let new = rt.block_on(outcome(&place));
    println!("RS {end}, NEW PROCESS:\n{new}");
    let only_on_the_page = new.contains("save in: [\"the page\"]\nkept copies: []\n");
    // Known gap: the start keeps a needless copy of a page that was saved after
    // its last sync. Only this one text is right.
    let and_in_the_one_copy = before_the_page(cut) && {
        for part in ["* First before\n", SAVED] {
            assert!(at_the_cut.contains(part), "no {part:?}:\n{at_the_cut}");
        }
        let copy = format!("a copy: {}", at_the_cut.replace('\n', " | "));
        new.contains(&format!(
            "save in: {:?}\nkept copies: {:?}\n",
            [copy.as_str(), "the page"],
            [&at_the_cut]
        ))
    };
    println!("RS killed at {cut:?}, a needless copy: {and_in_the_one_copy}");
    assert!(
        only_on_the_page || and_in_the_one_copy,
        "the save is not back on the page only:\n{new}"
    );
    assert_nothing_open(&place);
    let files = vault_files(&place);
    ends_well(&place, "third");
    // The notice of a kept copy stands until the user closes it.
    let mut still_told = Vec::new();
    if and_in_the_one_copy {
        let mut copies = Vec::new();
        files_below(&place.vault().join(".holon/kept"), &mut copies);
        let [copy] = &copies[..] else {
            panic!("not one copy: {copies:?}");
        };
        let copy = copy.strip_prefix(place.vault()).unwrap().to_str().unwrap();
        still_told = notices(&place, "second");
        still_told.retain(|notice| notice.contains("kind: KeptCopy"));
        assert!(
            still_told.len() == 1 && still_told[0].contains(&format!("body: [{copy:?}]")),
            "not one notice of {copy}: {still_told:?}"
        );
    }
    assert_eq!(notices(&place, "third"), still_told, "the third start");
    let files_after_third = vault_files(&place);
    assert_eq!(rt.block_on(outcome(&place)), new);
    assert_nothing_open(&place);
    assert_eq!(files_after_third, files, "a start without a change wrote");
    for part in ["* First edited\n", SAVED, "* Third edited\n"] {
        assert!(new.contains(part), "{part:?} is in no file:\n{new}");
    }
    new
}

fn new_process_ends_the_write_as_a_restart_inside_does(end: &str, title: &str) {
    let disk = (std::env::temp_dir(), true);
    let new = new_process_ends_the_write(end, title, Step::Moved, &disk);
    let rt = runtime();
    let (_dirs, place) = new_place(title, Step::Moved, &disk);
    let inside = format!("{end}-inside");
    ends_well(&place, &inside);
    println!("RS {inside} log:\n{}", log_of(&place, &inside));
    let old = rt.block_on(outcome(&place));
    println!("RS {end}, INSIDE ONE PROCESS:\n{old}");
    assert_nothing_open(&place);

    assert_eq!(new, old, "the new process and the restart inside differ");
}

#[test]
fn after_a_stop() {
    new_process_ends_the_write_as_a_restart_inside_does("stop", "Shared");
}

#[cfg(feature = "crash-injection")]
#[test]
fn after_a_kill() {
    new_process_ends_the_write_as_a_restart_inside_does("crash", "Shared");
}

#[cfg(feature = "crash-injection")]
fn a_kill_without_the_exchange(cut: Step) {
    for disk in disks() {
        new_process_ends_the_write("crash", "Shared", cut, &disk);
    }
}

/// The process dies with the new text in the slot and the page as it was, on a
/// disk with the exchange.
#[cfg(feature = "crash-injection")]
#[test]
fn after_a_kill_before_the_exchange() {
    let disk = (std::env::temp_dir(), true);
    new_process_ends_the_write("crash", "Shared", Step::Staged, &disk);
}

/// The process dies with the spare file in the slot and the page as it was.
#[cfg(feature = "crash-injection")]
#[test]
fn after_a_kill_without_the_exchange_spare_file() {
    a_kill_without_the_exchange(Step::Spare);
}

/// The process dies with nothing at the path of the page.
#[cfg(feature = "crash-injection")]
#[test]
fn after_a_kill_without_the_exchange_page_off() {
    a_kill_without_the_exchange(Step::Off);
}

/// The process dies with an empty file at the path of the page.
#[cfg(feature = "crash-injection")]
#[test]
fn after_a_kill_without_the_exchange_empty_page() {
    a_kill_without_the_exchange(Step::Created);
}

/// The process dies when the new page is whole, before Holon reads the slot.
#[cfg(feature = "crash-injection")]
#[test]
fn after_a_kill_without_the_exchange_page_written() {
    a_kill_without_the_exchange(Step::Written);
}

/// The process dies when the folders are on the device too.
#[cfg(feature = "crash-injection")]
#[test]
fn after_a_kill_without_the_exchange_folders_synced() {
    a_kill_without_the_exchange(Step::Synced);
}

/// The name of the page fits the file system, a longer one does not.
#[cfg(feature = "crash-injection")]
#[test]
fn after_a_kill_with_a_long_title() {
    new_process_ends_the_write_as_a_restart_inside_does("crash", &"a".repeat(245));
}

/// A Mac names one file by the composed and the decomposed letters. The record
/// that the new process reads has the title as the folder gives it.
#[cfg(feature = "crash-injection")]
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
