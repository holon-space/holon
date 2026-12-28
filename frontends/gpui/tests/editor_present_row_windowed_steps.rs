//! A module of its own: the windowed gate gives each module one time limit.

use crate::editor_present_row_windowed::run_places;

#[test]
fn a_step_acts_at_the_letter_the_caret_stands_at_with_loro() {
    run_places("Holon-Editor-Lines-Loro", true, true);
}

#[test]
fn a_step_acts_at_the_letter_the_caret_stands_at_without_loro() {
    run_places("Holon-Editor-Lines-Sql", false, true);
}
