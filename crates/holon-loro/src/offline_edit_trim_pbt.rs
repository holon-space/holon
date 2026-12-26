//! An edit that a device has not sent yet is taken after any trim of a peer:
//! the real exchange of `iroh_sync_adapter` over loopback, the real ledger and
//! the production export of a trimming save. A hold in the round forces what
//! happens between two of its steps.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use holon_api::sharing::Capabilities;
use iroh::Endpoint;
use loro::ExportMode;
use loro::LoroDoc;
use parking_lot::Mutex;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::iroh_advertiser::holds::RoundHold;
use crate::iroh_advertiser::holds::arm_round;
use crate::iroh_sync_adapter::create_endpoint;
use crate::iroh_sync_adapter::make_alpn;
use crate::iroh_sync_adapter::sync_doc_handle_connection;
use crate::iroh_sync_adapter::sync_on_connection_initiator;
use crate::loro_document::LoroDocument;
use crate::loro_document::SaveExport;
use crate::peer_import::AdmittedPeer;
use crate::peer_import::authorize_peer_read;
use crate::peer_versions::PeerVersions;
use crate::share_enrollment::peer_fingerprint;

const TEXT: &str = "text";
const CONTAINER: &str = "holon_tree";

#[derive(Clone, Debug)]
enum Step {
    Edit(usize),
    /// A trimming save, then a start from its file.
    Trim(usize),
    Round {
        dialer: usize,
        acceptor: usize,
        end: End,
    },
}

#[derive(Clone, Debug)]
enum End {
    Whole,
    /// The connection goes after the dialer imported, before the acceptor did.
    Cut,
    /// The steps run after the dialer got the answer, before it imports it.
    BeforeDialerImports(Vec<Step>),
    /// The steps run while the acceptor makes its answer: its delta and its
    /// hello.
    WhileAcceptorAnswers(Vec<Step>),
}

struct Device {
    doc: Mutex<Arc<LoroDoc>>,
    versions: Arc<PeerVersions>,
    endpoint: Endpoint,
}

impl Device {
    fn doc(&self) -> Arc<LoroDoc> {
        self.doc.lock().clone()
    }

    fn text(&self) -> String {
        self.doc().get_text(TEXT).to_string()
    }

    fn edits(&self) -> BTreeSet<char> {
        self.text().chars().collect()
    }
}

struct Run {
    devices: Vec<Device>,
    alpn: Vec<u8>,
    /// Each edit is one character that no other edit writes.
    edits: Mutex<BTreeSet<char>>,
    met: Mutex<BTreeMap<&'static str, usize>>,
}

async fn bounded<T>(what: &str, wait: impl Future<Output = T>) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .with_context(|| format!("no end after 20 s: {what}"))
}

impl Run {
    async fn open(devices: usize) -> Result<Self> {
        let alpn = make_alpn("loro-sync", CONTAINER);
        let first = LoroDoc::new();
        first.get_text(TEXT).insert(0, "_")?;
        first.commit();
        let history = first.export(ExportMode::Snapshot)?;
        let mut run = Self {
            devices: Vec::new(),
            alpn: alpn.clone(),
            edits: Mutex::new(BTreeSet::from(['_'])),
            met: Mutex::default(),
        };
        for d in 0..devices {
            let doc = LoroDoc::new();
            doc.import(&history)?;
            run.devices.push(Device {
                doc: Mutex::new(Arc::new(doc)),
                versions: Arc::new(PeerVersions::in_memory(d as u64)),
                endpoint: create_endpoint(vec![alpn.clone()]).await?,
            });
        }
        run.all_pairs().await?;
        Ok(run)
    }

    async fn all_pairs(&self) -> Result<()> {
        for _ in 0..2 {
            for dialer in 0..self.devices.len() {
                for acceptor in dialer + 1..self.devices.len() {
                    self.round(dialer, acceptor, &End::Whole).await?;
                }
            }
        }
        Ok(())
    }

    fn step<'a>(&'a self, step: &'a Step) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(async move {
            match step {
                Step::Edit(device) => self.edit(*device),
                Step::Trim(device) => self.trim(*device),
                Step::Round {
                    dialer,
                    acceptor,
                    end,
                } => self.round(*dialer, *acceptor, end).await,
            }
            .with_context(|| format!("{step:?}"))
        })
    }

    fn edit(&self, device: usize) -> Result<()> {
        let mut edits = self.edits.lock();
        let new = char::from_u32('一' as u32 + edits.len() as u32).context("a character")?;
        edits.insert(new);
        let doc = self.devices[device].doc();
        doc.get_text(TEXT).insert(0, &new.to_string())?;
        doc.commit();
        Ok(())
    }

    fn trim(&self, device: usize) -> Result<()> {
        let device = &self.devices[device];
        let floor = device.versions.floor().context("a paired device")?;
        let before = device.doc();
        let bytes = LoroDocument::from_existing(before.clone(), "saved")
            .export_for_save(SaveExport::CompactSnapshotBelow(&floor))?
            .bytes;
        let started = LoroDoc::new();
        started.import(&bytes)?;
        let start = started.shallow_since_frontiers();
        if start != before.shallow_since_frontiers() {
            *self.met.lock().entry("cut").or_default() += 1;
        }
        *device.doc.lock() = Arc::new(started);
        Ok(())
    }

    async fn round(&self, dialer: usize, acceptor: usize, end: &End) -> Result<()> {
        let (from, to) = (&self.devices[dialer], &self.devices[acceptor]);
        let (from_doc, to_doc) = (from.doc(), to.doc());
        let had: BTreeSet<char> = from.edits().union(&to.edits()).copied().collect();
        let hold = match end {
            End::Whole => None,
            End::Cut => Some(arm_round(RoundHold::Import, &to_doc)),
            End::BeforeDialerImports(_) => Some(arm_round(RoundHold::Import, &from_doc)),
            End::WhileAcceptorAnswers(_) => Some(arm_round(RoundHold::Answer, &to_doc)),
        };

        let (endpoint, versions) = (to.endpoint.clone(), to.versions.clone());
        let served = tokio::spawn(async move {
            let conn = endpoint.accept().await.context("a dial")?.await?;
            let peer = peer_fingerprint(&conn);
            let admitted = AdmittedPeer::ungated(CONTAINER, peer, Capabilities::read_write());
            let access = authorize_peer_read(&admitted)?;
            sync_doc_handle_connection(conn, &to_doc, &access, Some(&versions)).await
        });
        let (endpoint, versions) = (from.endpoint.clone(), from.versions.clone());
        let (addr, alpn) = (to.endpoint.addr(), self.alpn.clone());
        let dialed = tokio::spawn(async move {
            let conn = endpoint.connect(addr, &alpn).await?;
            let peer = peer_fingerprint(&conn);
            let admitted = AdmittedPeer::dialed(CONTAINER, peer, Capabilities::read_write());
            sync_on_connection_initiator(conn, &from_doc, &admitted, Some(&versions)).await
        });

        if let Some(hold) = &hold {
            bounded("the round comes to the hold", hold.reached()).await?;
        }
        match end {
            End::Whole => {}
            End::Cut => {
                served.abort();
                *self.met.lock().entry("cut round").or_default() += 1;
                // The dropped stream can reach the dialer as a normal end.
                let _lost = bounded("the dialer ends", dialed).await??;
                return Ok(());
            }
            End::BeforeDialerImports(steps) | End::WhileAcceptorAnswers(steps) => {
                for step in steps {
                    self.step(step).await?;
                }
                hold.expect("this end has a hold").release();
            }
        }
        let dialed = bounded("the dialer", dialed).await?;
        let served = bounded("the acceptor", served).await?;
        if let Err(e) = served? {
            anyhow::bail!(
                "acceptor: {e:#}; dialer ended well: {}",
                matches!(dialed, Ok(Ok(_)))
            );
        }
        dialed?.context("dialer")?;
        for device in [dialer, acceptor] {
            let has = self.devices[device].edits();
            ensure!(has.is_superset(&had), "device {device}: {has:?} of {had:?}");
        }
        if matches!(end, End::Whole) {
            let (a, b) = (from.text(), to.text());
            ensure!(a == b, "after the round: {a:?} and {b:?}");
        }
        Ok(())
    }

    async fn settle(&self) -> Result<()> {
        for device in 0..self.devices.len() {
            self.trim(device)?;
        }
        self.all_pairs().await.context("the last rounds")?;
        for (d, device) in self.devices.iter().enumerate() {
            let (has, all) = (device.edits(), self.edits.lock().clone());
            ensure!(has == all, "device {d}: {has:?} of {all:?}");
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct Case {
    devices: usize,
    steps: Vec<Step>,
}

async fn check(case: &Case) -> Result<BTreeMap<&'static str, usize>> {
    let run = Run::open(case.devices).await?;
    for step in &case.steps {
        run.step(step).await?;
    }
    let met = run.met.lock().clone();
    run.settle().await?;
    Ok(met)
}

fn round(dialer: usize, acceptor: usize, end: End) -> Step {
    Step::Round {
        dialer,
        acceptor,
        end,
    }
}

/// Device 0 is the owner. Every case trims on it.
fn fixed_cases() -> Vec<(&'static str, Case)> {
    use End::BeforeDialerImports;
    use End::Cut;
    use End::WhileAcceptorAnswers;
    use End::Whole;
    use Step::Edit;
    use Step::Trim;
    let case = |devices, steps| Case { devices, steps };
    vec![
        (
            "a1: a device at the border types offline, it dials",
            case(2, vec![Edit(1), Trim(0), round(1, 0, Whole)]),
        ),
        (
            "a2: the same, the owner wrote too and dials",
            case(2, vec![Edit(1), Edit(0), Trim(0), round(0, 1, Whole)]),
        ),
        (
            "b1: a device types while the owner's edit is on its way",
            case(
                2,
                vec![
                    Edit(0),
                    round(1, 0, BeforeDialerImports(vec![Edit(1)])),
                    Trim(0),
                    round(1, 0, Whole),
                ],
            ),
        ),
        (
            "b2: a device types, gets the owner's edit, and the round breaks",
            case(
                2,
                vec![
                    Edit(1),
                    Edit(0),
                    round(1, 0, Cut),
                    Trim(0),
                    round(1, 0, Whole),
                ],
            ),
        ),
        (
            "c: two devices at different versions type offline",
            case(
                3,
                vec![
                    Edit(0),
                    round(0, 1, Whole),
                    round(0, 1, Whole),
                    Edit(0),
                    Edit(1),
                    Edit(2),
                    Trim(0),
                    round(1, 0, Whole),
                    round(2, 0, Whole),
                ],
            ),
        ),
        (
            "d: two concurrent heads are held by both, then both type",
            case(
                2,
                vec![
                    Edit(0),
                    Edit(1),
                    round(1, 0, Whole),
                    round(1, 0, Whole),
                    Edit(1),
                    Edit(0),
                    Trim(0),
                    round(1, 0, Whole),
                ],
            ),
        ),
        (
            "b3: a device answers, types, and gets the owner's edit by its own round",
            case(
                2,
                vec![
                    Edit(0),
                    round(0, 1, WhileAcceptorAnswers(vec![Edit(1), round(1, 0, Cut)])),
                    Trim(0),
                    round(1, 0, Whole),
                ],
            ),
        ),
        (
            "b4: a device answers the owner and serves a third one meanwhile",
            case(
                3,
                vec![
                    Edit(1),
                    Edit(0),
                    round(0, 2, Whole),
                    round(
                        0,
                        2,
                        WhileAcceptorAnswers(vec![round(1, 2, Whole), round(1, 2, Whole)]),
                    ),
                    Trim(0),
                    round(1, 0, Whole),
                ],
            ),
        ),
    ]
}

fn step(devices: usize) -> impl Strategy<Value = Step> {
    let pair =
        move || (0..devices, 1..devices).prop_map(move |(from, by)| (from, (from + by) % devices));
    let inner = prop_oneof![
        2 => (0..devices).prop_map(Step::Edit),
        3 => (pair(), any::<bool>()).prop_map(|((dialer, acceptor), cut)| {
            round(dialer, acceptor, if cut { End::Cut } else { End::Whole })
        }),
    ];
    let end = prop_oneof![
        2 => Just(End::Whole),
        1 => Just(End::Cut),
        1 => prop::collection::vec(inner.clone(), 1..4).prop_map(End::BeforeDialerImports),
        3 => prop::collection::vec(inner, 1..4).prop_map(End::WhileAcceptorAnswers),
    ];
    prop_oneof![
        3 => (0..devices).prop_map(Step::Edit),
        2 => (0..devices).prop_map(Step::Trim),
        4 => (pair(), end)
            .prop_map(|((dialer, acceptor), end)| round(dialer, acceptor, end)),
    ]
}

fn drawn_case() -> impl Strategy<Value = Case> {
    (2..=3usize).prop_flat_map(|devices| {
        prop::collection::vec(step(devices), 1..10).prop_map(move |steps| Case { devices, steps })
    })
}

#[test]
fn an_unsent_edit_is_taken_after_any_trim_of_a_peer() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut failures = Vec::new();
    for (name, case) in fixed_cases() {
        println!("FIXED {name}");
        match rt.block_on(check(&case)) {
            Ok(met) if met.contains_key("cut") => println!("  taken, {met:?}"),
            Ok(met) => failures.push(format!("{name}: no trim cut, {met:?}")),
            Err(e) => failures.push(format!("{name}: {e:#}")),
        }
    }
    let met = RefCell::new(BTreeMap::<&'static str, usize>::new());
    let drawn = TestRunner::new(ProptestConfig {
        failure_persistence: None,
        max_shrink_iters: 300,
        ..ProptestConfig::with_cases(64)
    })
    .run(&drawn_case(), |case| {
        let seen = rt
            .block_on(check(&case))
            .map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
        for (what, n) in seen {
            *met.borrow_mut().entry(what).or_default() += n;
        }
        Ok(())
    });
    println!("DRAWN {:?}", met.borrow());
    if let Err(e) = drawn {
        failures.push(format!("drawn: {e}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    assert_eq!(met.borrow().len(), 2, "{:?}", met.borrow());
}
