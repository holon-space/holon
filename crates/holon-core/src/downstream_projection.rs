//! `DownstreamProjection` — the convergent feed from the consolidator to a
//! sink.
//!
//! In the target block-sync architecture, source-peers (org, markdown, UI)
//! send *intents* up to the leading merge component (Loro when present), and
//! the consolidator publishes its merged state *down* to sinks (Turso/SQL,
//! org, markdown). This trait is the pull edge of that downstream feed: a
//! caller can ask the consolidator to project its accumulated changes to the
//! SQL sink synchronously.
//!
//! It exists because, during the initial org scan, the continuously-running
//! downstream projector (`LoroSyncController::on_loro_changed`) is not
//! subscribed yet (the controller starts post-scan). The org reconciler sends
//! create/relocate intents into Loro and then `flush()`es so the `block_raw`
//! rows are written by the *one* legitimate sink-writer (the projection),
//! never by the source-peer itself.

use async_trait::async_trait;

use crate::traits::Result;

/// What one projection pass achieved.
///
/// A pass that WITHHELD ops did not converge the sink. The projection's
/// FK-grounding gates deliberately drop ops whose parent row would not exist at
/// COMMIT — emitting them would roll the whole batch back — but the dropped
/// change is still owed to SQL, and only another pass can pay it. `Ok(())`
/// cannot express that, and a caller that reads `Ok` as "the rows are written"
/// is then wrong without any error to show for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionPass {
    /// Every op the diff produced reached the sink.
    Converged,
    /// `withheld` op(s) were dropped as FK-ungrounded. The sink is behind the
    /// consolidator until a later pass re-emits them against a grounded base.
    Incomplete { withheld: usize },
    /// Every op reached the sink, but the walked snapshot had a live node
    /// without readable meta, so the read model was not refreshed and the
    /// pass's commits stay unfed until a pass walks a settled snapshot.
    Unsettled,
}

impl ProjectionPass {
    /// What an [`Unsettled`](Self::Unsettled) pass left undone, for a log line
    /// or a banner.
    pub const UNSETTLED_REASON: &'static str =
        "a live Loro node has no readable meta, so the read model was not refreshed";

    /// The op count this pass still owes the sink; zero when it converged.
    pub fn withheld(self) -> usize {
        match self {
            Self::Converged | Self::Unsettled => 0,
            Self::Incomplete { withheld } => withheld,
        }
    }
}

/// Holds the passes of a [`DownstreamProjection`] while it lives. It is not
/// `Send`, so a task that has to be `Send` cannot wait for anything, such as
/// the network, while it holds the passes: that does not compile.
pub type PassHold<'a> = Box<dyn std::fmt::Debug + 'a>;

/// Pull edge of the consolidator → sink convergent feed.
#[async_trait]
pub trait DownstreamProjection: Send + Sync {
    /// Project the consolidator's changes since its last watermark to the SQL
    /// sink, synchronously. Idempotent: a no-op when the watermark already
    /// matches the current consolidator state.
    ///
    /// Returns what the pass achieved. A caller whose own contract is "the
    /// rows are written when this returns" must re-drive or fail on
    /// [`ProjectionPass::Incomplete`] — it is not an error, but it is not
    /// success either.
    async fn flush(&self) -> Result<ProjectionPass>;

    /// No pass runs until the answer is dropped, and the first pass after it
    /// compares every row the sink holds, not only the changes. For a caller
    /// that moves blocks into the consolidator whose rows another writer wrote:
    /// a pass over the changes creates such a row again, and the sink refuses
    /// that when the row has another title.
    async fn hold_passes(&self) -> PassHold<'_>;

    /// Raise the projection's degraded banner with `why` as its reason, for a
    /// caller that stops re-driving a pass it can still proceed past. The
    /// projection's next converged pass clears it.
    fn disclose_degraded(&self, why: String);

    /// Whether the sink already reflects consolidator changes the
    /// consolidator's loaded state does not hold: it was reloaded from a
    /// snapshot older than the sink. The sink and the per-file content hashes
    /// then prove nothing about what the consolidator holds.
    async fn consolidator_behind_sink(&self) -> Result<bool>;
}
