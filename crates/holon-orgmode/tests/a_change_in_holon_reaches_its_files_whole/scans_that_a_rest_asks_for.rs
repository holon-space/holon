//! A rest of this rig asks the file sync for its scans. The scans of the
//! product's own ticks stay as they are, seen from the file system in a held
//! clock.

use super::*;

const SCAN_PERIOD: Duration = Duration::from_secs(2);
const REST_SCANS: usize = 4;

#[derive(Debug, Clone)]
enum Step {
    Wait(Duration),
    /// The user saves Notes.org again with the text that it has.
    Save,
    Rest,
    /// The rest is asked while a scan of the product's tick runs.
    RestInAScan,
}

fn in_a_held_clock<F: std::future::Future>(body: impl FnOnce(Errors) -> F) -> F::Output {
    let errors = Errors::default();
    let subscriber: tracing::Dispatch = tracing_subscriber::registry().with(errors.clone()).into();
    let _here = tracing::dispatcher::set_default(&subscriber);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(body(errors))
}

/// The scans so far.
fn scans(vault: &Vault) -> Vec<tokio::time::Instant> {
    vault.fs.discoveries.lock().unwrap().clone()
}

/// The scan number `from` and each later one wait at their begin.
fn hold_scans_from(vault: &Vault, from: usize) {
    vault.fs.hold_scans_from.store(from, Ordering::SeqCst);
}

/// Waits until the next scan begins, and gives its time.
async fn next_scan(vault: &Vault) -> tokio::time::Instant {
    let before = scans(vault).len();
    while scans(vault).len() == before {
        vault.tick().await;
    }
    scans(vault)[before]
}

async fn asked_scans_leave_the_ticks_alone(errors: Errors, steps: &[Step]) {
    let vault = Vault::boot(&errors).await;
    tokio::time::pause();
    let first = next_scan(&vault).await;
    let before = scans(&vault).len();
    let mut asked = 0;
    for step in steps {
        match step {
            Step::Wait(time) => tokio::time::sleep(*time).await,
            Step::Save => {
                let notes = vault.at("Notes.org");
                let text = std::fs::read_to_string(&notes).unwrap();
                user_writes(&vault, &notes, &text, FileChangeKind::Modify);
            }
            Step::Rest => {
                let begun = scans(&vault).len();
                vault.rest_after_scans().await;
                let since = scans(&vault).len() - begun;
                assert!(
                    since >= REST_SCANS,
                    "{since} scans in the rest of {steps:?}"
                );
                asked += REST_SCANS;
            }
            Step::RestInAScan => {
                hold_scans_from(&vault, scans(&vault).len());
                next_scan(&vault).await;
                let begun = scans(&vault).len();
                tokio::join!(vault.rest_after_scans(), async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    hold_scans_from(&vault, usize::MAX);
                });
                let since = scans(&vault).len() - begun;
                assert!(
                    since >= REST_SCANS,
                    "the scan that ran at the ask counts in {steps:?}: {since} more"
                );
                asked += REST_SCANS;
            }
        }
    }
    // Halfway between two ticks, so no tick is just due.
    let periods = first.elapsed().as_nanos() / SCAN_PERIOD.as_nanos();
    let periods = u32::try_from(periods).unwrap() + 1;
    tokio::time::sleep_until(first + SCAN_PERIOD * periods + SCAN_PERIOD / 2).await;
    let all = scans(&vault);
    assert_eq!(
        all.len() - before,
        asked + periods as usize,
        "{asked} asked scans and one for each of {periods} periods: {steps:?}"
    );
    for n in 1..=periods {
        let due = first + SCAN_PERIOD * n;
        assert!(
            all.iter()
                .any(|at| (due..due + Duration::from_millis(100)).contains(at)),
            "no scan at tick {n} of {steps:?}"
        );
    }
    tokio::time::resume();
    stop(&vault).await;
}

/// The fixed cases run before the drawn ones.
#[test]
fn a_rest_has_four_whole_scans_of_its_own_and_moves_no_tick() {
    let ms = Duration::from_millis;
    let fixed = [
        vec![Step::RestInAScan],
        vec![Step::Rest, Step::Save, Step::Wait(ms(500))],
        vec![Step::Rest, Step::Rest],
        vec![Step::Wait(ms(20_000))],
        vec![Step::Wait(ms(1_990)), Step::Rest],
    ];
    for steps in fixed {
        in_a_held_clock(|errors| async move {
            asked_scans_leave_the_ticks_alone(errors, &steps).await;
        });
    }
    let step = prop_oneof![
        (0_u64..5_000).prop_map(|n| Step::Wait(Duration::from_millis(n))),
        Just(Step::Save),
        Just(Step::Rest),
        Just(Step::RestInAScan),
    ];
    TestRunner::new(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&prop::collection::vec(step, 1..6), |steps| {
        in_a_held_clock(|errors| async move {
            asked_scans_leave_the_ticks_alone(errors, &steps).await;
        });
        Ok(())
    })
    .unwrap();
}

/// No input to draw: the periods are fixed values of the product.
#[test]
fn the_product_scans_each_2_s_and_polls_each_5_s() {
    in_a_held_clock(|errors| async move {
        let vault = Vault::boot(&errors).await;
        tokio::time::pause();
        let polls = vault.idle.polls();
        while vault.idle.polls() == polls {
            vault.tick().await;
        }
        let (polls, scanned) = (vault.idle.polls(), scans(&vault).len());
        tokio::time::sleep(Duration::from_millis(20_500)).await;
        assert_eq!(vault.idle.polls() - polls, 4, "poll passes in 20.5 s");
        let scanned = scans(&vault).len() - scanned;
        assert!((10..=11).contains(&scanned), "{scanned} scans in 20.5 s");
        tokio::time::resume();
        stop(&vault).await;
    });
}

/// One order of calls, so there is no input to draw.
#[test]
fn an_ask_in_an_asked_scan_gets_a_scan_of_its_own() {
    in_a_held_clock(|errors| async move {
        let vault = Vault::boot(&errors).await;
        tokio::time::pause();
        next_scan(&vault).await;
        hold_scans_from(&vault, scans(&vault).len());
        vault.idle.request_scan();
        next_scan(&vault).await;
        let ask = vault.idle.request_scan();
        hold_scans_from(&vault, scans(&vault).len());
        next_scan(&vault).await;
        assert!(
            vault.idle.scans_answered() < ask,
            "the scan that ran at the second ask answers it"
        );
        hold_scans_from(&vault, usize::MAX);
        while vault.idle.scans_answered() < ask {
            vault.tick().await;
        }
        tokio::time::resume();
        stop(&vault).await;
    });
}
