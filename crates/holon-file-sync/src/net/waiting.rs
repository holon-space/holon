//! The texts that a read found and that wait for their take-in, by file, with
//! the files whose row can be another one now.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Deref;

use super::TextRead;
use crate::types::FileKey;

/// Reading goes through the map. Each change of a text goes through a method
/// that marks its file, so [`super::FileSync::texts_read_rows`] looks only at
/// the marked ones.
#[derive(Clone, Default)]
pub(super) struct TextsRead {
    by_file: BTreeMap<FileKey, Vec<TextRead>>,
    changed: BTreeSet<FileKey>,
}

impl Deref for TextsRead {
    type Target = BTreeMap<FileKey, Vec<TextRead>>;

    fn deref(&self) -> &Self::Target {
        &self.by_file
    }
}

impl TextsRead {
    /// Something else that the row of the file is made from changed.
    pub(super) fn mark(&mut self, file: &FileKey) {
        if self.by_file.contains_key(file) {
            self.changed.insert(file.clone());
        }
    }

    pub(super) fn take_changed(&mut self) -> BTreeSet<FileKey> {
        std::mem::take(&mut self.changed)
    }

    fn mark_texts(&mut self, file: &FileKey) {
        planted_faults::fault!(
            "holon-file-sync::the-row-of-a-file-stays-when-its-waiting-texts-change",
            self.mark(file),
            ()
        );
    }

    pub(super) fn get_mut(&mut self, file: &FileKey) -> Option<&mut Vec<TextRead>> {
        self.mark_texts(file);
        self.by_file.get_mut(file)
    }

    pub(super) fn of(&mut self, file: &FileKey) -> &mut Vec<TextRead> {
        self.by_file.entry(file.clone()).or_default();
        self.mark_texts(file);
        self.by_file.get_mut(file).expect("made above")
    }

    /// Marks only the files where a text went or is `over` now: `change` adds
    /// no text, and the row is made from nothing else that it can change.
    pub(super) fn each(&mut self, mut change: impl FnMut(&FileKey, &mut Vec<TextRead>)) {
        let state =
            |texts: &[TextRead]| (texts.len(), texts.iter().filter(|read| read.over).count());
        let mut changed = Vec::new();
        for (file, texts) in &mut self.by_file {
            let before = state(texts);
            change(file, texts);
            if state(texts) != before {
                changed.push(file.clone());
            }
        }
        for file in changed {
            self.mark_texts(&file);
        }
    }

    /// Without a mark: only for the walk that makes the row of the file next.
    pub(super) fn retain_in(&mut self, file: &FileKey, stays: impl FnMut(&TextRead) -> bool) {
        if let Some(texts) = self.by_file.get_mut(file) {
            texts.retain(stays);
        }
    }

    pub(super) fn drop_empty(&mut self, files: &BTreeSet<FileKey>) {
        for file in files {
            if self.by_file.get(file).is_some_and(Vec::is_empty) {
                self.by_file.remove(file);
            }
        }
    }
}
