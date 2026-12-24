//! Mechanical discovery of the class-1 (self-consistency) invariants.
//!
//! [`NullRef`] implements every `Ref*` capability the composed catalog binds
//! on, with a panicking body. Run the catalog against [`null_ref_caps`] and an
//! invariant that completes never consulted the reference model — class 1. One
//! that panics is class 2, and the panic message names the exact ref method it
//! read.

use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::EntityUri;

use crate::capabilities::AdviceExpectation;
use crate::capabilities::Audience;
use crate::capabilities::CapCursor;
use crate::capabilities::CapRegion;
use crate::capabilities::DrawnHome;
use crate::capabilities::RefAdvice;
use crate::capabilities::RefAudience;
use crate::capabilities::RefBackend;
use crate::capabilities::RefBlockTree;
use crate::capabilities::RefClock;
use crate::capabilities::RefConditions;
use crate::capabilities::RefCrashHistory;
use crate::capabilities::RefDocuments;
use crate::capabilities::RefEditorMirror;
use crate::capabilities::RefFocus;
use crate::capabilities::RefGlobalFocus;
use crate::capabilities::RefHistoryExpectation;
use crate::capabilities::RefIntegrationConnect;
use crate::capabilities::RefJournalFeed;
use crate::capabilities::RefLayout;
use crate::capabilities::RefNavHistory;
use crate::capabilities::RefReadOnlyHomes;
use crate::capabilities::RefRemoteListSync;
use crate::capabilities::RefRenderSources;
use crate::capabilities::RefShapeEdits;
use crate::capabilities::RefSharedView;
use crate::capabilities::RefTaskState;
use crate::capabilities::RefToggle;
use crate::capabilities::RefTypedEntities;
use crate::capabilities::RefUndoRedoBurned;
use crate::capabilities::RefViewSelection;
use crate::capabilities::RefWatch;
use crate::capabilities::WatchRow;
use crate::composition::CapId;
use crate::composition::CapMap;

pub struct NullRef;

/// The trait names `NullRef` answers for — the ref caps the classifier
/// can host. Asserted by the classifier test so a newly registered ref
/// capability cannot silently escape classification.
pub const NULL_REF_CAPS: [&str; 27] = [
    "RefAdvice",
    "RefAudience",
    "RefBackend",
    "RefBlockTree",
    "RefClock",
    "RefConditions",
    "RefCrashHistory",
    "RefDocuments",
    "RefEditorMirror",
    "RefFocus",
    "RefGlobalFocus",
    "RefHistoryExpectation",
    "RefIntegrationConnect",
    "RefJournalFeed",
    "RefLayout",
    "RefNavHistory",
    "RefReadOnlyHomes",
    "RefRemoteListSync",
    "RefRenderSources",
    "RefShapeEdits",
    "RefSharedView",
    "RefTaskState",
    "RefToggle",
    "RefTypedEntities",
    "RefUndoRedoBurned",
    "RefViewSelection",
    "RefWatch",
];

#[allow(unused_variables)]
impl RefAdvice for NullRef {
    fn advice_expectation(&self, anchor: &str) -> AdviceExpectation {
        panic!("class-2: invariant read RefAdvice::advice_expectation")
    }
    fn advice_matview_rows(&self) -> Vec<(String, String, u32)> {
        panic!("class-2: invariant read RefAdvice::advice_matview_rows")
    }
    fn advice_matview_name(&self) -> Option<String> {
        panic!("class-2: invariant read RefAdvice::advice_matview_name")
    }
}

#[allow(unused_variables)]
impl RefAudience for NullRef {
    fn audience_epoch(&self) -> u64 {
        panic!("class-2: invariant read RefAudience::audience_epoch")
    }
    fn shared_block_ids(&self) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefAudience::shared_block_ids")
    }
    fn block_policy_audience(&self, block: &EntityUri) -> Audience {
        panic!("class-2: invariant read RefAudience::block_policy_audience")
    }
    fn block_effective_audience(&self, block: &EntityUri) -> Audience {
        panic!("class-2: invariant read RefAudience::block_effective_audience")
    }
}

#[allow(unused_variables)]
impl RefBackend for NullRef {
    fn non_seed_blocks(&self) -> Vec<holon_api::Block> {
        panic!("class-2: invariant read RefBackend::non_seed_blocks")
    }
    fn seed_block_ids(&self) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefBackend::seed_block_ids")
    }
    fn org_blocks(&self) -> Vec<holon_api::Block> {
        panic!("class-2: invariant read RefBackend::org_blocks")
    }
}

#[allow(unused_variables)]
impl RefBlockTree for NullRef {
    fn block_content(&self, id: &EntityUri) -> Option<&str> {
        panic!("class-2: invariant read RefBlockTree::block_content")
    }
    fn editor_surface_text(&self, id: &EntityUri) -> String {
        panic!("class-2: invariant read RefBlockTree::editor_surface_text")
    }
    fn is_text_block(&self, id: &EntityUri) -> bool {
        panic!("class-2: invariant read RefBlockTree::is_text_block")
    }
    fn main_editable_descendants(&self) -> Vec<EntityUri> {
        panic!("class-2: invariant read RefBlockTree::main_editable_descendants")
    }
    fn focus_root_ids(&self, region: CapRegion) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefBlockTree::focus_root_ids")
    }
    fn previous_sibling(&self, id: &EntityUri) -> Option<EntityUri> {
        panic!("class-2: invariant read RefBlockTree::previous_sibling")
    }
    fn next_sibling(&self, id: &EntityUri) -> Option<EntityUri> {
        panic!("class-2: invariant read RefBlockTree::next_sibling")
    }
    fn parent_of(&self, id: &EntityUri) -> Option<EntityUri> {
        panic!("class-2: invariant read RefBlockTree::parent_of")
    }
    fn grandparent(&self, id: &EntityUri) -> Option<EntityUri> {
        panic!("class-2: invariant read RefBlockTree::grandparent")
    }
    fn sorted_children(&self, parent: &EntityUri) -> Vec<EntityUri> {
        panic!("class-2: invariant read RefBlockTree::sorted_children")
    }
    fn is_descendant_of_any(&self, id: &EntityUri, ancestors: &BTreeSet<EntityUri>) -> bool {
        panic!("class-2: invariant read RefBlockTree::is_descendant_of_any")
    }
    fn main_panel_renders(&self, id: &EntityUri) -> bool {
        panic!("class-2: invariant read RefBlockTree::main_panel_renders")
    }
    fn owns_query_source(&self, id: &EntityUri) -> bool {
        panic!("class-2: invariant read RefBlockTree::owns_query_source")
    }
    fn is_layout_block(&self, id: &EntityUri) -> bool {
        panic!("class-2: invariant read RefBlockTree::is_layout_block")
    }
    fn is_focusable(&self, id: &EntityUri) -> bool {
        panic!("class-2: invariant read RefBlockTree::is_focusable")
    }
    fn is_no_content_update(&self, id: &EntityUri) -> bool {
        panic!("class-2: invariant read RefBlockTree::is_no_content_update")
    }
    fn is_page_block(&self, id: &EntityUri) -> bool {
        panic!("class-2: invariant read RefBlockTree::is_page_block")
    }
    fn is_source_block(&self, id: &EntityUri) -> bool {
        panic!("class-2: invariant read RefBlockTree::is_source_block")
    }
    fn all_non_seed_block_ids(&self) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefBlockTree::all_non_seed_block_ids")
    }
}

#[allow(unused_variables)]
impl RefClock for NullRef {
    fn today(&self) -> String {
        panic!("class-2: invariant read RefClock::today")
    }
    fn expected_journal_day_count(&self) -> usize {
        panic!("class-2: invariant read RefClock::expected_journal_day_count")
    }
    fn visited_days(&self) -> BTreeSet<String> {
        panic!("class-2: invariant read RefClock::visited_days")
    }
}

#[allow(unused_variables)]
impl RefConditions for NullRef {
    fn expected_conditions(&self) -> Vec<crate::capabilities::ExpectedDisclosure> {
        panic!("class-2: invariant read RefConditions::expected_conditions")
    }
    fn governed_condition_kinds(&self) -> BTreeSet<&'static str> {
        panic!("class-2: invariant read RefConditions::governed_condition_kinds")
    }
}

impl RefCrashHistory for NullRef {
    fn expected_crash_history(&self) -> Vec<crate::capabilities::ShownCrash> {
        panic!("class-2: invariant read RefCrashHistory::expected_crash_history")
    }
}

impl crate::capabilities::RefCopies for NullRef {
    fn model_copies(&self) -> Vec<crate::capabilities::ModelCopy> {
        panic!("class-2: invariant read RefCopies::model_copies")
    }

    fn write_held(&self) -> crate::capabilities::WriteHeld {
        panic!("class-2: invariant read RefCopies::write_held")
    }

    fn crash_restore_copies(&self) -> std::collections::BTreeMap<String, Vec<Vec<String>>> {
        panic!("class-2: invariant read RefCopies::crash_restore_copies")
    }
}

#[allow(unused_variables)]
impl RefDocuments for NullRef {
    fn document_names(&self) -> Vec<String> {
        panic!("class-2: invariant read RefDocuments::document_names")
    }
    fn has_document(&self, file_name: &str) -> bool {
        panic!("class-2: invariant read RefDocuments::has_document")
    }
    fn document_count(&self) -> usize {
        panic!("class-2: invariant read RefDocuments::document_count")
    }
    fn doc_uri_by_name(&self, name: &str) -> Option<EntityUri> {
        panic!("class-2: invariant read RefDocuments::doc_uri_by_name")
    }
    fn block_document_of(&self, block_id: &EntityUri) -> Option<EntityUri> {
        panic!("class-2: invariant read RefDocuments::block_document_of")
    }
    fn has_non_seed_advice_rule(&self) -> bool {
        panic!("class-2: invariant read RefDocuments::has_non_seed_advice_rule")
    }
    fn document_uris(&self) -> Vec<EntityUri> {
        panic!("class-2: invariant read RefDocuments::document_uris")
    }
    fn has_document_uri(&self, uri: &EntityUri) -> bool {
        panic!("class-2: invariant read RefDocuments::has_document_uri")
    }
    fn file_home_of(&self, block_id: &EntityUri) -> DrawnHome {
        panic!("class-2: invariant read RefDocuments::file_home_of")
    }
}

impl RefShapeEdits for NullRef {
    fn expected_shape_outcomes(&self) -> Vec<crate::capabilities::ExpectedShapeOutcome> {
        panic!("class-2: invariant read RefShapeEdits::expected_shape_outcomes")
    }
}

impl RefRenderSources for NullRef {
    fn expected_block_renders(
        &self,
    ) -> std::collections::BTreeMap<EntityUri, crate::capabilities::ExpectedBlockRender> {
        panic!("class-2: invariant read RefRenderSources::expected_block_renders")
    }
}

#[allow(unused_variables)]
impl RefReadOnlyHomes for NullRef {
    fn read_only_homed_blocks(&self) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefReadOnlyHomes::read_only_homed_blocks")
    }
    fn refuses_creation_under(&self, parent: &EntityUri) -> bool {
        panic!("class-2: invariant read RefReadOnlyHomes::refuses_creation_under")
    }
    fn read_only_page_titles(&self) -> std::collections::BTreeMap<EntityUri, String> {
        panic!("class-2: invariant read RefReadOnlyHomes::read_only_page_titles")
    }
}

#[allow(unused_variables)]
impl RefEditorMirror for NullRef {
    fn active_editor_block(&self) -> Option<EntityUri> {
        panic!("class-2: invariant read RefEditorMirror::active_editor_block")
    }
    fn active_editor_text(&self) -> Option<&str> {
        panic!("class-2: invariant read RefEditorMirror::active_editor_text")
    }
    fn active_editor_cursor(&self) -> Option<usize> {
        panic!("class-2: invariant read RefEditorMirror::active_editor_cursor")
    }
}

#[allow(unused_variables)]
impl RefFocus for NullRef {
    fn navigation_focus_rows(&self) -> Vec<(String, Option<String>)> {
        panic!("class-2: invariant read RefFocus::navigation_focus_rows")
    }
    fn expected_focus_root_rows(&self) -> Vec<(String, Vec<String>)> {
        panic!("class-2: invariant read RefFocus::expected_focus_root_rows")
    }
    fn current_focus(&self, region: CapRegion) -> Option<EntityUri> {
        panic!("class-2: invariant read RefFocus::current_focus")
    }
    fn focused_cursor(&self, region: CapRegion) -> Option<CapCursor> {
        panic!("class-2: invariant read RefFocus::focused_cursor")
    }
}

#[allow(unused_variables)]
impl RefGlobalFocus for NullRef {
    fn global_focused_block(&self) -> Option<EntityUri> {
        panic!("class-2: invariant read RefGlobalFocus::global_focused_block")
    }
}

#[allow(unused_variables)]
impl RefHistoryExpectation for NullRef {
    fn ever_created_ids(&self) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefHistoryExpectation::ever_created_ids")
    }
    fn removed_block_ids(&self) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefHistoryExpectation::removed_block_ids")
    }
    fn min_recorded_op_groups(&self) -> usize {
        panic!("class-2: invariant read RefHistoryExpectation::min_recorded_op_groups")
    }
}

#[allow(unused_variables)]
impl RefJournalFeed for NullRef {
    fn feed_day_pages(&self) -> Vec<EntityUri> {
        panic!("class-2: invariant read RefJournalFeed::feed_day_pages")
    }
}

#[allow(unused_variables)]
impl RefNavHistory for NullRef {
    fn can_go_back(&self, region: holon_api::Region) -> bool {
        panic!("class-2: invariant read RefNavHistory::can_go_back")
    }
    fn can_go_forward(&self, region: holon_api::Region) -> bool {
        panic!("class-2: invariant read RefNavHistory::can_go_forward")
    }
    fn predicts_navigation_focus(&self, block_id: &EntityUri, region: holon_api::Region) -> bool {
        panic!("class-2: invariant read RefNavHistory::predicts_navigation_focus")
    }
    fn predicted_sidebar_navigation_targets(&self) -> Vec<EntityUri> {
        panic!("class-2: invariant read RefNavHistory::predicted_sidebar_navigation_targets")
    }
    fn drawer_is_open(&self, panel_id: &str) -> bool {
        panic!("class-2: invariant read RefNavHistory::drawer_is_open")
    }
    fn home_target(&self) -> Result<EntityUri, String> {
        panic!("class-2: invariant read RefNavHistory::home_target")
    }
    fn last_transition(&self) -> Option<&'static str> {
        panic!("class-2: invariant read RefNavHistory::last_transition")
    }
}

#[allow(unused_variables)]
impl RefIntegrationConnect for NullRef {
    fn integration_connect_timing(&self) -> crate::capabilities::IntegrationConnectTiming {
        panic!("class-2: invariant read RefIntegrationConnect::integration_connect_timing")
    }

    fn integration_peer_answers(&self) -> bool {
        panic!("class-2: invariant read RefIntegrationConnect::integration_peer_answers")
    }
}

#[allow(unused_variables)]
impl RefRemoteListSync for NullRef {
    fn remote_list_expected_rows(&self) -> Vec<Vec<String>> {
        panic!("class-2: invariant read RefRemoteListSync::remote_list_expected_rows")
    }

    fn remote_list_expected_refusals(&self) -> usize {
        panic!("class-2: invariant read RefRemoteListSync::remote_list_expected_refusals")
    }

    fn remote_list_expected_peer_entries(&self) -> Vec<Vec<String>> {
        panic!("class-2: invariant read RefRemoteListSync::remote_list_expected_peer_entries")
    }

    fn remote_list_expected_overwritten(&self) -> Vec<(String, String)> {
        panic!("class-2: invariant read RefRemoteListSync::remote_list_expected_overwritten")
    }
}

#[allow(unused_variables)]
impl RefTypedEntities for NullRef {
    fn typed_entity_schemas(&self) -> Vec<(String, Vec<String>)> {
        panic!("class-2: invariant read RefTypedEntities::typed_entity_schemas")
    }
    fn expected_typed_entity_rows(&self, type_name: &str) -> Vec<Vec<String>> {
        panic!("class-2: invariant read RefTypedEntities::expected_typed_entity_rows")
    }
    fn typed_entity_ids(&self) -> BTreeSet<String> {
        panic!("class-2: invariant read RefTypedEntities::typed_entity_ids")
    }
    fn stored_typed_entity_schemas(&self) -> Vec<(String, Vec<String>)> {
        panic!("class-2: invariant read RefTypedEntities::stored_typed_entity_schemas")
    }
    fn expected_stored_typed_entity_rows(&self, type_name: &str) -> Vec<Vec<String>> {
        panic!("class-2: invariant read RefTypedEntities::expected_stored_typed_entity_rows")
    }
    fn searchable_typed_entities(&self) -> Vec<crate::capabilities::SearchableEntity> {
        panic!("class-2: invariant read RefTypedEntities::searchable_typed_entities")
    }
}

#[allow(unused_variables)]
impl RefLayout for NullRef {
    fn layout_block_ids(&self) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefLayout::layout_block_ids")
    }
    fn profile_block_ids(&self) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefLayout::profile_block_ids")
    }
    fn has_blocks_profile(&self) -> bool {
        panic!("class-2: invariant read RefLayout::has_blocks_profile")
    }
    fn has_user_index_org(&self) -> bool {
        panic!("class-2: invariant read RefLayout::has_user_index_org")
    }
    fn all_block_ids(&self) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefLayout::all_block_ids")
    }
    fn expected_visible_content_ids(&self, region: CapRegion) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefLayout::expected_visible_content_ids")
    }
    fn has_user_documents(&self) -> bool {
        panic!("class-2: invariant read RefLayout::has_user_documents")
    }
    fn region_entity_focused(&self, region: CapRegion) -> bool {
        panic!("class-2: invariant read RefLayout::region_entity_focused")
    }
}

#[allow(unused_variables)]
impl RefSharedView for NullRef {
    fn is_shared(&self) -> bool {
        panic!("class-2: invariant read RefSharedView::is_shared")
    }
    fn receiver_principal(&self) -> String {
        panic!("class-2: invariant read RefSharedView::receiver_principal")
    }
    fn owner_to_receiver_rounds(&self) -> u64 {
        panic!("class-2: invariant read RefSharedView::owner_to_receiver_rounds")
    }
    fn shared_audience(&self) -> Audience {
        panic!("class-2: invariant read RefSharedView::shared_audience")
    }
    fn blocks_delivered_to_receiver(&self) -> std::collections::BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefSharedView::blocks_delivered_to_receiver")
    }
    fn peer_writes_delivered(
        &self,
    ) -> std::collections::BTreeMap<EntityUri, crate::capabilities::PeerWrite> {
        panic!("class-2: invariant read RefSharedView::peer_writes_delivered")
    }
    fn peer_writes_pending(
        &self,
    ) -> std::collections::BTreeMap<EntityUri, crate::capabilities::PeerWrite> {
        panic!("class-2: invariant read RefSharedView::peer_writes_pending")
    }
    fn page_shares(&self) -> std::collections::BTreeMap<EntityUri, crate::capabilities::PageShare> {
        panic!("class-2: invariant read RefSharedView::page_shares")
    }
    fn shareable_pages(&self) -> Vec<EntityUri> {
        panic!("class-2: invariant read RefSharedView::shareable_pages")
    }
    fn receiver_pages(&self) -> Vec<EntityUri> {
        panic!("class-2: invariant read RefSharedView::receiver_pages")
    }
    fn page_share_subtree(&self, _: &EntityUri) -> std::collections::BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefSharedView::page_share_subtree")
    }
}

#[allow(unused_variables)]
impl RefTaskState for NullRef {
    fn task_state_of(&self, id: &EntityUri) -> Option<String> {
        panic!("class-2: invariant read RefTaskState::task_state_of")
    }
    fn accepts_task_state(&self, id: &EntityUri, stored: Option<&str>) -> bool {
        panic!("class-2: invariant read RefTaskState::accepts_task_state")
    }
}

#[allow(unused_variables)]
impl RefToggle for NullRef {
    fn is_expanded(&self, id: &EntityUri) -> bool {
        panic!("class-2: invariant read RefToggle::is_expanded")
    }
}

#[allow(unused_variables)]
impl RefUndoRedoBurned for NullRef {
    fn burned_block_ids(&self) -> BTreeSet<EntityUri> {
        panic!("class-2: invariant read RefUndoRedoBurned::burned_block_ids")
    }
}

#[allow(unused_variables)]
impl RefViewSelection for NullRef {
    fn current_view(&self) -> String {
        panic!("class-2: invariant read RefViewSelection::current_view")
    }
    fn active_render_expr_name(&self, region: CapRegion) -> Option<String> {
        panic!("class-2: invariant read RefViewSelection::active_render_expr_name")
    }
    fn root_render_expr_name(&self) -> Option<String> {
        panic!("class-2: invariant read RefViewSelection::root_render_expr_name")
    }
    fn has_root_render_expr(&self) -> bool {
        panic!("class-2: invariant read RefViewSelection::has_root_render_expr")
    }
    fn root_visible_columns(&self) -> Vec<String> {
        panic!("class-2: invariant read RefViewSelection::root_visible_columns")
    }
    fn main_panel_block_id(&self) -> Option<EntityUri> {
        panic!("class-2: invariant read RefViewSelection::main_panel_block_id")
    }
    fn main_panel_render_expr_name(&self) -> Option<String> {
        panic!("class-2: invariant read RefViewSelection::main_panel_render_expr_name")
    }
}

#[allow(unused_variables)]
impl RefWatch for NullRef {
    fn active_watch_ids(&self) -> Vec<String> {
        panic!("class-2: invariant read RefWatch::active_watch_ids")
    }
    fn expected_watch_rows(&self, query_id: &str) -> Vec<WatchRow> {
        panic!("class-2: invariant read RefWatch::expected_watch_rows")
    }
    fn watch_query_columns(&self, query_id: &str) -> Vec<String> {
        panic!("class-2: invariant read RefWatch::watch_query_columns")
    }
}

/// A reference `CapMap` in which every `Ref*` capability is answered by
/// `NullRef`. Running the invariant catalog against it discovers the
/// class-1 (self-consistency) set: the invariants that complete.
pub fn null_ref_caps() -> CapMap {
    let nr = Arc::new(NullRef);
    let mut caps = CapMap::default();
    caps.insert(nr.clone() as Arc<dyn RefAdvice>);
    caps.insert(nr.clone() as Arc<dyn RefAudience>);
    caps.insert(nr.clone() as Arc<dyn RefBackend>);
    caps.insert(nr.clone() as Arc<dyn RefBlockTree>);
    caps.insert(nr.clone() as Arc<dyn RefClock>);
    caps.insert(nr.clone() as Arc<dyn RefConditions>);
    caps.insert(nr.clone() as Arc<dyn RefCrashHistory>);
    caps.insert(nr.clone() as Arc<dyn crate::capabilities::RefCopies>);
    caps.insert(nr.clone() as Arc<dyn RefDocuments>);
    caps.insert(nr.clone() as Arc<dyn RefEditorMirror>);
    caps.insert(nr.clone() as Arc<dyn RefFocus>);
    caps.insert(nr.clone() as Arc<dyn RefGlobalFocus>);
    caps.insert(nr.clone() as Arc<dyn RefHistoryExpectation>);
    caps.insert(nr.clone() as Arc<dyn RefIntegrationConnect>);
    caps.insert(nr.clone() as Arc<dyn RefJournalFeed>);
    caps.insert(nr.clone() as Arc<dyn RefLayout>);
    caps.insert(nr.clone() as Arc<dyn RefNavHistory>);
    caps.insert(nr.clone() as Arc<dyn RefReadOnlyHomes>);
    caps.insert(nr.clone() as Arc<dyn RefRemoteListSync>);
    caps.insert(nr.clone() as Arc<dyn RefRenderSources>);
    caps.insert(nr.clone() as Arc<dyn RefShapeEdits>);
    caps.insert(nr.clone() as Arc<dyn RefSharedView>);
    caps.insert(nr.clone() as Arc<dyn RefTaskState>);
    caps.insert(nr.clone() as Arc<dyn RefToggle>);
    caps.insert(nr.clone() as Arc<dyn RefTypedEntities>);
    caps.insert(nr.clone() as Arc<dyn RefUndoRedoBurned>);
    caps.insert(nr.clone() as Arc<dyn RefViewSelection>);
    caps.insert(nr as Arc<dyn RefWatch>);
    caps
}

pub fn null_ref_cap_ids() -> Vec<CapId> {
    vec![
        CapId::of::<dyn RefAdvice>(),
        CapId::of::<dyn RefAudience>(),
        CapId::of::<dyn RefBackend>(),
        CapId::of::<dyn RefBlockTree>(),
        CapId::of::<dyn RefClock>(),
        CapId::of::<dyn RefConditions>(),
        CapId::of::<dyn RefCrashHistory>(),
        CapId::of::<dyn crate::capabilities::RefCopies>(),
        CapId::of::<dyn RefDocuments>(),
        CapId::of::<dyn RefEditorMirror>(),
        CapId::of::<dyn RefFocus>(),
        CapId::of::<dyn RefGlobalFocus>(),
        CapId::of::<dyn RefHistoryExpectation>(),
        CapId::of::<dyn RefIntegrationConnect>(),
        CapId::of::<dyn RefJournalFeed>(),
        CapId::of::<dyn RefLayout>(),
        CapId::of::<dyn RefNavHistory>(),
        CapId::of::<dyn RefReadOnlyHomes>(),
        CapId::of::<dyn RefRemoteListSync>(),
        CapId::of::<dyn RefRenderSources>(),
        CapId::of::<dyn RefShapeEdits>(),
        CapId::of::<dyn RefSharedView>(),
        CapId::of::<dyn RefTaskState>(),
        CapId::of::<dyn RefToggle>(),
        CapId::of::<dyn RefTypedEntities>(),
        CapId::of::<dyn RefUndoRedoBurned>(),
        CapId::of::<dyn RefViewSelection>(),
        CapId::of::<dyn RefWatch>(),
    ]
}
