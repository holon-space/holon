//! `inv-share-mount-carries-page-identity` — a shared page is ONE row on each
//! peer, under the page's own id, carrying the page's own fields.
//!
//! @pbt oracle model — the sharing overlay's page shares vs. both peers'
//!   `block_raw`, with the owner's row as the field reference.
//! @pbt covers two-instance-page-share — a page share that projects a mount row
//!   under a fresh id, drops the page's own row, or copies only part of the
//!   page's fields onto the mount; a stamp the owner's rows keep after the
//!   share ended.
//!
//! The mount node is the receiver's PLACEMENT record (Overlay proposal §2): it
//! decides where the page hangs, never what the page is. So the row a reader
//! sees is the page itself — same id on both peers, the owner's properties and
//! tags, and no row anywhere that names the mount.

use std::collections::BTreeSet;

use holon_api::share_props::SHARE_ROLE_MOUNT;
use holon_api::share_props::SHARE_ROLE_PROPERTY;
use holon_api::share_props::SHARED_TREE_ID_PROPERTY;
use holon_pbt_core::capabilities::PageShare;
use holon_pbt_core::capabilities::RefSharedView;
use holon_pbt_core::capabilities::SutBackend;
use holon_pbt_core::capabilities::SutReceiverBackend;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

pub struct InvShareMountCarriesPageIdentity;

impl InvShareMountCarriesPageIdentity {
    pub const ID: InvariantId = InvariantId("inv-share-mount-carries-page-identity");
}

fn property_str(block: &holon_api::Block, key: &str) -> Option<String> {
    block
        .properties_map()
        .get(key)
        .and_then(|v| v.as_string().map(str::to_string))
}

/// The blocks of one page share: the page and everything below it in the
/// model, or, once the share ended, the copy the receiver keeps.
pub fn page_share_members<R: RefSharedView>(
    ref_: &R,
    page: &holon_api::EntityUri,
    share: &PageShare,
) -> BTreeSet<holon_api::EntityUri> {
    match &share.ended {
        Some(copy) => copy.keys().cloned().collect(),
        None => ref_.page_share_subtree(page),
    }
}

/// Every block the model puts in a page share the RECEIVER still holds.
pub fn held_page_share_members<R: RefSharedView>(ref_: &R) -> BTreeSet<holon_api::EntityUri> {
    ref_.page_shares()
        .into_iter()
        .filter(|(_, share)| !share.left)
        .flat_map(|(page, share)| page_share_members(ref_, &page, &share))
        .collect()
}

/// Every block the model puts in any page share the OWNER has not ended — the
/// owner keeps sharing a page the receiver left.
fn owned_page_share_members<R: RefSharedView>(ref_: &R) -> BTreeSet<holon_api::EntityUri> {
    ref_.page_shares()
        .into_iter()
        .filter(|(_, share)| share.ended.is_none())
        .flat_map(|(page, _)| ref_.page_share_subtree(&page))
        .collect()
}

/// A row stamped as a share's member that the model puts in no share: the
/// stamp decides which rows the share projection owns, so a stray one is a
/// row the projection claims without cause.
fn stray_stamp<'a>(
    rows: &'a [holon_api::Block],
    members: &BTreeSet<holon_api::EntityUri>,
) -> Option<&'a holon_api::Block> {
    rows.iter()
        .find(|b| !members.contains(&b.id) && property_str(b, SHARED_TREE_ID_PROPERTY).is_some())
}

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvShareMountCarriesPageIdentity
where
    R: RefSharedView,
    S: SutReceiverBackend + SutBackend,
{
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, ref_: &R, sut: &S) -> InvariantResult {
        let owner = sut.block_raw_snapshot().await;
        let receiver = sut.receiver_block_raw_snapshot().await;
        for (side, rows, members) in [
            ("owner", &owner, owned_page_share_members(ref_)),
            ("receiver", &receiver, held_page_share_members(ref_)),
        ] {
            if let Some(stray) = stray_stamp(rows, &members) {
                return InvariantResult::Fail(format!(
                    "[inv-share-mount-carries-page-identity] the {side}'s {} {:?} is stamped \
                     `{SHARED_TREE_ID_PROPERTY}` = {:?}, but the model puts it in no share the \
                     {side} holds",
                    stray.id,
                    stray.content,
                    property_str(stray, SHARED_TREE_ID_PROPERTY)
                ));
            }
        }

        let shares: Vec<_> = ref_
            .page_shares()
            .into_iter()
            .filter(|(_, share)| !share.left)
            .collect();
        if shares.is_empty() {
            return InvariantResult::Skipped(
                "the receiver holds no per-page share (and no row carries a stray share stamp)"
                    .into(),
            );
        }
        let owner_ids: BTreeSet<_> = owner.iter().map(|b| b.id.clone()).collect();

        for (page, share) in &shares {
            for (side, rows) in [("owner", &owner), ("receiver", &receiver)] {
                let named: Vec<_> = rows.iter().filter(|b| &b.id == page).collect();
                if named.len() != 1 {
                    let mounts: Vec<String> = rows
                        .iter()
                        .filter(|b| {
                            property_str(b, SHARE_ROLE_PROPERTY).as_deref()
                                == Some(SHARE_ROLE_MOUNT)
                        })
                        .map(|b| format!("{} {:?}", b.id, b.content))
                        .collect();
                    return InvariantResult::Fail(format!(
                        "[inv-share-mount-carries-page-identity] the {side} holds {} row(s) with \
                         the shared page's id {page}, expected exactly one. Mount rows it holds \
                         instead: {mounts:?}",
                        named.len()
                    ));
                }
            }
            if share.ended.is_some() {
                // The two sides are two pages now: neither owes the other a
                // field.
                continue;
            }
            let owner_row = owner
                .iter()
                .find(|b| &b.id == page)
                .expect("exactly one owner row was just checked");
            let receiver_row = receiver
                .iter()
                .find(|b| &b.id == page)
                .expect("exactly one receiver row was just checked");

            let Some(stid) = property_str(receiver_row, SHARED_TREE_ID_PROPERTY) else {
                return InvariantResult::Fail(format!(
                    "[inv-share-mount-carries-page-identity] the receiver's row {page} carries no \
                     `{SHARED_TREE_ID_PROPERTY}`, so nothing ties it to the share it came from"
                ));
            };

            if receiver_row.content != owner_row.content {
                return InvariantResult::Fail(format!(
                    "[inv-share-mount-carries-page-identity] the receiver's {page} is titled {:?}, \
                     the owner's {:?}",
                    receiver_row.content, owner_row.content
                ));
            }
            if receiver_row.tags != owner_row.tags {
                return InvariantResult::Fail(format!(
                    "[inv-share-mount-carries-page-identity] the receiver's {page} carries tags \
                     {:?}, the owner's {:?}",
                    receiver_row.tags, owner_row.tags
                ));
            }
            // Every owner property, `todo_keywords` included: a page share
            // carries the page's `#+TODO` vocabulary, which the keystone's
            // block comparison strips as internal.
            let receiver_props = receiver_row.properties_map();
            for (key, value) in owner_row.properties_map() {
                if receiver_props.get(&key) != Some(&value) {
                    return InvariantResult::Fail(format!(
                        "[inv-share-mount-carries-page-identity] the owner's {page} carries \
                         property {key} = {value:?}, the receiver's carries {:?}",
                        receiver_props.get(&key)
                    ));
                }
            }

            let members = ref_.page_share_subtree(page);
            for (side, rows) in [("owner", &owner), ("receiver", &receiver)] {
                if let Some(unstamped) = rows
                    .iter()
                    .filter(|b| members.contains(&b.id))
                    .find(|b| property_str(b, SHARED_TREE_ID_PROPERTY).as_deref() != Some(&stid))
                {
                    return InvariantResult::Fail(format!(
                        "[inv-share-mount-carries-page-identity] the {side}'s {} sits in the share \
                         of {page} but is stamped {:?}, not the share's {stid:?}",
                        unstamped.id,
                        property_str(unstamped, SHARED_TREE_ID_PROPERTY)
                    ));
                }
                let share_rows: Vec<_> = rows
                    .iter()
                    .filter(|b| property_str(b, SHARED_TREE_ID_PROPERTY) == Some(stid.clone()))
                    .collect();
                if let Some(mount) = share_rows.iter().find(|b| {
                    property_str(b, SHARE_ROLE_PROPERTY).as_deref() == Some(SHARE_ROLE_MOUNT)
                }) {
                    return InvariantResult::Fail(format!(
                        "[inv-share-mount-carries-page-identity] the {side} projects the mount of \
                         the share of {page} as its own row {} {:?} — the mount is a placement \
                         record, never a block",
                        mount.id, mount.content
                    ));
                }
                if side == "receiver"
                    && let Some(fresh) = share_rows.iter().find(|b| !owner_ids.contains(&b.id))
                {
                    return InvariantResult::Fail(format!(
                        "[inv-share-mount-carries-page-identity] the receiver holds {} {:?} in the \
                         share of {page}, an id the owner does not hold — a share must carry the \
                         owner's ids, never mint its own",
                        fresh.id, fresh.content
                    ));
                }
            }
        }
        InvariantResult::Ok
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use holon_api::Block;
    use holon_api::EntityUri;
    use holon_pbt_core::capabilities::Audience;
    use holon_pbt_core::capabilities::PageShare;
    use holon_pbt_core::capabilities::PeerWrite;

    use super::*;

    fn page() -> EntityUri {
        EntityUri::block("page")
    }

    fn child() -> EntityUri {
        EntityUri::block("child")
    }

    /// One page with one line, shared and held by both sides.
    struct Model;

    impl RefSharedView for Model {
        fn page_shares(&self) -> BTreeMap<EntityUri, PageShare> {
            let share = PageShare {
                receiver_parent: EntityUri::no_parent(),
                owner_parent: EntityUri::no_parent(),
                moved: false,
                left: false,
                ended: None,
            };
            BTreeMap::from([(page(), share)])
        }
        fn page_share_subtree(&self, _: &EntityUri) -> BTreeSet<EntityUri> {
            BTreeSet::from([page(), child()])
        }
        fn is_shared(&self) -> bool {
            unreachable!()
        }
        fn receiver_principal(&self) -> String {
            unreachable!()
        }
        fn owner_to_receiver_rounds(&self) -> u64 {
            unreachable!()
        }
        fn shared_audience(&self) -> Audience {
            unreachable!()
        }
        fn blocks_delivered_to_receiver(&self) -> BTreeSet<EntityUri> {
            unreachable!()
        }
        fn peer_writes_delivered(&self) -> BTreeMap<EntityUri, PeerWrite> {
            unreachable!()
        }
        fn peer_writes_pending(&self) -> BTreeMap<EntityUri, PeerWrite> {
            unreachable!()
        }
        fn shareable_pages(&self) -> Vec<EntityUri> {
            unreachable!()
        }
        fn receiver_pages(&self) -> Vec<EntityUri> {
            unreachable!()
        }
    }

    struct Rows {
        owner: Vec<Block>,
        receiver: Vec<Block>,
    }

    #[async_trait::async_trait(?Send)]
    impl SutBackend for Rows {
        async fn block_raw_snapshot(&self) -> Vec<Block> {
            self.owner.clone()
        }
        async fn live_block_snapshot(&self) -> Vec<Block> {
            unreachable!()
        }
        async fn live_focus_root_rows(&self) -> Vec<(String, String)> {
            unreachable!()
        }
    }

    #[async_trait::async_trait(?Send)]
    impl SutReceiverBackend for Rows {
        async fn receiver_block_raw_snapshot(&self) -> Vec<Block> {
            self.receiver.clone()
        }
        async fn receiver_block_ids(&self) -> BTreeSet<EntityUri> {
            unreachable!()
        }
        async fn receiver_org_block_ids(&self) -> BTreeSet<EntityUri> {
            unreachable!()
        }
        async fn owner_block_ids(&self) -> BTreeSet<EntityUri> {
            unreachable!()
        }
        async fn owner_block_ids_at_last_round(&self) -> BTreeSet<EntityUri> {
            unreachable!()
        }
        async fn receiver_boot_block_ids(&self) -> BTreeSet<EntityUri> {
            unreachable!()
        }
        async fn owner_org_block_ids(&self) -> BTreeSet<EntityUri> {
            unreachable!()
        }
        async fn crdt_converged(&self) -> Option<bool> {
            unreachable!()
        }
        async fn receiver_row_sort_key(&self, _: &EntityUri) -> Option<String> {
            unreachable!()
        }
        async fn receiver_placement_sort_key(&self, _: &EntityUri) -> Option<String> {
            unreachable!()
        }
        async fn receiver_authority_parent(&self, _: &EntityUri) -> Option<EntityUri> {
            unreachable!()
        }
    }

    /// The rows of one side; bit `n` of `lost` takes the share id from row `n`.
    fn side(lost: u8) -> Vec<Block> {
        [(page(), EntityUri::no_parent()), (child(), page())]
            .into_iter()
            .enumerate()
            .map(|(n, (id, parent))| {
                let mut row = Block::new_text(id, parent, "text");
                if lost & (1 << n) == 0 {
                    row.set_property(SHARED_TREE_ID_PROPERTY, "tree");
                }
                row
            })
            .collect()
    }

    /// No file shows the id of a share, so this judge alone finds a row that
    /// lost it. All 16 sets of lost rows, not a property test.
    #[tokio::test]
    async fn a_row_that_lost_its_share_is_found_on_each_side() {
        for lost in 0..16u8 {
            let rows = Rows {
                owner: side(lost & 3),
                receiver: side(lost >> 2),
            };
            let verdict = InvShareMountCarriesPageIdentity.check(&Model, &rows).await;
            assert_eq!(
                matches!(verdict, InvariantResult::Ok),
                lost == 0,
                "lost {lost:04b}: {verdict:?}"
            );
        }
    }
}
