//! The fixed cases of names that a disk compares in its own way.

use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Stats;
use super::*;

/// 260 bytes, in 130 letters.
pub const TOO_LONG: &str = "\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}";

/// No disk takes the name of this title.
pub fn takes_no_disk(title: &str) -> bool {
    crate::world::disk::is_too_long(&format!("{}.outline", ledger::file_name(title)))
}

fn run(cases: impl IntoIterator<Item = Vec<Step>>, orders: usize) -> Stats {
    let mut stats = Stats::default();
    for steps in cases {
        for org in [false, true] {
            stats.case(&Case {
                org,
                merges: true,
                orders: (ORDERS.iter().take(orders))
                    .map(|order| order.to_vec())
                    .collect(),
                steps: steps.clone(),
            });
        }
    }
    stats.report();
    let idle: Vec<_> = (stats.done.keys())
        .filter(|k| k.ends_with("nothing"))
        .collect();
    assert!(idle.is_empty(), "{idle:?}");
    stats
}

/// No disk takes the name: the file keeps its own.
#[test]
fn files_a_title_that_makes_a_name_no_disk_takes_or_shows() {
    run(
        [
            vec![Name("p1", TOO_LONG)],
            vec![Name("p1", TOO_LONG), Rest, Holon("p1", Op::Append, 0)],
            vec![Name("p1", TOO_LONG), Rest, Edit("a.outline", Op::Append, 0)],
            vec![Name("p1", TOO_LONG), Rest, Name("p1", "d")],
            vec![Name("p1", TOO_LONG), Rest, Crash(0)],
        ],
        ORDERS.len(),
    );
}

/// No file can be made for a new page of this title.
#[test]
fn files_a_new_page_with_a_name_no_disk_takes_or_shows() {
    run(
        [TOO_LONG].map(|title| vec![NewPage(title), Rest, Crash(0)]),
        ORDERS.len(),
    );
}
