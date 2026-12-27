//! A decided transaction whose decision is an async function that reads.

use std::collections::HashMap;
use std::future::Future;
use std::future::poll_fn;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use holon_api::Value;
use holon_core::storage::Result;
use holon_core::storage::StorageEntity;
use tracing::Instrument;

use crate::turso::DbHandle;
use crate::turso::TxNext;
use crate::turso::bind_parameters;
use crate::turso::redact_sql_for_logs;

type Statement = (String, Vec<turso::Value>);

enum Read {
    Asked(Statement),
    Answered(Vec<StorageEntity>),
}

/// The reads of a plan, all inside its transaction.
#[derive(Clone, Default)]
pub struct TxReads(Arc<Mutex<Option<Read>>>);

impl TxReads {
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Read>> {
        self.0.lock().expect("no one panics while holding the slot")
    }

    /// As [`DbHandle::query`]. A read that does not run ends the transaction,
    /// so the plan never sees its error. One read at a time.
    #[tracing::instrument(skip(self, params), fields(sql = %redact_sql_for_logs(sql)))]
    pub async fn query(
        &self,
        sql: &str,
        params: HashMap<String, Value>,
    ) -> Result<Vec<StorageEntity>> {
        let before = self
            .slot()
            .replace(Read::Asked(bind_parameters(sql, &params)?));
        assert!(before.is_none(), "a plan runs two reads at once");
        poll_fn(|_| {
            let mut slot = self.slot();
            match slot.take() {
                Some(Read::Answered(rows)) => Poll::Ready(Ok(rows)),
                asked => {
                    *slot = asked;
                    Poll::Pending
                }
            }
        })
        .await
    }
}

impl DbHandle {
    /// Runs the future of `plan` inside one transaction, then the statements
    /// it gives, so no other write of this store comes between its reads and
    /// its writes. The plan may wait for nothing but its [`TxReads`]: it runs
    /// on the actor. The inner error is the plan's own, nothing was written
    /// then. Gives the plan's value and the rows changed.
    pub async fn transaction_planned<T, E, F>(
        &self,
        plan: impl FnOnce(TxReads) -> F,
    ) -> Result<std::result::Result<(T, u64), E>>
    where
        F: Future<Output = std::result::Result<(Vec<Statement>, T), E>> + Send + 'static,
        T: Send + 'static,
        E: Send + 'static,
    {
        let reads = TxReads::default();
        let mut plan = Box::pin(plan(reads.clone()).in_current_span());
        let ended = Arc::new(Mutex::new(None));
        let end = ended.clone();
        let changed = self
            .transaction_decided_in_rounds(
                Vec::new(),
                Box::new(move |mut rows| {
                    if let Some(rows) = rows.pop() {
                        *reads.slot() = Some(Read::Answered(rows));
                    }
                    let (planned, next) =
                        match plan.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
                            Poll::Pending => match reads.slot().take() {
                                Some(Read::Asked(read)) => return TxNext::Read(vec![read]),
                                _ => panic!("a plan waits for something that is not its read"),
                            },
                            Poll::Ready(Ok((statements, value))) if statements.is_empty() => {
                                (Ok(value), TxNext::Nothing)
                            }
                            Poll::Ready(Ok((statements, value))) => {
                                (Ok(value), TxNext::Write(statements))
                            }
                            Poll::Ready(Err(e)) => (Err(e), TxNext::Nothing),
                        };
                    *end.lock().expect("no one panics while holding the end") = Some(planned);
                    next
                }),
                usize::MAX,
            )
            .await?;
        let planned = ended
            .lock()
            .expect("no one panics while holding the end")
            .take()
            .expect("a transaction that ended has a planned end");
        Ok(planned.map(|value| (value, changed.unwrap_or(0))))
    }
}
