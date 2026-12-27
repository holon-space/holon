//! The rows of the lines in the projected block table.
//!
//! A line that comes into a document before the document that it left has
//! projected its deletion stops the projection of a share: the guard against
//! foreign ids refuses that deletion.

use std::collections::HashSet;

use anyhow::Context;
use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::share_props::SHARED_TREE_ID_PROPERTY;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_turso::turso::DbHandle;

use super::old_lines::known_ids;
use super::reader::Reader;

/// The block table that the documents are projected into.
#[async_trait]
pub trait ProjectedRows: Send + Sync {
    /// Those of `ids` whose row was written by the projection of a share.
    async fn of_shares(&self, ids: &[EntityUri]) -> anyhow::Result<HashSet<EntityUri>>;
}

const IDS_IN_ONE_READ: usize = 500;

#[async_trait]
impl ProjectedRows for DbHandle {
    async fn of_shares(&self, ids: &[EntityUri]) -> anyhow::Result<HashSet<EntityUri>> {
        let mut found = HashSet::new();
        for ids in ids.chunks(IDS_IN_ONE_READ) {
            let marks = vec!["?"; ids.len()].join(", ");
            let params = ids
                .iter()
                .map(|id| turso::Value::Text(id.to_string()))
                .collect();
            let rows = self
                .query_positional(
                    // No JSON function: one damaged value would stop the read.
                    &format!(
                        "SELECT id FROM block_raw WHERE id IN ({marks}) \
                         AND instr(properties, '\"{SHARED_TREE_ID_PROPERTY}\"') > 0"
                    ),
                    params,
                )
                .await
                .context("read which lines have a row of a share")?;
            for row in rows {
                match row.get("id") {
                    // ALLOW(entity_uri_from_raw): the id column of the block
                    // table.
                    Some(Value::String(id)) => found.insert(EntityUri::from_raw(id)),
                    other => anyhow::bail!("a row of the block table has the id {other:?}"),
                };
            }
        }
        Ok(found)
    }
}

pub(super) fn created(change: &StoreChange) -> Vec<EntityUri> {
    let id = |w: &BlockWrite| match w {
        BlockWrite::Create { block, .. } => Some(block.block.id.clone()),
        BlockWrite::SetField { .. } | BlockWrite::Move { .. } | BlockWrite::Delete(_) => None,
    };
    change.writes.iter().filter_map(id).collect()
}

/// The ids that a write of `change` creates while a mounted share other than
/// its document still has their row. `readers` holds every loaded document, the
/// global one first.
pub(super) fn not_left_yet(
    readers: &[Reader],
    change: &StoreChange,
    share_rows: &HashSet<EntityUri>,
) -> anyhow::Result<Vec<EntityUri>> {
    let mut asked = created(change);
    asked.retain(|id| share_rows.contains(id));
    let others = |r: &&Reader| r.name != change.doc;
    let known = known_in_shares(readers, &asked, others)?;
    asked.retain(|id| known.contains(id));
    asked.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    Ok(asked)
}

/// Whether a mounted share deleted one of `share_rows`, so that its projection
/// has to take the row away.
pub(super) fn one_was_deleted(
    readers: &[Reader],
    share_rows: &HashSet<EntityUri>,
) -> anyhow::Result<bool> {
    let mut gone = Vec::new();
    'ids: for id in share_rows {
        for r in readers {
            if r.block_node(id)?.is_some() {
                continue 'ids;
            }
        }
        gone.push(id.clone());
    }
    Ok(!known_in_shares(readers, &gone, |_| true)?.is_empty())
}

/// Those of `ids` that a mounted share has, also as a deleted line.
fn known_in_shares(
    readers: &[Reader],
    ids: &[EntityUri],
    of: impl Fn(&&Reader) -> bool,
) -> anyhow::Result<HashSet<EntityUri>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let mounted = readers[0].live_shares()?;
    let ids = ids.iter().cloned().collect();
    Ok(readers
        .iter()
        .filter(of)
        .filter(|r| matches!(&r.name, StoreDoc::Share(id) if mounted.contains(id)))
        .flat_map(|r| known_ids(r, &ids))
        .collect())
}
