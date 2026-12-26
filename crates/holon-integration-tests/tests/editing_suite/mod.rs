//! Block editing operations: split, merge, undo/redo, task-state cycling.

mod cycle_task_state_cold_boot_reingest;
mod drawer_id_write_boundary;
mod drawer_key_write_boundary;
mod editor_pure_pbt;
mod empty_question_loro_arm;
mod merge_blocks_pbt;
mod multiline_property_write_boundary;
mod outside_write_while_keys_wait;
mod redo_of_a_split_on_two_devices;
mod schedule_boundary_observables;
mod split_block_content_pbt;
mod split_undo_redo_reconcile;
mod undo_cycle_task_state_coverage;
mod undo_prod_session_wiring;
pub(crate) mod undo_takes_back_own_step;
