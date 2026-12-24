#![recursion_limit = "256"]

mod batch_rollback_guard;
mod block_source_boundaries;
mod compacted_peer_receives_concurrent_edits;
#[cfg(unix)]
mod device_key_account_pbt;
mod field_write_cost;
mod incremental_reader_agrees_pbt;
mod layout_create_idempotence;
mod layout_migration;
mod pairing_boot_degraded;
mod pairing_refuses_trimmed_owner;
mod persisted_read_is_consistent;
mod projected_blocks_commits_nothing;
mod shape_gate_cost;
mod slot_loro_mechanics;
mod snapshot_write_is_durable;
mod stable_id_duplicates_resolve_alike;
mod stable_id_index_cost;
mod stable_id_index_create_cost;
mod stable_id_index_pbt;
mod text_undo_contract;
mod transient_text_merge_pbt;
mod typed_entity_block_projection;
mod typed_entity_convergence_pbt;
mod typed_entity_purge_recreate;
mod typed_entity_read_scale;
mod typed_entity_replace_scope_equivalence;
mod typed_entity_scale;
mod typed_entity_shape;
mod typed_reads_register_no_root;
mod undo_history_trim_probe;
mod unreached_pairing_parts;
mod update_log_cost;
mod update_log_recovery;
mod with_write_is_isolation_not_rollback;
mod write_below_deleted_page;
