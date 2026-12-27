//! Tests that read back ERROR events and background-worker panics through
//! `test_tracing::SpanCollector`.
//!
//! `SpanCollector::global()` installs the process-global subscriber carrying
//! `ErrorCaptureLayer` and PANICS if anything else claimed the global default
//! first. So no member of this suite may install a subscriber of its own, and
//! no test that installs one (see `boot_suite`) may move in here. What the
//! collector CAPTURES is per-`TestScope`, not global, so these tests still run
//! in parallel in one process.

mod a_page_keeps_its_blocks_and_its_own_lines;
mod cell_edit_trace;
mod declared_column_parity;
mod harness_probe_reads_outside_budget;
mod host_page_with_inline_subpages_ingest;
mod interaction_sequence_trace;
mod interaction_trace_connectivity;
mod key_event_trace;
mod late_page_file;
mod ordinary_uses;
mod periodic_reads_outside_budget;
mod region_writeback_loss;
mod render_requirement_manifest;
mod split_doc_root_idless_duplicates;
mod statement_window_membership;
mod substrate_corruption_faults;
