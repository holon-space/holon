//! The future that every dispatch site of [`crate::reactive`] spawns or
//! returns: it owns the dispatch's `interaction.dispatch_task` mark.

use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use tracing::Instrument;
use tracing::Span;

/// A dispatch task that holds its mark, a child span
/// `interaction.dispatch_task` of the dispatch span, entered on every poll.
/// The task drops before the mark, so the mark is the dispatch span's last
/// handle and ends only after the task completed or was dropped.
pub struct MarkedTask<T> {
    task: Pin<Box<dyn Future<Output = T> + Send>>,
    // Declared after `task`: fields drop in order, so the task's dispatch-span
    // handle is gone before the mark ends.
    mark: Span,
}

impl<T> MarkedTask<T> {
    /// The task runs under `dispatch_span`; the mark is made here, so no
    /// dispatch site can build or hold it.
    pub fn new(dispatch_span: Span, task: impl Future<Output = T> + Send + 'static) -> Self {
        let mark = tracing::info_span!(parent: &dispatch_span, "interaction.dispatch_task");
        Self {
            task: Box::pin(task.instrument(dispatch_span)),
            mark,
        }
    }

    /// The one way a dispatch site hands its task on: it takes only a
    /// `MarkedTask`, so an unmarked future does not compile there.
    pub fn into_dispatch_future(self) -> Pin<Box<dyn Future<Output = T> + Send>>
    where
        T: 'static,
    {
        Box::pin(self)
    }
}

impl<T> Future for MarkedTask<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let this = &mut *self;
        let _entered = this.mark.enter();
        this.task.as_mut().poll(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use proptest::prelude::*;
    use tracing::span;
    use tracing::subscriber::Subscriber;
    use tracing_subscriber::layer::Context as LayerContext;
    use tracing_subscriber::layer::Layer;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::registry::LookupSpan;

    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    enum Ev {
        New {
            id: u64,
            name: &'static str,
            parent: Option<u64>,
        },
        Enter(u64),
        Exit(u64),
        Close(u64),
        Poll,
        Completed,
        InnerDropped,
    }

    type Log = Arc<Mutex<Vec<Ev>>>;

    fn push(log: &Log, ev: Ev) {
        log.lock().expect("event log poisoned").push(ev);
    }

    struct Recorder(Log);

    impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Recorder {
        fn on_new_span(
            &self,
            attrs: &span::Attributes<'_>,
            id: &span::Id,
            ctx: LayerContext<'_, S>,
        ) {
            let span = ctx.span(id).expect("new span is in the registry");
            push(
                &self.0,
                Ev::New {
                    id: id.into_u64(),
                    name: attrs.metadata().name(),
                    parent: span.parent().map(|p| p.id().into_u64()),
                },
            );
        }
        fn on_enter(&self, id: &span::Id, _: LayerContext<'_, S>) {
            push(&self.0, Ev::Enter(id.into_u64()));
        }
        fn on_exit(&self, id: &span::Id, _: LayerContext<'_, S>) {
            push(&self.0, Ev::Exit(id.into_u64()));
        }
        fn on_close(&self, id: span::Id, _: LayerContext<'_, S>) {
            push(&self.0, Ev::Close(id.into_u64()));
        }
    }

    /// Pending `pending` times, then ready; logs every poll, its completion and
    /// its drop.
    struct Inner {
        pending: usize,
        log: Log,
    }

    impl Future for Inner {
        type Output = ();
        fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            push(&self.log, Ev::Poll);
            if self.pending == 0 {
                push(&self.log, Ev::Completed);
                return Poll::Ready(());
            }
            self.pending -= 1;
            Poll::Pending
        }
    }

    impl Drop for Inner {
        fn drop(&mut self) {
            push(&self.log, Ev::InnerDropped);
        }
    }

    /// Polls the task `polls` times (`pending + 1` runs it to completion),
    /// then drops it; returns every span and task event in order.
    fn run(pending: usize, polls: usize) -> Vec<Ev> {
        let log: Log = Arc::default();
        let subscriber = tracing_subscriber::registry().with(Recorder(log.clone()));
        tracing::subscriber::with_default(subscriber, || {
            let dispatch_span = tracing::info_span!("interaction.dispatch");
            let mut task = MarkedTask::new(
                dispatch_span,
                Inner {
                    pending,
                    log: log.clone(),
                },
            )
            .into_dispatch_future();
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            for n in 0..polls {
                assert_eq!(task.as_mut().poll(&mut cx).is_ready(), n == pending);
            }
            drop(task);
        });
        Arc::try_unwrap(log)
            .expect("the task and the subscriber dropped their log handles")
            .into_inner()
            .expect("event log poisoned")
    }

    fn span_id(events: &[Ev], wanted: &str) -> (u64, Option<u64>) {
        let found: Vec<(u64, Option<u64>)> = events
            .iter()
            .filter_map(|e| match e {
                Ev::New { id, name, parent } if *name == wanted => Some((*id, *parent)),
                _ => None,
            })
            .collect();
        let [one] = found[..] else {
            panic!("{} spans named {wanted}, not one: {events:?}", found.len());
        };
        one
    }

    fn position(events: &[Ev], ev: &Ev) -> usize {
        let at: Vec<usize> = (0..events.len()).filter(|&i| events[i] == *ev).collect();
        let [one] = at[..] else {
            panic!("{ev:?} occurs {} times, not once: {events:?}", at.len());
        };
        one
    }

    fn check(events: &[Ev], polls: usize, completes: bool) {
        let (dispatch, _) = span_id(events, "interaction.dispatch");
        let (mark, mark_parent) = span_id(events, "interaction.dispatch_task");
        assert_eq!(
            mark_parent,
            Some(dispatch),
            "the mark is not a child of the dispatch span: {events:?}"
        );
        let mut mark_entered = 0i32;
        let mut seen_polls = 0;
        for (at, ev) in events.iter().enumerate() {
            match ev {
                Ev::Enter(id) if *id == mark => mark_entered += 1,
                Ev::Exit(id) if *id == mark => mark_entered -= 1,
                Ev::Poll => {
                    assert!(
                        mark_entered > 0,
                        "poll {seen_polls} of the inner future ran without the mark entered (event {at}): {events:?}"
                    );
                    seen_polls += 1;
                }
                _ => {}
            }
        }
        assert_eq!(seen_polls, polls, "{events:?}");
        let inner_dropped = position(events, &Ev::InnerDropped);
        if completes {
            assert!(
                position(events, &Ev::Completed) < inner_dropped,
                "{events:?}"
            );
        } else {
            assert!(!events.contains(&Ev::Completed), "{events:?}");
        }
        let mark_closed = position(events, &Ev::Close(mark));
        assert!(
            mark_closed > inner_dropped,
            "the mark ended (event {mark_closed}) before the inner future was dropped (event {inner_dropped}): {events:?}"
        );
        assert_eq!(
            events.get(mark_closed + 1),
            Some(&Ev::Close(dispatch)),
            "the dispatch span did not end in the mark's close: the mark is not its last handle: {events:?}"
        );
    }

    fn polls_then_drop() -> impl Strategy<Value = (usize, usize)> {
        (0usize..8).prop_flat_map(|pending| (Just(pending), 0..=pending + 1))
    }

    proptest! {
        /// `polls == pending + 1` runs the task to completion; fewer polls
        /// drop it early, before any poll included.
        #[test]
        fn mark_is_entered_on_every_poll_and_ends_after_the_task((pending, polls) in polls_then_drop()) {
            check(&run(pending, polls), polls, polls == pending + 1);
        }
    }
}
