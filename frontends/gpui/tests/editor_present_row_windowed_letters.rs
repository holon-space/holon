//! A module of its own: the windowed gate gives each module one time limit.

use crate::editor_present_row_windowed::run_places;

#[test]
fn a_letter_changes_where_the_caret_stands_with_loro() {
    run_places("Holon-Editor-Letters-Loro", true, false);
}

#[test]
fn a_letter_changes_where_the_caret_stands_without_loro() {
    run_places("Holon-Editor-Letters-Sql", false, false);
}
