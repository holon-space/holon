//! Imports that say which edits cannot be seen yet.
//!
//! Loro accepts an update whose edits build on history the document lacks: it
//! keeps them in memory and shows them once the history arrives. They are in
//! no export, so a restart loses them. This module keeps the account of them
//! per document, and bounds what a peer can make the document keep.

use std::sync::Arc;

use anyhow::Result;
use loro::LoroDoc;
use loro::VersionRange;
use loro::VersionVector;
use parking_lot::Mutex;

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

/// The edits one document received and cannot show.
#[derive(Default)]
pub(crate) struct WaitingEdits {
    parts: Vec<Part>,
}

impl WaitingEdits {
    fn drop_visible(&mut self, version: &VersionVector) {
        self.parts.retain(|part| !visible(&part.range, version));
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

pub(crate) fn any_waits(doc: &LoroDoc, slot: &WaitingSlot) -> bool {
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
