//! Counts what a property test drew, so that a run which never reached a
//! required situation fails.

use std::cell::RefCell;
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Tally(RefCell<BTreeMap<&'static str, usize>>);

impl Tally {
    pub fn bump(&self, draw: &'static str) {
        *self.0.borrow_mut().entry(draw).or_insert(0) += 1;
    }

    /// Prints the count of each `required` draw and panics if one is zero.
    pub fn assert_drawn(&self, required: &[&'static str]) {
        let counts = self.0.borrow();
        let count = |draw| counts.get(draw).copied().unwrap_or(0);
        for draw in counts.keys() {
            assert!(
                required.contains(draw),
                "{draw:?} is counted but not required"
            );
        }
        for draw in required {
            println!("{:>7}  {draw}", count(draw));
        }
        let missing: Vec<_> = required.iter().filter(|d| count(d) == 0).collect();
        assert!(missing.is_empty(), "never drawn: {missing:?}");
    }
}
