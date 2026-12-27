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
use holon_conditions::ConditionKind;
use holon_filesystem::FileSystem as _;
use holon_frontend::FrontendSession;
use holon_integration_tests::pbt::composed::builder::ComposedSut;
use holon_integration_tests::pbt::composed::builder::compose_sut_windowed_base_seeded;
use holon_integration_tests::pbt::frontend_slice::HeadlessFrontendComponent;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::WriteOrigin;
use holon_loro::device_pairing_op::PairingInvite;
use holon_loro::join_at_start::Step;
use holon_loro::join_at_start::finish_ready_join;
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

/// The full text of each org file, by its path in the vault.
type Texts = BTreeMap<PathBuf, String>;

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
    wrong_of(now.keys().chain(whole.keys()).collect(), now, whole)
}

/// As [`wrong_blocks`], but `now` may have more.
fn wrong_or_lost(now: &Blocks, whole: &Blocks) -> Vec<String> {
    wrong_of(whole.keys().collect(), now, whole)
}

fn wrong_of(ids: BTreeSet<&String>, now: &Blocks, whole: &Blocks) -> Vec<String> {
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

/// The bytes to the joining device: how many may go, and how many went.
struct Link {
    may: watch::Sender<usize>,
    went: watch::Sender<usize>,
}

impl Link {
    fn open(&self) {
        self.may.send_replace(usize::MAX);
    }

    /// Lets `bytes` go and holds the rest.
    async fn carry(&self, bytes: usize) {
        self.may.send_replace(bytes);
        let mut went = self.went.subscribe();
        let there = went.wait_for(|went| *went >= bytes);
        let there = tokio::time::timeout(LIMIT, there).await;
        there.expect("the copy sends so much").expect("the link");
    }
}

/// Carries the packets between the two devices, from the moment it is opened.
async fn held_link(owner: SocketAddr) -> (SocketAddr, Link) {
    let near = UdpSocket::bind("127.0.0.1:0").await.expect("near socket");
    let far = UdpSocket::bind("127.0.0.1:0").await.expect("far socket");
    let addr = near.local_addr().expect("near address");
    let (may, mut allowed) = watch::channel(0);
    let went = watch::Sender::new(0);
    let link = Link {
        may,
        went: went.clone(),
    };
    tokio::spawn(async move {
        let (mut out, mut back) = (vec![0; 65_536], vec![0; 65_536]);
        let mut joiner = None;
        while allowed.wait_for(|may| *may > *went.borrow()).await.is_ok() {
            // A send that fails is a lost packet, which QUIC sends again.
            tokio::select! {
                Ok((n, from)) = near.recv_from(&mut out) => {
                    joiner = Some(from);
                    let _ = far.send_to(&out[..n], owner).await;
                }
                Ok((n, _)) = far.recv_from(&mut back) => {
                    if let Some(to) = joiner {
                        let _ = near.send_to(&back[..n], to).await;
                        went.send_modify(|went| *went += n);
                    }
                }
            }
        }
    });
    (addr, link)
}

struct Joiner {
    session: Arc<FrontendSession>,
    store: LoroDocumentStore,
    frontend: Arc<HeadlessFrontendComponent>,
}

/// Two devices with an invite over a held link.
struct Rig {
    joiner: Joiner,
    invite: String,
    link: Link,
    _devices: (ComposedSut, ComposedSut),
}

impl Joiner {
    fn of(frontend: &Arc<HeadlessFrontendComponent>) -> Self {
        Self {
            session: frontend.session(),
            store: frontend.loro_doc_store().expect("a Loro store"),
            frontend: frontend.clone(),
        }
    }

    async fn create(&self, id: &str, page: Option<&str>) {
        match page {
            Some(page) => self.create_line(id, id, page, None).await,
            None => self.create_page(id, None).await,
        }
    }

    async fn create_page(&self, id: &str, above: Option<&str>) {
        let above = above.map_or(EntityUri::no_parent().to_string(), uri);
        let tags = Value::Array(vec![text(holon_api::PAGE_TAG)]);
        let params = [("parent_id", text(above)), ("tags", tags)];
        self.create_with(id, id, &params).await;
    }

    async fn create_line(&self, id: &str, content: &str, page: &str, after: Option<&str>) {
        let mut params = vec![("parent_id", text(uri(page)))];
        if let Some(after) = after {
            params.push((holon_api::POSITION_AFTER_BLOCK_ID_PARAM, text(uri(after))));
        }
        self.create_with(id, content, &params).await;
    }

    async fn create_with(&self, id: &str, content: &str, place: &[(&str, Value)]) {
        let params = [
            ("id", text(uri(id))),
            ("content", text(content)),
            ("content_type", holon_api::ContentType::Text.into()),
        ];
        let params = [&params, place].concat();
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
        let sync = self.frontend.file_sync().expect("a file sync");
        let mut state = sync.handle.state();
        let read = state.wait_for(|now| now.file_changes_heard >= change && now.no_more_comes());
        let end = tokio::time::timeout(limit, read).await;
        end.is_ok_and(|read| read.is_ok())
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

    async fn texts(&self) -> Texts {
        let root = self.frontend.org_root();
        let files = self.frontend.disk_org_contents().await;
        files
            .into_iter()
            .map(|(path, org)| {
                let path = path.strip_prefix(root).expect("a file of the vault");
                (path.into(), org)
            })
            .collect()
    }

    async fn files(&self) -> Files {
        let texts = self.texts().await;
        texts
            .into_iter()
            .map(|(path, org)| (path, org.lines().map(str::to_string).collect()))
            .collect()
    }

    fn conflict_copies(&self) -> Vec<(PathBuf, String)> {
        holon_integration_tests::kept_copies::kept_copies(self.frontend.org_root())
    }

    /// Whether a copy holds `text` of the file `path`, and a notice names it.
    fn is_kept(&self, path: &Path, text: &str) -> bool {
        let name = |path: &Path| PathBuf::from(path.file_name().expect("a file name"));
        let told = self.frontend.degraded_bus().expect("the bus").current();
        let told: Vec<_> = told
            .iter()
            .map(|told| format!("{:?}", told.reason))
            .collect();
        self.conflict_copies().iter().any(|(copy, kept)| {
            let copy = name(copy);
            kept == text
                && holon_core::conflict_copy::is_copy_of(&copy, &name(path))
                && told
                    .iter()
                    .any(|told| told.contains(copy.to_str().unwrap()))
        })
    }

    /// Whether the edits of this start go to the screen before each page file
    /// was looked at.
    fn everyday(&self) -> bool {
        self.frontend.file_sync().expect("a file sync").everyday
    }

    async fn write_back_settled(&self) {
        let sync = self.frontend.file_sync().expect("a file sync");
        let rest = tokio::time::timeout(3 * LIMIT, sync.handle.wait_at_rest()).await;
        let now = sync.handle.state().borrow().clone();
        rest.unwrap_or_else(|_| panic!("the write-back is not settled: {now:?}"))
            .expect("the file sync runs");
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
                JoinEnd::Ready => Ok(()),
                end => anyhow::bail!("{end:?}"),
            }
        })
    }

    async fn settle(&self) {
        for _ in 0..600 {
            if self.ready() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the join did not end within 60 s of its copy going on");
    }

    /// The copy is complete, and the next start joins it.
    fn ready(&self) -> bool {
        pairing_swap::read_marker(self.store.storage_dir())
            .expect("the pairing marker")
            .is_some()
    }

    /// The folders that hold a copy of another device's store.
    fn copies(&self) -> Vec<PathBuf> {
        copies_in(self.store.storage_dir())
    }

    fn paired(&self) -> bool {
        let dir = self.store.storage_dir();
        let record = pairing_swap::read_record(dir).expect("the pairing record");
        let marker = pairing_swap::read_marker(dir).expect("the pairing marker");
        record.is_some() && marker.is_none()
    }
}

fn copies_in(store_dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(store_dir).expect("the store's folder");
    let paths = entries.map(|entry| entry.expect("an entry").path());
    let is_copy = |path: &PathBuf| {
        let name = path.file_name().and_then(|name| name.to_str());
        let name = name.expect("a readable name");
        name.starts_with(pairing_swap::STAGING_PREFIX)
    };
    paths.filter(is_copy).collect()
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
async fn held_invite(owner: &Joiner) -> (String, Link) {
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
    let (addr, link) = held_link(([127, 0, 0, 1], port).into()).await;
    let mut wire = serde_json::to_value(invite).expect("the invite as JSON");
    wire["containers"][0]["addr"]["addrs"] = serde_json::json!([{ "Ip": addr.to_string() }]);
    let invite = serde_json::from_value::<PairingInvite>(wire)
        .expect("the invite over the held link")
        .encode()
        .expect("encodes");
    (invite, link)
}

async fn rig() -> Rig {
    let devices = (boot().await, boot().await);
    let owner = Joiner::of(devices.0.frontend.as_ref().expect("a frontend"));
    let joiner = Joiner::of(devices.1.frontend.as_ref().expect("a frontend"));
    fill_joiner(&joiner).await;
    fill_owner(&owner).await;
    let (invite, link) = held_invite(&owner).await;
    Rig {
        joiner,
        invite,
        link,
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
    let (joiner, link) = (&rig.joiner, &rig.link);
    let join = joiner.join(&rig.invite);

    for (n, action) in case.actions.iter().enumerate() {
        if n == case.exchange_at {
            assert!(!joiner.ready(), "the copy was not held: {case:?}");
            link.open();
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
        case.exchange_at < case.actions.len() || !joiner.ready(),
        "the copy was not held: {case:?}"
    );
    link.open();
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

fn assert_none(broken: impl Iterator<Item = String>) {
    // Printed at once: each red place costs `LIMIT`, and the runner has its
    // own.
    let broken: Vec<_> = broken.inspect(|b| eprintln!("{b}")).collect();
    assert!(broken.is_empty(), "{}", broken.join("\n"));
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
        let (invite, link) = owner.run(held_invite(&owner.side));
        link.open();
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

    fn version(&self) -> loro::VersionVector {
        self.document()
            .with_read(|d| Ok(d.oplog_vv()))
            .expect("the document")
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
    let (_owner, joiner, mut whole) = copied();

    assert!(!joiner.side.paired(), "the session took the owner's store");
    let (blocks, files) = &whole.own;
    assert_none(
        joiner
            .run(joiner.side.differs_from(blocks, files))
            .into_iter(),
    );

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

/// Two devices with text of their own, and what they hold.
fn filled() -> (Device, Device, Whole) {
    let (owner, joiner) = (Device::new(), Device::new());
    owner.run(fill_owner(&owner.side));
    joiner.run(fill_joiner(&joiner.side));
    let whole = joiner.run(Whole::of(&joiner.side, &owner.side));
    (owner, joiner, whole)
}

/// Two devices, and what they hold once the copy of the join is complete.
fn copied() -> (Device, Device, Whole) {
    let (owner, joiner, whole) = filled();
    joiner.join(&owner);
    (owner, joiner, whole)
}

/// Every step, so nothing is left to draw: Holon stops there, and the next
/// start has the rows and the files of the joined store.
#[test]
fn a_stop_while_a_start_joins_leaves_one_whole_store() {
    let broken = Step::ALL.into_iter().flat_map(|step| {
        let (_owner, joiner, whole) = copied();
        let joiner = joiner.restart(|dir| async move {
            let start = std::thread::spawn(move || {
                let mut stop = |at| match at == step {
                    true => panic!("the stop"),
                    false => Ok(()),
                };
                finish_ready_join(&dir, Arc::new(holon_api::SystemClock), &mut stop)
            });
            assert!(start.join().is_err(), "{step:?}: the start did not stop");
        });
        assert!(joiner.side.paired(), "{step:?}: not joined");
        let wrong = joiner.differs_from(&whole).into_iter();
        wrong.map(move |w| format!("{step:?}: {w}"))
    });
    assert_none(broken);
}

/// One broken copy, nothing to draw: Holon starts with the text of the person,
/// says why, and joins at a later start with what the person typed meanwhile.
#[test]
fn a_start_that_cannot_join_keeps_the_own_store_and_says_why() {
    let (_owner, joiner, mut whole) = copied();
    let copy_in = |dir: &Path| {
        let marker = pairing_swap::read_marker(dir).expect("the marker");
        pairing_swap::global_snapshot(&marker.expect("a ready copy").staging)
    };
    let (good, kept) = std::sync::mpsc::channel();
    let joiner = joiner.restart(|dir| async move {
        let copy = copy_in(&dir);
        good.send(std::fs::read(&copy).expect("the copy")).unwrap();
        std::fs::write(&copy, b"broken").expect("the broken copy");
    });

    assert!(!joiner.side.paired(), "joined with a broken copy");
    let (blocks, files) = &whole.own;
    assert_none(
        joiner
            .run(joiner.side.differs_from(blocks, files))
            .into_iter(),
    );
    let bus = joiner.side.frontend.degraded_bus().expect("the bus");
    let told = bus.current();
    let why = told.iter().find_map(|told| match &told.reason {
        ConditionKind::JoinNotFinished { error } => Some(error.clone()),
        _ => None,
    });
    let why = why.unwrap_or_else(|| panic!("no notice: {told:?}"));
    assert!(why.contains("the owner's document"), "{why}");

    joiner.run(joiner.side.act(Action::Edit)).expect("the edit");
    whole.change(Action::Edit.target(), "changed");
    let joiner = joiner.restart(|dir| async move {
        std::fs::write(copy_in(&dir), kept.recv().unwrap()).expect("the good copy");
    });
    assert!(joiner.side.paired(), "not joined");
    assert_none(joiner.differs_from(&whole).into_iter());
}

/// One order of steps, nothing to draw: while a copy waits, this device neither
/// offers its store nor joins again, and the person can take the copy back.
#[test]
fn a_ready_copy_can_be_taken_back() {
    let (owner, joiner, whole) = copied();
    let withdrawn = owner.run(owner.side.run("device", "pair_cancel", &[]));
    withdrawn.expect("the first offer is withdrawn");
    let (invite, link) = owner.run(held_invite(&owner.side));
    link.open();
    joiner.run(async {
        let write = [("capability", text("write"))];
        let offer = joiner.side.run("device", "pair_offer", &write).await;
        assert!(
            offer.is_err(),
            "offered a store that the next start replaces"
        );
        let again = joiner.side.join(&invite).await.expect("the join's task");
        let refused = again.expect_err("joined twice").to_string();
        assert!(refused.contains("not finished"), "{refused}");
        let cancel = joiner.side.run("device", "pair_cancel_join", &[]).await;
        cancel.expect("the cancel");
    });

    let joiner =
        joiner.restart(|dir| async move { assert_eq!(copies_in(&dir), [] as [PathBuf; 0]) });
    assert!(!joiner.side.paired(), "joined after the cancel");
    let (blocks, files) = &whole.own;
    assert_none(
        joiner
            .run(joiner.side.differs_from(blocks, files))
            .into_iter(),
    );
}

/// One order of steps, nothing to draw: the owner works on and saves in new
/// sessions, which cut its history, before the joining device starts again.
#[test]
fn an_owner_that_works_on_before_the_start_keeps_the_history() {
    let (owner, joiner, mut whole) = copied();
    let mut owner = owner;
    for now in ["one", "two"] {
        let to = format!("{OWNER_NOTE} {now}");
        owner
            .run(owner.side.write(OWNER_NOTE, &to))
            .expect("the edit");
        whole.change(OWNER_NOTE, &to);
        // Another device has all of it, so only the joining one holds the cut
        // back.
        let cut = OwnerHistory::CutForADevice;
        owner = owner.restart(|dir| async move { cut.cut(&dir).await });
    }

    let joiner = joiner.restart(|_| async {});
    assert!(joiner.side.paired(), "not joined");
    assert_none(sync(&joiner, &owner, &whole).into_iter());
    let both = edit_both_ways(&joiner, &owner, &mut whole, "later");
    assert_none(both.into_iter());
}

/// The measured row of a real owner, nothing to draw: joined by one device,
/// two rounds, two starts that write nothing, and then a second device joins.
#[test]
fn a_second_device_joins_an_owner_that_was_only_started() {
    let (owner, first, mut whole) = copied();
    let first = first.restart(|_| async {});
    assert_none(sync(&first, &owner, &whole).into_iter());
    for now in ["one", "two"] {
        assert_none(edit_both_ways(&first, &owner, &mut whole, now).into_iter());
    }
    let cut = |dir: PathBuf| async move { first_save_of_a_session(&dir).await };
    let owner = owner.restart(cut).restart(cut);
    assert!(owner.is_cut(), "the owner cut nothing");

    let second = Device::new();
    let own = "second-note";
    second.run(second.side.create(own, None));
    second.join(&owner);
    let second = second.restart(|_| async {});
    assert!(second.side.paired(), "the second device is not joined");
    let theirs = owner.run(owner.side.blocks());
    let mut ours = second.run(second.side.blocks());
    assert!(ours.remove(&uri(own)).is_some(), "the own text is lost");
    assert_none(wrong_blocks(&ours, &theirs).into_iter());

    let more = edit_both_ways(&first, &owner, &mut whole, "three");
    assert_none(more.into_iter());
}

/// One order of steps, nothing to draw: the start that joins finds page files
/// that no merge base and no index vouches for. The store's text stays, the
/// file's text is kept beside it with a notice, and the file of a new page is
/// read. The second start finds what a stop between the copy and the page
/// leaves, and makes no second copy. The third finds an edit in a file without
/// a merge base and no join before it: the edit comes in, and the text of the
/// store that it replaces is kept beside it with a notice.
#[test]
fn a_join_without_merge_bases_keeps_the_text_of_the_store() {
    let (_owner, joiner, whole) = copied();
    let (blocks, files) = &whole.joined;
    let fs = Arc::clone(joiner.side.frontend.org_fs());
    let root = joiner.side.frontend.org_root().clone();
    let old: Vec<(PathBuf, String)> = [
        (BOTH_PAGE, "* both-note", "* text of the file"),
        (PAGE, "* join-edit", "* TODO join-edit"),
    ]
    .map(|(page, from, to)| {
        let (path, org) = joiner.run(joiner.side.page_file(page, from));
        (path, org.replace(from, to))
    })
    .into();
    let new = (root.join("New.org"), "* only in the file\n".to_string());
    let without_bases = |written: Vec<(PathBuf, String)>| {
        let (fs, bases) = (Arc::clone(&fs), root.join(".holon").join("bases"));
        async move {
            let mut there = fs.write_targets();
            there.retain(|path| path.parent() == Some(&bases) && fs.exists(path));
            there.sort();
            there.dedup();
            assert!(!there.is_empty(), "no merge base to lose");
            for base in there {
                fs.remove_file(&base).expect("removing a merge base");
            }
            for (path, org) in written {
                fs.write(&path, org.as_bytes()).await.expect("the write");
            }
        }
    };
    let without_watermark = |dir: PathBuf| {
        std::fs::remove_file(dir.join(holon_loro::loro_sync_controller::SIDECAR_FILENAME))
            .expect("removing the watermark");
    };
    let check = |joiner: &Device, start: &str| {
        joiner.run(async {
            let side = &joiner.side;
            let wrong = still_wrong(|| async {
                let now = side.blocks().await;
                let mut wrong = wrong_or_lost(&now, blocks);
                if !now.values().any(|(text, ..)| text == "only in the file") {
                    wrong.push("the file of the new page is not read".to_string());
                }
                let on_disk = side.files().await;
                for (path, lines) in files {
                    if on_disk.get(path) != Some(lines) {
                        wrong.push(format!("{} is {:?}", path.display(), on_disk.get(path)));
                    }
                }
                wrong
            })
            .await;
            assert!(wrong.is_empty(), "{start}: {wrong:#?}");
            let copies = side.conflict_copies();
            assert_eq!(copies.len(), old.len(), "{start}: {copies:#?}");
            for (path, org) in &old {
                let kept = still_wrong(|| async {
                    let kept = side.is_kept(path, org);
                    (!kept)
                        .then(|| path.display().to_string())
                        .into_iter()
                        .collect()
                });
                let lost = kept.await;
                assert!(lost.is_empty(), "{start}: no copy with a notice: {lost:?}");
            }
        });
    };

    let mut written = old.clone();
    written.push(new);
    let joiner = joiner.restart(|dir| {
        without_watermark(dir);
        without_bases(written)
    });
    assert!(joiner.side.paired(), "not joined");
    check(&joiner, "the start that joins");

    let unread = joiner
        .side
        .store
        .storage_dir()
        .join(holon_loro::join_at_start::FILES_UNREAD);
    assert!(!unread.exists(), "every file is read, and the note stays");
    let written = old.clone();
    let joiner = joiner.restart(|dir| async move {
        std::fs::write(&unread, b"").expect("the note of the join");
        without_watermark(dir);
        without_bases(written).await;
    });
    check(&joiner, "the start after the stop");

    let (path, org) = joiner.run(joiner.side.page_file(BOTH_PAGE, "* both-note"));
    let edited = org.replace("* both-note", "* edited after the join");
    let written = vec![(path.clone(), edited)];
    let joiner = joiner.restart(|_| without_bases(written));
    let mut blocks = blocks.clone();
    blocks.get_mut(&uri(BOTH_NOTE)).expect("the block").0 = "edited after the join".to_string();
    joiner.run(async {
        let side = &joiner.side;
        let wrong = still_wrong(|| async { wrong_or_lost(&side.blocks().await, &blocks) }).await;
        assert!(wrong.is_empty(), "the edit is not read: {wrong:#?}");
        side.write_back_settled().await;
        let copies = side.conflict_copies();
        assert!(
            side.is_kept(&path, &org),
            "no copy with a notice: {copies:#?}"
        );
        assert_eq!(copies.len(), old.len() + 1, "{copies:#?}");
    });
}

/// What keeps a page file from being read.
#[derive(Debug, Clone, Copy)]
enum Unreadable {
    NoText,
    /// The format refuses the file.
    TwoIds,
}

/// One order of steps for each member of a closed set, nothing to draw: the
/// start that joins cannot read one page file, which has no merge base. The
/// other pages come in, the person sees a notice for the file, and its bytes
/// stay. An edit from before the join is kept beside its page, one after it
/// comes in. Another start, before that file could be read, is not an everyday
/// one. Once the file can be read, its text does not replace the store's.
fn a_page_file_that_cannot_be_read(why: Unreadable) {
    let (_owner, joiner, mut whole) = copied();
    let fs = Arc::clone(joiner.side.frontend.org_fs());
    let root = joiner.side.frontend.org_root().clone();
    let (unreadable, old) = joiner.run(joiner.side.page_file(BOTH_PAGE, "* both-note"));
    let (edited, org) = joiner.run(joiner.side.page_file(PAGE, "* join-edit"));
    let bytes = match why {
        Unreadable::NoText => [b"\xff".as_slice(), old.as_bytes()].concat(),
        Unreadable::TwoIds => format!(":PROPERTIES:\n:ID: other\n:END:\n{old}").into_bytes(),
    };
    let overruled = org.replace("* join-edit", "* changed outside");
    let joiner = joiner.restart(|_| async {
        let bases = root.join(".holon").join("bases");
        let mut lost = false;
        for base in fs.list_dir(&bases).expect("the merge bases") {
            let text = fs.read(&base).await.expect("a merge base");
            if String::from_utf8_lossy(&text).contains("* both-note") {
                fs.remove_file(&base).expect("removing a merge base");
                lost = true;
            }
        }
        assert!(lost, "no merge base to lose");
        let org = overruled.as_str();
        for (path, bytes) in [
            (&unreadable, bytes.as_slice()),
            (&edited, org.as_bytes()),
            (&root.join("New.org"), b"* only in the file\n".as_slice()),
        ] {
            fs.write(path, bytes).await.expect("the write");
        }
    });
    assert!(joiner.side.paired(), "not joined");
    let unread = joiner
        .side
        .store
        .storage_dir()
        .join(holon_loro::join_at_start::FILES_UNREAD);
    let come_in = |joiner: &Device, whole: &Whole, what: &str| {
        joiner.run(async {
            let side = &joiner.side;
            let wrong = still_wrong(|| async {
                let now = side.blocks().await;
                let mut wrong = wrong_or_lost(&now, &whole.joined.0);
                if !now.values().any(|(text, ..)| text == "only in the file") {
                    wrong.push("the file of the new page is not read".to_string());
                }
                wrong
            })
            .await;
            assert!(wrong.is_empty(), "{what}: {wrong:#?}");
        });
    };
    let told = |joiner: &Device| {
        let bus = joiner.side.frontend.degraded_bus().expect("the bus");
        let name = unreadable.file_name().unwrap().to_str().unwrap();
        let told = bus.current().into_iter().map(|told| told.reason);
        told.filter(|reason| format!("{reason:?}").contains(name))
            .partition::<Vec<_>, _>(|reason| {
                matches!(reason, ConditionKind::FileSync(notice)
                    if notice.detail.headline.starts_with("Holon cannot read "))
            })
    };
    come_in(&joiner, &whole, "the start that joins");
    let untold = joiner.run(still_wrong(|| async {
        match told(&joiner) {
            (cannot_read, others) if cannot_read.is_empty() => vec![format!(
                "no notice that {} cannot be read, others: {others:?}",
                unreadable.display()
            )],
            _ => Vec::new(),
        }
    }));
    assert!(untold.is_empty(), "{untold:#?}");

    joiner.run(async {
        let side = &joiner.side;
        side.write_back_settled().await;
        // JOINEDEDIT1987
        assert!(
            side.is_kept(&edited, &overruled),
            "the edit from before the join is lost"
        );
        let page = edited
            .strip_prefix(&root)
            .expect("a file of the vault")
            .with_extension("");
        let page = format!("\u{201c}{}\u{201d}", page.display());
        let told = side.frontend.degraded_bus().expect("the bus").current();
        assert!(
            told.iter().any(
                |told| matches!(&told.reason, ConditionKind::FileSync(notice)
                if notice.kind == holon_conditions::FileSyncKind::KeptCopy
                    && format!("{:?}", notice.detail).contains(&page))
            ),
            "no notice of a kept copy names {page}: {told:#?}"
        );
        let org = fs.read_to_string(&edited).await.expect("the page file");
        let org = org.replace("* join-toggle", "* changed again");
        fs.write(&edited, org.as_bytes()).await.expect("the write");
        assert!(side.read_in(fs.last_change_seq(), LIMIT).await, "not read");
        side.write_back_settled().await;
        assert_eq!(side.conflict_copies().len(), 1, "a copy");
        let now = fs.read(&unreadable).await.expect("the unreadable file");
        assert!(now == bytes, "Holon wrote over the unreadable file");
    });
    whole.change("join-toggle", "changed again");
    come_in(&joiner, &whole, "an edit in the same session");
    assert!(
        !joiner.side.everyday(),
        "the start that joins is an everyday one"
    );

    let joiner = joiner.restart(|_| async {});
    assert!(
        !joiner.side.everyday(),
        "a file is not read, and the start is an everyday one"
    );
    come_in(&joiner, &whole, "a start before the file could be read");
    joiner.run(async {
        let side = &joiner.side;
        let org = old.replace("* both-note", "* text of the file");
        fs.write(&unreadable, org.as_bytes())
            .await
            .expect("the write");
        assert!(side.read_in(fs.last_change_seq(), LIMIT).await, "not read");
        side.write_back_settled().await;
        assert!(
            side.is_kept(&unreadable, &org),
            "{:#?}",
            side.conflict_copies()
        );
    });
    come_in(&joiner, &whole, "the file can be read");
    let joiner = joiner.restart(|_| async {});
    assert!(
        joiner.side.everyday(),
        "each file was read, and the start is no everyday one"
    );
    assert!(!unread.exists(), "every file is read, and the note stays");
    let wrong = joiner.run(async { wrong_or_lost(&joiner.side.blocks().await, &whole.joined.0) });
    assert!(wrong.is_empty(), "after the next start: {wrong:#?}");
}

#[test]
fn a_page_file_that_is_no_text_holds_up_no_other_page() {
    a_page_file_that_cannot_be_read(Unreadable::NoText);
}

#[test]
fn a_page_file_that_the_format_refuses_holds_up_no_other_page() {
    a_page_file_that_cannot_be_read(Unreadable::TwoIds);
}

/// As [`filled`], and the owner has a line that no compression makes short, so
/// most packets of a copy carry the document.
fn filled_with_a_long_line() -> (Device, Device, Whole) {
    let (owner, joiner, mut whole) = filled();
    let parts = (1..5_000_u64).map(|n| n.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let long: String = parts.map(|part| format!("{part:016x}")).collect();
    let write = owner.run(owner.side.write(OWNER_NOTE, &long));
    write.expect("the long line");
    whole.change(OWNER_NOTE, &long);
    (owner, joiner, whole)
}

/// How often a test cuts a copy again that was whole before the cut.
const TRIES: usize = 5;

/// Two devices whose join has half of the owner's document over the held link.
/// iroh can open a direct path beside that link, and then the copy goes on:
/// [`is_whole`] says so after the cut.
fn half_copied(owner: &Device, joiner: &Device) -> (Link, JoinHandle<anyhow::Result<()>>) {
    let all = loro::ExportMode::all_updates();
    let document = owner.document().with_read(|d| Ok(d.export(all)?.len()));
    let half = document.expect("the owner's document") / 2;
    let (invite, link) = owner.run(held_invite(&owner.side));
    let _in_runtime = joiner.runtime.enter();
    let join = joiner.side.join(&invite);
    joiner.run(async {
        tokio::select! {
            () = link.carry(half) => {}
            () = ended(&join) => {}
        }
    });
    assert_eq!(joiner.side.copies().len(), 1, "no copy runs");
    (link, join)
}

async fn ended(join: &JoinHandle<anyhow::Result<()>>) {
    while !join.is_finished() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Whether a copy in `store_dir` has all of the owner's document at `owner`.
fn is_whole(store_dir: &Path, owner: &loro::VersionVector) -> bool {
    // Before the look at the copy, which can become ready meanwhile.
    let ready = pairing_swap::read_marker(store_dir).expect("the pairing marker");
    let snapshots = copies_in(store_dir).into_iter();
    let whole = snapshots
        .map(|copy| pairing_swap::global_snapshot(&copy))
        .filter(|snapshot| snapshot.exists())
        .any(|snapshot| {
            let copy = LoroDocument::load_from_file(&snapshot, "copy".to_string());
            let copy = copy.expect("the copy's document");
            let has = copy.with_read(|d| Ok(d.oplog_vv())).expect("its version");
            has >= *owner
        });
    assert!(whole || ready.is_none(), "half a copy is called ready");
    whole
}

/// Stops `joiner` in the middle of a copy and starts it again.
fn stopped_in_a_copy(owner: &Device, mut joiner: Device) -> Device {
    let version = owner.version();
    for went_around in 0..TRIES {
        let _held = half_copied(owner, &joiner);
        let mut whole = false;
        joiner = joiner.restart(|dir| {
            assert_eq!(copies_in(&dir).len(), 1, "the stop left no copy");
            whole = is_whole(&dir, &version);
            if whole {
                pairing_swap::remove_marker(&dir).expect("the marker is removed");
                pairing_swap::remove_copies(&dir).expect("the copy is removed");
            }
            async {}
        });
        withdraw_offer(owner);
        if !whole {
            eprintln!("copies that went around the held link: {went_around}");
            return joiner;
        }
    }
    panic!("{TRIES} copies went around the held link");
}

/// Cancels a join of `joiner` in the middle of its copy.
fn cancelled_in_a_copy(owner: &Device, joiner: &Device, whole: &Whole) {
    let version = owner.version();
    let store_dir = joiner.side.store.storage_dir();
    let cancel = || joiner.run(joiner.side.run("device", "pair_cancel_join", &[]));
    let mut unseen = false;
    for went_around in 0..TRIES {
        let (_link, join) = half_copied(owner, joiner);
        if unseen {
            let end = async { tokio::time::timeout(Duration::from_secs(5), ended(&join)).await };
            eprintln!("a copy watched to its end: {:?}", joiner.run(end));
        }
        let was_whole = is_whole(store_dir, &version);
        let cancelled = cancel();
        let end = joiner.run(async { tokio::time::timeout(LIMIT, join).await });
        let end = end.expect("the join ends").expect("the join's task");
        if let Err(refused) = cancelled {
            assert!(is_whole(store_dir, &version), "not cancelled: {refused:#}");
            cancel().expect("the whole copy is taken back");
        }
        assert_not_joined(joiner, whole);
        withdraw_offer(owner);
        // The cancel removed a ready copy that no look saw, so the next one is
        // watched: if half a copy becomes ready, it does so there too.
        unseen = end.is_ok() && !was_whole;
        if let Err(end) = end {
            assert_eq!(end.to_string(), "Cancelled");
            if !was_whole {
                eprintln!("copies that went around the held link: {went_around}");
                return;
            }
        }
    }
    panic!("{TRIES} copies went around the held link");
}

/// The device is as it was before the join.
fn assert_not_joined(joiner: &Device, whole: &Whole) {
    assert_eq!(joiner.side.copies(), [] as [PathBuf; 0]);
    assert!(!joiner.side.ready() && !joiner.side.paired(), "joined");
    let (blocks, files) = &whole.own;
    let wrong = joiner.run(joiner.side.differs_from(blocks, files));
    assert_none(wrong.into_iter());
}

/// The same two devices, after a join that did not end well.
fn joins_after_all(owner: &Device, joiner: Device, whole: &Whole) {
    joiner.join(owner);
    let joiner = joiner.restart(|_| async {});
    assert!(joiner.side.paired(), "the next join is not joined");
    assert_eq!(joiner.side.copies(), [] as [PathBuf; 0]);
    assert_none(joiner.differs_from(whole).into_iter());
}

fn withdraw_offer(owner: &Device) {
    let withdrawn = owner.run(owner.side.run("device", "pair_cancel", &[]));
    withdrawn.expect("the offer is withdrawn");
}

/// One order of steps, nothing to draw: Holon stops in the middle of a copy.
#[test]
fn a_stop_in_the_middle_of_a_copy_leaves_the_device_as_it_was() {
    let (owner, joiner, whole) = filled_with_a_long_line();
    let joiner = stopped_in_a_copy(&owner, joiner);
    assert_not_joined(&joiner, &whole);
    joins_after_all(&owner, joiner, &whole);
}

/// One order of steps, nothing to draw: the person cancels two joins of one
/// session, each in the middle of its copy.
#[test]
fn a_cancel_in_the_middle_of_a_copy_leaves_the_device_as_it_was() {
    let (owner, joiner, whole) = filled_with_a_long_line();
    for _ in 0..2 {
        cancelled_in_a_copy(&owner, &joiner, &whole);
    }
    let joiner = joiner.restart(|_| async {});
    assert_not_joined(&joiner, &whole);
    joins_after_all(&owner, joiner, &whole);
}

/// What the person did to a line before the pairing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Line {
    Kept,
    Rewritten,
    Deleted,
}

/// The pages of a device: the one that the other device has too, a page of its
/// own, and a page under each.
const PAGES: usize = 4;

/// The page of place `n`, and the page above it.
fn page(n: usize, device: &str) -> (String, Option<String>) {
    match n {
        0 => (BOTH_PAGE.to_string(), None),
        1 => (format!("{device}-page"), None),
        _ => {
            let above = page(n - 2, device).0;
            (format!("{device}-under-{above}"), Some(above))
        }
    }
}

/// What the person wrote on each page of a device. Each line but the first was
/// put behind the first, so the page shows them in another order.
type Pages = [Vec<Line>; PAGES];

fn line_id(page: &str, device: &str, n: usize) -> String {
    format!("{page}-line-{device}-{n}")
}

/// The page files after the join: on a page of both devices the lines of the
/// owner come first.
fn page_texts(devices: &[(&str, &Pages)]) -> Texts {
    let mut texts = Texts::new();
    for (device, pages) in devices {
        for (n, lines) in pages.iter().enumerate() {
            let (id, above) = page(n, device);
            let path = Path::new(&above.unwrap_or_default()).join(format!("{id}.org"));
            let org = texts.entry(path).or_insert(format!("#+ID: {id}\n"));
            let shown = (0..lines.len()).take(1).chain((1..lines.len()).rev());
            for n in shown {
                let content = match lines[n] {
                    Line::Kept => "a line",
                    Line::Rewritten => "rewritten",
                    Line::Deleted => continue,
                };
                let id = line_id(&id, device, n);
                *org += &format!("* {content}\n:PROPERTIES:\n:ID: {id}\n:END:\n");
            }
        }
    }
    texts
}

impl Device {
    fn texts(&self) -> Texts {
        self.run(self.side.texts())
    }

    fn write_pages(&self, device: &str, pages: &Pages) {
        let side = &self.side;
        self.run(async {
            for (n, lines) in pages.iter().enumerate() {
                let (page, above) = page(n, device);
                side.create_page(&page, above.as_deref()).await;
                let first = line_id(&page, device, 0);
                for n in 0..lines.len() {
                    let id = line_id(&page, device, n);
                    let after = (n > 0).then_some(first.as_str());
                    side.create_line(&id, "a line", &page, after).await;
                }
                for (n, line) in lines.iter().enumerate() {
                    let id = line_id(&page, device, n);
                    match line {
                        Line::Kept => {}
                        Line::Rewritten => side.write(&id, "rewritten").await.expect("the edit"),
                        Line::Deleted => {
                            let id = [("id", text(uri(&id)))];
                            side.run("block", "delete", &id).await.expect("the delete");
                        }
                    }
                }
                // Without a join too, a page written at once can lack its file.
                side.write_back_settled().await;
            }
        });
    }

    /// Every page file is as `whole` says, to the byte, and stays so.
    fn assert_texts(&self, whole: &Texts, when: &str) {
        let end = std::time::Instant::now() + LIMIT;
        while self.texts() != *whole && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.run(self.side.write_back_settled());
        let now = self.texts();
        let none = String::new();
        let paths: BTreeSet<_> = now.keys().chain(whole.keys()).collect();
        assert_none(paths.into_iter().filter_map(|path| {
            let (has, wants) = (now.get(path), whole.get(path));
            (has != wants).then(|| {
                format!(
                    "{when}: {} (there {}, expected {}) is\n{}, not\n{}",
                    path.display(),
                    has.is_some(),
                    wants.is_some(),
                    has.unwrap_or(&none),
                    wants.unwrap_or(&none),
                )
            })
        }));
    }
}

/// Both devices write their pages, the one joins the other, and both start
/// again.
fn joined_page_files(owners: &Pages, joiners: &Pages) {
    let (owner, joiner) = (Device::new(), Device::new());
    // The pages that Holon writes itself.
    owner.run(owner.side.write_back_settled());
    let first = owner.texts();
    joiner.assert_texts(&first, "a new device");
    let with_first = |devices: &[(&str, &Pages)]| {
        let mut texts = page_texts(devices);
        texts.extend(first.clone());
        texts
    };
    for (device, name, pages) in [(&owner, "owner", owners), (&joiner, "joiner", joiners)] {
        device.write_pages(name, pages);
        device.assert_texts(&with_first(&[(name, pages)]), &format!("{name} alone"));
    }

    let whole = with_first(&[("owner", owners), ("joiner", joiners)]);
    joiner.join(&owner);
    let joiner = joiner.restart(|_| async {});
    assert!(joiner.side.paired(), "not joined");
    joiner.assert_texts(&whole, "the joiner after the join");

    for (to, from) in [(&owner, &joiner), (&joiner, &owner)] {
        to.receive(from).expect("a round of the sync");
    }
    owner.assert_texts(&whole, "the owner after the sync");
    joiner.assert_texts(&whole, "the joiner after the sync");

    let again = |device: Device| device.restart(|_| async {});
    again(owner).assert_texts(&whole, "the owner after its next start");
    again(joiner).assert_texts(&whole, "the joiner after its next start");
}

#[test]
fn a_join_keeps_every_line_of_every_page_file_fixed_case() {
    use Line::*;
    let pages = [
        vec![Kept, Rewritten, Deleted, Kept],
        vec![Kept, Kept, Deleted],
        vec![Deleted, Kept, Rewritten],
        vec![Rewritten, Kept],
    ];
    joined_page_files(&pages, &pages);
}

#[test]
fn a_join_keeps_every_line_of_every_page_file() {
    let line = proptest::sample::select(vec![Line::Kept, Line::Rewritten, Line::Deleted]);
    // Without a join, a page whose lines are all deleted can keep them in its
    // file, so no page is drawn that way.
    let lines = proptest::collection::vec(line, 0..=4).prop_filter("a line stays", |lines| {
        lines.is_empty() || lines.iter().any(|line| *line != Line::Deleted)
    });
    let pages = proptest::array::uniform4(lines);
    proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 8,
        // Each red file costs `LIMIT`.
        max_shrink_iters: 0,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&(pages.clone(), pages), |(owners, joiners)| {
        joined_page_files(&owners, &joiners);
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
}
