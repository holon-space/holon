//! Keeps a value per slot across frames while the slot's key stays equal, so a
//! frame that changes nothing computes nothing.

use std::collections::HashMap;
use std::hash::Hash;

/// Per-slot memo over frames. A slot that no lookup touches for one whole
/// frame is dropped.
pub struct FrameMemo<S, K, V> {
    previous: HashMap<S, (K, V)>,
    current: HashMap<S, (K, V)>,
    computed: u64,
}

impl<S, K, V> Default for FrameMemo<S, K, V> {
    fn default() -> Self {
        Self {
            previous: HashMap::new(),
            current: HashMap::new(),
            computed: 0,
        }
    }
}

impl<S: Hash + Eq + Clone, K: PartialEq, V: Clone> FrameMemo<S, K, V> {
    pub fn begin_frame(&mut self) {
        self.previous = std::mem::take(&mut self.current);
    }

    /// The value for `slot`, computed by `compute` only when `key` differs
    /// from the key the slot was last computed for.
    pub fn get(&mut self, slot: &S, key: K, compute: impl FnOnce() -> V) -> V {
        let kept = match self.current.remove(slot) {
            Some(entry) => Some(entry),
            None => self.previous.remove(slot),
        };
        let value = match kept {
            Some((kept_key, value)) if kept_key == key => value,
            _ => {
                self.computed += 1;
                compute()
            }
        };
        self.current.insert(slot.clone(), (key, value.clone()));
        value
    }

    /// Drops every kept value, so each slot computes again on its next lookup.
    pub fn forget(&mut self) {
        self.previous.clear();
        self.current.clear();
    }

    /// How many times `get` ran `compute` since the memo was created.
    pub fn computed(&self) -> u64 {
        self.computed
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::FrameMemo;

    type Frame = Vec<(u8, u8)>;

    fn frames() -> impl Strategy<Value = Vec<Frame>> {
        prop::collection::vec(prop::collection::vec((0u8..5, 0u8..3), 0..8), 1..10)
    }

    /// Replays `frames` against a memo whose value names the key it was
    /// computed for, and against a model that remembers the last key per slot
    /// and forgets a slot after a frame without a lookup.
    fn check(frames: &[Frame]) -> Result<(), TestCaseError> {
        let mut memo: FrameMemo<u8, u8, u8> = FrameMemo::default();
        let mut last: HashMap<u8, u8> = HashMap::new();
        let mut expected_computed = 0u64;
        for frame in frames {
            memo.begin_frame();
            let mut seen: HashMap<u8, u8> = HashMap::new();
            for &(slot, key) in frame {
                let known = seen.get(&slot).or_else(|| last.get(&slot));
                if known != Some(&key) {
                    expected_computed += 1;
                }
                seen.insert(slot, key);
                let value = memo.get(&slot, key, || key);
                prop_assert_eq!(value, key, "slot {} served a value of another key", slot);
            }
            last = seen;
            prop_assert_eq!(
                memo.computed(),
                expected_computed,
                "frames so far: {:?}",
                frames
            );
        }
        Ok(())
    }

    /// Fixed cases, run through the same check before the drawn ones: a page
    /// of many live blocks whose second, unchanged frame computes nothing; one
    /// slot looked up twice in a frame.
    #[test]
    fn fixed_cases() {
        let page: Frame = (0..120u8).map(|slot| (slot, 0)).collect();
        check(&[page.clone(), page]).unwrap();
        check(&[vec![(0, 0), (0, 0)]]).unwrap();
    }

    proptest! {
        #[test]
        fn computes_exactly_when_the_slot_key_changed(frames in frames()) {
            check(&frames)?;
        }
    }
}
