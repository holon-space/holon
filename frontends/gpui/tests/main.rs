#![recursion_limit = "256"]

#[path = "support/counting_alloc.rs"]
mod counting_alloc;
mod pbt_harness;
mod support;
mod test_init;
#[path = "support/watchdog.rs"]
mod watchdog;
mod watchdog_probe;

/// Arms the hang watchdog before libtest runs this process's one test.
#[ctor::ctor]
fn arm_hang_watchdog() {
    watchdog::arm();
}

mod accordion_bounded_pbt;
mod accordion_hides_when_empty_windowed;
mod accordion_layout_spike;
mod accordion_real_mount_windowed;
mod accordion_sizes_to_content_windowed;
mod action_bar_windowed;
mod android_soft_return_contract;
mod answer_form_windowed;
mod arrow_nav_windowed;
mod arrow_nav_windowed_pbt;
mod banner_conditions_draw_as_toasts_windowed;
mod block_focus_keeps_outline_windowed;
mod breadcrumb_resolves_from_view_root_windowed;
mod builder_panic_paints_error_node_windowed;
#[cfg(feature = "pbt")]
mod chrome_one_row_windowed;
mod cmd_enter_chord_dispatch;
mod collection_gap_windowed;
mod condition_bus_container;
mod degraded_bus_bridge_windowed;
mod deliver_block_content_windowed_pbt;
mod drawn_sibling_order_windowed;
mod editor_ime_commit_sequence;
mod editor_ime_deferred_replay;
mod editor_present_row_windowed;
mod editor_present_row_windowed_enter;
mod editor_present_row_windowed_letters;
mod editor_present_row_windowed_steps;
mod editor_task_keyword_promotion;
mod editor_trailing_space_echo;
mod element_builder_panic_paints_error_windowed;
mod empty_block_hint_windowed;
mod empty_line_ends_the_page_windowed;
mod foreground_wake_order;
mod gpui_compose_sut_windowed;
mod gpui_composed_windowed_loop;
mod gpui_journals_logseq_look;
mod gpui_journals_viewport;
mod gpui_rebind_reset_smoke;
mod gpui_window_slice;
mod inert_integration_disclosure_windowed;
mod input_box_windowed;
mod integration_sync_failing_row_windowed;
mod integrations_row_narrow_window_windowed;
mod integrations_sidebar_rows_windowed;
mod key_after_first_letter_windowed;
mod keys_on_a_new_page_windowed;
mod layers_keep_the_page_windowed;
mod layout_editor;
mod layout_insta;
mod layout_matrix;
mod layout_scroll;
mod layout_smoke;
mod left_sidebar_scroll;
#[cfg(feature = "pbt")]
mod list_keeps_its_place_windowed_pbt;
mod list_max_scroll_reaches_tail;
mod list_scroll_spike;
mod live_block_id_windowed;
mod live_promotion_windowed;
mod live_query_context_id_windowed;
#[cfg(feature = "pbt")]
mod long_page_opens_at_its_start_windowed;
mod main_outline_virtualized_pbt;
mod main_panel_scroll;
mod mcp_debug_services_wiring;
mod mcp_scroll_fail_loud;
mod mcp_scroll_wheel_accordion;
mod mcp_scroll_wheel_eager_panel;
mod mcp_write_repaints_windowed;
mod moved_query_in_a_drawer_windowed;
mod named_source_rows_windowed;
mod nested_band_height_spike;
mod nested_page_chevron_gate;
#[cfg(feature = "pbt")]
mod nested_page_real_engine;
mod outside_edit_paints_windowed;
mod overlay_sidebar_dismisses_windowed;
mod page_stays_when_the_view_changes_windowed;
mod pairing_conflict_badge_windowed;
mod pairing_copy_line_windowed;
mod pairing_deferred_reimport_windowed;
mod pairing_entry_windowed;
mod pairing_ready_copy_windowed;
mod pairing_toast_fits_the_window_windowed;
mod panel_scroll_spike;
mod panic_records_seen_after_a_drawn_frame_windowed;
mod phone_width_outline_windowed;
mod plain_path_scroll;
mod popup_row_click_windowed;
mod quick_open_returns_focus_windowed;
mod quick_open_selected_row_contrast_windowed;
mod redo_draws_in_the_focused_row;
mod refusal_toasts_reach_the_user_windowed;
mod reload_keeps_focus_windowed_pbt;
mod render_spec_row_id_windowed;
mod row_id_boundary_windowed;
mod row_notice_windowed;
mod running_session_slot_pbt;
mod screenshot_readback_windowed;
mod secrets_in_memory_banner_windowed;
mod seeded_accordion_panel_smoke;
mod seeded_sidebar_live_query_height;
mod settings_integration_toggle_latency_windowed;
mod settings_integrations_last_row_toggle_windowed;
mod settings_integrations_ops_windowed;
mod settings_integrations_row_op_alignment_windowed;
mod settings_integrations_setfield_popup_windowed;
mod settings_integrations_table_fits_windowed;
mod settings_integrations_table_windowed;
mod settings_introduced_connection_disclosure_windowed;
mod settings_introduced_row_fits_windowed;
mod settings_seeded_secret_windowed;
mod settings_setup_column_wraps_windowed;
mod settings_stored_secret_windowed;
mod settings_unreadable_secret_store_windowed;
mod settle_waits_for_condition_bridge_windowed;
#[cfg(feature = "pbt")]
mod settle_waits_for_late_row_bridge;
mod settle_waits_for_one_shot_dispatches_windowed;
mod settle_window_fixed_point;
mod sidebar_disclosure_affordance;
mod sidebar_draws_what_changed_windowed;
mod sidebar_scroll_reaches_bottom;
mod sim_driver_waits_windowed;
mod slash_command_text_hidden_windowed;
#[cfg(feature = "pbt")]
mod soft_keyboard_survives_spurious_blur;
mod soft_keyboard_tap_windowed;
mod sort_notice_windowed;
mod start_picture_windowed;
mod state_toggle_switch_windowed;
mod sticky_accordion_pbt;
mod sticky_footer_spike;
mod stop_signals_quit_through_the_session_shutdown;
mod structural_chord_stale_flush_windowed;
mod tab_strip_resolves_at_boot_windowed;
mod task_keyword_blur_windowed;
mod test_platform_blur;
mod test_platform_geometry_determinism;
mod test_platform_smoke;
mod text_colour_windowed;
mod toast_stack_order_windowed;
mod touch_context_menu_windowed;
mod touch_scroll_windowed;
mod tracked_layout_neutrality;
mod tree_row_first_line_alignment;
#[cfg(feature = "pbt")]
mod typed_line_keeps_its_letters_windowed;
mod typed_row_out_of_sight_windowed;
mod undo_keys_give_the_line_back_windowed;
mod undo_redo_keybinding;
mod undo_redo_takes_back_a_link_or_format_windowed;
mod undo_survives_blur_windowed;
mod vault_loading_placeholder_windowed;
mod window_chord_reentrant_dispatch;
mod window_joins_session_windowed_pbt;
mod window_key_bindings;
mod window_state_pbt;
mod windowed_log_capture;
mod windowed_resize_takes_effect;
