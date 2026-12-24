//! The same facts give the same plan. Each job of a library test decides and
//! concludes through this module: a second call gets the facts in memory of
//! their own, with each list turned round whose order has no meaning, and
//! nothing else of the job.
//!
//! Two kinds of lists keep their order: the blocks and pages of the view have
//! the one of the document, and `holder_slots` has the oldest slot first.

use std::fmt::Debug;

use super::*;
use crate::decide::Marks;

pub(in crate::run) fn decide(job: &Job, facts: &Facts<'_>) -> Decision {
    let first = crate::decide::decide(job, facts);
    let mut again = Again::of(facts);
    if let Some(record) = &mut again.record {
        record.new_ids.reverse();
        record.waits.reverse();
    }
    let second = crate::decide::decide(job, &again.facts(facts));
    assert_eq!(
        as_read(&first),
        as_read(&second),
        "the same facts give another plan: {job:?}"
    );
    if let Decision::Plan(plan) = &first
        && let Act::Store(change) = &plan.act
    {
        for write in &change.writes {
            if let BlockWrite::Create { block, .. } = write {
                let block = &block.block;
                assert_eq!(
                    (block.created_at, block.updated_at),
                    (facts.now.0, facts.now.0),
                    "a new line has not the time of its take-in: {job:?}"
                );
            }
        }
    }
    first
}

/// The record keeps the order of its lists: a write compares its plan with the
/// record.
pub(in crate::run) fn conclude(job: &Job, plan: Plan, end: ActEnd, facts: &Facts<'_>) -> After {
    let first = crate::decide::conclude(job, plan.clone(), end.clone(), facts);
    let mut plan = plan;
    plan.notes.reverse();
    let second = crate::decide::conclude(job, plan, end, &Again::of(facts).facts(facts));
    assert_eq!(
        saved(&first),
        saved(&second),
        "the same facts give another end: {job:?}"
    );
    first
}

/// The facts in memory of their own.
struct Again {
    disk: DiskSeen,
    slot: Option<SlotRow>,
    slots: Vec<SlotRow>,
    record: Option<FileRecord>,
    view: StoreView,
    notes: Vec<LineNote>,
}

impl Again {
    fn of(facts: &Facts<'_>) -> Self {
        let mut view = facts.view.clone();
        assert!(view.pages.len() <= 1, "a job asks for one page: {view:?}");
        view.holds.reverse();
        let mut slot = facts.slot.cloned();
        if let Some(slot) = &mut slot {
            slot.new_ids.reverse();
        }
        Self {
            disk: facts.disk.clone(),
            slot,
            slots: turned(facts.slots),
            record: facts.record.cloned(),
            view,
            notes: turned(facts.notes),
        }
    }

    fn facts<'a>(&'a self, first: &Facts<'a>) -> Facts<'a> {
        Facts {
            disk: &self.disk,
            slot: self.slot.as_ref(),
            slots: &self.slots,
            record: self.record.as_ref(),
            view: &self.view,
            notes: &self.notes,
            ..*first
        }
    }
}

fn turned<T: Clone>(list: &[T]) -> Vec<T> {
    list.iter().rev().cloned().collect()
}

fn in_one_order<T: Clone + Debug>(list: &[T]) -> Vec<T> {
    let mut list = list.to_vec();
    list.sort_by_cached_key(|item| format!("{item:?}"));
    list
}

/// The net looks up a note by its value, and a take-in a new id by its place;
/// no reader uses the order of the waits.
fn as_read(decision: &Decision) -> Decision {
    match decision {
        Decision::More(needs) => Decision::More(needs.clone()),
        Decision::Plan(plan) => Decision::Plan(Box::new(Plan {
            notes: in_one_order(&plan.notes),
            marks: Marks {
                new_ids: in_one_order(&plan.marks.new_ids),
                waits: in_one_order(&plan.marks.waits),
                ..plan.marks.clone()
            },
            ..(**plan).clone()
        })),
    }
}

/// As [`as_read`], for the notes.
fn saved(after: &After) -> After {
    let mut after = after.clone();
    for change in &mut after.changes {
        if let RecordChange::Notes(notes) = change {
            *notes = in_one_order(notes);
        }
        if let RecordChange::Slot(row) = change {
            row.new_ids = in_one_order(&row.new_ids);
        }
    }
    after
}
