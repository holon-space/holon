//! Transition: one side, offline, writes an entry under a FIXED-id key: a
//! journal day or a page path, whose id both devices mint from the same path.
//!
//! @pbt kind transition
//! @pbt covers two-instance-fixed-id-twins — both sides mint the same key in
//!   one offline window, so the tree holds two carriers of one stable id.
//!
//! ## Why the mint is decided by the model
//! A side mints the key only when it does not hold it, as the journal rule and
//! a page link do. Whether it holds it is model state: the owner's tree, or for
//! the receiver a delivered block or its own earlier mint. So the draw carries
//! `mint`, and the SUT does exactly what the draw says.
//!
//! ## What the model records
//! An owner write enters the owner's block tree with its born-equal id. A
//! receiver write is a peer write (`(id, parent)`), like `ReceiverCreateBlock`.
//! An owner draw is refused for a key the receiver minted and a round already
//! carried, because the owner then holds a node the owner's tree cannot name.

use holon_api::EntityUri;
use holon_pbt_core::TransitionFactory;
use holon_pbt_core::TransitionRef;
use holon_pbt_core::capabilities::PeerWrite;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefLayoutMutate;
use holon_pbt_core::capabilities::RefSharedView;
use holon_pbt_core::capabilities::RefSharedViewMut;
use holon_pbt_core::capabilities::SutBlockCreate;
use holon_pbt_core::capabilities::SutTwoInstance;
use holon_pbt_core::step_vocabulary::StepField;
use holon_pbt_core::validation::Reason;
use holon_pbt_core::validation::check;
use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use validated::Validated;

/// The paths the fixed keys are minted from, and the title each key carries.
pub const TWIN_KEYS: [(&str, &str); 2] = [
    ("journals/2026-12-13", "2026-12-13"),
    ("pages/inbox", "inbox"),
];

/// An `EntityUri` on the heap, so the transition enum stays below the large
/// variant limit.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct HeapUri(Box<EntityUri>);

impl From<EntityUri> for HeapUri {
    fn from(uri: EntityUri) -> Self {
        Self(Box::new(uri))
    }
}

impl std::ops::Deref for HeapUri {
    type Target = EntityUri;
    fn deref(&self) -> &EntityUri {
        &self.0
    }
}

impl StepField for HeapUri {
    const QUOTED: bool = EntityUri::QUOTED;
    fn render_step_field(&self) -> String {
        self.0.render_step_field()
    }
    fn parse_step_field(raw: &str) -> Result<Self, String> {
        EntityUri::parse_step_field(raw).map(Self::from)
    }
    fn step_field_examples() -> Vec<Self> {
        EntityUri::step_field_examples()
            .into_iter()
            .map(Self::from)
            .collect()
    }
}

/// The key's id, through the production minting function.
pub fn twin_key_id(path: &str) -> EntityUri {
    holon_api::link_parser::deterministic_entity_id("block", path)
}

pub fn twin_key_ids() -> Vec<EntityUri> {
    TWIN_KEYS
        .iter()
        .map(|(path, _)| twin_key_id(path))
        .collect()
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, holon_macros::StepVocabulary)]
#[step_template(
    "Offline, on the owner side {owner}, I write {entry} with text {entry_content} under fixed key {key} titled {key_title} below {key_parent} (mint {mint})"
)]
pub struct CreateFixedIdOffline {
    pub owner: bool,
    pub key: EntityUri,
    pub key_title: String,
    /// Where a minting side puts the key: a block both sides hold.
    pub key_parent: HeapUri,
    pub mint: bool,
    pub entry: EntityUri,
    pub entry_content: String,
}

/// Does `owner`'s side hold `key` by the model? `None`: the side may not draw
/// it (an owner draw of a key only the receiver's mint brought).
fn holds<R: RefSharedView + RefBlockTree>(state: &R, owner: bool, key: &EntityUri) -> Option<bool> {
    let receiver_minted = state.peer_writes_pending().contains_key(key)
        || state.peer_writes_delivered().contains_key(key);
    if owner {
        let held = state.block_content(key).is_some();
        (held || !state.peer_writes_delivered().contains_key(key)).then_some(held)
    } else {
        Some(receiver_minted || state.blocks_delivered_to_receiver().contains(key))
    }
}

fn key_parents<R: RefSharedView>(state: &R) -> Vec<EntityUri> {
    let keys = twin_key_ids();
    state
        .blocks_delivered_to_receiver()
        .into_iter()
        .filter(|b| !keys.contains(b))
        .collect()
}

impl<R: RefSharedView + RefSharedViewMut + RefBlockTree + RefLayoutMutate> TransitionFactory<R>
    for CreateFixedIdOffline
{
    fn required_caps() -> Vec<::holon_pbt_core::composition::CapId> {
        Self::declared_caps()
    }

    type Reason = Reason;

    fn weighted_generator(state: &R) -> Validated<(u32, BoxedStrategy<Self>), Reason> {
        let parents = key_parents(state);
        let draws: Vec<(bool, usize, bool)> = [true, false]
            .into_iter()
            .flat_map(|owner| (0..TWIN_KEYS.len()).map(move |k| (owner, k)))
            .filter_map(|(owner, k)| {
                holds(state, owner, &twin_key_id(TWIN_KEYS[k].0)).map(|held| (owner, k, !held))
            })
            .collect();
        check(
            state.is_shared() && !parents.is_empty() && !draws.is_empty(),
            Reason::PreconditionFailed,
        )
        .map(|()| {
            let strat = (
                proptest::sample::select(draws),
                proptest::sample::select(parents),
                any::<u32>(),
                proptest::string::string_regex("[a-z]{1,8}").expect("valid regex"),
            )
                .prop_map(|((owner, k, mint), key_parent, n, entry_content)| {
                    let (path, title) = TWIN_KEYS[k];
                    CreateFixedIdOffline {
                        owner,
                        key: twin_key_id(path),
                        key_title: title.to_string(),
                        key_parent: key_parent.into(),
                        mint,
                        entry: EntityUri::block(&format!("twin-entry-{n:08x}")),
                        entry_content,
                    }
                })
                .boxed();
            (20, strat)
        })
    }
}

impl<R: RefSharedView + RefSharedViewMut + RefBlockTree + RefLayoutMutate> TransitionRef<R>
    for CreateFixedIdOffline
{
    type Reason = Reason;

    fn preconditions(&self, state: &R) -> Validated<(), Reason> {
        let checks: Vec<Validated<(), Reason>> = vec![
            check(state.is_shared(), Reason::PreconditionFailed),
            check(
                holds(state, self.owner, &self.key) == Some(!self.mint),
                Reason::PreconditionFailed,
            ),
            check(
                !self.mint || key_parents(state).contains(&self.key_parent),
                Reason::PreconditionFailed,
            ),
            check(
                state.block_content(&self.entry).is_none()
                    && !state.peer_writes_pending().contains_key(&self.entry)
                    && !state.peer_writes_delivered().contains_key(&self.entry),
                Reason::PreconditionFailed,
            ),
        ];
        checks
            .into_iter()
            .collect::<Validated<Vec<()>, _>>()
            .map(|_| ())
    }

    fn apply_to_ref(&self, state: &mut R) {
        if self.owner {
            if self.mint {
                state.create_block_under_with_id(
                    &self.key_parent,
                    &self.key_title,
                    self.key.clone(),
                );
            }
            state.create_block_under_with_id(&self.key, &self.entry_content, self.entry.clone());
        } else {
            if self.mint {
                state.note_peer_write(
                    self.key.clone(),
                    PeerWrite {
                        parent: EntityUri::clone(&self.key_parent),
                        content: self.key_title.clone(),
                    },
                );
            }
            state.note_peer_write(
                self.entry.clone(),
                PeerWrite {
                    parent: self.key.clone(),
                    content: self.entry_content.clone(),
                },
            );
        }
    }
}

impl CreateFixedIdOffline {
    pub(crate) fn declared_caps() -> Vec<holon_pbt_core::composition::CapId> {
        use holon_pbt_core::composition::CapId;
        vec![
            CapId::of::<dyn SutBlockCreate>(),
            CapId::of::<dyn SutTwoInstance>(),
        ]
    }
}

#[allow(async_fn_in_trait)]
impl<R, S: SutBlockCreate + SutTwoInstance> holon_pbt_core::TransitionImpl<R, S>
    for CreateFixedIdOffline
{
    async fn apply_to_sut(&self, _: &R, sut: &mut S) {
        if self.owner {
            if self.mint {
                sut.apply_create_under_focus(&self.key_parent, &self.key_title, Some(&self.key))
                    .await;
            }
            sut.apply_create_under_focus(&self.key, &self.entry_content, Some(&self.entry))
                .await;
        } else {
            if self.mint {
                sut.peer_create_block(&self.key_parent, &self.key_title, &self.key)
                    .await;
            }
            sut.peer_create_block(&self.key, &self.entry_content, &self.entry)
                .await;
        }
    }
}

// Both writes may land in the receiver's engine, which the owner-side span
// collector does not trace.
#[cfg(feature = "otel-testing")]
impl holon_pbt_core::budget::SqlBudget for CreateFixedIdOffline {
    fn expected_sql<R2: holon_pbt_core::capabilities::RefSqlCardinality>(
        &self,
        _: &R2,
    ) -> holon_pbt_core::budget::ExpectedSql {
        holon_pbt_core::budget::ExpectedSql {
            reads: 0,
            writes: 0,
            ddl: 0,
            tolerance: 16,
        }
    }
}
