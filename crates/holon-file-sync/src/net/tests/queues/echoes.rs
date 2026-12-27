//! A first start takes each file in, and the feed tells each take-in as a
//! change of its page: one write more. Meanwhile the user edits pages.

use super::*;

/// The most jobs that start between an edit and its write: few, and the same
/// number after each count of earlier edits.
const BEFORE_AN_EDIT: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Echo {
    /// The feed is faster than the end of the job.
    BeforeTheEnd,
    AfterTheEnd,
}

#[derive(Debug, Clone)]
struct Case {
    pages: usize,
    echo: Echo,
    /// So many jobs end from one edit to the next.
    every: usize,
    /// Per edit, which of the pages that were taken in.
    edits: Vec<usize>,
}

impl World {
    fn first_start(pages: usize, echo: Echo) -> Self {
        let mut world = World::without_records((0..pages).map(file_of));
        world.echo = Some(echo);
        world.settle();
        world
    }

    fn one_job_ends(&mut self) {
        self.end_job();
        self.settle();
    }

    /// Without the one whose take-in runs.
    fn pages_taken_in(&self) -> Vec<PageId> {
        let running = self.running_job().map(|_| self.jobs.len() - 1);
        (self.jobs.iter().enumerate())
            .filter(|(at, j)| j.transition == TAKE_IN && Some(*at) != running)
            .map(|(_, j)| page_of(number_of(&file_key(&j.subject))))
            .collect()
    }
}

fn an_edit_waits_for_few_jobs(case: &Case) {
    let mut world = World::first_start(case.pages, case.echo);
    let mut edits = Vec::new();
    for which in &case.edits {
        for _ in 0..case.every {
            world.one_job_ends();
        }
        let taken = world.pages_taken_in();
        let page = taken[which % taken.len()].clone();
        edits.push((page.clone(), world.jobs.len()));
        world.pages_change(vec![page]);
        world.settle();
    }
    world.until_no_job_runs();

    let table = || format!("{edits:?}: {:?}\n{}", world.jobs, world.hand.table());
    assert!(
        world.waits.is_empty(),
        "{:?} wait for ever: {}",
        world.waits,
        table()
    );
    for (page, at) in &edits {
        let writes = |j: &Start| j.transition == WRITE_OUT && j.subject == page.as_str();
        let before = world.jobs[*at..].iter().position(writes);
        assert!(
            before.is_some_and(|before| before <= BEFORE_AN_EDIT),
            "{before:?} jobs before the write of {page:?}, edited at {at}: {}",
            table()
        );
    }
}

#[test]
fn an_edit_during_the_first_start_waits_for_few_jobs() {
    let case = |echo, edits| Case {
        pages: 40,
        echo,
        every: 4,
        edits,
    };
    for_each_case(
        48,
        vec![
            // Each edit is of another page, so no two become one write.
            case(Echo::AfterTheEnd, (0..12).collect()),
            case(Echo::BeforeTheEnd, (0..12).collect()),
        ],
        (
            4..=40_usize,
            prop_oneof![Just(Echo::BeforeTheEnd), Just(Echo::AfterTheEnd)],
            3..=6_usize,
            prop::collection::vec(0..40_usize, 1..=12),
        )
            .prop_map(|(pages, echo, every, edits)| Case {
                pages,
                echo,
                every,
                edits,
            }),
        |case| an_edit_waits_for_few_jobs(&case),
    );
}

/// The user edits the first `typed` pages in each round, one job ends in each.
fn typing_does_not_stop_the_backlog(pages: usize, typed: usize, echo: Echo) {
    let mut world = World::first_start(pages, echo);
    // At most four writes go before each file.
    for _ in 0..5 * (pages + 1) {
        world.pages_change((0..typed).map(page_of).collect());
        world.settle();
        world.one_job_ends();
    }
    let taken: BTreeSet<_> = world.pages_taken_in().into_iter().collect();
    assert_eq!(
        taken.len(),
        pages,
        "{:?}\n{}",
        world.jobs,
        world.hand.table()
    );
}

#[test]
fn typing_in_many_pages_does_not_stop_the_first_start() {
    for_each_case(
        24,
        vec![(20, 8, Echo::AfterTheEnd)],
        (
            2..=20_usize,
            1..=8_usize,
            prop_oneof![Just(Echo::BeforeTheEnd), Just(Echo::AfterTheEnd)],
        ),
        |(pages, typed, echo)| typing_does_not_stop_the_backlog(pages, typed.min(pages), echo),
    );
}
