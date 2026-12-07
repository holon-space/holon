//! `in_flight_since` gives each running attempt the net time of its take,
//! and drops it when its result lands.

use proptest::prelude::*;

use super::*;

const HOST: Host<String> = Host {
    encode: |v| v.as_bytes().to_vec(),
    text: |s| s.to_string(),
    as_text: |v| Some(v),
    fact: |_, _| Err("this net has no probe".to_string()),
    answer: AnswerCodec {
        keys: AnswerKeys {
            id: "id",
            input: "input",
        },
        parse: |_| Err("this net has no ask"),
        check_expired: |_| Err("this net has no ask"),
        expired_cause: || unreachable!("this net has no ask"),
    },
};

fn net() -> NetDef<String> {
    NetDef::new(HOST)
        .place("Asked", Class::Process)
        .place("Answered", Class::Process)
        .transition(
            TransitionDef::new(
                "Call",
                Trigger::Auto,
                Arc::new(|r: &mut Reader<'_, String>, s: &Subject| {
                    r.present("Asked", s.as_str()).then(Record::new)
                }),
                Body::Effectful(Receiver::None),
            )
            .consumes("Asked")
            .fact("Answered"),
        )
}

proptest! {
    #[test]
    fn a_running_attempt_shows_the_time_of_its_take_until_its_result(
        takes in proptest::collection::vec(0u64..10_000, 1..4),
        wait in 0u64..10_000,
    ) {
        let mut exec = Executor::new(net()).expect("the check net loads");
        let mut requests = Vec::new();
        let mut at = Duration::ZERO;
        for (i, gap) in takes.iter().enumerate() {
            at += Duration::from_millis(*gap);
            let q = exec
                .write("Asked", &format!("s{i}"), Record::new(), at)
                .expect("a write to Asked");
            prop_assert_eq!(q.requests.len(), 1);
            requests.push((q.requests[0].clone(), at));
        }
        let running: BTreeMap<_, _> = exec
            .in_flight_since()
            .map(|(id, t, s, started)| (id, (t.to_string(), s.clone(), started)))
            .collect();
        prop_assert_eq!(running.len(), requests.len());
        for (request, taken) in &requests {
            prop_assert_eq!(
                &running[&request.attempt],
                &("Call".to_string(), request.subject.clone(), *taken)
            );
        }
        let done = at + Duration::from_millis(wait);
        for (request, _) in &requests {
            let out = Output::new("Answered", &request.subject, Record::new());
            let landed = exec
                .complete(request.attempt, EffectResult::Done(vec![out]), done)
                .expect("the result lands");
            prop_assert_eq!(landed.value, Completion::Recorded);
            prop_assert!(landed.requests.is_empty());
            prop_assert!(exec.in_flight_since().all(|(id, ..)| id != request.attempt));
        }
        prop_assert_eq!(exec.in_flight_since().count(), 0);
    }
}
