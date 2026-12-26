//! The steps by which an owner stops a share and keeps its page. Each step
//! stands alone; `unshare` holds their order.

use super::*;
#[cfg(test)]
use crate::iroh_advertiser::holds::Hold;
use crate::loro_document::LoroDocument;

/// Why `unshare` leaves a share as it is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnshareRefusal {
    #[error(
        "cannot stop sharing {page}: its document is not loaded, so its lines cannot be kept. \
         The page stays as it is. Start Holon again, then try again."
    )]
    NotLoaded { page: String },
    #[error(
        "cannot stop sharing {page}: its file is held. {hold}. The page is still shared and \
         nothing changed. End the hold first: use \"Discard my file edit\", \"Keep a copy of my \
         file\" or, if the notice of the hold offers it, \"Publish it here\"; or correct the \
         file. Then try again."
    )]
    FileHeld { page: String, hold: String },
    #[error(
        "cannot stop sharing {page} (share {share}): {step}: {failures}. It is still shared and \
         stays as it is; try again."
    )]
    StillShared {
        page: String,
        share: SharedTreeId,
        step: &'static str,
        failures: String,
    },
}

/// The share ended and its lines are at home, but its last saves failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{page} is no longer shared (share {share}) and its lines stay on this device, but the end of \
     the share's saves failed: {failures}"
)]
pub struct SavesEndFailed {
    pub page: String,
    pub share: SharedTreeId,
    pub failures: String,
}

/// The share has an edit that its last projection pass did not see.
#[derive(Debug, thiserror::Error)]
#[error("the share was edited after its rows were written")]
pub(super) struct EditedSinceProjected;

impl LoroShareBackend {
    #[cfg(test)]
    pub(super) async fn hold_before(&self, step: UnshareStep) {
        if let Some(identity) = self.identity.ready() {
            let holds = identity.advertiser().holds();
            holds.at(Hold::OwnerUnshare(step)).await;
        }
    }

    /// An end while the file of the shared `page` is held would make the file
    /// an ordinary one, for which the hold's exits do not work.
    pub(super) async fn refuse_held_file(&self, page: &str) -> Result<()> {
        let Some(holds) = &self.share_file_holds else {
            return Ok(());
        };
        let hold = holds
            .hold_of(&EntityUri::parse(page)?)
            .await
            .map_err(|e| err(format!("ask whether the file of {page} is held: {e:#}")))?;
        match hold {
            Some(hold) => Err(Box::new(UnshareRefusal::FileHeld {
                page: page.to_string(),
                hold,
            })),
            None => Ok(()),
        }
    }

    /// End all network work of the share and wait for it: afterwards no guest
    /// writes to its document. Answers what failed; everything has ended then
    /// too.
    pub(super) async fn end_network(&self, shared_tree_id: &SharedTreeId) -> Vec<String> {
        let sync = self.sync_workers.write().await.remove(shared_tree_id);
        let mut failures = cancel_workers(sync.map(|w| w.handle)).await;

        // Before the endpoint drops the share: a round that goes on would dial
        // the next peer after the drop, and the last dial of an ended kick is
        // ended by that drop.
        let kicks: Vec<_> = self
            .kicks
            .lock()
            .unwrap()
            .extract_if(.., |(id, _)| id == shared_tree_id)
            .collect();
        failures.extend(end_kicks(kicks).await);

        // A share whose roster could not be rebuilt at rehydration is loaded
        // unadvertised.
        if let Some(identity) = self.identity.ready() {
            failures.extend(self.stop_serving(&identity, shared_tree_id).await);
        } else {
            failures.extend(self.end_admissions(shared_tree_id).await);
        }
        failures
    }

    /// Serve and sync the share again, for a share that stays.
    pub(super) async fn resume_network(&self, shared_tree_id: &SharedTreeId, doc: &Arc<LoroDoc>) {
        if let Some(identity) = self.identity.ready() {
            let share = LoadedShare {
                shared_tree_id: shared_tree_id.clone(),
                doc: doc.clone(),
            };
            self.start_share_network(&identity, vec![share]).await;
        }
    }

    /// The share's projection into SQL; `None` without a SQL store.
    pub(super) async fn projection_of(
        &self,
        shared_tree_id: &SharedTreeId,
    ) -> Option<Arc<ShareProjection>> {
        let workers = self.projection_workers.read().await;
        workers
            .get(shared_tree_id.as_str())
            .map(|worker| worker.projection.clone())
    }

    /// End the share's projection into SQL and wait for it. An edit in its
    /// debounce window does not reach the rows.
    pub(super) async fn end_projection(&self, shared_tree_id: &SharedTreeId) -> Vec<String> {
        let projection = self
            .projection_workers
            .write()
            .await
            .remove(shared_tree_id.as_str());
        cancel_workers(
            projection
                .into_iter()
                .flat_map(|worker| [worker.content, worker.placement]),
        )
        .await
    }

    /// End the share's snapshot saves and wait for them.
    pub(super) async fn end_saves(&self, shared_tree_id: &SharedTreeId) -> Vec<String> {
        let save = self.save_workers.write().await.remove(shared_tree_id);
        cancel_workers(save.map(|w| w.handle)).await
    }

    /// Project the share's rows again, for a share that stays.
    pub(super) async fn resume_projection(
        &self,
        shared_tree_id: &SharedTreeId,
        doc: &Arc<LoroDoc>,
    ) -> Result<()> {
        self.attach_projection_worker(shared_tree_id.to_string(), doc.clone())
            .await?;
        self.project_descendants_to_sql(doc, shared_tree_id).await
    }

    /// Move the share's lines into the main document, to the place of `mount`,
    /// in one write batch. The share's document is closed and unregistered
    /// under the same guards, so each line has one home at every moment.
    /// Answers the id of the root line; `None` for a share without a line,
    /// because any of its devices can delete the root of a shared block. A
    /// batch that is taken back on two devices makes that root twice.
    /// Refused with [`EditedSinceProjected`] when the share is not at
    /// `projected` any more.
    pub(super) fn take_lines_home(
        &self,
        collab: &LoroDocument,
        mount: TreeID,
        info: &shared_tree::MountInfo,
        shared: &Arc<LoroDoc>,
        projected: &loro::Frontiers,
    ) -> anyhow::Result<Option<String>> {
        let shared_tree_id = &info.shared_tree_id;
        let shared = LoroDocument::from_existing(shared.clone(), shared_tree_id.to_string());
        // Main document first: the LOCK ORDER of `doc_lock`.
        collab.with_write(WriteOrigin::ShareLifecycle, |txn| {
            shared.close_after(|source| {
                if source.oplog_frontiers() != *projected {
                    return Err(EditedSinceProjected.into());
                }
                let mut roots = source.get_tree(crate::loro_backend::TREE_NAME).roots();
                roots.sort_by_key(|root| *root != info.shared_root);
                let tree = txn.doc().get_tree(crate::loro_backend::TREE_NAME);
                let parent = tree
                    .parent(mount)
                    .ok_or_else(|| anyhow::anyhow!("mount {mount:?} has no parent"))?;
                let index = tree
                    .children(parent)
                    .and_then(|brothers| brothers.iter().position(|b| *b == mount))
                    .ok_or_else(|| anyhow::anyhow!("mount {mount:?} is not under {parent:?}"))?;
                let root = crate::subtree_copy::copy_subtrees(source, &roots, txn, parent, index)?;
                delete_mount(txn.doc(), mount)?;
                #[cfg(test)]
                if let Some(identity) = self.identity.ready() {
                    let holds = identity.advertiser().holds();
                    holds.at_blocking(Hold::OwnerUnshare(UnshareStep::CommitLines));
                }
                txn.commit();
                self.manager.remove(shared_tree_id);
                root.map(|root| {
                    read_stable_id(&tree, root)
                        .map(|id| block_uri_from_bare(&id))
                        .ok_or_else(|| anyhow::anyhow!("the copied root {root:?} has no id"))
                })
                .transpose()
            })
        })
    }

    /// Save the main document; a failure is also a notice about `subject`.
    pub(super) async fn save_main_document(&self, subject: &str) -> Result<()> {
        if let Err(e) = self.store.read().await.save_all().await {
            self.degraded_bus.emit(Condition {
                subject: subject.to_string(),
                reason: ConditionKind::SnapshotSaveFailed(format!(
                    "global doc save_all failed after unshare: {e:#}"
                )),
            });
            return Err(err(format!("global doc save_all after unshare: {e:#}")));
        }
        Ok(())
    }

    /// Bring the main document's rows into SQL, also the rows that the share's
    /// projection wrote before.
    pub(super) async fn project_main_document(&self) -> Result<()> {
        let Some(projection) = self.downstream_projection.as_ref() else {
            return Ok(());
        };
        let pass = projection
            .flush_against_sink()
            .await
            .map_err(|e| err(format!("project the kept page: {e:#}")))?;
        if pass.withheld() > 0 {
            return Err(err(format!(
                "the global projection withheld {} FK-ungrounded op(s), so the kept page did not \
                 reach SQL",
                pass.withheld()
            )));
        }
        Ok(())
    }

    /// Delete one row of the block table.
    pub(super) async fn delete_row(&self, id: &str) -> Result<()> {
        let Some(sql_ops) = self.sql_ops.as_ref() else {
            return Ok(());
        };
        let mut params = StorageEntity::new();
        params.insert("id".into(), Value::String(id.to_string()));
        sql_ops
            .execute_operation(&EntityName::new("block"), "delete", params)
            .await
            .map_err(|e| err(format!("unshare: delete row {id} from SQL: {e}")))?;
        Ok(())
    }

    /// Delete what this device holds of the share outside its documents: the
    /// snapshot with its roster sidecar, and the capability secret, without
    /// which every ticket ever issued for the share is inert.
    pub(super) async fn forget_share(&self, shared_tree_id: &SharedTreeId) -> Result<()> {
        self.snapshot_store
            .delete_snapshot(shared_tree_id)
            .map_err(|e| err(format!("delete_snapshot({shared_tree_id}): {e:#}")))?;
        self.credentials
            .forget_capability(shared_tree_id)
            .await
            .map_err(|e| err(format!("revoke the capability for {shared_tree_id}: {e:#}")))?;
        Ok(())
    }
}

async fn cancel_workers(
    handles: impl IntoIterator<Item = DebouncedCommitWorkerHandle>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for handle in handles {
        if let Err(e) = handle.cancel().await {
            failures.push(e.to_string());
        }
    }
    failures
}

/// Delete `mount` and its containers from the main document.
pub(super) fn delete_mount(doc: &LoroDoc, mount: TreeID) -> anyhow::Result<()> {
    let tree = doc.get_tree(crate::loro_backend::TREE_NAME);
    // Name the mount's root containers BEFORE the delete: the delete cascades
    // and a gone node no longer names its roots. Without the purge they
    // outlive it, holding their content in every export of the document.
    let roots = crate::deleted_container_purge::subtree_roots(&tree, mount)
        .map_err(|e| anyhow::anyhow!("collect mount node roots to purge: {e:#}"))?;
    tree.delete(mount)
        .map_err(|e| anyhow::anyhow!("delete mount node {mount:?}: {e:#}"))?;
    crate::deleted_container_purge::purge_roots(doc, &roots)
        .map_err(|e| anyhow::anyhow!("purge mount node containers: {e:#}"))
}
