//! What a test does to a database actor when its command loop has ended and it
//! still owns its connections.

use std::fmt::Debug;
use std::future::Future;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::time::Duration;

use tracing::field::Field;
use tracing::field::Visit;
use tracing::subscriber::NoSubscriber;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::layer::SubscriberExt;

#[derive(Clone)]
pub enum ActorEnd {
    Holds(Hold),
    Panics,
}

#[derive(Clone, Default)]
pub struct Hold(Arc<(Mutex<HoldState>, Condvar)>);

#[derive(Default)]
struct HoldState {
    reached: bool,
    released: bool,
}

impl ActorEnd {
    /// A runtime whose worker threads, and so the actors spawned on it, end as
    /// `self` says. The thread that calls `block_on` is not one of them.
    pub fn runtime(&self) -> tokio::runtime::Runtime {
        // While a process has one subscriber, tracing asks only the thread that
        // reaches a log line first and keeps its answer for all threads. This
        // one stays as the second one and takes no event.
        std::mem::forget(tracing::Dispatch::new(NoSubscriber::default()));
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(self.clone()));
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .on_thread_start(move || std::mem::forget(tracing::dispatcher::set_default(&dispatch)))
            .enable_all()
            .build()
            .expect("the runtime of the test")
    }
}

impl Hold {
    /// The answer of `closing`, with the actor held at its end for as long as
    /// `closing` waits for it. An answer that does not wait finds the actor
    /// still held, until the returned guard drops.
    pub async fn around<T>(&self, closing: impl Future<Output = T>) -> (T, Held) {
        let held = Held(self.clone());
        let hold = self.clone();
        let actor_stands = async {
            tokio::task::spawn_blocking(move || hold.wait_until_reached())
                .await
                .expect("the actor comes to its end");
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        let mut closing = std::pin::pin!(closing);
        let answer = tokio::select! {
            answer = &mut closing => answer,
            () = actor_stands => {
                self.release();
                closing.await
            }
        };
        (answer, held)
    }

    fn wait_until_reached(&self) {
        let (state, changed) = &*self.0;
        let (state, _) = changed
            .wait_timeout_while(state.lock().unwrap(), Duration::from_secs(60), |s| {
                !s.reached
            })
            .unwrap();
        assert!(state.reached, "no actor ended within 60 s");
    }

    fn release(&self) {
        let (state, changed) = &*self.0;
        state.lock().unwrap().released = true;
        changed.notify_all();
    }

    fn stand(&self) {
        let (state, changed) = &*self.0;
        let mut state = state.lock().unwrap();
        state.reached = true;
        changed.notify_all();
        drop(changed.wait_while(state, |s| !s.released).unwrap());
    }
}

/// Lets the actor go when it drops, so a red test ends too.
pub struct Held(Hold);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct IsActorEnd(bool);

impl Visit for IsActorEnd {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.0 |= field.name() == "message" && format!("{value:?}").contains("Actor loop ended");
    }
}

impl<S: tracing::Subscriber> Layer<S> for ActorEnd {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut end = IsActorEnd(false);
        event.record(&mut end);
        if !end.0 {
            return;
        }
        match self {
            ActorEnd::Holds(hold) => hold.stand(),
            ActorEnd::Panics => panic!("planted: the close of the database panics"),
        }
    }
}
