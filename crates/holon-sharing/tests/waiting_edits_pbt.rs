//! Edits that arrive before the history they build on are reported as waiting
//! until they can be seen, and no order, repetition or restart loses one.
//!
//! Two or three authors exchange edits; each author's own edits are cut into
//! envelopes that reach the receiver's log in a drawn order. The oracle is a
//! set: an edit can be seen when it and every edit its author held arrived.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use holon_api::TestClock;
use holon_loro::ContainerRegistry;
use holon_loro::DocScope;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::container_registry::ROOT_CONTAINER_ID;
use holon_loro::sync_transport::BlobKind;
use holon_loro::sync_transport::BlobSig;
use holon_loro::sync_transport::ContainerLogId;
use holon_loro::sync_transport::Cursor;
use holon_loro::sync_transport::Envelope;
use holon_loro::sync_transport::InMemoryRelay;
use holon_loro::sync_transport::MembershipProof;
use holon_loro::sync_transport::StablePeerId;
use holon_loro::sync_transport::SyncTransport;
use holon_sharing::AcceptorContext;
use holon_sharing::BlockId;
use holon_sharing::Capabilities;
use holon_sharing::Capability;
use holon_sharing::Issuer;
use holon_sharing::Lease;
use holon_sharing::MembershipCert;
use holon_sharing::MembershipChain;
use holon_sharing::Principal;
use holon_sharing::SyncReport;
use holon_sharing::SyncSession;
use holon_sharing::UnverifiedAuthority;
use holon_sharing::UnverifiedVerifier;
use holon_sharing::acceptor::blob_canonical_bytes;
use holon_sharing::acceptor::encode_chain;
use holon_sharing::sync::pull_once;
use loro::LoroDoc;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tempfile::TempDir;

const EDITS: &str = "edits";
const RECEIVER: &str = "receiver";
const RECEIVER_PEER: u64 = 1000;

/// An author's n-th edit. It is one Loro op, so `1` is its counter too.
type Edit = (usize, usize);

#[derive(Clone, Debug)]
enum Write {
    /// `cut` ends the author's current envelope after this edit.
    Edit { author: usize, cut: bool },
    /// `to` takes over all that `from` holds.
    Share { from: usize, to: usize },
}

#[derive(Clone, Copy, Debug)]
enum Restart {
    /// The process ends after a save.
    Saved,
    /// The process ends without a save.
    Unsaved,
    /// The document closes after a save and opens again in the same process.
    DocumentOnly,
}

#[derive(Clone, Debug)]
enum Step {
    /// This envelope, modulo their number, reaches the log, perhaps not for
    /// the first time.
    Arrive(usize),
    Pull,
    Restart(Restart),
}

#[derive(Clone, Debug)]
struct Case {
    writes: Vec<Write>,
    steps: Vec<Step>,
}

struct Packet {
    author: usize,
    edits: Vec<Edit>,
    payload: Vec<u8>,
}

struct History {
    /// Per edit, every edit its author held when making it.
    needs: BTreeMap<Edit, BTreeSet<Edit>>,
    packets: Vec<Packet>,
}

fn key((author, n): Edit) -> String {
    format!("a{author}-{n}")
}

fn write_history(writes: &[Write]) -> History {
    let docs: Vec<LoroDoc> = (0..3)
        .map(|author| {
            let doc = LoroDoc::new();
            doc.set_peer_id(author as u64 + 1).unwrap();
            doc
        })
        .collect();
    let mut held = vec![BTreeSet::<Edit>::new(); 3];
    let mut made = [0usize; 3];
    let mut sent = [0usize; 3];
    let mut needs = BTreeMap::new();
    let mut spans = Vec::new();
    for write in writes {
        match *write {
            Write::Edit { author, cut } => {
                let edit = (author, made[author]);
                docs[author].get_map(EDITS).insert(&key(edit), 1).unwrap();
                docs[author].commit();
                needs.insert(edit, held[author].clone());
                held[author].insert(edit);
                made[author] += 1;
                if cut {
                    spans.push((author, sent[author]..made[author]));
                    sent[author] = made[author];
                }
            }
            Write::Share { from, to } => {
                let update = docs[from]
                    .export(loro::ExportMode::updates(&docs[to].oplog_vv()))
                    .unwrap();
                docs[to].import(&update).unwrap();
                let taken = held[from].clone();
                held[to].extend(taken);
            }
        }
    }
    for author in 0..3 {
        if sent[author] < made[author] {
            spans.push((author, sent[author]..made[author]));
        }
    }
    let packets = spans
        .into_iter()
        .map(|(author, range)| Packet {
            author,
            edits: range.clone().map(|n| (author, n)).collect(),
            payload: docs[author]
                .export(loro::ExportMode::updates_in_range(vec![loro::IdSpan::new(
                    author as u64 + 1,
                    range.start as i32,
                    range.end as i32,
                )]))
                .unwrap(),
        })
        .collect();
    History { needs, packets }
}

fn visible(history: &History, arrived: &[usize]) -> BTreeSet<Edit> {
    let mut open: BTreeSet<Edit> = arrived
        .iter()
        .flat_map(|&p| history.packets[p].edits.iter().copied())
        .collect();
    let mut seen = BTreeSet::new();
    loop {
        let ready: Vec<Edit> = open
            .iter()
            .copied()
            .filter(|edit| history.needs[edit].is_subset(&seen))
            .collect();
        if ready.is_empty() {
            return seen;
        }
        for edit in ready {
            open.remove(&edit);
            seen.insert(edit);
        }
    }
}

struct Receiver {
    dir: TempDir,
    store: LoroDocumentStore,
    registry: ContainerRegistry,
    doc: Arc<LoroDocument>,
    session: SyncSession,
    relay: InMemoryRelay,
}

impl Receiver {
    async fn open() -> Self {
        let dir = TempDir::new().unwrap();
        let (store, registry, doc) = open_store(dir.path()).await;
        Self {
            dir,
            store,
            registry,
            doc,
            session: SyncSession::new(),
            relay: InMemoryRelay::new(),
        }
    }

    async fn restart(&mut self, restart: Restart) {
        if !matches!(restart, Restart::Unsaved) {
            self.store.save_all().await.unwrap();
        }
        (self.store, self.registry, self.doc) = open_store(self.dir.path()).await;
        if !matches!(restart, Restart::DocumentOnly) {
            self.session = SyncSession::new();
        }
    }

    async fn arrive(&self, container: &str, author: usize, payload: Vec<u8>) {
        self.relay
            .push(envelope(container, author, payload))
            .await
            .unwrap();
    }

    async fn pull(&mut self) -> SyncReport {
        let clock = TestClock::new(1);
        let receiver = Principal(RECEIVER.into());
        let report = pull_once(
            &self.registry,
            &self.relay,
            &mut self.session,
            &AcceptorContext {
                receiver: &receiver,
                clock: &clock,
                verifier: &UnverifiedVerifier,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.refusals, vec![], "the envelopes are all admissible");
        report
    }

    fn cursor(&self) -> u64 {
        let Cursor(at) = self.session.cursor(&root());
        at
    }

    fn sees(&self, key: &str) -> bool {
        self.doc
            .with_read(|d| Ok(d.get_map(EDITS).get(key).is_some()))
            .unwrap()
    }
}

async fn open_store(dir: &Path) -> (LoroDocumentStore, ContainerRegistry, Arc<LoroDocument>) {
    let store = LoroDocumentStore::new(dir.to_path_buf()).with_peer_id(Some(RECEIVER_PEER));
    let doc = store
        .get_doc(DocScope::Global)
        .await
        .expect("the store opens");
    (store.clone(), ContainerRegistry::new(store), doc)
}

fn root() -> ContainerLogId {
    ContainerLogId(ROOT_CONTAINER_ID.into())
}

fn sender(author: usize) -> StablePeerId {
    StablePeerId(author as u64 + 1)
}

fn envelope(container: &str, author: usize, payload: Vec<u8>) -> Envelope {
    let cert = MembershipCert::issue(
        BlockId(container.into()),
        Principal(RECEIVER.into()),
        Issuer::Owner,
        Capabilities::of([Capability::Read, Capability::Write]),
        false,
        Lease::starting_at(0, 1_000),
        &UnverifiedAuthority,
    );
    let mut envelope = Envelope {
        container: ContainerLogId(container.into()),
        seq: None,
        kind: BlobKind::Update,
        sender: sender(author),
        payload,
        auth: MembershipProof {
            audience: RECEIVER.into(),
            selector: container.into(),
            epoch: 0,
            chain: encode_chain(&MembershipChain::direct(cert)),
        },
        sig: BlobSig(Vec::new()),
        head: None,
    };
    envelope.sig = BlobSig(blob_canonical_bytes(&envelope));
    envelope
}

#[derive(Default)]
struct Witness {
    healed_within_a_pull: Cell<usize>,
    waiting_at_a_pull_end: Cell<usize>,
    waiting_over_a_restart: Cell<usize>,
}

fn count(cell: &Cell<usize>) {
    cell.set(cell.get() + 1);
}

/// Pull, then compare every observable with the set oracle; pull again and
/// expect nothing to be read.
async fn pull_and_check(
    receiver: &mut Receiver,
    history: &History,
    log: &[usize],
    read: usize,
    witness: &Witness,
) -> Result<(), TestCaseError> {
    let report = receiver.pull().await;
    let expected = visible(history, log);
    let is_waiting = |p: usize| {
        !history.packets[p]
            .edits
            .iter()
            .all(|edit| expected.contains(edit))
    };
    let first_waiting = log.iter().position(|&p| is_waiting(p));

    for end in read..log.len() {
        let seen = visible(history, &log[..=end]);
        let packet = &history.packets[log[end]];
        if !is_waiting(log[end]) && !packet.edits.iter().all(|edit| seen.contains(edit)) {
            count(&witness.healed_within_a_pull);
        }
    }
    if first_waiting.is_some() {
        count(&witness.waiting_at_a_pull_end);
    }

    for round in ["the pull", "a pull with nothing new"] {
        for edit in history.needs.keys() {
            prop_assert_eq!(
                receiver.sees(&key(*edit)),
                expected.contains(edit),
                "edit {:?} after {}",
                edit,
                round
            );
        }
        prop_assert_eq!(
            receiver.cursor(),
            first_waiting.unwrap_or(log.len()) as u64,
            "the cursor after {}",
            round
        );
        let report = if round == "the pull" {
            report.clone()
        } else {
            let idle = receiver.pull().await;
            prop_assert_eq!(
                &idle.imported,
                &vec![],
                "a pull with nothing new read again"
            );
            idle
        };
        let told: Vec<_> = report
            .waiting
            .iter()
            .map(|w| (w.container.clone(), w.sender, w.over_limit))
            .collect();
        let expected_notice: Vec<_> = first_waiting
            .map(|at| (root(), sender(history.packets[log[at]].author), false))
            .into_iter()
            .collect();
        prop_assert_eq!(told, expected_notice, "what {} says is waiting", round);
    }
    Ok(())
}

async fn check(case: &Case, witness: &Witness) -> Result<(), TestCaseError> {
    let history = write_history(&case.writes);
    let mut receiver = Receiver::open().await;
    let mut log: Vec<usize> = Vec::new();
    let mut read = 0;
    let mut waits = false;
    for step in &case.steps {
        match step {
            Step::Arrive(which) => {
                let p = which % history.packets.len();
                let packet = &history.packets[p];
                receiver
                    .arrive(ROOT_CONTAINER_ID, packet.author, packet.payload.clone())
                    .await;
                log.push(p);
            }
            Step::Pull => {
                pull_and_check(&mut receiver, &history, &log, read, witness).await?;
                read = log.len();
                let seen = visible(&history, &log);
                waits = log
                    .iter()
                    .flat_map(|&p| &history.packets[p].edits)
                    .any(|edit| !seen.contains(edit));
            }
            Step::Restart(restart) => {
                receiver.restart(*restart).await;
                if waits {
                    count(&witness.waiting_over_a_restart);
                }
                if !matches!(restart, Restart::DocumentOnly) {
                    read = 0;
                }
            }
        }
    }
    for p in (0..history.packets.len()).rev() {
        if !log.contains(&p) {
            let packet = &history.packets[p];
            receiver
                .arrive(ROOT_CONTAINER_ID, packet.author, packet.payload.clone())
                .await;
            log.push(p);
        }
    }
    pull_and_check(&mut receiver, &history, &log, read, witness).await?;
    prop_assert_eq!(
        visible(&history, &log).len(),
        history.needs.len(),
        "the oracle sees every edit once every envelope arrived"
    );
    Ok(())
}

fn fixed_cases() -> Vec<Case> {
    let edit = |author| Write::Edit { author, cut: true };
    let two = vec![edit(0), edit(0)];
    let of_two = Step::Arrive;
    let over = |restart| Case {
        writes: two.clone(),
        steps: vec![
            of_two(1),
            Step::Pull,
            Step::Restart(restart),
            Step::Pull,
            of_two(0),
            Step::Pull,
        ],
    };
    vec![
        over(Restart::Unsaved),
        over(Restart::Saved),
        over(Restart::DocumentOnly),
        // No pull between the reopening and the arrival of the history.
        Case {
            writes: two.clone(),
            steps: vec![
                of_two(1),
                Step::Pull,
                Step::Restart(Restart::DocumentOnly),
                of_two(0),
                Step::Pull,
            ],
        },
        // A plain wrong order within one pull is no fault.
        Case {
            writes: two.clone(),
            steps: vec![of_two(1), of_two(0), Step::Pull],
        },
        // The same waiting envelope twice.
        Case {
            writes: two.clone(),
            steps: vec![of_two(1), Step::Pull, of_two(1), Step::Pull],
        },
        // The missing history is another author's.
        Case {
            writes: vec![edit(0), Write::Share { from: 0, to: 1 }, edit(1)],
            steps: vec![Step::Arrive(1), Step::Pull],
        },
        // The first half of an envelope can be seen, the second half waits.
        Case {
            writes: vec![
                edit(0),
                Write::Edit {
                    author: 1,
                    cut: false,
                },
                Write::Share { from: 0, to: 1 },
                edit(1),
            ],
            steps: vec![Step::Arrive(1), Step::Pull],
        },
    ]
}

fn case_strategy() -> impl Strategy<Value = Case> {
    (2usize..=3)
        .prop_flat_map(|authors| {
            let write = prop_oneof![
                3 => (0..authors, prop::bool::weighted(0.6))
                    .prop_map(|(author, cut)| Write::Edit { author, cut }),
                1 => (0..authors, 1..authors).prop_map(move |(from, off)| Write::Share {
                    from,
                    to: (from + off) % authors,
                }),
            ];
            let step = prop_oneof![
                4 => (0usize..12).prop_map(Step::Arrive),
                2 => Just(Step::Pull),
                1 => prop_oneof![
                    Just(Restart::Saved),
                    Just(Restart::Unsaved),
                    Just(Restart::DocumentOnly),
                ]
                .prop_map(Step::Restart),
            ];
            (
                prop::collection::vec(write, 1..10),
                prop::collection::vec(step, 1..12),
            )
        })
        .prop_map(|(mut writes, steps)| {
            writes.insert(
                0,
                Write::Edit {
                    author: 0,
                    cut: true,
                },
            );
            Case { writes, steps }
        })
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn edits_without_their_history_are_told_until_they_can_be_seen() {
    let runtime = runtime();
    let witness = Witness::default();
    let failures: Vec<String> = fixed_cases()
        .iter()
        .enumerate()
        .filter_map(|(n, case)| {
            runtime
                .block_on(check(case, &witness))
                .err()
                .map(|e| format!("fixed case {n}: {e}"))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    let mut runner = TestRunner::new(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(&case_strategy(), |case| {
            runtime.block_on(check(&case, &witness))
        })
        .unwrap_or_else(|e| panic!("{e}"));

    let counts = [
        ("healed within a pull", witness.healed_within_a_pull.get()),
        ("waiting at a pull end", witness.waiting_at_a_pull_end.get()),
        (
            "waiting over a restart",
            witness.waiting_over_a_restart.get(),
        ),
    ];
    println!("{counts:?}");
    assert!(counts.iter().all(|(_, n)| *n > 0), "vacuous: {counts:?}");
}

/// Two consecutive updates of `author`; the second holds `bytes` bytes that do
/// not compress.
fn small_then_large(author: u64, bytes: usize) -> (Vec<u8>, Vec<u8>) {
    let doc = LoroDoc::new();
    doc.set_peer_id(author + 1).unwrap();
    doc.get_map(EDITS).insert("small", 1).unwrap();
    doc.commit();
    let small = doc.export(loro::ExportMode::all_updates()).unwrap();
    let from = doc.oplog_vv();
    let noise: Vec<u8> = (0..bytes).map(|_| rand::random()).collect();
    doc.get_map(EDITS).insert("large", noise).unwrap();
    doc.commit();
    let large = doc.export(loro::ExportMode::updates(&from)).unwrap();
    assert!(large.len() >= bytes, "the noise must not compress");
    (small, large)
}

const MIB: usize = 1024 * 1024;

/// The case of the size limit, which the property's one-op edits never reach.
#[test]
fn edits_too_large_to_keep_are_told_and_read_again_when_history_arrives() {
    runtime().block_on(async {
        let (small, large) = small_then_large(0, 11 * MIB);
        let mut receiver = Receiver::open().await;
        let own = LoroDoc::new();
        own.set_peer_id(2).unwrap();
        own.get_map(EDITS).insert("own", 1).unwrap();
        own.commit();
        let own = own.export(loro::ExportMode::all_updates()).unwrap();
        receiver.arrive(ROOT_CONTAINER_ID, 1, own).await;
        receiver.arrive(ROOT_CONTAINER_ID, 0, large).await;

        let report = receiver.pull().await;
        assert!(receiver.sees("own"), "what can be seen stays");
        assert_eq!(report.waiting.len(), 1, "{:?}", report.waiting);
        assert!(report.waiting[0].over_limit);
        assert_eq!(receiver.pull().await.imported, vec![], "nothing new");

        receiver.arrive(ROOT_CONTAINER_ID, 0, small).await;
        let report = receiver.pull().await;
        assert_eq!(report.waiting, vec![]);
        assert!(receiver.sees("large"));
        assert_eq!(receiver.cursor(), 3);
    });
}

/// One waiting envelope that arrives again and again counts once against the
/// size limit.
#[test]
fn a_repeated_waiting_envelope_does_not_fill_the_limit() {
    runtime().block_on(async {
        let (small, large) = small_then_large(0, 4 * MIB);
        let mut receiver = Receiver::open().await;
        for _ in 0..4 {
            receiver.arrive(ROOT_CONTAINER_ID, 0, large.clone()).await;
            let report = receiver.pull().await;
            assert_eq!(report.waiting.len(), 1, "{:?}", report.waiting);
            assert!(!report.waiting[0].over_limit);
        }
        let (other_small, other_large) = small_then_large(1, 4 * MIB);
        receiver.arrive(ROOT_CONTAINER_ID, 1, other_large).await;
        let report = receiver.pull().await;
        assert!(!report.waiting[0].over_limit, "{:?}", report.waiting);

        receiver.arrive(ROOT_CONTAINER_ID, 0, small).await;
        let report = receiver.pull().await;
        assert!(receiver.sees("large"));
        assert_eq!(report.waiting[0].sender, sender(1));

        receiver.arrive(ROOT_CONTAINER_ID, 1, other_small).await;
        assert_eq!(receiver.pull().await.waiting, vec![]);
    });
}

/// The property has one container; this is the second one.
#[test]
fn other_containers_go_on_while_one_waits() {
    runtime().block_on(async {
        let history = write_history(&[
            Write::Edit {
                author: 0,
                cut: true,
            },
            Write::Edit {
                author: 0,
                cut: true,
            },
        ]);
        let mut receiver = Receiver::open().await;
        let other = Arc::new(LoroDocument::new("other".into()).unwrap());
        receiver
            .registry
            .register_container("other", other.clone())
            .await
            .unwrap();
        let [first, second] = history.packets.as_slice() else {
            panic!("two envelopes");
        };
        receiver
            .arrive(ROOT_CONTAINER_ID, 0, second.payload.clone())
            .await;
        receiver.arrive("other", 0, first.payload.clone()).await;
        let report = receiver.pull().await;
        let waiting: Vec<_> = report.waiting.iter().map(|w| &w.container).collect();
        assert_eq!(waiting, vec![&root()]);
        assert_eq!(
            receiver.session.cursor(&ContainerLogId("other".into())),
            Cursor(1)
        );
        assert!(
            other
                .with_read(|d| Ok(d.get_map(EDITS).get(&key((0, 0))).is_some()))
                .unwrap()
        );
    });
}

/// One author's envelopes in the order of their arrival, and one more, before
/// the envelope at `at`, that claims `claimed` edits of the same author on
/// history nobody has.
#[derive(Clone, Debug)]
struct Claimed {
    order: Vec<usize>,
    at: usize,
    claimed: usize,
}

fn envelopes_and_a_false_claim() -> impl Strategy<Value = Claimed> {
    (2usize..6).prop_flat_map(|count| {
        (
            Just((0..count).collect::<Vec<_>>()).prop_shuffle(),
            0..count,
            1..=count,
        )
            .prop_map(|(order, at, claimed)| Claimed { order, at, claimed })
    })
}

/// Differential: the container shows what a plain Loro doc shows that imports
/// the same envelopes in the same order.
#[test]
fn a_false_claim_hides_no_edit_that_loro_shows() {
    let runtime = runtime();
    let span = |from: usize, to: usize| {
        loro::ExportMode::updates_in_range(vec![loro::IdSpan::new(1, from as i32, to as i32)])
    };
    let write = |doc: &LoroDoc, count: usize| {
        for n in 0..count {
            doc.get_map(EDITS).insert(&key((0, n)), 1).unwrap();
            doc.commit();
        }
    };
    TestRunner::new(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&envelopes_and_a_false_claim(), |case| {
        runtime.block_on(async {
            let author = LoroDoc::new();
            author.set_peer_id(1).unwrap();
            write(&author, case.order.len());
            let unknown = LoroDoc::new();
            unknown.set_peer_id(99).unwrap();
            unknown.get_map("other").insert("x", 1).unwrap();
            unknown.commit();
            let liar = LoroDoc::new();
            liar.set_peer_id(1).unwrap();
            liar.import(&unknown.export(loro::ExportMode::all_updates()).unwrap())
                .unwrap();
            write(&liar, case.claimed);

            let mut payloads: Vec<Vec<u8>> = case
                .order
                .iter()
                .map(|n| author.export(span(*n, n + 1)).unwrap())
                .collect();
            payloads.insert(case.at, liar.export(span(0, case.claimed)).unwrap());

            let plain = LoroDoc::new();
            let mut receiver = Receiver::open().await;
            for payload in payloads {
                plain.import(&payload).unwrap();
                receiver.arrive(ROOT_CONTAINER_ID, 0, payload).await;
                receiver.pull().await;
            }
            for n in 0..case.order.len() {
                let edit = key((0, n));
                prop_assert_eq!(
                    receiver.sees(&edit),
                    plain.get_map(EDITS).get(&edit).is_some(),
                    "edit {}: the container (left) against Loro alone (right)",
                    n
                );
            }
            Ok(())
        })
    })
    .unwrap_or_else(|e| panic!("{e}"));
}
