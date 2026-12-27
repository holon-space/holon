//! Cold-boot, restart, and boot-time ingest regressions.
//!
//! Seven members install a `tracing_subscriber::fmt()` subscriber of their own
//! (`init_tracing`), which claims the process-global default. That is why no
//! `SpanCollector`-based test may join this suite — see `span_capture_suite`.

mod a_copy_only_for_text_that_only_holon_has;
mod a_file_moved_outside_loses_no_text;
mod a_file_on_the_recorded_path_is_the_pages;
mod a_file_that_is_not_taken_in_keeps_no_layout_away;
mod a_held_page_merges_like_a_free_one;
mod a_page_keeps_its_file_without_its_id_line;
mod a_pages_file_follows_its_page;
mod an_edit_during_an_everyday_start_shows_at_once;
mod an_edit_of_a_shared_block_in_its_file_arrives;
mod an_older_layout_gets_no_file;
mod boot_projector_gated_on_scan;
mod boot_scan_bad_file_survives;
mod boot_seed_outcome;
mod boot_step_fault_degrades;
mod closed_store;
mod cold_boot_share_disclosure;
mod device_key_entry_boot;
mod failed_ingest_disclosed_across_restarts;
mod forward_edge_ingest_regression;
mod idonly_folder_companion_identity_collision;
mod journals_restart_survival;
mod junction_survives_reboot_repro;
pub(crate) mod kept_copies;
mod marks_lengthening_batch_no_quarantine;
mod mcp_mirrored_entity_write_authority;
mod new_file_under_a_moved_pages_name;
mod pairing_deferred_reimport_boots;
mod phantom_loro_exists_repro;
mod refused_file_keeps_its_text;
mod several_files_with_one_pages_name;
mod share_boot_fixtures;
mod share_mount_boot_writeback;
mod share_mount_row_tree;
mod stop_writes_late_delivered_edits;
mod todays_file_while_holon_runs;
mod two_files_with_one_page_id;
mod watch_context_boot_purge;
mod wiki_link_ingest_marks_junction;
