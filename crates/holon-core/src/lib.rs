//! @c4 component
//! @c4 layer Core
//! Pattern: Port
//! @c4 uses holon-api "shared value & operation types" "Rust"
//! @c4 uses holon-macros "entity/operation derive macros" "Rust"
//!
//! Core traits for Holon datasources
//!
//! This crate provides the core traits for datasource operations:
//! - `CrudOperations`: Basic CRUD operations (create, update, delete)
//! - `BlockOperations`: Block-specific operations (indent, outdent, move_block,
//!   etc.)
//! - `TaskOperations`: Task-specific operations (set_state, set_priority,
//!   set_due_date)

pub mod batch_rollback;
pub mod block_op_catalog;
pub mod block_ordering;
pub mod boundary_enforcer;
pub mod canonical_path;
pub mod cell;
pub mod cell_registry;
pub mod conflict_copy;
pub mod consolidator;
pub mod core;
pub mod downstream_projection;
pub mod entity_cache;
pub mod file_format;
pub mod fractional_index;
pub mod integration_attribution;
pub mod memstats;
pub mod operation_log;
pub mod operation_subset;
pub mod publish_errors;
pub mod replica_state;
pub mod resolve_if_bound;
pub mod shape_gate;
pub mod sink_reader;
pub mod sql_cell_registry;
pub mod storage;
pub mod sync_gate;
pub mod text_format;
pub mod traits;
pub mod type_write_rule;
pub mod undo;
pub mod write_tier_gate;

pub use batch_rollback::BatchId;
pub use batch_rollback::BatchRollback;
pub use batch_rollback::LostWrite;
pub use batch_rollback::OpenBatch;
pub use batch_rollback::RollbackRefused;
pub use batch_rollback::RolledBack;
pub use boundary_enforcer::BoundaryEnforcer;
pub use boundary_enforcer::BoundaryRejection;
pub use boundary_enforcer::InertBoundaryEnforcer;
pub use canonical_path::CanonicalPath;
pub use cell_registry::BlockNotInWriteAuthority;
pub use cell_registry::ExitedShare;
pub use cell_registry::ProjectionRead;
pub use cell_registry::RemovingAction;
pub use cell_registry::ShareExitRefused;
pub use cell_registry::TreeDelete;
pub use cell_registry::registry_error;
pub use cell_registry::share_exiting_delete_changes;
pub use consolidator::Consolidator;
pub use consolidator::Delta;
pub use consolidator::EntityChange;
pub use consolidator::Replica;
pub use consolidator::ReplicaId;
pub use consolidator::Seen;
pub use consolidator::Version;
pub use downstream_projection::DownstreamProjection;
pub use downstream_projection::PassHold;
pub use downstream_projection::ProjectionPass;
pub use entity_cache::CacheFactory;
pub use entity_cache::EntityCache;
pub use file_format::DOCUMENT_TITLE_KEY;
pub use file_format::DocumentIdentity;
pub use file_format::FileFormatAdapter;
pub use file_format::FileFormatParseResult;
pub use file_format::FormatRegistry;
pub use file_format::TypedRowSet;
pub use file_format::TypedRowSink;
pub use file_format::WriteTier;
pub use file_format::apply_document_metadata;
pub use publish_errors::PublishErrorTracker;
pub use resolve_if_bound::resolve_all_if_bound_async;
pub use resolve_if_bound::resolve_bound_async;
pub use resolve_if_bound::resolve_if_bound;
pub use resolve_if_bound::resolve_if_bound_async;
pub use shape_gate::ShapeRefused;
pub use shape_gate::ShapeValidators;
pub use sink_reader::SinkReader;
pub use sql_cell_registry::SqlOnlyCellRegistry;
pub use sql_cell_registry::SqlScalarWriteFn;
pub use sync_gate::SyncGate;
pub use sync_gate::SyncGateClosed;
pub use sync_gate::SyncGateState;
pub use sync_gate::SyncGateWatcher;
pub use write_tier_gate::EditRefused;
pub use write_tier_gate::NoReadOnlyDocuments;
pub use write_tier_gate::ReadOnlyDocuments;
pub use write_tier_gate::ReadOnlyHome;
pub use write_tier_gate::ReadOnlyMembers;
pub use write_tier_gate::WRITE_TIER_ENTITY;
pub use write_tier_gate::WriteTierAuthority;

#[cfg(test)]
mod block_operations_tests;

pub use operation_log::OperationLogEntry;
pub use operation_log::OperationStatus;
pub use operation_subset::OperationSubset;
pub use traits::BatchOp;
pub use traits::BlockDataSourceHelpers;
pub use traits::BlockEntity;
pub use traits::BlockOperations;
pub use traits::BlockQueryHelpers;
pub use traits::ChainBreak;
pub use traits::CompletionStateInfo;
pub use traits::CrudAuthority;
pub use traits::CrudOperations;
pub use traits::DataSource;
pub use traits::Delivery;
pub use traits::DeltaFingerprint;
pub use traits::EventOrigin;
pub use traits::FieldDelta;
pub use traits::JoinRefused;
pub use traits::LinesBelowRefused;
pub use traits::MarkOperations;
pub use traits::MatviewHook;
pub use traits::MaybeSendSync;
pub use traits::MoveOperations;
pub use traits::NetAdmission;
pub use traits::OperationLogOperations;
pub use traits::OperationObserver;
pub use traits::OperationProvider;
pub use traits::OperationRegistry;
pub use traits::OperationResult;
pub use traits::OriginTaggedWrites;
pub use traits::OwningPage;
pub use traits::PageBoundaryRefused;
pub use traits::RenameOperations;
pub use traits::Result;
pub use traits::StoredDefinitions;
pub use traits::StoredLine;
pub use traits::StreamProvider;
pub use traits::SyncTokenStore;
pub use traits::SyncableProvider;
pub use traits::TaggedNeighbourhood;
pub use traits::TaskEntity;
pub use traits::TaskOperations;
pub use traits::TextOperations;
pub use traits::TypeWriteAuthority;
pub use traits::UndoAction;
pub use traits::UnknownOperationError;
pub use traits::UnreadableDefinition;
pub use traits::WriteAuthorityReads;
pub use traits::classify_for_net;
pub use traits::generate_sync_operation;
pub use traits::has_sync_fan_out_name;
pub use traits::line_value;
pub use traits::owning_page_by_hops;
pub use traits::rich_content;
pub use traits::rich_content_value;
// Re-export macro-generated operation dispatch functions
pub use traits::{
    __operations_block_operations, __operations_crud_operations, __operations_mark_operations,
    __operations_move_operations, __operations_rename_operations, __operations_task_operations,
    __operations_text_operations,
};
pub use undo::EntryKind;
pub use undo::FieldFingerprint;
pub use undo::Precondition;
pub use undo::TEXT_UNDO_MAX_GROUPS;
pub use undo::TextUndoDelegate;
pub use undo::UndoEntry;
pub use undo::UndoStack;
pub use undo::UndoStateReader;
pub use undo::UndoStore;
pub use undo::verify_precondition;
