//! A module of its own: the windowed gate gives each module one time limit.

use crate::editor_present_row_windowed::run_cuts;
use crate::editor_present_row_windowed::run_enter;
use crate::editor_present_row_windowed::run_keyword_into_a_typed_line;

#[test]
fn enter_cuts_the_line_when_nobody_types_for_a_menu_with_loro() {
    run_cuts("Holon-Editor-Cuts-Loro", true);
}

#[test]
fn enter_cuts_the_line_when_nobody_types_for_a_menu_without_loro() {
    run_cuts("Holon-Editor-Cuts-Sql", false);
}

#[test]
fn a_keyword_from_outside_enter_cuts_at_the_caret_with_loro() {
    run_enter("Holon-Editor-Enter-Loro", true);
}

#[test]
fn a_keyword_from_outside_enter_cuts_at_the_caret_without_loro() {
    run_enter("Holon-Editor-Enter-Sql", false);
}

#[test]
fn a_keyword_from_outside_stays_when_a_typed_line_gets_a_letter_with_loro() {
    run_keyword_into_a_typed_line("Holon-Editor-Keyword-Typed-Line-Loro", true);
}
