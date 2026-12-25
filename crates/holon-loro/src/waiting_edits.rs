//! Imports that say which edits cannot be seen yet.
//!
//! Loro accepts an update whose edits build on history the document lacks: it
//! keeps them in memory and shows them once the history arrives. They are in
//! no export, so a restart loses them. This module keeps the account of them
//! per document, and bounds what a peer can make the document keep.

use std::sync::Arc;

use anyhow::Result;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKey;
use holon_conditions::ConditionKind;
use loro::Counter;
use loro::LoroDoc;
use loro::PeerID;
use loro::VersionRange;
use loro::VersionVector;
use parking_lot::Mutex;
use tracing::warn;

use crate::doc_lock;

/// The most bytes of updates one document keeps while their edits wait: one
/// frame of the direct sync, so no single honest round goes over it.
pub const MAX_WAITING_BYTES: usize = 10 * 1024 * 1024;

/// The part of [`MAX_WAITING_BYTES`] that names what the document refused.
const REFUSED_BYTES: usize = 64 * 1024;

/// Space one author takes in the range of a [`Part`], its map's spare included.
const AUTHOR_BYTES: usize = 32;

const MAX_REFUSED_AUTHORS: usize = (REFUSED_BYTES - size_of::<Part>()) / AUTHOR_BYTES;

pub(crate) type WaitingSlot = Arc<Mutex<WaitingEdits>>;

struct Part {
    range: VersionRange,
    /// The kept update, or `None` for the one part that names every edit the
    /// document refused over the limit.
    kept: Option<Kept>,
}

struct Kept {
    bytes: usize,
    /// Its range does not name the update: a faulty peer can put other edits
    /// under the same ids.
    hash: blake3::Hash,
}

fn record_bytes(range: &VersionRange) -> usize {
    size_of::<Part>() + range.inner().len() * AUTHOR_BYTES
}

/// Where the user is told that edits wait.
struct Notice {
    bus: Arc<ConditionBus>,
    subject: String,
}

impl Notice {
    fn raise(&self, over_limit: bool) {
        self.bus.emit(Condition {
            subject: self.subject.clone(),
            reason: ConditionKind::PeerEditsWaiting { over_limit },
        });
    }
}

/// The edits one document received and cannot show.
#[derive(Default)]
pub(crate) struct WaitingEdits {
    parts: Vec<Part>,
    /// Refused edits that the refused part has no room to name. Nothing can
    /// show that they arrived, so this ends only with the document.
    unnamed: bool,
    /// Edits wait that no notice told of yet. The bus cannot say this: a notice
    /// the user closed still stands there.
    untold: bool,
    notice: Option<Notice>,
}

impl WaitingEdits {
    /// Drops what `version` shows, and the notice with the last of it.
    fn drop_visible(&mut self, version: &VersionVector) {
        self.parts.retain(|part| !visible(&part.range, version));
        if self.parts.is_empty()
            && !self.unnamed
            && let Some(notice) = &self.notice
        {
            notice.bus.clear(&ConditionKey {
                subject: notice.subject.clone(),
                kind: ConditionKind::PEER_EDITS_WAITING,
            });
        }
    }

    /// Whether the parts name every edit of `peer` from `from` up to `to`.
    fn names(&self, peer: &PeerID, from: Counter, to: Counter) -> bool {
        let mut spans: Vec<_> = self
            .parts
            .iter()
            .filter_map(|part| part.range.get(peer).copied())
            .collect();
        spans.sort_unstable();
        let named_to = spans.iter().fold(
            from,
            |at, (start, end)| {
                if *start <= at { at.max(*end) } else { at }
            },
        );
        named_to >= to
    }

    fn keep(&mut self, range: &VersionRange, kept: Kept) {
        self.untold |= range
            .iter()
            .any(|(peer, (start, end))| !self.names(peer, *start, *end));
        self.parts.push(Part {
            range: range.clone(),
            kept: Some(kept),
        });
    }

    fn keeps(&self, update: &blake3::Hash) -> bool {
        self.parts
            .iter()
            .filter_map(|part| part.kept.as_ref())
            .any(|kept| kept.hash == *update)
    }

    /// A lone update of the largest size is kept, so that no single honest
    /// round is refused.
    fn has_room_for(&self, bytes: usize, range: &VersionRange) -> bool {
        if self.parts.is_empty() {
            return bytes <= MAX_WAITING_BYTES;
        }
        self.kept_bytes() + bytes + record_bytes(range) <= MAX_WAITING_BYTES - REFUSED_BYTES
    }

    fn kept_bytes(&self) -> usize {
        self.parts
            .iter()
            .filter_map(|part| Some(part.kept.as_ref()?.bytes + record_bytes(&part.range)))
            .sum()
    }

    fn refused_any(&self) -> bool {
        self.unnamed || self.parts.iter().any(|part| part.kept.is_none())
    }

    /// Adds `range` to the one refused part, which names per author the last
    /// edit that has to come.
    fn refuse(&mut self, range: &VersionRange) {
        let at = self
            .parts
            .iter()
            .position(|part| part.kept.is_none())
            .unwrap_or_else(|| {
                self.parts.push(Part {
                    range: VersionRange::new(),
                    kept: None,
                });
                self.parts.len() - 1
            });
        for (peer, (start, end)) in range.iter() {
            let new = !self.names(peer, *start, *end);
            let named = &mut self.parts[at].range;
            match named.get(peer).copied() {
                Some((from, to)) => named.insert(*peer, from.min(*start), to.max(*end)),
                None if named.inner().len() < MAX_REFUSED_AUTHORS => {
                    named.insert(*peer, *start, *end);
                }
                None => {
                    self.untold |= !self.unnamed;
                    self.unnamed = true;
                    continue;
                }
            }
            self.untold |= new;
        }
    }
}

fn visible(range: &VersionRange, version: &VersionVector) -> bool {
    range
        .iter()
        .all(|(peer, (_, end))| version.get(peer).is_some_and(|seen| seen >= end))
}

/// Edits of one update that cannot be seen yet.
#[derive(Clone, Debug, PartialEq)]
pub struct WaitingRange {
    pub range: VersionRange,
    /// The document did not keep them, so they have to be imported again.
    pub over_limit: bool,
    update: blake3::Hash,
}

/// What an import left undone. `Ok` of an import alone does not mean that its
/// edits can be seen.
#[must_use = "edits of the update may wait for missing history"]
#[derive(Debug)]
pub struct ImportOutcome {
    pub waiting: Option<WaitingRange>,
}

impl ImportOutcome {
    /// For a caller whose update must stand on history the document has.
    pub fn all_visible(self) -> Result<()> {
        match self.waiting {
            None => Ok(()),
            Some(left) => anyhow::bail!(
                "edits {:?} of the update build on history this document lacks",
                left.range
            ),
        }
    }
}

/// Where edits an import left waiting are now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitingState {
    Visible,
    /// The document shows them by itself once the history arrives.
    Kept,
    /// The document does not have them: over the limit, or it was reopened.
    NotKept,
}

pub(crate) fn state_of(doc: &LoroDoc, slot: &WaitingSlot, left: &WaitingRange) -> WaitingState {
    if visible(&left.range, &doc.oplog_vv()) {
        WaitingState::Visible
    } else if slot.lock().keeps(&left.update) {
        WaitingState::Kept
    } else {
        WaitingState::NotKept
    }
}

/// How the edits up to `claimed` stand in `doc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Claim {
    /// The document has them all.
    Held,
    /// Some of them wait in the document.
    Waits { over_limit: bool },
    /// Some of them never came, and none waits.
    Missing,
}

pub(crate) fn claim_of(doc: &Arc<LoroDoc>, claimed: &VersionVector) -> Claim {
    // A round without edits can be the first that sees this doc.
    let _lock = doc_lock::DocLock::for_doc(doc);
    let slot = doc_lock::waiting_edits_of(doc);
    let waiting = slot.lock();
    let version = doc.oplog_vv();
    if version.includes_vv(claimed) {
        return Claim::Held;
    }
    let waits = waiting.unnamed
        || waiting.parts.iter().any(|part| {
            part.range.iter().any(|(peer, (start, end))| {
                claimed.get(peer).is_some_and(|to| to > start)
                    && version.get(peer).is_none_or(|seen| seen < end)
            })
        });
    if waits {
        Claim::Waits {
            over_limit: waiting.refused_any(),
        }
    } else {
        Claim::Missing
    }
}

/// Name the place where the user is told of the edits that wait in `doc`, whose
/// guard the caller holds. A notice left there by an earlier doc ends.
pub(crate) fn tell_on(doc: &LoroDoc, bus: Arc<ConditionBus>, subject: &str) {
    let slot = doc_lock::waiting_edits_of(doc);
    let mut waiting = slot.lock();
    waiting.notice = Some(Notice {
        bus,
        subject: subject.to_string(),
    });
    waiting.drop_visible(&doc.oplog_vv());
}

/// Tell the user that edits wait in `doc`, whose write guard the caller holds
/// since the import that left edits of `peer` waiting. Edits the user was told
/// of are not told again.
pub(crate) fn tell(doc: &LoroDoc, peer: &str) {
    let slot = doc_lock::waiting_edits_of(doc);
    let mut waiting = slot.lock();
    match &waiting.notice {
        Some(notice) => {
            if waiting.untold {
                notice.raise(waiting.refused_any());
            }
            waiting.untold = false;
        }
        None => {
            warn!("[sync] edits of peer {peer} wait for missing history, and no bus tells the user")
        }
    }
}

fn any_waits(doc: &LoroDoc, slot: &WaitingSlot) -> bool {
    let mut waiting = slot.lock();
    waiting.drop_visible(&doc.oplog_vv());
    !waiting.parts.is_empty()
}

/// Import `update` into `doc`, whose write guard the caller holds.
///
/// The edits that can be used are always imported. The others are kept while
/// the document's waiting updates stay below [`MAX_WAITING_BYTES`], and an
/// update kept already is not kept twice.
pub(crate) fn import(doc: &LoroDoc, origin: &str, update: &[u8]) -> Result<ImportOutcome> {
    let slot = doc_lock::waiting_edits_of(doc);
    if !any_waits(doc, &slot) && update.len() <= MAX_WAITING_BYTES {
        let rest = doc.import_with(update, origin)?.pending;
        return Ok(settle(doc, &slot, rest, update, true));
    }
    let hash = blake3::hash(update);
    loop {
        // The fork commits what is pending; it belongs to this scope.
        doc.set_next_commit_origin(origin);
        doc.commit();
        let before = doc.oplog_vv();
        let trial = doc.fork();
        let rest = trial.import(update)?.pending;
        let fits = rest.as_ref().is_none_or(|rest| {
            let waiting = slot.lock();
            !waiting.keeps(&hash) && waiting.has_room_for(update.len(), rest)
        });
        if fits {
            let rest = doc.import_with(update, origin)?.pending;
            return Ok(settle(doc, &slot, rest, update, true));
        }
        let usable = trial.oplog_vv();
        if usable != before {
            doc.import_with(&trial.export(loro::ExportMode::updates(&before))?, origin)?;
        }
        // The usable part can release kept edits that the rest builds on.
        if doc.oplog_vv() == usable {
            return Ok(settle(doc, &slot, rest, update, false));
        }
    }
}

/// Enters what an import of `update` left waiting. `given`: the document got
/// the whole update, not only its usable part.
fn settle(
    doc: &LoroDoc,
    slot: &WaitingSlot,
    rest: Option<VersionRange>,
    update: &[u8],
    given: bool,
) -> ImportOutcome {
    let version = doc.oplog_vv();
    let mut waiting = slot.lock();
    let Some(range) = rest.filter(|range| !visible(range, &version)) else {
        waiting.drop_visible(&version);
        return ImportOutcome { waiting: None };
    };
    let hash = blake3::hash(update);
    if given {
        let kept = Kept {
            bytes: update.len(),
            hash,
        };
        waiting.keep(&range, kept);
    } else if !waiting.keeps(&hash) {
        waiting.refuse(&range);
    }
    // After the new part: a notice does not end and rise again in one import.
    waiting.drop_visible(&version);
    ImportOutcome {
        waiting: Some(WaitingRange {
            over_limit: !waiting.keeps(&hash),
            range,
            update: hash,
        }),
    }
}

/// Example-based: they pin what the Loro dependency does, one call each. The
/// orders and repetitions are generated in `holon-sharing`'s
/// `waiting_edits_pbt`.
#[cfg(test)]
mod loro_facts {
    use loro::ExportMode;

    use super::*;

    /// A doc that got the second of two edits, and the update with the first.
    fn waiting_doc() -> (LoroDoc, Vec<u8>) {
        let author = LoroDoc::new();
        author.set_peer_id(1).unwrap();
        author.get_map("m").insert("first", 1).unwrap();
        author.commit();
        let first = author.export(ExportMode::all_updates()).unwrap();
        let after_first = author.oplog_vv();
        author.get_map("m").insert("second", 1).unwrap();
        author.commit();
        let second = author.export(ExportMode::updates(&after_first)).unwrap();
        let doc = LoroDoc::new();
        let status = doc.import(&second).unwrap();
        println!("the import of the second edit alone says {status:?}");
        assert!(status.pending.is_some());
        (doc, first)
    }

    #[test]
    fn loro_keeps_waiting_edits_in_memory() {
        let (doc, first) = waiting_doc();
        assert_eq!(doc.get_map("m").len(), 0);
        doc.import(&first).unwrap();
        assert_eq!(doc.get_map("m").len(), 2);
    }

    #[test]
    fn no_export_holds_waiting_edits() {
        for (name, mode) in [
            ("snapshot", ExportMode::Snapshot),
            ("all updates", ExportMode::all_updates()),
        ] {
            let (doc, first) = waiting_doc();
            let bytes = doc.export(mode).unwrap();
            let reopened = LoroDoc::new();
            let status = reopened.import(&bytes).unwrap();
            assert_eq!(status.pending, None, "{name}");
            reopened.import(&first).unwrap();
            assert_eq!(
                reopened.get_map("m").len(),
                1,
                "{name}: only the first edit"
            );
        }
    }
}

#[cfg(test)]
mod account_size {
    use loro::ExportMode;
    use proptest::prelude::*;
    use proptest::test_runner::TestRunner;

    use super::*;

    /// The second edit of `peer`, `bytes` large, without the first.
    fn waiting_update(peer: u64, bytes: usize) -> Vec<u8> {
        let doc = LoroDoc::new();
        doc.set_peer_id(peer).unwrap();
        doc.get_map("m").insert("first", 1).unwrap();
        doc.commit();
        let first = doc.oplog_vv();
        let noise: Vec<u8> = (0..bytes).map(|_| rand::random()).collect();
        doc.get_map("m").insert("second", noise).unwrap();
        doc.commit();
        doc.export(ExportMode::updates(&first)).unwrap()
    }

    /// How many updates of other peers arrive after the limit is reached.
    fn updates_over_the_limit() -> impl Strategy<Value = u64> {
        100u64..400
    }

    #[test]
    fn updates_over_the_limit_do_not_grow_the_account() {
        let fill = waiting_update(1, MAX_WAITING_BYTES - 1024);
        TestRunner::new(ProptestConfig {
            cases: 4,
            failure_persistence: None,
            ..ProptestConfig::default()
        })
        .run(&updates_over_the_limit(), |more| {
            let doc = Arc::new(LoroDoc::new());
            let _lock = doc_lock::DocLock::for_doc(&doc);
            let _ = import(&doc, "test", &fill).unwrap();
            for peer in 0..more {
                let _ = import(&doc, "test", &waiting_update(peer + 2, 1)).unwrap();
            }
            let slot = doc_lock::waiting_edits_of(&doc);
            let waiting = slot.lock();
            let not_kept = waiting.parts.iter().filter(|p| p.kept.is_none()).count();
            let held = not_kept * std::mem::size_of::<Part>();
            prop_assert!(
                waiting.kept_bytes() + held <= MAX_WAITING_BYTES,
                "{} updates: {} bytes counted, {} parts over the limit hold {} bytes more",
                more,
                waiting.kept_bytes(),
                not_kept,
                held
            );
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    }

    fn of_authors(authors: u64) -> VersionRange {
        let mut range = VersionRange::new();
        for peer in 0..authors {
            range.insert(peer, 1, 2);
        }
        range
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 32, failure_persistence: None, ..ProptestConfig::default() })]

        /// Updates of a few bytes from many authors: their records are the size.
        #[test]
        fn records_of_kept_updates_count_for_the_limit(authors in 1_000u64..20_000) {
            let range = of_authors(authors);
            let mut waiting = WaitingEdits::default();
            while waiting.has_room_for(1, &range) {
                waiting.parts.push(Part {
                    range: range.clone(),
                    kept: Some(Kept { bytes: 1, hash: blake3::hash(b"1") }),
                });
                let entries = waiting.parts.len() * range.inner().len();
                prop_assert!(entries * size_of::<(u64, (i32, i32))>() <= MAX_WAITING_BYTES);
            }
        }

        /// Refused edits of more authors than the record can name: it stays
        /// small, the same edits again are not news, and the notice does not
        /// end when the named edits are here.
        #[test]
        fn a_refusal_that_cannot_be_named_is_not_forgotten(
            over in -3i64..=3,
            updates in 1u64..4,
        ) {
            let authors = (MAX_REFUSED_AUTHORS as i64 + over) as u64;
            let bus = Arc::new(ConditionBus::new());
            let mut waiting = WaitingEdits {
                notice: Some(Notice { bus: bus.clone(), subject: "page".into() }),
                ..WaitingEdits::default()
            };
            for n in 0..updates {
                waiting.refuse(&of_authors(authors));
                prop_assert_eq!(waiting.untold, n == 0);
                waiting.untold = false;
            }
            prop_assert_eq!(waiting.parts.len(), 1);
            prop_assert!(record_bytes(&waiting.parts[0].range) <= REFUSED_BYTES);
            waiting.notice.as_ref().unwrap().raise(waiting.refused_any());
            let all: VersionVector = (0..authors).map(|peer| (peer, 2)).collect();
            waiting.drop_visible(&all);
            prop_assert_eq!(waiting.parts.len(), 0);
            prop_assert_eq!(bus.current().len(), usize::from(over > 0));
        }
    }
}
