//! When the loop reports its state while it works. A report walks over all
//! files, so with many files one report per step would take most of the time.

use std::time::Duration;

use holon_api::clock::Mono;

const LONGEST_GAP: Duration = Duration::from_secs(1);
/// The gap after a report is so many times its cost.
const GAP_PER_COST: u32 = 10;

pub(super) struct Reports {
    last: Mono,
    gap: Duration,
    left_out: bool,
}

impl Reports {
    pub(super) fn new(now: Mono) -> Self {
        Self {
            last: now,
            gap: Duration::ZERO,
            left_out: false,
        }
    }

    /// `must`: no gap holds this report back.
    pub(super) fn wants(&mut self, now: Mono, must: bool) -> bool {
        let wants = must || now >= self.last + self.gap;
        self.left_out = !wants;
        wants
    }

    pub(super) fn made(&mut self, began: Mono, ended: Mono) {
        self.last = ended;
        self.gap = LONGEST_GAP.min((ended - began) * GAP_PER_COST);
    }

    /// When a report that was left out must come.
    pub(super) fn due(&self) -> Option<Mono> {
        self.left_out.then(|| self.last + self.gap)
    }

    /// Inputs that are ready must not hold the report back any longer.
    pub(super) fn is_late(&self, now: Mono) -> bool {
        now >= self.last + LONGEST_GAP || self.due().is_some_and(|due| now >= due)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[derive(Debug, Clone)]
    enum Input {
        Starts(usize),
        Ends,
        Other,
    }

    fn at(ms: u64) -> Mono {
        Mono::from_origin(Duration::from_millis(ms))
    }

    fn rounds() -> impl Strategy<Value = Vec<(u64, Input, u64)>> {
        let input = prop_oneof![
            1 => (1..4usize).prop_map(Input::Starts),
            4 => Just(Input::Ends),
            1 => Just(Input::Other),
        ];
        prop::collection::vec((0..300u64, input, 0..200u64), 1..=50)
    }

    proptest! {
        /// The end of the work is reported at once, a report is at most a
        /// second late, and reports take a small part of the time.
        #[test]
        fn a_report_is_left_out_only_in_the_middle_of_work(rounds in rounds()) {
            let (mut now, mut jobs, mut says_rest) = (0u64, 0usize, false);
            let mut reports = Reports::new(at(0));
            let mut waits_since: Option<u64> = None;
            // The end and the cost of the last report.
            let mut last: Option<(u64, u64)> = None;
            for (wait, input, cost) in rounds {
                let next = now + wait;
                let mut turns = vec![(next, Some(input))];
                if let Some(due) = reports.due() {
                    let due = u64::try_from(due.since_origin().as_millis()).unwrap();
                    if due < next {
                        turns.insert(0, (due, None));
                    }
                }
                for (when, input) in turns {
                    now = now.max(when);
                    match input {
                        Some(Input::Starts(n)) => {
                            jobs += n;
                            // The loop says so before the first job starts.
                            says_rest = false;
                        }
                        Some(Input::Ends) => jobs = jobs.saturating_sub(1),
                        Some(Input::Other) | None => {}
                    }
                    let must = jobs == 0 || says_rest;
                    if reports.wants(at(now), must) {
                        if let Some(since) = waits_since.take() {
                            prop_assert!(now - since <= 1000, "{} ms late", now - since);
                        }
                        if let Some((ended, cost)) = last.filter(|_| !must) {
                            prop_assert!(now - ended >= (10 * cost).min(1000));
                        }
                        reports.made(at(now), at(now + cost));
                        now += cost;
                        last = Some((now, cost));
                        says_rest = jobs == 0;
                    } else {
                        waits_since.get_or_insert(now);
                        let due = reports.due().expect("nobody makes it later");
                        prop_assert!(reports.is_late(due), "other inputs hold it back");
                    }
                    prop_assert_eq!(says_rest, jobs == 0);
                }
            }
        }
    }
}
