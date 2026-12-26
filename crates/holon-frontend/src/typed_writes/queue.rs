//! [`TypedWrites`] in front of an operation engine.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::time::Duration;

use anyhow::Result;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Either;
use futures::future::Shared;
use holon_api::BEFORE_TEXT_PARAM;
use holon_api::Clock;
use holon_api::ClockExt;
use holon_api::EntityName;
use holon_api::MayBeWritten;
use holon_api::Mono;
use holon_api::OpOrigin;
use holon_api::OpOutcome;
use holon_api::OperationEngine;
use holon_api::SOURCE_TEXT_FIELD;
use holon_api::SourceKeystroke;
use holon_api::SystemClock;
use holon_api::Value;
use tokio::sync::oneshot;
use tracing::Instrument;
use tracing::Span;

use super::Step;
use super::Steps;
use super::Touches;
use super::Typed;
use super::TypedWrites;
use super::UnsavedText;
use super::unsaved_text;

/// After this time without an answer the person is told.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(10);

/// How long an accepted text is kept for the case that the store breaks. The
/// store saves after its answer; a text that it has not saved after this time
/// is not covered.
pub const KEEP_ACCEPTED: Duration = Duration::from_secs(5 * 60);

/// How often the store is asked whether it is broken while accepted text is
/// kept.
const BREAK_CHECK: Duration = Duration::from_millis(200);

/// How long the quit waits for that answer.
const BREAK_CHECK_AT_CLOSE: Duration = Duration::from_millis(500);

/// A typed key that waits for its text to be in the store.
struct Key {
    answer: oneshot::Sender<Result<OpOutcome>>,
    /// The interaction of the key.
    span: Span,
}

type Op = Box<dyn FnOnce(Result<(), UnsavedText>) + Send>;
type Flight = Shared<BoxFuture<'static, ()>>;
type OnNotice = Box<dyn Fn(&TypedNotice) + Send + Sync>;

/// Whether the store is broken until the next start. Asked after each error
/// and panic of the store at typed text, and while accepted text is kept.
pub type StoreBroken = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// What the person must know about text that they typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypedNotice {
    Lost(UnsavedText),
    /// The store failed after it had started to write.
    MayBeLost(UnsavedText),
    /// The store has not answered; the text still waits for it.
    Unanswered(UnsavedText),
    /// The store is broken. `error`: why the text is not in `file` either.
    Broken {
        text: UnsavedText,
        file: PathBuf,
        error: Option<String>,
    },
    /// The store broke after it had accepted `texts`, and may not have saved
    /// them. `error`: why they are not in `file` either.
    BrokenAfterAccept {
        texts: Vec<UnsavedText>,
        file: PathBuf,
        error: Option<String>,
    },
}

impl std::fmt::Display for TypedNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lost(text) => write!(
                f,
                "This text was not saved. Copy it if you need it: {}",
                text.value
            ),
            Self::MayBeLost(text) => write!(
                f,
                "This text may not be saved. Look at the block, and copy the text if it is not \
                 there: {}",
                text.value
            ),
            Self::Unanswered(text) => write!(
                f,
                "This text is not saved yet, the store does not answer: {}",
                text.value
            ),
            Self::Broken {
                text,
                file,
                error: None,
            } => write!(
                f,
                "Holon cannot save text any more, restart it. This text is in the file {}: {}",
                file.display(),
                text.value
            ),
            Self::Broken {
                text,
                file,
                error: Some(error),
            } => write!(
                f,
                "Holon cannot save text any more, and it cannot write the file {}: {error}. Copy \
                 this text, then restart Holon: {}",
                file.display(),
                text.value
            ),
            Self::BrokenAfterAccept {
                texts,
                file,
                error: None,
            } => write!(
                f,
                "Holon cannot save text any more, restart it. The text of the last minutes may \
                 not be saved; it is in the file {}: {}",
                file.display(),
                values(texts)
            ),
            Self::BrokenAfterAccept {
                texts,
                file,
                error: Some(error),
            } => write!(
                f,
                "Holon cannot save text any more, and it cannot write the file {}: {error}. The \
                 text of the last minutes may not be saved. Copy this text, then restart Holon: {}",
                file.display(),
                values(texts)
            ),
        }
    }
}

fn values(texts: &[UnsavedText]) -> String {
    let values: Vec<&str> = texts.iter().map(|text| text.value.as_str()).collect();
    values.join("\n")
}

/// The parameters of a typed write besides its texts.
type Params = HashMap<String, Value>;

#[derive(Default)]
struct State {
    writes: TypedWrites<Key, Params, Op>,
    flights: HashMap<String, Flight>,
    /// `Some` once the session closes: text lost from then on.
    lost_at_close: Option<Vec<UnsavedText>>,
    /// Text for a broken store that the file did not take.
    not_kept: Vec<UnsavedText>,
    /// The newest accepted text of each block, for [`KEEP_ACCEPTED`].
    accepted: Vec<(Mono, UnsavedText)>,
    /// A task asks whether the store broke.
    watched: bool,
}

impl State {
    fn forget_old_accepted(&mut self) {
        let now = SystemClock.now();
        self.accepted.retain(|(at, _)| now - *at < KEEP_ACCEPTED);
    }

    fn take_accepted(&mut self) -> Vec<UnsavedText> {
        self.forget_old_accepted();
        let accepted = std::mem::take(&mut self.accepted);
        accepted.into_iter().map(|(_, text)| text).collect()
    }
}

/// The answer of the store to the write of `text`.
struct Landed {
    text: UnsavedText,
    answer: Result<OpOutcome>,
    broken: bool,
}

struct Notices {
    runtime: tokio::runtime::Handle,
    show: OnNotice,
}

/// Every write and operation of a session goes through here, so typed text
/// and the operations on its block keep their order.
pub(crate) struct WriteQueue {
    me: Weak<Self>,
    engine: Arc<dyn OperationEngine>,
    store_broken: StoreBroken,
    /// Where text goes that a broken store cannot take.
    unsaved_text_file: PathBuf,
    state: Mutex<State>,
    notices: OnceLock<Notices>,
}

impl WriteQueue {
    pub(crate) fn new(
        engine: Arc<dyn OperationEngine>,
        store_broken: StoreBroken,
        unsaved_text_file: PathBuf,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            engine,
            store_broken,
            unsaved_text_file,
            state: Mutex::default(),
            notices: OnceLock::new(),
        })
    }

    /// Show notices through `show`. `runtime` has the timer of the limit.
    pub(crate) fn show_notices(&self, runtime: tokio::runtime::Handle, show: OnNotice) {
        assert!(
            self.notices.set(Notices { runtime, show }).is_ok(),
            "one user interface shows the notices of a session"
        );
    }

    /// Execute an operation, or the write of a typed text. In the free case
    /// the engine admits it at this call.
    pub(crate) fn execute(
        &self,
        keystroke: bool,
        entity_name: &EntityName,
        op_name: &str,
        params: Params,
        origin: OpOrigin,
    ) -> BoxFuture<'static, Result<OpOutcome>> {
        let is_text_write =
            origin == OpOrigin::User && *entity_name == "block" && op_name == "set_field";
        let params = if is_text_write {
            match typed_text(keystroke, params) {
                Ok(typed) => return self.key(typed),
                Err(params) => params,
            }
        } else {
            params
        };
        assert!(
            !keystroke,
            "only the write of a typed source line is a keystroke"
        );
        // A navigation changes no block, and it must not wait for the store.
        if *entity_name == "navigation" {
            return execute_operation(self.engine.as_ref(), entity_name, op_name, params, origin);
        }
        let touches = if *entity_name == "block" && op_name == "join_block" {
            // It writes the block above, which its parameters do not name.
            Touches::All
        } else {
            let mut mentioned = HashSet::new();
            for value in params.values() {
                collect_strings(value, &mut mentioned);
            }
            Touches::Blocks(mentioned)
        };
        let entity_name = entity_name.clone();
        let op_name = op_name.to_string();
        self.op(touches, move |engine| {
            execute_operation(engine.as_ref(), &entity_name, &op_name, params, origin)
        })
    }

    fn key(&self, typed: Typed<(), Params>) -> BoxFuture<'static, Result<OpOutcome>> {
        let (answer, answered) = oneshot::channel();
        let typed = Typed {
            keys: vec![Key {
                answer,
                span: Span::current(),
            }],
            block: typed.block,
            before: typed.before,
            value: typed.value,
            source: typed.source,
            payload: typed.payload,
        };
        self.apply(None, |writes| writes.key(typed));
        self.drive(answered).boxed()
    }

    /// An undo or a redo, which comes after all typed text.
    pub(crate) fn step_through_history<T: Send + 'static>(
        &self,
        step: impl FnOnce(Arc<dyn OperationEngine>) -> BoxFuture<'static, Result<T>> + Send + 'static,
    ) -> BoxFuture<'static, Result<T>> {
        self.op(Touches::All, |engine| {
            // The engine admits the step at its first poll, and the next key
            // at its call.
            let mut run = step(engine);
            match (&mut run).now_or_never() {
                Some(done) => std::future::ready(done).boxed(),
                None => run,
            }
        })
    }

    /// Start an operation once the typed text it touches is in the store.
    fn op<T: Send + 'static>(
        &self,
        touches: Touches,
        start: impl FnOnce(Arc<dyn OperationEngine>) -> BoxFuture<'static, Result<T>> + Send + 'static,
    ) -> BoxFuture<'static, Result<T>> {
        let (go, gone) = oneshot::channel();
        let engine = Arc::clone(&self.engine);
        let span = Span::current();
        let op: Op = Box::new(move |turn| {
            // The caller dropped the operation while it waited.
            if go.is_closed() {
                return;
            }
            let run = turn.map(|()| span.in_scope(|| start(engine)));
            // The caller must be the last to hold its interaction.
            drop(span);
            let _ = go.send(run);
        });
        self.apply(None, |writes| writes.op(touches, op));
        let started = self.drive(gone);
        async move {
            match started.await {
                Ok(run) => run.await,
                Err(text) => Err(anyhow::anyhow!(
                    "not done, because the text typed before it was not saved: {}",
                    text.value
                )),
            }
        }
        .boxed()
    }

    /// The person left every block but `focused`: what the store refused is
    /// tried a last time.
    pub(crate) fn leave(&self, focused: Option<&str>) -> BoxFuture<'static, ()> {
        self.apply(None, |writes| writes.leave(focused));
        let queue = self.shared();
        async move {
            while let Some(flights) = queue.flights() {
                flights.await;
            }
        }
        .boxed()
    }

    /// Send all waiting text before the store closes. Returns the text that
    /// did not get in within `budget`.
    pub(crate) async fn close(&self, budget: Duration) -> Vec<UnsavedText> {
        self.lock().lost_at_close.get_or_insert_default();
        self.apply(None, |writes| writes.close());
        let settled = async {
            while let Some(flights) = self.flights() {
                flights.await;
            }
        };
        let in_time = tokio::time::timeout(budget, settled).await.is_ok();
        let (lost, rest) = {
            let mut state = self.lock();
            let lost = state.lost_at_close.take().expect("set above");
            (lost, state.writes.unconfirmed())
        };
        assert!(
            !in_time || rest.is_empty(),
            "text waits for nothing: {rest:?}"
        );
        // Without an answer the text goes to the file: twice is better than
        // not at all.
        let broken = SystemClock
            .timeout(BREAK_CHECK_AT_CLOSE, (self.store_broken)())
            .await
            .unwrap_or(true);
        let mut state = self.lock();
        let mut unsaved = Vec::new();
        if broken {
            unsaved = state.take_accepted();
        }
        unsaved.append(&mut state.not_kept);
        unsaved.extend(lost);
        unsaved.extend(rest);
        unsaved
    }

    pub(crate) fn held_back(&self) -> usize {
        self.lock().writes.held_back()
    }

    pub(crate) fn unconfirmed(&self) -> Vec<UnsavedText> {
        self.lock().writes.unconfirmed()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .expect("a step of the write queue panicked")
    }

    fn shared(&self) -> Arc<Self> {
        self.me.upgrade().expect("`self` is alive")
    }

    /// The writes on the way: done as soon as one of them has its answer.
    fn flights(&self) -> Option<BoxFuture<'static, ()>> {
        let flights: Vec<Flight> = self.lock().flights.values().cloned().collect();
        (!flights.is_empty()).then(|| futures::future::select_all(flights).map(|_| ()).boxed())
    }

    /// Wait for `answer`. Whoever waits also polls the writes on the way, so
    /// the queue moves without a task of its own.
    fn drive<T: Send + 'static>(
        &self,
        mut answer: oneshot::Receiver<T>,
    ) -> impl Future<Output = T> + Send + use<T> {
        const ANSWERED: &str = "every turn of the write queue gets an answer";
        let queue = self.shared();
        async move {
            while let Some(flights) = queue.flights() {
                answer = match futures::future::select(answer, flights).await {
                    Either::Left((answer, _)) => return answer.expect(ANSWERED),
                    Either::Right((_, answer)) => answer,
                };
            }
            answer.await.expect(ANSWERED)
        }
    }

    /// Feed one event and perform its steps. The lock is held over the calls
    /// into the engine, because the order of those calls is the order of the
    /// writes.
    fn apply(
        &self,
        landed: Option<Landed>,
        event: impl FnOnce(&mut TypedWrites<Key, Params, Op>) -> Steps<Key, Params, Op>,
    ) {
        let mut lost = Vec::new();
        let mut notices = Vec::new();
        {
            let mut state = self.lock();
            let broken = landed.as_ref().is_some_and(|landed| landed.broken);
            let mut answer = landed.map(|landed| {
                state.flights.remove(&landed.text.block);
                if landed.answer.is_ok() {
                    self.keep_accepted(&mut state, landed.text);
                }
                landed.answer
            });
            if broken {
                notices.extend(self.accepted_to_file(&mut state));
            }
            for step in event(&mut state.writes) {
                match step {
                    Step::Send(typed) => {
                        let block = typed.block.clone();
                        let span = write_span(state.writes.keys_on_the_way(&block));
                        let flight = self.launch(typed, span);
                        state.flights.insert(block, flight);
                    }
                    Step::Run(op) => op(Ok(())),
                    Step::Fail(op, text) => op(Err(text)),
                    Step::Answer(keys) => {
                        let mut answer = answer.take().expect("one answer for one write");
                        for key in keys {
                            let copy = match &answer {
                                Ok(outcome) => Ok(outcome.clone()),
                                Err(e) => Err(anyhow::anyhow!("{e:#}")),
                            };
                            // The caller must be the last to hold its
                            // interaction.
                            drop(key.span);
                            // The caller may have dropped its future.
                            let _ = key.answer.send(std::mem::replace(&mut answer, copy));
                        }
                    }
                    Step::GiveUp(text) => {
                        lost.push(text.clone());
                        notices.push(TypedNotice::Lost(text));
                    }
                    // Under the lock, so the texts of one block stand in the
                    // file in the order in which they were typed.
                    Step::Doubt(text) if broken => {
                        let error = self.to_file(&mut state, vec![text.clone()]);
                        let file = self.unsaved_text_file.clone();
                        notices.push(TypedNotice::Broken { text, file, error });
                    }
                    Step::Doubt(text) => {
                        lost.push(text.clone());
                        notices.push(TypedNotice::MayBeLost(text));
                    }
                }
            }
            if let Some(at_close) = &mut state.lost_at_close {
                at_close.extend(lost);
            }
        }
        for notice in notices {
            self.notify(notice);
        }
    }

    /// Add `texts` to the file, behind those that it did not take before.
    /// Returns why it cannot be written.
    fn to_file(&self, state: &mut State, texts: Vec<UnsavedText>) -> Option<String> {
        state.not_kept.extend(texts);
        let written = unsaved_text::keep(&self.unsaved_text_file, &state.not_kept);
        if written.is_ok() {
            state.not_kept.clear();
        }
        written.err().map(|e| e.to_string())
    }

    fn accepted_to_file(&self, state: &mut State) -> Option<TypedNotice> {
        let texts = state.take_accepted();
        (!texts.is_empty()).then(|| TypedNotice::BrokenAfterAccept {
            error: self.to_file(state, texts.clone()),
            texts,
            file: self.unsaved_text_file.clone(),
        })
    }

    /// Keep `text` until it is old, and ask during that time whether the store
    /// broke: no further key may come that would tell it.
    fn keep_accepted(&self, state: &mut State, text: UnsavedText) {
        state.accepted.retain(|(_, kept)| kept.block != text.block);
        state.accepted.push((SystemClock.now(), text));
        let Some(notices) = self.notices.get() else {
            return;
        };
        if std::mem::replace(&mut state.watched, true) {
            return;
        }
        let me = self.me.clone();
        notices.runtime.spawn(async move {
            loop {
                SystemClock.sleep(BREAK_CHECK).await;
                let Some(queue) = me.upgrade() else { return };
                let broken = (queue.store_broken)().await;
                let mut state = queue.lock();
                let notice = broken.then(|| queue.accepted_to_file(&mut state)).flatten();
                state.forget_old_accepted();
                let done = state.accepted.is_empty();
                state.watched = !done;
                drop(state);
                notice.into_iter().for_each(|notice| queue.notify(notice));
                if done {
                    return;
                }
            }
        });
    }

    fn launch(&self, typed: Typed<(), Params>, span: Span) -> Flight {
        let text = typed.unsaved();
        let write = span.in_scope(|| self.write(typed));
        let run = AssertUnwindSafe(write.instrument(span)).catch_unwind();
        let limit = self.notices.get().map(|notices| {
            let _runtime = notices.runtime.enter();
            tokio::time::sleep(ANSWER_LIMIT)
        });
        let me = self.me.clone();
        async move {
            let answer = match limit {
                None => run.await,
                Some(limit) => match futures::future::select(run, Box::pin(limit)).await {
                    Either::Left((answer, _)) => answer,
                    Either::Right(((), run)) => {
                        if let Some(queue) = me.upgrade() {
                            queue.overdue(&text.block);
                        }
                        run.await
                    }
                },
            };
            let answer = answer.unwrap_or_else(|_| {
                Err(anyhow::anyhow!("the store panicked at typed text").context(MayBeWritten))
            });
            if let Some(queue) = me.upgrade() {
                let broken = answer.is_err() && (queue.store_broken)().await;
                let event = match &answer {
                    Ok(_) => TypedWrites::accepted,
                    Err(_) if broken => TypedWrites::uncertain,
                    Err(e) if e.downcast_ref::<MayBeWritten>().is_some() => TypedWrites::uncertain,
                    Err(_) => TypedWrites::refused,
                };
                let block = text.block.clone();
                let landed = Landed {
                    text,
                    answer,
                    broken,
                };
                queue.apply(Some(landed), |writes| event(writes, &block));
            }
        }
        .boxed()
        .shared()
    }

    fn write(&self, typed: Typed<(), Params>) -> BoxFuture<'static, Result<OpOutcome>> {
        let mut params = typed.payload;
        if typed.source {
            return self.engine.commit_keystroke(SourceKeystroke {
                id: typed.block,
                source: typed.value,
                before: typed.before,
                write_seq: params.get("write_seq").and_then(|v| v.as_i64()),
            });
        }
        params.insert("value".into(), Value::String(typed.value));
        params.insert(BEFORE_TEXT_PARAM.into(), Value::String(typed.before));
        execute_operation(
            self.engine.as_ref(),
            &EntityName::new("block"),
            "set_field",
            params,
            OpOrigin::User,
        )
    }

    fn overdue(&self, block: &str) {
        let text = self.lock().writes.overdue(block);
        if let Some(text) = text {
            self.notify(TypedNotice::Unanswered(text));
        }
    }

    fn notify(&self, notice: TypedNotice) {
        match self.notices.get() {
            Some(notices) => (notices.show)(&notice),
            None => tracing::error!("{notice}"),
        }
    }
}

/// The span of one write for `keys`: it stands under the last key, whose text
/// it writes, and links the earlier ones.
fn write_span(keys: &[Key]) -> Span {
    match keys {
        [] => Span::current(),
        [key] => key.span.clone(),
        [earlier @ .., last] => {
            let span = tracing::info_span!(
                parent: &last.span,
                "interaction.joined_write",
                keys = keys.len()
            );
            for key in earlier {
                span.follows_from(&key.span);
            }
            span
        }
    }
}

/// The typed text that these parameters write, or the parameters back when
/// they write something else.
fn typed_text(keystroke: bool, params: Params) -> Result<Typed<(), Params>, Params> {
    let text = |key: &str| {
        params
            .get(key)
            .and_then(|v| v.as_string())
            .map(str::to_string)
    };
    let source = match text("field").as_deref() {
        Some(SOURCE_TEXT_FIELD) if keystroke => true,
        Some("content") => false,
        _ => return Err(params),
    };
    let (Some(block), Some(before), Some(value)) =
        (text("id"), text(BEFORE_TEXT_PARAM), text("value"))
    else {
        return Err(params);
    };
    Ok(Typed {
        block,
        before,
        value,
        source,
        payload: params,
        keys: Vec::new(),
    })
}

fn execute_operation(
    engine: &dyn OperationEngine,
    entity_name: &EntityName,
    op_name: &str,
    params: Params,
    origin: OpOrigin,
) -> BoxFuture<'static, Result<OpOutcome>> {
    engine.execute_operation(
        entity_name,
        op_name,
        params.into_iter().map(|(k, v)| (k.into(), v)).collect(),
        origin,
    )
}

fn collect_strings(value: &Value, into: &mut HashSet<String>) {
    match value {
        Value::String(text) => {
            into.insert(text.clone());
        }
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, into)),
        Value::Object(fields) => fields.values().for_each(|item| collect_strings(item, into)),
        _ => {}
    }
}
