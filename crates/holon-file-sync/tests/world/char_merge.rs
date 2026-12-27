//! Used by the world and, as a path module, by the tests of `src/lines.rs`.

use super::Merge;
use super::MergeEnd;

/// Three-way merge by characters, with the result of the real one: at one
/// place the insert of the store stands before the one of the file.
pub struct CharMerge;

/// The real one stops at a limit of work. This one is low, so that a line
/// with some words more reaches it.
const LONGEST: usize = 24;

impl Merge for CharMerge {
    fn merge(&self, base: &str, file: &str, store: &str) -> MergeEnd {
        assert!(
            base != file && base != store && file != store,
            "a merge without two edits: {base:?}, {file:?}, {store:?}"
        );
        let base: Vec<char> = base.chars().collect();
        let (file, store): (Vec<char>, Vec<char>) =
            (file.chars().collect(), store.chars().collect());
        if file.len().max(store.len()) > LONGEST {
            return MergeEnd::TooLarge;
        }
        let of_store = Edit::between(&base, &store);
        let of_file = planted_faults::fault!(
            "holon-file-sync::world-merge-gives-one-side",
            Edit::between(&base, &file),
            Edit::between(&base, &base)
        );
        let mut out = String::new();
        for gap in 0..=base.len() {
            out.extend(&of_store.inserts[gap]);
            out.extend(&of_file.inserts[gap]);
            if gap < base.len() && of_store.keeps[gap] && of_file.keeps[gap] {
                out.push(base[gap]);
            }
        }
        MergeEnd::Merged(out)
    }
}

/// What one side did to the base.
pub struct Edit<T> {
    /// The new text before each part of the base, and at its end.
    pub inserts: Vec<Vec<T>>,
    pub keeps: Vec<bool>,
}

impl<T: Copy + Eq + std::hash::Hash + Ord> Edit<T> {
    pub fn between(base: &[T], side: &[T]) -> Self {
        let mut edit = Self {
            inserts: vec![Vec::new(); base.len() + 1],
            keeps: vec![true; base.len()],
        };
        let mut hook = similar::algorithms::Capture::new();
        similar::algorithms::myers::diff(&mut hook, base, 0..base.len(), side, 0..side.len())
            .expect("the hook has no errors");
        // Changes without a kept character between them are one change: all its
        // new text stands before all that it deletes.
        let mut start = None;
        for op in hook.into_ops() {
            let (tag, old, new) = op.as_tag_tuple();
            if tag == similar::DiffTag::Equal {
                start = None;
                continue;
            }
            let start = *start.get_or_insert(old.start);
            edit.inserts[start].extend(&side[new]);
            edit.keeps[old].fill(false);
        }
        edit
    }
}
