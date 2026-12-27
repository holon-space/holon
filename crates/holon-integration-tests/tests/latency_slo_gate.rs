//! **The latency SLO as a GATE — Martin's ruling D50.a (2026-08-31).**
//!
//! The SLO ("interaction→projection-visible p95 < 200ms") had an oracle that
//! painted a banner and no automated check that could fail a build:
//! `run_self_checks` skips the whole budget family against a live app, so the
//! running app could breach its own SLO with every check still green
//! (docs/Testing/bugfunnel/entries/
//! 2026-08-31-set-field-e2e-latency-exceeds-slo-on-empty-vault.md).
//!
//! Two rungs, because one number could not carry it. Gating raw `stage="e2e"`
//! measures the DRIVER, not the tree: `ms` is service time plus the wait behind
//! everything queued ahead, so it condemns a healthy pipeline typed at quickly
//! and clears a slow one driven slowly.
//!
//! * [`latency_slo_rung_service_time_p95`] — one interaction in flight
//!   (dispatch, settle, next), p95 over n ≥ 30 `set_field`-class writes.
//! * [`latency_slo_rung_drain_test`] — the controlled drain test (Martin's
//!   ruling D207.a): 600 `set_field` writes offered at 20/s through the
//!   fire-and-forget door, each to its own block, must all be visible within
//!   `N/f + s`. See `holon_api::latency_drain` for the rule and its proof. A
//!   wall-time failure while other processes held the CPU is INVALID, not red
//!   (Martin's ruling D228.a): see
//!   `holon_integration_tests::pbt::composed::host_contention`.
//! * [`a_slowed_pipeline_fails_the_drain_test`] — the same rule over 200
//!   writes, with a per-row delivery delay that halves the capacity, must not
//!   pass.
//! * [`latency_slo_rung_facade_origin_is_measured_and_not_pooled`] — an
//!   agent/MCP-driven operation through `HolonService::execute_operation` is
//!   measured at all, and its samples stay out of the UI percentile (D119.a).
//! * [`latency_slo_rung_a_facade_clock_in_flight_does_not_alter_a_ui_sample`] —
//!   the registry partition, against the real pipeline: a facade clock in
//!   flight leaves a concurrent UI interaction service-time eligible, and a
//!   delivery for a block both origins are waiting on closes BOTH.
//!
//! The service rung scores `holon_api::latency_slo::SloWindow`, the type the
//! runtime `latency-slo` oracle also scores, so the banner and this gate cannot
//! report different service numbers for the same pipeline. The window's
//! passive drain estimate is printed beside the drain test as a disclosure and
//! never judged.
//!
//! The drive reuses the keystone alphabet and drivers verbatim — the
//! `CreateBlockUnderFocus → FocusEditableText → TypeChars×N` prefix the
//! `latency-ratchet.jsonl` corpus already uses, replayed through
//! `ComposedSut<WideE2E>`. Nothing here is a second implementation of the SUT.
//!
//! **Why a p95 here when `docs/Testing/latency-ceilings.txt` gates p50.** That
//! file is a RATCHET: its ceilings hug the measurement, so p95's measured
//! 1.34x-3.35x run-to-run spread would flap it. This gate is not a ratchet — it
//! judges against the fixed 200ms SLO. Service p95 measured 30 · 38 · 47 · 58 ·
//! 63 · 68 · 69 ms over seven runs of an unmodified tree, so the worst observed
//! run clears the budget by 2.9x while the whole spread is 2.3x. The margin
//! absorbs the volatility that breaks a ratchet, and the statistic stays the
//! one the SLO actually names.
//!
//! @pbt kind gate
//! @pbt covers latency-slo-service-time — paced interaction→visible p95
//! @pbt covers latency-slo-throughput — controlled drain test at the floor
//! @pbt covers latency-slo-facade-origin — facade interactions measured, scored
//! apart
//! @pbt covers latency-slo-origin-partition — a facade clock in flight cannot
//! alter a UI sample

use std::collections::HashMap;

use holon::api::holon_service::HolonService;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::duration_budget::DurationBudget;
use holon_api::duration_budget::from_ms;
use holon_api::latency_drain::DRAIN_OFFER_EVERY;
use holon_api::latency_drain::DRAIN_PATIENCE;
use holon_api::latency_drain::DRAIN_TEST_SLACK;
use holon_api::latency_drain::DRAIN_WINDOW;
use holon_api::latency_drain::DRAIN_WRITES;
use holon_api::latency_drain::DrainTest;
use holon_api::latency_drain::DrainVerdict;
use holon_api::latency_drain::Drive;
use holon_api::latency_drain::Step;
use holon_api::latency_e2e::pending_targets;
use holon_api::latency_slo::ClockOrigin;
use holon_api::latency_slo::E2eSample;
use holon_api::latency_slo::MIN_SERVICE_SAMPLES;
use holon_api::latency_slo::RungVerdict;
use holon_api::latency_slo::SERVICE_TIME_SLO_MS;
use holon_api::latency_slo::SloWindow;
use holon_api::latency_slo::THROUGHPUT_FLOOR_WRITES_PER_SEC;
use holon_api::latency_slo::fault_injection::delivery_delay;
use holon_frontend::operations::OperationIntent;
use holon_frontend::reactive::dispatch_intent_through_armed_door;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::host_contention::DrainJudgement;
use holon_integration_tests::pbt::composed::host_contention::DriveUsage;
use holon_integration_tests::pbt::composed::host_contention::HostContention;
use holon_integration_tests::pbt::composed::host_contention::Refusal;
use holon_integration_tests::pbt::composed::host_contention::UsageMeter;
use holon_integration_tests::pbt::composed::host_contention::judge_drain;
use holon_integration_tests::pbt::composed::slo_probe::MAX_CONTENTION_MS;
use holon_integration_tests::pbt::composed::slo_probe::SloProbe;
use holon_integration_tests::pbt::composed::slo_probe::contention_ms;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::reference_state::ReferenceState;
use holon_integration_tests::pbt::transitions::CreateBlockUnderFocus;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_integration_tests::pbt::transitions::FocusEditableText;
use holon_integration_tests::pbt::transitions::TypeChars;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

/// Paced writes. Past [`MIN_SERVICE_SAMPLES`] with margin, because the
/// correlator only samples an interaction that produced a CDC delta — a rung
/// sized exactly at the floor would go `Unjudged` the first time one write
/// coalesced.
const PACED_WRITES: usize = 40;

/// How often the drive looks for new deliveries while it waits.
const DRAIN_POLL: std::time::Duration = std::time::Duration::from_millis(2);

/// The per-row delivery delay the drain teeth arm: capacity at most
/// 1000 / 200 = 5 writes/s, half the floor, however the rows batch.
const THROUGHPUT_TEETH_DELAY_MS: u64 = 200;

/// Writes the drain teeth drive. The gate's rule at a shorter `N`: at 5/s the
/// window is held full by about write 120.
const THROUGHPUT_TEETH_WRITES: usize = 200;

/// The block every write lands on. Born-equal id, so oracle and SUT share it
/// and no synthetic→real reconcile is in the measured path.
const HOST_ID: &str = "block:slo-gate-host";

/// The probe is process-global and both rungs clear it when they arm, so they
/// take turns. (Under nextest each test is its own process and this is free.)
static RUNG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn host_uri() -> EntityUri {
    EntityUri::parse(HOST_ID).expect("HOST_ID is a well-formed block uri")
}

/// The drain test's per-write target. One block per write: a delivered block
/// row carries no `write_seq` in this wiring, so the correlator closes the
/// NEWEST pending clock on a target and supersedes the rest. Distinct targets
/// make every closure the write's own.
const DRIVE_TARGET_PREFIX: &str = "block:slo-gate-burst-";

fn burst_target(i: usize) -> String {
    format!("{DRIVE_TARGET_PREFIX}{i}")
}

/// The drain test's warm-up write lands here.
fn warm_up_target() -> String {
    format!("{DRIVE_TARGET_PREFIX}warm-up")
}

/// What the drain test's setup creates for it.
#[derive(Clone, Copy, PartialEq)]
enum DriveTargets {
    Skip,
    Create { writes: usize },
    Fence,
}

/// Whether a run's host must pass [`require_a_judgeable_host`] before setup.
#[derive(Clone, Copy, PartialEq)]
enum Host {
    Admitted,
    Any,
}

/// Bring the SUT to "an editor is open on a block we own" — the exact prefix
/// the latency-ratchet corpus uses — plus the fence report's target rows
/// when asked. Nothing here is measured.
fn setup_sequence(targets: DriveTargets) -> Vec<E2ETransition> {
    let names: Vec<String> = match targets {
        DriveTargets::Skip | DriveTargets::Create { .. } => Vec::new(),
        DriveTargets::Fence => [FENCE_TYPED, FENCE_SUBJECT, FENCE_AFTER]
            .map(String::from)
            .to_vec(),
    };
    // Burst targets FIRST, then the host, then the focus: a create moves the
    // editor, so focusing the host has to be the last thing the prefix does.
    let mut v: Vec<E2ETransition> = names
        .iter()
        .map(|name| {
            E2ETransition::CreateBlockUnderFocus(CreateBlockUnderFocus {
                content: format!("burst target {name}"),
                id: Some(EntityUri::parse(name).expect("burst target is a well-formed uri")),
            })
        })
        .collect();
    v.push(E2ETransition::CreateBlockUnderFocus(
        CreateBlockUnderFocus {
            content: "slo gate host".to_string(),
            id: Some(host_uri()),
        },
    ));
    v.push(E2ETransition::FocusEditableText(FocusEditableText {
        block_id: host_uri(),
    }));
    v
}

/// `n` single-character editor commits. Each one is a `set_field`-class write:
/// the editor VM commits every keystroke, which is the op the dogfood run
/// measured and the op this SLO is about.
fn write_sequence(n: usize) -> Vec<E2ETransition> {
    (0..n)
        .map(|i| {
            E2ETransition::TypeChars(TypeChars {
                // Cycle the alphabet rather than repeating one char: an
                // identity re-commit produces no CDC delta and therefore no
                // sample at all.
                text: ((b'a' + (i % 26) as u8) as char).to_string(),
            })
        })
        .collect()
}

/// Boot the SUT and run the (unmeasured) setup prefix. Admission is judged on
/// the boot's own DDL, before the setup spends minutes creating drive targets.
fn boot(targets: DriveTargets, host: Host) -> (ComposedSut<WideE2E>, ReferenceState) {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <ComposedSut<WideE2E> as StateMachineTest>::init_test(&ref_state);
    if host == Host::Admitted {
        require_a_judgeable_host();
    }
    for t in setup_sequence(targets) {
        assert!(
            WideE2EMachine::preconditions(&ref_state, &t),
            "latency-slo gate: setup transition {t:?} violates its precondition against the \
             booted oracle — the prefix is malformed (fix it, do not skip it)"
        );
        ref_state = WideE2EMachine::apply(ref_state, &t);
        sut = <ComposedSut<WideE2E> as StateMachineTest>::apply(sut, &ref_state, t);
    }
    if let DriveTargets::Create { writes } = targets {
        create_burst_targets(&sut, writes);
    }
    (sut, ref_state)
}

/// The drain test's rows, beside the host. Settled once, after the last one:
/// the file sync spaces the writes of a page, so a settle per row would wait
/// for each of them. The oracle does not learn of these rows.
fn create_burst_targets(sut: &ComposedSut<WideE2E>, writes: usize) {
    let engine = sut
        .handle()
        .reactive()
        .expect("the full-headless draw boots a reactive engine");
    let store = sut
        .handle()
        .engine()
        .expect("the full-headless draw boots a Turso BackendEngine");
    sut.runtime().block_on(async {
        let host = store
            .execute_query(
                format!("SELECT parent_id FROM block_raw WHERE id = '{HOST_ID}'"),
                HashMap::new(),
                None,
            )
            .await
            .expect("the store reads the host's row");
        let parent = &host[0]["parent_id"];
        for target in (0..writes)
            .map(burst_target)
            .chain(std::iter::once(warm_up_target()))
        {
            let params = HashMap::from([
                (
                    "content".to_string(),
                    Value::String(format!("burst target {target}")),
                ),
                (
                    "content_type".to_string(),
                    Value::String("text".to_string()),
                ),
                ("id".to_string(), Value::String(target)),
                ("parent_id".to_string(), parent.clone()),
            ]);
            dispatch_intent_through_armed_door(
                &engine,
                OperationIntent::new(EntityName::new("block"), "create".to_string(), params),
            )
            .await
            .expect("the awaiting door lands the create of a burst target");
        }
    });
    sut.settle_projections();
}

/// Refuse to score a run the host was too busy to judge.
///
/// Wall-clock latency here moves more with host business than with any code
/// change: on a contended box this rung measured service p95 455ms and drain
/// 2.2/s, against 45ms and 44/s on a quiet one — the same tree, minutes apart.
/// Judging that would make the gate something people re-run until green.
///
/// The cut is a `small` budget: under `enforce` a refused run panics with
/// INVALID, so a reader can tell a run that judged nothing from one that judged
/// the tree slow; under `measure` it writes its ledger line and the rungs run.
///
/// `just timing-gate` waits for the admission line.
fn require_a_judgeable_host() {
    let Some(ddl) = contention_ms() else {
        panic!(
            "[latency-slo gate] INVALID (this test fails WITHOUT a verdict on the tree): the \
             boot emitted no `matview_ddl` events, so \
             the contention covariate is missing and this run cannot be certified quiet enough \
             to judge. The probe layer or the storage boot changed — investigate, do not relax."
        );
    };
    eprintln!(
        "[latency-slo gate] host contention: mean boot matview_ddl {ddl:.1}ms, cut {MAX_CONTENTION_MS:.0}ms"
    );
    DurationBudget::small(
        "boot matview_ddl mean (host contention cut)",
        from_ms(MAX_CONTENTION_MS).expect("the contention cut is a duration"),
    )
    .check(from_ms(ddl).expect("a mean DDL time is a duration"))
    .unwrap_or_else(|e| {
        panic!(
            "[latency-slo gate] INVALID (this test fails WITHOUT a verdict on the tree): {e}: \
             the host was too busy for a wall-clock latency verdict. NOTHING was scored — this \
             is not evidence the tree regressed. Re-run on a quiet machine. If it persists on an \
             idle host, the tree itself slowed boot DDL, which is a finding (see \
             docs/Testing/latency-ceilings.txt)."
        )
    });
    // Under `measure` the check above is `Ok` over the cut too.
    if ddl <= MAX_CONTENTION_MS {
        eprintln!("[latency-slo gate] host admitted");
    }
}

/// One drain drive: the wall-time verdict, and what the process spent on it.
struct DrainRun {
    verdict: DrainVerdict,
    /// Reported, never judged.
    longest_wait: std::time::Duration,
    /// From the warm-up dispatch to the end of the drive.
    host: HostContention,
}

impl DrainRun {
    fn judge(&self) -> DrainJudgement {
        judge_drain(&self.verdict, &self.host)
    }
}

/// The drive's samples: those on its targets. Any other UI interaction in the
/// window is not the drive's to count.
fn collect_drive_samples(probe: &SloProbe, seen: &mut usize, into: &mut Vec<E2eSample>) {
    let fresh = probe.samples_after(ClockOrigin::Ui, *seen);
    *seen += fresh.len();
    into.extend(
        fresh
            .into_iter()
            .filter(|s| s.target.starts_with(DRIVE_TARGET_PREFIX)),
    );
}

/// Drive the controlled drain test through the production fire-and-forget
/// door, as [`Drive`] schedules it, with `delay_ms` per row armed in
/// `LiveData::subscribe`, and meter the process over the drive.
fn run_drain_test(sut: &ComposedSut<WideE2E>, test: DrainTest, delay_ms: u64) -> DrainRun {
    let engine = sut
        .handle()
        .reactive()
        .expect("the full-headless draw boots a reactive engine");
    let mut drive = Drive::new(
        test,
        warm_up_target(),
        (0..test.writes()).map(burst_target).collect(),
    );

    let probe = SloProbe::arm();
    let delay = sut.delivery_delay().arm(delay_ms);
    let (samples, host) = sut.runtime().block_on(async {
        engine.ui_state().set_detached_dispatch(true);
        let mut seen = 0;
        let mut samples = Vec::new();
        let mut meter = None;
        loop {
            let now = std::time::Instant::now();
            collect_drive_samples(&probe, &mut seen, &mut samples);
            match drive.step(now, &samples, pending_targets) {
                Step::Dispatch { target } => {
                    // Metered from the warm-up on: the drive waits for the
                    // warm-up's delivery before write 0, so the counter read
                    // cannot delay a measured write.
                    if target == warm_up_target() {
                        meter = Some(UsageMeter::start());
                    }
                    let mut params = HashMap::new();
                    params.insert("id".to_string(), Value::String(target.clone()));
                    params.insert("field".to_string(), Value::String("content".to_string()));
                    params.insert(
                        "value".to_string(),
                        Value::String(format!("drained {target}")),
                    );
                    drive.dispatched(std::time::Instant::now());
                    dispatch_intent_through_armed_door(
                        &engine,
                        OperationIntent::new(
                            EntityName::new("block"),
                            "set_field".to_string(),
                            params,
                        ),
                    )
                    .await
                    .expect("the detached door accepts a content write");
                }
                Step::Wait { until } => {
                    // Not a tokio timer: the SUT's workers starve the runtime's
                    // timers by up to ~200 ms, which would make the driver
                    // late. `block_on` runs on no worker, so blocking it stalls
                    // nothing.
                    std::thread::sleep(until.saturating_duration_since(now).min(DRAIN_POLL));
                }
                Step::Done => break,
            }
        }
        let host = meter
            .expect("the drive dispatches its warm-up write first")
            .finish();
        engine.ui_state().set_detached_dispatch(false);
        (samples, host)
    });
    drop(delay);
    let lost: Vec<_> = probe
        .lost_clocks()
        .into_iter()
        .filter(|l| l.target.starts_with(DRIVE_TARGET_PREFIX))
        .collect();
    drop(probe);
    assert!(
        lost.is_empty(),
        "[latency-slo gate] the correlator dropped drive clocks unmeasured: {lost:?}. The \
         window keeps drive clocks below its capacity and the drive ends before one waits \
         {DRAIN_PATIENCE:?}, below its expiry, so the drive broke: the run judges nothing"
    );
    let verdict = drive.verdict();
    let longest_wait = drive.longest_wait();
    let ratio = match &verdict {
        DrainVerdict::Pass { completion, limit }
        | DrainVerdict::Late {
            completion: Some(completion),
            limit,
            ..
        } => format!("{:.2}", completion.as_secs_f64() / limit.as_secs_f64()),
        _ => "-".to_string(),
    };
    eprintln!(
        "[latency-slo gate] drain calibration: delay={delay_ms}ms/row C/L={ratio} \
         verdict={verdict:?} limit={:?} longest_wait={longest_wait:?}",
        test.limit(),
    );
    eprintln!("[latency-slo gate] drain host: {host}");
    let mut window = SloWindow::new(
        ClockOrigin::Ui,
        samples.len().max(1),
        SERVICE_TIME_SLO_MS,
        THROUGHPUT_FLOOR_WRITES_PER_SEC,
    );
    for s in samples {
        window.record(s);
    }
    eprintln!("[latency-slo gate] drain window: {}", window.report());
    if window.drain_estimate().is_below() {
        eprintln!(
            "[latency-slo gate] WARNING (disclosure, not a verdict): the passive drain estimate \
             is below the floor over this run: {:?}",
            window.drain_estimate(),
        );
    }
    DrainRun {
        verdict,
        longest_wait,
        host,
    }
}

/// Fail with the window's full report. A latency red must say what it measured
/// — "the gate went red" with no number is not actionable.
fn assert_rung(name: &str, verdict: RungVerdict, window: &SloWindow) {
    match verdict {
        RungVerdict::Pass { measured, n } | RungVerdict::Fail { measured, n } => {
            eprintln!("[latency-slo gate] {name}: measured={measured:.1} n={n}");
            DurationBudget::small(name, std::time::Duration::from_millis(SERVICE_TIME_SLO_MS))
                .check(from_ms(measured).expect("a p95 is a duration"))
                .unwrap_or_else(|e| {
                    panic!(
                        "[latency-slo gate] {e}.\n  {}\n  Total samples in window: {}. Ten of \
                         eleven unmodified-tree runs cleared this budget by 2.9x or better, so \
                         this is very likely a real breach — but one admitted run did measure \
                         183ms, so confirm on an idle host before attributing it to the tree.",
                        window.report(),
                        window.len(),
                    )
                });
        }
        RungVerdict::Unjudged { n, needed } => panic!(
            "[latency-slo gate] {name} produced NO VERDICT: {n} usable samples, {needed} \
             required. A gate that cannot judge is not a gate that passed.\n  {}\n  Total \
             samples in window: {}. Either the drive stopped emitting `stage=e2e` events \
             (correlation regression) or the pacing regime this rung depends on broke.",
            window.report(),
            window.len(),
        ),
    }
}

/// **RUNG 1 — SERVICE TIME.** One interaction in flight at a time: the harness
/// settles each transition's projections before the next dispatches, so every
/// sample is dispatched into an empty queue and its `ms` is the pipeline's own
/// cost. p95 must clear the 200ms SLO.
#[test]
fn latency_slo_rung_service_time_p95() {
    let _turn = RUNG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut sut, mut ref_state) = boot(DriveTargets::Skip, Host::Admitted);

    let probe = SloProbe::arm();
    for t in write_sequence(PACED_WRITES) {
        ref_state = WideE2EMachine::apply(ref_state, &t);
        sut = <ComposedSut<WideE2E> as StateMachineTest>::apply(sut, &ref_state, t);
    }
    let window = probe.snapshot(ClockOrigin::Ui);
    drop(probe);

    eprintln!(
        "[latency-slo gate] service rung: {} ({} samples, {} of them service-time)",
        window.report(),
        window.len(),
        window.service_sample_count(),
    );
    // The paced drive must produce service samples by construction. Zero means
    // the harness stopped settling between transitions, which would silently
    // turn this rung into a second throughput measurement.
    assert!(
        window.service_sample_count() >= MIN_SERVICE_SAMPLES,
        "[latency-slo gate] the paced drive produced only {} service-time samples out of {} \
         deliveries — every transition here settles before the next dispatches, so this means \
         the pacing broke, not that the pipeline is slow. Window: {}",
        window.service_sample_count(),
        window.len(),
        window.report(),
    );
    assert_rung("service-time p95", window.service_verdict(), &window);
}

/// **RUNG 2 — THE DRAIN TEST (Martin's ruling D207.a).** [`DRAIN_WRITES`]
/// writes offered at twice the floor rate must all be visible within
/// `N/f + s` of the first dispatch. A healthy pipeline cannot miss it and one
/// below 9.934 writes/s cannot make it: see `holon_api::latency_drain`.
///
/// Driven by intent rather than by the `TypeChars` transition: the editor cap
/// awaits each commit before returning, so a transition drive cannot put two
/// interactions in flight. `dispatch_intent_through_armed_door` is the same
/// door the GPUI keystroke handler uses, and it dispatches the same
/// `block`/`set_field` op. The oracle is deliberately not advanced: the SUT
/// state this leaves behind is discarded.
#[test]
fn latency_slo_rung_drain_test() {
    let _turn = RUNG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (sut, _ref_state) = boot(
        DriveTargets::Create {
            writes: DRAIN_WRITES,
        },
        Host::Admitted,
    );
    let run = run_drain_test(&sut, DrainTest::gate(), 0);
    let (verdict, longest_wait, host) = (&run.verdict, run.longest_wait, run.host);
    if let DrainVerdict::Pass { completion, limit }
    | DrainVerdict::Late {
        completion: Some(completion),
        limit,
        ..
    } = verdict
    {
        DurationBudget::small("drain completion", *limit)
            .check(*completion)
            .unwrap_or_else(|e| {
                panic!(
                    "[latency-slo gate] drain test FAILED on wall time: {e} (floor \
                     {THROUGHPUT_FLOOR_WRITES_PER_SEC:.0}/s, longest per-write wait \
                     {longest_wait:?}). {host}"
                )
            });
        eprintln!(
            "[latency-slo gate] drain test: {verdict:?}, {DRAIN_WRITES} writes, longest \
             per-write wait {longest_wait:?}; {host}"
        );
        return;
    }
    match run.judge() {
        DrainJudgement::Pass => unreachable!("only a completed drain judges Pass: {verdict:?}"),
        DrainJudgement::Invalid(refusal) => panic!(
            "[latency-slo gate] INVALID (this test fails WITHOUT a verdict on the tree): \
             {refusal}. Wall verdict {verdict:?}; {host}"
        ),
        DrainJudgement::Fail => match verdict {
            DrainVerdict::Undelivered { write, after } => panic!(
                "[latency-slo gate] drain test FAILED: the pipeline stopped delivering: write \
                 {write} was still invisible {after:?} after its dispatch (longest per-write \
                 wait {longest_wait:?}). A healthy pipeline delivers any drive write within \
                 seconds. {host}"
            ),
            fail => panic!(
                "[latency-slo gate] drain test FAILED on wall time: {fail:?} (floor \
                 {THROUGHPUT_FLOOR_WRITES_PER_SEC:.0}/s, longest per-write wait \
                 {longest_wait:?}). The CPU run queue was quiet over the drive, so no other \
                 process's CPU caused this. A saturated disk still can, and looks the same as \
                 our own off-CPU waits: check the disk write rate. {host}"
            ),
        },
    }
}

/// **The drain test must respond to the pipeline.** The gate's rule over
/// [`THROUGHPUT_TEETH_WRITES`] writes with [`THROUGHPUT_TEETH_DELAY_MS`] per
/// row armed in `LiveData`'s apply path — capacity at most 5 writes/s — must
/// fail on wall time, and [`judge_drain`] must never pass it. Load only slows a
/// drive further, so neither assertion can be made false by a busy host: this
/// accepts both FAIL (quiet host) and INVALID (busy host).
#[test]
fn a_slowed_pipeline_fails_the_drain_test() {
    let _turn = RUNG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let started = std::time::Instant::now();
    let (sut, _ref_state) = boot(
        DriveTargets::Create {
            writes: THROUGHPUT_TEETH_WRITES,
        },
        Host::Admitted,
    );
    let setup = started.elapsed();
    let test = DrainTest::new(
        THROUGHPUT_TEETH_WRITES,
        THROUGHPUT_FLOOR_WRITES_PER_SEC,
        DRAIN_TEST_SLACK,
        DRAIN_WINDOW,
        DRAIN_OFFER_EVERY,
        DRAIN_PATIENCE,
    );
    let run = run_drain_test(&sut, test, THROUGHPUT_TEETH_DELAY_MS);
    eprintln!(
        "[latency-slo gate] drain teeth timing: boot+setup {setup:?}, drive {:?}",
        started.elapsed() - setup
    );
    let (verdict, longest_wait, host) = (&run.verdict, run.longest_wait, run.host);
    assert!(
        verdict.is_fail(),
        "[latency-slo gate] {THROUGHPUT_TEETH_DELAY_MS}ms per row caps the pipeline at {:.1} \
         writes/s, yet the wall verdict is {verdict:?}, not a failure. Either the injector is \
         not reaching the subscriber, or the drain test no longer measures completion. {host}",
        1000.0 / THROUGHPUT_TEETH_DELAY_MS as f64,
    );
    let judged = run.judge();
    assert_ne!(
        judged,
        DrainJudgement::Pass,
        "[latency-slo gate] judge_drain passed a pipeline capped at half the floor: wall \
         verdict {verdict:?}; {host}"
    );
    eprintln!(
        "[latency-slo gate] drain teeth: judged {judged:?} (FAIL on a quiet host, INVALID on a \
         busy one) — wall verdict {verdict:?} with {THROUGHPUT_TEETH_DELAY_MS}ms per row armed, \
         longest per-write wait {longest_wait:?}; {host}"
    );
}

/// The wall verdict of the verifier's D228 counterexample: 200ms per row
/// armed, `WindowHeld` at write 82 with the window full.
fn slowed_drive() -> DrainVerdict {
    DrainVerdict::WindowHeld {
        write: 82,
        pending: DRAIN_WINDOW,
    }
}

fn healthy_drive() -> DrainVerdict {
    DrainVerdict::Pass {
        completion: std::time::Duration::from_secs(33),
        limit: DrainTest::gate().limit(),
    }
}

fn host(queue_wait_s: f64, own_cpu_s: f64) -> HostContention {
    HostContention::Measured(DriveUsage {
        wall: std::time::Duration::from_millis(8_500),
        process_cpu: std::time::Duration::from_secs_f64(own_cpu_s),
        queue_wait: std::time::Duration::from_secs_f64(queue_wait_s),
        disk_written_bytes: 60_000_000,
    })
}

/// The verifier's measured busy host: 7.0s queue wait over 11.3s own CPU.
fn verifier_busy_host() -> HostContention {
    host(7.0, 11.3)
}

/// A slowed pipeline on a busy host is INVALID, never a pass: from the
/// process's own counters a busy host and a slow tree look the same.
#[test]
fn a_slowed_pipeline_on_a_busy_host_is_invalid() {
    let judged = judge_drain(&slowed_drive(), &verifier_busy_host());
    assert!(
        matches!(judged, DrainJudgement::Invalid(Refusal::HostBusy { queue_wait_ratio })
            if (queue_wait_ratio - 7.0 / 11.3).abs() < 1e-9),
        "{judged:?}"
    );
}

#[test]
fn a_slowed_pipeline_on_a_quiet_host_fails() {
    assert_eq!(
        judge_drain(&slowed_drive(), &host(0.1, 11.3)),
        DrainJudgement::Fail
    );
}

#[test]
fn a_hang_on_a_busy_host_is_invalid() {
    let hang = DrainVerdict::Undelivered {
        write: 3,
        after: DRAIN_PATIENCE,
    };
    assert!(matches!(
        judge_drain(&hang, &verifier_busy_host()),
        DrainJudgement::Invalid(Refusal::HostBusy { .. })
    ));
}

/// Load only slows a drive, so a wall-time pass stands on any host.
#[test]
fn a_healthy_drive_passes_on_any_host() {
    for load in [host(0.1, 70.0), verifier_busy_host(), host(72.0, 71.6)] {
        assert_eq!(
            judge_drain(&healthy_drive(), &load),
            DrainJudgement::Pass,
            "{load}"
        );
    }
}

#[test]
fn a_wall_failure_on_an_unmeasured_host_is_invalid() {
    assert_eq!(
        judge_drain(&slowed_drive(), &HostContention::Unmeasured),
        DrainJudgement::Invalid(Refusal::Unmeasured)
    );
}

/// The facade rung's target: the block the paced prefix already focuses, so the
/// write it receives is delivered through the same mirror the UI writes are.
const FACADE_WRITES: usize = 5;

/// **RUNG 3 — THE FACADE CLOCK (Martin's ruling D119.a, 2026-09-12).**
///
/// An operation driven through `HolonService::execute_operation` — the session
/// facade the embedded MCP server and every agent-driven op enter through —
/// must open an interaction clock, or agent-driven work is simply absent from
/// the SLO. It used to be: the facade dispatched straight into the engine and
/// the correlator never saw the interaction, so a facade-only session measured
/// nothing at all while reporting no gap.
///
/// And the samples it produces must NOT be pooled with the UI ones. A facade
/// clock opens above the frontend dispatch seam, so it excludes a cost every UI
/// sample carries; a shared percentile would move with the agent/human traffic
/// mix rather than with the pipeline.
///
/// This rung asserts both halves against the real pipeline:
///   1. driving through the facade produces `ClockOrigin::Facade` samples;
///   2. the UI window's sample count is exactly the UI drive's, so not one
///      facade sample landed in the percentile the SLO gate scores.
///
/// It renders no p95 verdict — five writes is not a percentile, and the service
/// budget is rung 1's job. What it gates is presence and separation.
#[test]
fn latency_slo_rung_facade_origin_is_measured_and_not_pooled() {
    let _turn = RUNG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut sut, mut ref_state) = boot(DriveTargets::Skip, Host::Any);
    let engine = sut
        .handle()
        .engine()
        .expect("the full-headless draw boots a Turso BackendEngine")
        .clone();
    // Exactly what the embedded MCP server constructs for an agent session.
    let facade = HolonService::new_with_origin(
        engine,
        holon_api::OpOrigin::Agent {
            session_id: "latency-slo-gate".to_string(),
            tool_call_id: "facade-rung".to_string(),
        },
    );

    let probe = SloProbe::arm();

    // (a) A short UI drive, settled between transitions. These are the samples
    // the SLO percentile is taken over.
    let ui_writes = 6;
    for t in write_sequence(ui_writes) {
        ref_state = WideE2EMachine::apply(ref_state, &t);
        sut = <ComposedSut<WideE2E> as StateMachineTest>::apply(sut, &ref_state, t);
    }
    sut.settle_projections();
    let ui_only = probe.snapshot(ClockOrigin::Ui).len();

    // (b) The same class of write, driven through the facade instead. One at a
    // time with a settle between, so each closes on its own delivery rather
    // than superseding the previous entry on the shared target.
    for i in 0..FACADE_WRITES {
        let mut params = holon_api::StorageEntity::new();
        params.insert("id".into(), Value::String(HOST_ID.to_string()));
        params.insert("field".into(), Value::String("content".to_string()));
        params.insert("value".into(), Value::String(format!("facade write {i}")));
        sut.runtime()
            .block_on(facade.execute_operation(&EntityName::new("block"), "set_field", params))
            .expect("the facade accepts a content write on the focused host block");
        sut.settle_projections();
    }

    let ui = probe.snapshot(ClockOrigin::Ui);
    let facade_window = probe.snapshot(ClockOrigin::Facade);
    drop(probe);

    eprintln!(
        "[latency-slo gate] facade rung: ui {} | facade {}",
        ui.report(),
        facade_window.report(),
    );

    // 1. The facade opened a clock and it closed at projection-visible.
    assert!(
        !facade_window.is_empty(),
        "[latency-slo gate] {FACADE_WRITES} operations through HolonService::execute_operation          produced ZERO facade-origin samples. The facade opens no interaction clock, so every          agent/MCP-driven operation is invisible to the latency SLO (D119.a). UI window for          comparison: {}",
        ui.report(),
    );

    // 2. Not one of them reached the UI percentile.
    assert_eq!(
        ui.len(),
        ui_only,
        "[latency-slo gate] the UI window grew from {ui_only} to {} samples while only the          FACADE was driven — facade samples are being pooled into the percentile the SLO gate          scores. They measure a shorter span (no frontend dispatch) and must be scored apart.",
        ui.len(),
    );
    assert!(
        facade_window
            .samples()
            .iter()
            .all(|s| s.origin == ClockOrigin::Facade),
        "a facade window may only ever hold facade samples"
    );
    eprintln!(
        "[latency-slo gate] facade rung: {} facade samples measured, UI window unchanged at {}          — the two origins are scored apart",
        facade_window.len(),
        ui.len(),
    );
}

/// **RUNG 4 — THE ORIGIN PARTITION, against the real pipeline.**
///
/// Separate windows are not enough on their own. Before the pending registry
/// was partitioned, a facade clock in flight reached the UI percentile through
/// two other doors, and both are production paths that RUNG 3 cannot see
/// because it drives the two origins one after the other with a settle between:
///
/// 1. **Queue depth.** `in_flight`/`backlog` were counted over the whole
///    registry, so one origin's queue moved the other's numbers — and the
///    resulting exclusion from the service-time rung was SILENT, leaving a
///    reader unable to tell a quiet stretch from one crowded out by agent
///    traffic.
///
///    The fix is not to pretend the pipeline is not shared. It IS shared, so a
///    facade op in flight really does make a concurrent UI interaction wait,
///    and admitting that sample as service time would report queue wait as
///    service time — a fake in the other direction. Martin's round-2 ruling:
///    populations stay partitioned (`in_flight`/`backlog` are per origin), but
///    ELIGIBILITY is cross-origin, and every exclusion is counted and named in
///    the report. This rung asserts the excluded-and-disclosed behaviour.
/// 2. **Supersession.** `close_delivered` deleted older entries of the same
///    `(target, kind)` as no-ops without consulting origin, so a user edit and
///    an agent op on ONE block silently annihilated whichever was older — no
///    sample, no expiry, no disclosure.
///
/// This rung holds two facade clocks open across a real UI interaction and
/// checks both. The facade clock is enrolled through `interaction_dispatched` —
/// the very function `HolonService::execute_operation` calls — rather than by
/// awaiting a real facade op, because a real one that stays in flight for
/// exactly the duration of a UI keystroke is not schedulable deterministically,
/// and a racy latency rung is worse than none. Everything else is production:
/// the UI drive is the keystone `TypeChars` transition, and the closes come
/// from real CDC deliveries.
#[test]
fn latency_slo_rung_a_facade_clock_in_flight_does_not_alter_a_ui_sample() {
    let _turn = RUNG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut sut, mut ref_state) = boot(DriveTargets::Skip, Host::Any);

    let probe = SloProbe::arm();

    // (a) A facade clock on an unrelated block, held open for the whole rung:
    // nothing will ever deliver `block:facade-inflight-probe`.
    let held = HeldFacadeClock::open("block:facade-inflight-probe");
    // (b) A facade clock on the block the UI is about to write, so the SAME
    // delivery is what both interactions are waiting for.
    holon_api::latency_e2e::interaction_dispatched(
        "set_field",
        HOST_ID,
        holon_api::latency_e2e::Observable::BlockRow(None),
        ClockOrigin::Facade,
    );

    // (c) One real UI interaction, settled by the harness like rung 1's.
    for t in write_sequence(1) {
        ref_state = WideE2EMachine::apply(ref_state, &t);
        sut = <ComposedSut<WideE2E> as StateMachineTest>::apply(sut, &ref_state, t);
    }
    sut.settle_projections();

    let ui = probe.snapshot(ClockOrigin::Ui);
    let facade = probe.snapshot(ClockOrigin::Facade);
    drop(probe);
    drop(held);

    eprintln!(
        "[latency-slo gate] partition rung: ui {} | facade {}",
        ui.report(),
        facade.report(),
    );

    // 1. The UI interaction was measured at all.
    assert!(
        !ui.is_empty(),
        "[latency-slo gate] the UI write produced no sample at all — either the drive or the \
         correlator broke, and this rung cannot judge the partition. Facade window: {}",
        facade.report(),
    );

    // 2. SUPERSESSION (D2). The facade clock on the SAME block closed with its
    //    own sample rather than being deleted as a supersession of the UI one.
    //    Exactly one: the probe clock on the unrelated block never delivers.
    //
    //    Checked before the eligibility assertion below on purpose. Existence
    //    is the more basic fact — a sample that was silently deleted cannot be
    //    judged eligible or ineligible — and ordering it first keeps each of
    //    the two defects reachable by its own assertion.
    assert_eq!(
        facade.len(),
        1,
        "[latency-slo gate] expected the facade clock on {HOST_ID} to close with its own sample \
         off the same delivery, got {} facade samples. A UI clock and a facade clock on one \
         block are two interactions, not one superseding the other — a cross-origin \
         supersession deletes the loser silently, with no sample and no disclosure. Facade: {}",
        facade.len(),
        facade.report(),
    );

    // 3. QUEUE DEPTH (D1). The UI sample shared the pipeline with two facade
    //    clocks, so it is NOT service time — and the exclusion is visible.
    //
    //    Three things must hold together, and each fails differently:
    //      (a) the sample's own queue was empty, so `in_flight`/`backlog`
    //          stayed partitioned and did not absorb the facade traffic;
    //      (b) it is nonetheless excluded, because the shared pipeline made it
    //          wait and scoring it as uncontended would be a fake;
    //      (c) the exclusion is COUNTED and NAMED, so a thin population always
    //          says why it is thin.
    let sample = &ui.samples()[0];
    assert_eq!(
        (sample.in_flight, sample.backlog),
        (1, 0),
        "[latency-slo gate] this origin's OWN queue depth must stay partitioned — got \
         in_flight={} backlog={}, which means facade traffic is being counted into the UI \
         queue and the UI numbers now move with the agent/human traffic mix. UI: {}",
        sample.in_flight,
        sample.backlog,
        ui.report(),
    );
    assert!(
        !sample.is_service_time(),
        "[latency-slo gate] a UI interaction that shared the pipeline with 2 facade clocks was \
         scored as SERVICE TIME (contended={}). Service time means uncontended; the pipeline \
         is shared, so foreign traffic is real contention and this sample carries queue wait. \
         Admitting it reports queue wait as service time. UI: {}",
        sample.contended,
        ui.report(),
    );
    assert_eq!(
        ui.cross_origin_excluded(),
        1,
        "[latency-slo gate] the cross-origin exclusion was not COUNTED (got {}). An exclusion \
         that shrinks the population silently is indistinguishable from a quiet stretch — that \
         indistinguishability is what made the shared-registry version a defect rather than a \
         policy. UI: {}",
        ui.cross_origin_excluded(),
        ui.report(),
    );
    let report = ui.report();
    assert!(
        report.contains("1 excluded: facade traffic in the shared pipeline"),
        "[latency-slo gate] the report must NAME what it excluded and whose traffic caused it, \
         so a reader of a thin `n` knows why. Got: {report}",
    );
    eprintln!(
        "[latency-slo gate] partition rung: the same-target facade clock closed with its own \
         sample; the UI sample kept its own queue depth (in_flight=1 backlog=0) and was \
         excluded from the service rung as cross-origin contended, counted and named"
    );
    let pending = pending_targets();
    assert!(
        pending.is_empty(),
        "[latency-slo gate] the partition rung left clocks pending on {pending:?}, which the \
         next SloProbe::arm in this process refuses"
    );
}

/// A facade clock on a block nothing delivers, retired when dropped, a panic
/// included: a clock left pending makes every later `SloProbe::arm` in the
/// process refuse.
struct HeldFacadeClock(&'static str);

impl HeldFacadeClock {
    fn open(target: &'static str) -> Self {
        holon_api::latency_e2e::interaction_dispatched(
            "set_field",
            target,
            holon_api::latency_e2e::Observable::BlockRow(None),
            ClockOrigin::Facade,
        );
        Self(target)
    }
}

impl Drop for HeldFacadeClock {
    fn drop(&mut self) {
        holon_api::latency_e2e::interaction_failed("set_field", self.0, ClockOrigin::Facade);
    }
}

/// A clock left pending by an earlier stretch of the process closes on a later
/// delivery of its row, or squats until its 30 s expiry, so a window armed
/// over it would score someone else's interaction.
#[test]
fn arming_the_probe_over_a_pending_clock_is_refused() {
    let _turn = RUNG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    const LEFTOVER: &str = "block:slo-probe-leftover";
    holon_api::latency_e2e::interaction_dispatched(
        "set_field",
        LEFTOVER,
        holon_api::latency_e2e::Observable::BlockRow(None),
        ClockOrigin::Ui,
    );
    let armed = std::panic::catch_unwind(SloProbe::arm);
    holon_api::latency_e2e::interaction_failed("set_field", LEFTOVER, ClockOrigin::Ui);
    let Err(refusal) = armed else {
        panic!(
            "SloProbe::arm accepted a window while a clock was pending, so the window can score \
             an interaction it did not see dispatched"
        );
    };
    let message = refusal
        .downcast_ref::<String>()
        .expect("the refusal is a formatted panic message");
    assert!(
        message.contains(LEFTOVER),
        "the refusal must name the pending clock: {message}"
    );
}

// ── TEETH ────────────────────────────────────────────────────────────────────
// What a gate promises has to be falsifiable.
//
// * SERVICE: the test below arms [`TEETH_DELAY_MS`] per row on the paced arm,
//   where each write waits for its own sample, and the service statistic must
//   move. It proves the wiring; the service verdict's flip is owned by
//   `holon_api::latency_slo`'s `service_rung_fails_on_a_slow_paced_pipeline`.
// * THROUGHPUT: [`a_slowed_pipeline_fails_the_drain_test`] arms a per-row delay
//   that halves the capacity and asserts the drain test fails. The rule's
//   healthy/slow property is in `holon_api::latency_drain`.
//
// An earlier version accepted `Unjudged` as "red enough", and duly reported
// that a rung had teeth on a run that collected ZERO samples. Both teeth
// therefore require a judged, moving statistic.

/// The injected per-ROW delay for the wiring check.
const TEETH_DELAY_MS: u64 = 250;

/// Service p50 the slowed run must exceed. Clean runs measured 22-45ms across
/// every run of this lane. Every slowed sample carries the whole armed delay,
/// so 90ms sits ~2x above the clean ceiling and far below the delay.
const TEETH_MIN_SLOWED_P50_MS: u64 = 90;

/// Writes the wiring check drives.
const TEETH_PACED_WRITES: usize = 80;

/// How long one slowed write may take to become visible before the drive
/// declares the pipeline stuck.
const TEETH_WRITE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Enough surviving samples for a median to mean anything. Deliberately far
/// below `MIN_SERVICE_SAMPLES`: this test does not render a verdict, it checks
/// that the injection reached the scorer.
const TEETH_MIN_SAMPLES: usize = 5;

/// **The injection must reach the scorer through the real pipeline.** Arming a
/// per-row delay in `LiveData`'s CDC apply path must move the service-time
/// statistic the gate reads — proving probe, correlator and scorer are wired to
/// production, not to a mock.
#[test]
fn a_slowed_pipeline_moves_the_service_statistic() {
    let _turn = RUNG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (mut sut, mut ref_state) = boot(DriveTargets::Skip, Host::Any);

    let probe = SloProbe::arm();
    let delay = sut.delivery_delay().arm(TEETH_DELAY_MS);
    // A transition returns before the slowed delivery lands. Each write waits
    // for its own sample, so every write flies alone and is service time.
    for (i, t) in write_sequence(TEETH_PACED_WRITES).into_iter().enumerate() {
        ref_state = WideE2EMachine::apply(ref_state, &t);
        sut = <ComposedSut<WideE2E> as StateMachineTest>::apply(sut, &ref_state, t);
        let started = std::time::Instant::now();
        while probe.snapshot(ClockOrigin::Ui).len() <= i {
            assert!(
                started.elapsed() < TEETH_WRITE_DEADLINE,
                "[latency-slo gate] teeth write {i} produced no e2e sample within \
                 {TEETH_WRITE_DEADLINE:?} with {TEETH_DELAY_MS}ms per row armed"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    drop(delay);
    let window = probe.snapshot(ClockOrigin::Ui);
    drop(probe);

    eprintln!("[latency-slo gate] teeth (wiring): {}", window.report());
    let n = window.service_sample_count();
    assert!(
        n >= TEETH_MIN_SAMPLES,
        "the slowed run produced only {n} service samples (need {TEETH_MIN_SAMPLES} for a \
         median) — the injection is not reaching the scorer, or the drive collapsed entirely. \
         Window: {}",
        window.report(),
    );
    let (p50, max) = window
        .service_p50_max_ms()
        .expect("n >= TEETH_MIN_SAMPLES > 0");
    assert!(
        p50 >= TEETH_MIN_SLOWED_P50_MS,
        "the {TEETH_DELAY_MS}ms per-row injection did NOT move the service statistic: p50 \
         {p50}ms (max {max}ms) over n={n}, under the {TEETH_MIN_SLOWED_P50_MS}ms this check \
         requires — an unslowed tree measures 22-45ms here. Either the fault injector is not \
         reaching `LiveData::subscribe`, or the probe is no longer reading the events the \
         correlator emits. The gate would be scoring something that does not respond to the \
         pipeline.",
    );
    eprintln!(
        "[latency-slo gate] teeth (wiring): injection reached the scorer — p50 {p50}ms \
         (max {max}ms) over n={n}, against a 22-45ms unslowed baseline"
    );
}

/// Per-row delay armed on one SUT of the two-SUT test.
const OTHER_SUT_DELAY_MS: u64 = 2_000;

/// The delay a delivery actor of `sut` reads: a task on the SUT's runtime asks,
/// as the actors do.
fn delay_seen_by_delivery(sut: &ComposedSut<WideE2E>) -> Option<std::time::Duration> {
    sut.runtime()
        .block_on(sut.runtime().spawn(async { delivery_delay() }))
        .expect("the probe task ran to completion")
}

/// Delivery delay is armed per SUT: two SUTs share this process, the delay is
/// armed for one, and the other's delivery threads read no delay.
#[test]
fn arming_the_delay_for_one_sut_leaves_another_undelayed() {
    let (armed_sut, _) = boot(DriveTargets::Skip, Host::Any);
    let (sut, _) = boot(DriveTargets::Skip, Host::Any);

    let delay = armed_sut.delivery_delay().arm(OTHER_SUT_DELAY_MS);
    assert_eq!(
        delay_seen_by_delivery(&armed_sut),
        Some(std::time::Duration::from_millis(OTHER_SUT_DELAY_MS)),
        "the armed SUT's delivery threads must read its delay"
    );
    assert_eq!(
        delay_seen_by_delivery(&sut),
        None,
        "the delay armed on one SUT leaked to the other SUT's delivery threads"
    );
    drop(delay);
    assert_eq!(
        delay_seen_by_delivery(&armed_sut),
        None,
        "dropping the guard must disarm the delay"
    );
}

/// The fence rung's blocks: typing in flight on the first, the measured op on
/// the second, the next keystroke on the third.
const FENCE_TYPED: &str = "block:slo-gate-fence-typed";
const FENCE_SUBJECT: &str = "block:slo-gate-fence-subject";
const FENCE_AFTER: &str = "block:slo-gate-fence-after";

/// Rounds per variant of the fence rung.
const FENCE_ROUNDS: usize = 40;

/// A fence round that is still invisible after this is a hang, not a sample.
const FENCE_ROUND_PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq)]
enum FenceVariant {
    /// `cycle_task_state` on the subject: admitted as a fence.
    Fence,
    /// A content `set_field` on the subject: admitted by its footprint.
    Plain,
}

fn content_write(target: &str, value: String) -> OperationIntent {
    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::String(target.to_string()));
    params.insert("field".to_string(), Value::String("content".to_string()));
    params.insert("value".to_string(), Value::String(value));
    OperationIntent::new(EntityName::new("block"), "set_field".to_string(), params)
}

fn subject_op(variant: FenceVariant, round: usize) -> OperationIntent {
    match variant {
        FenceVariant::Fence => {
            let mut params = HashMap::new();
            params.insert("id".to_string(), Value::String(FENCE_SUBJECT.to_string()));
            OperationIntent::new(
                EntityName::new("block"),
                "cycle_task_state".to_string(),
                params,
            )
        }
        FenceVariant::Plain => content_write(FENCE_SUBJECT, format!("subject {round}")),
    }
}

/// Nearest-rank percentile of `ms`, which must not be empty.
fn percentile(ms: &[u64], p: f64) -> u64 {
    assert!(!ms.is_empty(), "percentile of no samples");
    let mut sorted = ms.to_vec();
    sorted.sort_unstable();
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.max(1) - 1]
}

/// **FENCE UNDER TYPING — a report for ruling D44, not a gate.** A write on
/// one block is in flight, the subject op on a second block and a keystroke on
/// a third follow at once, through the fire-and-forget door. Rounds alternate
/// the fence op with a plain write on the subject, so host drift hits both
/// variants alike. Prints p50/p95 interaction→visible per variant and block.
#[test]
#[ignore = "measurement for D44; run explicitly, it judges nothing"]
fn latency_fence_under_typing_report() {
    let _turn = RUNG_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (sut, _ref_state) = boot(DriveTargets::Fence, Host::Admitted);
    let engine = sut
        .handle()
        .reactive()
        .expect("the full-headless draw boots a reactive engine");
    let targets = [FENCE_TYPED, FENCE_SUBJECT, FENCE_AFTER];

    let probe = SloProbe::arm();
    let rounds: Vec<(FenceVariant, Vec<E2eSample>)> = sut.runtime().block_on(async {
        engine.ui_state().set_detached_dispatch(true);
        let mut seen = 0;
        let mut rounds = Vec::new();
        for round in 0..2 * FENCE_ROUNDS {
            let variant = if round % 2 == 0 {
                FenceVariant::Fence
            } else {
                FenceVariant::Plain
            };
            for intent in [
                content_write(FENCE_TYPED, format!("typed {round}")),
                subject_op(variant, round),
                content_write(FENCE_AFTER, format!("after {round}")),
            ] {
                dispatch_intent_through_armed_door(&engine, intent)
                    .await
                    .expect("the detached door accepts the fence round's ops");
            }
            let started = std::time::Instant::now();
            let mut samples: Vec<E2eSample> = Vec::new();
            while !targets
                .iter()
                .all(|t| samples.iter().any(|s| s.target == *t))
            {
                assert!(
                    started.elapsed() < FENCE_ROUND_PATIENCE,
                    "[fence rung] round {round} ({variant:?}) still not visible after \
                     {FENCE_ROUND_PATIENCE:?}: delivered {samples:?}"
                );
                tokio::time::sleep(DRAIN_POLL).await;
                let fresh = probe.samples_after(ClockOrigin::Ui, seen);
                seen += fresh.len();
                samples.extend(
                    fresh
                        .into_iter()
                        .filter(|s| targets.contains(&s.target.as_str())),
                );
            }
            rounds.push((variant, samples));
        }
        engine.ui_state().set_detached_dispatch(false);
        rounds
    });
    let lost: Vec<_> = probe
        .lost_clocks()
        .into_iter()
        .filter(|l| targets.contains(&l.target.as_str()))
        .collect();
    drop(probe);
    assert!(
        lost.is_empty(),
        "[fence rung] the correlator dropped round clocks unmeasured: {lost:?}"
    );

    for variant in [FenceVariant::Fence, FenceVariant::Plain] {
        for target in targets {
            let picked: Vec<&E2eSample> = rounds
                .iter()
                .filter(|(v, _)| *v == variant)
                .flat_map(|(_, samples)| samples.iter().filter(|s| s.target == target))
                .collect();
            let ms: Vec<u64> = picked.iter().map(|s| s.ms).collect();
            let max_in_flight = picked.iter().map(|s| s.in_flight).max().unwrap_or(0);
            eprintln!(
                "[fence rung] variant={variant:?} target={target} n={} p50={}ms p95={}ms \
                 max={}ms max_in_flight={max_in_flight}",
                ms.len(),
                percentile(&ms, 50.0),
                percentile(&ms, 95.0),
                ms.iter().max().expect("percentile asserted non-empty"),
            );
        }
    }
}
