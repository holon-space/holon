//! The same facts give the same plan. Each job of a library test decides and
//! concludes through this module: a second call gets the facts in memory of
//! their own, with each list turned round whose order has no meaning, a parser
//! whose clock went on, and nothing else of the job.
//!
//! Two kinds of lists keep their order: the blocks and pages of the view have
//! the one of the document, and `holder_slots` has the oldest slot first.

use std::fmt::Debug;

use super::*;
use crate::decide::Marks;
use crate::record::LineMark;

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
    if let Decision::Plan(plan) = &first {
        for (id, mark) in &plan.marks.lines {
            if let LineMark::Waits { was: Some(was), .. } = mark {
                let times = (was.block.created_at, was.block.updated_at);
                assert_eq!(times, (0, 0), "the mark of {id} has a time: {job:?}");
            }
        }
    }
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
struct Again<'f> {
    format: LaterClock<'f>,
    disk: DiskSeen,
    slot: Option<SlotRow>,
    slots: Vec<SlotRow>,
    record: Option<FileRecord>,
    view: StoreView,
    notes: Vec<LineNote>,
}

impl<'f> Again<'f> {
    fn of(facts: &Facts<'f>) -> Self {
        let mut view = facts.view.clone();
        view.holds.reverse();
        let mut slot = facts.slot.cloned();
        if let Some(slot) = &mut slot {
            slot.new_ids.reverse();
        }
        Self {
            format: LaterClock(facts.format),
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
            format: &self.format,
            ..*first
        }
    }
}

/// The format of the job, read a second later.
struct LaterClock<'f>(&'f dyn Format);

impl Format for LaterClock<'_> {
    fn version(&self) -> FormatVersion {
        self.0.version()
    }

    fn writes(&self, file: &FileKey) -> bool {
        self.0.writes(file)
    }

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        let mut parsed = self.0.parse(file, text)?;
        for line in &mut parsed.blocks {
            line.block.created_at += 1000;
            line.block.updated_at += 1000;
        }
        Ok(parsed)
    }

    fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
        self.0.render(file, blocks)
    }

    fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
        self.0.ids_in(text)
    }

    fn follows(&self, file: &FileKey, text: &str) -> Follows {
        self.0.follows(file, text)
    }

    fn is_layout(&self, property: &str) -> bool {
        self.0.is_layout(property)
    }

    fn gives_id(&self, file: &FileKey, line: &LineId) -> bool {
        self.0.gives_id(file, line)
    }

    fn without_page_id(
        &self,
        page: &PageId,
        property: &str,
        value: &holon_api::Value,
    ) -> Option<holon_api::Value> {
        self.0.without_page_id(page, property, value)
    }

    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
        self.0.page_file(titles)
    }

    fn collision_key(&self, file: &FileKey) -> String {
        self.0.collision_key(file)
    }

    fn shipped(&self, page: &PageId) -> Option<Arc<str>> {
        self.0.shipped(page)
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
