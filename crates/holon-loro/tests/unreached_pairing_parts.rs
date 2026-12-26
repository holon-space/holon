//! The parts of a `DevicePairing` for a pair that is refused before it writes:
//! each call panics.

use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use holon_core::DownstreamProjection;
use holon_core::ProjectionPass;
use holon_core::Result;
use holon_core::block_ordering::BlockCreateRequest;
use holon_core::block_ordering::BlockOrdering;

pub struct UnreachedParts;

const REIMPORT: &str = "the refused pair reached the re-import";
const PROJECTION: &str = "the refused pair reached the projection";

#[async_trait]
impl BlockOrdering for UnreachedParts {
    async fn create_in_tree_batch(&self, _: &[BlockCreateRequest]) -> Result<Vec<bool>> {
        panic!("{REIMPORT}")
    }
    async fn place(&self, _: &EntityUri, _: &EntityUri, _: Option<&EntityUri>) -> Result<()> {
        panic!("{REIMPORT}")
    }
    async fn prev_sibling(&self, _: &EntityUri) -> Result<Option<EntityUri>> {
        panic!("{REIMPORT}")
    }
    async fn next_sibling(&self, _: &EntityUri) -> Result<Option<EntityUri>> {
        panic!("{REIMPORT}")
    }
    async fn first_child(&self, _: &EntityUri) -> Result<Option<EntityUri>> {
        panic!("{REIMPORT}")
    }
    async fn last_child(&self, _: &EntityUri) -> Result<Option<EntityUri>> {
        panic!("{REIMPORT}")
    }
    async fn children(&self, _: &EntityUri) -> Result<Vec<EntityUri>> {
        panic!("{REIMPORT}")
    }
    async fn update_in_tree(&self, _: StorageEntity) -> Result<()> {
        panic!("{REIMPORT}")
    }
    async fn delete_in_tree(&self, _: StorageEntity) -> Result<()> {
        panic!("{REIMPORT}")
    }
}

#[async_trait]
impl DownstreamProjection for UnreachedParts {
    async fn flush(&self) -> Result<ProjectionPass> {
        panic!("{PROJECTION}")
    }
    async fn flush_against_sink(&self) -> Result<ProjectionPass> {
        panic!("{PROJECTION}")
    }
    fn disclose_degraded(&self, why: String) {
        panic!("{PROJECTION}: {why}")
    }
    async fn consolidator_behind_sink(&self) -> Result<bool> {
        panic!("{PROJECTION}")
    }
}
