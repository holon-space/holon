//! A call that ran out of rounds leaves work in the net: the owner that waits
//! in `Shell::due` gets it without another input.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon_net::exec::Body;
use holon_net::exec::CallerId;
use holon_net::exec::Class;
use holon_net::exec::Content;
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

#[derive(Clone, Copy, Debug)]
enum Call {
    Apply,
    Fire,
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
    holon_net::exec::new_net()
        .place("Ticket", Class::Process)
        .place("Left", Class::Process)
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

fn run(call: Call, n: i64) -> Result<(), TestCaseError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let shell = Shell::new(net(n)).unwrap();
        shell.write("Ticket", "a", Content::new());
        let got = Arc::new(Mutex::new(Vec::new()));
        let owner = tokio::spawn({
            let (shell, got) = (shell.clone(), Arc::clone(&got));
            async move {
                loop {
                    // A step that runs out of rounds is a loud end, as in netd.
                    let new = shell.step().map_err(|e| e.to_string());
                    let stop = new.is_err();
                    got.lock().unwrap().push(new.map(|r| r.len()));
                    if stop {
                        return;
                    }
                    shell.due(None).await;
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
        let answer = match call {
            Call::Apply => shell
                .apply(|exec, now| exec.write("Left", "a", left(n), now).map(Stepped::from))
                .map_err(|e| e.to_string()),
            Call::Fire => shell
                .fire("Start", "a", CallerId::new("op"))
                .map(|_| ())
                .map_err(|e| e.to_string()),
        };
        tokio::time::sleep(Duration::from_secs(3600)).await;
        owner.abort();
        let got = got.lock().unwrap().clone();
        prop_assert!(
            got.iter().any(|r| r.is_err() || *r == Ok(1)),
            "{call:?} {n}: answered {answer:?}, and in an hour the owner got neither the \
             effect nor an error; its steps gave {got:?}"
        );
        Ok(())
    })
}

#[test]
fn work_left_by_a_call_without_quiescence_reaches_the_owner() {
    let over = MAX_ROUNDS as i64 + 50;
    let calls = prop_oneof![Just(Call::Apply), Just(Call::Fire)];
    let mut faults = Vec::new();
    for call in [Call::Apply, Call::Fire] {
        run(call, 5).unwrap();
        faults.extend(run(call, over).err().map(|e| e.to_string()));
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
    TestRunner::new(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&(calls, 0..2 * over), |(call, n)| run(call, n))
    .unwrap_or_else(|e| panic!("{e}"));
}
