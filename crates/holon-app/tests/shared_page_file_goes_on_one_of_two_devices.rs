//! The file of a shared page, or of a shared block, goes and comes back with
//! the same text on one of two devices, as `git checkout` away and back does.
//! No line leaves the page, on either device.
//!
//! Two sessions of the app with real files, the watcher of the system, and the
//! real sync between them.
//!
//! Example-based: the input space is what is shared, whose file goes and where
//! a restart falls, and the tests run all of it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_api::repository::CoreOperations as _;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionChange;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_loro::DocScope;
use holon_loro::LoroDocumentStore;
use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
use holon_loro::loro_backend::LoroBackend;
use holon_loro::loro_share_backend::LoroShareBackend;
use holon_loro::loro_share_backend::SettleScope;
use holon_loro::share_credentials::ShareCredentials;
use holon_loro::share_identity::IdentitySlot;
use holon_loro::shared_tree::SharedTreeId;
use holon_loro::shared_tree::SharedTreeStore;

use crate::held_deletion::Hold;
use crate::held_deletion::HoldingOrdering;

const PAGE: &str = "block:notes-page";
const INBOX: &str = "block:own-inbox";
const INBOX_ORG: &str = "#+TITLE: Inbox\n#+ID: own-inbox-page\n\
     * Received notes\n:PROPERTIES:\n:ID: own-inbox\n:END:\n";
const HANG: Duration = Duration::from_secs(60);

/// The page, with `more` lines under its first note.
fn notes_org(more: usize) -> String {
    let headline = |stars: &str, text: &str, id: &str| {
        format!("{stars} {text}\n:PROPERTIES:\n:ID: {id}\n:END:\n")
    };
    let more: String = (0..more)
        .map(|n| headline("**", &format!("More {n}"), &format!("more-{n}")))
        .collect();
    [
        "#+ID: notes-page\n",
        &headline("*", "First note", "note-1"),
        &headline("**", "Nested note", "note-2"),
        &more,
        &headline("*", "Last note", "note-3"),
    ]
    .concat()
}

#[derive(Clone, Copy, Debug)]
enum Shared {
    Page,
    Block,
}

impl Shared {
    fn root(self) -> &'static str {
        match self {
            Shared::Page => PAGE,
            Shared::Block => "block:note-1",
        }
    }
    /// The ids of the shared lines, `more` of them besides the notes.
    fn lines(self, more: usize) -> Vec<String> {
        let notes: &[&str] = match self {
            Shared::Page => &["note-1", "note-2", "note-3"],
            Shared::Block => &["note-1", "note-2"],
        };
        let notes = notes.iter().map(|id| id.to_string());
        notes
            .chain((0..more).map(|n| format!("more-{n}")))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// The control: the file stays.
    Stays,
    Goes,
    /// The other person types in the page while the file goes.
    GoesWhileTyping,
    RestartThenGoes,
    GoesRestartBack,
    /// Holon stands still after the first line it deletes, the devices sync,
    /// and Holon goes on.
    GoesWithASyncInside,
    /// The control of the step above: it stands still, and nothing syncs.
    GoesWithAStop,
    /// The file is back with another first note.
    GoesBackChanged,
    /// The file of the ordinary page that holds the share goes.
    PageAroundGoes,
}

struct Device {
    name: &'static str,
    dir: PathBuf,
    app: Option<Booted>,
    raised: Vec<String>,
}

struct Booted {
    engine: Arc<holon::api::BackendEngine>,
    injector: fluxdi::Injector,
    hold: Arc<Hold>,
    bus: Arc<ConditionBus>,
    notices: holon_conditions::ConditionSubscription,
    _session: Arc<holon_frontend::FrontendSession>,
}

impl Device {
    async fn new(root: &Path, name: &'static str, file: &str, text: &str) -> Self {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("vault")).unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::write(dir.join("vault").join(file), text).unwrap();
        let mut device = Device {
            name,
            dir,
            app: None,
            raised: Vec::new(),
        };
        device.start().await;
        device
    }

    fn vault(&self) -> PathBuf {
        self.dir.join("vault")
    }

    fn app(&self) -> &Booted {
        self.app.as_ref().expect("the device runs")
    }

    async fn start(&mut self) {
        let state = self.dir.join("state");
        let bus = Arc::new(ConditionBus::new());
        let notices = bus.subscribe();
        // One in-memory keychain per folder, which a restart finds again.
        let namespace = self.dir.to_string_lossy().to_string();
        let hold = Arc::new(Hold::default());
        let held = hold.clone();
        let (session, engine, injector) = holon_app::new_from_config_with_di(
            HolonConfig {
                db_path: Some(state.join("holon.db")),
                vault: VaultConfig {
                    root: Some(self.vault()),
                },
                ..Default::default()
            },
            SessionConfig::new(
                holon_api::UiInfo::permissive(),
                Arc::new(holon_api::SystemClock),
            ),
            state,
            HashSet::new(),
            bus.clone(),
            move |injector| {
                let credentials = Arc::new(ShareCredentials::in_memory(&namespace));
                injector.override_provider::<ShareCredentials>(fluxdi::Provider::root(move |_| {
                    credentials.clone()
                }));
                let keys = holon_loro::device_key_custody::testing::shared_store(&namespace);
                injector.override_provider::<holon_secrets::DeviceKeychain>(
                    fluxdi::Provider::root(move |_| {
                        Arc::new(holon_secrets::DeviceKeychain(keys.clone()))
                    }),
                );
                HoldingOrdering::wrap_in(injector, held)
            },
            |injector| injector.clone(),
        )
        .await
        .expect("PRECONDITION: the app boots");
        injector
            .resolve::<holon_orgmode::VaultBacklogDrained>()
            .wait_drained()
            .await
            .expect("PRECONDITION: the vault is read in");
        injector
            .resolve::<Arc<IdentitySlot>>()
            .loaded()
            .await
            .expect("PRECONDITION: the device has a key");
        self.app = Some(Booted {
            engine,
            injector,
            hold,
            bus,
            notices,
            _session: session,
        });
    }

    async fn restart(&mut self) {
        self.stop().await;
        self.start().await;
    }

    async fn stop(&mut self) {
        self.collect_notices();
        let app = self.app.take().expect("the device runs");
        holon_app::shutdown_session(&app.injector)
            .await
            .expect("PRECONDITION: the session shuts down");
        drop(app);
    }

    /// A new start while the file sync still owes a write that it cannot make.
    async fn restart_unsettled(&mut self) {
        self.collect_notices();
        let app = self.app.take().expect("the device runs");
        holon_app::shutdown_session(&app.injector)
            .await
            .expect_err("PRECONDITION: the file sync owes a write");
        drop(app);
        self.start().await;
    }

    /// The one file that holds `line`, and its text.
    fn home_of(&self, line: &str) -> (PathBuf, String) {
        let id = format!(":ID: {line}\n");
        let mut homes = self.files();
        homes.retain(|_, text| text.contains(&id));
        assert_eq!(homes.len(), 1, "one file of {} holds {line}", self.name);
        homes.pop_first().unwrap()
    }

    fn collect_notices(&mut self) {
        let app = self.app.as_mut().expect("the device runs");
        loop {
            match app.notices.changes.try_recv() {
                Ok(ConditionChange::Raised(c)) => {
                    self.raised.push(format!("{}: {:?}", c.subject, c.reason))
                }
                Ok(ConditionChange::Cleared(_)) => {}
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => return,
                Err(e) => panic!("the notices of {}: {e}", self.name),
            }
        }
    }

    async fn op(&self, entity: &str, op: &str, params: &[(&str, &str)]) -> Option<String> {
        self.try_op(entity, op, params)
            .await
            .unwrap_or_else(|e| panic!("{entity}.{op} on {}: {e:#}", self.name))
    }

    async fn try_op(
        &self,
        entity: &str,
        op: &str,
        params: &[(&str, &str)],
    ) -> anyhow::Result<Option<String>> {
        let params = params
            .iter()
            .map(|(k, v)| ((*k).into(), Value::String((*v).to_string())))
            .collect();
        let outcome = self
            .app()
            .engine
            .execute_operation(&EntityName::new(entity), op, params, OpOrigin::User)
            .await?;
        let response = outcome.response.as_ref().and_then(Value::as_string);
        Ok(response.map(str::to_string))
    }

    async fn edit(&self, line: &str, text: &str) -> anyhow::Result<()> {
        let id = format!("block:{line}");
        let params = [("id", id.as_str()), ("field", "content"), ("value", text)];
        self.try_op("block", "set_field", &params).await.map(drop)
    }

    /// Until the notice that `file` is gone stands (`true`) or ended.
    async fn notice_of_gone(&self, file: &Path, stands: bool) {
        let kind = holon_conditions::ConditionKind::SHARED_PAGE_FILE_GONE;
        let subject = file.display().to_string();
        let now = || {
            let mut current = self.app().bus.current().into_iter();
            current.any(|c| c.reason.condition_kind() == kind && c.subject == subject)
        };
        let began = Instant::now();
        while now() != stands {
            assert!(
                began.elapsed() < HANG,
                "{} waits for the notice that {subject} is gone to {}",
                self.name,
                if stands { "come" } else { "end" }
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn shares(&self) -> Arc<LoroShareBackend> {
        let resolved = self.app().injector.resolve_async::<Arc<LoroShareBackend>>();
        (*resolved.await).clone()
    }

    /// Text by id, from the rows.
    async fn rows(&self) -> BTreeMap<String, String> {
        let sql = "SELECT id, content FROM block_raw";
        let rows = self
            .app()
            .engine
            .execute_query(sql.to_string(), HashMap::new(), None)
            .await
            .expect("read the rows");
        let field = |row: &holon_api::StorageEntity, key: &str| {
            let value = row.get(key).and_then(|v| v.as_string());
            value.map(str::to_string).unwrap_or_default()
        };
        rows.iter()
            .map(|row| (field(row, "id"), field(row, "content")))
            .collect()
    }

    /// Whether the table `file` has a row of `file`.
    async fn records(&self, file: &Path) -> bool {
        let row = file.strip_prefix(self.vault()).expect("in the vault");
        let id = holon_api::EntityUri::file(row.to_str().unwrap()).to_string();
        let rows = self
            .app()
            .engine
            .execute_query("SELECT id FROM file".to_string(), HashMap::new(), None)
            .await
            .expect("read the file rows");
        assert!(!rows.is_empty(), "each vault has a file");
        rows.iter()
            .any(|row| row.get("id").and_then(|v| v.as_string()) == Some(id.as_str()))
    }

    /// The page that Holon made on this device around a shared block.
    async fn page_around(&self, block: &str) -> String {
        let sql = format!("SELECT parent_id FROM block_raw WHERE id = '{block}'");
        let engine = &self.app().engine;
        let rows = engine
            .execute_query(sql, HashMap::new(), None)
            .await
            .expect("read the parent");
        let parent = rows[0].get("parent_id").and_then(|v| v.as_string());
        parent.expect("a parent").to_string()
    }

    fn files(&self) -> BTreeMap<PathBuf, String> {
        let mut files = BTreeMap::new();
        org_files_below(&self.vault(), &mut files);
        files
    }

    async fn in_loro(&self, lines: &[String]) -> BTreeSet<String> {
        let injector = &self.app().injector;
        let global = injector
            .resolve::<LoroDocumentStore>()
            .get_doc(DocScope::Global)
            .await
            .expect("the document");
        let trees = (*injector.resolve::<Arc<SharedTreeSyncManager>>()).clone();
        let loro = LoroBackend::from_document(global, Arc::new(holon_api::SystemClock))
            .with_shared_trees(trees as Arc<dyn SharedTreeStore>);
        let mut held = BTreeSet::new();
        for line in lines {
            match loro.get_block(&format!("block:{line}")).await {
                Ok(_) => drop(held.insert(line.clone())),
                Err(holon_api::ApiError::BlockNotFound { .. }) => {}
                Err(e) => panic!("read {line} on {}: {e}", self.name),
            }
        }
        held
    }

    async fn held(&self, lines: &[String]) -> Held {
        let rows = self.rows().await;
        let files = self.files();
        let ids_in_files: HashSet<&str> = files
            .values()
            .flat_map(|text| text.lines())
            .filter_map(|line| line.trim().strip_prefix(":ID: "))
            .collect();
        let of = |found: &dyn Fn(&str) -> bool| -> BTreeSet<String> {
            lines.iter().filter(|l| found(l)).cloned().collect()
        };
        Held {
            loro: self.in_loro(lines).await,
            rows: of(&|line| rows.contains_key(&format!("block:{line}"))),
            files: of(&|line| ids_in_files.contains(line)),
        }
    }

    /// Until neither the rows nor the files change for three seconds.
    async fn quiet(&self) {
        let workers = self.shares().await;
        tokio::time::timeout(
            HANG,
            workers.wait_for_workers_idle(SettleScope::IncludingSync),
        )
        .await
        .unwrap_or_else(|_| panic!("PRECONDITION: the workers of {} hang", self.name));
        let began = Instant::now();
        let mut before = (self.rows().await, self.files());
        let mut same = 0;
        while same < 6 {
            assert!(
                began.elapsed() < HANG,
                "PRECONDITION: {} does not settle",
                self.name
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
            let now = (self.rows().await, self.files());
            same = if now == before { same + 1 } else { 0 };
            before = now;
        }
    }

    /// A file written now is read: what follows is seen by the watcher.
    async fn watcher_reads(&self, tag: &str) {
        let line = format!("Read by the watcher {tag}");
        let file = self.vault().join(format!("Watched {tag}.org"));
        std::fs::write(file, format!("* {line}\n")).unwrap();
        let began = Instant::now();
        while !self.rows().await.values().any(|text| *text == line) {
            assert!(
                began.elapsed() < HANG,
                "PRECONDITION: the watcher of {} reads nothing",
                self.name
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn has_share(&self, tree: &SharedTreeId) -> bool {
        let trees = (*self.app().injector.resolve::<Arc<SharedTreeSyncManager>>()).clone();
        trees.get_doc(tree).is_some()
    }

    async fn dial(&self, tree: &SharedTreeId) -> String {
        match tokio::time::timeout(HANG, self.shares().await.sync_with_peers(tree)).await {
            Ok(Ok(reached)) => format!("{reached}"),
            Ok(Err(e)) => format!("error {e:#}"),
            Err(_) => panic!("PRECONDITION: the sync from {} hangs", self.name),
        }
    }
}

#[derive(Debug, PartialEq)]
struct Held {
    loro: BTreeSet<String>,
    rows: BTreeSet<String>,
    files: BTreeSet<String>,
}

impl Held {
    fn short(&self) -> String {
        let (loro, rows, files) = (self.loro.len(), self.rows.len(), self.files.len());
        format!("loro {loro} rows {rows} files {files}")
    }
}

fn org_files_below(dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap().to_string_lossy().starts_with('.') {
            continue;
        }
        if path.is_dir() {
            org_files_below(&path, out);
        } else if path.extension().is_some_and(|e| e == "org") {
            // A write-back can take the file away between the listing and the
            // read.
            match std::fs::read_to_string(&path) {
                Ok(text) => drop(out.insert(path, text)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => panic!("read {}: {e}", path.display()),
            }
        }
    }
}

/// Both devices are quiet and each has dialled the other. How many devices each
/// dial reached.
async fn exchange(a: &Device, b: &Device, tree: &SharedTreeId) -> String {
    a.quiet().await;
    b.quiet().await;
    // A dial to a device that has left the share waits for its long timeout.
    let mut dials = String::new();
    for device in [a, b] {
        let other = if device.name == "a" { b } else { a };
        dials += &match (device.has_share(tree).await, other.has_share(tree).await) {
            (true, true) => format!("{}>{} ", device.name, device.dial(tree).await),
            (true, false) => format!("{} alone in the share ", device.name),
            (false, _) => format!("{} not in the share ", device.name),
        };
    }
    a.quiet().await;
    b.quiet().await;
    dials
}

/// Two devices that share `shared`, and what each of them holds of it.
async fn devices_with_a_share(
    root: &Path,
    shared: Shared,
    more: usize,
) -> (Device, Device, SharedTreeId, Held) {
    let a = Device::new(root, "a", "Notes.org", &notes_org(more)).await;
    let b = Device::new(root, "b", "Inbox.org", INBOX_ORG).await;
    let lines = &shared.lines(more);

    let answer = a
        .op(
            "tree",
            "share_subtree",
            &[("id", shared.root()), ("retention", "none")],
        )
        .await
        .expect("a response");
    // The answer holds a secret, so no message prints it.
    let answer: serde_json::Value = serde_json::from_str(&answer).expect("JSON");
    let tree: SharedTreeId =
        serde_json::from_value(answer["shared_tree_id"].clone()).expect("the tree's id");
    let ticket = answer["ticket"].as_str().expect("a ticket");
    let accept = [("parent_id", INBOX), ("ticket", ticket)];
    b.op("tree", "accept_shared_subtree", &accept).await;
    exchange(&a, &b, &tree).await;

    let whole = a.held(lines).await;
    assert!(
        [&whole.loro, &whole.rows, &whole.files]
            .iter()
            .all(|held| held.len() == lines.len())
            && b.held(lines).await == whole,
        "PRECONDITION: both devices hold each line: A {whole:?}, B {:?}",
        b.held(lines).await
    );
    b.edit("note-2", "Edited on B")
        .await
        .expect("PRECONDITION: B edits");
    exchange(&a, &b, &tree).await;
    let on_a = a.files().values().any(|t| t.contains("Edited on B"));
    assert!(
        on_a && a.rows().await["block:note-2"] == "Edited on B",
        "PRECONDITION: an edit on B is on A"
    );
    (a, b, tree, whole)
}

async fn lines_stay(shared: Shared, recipients_file: bool, step: Step, more: usize) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (mut a, mut b, tree, whole) = devices_with_a_share(&root, shared, more).await;
    let lines = &shared.lines(more);

    let near = if recipients_file { &mut b } else { &mut a };
    if step == Step::RestartThenGoes {
        near.restart().await;
    }
    near.watcher_reads("one").await;
    near.quiet().await;
    a.collect_notices();
    b.collect_notices();
    a.raised.clear();
    b.raised.clear();

    let near = if recipients_file { &b } else { &a };
    let first = match step {
        Step::PageAroundGoes => "own-inbox",
        _ => "note-1",
    };
    let (file, text) = near.home_of(first);
    let far = if recipients_file { &a } else { &b };
    let gone = async {
        if step == Step::GoesWhileTyping {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let arrived = near.rows().await["block:note-2"].clone();
            assert!(
                arrived.starts_with("Typed"),
                "PRECONDITION: what is typed arrives here: {arrived:?}"
            );
        }
        if step == Step::Stays {
            return;
        }
        let stops = matches!(step, Step::GoesWithASyncInside | Step::GoesWithAStop);
        if stops {
            near.app().hold.arm();
        }
        std::fs::remove_file(&file).unwrap();
        tokio::select! {
            () = near.notice_of_gone(&file, true) => {}
            () = near.app().hold.reached() => {
                if step == Step::GoesWithASyncInside {
                    let reached = near.dial(&tree).await;
                    assert_eq!(reached, "1", "PRECONDITION: the sync reaches the other device");
                }
                near.app().hold.release();
            }
        }
    };
    let typing = async {
        for typed in 1.. {
            if step != Step::GoesWhileTyping {
                break;
            }
            far.edit("note-2", &format!("Typed {typed}"))
                .await
                .unwrap_or_else(|e| panic!("edit {typed} on the other device: {e:#}"));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        () = gone => {}
        () = typing => unreachable!("the typing does not end"),
    }

    let mut texts = BTreeMap::from([("note-2", "Edited there while away")]);
    far.edit("note-2", texts["note-2"])
        .await
        .expect("the other device edits");
    if step != Step::GoesBackChanged {
        texts.insert("note-1", "Edited here while away");
        near.edit("note-1", texts["note-1"])
            .await
            .expect("an edit without a file");
    }
    let dials_away = exchange(&a, &b, &tree).await;
    let away = (a.held(lines).await, b.held(lines).await);
    let is_away = !file.exists();
    if step == Step::GoesRestartBack {
        let near = if recipients_file { &mut b } else { &mut a };
        near.restart().await;
        near.watcher_reads("two").await;
        near.quiet().await;
        near.notice_of_gone(&file, true).await;
        assert!(!file.exists(), "the start wrote the file again");
    }
    let near = if recipients_file { &b } else { &a };
    let far = if recipients_file { &a } else { &b };
    let text = match step {
        Step::GoesBackChanged => {
            texts.insert("note-1", "Changed in the file");
            text.replacen("* First note", "* Changed in the file", 1)
        }
        _ => text,
    };
    if step != Step::Stays {
        std::fs::write(&file, &text).unwrap();
        near.notice_of_gone(&file, false).await;
    }
    let dials_back = exchange(&a, &b, &tree).await;
    let back = (a.held(lines).await, b.held(lines).await);
    println!(
        "S1 {shared:?} file-of={} {step:?} lines={} | away {is_away}: A {} B {} [{dials_away}] | back: A {} B {} [{dials_back}]",
        near.name,
        lines.len(),
        away.0.short(),
        away.1.short(),
        back.0.short(),
        back.1.short(),
    );
    assert!(
        back.0 == whole && back.1 == whole,
        "LINES LOST: A {:?}, B {:?}",
        back.0.short(),
        back.1.short()
    );
    assert_eq!(is_away, step != Step::Stays, "Holon wrote the file again");
    for held in [&away.0, &away.1] {
        assert!(
            held.loro == whole.loro && held.rows == whole.rows,
            "lines go while the file is away: {}",
            held.short()
        );
    }
    for device in [&a, &b] {
        let rows = device.rows().await;
        let files = device.files();
        for (line, text) in &texts {
            assert_eq!(
                rows[&format!("block:{line}")],
                *text,
                "{line} on {}",
                device.name
            );
            assert!(
                files
                    .values()
                    .any(|file| file.contains(&format!("* {text}\n"))),
                "no file of {} holds {text:?}: {files:?}",
                device.name
            );
        }
    }
    far.edit("note-2", "Edited there after")
        .await
        .expect("the other device edits");
    exchange(&a, &b, &tree).await;
    assert_eq!(
        near.rows().await["block:note-2"],
        "Edited there after",
        "the share goes on"
    );
}

fn check(shared: Shared, recipients_file: bool, step: Step, more: usize) {
    run(lines_stay(shared, recipients_file, step, more));
}

fn run(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

/// The control of [`Step::PageAroundGoes`]: beside a share, a page without one
/// goes with its file, on this device only.
#[test]
fn a_page_without_a_share_goes_with_its_file() {
    run(async {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (a, b, _, whole) = devices_with_a_share(&root, Shared::Page, 0).await;
        b.watcher_reads("one").await;
        b.quiet().await;
        std::fs::remove_file(b.vault().join("Watched one.org")).unwrap();
        let began = Instant::now();
        let line = "Read by the watcher one".to_string();
        while b.rows().await.values().any(|text| *text == line) {
            assert!(began.elapsed() < HANG, "the page stays without its file");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        b.quiet().await;
        let lines = &Shared::Page.lines(0);
        assert!(a.held(lines).await == whole && b.held(lines).await == whole);
    });
}

/// A person deletes the shared page in Holon on one device while the other
/// person types. The lines go here, and not one deletion goes into the shared
/// document.
async fn a_delete_in_holon_stays_here(shared: Shared, recipient_deletes: bool, more: usize) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (a, b, tree, whole) = devices_with_a_share(&root, shared, more).await;
    let lines = &shared.lines(more);
    let (near, far) = if recipient_deletes {
        (&b, &a)
    } else {
        (&a, &b)
    };
    near.quiet().await;
    let trees = (*near.app().injector.resolve::<Arc<SharedTreeSyncManager>>()).clone();
    let document = trees.get_doc(&tree).expect("the shared document");
    let in_document = || {
        holon_loro::loro_backend::snapshot_blocks_from_doc(&document)
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>()
    };
    let before = in_document();
    let page = match shared {
        Shared::Page => PAGE.to_string(),
        Shared::Block => near.page_around("block:note-1").await,
    };

    let deleted = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let arrived = near.rows().await["block:note-2"].clone();
        assert!(
            arrived.starts_with("Typed"),
            "PRECONDITION: what is typed arrives here: {arrived:?}"
        );
        near.op("block", "delete_subtree", &[("id", &page)]).await;
    };
    let typing = async {
        for typed in 1.. {
            far.edit("note-2", &format!("Typed {typed}"))
                .await
                .unwrap_or_else(|e| panic!("edit {typed} on the other device: {e:#}"));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        () = deleted => {}
        () = typing => unreachable!("the typing does not end"),
    }
    let dials = exchange(&a, &b, &tree).await;
    let (here, there) = (near.held(lines).await, far.held(lines).await);
    println!(
        "S6 {shared:?} by={} lines={} | here {} there {} [{dials}]",
        near.name,
        lines.len(),
        here.short(),
        there.short()
    );
    assert_eq!(
        in_document(),
        before,
        "a deletion is in the shared document"
    );
    assert!(
        there == whole,
        "LINES LOST: the other device {}",
        there.short()
    );
    assert_eq!(
        here.short(),
        "loro 0 rows 0 files 0",
        "the delete is done here"
    );
}

/// What else happens around a file that goes and comes back unchanged.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Around {
    /// It goes while Holon is closed on that device.
    GoesWhileClosed,
    /// It went and came back once before, and nobody edited anything.
    WentBefore,
    /// The other person gives the page another name while the file is away.
    Renamed,
    /// The same, and this device starts again before the file is back.
    RenamedThenRestart,
    /// It comes back under another name.
    BackElsewhere,
    /// The same, and this device starts again before the file is back.
    BackElsewhereAfterRestart,
}

async fn lines_stay_around(shared: Shared, recipients_file: bool, around: Around) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (mut a, mut b, tree, whole) = devices_with_a_share(&root, shared, 0).await;
    let lines = &shared.lines(0);
    let (near, far) = if recipients_file {
        (&mut b, &a)
    } else {
        (&mut a, &b)
    };
    near.watcher_reads("one").await;
    near.quiet().await;
    let (file, text) = near.home_of("note-1");
    if around == Around::WentBefore {
        std::fs::remove_file(&file).unwrap();
        near.notice_of_gone(&file, true).await;
        std::fs::write(&file, &text).unwrap();
        near.notice_of_gone(&file, false).await;
        near.quiet().await;
    }

    if around == Around::GoesWhileClosed {
        near.stop().await;
        std::fs::remove_file(&file).unwrap();
        near.start().await;
    } else {
        std::fs::remove_file(&file).unwrap();
    }
    near.notice_of_gone(&file, true).await;
    far.edit("note-2", "Edited there while away")
        .await
        .expect("the other device edits");
    let renames = matches!(around, Around::Renamed | Around::RenamedThenRestart);
    if renames {
        far.edit("notes-page", "Renamed there")
            .await
            .expect("the other device renames the page");
    }
    exchange(near, far, &tree).await;
    if matches!(
        around,
        Around::RenamedThenRestart | Around::BackElsewhereAfterRestart
    ) {
        near.restart().await;
        near.quiet().await;
        near.notice_of_gone(&file, true).await;
    }
    let holds_a_line = |text: &String| text.contains(":ID: note-1\n");
    assert!(
        !near.files().values().any(holds_a_line),
        "Holon wrote the page a file while its file is away: {:?}",
        near.files().keys()
    );

    let back_at = match around {
        Around::BackElsewhere | Around::BackElsewhereAfterRestart => {
            file.with_file_name("Put back here.org")
        }
        _ => file.clone(),
    };
    std::fs::write(&back_at, &text).unwrap();
    near.notice_of_gone(&file, false).await;
    exchange(near, far, &tree).await;
    let (here, there) = (near.held(lines).await, far.held(lines).await);
    assert!(
        here == whole && there == whole,
        "LINES LOST: here {}, there {}",
        here.short(),
        there.short()
    );
    let (home, now) = near.home_of("note-1");
    println!(
        "S4 {shared:?} {around:?}: {} -> {}",
        file.display(),
        home.display()
    );
    assert!(
        now.contains("* Edited there while away\n"),
        "the file holds the edit made meanwhile: {now}"
    );
    for device in [&*near, far] {
        let rows = device.rows().await;
        assert_eq!(rows["block:note-1"], "First note", "on {}", device.name);
        assert_eq!(
            rows["block:note-2"], "Edited there while away",
            "on {}",
            device.name
        );
        if renames {
            assert_eq!(rows[PAGE], "Renamed there", "on {}", device.name);
        }
    }
    far.edit("note-2", "Edited there after")
        .await
        .expect("the other device edits");
    exchange(near, far, &tree).await;
    assert!(
        near.home_of("note-1").1.contains("* Edited there after\n"),
        "the share goes on, and into the file"
    );
}

macro_rules! arounds {
    ($($name:ident: $shared:ident, $recipient:literal, $around:ident;)*) => {
        $(#[test]
        fn $name() {
            run(lines_stay_around(Shared::$shared, $recipient, Around::$around));
        })*
    };
}

arounds! {
    page_of_the_owner_goes_while_closed: Page, false, GoesWhileClosed;
    page_of_the_recipient_goes_while_closed: Page, true, GoesWhileClosed;
    block_of_the_owner_goes_while_closed: Block, false, GoesWhileClosed;
    block_of_the_recipient_goes_while_closed: Block, true, GoesWhileClosed;
    page_of_the_owner_went_before: Page, false, WentBefore;
    page_of_the_recipient_went_before: Page, true, WentBefore;
    block_of_the_recipient_went_before: Block, true, WentBefore;
    page_of_the_owner_renamed: Page, false, Renamed;
    page_of_the_recipient_renamed: Page, true, Renamed;
    page_of_the_owner_renamed_then_restart: Page, false, RenamedThenRestart;
    page_of_the_recipient_renamed_then_restart: Page, true, RenamedThenRestart;
    page_of_the_owner_back_elsewhere: Page, false, BackElsewhere;
    page_of_the_recipient_back_elsewhere: Page, true, BackElsewhere;
    block_of_the_recipient_back_elsewhere: Block, true, BackElsewhere;
    page_of_the_recipient_back_elsewhere_after_restart: Page, true, BackElsewhereAfterRestart;
}

/// The page leaves Holon while its file is away: the notice ends, the other
/// person keeps each line, and Holon keeps no record of the file.
async fn page_leaves_while_its_file_is_away(entity: &str, op: &str, restarts: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (a, mut b, tree, whole) = devices_with_a_share(&root, Shared::Page, 0).await;
    b.watcher_reads("one").await;
    b.quiet().await;
    let (file, _) = b.home_of("note-1");
    assert!(b.records(&file).await, "PRECONDITION: Holon has a record");
    std::fs::remove_file(&file).unwrap();
    b.notice_of_gone(&file, true).await;
    if restarts {
        b.restart().await;
        b.notice_of_gone(&file, true).await;
        assert!(b.records(&file).await, "the record of a shared page stays");
    }
    b.op(entity, op, &[("id", PAGE)]).await;
    b.notice_of_gone(&file, false).await;
    exchange(&a, &b, &tree).await;
    let lines = &Shared::Page.lines(0);
    assert_eq!(
        a.held(lines).await,
        whole,
        "the other person keeps the page"
    );
    assert_eq!(b.held(lines).await.short(), "loro 0 rows 0 files 0");
    b.quiet().await;
    assert!(!b.records(&file).await, "the record goes with the page");
    b.restart().await;
    b.quiet().await;
    assert!(!b.records(&file).await, "the record came back");
    assert_eq!(b.held(lines).await.short(), "loro 0 rows 0 files 0");
}

#[test]
fn page_deleted_in_holon_while_its_file_is_away() {
    run(page_leaves_while_its_file_is_away(
        "block",
        "delete_subtree",
        false,
    ));
}

#[test]
fn page_deleted_in_holon_while_its_file_is_away_restart() {
    run(page_leaves_while_its_file_is_away(
        "block",
        "delete_subtree",
        true,
    ));
}

#[test]
fn share_ends_while_its_file_is_away() {
    run(page_leaves_while_its_file_is_away("tree", "unshare", false));
}

#[test]
fn share_ends_while_its_file_is_away_restart() {
    run(page_leaves_while_its_file_is_away("tree", "unshare", true));
}

/// A page above a share stays when its file goes. The share ends while the file
/// is away: the page keeps its lines and the edits made meanwhile.
#[test]
fn share_below_a_page_ends_while_its_file_is_away() {
    run(async {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (a, mut b, tree, whole) = devices_with_a_share(&root, Shared::Page, 0).await;
        b.watcher_reads("one").await;
        b.quiet().await;
        let (file, text) = b.home_of("own-inbox");
        std::fs::remove_file(&file).unwrap();
        b.notice_of_gone(&file, true).await;
        b.edit("own-inbox", "Edited while away")
            .await
            .expect("an edit of the page");
        b.op("tree", "unshare", &[("id", PAGE)]).await;
        exchange(&a, &b, &tree).await;
        b.quiet().await;
        let row_of = async |b: &Device| b.rows().await.get(INBOX).cloned();
        b.restart().await;
        b.quiet().await;
        let kept = row_of(&b).await;
        assert_eq!(kept.as_deref(), Some("Edited while away"), "after a start");
        if !file.exists() {
            std::fs::write(&file, &text).unwrap();
        }
        b.notice_of_gone(&file, false).await;
        b.quiet().await;
        let kept = row_of(&b).await;
        assert_eq!(kept.as_deref(), Some("Edited while away"), "file back");
        let now = std::fs::read_to_string(&file).unwrap();
        assert!(now.contains("* Edited while away\n"), "in the file: {now}");
        assert_eq!(a.held(&Shared::Page.lines(0)).await, whole);
    });
}

/// A new file that is not the page of the missing file is no rename of it.
#[test]
fn another_new_file_is_not_the_missing_one() {
    run(async {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (a, b, _, whole) = devices_with_a_share(&root, Shared::Page, 0).await;
        b.watcher_reads("one").await;
        b.quiet().await;
        let (file, text) = b.home_of("note-1");
        std::fs::remove_file(&file).unwrap();
        b.notice_of_gone(&file, true).await;
        let new = |name: &str, head: &str| {
            let text = format!("{head}* New in {name}\n");
            std::fs::write(file.with_file_name(format!("{name}.org")), text).unwrap();
        };
        new("Other id", ":PROPERTIES:\n:ID: other-page\n:END:\n");
        new("No id", "");
        b.watcher_reads("two").await;
        b.quiet().await;
        let rows = b.rows().await;
        for name in ["Other id", "No id"] {
            let line = format!("New in {name}");
            assert!(
                rows.values().any(|text| *text == line),
                "{line} is not read"
            );
        }
        b.notice_of_gone(&file, true).await;
        assert!(!file.exists(), "Holon wrote the file again");
        let lines = &Shared::Page.lines(0);
        let here = b.held(lines).await;
        assert_eq!((&here.loro, &here.rows), (&whole.loro, &whole.rows));
        assert_eq!(a.held(lines).await, whole);
        std::fs::write(&file, &text).unwrap();
        b.notice_of_gone(&file, false).await;
        b.quiet().await;
        assert_eq!(b.held(lines).await, whole);
    });
}

/// Holon stops after it noted the first file of a page and before it wrote it:
/// this file is not gone, and the next start writes it.
#[cfg(feature = "crash-injection")]
#[test]
fn first_file_of_a_share_comes_after_a_stop() {
    run(async {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let a = Device::new(&root, "a", "Notes.org", &notes_org(0)).await;
        let mut b = Device::new(&root, "b", "Inbox.org", INBOX_ORG).await;
        let asked = [("id", PAGE), ("retention", "none")];
        let answer = a
            .op("tree", "share_subtree", &asked)
            .await
            .expect("a response");
        // The answer holds a secret, so no message prints it.
        let answer: serde_json::Value = serde_json::from_str(&answer).expect("JSON");
        a.quiet().await;
        b.quiet().await;
        holon_filesystem::crash_injection::arm("before_write_back");
        let ticket = answer["ticket"].as_str().expect("a ticket");
        let accept = [("parent_id", INBOX), ("ticket", ticket)];
        b.op("tree", "accept_shared_subtree", &accept).await;
        let began = Instant::now();
        while holon_filesystem::crash_injection::armed().is_some() {
            assert!(
                began.elapsed() < HANG,
                "PRECONDITION: the first write starts"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let holds_a_line = |text: &String| text.contains(":ID: note-1\n");
        b.quiet().await;
        assert!(
            !b.files().values().any(holds_a_line),
            "PRECONDITION: Holon stopped before the first write"
        );
        b.restart_unsettled().await;
        b.quiet().await;
        let (_, text) = b.home_of("note-1");
        assert!(text.contains(":ID: note-2\n"), "the whole page: {text}");
    });
}

macro_rules! deletes {
    ($($name:ident: $shared:ident, $recipient:literal, $more:literal;)*) => {
        $(#[test]
        fn $name() {
            run(a_delete_in_holon_stays_here(Shared::$shared, $recipient, $more));
        })*
    };
}

deletes! {
    page_deleted_in_holon_by_the_owner: Page, false, 0;
    page_deleted_in_holon_by_the_recipient: Page, true, 0;
    page_deleted_in_holon_by_the_owner_300: Page, false, 300;
    page_deleted_in_holon_by_the_recipient_300: Page, true, 300;
    block_deleted_in_holon_by_the_owner_300: Block, false, 300;
    block_deleted_in_holon_by_the_recipient_300: Block, true, 300;
}

macro_rules! cases {
    ($($(#[$known_red:meta])? $name:ident: $shared:ident, $recipients_file:literal, $step:ident, $more:literal;)*) => {
        $(#[test]
        $(#[$known_red])?
        fn $name() {
            check(Shared::$shared, $recipients_file, Step::$step, $more);
        })*
    };
}

cases! {
    // `should_panic` marks a known fault: a file of a shared block that is not as
    // Holon last read it is neither read nor written.
    page_of_the_owner_goes_back_changed: Page, false, GoesBackChanged, 0;
    page_of_the_recipient_goes_back_changed: Page, true, GoesBackChanged, 0;
    #[should_panic(expected = "note-1 on ")]
    block_of_the_owner_goes_back_changed: Block, false, GoesBackChanged, 0;
    #[should_panic(expected = "note-1 on ")]
    block_of_the_recipient_goes_back_changed: Block, true, GoesBackChanged, 0;
    page_around_a_page_goes: Page, true, PageAroundGoes, 0;
    page_around_a_block_goes: Block, true, PageAroundGoes, 0;
    page_of_the_owner_goes_with_a_sync_inside: Page, false, GoesWithASyncInside, 0;
    page_of_the_owner_goes_with_a_stop: Page, false, GoesWithAStop, 0;
    page_of_the_recipient_goes_with_a_sync_inside: Page, true, GoesWithASyncInside, 0;
    page_of_the_recipient_goes_with_a_stop: Page, true, GoesWithAStop, 0;
    block_of_the_owner_goes_with_a_sync_inside: Block, false, GoesWithASyncInside, 0;
    block_of_the_owner_goes_with_a_stop: Block, false, GoesWithAStop, 0;
    block_of_the_recipient_goes_with_a_sync_inside: Block, true, GoesWithASyncInside, 0;
    block_of_the_recipient_goes_with_a_stop: Block, true, GoesWithAStop, 0;
    page_of_the_owner_stays: Page, false, Stays, 0;
    page_of_the_owner_goes: Page, false, Goes, 0;
    page_of_the_owner_restart_then_goes: Page, false, RestartThenGoes, 0;
    page_of_the_owner_goes_restart_back: Page, false, GoesRestartBack, 0;
    page_of_the_recipient_stays: Page, true, Stays, 0;
    page_of_the_recipient_goes: Page, true, Goes, 0;
    page_of_the_recipient_restart_then_goes: Page, true, RestartThenGoes, 0;
    page_of_the_recipient_goes_restart_back: Page, true, GoesRestartBack, 0;
    block_of_the_owner_stays: Block, false, Stays, 0;
    block_of_the_owner_goes: Block, false, Goes, 0;
    block_of_the_owner_restart_then_goes: Block, false, RestartThenGoes, 0;
    block_of_the_owner_goes_restart_back: Block, false, GoesRestartBack, 0;
    block_of_the_recipient_stays: Block, true, Stays, 0;
    block_of_the_recipient_goes: Block, true, Goes, 0;
    block_of_the_recipient_restart_then_goes: Block, true, RestartThenGoes, 0;
    block_of_the_recipient_goes_restart_back: Block, true, GoesRestartBack, 0;
    page_of_the_owner_stays_1000: Page, false, Stays, 1000;
    page_of_the_owner_goes_1000: Page, false, Goes, 1000;
    page_of_the_recipient_goes_1000: Page, true, Goes, 1000;
    block_of_the_owner_goes_1000: Block, false, Goes, 1000;
    block_of_the_recipient_goes_1000: Block, true, Goes, 1000;
    page_of_the_owner_typing: Page, false, GoesWhileTyping, 0;
    page_of_the_recipient_typing: Page, true, GoesWhileTyping, 0;
    page_of_the_owner_typing_300: Page, false, GoesWhileTyping, 300;
    page_of_the_recipient_typing_300: Page, true, GoesWhileTyping, 300;
    #[should_panic(expected = "no file of a holds")]
    block_of_the_owner_typing_300: Block, false, GoesWhileTyping, 300;
    #[should_panic(expected = "no file of b holds")]
    block_of_the_recipient_typing_300: Block, true, GoesWhileTyping, 300;
    page_of_the_owner_typing_1000: Page, false, GoesWhileTyping, 1000;
    page_of_the_recipient_typing_1000: Page, true, GoesWhileTyping, 1000;
    #[should_panic(expected = "no file of a holds")]
    block_of_the_owner_typing_1000: Block, false, GoesWhileTyping, 1000;
    #[should_panic(expected = "no file of b holds")]
    block_of_the_recipient_typing_1000: Block, true, GoesWhileTyping, 1000;
}

/// A changed file of a shared block is not read. The line that a person changed
/// in it stays there, also after a restart, and nobody loses a line in Holon.
async fn changed_file_of_a_shared_block_keeps_its_line(recipients_file: bool) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (mut a, mut b, tree, whole) = devices_with_a_share(&root, Shared::Block, 0).await;
    let lines = &Shared::Block.lines(0);
    let (near, far) = if recipients_file {
        (&mut b, &a)
    } else {
        (&mut a, &b)
    };
    near.watcher_reads("one").await;
    near.quiet().await;
    let (file, text) = near.home_of("note-1");
    std::fs::remove_file(&file).unwrap();
    near.notice_of_gone(&file, true).await;
    let changed = text.replacen("* First note", "* Changed in the file", 1);
    std::fs::write(&file, &changed).unwrap();
    near.notice_of_gone(&file, false).await;
    far.edit("note-2", "Edited there after")
        .await
        .expect("the other device edits");
    exchange(near, far, &tree).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), changed);
    near.restart_unsettled().await;
    near.watcher_reads("two").await;
    near.quiet().await;
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        changed,
        "after the restart"
    );
    for device in [&*near, far] {
        let held = device.held(lines).await;
        assert!(
            held.loro == whole.loro && held.rows == whole.rows,
            "LINES LOST on {}: {}",
            device.name,
            held.short()
        );
        assert_eq!(
            device.rows().await["block:note-2"],
            "Edited there after",
            "on {}",
            device.name
        );
    }
}

#[test]
fn changed_file_of_a_shared_block_keeps_its_line_owner() {
    run(changed_file_of_a_shared_block_keeps_its_line(false));
}

#[test]
fn changed_file_of_a_shared_block_keeps_its_line_recipient() {
    run(changed_file_of_a_shared_block_keeps_its_line(true));
}
