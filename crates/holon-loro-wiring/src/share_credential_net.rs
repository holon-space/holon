//! The share-credential net. Every keychain call of a share credential runs
//! as one `CredentialCall` effect on a blocking thread; the caller waits for
//! its outcome token and takes it.
//!
//! ```text
//! CredentialRequest --CredentialCall (auto, effectful, blocking thread)--> CredentialDone | CredentialFailed
//! CredentialDone | CredentialFailed --(taken by the awaiting caller)
//! ```
//!
//! A request whose call has run for `keychain_slow` shows
//! `share-waiting-on-keychain` until its outcome lands: derived from the
//! executor's in-flight attempts and the net clock, never from a timer in the
//! call.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use holon_conditions::condition_bus::Condition;
use holon_conditions::condition_bus::ConditionBus;
use holon_conditions::condition_bus::ConditionKey;
use holon_conditions::condition_bus::ConditionKind;
use holon_loro::owner_identity::OWNER_KEYCHAIN_SERVICE;
use holon_loro::owner_identity::OwnerIdentityKey;
use holon_loro::share_credentials::SHARE_CAPABILITY_SERVICE;
use holon_loro::share_credentials::ShareCredentialPort;
use holon_loro::share_credentials::ShareCredentials;
use holon_loro::share_credentials::capability_account;
use holon_loro::share_enrollment::CapabilitySecret;
use holon_net::exec::Body;
use holon_net::exec::Class;
use holon_net::exec::Content;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::NetDef;
use holon_net::exec::Output;
use holon_net::exec::Reader;
use holon_net::exec::Receiver;
use holon_net::exec::Stepped;
use holon_net::exec::Subject;
use holon_net::exec::TransitionDef;
use holon_net::exec::Trigger;
use holon_net_shell::Shell;

pub const CREDENTIAL_REQUEST: &str = "CredentialRequest";
pub const CREDENTIAL_DONE: &str = "CredentialDone";
pub const CREDENTIAL_FAILED: &str = "CredentialFailed";

pub const CREDENTIAL_CALL: &str = "CredentialCall";

/// How long a keychain call runs before its wait is disclosed: the keychain
/// otherwise answers at once.
pub const KEYCHAIN_SLOW: Duration = Duration::from_secs(2);

pub fn net() -> NetDef {
    holon_net::exec::new_net()
        .place(CREDENTIAL_REQUEST, Class::Process)
        .place(CREDENTIAL_DONE, Class::Process)
        .place(CREDENTIAL_FAILED, Class::Process)
        .transition(
            TransitionDef::new(
                CREDENTIAL_CALL,
                Trigger::Auto,
                Arc::new(|r: &mut Reader<'_>, s: &Subject| {
                    r.present(CREDENTIAL_REQUEST, s.as_str()).then(Content::new)
                }),
                Body::Effectful(Receiver::None),
            )
            .consumes(CREDENTIAL_REQUEST)
            .fact(CREDENTIAL_DONE)
            .fact(CREDENTIAL_FAILED),
        )
}

/// What a request's call answered. Secrets stay here, never in a token.
enum Answer {
    Unit,
    Capability(CapabilitySecret),
    Owner(OwnerIdentityKey),
}

type Call = Box<dyn FnOnce(&ShareCredentials) -> anyhow::Result<Answer> + Send>;

struct Effects {
    credentials: Arc<ShareCredentials>,
    /// The call of each requested subject, until `CredentialCall` takes it.
    calls: Mutex<HashMap<Subject, Call>>,
    /// The answer of each called subject, until its caller takes it.
    answers: Mutex<HashMap<Subject, anyhow::Result<Answer>>>,
}

impl Effects {
    /// `CredentialCall`: the keychain answers synchronously and can wait on
    /// an access prompt for any length of time, so the call runs on a
    /// blocking thread and is never cut short.
    async fn run(&self, request: &EffectRequest) -> EffectResult {
        assert_eq!(
            &*request.transition, CREDENTIAL_CALL,
            "the share-credential net has one effect"
        );
        let subject = &request.subject;
        let call = self
            .calls
            .lock()
            .unwrap()
            .remove(subject)
            .expect("a request token comes with its call");
        let credentials = self.credentials.clone();
        let answer = tokio::task::spawn_blocking(move || call(&credentials))
            .await
            .expect("a share keychain call panicked");
        let place = if answer.is_ok() {
            CREDENTIAL_DONE
        } else {
            CREDENTIAL_FAILED
        };
        self.answers.lock().unwrap().insert(subject.clone(), answer);
        EffectResult::Done(vec![Output::new(place, subject, Content::new())])
    }
}

/// The `share-waiting-on-keychain` conditions, derived from the net.
struct Waits {
    shell: Shell,
    bus: Arc<ConditionBus>,
    keychain_slow: Duration,
    shown: Mutex<BTreeSet<Subject>>,
}

impl Waits {
    /// Shows the condition for each `CredentialCall` in flight for at least
    /// `keychain_slow` and clears every other one. Returns when the next
    /// shown set changes with time alone.
    fn derive(&self) -> Option<Duration> {
        // Held across the read, so two derivations never apply out of order.
        let mut shown = self.shown.lock().unwrap();
        let (now, in_flight) = self.shell.read(|exec| {
            let now = self.shell.now();
            let in_flight: Vec<(Subject, Duration)> = exec
                .in_flight_since()
                .filter(|(_, t, ..)| *t == CREDENTIAL_CALL)
                .map(|(_, _, s, started)| (s.clone(), started))
                .collect();
            (now, in_flight)
        });
        let slow: BTreeSet<Subject> = in_flight
            .iter()
            .filter(|(_, started)| *started + self.keychain_slow <= now)
            .map(|(s, _)| s.clone())
            .collect();
        let next = in_flight
            .iter()
            .map(|(_, started)| *started + self.keychain_slow)
            .filter(|due| *due > now)
            .min();
        for subject in slow.difference(&shown) {
            self.bus.emit(Condition {
                subject: subject.to_string(),
                reason: ConditionKind::ShareWaitingOnKeychain,
            });
        }
        for subject in shown.difference(&slow) {
            self.bus.clear(&ConditionKey {
                subject: subject.to_string(),
                kind: ConditionKind::SHARE_WAITING_ON_KEYCHAIN,
            });
        }
        *shown = slow;
        next.map(|due| due - now)
    }
}

/// Wakes on each change of the marking and when an in-flight call crosses
/// `keychain_slow`.
async fn observe(waits: Arc<Waits>) {
    let mut progress = waits.shell.subscribe();
    loop {
        let changed = progress.changed();
        match waits.derive() {
            Some(due) => {
                tokio::select! {
                    changed = changed => changed.expect("the shell owns the progress sender"),
                    // ALLOW(physical_time): the wake follows the net clock, `Shell::now`, which is physical time.
                    () = tokio::time::sleep(due) => {}
                }
            }
            None => changed.await.expect("the shell owns the progress sender"),
        }
    }
}

/// The running share-credential net of one session.
pub struct ShareCredentialNet {
    shell: Shell,
    effects: Arc<Effects>,
    waits: Arc<Waits>,
    issued: AtomicU64,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl Drop for ShareCredentialNet {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl ShareCredentialNet {
    /// Starts the net; production passes [`KEYCHAIN_SLOW`].
    pub fn start(
        credentials: Arc<ShareCredentials>,
        bus: Arc<ConditionBus>,
        keychain_slow: Duration,
    ) -> Self {
        let shell = Shell::new(net()).expect("the share-credential net is well formed");
        let effects = Arc::new(Effects {
            credentials,
            calls: Mutex::new(HashMap::new()),
            answers: Mutex::new(HashMap::new()),
        });
        let waits = Arc::new(Waits {
            shell: shell.clone(),
            bus,
            keychain_slow,
            shown: Mutex::new(BTreeSet::new()),
        });
        let tasks = [
            tokio::spawn(drive(shell.clone(), effects.clone())),
            tokio::spawn(observe(waits.clone())),
        ];
        Self {
            shell,
            effects,
            waits,
            issued: AtomicU64::new(0),
            tasks,
        }
    }

    pub fn shell(&self) -> &Shell {
        &self.shell
    }

    /// Adds one request for `call` on `service`/`account` and waits for its
    /// outcome token, which it takes.
    async fn request(
        &self,
        service: &str,
        account: &str,
        kind: &str,
        call: Call,
    ) -> anyhow::Result<Answer> {
        let n = self.issued.fetch_add(1, Ordering::Relaxed);
        let subject = Subject::new(&format!("{service}/{account}#{kind}#{n}"));
        let previous = self
            .effects
            .calls
            .lock()
            .unwrap()
            .insert(subject.clone(), call);
        assert!(previous.is_none(), "request subjects are unique");
        let mut progress = self.shell.subscribe();
        self.shell
            .apply(|exec, now| {
                exec.write(CREDENTIAL_REQUEST, subject.as_str(), Content::new(), now)
                    .map(Stepped::from)
            })
            .unwrap_or_else(|e| panic!("the share-credential net takes a request: {e}"));
        let place = loop {
            let landed = self.shell.read(|exec| {
                [CREDENTIAL_DONE, CREDENTIAL_FAILED]
                    .into_iter()
                    .find(|p| exec.tokens().token(p, subject.as_str()).is_some())
            });
            if let Some(place) = landed {
                break place;
            }
            progress
                .changed()
                .await
                .expect("the shell owns the progress sender");
        };
        self.shell
            .apply(|exec, now| {
                exec.retract(place, subject.as_str(), now)
                    .map(Stepped::from)
            })
            .unwrap_or_else(|e| panic!("the caller takes its outcome token: {e}"));
        // The wait ends with the outcome, before the caller sees it.
        self.waits.derive();
        let answer = self
            .effects
            .answers
            .lock()
            .unwrap()
            .remove(&subject)
            .expect("an outcome token comes with its answer");
        answer.with_context(|| format!("keychain {service}/{account}"))
    }
}

async fn drive(shell: Shell, effects: Arc<Effects>) {
    loop {
        let requests = shell
            .step()
            .unwrap_or_else(|e| panic!("the share-credential net stopped: {e}"));
        for request in requests {
            let (shell, effects) = (shell.clone(), effects.clone());
            tokio::spawn(async move {
                let result = effects.run(&request).await;
                shell
                    .complete(&request, result)
                    .unwrap_or_else(|e| panic!("the share-credential net stopped: {e}"));
            });
        }
        shell.due(None).await;
    }
}

#[async_trait::async_trait]
impl ShareCredentialPort for ShareCredentialNet {
    async fn owner_key(&self, degraded_bus: Arc<ConditionBus>) -> anyhow::Result<OwnerIdentityKey> {
        let account = self.effects.credentials.owner_account().to_string();
        let call: Call = Box::new(move |c| c.owner_key(&degraded_bus).map(Answer::Owner));
        match self
            .request(OWNER_KEYCHAIN_SERVICE, &account, "owner-key", call)
            .await?
        {
            Answer::Owner(key) => Ok(key),
            _ => unreachable!("an owner-key call answers an owner key"),
        }
    }

    async fn store_capability(
        &self,
        shared_tree_id: &str,
        secret: &CapabilitySecret,
    ) -> anyhow::Result<()> {
        let (id, secret) = (shared_tree_id.to_string(), secret.clone());
        let call: Call = Box::new(move |c| c.store_capability(&id, &secret).map(|()| Answer::Unit));
        self.request(
            SHARE_CAPABILITY_SERVICE,
            &capability_account(shared_tree_id),
            "store",
            call,
        )
        .await
        .map(|_| ())
    }

    async fn load_capability(&self, shared_tree_id: &str) -> anyhow::Result<CapabilitySecret> {
        let id = shared_tree_id.to_string();
        let call: Call = Box::new(move |c| c.load_capability(&id).map(Answer::Capability));
        match self
            .request(
                SHARE_CAPABILITY_SERVICE,
                &capability_account(shared_tree_id),
                "load",
                call,
            )
            .await?
        {
            Answer::Capability(secret) => Ok(secret),
            _ => unreachable!("a capability load answers a capability"),
        }
    }

    async fn forget_capability(&self, shared_tree_id: &str) -> anyhow::Result<()> {
        let id = shared_tree_id.to_string();
        let call: Call = Box::new(move |c| c.forget_capability(&id).map(|()| Answer::Unit));
        self.request(
            SHARE_CAPABILITY_SERVICE,
            &capability_account(shared_tree_id),
            "forget",
            call,
        )
        .await
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Condvar;
    use std::sync::Mutex;
    use std::time::Duration;
    use std::time::Instant;

    use holon_conditions::condition_bus::ConditionBus;
    use holon_conditions::condition_bus::ConditionKind;
    use holon_loro::owner_identity::OWNER_KEYCHAIN_SERVICE;
    use holon_loro::owner_identity::OwnerCustody;
    use holon_loro::share_credentials::SHARE_CAPABILITY_SERVICE;
    use holon_loro::share_credentials::ShareCredentialPort;
    use holon_loro::share_credentials::ShareCredentials;
    use holon_loro::share_enrollment::CapabilitySecret;
    use proptest::prelude::*;

    use super::ShareCredentialNet;

    const OWNER_ACCOUNT: &str = "owner/p1668-net";
    const PROMPT_DENIED: &str = "the user denied the keychain access prompt";
    /// Short, so a case costs little; production starts the net with
    /// `KEYCHAIN_SLOW`.
    const SLOW: Duration = Duration::from_millis(200);
    /// A loud deadline far below the runner's cap, never a pacing wait.
    const HANG_GUARD: Duration = Duration::from_secs(10);

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kind {
        LoadCapability,
        StoreCapability,
        ForgetCapability,
        /// Loads the owner key, and on first use also stores it.
        OwnerKey,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Answer {
        Allow,
        Deny,
    }

    #[derive(Default)]
    struct Gate {
        open: bool,
        permits: usize,
    }

    /// A keychain whose every call blocks until the test lets it through:
    /// what the OS keychain does while its access prompt is unanswered.
    struct HeldKeychain {
        answer: Answer,
        entries: Mutex<HashMap<String, Vec<u8>>>,
        gate: Mutex<Gate>,
        wake: Condvar,
    }

    impl HeldKeychain {
        fn open(&self) {
            self.gate.lock().unwrap().open = true;
            self.wake.notify_all();
        }

        /// Lets exactly one held call through.
        fn let_one_through(&self) {
            self.gate.lock().unwrap().permits += 1;
            self.wake.notify_all();
        }

        fn hold(&self, account: &str) -> anyhow::Result<()> {
            let mut gate = self.gate.lock().unwrap();
            while !gate.open && gate.permits == 0 {
                gate = self.wake.wait(gate).unwrap();
            }
            if !gate.open {
                gate.permits -= 1;
            }
            match self.answer {
                Answer::Allow => Ok(()),
                Answer::Deny => anyhow::bail!("{PROMPT_DENIED} for account {account:?}"),
            }
        }
    }

    impl holon_secrets::KeychainStore for HeldKeychain {
        fn reaches_machine_keychain(&self) -> bool {
            false
        }
        fn store(&self, account: &str, secret: &[u8]) -> anyhow::Result<()> {
            self.hold(account)?;
            self.entries
                .lock()
                .unwrap()
                .insert(account.to_string(), secret.to_vec());
            Ok(())
        }
        fn load(&self, account: &str) -> anyhow::Result<Option<Vec<u8>>> {
            self.hold(account)?;
            Ok(self.entries.lock().unwrap().get(account).cloned())
        }
        fn delete(&self, account: &str) -> anyhow::Result<()> {
            self.hold(account)?;
            self.entries.lock().unwrap().remove(account);
            Ok(())
        }
    }

    /// Opens the keychain when a case ends early, so a failed assertion does
    /// not leave a thread blocked until the runner kills the test.
    struct OpenOnDrop(Arc<HeldKeychain>);

    impl Drop for OpenOnDrop {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    fn share_id(i: usize) -> String {
        format!("p1668-net-{i}")
    }

    fn entry(kind: Kind, i: usize) -> String {
        match kind {
            Kind::OwnerKey => format!("{OWNER_KEYCHAIN_SERVICE}/{OWNER_ACCOUNT}"),
            _ => format!("{SHARE_CAPABILITY_SERVICE}/share/{}", share_id(i)),
        }
    }

    async fn call(port: Arc<dyn ShareCredentialPort>, kind: Kind, i: usize) -> anyhow::Result<()> {
        let id = share_id(i);
        match kind {
            Kind::LoadCapability => port.load_capability(&id).await.map(|_| ()),
            Kind::StoreCapability => {
                port.store_capability(&id, &CapabilitySecret::from_bytes([7; 32]))
                    .await
            }
            Kind::ForgetCapability => port.forget_capability(&id).await,
            Kind::OwnerKey => port
                .owner_key(Arc::new(ConditionBus::new()))
                .await
                .map(|_| ()),
        }
    }

    fn waiting(bus: &ConditionBus) -> Vec<String> {
        bus.current()
            .into_iter()
            .filter(|c| c.reason.condition_kind() == ConditionKind::SHARE_WAITING_ON_KEYCHAIN)
            .map(|c| c.subject)
            .collect()
    }

    /// Each waiting request has its own condition naming its entry, and no
    /// condition names anything else.
    fn shown_for(bus: &ConditionBus, entries: &[String]) -> Result<(), String> {
        let shown = waiting(bus);
        let mut left = shown.clone();
        for e in entries {
            let at = left
                .iter()
                .position(|s| s.contains(e.as_str()))
                .ok_or_else(|| {
                    format!("no condition for the waiting call on {e}; shown: {shown:?}")
                })?;
            left.remove(at);
        }
        match left.is_empty() {
            true => Ok(()),
            false => Err(format!("conditions for no waiting call: {left:?}")),
        }
    }

    /// Every shown condition names a call that has not ended.
    fn shown_within(bus: &ConditionBus, entries: &[String]) -> Result<(), String> {
        let shown = waiting(bus);
        let mut left = entries.to_vec();
        for s in &shown {
            let at = left
                .iter()
                .position(|e| s.contains(e.as_str()))
                .ok_or_else(|| format!("a condition for an ended call: {s}; shown: {shown:?}"))?;
            left.remove(at);
        }
        Ok(())
    }

    /// Every token of every place, the executor's own `Running` rows included.
    fn tokens_left(net: &ShareCredentialNet) -> usize {
        net.shell().read(|exec| {
            exec.places()
                .keys()
                .map(|p| {
                    exec.tokens()
                        .subjects(p.as_str())
                        .iter()
                        .map(|s| exec.tokens().row(p.as_str(), s.as_str()).count())
                        .sum::<usize>()
                })
                .sum()
        })
    }

    /// Waits on bus events until `done` holds; `None` when the hang guard
    /// ends the wait first.
    async fn until(bus: &ConditionBus, done: impl Fn(&ConditionBus) -> bool) -> Option<Instant> {
        let mut changes = bus.subscribe().changes;
        let wait = async {
            loop {
                if done(bus) {
                    return Some(Instant::now());
                }
                match changes.recv().await {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        };
        // An elapsed guard is `None`; the caller names the failure.
        tokio::time::timeout(HANG_GUARD, wait)
            .await
            .unwrap_or_default()
    }

    fn kind() -> impl Strategy<Value = Kind> {
        prop_oneof![
            Just(Kind::LoadCapability),
            Just(Kind::StoreCapability),
            Just(Kind::ForgetCapability),
            Just(Kind::OwnerKey),
        ]
    }

    /// While share credential calls wait on the keychain, each shows its own
    /// `share-waiting-on-keychain` from the slow threshold on (two calls on
    /// one entry show two), the async runtime keeps running, the end of one
    /// call clears only its own condition, and each call returns Ok or the
    /// keychain's own error naming service and account. Then no condition
    /// and no token is left in the net.
    ///
    /// The store is injected on purpose: the blocking under test is the OS
    /// keychain under an unanswered access prompt, which a test process
    /// cannot produce and must never reach.
    ///
    /// One worker thread, because a keychain call left on the async worker is
    /// only observable as a stall when no second worker hides it.
    #[test]
    fn a_credential_call_waiting_on_the_keychain_is_disclosed_per_request_and_settles() {
        let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
            cases: 8,
            max_shrink_iters: 2,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        // An open gate: an unseeded owner key makes two keychain calls, so
        // every call runs at once and they end in any order.
        let fixed = [(
            vec![Kind::OwnerKey, Kind::LoadCapability],
            Answer::Allow,
            false,
        )];
        for (kinds, answer, seeded) in fixed {
            held_calls(&kinds, answer, seeded)
                .unwrap_or_else(|e| panic!("fixed case {kinds:?} {answer:?} {seeded}: {e}"));
        }
        runner
            .run(
                &(
                    proptest::collection::vec(kind(), 1..=3),
                    prop_oneof![Just(Answer::Allow), Just(Answer::Deny)],
                    any::<bool>(),
                ),
                |(kinds, answer, seeded)| held_calls(&kinds, answer, seeded),
            )
            .unwrap_or_else(|e| panic!("{e}"));
    }

    fn held_calls(kinds: &[Kind], answer: Answer, seeded: bool) -> Result<(), TestCaseError> {
        let held = Arc::new(HeldKeychain {
            answer,
            entries: Default::default(),
            gate: Default::default(),
            wake: Default::default(),
        });
        if seeded {
            let mut entries = held.entries.lock().unwrap();
            entries.insert(OWNER_ACCOUNT.to_string(), vec![3; 32]);
            for i in 0..kinds.len() {
                entries.insert(format!("share/{}", share_id(i)), vec![5; 32]);
            }
        }
        let session_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build the session runtime");
        // The test's own waits run here, so a stalled session worker cannot
        // stall the deadlines that report it.
        let watch_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build the watch runtime");
        let _open_on_drop = OpenOnDrop(held.clone());

        let bus = Arc::new(ConditionBus::new());
        let store: Arc<dyn holon_secrets::KeychainStore> = held.clone();
        let credentials = Arc::new(ShareCredentials::with_stores(
            store.clone(),
            OwnerCustody::with_keychain(store, OWNER_ACCOUNT),
        ));
        let net = session_rt.block_on(async {
            Arc::new(ShareCredentialNet::start(credentials, bus.clone(), SLOW))
        });
        let port: Arc<dyn ShareCredentialPort> = net.clone();

        let started = Instant::now();
        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
        for (i, &k) in kinds.iter().enumerate() {
            let (port, done_tx) = (port.clone(), done_tx.clone());
            session_rt.spawn(async move {
                let outcome = call(port, k, i).await;
                // A case that already failed dropped the receiver.
                done_tx.send((i, outcome)).ok();
            });
        }
        let mut waiting_entries: Vec<(usize, String)> = kinds
            .iter()
            .enumerate()
            .map(|(i, &k)| (i, entry(k, i)))
            .collect();
        let entries_of =
            |w: &[(usize, String)]| w.iter().map(|(_, e)| e.clone()).collect::<Vec<_>>();

        let all = entries_of(&waiting_entries);
        let shown_at = watch_rt.block_on(until(&bus, |b| waiting(b).len() >= all.len()));
        let (pong_tx, pong_rx) = tokio::sync::oneshot::channel();
        // A late pong finds the receiver gone; that stall is the failure below.
        session_rt.spawn(async move { pong_tx.send(()).unwrap_or(()) });
        let pong = watch_rt.block_on(async { tokio::time::timeout(HANG_GUARD, pong_rx).await });
        let ping_failure = pong.is_err().then(|| {
            format!("ping did not answer while the keychain call was held ({HANG_GUARD:?})")
        });

        let shown_at = shown_at.ok_or_else(|| {
            TestCaseError::fail(format!(
                "condition not shown: {} held calls must each show `share-waiting-on-keychain` \
                 within {HANG_GUARD:?}; shown: {:?}; {}",
                kinds.len(),
                waiting(&bus),
                ping_failure.as_deref().unwrap_or("the ping answered")
            ))
        })?;
        if let Some(failure) = ping_failure {
            return Err(TestCaseError::fail(failure));
        }
        prop_assert!(
            shown_at.duration_since(started) >= SLOW,
            "the wait is disclosed only from the slow threshold ({SLOW:?}) on; it showed after {:?}",
            shown_at.duration_since(started)
        );
        shown_for(&bus, &all).map_err(TestCaseError::fail)?;

        // With one keychain call per request, the calls end one at a time.
        let one_call_each = seeded || answer == Answer::Deny || !kinds.contains(&Kind::OwnerKey);
        let mut outcomes: Vec<Option<anyhow::Result<()>>> = kinds.iter().map(|_| None).collect();
        if !one_call_each {
            held.open();
        }
        while !waiting_entries.is_empty() {
            if one_call_each {
                held.let_one_through();
            }
            let ended =
                watch_rt.block_on(async { tokio::time::timeout(HANG_GUARD, done_rx.recv()).await });
            let (i, outcome) = match ended {
                Ok(Some(ended)) => ended,
                Ok(None) | Err(_) => {
                    return Err(TestCaseError::fail(format!(
                        "a released keychain call did not return within {HANG_GUARD:?}"
                    )));
                }
            };
            outcomes[i] = Some(outcome);
            waiting_entries.retain(|(j, _)| *j != i);
            let still = entries_of(&waiting_entries);
            let settled = watch_rt.block_on(until(&bus, |b| waiting(b).len() <= still.len()));
            prop_assert!(
                settled.is_some(),
                "the ended call's condition did not clear within {HANG_GUARD:?}; shown: {:?}",
                waiting(&bus)
            );
            // With an open gate the other calls may have ended too; their
            // conditions clear as they end.
            let check = if one_call_each {
                shown_for
            } else {
                shown_within
            };
            check(&bus, &still).map_err(|e| {
                TestCaseError::fail(format!(
                    "the end of one call changed the condition of another waiting call: {e}"
                ))
            })?;
        }

        for (i, (&k, outcome)) in kinds.iter().zip(outcomes).enumerate() {
            let outcome = outcome.expect("every call ended above");
            let (service, account) = match k {
                Kind::OwnerKey => (OWNER_KEYCHAIN_SERVICE, OWNER_ACCOUNT.to_string()),
                _ => (SHARE_CAPABILITY_SERVICE, format!("share/{}", share_id(i))),
            };
            match (answer, k, outcome) {
                (Answer::Deny, _, Ok(())) => {
                    return Err(TestCaseError::fail(format!(
                        "{k:?}: a denied keychain call cannot succeed"
                    )));
                }
                (Answer::Deny, _, Err(e)) => {
                    let msg = format!("{e:#}");
                    prop_assert!(
                        msg.contains(PROMPT_DENIED)
                            && msg.contains(service)
                            && msg.contains(&account),
                        "{:?}: the keychain's own error must reach the caller naming {}/{}; got {}",
                        k,
                        service,
                        account,
                        msg
                    );
                }
                (Answer::Allow, Kind::LoadCapability, Err(e)) if !seeded => {
                    let msg = format!("{e:#}");
                    prop_assert!(
                        msg.contains("no capability secret is filed"),
                        "an absent capability is its own named error; got {}",
                        msg
                    );
                }
                (Answer::Allow, _, Err(e)) => {
                    return Err(TestCaseError::fail(format!(
                        "{k:?} (seeded: {seeded}): an allowed keychain call must succeed: {e:#}"
                    )));
                }
                (Answer::Allow, Kind::LoadCapability, Ok(())) => {
                    prop_assert!(seeded, "a load of an absent capability cannot succeed")
                }
                (Answer::Allow, _, Ok(())) => {}
            }
        }

        prop_assert!(
            waiting(&bus).is_empty(),
            "every call ended, so no wait is left; shown: {:?}",
            waiting(&bus)
        );
        prop_assert_eq!(
            tokens_left(&net),
            0,
            "an ended call leaves no token in the share-credential net"
        );
        drop(port);
        drop(net);
        drop(session_rt);
        Ok(())
    }
}
