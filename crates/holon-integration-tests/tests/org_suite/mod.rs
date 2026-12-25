//! Org parse / render / write-back and vault-ingest tests.

mod a_copied_block_below_another_heading;
mod a_series_of_outside_saves_arrives;
mod bidirectional_sync;
mod conflict_copy_on_adoption;
mod convert_block_to_page_inherits_the_source_ring;
mod convert_block_to_page_materializes_child_file;
mod copied_heading_children_keep_their_rows;
mod doc_id_writeback_stability;
mod idless_external_reedit_dup;
mod journals_folder_is_the_seeded_page;
mod journals_seed_file_collision;
mod local_vault_fidelity;
mod logseq_org_vault_ingest;
mod multiline_serializer_test;
mod nested_vault_copy_dup_slug;
mod org_roundtrip_pbt;
mod org_serializer_prod_content_parity;
mod outside_edit_keeps_unsaved_edit;
mod probe_link_marks_roundtrip;
mod reparent_clears_removed_values;
mod settle_reaches_write_targets;
mod turn_into_page_keeps_the_page;
mod writeback_stale_cross_doc_prune;
