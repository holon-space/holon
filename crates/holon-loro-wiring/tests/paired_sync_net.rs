//! Drawn runs of an owner and one to three phones, each a real
//! `PairedSyncNet` over a real `LoroDoc`; only the exchange between them is
//! scripted. Every settled point is checked against the properties of
//! PairedSync.tla, and the whole run is replayed against the spec.
//!
//! `PAIRED_SYNC_ONLY=<property>` checks one property and skips the replay, as
//! a config of the spec with one property does. `PAIRED_SYNC_CASES` sets the
//! number of drawn runs.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon_api::Value;
use holon_api::clock::TestClock;
use holon_conditions::condition_bus::ConditionBus;
use holon_conditions::condition_bus::ConditionKind;
use holon_loro_wiring::paired_sync_net as net;
use holon_loro_wiring::paired_sync_net::Boot;
use holon_loro_wiring::paired_sync_net::PairedSyncEngine;
use holon_loro_wiring::paired_sync_net::PairedSyncNet;
use holon_loro_wiring::paired_sync_net::RoundFailure;
use holon_net::exec::Payload;
use iroh::EndpointId;
use iroh::SecretKey;
use loro::ExportMode;
use loro::LoroDoc;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const NAMES: [&str; 4] = ["mac", "p1", "p2", "p3"];
const OWNER: usize = 0;
const TICK: Duration = Duration::from_millis(250);

/// The number of edits of each device.
type Version = [i32; 4];

fn key(device: usize) -> EndpointId {
    SecretKey::from_bytes(&[device as u8 + 1; 32]).public()
}

fn device(key: EndpointId) -> usize {
    (0..NAMES.len())
        .find(|d| self::key(*d) == key)
        .expect("the key of a device of the run")
}

fn new_doc(device: usize) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.set_peer_id(device as u64).unwrap();
    doc
}

fn version(doc: &LoroDoc) -> Version {
    let vv = doc.oplog_vv();
    std::array::from_fn(|e| vv.get(&(e as u64)).copied().unwrap_or(0))
}

fn join(a: Version, b: Version) -> Version {
    std::array::from_fn(|e| a[e].max(b[e]))
}

fn leq(a: Version, b: Version) -> bool {
    a.iter().zip(b).all(|(a, b)| *a <= b)
}

/// The document of one moment, as a round carries it.
#[derive(Clone)]
struct Sent {
    bytes: Vec<u8>,
    version: Version,
}

impl Sent {
    fn of(doc: &LoroDoc) -> Self {
        Self {
            bytes: doc.export(ExportMode::all_updates()).unwrap(),
            version: version(doc),
        }
    }
}

enum Answer {
    Reply(Sent),
    Unreachable,
    Refused,
}

/// A dialled round that waits for its answer.
struct Call {
    to: usize,
    sent: Sent,
    answer: oneshot::Sender<Answer>,
}

struct Inbound {
    sent: Sent,
    /// The import waits for it, when there is one.
    hold: Option<oneshot::Receiver<()>>,
    reply: oneshot::Sender<Sent>,
}

/// What a device keeps on disk beside its document.
#[derive(Default)]
struct Disk {
    list: BTreeSet<usize>,
    ledger: BTreeMap<usize, Version>,
}

struct Engine {
    doc: Arc<LoroDoc>,
    disk: Arc<Mutex<Disk>>,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Engine {
    fn import(&self, from: usize, sent: &Sent) {
        self.doc.import(&sent.bytes).unwrap();
        let mut disk = self.disk.lock().unwrap();
        let row = disk.ledger.entry(from).or_default();
        *row = join(*row, sent.version);
    }
}

#[async_trait::async_trait]
impl PairedSyncEngine for Engine {
    type Inbound = Inbound;

    async fn enroll(&self, peer: EndpointId) -> anyhow::Result<()> {
        let mut disk = self.disk.lock().unwrap();
        disk.list.insert(device(peer));
        disk.ledger.insert(device(peer), Version::default());
        Ok(())
    }

    async fn round(&self, peer: EndpointId) -> Result<(), RoundFailure> {
        let (answer, answered) = oneshot::channel();
        self.calls.lock().unwrap().push(Call {
            to: device(peer),
            sent: Sent::of(&self.doc),
            answer,
        });
        match answered.await.expect("the run answers each live round") {
            Answer::Reply(sent) => {
                self.import(device(peer), &sent);
                Ok(())
            }
            Answer::Unreachable => Err(RoundFailure::Unreachable(anyhow::anyhow!("no answer"))),
            Answer::Refused => Err(RoundFailure::Refused(anyhow::anyhow!("store refuses"))),
        }
    }

    async fn serve(&self, peer: EndpointId, inbound: Inbound) -> Result<(), RoundFailure> {
        if let Some(hold) = inbound.hold {
            hold.await.expect("the run releases a held round");
        }
        self.import(device(peer), &inbound.sent);
        assert!(
            inbound.reply.send(Sent::of(&self.doc)).is_ok(),
            "the run takes the reply"
        );
        Ok(())
    }
}

/// The inputs a round is for: `LocalCommit` and `Resume`.
type Input = (i64, i64);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    Running,
    Stopping,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Swap {
    Unpaired,
    Swapping,
    Done,
}

struct Flight {
    input: Input,
    version: Version,
    answer: oneshot::Sender<Answer>,
    at: At,
}

enum At {
    Sent(Sent),
    Reply(Sent),
}

type Net = PairedSyncNet<Engine>;

struct Device {
    doc: Arc<LoroDoc>,
    disk: Arc<Mutex<Disk>>,
    swap: Swap,
    staged: Option<Sent>,
    calls: Arc<Mutex<Vec<Call>>>,
    bus: Arc<ConditionBus>,
    net: Option<Arc<Net>>,
    stop: Option<JoinHandle<anyhow::Result<()>>>,
    pending: bool,
    flights: BTreeMap<usize, Flight>,
    /// The input of the last failed round with each peer.
    failed: BTreeMap<usize, Input>,
    /// The peers that the last round of this process, dialled or served, did
    /// not reach.
    unreached: BTreeSet<usize>,
    /// When a dialled round last succeeded.
    succeeded: BTreeMap<usize, i64>,
}

impl Device {
    fn new(d: usize) -> Self {
        Self {
            doc: Arc::new(new_doc(d)),
            disk: Arc::default(),
            swap: if d == OWNER {
                Swap::Done
            } else {
                Swap::Unpaired
            },
            staged: None,
            calls: Arc::default(),
            bus: Arc::default(),
            net: None,
            stop: None,
            pending: false,
            flights: BTreeMap::new(),
            failed: BTreeMap::new(),
            unreached: BTreeSet::new(),
            succeeded: BTreeMap::new(),
        }
    }

    fn boot(&mut self, d: usize, clock: &TestClock) {
        let doc = new_doc(d);
        doc.import(&Sent::of(&self.doc).bytes).unwrap();
        self.doc = Arc::new(doc);
        self.calls = Arc::default();
        self.bus = Arc::default();
        let engine = Engine {
            doc: self.doc.clone(),
            disk: self.disk.clone(),
            calls: self.calls.clone(),
        };
        let boot = Boot {
            enrolled: self
                .disk
                .lock()
                .unwrap()
                .list
                .iter()
                .map(|p| key(*p))
                .collect(),
            swapping: self.swap == Swap::Swapping,
        };
        self.net = Some(Arc::new(PairedSyncNet::start(
            Arc::new(engine),
            self.doc.clone(),
            self.bus.clone(),
            Arc::new(clock.clone()),
            boot,
        )));
    }

    fn phase(&self) -> Phase {
        match (&self.net, &self.stop) {
            (Some(_), None) => Phase::Running,
            (Some(_), Some(_)) => Phase::Stopping,
            (None, _) => Phase::Stopped,
        }
    }

    fn net(&self) -> &Arc<Net> {
        self.net.as_ref().expect("the process runs")
    }

    /// The memory of the process is gone.
    fn forget(&mut self) {
        self.net = None;
        self.stop = None;
        self.pending = false;
        self.failed.clear();
        self.unreached.clear();
        self.succeeded.clear();
    }
}

#[derive(Clone, Debug, PartialEq)]
struct SeenFlight {
    at: &'static str,
    input: Input,
    version: Version,
}

/// The state of one device in the terms of the spec, read from its net, its
/// document and its disk.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    have: Version,
    ledger: BTreeMap<usize, Version>,
    list: BTreeSet<usize>,
    swap: Swap,
    staged: Version,
    phase: Phase,
    pending: bool,
    input: Input,
    synced: BTreeMap<usize, Input>,
    flights: BTreeMap<usize, SeenFlight>,
    marks: BTreeMap<usize, (&'static str, Input)>,
    /// The peers whose last round broke, and whose pause since has ended.
    again: BTreeSet<usize>,
    /// The broken round that the last pause followed.
    paused: BTreeMap<usize, i64>,
    /// The rounds that failed so, by the outcomes that the run gave.
    unreached: BTreeSet<usize>,
    /// The `peer-unreachable` conditions on the bus.
    shown: BTreeMap<usize, Option<i64>>,
    succeeded: BTreeMap<usize, i64>,
}

fn record(payload: &Payload, field: &str) -> i64 {
    let Payload::Record(row) = payload else {
        panic!("not a record: {payload:?}");
    };
    match row.get(field) {
        Some(Value::Integer(n)) => *n,
        other => panic!("{field} = {other:?}"),
    }
}

fn peer(subject: &str) -> usize {
    device(subject.parse().expect("the subject is a device key"))
}

impl Seen {
    fn of(dev: &Device) -> Self {
        let disk = dev.disk.lock().unwrap();
        let mut seen = Seen {
            have: version(&dev.doc),
            ledger: disk.ledger.clone(),
            list: disk.list.clone(),
            swap: dev.swap,
            staged: dev.staged.as_ref().map_or([0; 4], |s| s.version),
            phase: dev.phase(),
            pending: dev.pending,
            input: (0, 0),
            synced: BTreeMap::new(),
            flights: dev
                .flights
                .iter()
                .map(|(p, f)| {
                    let at = match f.at {
                        At::Sent(_) => "sent",
                        At::Reply(_) => "reply",
                    };
                    let (input, version) = (f.input, f.version);
                    (*p, SeenFlight { at, input, version })
                })
                .collect(),
            marks: BTreeMap::new(),
            again: BTreeSet::new(),
            paused: BTreeMap::new(),
            unreached: dev.unreached.clone(),
            shown: dev
                .bus
                .current()
                .into_iter()
                .map(|c| match c.reason {
                    ConditionKind::PeerUnreachable {
                        container,
                        last_success_ms,
                    } => {
                        assert_eq!(container, "root");
                        (peer(&c.subject), last_success_ms)
                    }
                    other => panic!("the net raises no {other:?}"),
                })
                .collect(),
            succeeded: dev.succeeded.clone(),
        };
        let Some(net) = &dev.net else { return seen };
        net.shell().read(|exec| {
            let row = |place: &str, subject: &str, field: &str| {
                record(
                    &exec.tokens().token(place, subject).expect("a row").payload,
                    field,
                )
            };
            seen.input = (
                row(net::LOCAL_COMMIT, net::GLOBAL, "seq"),
                row(net::RESUME, net::GLOBAL, "generation"),
            );
            for s in exec.tokens().subjects(net::SYNCED) {
                let input = (
                    row(net::SYNCED, s.as_str(), "seq"),
                    row(net::SYNCED, s.as_str(), "generation"),
                );
                seen.synced.insert(peer(s.as_str()), input);
            }
            for (_, s, mark) in exec.marks().filter(|(t, _, _)| *t == net::ROUND) {
                let kind = if mark.cause.retryable {
                    "unreachable"
                } else {
                    "refused"
                };
                let p = peer(s.as_str());
                seen.marks.insert(p, (kind, dev.failed[&p]));
            }
            for s in exec.tokens().subjects(net::PAUSED) {
                let (p, count) = (peer(s.as_str()), row(net::PAUSED, s.as_str(), "count"));
                seen.paused.insert(p, count);
                let unreachable = seen.marks.get(&p).is_some_and(|m| m.0 == "unreachable");
                if unreachable && count == row(net::BROKEN, s.as_str(), "count") {
                    seen.again.insert(p);
                }
            }
            let enrolled: BTreeSet<usize> = exec
                .tokens()
                .subjects(net::ENROLLED)
                .iter()
                .map(|s| peer(s.as_str()))
                .collect();
            assert_eq!(
                enrolled, seen.list,
                "Enrolled is the device list of the disk"
            );
            assert_eq!(
                exec.tokens().token(net::SWAPPING, net::GLOBAL).is_some(),
                seen.swap == Swap::Swapping,
                "Swapping is the marker of the disk"
            );
        });
        seen
    }

    /// `Bind` of the spec: the input is newer than the last round and has no
    /// mark.
    fn due(&self, p: usize) -> bool {
        let (seq, resume) = self.input;
        let newer = self
            .synced
            .get(&p)
            .is_none_or(|(s, r)| *s < seq || *r < resume);
        let marked =
            !self.again.contains(&p) && self.marks.get(&p).is_some_and(|(_, i)| *i == self.input);
        self.list.contains(&p) && newer && !marked
    }

    /// The document it has, or gets when its swap ends.
    fn holds(&self) -> Version {
        match self.swap {
            Swap::Swapping => self.staged,
            Swap::Unpaired | Swap::Done => self.have,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct State {
    up: bool,
    devices: Vec<Seen>,
}

fn function(var: &str, n: usize, of: impl Fn(usize) -> String) -> String {
    let arms: Vec<String> = (0..n)
        .map(|i| format!("{var} = \"{}\" -> {}", NAMES[i], of(i)))
        .collect();
    format!("[{var} \\in Devices |-> CASE {}]", arms.join(" [] "))
}

fn boolean(b: bool) -> &'static str {
    if b { "TRUE" } else { "FALSE" }
}

impl State {
    /// The whole state after a step, as a condition on the primed variables.
    fn primed(&self) -> String {
        let n = self.devices.len();
        let tla_version = |v: Version| function("e", n, |e| v[e].to_string());
        let per_device = |of: &dyn Fn(&Seen) -> String| function("d", n, |d| of(&self.devices[d]));
        let per_peer = |of: &dyn Fn(&Seen, usize) -> String| {
            function("d", n, |d| function("p", n, |p| of(&self.devices[d], p)))
        };
        [
            format!("have' = {}", per_device(&|s| tla_version(s.have))),
            format!("lost' = {}", per_device(&|_| boolean(false).to_string())),
            format!(
                "ledger' = {}",
                per_peer(&|s, p| {
                    let row = s.ledger.get(&p);
                    let v = tla_version(row.copied().unwrap_or_default());
                    format!("[on |-> {}, v |-> {v}]", boolean(row.is_some()))
                })
            ),
            format!(
                "list' = {}",
                per_device(&|s| {
                    let peers: Vec<_> = s
                        .list
                        .iter()
                        .map(|p| format!("\"{}\"", NAMES[*p]))
                        .collect();
                    format!("{{{}}}", peers.join(", "))
                })
            ),
            format!(
                "swap' = {}",
                per_device(&|s| format!("\"{:?}\"", s.swap).to_lowercase())
            ),
            format!("staged' = {}", per_device(&|s| tla_version(s.staged))),
            format!(
                "phase' = {}",
                per_device(&|s| format!("\"{:?}\"", s.phase).to_lowercase())
            ),
            format!(
                "pending' = {}",
                per_device(&|s| boolean(s.pending).to_string())
            ),
            format!("seq' = {}", per_device(&|s| s.input.0.to_string())),
            format!("resume' = {}", per_device(&|s| s.input.1.to_string())),
            format!(
                "synced' = {}",
                per_peer(&|s, p| {
                    let row = s.synced.get(&p);
                    let (seq, resume) = row.copied().unwrap_or_default();
                    let on = boolean(row.is_some());
                    format!("[on |-> {on}, seq |-> {seq}, resume |-> {resume}]")
                })
            ),
            format!(
                "flight' = {}",
                per_peer(&|s, p| {
                    let flight = s.flights.get(&p);
                    let at = flight.map_or("idle", |f| f.at);
                    let (seq, resume) = flight.map_or((0, 0), |f| f.input);
                    let doc = tla_version(flight.map_or([0; 4], |f| f.version));
                    format!(
                        "[at |-> \"{at}\", seq |-> {seq}, resume |-> {resume}, doc |-> {doc}, \
                         says |-> {doc}]"
                    )
                })
            ),
            format!(
                "mark' = {}",
                per_peer(&|s, p| {
                    let (kind, (seq, resume)) =
                        s.marks.get(&p).copied().unwrap_or(("none", (0, 0)));
                    let again = boolean(s.again.contains(&p));
                    format!(
                        "[kind |-> \"{kind}\", seq |-> {seq}, resume |-> {resume}, \
                         again |-> {again}]"
                    )
                })
            ),
            format!(
                "last' = {}",
                per_peer(&|s, p| boolean(s.unreached.contains(&p)).to_string())
            ),
            format!("up' = {}", boolean(self.up)),
        ]
        .join(" /\\ ")
    }

    fn pairs(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        let n = self.devices.len();
        (0..n).flat_map(move |d| (0..n).filter(move |p| *p != d).map(move |p| (d, p)))
    }

    fn both_enrolled(&self, d: usize, p: usize) -> bool {
        self.devices[d].list.contains(&p) && self.devices[p].list.contains(&d)
    }

    fn lags(&self, d: usize, p: usize) -> bool {
        self.devices[p].have[d] < self.devices[d].have[d]
    }

    fn serves(&self, p: usize, d: usize) -> bool {
        let s = &self.devices[p];
        self.up && s.phase == Phase::Running && s.swap == Swap::Done && s.list.contains(&d)
    }

    /// `d` waits only for the end of a pause to reach `p`.
    fn pauses(&self, d: usize, p: usize) -> bool {
        let s = &self.devices[d];
        s.phase == Phase::Running
            && s.swap == Swap::Done
            && s.marks.get(&p).is_some_and(|m| m.0 == "unreachable")
            && !s.again.contains(&p)
            && self.serves(p, d)
    }

    /// Nothing runs, and nothing is about to.
    fn calm(&self) -> bool {
        self.devices.iter().all(|s| {
            s.phase == Phase::Running
                && !s.pending
                && s.flights.is_empty()
                && s.list.iter().all(|p| !s.due(*p))
        })
    }

    /// The peer has every edit and nothing runs, and the notice is still there.
    fn stale_notice(&self) -> bool {
        self.up
            && self.calm()
            && self.pairs().any(|(d, p)| {
                let have = self.devices[d].have;
                self.both_enrolled(d, p)
                    && self.devices[d].shown.contains_key(&p)
                    && have == self.devices[p].have
                    && have != [0; 4]
            })
    }

    /// The state properties of the spec that do not hold, by their names there.
    fn violated(&self, events: usize) -> Vec<(&'static str, String)> {
        let mut found = Vec::new();
        for (d, s) in self.devices.iter().enumerate() {
            let at = NAMES[d];
            if s.swap == Swap::Swapping && !s.flights.is_empty() {
                found.push(("NoRoundWhileSwapping", format!("{at} dials")));
            }
            if s.phase == Phase::Stopped && !s.flights.is_empty() {
                found.push(("StoppedRunsNoRound", format!("a round of {at} is open")));
            }
            let unreached = s
                .unreached
                .iter()
                .map(|p| (*p, s.succeeded.get(p).copied()))
                .collect::<BTreeMap<_, _>>();
            let expected = if s.phase == Phase::Running {
                unreached
            } else {
                BTreeMap::new()
            };
            if s.phase != Phase::Stopped && s.shown != expected {
                let shown = &s.shown;
                let text = format!("{at} shows {shown:?}, its rounds say {expected:?}");
                found.push(("UnreachableTracksRound", text));
            }
        }
        for (d, p) in self.pairs() {
            let (s, pair) = (&self.devices[d], format!("{} to {}", NAMES[d], NAMES[p]));
            let holds = self.devices[p].holds();
            if s.ledger.get(&p).is_some_and(|row| !leq(*row, holds)) {
                found.push(("LedgerTrue", pair.clone()));
            }
            let open = s.phase == Phase::Running && s.swap == Swap::Done;
            let idle = open && !s.flights.contains_key(&p);
            if idle && s.due(p) {
                found.push(("InputAnswered", format!("no round of {pair} for an input")));
            }
            if idle
                && self.both_enrolled(d, p)
                && !s.pending
                && !s.due(p)
                && self.lags(d, p)
                && !s.marks.contains_key(&p)
            {
                found.push(("LagShown", pair));
            }
        }
        if events == 0 && self.stale_notice() {
            found.push(("NoStaleNoticeWhenCalm", String::new()));
        }
        found
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    /// The next step of the pairing of a phone.
    Pair(usize),
    Edit(usize),
    /// 250 ms pass.
    Tick,
    /// The longest pause passes, for example while a phone sleeps.
    Wait,
    /// A dialled round arrives at the peer, or finds nobody.
    Deliver(usize),
    /// The answer of a served round arrives.
    Answer(usize),
    LoseAnswer(usize),
    Refuse(usize),
    Resume(usize),
    Partition,
    Reconnect,
    Stop(usize),
    /// A stop comes while the peer serves a round, which then ends, or loses
    /// its connection.
    StopWhileServing {
        round: usize,
        lost: bool,
    },
    Kill(usize),
    Restart(usize),
}

/// One step of the spec: the action, and the cell that names its parameters.
struct Step {
    action: &'static str,
    cell: String,
    state: Option<State>,
}

fn cell(var: &str, index: &[usize]) -> String {
    let index: String = index
        .iter()
        .map(|d| format!("[\"{}\"]", NAMES[*d]))
        .collect();
    format!("{var}'{index} # {var}{index}")
}

struct World {
    up: bool,
    /// Resumes, outages, stops, kills and refusals.
    events: usize,
    clock: TestClock,
    devices: Vec<Device>,
    steps: Vec<Step>,
    situations: BTreeSet<&'static str>,
    only: Option<String>,
}

fn pick<T: Copy>(from: &[T], i: usize) -> Option<T> {
    (!from.is_empty()).then(|| from[i % from.len()])
}

/// Lets every task run until it waits. It never waits itself: an idle runtime
/// moves the paused time on.
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

impl World {
    async fn new(n: usize, only: Option<String>) -> Self {
        let clock = TestClock::new(1_000);
        let mut devices: Vec<Device> = (0..n).map(Device::new).collect();
        for (d, dev) in devices.iter_mut().enumerate() {
            dev.boot(d, &clock);
        }
        settle().await;
        Self {
            up: true,
            events: 0,
            clock,
            devices,
            steps: Vec::new(),
            situations: BTreeSet::new(),
            only,
        }
    }

    fn state(&self) -> State {
        State {
            up: self.up,
            devices: self.devices.iter().map(Seen::of).collect(),
        }
    }

    fn step(&mut self, action: &'static str, cell: String) {
        self.situations.insert(action);
        self.steps.push(Step {
            action,
            cell,
            state: None,
        });
    }

    fn event(&mut self, action: &'static str, cell: String) {
        self.events += 1;
        self.step(action, cell);
    }

    fn flights(&self, wanted: impl Fn(usize, usize, &Flight) -> bool) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        for (d, dev) in self.devices.iter().enumerate() {
            let peers = dev.flights.iter().filter(|(p, f)| wanted(d, **p, f));
            found.extend(peers.map(|(p, _)| (d, *p)));
        }
        found
    }

    fn sent(&self) -> Vec<(usize, usize)> {
        self.flights(|_, _, f| matches!(f.at, At::Sent(_)))
    }

    fn replied(&self) -> Vec<(usize, usize)> {
        self.flights(|_, _, f| matches!(f.at, At::Reply(_)))
    }

    fn with(&self, phase: Phase) -> Vec<usize> {
        (0..self.devices.len())
            .filter(|d| self.devices[*d].phase() == phase)
            .collect()
    }

    fn fail(&mut self, d: usize, p: usize, answer: Answer) {
        let dev = &mut self.devices[d];
        let flight = dev.flights.remove(&p).expect("an open round");
        dev.failed.insert(p, flight.input);
        let action = if matches!(answer, Answer::Refused) {
            dev.unreached.remove(&p);
            "RoundRefused"
        } else {
            dev.unreached.insert(p);
            "RoundUnreachable"
        };
        assert!(flight.answer.send(answer).is_ok(), "the round still waits");
        self.step(action, cell("flight", &[d, p]));
    }

    fn served(&mut self, d: usize, p: usize, reply: Sent) {
        let flight = self.devices[d].flights.get_mut(&p).expect("an open round");
        flight.version = reply.version;
        flight.at = At::Reply(reply);
        self.devices[p].unreached.remove(&d);
        self.step("Serve", cell("flight", &[d, p]));
    }

    fn inbound(&self, d: usize, p: usize, hold: bool) -> (Inbound, HeldRound) {
        let At::Sent(sent) = &self.devices[d].flights[&p].at else {
            panic!("the round was served");
        };
        let (release, held) = oneshot::channel();
        let (reply, replied) = oneshot::channel();
        let inbound = Inbound {
            sent: sent.clone(),
            hold: hold.then_some(held),
            reply,
        };
        (inbound, HeldRound { release, replied })
    }

    fn begin_stop(&mut self, d: usize) {
        let net = self.devices[d].net().clone();
        self.devices[d].stop = Some(tokio::spawn(async move { net.stop().await }));
        if !self.devices[d].flights.is_empty() {
            self.situations.insert("a stop waits for a dialled round");
        }
        self.event("Stop", cell("phase", &[d]));
    }

    /// Does `op`, or nothing when the run is not at a point where it can occur.
    async fn act(&mut self, op: Op) -> Result<bool, String> {
        let n = self.devices.len();
        match op {
            Op::Pair(i) => {
                let p = 1 + i % (n - 1);
                let owner = &self.devices[OWNER];
                let phone = &self.devices[p];
                let (owner_up, phone_up) = (
                    owner.phase() == Phase::Running,
                    phone.phase() == Phase::Running,
                );
                let listed = |d: &Device, p| d.disk.lock().unwrap().list.contains(&p);
                match (listed(owner, p), phone.swap, listed(phone, OWNER)) {
                    (false, ..) if owner_up => {
                        owner.net().enroll(key(p)).await.unwrap();
                        self.step("Enroll", cell("ledger", &[OWNER, p]));
                    }
                    (true, Swap::Unpaired, _) if owner_up && phone_up && self.up => {
                        let staged = Sent::of(&owner.doc);
                        phone.net().swap_begun();
                        self.devices[p].swap = Swap::Swapping;
                        self.devices[p].staged = Some(staged);
                        self.step("SwapBegin", cell("swap", &[p]));
                    }
                    (true, Swap::Swapping, false) if phone_up => {
                        phone.net().enroll(key(OWNER)).await.unwrap();
                        self.step("Enroll", cell("ledger", &[p, OWNER]));
                    }
                    (true, Swap::Swapping, true) if phone_up => {
                        let staged = self.devices[p].staged.take().expect("a staged store");
                        let phone = &mut self.devices[p];
                        phone.doc.import(&staged.bytes).unwrap();
                        phone.swap = Swap::Done;
                        phone.net().swap_ended();
                        self.step("SwapEnd", cell("swap", &[p]));
                    }
                    _ => return Ok(false),
                }
            }
            Op::Edit(d) => {
                let dev = &mut self.devices[d % n];
                if dev.phase() != Phase::Running || dev.swap != Swap::Done {
                    return Ok(false);
                }
                dev.doc.get_text("t").insert(0, "x").unwrap();
                dev.doc.commit();
                let (burst, open) = (dev.pending, !dev.flights.is_empty());
                dev.pending = true;
                if burst {
                    self.situations.insert("two edits in one debounce window");
                }
                if open {
                    self.situations.insert("an edit during a round");
                }
                self.step("Edit", cell("have", &[d % n, d % n]));
            }
            Op::Tick => tokio::time::advance(TICK).await,
            Op::Wait => tokio::time::advance(net::LONGEST_PAUSE).await,
            Op::Deliver(i) => {
                let Some((d, p)) = pick(&self.sent(), i) else {
                    return Ok(false);
                };
                let swapping = self.devices[p].swap == Swap::Swapping;
                let listed = self.devices[p].disk.lock().unwrap().list.contains(&d);
                if self.up && self.devices[p].net.is_some() {
                    let (inbound, held) = self.inbound(d, p, false);
                    let served = self.devices[p].net().serve(key(d), inbound).await;
                    if served.is_ok() {
                        let reply = held.replied.await.expect("a served round replies");
                        self.served(d, p, reply);
                        return Ok(true);
                    }
                    if swapping && listed {
                        self.situations.insert("a round meets a swap");
                    }
                }
                self.fail(d, p, Answer::Unreachable);
            }
            Op::Answer(i) => {
                let Some((d, p)) = pick(&self.replied(), i) else {
                    return Ok(false);
                };
                let dev = &mut self.devices[d];
                let flight = dev.flights.remove(&p).expect("an open round");
                let At::Reply(reply) = flight.at else {
                    unreachable!("picked from the served rounds")
                };
                assert!(flight.answer.send(Answer::Reply(reply)).is_ok());
                dev.unreached.remove(&p);
                dev.failed.remove(&p);
                dev.succeeded
                    .insert(p, holon_api::Clock::now_millis(&self.clock));
                self.step("RoundOk", cell("flight", &[d, p]));
            }
            Op::LoseAnswer(i) => {
                let state = self.state();
                let lost =
                    self.flights(|d, p, f| matches!(f.at, At::Reply(_)) && !state.serves(p, d));
                let Some((d, p)) = pick(&lost, i) else {
                    return Ok(false);
                };
                self.situations.insert("an answer is lost");
                self.fail(d, p, Answer::Unreachable);
            }
            Op::Refuse(i) => {
                let state = self.state();
                let served =
                    self.flights(|d, p, f| matches!(f.at, At::Sent(_)) && state.serves(p, d));
                let Some((d, p)) = pick(&served, i) else {
                    return Ok(false);
                };
                self.events += 1;
                self.fail(d, p, Answer::Refused);
            }
            Op::Resume(d) => {
                let Some(d) = pick(&self.with(Phase::Running), d) else {
                    return Ok(false);
                };
                self.devices[d].net().resumed();
                self.event("Resume", cell("resume", &[d]));
            }
            Op::Partition => {
                if !self.up {
                    return Ok(false);
                }
                self.up = false;
                self.event("Partition", cell("up", &[]));
            }
            Op::Reconnect => {
                if self.up {
                    return Ok(false);
                }
                self.up = true;
                self.step("Reconnect", cell("up", &[]));
            }
            Op::Stop(d) => {
                let Some(d) = pick(&self.with(Phase::Running), d) else {
                    return Ok(false);
                };
                self.begin_stop(d);
            }
            Op::StopWhileServing { round, lost } => {
                let state = self.state();
                let served =
                    self.flights(|d, p, f| matches!(f.at, At::Sent(_)) && state.serves(p, d));
                let Some((d, p)) = pick(&served, round) else {
                    return Ok(false);
                };
                let server = self.devices[p].net().clone();
                let (inbound, held) = self.inbound(d, p, true);
                let mut serving = Box::pin(server.serve(key(d), inbound));
                let begun = futures::poll!(serving.as_mut());
                assert!(begun.is_pending(), "a held round waits: {begun:?}");
                let at = self.steps.len();
                self.begin_stop(p);
                settle().await;
                let stop = self.devices[p].stop.as_ref().expect("the stop began");
                if stop.is_finished() {
                    self.report("StoppedRunsNoRound", "a served round is open")?;
                }
                if lost {
                    drop(serving);
                    self.situations
                        .insert("a stop waits for a served round that is lost");
                    self.fail(d, p, Answer::Unreachable);
                } else {
                    held.release.send(()).expect("the round is held");
                    serving.await.expect("an admitted round ends");
                    let reply = held.replied.await.expect("a served round replies");
                    self.situations
                        .insert("a stop waits for a served round that ends");
                    self.served(d, p, reply);
                    // The spec serves in one step, and serves none after a
                    // stop.
                    let serve = self.steps.pop().expect("the served round");
                    self.steps.insert(at, serve);
                }
            }
            Op::Kill(d) => {
                let Some(d) = pick(&self.with(Phase::Running), d) else {
                    return Ok(false);
                };
                self.devices[d].forget();
                self.devices[d].flights.clear();
                self.event("Kill", cell("phase", &[d]));
            }
            Op::Restart(d) => {
                let Some(d) = pick(&self.with(Phase::Stopped), d) else {
                    return Ok(false);
                };
                let dev = &mut self.devices[d];
                if dev.swap == Swap::Swapping && !dev.disk.lock().unwrap().list.is_empty() {
                    self.situations.insert("a restart inside a swap");
                }
                dev.boot(d, &self.clock);
                self.step("Restart", cell("phase", &[d]));
            }
        }
        Ok(true)
    }

    /// Fails the run, unless it checks another property only.
    fn report(&self, property: &'static str, text: &str) -> Result<(), String> {
        match &self.only {
            Some(only) if only != property => Ok(()),
            _ => Err(format!("{property}: {text}")),
        }
    }

    /// Does `op`, records what the nets did for it, and checks the state.
    async fn perform(&mut self, op: Op) -> Result<bool, String> {
        self.clock.advance(1);
        let before = self.state();
        let recorded = self.steps.len();
        if !self.act(op).await? {
            return Ok(false);
        }
        settle().await;
        let imported = self.steps[recorded..]
            .iter()
            .any(|s| matches!(s.action, "Serve" | "RoundOk" | "SwapEnd"));
        self.notice_pauses(&before);
        self.notice_commits(&before)?;
        self.notice_rounds();
        self.notice_stops().await?;
        let state = self.state();
        self.look(&before, &state);
        if imported {
            for (d, p) in state.pairs() {
                let (was, is) = (&before.devices[d], &state.devices[d]);
                let runs = is.phase == Phase::Running;
                if runs && is.due(p) && !was.due(p) && !was.marks.contains_key(&p) {
                    let text = format!("{} dials {} after {op:?}", NAMES[d], NAMES[p]);
                    self.report("ImportStartsNoRound", &text)?;
                }
            }
        }
        for (property, text) in state.violated(self.events) {
            self.report(property, &format!("{text}, after {op:?}\n{state:#?}"))?;
        }
        if self.steps.len() == recorded {
            if self.only.is_none() && state != before {
                return Err(format!(
                    "{op:?} is no step, and changed\n{before:#?}\nto\n{state:#?}"
                ));
            }
        } else {
            self.steps.last_mut().expect("a step").state = Some(state);
        }
        Ok(true)
    }

    /// A pause that ended starts its round at once, with the input of before.
    fn notice_pauses(&mut self, before: &State) {
        for d in 0..self.devices.len() {
            let (was, is) = (&before.devices[d], Seen::of(&self.devices[d]));
            for (p, _) in is
                .paused
                .iter()
                .filter(|(p, n)| was.paused.get(p) != Some(n))
            {
                self.step("PauseEnds", cell("mark", &[d, *p]));
                let mut calls = self.devices[d].calls.lock().unwrap();
                let i = calls.iter().position(|c| c.to == *p);
                let call = calls.remove(i.expect("the end of a pause starts a round"));
                drop(calls);
                self.dialled(d, was.input, call);
            }
        }
    }

    fn dialled(&mut self, d: usize, input: Input, call: Call) {
        let to = call.to;
        let flight = Flight {
            input,
            version: call.sent.version,
            answer: call.answer,
            at: At::Sent(call.sent),
        };
        let open = self.devices[d].flights.insert(to, flight);
        assert!(open.is_none(), "one round at a time with a peer");
        self.step("RoundStart", cell("flight", &[d, to]));
    }

    fn notice_commits(&mut self, before: &State) -> Result<(), String> {
        for d in 0..self.devices.len() {
            if self.devices[d].phase() != Phase::Running {
                continue;
            }
            let seq = Seen::of(&self.devices[d]).input.0;
            let restarted = before.devices[d].phase == Phase::Stopped;
            let was = if restarted {
                0
            } else {
                before.devices[d].input.0
            };
            for _ in was..seq {
                if !self.devices[d].pending {
                    let text = format!("{} counts an import as its own edit", NAMES[d]);
                    self.report("ImportStartsNoRound", &text)?;
                }
                self.devices[d].pending = false;
                self.step("LocalCommit", cell("seq", &[d]));
            }
        }
        Ok(())
    }

    fn notice_rounds(&mut self) {
        for d in 0..self.devices.len() {
            let calls = std::mem::take(&mut *self.devices[d].calls.lock().unwrap());
            if calls.is_empty() {
                continue;
            }
            let input = Seen::of(&self.devices[d]).input;
            for call in calls {
                self.dialled(d, input, call);
            }
        }
    }

    async fn notice_stops(&mut self) -> Result<(), String> {
        for d in 0..self.devices.len() {
            if self.devices[d]
                .stop
                .as_ref()
                .is_some_and(|s| s.is_finished())
            {
                let stop = self.devices[d].stop.take().expect("a stop");
                stop.await.expect("a stop does not panic").unwrap();
                self.devices[d].forget();
                if !self.devices[d].bus.current().is_empty() {
                    let text = format!("{} stopped and shows a notice", NAMES[d]);
                    self.report("UnreachableTracksRound", &text)?;
                }
                self.step("Stopped", cell("phase", &[d]));
            }
        }
        Ok(())
    }

    /// Counts the situations that a property speaks about.
    fn look(&mut self, before: &State, state: &State) {
        let mut see = |situation, there: bool| {
            if there {
                self.situations.insert(situation);
            }
        };
        for (d, p) in state.pairs() {
            let (was, is) = (&before.devices[d], &state.devices[d]);
            let dials = is.flights.contains_key(&p);
            see(
                "both devices dial each other",
                dials && state.devices[p].flights.contains_key(&d),
            );
            see(
                "a served round repeats a failed one",
                was.marks.contains_key(&p) && !is.marks.contains_key(&p) && is.due(p) && dials,
            );
            see(
                "a new input meets a mark",
                was.marks.contains_key(&p) && dials && is.marks.contains_key(&p),
            );
            see(
                "a lag is shown",
                state.both_enrolled(d, p) && state.lags(d, p) && is.marks.contains_key(&p),
            );
            see(
                "one peer is reached and another is not",
                is.marks.contains_key(&p)
                    && is
                        .synced
                        .keys()
                        .any(|q| *q != p && !is.marks.contains_key(q)),
            );
            see(
                "edits in both directions",
                is.have[p] > 0 && state.devices[p].have[d] > 0,
            );
        }
        see("a stale notice after an outage", state.stale_notice());
    }

    /// Ends every outage, stop, round and swap, and checks what holds in the
    /// end.
    async fn drain(&mut self) -> Result<(), String> {
        for _ in 0..300 {
            let op =
                if !self.up {
                    Op::Reconnect
                } else if !self.with(Phase::Stopped).is_empty() {
                    Op::Restart(0)
                } else if !self.sent().is_empty() {
                    Op::Deliver(0)
                } else if !self.replied().is_empty() {
                    Op::Answer(0)
                } else if self.devices.iter().any(|d| d.pending) {
                    Op::Tick
                } else if let Some(p) = self.devices.iter().position(|d| {
                    d.swap == Swap::Swapping && !d.disk.lock().unwrap().list.is_empty()
                }) {
                    Op::Pair(p - 1)
                } else if self.state().pairs().any(|(d, p)| self.state().pauses(d, p)) {
                    self.situations.insert("a round repeats after a pause");
                    Op::Wait
                } else {
                    return self.ended();
                };
            assert!(self.perform(op).await?, "{op:?} can occur");
        }
        self.report(
            "RoundsEnd",
            "300 steps without an input, and a round is open",
        )
    }

    fn ended(&mut self) -> Result<(), String> {
        let state = self.state();
        assert!(
            state.calm() || self.only.is_some(),
            "nothing runs: {state:#?}"
        );
        for (d, p) in state.pairs() {
            // An unreachable peer is no excuse here: every outage has ended.
            let refused = state.devices[d]
                .marks
                .get(&p)
                .is_some_and(|m| m.0 == "refused");
            if state.both_enrolled(d, p) && state.lags(d, p) && !refused {
                let text = format!("{} lacks edits of {}", NAMES[p], NAMES[d]);
                self.report("ConvergesOrShown", &format!("{text}\n{state:#?}"))?;
            }
            // The owner starts no round for an edit that it imported.
            let third = d != OWNER && p != OWNER;
            let lags = state.devices[p].have[d] < state.devices[OWNER].have[d];
            if third && lags && state.both_enrolled(OWNER, p) {
                self.situations.insert(THIRD);
            }
        }
        Ok(())
    }
}

struct HeldRound {
    release: oneshot::Sender<()>,
    replied: oneshot::Receiver<Sent>,
}

const THIRD: &str = "a third device lags until the next input";

const SITUATIONS: [&str; 32] = [
    "Enroll",
    "SwapBegin",
    "SwapEnd",
    "Edit",
    "LocalCommit",
    "Resume",
    "RoundStart",
    "Serve",
    "RoundOk",
    "RoundUnreachable",
    "RoundRefused",
    "PauseEnds",
    "Stop",
    "Stopped",
    "Kill",
    "Restart",
    "Partition",
    "Reconnect",
    "a stop waits for a dialled round",
    "a stop waits for a served round that ends",
    "a stop waits for a served round that is lost",
    "two edits in one debounce window",
    "an edit during a round",
    "a round meets a swap",
    "an answer is lost",
    "a restart inside a swap",
    "both devices dial each other",
    "a served round repeats a failed one",
    "a new input meets a mark",
    "a round repeats after a pause",
    "a lag is shown",
    "edits in both directions",
];

/// Situations that need three devices or an outage at the right moment.
const RARE: [&str; 3] = [
    "one peer is reached and another is not",
    "a stale notice after an outage",
    THIRD,
];

struct SpecModel {
    prepared: tla_checker::load::Prepared,
    defs: tla_checker::eval::Definitions,
}

impl SpecModel {
    fn load(devices: usize) -> Self {
        let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
        let dir = Path::new(&manifest).join("../../docs/Testing/ModelChecking");
        let names = NAMES[..devices]
            .iter()
            .map(|n| tla_checker::ast::Value::Str((*n).into()));
        let prepared = tla_checker::load::prepare_from_path(
            &dir.join("PairedSync.tla"),
            Some(&dir.join("PairedSync_trace.cfg")),
            &[(
                "Devices".into(),
                tla_checker::ast::Value::set(names.collect()),
            )],
        )
        .unwrap_or_else(|e| panic!("tla-checker cannot load PairedSync.tla: {e}"));
        let defs = tla_checker::scenario::build_definitions(&prepared.spec);
        Self { prepared, defs }
    }

    /// `Err` names the first step the spec does not allow.
    fn conforms(&self, steps: &[Step]) -> Result<(), String> {
        let line = |s: &Step| {
            let state = s.state.as_ref().map(|s| format!(" /\\ {}", s.primed()));
            let state = state.unwrap_or_default();
            // The devices of this test save each import at once.
            format!(
                "action: {}; {} /\\ saved' = have'{state}\n",
                s.action, s.cell
            )
        };
        let text: String = steps.iter().map(line).collect();
        let scenario = tla_checker::scenario::parse_scenario(&text)
            .unwrap_or_else(|e| panic!("tla-checker cannot parse the recorded trace: {e}"));
        let result = tla_checker::scenario::execute_scenario_with(
            &self.prepared.spec,
            &scenario,
            &self.prepared.domains,
            &self.defs,
        )
        .unwrap_or_else(|e| panic!("tla-checker cannot evaluate the trace: {e:?}"));
        let Some(failure) = result.failure else {
            return Ok(());
        };
        let i = failure.step_index;
        let trace: Vec<String> = steps[..=i]
            .iter()
            .map(|s| format!("{}; {}", s.action, s.cell))
            .collect();
        Err(format!(
            "step {} ({}) is not a step of PairedSync: {}\n  after: {:#?}\n  the spec allows: \
             {:#?}\n  trace:\n{}",
            i + 1,
            steps[i].action,
            failure.message,
            steps[i].state,
            failure.available_actions,
            trace.join("\n")
        ))
    }
}

/// Runs `ops` with `devices` devices and drains them. The situations it met.
fn run(spec: &SpecModel, devices: usize, ops: &[Op], strict: bool) -> Result<World, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("a runtime");
    let only = std::env::var("PAIRED_SYNC_ONLY").ok();
    let world = runtime.block_on(async {
        let mut world = World::new(devices, only).await;
        for op in ops {
            let done = world.perform(*op).await?;
            assert!(
                done || !strict || world.only.is_some(),
                "{op:?} cannot occur in {ops:?}"
            );
        }
        world.drain().await?;
        Ok::<_, String>(world)
    })?;
    if world.only.is_none() {
        spec.conforms(&world.steps)?;
    }
    Ok(world)
}

/// `calm` draws no resume, outage, stop, kill or refusal.
fn drawn_ops(n: usize, calm: bool) -> BoxedStrategy<Vec<Op>> {
    let i = || 0..12usize;
    let exchange = prop_oneof![
        4 => i().prop_map(Op::Pair),
        4 => i().prop_map(Op::Edit),
        5 => Just(Op::Tick),
        1 => Just(Op::Wait),
        6 => i().prop_map(Op::Deliver),
        6 => i().prop_map(Op::Answer),
    ]
    .prop_map(|op| vec![op]);
    if calm {
        return exchange.boxed();
    }
    let event = prop_oneof![
        2 => i().prop_map(Op::Refuse),
        1 => i().prop_map(Op::Resume),
        1 => Just(Op::Partition),
        2 => Just(Op::Reconnect),
        1 => i().prop_map(Op::Stop),
        1 => i().prop_map(Op::Kill),
        3 => i().prop_map(Op::Restart),
    ]
    .prop_map(|op| vec![op]);
    // Each needs a state that lasts for a short time only.
    let short = prop_oneof![
        i().prop_map(|i| {
            let round = [Op::Deliver(0), Op::Answer(0)];
            let edit = [Op::Edit(i), Op::Tick, Op::Tick, Op::Deliver(0)];
            let lost = [Op::Partition, Op::LoseAnswer(0), Op::Reconnect];
            [&round[..], &round, &edit, &lost].concat()
        }),
        (i(), any::<bool>()).prop_map(|(i, lost)| {
            let stop = Op::StopWhileServing { round: i, lost };
            vec![Op::Edit(i), Op::Tick, Op::Tick, stop]
        }),
        i().prop_map(|i| vec![Op::Edit(i), Op::Tick, Op::Tick, Op::Refuse(i)]),
        i().prop_map(|i| vec![Op::Edit(i), Op::Tick, Op::Tick, Op::Stop(i)]),
        // The last phone lists the owner and is not through its swap.
        Just(
            [
                &[Op::Pair(n - 2); 3][..],
                &[Op::Kill(n - 1), Op::Restart(0)]
            ]
            .concat()
        ),
        // The owner dials a phone that is not through its swap.
        (0..n - 1).prop_map(|phone| {
            let pair = [Op::Pair(phone); 3];
            let edit = [Op::Edit(OWNER), Op::Tick, Op::Tick, Op::Deliver(phone)];
            [&pair[..], &edit].concat()
        }),
    ];
    prop_oneof![20 => exchange, 7 => event, 6 => short].boxed()
}

fn drawn_run() -> impl Strategy<Value = (usize, Vec<Op>)> {
    (2..=4usize, prop::bool::weighted(0.3), 0..3usize).prop_flat_map(|(n, calm, paired)| {
        let start = [&PAIRED[..], &PAIRED_SECOND[..]][..paired].concat();
        prop::collection::vec(drawn_ops(n, calm), 1..40)
            .prop_map(move |ops| (n, [start.clone(), ops.concat()].concat()))
    })
}

use Op::*;

/// A phone that is paired; no round is open.
const PAIRED: [Op; 9] = [
    Pair(0),
    Deliver(0),
    Pair(0),
    Pair(0),
    Pair(0),
    Deliver(0),
    Answer(0),
    Deliver(0),
    Answer(0),
];

/// After [`PAIRED`]: the second phone is paired as well.
const PAIRED_SECOND: [Op; 9] = [
    Pair(1),
    Deliver(0),
    Pair(1),
    Pair(1),
    Pair(1),
    Deliver(0),
    Answer(0),
    Deliver(0),
    Answer(0),
];

/// Fixed runs, each for the situations that its line names.
fn fixed_cases() -> Vec<(usize, Vec<Op>)> {
    let paired = |ops: &[Op]| (2, [&PAIRED[..], ops].concat());
    vec![
        paired(&[]),
        // one round for two edits, and an edit while it runs
        paired(&[
            Edit(0),
            Edit(0),
            Tick,
            Tick,
            Edit(0),
            Deliver(0),
            Tick,
            Tick,
            Answer(0),
        ]),
        // both devices dial
        paired(&[
            Edit(0),
            Edit(1),
            Tick,
            Tick,
            Deliver(0),
            Deliver(0),
            Answer(1),
            Answer(0),
        ]),
        // a round of the owner reaches the phone during the swap
        (
            2,
            vec![
                Pair(0),
                Deliver(0),
                Pair(0),
                Edit(0),
                Tick,
                Tick,
                Pair(0),
                Deliver(0),
            ],
        ),
        // the process ends during the swap
        (
            2,
            vec![Pair(0), Pair(0), Pair(0), Kill(1), Restart(0), Pair(0)],
        ),
        // the answer is lost, and the notice stays until the next round
        paired(&[
            Edit(0),
            Tick,
            Tick,
            Deliver(0),
            Partition,
            LoseAnswer(0),
            Reconnect,
        ]),
        paired(&[
            Edit(0),
            Tick,
            Tick,
            Refuse(0),
            Edit(0),
            Tick,
            Tick,
            Deliver(0),
            Answer(0),
        ]),
        paired(&[
            Edit(0),
            Tick,
            Tick,
            Stop(0),
            Deliver(0),
            Answer(0),
            Restart(0),
        ]),
        paired(&[
            Edit(0),
            Tick,
            Tick,
            StopWhileServing {
                round: 0,
                lost: false,
            },
            Answer(0),
        ]),
        paired(&[
            Edit(0),
            Tick,
            Tick,
            StopWhileServing {
                round: 0,
                lost: true,
            },
            Restart(0),
        ]),
        paired(&[Resume(0), Deliver(0), Answer(0)]),
        // the phone sleeps in the middle of its round and wakes up, twice in
        // one night: no edit and no other input
        paired(&[
            Edit(0),
            Edit(1),
            Tick,
            Tick,
            Deliver(1),
            Partition,
            LoseAnswer(0),
            Wait,
            Deliver(0),
            Reconnect,
            Wait,
        ]),
        // an edit during an outage: the round of the phone clears the notice,
        // and its answer is lost
        paired(&[
            Partition,
            Edit(0),
            Tick,
            Tick,
            Deliver(0),
            Reconnect,
            Edit(1),
            Tick,
            Tick,
            Deliver(0),
            Partition,
            LoseAnswer(0),
        ]),
        // an edit that the process did not send before it ended
        paired(&[Edit(0), Kill(0), Restart(0), Deliver(0), Answer(0)]),
        // a second phone, and an edit of the first one
        (
            3,
            [
                &PAIRED[..],
                &PAIRED_SECOND[..],
                &[Edit(1), Tick, Tick, Deliver(0), Answer(0)],
            ]
            .concat(),
        ),
    ]
}

fn cases() -> u32 {
    match std::env::var("PAIRED_SYNC_CASES") {
        Err(std::env::VarError::NotPresent) => 200,
        Ok(v) => v
            .parse()
            .unwrap_or_else(|e| panic!("PAIRED_SYNC_CASES={v}: {e}")),
        Err(e) => panic!("PAIRED_SYNC_CASES: {e}"),
    }
}

/// Counts the runs that met each situation.
#[derive(Default)]
struct Met(BTreeMap<&'static str, usize>);

impl Met {
    fn add(&mut self, world: &World) {
        for situation in &world.situations {
            *self.0.entry(situation).or_default() += 1;
        }
    }

    fn all_reached(&self, runs: &str) {
        for situation in SITUATIONS.iter().chain(&RARE) {
            let count = self.0.get(situation).copied().unwrap_or(0);
            eprintln!("{runs} {count:5} {situation}");
        }
        let missed: Vec<_> = SITUATIONS
            .iter()
            .chain(&RARE)
            .filter(|s| !self.0.contains_key(*s))
            .collect();
        assert!(missed.is_empty(), "{runs}: no run met {missed:?}");
    }
}

#[test]
fn drawn_runs_of_the_net_are_runs_of_the_spec() {
    let specs: BTreeMap<usize, SpecModel> = (2..=4).map(|n| (n, SpecModel::load(n))).collect();
    let mut met = Met::default();
    for (n, ops) in fixed_cases() {
        let world = run(&specs[&n], n, &ops, true).unwrap_or_else(|e| panic!("{ops:?}\n{e}"));
        met.add(&world);
    }
    met.all_reached("FIXED");

    let met = RefCell::new(Met::default());
    let mut runner = TestRunner::new(Config {
        cases: cases(),
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(&drawn_run(), |(n, ops)| {
        let world = run(&specs[&n], n, &ops, false).map_err(TestCaseError::fail)?;
        met.borrow_mut().add(&world);
        Ok(())
    });
    if let Err(e) = result {
        panic!("{e}");
    }
    met.into_inner().all_reached("DRAWN");
}

/// Where the stop comes, after the last round of the run.
#[derive(Clone, Copy, Debug)]
enum StopAt {
    Round,
    /// This share of the pause has passed, in percent.
    Pause(u64),
}

/// The next dial of the device, and how long it took to come.
async fn next_dial(dev: &Device) -> (Call, Duration) {
    let from = tokio::time::Instant::now();
    loop {
        if let Some(call) = dev.calls.lock().unwrap().pop() {
            return (call, from.elapsed());
        }
        assert!(from.elapsed() < 2 * net::LONGEST_PAUSE, "no dial comes");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Each number of `outages` is that many broken rounds, then a good one and an
/// edit. After them come `last` broken rounds and the stop.
async fn pauses_and_stop(outages: &[u32], last: u32, stop: StopAt) {
    let near = |waited: Duration, wanted: Duration| {
        assert!(
            waited >= wanted && waited < wanted + Duration::from_millis(20),
            "a dial after {waited:?} and not {wanted:?}"
        );
    };
    let pause = |broken: u32| Duration::from_secs(2u64.pow(broken - 1).min(60));
    let unreachable = |call: Call| assert!(call.answer.send(Answer::Unreachable).is_ok());

    let mut dev = Device::new(OWNER);
    dev.disk.lock().unwrap().list.insert(1);
    dev.boot(OWNER, &TestClock::new(1_000));
    let (mut call, _) = next_dial(&dev).await;
    for broken in outages {
        for n in 1..=*broken {
            unreachable(call);
            let (next, waited) = next_dial(&dev).await;
            near(waited, pause(n));
            call = next;
        }
        assert!(
            call.answer
                .send(Answer::Reply(Sent::of(&new_doc(1))))
                .is_ok()
        );
        tokio::time::sleep(2 * net::LONGEST_PAUSE).await;
        assert!(dev.calls.lock().unwrap().is_empty(), "a dial with no edit");
        dev.doc.get_text("t").insert(0, "x").unwrap();
        dev.doc.commit();
        let (next, waited) = next_dial(&dev).await;
        near(waited, net::LOCAL_COMMIT_DEBOUNCE);
        call = next;
    }
    for n in 1..last {
        unreachable(call);
        let (next, waited) = next_dial(&dev).await;
        near(waited, pause(n));
        call = next;
    }
    let net = dev.net().clone();
    let stopping = match stop {
        StopAt::Round => {
            let stopping = tokio::spawn(async move { net.stop().await });
            tokio::time::sleep(net::LONGEST_PAUSE).await;
            assert!(!stopping.is_finished(), "a stop left its round behind");
            unreachable(call);
            stopping
        }
        StopAt::Pause(percent) => {
            unreachable(call);
            tokio::time::sleep(pause(last) * percent as u32 / 100).await;
            tokio::spawn(async move { net.stop().await })
        }
    };
    settle().await;
    assert!(stopping.is_finished(), "a stop waits for a pause");
    stopping.await.expect("a stop does not panic").unwrap();
    tokio::time::sleep(2 * net::LONGEST_PAUSE).await;
    assert!(
        dev.calls.lock().unwrap().is_empty(),
        "a dial after the stop"
    );
}

/// The replay above skips the length of a pause: the spec knows no times.
#[test]
fn pauses_grow_with_the_broken_rounds_and_end_at_a_stop() {
    let run = |outages: &[u32], last, stop| {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a runtime")
            .block_on(pauses_and_stop(outages, last, stop));
    };
    run(&[9, 2], 1, StopAt::Round);
    run(&[0], 8, StopAt::Pause(50));

    let stop = prop_oneof![Just(StopAt::Round), (0u64..95).prop_map(StopAt::Pause)];
    let drawn = (prop::collection::vec(0u32..10, 0..4), 1u32..10, stop);
    TestRunner::new(Config {
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&drawn, |(outages, last, stop)| {
        run(&outages, last, stop);
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
}
