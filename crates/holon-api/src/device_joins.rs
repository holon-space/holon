//! How the join of another device ends, for the frontends.

use crate::Value;

/// How a join ended.
#[derive(Debug, Clone, PartialEq)]
pub enum JoinEnd {
    Joined(Value),
    Failed(String),
    Cancelled,
    /// The session stopped before the join had an end.
    Stopped,
}

/// The joins that `device.pair_with_owner` started in one session. Its answer
/// is the number of the join.
#[async_trait::async_trait]
pub trait DeviceJoins: Send + Sync {
    /// Waits for the end of the join `number`.
    async fn end(&self, number: i64) -> JoinEnd;
}
