//! The text merge of the core on a transient Loro text.

use holon_file_sync::format::Merge;
use holon_file_sync::format::MergeEnd;
use holon_filesystem::TextMergeOutcome;
use holon_filesystem::ThreeWayTextMerge;
use holon_loro::TransientLoroTextMerge;

/// Needs no Loro document, so each storage mode has it. New text of both sides
/// at one place: the one of the store stands first.
pub struct TextMerge(TransientLoroTextMerge);

impl Default for TextMerge {
    fn default() -> Self {
        Self(TransientLoroTextMerge::default().without_conflicts())
    }
}

impl Merge for TextMerge {
    fn merge(&self, base: &str, file: &str, store: &str) -> MergeEnd {
        let (file, store) = planted_faults::fault!(
            "holon-file-sync-ports::merged-text-of-the-file-stands-first",
            (file, store),
            (store, file)
        );
        let merged = self
            .0
            .merge_text(base, file, store)
            .expect("a merge in memory fails only by a fault of the merge");
        match merged {
            TextMergeOutcome::Merged(text) => MergeEnd::Merged(text),
            TextMergeOutcome::TooLarge => MergeEnd::TooLarge,
            TextMergeOutcome::Conflict => unreachable!("the rule for conflicts is off"),
        }
    }
}
