//! How the join of another device ends, for the frontends.

/// How a join ended.
#[derive(Debug, Clone, PartialEq)]
pub enum JoinEnd {
    /// The copy is complete; the next start of Holon joins the two stores.
    Ready,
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

    /// Whether a complete copy waits for the next start, read from the disk.
    fn copy_is_ready(&self) -> anyhow::Result<bool>;
}
