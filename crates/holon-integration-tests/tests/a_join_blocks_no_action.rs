//! While a device copies the store of the device it joins, each other action
//! of the person ends, and each is in the store that the join leaves.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::net::SocketAddr;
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
use holon_loro::LoroDocumentStore;
use holon_loro::device_pairing_op::DevicePairing;
use holon_loro::device_pairing_op::PairingInvite;
use holon_loro::device_pairing_op::SwapPlace;
use holon_loro::device_pairing_op::hold_next_boot;
use holon_loro::loro_document_store::DocScope;
use holon_loro::pairing_swap;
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

    /// Waits until the person sees `blocks`.
    async fn rows_show(&self, blocks: &Blocks) -> Result<(), String> {
        let mut wrong = Vec::new();
        let same = async {
            loop {
                let rows = self.session.block_query().snapshot().await.expect("rows");
                let rows: Blocks = rows
                    .iter_blocks()
                    .map(|b| (b.id.to_string(), described(b)))
                    .collect();
                wrong = blocks
                    .iter()
                    .filter(|(id, block)| rows.get(*id) != Some(block))
                    .map(|(id, block)| format!("{id}: {:?}, not {block:?}", rows.get(id)))
                    .collect();
                if wrong.is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        match tokio::time::timeout(LIMIT, same).await {
            Ok(()) => Ok(()),
            Err(_) => Err(wrong.join("; ")),
        }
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

async fn rig() -> Rig {
    let (owner, bundle) = (boot().await, boot().await);
    let joiner = Joiner::of(bundle.frontend.as_ref().expect("a frontend"));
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
    let owning = Joiner::of(owner.frontend.as_ref().expect("a frontend"));
    owning.create(OWNER_PAGE, None).await;
    owning.create(OWNER_NOTE, Some(OWNER_PAGE)).await;

    let offer = owner
        .session
        .as_ref()
        .expect("a session")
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

    Rig {
        joiner,
        invite,
        open,
        _devices: (owner, bundle),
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
#[test]
fn an_edit_inside_the_exchange_is_kept() {
    let mut lost = Vec::new();
    for place in SwapPlace::ALL {
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        lost.extend(runtime.block_on(edits_lost_at(place)));
    }
    assert!(lost.is_empty(), "lost edits:\n{}", lost.join("\n"));
}

async fn edits_lost_at(place: SwapPlace) -> Vec<String> {
    let rig = rig().await;
    let joiner = &rig.joiner;
    joiner.page_file(PAGE, "* join-file").await;
    let (reached, go_on) = joiner.pairing.hold_next_swap(place);
    rig.open.send_replace(true);
    let join = joiner.join(&rig.invite);
    tokio::time::timeout(Duration::from_secs(60), reached)
        .await
        .expect("the exchange comes to its place within 60 s")
        .expect("the exchange goes on to its place");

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

    let mut lost = Vec::new();
    for (id, text) in [(edit.target(), "changed"), (IN_FILE, "changed in the file")] {
        let seen = joiner.seen(id).await;
        if seen != Some((text.to_string(), None)) {
            lost.push(format!("{place:?}: `{id}` is {seen:?}, not `{text}`"));
        }
    }
    if lost.is_empty() {
        joiner.page_file(PAGE, "* changed\n").await;
        joiner.page_file(PAGE, "* changed in the file").await;
    }
    lost
}

/// Every place of the exchange, so nothing is left to draw. Holon stops there
/// and starts again: the device holds its old store or the joined one, whole.
#[test]
fn a_stop_inside_the_exchange_leaves_one_whole_store() {
    let broken: Vec<_> = SwapPlace::ALL
        .into_iter()
        .filter_map(|place| broken_after_stops(place, None).err())
        .collect();
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

/// The start after the first stop finishes the exchange, and Holon stops in
/// that too. A stop at `Marked` leaves nothing to finish.
#[test]
fn a_second_stop_inside_the_repair_leaves_one_whole_store() {
    let mut broken = Vec::new();
    for place in SwapPlace::ALL {
        for second in [SwapPlace::Reimported, SwapPlace::Recorded] {
            if place != SwapPlace::Marked {
                broken.extend(broken_after_stops(place, Some(second)).err());
            }
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

fn broken_after_stops(place: SwapPlace, second: Option<SwapPlace>) -> Result<(), String> {
    let runtime = || tokio::runtime::Runtime::new().expect("a runtime");
    let within = Duration::from_secs(60);

    let first = runtime();
    let (stopped, go_on, own, joined) = first.block_on(async {
        let rig = rig().await;
        let joiner = &rig.joiner;
        joiner.page_file(PAGE, "* join-file").await;
        let own = joiner.blocks().await;
        let owner = rig._devices.0.frontend.as_ref().expect("a frontend");
        let mut joined = Joiner::of(owner).blocks().await;
        joined.extend(own.clone());

        let (reached, go_on) = joiner.pairing.hold_next_swap(place);
        rig.open.send_replace(true);
        let _join = joiner.join(&rig.invite);
        tokio::time::timeout(within, reached)
            .await
            .expect("the exchange comes to its place within 60 s")
            .expect("the exchange goes on to its place");
        (joiner.frontend.after_stop(), go_on, own, joined)
    });
    drop(first);
    assert!(go_on.send(()).is_err(), "{place:?}: the exchange went on");

    if let Some(second) = second {
        stop_in_boot(&stopped, second);
    }

    let last = runtime();
    last.block_on(async {
        let frontend = Arc::new(stopped.boot().await);
        let joiner = Joiner::of(&frontend);
        let whole = if joiner.paired() { &joined } else { &own };
        let after = joiner.blocks().await;
        let mut wrong: Vec<_> = whole
            .iter()
            .filter(|(id, block)| after.get(*id) != Some(block))
            .map(|(id, block)| format!("{id} is {:?}, not {block:?}", after.get(id)))
            .collect();
        wrong.extend(
            after
                .keys()
                .filter(|id| !whole.contains_key(*id))
                .map(|id| format!("{id} is new")),
        );
        if wrong.is_empty() {
            wrong.extend(joiner.rows_show(whole).await.err());
        }
        if wrong.is_empty() {
            joiner.page_file(PAGE, "* join-file").await;
            if joiner.paired() {
                joiner.page_file(OWNER_PAGE, "* owner-note").await;
            }
            return Ok(());
        }
        Err(format!(
            "{place:?}, then {second:?}, paired {}: {}",
            joiner.paired(),
            wrong.join("; ")
        ))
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
