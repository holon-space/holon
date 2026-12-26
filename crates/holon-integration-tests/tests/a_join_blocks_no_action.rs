//! While a device copies the store of the device it joins, each other action
//! of the person ends, and each is in the store that the join leaves.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use holon_api::Block;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::JoinEnd;
use holon_api::Value;
use holon_filesystem::FileSystem as _;
use holon_frontend::FrontendSession;
use holon_integration_tests::pbt::composed::builder::ComposedSut;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_seeded;
use holon_integration_tests::pbt::frontend_slice::AfterStop;
use holon_integration_tests::pbt::frontend_slice::HeadlessFrontendComponent;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::WriteOrigin;
use holon_loro::device_pairing_op::DevicePairing;
use holon_loro::device_pairing_op::PairingInvite;
use holon_loro::device_pairing_op::SwapPlace;
use holon_loro::device_pairing_op::hold_next_boot;
use holon_loro::loro_document_store::DocScope;
use holon_loro::pairing_swap;
use holon_loro::peer_versions::PeerVersions;
use holon_loro::update_log;
use holon_orgmode::models::OrgBlockExt;
use holon_pbt_core::ComponentSet;
use proptest::prelude::*;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// An end, not a speed: the copy is held for as long as an action runs, so an
/// action that waits for the copy never ends.
const LIMIT: Duration = Duration::from_secs(20);

const PAGE: &str = "join-page";

/// The block that only a change of the page's file changes.
const IN_FILE: &str = "join-file";

/// A page of the joining device that nobody touches.
const QUIET_PAGE: &str = "quiet-page";
const QUIET_NOTE: &str = "quiet-note";

/// A page that both devices have, each with a block of its own on it.
const BOTH_PAGE: &str = "both-page";
const BOTH_NOTE: &str = "both-note";

const OWNER_PAGE: &str = "owner-page";
const OWNER_NOTE: &str = "owner-note";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Edit,
    Toggle,
    EditThenUndo,
    Delete,
    RenamePage,
}

const ACTIONS: [Action; 5] = [
    Action::Edit,
    Action::Toggle,
    Action::EditThenUndo,
    Action::Delete,
    Action::RenamePage,
];

impl Action {
    /// The block that only this action changes.
    fn target(self) -> &'static str {
        match self {
            Action::Edit => "join-edit",
            Action::Toggle => "join-toggle",
            Action::EditThenUndo => "join-undo",
            Action::Delete => "join-delete",
            Action::RenamePage => PAGE,
        }
    }
}

#[derive(Debug, Clone)]
struct Case {
    actions: Vec<Action>,
    /// The copy goes on after this many actions.
    exchange_at: usize,
    /// The next action waits for the end of the join.
    settled: bool,
}

fn case() -> impl Strategy<Value = Case> {
    proptest::sample::subsequence(ACTIONS.to_vec(), 1..=ACTIONS.len())
        .prop_shuffle()
        .prop_flat_map(|actions| (0..=actions.len(), any::<bool>(), Just(actions)))
        .prop_map(|(exchange_at, settled, actions)| Case {
            actions,
            exchange_at,
            settled,
        })
}

/// `(content, task state)` of a block, `None` when it is not there.
type Seen = Option<(String, Option<String>)>;

/// Each block with its content, its task state and its parent.
type Blocks = BTreeMap<String, (String, Option<String>, String)>;

/// The lines of each org file, by its path in the vault.
type Files = BTreeMap<PathBuf, BTreeSet<String>>;

/// The file of a page that both devices have holds the lines of both.
fn joined_files(own: &Files, owner: &Files) -> Files {
    let mut joined = own.clone();
    for (path, lines) in owner {
        joined
            .entry(path.clone())
            .or_default()
            .extend(lines.iter().cloned());
    }
    joined
}

fn replace_line(files: &mut Files, from: &str, to: &str) {
    let lines = files
        .values_mut()
        .find(|lines| lines.contains(from))
        .unwrap_or_else(|| panic!("no file holds `{from}`"));
    lines.remove(from);
    lines.insert(to.to_string());
}

fn wrong_files(now: &Files, whole: &Files) -> Vec<String> {
    let none = BTreeSet::new();
    let paths: BTreeSet<_> = now.keys().chain(whole.keys()).collect();
    paths
        .into_iter()
        .filter(|path| now.get(*path) != whole.get(*path))
        .map(|path| {
            let (has, wants) = (now.get(path), whole.get(path));
            let (lines, wanted) = (has.unwrap_or(&none), wants.unwrap_or(&none));
            format!(
                "{} (there {}, expected {}) lacks {:?} and has besides {:?}",
                path.display(),
                has.is_some(),
                wants.is_some(),
                wanted.difference(lines).collect::<Vec<_>>(),
                lines.difference(wanted).collect::<Vec<_>>(),
            )
        })
        .collect()
}

fn wrong_blocks(now: &Blocks, whole: &Blocks) -> Vec<String> {
    let ids: BTreeSet<_> = now.keys().chain(whole.keys()).collect();
    ids.into_iter()
        .filter(|id| now.get(*id) != whole.get(*id))
        .map(|id| format!("{id} is {:?}, not {:?}", now.get(id), whole.get(id)))
        .collect()
}

/// What `look` still finds wrong after at most [`LIMIT`].
async fn still_wrong<F: Future<Output = Vec<String>>>(look: impl Fn() -> F) -> Vec<String> {
    let end = tokio::time::Instant::now() + LIMIT;
    loop {
        let wrong = look().await;
        if wrong.is_empty() || tokio::time::Instant::now() > end {
            return wrong;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn described(block: &Block) -> (String, Option<String>, String) {
    (
        block.content.clone(),
        block.task_state().map(|s| s.keyword.to_string()),
        block.parent_id.to_string(),
    )
}

fn uri(id: &str) -> String {
    EntityUri::block(id).to_string()
}

fn text(v: impl Into<String>) -> Value {
    Value::String(v.into())
}

/// Carries the packets between the two devices, from the moment it is opened.
async fn held_link(owner: SocketAddr) -> (SocketAddr, watch::Sender<bool>) {
    let near = UdpSocket::bind("127.0.0.1:0").await.expect("near socket");
    let far = UdpSocket::bind("127.0.0.1:0").await.expect("far socket");
    let addr = near.local_addr().expect("near address");
    let (open, mut opened) = watch::channel(false);
    tokio::spawn(async move {
        if opened.wait_for(|open| *open).await.is_err() {
            return;
        }
        let (mut out, mut back) = (vec![0; 65_536], vec![0; 65_536]);
        let mut joiner = None;
        loop {
            // A send that fails is a lost packet, which QUIC sends again.
            tokio::select! {
                Ok((n, from)) = near.recv_from(&mut out) => {
                    joiner = Some(from);
                    let _ = far.send_to(&out[..n], owner).await;
                }
                Ok((n, _)) = far.recv_from(&mut back) => {
                    if let Some(to) = joiner {
                        let _ = near.send_to(&back[..n], to).await;
                    }
                }
            }
        }
    });
    (addr, open)
}

struct Joiner {
    session: Arc<FrontendSession>,
    store: LoroDocumentStore,
    pairing: Arc<DevicePairing>,
    frontend: Arc<HeadlessFrontendComponent>,
}

/// Two devices with an invite over a held link: `open` lets the copy go on.
struct Rig {
    joiner: Joiner,
    owner: Joiner,
    invite: String,
    open: watch::Sender<bool>,
    _devices: (ComposedSut, ComposedSut),
}

impl Joiner {
    fn of(frontend: &Arc<HeadlessFrontendComponent>) -> Self {
        Self {
            session: frontend.session(),
            store: frontend.loro_doc_store().expect("a Loro store"),
            pairing: frontend.device_pairing().expect("the device ops"),
            frontend: frontend.clone(),
        }
    }

    async fn create(&self, id: &str, page: Option<&str>) {
        let mut params = vec![
            ("id", text(uri(id))),
            ("content", text(id)),
            ("content_type", holon_api::ContentType::Text.into()),
        ];
        match page {
            Some(page) => params.push(("parent_id", text(uri(page)))),
            None => {
                params.push(("parent_id", text(EntityUri::no_parent().as_str())));
                params.push(("tags", Value::Array(vec![text(holon_api::PAGE_TAG)])));
            }
        }
        self.run("block", "create", &params).await.expect("create");
    }

    async fn run(&self, entity: &str, op: &str, params: &[(&str, Value)]) -> anyhow::Result<()> {
        let params: HashMap<String, Value> = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        self.session
            .execute_operation(&EntityName::new(entity), op, params)
            .await
            .map(|_| ())
    }

    async fn write(&self, id: &str, content: &str) -> anyhow::Result<()> {
        let params = [
            ("id", text(uri(id))),
            ("field", text("content")),
            ("value", text(content)),
        ];
        self.run("block", "set_field", &params).await
    }

    /// The undo reads the row, which gets an edit a moment after the write.
    async fn shown(&self, id: &str, content: &str) {
        let id = uri(id);
        loop {
            let rows = self.session.block_query().snapshot().await.expect("rows");
            let row = rows.iter_blocks().find(|b| b.id.as_str() == id);
            if row.is_some_and(|b| b.content == content) {
                return;
            }
            drop(rows);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn act(&self, action: Action) -> anyhow::Result<()> {
        let id = action.target();
        match action {
            Action::Edit | Action::RenamePage => self.write(id, "changed").await,
            Action::Toggle => {
                self.run("block", "cycle_task_state", &[("id", text(uri(id)))])
                    .await
            }
            Action::EditThenUndo => {
                self.write(id, "changed").await?;
                self.shown(id, "changed").await;
                let outcome = self.session.undo().await?;
                anyhow::ensure!(outcome.applied(), "the undo gave {outcome:?}");
                Ok(())
            }
            Action::Delete => self.run("block", "delete", &[("id", text(uri(id)))]).await,
        }
    }

    /// The file of `page`, once it holds `text`.
    async fn page_file(&self, page: &str, text: &str) -> (PathBuf, String) {
        let found = async {
            loop {
                for (path, id) in self.frontend.disk_org_files().await {
                    if id.as_deref() == Some(page) {
                        let org = self.frontend.org_fs().read_to_string(&path).await;
                        let org = org.expect("the file of the page");
                        if org.contains(text) {
                            return (path, org);
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(LIMIT, found)
            .await
            .unwrap_or_else(|_| panic!("the file of {page} never held `{text}`"))
    }

    /// Changes the page's file as another program does; the answer is the
    /// number of this change.
    async fn change_file(&self) -> u64 {
        let (path, org) = self.page_file(PAGE, "* join-file").await;
        let org = org.replace("* join-file", "* changed in the file");
        let fs = self.frontend.org_fs();
        fs.write(&path, org.as_bytes()).await.expect("the write");
        fs.last_change_seq()
    }

    async fn read_in(&self, change: u64, limit: Duration) -> bool {
        let sync = self.frontend.org_idle_signal().expect("a file sync");
        sync.wait_for_change_seq(change, limit).await
    }

    async fn blocks(&self) -> Blocks {
        let doc = self
            .store
            .get_doc(DocScope::Global)
            .await
            .expect("the global document");
        doc.with_read(|d| Ok(holon_loro::loro_backend::snapshot_blocks_from_doc(d)))
            .expect("the blocks of the document")
            .into_iter()
            .map(|(id, snap)| (id, described(&snap.block)))
            .collect()
    }

    async fn seen(&self, id: &str) -> Seen {
        let (content, state, _) = self.blocks().await.remove(&uri(id))?;
        Some((content, state))
    }

    async fn files(&self) -> Files {
        let root = self.frontend.org_root();
        let files = self.frontend.disk_org_contents().await;
        files
            .into_iter()
            .map(|(path, org)| {
                let path = path.strip_prefix(root).expect("a file of the vault");
                (path.into(), org.lines().map(str::to_string).collect())
            })
            .collect()
    }

    async fn write_back_settled(&self) {
        let sync = self.frontend.org_idle_signal().expect("a file sync");
        let busy = still_wrong(|| async {
            let busy = sync.writeback_unsettled();
            busy.into_iter().map(str::to_string).collect()
        })
        .await;
        assert!(busy.is_empty(), "the write-back is not settled: {busy:?}");
    }

    /// What differs from `blocks` and `files` in the document, in the rows that
    /// the person sees and on the disk, once nothing is on its way any more.
    async fn differs_from(&self, blocks: &Blocks, files: &Files) -> Vec<String> {
        let mut wrong = still_wrong(|| async { wrong_blocks(&self.blocks().await, blocks) }).await;
        if !wrong.is_empty() {
            return wrong;
        }
        wrong.extend(
            still_wrong(|| async {
                let rows = self.session.block_query().snapshot().await.expect("rows");
                let rows = rows
                    .iter_blocks()
                    .map(|b| (b.id.to_string(), described(b)))
                    .filter(|(id, _)| blocks.contains_key(id))
                    .collect();
                wrong_blocks(&rows, blocks)
            })
            .await,
        );
        still_wrong(|| async { wrong_files(&self.files().await, files) }).await;
        self.write_back_settled().await;
        wrong.extend(wrong_files(&self.files().await, files));
        // A late read of an old file takes blocks away again.
        wrong.extend(wrong_blocks(&self.blocks().await, blocks));
        wrong
    }

    /// Admitted at this call, before every later action.
    fn join(&self, invite: &str) -> JoinHandle<anyhow::Result<()>> {
        let join = self.session.join_device(invite.to_string());
        tokio::spawn(async move {
            match join.await? {
                JoinEnd::Joined(_) => Ok(()),
                end => anyhow::bail!("{end:?}"),
            }
        })
    }

    async fn settle(&self) {
        for _ in 0..600 {
            if self.paired() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the join did not end within 60 s of its copy going on");
    }

    fn paired(&self) -> bool {
        let dir = self.store.storage_dir();
        let record = pairing_swap::read_record(dir).expect("the pairing record");
        let marker = pairing_swap::read_marker(dir).expect("the pairing marker");
        record.is_some() && marker.is_none()
    }
}

/// What a block holds after `actions`; every block starts as `(id, no state)`.
fn expected(id: &str, actions: &[Action]) -> Seen {
    let done = |action: Action| actions.contains(&action) && action.target() == id;
    if done(Action::Delete) {
        return None;
    }
    let content = if done(Action::Edit) || done(Action::RenamePage) {
        "changed"
    } else {
        id
    };
    Some((
        content.to_string(),
        done(Action::Toggle).then(|| "TODO".to_string()),
    ))
}

async fn boot() -> ComposedSut {
    let set = ComponentSet::full_headless();
    compose_sut_windowed_base_seeded(&set, &IdResolver::default(), &[], &[]).await
}

/// Fills a joining device.
async fn fill_joiner(joiner: &Joiner) {
    joiner.create(PAGE, None).await;
    for id in [
        "join-edit",
        "join-toggle",
        "join-undo",
        "join-delete",
        IN_FILE,
    ] {
        joiner.create(id, Some(PAGE)).await;
    }
    joiner.create(QUIET_PAGE, None).await;
    joiner.create(QUIET_NOTE, Some(QUIET_PAGE)).await;
    fill_both_page(joiner, "both-own").await;
}

async fn fill_owner(owner: &Joiner) {
    owner.create(OWNER_PAGE, None).await;
    owner.create(OWNER_NOTE, Some(OWNER_PAGE)).await;
    fill_both_page(owner, "both-owner").await;
}

async fn fill_both_page(device: &Joiner, own_note: &str) {
    device.create(BOTH_PAGE, None).await;
    device.create(BOTH_NOTE, Some(BOTH_PAGE)).await;
    device.create(own_note, Some(BOTH_PAGE)).await;
}

/// An invite of `owner` over a held link.
async fn held_invite(owner: &Joiner) -> (String, watch::Sender<bool>) {
    let offer = owner
        .session
        .execute_operation(
            &EntityName::new("device"),
            "pair_offer",
            HashMap::from([("capability".to_string(), text("write"))]),
        )
        .await
        .expect("an offer");
    let response = offer.response.expect("the offer's response");
    let response: serde_json::Value =
        serde_json::from_str(response.as_string().expect("text")).expect("JSON");
    let invite = PairingInvite::decode(response["invite"].as_str().expect("an invite"))
        .expect("the owner's invite");
    let port = invite.containers[0]
        .addr
        .ip_addrs()
        .find(|a| a.is_ipv4())
        .expect("the owner listens on IPv4")
        .port();
    let (link, open) = held_link(([127, 0, 0, 1], port).into()).await;
    let mut wire = serde_json::to_value(invite).expect("the invite as JSON");
    wire["containers"][0]["addr"]["addrs"] = serde_json::json!([{ "Ip": link.to_string() }]);
    let invite = serde_json::from_value::<PairingInvite>(wire)
        .expect("the invite over the held link")
        .encode()
        .expect("encodes");
    (invite, open)
}

async fn rig() -> Rig {
    let devices = (boot().await, boot().await);
    let owner = Joiner::of(devices.0.frontend.as_ref().expect("a frontend"));
    let joiner = Joiner::of(devices.1.frontend.as_ref().expect("a frontend"));
    fill_joiner(&joiner).await;
    fill_owner(&owner).await;
    let (invite, open) = held_invite(&owner).await;
    Rig {
        joiner,
        owner,
        invite,
        open,
        _devices: devices,
    }
}

/// What a device holds: its own store, and the one that the join leaves.
struct Whole {
    own: (Blocks, Files),
    joined: (Blocks, Files),
}

impl Whole {
    async fn of(joiner: &Joiner, owner: &Joiner) -> Self {
        for (page, last) in [
            (PAGE, "* join-file"),
            (QUIET_PAGE, "* quiet-note"),
            (BOTH_PAGE, "* both-own"),
        ] {
            joiner.page_file(page, last).await;
        }
        owner.page_file(OWNER_PAGE, "* owner-note").await;
        owner.page_file(BOTH_PAGE, "* both-owner").await;
        joiner.write_back_settled().await;
        owner.write_back_settled().await;

        let own = (joiner.blocks().await, joiner.files().await);
        let mut blocks = owner.blocks().await;
        blocks.extend(own.0.clone());
        let files = joined_files(&own.1, &owner.files().await);
        Self {
            own,
            joined: (blocks, files),
        }
    }

    fn change(&mut self, id: &str, to: &str) {
        assert!(self.joined.0.contains_key(&uri(id)), "no block {id}");
        for (blocks, files) in [&mut self.own, &mut self.joined] {
            let Some(block) = blocks.get_mut(&uri(id)) else {
                continue;
            };
            let from = std::mem::replace(&mut block.0, to.to_string());
            replace_line(files, &format!("* {from}"), &format!("* {to}"));
        }
    }
}

async fn check(case: &Case) {
    let rig = rig().await;
    let (joiner, open) = (&rig.joiner, &rig.open);
    let join = joiner.join(&rig.invite);

    for (n, action) in case.actions.iter().enumerate() {
        if n == case.exchange_at {
            assert!(!joiner.paired(), "the copy was not held: {case:?}");
            open.send_replace(true);
            if case.settled {
                joiner.settle().await;
            }
        }
        tokio::time::timeout(LIMIT, joiner.act(*action))
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{action:?} did not end within {LIMIT:?}; the copy is {}: {case:?}",
                    if n < case.exchange_at {
                        "held"
                    } else {
                        "not held"
                    }
                )
            })
            .unwrap_or_else(|e| panic!("{action:?} failed: {e:#}: {case:?}"));
    }
    assert!(
        case.exchange_at < case.actions.len() || !joiner.paired(),
        "the copy was not held: {case:?}"
    );
    open.send_replace(true);
    joiner.settle().await;
    join.await
        .expect("the join's task")
        .unwrap_or_else(|e| panic!("the join failed: {e:#}: {case:?}"));

    for action in ACTIONS {
        let id = action.target();
        assert_eq!(
            joiner.seen(id).await,
            expected(id, &case.actions),
            "`{id}` after the join: {case:?}"
        );
    }
}

fn run(case: &Case) {
    tokio::runtime::Runtime::new()
        .expect("a runtime")
        .block_on(check(case));
}

#[test]
fn an_action_beside_a_join_ends_and_is_kept_fixed_cases() {
    for (exchange_at, settled) in [(0, true), (0, false), (ACTIONS.len(), true)] {
        run(&Case {
            actions: ACTIONS.to_vec(),
            exchange_at,
            settled,
        });
    }
}

#[test]
fn an_action_beside_a_join_ends_and_is_kept() {
    proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 8,
        // A case is five actions at most, and each red one costs `LIMIT`.
        max_shrink_iters: 0,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&case(), |case| {
        run(&case);
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
}

/// Every place of the exchange, so nothing is left to draw. A person types, and
/// another program changes the page's file, while the exchange stands there.
/// No file of the vault is lost or older then, nor after the next start.
#[test]
fn an_edit_inside_the_exchange_is_kept() {
    let lost: Vec<_> = SwapPlace::ALL
        .into_iter()
        .flat_map(|place| {
            let runtime = || tokio::runtime::Runtime::new().expect("a runtime");
            let first = runtime();
            let (stopped, whole, mut lost) = first.block_on(edits_lost_at(place));
            drop(first);
            if lost.is_empty() {
                runtime().block_on(async {
                    let joiner = Joiner::of(&Arc::new(stopped.boot().await));
                    let (blocks, files) = &whole.joined;
                    lost = joiner.differs_from(blocks, files).await;
                    lost.iter_mut().for_each(|l| *l = format!("restarted: {l}"));
                });
            }
            lost.into_iter().map(move |l| format!("{place:?}: {l}"))
        })
        .collect();
    assert!(lost.is_empty(), "lost edits:\n{}", lost.join("\n"));
}

async fn edits_lost_at(place: SwapPlace) -> (AfterStop, Whole, Vec<String>) {
    let rig = rig().await;
    let joiner = &rig.joiner;
    let mut whole = Whole::of(&rig.joiner, &rig.owner).await;
    let (reached, go_on) = joiner.pairing.hold_next_swap(place);
    rig.open.send_replace(true);
    let join = joiner.join(&rig.invite);
    tokio::time::timeout(Duration::from_secs(60), reached)
        .await
        .expect("the exchange comes to its place within 60 s")
        .expect("the exchange goes on to its place");

    let held = wrong_files(&joiner.files().await, &whole.own.1);
    assert!(held.is_empty(), "{place:?}: {}", held.join("; "));

    let edit = Action::Edit;
    let change = joiner.change_file().await;
    let write = joiner.act(edit);
    tokio::pin!(write);
    // Both end here only when nothing makes them wait for the exchange.
    let limit = Duration::from_secs(1);
    let (early, _) = tokio::join!(
        tokio::time::timeout(limit, &mut write),
        joiner.read_in(change, limit),
    );
    go_on.send(()).expect("the exchange waits");
    match early {
        Ok(done) => done,
        Err(_) => write.await,
    }
    .expect("the edit");
    joiner.settle().await;
    join.await.expect("the join's task").expect("the join");
    assert!(joiner.read_in(change, LIMIT).await, "{place:?}: not read");

    whole.change(edit.target(), "changed");
    whole.change(IN_FILE, "changed in the file");
    let (blocks, files) = &whole.joined;
    let lost = joiner.differs_from(blocks, files).await;
    (joiner.frontend.after_stop(), whole, lost)
}

/// Every place of the exchange, so nothing is left to draw. Holon stops there
/// and starts again: the device holds its old store or the joined one, whole,
/// with a change that another program made to a file before the stop.
#[test]
fn a_stop_inside_the_exchange_leaves_one_whole_store() {
    let broken = SwapPlace::ALL.into_iter().filter_map(|place| {
        let (stopped, whole) = stop_at(place);
        let wrong = wrong_after(&stopped, &whole, None)?;
        Some(format!("{place:?}, {wrong}"))
    });
    assert_none(broken);
}

/// The start after the first stop finishes the exchange, and Holon stops in
/// that too. A stop at `Marked` leaves nothing to finish.
#[test]
fn a_second_stop_inside_the_repair_leaves_one_whole_store() {
    let places = SwapPlace::ALL.into_iter().skip(1);
    let broken = places.flat_map(|place| {
        IN_BOOT.into_iter().filter_map(move |second| {
            let (stopped, whole) = stop_at(place);
            stop_in_boot(&stopped, second);
            let wrong = wrong_after(&stopped, &whole, None)?;
            Some(format!("{place:?}, then {second:?}, {wrong}"))
        })
    });
    assert_none(broken);
}

/// The file sync of a start waits until the exchange is finished: a page that
/// it reads before that is in the store twice.
#[test]
fn a_start_that_finishes_the_exchange_reads_no_file_before() {
    let places = SwapPlace::ALL.into_iter().skip(1);
    let broken = places.flat_map(|place| {
        IN_BOOT.into_iter().filter_map(move |slow| {
            let (stopped, whole) = stop_at(place);
            let wrong = wrong_after(&stopped, &whole, Some(slow))?;
            Some(format!("{place:?}, slow at {slow:?}, {wrong}"))
        })
    });
    assert_none(broken);
}

fn assert_none(broken: impl Iterator<Item = String>) {
    // Printed at once: each red place costs `LIMIT`, and the runner has its
    // own.
    let broken: Vec<_> = broken.inspect(|b| eprintln!("{b}")).collect();
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

/// The places that a start comes to when it finishes an exchange.
const IN_BOOT: [SwapPlace; 3] = [
    SwapPlace::Planned,
    SwapPlace::Reimported,
    SwapPlace::Recorded,
];

fn stop_at(place: SwapPlace) -> (AfterStop, Whole) {
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let (stopped, go_on, whole) = runtime.block_on(async {
        let rig = rig().await;
        let joiner = &rig.joiner;
        let mut whole = Whole::of(&rig.joiner, &rig.owner).await;

        let (reached, go_on) = joiner.pairing.hold_next_swap(place);
        rig.open.send_replace(true);
        let _join = joiner.join(&rig.invite);
        tokio::time::timeout(Duration::from_secs(60), reached)
            .await
            .expect("the exchange comes to its place within 60 s")
            .expect("the exchange goes on to its place");
        joiner.change_file().await;
        whole.change(IN_FILE, "changed in the file");
        (joiner.frontend.after_stop(), go_on, whole)
    });
    drop(runtime);
    assert!(go_on.send(()).is_err(), "{place:?}: the exchange went on");
    (stopped, whole)
}

/// What the next start gets wrong; it stands for a moment at `slow`.
fn wrong_after(stopped: &AfterStop, whole: &Whole, slow: Option<SwapPlace>) -> Option<String> {
    let hold = slow.map(hold_next_boot);
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    runtime.block_on(async {
        let (frontend, ()) = tokio::join!(Box::pin(stopped.boot()), async {
            if let Some((reached, go_on)) = hold {
                reached.await.expect("the start goes on to its place");
                // Longer than the first scan of this small vault takes.
                tokio::time::sleep(Duration::from_secs(1)).await;
                go_on.send(()).expect("the start waits");
            }
        });
        let joiner = Joiner::of(&Arc::new(frontend));
        let (blocks, files) = if joiner.paired() {
            &whole.joined
        } else {
            &whole.own
        };
        let wrong = joiner.differs_from(blocks, files).await;
        (!wrong.is_empty()).then(|| format!("paired {}: {}", joiner.paired(), wrong.join("; ")))
    })
}

fn stop_in_boot(stopped: &AfterStop, place: SwapPlace) {
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let (reached, go_on) = hold_next_boot(place);
    runtime.block_on(async {
        tokio::select! {
            _ = Box::pin(stopped.boot()) => panic!("the start did not come to {place:?}"),
            reached = reached => reached.expect("the start goes on to its place"),
            _ = tokio::time::sleep(Duration::from_secs(60)) => panic!("no {place:?} within 60 s"),
        }
    });
    drop(runtime);
    assert!(go_on.send(()).is_err(), "{place:?}: the start went on");
}

/// The history that an owner's store holds when a device joins it. A closed
/// set, so each has a test of its own and nothing is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerHistory {
    /// All of it cut by a program that did not look for paired devices.
    CutWithoutADevice,
    /// Cut below the version of a device that is paired already.
    CutForADevice,
    Uncut,
}

/// The first save of a session, which cuts the history that every paired
/// device holds.
async fn first_save_of_a_session(store_dir: &Path) {
    let store = LoroDocumentStore::new(store_dir.to_path_buf());
    store.get_doc(DocScope::Global).await.expect("the store");
    store.checkpoint().await.expect("the save");
}

impl OwnerHistory {
    /// Cuts the store of an owner that does not run.
    async fn cut(self, store_dir: &Path) {
        let snapshot = pairing_swap::global_snapshot(store_dir);
        let (doc, _) = update_log::read_persisted(&snapshot).expect("the owner's store");
        match self {
            Self::Uncut => {}
            Self::CutWithoutADevice => {
                let all = loro::ExportMode::shallow_snapshot_owned(doc.oplog_frontiers());
                let cut = doc.export(all).expect("the cut document");
                std::fs::write(&snapshot, cut).expect("the cut store");
                update_log::reset(&update_log::log_path(&snapshot)).expect("the empty log");
            }
            Self::CutForADevice => {
                let paired = PeerVersions::in_memory(7).hello(&doc.oplog_vv());
                let ledger = PeerVersions::open(store_dir).expect("the owner's ledger");
                ledger.record(&paired).expect("the paired device");
                first_save_of_a_session(store_dir).await;
            }
        }
    }
}

/// A device with a runtime of its own, so it stops while the other runs.
struct Device {
    side: Joiner,
    /// What a first boot holds beside the frontend.
    _sut: Option<ComposedSut>,
    runtime: tokio::runtime::Runtime,
}

impl Device {
    fn new() -> Self {
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        let sut = runtime.block_on(boot());
        let side = Joiner::of(sut.frontend.as_ref().expect("a frontend"));
        Self {
            side,
            _sut: Some(sut),
            runtime,
        }
    }

    fn run<T>(&self, work: impl Future<Output = T>) -> T {
        self.runtime.block_on(work)
    }

    /// Ends the session, changes its store with `between`, starts the next.
    fn restart<F: Future<Output = ()>>(self, between: impl FnOnce(PathBuf) -> F) -> Self {
        let Self {
            side,
            _sut: sut,
            runtime,
        } = self;
        let (stopped, dir) = runtime.block_on(async move {
            side.write_back_settled().await;
            side.store.save_all().await.expect("the save of the end");
            let dir = side.store.storage_dir().to_path_buf();
            let stopped = side.frontend.after_stop();
            drop((side, sut));
            (stopped, dir)
        });
        drop(runtime);
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        let side = runtime.block_on(async {
            between(dir).await;
            Joiner::of(&Arc::new(Box::pin(stopped.boot()).await))
        });
        Self {
            side,
            _sut: None,
            runtime,
        }
    }

    /// Copies the store of `owner`, up to the answer of the join.
    fn join(&self, owner: &Device) {
        let (invite, open) = owner.run(held_invite(&owner.side));
        open.send_replace(true);
        let join = self.run(async {
            let join = self.side.join(&invite);
            tokio::time::timeout(Duration::from_secs(60), join).await
        });
        join.expect("the join ends within 60 s")
            .expect("the join's task")
            .unwrap_or_else(|refused| panic!("the join is refused: {refused:#}"));
    }

    fn document(&self) -> Arc<LoroDocument> {
        self.run(self.side.store.get_doc(DocScope::Global))
            .expect("the global document")
    }

    fn is_cut(&self) -> bool {
        self.document()
            .with_read(|d| Ok(d.is_shallow()))
            .expect("the document")
    }

    /// One round of the sync: what `self` lacks of `from`, and the version that
    /// `from` has then.
    fn receive(&self, from: &Device) -> anyhow::Result<()> {
        let have = self.document().with_read(|d| Ok(d.oplog_vv()))?;
        let (delta, version) = from.document().with_read(|d| {
            let delta = d.export(loro::ExportMode::updates(&have))?;
            Ok((delta, d.oplog_vv()))
        })?;
        let _in = self.runtime.enter();
        self.document()
            .apply_update_with_origin(WriteOrigin::SyncImport, &delta)?;
        let hello = from.side.store.peer_versions()?.hello(&version);
        self.side.store.peer_versions()?.record(&hello)
    }

    fn differs_from(&self, whole: &Whole) -> Vec<String> {
        let (blocks, files) = &whole.joined;
        self.run(self.side.differs_from(blocks, files))
    }
}

/// Each device gets what it lacks of the other: what is wrong on either then.
fn sync(joiner: &Device, owner: &Device, whole: &Whole) -> Vec<String> {
    for (to, from) in [(owner, joiner), (joiner, owner)] {
        if let Err(refused) = to.receive(from) {
            return vec![format!("a round is refused: {refused:#}")];
        }
    }
    [("joiner", joiner), ("owner", owner)]
        .into_iter()
        .flat_map(|(name, device)| {
            let wrong = device.differs_from(whole);
            wrong.into_iter().map(move |w| format!("{name}: {w}"))
        })
        .collect()
}

/// Each device changes a block that came from the other, before either gets
/// the change of the other.
fn edit_both_ways(joiner: &Device, owner: &Device, whole: &mut Whole, now: &str) -> Vec<String> {
    for (device, id) in [(joiner, OWNER_NOTE), (owner, QUIET_NOTE)] {
        let to = format!("{id} {now}");
        device.run(device.side.write(id, &to)).expect("the edit");
        whole.change(id, &to);
    }
    sync(joiner, owner, whole)
}

/// A device with text of its own joins the owner, and both go on: edits both
/// ways, a cut and a restart of each, edits both ways again.
fn joins_and_goes_on(history: OwnerHistory) {
    let owner = Device::new();
    owner.run(fill_owner(&owner.side));
    owner.run(owner.side.page_file(BOTH_PAGE, "* both-owner"));
    let owner = owner.restart(|dir| async move { history.cut(&dir).await });
    assert_eq!(owner.is_cut(), history != OwnerHistory::Uncut);

    let joiner = Device::new();
    joiner.run(fill_joiner(&joiner.side));
    let mut whole = joiner.run(Whole::of(&joiner.side, &owner.side));
    joiner.join(&owner);

    let joiner = joiner.restart(|_| async {});
    assert!(joiner.side.paired(), "{history:?}: not joined");
    assert_none(joiner.differs_from(&whole).into_iter());

    assert_none(sync(&joiner, &owner, &whole).into_iter());
    let first = edit_both_ways(&joiner, &owner, &mut whole, "once");
    assert_none(first.into_iter());

    let cut = |dir: PathBuf| async move { first_save_of_a_session(&dir).await };
    let (joiner, owner) = (joiner.restart(cut), owner.restart(cut));
    assert!(joiner.is_cut() && owner.is_cut(), "a device cut nothing");
    let second = edit_both_ways(&joiner, &owner, &mut whole, "twice");
    assert_none(second.into_iter());
}

#[test]
fn a_device_joins_an_owner_cut_without_a_device() {
    joins_and_goes_on(OwnerHistory::CutWithoutADevice);
}

#[test]
fn a_device_joins_an_owner_cut_for_a_device() {
    joins_and_goes_on(OwnerHistory::CutForADevice);
}

#[test]
fn a_device_joins_an_owner_that_cut_nothing() {
    joins_and_goes_on(OwnerHistory::Uncut);
}

/// The copy of a join changes nothing in the session that made it. The person
/// types on, and the next start brings that text along, also when only the
/// update log holds it.
#[test]
fn text_typed_between_the_copy_and_the_start_is_kept() {
    let (owner, joiner) = (Device::new(), Device::new());
    owner.run(fill_owner(&owner.side));
    joiner.run(fill_joiner(&joiner.side));
    let mut whole = joiner.run(Whole::of(&joiner.side, &owner.side));
    joiner.join(&owner);

    assert!(!joiner.side.paired(), "the session took the owner's store");
    let (blocks, files) = &whole.own;
    assert_none(joiner.run(joiner.side.differs_from(blocks, files)).into_iter());

    joiner.run(async {
        joiner.side.act(Action::Edit).await.expect("the edit");
        let change = joiner.side.change_file().await;
        assert!(joiner.side.read_in(change, LIMIT).await, "not read");
    });
    whole.change(Action::Edit.target(), "changed");
    whole.change(IN_FILE, "changed in the file");

    let joiner = joiner.restart(|dir| async move {
        let log = update_log::log_path(&pairing_swap::global_snapshot(&dir));
        assert!(update_log::holds_records(&log).expect("the log"));
    });
    assert!(joiner.side.paired(), "not joined");
    assert_none(joiner.differs_from(&whole).into_iter());
}
