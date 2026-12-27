//! The core on a simulated vault, store and clock.
//!
//! The drawn tests `files_random_steps_*` and
//! `files_a_start_without_a_change_is_silent_*` stay on.
//! `tests/known_red_cases.tsv` lists their red cases that have a card, and its
//! head tells the rules. Each other red case fails the test, and so does a
//! listed case that is green now. These tests print the list as `RED LINE`
//! lines, in which `\t` stands for a tab.
mod build_checks;
mod world;
