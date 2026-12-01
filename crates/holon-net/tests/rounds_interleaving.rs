//! Interleaving: one auto firing at a time, then evaluate again, so an auto
//! transition inhibited by a place that an earlier firing produced does not
//! fire.
//!
//! Each drawn net has auto transitions in file order, all of one priority.
//! `T<i>` consumes its own input, reads `Go`, produces `Out<i>` and may be
//! inhibited by `Out<h>` of another transition, so one write of `Go` enables
//! the drawn set at once. The reference fires, one at a time, the first
//! transition in file order that is enabled on the marking the earlier
//! firings left. The executor and the reference model each must fire that
//! order.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon_api::Value;
use holon_net::exec::Content;
use holon_net::exec::Executor;
use holon_net::exec::Output;
use holon_net::exec::Reader;
use holon_net::exec::Subject;
use holon_net::load::Logic;
use holon_net::load::net_def;
use proptest::prelude::*;

use crate::exec_support::Checked;
use crate::exec_support::OrderT;
use crate::exec_support::model_fire_order;

#[derive(Debug, Clone)]
struct Drawn {
    /// `Some(h)`: inhibited by `Out<h>`, the output of `T<h>`.
    inhibited_by: Option<usize>,
    enabled: bool,
}

fn yaml(ts: &[Drawn]) -> String {
    let mut places = String::from("  Go:\n    capacity: single\n");
    let mut transitions = String::new();
    for (i, t) in ts.iter().enumerate() {
        places += &format!("  In{i}:\n    capacity: single\n  Out{i}:\n    capacity: single\n");
        let inhibits = t
            .inhibited_by
            .map(|h| format!("    inhibits:\n    - Out{h}\n"))
            .unwrap_or_default();
        transitions += &format!(
            "  T{i}:\n    trigger: auto\n    priority: 0\n    consumes:\n    - In{i}\n    reads:\n    - Go\n{inhibits}    produces:\n    - Out{i}\n"
        );
    }
    format!("name: rounds\nplaces:\n{places}transitions:\n{transitions}")
}

fn reference(ts: &[Drawn]) -> Vec<String> {
    let mut fired: Vec<usize> = Vec::new();
    while let Some(i) = (0..ts.len()).find(|&i| {
        ts[i].enabled
            && !fired.contains(&i)
            && ts[i].inhibited_by.is_none_or(|h| !fired.contains(&h))
    }) {
        fired.push(i);
    }
    fired.into_iter().map(|i| format!("T{i}")).collect()
}

fn model_fired(ts: &[Drawn]) -> Vec<String> {
    let order: Vec<OrderT> = ts
        .iter()
        .enumerate()
        .map(|(i, t)| OrderT {
            priority: 0,
            inhibits: t.inhibited_by.map(|h| format!("Out{h}")),
            out: format!("Out{i}"),
            enabled: t.enabled,
        })
        .collect();
    model_fire_order(&order)
}

fn fired(ts: &[Drawn]) -> Vec<String> {
    let order = Arc::new(Mutex::new(Vec::<String>::new()));
    let o = order.clone();
    let logic = move |name: &str| {
        let i: usize = name[1..].parse().expect("transitions are named T<i>");
        let (o, name) = (o.clone(), name.to_string());
        Logic::pure(
            Arc::new(|_: &mut Reader<'_>, _: &Subject| Some(Content::new())),
            Arc::new(move |s: &Subject, _: &Content| {
                o.lock().unwrap().push(name.clone());
                let by = Content::from([("by".to_string(), Value::String(name.clone()))]);
                Ok(vec![Output::new(&format!("Out{i}"), s, by)])
            }),
        )
    };
    let net = net_def("nets/rounds.yaml", &yaml(ts), logic).expect("the drawn net loads");
    let mut exec = Checked::from(Executor::new(net).expect("the executor accepts the drawn net"));
    for (i, t) in ts.iter().enumerate() {
        if t.enabled {
            let _q = exec
                .write(&format!("In{i}"), "s", Content::new(), Duration::ZERO)
                .expect("an input write is accepted");
        }
    }
    assert!(order.lock().unwrap().is_empty(), "nothing fires before Go");
    let _q = exec
        .write("Go", "s", Content::new(), Duration::ZERO)
        .expect("the Go write is accepted");
    crate::exec_support::live_half(&order.lock().unwrap())
}

fn drawn() -> impl Strategy<Value = Vec<Drawn>> {
    (1..7usize).prop_flat_map(|n| {
        prop::collection::vec(
            (prop::option::of(0..n), any::<bool>()).prop_map(|(inhibited_by, enabled)| Drawn {
                inhibited_by,
                enabled,
            }),
            n,
        )
        .prop_map(|mut ts| {
            for (i, t) in ts.iter_mut().enumerate() {
                t.inhibited_by = t.inhibited_by.filter(|&h| h != i);
            }
            ts
        })
    })
}

/// T1 is inhibited by the output of T0: interleaving fires T0 alone.
fn fixed() -> Vec<Vec<Drawn>> {
    vec![vec![
        Drawn {
            inhibited_by: None,
            enabled: true,
        },
        Drawn {
            inhibited_by: Some(0),
            enabled: true,
        },
    ]]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn a_firing_that_fills_an_inhibitor_stops_the_later_transition(ts in drawn()) {
        for ts in fixed().into_iter().chain([ts]) {
            prop_assert_eq!(model_fired(&ts), reference(&ts), "model, net:\n{}", yaml(&ts));
            prop_assert_eq!(fired(&ts), reference(&ts), "executor, net:\n{}", yaml(&ts));
        }
    }
}
