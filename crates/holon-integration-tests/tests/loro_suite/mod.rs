//! Loro CRDT store: projection, persistence, restart, and sync-controller
//! tests.

mod loro_block_type_invalid_values;
mod loro_block_type_on_a_legacy_schema;
mod loro_block_type_reaches_sql;
mod loro_create_persists_prod_session;
mod loro_delete_races_file_edit;
mod loro_engine_versions_equal_the_authority;
mod loro_keystroke_footprint;
mod loro_kind_fidelity_through_projection;
mod loro_live_entity_wiring;
mod loro_memory_holds_the_vault;
mod loro_memory_start_app;
mod loro_minted_stamps_are_fed_at_settle;
mod loro_projection_atomic_advance;
mod loro_projection_rows_follow_both_docs;
mod loro_projection_settle;
mod loro_projection_share_rows;
mod loro_projection_unarmed_delete;
mod loro_projection_withheld_delete;
mod loro_read_model_publish_ordering_and_disclosure;
mod loro_restart_unseeded_vault;
mod loro_root_deliveries_are_guarded;
mod loro_sibling_tie_rule;
mod loro_snapshot_durability;
mod loro_sync_controller_pbt;
mod loro_typed_writer_census;
mod loro_typing_on_two_devices;
mod loro_unseeded_vault_split;
mod loro_writes_on_unheld_blocks;
mod projection_harness;
mod read_model_second_writer_census;
mod stored_block_column_shapes;
mod template_instantiation_stored_columns;
mod undo_of_typing_restores_every_step;

use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

/// The runner of the drawn part number `part` of a test: with a fixed seed too,
/// every part draws cases of its own.
fn part_runner(config: Config, part: usize) -> TestRunner {
    let mut runner = TestRunner::new(config);
    for _ in 0..part {
        runner.new_rng();
    }
    runner
}
