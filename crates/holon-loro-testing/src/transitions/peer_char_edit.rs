//! Transition: insert or delete letters in a block's text on a peer.
//!
//! @pbt rung external
//!   edits a block's LoroText on a peer's LoroDoc directly (CRDT stimulus).
//! @pbt covers loro-char-merge — a peer's letter edit beside a primary write of
//! the same block

use holon_pbt_core::TransitionFactory;
use holon_pbt_core::TransitionRef;
#[cfg(feature = "otel-testing")]
use holon_pbt_core::budget::ExpectedSql;
use holon_pbt_core::capabilities::RefLifecycle;
use holon_pbt_core::capabilities::RefPeers;
use holon_pbt_core::capabilities::RefPeersMut;
use holon_pbt_core::capabilities::TextOp;
use holon_pbt_core::validation::Reason;
use holon_pbt_core::validation::check;
use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use validated::Validated;

/// Edit a block's LoroText container on a peer at the character level.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, holon_macros::StepVocabulary)]
#[step_template("peer {peer_idx} edits block {block_id} with {op}")]
pub struct PeerCharEdit {
    pub peer_idx: usize,
    pub block_id: String,
    pub op: TextOp,
}

impl PeerCharEdit {
    /// The edits that fit a block text of `len` chars.
    pub fn strategy(peer_idx: usize, block_id: String, len: usize) -> BoxedStrategy<Self> {
        let insert = (0..=len, "[a-z ]{1,3}").prop_map(|(pos_codepoint, text)| TextOp::Insert {
            pos_codepoint,
            text,
        });
        let op = if len == 0 {
            insert.boxed()
        } else {
            let delete = (0..len)
                .prop_flat_map(move |pos| (Just(pos), 1..=len - pos))
                .prop_map(|(pos_codepoint, len_codepoint)| TextOp::Delete {
                    pos_codepoint,
                    len_codepoint,
                });
            prop_oneof![insert, delete].boxed()
        };
        op.prop_map(move |op| Self {
            peer_idx,
            block_id: block_id.clone(),
            op,
        })
        .boxed()
    }
}

impl<R: RefLifecycle + RefPeers + RefPeersMut> TransitionFactory<R> for PeerCharEdit {
    fn required_caps() -> Vec<::holon_pbt_core::composition::CapId> {
        Self::declared_caps()
    }

    type Reason = Reason;
    fn required_wiring() -> ::holon_pbt_core::RequiredWiring {
        ::holon_pbt_core::RequiredWiring::HasStorage(::holon_pbt_core::StorageAdapter::Loro)
    }

    fn weighted_generator(state: &R) -> Validated<(u32, BoxedStrategy<Self>), Reason> {
        let checks: Vec<Validated<(), Reason>> = vec![
            check(state.app_started(), Reason::AppNotStarted),
            check(state.enable_loro(), Reason::LoroRequiredForPeers),
            check(state.peers_len() > 0, Reason::NoPeersAvailable),
        ];
        let merged: Validated<Vec<()>, Reason> = checks.into_iter().collect();
        if merged.is_fail() {
            return merged.map(|_| unreachable!());
        }
        let blocks: Vec<(usize, String, usize)> = (0..state.peers_len())
            .flat_map(|idx| {
                state.peer_block_stable_ids(idx).into_iter().map(move |id| {
                    let content = state
                        .peer_block_content(idx, &id)
                        .unwrap_or_else(|| panic!("peer {idx} lists {id} without a content"));
                    (idx, id, content.chars().count())
                })
            })
            .collect();
        if blocks.is_empty() {
            return Validated::fail(Reason::PeerBlockMissing);
        }
        let edit = proptest::sample::select(blocks)
            .prop_flat_map(|(idx, id, len)| Self::strategy(idx, id, len))
            .boxed();
        Validated::Good((1, edit))
    }
}

impl<R: RefLifecycle + RefPeers + RefPeersMut> TransitionRef<R> for PeerCharEdit {
    type Reason = Reason;

    fn preconditions(&self, state: &R) -> Validated<(), Reason> {
        let mut checks: Vec<Validated<(), Reason>> = vec![
            check(state.app_started(), Reason::AppNotStarted),
            check(
                self.peer_idx < state.peers_len(),
                Reason::PeerIndexOutOfBounds,
            ),
        ];

        if self.peer_idx < state.peers_len() {
            let content = state.peer_block_content(self.peer_idx, &self.block_id);
            checks.push(check(content.is_some(), Reason::PeerBlockMissing));
            if let Some(content) = content {
                let end = match &self.op {
                    TextOp::Insert { pos_codepoint, .. } => *pos_codepoint,
                    TextOp::Delete {
                        pos_codepoint,
                        len_codepoint,
                    } => pos_codepoint + len_codepoint,
                };
                checks.push(check(
                    end <= content.chars().count(),
                    Reason::PeerTextPositionOutOfBounds,
                ));
            }
        }

        checks
            .into_iter()
            .collect::<Validated<Vec<()>, _>>()
            .map(|_| ())
    }

    fn apply_to_ref(&self, state: &mut R) {
        match &self.op {
            TextOp::Insert {
                pos_codepoint,
                text,
            } => state.peer_apply_char_insert(self.peer_idx, &self.block_id, *pos_codepoint, text),
            TextOp::Delete {
                pos_codepoint,
                len_codepoint,
            } => state.peer_apply_char_delete(
                self.peer_idx,
                &self.block_id,
                *pos_codepoint,
                *len_codepoint,
            ),
        }
    }
}

holon_pbt_core::cap_transition! {
    PeerCharEdit: holon_pbt_core::capabilities::SutLoro,
    where R: [ RefLifecycle + RefPeers + RefPeersMut ],
    |me, _state, sut| {
        sut.apply_peer_char_edit(me.peer_idx, &me.block_id, &me.op)
            .await;
    }
    sql_budget: |_me, _state| {
        // PeerCharEdit: async CDC drain from previous transitions can land here.
        ExpectedSql {
            reads: 5,
            writes: 0,
            ddl: 0,
            tolerance: 5,
        }
    }
}
