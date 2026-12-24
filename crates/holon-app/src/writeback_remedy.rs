//! The remedies of the write-back conditions: an emptied vault file
//! (`AcceptRemoval`, `RewriteFromStore`) and a held share mount file
//! (`DiscardFileEdit`, `KeepFileCopy`, `PublishHere`) fire the net's manual
//! transition for the document. The operation answers `{"accepted":
//! <occurrence>}`; the outcome follows when the net settles that occurrence.

use std::collections::HashMap;
use std::sync::Arc;

use fluxdi::Injector;
use holon_api::EntityName;
use holon_api::OperationDescriptor;
use holon_api::OperationParam;
use holon_api::TypeHint;
use holon_api::Value;
use holon_conditions::condition_profile::OpId;
use holon_core::OperationProvider;
use holon_core::OperationResult;
use holon_core::Result;
use holon_core::storage::types::StorageEntity;
use holon_filesystem::writeback_net;
use holon_net::exec::OccurrenceId;
use holon_orgmode::OrgSyncIdleSignal;

const OPS: [(OpId, &str, &str, &str); 5] = [
    (
        OpId::AcceptRemoval,
        writeback_net::ACCEPT_REMOVAL,
        "Accept the removal",
        "Delete the document's blocks, as the emptied file says. NOT UNDOABLE when the store \
         did not change after the file was emptied; otherwise the store content goes back to \
         the file.",
    ),
    (
        OpId::RewriteFromStore,
        writeback_net::REWRITE_FROM_STORE,
        "Rewrite the file from the store",
        "Write the document's blocks back to the emptied file.",
    ),
    (
        OpId::DiscardFileEdit,
        writeback_net::DISCARD_FILE_EDIT,
        "Discard my file edit",
        "Write the shared page over its held file. NOT UNDOABLE: the file's edits are gone.",
    ),
    (
        OpId::KeepFileCopy,
        writeback_net::KEEP_FILE_COPY,
        "Keep a copy of my file",
        "Keep the held file's text under .holon/kept/ in the vault, then write the shared page \
         over the file.",
    ),
    (
        OpId::PublishHere,
        writeback_net::PUBLISH_HERE,
        "Publish it here",
        "Read the held file in: the blocks of other pages it holds move into the shared page and \
         reach every peer.",
    ),
];

fn descriptor(op: OpId, display_name: &str, description: &str) -> OperationDescriptor {
    OperationDescriptor {
        entity_name: op.entity().into(),
        entity_short_name: op.entity().to_string(),
        id_column: String::new(),
        name: op.op().to_string(),
        display_name: display_name.to_string(),
        description: description.to_string(),
        required_params: vec![OperationParam::from_hint(
            "doc".to_string(),
            TypeHint::String,
            "The document of the file".to_string(),
        )],
        optional_params: vec![],
        affected_fields: vec![],
        target_scope: holon_api::TargetScope::Global,
        // Reached from the condition's remedy slot, never from a block menu.
        menu_exposure: holon_api::MenuExposure::NotListed {
            surface: holon_api::NonMenuSurface::External,
        },
        boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
        trigger: None,
        bound_params: Default::default(),
        marking_delta: holon_api::marking::MarkingDelta::Static { kinds: vec![] },
        guard: holon_api::pattern::OpGuard::None,
        arcs: holon_api::arcs::TransitionArcs::Declared {
            reads: vec![],
            emits: vec![],
        },
    }
}

/// Serves the [`OPS`].
pub struct WritebackRemedyProvider {
    /// `None` in a session without org write-back.
    idle: Option<Arc<OrgSyncIdleSignal>>,
    issued: std::sync::atomic::AtomicU64,
}

impl WritebackRemedyProvider {
    pub fn new(injector: &Injector) -> Self {
        Self {
            idle: holon_core::resolve_if_bound::<OrgSyncIdleSignal>(
                injector,
                "[WritebackRemedyProvider] org idle signal",
            ),
            issued: Default::default(),
        }
    }
}

#[async_trait::async_trait]
impl OperationProvider for WritebackRemedyProvider {
    fn operations(&self) -> Vec<OperationDescriptor> {
        OPS.iter()
            .map(|(op, _, name, description)| descriptor(*op, name, description))
            .collect()
    }

    async fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
    ) -> Result<OperationResult> {
        let (op, transition, _, _) = OPS
            .iter()
            .find(|(op, ..)| *entity_name == EntityName::new(op.entity()) && op_name == op.op())
            .ok_or_else(|| {
                format!("WritebackRemedyProvider: does not serve '{entity_name}::{op_name}'")
            })?;
        let doc = params
            .get("doc")
            .and_then(|v| v.as_string())
            .ok_or_else(|| format!("{}: missing required parameter 'doc'", op.op()))?
            .to_string();
        let idle = self
            .idle
            .as_ref()
            .ok_or_else(|| format!("{}: this session has no org write-back", op.op()))?;
        let n = self
            .issued
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let occurrence = format!("{}:{doc}:{n}", op.op());
        idle.writeback_net()
            .fire(transition, &doc, OccurrenceId::caller(&occurrence))
            .map_err(|e| format!("{} for {doc}: {e}", op.op()))?;
        Ok(OperationResult::declared_irreversible(
            Vec::new(),
            "the write-back net owns the file; its outcome is a file write or a block removal",
        )
        .with_response(Value::Object(HashMap::from([(
            "accepted".to_string(),
            Value::String(occurrence),
        )]))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every op of the write-back entity, by an exhaustive match, so a new
    /// remedy op cannot miss this check.
    fn writeback_ops() -> Vec<OpId> {
        let all = [
            OpId::PairRetryReimport,
            OpId::DropRefusedTypeTable,
            OpId::AcceptRemoval,
            OpId::RewriteFromStore,
            OpId::DiscardFileEdit,
            OpId::KeepFileCopy,
            OpId::PublishHere,
            OpId::CreateDeviceKey,
            OpId::LoadDeviceKey,
        ];
        for op in all {
            match op {
                OpId::PairRetryReimport
                | OpId::DropRefusedTypeTable
                | OpId::AcceptRemoval
                | OpId::RewriteFromStore
                | OpId::DiscardFileEdit
                | OpId::KeepFileCopy
                | OpId::PublishHere
                | OpId::CreateDeviceKey
                | OpId::LoadDeviceKey => {}
            }
        }
        all.into_iter()
            .filter(|op| op.entity() == "writeback")
            .collect()
    }

    /// Each remedy button of a write-back condition reaches a net transition.
    /// Exhaustive over the closed `OpId` set, so not a PBT.
    /// Gate: nextest (holon-app lib).
    #[test]
    fn every_writeback_remedy_is_served() {
        let served: Vec<OpId> = OPS.iter().map(|(op, ..)| *op).collect();
        let unserved: Vec<OpId> = writeback_ops()
            .into_iter()
            .filter(|op| !served.contains(op))
            .collect();
        assert!(unserved.is_empty(), "no provider serves {unserved:?}");
    }
}
