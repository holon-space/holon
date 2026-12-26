//! The one gate a remote peer's CRDT delta passes to reach a replicated
//! document over the iroh transport (D86.a).
//!
//! ## What the type buys
//! [`import_peer_delta`] is the only function in this crate that writes peer
//! bytes into a doc, and it cannot be called without an [`AdmittedPeer`].
//! `AdmittedPeer` has no public field, no `Default`, and every constructor is
//! `pub(crate)`: it exists only where THIS crate took an admission decision, so
//! "an import with no decision behind it" is not a state any caller can reach —
//! and no downstream crate can mint one at all. That is the way
//! `AuthorizedPeer` already works for enrollment, one layer up.
//!
//! ## Which capability each direction exercises
//! Applying a peer's ops into THIS device's replica is that peer writing here,
//! so an import needs [`Capability::Write`]; handing the peer our delta is that
//! peer reading here, so an export needs [`Capability::Read`]
//! ([`authorize_peer_read`]). That is the same rule
//! `holon_sharing::acceptor::required_capability` states for the relay leg, and
//! the set travels from the admission as a [`Capabilities`] value — never
//! re-derived from a string at the point of use.
//!
//! ## What an admission does NOT prove
//! Only that the peer is a member of this share with these capabilities. The
//! identity behind it is the QUIC/TLS-authenticated iroh node key, so this is
//! exactly as strong as the transport's peer authentication and no stronger.

use std::sync::Arc;

use anyhow::Result;
use holon_api::sharing::Capabilities;
use holon_api::sharing::Capability;
use loro::LoroDoc;

use crate::loro_document::LoroDocument;
use crate::share_enrollment::AuthorizedPeer;
use crate::share_enrollment::PeerFingerprint;
use crate::write_origin::WriteOrigin;

/// Proof that a specific remote peer is admitted to a specific container, and
/// with which capabilities. Constructible only through the named constructors
/// below, each of which states the basis of its decision — and each
/// `pub(crate)`, so the admission decision cannot be taken outside the
/// transport layer that owns it. That is what makes [`import_peer_delta`] and
/// [`authorize_peer_read`] safe to leave `pub`: a downstream crate can name the
/// types but cannot mint the witness either one demands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmittedPeer {
    peer: PeerFingerprint,
    container: String,
    capabilities: Capabilities,
}

impl AdmittedPeer {
    /// Acceptor side: the peer proved the share capability (or presented an
    /// owner-signed device entry) against this share's roster, which is what
    /// `capabilities` rests on.
    pub(crate) fn enrolled(
        container: impl Into<String>,
        authorized: &AuthorizedPeer,
        capabilities: Capabilities,
    ) -> Self {
        Self {
            peer: authorized.peer(),
            container: container.into(),
            capabilities,
        }
    }

    /// Initiator side: THIS device chose the peer, dialed it for `container`,
    /// and (on the enrolled dial) proved its own membership to it. There is no
    /// roster on this side, so `capabilities` is what this device grants the
    /// peer it dialed — the caller must be able to say why.
    pub(crate) fn dialed(
        container: impl Into<String>,
        peer: PeerFingerprint,
        capabilities: Capabilities,
    ) -> Self {
        Self {
            peer,
            container: container.into(),
            capabilities,
        }
    }

    /// No proof was required: whoever reached the endpoint is admitted. Named
    /// apart from the two decisions above because it is not one — it records
    /// that the caller chose to admit a stranger, and with what.
    ///
    /// Compiled out of a production build. The only surviving caller is the
    /// roster-less `sync_doc_accept` transport harness, itself compiled out the
    /// same way; no production accept path can reach an un-gated admission, and
    /// no crate outside this one can mint one.
    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) fn ungated(
        container: impl Into<String>,
        peer: PeerFingerprint,
        capabilities: Capabilities,
    ) -> Self {
        Self {
            peer,
            container: container.into(),
            capabilities,
        }
    }

    pub fn peer(&self) -> PeerFingerprint {
        self.peer
    }

    pub fn container(&self) -> &str {
        &self.container
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    fn refuse(&self, missing: Capability, attempted: String) -> PeerAccessRefused {
        PeerAccessRefused {
            peer: self.peer,
            container: self.container.clone(),
            missing,
            held: self.capabilities.clone(),
            attempted,
        }
    }
}

/// An access the admission does not authorize. A refusal is a loud `Err`, never
/// a silent drop: it names the peer, the container, the missing capability and
/// what was attempted, so a misissued grant is diagnosable from one log line.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error(
    "peer {peer:?} is admitted to container `{container}` with capabilities {held}, which do not \
     include `{missing}` — {attempted}; refusing"
)]
pub struct PeerAccessRefused {
    pub peer: PeerFingerprint,
    pub container: String,
    pub missing: Capability,
    pub held: Capabilities,
    /// What the peer tried to do, in words, so the message reads as a sentence.
    pub attempted: String,
}

/// A peer's update that this replica did not import whole, for example because
/// a part of it depends on history this replica trimmed.
#[derive(Debug, thiserror::Error)]
#[error("refused the {bytes}-byte update of peer {peer:?} for container `{container}`: {error}")]
pub struct PeerUpdateRefused {
    pub peer: PeerFingerprint,
    pub container: String,
    pub bytes: usize,
    pub error: String,
}

const WAITS: &str = "it builds on changes that this device does not have; the store of this device \
                     may be older than its last sync, for example after a restore from a backup";

/// Apply an admitted peer's delta into `doc`. After a [`PeerUpdateRefused`]
/// `doc` holds the part of the delta that fits.
///
/// Two things happen here that a bare `LoroDoc::import` does not do: the
/// admission's capabilities are enforced, and the write goes through the
/// document's own boundary lock tagged [`WriteOrigin::SyncImport`] — so the
/// import can neither land inside a local batch's interior nor be mistaken by a
/// subscriber for this device's own write.
///
/// `doc` is the raw `Arc<LoroDoc>` the transport carries. Re-wrapping it
/// resolves to the SAME lock (the registry is keyed by the `Arc`'s identity —
/// see [`crate::doc_lock`]), so the seal survives the transport's escape.
pub fn import_peer_delta(doc: &Arc<LoroDoc>, admitted: &AdmittedPeer, delta: &[u8]) -> Result<()> {
    if !admitted.capabilities.contains(Capability::Write) {
        return Err(admitted
            .refuse(
                Capability::Write,
                format!(
                    "importing its {}-byte delta would be that peer writing into this replica",
                    delta.len()
                ),
            )
            .into());
    }
    LoroDocument::from_existing(doc.clone(), admitted.container.clone())
        .apply_update_with_origin(WriteOrigin::SyncImport, delta)
        .and_then(|status| {
            anyhow::ensure!(status.pending.is_none(), WAITS);
            Ok(())
        })
        .map_err(|e| {
            PeerUpdateRefused {
                peer: admitted.peer,
                container: admitted.container.clone(),
                bytes: delta.len(),
                error: format!("{e:#}"),
            }
            .into()
        })
}

/// Proof that an admitted peer holds [`Capability::Read`] for its container.
/// Minted only by [`authorize_peer_read`], so a value of this type cannot exist
/// for a peer the admission refused.
///
/// It carries the container name, which is why the sync leg and the
/// remember-this-peer callback take it instead of a bare `String`: neither can
/// name a container without first having passed the read gate for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerReadAccess {
    admitted: AdmittedPeer,
}

impl PeerReadAccess {
    /// The admission the read was authorized against — what the import
    /// direction is then checked against.
    pub fn admitted(&self) -> &AdmittedPeer {
        &self.admitted
    }

    pub fn container(&self) -> &str {
        self.admitted.container()
    }

    pub fn peer(&self) -> PeerFingerprint {
        self.admitted.peer()
    }
}

/// Gate the OTHER direction: handing this peer our state is that peer reading
/// here. Called before the delta is exported, so a peer whose admission confers
/// no `Read` never sees container bytes — and, because the witness is also what
/// records a peer as dialable, never becomes one this device dials back.
pub fn authorize_peer_read(admitted: &AdmittedPeer) -> Result<PeerReadAccess> {
    if admitted.capabilities.contains(Capability::Read) {
        return Ok(PeerReadAccess {
            admitted: admitted.clone(),
        });
    }
    Err(admitted
        .refuse(
            Capability::Read,
            "sending it this container's delta would be that peer reading here".to_string(),
        )
        .into())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    use proptest::prelude::*;
    use proptest::test_runner::TestCaseError;
    use proptest::test_runner::TestRunner;

    use super::*;
    use crate::iroh_sync_adapter::export_delta_or_full_snapshot;
    use crate::loro_backend::TREE_NAME;
    use crate::loro_document::SaveExport;

    fn peer() -> PeerFingerprint {
        PeerFingerprint::from_bytes([9u8; 32])
    }

    /// A snapshot that creates one tree node — the delta a peer would push.
    fn source_delta() -> Vec<u8> {
        let doc = LoroDoc::new();
        doc.set_peer_id(1).unwrap();
        let tree = doc.get_tree(TREE_NAME);
        tree.enable_fractional_index(0);
        tree.create(None).unwrap();
        doc.commit();
        doc.export(loro::ExportMode::Snapshot).unwrap()
    }

    fn target() -> Arc<LoroDoc> {
        let doc = LoroDoc::new();
        doc.set_peer_id(2).unwrap();
        Arc::new(doc)
    }

    #[test]
    fn a_read_only_peers_delta_is_refused_naming_the_missing_capability() {
        let doc = target();
        let admitted = AdmittedPeer::dialed("holon_tree", peer(), Capabilities::read_only());

        let err = import_peer_delta(&doc, &admitted, &source_delta())
            .expect_err("a read-only peer's delta must not enter the replica");
        let refusal = err
            .downcast_ref::<PeerAccessRefused>()
            .expect("the refusal is typed, so a caller can tell it from an I/O failure");
        assert_eq!(refusal.missing, Capability::Write);
        assert_eq!(refusal.held, Capabilities::read_only());
        assert_eq!(refusal.container, "holon_tree");

        assert_eq!(
            doc.get_tree(TREE_NAME).nodes().len(),
            0,
            "the refused delta must leave the replica untouched"
        );
    }

    #[test]
    fn a_read_write_peers_delta_lands_tagged_sync_import() {
        let doc = target();
        let admitted = AdmittedPeer::dialed("holon_tree", peer(), Capabilities::read_write());

        let origins = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = origins.clone();
        let _sub = doc.subscribe_root(Arc::new(move |event| {
            sink.lock()
                .expect("origin sink")
                .push(event.origin.to_string());
        }));

        import_peer_delta(&doc, &admitted, &source_delta()).expect("an admitted write imports");

        assert_eq!(doc.get_tree(TREE_NAME).nodes().len(), 1);
        assert_eq!(
            origins.lock().expect("origin sink").as_slice(),
            [WriteOrigin::SyncImport.as_origin().to_string()],
            "a peer import must be distinguishable from this device's own write"
        );
    }

    /// An admission that confers nothing at all is still a decision, and it
    /// refuses in BOTH directions — there is no "empty means allow" path.
    #[test]
    fn an_admission_conferring_nothing_refuses_both_directions() {
        let doc = target();
        let admitted = AdmittedPeer::dialed("holon_tree", peer(), Capabilities::default());
        assert!(import_peer_delta(&doc, &admitted, &source_delta()).is_err());
        assert!(authorize_peer_read(&admitted).is_err());
    }

    #[test]
    fn a_write_only_admission_may_not_read() {
        let admitted =
            AdmittedPeer::dialed("holon_tree", peer(), Capabilities::of([Capability::Write]));
        let err = authorize_peer_read(&admitted).expect_err("no Read, no export");
        assert_eq!(
            err.downcast_ref::<PeerAccessRefused>()
                .expect("typed refusal")
                .missing,
            Capability::Read
        );
    }

    /// Two devices that write and swap their edits, step by step.
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Write { device: usize },
        Tell { from: usize },
    }

    #[derive(Clone, Debug)]
    struct OlderStore {
        steps: Vec<Step>,
        /// After this step the store of a device is copied.
        copied: usize,
        /// Whose store is copied; device 0 is the one that trims and sends.
        of: usize,
        /// The step below whose version of device 0 the sender trims.
        trimmed: Option<usize>,
        /// The same for the copy, with the version of its own device.
        copy_trimmed: Option<usize>,
        /// Edits on the copy before the round.
        typed: usize,
        /// Its hello names all that it holds.
        told_all: bool,
    }

    fn older_store() -> impl Strategy<Value = OlderStore> {
        let step = prop_oneof![
            (0..2usize).prop_map(|device| Step::Write { device }),
            (0..2usize).prop_map(|from| Step::Tell { from }),
        ];
        (
            prop::collection::vec(step, 1..14),
            any::<prop::sample::Index>(),
            0..2usize,
            prop::option::of(any::<prop::sample::Index>()),
            prop::option::of(any::<prop::sample::Index>()),
            0..3usize,
            any::<bool>(),
        )
            .prop_map(
                |(steps, copied, of, trimmed, copy_trimmed, typed, told_all)| OlderStore {
                    copied: copied.index(steps.len()),
                    trimmed: trimmed.map(|t| t.index(steps.len())),
                    copy_trimmed: copy_trimmed.map(|t| t.index(steps.len())),
                    steps,
                    of,
                    typed,
                    told_all,
                },
            )
    }

    /// A device as the next start reads it, saved below `floor`.
    fn saved(doc: &LoroDoc, floor: Option<&loro::VersionVector>) -> LoroDoc {
        let copy = LoroDoc::new();
        copy.import(&doc.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        let Some(floor) = floor else {
            return copy;
        };
        let bytes = LoroDocument::from_existing(Arc::new(copy), "saved")
            .export_for_save(SaveExport::CompactSnapshotBelow(floor))
            .unwrap()
            .bytes;
        let trimmed = LoroDoc::new();
        trimmed.import(&bytes).unwrap();
        trimmed
    }

    /// What `copy` holds after it took the data of `sender`: each op whose
    /// direct dependencies it holds untrimmed, until no further op fits.
    /// `full` is an untrimmed document with every op of both.
    fn takes(full: &LoroDoc, sender: &LoroDoc, copy: &LoroDoc) -> loro::VersionVector {
        let mut held = copy.oplog_vv();
        if held.is_empty() {
            return sender.oplog_vv();
        }
        let sent_from = sender.shallow_since_vv().to_vv();
        let trimmed = copy.shallow_since_vv().to_vv();
        loop {
            let next = sender.oplog_vv().sub_iter(&held).find_map(|span| {
                let id = loro::ID::new(span.peer, span.counter.start);
                let builds_on = direct_deps(full, id);
                let fits = !sent_from.includes_id(id)
                    && (!builds_on.is_empty() || trimmed.is_empty())
                    && builds_on
                        .iter()
                        .all(|dep| held.includes_id(*dep) && !trimmed.includes_id(*dep));
                fits.then_some(id)
            });
            let Some(id) = next else {
                return held;
            };
            held.insert(id.peer, id.counter + 1);
        }
    }

    fn direct_deps(full: &LoroDoc, id: loro::ID) -> Vec<loro::ID> {
        let change = full.get_change(id).expect("full holds every op");
        if id.counter > change.id.counter {
            return vec![loro::ID::new(id.peer, id.counter - 1)];
        }
        change.deps.iter().collect()
    }

    fn edits_of(doc: &LoroDoc) -> BTreeSet<String> {
        doc.get_map("edits").keys().map(|k| k.to_string()).collect()
    }

    /// The part of the data that fits comes in, with its events, and the
    /// import is Ok exactly when that part is all of it.
    fn check_older_store(case: &OlderStore) -> std::result::Result<&'static str, TestCaseError> {
        let docs = [LoroDoc::new(), LoroDoc::new()];
        let mut edits = 0;
        let mut write = |doc: &LoroDoc| {
            edits += 1;
            doc.get_map("edits")
                .insert(&format!("e{edits}"), edits)
                .unwrap();
            doc.commit();
        };
        let mut versions = Vec::new();
        let mut copy = None;
        for (n, step) in case.steps.iter().enumerate() {
            match *step {
                Step::Write { device } => write(&docs[device]),
                Step::Tell { from } => {
                    let to = &docs[1 - from];
                    let delta = docs[from]
                        .export(loro::ExportMode::updates(&to.oplog_vv()))
                        .unwrap();
                    to.import(&delta).unwrap();
                }
            }
            versions.push([docs[0].oplog_vv(), docs[1].oplog_vv()]);
            if n == case.copied {
                copy = Some(saved(&docs[case.of], None));
            }
        }
        let copy = copy.expect("a store was copied");
        let floor = case.copy_trimmed.map(|t| &versions[t][case.of]);
        let copy = Arc::new(saved(&copy, floor));
        for _ in 0..case.typed {
            write(&copy);
        }
        let sender = saved(&docs[0], case.trimmed.map(|t| &versions[t][0]));
        let full = LoroDoc::new();
        for doc in [&docs[0], &docs[1], &*copy] {
            let held = full.oplog_vv();
            full.import(&doc.export(loro::ExportMode::updates(&held)).unwrap())
                .unwrap();
        }

        let before = (copy.oplog_vv(), edits_of(&copy));
        let told = match case.told_all {
            true => before.0.clone(),
            false => loro::VersionVector::new(),
        };
        let delta = export_delta_or_full_snapshot(&sender, &told, "test").unwrap();
        let expected = takes(&full, &sender, &copy);
        let all = expected.includes_vv(&sender.oplog_vv());
        full.checkout(&full.vv_to_frontiers(&expected)).unwrap();

        let seen = Arc::new(Mutex::new(BTreeSet::new()));
        let sink = seen.clone();
        let events = copy.subscribe_root(Arc::new(move |event| {
            for change in event.events {
                let loro::event::Diff::Map(map) = change.diff else {
                    panic!("only the map changes");
                };
                let mut seen = sink.lock().unwrap();
                seen.extend(map.updated.keys().map(|key| key.to_string()));
            }
        }));
        let admitted = AdmittedPeer::dialed("holon_tree", peer(), Capabilities::read_write());
        let mut results = Vec::new();
        for _ in 0..2 {
            let imported = import_peer_delta(&copy, &admitted, &delta);
            prop_assert_eq!(imported.is_ok(), all, "{:?}", imported);
            if let Err(e) = &imported {
                prop_assert!(e.downcast_ref::<PeerUpdateRefused>().is_some(), "{e:#}");
            }
            prop_assert_eq!(&copy.oplog_vv(), &expected);
            prop_assert_eq!(
                copy.get_map("edits").get_deep_value(),
                full.get_map("edits").get_deep_value()
            );
            results.push(imported.map_err(|e| format!("{e:#}")));
        }
        prop_assert_eq!(&results[0], &results[1]);
        drop(events);
        let came = edits_of(&copy).difference(&before.1).cloned().collect();
        prop_assert_eq!(&*seen.lock().unwrap(), &came);

        let next = saved(&copy, None);
        write(&next);
        let edit = next
            .export(loro::ExportMode::updates(&copy.oplog_vv()))
            .unwrap();
        let imported = import_peer_delta(&copy, &admitted, &edit);
        prop_assert!(imported.is_ok(), "the next good import: {:?}", imported);
        prop_assert_eq!(copy.oplog_vv(), next.oplog_vv());

        Ok(match (&results[0], came.is_empty()) {
            (Ok(()), _) => match (sender.is_shallow(), copy.is_shallow()) {
                (false, false) => "untrimmed",
                (true, false) => "from a trimmed peer",
                (false, true) => "into a trimmed store",
                (true, true) => "both trimmed",
            },
            (Err(e), nothing) => match (e.contains(WAITS), nothing) {
                (true, true) => "waits",
                (true, false) => "a part waits",
                (false, true) => "refused",
                (false, false) => "a part is refused",
            },
        })
    }

    #[test]
    fn the_part_of_a_peer_update_that_fits_comes_in_and_the_rest_is_an_error() {
        use Step::Tell;
        use Step::Write;
        let backup = |told_all| OlderStore {
            steps: vec![
                Write { device: 0 },
                Tell { from: 0 },
                Write { device: 1 },
                Tell { from: 1 },
                Write { device: 0 },
                Write { device: 0 },
            ],
            copied: 1,
            of: 1,
            trimmed: Some(4),
            copy_trimmed: None,
            typed: 1,
            told_all,
        };
        // The edit of device 0 builds on the version just below the start of
        // the copy; the later edit of device 1 builds on that start.
        let beside = |more: &[Step], told_all| OlderStore {
            steps: [
                Write { device: 0 },
                Tell { from: 0 },
                Write { device: 1 },
                Write { device: 0 },
            ]
            .iter()
            .chain(more)
            .copied()
            .collect(),
            copied: 2,
            of: 1,
            trimmed: None,
            copy_trimmed: Some(2),
            typed: 0,
            told_all,
        };
        let with_a_good_part = [Write { device: 1 }, Tell { from: 1 }];
        for told_all in [true, false] {
            for (case, expected) in [
                (backup(told_all), "waits"),
                (beside(&[], told_all), "refused"),
                (beside(&with_a_good_part, told_all), "a part is refused"),
            ] {
                let met = check_older_store(&case).unwrap_or_else(|e| panic!("{case:?}: {e}"));
                assert_eq!(met, expected, "{case:?}");
            }
        }
        let met = std::cell::RefCell::new(std::collections::BTreeMap::new());
        TestRunner::new(ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::with_cases(2048)
        })
        .run(&older_store(), |case| {
            *met.borrow_mut()
                .entry(check_older_store(&case)?)
                .or_insert(0) += 1;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
        println!("DRAWN {:?}", met.borrow());
        for kind in [
            "untrimmed",
            "from a trimmed peer",
            "into a trimmed store",
            "both trimmed",
            "waits",
            "refused",
            "a part is refused",
        ] {
            assert!(met.borrow().contains_key(kind), "no case: {kind}");
        }
    }
}
