#![recursion_limit = "256"]

mod arc_affects_consistency;
mod authority_place_reservation;
mod backlinks_section_seed;
mod base_vault_boot_shows_home;
mod boundary_behavior_correspondence;
mod catalog_totality;
mod cell_leg_delta_delivery;
mod clock_out_of_range_boots_degraded;
mod clock_seed_failure_boots_degraded;
mod computed_persisted_boot_column;
mod core_schema_failure_boots_degraded;
mod dangling_config_link_boots_degraded;
mod database_format_check_at_boot;
mod database_open_disclosure;
mod deleted_vault_profile_releases_its_claim;
mod doc_membership_page_boundary_below_root;
mod edge_field_duplicate_targets;
mod file_row_document_id;
mod file_sync_text_merge_keeps_deletes;
mod fresh_db_boot_seed_smoke;
mod guard_resolve_fails_loud_in_the_app;
mod home_profile_lookup_latency;
mod in_memory_secret_backend_boot;
mod ingest_refusals_group_by_format;
mod integration_open_default_view_op;
mod integration_set_field_op;
mod integration_state_projection;
mod integration_toggle_round_trip;
mod integrations_section_seed;
mod integrations_settings_vm;
mod introduced_connection_disclosure_reaches_the_mirror;
mod introduced_connection_row_disclosure;
mod introduced_connection_secret_field;
mod invalid_connection_config_boots_degraded;
mod irreversible_share_ops_record_history;
mod is_program_net_agrees_with_the_profile;
mod isolated_boot;
#[cfg(feature = "crash-injection")]
mod kill_session_stops_every_writer;
mod loro_document_manager_page_position;
mod loro_seam_edge_fields;
mod loro_ui_row_matches_sql_row;
mod loro_write_origins;
mod malformed_type_profile_boots_degraded;
mod marks_span_precondition;
mod move_block_to_root;
mod move_guard_no_turso;
mod move_guard_policy;
mod org_store_org_round_trip;
mod page_slot_completes_a_placeholder;
mod param_entry_catalog;
mod platform_capabilities_disclosure;
mod quick_open_search_at_vault_scale;
mod quit_after_a_failed_task;
mod quit_saves_before_it_looks_for_owners;
mod real_db_shape_dryrun;
#[cfg(all(unix, feature = "crash-injection"))]
mod real_new_start_reads_the_open_write;
mod rebuild_views_discloses_while_it_runs;
mod refused_profile_boots_degraded;
mod rehome_entity_op;
mod root_slot_pending_while_seeding;
mod runtime_type_survives_restart;
mod search_deep_script_query_does_not_overflow;
mod search_union_all_latency;
mod seed_copy_on_write;
mod session_close_frees_the_store;
mod session_shutdown_orphan_teeth;
mod session_shutdown_stops_watchers;
mod settings_ics_calendar_url_credential;
mod settings_shopping_list_url_credential;
mod settings_without_secret_store;
mod shared_page_file_goes_on_one_of_two_devices;
mod sharing_requires_crdt;
mod shopping_pull_mock;
mod shutdown_writes_back_every_edit;
mod sidecar_type_admission;
mod slashmenu_correspondence;
mod sort_key_has_no_default;
mod sqlonly_database_survives_function_set_change;
mod stale_type_table_boots;
mod text_undo_manager;
mod turso_block_round_trip_pbt;
mod type_admission_boot_sweep;
mod type_admission_cve;
mod undo_does_not_survive_a_restart;
mod undo_precondition_id_scheme;
mod vault_file_delete_after_ingest;
mod vault_home_type_profile;
mod vault_lock;

#[path = "../../holon-turso/tests/actor_end.rs"]
mod actor_end;

mod session_shutdown {
    pub mod harness;
}
