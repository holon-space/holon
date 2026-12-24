//! A reader of the bus whose picture stays right when it falls behind.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use crate::condition_bus::Condition;
use crate::condition_bus::ConditionBus;
use crate::condition_bus::ConditionChange;

/// Gives the conditions in effect as raised, then each change. When the
/// channel dropped changes, it reads the whole set again and gives the
/// difference to what it gave before.
pub struct ConditionFollower {
    bus: Arc<ConditionBus>,
    changes: broadcast::Receiver<ConditionChange>,
    pending: VecDeque<ConditionChange>,
    /// The conditions in effect by what [`Self::next`] gave, by mirror key.
    given: HashMap<String, Condition>,
}

impl ConditionFollower {
    pub fn new(bus: Arc<ConditionBus>) -> Self {
        let subscription = bus.subscribe();
        Self {
            bus,
            changes: subscription.changes,
            pending: subscription
                .current
                .into_iter()
                .map(ConditionChange::Raised)
                .collect(),
            given: HashMap::new(),
        }
    }

    pub async fn next(&mut self) -> ConditionChange {
        while self.pending.is_empty() {
            match self.changes.recv().await {
                Ok(change) => self.pending.push_back(change),
                Err(RecvError::Lagged(_)) => self.read_again(),
                Err(RecvError::Closed) => unreachable!("the follower holds the bus"),
            }
        }
        let change = self.pending.pop_front().unwrap();
        match &change {
            ConditionChange::Raised(condition) => {
                let key = condition.condition_key().mirror_key();
                self.given.insert(key, condition.clone());
            }
            ConditionChange::Cleared(key) => {
                self.given.remove(&key.mirror_key());
            }
        }
        change
    }

    fn read_again(&mut self) {
        let subscription = self.bus.subscribe();
        self.changes = subscription.changes;
        let mut gone = self.given.clone();
        for condition in subscription.current {
            if gone
                .remove(&condition.condition_key().mirror_key())
                .as_ref()
                != Some(&condition)
            {
                self.pending.push_back(ConditionChange::Raised(condition));
            }
        }
        let gone = gone.values().map(Condition::condition_key);
        self.pending.extend(gone.map(ConditionChange::Cleared));
    }
}
