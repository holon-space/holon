use std::future::Future;
use std::ops::Add;
use std::ops::Sub;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::task::Context as TaskContext;
use std::task::Poll;
use std::time::Duration;

use anyhow::Context;
use futures::future::BoxFuture;

/// The one port for physical time, wall and monotonic. Passed as a typed
/// value so a test can drive every timer instead of the ambient system clock.
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// Milliseconds since the Unix epoch.
    fn now_millis(&self) -> i64;

    fn now(&self) -> Mono;

    fn sleep_until(&self, deadline: Mono) -> BoxFuture<'static, ()>;

    /// For threads that are not on an async runtime.
    fn sleep_blocking(&self, d: Duration);

    /// Seconds to add to UTC for the user's local wall clock at `millis`.
    /// Carried by the clock rather than read from `chrono::Local` at the use
    /// site because wasm32 targets ship no tz database: there `chrono::Local`
    /// silently *is* UTC, which mints the day page on the wrong calendar date
    /// for every user whose zone disagrees with UTC. Takes the instant so a
    /// caller that already sampled the clock cannot read a second, later one.
    fn utc_offset_seconds_at(&self, millis: i64) -> i32;
}

fn local_offset(clock: &dyn Clock, millis: i64) -> anyhow::Result<chrono::FixedOffset> {
    let secs = clock.utc_offset_seconds_at(millis);
    chrono::FixedOffset::east_opt(secs).ok_or_else(|| {
        anyhow::anyhow!("clock reported an out-of-range utc offset of {secs}s (±86399s fits)")
    })
}

/// The host's local offset at `millis`, per-instant so a DST boundary between
/// two readings is honoured. Returns 0 on wasm32, where there is no tz data —
/// a wasm build must inject an offset instead of relying on this.
pub fn host_utc_offset_seconds(millis: i64) -> i32 {
    use chrono::Offset as _;
    let dt = chrono::DateTime::from_timestamp_millis(millis)
        .expect("clock now_millis out of DateTime range");
    dt.with_timezone(&chrono::Local)
        .offset()
        .fix()
        .local_minus_utc()
}

/// DI seam for the wall-clock authority the `ClockScheduler` ticks on. Every DI
/// root must register it: production with [`SystemClock`], a test wiring with a
/// controllable [`TestClock`] so the keystone `AdvanceDay` transition advances
/// time through the real scheduler path (never a raw `clock`-relation write).
/// Resolving it from a root without one panics, naming this type. A wrapper
/// newtype (not a bare `Arc<dyn Clock>`) so fluxdi keys on one stable type both
/// sides name.
#[derive(Clone)]
pub struct InjectedClock(pub Arc<dyn Clock>);

impl std::fmt::Debug for InjectedClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("InjectedClock").field(&self.0).finish()
    }
}

/// Monotonic instant: the offset from the clock's origin. Values from
/// different clock implementations are not comparable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Mono(Duration);

impl Mono {
    pub const fn from_origin(offset: Duration) -> Self {
        Self(offset)
    }

    pub const fn since_origin(self) -> Duration {
        self.0
    }
}

impl Add<Duration> for Mono {
    type Output = Mono;

    fn add(self, rhs: Duration) -> Mono {
        Mono(
            self.0
                .checked_add(rhs)
                .unwrap_or_else(|| panic!("Mono overflow: {:?} + {rhs:?}", self.0)),
        )
    }
}

impl Sub<Mono> for Mono {
    type Output = Duration;

    fn sub(self, rhs: Mono) -> Duration {
        self.0.checked_sub(rhs.0).unwrap_or_else(|| {
            panic!(
                "Mono subtraction went negative: {:?} - {:?} (rhs is later)",
                self.0, rhs.0
            )
        })
    }
}

/// Returned by [`ClockExt::timeout`] when the deadline passed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("deadline elapsed")]
pub struct Elapsed;

/// Derived timer helpers. Generic methods would make `Clock` not object-safe,
/// so they live here, and every `Clock` (including `dyn Clock`) gets them.
pub trait ClockExt: Clock {
    fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
        self.sleep_until(self.now() + d)
    }

    fn timeout<F: Future>(&self, d: Duration, f: F) -> Timeout<F> {
        Timeout {
            future: Box::pin(f),
            deadline: self.sleep(d),
        }
    }

    /// First tick is immediate; a late tick skips the missed ticks, like
    /// tokio's `MissedTickBehavior::Skip`.
    fn interval(self: &Arc<Self>, period: Duration) -> Interval<Self> {
        assert!(!period.is_zero(), "interval period must be non-zero");
        Interval {
            next: self.now(),
            clock: Arc::clone(self),
            period,
        }
    }

    fn since(&self, t: Mono) -> Duration {
        self.now() - t
    }
}

impl<C: Clock + ?Sized> ClockExt for C {}

pub struct Timeout<F> {
    future: Pin<Box<F>>,
    deadline: BoxFuture<'static, ()>,
}

impl<F: Future> Future for Timeout<F> {
    type Output = Result<F::Output, Elapsed>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        if let Poll::Ready(out) = self.future.as_mut().poll(cx) {
            return Poll::Ready(Ok(out));
        }
        self.deadline.as_mut().poll(cx).map(|()| Err(Elapsed))
    }
}

pub struct Interval<C: Clock + ?Sized> {
    clock: Arc<C>,
    next: Mono,
    period: Duration,
}

impl<C: Clock + ?Sized> Interval<C> {
    /// Waits for the next tick and returns its scheduled instant.
    pub async fn tick(&mut self) -> Mono {
        let deadline = self.next;
        self.clock.sleep_until(deadline).await;
        self.next = next_tick_skipping(deadline, self.clock.now(), self.period);
        deadline
    }
}

/// The first tick on the `deadline + k * period` grid that lies after `now`.
fn next_tick_skipping(deadline: Mono, now: Mono, period: Duration) -> Mono {
    let late_into_period = (now - deadline).as_nanos() % period.as_nanos();
    let late_into_period = Duration::from_nanos(
        u64::try_from(late_into_period).expect("a remainder of a Duration fits u64 nanos"),
    );
    now + (period - late_into_period)
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
type OriginInstant = tokio::time::Instant;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
type OriginInstant = web_time::Instant;

/// One origin per process, so every real-time `Mono` is comparable with every
/// other. Tokio's clock on native, so a paused tokio runtime pauses it too.
fn origin() -> OriginInstant {
    static ORIGIN: std::sync::OnceLock<OriginInstant> = std::sync::OnceLock::new();
    *ORIGIN.get_or_init(OriginInstant::now)
}

fn real_now() -> Mono {
    Mono(origin().elapsed())
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn real_sleep_until(deadline: Mono) -> BoxFuture<'static, ()> {
    Box::pin(tokio::time::sleep_until(origin() + deadline.0))
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn real_sleep_until(_: Mono) -> BoxFuture<'static, ()> {
    panic!("no timer on wasm32-unknown-unknown: a browser Clock implementation is not built yet")
}

/// The durations product code waits for. `Default` is production; an embedder
/// overrides them by registering [`InjectedTimings`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timings {
    /// An actor command running longer than this is reported as stuck.
    pub actor_hang: Duration,
    /// The first "still running" warning for a slow actor command, capped at
    /// `actor_hang`.
    pub actor_first_warning: Duration,
    /// How often the Loro boot gate repeats its "still waiting" warning. Same
    /// value as the MCP client's gate waiter: one gate-escape policy.
    pub boot_gate_warn_every: Duration,
    /// After this the Loro reconcile loop starts anyway, in disclosed
    /// degraded mode.
    pub boot_gate_watchdog: Duration,
    /// A schema statement waits this long for a table or view that it needs.
    pub ddl_dependency_wait: Duration,
    /// The database drops an idle watch view only after this long without a
    /// write.
    pub idle_view_quiet: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            actor_hang: Duration::from_secs(30),
            actor_first_warning: Duration::from_secs(5),
            boot_gate_warn_every: Duration::from_secs(60),
            boot_gate_watchdog: Duration::from_secs(600),
            ddl_dependency_wait: Duration::from_secs(120),
            idle_view_quiet: Duration::from_secs(2),
        }
    }
}

/// DI key for [`Timings`]; an unregistered container uses
/// `Timings::default()`.
#[derive(Debug, Clone)]
pub struct InjectedTimings(pub Arc<Timings>);

/// Production clock: reads the real system time.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_millis(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn now(&self) -> Mono {
        real_now()
    }

    fn sleep_until(&self, deadline: Mono) -> BoxFuture<'static, ()> {
        real_sleep_until(deadline)
    }

    fn sleep_blocking(&self, d: Duration) {
        std::thread::sleep(d)
    }

    fn utc_offset_seconds_at(&self, millis: i64) -> i32 {
        host_utc_offset_seconds(millis)
    }
}

/// Deterministic wall clock for tests — instant AND zone. Cheap to clone;
/// clones share the same instant. Its monotonic time and timers are real.
///
/// The offset defaults to [`TestClock::DEFAULT_UTC_OFFSET_SECONDS`], a fixed
/// zone that is deliberately NOT UTC: a date assertion written against a
/// UTC-equivalent clock passes whether or not the code under test honours the
/// zone at all, which is how the browser day-page bug survived a green suite.
#[derive(Debug, Clone)]
pub struct TestClock {
    millis: Arc<AtomicI64>,
    utc_offset_seconds: i32,
    jumped: tokio::sync::watch::Sender<Duration>,
}

impl TestClock {
    /// +14:00 (Pacific/Kiritimati) — the furthest zone ahead of UTC, so a
    /// calendar date computed in UTC differs from the local one for the widest
    /// part of the day.
    pub const DEFAULT_UTC_OFFSET_SECONDS: i32 = 14 * 3600;

    pub fn new(start_millis: i64) -> Self {
        Self::with_utc_offset(start_millis, Self::DEFAULT_UTC_OFFSET_SECONDS)
    }

    pub fn with_utc_offset(start_millis: i64, utc_offset_seconds: i32) -> Self {
        Self {
            millis: Arc::new(AtomicI64::new(start_millis)),
            utc_offset_seconds,
            jumped: tokio::sync::watch::Sender::new(Duration::ZERO),
        }
    }
    pub fn set(&self, millis: i64) {
        self.millis.store(millis, Ordering::SeqCst);
    }
    /// Advance by `delta_millis` and return the new value.
    pub fn advance(&self, delta_millis: i64) -> i64 {
        self.millis.fetch_add(delta_millis, Ordering::SeqCst) + delta_millis
    }
    /// Move [`Clock::now`] ahead by `by` and wake every sleep that is due then.
    /// The wall time stays.
    pub fn jump(&self, by: Duration) {
        self.jumped.send_modify(|jumped| *jumped += by);
    }
}

impl Clock for TestClock {
    fn now_millis(&self) -> i64 {
        self.millis.load(Ordering::SeqCst)
    }

    fn now(&self) -> Mono {
        real_now() + *self.jumped.borrow()
    }

    fn sleep_until(&self, deadline: Mono) -> BoxFuture<'static, ()> {
        let mut jumped = self.jumped.subscribe();
        Box::pin(async move {
            loop {
                let left = deadline.0.saturating_sub(*jumped.borrow_and_update());
                tokio::select! {
                    () = real_sleep_until(Mono(left)) => return,
                    Ok(()) = jumped.changed() => {}
                }
            }
        })
    }

    fn sleep_blocking(&self, d: Duration) {
        std::thread::sleep(d)
    }

    fn utc_offset_seconds_at(&self, _: i64) -> i32 {
        self.utc_offset_seconds
    }
}

/// Temporal granularity of a `clock` relation row (ADR 0024 P5; C6). `Day` is
/// always materialized (always-on, one write/day). `Hour`/`Minute` are finer
/// grains materialized only while at least one net reads them
/// (subscription-counted — see `ClockSchedulerHandle::subscribe`), so a net
/// that never asks for minute resolution never pays for minute-rollover writes.
///
/// A parse-don't-validate enum, never a stringly `grain` column: the only way
/// to name a grain is a variant, and [`Grain::sample`] is the single place that
/// maps a wall-clock instant to the `(epoch_day, today)` the relation stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Grain {
    Day,
    Hour,
    Minute,
}

/// The two `clock`-relation column values for one grain at one instant: the
/// monotone integer tick (stored in the `epoch_day` column — a misnomer kept
/// for day back-compat; for finer grains it holds epoch-hours / epoch-minutes)
/// and the human label (stored in the `today` column).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrainSample {
    /// Monotone integer count of grain-units since the Unix epoch, in local
    /// wall-clock time. Goes backwards on a backwards clock change (DST /
    /// travel west), which is exactly what lets temporal guards
    /// re-converge.
    pub tick: i64,
    /// Human label of the truncated instant (`YYYY-MM-DD` for day,
    /// `YYYY-MM-DDThh` for hour, `YYYY-MM-DDThh:mm` for minute).
    pub label: String,
}

impl Grain {
    /// The inverse of [`Grain::as_str`].
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "day" => Ok(Grain::Day),
            "hour" => Ok(Grain::Hour),
            "minute" => Ok(Grain::Minute),
            other => anyhow::bail!("{other:?} is no clock grain (day, hour or minute)"),
        }
    }

    /// The `grain` primary-key value stored in the `clock` relation.
    pub fn as_str(self) -> &'static str {
        match self {
            Grain::Day => "day",
            Grain::Hour => "hour",
            Grain::Minute => "minute",
        }
    }

    /// Whole seconds in one grain-unit — the divisor turning epoch-seconds into
    /// a monotone per-grain tick.
    fn unit_seconds(self) -> i64 {
        match self {
            Grain::Day => 86_400,
            Grain::Hour => 3_600,
            Grain::Minute => 60,
        }
    }

    /// `chrono` format string for this grain's label (truncates finer fields).
    fn label_fmt(self) -> &'static str {
        match self {
            Grain::Day => "%Y-%m-%d",
            Grain::Hour => "%Y-%m-%dT%H",
            Grain::Minute => "%Y-%m-%dT%H:%M",
        }
    }

    /// The `(tick, label)` pair for this grain at the injected clock's *local*
    /// instant. For [`Grain::Day`] `tick` equals [`CalendarDate::epoch_day`]
    /// and `label` equals [`CalendarDate::ymd`], so the day path is
    /// byte-for-byte the pre-C6 behaviour.
    /// Fails loud on a clock whose instant or zone is out of range, so the
    /// clock seed's degrade (`ClockNotRunning`) carries it instead of a panic
    /// aborting the boot.
    pub fn sample(self, clock: &dyn Clock) -> anyhow::Result<GrainSample> {
        let millis = clock.now_millis();
        let dt = chrono::DateTime::from_timestamp_millis(millis)
            .ok_or_else(|| anyhow::anyhow!("clock now_millis {millis} is out of DateTime range"))?;
        let naive = dt
            .with_timezone(&local_offset(clock, millis)?)
            .naive_local();
        // Treat the local wall-clock reading as if UTC to get a monotone
        // integer that ticks at each *local* grain boundary. `div_euclid`
        // floors toward negative infinity so pre-epoch instants still land in
        // the right bucket.
        let secs = naive.and_utc().timestamp();
        Ok(GrainSample {
            tick: secs.div_euclid(self.unit_seconds()),
            label: naive.format(self.label_fmt()).to_string(),
        })
    }
}

/// A parsed `every(<interval>)` recurrence: `count` units of `grain` (ADR 0024
/// P5, time-as-data). It carries no engine polling — [`Recurrence::desugar`]
/// turns it into a read arc on the `clock` relation, so a periodic transition
/// is an ordinary reactive guard that re-fires when the grain's row updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recurrence {
    /// How many grain-units per period (`every 2 hours` -> 2). Always `>= 1`.
    pub count: u32,
    /// The clock grain the recurrence reads.
    pub grain: Grain,
}

/// The read-arc desugaring of a [`Recurrence`]: the grain to subscribe plus a
/// SQL `SELECT` over the `clock` relation that yields exactly one row on the
/// periods where the recurrence fires (and none otherwise).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecurrenceReadArc {
    /// The grain whose ticking the recurrence depends on — the caller must hold
    /// a subscription for it (fine grains do not tick otherwise).
    pub grain: Grain,
    /// A `SELECT epoch_day AS tick, today AS label FROM clock WHERE ...`
    /// yielding a row only on firing periods. Joined into a transition
    /// guard by the compiler.
    pub read_arc_sql: String,
}

impl Recurrence {
    /// Parse an interval like `1d` / `2h` / `30m` / `day` / `2 hours` /
    /// `hourly` / `1w` into a [`Recurrence`]. Fails loud on anything else —
    /// including recurrences coarser than a day (`year` / `month`), which need
    /// an anniversary predicate the day grain cannot express and are out of
    /// C6 scope.
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        let raw = s.trim();
        let raw = raw.strip_prefix("every").map(str::trim).unwrap_or(raw);
        // Split an optional leading integer from the unit word.
        let (count, unit) = match raw.find(|c: char| c.is_alphabetic()) {
            Some(0) => (1u32, raw),
            Some(idx) => {
                let count: u32 = raw[..idx].trim().parse().with_context(|| {
                    format!("recurrence count in {s:?} is not a positive integer")
                })?;
                (count, raw[idx..].trim())
            }
            None => anyhow::bail!("recurrence {s:?} has no time unit (expected day/hour/minute)"),
        };
        if count == 0 {
            anyhow::bail!("recurrence {s:?} has a zero count");
        }
        let (grain, multiplier) = match unit.to_ascii_lowercase().as_str() {
            "d" | "day" | "days" | "daily" => (Grain::Day, 1),
            "w" | "week" | "weeks" | "weekly" => (Grain::Day, 7),
            "h" | "hour" | "hours" | "hourly" => (Grain::Hour, 1),
            "m" | "min" | "mins" | "minute" | "minutes" => (Grain::Minute, 1),
            "y" | "year" | "years" | "yearly" | "annually" | "month" | "months" | "monthly" => {
                anyhow::bail!(
                    "recurrence {s:?} is coarser than a day; year/month need an anniversary \
                     predicate the clock grain cannot express (C6 supports minute/hour/day/week)"
                )
            }
            other => anyhow::bail!("unknown recurrence unit {other:?} in {s:?}"),
        };
        Ok(Recurrence {
            count: count * multiplier,
            grain,
        })
    }

    /// Desugar to a read arc on the `clock` relation. The `epoch_day % count =
    /// 0` predicate gates multi-unit periods (`every 2 hours` -> even
    /// epoch-hours); `count == 1` fires on every boundary.
    pub fn desugar(self) -> RecurrenceReadArc {
        RecurrenceReadArc {
            grain: self.grain,
            read_arc_sql: format!(
                "SELECT epoch_day AS tick, today AS label FROM clock WHERE grain = '{}' AND \
                 epoch_day % {} = 0",
                self.grain.as_str(),
                self.count,
            ),
        }
    }
}

/// A calendar date proven to be a real `YYYY-MM-DD`. The only constructors are
/// parsers ([`CalendarDate::parse`], [`CalendarDate::from_clock`]), so callers
/// never carry an unvalidated date `String` (parse-don't-validate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarDate(chrono::NaiveDate);

impl CalendarDate {
    /// Parse a `YYYY-MM-DD` string, failing loud on any other shape.
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        let date = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .with_context(|| format!("CalendarDate expects YYYY-MM-DD, got {s:?}"))?;
        Ok(Self(date))
    }

    /// The *local* calendar date at the instant the injected clock reports.
    /// Replaces the SQL `date('now','localtime')` the journal trigger used to
    /// run, sourced from the deterministic injected [`Clock`] instead.
    ///
    /// Panics on a clock out of range, unlike [`Grain::sample`], which carries
    /// it to the boot's clock degrade: this helper has no production caller —
    /// it is the reference model's `today` — so there is no degrade to reach.
    pub fn from_clock(clock: &dyn Clock) -> Self {
        let millis = clock.now_millis();
        let dt = chrono::DateTime::from_timestamp_millis(millis)
            .expect("clock now_millis out of DateTime range");
        let offset = local_offset(clock, millis).expect("clock utc offset out of range");
        Self(dt.with_timezone(&offset).date_naive())
    }

    /// Canonical `YYYY-MM-DD` rendering — the `today` column value.
    pub fn ymd(self) -> String {
        self.0.format("%Y-%m-%d").to_string()
    }

    /// The calendar date `days` days after this one (negative goes backwards).
    /// Used by the reference model to advance its `today` in lockstep with a
    /// clock the SUT moves by whole days (ADR 0024 §6).
    pub fn add_days(self, days: i64) -> Self {
        Self(
            self.0
                .checked_add_signed(chrono::Duration::days(days))
                .expect("CalendarDate::add_days out of range"),
        )
    }

    /// Days since the Unix epoch (1970-01-01): a monotone integer temporal
    /// guards compare in SQL without parsing dates. Goes backwards on a
    /// backwards day change, which is exactly what lets guards re-converge.
    pub fn epoch_day(self) -> i64 {
        self.0
            .signed_duration_since(
                chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("1970-01-01 is a valid date"),
            )
            .num_days()
    }
}

/// Free helper for sites that have no clock to inject (free constructors,
/// `Default`). Routes through [`SystemClock`] — the single chokepoint that a
/// future change can make injectable. Prefer holding a `Clock` where a `self`
/// exists (see `SqlOperationProvider`).
pub fn now_millis() -> i64 {
    SystemClock.now_millis()
}

#[cfg(test)]
mod tests;
