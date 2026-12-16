//! Cold-boot, restart, and boot-time ingest regressions.
//!
//! Seven members install a `tracing_subscriber::fmt()` subscriber of their own
//! (`init_tracing`), which claims the process-global default. That is why no
//! `SpanCollector`-based test may join this suite — see `span_capture_suite`.

mod boot_projector_gated_on_scan;
mod boot_scan_bad_file_survives;
mod boot_seed_outcome;
mod boot_step_fault_degrades;
mod cold_boot_share_disclosure;
mod device_key_entry_boot;
mod failed_ingest_disclosed_across_restarts;
mod forward_edge_ingest_regression;
mod idonly_folder_companion_identity_collision;
mod journals_restart_survival;
mod junction_survives_reboot_repro;
mod marks_lengthening_batch_no_quarantine;
mod mcp_mirrored_entity_write_authority;
mod pairing_deferred_reimport_boots;
mod phantom_loro_exists_repro;
mod refused_file_keeps_its_text;
mod share_boot_fixtures;
mod share_mount_boot_writeback;
mod share_mount_row_tree;
mod stop_writes_late_delivered_edits;
mod watch_context_boot_purge;
mod wiki_link_ingest_marks_junction;
