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
use loro::LoroDoc;
use loro::VersionRange;
use loro::VersionVector;
use parking_lot::Mutex;
use tracing::warn;

use crate::doc_lock;

/// The most bytes of updates one document keeps while their edits wait: one
/// frame of the direct sync, so no single honest round goes over it.
pub const MAX_WAITING_BYTES: usize = 10 * 1024 * 1024;

pub(crate) type WaitingSlot = Arc<Mutex<WaitingEdits>>;

struct Part {
    range: VersionRange,
    /// Size of the kept update, or `None` when it went over the limit and the
    /// document did not take it.
    kept: Option<usize>,
}

/// Where the user is told that edits wait.
struct Notice {
    bus: Arc<ConditionBus>,
    subject: String,
}

/// The edits one document received and cannot show.
#[derive(Default)]
pub(crate) struct WaitingEdits {
    parts: Vec<Part>,
    notice: Option<Notice>,
}

impl WaitingEdits {
    /// Drops what `version` shows, and the notice with the last of it.
    fn drop_visible(&mut self, version: &VersionVector) {
        self.parts.retain(|part| !visible(&part.range, version));
        if self.parts.is_empty()
            && let Some(notice) = &self.notice
        {
            notice.bus.clear(&ConditionKey {
                subject: notice.subject.clone(),
                kind: ConditionKind::PEER_EDITS_WAITING,
            });
        }
    }

    fn keeps(&self, range: &VersionRange) -> bool {
        self.parts
            .iter()
            .any(|part| part.kept.is_some() && covers(&part.range, range))
    }

    fn kept_bytes(&self) -> usize {
        self.parts.iter().filter_map(|part| part.kept).sum()
    }

    fn add(&mut self, part: Part) {
        self.parts
            .retain(|old| old.kept.is_some() || !covers(&part.range, &old.range));
        self.parts.push(part);
    }
}

fn visible(range: &VersionRange, version: &VersionVector) -> bool {
    range
        .iter()
        .all(|(peer, (_, end))| version.get(peer).is_some_and(|seen| seen >= end))
}

fn covers(outer: &VersionRange, inner: &VersionRange) -> bool {
    inner.iter().all(|(peer, (start, end))| {
        outer
            .get(peer)
            .is_some_and(|(from, to)| from <= start && end <= to)
    })
}

/// Edits of one update that cannot be seen yet.
#[derive(Clone, Debug, PartialEq)]
pub struct WaitingRange {
    pub range: VersionRange,
    /// The document did not keep them, so they have to be imported again.
    pub over_limit: bool,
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

pub(crate) fn state_of(doc: &LoroDoc, slot: &WaitingSlot, range: &VersionRange) -> WaitingState {
    if visible(range, &doc.oplog_vv()) {
        WaitingState::Visible
    } else if slot.lock().keeps(range) {
        WaitingState::Kept
    } else {
        WaitingState::NotKept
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

/// Tell the user that edits `left` of `peer` wait in `doc`, whose write guard
/// the caller holds since their import.
pub(crate) fn tell(doc: &LoroDoc, peer: &str, left: &WaitingRange) {
    let slot = doc_lock::waiting_edits_of(doc);
    let waiting = slot.lock();
    let Some(Notice { bus, subject }) = &waiting.notice else {
        warn!("[sync] edits of peer {peer} wait for missing history, and no bus tells the user");
        return;
    };
    // A peer that repeats its round does not raise the same notice again.
    let stands = bus.current().iter().any(|c| {
        c.subject == *subject
            && matches!(&c.reason, ConditionKind::PeerEditsWaiting { peer: p, over_limit: o }
                if p == peer && *o == left.over_limit)
    });
    if !stands {
        bus.emit(Condition {
            subject: subject.clone(),
            reason: ConditionKind::PeerEditsWaiting {
                peer: peer.to_string(),
                over_limit: left.over_limit,
            },
        });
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
        return Ok(settle(doc, &slot, rest, Some(update.len())));
    }
    loop {
        // The fork commits what is pending; it belongs to this scope.
        doc.set_next_commit_origin(origin);
        doc.commit();
        let before = doc.oplog_vv();
        let trial = doc.fork();
        let rest = trial.import(update)?.pending;
        let fits = rest.as_ref().is_none_or(|rest| {
            let waiting = slot.lock();
            !waiting.keeps(rest) && waiting.kept_bytes() + update.len() <= MAX_WAITING_BYTES
        });
        if fits {
            let rest = doc.import_with(update, origin)?.pending;
            return Ok(settle(doc, &slot, rest, Some(update.len())));
        }
        let usable = trial.oplog_vv();
        if usable != before {
            doc.import_with(&trial.export(loro::ExportMode::updates(&before))?, origin)?;
        }
        // The usable part can release kept edits that the rest builds on.
        if doc.oplog_vv() == usable {
            return Ok(settle(doc, &slot, rest, None));
        }
    }
}

fn settle(
    doc: &LoroDoc,
    slot: &WaitingSlot,
    rest: Option<VersionRange>,
    kept: Option<usize>,
) -> ImportOutcome {
    let version = doc.oplog_vv();
    let mut waiting = slot.lock();
    waiting.drop_visible(&version);
    let Some(range) = rest.filter(|range| !visible(range, &version)) else {
        return ImportOutcome { waiting: None };
    };
    // The document keeps a repeated update twice, so each one counts.
    if kept.is_some() || !waiting.keeps(&range) {
        waiting.add(Part {
            range: range.clone(),
            kept,
        });
    }
    ImportOutcome {
        waiting: Some(WaitingRange {
            over_limit: !waiting.keeps(&range),
            range,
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
}
