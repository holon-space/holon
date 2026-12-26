//! A call that ran out of rounds leaves work in the net: the owner that waits
//! in `Shell::due` gets it without another input, whichever call it was.

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon_net::exec::Body;
use holon_net::exec::CallerId;
use holon_net::exec::Class;
use holon_net::exec::Content;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::ExecError;
use holon_net::exec::MAX_ROUNDS;
use holon_net::exec::NetDef;
use holon_net::exec::Output;
use holon_net::exec::Reader;
use holon_net::exec::Receiver;
use holon_net::exec::Stepped;
use holon_net::exec::Subject;
use holon_net::exec::TransitionDef;
use holon_net::exec::Trigger;
use holon_net_shell::Shell;
use holon_pattern::Value;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

const TIMER: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Call {
    Write,
    Apply,
    /// The closure of the `apply` panics after its write.
    ApplyPanics,
    Fire,
    Complete,
    /// A step that fires a timer, which starts the automatic firings.
    Step,
}

const CALLS: [Call; 6] = [
    Call::Write,
    Call::Apply,
    Call::ApplyPanics,
    Call::Fire,
    Call::Complete,
    Call::Step,
];

/// When the owner starts to wait in `Shell::due`.
#[derive(Clone, Copy, Debug)]
enum Owner {
    BeforeTheCall,
    AfterTheCall,
}

fn left(n: i64) -> Content {
    Content::from([("n".to_string(), Value::Integer(n))])
}

fn net(start: i64) -> NetDef {
    let count = |r: &mut Reader<'_>, s: &Subject| match r.field("Left", s, "n")? {
        Value::Integer(n) if n > 0 => Some(left(n)),
        _ => None,
    };
    let zero = |r: &mut Reader<'_>, s: &Subject| {
        (r.field("Left", s, "n")? == Value::Integer(0)).then(Content::new)
    };
    let ticket = |r: &mut Reader<'_>, s: &Subject| r.present("Ticket", s).then(Content::new);
    let order = |r: &mut Reader<'_>, s: &Subject| r.present("Order", s).then(Content::new);
    let wait = |r: &mut Reader<'_>, s: &Subject| r.present("Wait", s).then(Content::new);
    let down = |r: &mut Reader<'_>, s: &Subject| r.present("Down", s).then(Content::new);
    holon_net::exec::new_net()
        .place("Ticket", Class::Process)
        .place("Left", Class::Process)
        .place("Order", Class::Process)
        .place("Wait", Class::Process)
        .place("Down", Class::Process)
        .transition(
            TransitionDef::new(
                "Start",
                Trigger::Manual,
                Arc::new(ticket),
                Body::pure(move |s, _| Ok(vec![Output::new("Left", s, left(start))])),
            )
            .consumes("Ticket")
            .produces("Left"),
        )
        .transition(
            TransitionDef::new(
                "Fill",
                Trigger::Auto,
                Arc::new(order),
                Body::Effectful(Receiver::None),
            )
            .consumes("Order")
            .produces("Left"),
        )
        .transition(
            TransitionDef::new(
                "Slow",
                Trigger::Auto,
                Arc::new(wait),
                Body::Effectful(Receiver::None),
            )
            .consumes("Wait")
            .run_timer(TIMER)
            .on_timeout("Down"),
        )
        .transition(
            TransitionDef::new(
                "Late",
                Trigger::Auto,
                Arc::new(down),
                Body::pure(move |s, _| Ok(vec![Output::new("Left", s, left(start))])),
            )
            .consumes("Down")
            .produces("Left"),
        )
        .transition(
            TransitionDef::new(
                "Count",
                Trigger::Auto,
                Arc::new(count),
                Body::pure(|s, input| {
                    let Value::Integer(n) = input["n"] else {
                        panic!("a count")
                    };
                    Ok(vec![Output::new("Left", s, left(n - 1))])
                }),
            )
            .consumes("Left")
            .produces("Left"),
        )
        .transition(
            TransitionDef::new(
                "Report",
                Trigger::Auto,
                Arc::new(zero),
                Body::Effectful(Receiver::None),
            )
            .consumes("Left"),
        )
}

fn reports(requests: &[EffectRequest]) -> usize {
    requests
        .iter()
        .filter(|r| &*r.transition == "Report")
        .count()
}

/// The owner of the shell, as in netd: a step that fails is its loud end.
async fn own(shell: Shell, owner: Owner, reported: Arc<Mutex<usize>>) -> ExecError {
    if let Owner::AfterTheCall = owner {
        shell.due(None).await;
    }
    loop {
        match shell.step() {
            Ok(requests) => *reported.lock().unwrap() += reports(&requests),
            Err(e) => return e,
        }
        shell.due(None).await;
    }
}

/// `call` on `shell`, with `n` automatic firings before the effect; `reported`
/// counts the effects that a step of the caller took.
async fn make(
    call: Call,
    n: i64,
    shell: &Shell,
    first: &[EffectRequest],
    reported: &Mutex<usize>,
) -> Result<(), String> {
    match call {
        Call::Write => catch_unwind(AssertUnwindSafe(|| shell.write("Left", "a", left(n))))
            .map_err(|e| *e.downcast::<String>().expect("a panic with a text")),
        Call::Apply => shell
            .apply(|exec, now| exec.write("Left", "a", left(n), now).map(Stepped::from))
            .map_err(|e| e.to_string()),
        Call::ApplyPanics => catch_unwind(AssertUnwindSafe(|| {
            shell.apply(|exec, now| -> Result<Stepped, ExecError> {
                let written = exec.write("Left", "a", left(n), now).map(|_| ());
                panic!("the closure of the caller, after {written:?}")
            })
        }))
        .map(|never| never.expect("the closure panics"))
        .map_err(|e| *e.downcast::<String>().expect("a panic with a text")),
        Call::Fire => shell
            .fire("Start", "a", CallerId::new("op"))
            .map(|_| ())
            .map_err(|e| e.to_string()),
        Call::Complete => {
            let [fill] = first else {
                panic!("one effect waits for its result: {first:?}")
            };
            shell
                .complete(
                    fill,
                    EffectResult::Done(vec![Output::new("Left", &fill.subject, left(n))]),
                )
                .map_err(|e| e.to_string())
        }
        Call::Step => {
            tokio::time::sleep(TIMER).await;
            shell
                .step()
                .map(|requests| *reported.lock().unwrap() += reports(&requests))
                .map_err(|e| e.to_string())
        }
    }
}

fn run((call, owner, n): (Call, Owner, i64)) -> Result<(), TestCaseError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let shell = Shell::new(net(n)).unwrap();
        for (of, place) in [
            (Call::Fire, "Ticket"),
            (Call::Complete, "Order"),
            (Call::Step, "Wait"),
        ] {
            if of == call {
                shell.write(place, "a", Content::new());
            }
        }
        let first = shell.step().expect("the net is at rest");
        let reported = Arc::new(Mutex::new(0));
        let start = || tokio::spawn(own(shell.clone(), owner, Arc::clone(&reported)));
        let (answer, task) = match owner {
            Owner::BeforeTheCall => {
                let task = start();
                tokio::time::sleep(Duration::from_millis(5)).await;
                (make(call, n, &shell, &first, &reported).await, task)
            }
            Owner::AfterTheCall => (make(call, n, &shell, &first, &reported).await, start()),
        };
        // The timer wakes a waiting owner too, and either steps first.
        let owner_may_step_first = matches!((call, owner), (Call::Step, Owner::BeforeTheCall));
        if call != Call::ApplyPanics && !owner_may_step_first {
            // The call fires a few transitions beside the `n` of `Count`.
            let max = MAX_ROUNDS as i64;
            if n >= max {
                let error = answer.clone().expect_err("the call ran out of rounds");
                prop_assert!(error.contains("still enabled after"), "{error}");
            } else if n < max - 5 {
                prop_assert_eq!(&answer, &Ok(()));
            }
        }
        tokio::time::sleep(Duration::from_secs(3600)).await;
        let ended = task.is_finished();
        task.abort();
        let end = task.await;
        let reported = *reported.lock().unwrap();
        if call == Call::ApplyPanics {
            prop_assert!(
                end.as_ref().is_err_and(|e| e.is_panic()),
                "{call:?} {owner:?} {n}: the owner sleeps on after the call left the net \
                 broken: {end:?}"
            );
        } else {
            let got = reported + usize::from(ended);
            // The step of the caller goes on after the error of the owner.
            let twice = owner_may_step_first && n >= MAX_ROUNDS as i64 && got == 2;
            prop_assert!(
                got == 1 || twice,
                "{call:?} {owner:?} {n}: answered {answer:?}; in an hour the owner gets the effect \
                 once or an error; effects {reported}, its end {end:?}"
            );
        }
        Ok(())
    })
}

#[test]
fn work_left_by_a_call_without_quiescence_reaches_the_owner() {
    let max = MAX_ROUNDS as i64;
    let owners = [Owner::BeforeTheCall, Owner::AfterTheCall];
    let mut faults = Vec::new();
    for call in CALLS {
        for owner in owners {
            for n in [5, max + 50] {
                faults.extend(run((call, owner, n)).err().map(|e| e.to_string()));
            }
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
    let drawn = Mutex::new(BTreeMap::new());
    TestRunner::new(ProptestConfig {
        cases: 96,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(
        &(
            prop::sample::select(CALLS.to_vec()),
            prop::sample::select(owners.to_vec()),
            0..2 * max,
        ),
        |case| {
            let of = if case.2 >= max { "above" } else { "below" };
            *drawn.lock().unwrap().entry((case.0, of)).or_insert(0) += 1;
            run(case)
        },
    )
    .unwrap_or_else(|e| panic!("{e}"));
    println!(
        "drawn, by the number of firings and MAX_ROUNDS: {:?}",
        drawn.lock().unwrap()
    );
}
