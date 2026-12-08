//! The placement rule of `split_block` as a test oracle, with the generator
//! of the sibling arrangements it is checked on. The shape-gate simulator and
//! every write authority run the same cases against the same oracle.
//!
//! The rule (`BlockOperations::split_block`): at position 0 the origin keeps
//! its whole text and the new EMPTY block goes directly above it; at any other
//! position the origin keeps the head and the new block takes the tail
//! directly below it.

/// Where the cursor splits the origin's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitAt {
    Start,
    Middle,
    End,
}

/// The order key a sibling carries in a store that keeps keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiblingKey {
    /// A key the fractional-index generator minted, above the previous one.
    Minted,
    /// The column default, which is no minted key.
    Unminted,
    /// The previous sibling's key again (the first sibling's is minted).
    SameAsPrevious,
}

#[derive(Debug, Clone)]
pub struct SplitCase {
    pub siblings: Vec<SiblingKey>,
    pub origin: usize,
    /// Letters only, so the split's whitespace trim never applies.
    pub content: String,
    pub at: SplitAt,
    /// The parent is a decision and its children are options.
    pub decision: bool,
}

impl SplitCase {
    pub fn position(&self) -> usize {
        match self.at {
            SplitAt::Start => 0,
            SplitAt::Middle => self.content.len() / 2,
            SplitAt::End => self.content.len(),
        }
    }

    /// The bare id of sibling `i`.
    pub fn child_id(i: usize) -> String {
        format!("c{i}")
    }

    pub fn child_content(&self, i: usize) -> String {
        if i == self.origin {
            self.content.clone()
        } else {
            format!("sibling {i}")
        }
    }

    /// The `option` property of sibling `i` when the parent is a decision.
    pub fn child_option(&self, i: usize) -> Option<String> {
        self.decision
            .then(|| char::from(b'a' + u8::try_from(i).expect("few siblings")).to_string())
    }

    /// The order key of each sibling, in sibling order.
    pub fn sort_keys(&self) -> Vec<String> {
        let minted = crate::fractional_index::gen_n_keys(self.siblings.len())
            .expect("the generator mints a key per sibling");
        let mut keys: Vec<String> = Vec::with_capacity(self.siblings.len());
        for (i, kind) in self.siblings.iter().enumerate() {
            let key = match (kind, keys.last()) {
                (SiblingKey::Unminted, _) => crate::fractional_index::default_sort_key(),
                (SiblingKey::SameAsPrevious, Some(previous)) => previous.clone(),
                (SiblingKey::Minted | SiblingKey::SameAsPrevious, _) => minted[i].clone(),
            };
            keys.push(key);
        }
        keys
    }
}

/// One child of the split's parent: its id (`None` for the block the split
/// created) and its text.
pub type Child = (Option<String>, String);

/// The children after the split, from the children before it as the store
/// ordered them.
pub fn expected_after(before: &[Child], origin: &str, position: usize) -> Vec<Child> {
    let at = before
        .iter()
        .position(|(id, _)| id.as_deref() == Some(origin))
        .unwrap_or_else(|| panic!("the origin {origin} is a child before the split"));
    let content = before[at].1.clone();
    let mut after = before.to_vec();
    if position == 0 {
        after.insert(at, (None, String::new()));
    } else {
        let (head, tail) = content.split_at(position);
        after[at].1 = head.to_string();
        after.insert(at + 1, (None, tail.to_string()));
    }
    after
}

/// The children after `join_block` at the start of the origin and then the
/// join's inverse `restore_split`: the children before the join, in the same
/// order and with the same texts.
pub fn expected_after_join_undone(before: &[Child]) -> Vec<Child> {
    before.to_vec()
}

#[cfg(feature = "testing")]
pub fn split_case() -> impl proptest::strategy::Strategy<Value = SplitCase> {
    use proptest::prelude::*;
    let key = prop_oneof![
        Just(SiblingKey::Minted),
        Just(SiblingKey::Unminted),
        Just(SiblingKey::SameAsPrevious),
    ];
    let at = prop_oneof![
        Just(SplitAt::Start),
        Just(SplitAt::Middle),
        Just(SplitAt::End)
    ];
    (
        proptest::collection::vec(key, 1..=5),
        "[A-Za-z]{2,8}",
        at,
        any::<bool>(),
    )
        .prop_flat_map(|(siblings, content, at, decision)| {
            (0..siblings.len()).prop_map(move |origin| SplitCase {
                siblings: siblings.clone(),
                origin,
                content: content.clone(),
                at,
                decision,
            })
        })
}

/// The case the keystone found: Enter at the start of the only option left in
/// a decision.
pub fn first_option_split_at_start() -> SplitCase {
    SplitCase {
        siblings: vec![SiblingKey::Minted],
        origin: 0,
        content: "Both".into(),
        at: SplitAt::Start,
        decision: true,
    }
}
