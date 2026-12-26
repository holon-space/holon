//! E2E PBT transitions, file-per-variant.
//!
//! Each transition kind owns its data + behaviour (preconditions,
//! ref-state apply, async SUT apply, expected SQL budget) in its own
//! file. The `declare_e2e_transitions!` macro generates the dispatch
//! enum, the trait impls on the enum, the `From<Variant> for Enum`
//! conversions, and the `aggregate_transitions(state)` strategy
//! aggregator used by proptest.
//!
//! Adding a transition = create one file under this directory + add
//! one line to the macro invocation below.
//!
//! # Authoring rule: drive the UI, never the engine
//!
//! `apply_to_sut` for a user-action transition MUST go through the
//! `UserDriver` (clicks, keystrokes, leader chords). It must NOT call
//! `engine.execute_op("navigation", ...)` or
//! `engine.ui_state().set_focus(...)`. Two architecture tests in
//! `crates/holon-architecture-tests/tests/architecture_rules.rs`
//! (`no_direct_focus_mutation`, `no_navigation_execute_op_in_tests`)
//! enforce this mechanically; the rule itself:
//!
//! - Real users cannot mutate engine state. Anything reachable from
//!   `apply_to_sut` should be reachable from a real keyboard or pointer.
//! - Bypasses (silently mirroring focus, executing a navigation op without a
//!   chord) hide regressions in the keyboard pipeline, chord resolution,
//!   focus-pin reconciliation, and the renderer's selectable registry. Catching
//!   those is the entire point.
//! - When the production code lacks a binding for an action, ADD the binding
//!   (in `frontends/<frontend>/config/keybindings.yaml` or the analogous
//!   registry), do not paper over it in the test.
//!
//! Setup helpers (loading fixtures, seeding files, harness DI wiring)
//! are exempt — they aren't simulating a user action.

/// Model the click that `dispatch_block_op_via_chord` performs before
/// pressing a chord: focus the block (editor focus, no nav-history entry —
/// same semantics as `ClickBlock`'s non-navigating branch) and open its
/// editor at end-of-text (the plain-click caret-seed default). Chord-driven
/// structural ops (Indent / Outdent / MoveUp / MoveDown) call this from
/// their ref applies so `inv-focus-matches-ref` and editor-state invariants
/// see the same focus move the SUT's real input pipeline produced.
///
/// When no click happens, the ref must leave the editor and its caret
/// untouched. The skip predicate has TWO arms, global focus and active
/// editor, where production has ONE: both click paths seed the caret only
/// under `self.engine.focused_block().as_ref() != Some(entity_id)` — grep
/// that expression in `holon-frontend/src/user_driver.rs`; it occurs exactly
/// twice, in `ReactiveEngineDriver::click_entity_with_modifiers` and
/// `send_key_chord`, and both cite this function by name. Read those two
/// sites before touching this one.
///
/// The editor arm is not redundant with the focus arm, because the two ref
/// fields can disagree: `FocusEditableText` opens an editor without moving
/// navigation focus, and the `SplitBlock → <chord op>` face of the class
/// below is what put the arm here. It is also the arm that can diverge from
/// prod, since prod never consults an editor — so it is only sound while
/// `active_editor` names a block prod is really editing. Any ref path that
/// moves focus away must therefore commit-and-close it;
/// `birth_block_under_slot` failing to do so let this predicate skip a click
/// prod performs (`inv-editor-caret/mirror`: ref 0 vs SUT `content.len()`,
/// bugfunnel `2026-09-02-slot-birth-leaves-a-stale-ref-editor-that-suppresses-the-chord-click`).
pub fn model_chord_click_focus<
    R: holon_pbt_core::capabilities::RefBlockTree
        + holon_pbt_core::capabilities::RefBlockTreeMut
        + holon_pbt_core::capabilities::RefFocus
        + holon_pbt_core::capabilities::RefGlobalFocus
        + holon_pbt_core::capabilities::RefFocusMut
        + holon_pbt_core::capabilities::RefEditorMirrorMut,
>(
    block_id: &holon_api::EntityUri,
    state: &mut R,
) {
    use holon_pbt_core::capabilities::CapCursor;
    use holon_pbt_core::capabilities::CapRegion;
    if state.global_focused_block().as_ref() == Some(block_id)
        || state.active_editor_block().as_ref() == Some(block_id)
    {
        return;
    }
    // A click mounts the editor on the block's SOURCE PROJECTION — vault
    // syntax, keyword included — so end-of-text is end of that surface.
    let content = state.editor_surface_text(block_id);
    let caret = content.len();
    state.set_focus(CapRegion::Main, block_id.clone(), CapCursor::default());
    state.open_active_editor(block_id.clone(), content, caret);
}

/// The focused editor holds text the store has not committed back yet -- the
/// mid-edit window the external-race classes fire into.
///
/// The comparand is the SOURCE PROJECTION the editor was mounted on
/// (`model_chord_click_focus` above, `focus_editable_text.rs`), the same text
/// `commit_active_editor_if_changed` compares against. `block_content` is the
/// wrong one: for a keyword-headed block the surface carries a `TODO ` prefix
/// the content never has, so a clean just-focused editor would look pending
/// forever.
pub fn pending_buffer<
    R: holon_pbt_core::capabilities::RefEditorMirror + holon_pbt_core::capabilities::RefBlockTree,
>(
    state: &R,
) -> bool {
    match (state.active_editor_block(), state.active_editor_text()) {
        (Some(block), Some(buffer)) => state.editor_surface_text(&block) != buffer,
        _ => false,
    }
}

mod accept_removal;
mod advance_day;
pub mod apply_mutation;
pub mod arm_write_churn;
mod arm_write_failure;
mod arrow_navigate;
mod attempt_ingest_compound_on_read_only;
mod attempt_read_only_edit;
mod author_malformed_render;
mod author_render_only_block;
mod author_self_page_rule;
pub(crate) mod block_to_page;
mod break_ingested_recipe;
pub mod bulk_external_add;
pub mod click_block;
mod concurrent_schema_init;
mod crash_restart;
mod create_block_under_focus;
mod create_directory;
mod create_document;
pub mod create_fixed_id_offline;
pub(crate) mod create_page_at_freed_path;
pub mod create_typed_entity;
mod declare_typed_schema;
mod delay_admissions;
pub mod delete_backward;
mod delete_document;
mod delete_headline_while_off;
mod delete_line_from_file;
pub mod delete_page;
pub mod delete_placed_root;
pub mod delete_placement_parent;
pub mod delete_placement_record;
mod delete_refused_recipe;
pub mod delete_typed_entity;
mod dense_projection_edit;
mod disarm_write_churn;
mod dispatch_unschemed_block_id;
mod drag_drop_block;
mod drop_next_watcher_event;
mod edit_block_copy;
mod edit_decision_pair_held;
pub mod edit_decision_subtree;
mod emit_mcp_data;
mod epoch_flip_rejected;
mod expand_toggle;
mod external_line_edit;
pub mod external_write_same_block_focused;
pub mod external_write_while_focused;
mod fail_next_dispatch;
mod finish_cut_paste;
pub mod focus_editable_text;
mod full_sync;
mod git_init;
mod hold_dispatch;
pub mod indent;
mod instantiate_template;
mod jj_git_init;
pub mod join_block;
pub mod join_placed_root;
mod jump_to_search_hit;
pub mod move_block_between_files;
pub mod move_cursor;
pub mod move_down;
pub mod move_placed_root;
pub mod move_up;
mod navigate_back;
mod navigate_focus;
mod navigate_forward;
mod navigate_home;
mod nothing;
mod open_tab_via_modifier_click;
pub mod outdent;
mod paste_block_copy;
mod pin_block;
mod place_under_own_descendant;
mod press_key;
mod reboot;
mod reboot_after_upgrade;
mod reboot_while_database_held;
mod reboot_with_backlog_held;
mod rebuild_views;
pub mod receiver_create_block;
mod redo;
pub mod register_entity_scheme;
mod rehome_entity;
mod release_backlog;
mod release_database_and_restart;
mod release_held;
mod release_integration_peer;
mod remote_list_sync;
mod remove_watch;
mod rename_document;
pub(crate) mod rename_page;
mod rename_refused_recipe;
mod rewrite_from_store;
mod save_refused_recipe;
mod search;
mod second_writer_refused;
mod select_bias;
pub mod set_edge_field;
mod set_home;
pub mod set_typed_entity_field;
mod setup_watch;
pub mod share_container;
pub mod share_page;
mod simulate_restart;
pub mod split_block;
pub mod stale_external_rewrite;
pub(crate) mod start_app;
pub mod structural_key_burst;
mod switch_view;
pub mod sync_now;
mod toggle_collapse;
pub mod toggle_state;
mod touch_file;
pub mod trigger_slash_command;
pub mod type_chars;
mod undo_last_mutation;
mod unpin_block;
pub mod unshare_page;
mod wheel_scroll;
pub(crate) mod write_org_file;
mod write_private_field_generically;

// Shared layout-PBT variants (delegate to holon-pbt-core +
// holon-layout-testing).
mod deliver_block_content;
mod switch_view_mode;
mod toggle_drawer;

pub use accept_removal::AcceptRemoval;
pub use advance_day::AdvanceDay;
pub use apply_mutation::ApplyMutation;
pub use arm_write_churn::ArmWriteChurn;
pub use arm_write_failure::ArmWriteFailure;
pub use arrow_navigate::ArrowNavigate;
pub use attempt_ingest_compound_on_read_only::AttemptIngestCompoundOnReadOnly;
pub use attempt_read_only_edit::AttemptReadOnlyEdit;
pub use author_malformed_render::AuthorMalformedRender;
pub use author_render_only_block::AuthorRenderOnlyBlock;
pub use author_self_page_rule::AuthorSelfPageRule;
pub use block_to_page::BlockToPage;
pub use break_ingested_recipe::BreakIngestedRecipe;
pub use bulk_external_add::BulkExternalAdd;
pub use click_block::ClickBlock;
pub use concurrent_schema_init::ConcurrentSchemaInit;
pub use crash_restart::CrashRestart;
pub use create_block_under_focus::CreateBlockUnderFocus;
pub use create_directory::CreateDirectory;
pub use create_document::CreateDocument;
pub use create_fixed_id_offline::CreateFixedIdOffline;
pub use create_page_at_freed_path::CreatePageAtFreedPath;
pub use create_typed_entity::CreateTypedEntity;
pub use declare_typed_schema::DeclareTypedSchema;
pub use delay_admissions::DelayAdmissions;
pub use delete_backward::DeleteBackward;
pub use delete_document::DeleteDocument;
pub use delete_headline_while_off::DeleteHeadlineWhileOff;
pub use delete_line_from_file::DeleteLineFromFile;
pub use delete_page::DeletePage;
pub use delete_placed_root::DeletePlacedRoot;
pub use delete_placement_parent::DeletePlacementParent;
pub use delete_placement_record::DeletePlacementRecord;
pub use delete_refused_recipe::DeleteRefusedRecipe;
pub use delete_typed_entity::DeleteTypedEntity;
pub use deliver_block_content::DeliverBlockContent;
pub use dense_projection_edit::DenseProjectionEdit;
pub use disarm_write_churn::DisarmWriteChurn;
pub use dispatch_unschemed_block_id::DispatchUnschemedBlockId;
pub use drag_drop_block::DragDropBlock;
pub use drop_next_watcher_event::DropNextWatcherEvent;
pub use edit_block_copy::EditBlockCopy;
pub use edit_decision_pair_held::EditDecisionPairHeld;
pub use edit_decision_subtree::EditDecisionSubtree;
pub use emit_mcp_data::EmitMcpData;
pub use epoch_flip_rejected::EpochFlipRejected;
pub use expand_toggle::ExpandToggle;
pub use external_line_edit::ExternalLineEdit;
pub use external_write_same_block_focused::ExternalWriteSameBlockFocused;
pub use external_write_while_focused::ExternalWriteWhileFocused;
pub use fail_next_dispatch::FailNextDispatch;
pub use finish_cut_paste::FinishCutPaste;
pub use focus_editable_text::FocusEditableText;
pub use full_sync::FullSync;
pub use git_init::GitInit;
pub use hold_dispatch::HoldDispatch;
// The peer-sync transitions (`AddPeer`, `PeerEdit`, `PeerCharEdit`,
// `MergeFromPeer`, `SyncWithPeer`, `CreateStaleLoro`) and their shared helper
// `deterministic_peer_block_id` are co-located in `holon-loro-testing` /
// `holon-pbt-core` (Phase-1a Step 4). Re-exported here so the
// `declare_e2e_transitions!` enum below (the central assembler) names them
// unchanged; `deterministic_peer_block_id` now lives in
// `holon_pbt_core::capabilities`.
pub use holon_loro_testing::transitions::{
    AddPeer, CreateStaleLoro, MergeFromPeer, PeerCharEdit, PeerEdit, SyncWithPeer,
};
pub use indent::Indent;
pub use instantiate_template::InstantiateTemplate;
pub use jj_git_init::JjGitInit;
pub use join_block::JoinBlock;
pub use join_placed_root::JoinPlacedRoot;
pub use jump_to_search_hit::JumpToSearchHit;
pub use move_block_between_files::MoveBlockBetweenFiles;
pub use move_cursor::MoveCursor;
pub use move_down::MoveDown;
pub use move_placed_root::MovePlacedRoot;
pub use move_up::MoveUp;
pub use navigate_back::NavigateBack;
pub use navigate_focus::NavigateFocus;
pub use navigate_forward::NavigateForward;
pub use navigate_home::NavigateHome;
pub use nothing::Nothing;
pub use open_tab_via_modifier_click::OpenTabViaModifierClick;
pub use outdent::Outdent;
pub use paste_block_copy::PasteBlockCopy;
pub use pin_block::PinBlock;
pub use place_under_own_descendant::PlaceUnderOwnDescendant;
pub use press_key::PressKey;
pub use reboot::Reboot;
pub use reboot_after_upgrade::RebootAfterUpgrade;
pub use reboot_while_database_held::RebootWhileDatabaseHeld;
pub use reboot_while_database_held::database_hold_message;
pub use reboot_with_backlog_held::RebootWithBacklogHeld;
pub use rebuild_views::RebuildViews;
pub use receiver_create_block::ReceiverCreateBlock;
pub use redo::Redo;
pub use register_entity_scheme::RegisterEntityScheme;
pub use rehome_entity::RehomeEntity;
pub use release_backlog::ReleaseBacklog;
pub use release_database_and_restart::ReleaseDatabaseAndRestart;
pub use release_held::ReleaseHeld;
pub use release_integration_peer::ReleaseIntegrationPeer;
pub use remote_list_sync::RemoteListSync;
pub use remove_watch::RemoveWatch;
pub use rename_document::RenameDocument;
pub use rename_page::RenamePage;
pub use rename_page::TITLE_POOL;
pub use rename_refused_recipe::RenameRefusedRecipe;
pub use rewrite_from_store::RewriteFromStore;
pub use save_refused_recipe::SaveRefusedRecipe;
pub use search::Search;
pub use second_writer_refused::SecondWriterRefused;
pub use set_edge_field::SetEdgeField;
pub use set_home::SetHome;
pub use set_typed_entity_field::SetTypedEntityField;
pub use setup_watch::SetupWatch;
pub use share_container::ShareContainer;
pub use share_page::SharePage;
pub use simulate_restart::SimulateRestart;
pub use split_block::SplitBlock;
pub use stale_external_rewrite::StaleExternalRewrite;
pub use start_app::StartApp;
pub use structural_key_burst::StructuralKeyBurst;
pub use switch_view::SwitchView;
pub use switch_view_mode::SwitchViewMode;
pub use sync_now::SyncNow;
pub use toggle_collapse::ToggleCollapse;
pub use toggle_drawer::ToggleDrawer;
pub use toggle_state::ToggleState;
pub use touch_file::TouchFile;
pub use trigger_slash_command::TriggerSlashCommand;
pub use type_chars::TypeChars;
pub use undo_last_mutation::UndoLastMutation;
pub use unpin_block::UnpinBlock;
pub use unshare_page::UnsharePage;
pub use wheel_scroll::WheelScroll;
pub use write_org_file::WriteOrgFile;
pub use write_private_field_generically::WritePrivateFieldGenerically;

crate::declare_e2e_transitions! {
    pub enum E2ETransition {
        // ── architecture rule ─────────────────────────────────────
        // Every variant below MUST have a sibling
        // `transitions/<snake_case_name>.rs` file. Enforced by the
        // unit tests in `arch_tests` below the macro invocation.
        AdvanceDay(AdvanceDay),
        ApplyMutation(ApplyMutation),
        ArrowNavigate(ArrowNavigate),
        AttemptIngestCompoundOnReadOnly(AttemptIngestCompoundOnReadOnly),
        AttemptReadOnlyEdit(AttemptReadOnlyEdit),
        EditDecisionSubtree(EditDecisionSubtree),
        EditDecisionPairHeld(EditDecisionPairHeld),
        BlockToPage(BlockToPage),
        RenamePage(RenamePage),
        CreatePageAtFreedPath(CreatePageAtFreedPath),
        NavigateBack(NavigateBack),
        BulkExternalAdd(BulkExternalAdd),
        StaleExternalRewrite(StaleExternalRewrite),
        MoveBlockBetweenFiles(MoveBlockBetweenFiles),
        PasteBlockCopy(PasteBlockCopy),
        FinishCutPaste(FinishCutPaste),
        EditBlockCopy(EditBlockCopy),
        DeleteLineFromFile(DeleteLineFromFile),
        SaveRefusedRecipe(SaveRefusedRecipe),
        DeleteRefusedRecipe(DeleteRefusedRecipe),
        BreakIngestedRecipe(BreakIngestedRecipe),
        RenameRefusedRecipe(RenameRefusedRecipe),
        ExternalWriteWhileFocused(ExternalWriteWhileFocused),
        ExternalWriteSameBlockFocused(ExternalWriteSameBlockFocused),
        ClickBlock(ClickBlock),
        CreateBlockUnderFocus(CreateBlockUnderFocus),
        CreateTypedEntity(CreateTypedEntity),
        SetTypedEntityField(SetTypedEntityField),
        DeleteTypedEntity(DeleteTypedEntity),
        DeclareTypedSchema(DeclareTypedSchema),
        CreateDocument(CreateDocument),
        RenameDocument(RenameDocument),
        WriteOrgFile(WriteOrgFile),
        AuthorRenderOnlyBlock(AuthorRenderOnlyBlock),
        AuthorSelfPageRule(AuthorSelfPageRule),
        AuthorMalformedRender(AuthorMalformedRender),
        CreateDirectory(CreateDirectory),
        DeleteBackward(DeleteBackward),
        DeleteDocument(DeleteDocument),
        DenseProjectionEdit(DenseProjectionEdit),
        DispatchUnschemedBlockId(DispatchUnschemedBlockId),
        DragDropBlock(DragDropBlock),
        EmitMcpData(EmitMcpData),
        FullSync(FullSync),
        RebuildViews(RebuildViews),
        EpochFlipRejected(EpochFlipRejected),
        RebootWithBacklogHeld(RebootWithBacklogHeld),
        CrashRestart(CrashRestart),
        RebootAfterUpgrade(RebootAfterUpgrade),
        ReleaseBacklog(ReleaseBacklog),
        RebootWhileDatabaseHeld(RebootWhileDatabaseHeld),
        ReleaseDatabaseAndRestart(ReleaseDatabaseAndRestart),
        DeleteHeadlineWhileOff(DeleteHeadlineWhileOff),
        SecondWriterRefused(SecondWriterRefused),
        ExpandToggle(ExpandToggle),
        FocusEditableText(FocusEditableText),
        GitInit(GitInit),
        Indent(Indent),
        InstantiateTemplate(InstantiateTemplate),
        JjGitInit(JjGitInit),
        JoinBlock(JoinBlock),
        MoveCursor(MoveCursor),
        MoveDown(MoveDown),
        MoveUp(MoveUp),
        ConcurrentSchemaInit(ConcurrentSchemaInit),
        CreateStaleLoro(CreateStaleLoro),
        StartApp(StartApp),
        Nothing(Nothing),
        HoldDispatch(HoldDispatch),
        DelayAdmissions(DelayAdmissions),
        ReleaseHeld(ReleaseHeld),
        FailNextDispatch(FailNextDispatch),
        NavigateFocus(NavigateFocus),
        NavigateForward(NavigateForward),
        NavigateHome(NavigateHome),
        SetHome(SetHome),
        Outdent(Outdent),
        OpenTabViaModifierClick(OpenTabViaModifierClick),
        PinBlock(PinBlock),
        PlaceUnderOwnDescendant(PlaceUnderOwnDescendant),
        WritePrivateFieldGenerically(WritePrivateFieldGenerically),
        PressKey(PressKey),
        Reboot(Reboot),
        Redo(Redo),
        RegisterEntityScheme(RegisterEntityScheme),
        RehomeEntity(RehomeEntity),
        RemoteListSync(RemoteListSync),
        ReleaseIntegrationPeer(ReleaseIntegrationPeer),
        SimulateRestart(SimulateRestart),
        RemoveWatch(RemoveWatch),
        SetEdgeField(SetEdgeField),
        SplitBlock(SplitBlock),
        StructuralKeyBurst(StructuralKeyBurst),
        SwitchView(SwitchView),
        SetupWatch(SetupWatch),
        ToggleState(ToggleState),
        TriggerSlashCommand(TriggerSlashCommand),
        TypeChars(TypeChars),
        UndoLastMutation(UndoLastMutation),
        UnpinBlock(UnpinBlock),
        WheelScroll(WheelScroll),
        AddPeer(AddPeer),
        PeerEdit(PeerEdit),
        SyncWithPeer(SyncWithPeer),
        MergeFromPeer(MergeFromPeer),
        PeerCharEdit(PeerCharEdit),
        SwitchViewMode(SwitchViewMode),
        ToggleDrawer(ToggleDrawer),
        ToggleCollapse(ToggleCollapse),
        DeliverBlockContent(DeliverBlockContent),
        Search(Search),
        JumpToSearchHit(JumpToSearchHit),
        // True sharing (two-instance slice only — cap-gated on `SutTwoInstance`,
        // which no single-instance slice provides).
        ShareContainer(ShareContainer),
        SyncNow(SyncNow),
        ReceiverCreateBlock(ReceiverCreateBlock),
        CreateFixedIdOffline(CreateFixedIdOffline),
        DeletePage(DeletePage),
        SharePage(SharePage),
        MovePlacedRoot(MovePlacedRoot),
        DeletePlacedRoot(DeletePlacedRoot),
        UnsharePage(UnsharePage),
        JoinPlacedRoot(JoinPlacedRoot),
        DeletePlacementParent(DeletePlacementParent),
        DeletePlacementRecord(DeletePlacementRecord),
        ArmWriteChurn(ArmWriteChurn),
        ArmWriteFailure(ArmWriteFailure),
        DisarmWriteChurn(DisarmWriteChurn),
        ExternalLineEdit(ExternalLineEdit),
        TouchFile(TouchFile),
        AcceptRemoval(AcceptRemoval),
        RewriteFromStore(RewriteFromStore),
        DropNextWatcherEvent(DropNextWatcherEvent),
    }
}

#[cfg(test)]
mod arch_tests {
    /// Each variant in `E2ETransition` must have a sibling
    /// `transitions/<snake_case_name>.rs` file. Catches accidental
    /// drift where a variant lives in `mod.rs` but its impls leak
    /// into another module — defeats the file-per-transition contract.
    #[test]
    fn every_variant_has_a_dedicated_file() {
        let module_source = include_str!("./mod.rs");

        // Extract the body of `pub enum E2ETransition { ... }` inside
        // the `declare_e2e_transitions! { ... }` invocation by tracking
        // brace depth — `rsplit_once('}')` would match the file's final
        // `}` (e.g. the `arch_tests` module close), not the macro body.
        // Use the qualified call form so we don't match earlier doc-comment
        // mentions of the macro name or the test-code references below.
        let after_marker = module_source
            .split_once("crate::declare_e2e_transitions!")
            .expect("crate::declare_e2e_transitions! invocation must exist")
            .1;
        // Skip past the macro's outer `{`, then the enum's inner `{`.
        let mut chars = after_marker.char_indices();
        let mut start = None;
        let mut braces_seen = 0;
        for (idx, c) in chars.by_ref() {
            if c == '{' {
                braces_seen += 1;
                if braces_seen == 2 {
                    start = Some(idx + 1);
                    break;
                }
            }
        }
        let start = start.expect("two opening braces (macro + enum)");
        // Walk forward tracking depth; stop at depth-zero `}`.
        let mut depth: i32 = 1;
        let mut end = None;
        for (idx, c) in chars {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = end.expect("matching closing brace of enum body");
        let body = &after_marker[start..end];

        let mut variant_names: Vec<String> = Vec::new();
        for raw_line in body.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            let name: String = line
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                variant_names.push(name);
            }
        }

        assert!(
            !variant_names.is_empty(),
            "extracted no variant names from declare_e2e_transitions! body — parser drifted"
        );

        let dir = std::path::PathBuf::from(
            std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time"),
        )
        .join("src/pbt/transitions");
        // The peer-sync transitions were co-located into `holon-loro-testing`
        // (Phase-1a Step 4 — see the `pub use
        // holon_loro_testing::transitions::…` re-export above). Their dedicated
        // files live in that crate's `src/transitions/` dir, not here. The
        // file-per-transition invariant still holds — it just spans the crate
        // seam, so these variants are searched for in the co-located crate
        // instead.
        let loro_dir = std::path::PathBuf::from(
            std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time"),
        )
        .join("../holon-loro-testing/src/transitions");
        let relocated_to_loro: &[&str] = &[
            "AddPeer",
            "CreateStaleLoro",
            "MergeFromPeer",
            "PeerCharEdit",
            "PeerEdit",
            "SyncWithPeer",
        ];
        let mut missing: Vec<String> = Vec::new();
        for name in &variant_names {
            let mut snake = String::new();
            for (i, c) in name.chars().enumerate() {
                if c.is_uppercase() && i > 0 {
                    snake.push('_');
                }
                snake.push(c.to_ascii_lowercase());
            }
            let search_dir = if relocated_to_loro.contains(&name.as_str()) {
                &loro_dir
            } else {
                &dir
            };
            let path = search_dir.join(format!("{snake}.rs"));
            if !path.exists() {
                missing.push(format!("{name} → expected {}", path.display()));
            }
        }

        assert!(
            missing.is_empty(),
            "{} variant(s) missing dedicated file:\n  {}",
            missing.len(),
            missing.join("\n  ")
        );
    }

    /// Inverse: every `<snake>.rs` file under `transitions/` should
    /// correspond to a variant registered in the macro invocation.
    /// Catches stale variant files left behind after a delete.
    #[test]
    fn every_file_is_registered_as_a_module() {
        let module_source = include_str!("./mod.rs");
        let dir = std::path::PathBuf::from(
            std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time"),
        )
        .join("src/pbt/transitions");

        let mut registered_modules: Vec<String> = Vec::new();
        for line in module_source.lines() {
            // Strip an optional visibility modifier (`pub`, `pub(crate)`,
            // `pub(super)`, `pub(in path)`) before the `mod` keyword, so a
            // `pub(crate) mod start_app;` is recognized like a plain `mod`.
            let mut s = line.trim();
            if let Some(rest) = s.strip_prefix("pub") {
                s = rest.trim_start();
                if s.starts_with('(')
                    && let Some(close) = s.find(')')
                {
                    s = s[close + 1..].trim_start();
                }
            }
            if let Some(rest) = s.strip_prefix("mod ")
                && let Some((name, _)) = rest.split_once(';')
            {
                registered_modules.push(name.trim().to_string());
            }
        }

        let mut orphan_files: Vec<String> = Vec::new();
        for entry in std::fs::read_dir(&dir).expect("read transitions dir") {
            let entry = entry.expect("read entry");
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("rs") {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if stem == "mod" {
                continue;
            }
            if !registered_modules.contains(&stem) {
                orphan_files.push(stem);
            }
        }

        assert!(
            orphan_files.is_empty(),
            "{} orphan file(s) under transitions/ not registered in mod.rs:\n  {}",
            orphan_files.len(),
            orphan_files.join("\n  ")
        );
    }
}

/// PCG-3 guard: each transition's `required_caps()` matches the capability its
/// `TransitionImpl` is bound on, so the cap gate (PCG-2) admits a transition
/// into a composed `CapMap`'s alphabet only when `apply_to_sut`'s cap is
/// present — never generating one that would panic on an absent `expect`. For
/// the 43 fine-grained-bound transitions the body is type-guaranteed to use
/// only that cap; the 5 peer ops defer to PCG-4 (`SutLoro` isn't dyn-compatible
/// yet, and they're already wiring-gated on `HasStorage(Loro)`);
/// `Nothing`/`DeliverBlockContent` use no cap.
#[cfg(test)]
mod required_caps_guard {
    use holon_pbt_core::TransitionFactory;
    use holon_pbt_core::composition::CapId;

    use super::*;
    use crate::pbt::reference_state::ReferenceState;

    fn caps<T: TransitionFactory<ReferenceState>>() -> Vec<CapId> {
        T::required_caps()
    }

    #[test]
    fn required_caps_match_transition_impl_bounds() {
        use holon_frontend::pbt_caps as fe;
        use holon_pbt_core::capabilities as lc;
        use holon_pbt_core::capabilities as c;

        macro_rules! one {
            ($t:ty, $cap:path) => {
                assert_eq!(
                    caps::<$t>(),
                    vec![CapId::of::<dyn $cap>()],
                    concat!(
                        stringify!($t),
                        ": required_caps must be exactly [",
                        stringify!($cap),
                        "]"
                    )
                );
            };
        }
        macro_rules! none {
            ($t:ty) => {
                assert!(
                    caps::<$t>().is_empty(),
                    concat!(stringify!($t), ": required_caps must be empty")
                );
            };
        }

        // BlockTreeWrite
        // SplitBlock omitted: migrated to `cap_transition!`, which
        // single-sources the cap, so its required_caps and `S:
        // SutBlockTreeWrite` bound cannot drift — no guard entry needed. (The
        // drop-out the macro is designed to produce.)
        one!(JoinBlock, c::SutBlockTreeWrite);
        one!(Indent, c::SutBlockTreeWrite);
        one!(Outdent, c::SutBlockTreeWrite);
        one!(MoveUp, c::SutBlockTreeWrite);
        one!(MoveDown, c::SutBlockTreeWrite);
        // EditorMirrorWrite
        one!(TypeChars, c::SutEditorMirrorWrite);
        one!(DeleteBackward, c::SutEditorMirrorWrite);
        one!(MoveCursor, c::SutEditorMirrorWrite);
        // FocusWrite
        one!(NavigateFocus, c::SutFocusWrite);
        one!(FocusEditableText, c::SutFocusWrite);
        // NavHistoryWrite
        one!(NavigateHome, c::SutNavHistoryWrite);
        one!(SetHome, c::SutNavHistoryWrite);
        // NavHistoryDrive
        one!(NavigateBack, c::SutNavHistoryDrive);
        one!(NavigateForward, c::SutNavHistoryDrive);
        one!(PinBlock, c::SutNavHistoryDrive);
        one!(OpenTabViaModifierClick, c::SutNavHistoryDrive);
        one!(UnpinBlock, c::SutNavHistoryDrive);
        // WatchRegister
        one!(SetupWatch, c::SutWatchRegister);
        one!(RemoveWatch, c::SutWatchRegister);
        // ViewControl / McpEmit / HistoryWrite
        one!(SwitchView, c::SutViewControl);
        one!(EmitMcpData, c::SutMcpEmit);
        one!(FullSync, c::SutFullSync);
        one!(RebuildViews, c::SutRebuildViews);
        one!(Search, c::SutSearch);
        one!(JumpToSearchHit, c::SutSearch);
        one!(Redo, c::SutHistoryWrite);
        one!(UndoLastMutation, c::SutHistoryWrite);
        // BlockInteract
        one!(ClickBlock, c::SutBlockInteract);
        one!(DragDropBlock, c::SutBlockInteract);
        one!(ExpandToggle, c::SutBlockInteract);
        one!(PressKey, c::SutBlockInteract);
        one!(SwitchViewMode, c::SutBlockInteract);
        one!(ToggleCollapse, c::SutBlockInteract);
        one!(ToggleDrawer, c::SutBlockInteract);
        one!(TriggerSlashCommand, c::SutBlockInteract);
        // ArrowNavigate (holon-frontend)
        one!(ArrowNavigate, fe::SutArrowNavigate);
        // Mutate (test-local)
        one!(ToggleState, lc::SutMutate);
        // ApplyMutation is now SOURCE-ROUTED via `SutApplyMutation` (one
        // transition, source as a shrinkable axis), so its dispatch trait and
        // its GATE cap legitimately differ: the gate names `SutLoro` (the
        // implemented composed arm — LoroPeer), while dispatch goes through
        // `SutApplyMutation`. The "one fine-grained cap == bound" drift
        // guard therefore tracks the GATE cap here, not the dispatch trait.
        one!(ApplyMutation, c::SutLoro);
        // BulkExternalAdd still binds the `SutSeamMutate` seam cap
        // (pre-existing).
        one!(BulkExternalAdd, lc::SutSeamMutate);
        // FixtureFs (test-local)
        one!(CreateDirectory, lc::SutFixtureFs);
        one!(CreateStaleLoro, lc::SutFixtureFs);
        one!(GitInit, lc::SutFixtureFs);
        one!(JjGitInit, lc::SutFixtureFs);
        one!(WriteOrgFile, lc::SutFixtureFs);
        // AppLifecycle (test-local)
        one!(ConcurrentSchemaInit, lc::SutAppLifecycle);
        one!(CreateDocument, lc::SutAppLifecycle);
        one!(DeleteDocument, lc::SutAppLifecycle);
        one!(RenameDocument, lc::SutAppLifecycle);
        one!(EpochFlipRejected, lc::SutAppLifecycle);
        one!(RebootWithBacklogHeld, lc::SutAppLifecycle);
        one!(RebootAfterUpgrade, lc::SutAppLifecycle);
        one!(ReleaseBacklog, lc::SutAppLifecycle);
        one!(RebootWhileDatabaseHeld, lc::SutAppLifecycle);
        one!(ReleaseDatabaseAndRestart, lc::SutAppLifecycle);
        one!(DeleteHeadlineWhileOff, lc::SutAppLifecycle);
        one!(SecondWriterRefused, lc::SutAppLifecycle);
        one!(Reboot, lc::SutAppLifecycle);
        one!(CrashRestart, lc::SutAppLifecycle);
        one!(SimulateRestart, lc::SutAppLifecycle);
        one!(StartApp, lc::SutAppLifecycle);

        // Loro peer ops — PCG-4 flipped `SutLoro` to `&self` + dyn-compatible,
        // so `dyn SutLoro`/`CapId::of` now exist. Also wiring-gated on
        // `HasStorage(Loro)`.
        one!(AddPeer, c::SutLoro);
        one!(PeerEdit, c::SutLoro);
        one!(PeerCharEdit, c::SutLoro);
        one!(SyncWithPeer, c::SutLoro);
        one!(MergeFromPeer, c::SutLoro);
        one!(ReleaseIntegrationPeer, c::SutIntegrationConnect);
        // No SUT capability needed.
        // Nothing omitted: migrated to `cap_transition!` (no-cap form) —
        // single-sourced.
        none!(DeliverBlockContent);
    }
}

/// Systemic non-vacuity guard: every variant REGISTERED in the `E2ETransition`
/// alphabet must be DRAWABLE — its `required_wiring` + `required_caps`
/// satisfiable — in at least one SHIPPED (blessed) composition. A transition
/// that no composition can satisfy auto-narrows out of every wiring's alphabet
/// and runs ZERO times while looking wired: it certifies nothing. This guard
/// turns that into a loud failure naming the dead variant.
///
/// The variant list is macro-generated (`all_transition_gates`), so a NEW
/// transition is covered automatically — the guard cannot drift out of date.
/// "Shipped composition" spans TWO homes:
///   1. each `Wiring::blessed_manifests()` entry mapped through the SAME
///      `set_for_wiring` normalization + `compose_sut` the keystone boots
///      (`required_wiring` checked against the RAW blessed manifest exactly as
///      `aggregate_transitions` checks it against `state.harness.wiring`); and
///   2. the live-MCP slice (`LiveMcpE2E`), whose compose path boots a real MCP
///      server so it is NOT in `blessed_manifests` — represented statically by
///      its `register_live_caps` cap surface over the `full_headless` wiring it
///      mirrors. This keeps a live-MCP-only transition (`DenseProjectionEdit` /
///      `SutDenseTools`) counted as ALIVE by its CAP, not by a name allowlist.
///
/// A transition alive in NEITHER home (and not env-gated) fails the guard.
#[cfg(test)]
mod non_vacuity_guard {
    use holon_pbt_core::composition::CapId;
    use holon_pbt_core::composition::CapSet;
    use holon_pbt_core::wiring::RequiredWiring;
    use holon_pbt_core::wiring::Wiring;

    use crate::pbt::composed::live_mcp::live_mcp_cap_ids;
    use crate::pbt::composed::wide_e2e::cap_set_for_wiring;

    /// Transitions intentionally undrawable in the DEFAULT shipped compositions
    /// because an ENV flag (not `required_wiring`, which the guard can see)
    /// gates their cap OFF by default. Each entry MUST cite the flag and
    /// why it is deliberately dormant — this is the ONLY sanctioned reason
    /// a registered transition may be undrawable by default; anything else
    /// is the silent-vacuity bug the guard exists to catch. Keep this list
    /// MINIMAL. (Distinct from the LIVE-MCP class below: this is a bare-name
    /// env-gate allowlist; that one is CAP-checked against a real compose
    /// path.)
    const ENV_GATED_ALLOWLIST: &[&str] = &[
        // AdvanceDay: `SutClockAdvance` registers ONLY under
        // `HOLON_PBT_ADVANCE_DAY` (composed/builder.rs) — deliberately off by
        // default until the co-landed ref model + `inv-journal-one-per-day`
        // prove green under the full catalog. Flip the env on to draw it.
        "AdvanceDay",
    ];

    /// The blessed compositions as `(raw manifest, composed cap set)`.
    fn blessed_compositions() -> Vec<(Wiring, CapSet)> {
        Wiring::blessed_manifests()
            .into_iter()
            .map(|w| {
                let cs = cap_set_for_wiring(&w);
                (w, cs)
            })
            .collect()
    }

    /// Is `(req_wiring, req_caps)` satisfiable by at least one shipped
    /// composition — a blessed manifest's `compose_sut`, the live-MCP slice's
    /// compose path, or the two-instance slice? Every home checks `req_caps`
    /// as cap EVIDENCE, never a name. The two-instance slice boots a blessed
    /// owner map through the same builder and then inserts its sharing caps, so
    /// it is a blessed composition widened by `two_instance_caps`. Pure
    /// predicate so the teeth of the guard are unit-testable directly.
    fn gate_covered(
        blessed: &[(Wiring, CapSet)],
        live_mcp_wiring: &Wiring,
        live_mcp_caps: &[CapId],
        two_instance_caps: &[CapId],
        req_wiring: &RequiredWiring,
        req_caps: &[CapId],
    ) -> bool {
        let in_blessed = blessed
            .iter()
            .any(|(w, cs)| req_wiring.satisfied_by(w) && req_caps.iter().all(|c| cs.contains(c)));
        let in_live_mcp = req_wiring.satisfied_by(live_mcp_wiring)
            && req_caps.iter().all(|c| live_mcp_caps.contains(c));
        let in_two_instance = blessed.iter().any(|(w, cs)| {
            req_wiring.satisfied_by(w)
                && req_caps
                    .iter()
                    .all(|c| cs.contains(c) || two_instance_caps.contains(c))
        });
        in_blessed || in_live_mcp || in_two_instance
    }

    #[test]
    fn every_transition_is_drawable_in_a_shipped_composition() {
        let blessed = blessed_compositions();
        assert!(
            !blessed.is_empty(),
            "no blessed compositions to check — Wiring::blessed_manifests() is empty"
        );
        let live_mcp_wiring = holon_pbt_core::component_set::ComponentSet::full_headless().wiring;
        let live_mcp_caps = live_mcp_cap_ids();
        let two_instance_caps = crate::pbt::composed::two_instance::two_instance_cap_ids();

        let dead: Vec<&'static str> = super::all_transition_gates()
            .into_iter()
            .filter(|(name, _, _)| !ENV_GATED_ALLOWLIST.contains(name))
            .filter(|(_name, req_wiring, req_caps)| {
                !gate_covered(
                    &blessed,
                    &live_mcp_wiring,
                    &live_mcp_caps,
                    &two_instance_caps,
                    req_wiring,
                    req_caps,
                )
            })
            .map(|(name, _, _)| name)
            .collect();

        assert!(
            dead.is_empty(),
            "DEAD E2ETransition(s): registered in the alphabet but NO shipped composition \
             (blessed manifest, the live-MCP slice, or the two-instance slice) satisfies both \
             required_wiring AND \
             required_caps, so they can never be drawn — silent vacuity (the \
             InstantiateTemplate class, BugFunnel 2026-07-27): {dead:?}.\nEither register \
             the missing cap in a shipped composition \
             (crates/holon-integration-tests/src/pbt/composed/builder.rs — mirror how e.g. \
             SutBlockToPage / SutTemplateInstantiate register on the frontend arm; or \
             register_live_caps for a live-MCP-only cap) or gate the transition out \
             explicitly. A transition present only on the unreachable storage-only \
             `else if has_turso` branch is exactly this bug.",
        );
    }

    /// Teeth check: a cap NO shipped composition provides must read as DEAD, so
    /// the guard cannot vacuously pass everything. Uses a real cap
    /// (`SutTemplateInstantiate`) but hands `gate_covered` EMPTY compositions —
    /// modelling a transition registered nowhere — and asserts it is uncovered.
    #[test]
    fn gate_covered_reds_for_a_cap_no_composition_provides() {
        let orphan = CapId::of::<dyn holon_pbt_core::capabilities::SutTemplateInstantiate>();
        let covered = gate_covered(
            &[], // no blessed homes
            &holon_pbt_core::component_set::ComponentSet::full_headless().wiring,
            &[],                  // live-MCP provides nothing
            &[],                  // the two-instance slice provides nothing
            &RequiredWiring::Any, // wiring trivially met
            &[orphan],
        );
        assert!(
            !covered,
            "a transition whose required cap is provided by NO composition must read as \
             DEAD — the guard's teeth are gone otherwise"
        );
    }
}
