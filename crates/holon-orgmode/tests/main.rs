mod a_blank_at_a_texts_end_is_no_change;
#[cfg(feature = "di")]
mod a_change_in_holon_reaches_its_files_whole;
mod a_deleted_page_leaves_no_file;
mod a_file_naming_a_stored_block_makes_no_page;
mod a_lagging_page_registry_keeps_the_page_header;
mod a_registered_mount_file_takes_edits_after_boot;
mod a_retracted_page_root_keeps_the_page_header;
mod a_returned_file_keeps_its_lines;
mod a_vanished_file_asks_no_bulk_pass;
#[cfg(all(unix, feature = "crash-injection"))]
mod a_write_stages_only_where_nothing_is;
mod asset_seed_header_pass_cost;
mod delete_during_first_ingest;
mod deleted_page_is_not_rewritten_from_a_stale_page_mirror;
mod directory_companion_adoption;
mod dotted_page_title_writeback;
mod empty_file_is_not_a_document;
mod file_level_drawer_seam;
mod home_authority_ancestor_walk_cost;
mod home_authority_mount_topology;
mod idonly_title_heal;
mod incremental_org_writeback_smoke;
mod ingest_contract;
mod ingest_data_loss_guard;
mod initial_scan_cost;
mod kept_copies_stay_outside_the_vault;
mod name_chain_error_propagation;
mod one_page_never_stops_the_sync;
mod org_block_round_trip_pbt;
mod org_vault_double;
mod overruled_edit_compares_in_file_terms;
mod page_id_with_a_scheme_is_refused;
mod page_rename_retires_old_file;
mod poll_new_files_containment;
#[cfg(feature = "di")]
mod proposal_writes_do_not_amplify;
mod refused_writeback_is_disclosed;
mod reingest_task_promotion_idempotent;
mod reingest_writes_only_changed_blocks;
mod render_refusal_is_per_file;
mod round_trip_pbt;
#[cfg(feature = "di")]
mod routing_applicability;
mod share_file_base_trace;
mod shared_projection_ingest_guard;
#[cfg(unix)]
mod state_folder_in_the_vault;
#[cfg(unix)]
#[path = "../../holon-filesystem/tests/state_folder_support/mod.rs"]
mod state_folder_support;
mod sync_controller_mutation_pbt;
mod template_block_roundtrip;
mod the_seed_keeps_a_users_file;
mod vault_file_emptied_disclosure;
mod vault_path_escape;
mod writeback_compare_and_rename;
mod writeback_emits_authored_link_bytes;
mod writeback_readonly_skip;
mod written_hash_stamp_without_a_file_table;
