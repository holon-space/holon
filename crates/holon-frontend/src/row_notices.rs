//! The words that a row shows about a condition of its block.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;

use futures_signals::signal::Mutable;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionChange;
use holon_conditions::ConditionPlacement;
use holon_conditions::condition_follower::ConditionFollower;

/// The conditions with [`ConditionPlacement::Row`], by the block they are
/// about.
#[derive(Default)]
pub struct RowNotices {
    entries: Mutex<Entries>,
}

#[derive(Default)]
struct Entries {
    labels: HashMap<String, BTreeMap<&'static str, &'static str>>,
    listeners: HashMap<String, Weak<RowNotice>>,
}

impl Entries {
    /// One line for each condition; empty without one.
    fn words(&self, block: &str) -> String {
        let labels = self
            .labels
            .get(block)
            .into_iter()
            .flat_map(BTreeMap::values);
        Vec::from_iter(labels.copied()).join("\n")
    }
}

/// The words of one block, for as long as somebody shows them.
pub struct RowNotice {
    pub words: Mutable<String>,
    block: String,
    notices: Weak<RowNotices>,
}

impl RowNotices {
    pub async fn follow(self: Arc<Self>, bus: Arc<ConditionBus>) -> std::convert::Infallible {
        let mut follower = ConditionFollower::new(bus);
        loop {
            self.apply(follower.next().await);
        }
    }

    pub fn listen(self: &Arc<Self>, block: &str) -> Arc<RowNotice> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(notice) = entries.listeners.get(block).and_then(Weak::upgrade) {
            return notice;
        }
        let notice = Arc::new(RowNotice {
            words: Mutable::new(entries.words(block)),
            block: block.to_string(),
            notices: Arc::downgrade(self),
        });
        entries
            .listeners
            .insert(block.to_string(), Arc::downgrade(&notice));
        notice
    }

    /// The blocks that somebody listens to.
    pub fn listeners(&self) -> usize {
        self.entries.lock().unwrap().listeners.len()
    }

    fn apply(&self, change: ConditionChange) {
        let mut entries = self.entries.lock().unwrap();
        let block = match change {
            ConditionChange::Raised(condition) => {
                let profile = condition.reason.profile();
                if profile.placement() != ConditionPlacement::Row {
                    return;
                }
                let key = condition.condition_key();
                let labels = entries.labels.entry(key.subject.clone()).or_default();
                labels.insert(key.kind, profile.label());
                key.subject
            }
            ConditionChange::Cleared(key) => {
                let Some(labels) = entries.labels.get_mut(&key.subject) else {
                    return;
                };
                labels.remove(key.kind);
                if labels.is_empty() {
                    entries.labels.remove(&key.subject);
                }
                key.subject
            }
        };
        let notice = entries.listeners.get(&block).and_then(Weak::upgrade);
        if let Some(notice) = &notice {
            notice.words.set_neq(entries.words(&block));
        }
        // The last reference can be this one, and its drop takes the lock.
        drop(entries);
        drop(notice);
    }
}

impl Drop for RowNotice {
    fn drop(&mut self) {
        let Some(notices) = self.notices.upgrade() else {
            return;
        };
        let mut entries = notices.entries.lock().unwrap();
        // Since the count went to zero, a new listener can have come, or come
        // and gone.
        let gone = |entry: &Weak<RowNotice>| entry.strong_count() == 0;
        if entries.listeners.get(&self.block).is_some_and(gone) {
            entries.listeners.remove(&self.block);
        }
    }
}
