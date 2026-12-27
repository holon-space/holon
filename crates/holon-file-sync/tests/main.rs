//! The core on a simulated vault, store and clock.
//!
//! A test with `#[ignore = "known red: <title of its card>"]` is red because of
//! an accepted fault. Who changes this crate or its ports runs these tests
//! before and after the change, and compares their names and red texts with
//! main; `tests/known_reds.tsv` lists both. A green one loses its mark, a new
//! red gets a repair or a card. The filter leaves out the tests that only
//! measure:
//!
//! ```text
//! cargo nextest run -p holon-file-sync --no-fail-fast --run-ignored only -E \
//!   'not test(/(harvest_of_all_causes|count_of_the_pairs_in_a_ring|decided_fast|shapes_of_one_more_copy|one_decision_for_a_long_page|counts_of_guards|longest_lines|the_cost_of_1000_records_that_wait|costs_of_the_lines)$/)'
//! ```
//!
//! The drawn tests `files_random_steps_*` and
//! `files_a_start_without_a_change_is_silent_*` stay on.
//! `tests/known_red_cases.tsv` lists their red cases that have a card, and its
//! head tells the rules. Each other red case fails the test, and so does a
//! listed case that is green now. These tests print the list as `RED LINE`
//! lines, in which `\t` stands for a tab.
mod build_checks;
mod world;
