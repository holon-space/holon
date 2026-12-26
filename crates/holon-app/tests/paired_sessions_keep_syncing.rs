//! Two paired devices, each a real session over its own vault, exchange their
//! edits from the start of the session to its stop, without a harness round.
//!
//! Fixed scripts, not drawn: what they add is the wiring of the engine into the
//! session. The drawn orders of edits, stops and kills run one layer below, in
//! `holon-loro-wiring/tests/paired_sync_engine.rs`.
//!
//! @pbt kind harness
//! @pbt covers paired-sessions-keep-syncing — edits reach the page files of
//! both sessions after a boot, and after a restart on the stored port

use std::collections::HashSet;
#[cfg(feature = "crash-injection")]
use std::panic::AssertUnwindSafe;
#[cfg(feature = "crash-injection")]
use std::panic::catch_unwind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_api::lifecycle::DEFAULT_SHUTDOWN_TIMEOUT;
use holon_api::lifecycle::SessionShutdown;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
#[cfg(feature = "crash-injection")]
use holon_core::cell_registry::EntityCellRegistry;
#[cfg(feature = "crash-injection")]
use holon_core::cell_registry::EntityCellRegistryExt;
use holon_core::storage::types::StorageEntity;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_frontend::reactive::BuilderServicesSlot;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::reactive::RenderInterpreterInjectorExt;
use holon_frontend::reactive::make_interpret_fn;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
#[cfg(feature = "crash-injection")]
use holon_loro::block_cell_registry::BlockCellRegistry;
use holon_loro::container_registry::ROOT_CONTAINER_ID;
use holon_loro::device_key_custody::testing::shared_store;
use holon_loro::fleet_roster::DeviceKey;
use holon_loro::fleet_roster::DeviceList;
use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
use holon_loro::loro_document_store::DocScope;
use holon_loro::share_credentials::ShareCredentials;
use holon_loro::share_identity::IdentitySlot;

const PAGE_ORG: &str = "* Paired page\n:PROPERTIES:\n:ID: paired-page\n:END:\n";
const BUDGET: Duration = Duration::from_secs(60);

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = tokio::time::Instant::now() + BUDGET;
    while !done() {
        assert!(tokio::time::Instant::now() < end, "not in time: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

struct Session {
    engine: Arc<holon::api::BackendEngine>,
    injector: fluxdi::Injector,
    session: Arc<holon_frontend::FrontendSession>,
}

impl Session {
    async fn op(&self, name: &str, params: &[(&str, &str)]) -> Option<Value> {
        self.entity_op("block", name, params).await
    }

    async fn entity_op(&self, entity: &str, name: &str, params: &[(&str, &str)]) -> Option<Value> {
        let params: StorageEntity = params
            .iter()
            .map(|(k, v)| ((*k).into(), Value::String((*v).into())))
            .collect();
        self.engine
            .execute_operation(&EntityName::new(entity), name, params, OpOrigin::User)
            .await
            .unwrap_or_else(|e| panic!("{entity}.{name}: {e:#}"))
            .response
    }

    async fn write(&self, id: &str, text: &str) {
        let id = format!("block:{id}");
        self.op(
            "create",
            &[
                ("id", &id),
                ("parent_id", "block:paired-page"),
                ("content", text),
            ],
        )
        .await;
    }

    async fn rewrite(&self, id: &str, text: &str) {
        let id = format!("block:{id}");
        self.op(
            "set_field",
            &[("id", &id), ("field", "content"), ("value", text)],
        )
        .await;
    }

    fn registered(&self) -> Vec<String> {
        self.injector.resolve::<SessionShutdown>().registered()
    }

    fn store(&self) -> LoroDocumentStore {
        (*self.injector.resolve::<LoroDocumentStore>()).clone()
    }

    async fn key(&self) -> DeviceKey {
        let slot = self.injector.resolve::<Arc<IdentitySlot>>();
        DeviceKey(slot.loaded().await.expect("the device key").public())
    }

    fn has_key(&self) -> bool {
        let slot = self.injector.resolve::<Arc<IdentitySlot>>();
        slot.ready().is_some()
    }

    async fn offers_rounds(&self) -> bool {
        let slot = self.injector.resolve::<Arc<IdentitySlot>>();
        let identity = slot.ready().expect("the device key");
        identity.advertiser().is_active(ROOT_CONTAINER_ID).await
    }

    fn raised(&self) -> Vec<String> {
        self.injector
            .resolve::<Arc<ConditionBus>>()
            .subscribe()
            .current
            .iter()
            .map(|c| c.condition_key().kind.to_string())
            .collect()
    }

    /// What a window shows as failed from now on.
    fn failures(&self) -> Arc<Mutex<Vec<String>>> {
        let shown: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = shown.clone();
        self.injector
            .resolve::<ReactiveEngine>()
            .set_op_failure_sink(Arc::new(move |text| sink.lock().unwrap().push(text)));
        shown
    }

    /// The text of a block as an open editor holds it.
    #[cfg(feature = "crash-injection")]
    async fn content_cell(&self, block: &str) -> holon_core::cell::Cell<String> {
        let cells = self.injector.resolve_async::<BlockCellRegistry>().await;
        let cells: &dyn EntityCellRegistry = cells.as_ref();
        let block = holon_api::EntityUri::parse(block).expect("a block id");
        cells
            .editable_field::<String>(&block, "content")
            .expect("the cell of the block")
    }

    async fn stop(self) {
        holon_app::shutdown_session(&self.injector)
            .await
            .expect("the session stops");
        assert_eq!(self.registered(), Vec::<String>::new());
    }
}

struct Device {
    vault: tempfile::TempDir,
    state: tempfile::TempDir,
}

impl Device {
    fn new() -> Self {
        Self {
            vault: tempfile::tempdir().expect("create the vault dir"),
            state: tempfile::tempdir().expect("create the state dir"),
        }
    }

    fn crdt_dir(&self) -> PathBuf {
        self.vault.path().join(".loro")
    }

    fn keychain(&self) -> Arc<holon_loro::device_key_custody::testing::FaultKeychainStore> {
        shared_store(&self.state.path().to_string_lossy())
    }

    async fn boot(&self) -> Session {
        self.boot_as(|config| config).await
    }

    async fn boot_as(&self, change: impl FnOnce(SessionConfig) -> SessionConfig) -> Session {
        let credentials = Arc::new(ShareCredentials::in_memory(
            &self.state.path().to_string_lossy(),
        ));
        let holon_config = HolonConfig {
            db_path: Some(self.state.path().join("holon.db")),
            vault: VaultConfig {
                root: Some(self.vault.path().to_path_buf()),
            },
            ..Default::default()
        };
        let (session, engine, injector) = crate::isolated_boot::new_from_config_with_di(
            holon_config,
            change(SessionConfig::new(
                holon_api::UiInfo::permissive(),
                Arc::new(holon_api::SystemClock),
            )),
            self.state.path().to_path_buf(),
            HashSet::new(),
            Arc::new(ConditionBus::new()),
            move |injector| {
                holon::testing::database_stuck_guard::report_database_stuck_in(injector);
                injector.override_provider::<ShareCredentials>(fluxdi::Provider::root(move |_| {
                    credentials.clone()
                }));
                let slot = injector.resolve::<BuilderServicesSlot>();
                injector.set_render_interpreter(make_interpret_fn(slot.0.clone()));
                Ok(())
            },
            |injector| injector.clone(),
        )
        .await
        .expect("the shared wiring boots a session");
        Session {
            engine,
            injector,
            session,
        }
    }

    /// The text of every page file of the vault.
    fn pages(&self) -> String {
        fn collect(dir: &Path, into: &mut String) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .expect("read a folder of the vault")
                .map(|e| e.expect("a folder entry").path())
                .collect();
            entries.sort();
            for path in entries {
                if path.is_dir() {
                    collect(&path, into);
                } else if path.extension().is_some_and(|e| e == "org") {
                    // A save swaps the file, so it can be gone for a moment.
                    if let Ok(text) = std::fs::read_to_string(&path) {
                        into.push_str(&text);
                    }
                }
            }
        }
        let mut text = String::new();
        collect(self.vault.path(), &mut text);
        text
    }

    /// The file `paired-peers.json`: this device's port and its peers.
    fn peers(&self) -> Option<serde_json::Value> {
        let bytes = std::fs::read(self.crdt_dir().join("paired-peers.json")).ok()?;
        Some(serde_json::from_slice(&bytes).expect("the peer addresses parse"))
    }

    fn port(&self) -> Option<u64> {
        self.peers()?["port"].as_u64()
    }

    /// The document that the store of this stopped device holds on the disk.
    #[cfg(feature = "crash-injection")]
    async fn stored(&self) -> String {
        let (doc, _) = LoroDocumentStore::new(self.crdt_dir())
            .read_persisted(holon_loro::DocScope::Global)
            .await
            .expect("read the store on the disk");
        format!("{:?}", doc.get_deep_value())
    }

    async fn shows(&self, text: &str) {
        until(&format!("`{text}` in a page file"), || {
            self.pages().contains(text)
        })
        .await;
    }
}

/// Two devices that hold one store and list each other. No session runs, and
/// neither knows an address of the other. The pairing ops do not write the
/// lists, so this does.
async fn paired() -> (Device, Device, DeviceKey) {
    let (owner, joiner) = (Device::new(), Device::new());
    std::fs::write(owner.vault.path().join("page.org"), PAGE_ORG).expect("write the page");
    let (o, j) = (owner.boot().await, joiner.boot().await);
    let (owner_key, joiner_key) = (o.key().await, j.key().await);
    let lists = [&owner, &joiner].map(|d| DeviceList::open(&d.crdt_dir()).expect("the list"));
    lists[0].enroll(joiner_key, 0).expect("list the joiner");

    owner.shows("paired-page").await;
    assert!(!o.offers_rounds().await && owner.peers().is_none());
    let offer = o
        .entity_op("device", "pair_offer", &[("capability", "write")])
        .await
        .expect("the offer has a response");
    let offer: serde_json::Value =
        serde_json::from_str(offer.as_string().expect("a text")).expect("the offer is JSON");
    let invite = offer["invite"].as_str().expect("the offer has an invite");
    j.entity_op("device", "pair_with_owner", &[("invite", invite)])
        .await;
    lists[1].enroll(owner_key, 0).expect("list the owner");
    for (s, peer) in [(&o, joiner_key), (&j, owner_key)] {
        let versions = s.store().peer_versions().expect("the ledger");
        versions.enroll(peer).expect("a ledger row of the peer");
    }
    joiner.shows("paired-page").await;
    j.stop().await;
    o.stop().await;
    (owner, joiner, owner_key)
}

/// Boots both sessions of a pair. Only `joiner` is told an address, so the
/// owner reaches it by the round that the joiner's boot starts.
async fn boot_pair(owner: &Device, joiner: &Device, owner_key: DeviceKey) -> (Session, Session) {
    let o = owner.boot().await;
    until("the owner stores its port", || owner.port().is_some()).await;
    let port = owner.port().expect("a port");
    let address = serde_json::json!({
        "port": null,
        "peers": [{"id": owner_key, "addrs": [{"Ip": format!("127.0.0.1:{port}")}]}],
    });
    std::fs::write(
        joiner.crdt_dir().join("paired-peers.json"),
        address.to_string(),
    )
    .expect("write the owner's address");
    let j = joiner.boot().await;
    (o, j)
}

#[tokio::test(flavor = "multi_thread")]
async fn paired_sessions_exchange_edits_from_boot_to_stop() {
    let (owner, joiner, owner_key) = paired().await;
    let (o, j) = boot_pair(&owner, &joiner, owner_key).await;

    o.write("by-owner", "text of the owner").await;
    joiner.shows("text of the owner").await;
    j.write("by-joiner", "text of the joiner").await;
    owner.shows("text of the joiner").await;

    // The stopped session serves nothing: the other one says so.
    let port = owner.port();
    o.stop().await;
    j.rewrite("by-owner", "changed while the owner is away")
        .await;
    until("the notice of the device that is away", || {
        j.raised()
            .iter()
            .any(|k| k == ConditionKind::PEER_UNREACHABLE)
    })
    .await;

    // The boot does not wait for the keychain, and neither does a stop.
    owner.keychain().block();
    let o = owner.boot().await;
    assert!(!o.has_key(), "the boot waited for the keychain");
    assert!(!owner.pages().contains("changed while"));
    owner.keychain().clear_faults();
    owner.shows("changed while the owner is away").await;
    until("the notice goes", || {
        !j.raised()
            .iter()
            .any(|k| k == ConditionKind::PEER_UNREACHABLE)
    })
    .await;
    assert_eq!(owner.port(), port, "the owner left its port");
    j.rewrite("by-owner", "changed after the restart").await;
    owner.shows("changed after the restart").await;

    j.stop().await;
    o.stop().await;
    assert_eq!(owner.pages(), joiner.pages());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_does_not_wait_for_the_keychain() {
    let (owner, _joiner, _) = paired().await;
    owner.keychain().block();
    let o = owner.boot().await;
    assert!(!o.has_key(), "the boot waited for the keychain");
    let stopped = holon_app::shutdown_session(&o.injector).await;
    owner.keychain().clear_faults();
    stopped.expect("the session stops while the keychain waits");
}

/// The rounds and their notices end with the tasks of the session, not with the
/// device endpoint that a later step of the quit closes: a round between the
/// two would bring edits that no task writes into the page files.
#[tokio::test(flavor = "multi_thread")]
async fn the_rounds_end_with_the_tasks_of_the_session() {
    let (owner, joiner, owner_key) = paired().await;
    let (o, j) = boot_pair(&owner, &joiner, owner_key).await;
    o.write("by-owner", "text of the owner").await;
    joiner.shows("text of the owner").await;
    o.stop().await;
    j.write("by-joiner", "text of the joiner").await;
    joiner.shows("text of the joiner").await;
    let away = || {
        j.raised()
            .iter()
            .any(|k| k == ConditionKind::PEER_UNREACHABLE)
    };
    until("the notice of the device that is away", away).await;
    assert!(j.offers_rounds().await);

    j.injector
        .resolve::<SessionShutdown>()
        .shutdown(DEFAULT_SHUTDOWN_TIMEOUT)
        .await
        .expect("the tasks of the session end");
    assert!(!j.offers_rounds().await, "the session still serves rounds");
    assert!(!away(), "the notice outlives the rounds");
    holon_app::shutdown_session(&j.injector)
        .await
        .expect("the rest of the quit");
}

/// A store that was paired before the device list existed.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_without_a_device_list_is_disclosed_and_the_session_runs() {
    let (_owner, joiner, _) = paired().await;
    std::fs::remove_file(joiner.crdt_dir().join(holon_loro::fleet_roster::FILE_NAME))
        .expect("remove the list");
    let j = joiner.boot().await;
    until("the notice names the remedy", || {
        j.injector
            .resolve::<Arc<ConditionBus>>()
            .subscribe()
            .current
            .iter()
            .any(|c| {
                c.subject == ROOT_CONTAINER_ID
                    && matches!(&c.reason, ConditionKind::PairedSyncNotStarted { cause, store_broken: false }
                        if cause.contains("pair this device again"))
            })
    })
    .await;
    j.write("still-works", "an own edit").await;
    joiner.shows("an own edit").await;
    j.stop().await;
}

#[cfg(feature = "crash-injection")]
#[derive(Clone, Copy, Debug)]
enum Edit {
    Changed,
    New,
}

#[cfg(feature = "crash-injection")]
#[derive(Clone, Copy, Debug)]
enum Author {
    Holon,
    OutsideEditor,
}

#[cfg(feature = "crash-injection")]
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create the copy");
    for entry in std::fs::read_dir(from).expect("read the folder to copy") {
        let entry = entry.expect("a folder entry");
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy a file");
        }
    }
}

#[cfg(feature = "crash-injection")]
fn put_back(copy: &Path, dir: &Path) {
    std::fs::remove_dir_all(dir).expect("remove the newer folder");
    copy_dir(copy, dir);
}

/// The owner dies with an edit in its page file that its store never saved,
/// after a round gave the edit to the joiner. An edit of the outside editor
/// also has no row in the database, since the store is saved before the rows.
#[cfg(feature = "crash-injection")]
async fn dies_with_an_unsaved_edit(author: Author, edit: Edit) -> [String; 2] {
    let text = match edit {
        Edit::Changed => "an old line, changed",
        Edit::New => "a new line",
    };
    let (owner, joiner, owner_key) = paired().await;
    let (o, j) = boot_pair(&owner, &joiner, owner_key).await;
    o.write("old", "an old line").await;
    owner.shows("an old line").await;
    joiner.shows("an old line").await;
    o.stop().await;

    let aside = tempfile::tempdir().expect("create the copy's dir");
    let (store, rows) = (aside.path().join("loro"), aside.path().join("state"));
    copy_dir(&owner.crdt_dir(), &store);
    copy_dir(owner.state.path(), &rows);

    let page = owner.vault.path().join("page.org");
    let o = owner.boot().await;
    let mut as_saved = std::fs::read_to_string(&page).expect("read the page");
    match (author, edit) {
        (Author::Holon, Edit::Changed) => o.rewrite("old", text).await,
        (Author::Holon, Edit::New) => o.write("new", text).await,
        (Author::OutsideEditor, _) => {
            as_saved = match edit {
                Edit::Changed => as_saved.replace("an old line", text),
                Edit::New => format!("{as_saved}** {text}\n"),
            };
            std::fs::write(&page, &as_saved).expect("the editor saves the page");
        }
    }
    owner.shows(text).await;
    joiner.shows(text).await;
    holon_app::kill_session(&o.injector)
        .await
        .expect("the kill stops every task");
    drop(o);

    // The store is saved before the page file, so a kill alone cannot leave
    // Holon's own edit in the page file only.
    assert!(owner.stored().await.contains(text));
    put_back(&store, &owner.crdt_dir());
    if let Author::OutsideEditor = author {
        put_back(&rows, owner.state.path());
        std::fs::write(&page, &as_saved).expect("the page as the editor saved it");
    }
    let saved = owner.stored().await;
    assert!(saved.contains("an old line") && !saved.contains(text));
    assert!(owner.pages().contains(text));

    let o = owner.boot().await;
    o.write("owner-after", "typed by the owner after the restart")
        .await;
    joiner.shows("typed by the owner after the restart").await;
    j.write("joiner-after", "typed by the joiner after the restart")
        .await;
    owner.shows("typed by the joiner after the restart").await;
    j.stop().await;
    o.stop().await;
    [owner.pages(), joiner.pages()]
}

/// The edit of the outside editor shows twice, because the restarted owner
/// reads its page file before the joiner gives the edit back. That is allowed;
/// a lost edit and two different pages are not.
#[cfg(feature = "crash-injection")]
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_that_only_the_page_file_kept_survives_the_kill() {
    for author in [Author::Holon, Author::OutsideEditor] {
        for edit in [Edit::Changed, Edit::New] {
            let [owner, joiner] = dies_with_an_unsaved_edit(author, edit).await;
            let text = match edit {
                Edit::Changed => "** an old line, changed",
                Edit::New => "** a new line",
            };
            assert!(
                owner.contains(text),
                "{author:?} {edit:?} is lost:\n{owner}"
            );
            assert_eq!(owner, joiner, "{author:?} {edit:?}");
        }
    }
}

/// The outside editor changes a page of the stopped owner, and the joiner
/// changes the same page meanwhile. The restarted owner is held before it reads
/// its page files, until the joiner's first round is over.
#[cfg(feature = "crash-injection")]
#[tokio::test(flavor = "multi_thread")]
async fn the_page_files_are_read_before_the_first_round() {
    let (owner, joiner, owner_key) = paired().await;
    let (o, j) = boot_pair(&owner, &joiner, owner_key).await;
    o.write("one", "line one").await;
    o.write("two", "line two").await;
    joiner.shows("line two").await;
    owner.shows("line two").await;
    o.stop().await;

    j.rewrite("two", "line two of the joiner").await;
    j.write("three", "line three of the joiner").await;
    joiner.shows("line three of the joiner").await;
    j.stop().await;
    let page = owner.vault.path().join("page.org");
    let text = std::fs::read_to_string(&page).expect("read the page");
    let text = text.replace("line one", "line one of the editor");
    std::fs::write(&page, format!("{text}** line four of the editor\n"))
        .expect("the editor saves the page");

    let (at_scan, mut scan_held) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    holon_filesystem::crash_injection::act_at("initial_scan_ingest", move || {
        at_scan.send(()).expect("the test waits for the scan");
        tokio::task::block_in_place(|| released.recv()).expect("the test releases the scan");
    });
    let o = owner.boot_as(SessionConfig::without_wait).await;
    until("the scan is held", || scan_held.try_recv().is_ok()).await;
    until("the owner has its key", || o.has_key()).await;
    // The MCP server of the desktop app takes this handle while the scan runs,
    // and that starts the paired sync.
    o.injector
        .resolve_async::<holon_loro::LoroSyncControllerHandle>()
        .await;
    let doc = o
        .store()
        .get_doc(holon_loro::DocScope::Global)
        .await
        .expect("the document of the owner");
    let stored = |text: &str| format!("{:?}", doc.doc().get_deep_value()).contains(text);

    let j = joiner.boot().await;
    until("the joiner's first round is over", || {
        stored("of the joiner")
            || j.raised()
                .iter()
                .any(|k| k == ConditionKind::PEER_UNREACHABLE)
    })
    .await;
    assert!(!stored("of the editor"), "the scan is not held");
    assert!(!stored("of the joiner"), "a round ran before the scan");
    release.send(()).expect("the scan goes on");

    o.write("owner-after", "the last line of the owner").await;
    joiner.shows("the last line of the owner").await;
    j.write("joiner-after", "the last line of the joiner").await;
    owner.shows("the last line of the joiner").await;
    j.stop().await;
    o.stop().await;
    let pages = owner.pages();
    for text in [
        "line one of the editor",
        "line two of the joiner",
        "line three of the joiner",
        "line four of the editor",
    ] {
        assert_eq!(pages.matches(text).count(), 1, "`{text}` in:\n{pages}");
    }
    assert_eq!(pages, joiner.pages());
}

/// The next import into `doc` panics in the middle, as a fault of the document
/// library does: its locks are held at that moment.
fn panic_in_the_next_import(doc: &LoroDocument) -> (Arc<AtomicBool>, impl Sized + use<>) {
    let reached = Arc::new(AtomicBool::new(false));
    let subscription = doc.doc().subscribe_root(Arc::new({
        let reached = reached.clone();
        move |event| {
            if event.triggered_by.is_import() && !reached.swap(true, Ordering::SeqCst) {
                panic!("forced: a panic inside the import of a round");
            }
        }
    }));
    (reached, subscription)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Typed {
    /// The person types until the panic and no key after it.
    Before,
    After,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Quit,
    #[cfg(feature = "crash-injection")]
    Kill,
    /// The window reads the block after the panic, then the process dies.
    #[cfg(feature = "crash-injection")]
    ReadThenKill,
}

/// Keys into one block, as the editor sends them: each over the text that the
/// person sees, whatever the store answered before.
struct Editor {
    text: String,
    keys: usize,
}

impl Editor {
    async fn key(&mut self, s: &Session) -> anyhow::Result<()> {
        self.keys += 1;
        let before = self.text.clone();
        self.text = format!("{before} k{}", self.keys);
        crate::close_keeps_typed_text::type_text(&s.session, "block:first", &before, &self.text)
            .await
            .map(drop)
    }
}

/// A round panics on the joiner while a person types there. `dialled`: the
/// joiner's own round; else a round that the owner dialled.
async fn typed_text_survives_a_panic(dialled: bool, typed: Typed, end: End) {
    eprintln!("CASE dialled={dialled} typed={typed:?} end={end:?}");
    let (owner, joiner, owner_key) = paired().await;
    let (o, mut j) = boot_pair(&owner, &joiner, owner_key).await;
    o.write("first", "start").await;
    joiner.shows("start").await;
    if dialled {
        j.stop().await;
        o.write("second", "written while the joiner is away").await;
        owner.shows("written while the joiner is away").await;
        joiner.keychain().block();
        j = joiner.boot().await;
    }
    let failures = j.failures();
    #[cfg(feature = "crash-injection")]
    let shown_block = j.content_cell("block:first").await;
    let doc = j.store().get_doc(DocScope::Global).await.expect("the doc");
    let (reached, _subscription) = panic_in_the_next_import(&doc);
    drop(doc);
    let mut editor = Editor {
        text: "start".into(),
        keys: 0,
    };
    if typed == Typed::Before {
        editor
            .key(&j)
            .await
            .expect("the store takes text before the panic");
    }
    if dialled {
        joiner.keychain().clear_faults();
    } else {
        o.write("second", "the text that meets the panic").await;
    }
    let deadline = tokio::time::Instant::now() + BUDGET;
    while !reached.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "not in time: the panic"
        );
        if typed == Typed::Before {
            eprintln!("SENT before the panic: {:?}", editor.key(&j).await);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if typed == Typed::After {
        for _ in 0..3 {
            eprintln!("SENT after the panic: {:?}", editor.key(&j).await);
        }
        let shown = failures.lock().unwrap().clone();
        assert!(
            shown.iter().any(|notice| notice.contains(&editor.text)),
            "no notice names the text: {shown:?}"
        );
    }
    until("the notice that the sync ended", || {
        j.raised()
            .iter()
            .any(|k| k == ConditionKind::PAIRED_SYNC_NOT_STARTED)
    })
    .await;
    assert!(!j.offers_rounds().await, "the device still serves rounds");
    let bus = j.injector.resolve::<Arc<ConditionBus>>().subscribe();
    let ended = bus
        .current
        .iter()
        .find(|c| matches!(c.reason, ConditionKind::PairedSyncNotStarted { .. }))
        .expect("raised above");
    let ended = format!("{:?}", ended.reason.detail(&ended.subject));
    assert!(
        ended.contains("restart Holon") && !ended.contains("kept on this device"),
        "the notice promises what is not true: {ended}"
    );

    let stopped = match end {
        End::Quit => holon_app::shutdown_session(&j.injector).await,
        #[cfg(feature = "crash-injection")]
        End::Kill => holon_app::kill_session(&j.injector).await,
        #[cfg(feature = "crash-injection")]
        End::ReadThenKill => {
            let read = catch_unwind(AssertUnwindSafe(|| shown_block.current()));
            eprintln!("READ after the panic: {:?}", read.map_err(drop));
            holon_app::kill_session(&j.injector).await
        }
    };
    eprintln!("STOPPED {stopped:?}");
    drop(j);
    let file = joiner
        .state
        .path()
        .join(crate::close_keeps_typed_text::UNSAVED_FILE);
    let j = joiner.boot().await;
    let shown = j.failures().lock().unwrap().clone();
    assert_eq!(
        shown
            .iter()
            .any(|n| n.contains(&file.display().to_string())),
        file.exists(),
        "the start names the file when there is one: {shown:?}"
    );
    o.write("third", "after the restart").await;
    joiner.shows("after the restart").await;
    until("equal pages", || owner.pages() == joiner.pages()).await;
    let kept = crate::close_keeps_typed_text::unsaved_texts(&file);
    assert!(
        joiner.pages().contains(&editor.text)
            || kept.last().is_some_and(|text| text.value == editor.text),
        "`{}` is lost; the file: {kept:?}; the pages: {}",
        editor.text,
        joiner.pages()
    );
    j.stop().await;
    o.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn text_typed_before_a_panic_in_a_served_round_survives() {
    typed_text_survives_a_panic(false, Typed::Before, End::Quit).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn text_typed_after_a_panic_in_a_served_round_survives() {
    typed_text_survives_a_panic(false, Typed::After, End::Quit).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn text_typed_before_a_panic_in_a_dialled_round_survives() {
    typed_text_survives_a_panic(true, Typed::Before, End::Quit).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn text_typed_after_a_panic_in_a_dialled_round_survives() {
    typed_text_survives_a_panic(true, Typed::After, End::Quit).await;
}

#[cfg(feature = "crash-injection")]
#[tokio::test(flavor = "multi_thread")]
async fn text_typed_before_a_panic_survives_a_kill() {
    typed_text_survives_a_panic(false, Typed::Before, End::Kill).await;
}

#[cfg(feature = "crash-injection")]
#[tokio::test(flavor = "multi_thread")]
async fn text_typed_after_a_panic_survives_a_kill() {
    typed_text_survives_a_panic(false, Typed::After, End::Kill).await;
}

#[cfg(feature = "crash-injection")]
#[tokio::test(flavor = "multi_thread")]
async fn text_typed_after_a_panic_survives_a_read_and_a_kill() {
    typed_text_survives_a_panic(false, Typed::After, End::ReadThenKill).await;
}

/// The store accepts a key and has not saved it when its document breaks: a
/// save waits during both. No key follows that would meet the broken store.
async fn a_key_accepted_before_the_save_survives_a_panic(quit: bool) {
    let device = Device::new();
    std::fs::write(device.vault.path().join("page.org"), PAGE_ORG).expect("write the page");
    let s = device.boot().await;
    device.shows("paired-page").await;
    s.write("first", "start").await;
    device.shows("start").await;
    let failures = s.failures();
    let store = s.store();
    let doc = store.get_doc(DocScope::Global).await.expect("the doc");
    let (reached, _subscription) = panic_in_the_next_import(&doc);

    let (holds, held) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let runtime = tokio::runtime::Handle::current();
    let save = tokio::task::spawn_blocking(move || {
        runtime.block_on(store.replace_global_files(|_| {
            holds.send(()).expect("the test waits for the hold");
            released.recv().expect("the test releases the save");
            Ok(())
        }))
    });
    held.await.expect("the save waits");
    let mut editor = Editor {
        text: "start".into(),
        keys: 0,
    };
    editor.key(&s).await.expect("the store accepts the key");
    let import = tokio::task::spawn_blocking(move || {
        let fork = doc.with_read(|d| Ok(d.fork())).expect("a second document");
        fork.get_text("forced").insert(0, "x").expect("an edit");
        fork.commit();
        let fork = LoroDocument::from_existing(Arc::new(fork), "fork");
        doc.apply_update(&fork.export_snapshot().expect("the data of a round"))
    });
    assert!(
        import.await.expect_err("the import panics").is_panic() && reached.load(Ordering::SeqCst)
    );
    release.send(()).expect("the save waits");
    save.await
        .expect("the save ends")
        .expect("the files were not changed");

    let file = device
        .state
        .path()
        .join(crate::close_keeps_typed_text::UNSAVED_FILE);
    let in_file = || {
        crate::close_keeps_typed_text::unsaved_texts(&file)
            .last()
            .is_some_and(|text| text.value == editor.text)
    };
    if !quit {
        until("the text in the file before the quit", in_file).await;
        let shown = failures.lock().unwrap().clone();
        assert!(
            shown.iter().any(|n| n.contains("the last minutes")
                && n.contains(&editor.text)
                && n.contains(&file.display().to_string())),
            "no notice names the text and its file: {shown:?}"
        );
    }
    eprintln!(
        "STOPPED {:?}",
        holon_app::shutdown_session(&s.injector).await
    );
    drop(s);
    let s = device.boot().await;
    assert!(
        device.pages().contains(&editor.text) || in_file(),
        "`{}` is lost; the pages: {}",
        editor.text,
        device.pages()
    );
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_accepted_before_the_save_is_kept_at_the_quit() {
    a_key_accepted_before_the_save_survives_a_panic(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_accepted_before_the_save_is_kept_before_the_quit() {
    a_key_accepted_before_the_save_survives_a_panic(false).await;
}

/// The devices are not paired, so only the document of the share breaks.
#[tokio::test(flavor = "multi_thread")]
async fn text_typed_after_a_panic_in_a_round_of_a_share_survives() {
    let (giver, taker) = (Device::new(), Device::new());
    for device in [&giver, &taker] {
        std::fs::write(device.vault.path().join("page.org"), PAGE_ORG).expect("write the page");
    }
    let (g, t) = (giver.boot().await, taker.boot().await);
    for (device, s) in [(&giver, &g), (&taker, &t)] {
        s.key().await;
        device.shows("paired-page").await;
    }
    g.write("first", "start").await;
    let share = g
        .entity_op(
            "tree",
            "share_subtree",
            &[("id", "block:first"), ("retention", "none")],
        )
        .await
        .expect("a share has a response");
    let share: serde_json::Value =
        serde_json::from_str(share.as_string().expect("a text")).expect("the share is JSON");
    let ticket = share["ticket"].as_str().expect("the share has a ticket");
    t.entity_op(
        "tree",
        "accept_shared_subtree",
        &[("parent_id", "block:paired-page"), ("ticket", ticket)],
    )
    .await;
    taker.shows("start").await;

    let failures = t.failures();
    let id = share["shared_tree_id"]
        .as_str()
        .expect("the share has an id");
    let doc = t
        .injector
        .resolve::<Arc<SharedTreeSyncManager>>()
        .get_doc(id)
        .expect("the document of the share");
    let doc = LoroDocument::from_existing(doc, id);
    let (reached, _subscription) = panic_in_the_next_import(&doc);
    drop(doc);
    g.op(
        "create",
        &[
            ("id", "block:second"),
            ("parent_id", "block:first"),
            ("content", "the text that meets the panic"),
        ],
    )
    .await;
    until("the panic", || reached.load(Ordering::SeqCst)).await;

    let mut editor = Editor {
        text: "start".into(),
        keys: 0,
    };
    for _ in 0..3 {
        eprintln!("SENT after the panic: {:?}", editor.key(&t).await);
    }
    let file = taker
        .state
        .path()
        .join(crate::close_keeps_typed_text::UNSAVED_FILE);
    let shown = failures.lock().unwrap().clone();
    let kept = crate::close_keeps_typed_text::unsaved_texts(&file);
    assert!(
        kept.last().is_some_and(|text| text.value == editor.text),
        "`{}` is not in the file before the quit: {kept:?}; shown: {shown:?}",
        editor.text
    );
    let names = [editor.text.clone(), file.display().to_string()];
    assert!(
        shown
            .iter()
            .any(|n| names.iter().all(|name| n.contains(name))),
        "no notice names the text and its file: {shown:?}"
    );

    let stopped = holon_app::shutdown_session(&t.injector).await;
    eprintln!("STOPPED {stopped:?}");
    drop(t);
    let t = taker.boot().await;
    let shown = t.failures().lock().unwrap().clone();
    assert!(
        shown.iter().any(|n| n.contains(&names[1])),
        "the start does not name the file: {shown:?}"
    );
    t.stop().await;
    g.stop().await;
}
