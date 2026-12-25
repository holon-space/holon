//! Invariant-based PBT for Petri net materialization & ranking.
//!
//! Instead of duplicating the materialization logic in a reference model (gold
//! standard), we check a set of structural invariants after every operation.
//! Each invariant is independently simple to verify, and together they tightly
//! constrain the implementation.
//!
//! Generators produce diverse task content (wiki links, delegations, questions,
//! sequential deps, combined prefixes) with dynamic parent/person names.
//! Additionally, optional self blocks and prototype blocks verify that the
//! materialization layer correctly reads attributes from persistent blocks.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::ops::RangeInclusive;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::Path;
use std::time::Instant;

use chrono::DateTime;
use chrono::NaiveDate;
use chrono::TimeZone;
use chrono::Utc;
use holon::petri::Engine;
use holon::petri::Executor;
use holon::petri::OpenTarget;
use holon::petri::PrototypeValue;
use holon::petri::RankResult;
use holon::petri::RefusedTask;
use holon::petri::SelfDescriptor;
use holon::petri::TaskMarking;
use holon::petri::TaskNet;
use holon::petri::TaskToken;
use holon::petri::WaitGraph;
use holon::petri::WaitNode;
use holon::petri::WaitReason;
use holon::petri::WaitingTask;
use holon::petri::block_to_prototype_props;
use holon::petri::default_prototype_props;
use holon::petri::materialize_at;
use holon::petri::rank_tasks;
use holon::petri::rhai_ident_fragment;
use holon_api::EntityUri;
use holon_api::Priority;
use holon_api::Value as HValue;
use holon_api::block::Block;
use holon_api::computation::Computation;
use holon_engine::AttrInit;
use holon_engine::CompiledExpr;
use holon_engine::InputArc;
use holon_engine::Marking;
use holon_engine::NetDef;
use holon_engine::ObjectiveTerm;
use holon_engine::TokenState;
use holon_engine::TransitionDef;
use holon_engine::engine::Binding;
use holon_engine::guard::RhaiEvaluator;
use holon_engine::value::Value as NetValue;
use holon_org_format::parse_org_file;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

/// A keyword and the category that is stored beside it when the document
/// declares the keyword itself.
type StoredState = (&'static str, Option<&'static str>);

/// Each task with a target that it requires.
type Edges = Vec<(String, String)>;

const TODO: StoredState = ("TODO", None);
const DONE: StoredState = ("DONE", None);
const CANCELLED: StoredState = ("CANCELLED", None);
const TASK_STATES: [StoredState; 11] = [
    TODO,
    DONE,
    CANCELLED,
    ("CLOSED", None),
    ("CLOSED", Some("active")),
    ("DOING", None),
    ("NOW", None),
    ("STARTED", None),
    ("NEXT", None),
    ("NOW", Some("done")),
    ("STARTED", Some("active")),
];

// ---------------------------------------------------------------------------
// Reference state (minimal — just tracks blocks, no PN duplication)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct RefBlock {
    id: String,
    parent_id: String,
    content: String,
    // Ground-truth fields from the generator (NOT re-parsed from content).
    base_text: String,
    has_sequential_dep: bool,
    executor: Executor,
    is_question: bool,
    wiki_links: Vec<Link>,
    task_state: StoredState,
    priority: Option<Priority>,
    deadline: Option<String>,
    duration_minutes: Option<i64>,
    requires: Requires,
    position: usize,
}

impl RefBlock {
    fn is_completed(&self) -> bool {
        match self.task_state {
            (_, Some(category)) => category == "done",
            (keyword, None) => ["DONE", "CANCELLED", "CLOSED"].contains(&keyword),
        }
    }

    fn is_in_progress(&self) -> bool {
        ["DOING", "NOW"].contains(&self.task_state.0) && !self.is_completed()
    }

    fn priority_rank(&self) -> f64 {
        self.priority.map_or(0.0, |p| p.rank().into())
    }

    /// The targets of the links, each once, in the order of the text.
    fn link_targets(&self) -> Vec<&str> {
        let mut targets: Vec<&str> = Vec::new();
        for link in &self.wiki_links {
            if !link.target.is_empty() && !targets.contains(&link.target.as_str()) {
                targets.push(&link.target);
            }
        }
        targets
    }

    /// The same task with each link replaced by its target as plain text.
    fn without_links(&self) -> Self {
        let mut base_text = self.base_text.clone();
        for link in &self.wiki_links {
            base_text = base_text.replacen(&link.text(), &link.target, 1);
        }
        assert!(!base_text.contains("[["), "a link is left in {base_text:?}");
        RefBlock {
            content: serialize_content(
                self.has_sequential_dep,
                &self.executor,
                self.is_question,
                &base_text,
            ),
            base_text,
            wiki_links: vec![],
            ..self.clone()
        }
    }
}

/// A block that is no task for the ranking: an open question or a note.
#[derive(Clone, Debug)]
struct RefBeside {
    is_question: bool,
    parent_id: String,
    position: usize,
}

/// Blocks that are in each vault beside its tasks, and an id that is in none.
const NOTE: &str = "a_note";
const OPEN_QUESTION: &str = "an_open_question";
const NOWHERE: &str = "nowhere";

const REQUIRES_KEYS: [&str; 2] = ["REQUIRES", "BLOCKED-BY"];

/// The requirements of a task as its org drawer holds them.
#[derive(Clone, Debug)]
struct Requires {
    key: &'static str,
    targets: Vec<String>,
    /// The parser drops a target that is written twice, but the aggregate of
    /// the `block` view can repeat the whole list.
    doubled_by_the_view: bool,
}

impl Default for Requires {
    fn default() -> Self {
        Requires {
            key: REQUIRES_KEYS[0],
            targets: vec![],
            doubled_by_the_view: false,
        }
    }
}

/// `Block.requires` of each block, read from org text.
fn parsed_requires(blocks: &[&RefBlock]) -> BTreeMap<EntityUri, Vec<EntityUri>> {
    let text: String = blocks
        .iter()
        .filter(|b| !b.requires.targets.is_empty())
        .map(|b| {
            format!(
                "* TODO task\n:PROPERTIES:\n:ID: {}\n:{}: {}\n:END:\n",
                b.id,
                b.requires.key,
                b.requires.targets.join(" ")
            )
        })
        .collect();
    parse_org_file(
        Path::new("/vault/tasks.org"),
        &text,
        &EntityUri::no_parent(),
        Path::new("/vault"),
    )
    .expect("the drawers parse")
    .blocks
    .into_iter()
    .map(|b| (b.id, b.requires))
    .collect()
}

#[derive(Clone, Debug)]
struct Link {
    /// The member of `LINK_KINDS` that it was drawn from.
    kind: &'static str,
    target: String,
    with_display_text: bool,
}

impl Link {
    fn text(&self) -> String {
        let target = &self.target;
        if self.with_display_text {
            format!("[[{target}][read {target}]]")
        } else {
            format!("[[{target}]]")
        }
    }
}

#[derive(Clone, Debug)]
struct RefSelfBlock {
    mental_slots_capacity: i64,
}

/// A number of minutes in a prototype block.
#[derive(Clone, Copy, Debug)]
enum Minutes {
    Literal(f64),
    Computed { base: f64, by_priority: f64 },
}

impl Minutes {
    fn stored(self) -> HValue {
        match self {
            Minutes::Literal(minutes) => HValue::Float(minutes),
            Minutes::Computed { base, by_priority } => {
                HValue::String(format!("={base:?} + {by_priority:?} * priority"))
            }
        }
    }

    fn of(self, block: &RefBlock) -> f64 {
        match self {
            Minutes::Literal(minutes) => minutes,
            Minutes::Computed { base, by_priority } => base + by_priority * block.priority_rank(),
        }
    }
}

#[derive(Clone, Debug)]
struct RefPrototypeBlock {
    default_duration: Minutes,
    delegate_duration: Option<Minutes>,
    deadline_buffer_days: f64,
    deadline_penalty: f64,
}

/// What holds without a prototype block: written out so that a changed default
/// in the product disagrees with it.
const BUILT_IN_PROTOTYPE: RefPrototypeBlock = RefPrototypeBlock {
    default_duration: Minutes::Literal(60.0),
    delegate_duration: None,
    deadline_buffer_days: 3.0,
    deadline_penalty: 200.0,
};
const DELEGATE_MINUTES: f64 = 5.0;

impl RefPrototypeBlock {
    fn block(&self) -> Block {
        let mut block = Block::new_text(
            EntityUri::block("__prototype__"),
            EntityUri::block("__meta__"),
            "Task Prototype",
        );
        block.set_property("prototype_for", HValue::String("task".to_string()));
        block.set_property("default_duration_minutes", self.default_duration.stored());
        if let Some(minutes) = self.delegate_duration {
            block.set_property("delegate_duration_minutes", minutes.stored());
        }
        block.set_property(
            "deadline_buffer_days",
            HValue::Float(self.deadline_buffer_days),
        );
        block.set_property("deadline_penalty", HValue::Float(self.deadline_penalty));
        block
    }

    fn own_minutes(&self, block: &RefBlock) -> f64 {
        block
            .duration_minutes
            .map_or_else(|| self.default_duration.of(block), |m| m as f64)
    }

    fn delegate_minutes(&self, block: &RefBlock) -> f64 {
        self.delegate_duration
            .map_or(DELEGATE_MINUTES, |minutes| minutes.of(block))
    }
}

#[derive(Clone, Debug)]
struct PetriRefState {
    blocks: BTreeMap<String, RefBlock>,
    beside: BTreeMap<String, RefBeside>,
    self_block: Option<RefSelfBlock>,
    prototype_block: Option<RefPrototypeBlock>,
    counter: usize,
    /// How many done tasks `check_ignored_input_keeps_the_ranking` adds.
    done_in_front: usize,
}

/// The clock of each net, so that the drawn deadlines are past, today, near
/// and far on every day the test runs.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 12, 12, 0, 0).unwrap()
}

thread_local! {
    /// Parsed once for a thread: each drawn operation needs it several times.
    static BUILT_IN_PROPS: (rhai::Engine, BTreeMap<String, PrototypeValue>) = {
        let engine = rhai::Engine::new();
        let props = default_prototype_props(&engine);
        (engine, props)
    };
}

impl PetriRefState {
    /// Create initial state with two canary blocks that have a known weight
    /// relationship. canary_aaa (position 0, no priority) vs canary_zzz
    /// (position 1, priority 3). With working weights, priority dominates →
    /// canary_zzz ranks first. With broken weights (fallback 1.0),
    /// alphabetical ID tiebreak puts canary_aaa first → CAUGHT.
    fn with_canaries() -> Self {
        let mut blocks = BTreeMap::new();
        blocks.insert(
            "canary_aaa".to_string(),
            RefBlock {
                id: "canary_aaa".to_string(),
                parent_id: "__canary__".to_string(),
                content: "Canary low priority task".to_string(),
                base_text: "Canary low priority task".to_string(),
                has_sequential_dep: false,
                executor: Executor::SelfExec,
                is_question: false,
                wiki_links: vec![],
                task_state: TODO,
                priority: None,
                deadline: None,
                duration_minutes: Some(60),
                requires: Requires::default(),
                position: 0,
            },
        );
        blocks.insert(
            "canary_zzz".to_string(),
            RefBlock {
                id: "canary_zzz".to_string(),
                parent_id: "__canary__".to_string(),
                content: "Canary high priority task".to_string(),
                base_text: "Canary high priority task".to_string(),
                has_sequential_dep: false,
                executor: Executor::SelfExec,
                is_question: false,
                wiki_links: vec![],
                task_state: TODO,
                priority: Some(Priority::A),
                deadline: None,
                duration_minutes: Some(60),
                requires: Requires::default(),
                position: 1,
            },
        );
        let beside = [(NOTE, false), (OPEN_QUESTION, true)].map(|(id, is_question)| {
            let block = RefBeside {
                is_question,
                parent_id: "__beside__".to_string(),
                position: 0,
            };
            (id.to_string(), block)
        });
        Self {
            blocks,
            beside: beside.into(),
            self_block: None,
            prototype_block: None,
            counter: 2,
            done_in_front: 3,
        }
    }

    fn active_block_ids(&self) -> Vec<String> {
        self.blocks
            .values()
            .filter(|b| !b.is_completed())
            .map(|b| b.id.clone())
            .collect()
    }

    /// The canaries stay as they are, so they are not in this list.
    fn open_drawn_ids(&self) -> Vec<String> {
        let mut ids = self.active_block_ids();
        ids.retain(|id| !id.starts_with("canary_"));
        ids
    }

    fn drawn_beside_ids(&self) -> Vec<String> {
        let ids = self.beside.keys().cloned();
        ids.filter(|id| ![NOTE, OPEN_QUESTION].contains(&&**id))
            .collect()
    }

    fn is_question(&self, id: &str) -> bool {
        self.beside.get(id).is_some_and(|b| b.is_question)
    }

    fn is_note(&self, id: &str) -> bool {
        self.beside.get(id).is_some_and(|b| !b.is_question)
    }

    /// A note stands between `block` and the entry that it waits for.
    fn skips_a_note(&self, block: &RefBlock) -> bool {
        let Some(sibling) = self.awaited_sibling(block) else {
            return false;
        };
        let start = match self.blocks.get(&sibling) {
            Some(task) => task.position,
            None => self.beside[&sibling].position,
        };
        self.beside.values().any(|b| {
            !b.is_question
                && b.parent_id == block.parent_id
                && (start..block.position).contains(&b.position)
        })
    }

    fn completed_block_ids(&self) -> Vec<String> {
        self.blocks
            .values()
            .filter(|b| b.is_completed())
            .map(|b| b.id.clone())
            .collect()
    }

    /// The tasks that `block` waits for, as the SUT names them.
    fn dependencies(&self, block: &RefBlock) -> BTreeSet<String> {
        let sibling = self.awaited_sibling(block);
        let targets = block.requires.targets.iter().chain(&sibling);
        targets.map(|id| sut_id(id)).collect()
    }

    fn awaited_sibling(&self, block: &RefBlock) -> Option<String> {
        block
            .has_sequential_dep
            .then(|| find_previous_sibling(self, block))
            .flatten()
    }

    fn is_done(&self, id: &str) -> bool {
        self.blocks.get(id).is_some_and(RefBlock::is_completed)
    }

    /// The open tasks that wait for nothing.
    fn ready_blocks(&self) -> Vec<&RefBlock> {
        self.blocks
            .values()
            .filter(|b| !b.is_completed())
            .filter(|b| b.requires.targets.iter().all(|id| self.is_done(id)))
            .filter(|b| self.awaited_sibling(b).is_none_or(|id| self.is_done(&id)))
            .collect()
    }

    /// The open targets of an open task, in the order of its drawer.
    fn open_targets(&self, block: &RefBlock) -> Vec<(String, WaitReason)> {
        let mut ids: Vec<String> = Vec::new();
        for id in block.requires.targets.iter().cloned() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids.extend(self.awaited_sibling(block).filter(|id| !ids.contains(id)));
        ids.retain(|id| !self.is_done(id));
        ids.into_iter()
            .map(|id| {
                let reason = match &*id {
                    id if self.is_note(id) => WaitReason::TargetWithoutState,
                    id if self.is_question(id) => WaitReason::OpenTask,
                    _ if !self.blocks.contains_key(&id) => WaitReason::TargetMissing,
                    _ if !self.all_awaited(&id).contains(&block.id) => WaitReason::OpenTask,
                    _ => WaitReason::Circle {
                        members: self
                            .all_awaited(&block.id)
                            .into_iter()
                            .filter(|other| self.all_awaited(other).contains(&block.id))
                            .map(|other| sut_id(&other))
                            .collect(),
                    },
                };
                (id, reason)
            })
            .collect()
    }

    /// The open tasks that `id` waits for, directly or through other tasks.
    fn all_awaited(&self, id: &str) -> BTreeSet<String> {
        let mut awaited = BTreeSet::new();
        let mut next = vec![id.to_string()];
        while let Some(block) = next.pop().map(|id| &self.blocks[&id]) {
            let targets = block.requires.targets.iter().cloned();
            for target in targets.chain(self.awaited_sibling(block)) {
                let is_open = self.blocks.contains_key(&target) && !self.is_done(&target);
                if is_open && awaited.insert(target.clone()) {
                    next.push(target);
                }
            }
        }
        awaited
    }

    /// What the waiting tasks of this vault wait for.
    fn wait_kinds(&self) -> Vec<&'static str> {
        let open = self.blocks.values().filter(|b| !b.is_completed());
        open.flat_map(|block| {
            let sibling = self.awaited_sibling(block);
            let skips = self.skips_a_note(block).then_some(NOTE_IS_SKIPPED);
            self.open_targets(block)
                .into_iter()
                .map(move |(id, reason)| match reason {
                    WaitReason::OpenTask
                        if sibling.as_ref() == Some(&id) && self.is_question(&id) =>
                    {
                        WAITS_FOR_QUESTION_BEFORE
                    }
                    WaitReason::OpenTask => WAITS_FOR_OPEN,
                    WaitReason::TargetMissing => WAITS_FOR_MISSING,
                    WaitReason::TargetWithoutState => WAITS_FOR_NOTE,
                    WaitReason::Circle { .. }
                        if sibling.as_ref() == Some(&id)
                            && !block.requires.targets.contains(&id) =>
                    {
                        CIRCLE_THROUGH_SIBLING
                    }
                    WaitReason::Circle { members } => match members.len() {
                        1 => CIRCLE_OF_ONE,
                        2 => CIRCLE_OF_TWO,
                        _ => CIRCLE_OF_MORE,
                    },
                })
                .chain(skips)
        })
        .collect()
    }

    fn target_kind(&self, owner: &str, target: &str) -> &'static str {
        match self.blocks.get(target) {
            _ if target == owner => TARGET_ITSELF,
            _ if self.is_note(target) => TARGET_NOTE,
            _ if self.is_question(target) => TARGET_QUESTION,
            None => TARGET_MISSING,
            Some(block) if !block.is_completed() => TARGET_OPEN,
            Some(block) if block.task_state == DONE => TARGET_DONE,
            Some(_) => TARGET_DONE_BY_ANOTHER_KEYWORD,
        }
    }

    /// The open tasks whose requirements are as the org text gives them.
    fn tasks_that_require(&self) -> impl Iterator<Item = &RefBlock> {
        self.blocks
            .values()
            .filter(|b| !b.is_completed())
            .filter(|b| !b.requires.targets.is_empty() && !b.requires.doubled_by_the_view)
    }

    /// What the requirements of the open tasks decide in this vault.
    fn requirement_effects(&self) -> Vec<&'static str> {
        self.tasks_that_require()
            .filter(|b| self.awaited_sibling(b).is_none_or(|id| self.is_done(&id)))
            .map(|b| {
                if b.requires.targets.iter().all(|id| self.is_done(id)) {
                    FREED_BY_REQUIREMENTS
                } else {
                    BLOCKED_BY_REQUIREMENT_ONLY
                }
            })
            .collect()
    }

    /// How the ranking of the tasks that require `target` differs from the one
    /// in the vault `before`.
    fn moves_of_waiting_tasks(&self, before: &Self, target: &str) -> Vec<&'static str> {
        let ready_in = |vault: &Self, id: &str| vault.ready_blocks().iter().any(|b| b.id == id);
        self.tasks_that_require()
            .filter(|b| b.id != target && b.requires.targets.iter().any(|id| id == target))
            .filter_map(|b| match (ready_in(before, &b.id), ready_in(self, &b.id)) {
                (false, true) => Some(COMES_IN),
                (true, false) => Some(GOES_OUT),
                _ => None,
            })
            .collect()
    }

    /// How `operation` changed what a `>` task waits for since `before`.
    fn moves_behind_an_entry(
        &self,
        before: &Self,
        operation: &PetriTransition,
    ) -> Vec<&'static str> {
        let waits_behind = |id: &str| {
            before.blocks.values().any(|b| {
                !b.is_completed()
                    && before.awaited_sibling(b).as_deref() == Some(id)
                    && self
                        .blocks
                        .get(&b.id)
                        .is_some_and(|b| self.awaited_sibling(b).is_some())
            })
        };
        let in_circle = |vault: &Self| vault.wait_kinds().contains(&CIRCLE_THROUGH_SIBLING);
        match operation {
            PetriTransition::DeleteBlock { id } if waits_behind(id) => vec![TARGET_BEFORE_GOES],
            PetriTransition::GiveState { id, state: DONE }
                if before.is_question(id) && waits_behind(id) =>
            {
                vec![QUESTION_ANSWERED]
            }
            PetriTransition::PutBeside { block, .. }
                if block.is_question && in_circle(before) && !in_circle(self) =>
            {
                vec![QUESTION_OPENS_CIRCLE]
            }
            _ => vec![],
        }
    }

    fn prototype(&self) -> &RefPrototypeBlock {
        self.prototype_block.as_ref().unwrap_or(&BUILT_IN_PROTOTYPE)
    }

    fn effective_prototype_props(&self) -> BTreeMap<String, PrototypeValue> {
        BUILT_IN_PROPS.with(|(engine, built_in)| {
            let mut props = built_in.clone();
            if let Some(prototype) = &self.prototype_block {
                props.extend(
                    block_to_prototype_props(engine, &prototype.block())
                        .expect("each drawn prototype is valid"),
                );
            }
            props
        })
    }

    /// What it is worth to complete `block` on the day of `now()`, in plain
    /// arithmetic.
    fn worth(&self, block: &RefBlock) -> f64 {
        let open: Vec<&RefBlock> = self.blocks.values().filter(|b| !b.is_completed()).collect();
        let index_in_list = open
            .iter()
            .filter(|b| b.parent_id == block.parent_id && b.position < block.position)
            .count();
        self.worth_at(block, index_in_list, open.len())
    }

    /// `worth` of the open task that has `index_in_list` open tasks before it
    /// in its list, in a vault with `open` open tasks.
    fn worth_at(&self, block: &RefBlock, index_in_list: usize, open: usize) -> f64 {
        let priority = match block.priority.map(|p| p.rank()) {
            Some(1) => 100.0,
            Some(2) => 40.0,
            Some(3) => 15.0,
            _ => 1.0,
        };
        let RefPrototypeBlock {
            deadline_buffer_days: buffer,
            deadline_penalty: penalty,
            ..
        } = *self.prototype();
        let urgency = block.deadline.as_ref().map_or(0.0, |deadline| {
            let date = NaiveDate::parse_from_str(&deadline[1..11], "%Y-%m-%d").unwrap();
            let days = (date - now().date_naive()).num_days() as f64;
            penalty * (1.0 - days / buffer).clamp(0.0, 1.0)
        });
        priority * (1.0 + urgency) + 0.001 * (open - index_in_list) as f64
    }

    fn block_of(&self, sut_block_id: &str) -> &RefBlock {
        self.blocks
            .values()
            .find(|b| sut_id(&b.id) == sut_block_id)
            .unwrap()
    }

    fn effective_self(&self) -> SelfDescriptor {
        match &self.self_block {
            Some(sb) => SelfDescriptor {
                mental_slots_capacity: sb.mental_slots_capacity,
            },
            None => SelfDescriptor::defaults(),
        }
    }
}

// ---------------------------------------------------------------------------
// Generators — shared building blocks
// ---------------------------------------------------------------------------

const PRIORITIES: &[Priority] = &[Priority::C, Priority::B, Priority::A];
const DEADLINES: &[&str] = &[
    "<2026-02-01 Sun>",
    "<2026-02-20 Fri>",
    "<2026-03-12 Thu>",
    "<2026-03-15 Sun>",
    "<2026-04-01 Wed>",
    "<2026-06-15 Mon>",
    "<2026-12-31 Thu>",
];

fn gen_task_state() -> BoxedStrategy<StoredState> {
    prop::sample::select(TASK_STATES.to_vec()).boxed()
}

fn gen_priority() -> BoxedStrategy<Option<Priority>> {
    prop::option::of(prop::sample::select(PRIORITIES.to_vec())).boxed()
}

fn gen_deadline() -> BoxedStrategy<Option<String>> {
    prop::option::of(prop::sample::select(
        DEADLINES.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
    ))
    .boxed()
}

fn gen_id_from(ids: &[String]) -> Option<BoxedStrategy<String>> {
    if ids.is_empty() {
        None
    } else {
        Some(prop::sample::select(ids.to_vec()).boxed())
    }
}

// ---------------------------------------------------------------------------
// Generators — transition strategies
// ---------------------------------------------------------------------------

impl PetriRefState {
    fn gen_create_block(&self) -> BoxedStrategy<PetriTransition> {
        let counter = self.counter;
        let all_ids: Vec<String> = self.blocks.keys().cloned().collect();

        let parent_strat = if all_ids.is_empty() {
            prop::sample::select(vec![
                "parent_0".to_string(),
                "parent_1".to_string(),
                "parent_2".to_string(),
            ])
            .boxed()
        } else {
            let mut parents: Vec<String> = all_ids.iter().take(5).cloned().collect();
            parents.push("parent_0".to_string());
            parents.push("parent_1".to_string());
            parents.push(format!("parent_{counter}"));
            parents.dedup();
            prop::sample::select(parents).boxed()
        };

        (
            parent_strat,
            structured_content_strategy(counter, all_ids),
            gen_task_state(),
            gen_priority(),
            gen_deadline(),
            prop::option::of(1i64..240),
            self.gen_requires(),
        )
            .prop_map(
                move |(
                    parent_id,
                    (content, base_text, has_sequential_dep, executor, is_question, wiki_links),
                    task_state,
                    priority,
                    deadline,
                    duration,
                    requires,
                )| {
                    PetriTransition::CreateBlock {
                        id: format!("blk-{counter}"),
                        parent_id,
                        content,
                        base_text,
                        has_sequential_dep,
                        executor,
                        is_question,
                        wiki_links,
                        task_state,
                        priority,
                        deadline,
                        duration,
                        requires,
                    }
                },
            )
            .boxed()
    }

    /// Up to three targets of each kind, one target written twice, done tasks
    /// only, or one open task.
    fn gen_requires(&self) -> BoxedStrategy<Requires> {
        let itself = format!("blk-{}", self.counter);
        let made_next = format!("blk-{}", self.counter + 1);
        let done = self.completed_block_ids();
        let mut kinds = vec![
            prop::sample::select(self.active_block_ids()).boxed(),
            prop::sample::select(self.beside.keys().cloned().collect::<Vec<_>>()).boxed(),
            Just(NOWHERE.to_string()).boxed(),
            Just(made_next).boxed(),
            Just(itself).boxed(),
        ];
        kinds.extend(gen_id_from(&done));
        let target = prop::strategy::Union::new(kinds);
        let mut targets = vec![
            (3, prop::collection::vec(target.clone(), 0..=3).boxed()),
            (1, target.prop_map(|id| vec![id.clone(), id]).boxed()),
        ];
        targets.extend(gen_id_from(&done).map(|id| (2, prop::collection::vec(id, 1..=3).boxed())));
        let open = gen_id_from(&self.open_drawn_ids());
        targets.extend(open.map(|id| (2, id.prop_map(|id| vec![id]).boxed())));
        (
            prop::sample::select(REQUIRES_KEYS.to_vec()),
            prop::strategy::Union::new_weighted(targets),
            prop::bool::weighted(0.25),
        )
            .prop_map(|(key, targets, doubled_by_the_view)| Requires {
                key,
                targets,
                doubled_by_the_view,
            })
            .boxed()
    }

    fn gen_update_block(&self) -> Option<BoxedStrategy<PetriTransition>> {
        let all_ids: Vec<String> = self.blocks.keys().cloned().collect();
        let id_strat = gen_id_from(&all_ids)?;
        Some(
            (
                id_strat,
                gen_priority(),
                gen_deadline(),
                prop::option::of(gen_task_state()),
            )
                .prop_map(
                    |(id, priority, deadline, state_val)| PetriTransition::UpdateBlock {
                        id,
                        new_priority: priority,
                        new_deadline: deadline,
                        new_state: state_val,
                    },
                )
                .boxed(),
        )
    }

    /// An open target of an open task becomes done, or a done one open again.
    fn gen_switch_target(&self) -> Option<BoxedStrategy<PetriTransition>> {
        let targets: BTreeSet<&String> = self
            .tasks_that_require()
            .flat_map(|b| b.requires.targets.iter().filter(move |id| **id != b.id))
            .filter(|id| self.blocks.contains_key(*id) && !id.starts_with("canary_"))
            .collect();
        let switches: Vec<(String, StoredState)> = targets
            .into_iter()
            .flat_map(|id| {
                let states = if self.is_done(id) {
                    vec![TODO]
                } else {
                    vec![DONE, CANCELLED]
                };
                states.into_iter().map(move |state| (id.clone(), state))
            })
            .collect();
        (!switches.is_empty()).then(|| {
            prop::sample::select(switches)
                .prop_map(|(id, state)| PetriTransition::UpdateBlock {
                    id,
                    new_priority: None,
                    new_deadline: None,
                    new_state: Some(state),
                })
                .boxed()
        })
    }

    /// Two or three tasks that require each other in a circle, or a task that
    /// requires the one that waits for it as its next sibling.
    fn gen_close_circle(&self) -> Option<BoxedStrategy<PetriTransition>> {
        let open = self.open_drawn_ids();
        let mut circles: Vec<(u32, BoxedStrategy<Edges>)> = vec![];
        for size in [2, 3] {
            if open.len() >= size {
                let circle = prop::sample::subsequence(open.clone(), size)
                    .prop_shuffle()
                    .prop_map(|tasks| {
                        let targets = tasks.iter().cycle().skip(1);
                        tasks.iter().cloned().zip(targets.cloned()).collect()
                    });
                circles.push((1, circle.boxed()));
            }
        }
        let next_siblings: Vec<Edges> = open
            .iter()
            .filter_map(|id| Some((self.awaited_sibling(&self.blocks[id])?, id.clone())))
            .filter(|(sibling, _)| open.contains(sibling))
            .map(|edge| vec![edge])
            .collect();
        if !next_siblings.is_empty() {
            circles.push((3, prop::sample::select(next_siblings).boxed()));
        }
        (!circles.is_empty()).then(|| {
            prop::strategy::Union::new_weighted(circles)
                .prop_map(|edges| PetriTransition::CloseCircle { edges })
                .boxed()
        })
    }

    /// An open question or a note in front of a `>` task or at the end of a
    /// list.
    fn gen_put_beside(&self) -> BoxedStrategy<PetriTransition> {
        let id = format!("beside-{}", self.counter);
        let end = |list: &str| (list.to_string(), self.counter);
        let mut places = vec![(1, Just(end("parent_0")).boxed())];
        let in_front: Vec<(String, usize)> = self
            .blocks
            .values()
            .filter(|b| b.has_sequential_dep && !b.is_completed())
            .map(|b| (b.parent_id.clone(), b.position))
            .collect();
        if !in_front.is_empty() {
            places.push((3, prop::sample::select(in_front).boxed()));
        }
        (
            prop::strategy::Union::new_weighted(places),
            prop::bool::weighted(0.7),
        )
            .prop_map(
                move |((parent_id, position), is_question)| PetriTransition::PutBeside {
                    id: id.clone(),
                    block: RefBeside {
                        is_question,
                        parent_id,
                        position,
                    },
                },
            )
            .boxed()
    }

    /// Somebody answers a question or gives a note a state.
    fn gen_give_state(&self) -> Option<BoxedStrategy<PetriTransition>> {
        let id_strat = gen_id_from(&self.drawn_beside_ids())?;
        Some(
            (id_strat, prop::sample::select(vec![TODO, DONE]))
                .prop_map(|(id, state)| PetriTransition::GiveState { id, state })
                .boxed(),
        )
    }

    fn gen_delete_block(&self) -> Option<BoxedStrategy<PetriTransition>> {
        let mut ids = self.active_block_ids();
        ids.extend(self.drawn_beside_ids());
        let id_strat = gen_id_from(&ids)?;
        Some(
            id_strat
                .prop_map(|id| PetriTransition::DeleteBlock { id })
                .boxed(),
        )
    }

    fn gen_set_self_block() -> BoxedStrategy<PetriTransition> {
        prop::sample::select(vec![3i64, 5, 7, 10])
            .prop_map(|cap| PetriTransition::SetSelfBlock {
                mental_slots_capacity: cap,
            })
            .boxed()
    }

    fn gen_set_prototype() -> BoxedStrategy<PetriTransition> {
        let minutes = |literal: Vec<f64>| {
            prop_oneof![
                prop::sample::select(literal).prop_map(Minutes::Literal),
                (1u32..200, 0u32..20).prop_map(|(base, by_priority)| Minutes::Computed {
                    base: base.into(),
                    by_priority: by_priority.into(),
                }),
            ]
        };
        (
            minutes(vec![30.0, 60.0, 90.0, 120.0]),
            prop::option::of(minutes(vec![1.0, 2.0, 15.0])),
            prop::sample::select(vec![1.0, 3.0, 5.0, 7.0]),
            prop::sample::select(vec![50.0, 100.0, 200.0, 500.0]),
        )
            .prop_map(
                |(default_duration, delegate_duration, deadline_buffer_days, deadline_penalty)| {
                    PetriTransition::SetPrototype(RefPrototypeBlock {
                        default_duration,
                        delegate_duration,
                        deadline_buffer_days,
                        deadline_penalty,
                    })
                },
            )
            .boxed()
    }

    fn gen_fire_transition(&self) -> Option<BoxedStrategy<PetriTransition>> {
        if self.blocks.is_empty() {
            return None;
        }
        let (net, marking) = materialize_state(self);
        let enabled = Engine::new()
            .enabled(&net, &marking)
            .expect("petri nets use only exact-match preconds; enablement cannot fail");
        let enabled_ids: Vec<String> = enabled
            .into_iter()
            .map(|binding| binding.transition_id)
            .filter(|id| !id.ends_with("_delegate"))
            .collect();
        let id_strat = gen_id_from(&enabled_ids)?;
        Some(
            id_strat
                .prop_map(|id| PetriTransition::FireTransition { transition_id: id })
                .boxed(),
        )
    }
}

// ---------------------------------------------------------------------------
// Transitions
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
#[allow(clippy::enum_variant_names)]
enum PetriTransition {
    CreateBlock {
        id: String,
        parent_id: String,
        content: String,
        base_text: String,
        has_sequential_dep: bool,
        executor: Executor,
        is_question: bool,
        wiki_links: Vec<Link>,
        task_state: StoredState,
        priority: Option<Priority>,
        deadline: Option<String>,
        duration: Option<i64>,
        requires: Requires,
    },
    UpdateBlock {
        id: String,
        new_priority: Option<Priority>,
        new_deadline: Option<String>,
        new_state: Option<StoredState>,
    },
    /// Each first task gets the second as its only requirement.
    CloseCircle {
        edges: Vec<(String, String)>,
    },
    /// All that stands at its position or behind it moves back by one.
    PutBeside {
        id: String,
        block: RefBeside,
    },
    /// A question or a note becomes a task.
    GiveState {
        id: String,
        state: StoredState,
    },
    DeleteBlock {
        id: String,
    },
    SetSelfBlock {
        mental_slots_capacity: i64,
    },
    SetPrototype(RefPrototypeBlock),
    /// Fire a specific PN transition by ID and verify invariants.
    /// The ID is chosen by the generator from the enabled set.
    FireTransition {
        transition_id: String,
    },
}

// ---------------------------------------------------------------------------
// Reference state machine
// ---------------------------------------------------------------------------

impl ReferenceStateMachine for PetriRefState {
    type State = Self;
    type Transition = PetriTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        (0usize..40)
            .prop_map(|done_in_front| PetriRefState {
                done_in_front,
                ..PetriRefState::with_canaries()
            })
            .boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let mut strategies: Vec<(u32, BoxedStrategy<PetriTransition>)> = vec![
            (2, state.gen_create_block()),
            (2, state.gen_put_beside()),
            (1, PetriRefState::gen_set_self_block()),
            (1, PetriRefState::gen_set_prototype()),
        ];
        strategies.extend(state.gen_update_block().map(|s| (1, s)));
        strategies.extend(state.gen_switch_target().map(|s| (2, s)));
        strategies.extend(state.gen_close_circle().map(|s| (2, s)));
        strategies.extend(state.gen_give_state().map(|s| (1, s)));
        strategies.extend(state.gen_delete_block().map(|s| (1, s)));
        strategies.extend(state.gen_fire_transition().map(|s| (1, s)));

        prop::strategy::Union::new_weighted(strategies).boxed()
    }

    fn apply(state: Self::State, transition: &Self::Transition) -> Self::State {
        let mut state = state;
        match transition {
            PetriTransition::CreateBlock {
                id,
                parent_id,
                content,
                base_text,
                has_sequential_dep,
                executor,
                is_question,
                wiki_links,
                task_state,
                priority,
                deadline,
                duration,
                requires,
            } => {
                let position = state.counter;
                state.blocks.insert(
                    id.clone(),
                    RefBlock {
                        id: id.clone(),
                        parent_id: parent_id.clone(),
                        content: content.clone(),
                        base_text: base_text.clone(),
                        has_sequential_dep: *has_sequential_dep,
                        executor: executor.clone(),
                        is_question: *is_question,
                        wiki_links: wiki_links.clone(),
                        task_state: *task_state,
                        priority: *priority,
                        deadline: deadline.clone(),
                        duration_minutes: *duration,
                        requires: requires.clone(),
                        position,
                    },
                );
                state.counter += 1;
            }
            PetriTransition::UpdateBlock {
                id,
                new_priority,
                new_deadline,
                new_state,
            } => {
                if let Some(block) = state.blocks.get_mut(id) {
                    if let Some(p) = new_priority {
                        block.priority = Some(*p);
                    }
                    if let Some(d) = new_deadline {
                        block.deadline = Some(d.clone());
                    }
                    if let Some(s) = new_state {
                        block.task_state = *s;
                    }
                }
            }
            PetriTransition::CloseCircle { edges } => {
                for (task, target) in edges {
                    let block = state.blocks.get_mut(task).expect("a precondition");
                    block.requires = Requires {
                        targets: vec![target.clone()],
                        ..Requires::default()
                    };
                }
            }
            PetriTransition::DeleteBlock { id } => {
                state.blocks.remove(id);
                state.beside.remove(id);
            }
            PetriTransition::PutBeside { id, block } => {
                let tasks = state.blocks.values_mut().map(|b| &mut b.position);
                let beside = state.beside.values_mut().map(|b| &mut b.position);
                for position in tasks.chain(beside).filter(|p| **p >= block.position) {
                    *position += 1;
                }
                state.beside.insert(id.clone(), block.clone());
                state.counter += 1;
            }
            PetriTransition::GiveState { id, state: given } => {
                let block = state.beside.remove(id).expect("a precondition");
                state.blocks.insert(
                    id.clone(),
                    RefBlock {
                        parent_id: block.parent_id,
                        position: block.position,
                        ..in_state(*given, own_task(id, &[]))
                    },
                );
            }
            PetriTransition::SetSelfBlock {
                mental_slots_capacity,
            } => {
                state.self_block = Some(RefSelfBlock {
                    mental_slots_capacity: *mental_slots_capacity,
                });
            }
            PetriTransition::SetPrototype(prototype) => {
                state.prototype_block = Some(prototype.clone());
            }
            PetriTransition::FireTransition { .. } => {}
        }
        state
    }

    fn preconditions(state: &Self::State, transition: &Self::Transition) -> bool {
        match transition {
            PetriTransition::CreateBlock { .. } => true,
            PetriTransition::UpdateBlock { id, .. } => {
                state.blocks.contains_key(id) && !id.starts_with("canary_")
            }
            PetriTransition::CloseCircle { edges } => {
                let open = state.open_drawn_ids();
                edges
                    .iter()
                    .all(|(task, target)| open.contains(task) && open.contains(target))
            }
            PetriTransition::PutBeside { block, .. } => block.position <= state.counter,
            PetriTransition::GiveState { id, .. } => state.beside.contains_key(id),
            PetriTransition::DeleteBlock { id } => {
                state.beside.contains_key(id)
                    || state.blocks.contains_key(id) && !id.starts_with("canary_")
            }
            PetriTransition::SetSelfBlock { .. } => true,
            PetriTransition::SetPrototype(_) => true,
            PetriTransition::FireTransition { .. } => !state.blocks.is_empty(),
        }
    }
}

// ---------------------------------------------------------------------------
// Structured content generator — generates components then serializes
// ---------------------------------------------------------------------------

fn executor_strategy(counter: usize) -> BoxedStrategy<Executor> {
    let person_idx = counter % 10;
    prop::sample::select(vec![
        Executor::SelfExec,
        Executor::SelfExec,
        Executor::Delegated {
            person: format!("Person_{person_idx}"),
        },
        Executor::Delegated {
            person: "Team_Lead".into(),
        },
        Executor::Delegated { person: "M".into() },
    ])
    .boxed()
}

/// Every name that the net gives to a token or a bind itself, and page names
/// that differ only in `/`, space and `_`.
const LINK_KINDS: [&str; 18] = [
    "document",
    "report",
    "person page",
    "self",
    "person_<name>",
    "completed_<id>",
    "waiting_for_<id>",
    "knowledge_<id>",
    "wait_<id>",
    "dep_0",
    "delegate_<name>",
    "link_0",
    "link:x",
    "link:<target>",
    "empty",
    "Doc A",
    "Doc/A",
    "Doc_A",
];
const SPELLINGS: [&str; 3] = ["Doc A", "Doc/A", "Doc_A"];

/// `n` is the number of the block that holds the link, `block_id` the block
/// whose generated names it takes.
fn link_target(kind: &'static str, n: usize, block_id: &str) -> String {
    let id = sut_id(block_id);
    let fragment = rhai_ident_fragment(&id);
    let person = ["M".to_string(), format!("Person_{}", n % 10)][n % 2].clone();
    match kind {
        "document" => format!("Doc_{}", n % 8),
        "report" => format!("Report_{n}"),
        "person page" => format!("People/Person_{}", n % 10),
        "person_<name>" => format!("person_{person}"),
        "completed_<id>" => format!("completed_{fragment}"),
        "waiting_for_<id>" => format!("waiting_for_{fragment}"),
        "knowledge_<id>" => format!("knowledge_{fragment}"),
        "wait_<id>" => format!("wait_{id}"),
        "delegate_<name>" => format!("delegate_{person}"),
        "link:<target>" => format!("link:Doc_{}", n % 8),
        "empty" => String::new(),
        name => name.to_string(),
    }
}

fn link_strategy(
    kinds: &'static [&'static str],
    counter: usize,
    block_ids: &[String],
) -> BoxedStrategy<Link> {
    let mut ids = block_ids.to_vec();
    ids.push(format!("blk-{counter}"));
    (
        prop::sample::select(kinds),
        prop::sample::select(ids),
        prop::bool::ANY,
    )
        .prop_map(move |(kind, id, with_display_text)| Link {
            kind,
            target: link_target(kind, counter, &id),
            with_display_text,
        })
        .boxed()
}

/// At most two links: the search for a binding tries each order of the
/// documents of the vault before it finds a task blocked.
fn wiki_links_strategy(counter: usize, block_ids: &[String]) -> BoxedStrategy<Vec<Link>> {
    let link = link_strategy(&LINK_KINDS, counter, block_ids);
    let spelling = link_strategy(&SPELLINGS, counter, block_ids);
    prop_oneof![
        2 => prop::collection::vec(link.clone(), 0..=2),
        1 => (link, prop::bool::ANY).prop_map(|(first, with_display_text)| {
            let second = Link { with_display_text, ..first.clone() };
            vec![first, second]
        }),
        1 => prop::collection::vec(spelling, 2),
    ]
    .boxed()
}

/// Build base_text with wiki links embedded inline, matching real org content.
fn format_base_with_links(counter: usize, links: &[Link]) -> String {
    match links {
        [] => format!("Do task number {counter}"),
        [link] => {
            let l = link.text();
            match counter % 4 {
                0 => format!("Read {l} carefully"),
                1 => format!("Ask {l} about status"),
                2 => format!("Update {l} before release {counter}"),
                _ => format!("Check {l} and report back"),
            }
        }
        links => {
            let texts: Vec<String> = links.iter().map(Link::text).collect();
            format!("Compare {} for review", texts.join(" with "))
        }
    }
}

fn serialize_content(has_seq: bool, exec: &Executor, is_question: bool, base_text: &str) -> String {
    let mut parts = Vec::new();
    if has_seq {
        parts.push(">".to_string());
    }
    if let Executor::Delegated { person } = exec {
        parts.push(format!("@[[{person}]]:"));
    }
    if is_question {
        parts.push("?".to_string());
    }
    parts.push(base_text.to_string());
    parts.join(" ")
}

/// Structured content: independently generates prefixes/links, then serializes.
/// Returns (content, base_text, has_sequential_dep, executor, is_question,
/// wiki_links).
fn structured_content_strategy(
    counter: usize,
    block_ids: Vec<String>,
) -> BoxedStrategy<(String, String, bool, Executor, bool, Vec<Link>)> {
    (
        prop::bool::ANY,
        executor_strategy(counter),
        prop::bool::ANY,
        wiki_links_strategy(counter, &block_ids),
    )
        .prop_map(move |(has_seq, exec, is_question, links)| {
            let base_text = format_base_with_links(counter, &links);
            let content = serialize_content(has_seq, &exec, is_question, &base_text);
            (content, base_text, has_seq, exec, is_question, links)
        })
        .boxed()
}

// ---------------------------------------------------------------------------
// Invariant checks
// ---------------------------------------------------------------------------

fn check_all_invariants(
    ref_state: &PetriRefState,
    net: &TaskNet,
    marking: &TaskMarking,
    self_desc: &SelfDescriptor,
) {
    check_self_token(ref_state, marking, self_desc);
    check_no_duplicate_token_ids(marking);
    check_a_double_token_id_is_refused(marking);
    check_no_duplicate_transition_ids(net);
    check_active_task_transition_bijection(ref_state, net);
    check_completed_tasks(ref_state, net, marking);
    check_transition_labels_clean(ref_state, net);
    check_transition_durations(ref_state, net);
    check_dependency_arcs(ref_state, net);
    check_wiki_links(ref_state, net, marking);
    check_binds_are_unique(net);
    check_delegation(ref_state, net, marking);
    check_question_knowledge(ref_state, net);
    check_output_arcs(net);
    check_net_constraints(net);
}

fn check_engine_invariants(net: &TaskNet, marking: &TaskMarking) {
    let engine = Engine::new();
    let enabled = engine
        .enabled(net, marking)
        .expect("petri nets use only exact-match preconds; enablement cannot fail");
    let ranked = engine
        .rank(net, marking, &enabled)
        .expect("petri net ranking should not fail for materialized nets");

    let enabled_ids: BTreeSet<String> = enabled.iter().map(|b| b.transition_id.clone()).collect();

    // Ranked transitions must be a subset of enabled
    for rt in &ranked {
        assert!(
            enabled_ids.contains(&rt.binding.transition_id),
            "Ranked transition {} not in enabled set",
            rt.binding.transition_id
        );
    }

    // Ranked must be sorted by delta_per_minute (descending)
    for pair in ranked.windows(2) {
        assert!(
            pair[0].delta_per_minute >= pair[1].delta_per_minute,
            "Ranking not sorted: {} ({}) before {} ({})",
            pair[0].binding.transition_id,
            pair[0].delta_per_minute,
            pair[1].binding.transition_id,
            pair[1].delta_per_minute,
        );
    }
}

fn is_delegated(block: &RefBlock) -> bool {
    matches!(block.executor, Executor::Delegated { .. })
}

/// `rank_tasks` gives each open task that waits for nothing, once and nothing
/// else; for a delegated task that is its delegation step. After these steps
/// the delegated tasks can fire too, and each task is worth what `worth`
/// computes.
fn check_ready_tasks_are_ranked(
    ref_state: &PetriRefState,
    result: &RankResult,
    net: &TaskNet,
    marking: &TaskMarking,
) {
    let mut ranked: Vec<String> = result.ranked.iter().map(|t| t.block_id.clone()).collect();
    ranked.sort();
    let ready = ref_state.ready_blocks();
    let mut demanded: Vec<String> = ready.iter().map(|b| sut_id(&b.id)).collect();
    demanded.sort();
    assert_eq!(ranked, demanded, "ranked tasks (left), ready tasks (right)");

    let engine = Engine::new();
    let mut answered = marking.clone();
    let steps = engine.enabled(net, marking).expect("exact preconds");
    for block in ready.iter().filter(|b| is_delegated(b)) {
        let step = format!("{}_delegate", sut_id(&block.id));
        let binding = steps.iter().find(|b| b.transition_id == step).unwrap();
        engine
            .fire(net, &mut answered, binding, 0)
            .expect("a delegation step fires");
    }
    let mut enabled = engine.enabled(net, &answered).expect("exact preconds");
    enabled.retain(|b| !b.transition_id.ends_with("_delegate"));
    let mut tasks: Vec<String> = enabled.iter().map(|b| b.transition_id.clone()).collect();
    tasks.sort();
    assert_eq!(
        tasks, demanded,
        "tasks that can fire after the delegation steps (left), ready tasks (right)"
    );
    for step in engine
        .rank(net, &answered, &enabled)
        .expect("each ready task fires")
    {
        check_worth(
            ref_state,
            ref_state.block_of(&step.binding.transition_id),
            step.delta_obj,
        );
    }
}

/// Each open task is either ranked or waiting, and a waiting one names each
/// open target with its reason.
fn check_waiting_tasks_say_why(ref_state: &PetriRefState, result: &RankResult) {
    let open = ref_state.blocks.values().filter(|b| !b.is_completed());
    let mut demanded: Vec<WaitingTask> = open
        .map(|block| WaitingTask {
            block_id: sut_id(&block.id),
            label: block.base_text.lines().next().unwrap_or("").to_string(),
            open_targets: ref_state
                .open_targets(block)
                .into_iter()
                .map(|(id, reason)| OpenTarget {
                    block_id: sut_id(&id),
                    reason,
                })
                .collect(),
        })
        .filter(|task| !task.open_targets.is_empty())
        .collect();
    demanded.sort_by(|a, b| a.block_id.cmp(&b.block_id));
    let mut waiting = result.waiting.clone();
    waiting.sort_by(|a, b| a.block_id.cmp(&b.block_id));
    assert_eq!(waiting, demanded, "waiting tasks (left), model (right)");
}

/// The objective writes a weight with 6 decimals.
fn check_worth(ref_state: &PetriRefState, block: &RefBlock, delta_obj: f64) {
    let worth = ref_state.worth(block);
    assert!(
        (delta_obj - worth).abs() < 1e-6,
        "completing {} is worth {worth}, the ranking says {delta_obj}",
        block.id
    );
    assert!(delta_obj > 0.0, "completing {} costs {delta_obj}", block.id);
}

/// `(transition, worth, score)` of each step, best score first.
fn scores(net: &TaskNet, marking: &TaskMarking) -> Vec<(String, u64, u64)> {
    let engine = Engine::new();
    let enabled = engine.enabled(net, marking).unwrap();
    engine
        .rank(net, marking, &enabled)
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                r.binding.transition_id,
                r.delta_obj.to_bits(),
                r.delta_per_minute.to_bits(),
            )
        })
        .collect()
}

/// The vault without links, with its self and prototype blocks first and done
/// tasks in front of each list, has the same order and the same scores.
fn check_ignored_input_keeps_the_ranking(
    ref_state: &PetriRefState,
    net: &TaskNet,
    marking: &TaskMarking,
) {
    let mut plain = ref_state.clone();
    for block in plain.blocks.values_mut() {
        *block = block.without_links();
    }
    let mut blocks = PetriSUT::rebuild_blocks(&plain);
    blocks.sort_by_key(|b| b.properties.contains_key("task_state"));
    let lists: BTreeSet<&str> = plain.blocks.values().map(|b| &*b.parent_id).collect();
    let done = lists.iter().cycle().take(plain.done_in_front).enumerate();
    let done: Vec<Block> = done
        .map(|(i, list)| {
            let id = EntityUri::from_raw(&format!("front-{i}"));
            let mut block = Block::new_text(id, EntityUri::from_raw(list), "Old chore");
            block.set_property("task_state", HValue::String("DONE".to_string()));
            block
        })
        .collect();
    blocks.splice(0..0, done);
    let (plain_net, plain_marking) = materialize_blocks(ref_state, &blocks);
    assert_eq!(
        scores(net, marking),
        scores(&plain_net, &plain_marking),
        "ranking (left), ranking without links and behind {} done tasks (right)",
        plain.done_in_front
    );
}

fn materialize_state(ref_state: &PetriRefState) -> (TaskNet, TaskMarking) {
    materialize_blocks(ref_state, &PetriSUT::rebuild_blocks(ref_state))
}

fn materialize_blocks(ref_state: &PetriRefState, blocks: &[Block]) -> (TaskNet, TaskMarking) {
    materialize_at(
        blocks,
        &ref_state.effective_self(),
        &ref_state.effective_prototype_props(),
        now(),
    )
    .expect("materialize_at")
}

/// What holds for every vault. The behaviour comes before the structure of the
/// net, so that a failure names what the user sees.
fn check_vault(ref_state: &PetriRefState) -> (TaskNet, TaskMarking) {
    let result = rank_tasks(&PetriSUT::rebuild_blocks(ref_state))
        .expect("the text of a task cannot make the ranking fail");
    check_rank_tasks_e2e(ref_state, &result);
    let (net, marking) = materialize_state(ref_state);
    check_ready_tasks_are_ranked(ref_state, &result, &net, &marking);
    check_waiting_tasks_say_why(ref_state, &result);
    check_ignored_input_keeps_the_ranking(ref_state, &net, &marking);
    check_all_invariants(ref_state, &net, &marking, &ref_state.effective_self());
    (net, marking)
}

/// The SUT mints EntityUris from raw ids, so a reference-model id `x` surfaces
/// as `block:x` in transition ids, ranked block ids, and token attributes.
fn sut_id(ref_id: &str) -> String {
    EntityUri::from_raw(ref_id).to_string()
}

/// The nearest task or open question before `block` under the same parent.
fn find_previous_sibling(ref_state: &PetriRefState, block: &RefBlock) -> Option<String> {
    let tasks = ref_state.blocks.iter();
    let tasks = tasks.map(|(id, b)| (b.position, &b.parent_id, id));
    let questions = ref_state.beside.iter().filter(|(_, b)| b.is_question);
    let questions = questions.map(|(id, b)| (b.position, &b.parent_id, id));
    tasks
        .chain(questions)
        .filter(|(position, parent, _)| **parent == block.parent_id && *position < block.position)
        .max()
        .map(|(.., id)| id.clone())
}

// --- Individual invariant functions ---

fn check_self_token(_: &PetriRefState, marking: &TaskMarking, _: &SelfDescriptor) {
    let self_tok = marking.token("self").expect("self token must always exist");
    assert_eq!(self_tok.id(), "self", "self token id() must return 'self'");
    assert_eq!(
        self_tok.token_type(),
        "person",
        "self token must be type person"
    );
    assert_eq!(
        self_tok.get("status"),
        Some(&holon_engine::value::Value::String("active".to_string())),
        "self token must carry status=active"
    );

    // energy / focus / mental_slots_* were dead economic knobs (never read by
    // any precond or objective) and were removed from the self token. Mental
    // slots survive only as RankResult display info (checked separately). Pin
    // that the dead attributes stay off the token.
    for dead in [
        "energy",
        "focus",
        "mental_slots_occupied",
        "mental_slots_capacity",
    ] {
        assert_eq!(
            self_tok.get(dead),
            None,
            "removed dead knob {dead:?} must not reappear on the self token"
        );
    }
}

fn check_no_duplicate_token_ids(marking: &TaskMarking) {
    let mut seen = HashSet::new();
    for token in marking.tokens() {
        let id = token.id();
        assert!(seen.insert(id.to_string()), "Duplicate token ID: {}", id);
    }
}

fn check_a_double_token_id_is_refused(marking: &TaskMarking) {
    let mut changed = marking.clone();
    for token in marking.tokens() {
        let refusal = changed
            .create_token(token.id().to_string(), "other".to_string(), BTreeMap::new())
            .expect_err("a token id that the marking holds must be refused");
        assert!(
            refusal.contains(&format!("'{}'", token.id())),
            "refusal of token id {:?}: {refusal}",
            token.id()
        );
    }
    assert_eq!(&changed, marking, "a refused token changed the marking");
}

fn check_no_duplicate_transition_ids(net: &TaskNet) {
    let mut seen = HashSet::new();
    for t in net.transitions() {
        let id = t.id();
        assert!(
            seen.insert(id.to_string()),
            "Duplicate transition ID: {}",
            id
        );
    }
}

fn check_active_task_transition_bijection(ref_state: &PetriRefState, net: &TaskNet) {
    let active_ids: BTreeSet<String> = ref_state
        .active_block_ids()
        .iter()
        .map(|id| sut_id(id))
        .collect();
    let transition_ids: BTreeSet<String> = net
        .transitions()
        .filter(|t| !t.id().ends_with("_delegate"))
        .map(|t| t.id().to_string())
        .collect();

    assert_eq!(
        active_ids,
        transition_ids,
        "Active tasks and non-delegate transitions must be in bijection.\nActive only: \
         {:?}\nTransitions only: {:?}",
        active_ids.difference(&transition_ids).collect::<Vec<_>>(),
        transition_ids.difference(&active_ids).collect::<Vec<_>>(),
    );
}

fn check_completed_tasks(ref_state: &PetriRefState, net: &TaskNet, marking: &TaskMarking) {
    for id in ref_state.completed_block_ids() {
        // No transition for completed tasks
        assert!(
            net.transition(&sut_id(&id)).is_none(),
            "Completed task {} should not have a transition",
            id
        );

        // Completion token must exist
        let completion_id = format!("completed_{}", rhai_ident_fragment(&sut_id(&id)));
        assert!(
            marking.token(&completion_id).is_some(),
            "Completed task {} must have completion token {}",
            id,
            completion_id
        );
    }
}

fn check_transition_labels_clean(ref_state: &PetriRefState, net: &TaskNet) {
    for block in ref_state.blocks.values() {
        if block.is_completed() {
            continue;
        }
        let transition = net
            .transition(&sut_id(&block.id))
            .unwrap_or_else(|| panic!("Missing transition for active task {}", block.id));

        // The label should be the base_text (prefixes already stripped by
        // generator)
        let expected_label = block.base_text.lines().next().unwrap_or("");
        assert_eq!(
            transition.label, expected_label,
            "Transition {} label mismatch: got {:?}, expected {:?}",
            block.id, transition.label, expected_label
        );
    }
}

fn check_transition_durations(ref_state: &PetriRefState, net: &TaskNet) {
    for block in ref_state.blocks.values() {
        if block.is_completed() {
            continue;
        }
        let transition = net.transition(&sut_id(&block.id)).unwrap();
        let expected = ref_state.prototype().own_minutes(block);
        assert!(
            f64::from(transition.duration_minutes()) == expected,
            "Task {} duration: got {}, expected {}",
            block.id,
            transition.duration_minutes(),
            expected
        );
    }
}

/// Each step of a task has one arc for each different dependency.
fn check_dependency_arcs(ref_state: &PetriRefState, net: &TaskNet) {
    for block in ref_state.blocks.values().filter(|b| !b.is_completed()) {
        let task = sut_id(&block.id);
        let delegation = is_delegated(block).then(|| format!("{task}_delegate"));
        for step in std::iter::once(task).chain(delegation) {
            let mut arcs: Vec<&str> = net
                .transition(&step)
                .unwrap()
                .inputs()
                .iter()
                .filter(|i| i.token_type == "completion")
                .map(|i| match i.precond.get("source_task") {
                    Some(holon_engine::PrecondSpec::Exact(id)) => id.as_str(),
                    other => panic!("dependency arc of {step} has precond {other:?}"),
                })
                .collect();
            arcs.sort();
            let demanded = ref_state.dependencies(block);
            assert_eq!(
                arcs,
                demanded.iter().map(String::as_str).collect::<Vec<_>>(),
                "dependency arcs of step {step} (left), its dependencies (right)"
            );
        }
    }
}

fn link_token_type(target: &str) -> &'static str {
    if target.starts_with("People/") {
        "person"
    } else {
        "document"
    }
}

/// One token for each target in the vault, and in each task one borrowed arc
/// for each of its targets, in the order of the text.
fn check_wiki_links(ref_state: &PetriRefState, net: &TaskNet, marking: &TaskMarking) {
    let mut targets = BTreeSet::new();
    for block in ref_state.blocks.values().filter(|b| !b.is_completed()) {
        let of_task = block.link_targets();
        let arcs: Vec<(String, String, bool)> = net
            .transition(&sut_id(&block.id))
            .unwrap()
            .inputs()
            .iter()
            .filter(|i| i.bind.starts_with("link_"))
            .map(|i| (i.bind.clone(), i.token_type.clone(), i.consume))
            .collect();
        let demanded: Vec<(String, String, bool)> = of_task
            .iter()
            .enumerate()
            .map(|(i, target)| {
                let token_type = link_token_type(target).to_string();
                (format!("link_{i}"), token_type, false)
            })
            .collect();
        assert_eq!(arcs, demanded, "link arcs of task {}", block.id);
        targets.extend(of_task);
    }
    let tokens: BTreeMap<&str, &str> = marking
        .tokens()
        .filter_map(|t| Some((t.id().strip_prefix("link:")?, t.token_type())))
        .collect();
    let demanded: BTreeMap<&str, &str> = targets
        .into_iter()
        .map(|target| (target, link_token_type(target)))
        .collect();
    assert_eq!(tokens, demanded, "link tokens");
}

fn check_binds_are_unique(net: &TaskNet) {
    for transition in net.transitions() {
        let mut seen = BTreeSet::new();
        for input in transition.inputs() {
            assert!(
                seen.insert(&input.bind),
                "transition {} has two arcs with the bind {}",
                transition.id(),
                input.bind
            );
        }
    }
}

fn check_delegation(ref_state: &PetriRefState, net: &TaskNet, marking: &TaskMarking) {
    for block in ref_state.blocks.values() {
        if block.is_completed() {
            continue;
        }
        if let Executor::Delegated { ref person } = block.executor {
            // Delegate person token must exist
            let person_token_id = format!("person_{person}");
            assert!(
                marking.token(&person_token_id).is_some(),
                "Delegated task {} requires person token {}",
                block.id,
                person_token_id
            );

            // Delegate sub-transition must exist
            let delegate_id = format!("{}_delegate", sut_id(&block.id));
            let delegate = net.transition(&delegate_id).unwrap_or_else(|| {
                panic!(
                    "Delegated task {} must have delegate transition {delegate_id}",
                    block.id
                )
            });
            assert_eq!(
                f64::from(delegate.duration_minutes()),
                ref_state.prototype().delegate_minutes(block),
                "duration of the delegate transition {delegate_id}"
            );

            // Main transition must have waiting arc
            let main_t = net.transition(&sut_id(&block.id)).unwrap();
            let has_waiting_arc = main_t.inputs().iter().any(|i| i.token_type == "waiting");
            assert!(
                has_waiting_arc,
                "Delegated task {} main transition must have waiting input arc",
                block.id
            );
        }
    }
}

fn check_question_knowledge(ref_state: &PetriRefState, net: &TaskNet) {
    for block in ref_state.blocks.values() {
        if block.is_completed() {
            continue;
        }
        if block.is_question {
            let transition = net.transition(&sut_id(&block.id)).unwrap();
            let has_knowledge = transition
                .creates()
                .iter()
                .any(|c| c.token_type == "knowledge");
            assert!(
                has_knowledge,
                "Question task {} must create a knowledge token",
                block.id
            );
        }
    }
}

/// Every non-consumed input arc must have a matching output arc (token flows
/// back). This is a fundamental Petri net structural invariant: tokens borrowed
/// by a transition are returned when it fires.
fn check_output_arcs(net: &TaskNet) {
    for t in net.transitions() {
        let output_froms: HashSet<&str> = t.outputs().iter().map(|o| o.from.as_str()).collect();
        for input in t.inputs() {
            if !input.consume {
                assert!(
                    output_froms.contains(input.bind.as_str()),
                    "Transition {}: non-consumed input '{}' has no matching output arc. Outputs: \
                     {:?}",
                    t.id(),
                    input.bind,
                    output_froms,
                );
            }
        }
    }
}

/// Verify net constraints are satisfiable and discount_rate is non-negative.
fn check_net_constraints(net: &TaskNet) {
    assert!(
        net.constraints().is_empty(),
        "TaskNet should have no constraints, got: {:?}",
        net.constraints()
    );
    assert!(
        net.discount_rate() >= 0.0,
        "discount_rate must be non-negative, got: {}",
        net.discount_rate()
    );
}

// ---------------------------------------------------------------------------
// Semantic PN invariants — exercise engine behavior end-to-end
// ---------------------------------------------------------------------------

/// Fire the specified transition and verify the resulting marking.
/// The transition_id is chosen by the PBT generator from the enabled set.
fn check_fire_invariants(
    ref_state: &PetriRefState,
    net: &TaskNet,
    marking: &TaskMarking,
    transition_id: &str,
) {
    let engine = Engine::new();
    let enabled = engine
        .enabled(net, marking)
        .expect("petri nets use only exact-match preconds; enablement cannot fail");
    let binding = enabled
        .iter()
        .find(|b| b.transition_id == transition_id)
        .unwrap_or_else(|| {
            panic!(
                "Generator chose transition '{transition_id}' but it is not enabled. Enabled: {:?}",
                enabled.iter().map(|b| &b.transition_id).collect::<Vec<_>>()
            )
        });
    let transition = net.transition(transition_id).unwrap();
    let pre_marking = marking.clone();
    let mut post_marking = marking.clone();
    engine
        .fire(net, &mut post_marking, binding, 0)
        .unwrap_or_else(|e| panic!("fire failed for {}: {e}", binding.transition_id));

    // a) Completion token created for the fired transition
    let completion_id = format!("completed_{}", rhai_ident_fragment(&binding.transition_id));
    assert!(
        post_marking.token(&completion_id).is_some(),
        "Firing {} must create completion token {}",
        binding.transition_id,
        completion_id
    );

    // b) If question task: knowledge token created
    if let Some(block) = ref_state
        .blocks
        .values()
        .find(|b| sut_id(&b.id) == binding.transition_id)
        && block.is_question
    {
        let knowledge_id = format!("knowledge_{}", rhai_ident_fragment(&binding.transition_id));
        assert!(
            post_marking.token(&knowledge_id).is_some(),
            "Question task {} must create knowledge token after firing",
            binding.transition_id
        );
    }

    // c) Consumed tokens (consume: true arcs) are gone
    for input in transition.inputs() {
        if input.consume
            && let Some(token_id) = binding.token_bindings.get(&input.bind)
        {
            assert!(
                post_marking.token(token_id).is_none(),
                "Consumed token {} should be removed after firing {}",
                token_id,
                binding.transition_id
            );
        }
    }

    // d) Non-consumed tokens still exist
    for input in transition.inputs() {
        if !input.consume
            && let Some(token_id) = binding.token_bindings.get(&input.bind)
        {
            assert!(
                post_marking.token(token_id).is_some(),
                "Non-consumed token {} should still exist after firing {}",
                token_id,
                binding.transition_id
            );
        }
    }

    // e) Clock advanced by exactly duration_minutes
    let expected_clock =
        pre_marking.clock() + chrono::Duration::minutes(transition.duration_minutes().into());
    assert_eq!(
        post_marking.clock(),
        expected_clock,
        "Clock must advance by {} minutes after firing {}",
        transition.duration_minutes(),
        binding.transition_id
    );
}

/// Verify that when two enabled tasks differ only in priority (no deadlines),
/// the higher-priority task ranks higher.
fn check_ranking_reflects_priority(
    ref_state: &PetriRefState,
    net: &TaskNet,
    marking: &TaskMarking,
) {
    let engine = Engine::new();
    let enabled = engine
        .enabled(net, marking)
        .expect("petri nets use only exact-match preconds; enablement cannot fail");
    let ranked = engine
        .rank(net, marking, &enabled)
        .expect("petri net ranking should not fail for materialized nets");

    let ranked_order: Vec<&str> = ranked
        .iter()
        .map(|r| r.binding.transition_id.as_str())
        .collect();

    for i in 0..ranked_order.len() {
        for j in (i + 1)..ranked_order.len() {
            let id_a = ranked_order[i];
            let id_b = ranked_order[j];
            let block_a = ref_state.blocks.values().find(|b| sut_id(&b.id) == id_a);
            let block_b = ref_state.blocks.values().find(|b| sut_id(&b.id) == id_b);
            if let (Some(a), Some(b)) = (block_a, block_b) {
                // Only compare when neither has a deadline (deadlines affect
                // urgency)
                if a.deadline.is_none() && b.deadline.is_none() {
                    let pa = a.priority.map(|p| p.rank()).unwrap_or(0);
                    let pb = b.priority.map(|p| p.rank()).unwrap_or(0);
                    if pb > pa {
                        // b has higher priority but ranks lower — that's wrong
                        assert!(
                            ranked[i].delta_per_minute >= ranked[j].delta_per_minute,
                            "Task {} (priority {}) ranks above {} (priority {}) but has lower \
                             priority. delta_per_min: {} vs {}",
                            id_a,
                            pa,
                            id_b,
                            pb,
                            ranked[i].delta_per_minute,
                            ranked[j].delta_per_minute,
                        );
                    }
                }
            }
        }
    }
}

/// The objective has one term for each active task, and no other.
fn check_objective_references_all_tasks(ref_state: &PetriRefState, net: &TaskNet) {
    let mut tokens: Vec<&str> = net
        .objective_terms
        .iter()
        .map(|term| match term {
            ObjectiveTerm::Token { token, .. } => token.as_str(),
            ObjectiveTerm::Formula(formula) => panic!("a formula: {}", formula.source),
        })
        .collect();
    tokens.sort_unstable();
    let mut demanded: Vec<String> = ref_state
        .active_block_ids()
        .iter()
        .map(|id| format!("completed_{}", rhai_ident_fragment(&sut_id(id))))
        .collect();
    demanded.sort_unstable();
    assert_eq!(tokens, demanded, "tokens that the objective reads");
}

fn check_rank_tasks_e2e(ref_state: &PetriRefState, result: &RankResult) {
    let in_progress = ref_state.blocks.values().filter(|b| b.is_in_progress());
    assert_eq!(
        result.mental_slots.occupied,
        in_progress.count(),
        "occupied mental slots (left), tasks in progress (right)"
    );

    // mental_slots.capacity matches self descriptor
    let expected_cap = ref_state.effective_self().mental_slots_capacity as usize;
    assert_eq!(
        result.mental_slots.capacity, expected_cap,
        "mental_slots.capacity must match self descriptor"
    );

    // Every ranked task carries a REAL active block id — never a delegate
    // sub-transition id (those are engine-internal identity only).
    let active_ids: BTreeSet<String> = ref_state
        .active_block_ids()
        .iter()
        .map(|id| sut_id(id))
        .collect();
    for rt in &result.ranked {
        assert!(
            active_ids.contains(&rt.block_id),
            "Ranked task {} must correspond to an active task",
            rt.block_id
        );
        assert_eq!(
            rt.delta_per_minute,
            rt.delta_obj / rt.duration_minutes,
            "score of '{}' ({} min) is not delta / duration",
            rt.label,
            rt.duration_minutes
        );
        let block = ref_state.block_of(&rt.block_id);
        let minutes = if is_delegated(block) {
            ref_state.prototype().delegate_minutes(block)
        } else {
            ref_state.prototype().own_minutes(block)
        };
        assert_eq!(rt.duration_minutes, minutes, "minutes of '{}'", rt.label);
        // `rank_tasks` takes the day of the machine, `worth` that of `now()`.
        if block.deadline.is_none() && !is_delegated(block) {
            check_worth(ref_state, block, rt.delta_obj);
        }
    }

    // Ranked tasks sorted by delta_per_minute descending
    for pair in result.ranked.windows(2) {
        assert!(
            pair[0].delta_per_minute >= pair[1].delta_per_minute,
            "rank_tasks result not sorted: {} ({}) before {} ({})",
            pair[0].block_id,
            pair[0].delta_per_minute,
            pair[1].block_id,
            pair[1].delta_per_minute,
        );
    }
}

/// Canary ordering invariant: canary_zzz (priority 3) must always rank above
/// canary_aaa (no priority). If the weight pipeline is broken
/// (resolve_prototype, build_context_props, etc. return empty), both get
/// fallback weight 1.0 and position tiebreak favors canary_aaa (position 0) →
/// ordering violated → CAUGHT.
fn check_canary_ordering(net: &TaskNet, marking: &TaskMarking) {
    let engine = Engine::new();
    let enabled = engine
        .enabled(net, marking)
        .expect("petri nets use only exact-match preconds; enablement cannot fail");
    let ranked = engine
        .rank(net, marking, &enabled)
        .expect("petri net ranking should not fail for materialized nets");

    let ranked_ids: Vec<&str> = ranked
        .iter()
        .map(|r| r.binding.transition_id.as_str())
        .collect();

    let high_pos = ranked_ids.iter().position(|id| *id == sut_id("canary_zzz"));
    let low_pos = ranked_ids.iter().position(|id| *id == sut_id("canary_aaa"));

    if let (Some(h), Some(l)) = (high_pos, low_pos) {
        assert!(
            h < l,
            "Canary ordering violated: canary_zzz (priority 3) at position {h}, canary_aaa (no \
             priority) at position {l}. canary_zzz must rank before canary_aaa. Ranked order: \
             {ranked_ids:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// System under test
// ---------------------------------------------------------------------------

struct PetriSUT {
    blocks: Vec<Block>,
    followed: FollowedWaiting,
}

/// The waiting tasks as a session sees them that hears of one changed block
/// after the other.
#[derive(Default)]
struct FollowedWaiting {
    graph: WaitGraph<usize>,
    ids: BTreeSet<String>,
    waiting: BTreeMap<String, Vec<OpenTarget>>,
}

impl FollowedWaiting {
    fn follow(&mut self, ref_state: &PetriRefState, blocks: &[Block]) {
        let nodes: BTreeMap<String, WaitNode<usize>> = blocks
            .iter()
            .map(|block| {
                let id = block.id.to_string();
                let task = ref_state.blocks.values().find(|b| sut_id(&b.id) == id);
                let mut beside = ref_state.beside.iter();
                let order = task.map(|b| b.position).or_else(|| {
                    beside
                        .find(|(other, _)| sut_id(other) == id)
                        .map(|(_, b)| b.position)
                });
                let order = order.unwrap_or(0);
                (id, WaitNode::of(block, order).unwrap())
            })
            .collect();
        let ids: BTreeSet<String> = nodes.keys().cloned().collect();
        for id in self.ids.difference(&ids).cloned().collect::<Vec<_>>() {
            self.change(&id, None);
        }
        let mut fresh = WaitGraph::default();
        for (id, node) in nodes {
            fresh.set(&id, Some(node.clone()));
            self.change(&id, Some(node));
        }
        self.ids = ids;
        assert_eq!(self.waiting, fresh.waiting(), "followed (left), fresh");
    }

    fn change(&mut self, id: &str, node: Option<WaitNode<usize>>) {
        let what = format!("{id} is now {node:?}");
        for (task, open_targets) in self.graph.change(id, node) {
            if open_targets.is_empty() {
                self.waiting.remove(&task);
            } else {
                self.waiting.insert(task, open_targets);
            }
        }
        assert_eq!(self.waiting, self.graph.waiting(), "{what}");
    }
}

impl PetriSUT {
    fn rebuild_blocks(ref_state: &PetriRefState) -> Vec<Block> {
        let mut blocks: Vec<&RefBlock> = ref_state.blocks.values().collect();
        blocks.sort_by_key(|b| b.position);
        let mut requires = parsed_requires(&blocks);
        let mut placed: Vec<(usize, Block)> = blocks
            .into_iter()
            .map(|rb| {
                let mut block = Block::new_text(
                    EntityUri::from_raw(&rb.id),
                    EntityUri::from_raw(&rb.parent_id),
                    &rb.content,
                );
                let (keyword, category) = rb.task_state;
                block.set_property("task_state", HValue::String(keyword.to_string()));
                if let Some(category) = category {
                    block.set_property("task_state_category", HValue::String(category.to_string()));
                }
                if let Some(p) = rb.priority {
                    block.set_property("priority", HValue::Integer(p.rank() as i64));
                }
                if let Some(ref d) = rb.deadline {
                    block.set_property("deadline", HValue::String(d.clone()));
                }
                if let Some(dur) = rb.duration_minutes {
                    block.set_property("duration", HValue::Integer(dur));
                }
                if !rb.requires.targets.is_empty() {
                    block.requires = requires.remove(&block.id).expect("its drawer was parsed");
                    if rb.requires.doubled_by_the_view {
                        block.requires.extend_from_within(..);
                    }
                }
                (rb.position, block)
            })
            .collect();

        placed.extend(ref_state.beside.iter().map(|(id, beside)| {
            let parent = EntityUri::from_raw(&beside.parent_id);
            let mut block = Block::new_text(EntityUri::from_raw(id), parent, "Which store");
            if beside.is_question {
                block.set_property("task_state", HValue::String("?".to_string()));
            }
            (beside.position, block)
        }));
        placed.sort_by_key(|(position, _)| *position);
        let mut result: Vec<Block> = placed.into_iter().map(|(_, block)| block).collect();

        // Add self block if present
        if let Some(ref sb) = ref_state.self_block {
            let mut self_block = Block::new_text(
                EntityUri::block("__self__"),
                EntityUri::block("__meta__"),
                "Self",
            );
            self_block.set_property("is_self", HValue::Boolean(true));
            self_block.set_property(
                "mental_slots_capacity",
                HValue::Integer(sb.mental_slots_capacity),
            );
            result.push(self_block);
        }

        result.extend(ref_state.prototype_block.as_ref().map(|p| p.block()));

        result
    }
}

impl StateMachineTest for PetriSUT {
    type SystemUnderTest = Self;
    type Reference = PetriRefState;

    fn init_test(ref_state: &<Self::Reference as ReferenceStateMachine>::State) -> Self {
        let blocks = Self::rebuild_blocks(ref_state);
        let mut followed = FollowedWaiting::default();
        followed.follow(ref_state, &blocks);
        Self { blocks, followed }
    }

    fn apply(
        mut state: Self,
        ref_state: &<Self::Reference as ReferenceStateMachine>::State,
        transition: <Self::Reference as ReferenceStateMachine>::Transition,
    ) -> Self {
        state.blocks = Self::rebuild_blocks(ref_state);
        state.followed.follow(ref_state, &state.blocks);

        let (net, marking) = check_vault(ref_state);

        // On FireTransition, exercise the engine end-to-end
        if let PetriTransition::FireTransition { ref transition_id } = transition {
            check_engine_invariants(&net, &marking);
            check_fire_invariants(ref_state, &net, &marking, transition_id);
            check_ranking_reflects_priority(ref_state, &net, &marking);
            check_objective_references_all_tasks(ref_state, &net);
            check_canary_ordering(&net, &marking);
        }

        state
    }
}

fn link(target: &str) -> Link {
    Link {
        kind: "fixed",
        target: target.to_string(),
        with_display_text: false,
    }
}

/// A task `id` with the state TODO and nothing else.
fn open_task(id: &str, executor: Executor, is_question: bool, links: &[Link]) -> RefBlock {
    let base_text = format_base_with_links(0, links);
    RefBlock {
        id: id.to_string(),
        parent_id: "parent_0".to_string(),
        content: serialize_content(false, &executor, is_question, &base_text),
        base_text,
        has_sequential_dep: false,
        executor,
        is_question,
        wiki_links: links.to_vec(),
        task_state: TODO,
        priority: None,
        deadline: None,
        duration_minutes: None,
        requires: Requires::default(),
        position: 0,
    }
}

fn own_task(id: &str, links: &[Link]) -> RefBlock {
    open_task(id, Executor::SelfExec, false, links)
}

fn delegated_task(id: &str, person: &str, links: &[Link]) -> RefBlock {
    let person = person.to_string();
    open_task(id, Executor::Delegated { person }, false, links)
}

fn after(ids: &[&str], task: RefBlock) -> RefBlock {
    RefBlock {
        requires: Requires {
            targets: ids.iter().map(|id| id.to_string()).collect(),
            ..Requires::default()
        },
        ..task
    }
}

fn in_state(task_state: StoredState, task: RefBlock) -> RefBlock {
    RefBlock { task_state, ..task }
}

fn done(task: RefBlock) -> RefBlock {
    in_state(DONE, task)
}

/// `task` with the `>` that makes it wait for its previous sibling.
fn next(task: RefBlock) -> RefBlock {
    RefBlock {
        has_sequential_dep: true,
        content: serialize_content(true, &task.executor, task.is_question, &task.base_text),
        ..task
    }
}

fn under(parent: &str, task: RefBlock) -> RefBlock {
    RefBlock {
        parent_id: parent.to_string(),
        ..task
    }
}

/// `(name, tasks, ids of the tasks that must be ranked)`.
fn fixed_vaults() -> Vec<(String, Vec<RefBlock>, Vec<&'static str>)> {
    let fixed = |name: &str, tasks, ranked| (name.to_string(), tasks, ranked);
    let displayed = Link {
        with_display_text: true,
        ..link("X")
    };
    let mut vaults = vec![
        fixed(
            "own task links its completion token",
            vec![own_task("a", &[link("completed_block_a")])],
            vec!["a"],
        ),
        fixed(
            "delegated task links its waiting token",
            vec![delegated_task("b", "Kat", &[link("waiting_for_block_b")])],
            vec!["b"],
        ),
        fixed(
            "question links its knowledge token",
            vec![open_task(
                "c",
                Executor::SelfExec,
                true,
                &[link("knowledge_block_c")],
            )],
            vec!["c"],
        ),
        fixed("link self", vec![own_task("a", &[link("self")])], vec!["a"]),
        fixed(
            "link person_Kat beside a task delegated to Kat",
            vec![
                own_task("a", &[link("person_Kat")]),
                delegated_task("b", "Kat", &[]),
            ],
            vec!["a", "b"],
        ),
        fixed(
            "link dep_0 with an open dependency",
            vec![
                own_task("a", &[]),
                after(&["a"], own_task("b", &[link("dep_0")])),
            ],
            vec!["a"],
        ),
        fixed(
            "link dep_0 with a done dependency",
            vec![
                done(own_task("a", &[])),
                after(&["a"], own_task("b", &[link("dep_0")])),
            ],
            vec!["b"],
        ),
        fixed(
            "the same link twice",
            vec![own_task("a", &[link("X"), link("X")])],
            vec!["a"],
        ),
        fixed(
            "the same link twice, once with a display text",
            vec![own_task("a", &[link("X"), displayed])],
            vec!["a"],
        ),
        fixed(
            "two spellings with one bind",
            vec![own_task("a", &[link("Doc A"), link("Doc/A")])],
            vec!["a"],
        ),
        fixed(
            "one link in two tasks",
            vec![own_task("a", &[link("X")]), own_task("b", &[link("X")])],
            vec!["a", "b"],
        ),
        fixed("no link", vec![own_task("a", &[])], vec!["a"]),
        fixed("empty link", vec![own_task("a", &[link("")])], vec!["a"]),
        fixed(
            "one done dependency named twice",
            vec![
                done(own_task("a", &[])),
                after(&["a", "a"], own_task("b", &[])),
            ],
            vec!["b"],
        ),
        fixed(
            "one open dependency named twice",
            vec![own_task("a", &[]), after(&["a", "a"], own_task("b", &[]))],
            vec!["a"],
        ),
        fixed(
            "1500 done tasks before an open task",
            (0..1500)
                .map(|i| done(own_task(&format!("old_{i}"), &[])))
                .chain([own_task("a", &[])])
                .collect(),
            vec!["a"],
        ),
        fixed(
            "a done task between two open tasks",
            vec![
                own_task("a", &[]),
                done(own_task("b", &[])),
                own_task("c", &[]),
            ],
            vec!["a", "c"],
        ),
        fixed(
            "two parents",
            vec![
                under("parent_0", own_task("a", &[])),
                under("parent_1", own_task("b", &[])),
            ],
            vec!["a", "b"],
        ),
    ];
    vaults.extend(requirement_vaults());
    for task_state in TASK_STATES {
        let task = RefBlock {
            task_state,
            ..own_task("a", &[])
        };
        let ranked = if task.is_completed() {
            vec![]
        } else {
            vec!["a"]
        };
        vaults.push((format!("state {task_state:?}"), vec![task], ranked));
    }
    for deadline in DEADLINES {
        let task = RefBlock {
            deadline: Some(deadline.to_string()),
            ..own_task("a", &[])
        };
        vaults.push((format!("deadline {deadline}"), vec![task], vec!["a"]));
    }
    for kind in LINK_KINDS {
        let link = link(&link_target(kind, 0, "a"));
        let person = "M".to_string();
        let question = open_task(
            "a",
            Executor::Delegated { person },
            true,
            std::slice::from_ref(&link),
        );
        vaults.push((
            format!("own task, link kind {kind}"),
            vec![own_task("a", &[link])],
            vec!["a"],
        ));
        vaults.push((
            format!("delegated question, link kind {kind}"),
            vec![question],
            vec!["a"],
        ));
    }
    vaults
}

/// The task that requires is `b`.
fn requirement_vaults() -> Vec<(String, Vec<RefBlock>, Vec<&'static str>)> {
    let own = |id| own_task(id, &[]);
    let delegated = |id| delegated_task(id, "Kat", &[]);
    let doubled_by_the_view = |mut task: RefBlock| {
        task.requires.doubled_by_the_view = true;
        task
    };
    let mut vaults = vec![
        (
            "the first of two targets is done",
            vec![done(own("a")), own("c"), after(&["a", "c"], own("b"))],
            vec!["c"],
        ),
        (
            "the second of two targets is done",
            vec![done(own("a")), own("c"), after(&["c", "a"], own("b"))],
            vec!["c"],
        ),
        (
            "both targets are done",
            vec![done(own("a")), done(own("c")), after(&["a", "c"], own("b"))],
            vec!["b"],
        ),
        (
            "a done target that the view doubles",
            vec![done(own("a")), doubled_by_the_view(after(&["a"], own("b")))],
            vec!["b"],
        ),
        (
            "an open target that the view doubles",
            vec![own("a"), doubled_by_the_view(after(&["a"], own("b")))],
            vec!["a"],
        ),
        (
            "the target does not exist",
            vec![own("a"), after(&[NOWHERE], own("b"))],
            vec!["a"],
        ),
        (
            "the target is a block without a task state",
            vec![own("a"), after(&[NOTE], own("b"))],
            vec!["a"],
        ),
        (
            "the target is an open question",
            vec![own("a"), after(&[OPEN_QUESTION], own("b"))],
            vec!["a"],
        ),
        (
            "a task requires itself",
            vec![own("a"), after(&["b"], own("b"))],
            vec!["a"],
        ),
        (
            "two tasks require each other",
            vec![own("a"), after(&["c"], own("b")), after(&["b"], own("c"))],
            vec!["a"],
        ),
        (
            "three tasks require each other in a circle",
            vec![
                own("a"),
                after(&["c"], own("b")),
                after(&["d"], own("c")),
                after(&["b"], own("d")),
            ],
            vec!["a"],
        ),
        (
            "a task requires its next sibling, which waits for it",
            vec![own("a"), after(&["c"], own("b")), next(own("c"))],
            vec!["a"],
        ),
        (
            "a task outside a circle waits for a member of it",
            vec![
                own("a"),
                after(&["c"], own("b")),
                after(&["b"], own("c")),
                after(&["c"], own("d")),
            ],
            vec!["a"],
        ),
        (
            "two circles share a task",
            vec![
                own("a"),
                after(&["c", "d"], own("b")),
                after(&["b"], own("c")),
                after(&["b"], own("d")),
            ],
            vec!["a"],
        ),
        (
            "a done task opens the circle",
            vec![after(&["c"], own("b")), done(after(&["b"], own("c")))],
            vec!["b"],
        ),
        (
            "one task waits for a missing block, a note and an open task",
            vec![own("a"), after(&[NOWHERE, NOTE, "a"], own("b"))],
            vec!["a"],
        ),
        (
            "the open previous sibling is also the target",
            vec![own("a"), next(after(&["a"], own("b")))],
            vec!["a"],
        ),
        (
            "the done previous sibling is also the target",
            vec![done(own("a")), next(after(&["a"], own("b")))],
            vec!["b"],
        ),
        (
            "a delegated task with an open target",
            vec![own("a"), after(&["a"], delegated("b"))],
            vec!["a"],
        ),
        (
            "a delegated task with a done target",
            vec![done(own("a")), after(&["a"], delegated("b"))],
            vec!["b"],
        ),
        (
            "a delegated task after an open sibling",
            vec![own("a"), next(delegated("b"))],
            vec!["a"],
        ),
        (
            "a delegated task after a done sibling",
            vec![done(own("a")), next(delegated("b"))],
            vec!["b"],
        ),
    ]
    .into_iter()
    .map(|(name, tasks, ranked)| (name.to_string(), tasks, ranked))
    .collect::<Vec<_>>();
    for key in REQUIRES_KEYS {
        for task_state in TASK_STATES {
            let target = in_state(task_state, own("a"));
            let ranked = if target.is_completed() { "b" } else { "a" };
            let mut task = after(&["a"], own("b"));
            task.requires.key = key;
            vaults.push((
                format!("{key} names a target in the state {task_state:?}"),
                vec![target, task],
                vec![ranked],
            ));
        }
    }
    vaults
}

fn vault_of(tasks: &[RefBlock]) -> PetriRefState {
    with_tasks(PetriRefState::with_canaries(), tasks)
}

fn without_canaries(tasks: &[RefBlock]) -> PetriRefState {
    let empty = PetriRefState {
        blocks: BTreeMap::new(),
        ..PetriRefState::with_canaries()
    };
    with_tasks(empty, tasks)
}

fn with_tasks(mut state: PetriRefState, tasks: &[RefBlock]) -> PetriRefState {
    for task in tasks {
        let position = state.counter;
        state.blocks.insert(
            task.id.clone(),
            RefBlock {
                position,
                ..task.clone()
            },
        );
        state.counter += 1;
    }
    state
}

fn check_fixed_vault(tasks: &[RefBlock], ranked: &[&str]) {
    let (net, marking) = check_vault(&vault_of(tasks));
    let enabled = Engine::new().enabled(&net, &marking).unwrap();
    let blocks: BTreeSet<&str> = enabled
        .iter()
        .map(|b| net.transition(&b.transition_id).unwrap())
        .map(|t| t.source_block_id.as_str())
        .collect();
    let demanded: Vec<String> = ranked
        .iter()
        .chain(&["canary_aaa", "canary_zzz"])
        .map(|id| sut_id(id))
        .collect();
    assert_eq!(blocks, demanded.iter().map(String::as_str).collect());
}

/// A vault with a drawn number of open tasks and up to 40 done ones between
/// them.
fn arb_vault(open: RangeInclusive<usize>) -> impl Strategy<Value = PetriRefState> {
    (open, 0usize..=40)
        .prop_flat_map(|(open, done)| {
            let is_open = [vec![true; open], vec![false; done]].concat();
            Just(is_open).prop_shuffle()
        })
        .prop_flat_map(|is_open| {
            let count = is_open.len();
            let tasks = is_open.into_iter().enumerate();
            tasks
                .map(|(i, is_open)| arb_task(i, is_open, count))
                .collect::<Vec<_>>()
        })
        .prop_map(|tasks| without_canaries(&tasks))
}

/// Task `i` of `count`; it can require each of them.
fn arb_task(i: usize, is_open: bool, count: usize) -> BoxedStrategy<RefBlock> {
    let states: Vec<StoredState> = TASK_STATES
        .into_iter()
        .filter(|state| in_state(*state, own_task("any", &[])).is_completed() != is_open)
        .collect();
    let target = prop_oneof![
        6 => (0..count).prop_map(|target| format!("blk-{target}")),
        1 => prop::sample::select(vec![NOTE.to_string(), NOWHERE.to_string()]),
    ];
    (
        0..3usize,
        structured_content_strategy(i, vec!["blk-0".to_string()]),
        prop::sample::select(states),
        gen_priority(),
        gen_deadline(),
        prop::option::of(1i64..240),
        prop_oneof![3 => Just(vec![]), 1 => prop::collection::vec(target, 1..=2)],
    )
        .prop_map(
            move |(list, content, task_state, priority, deadline, duration_minutes, targets)| {
                let (content, base_text, has_sequential_dep, executor, is_question, wiki_links) =
                    content;
                RefBlock {
                    id: format!("blk-{i}"),
                    parent_id: format!("parent_{list}"),
                    content,
                    base_text,
                    has_sequential_dep,
                    executor,
                    is_question,
                    wiki_links,
                    task_state,
                    priority,
                    deadline,
                    duration_minutes,
                    requires: Requires {
                        targets,
                        ..Requires::default()
                    },
                    position: 0,
                }
            },
        )
        .boxed()
}

/// `open` open tasks of all forms and one done task for every four of them.
/// Among them are waiting tasks with two links, and each link has its own page.
fn mixed_vault(open: usize) -> PetriRefState {
    let mut tasks = vec![];
    for i in 0..open {
        if i % 4 == 0 {
            tasks.push(done(own_task(&format!("done{i:05}"), &[])));
        }
        let id = format!("open{i:05}");
        let page = |n: usize| link(&format!("Page {i} {n}"));
        let links: Vec<Link> = (0..[0, 1, 0, 2][i % 4]).map(page).collect();
        let mut task = if i % 11 == 3 {
            delegated_task(&id, &format!("Person_{}", i % 50), &links)
        } else {
            own_task(&id, &links)
        };
        task.priority = [
            None,
            Some(Priority::A),
            Some(Priority::B),
            Some(Priority::C),
        ][i % 4];
        task.duration_minutes = [None, Some(15), Some(90)][i % 3];
        task.deadline = (i % 5 == 0).then(|| DEADLINES[i % DEADLINES.len()].to_string());
        task = under(&format!("list_{}", i % 7), task);
        match i % 9 {
            2 => task = after(&[&format!("done{:05}", i - i % 4)], task),
            4 => task = after(&[&format!("open{:05}", i - 1)], task),
            _ => {}
        }
        tasks.push(task);
    }
    without_canaries(&tasks)
}

/// `(block id, worth, minutes)` of each step.
type Ranking = Vec<(String, f64, f64)>;

/// The ranking of `state` from the worth, the duration and the state of each
/// task alone. The first step of a delegated task is the delegation, which has
/// no worth itself.
fn ranking_by_hand(state: &PetriRefState) -> Ranking {
    let ready: HashSet<&str> = state.ready_blocks().iter().map(|b| &*b.id).collect();
    let mut open: Vec<&RefBlock> = state
        .blocks
        .values()
        .filter(|b| !b.is_completed())
        .collect();
    open.sort_by_key(|b| b.position);
    let mut before_in_list: BTreeMap<&str, usize> = BTreeMap::new();
    let mut steps: Vec<(String, (String, f64, f64))> = vec![];
    for block in &open {
        let index = before_in_list.entry(&block.parent_id).or_default();
        let worth = state.worth_at(block, *index, open.len());
        *index += 1;
        if !ready.contains(&*block.id) {
            continue;
        }
        let id = sut_id(&block.id);
        steps.push(if is_delegated(block) {
            let minutes = state.prototype().delegate_minutes(block);
            (format!("{id}_delegate"), (id, 0.0, minutes))
        } else {
            let worth = format!("{worth:.6}").parse().unwrap();
            (
                id.clone(),
                (id, worth, state.prototype().own_minutes(block)),
            )
        });
    }
    steps.sort_by(|(id_a, a), (id_b, b)| {
        let score = |step: &(String, f64, f64)| step.1 / step.2;
        score(b).total_cmp(&score(a)).then_with(|| id_a.cmp(id_b))
    });
    steps.into_iter().map(|(_, step)| step).collect()
}

fn ranking_of(result: &RankResult) -> Ranking {
    let ranked = result.ranked.iter();
    ranked
        .map(|t| (t.block_id.clone(), t.delta_obj, t.duration_minutes))
        .collect()
}

fn assert_same_ranking(ranked: &Ranking, demanded: &Ranking) {
    let different = ranked.iter().zip(demanded).position(|(a, b)| a != b);
    if let Some(i) = different {
        panic!("step {i} is {:?}, demanded is {:?}", ranked[i], demanded[i]);
    }
    assert_eq!(ranked.len(), demanded.len(), "number of ranked tasks");
}

/// The ranking on the day of `now()`, and what `rank_tasks` gives for the same
/// vault without deadlines, because it takes the day of the machine.
fn check_ranking_by_hand(state: &PetriRefState) {
    let (net, marking) = materialize_state(state);
    let engine = Engine::new();
    let enabled = engine.enabled(&net, &marking).unwrap();
    let steps = engine.rank(&net, &marking, &enabled).unwrap();
    let minutes_and_block: BTreeMap<&str, (&str, f64)> = net
        .transitions
        .iter()
        .map(|t| (&*t.id, (&*t.source_block_id, t.duration.into())))
        .collect();
    let ranked = steps
        .iter()
        .map(|step| {
            let (block, minutes) = minutes_and_block[&*step.binding.transition_id];
            (block.to_string(), step.delta_obj, minutes)
        })
        .collect();
    assert_same_ranking(&ranked, &ranking_by_hand(state));

    let mut undated = state.clone();
    for block in undated.blocks.values_mut() {
        block.deadline = None;
    }
    let blocks = PetriSUT::rebuild_blocks(&undated);
    let start = Instant::now();
    let result = rank_tasks(&blocks).expect("a vault of any size is ranked");
    let time = start.elapsed();
    assert_same_ranking(&ranking_of(&result), &ranking_by_hand(&undated));
    println!(
        "{} tasks, {} of them ranked: {time:?}",
        undated.blocks.len(),
        result.ranked.len()
    );
}

/// The ranking by definition: one formula with a summand for each open task,
/// calculated before and after each step on a copy of the marking. Its engine
/// has no limit for the depth of a formula, so it answers for each size.
fn ranking_by_definition(net: &TaskNet, marking: &TaskMarking) -> Vec<(String, u64, u64)> {
    fn bind(
        evaluator: &RhaiEvaluator,
        marking: &TaskMarking,
        arcs: &[InputArc],
        binding: &mut Binding,
    ) -> bool {
        let Some((arc, rest)) = arcs.split_first() else {
            return true;
        };
        for token in marking.tokens() {
            let is_bound = binding.token_bindings.values().any(|id| id == token.id());
            let matches = evaluator.check_precond(token, arc, &binding.placeholders);
            if is_bound || matches.unwrap().is_none() {
                continue;
            }
            let id = token.id().to_string();
            binding.token_bindings.insert(arc.bind.clone(), id);
            if bind(evaluator, marking, rest, binding) {
                return true;
            }
            binding.token_bindings.remove(&arc.bind);
        }
        false
    }

    let summands: Vec<String> = net
        .transitions
        .iter()
        .filter(|t| t.id == t.source_block_id)
        .map(|t| {
            let AttrInit::Literal(NetValue::Float(weight)) = t.creates[0].attrs["task_weight"]
            else {
                panic!("{} has no weight", t.id)
            };
            format!(
                "(if is_def_var(\"completed_{frag}\") && completed_{frag}.source_task == {id:?} {{ \
                 {weight:.6} }} else {{ 0.0 }})",
                frag = rhai_ident_fragment(&t.id),
                id = t.id
            )
        })
        .collect();
    let mut unlimited = rhai::Engine::new();
    unlimited.set_max_expr_depths(0, 0);
    let formula = match &*summands.join(" + ") {
        "" => CompiledExpr::compile(&unlimited, "0.0"),
        joined => CompiledExpr::compile(&unlimited, joined),
    }
    .unwrap();
    let evaluator = RhaiEvaluator::new();
    let objective = |marking: &TaskMarking| {
        let mut scope = RhaiEvaluator::build_marking_scope(marking);
        evaluator.eval_compiled_expr(&formula, &mut scope).unwrap()
    };

    let before = objective(marking);
    let mut steps = vec![];
    for transition in &net.transitions {
        let mut binding = Binding {
            transition_id: transition.id.clone(),
            token_bindings: BTreeMap::new(),
            placeholders: BTreeMap::new(),
        };
        if !bind(&evaluator, marking, &transition.inputs, &mut binding) {
            continue;
        }
        let mut after = marking.clone();
        Engine::new().fire(net, &mut after, &binding, 0).unwrap();
        let delta = objective(&after) - before;
        steps.push((
            transition.id.clone(),
            delta,
            delta / f64::from(transition.duration),
        ));
    }
    steps.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap().then_with(|| a.0.cmp(&b.0)));
    steps
        .into_iter()
        .map(|(id, delta, score)| (id, delta.to_bits(), score.to_bits()))
        .collect()
}

fn check_ranking_by_definition(state: &PetriRefState) {
    let (net, marking) = materialize_state(state);
    assert_eq!(
        scores(&net, &marking),
        ranking_by_definition(&net, &marking),
        "ranking (left), ranking by definition (right)"
    );
}

#[test]
fn a_small_vault_is_ranked_as_by_definition() {
    for open in [0, 1, 57, 58, 59, 60] {
        println!("case: {open} open tasks");
        check_ranking_by_definition(&mixed_vault(open));
    }
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(state in arb_vault(0..=60))| check_ranking_by_definition(&state));
}

/// The sizes around the depth limit of a formula are fixed cases. The time of
/// `rank_tasks` is printed, not checked: it depends on the build and the
/// machine.
#[test]
fn a_vault_of_any_size_is_ranked_by_worth_and_duration() {
    let mut failed = vec![];
    for open in [1, 63, 64, 65, 100, 1_000, 10_000] {
        println!("case: {open} open tasks");
        let state = mixed_vault(open);
        if catch_unwind(AssertUnwindSafe(|| check_ranking_by_hand(&state))).is_err() {
            failed.push(open);
        }
    }
    assert!(failed.is_empty(), "sizes that fail: {failed:?}");
    let config = ProptestConfig {
        cases: 24,
        max_shrink_time: 30_000,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(state in arb_vault(61..=2_000))| check_ranking_by_hand(&state));
}

/// `(when it fails, formula of the weight)`: each fails for the tasks of
/// priority B only.
const BAD_FOR_PRIORITY_B: [(&str, &str); 3] = [
    (
        "the typed subset, no finite number",
        "=if priority == 2.0 { 1.0 / 0.0 } else { priority_weight * (1.0 + urgency_weight) + \
         position_weight }",
    ),
    (
        "Rhai, a name that is not there",
        "=let weight = priority_weight * (1.0 + urgency_weight) + position_weight; if priority == \
         2.0 { nothing } else { weight }",
    ),
    (
        "Rhai, no end",
        "=let weight = priority_weight * (1.0 + urgency_weight) + position_weight; while priority \
         == 2.0 {} weight",
    ),
];

/// A formula that fails for some tasks takes only these out of the ranking.
fn check_bad_formula(mut state: PetriRefState, formula: &str) {
    for block in state.blocks.values_mut() {
        block.deadline = None;
    }
    let mut prototype = BUILT_IN_PROTOTYPE.block();
    prototype.set_property("task_weight", HValue::String(formula.to_string()));
    let mut blocks = PetriSUT::rebuild_blocks(&state);
    blocks.push(prototype);
    let result = rank_tasks(&blocks).expect("the other tasks keep their rank");
    let mut demanded = ranking_by_hand(&state);
    let refused: BTreeSet<String> = state
        .blocks
        .values()
        .filter(|b| !b.is_completed() && b.priority == Some(Priority::B))
        .map(|b| sut_id(&b.id))
        .collect();
    demanded.retain(|(id, ..)| !refused.contains(id));
    assert_same_ranking(&ranking_of(&result), &demanded);
    assert_eq!(ids_of_refused(&result.refused), refused, "refused tasks");
}

/// A task that is refused twice is an error.
fn ids_of_refused(refused: &[RefusedTask]) -> BTreeSet<String> {
    let ids: BTreeSet<String> = refused.iter().map(|task| task.block_id.clone()).collect();
    assert_eq!(ids.len(), refused.len(), "a task is refused twice");
    ids
}

/// The terms calculated for each step: one for a task that gets done, none for
/// a delegation. So a step costs the same in a vault of any size.
#[test]
fn a_step_calculates_its_own_term_only() {
    for open in [1, 100, 10_000] {
        println!("case: {open} open tasks");
        let (net, marking) = materialize_state(&mixed_vault(open));
        let engine = Engine::new();
        let enabled = engine.enabled(&net, &marking).unwrap();
        let steps = engine.rank(&net, &marking, &enabled).unwrap();
        assert!(!steps.is_empty());
        for step in steps {
            let id = &step.binding.transition_id;
            let demanded = usize::from(!id.ends_with("_delegate"));
            assert_eq!(step.calculated_terms, demanded, "{id}");
        }
    }
}

thread_local! {
    static TYPES_READ: Cell<usize> = const { Cell::new(0) };
    static MOST_TYPES_READ: Cell<usize> = const { Cell::new(0) };
}

/// A token that counts how often its type is read: the search reads it one
/// time to sort the tokens and one time for each try. A search over the limit
/// stops there, because it could run for hours.
#[derive(Clone)]
struct CountedToken(TaskToken);

impl TokenState for CountedToken {
    fn id(&self) -> &str {
        self.0.id()
    }
    fn token_type(&self) -> &str {
        TYPES_READ.set(TYPES_READ.get() + 1);
        let limit = MOST_TYPES_READ.get();
        assert!(TYPES_READ.get() <= limit, "more than {limit} types read");
        self.0.token_type()
    }
    fn get(&self, attr: &str) -> Option<&NetValue> {
        self.0.get(attr)
    }
    fn attrs(&self) -> &BTreeMap<String, NetValue> {
        self.0.attrs()
    }
}

/// Only for the search, which changes nothing.
#[derive(Clone)]
struct CountedMarking(Vec<CountedToken>);

impl Marking for CountedMarking {
    type Token = CountedToken;

    fn clock(&self) -> DateTime<Utc> {
        now()
    }
    fn set_clock(&mut self, _: DateTime<Utc>) {
        unreachable!()
    }
    fn tokens(&self) -> Box<dyn Iterator<Item = &CountedToken> + '_> {
        Box::new(self.0.iter())
    }
    fn token(&self, id: &str) -> Option<&CountedToken> {
        self.0.iter().find(|t| t.id() == id)
    }
    fn set_attr(&mut self, _: &str, _: &str, _: NetValue) {
        unreachable!()
    }
    fn create_token(
        &mut self,
        _: String,
        _: String,
        _: BTreeMap<String, NetValue>,
    ) -> Result<(), String> {
        unreachable!()
    }
    fn remove_token(&mut self, _: &str) {
        unreachable!()
    }
}

/// Each step of the vault tries one token for each of its arcs, and a step that
/// is not ready tries none for an arc that takes any token.
fn check_tried_tokens(state: &PetriRefState) {
    let (net, marking) = materialize_state(state);
    let counted = CountedMarking(marking.tokens.iter().cloned().map(CountedToken).collect());
    let engine = Engine::new();
    for transition in &net.transitions {
        let one = TaskNet {
            transitions: vec![transition.clone()],
            objective_terms: vec![],
            refused: vec![],
        };
        let arcs = transition.inputs.len();
        TYPES_READ.set(0);
        MOST_TYPES_READ.set(counted.0.len() + arcs);
        let is_ready = !engine.enabled(&one, &counted).unwrap().is_empty();
        let tried = TYPES_READ.get() - counted.0.len();
        let take_any = transition.inputs.iter().filter(|a| a.precond.is_empty());
        let exact = arcs - take_any.count();
        assert!(
            is_ready || tried < exact,
            "{}: {tried} tokens tried, but one of the {exact} exact arcs has none",
            transition.id
        );
    }
}

/// One task that waits, with links to `links` pages, beside open tasks that
/// link to `pages` other ones.
fn blocked_among_pages(links: usize, pages: usize) -> PetriRefState {
    let mut tasks: Vec<RefBlock> = (0..pages)
        .map(|i| own_task(&format!("open{i:05}"), &[link(&format!("Page {i}"))]))
        .collect();
    let own_links: Vec<Link> = (0..links).map(|n| link(&format!("Own page {n}"))).collect();
    tasks.push(after(&["open00000"], own_task("waits", &own_links)));
    without_canaries(&tasks)
}

#[test]
fn a_task_that_waits_tries_no_token_for_its_links() {
    println!("case: 50 pages, 5 links");
    check_tried_tokens(&blocked_among_pages(5, 50));
    println!("case: tasks of each kind");
    check_tried_tokens(&mixed_vault(60));
    let config = ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(links in 0..=8usize, pages in 10..=1_000usize)| {
        check_tried_tokens(&blocked_among_pages(links, pages));
    });
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(state in arb_vault(0..=60))| check_tried_tokens(&state));
}

#[test]
fn a_formula_that_fails_for_some_tasks_keeps_the_rank_of_the_others() {
    for (name, formula) in BAD_FOR_PRIORITY_B {
        println!("case: {name}");
        check_bad_formula(mixed_vault(12), formula);
    }
    let config = ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    let without_end = BAD_FOR_PRIORITY_B.len() - 1;
    proptest!(config, |(state in arb_vault(0..=100), formula in 0..without_end)| {
        check_bad_formula(state, BAD_FOR_PRIORITY_B[formula].1);
    });
}

/// The kinds of input that an operation brings into the vault `before` it.
/// Requirements that the view doubles have their own kind only: they are not
/// what the org text says.
fn drawn_kinds(before: &PetriRefState, operation: &PetriTransition) -> Vec<&'static str> {
    if let PetriTransition::SetPrototype(prototype) = operation {
        let mut kinds = vec![];
        if let Minutes::Computed { by_priority, .. } = prototype.default_duration {
            kinds.push(COMPUTED_DEFAULT);
            if by_priority > 0.0 {
                kinds.push(DEFAULT_BY_PRIORITY);
            }
        }
        if let Some(Minutes::Computed { .. }) = prototype.delegate_duration {
            kinds.push(COMPUTED_DELEGATE);
        }
        return kinds;
    }
    let PetriTransition::CreateBlock {
        id,
        wiki_links,
        requires,
        task_state,
        ..
    } = operation
    else {
        return vec![];
    };
    let mut kinds: Vec<&str> = wiki_links.iter().map(|l| l.kind).collect();
    if *task_state == ("NOW", None) {
        kinds.push(NOW_TASK);
    }
    if let [first, second] = wiki_links.as_slice() {
        if first.target == second.target && !first.target.is_empty() {
            kinds.push(SAME_LINK);
        } else if first.target.replace(['/', ' '], "_") == second.target.replace(['/', ' '], "_") {
            kinds.push(TWO_SPELLINGS);
        }
    }
    let targets = &requires.targets;
    if targets.is_empty() {
        return kinds;
    }
    if requires.doubled_by_the_view {
        kinds.push(DOUBLED_BY_THE_VIEW);
        return kinds;
    }
    kinds.push(requires.key);
    kinds.extend(targets.iter().map(|target| before.target_kind(id, target)));
    match targets.iter().collect::<BTreeSet<_>>().len() {
        different if different < targets.len() => kinds.push(SAME_TARGET),
        2 => kinds.push(TWO_TARGETS),
        3 => kinds.push(THREE_TARGETS),
        _ => {}
    }
    kinds
}

const SAME_LINK: &str = "one link twice";
const TWO_SPELLINGS: &str = "two spellings of a link";
const TARGET_ITSELF: &str = "requires itself";
const TARGET_NOTE: &str = "requires a block that is no task";
const TARGET_QUESTION: &str = "requires an open question";
const TARGET_MISSING: &str = "requires a missing block";
const TARGET_DONE: &str = "requires a DONE task";
const TARGET_DONE_BY_ANOTHER_KEYWORD: &str = "requires a task with another done keyword";
const TARGET_OPEN: &str = "requires an open task";
const SAME_TARGET: &str = "one target twice";
const TWO_TARGETS: &str = "two different targets";
const THREE_TARGETS: &str = "three different targets";
const DOUBLED_BY_THE_VIEW: &str = "targets doubled by the view";
const WAITS_FOR_OPEN: &str = "waits for an open task";
const WAITS_FOR_MISSING: &str = "waits for a missing block";
const WAITS_FOR_NOTE: &str = "waits for a block without a state";
const WAITS_FOR_QUESTION_BEFORE: &str = "waits for the open question before it";
const NOTE_IS_SKIPPED: &str = "a note stands before the task";
const QUESTION_OPENS_CIRCLE: &str = "a question between opens the circle through the sibling";
const TARGET_BEFORE_GOES: &str = "the entry before the task goes, another one is behind it";
const QUESTION_ANSWERED: &str = "the question before the task is answered";
const CIRCLE_OF_ONE: &str = "waits for itself";
const CIRCLE_OF_TWO: &str = "circle of two tasks";
const CIRCLE_OF_MORE: &str = "circle of three or more tasks";
const CIRCLE_THROUGH_SIBLING: &str = "circle through the previous sibling";
const COMES_IN: &str = "comes in when its target is done";
const GOES_OUT: &str = "goes out when its target is open again";
const BLOCKED_BY_REQUIREMENT_ONLY: &str = "blocked by a requirement only";
const FREED_BY_REQUIREMENTS: &str = "each requirement is done";
const COMPUTED_DEFAULT: &str = "computed default duration";
const DEFAULT_BY_PRIORITY: &str = "default duration by priority";
const COMPUTED_DELEGATE: &str = "computed delegate duration";
const NOW_TASK: &str = "NOW task";

#[test]
fn each_fixed_vault_ranks_its_ready_tasks() {
    let failed: Vec<String> = fixed_vaults()
        .into_iter()
        .filter(|(name, tasks, ranked)| {
            println!("case: {name}");
            catch_unwind(AssertUnwindSafe(|| check_fixed_vault(tasks, ranked))).is_err()
        })
        .map(|(name, ..)| name)
        .collect();
    assert!(
        failed.is_empty(),
        "fixed cases that fail:\n{}",
        failed.join("\n")
    );
}

#[test]
fn an_empty_vault_has_an_empty_ranking() {
    let result = rank_tasks(&[]).unwrap();
    assert!(result.ranked.is_empty());
    assert_eq!(result.mental_slots.occupied, 0);
}

/// Each form of the two durations with each form of task: a list, because the
/// drawn vaults seldom join a given pair.
#[test]
fn each_fixed_prototype_gives_its_durations() {
    let computed = |base, by_priority| Minutes::Computed { base, by_priority };
    let forms = [
        Minutes::Literal(30.0),
        computed(90.0, 0.0),
        computed(20.0, 10.0),
    ];
    let priority = |priority, task| RefBlock {
        priority: Some(priority),
        ..task
    };
    let mut state = vault_of(&[
        own_task("no_duration", &[]),
        RefBlock {
            duration_minutes: Some(15),
            ..own_task("own_duration", &[])
        },
        priority(Priority::B, own_task("with_priority", &[])),
        priority(Priority::C, delegated_task("delegated", "Kat", &[])),
    ]);
    let mut failed = vec![];
    for default_duration in forms {
        for delegate_duration in forms.map(Some).into_iter().chain([None]) {
            let case = format!("default {default_duration:?}, delegate {delegate_duration:?}");
            println!("case: {case}");
            state.prototype_block = Some(RefPrototypeBlock {
                default_duration,
                delegate_duration,
                ..BUILT_IN_PROTOTYPE
            });
            if catch_unwind(AssertUnwindSafe(|| check_vault(&state))).is_err() {
                failed.push(case);
            }
        }
    }
    assert!(failed.is_empty(), "failed cases:\n{}", failed.join("\n"));
}

/// The whole matrix instead of drawn cases: the formula in the typed subset or
/// in Rhai, with or without the check, and which tasks have a deadline.
#[test]
fn a_formula_without_a_check_needs_a_deadline_on_each_task() {
    let formulas = [
        ("=1.0 / days_to_deadline", false, false),
        (
            "=if has_deadline == 1.0 { 1.0 / days_to_deadline } else { 0.0 }",
            false,
            true,
        ),
        ("=let days = days_to_deadline; 1.0 / days", true, false),
        (
            "=if has_deadline == 1.0 { let days = days_to_deadline; 1.0 / days } else { 0.0 }",
            true,
            true,
        ),
    ];
    let mut failed = vec![];
    for (formula, in_rhai, checked) in formulas {
        let parsed = PrototypeValue::parse(&rhai::Engine::new(), formula).unwrap();
        let is_script = matches!(parsed, PrototypeValue::Computed(Computation::Script(_)));
        assert_eq!(is_script, in_rhai, "{formula}");
        for with_deadline in [
            vec![],
            vec!["canary_aaa"],
            vec!["canary_zzz"],
            vec!["canary_aaa", "canary_zzz"],
        ] {
            println!("case: {formula}, deadline on {with_deadline:?}");
            let mut state = PetriRefState::with_canaries();
            for id in &with_deadline {
                state.blocks.get_mut(*id).unwrap().deadline = Some("<2020-01-01 Wed>".to_string());
            }
            let mut prototype = BUILT_IN_PROTOTYPE.block();
            prototype.set_property("urgency_weight", HValue::String(formula.to_string()));
            let mut blocks = PetriSUT::rebuild_blocks(&state);
            blocks.push(prototype);
            let refused = rank_tasks(&blocks).unwrap().refused;
            println!("refused: {refused:?}");
            let demanded: BTreeSet<String> = ["canary_aaa", "canary_zzz"]
                .into_iter()
                .filter(|id| !checked && !with_deadline.contains(id))
                .map(sut_id)
                .collect();
            let names_the_cause = refused.iter().all(|task| {
                let cause = task.error.split("expr:").next().unwrap();
                cause.contains("days_to_deadline")
            });
            if ids_of_refused(&refused) != demanded || !names_the_cause {
                failed.push(format!(
                    "{formula}, deadline on {with_deadline:?}: {refused:?}"
                ));
            }
        }
    }
    assert!(failed.is_empty(), "failed cases:\n{}", failed.join("\n"));
}

#[test]
fn petri_e2e_pbt_first_half() {
    check_half_of_the_drawn_vaults();
}

#[test]
fn petri_e2e_pbt_second_half() {
    check_half_of_the_drawn_vaults();
}

fn create(task: RefBlock) -> PetriTransition {
    PetriTransition::CreateBlock {
        id: task.id,
        parent_id: task.parent_id,
        content: task.content,
        base_text: task.base_text,
        has_sequential_dep: task.has_sequential_dep,
        executor: task.executor,
        is_question: task.is_question,
        wiki_links: task.wiki_links,
        task_state: task.task_state,
        priority: task.priority,
        deadline: task.deadline,
        duration: task.duration_minutes,
        requires: task.requires,
    }
}

/// `(kinds, operations that bring them into a vault)`: each kind of input that
/// `kinds_of` knows is in at least one case.
fn fixed_histories() -> Vec<(Vec<&'static str>, Vec<PetriTransition>)> {
    let own = |id| create(own_task(id, &[]));
    let requires = |ids: &[&str]| create(after(ids, own_task("b", &[])));
    let linked = |kinds: &[&'static str]| {
        let links: Vec<Link> = kinds
            .iter()
            .map(|kind| Link {
                kind,
                ..link(&link_target(kind, 0, "a"))
            })
            .collect();
        create(own_task("a", &links))
    };
    let set_state = |state| PetriTransition::UpdateBlock {
        id: "a".to_string(),
        new_priority: None,
        new_deadline: None,
        new_state: Some(state),
    };
    let circle = |edges: &[(&str, &str)]| PetriTransition::CloseCircle {
        edges: edges
            .iter()
            .map(|(task, target)| (task.to_string(), target.to_string()))
            .collect(),
    };
    let put = |id: &str, is_question, position| PetriTransition::PutBeside {
        id: id.to_string(),
        block: RefBeside {
            is_question,
            parent_id: "parent_0".to_string(),
            position,
        },
    };
    let give_state = |id: &str, state| PetriTransition::GiveState {
        id: id.to_string(),
        state,
    };
    let delete = |id: &str| PetriTransition::DeleteBlock { id: id.to_string() };
    let computed = |by_priority| Minutes::Computed {
        base: 30.0,
        by_priority,
    };
    let prototype = |default_duration, delegate_duration| {
        PetriTransition::SetPrototype(RefPrototypeBlock {
            default_duration,
            delegate_duration,
            ..BUILT_IN_PROTOTYPE
        })
    };
    let mut doubled = after(&["a"], own_task("b", &[]));
    doubled.requires.doubled_by_the_view = true;

    let mut histories = vec![
        (vec![SAME_LINK], vec![linked(&["report", "report"])]),
        (vec![TWO_SPELLINGS], vec![linked(&["Doc A", "Doc/A"])]),
        (
            vec![NOW_TASK],
            vec![create(in_state(("NOW", None), own_task("a", &[])))],
        ),
        (vec![TARGET_ITSELF, CIRCLE_OF_ONE], vec![requires(&["b"])]),
        (vec![TARGET_NOTE, WAITS_FOR_NOTE], vec![requires(&[NOTE])]),
        (vec![TARGET_QUESTION], vec![requires(&[OPEN_QUESTION])]),
        (
            vec![TARGET_MISSING, WAITS_FOR_MISSING],
            vec![requires(&[NOWHERE])],
        ),
        (
            vec![TARGET_OPEN, WAITS_FOR_OPEN, BLOCKED_BY_REQUIREMENT_ONLY],
            vec![own("a"), requires(&["a"])],
        ),
        (
            vec![TARGET_DONE, FREED_BY_REQUIREMENTS],
            vec![create(done(own_task("a", &[]))), requires(&["a"])],
        ),
        (
            vec![TARGET_DONE_BY_ANOTHER_KEYWORD],
            vec![
                create(in_state(CANCELLED, own_task("a", &[]))),
                requires(&["a"]),
            ],
        ),
        (vec![SAME_TARGET], vec![own("a"), requires(&["a", "a"])]),
        (vec![TWO_TARGETS], vec![own("a"), requires(&["a", NOTE])]),
        (
            vec![THREE_TARGETS],
            vec![own("a"), requires(&["a", NOTE, NOWHERE])],
        ),
        (vec![DOUBLED_BY_THE_VIEW], vec![own("a"), create(doubled)]),
        (
            vec![COMES_IN],
            vec![own("a"), requires(&["a"]), set_state(DONE)],
        ),
        (
            vec![GOES_OUT],
            vec![
                create(done(own_task("a", &[]))),
                requires(&["a"]),
                set_state(TODO),
            ],
        ),
        (
            vec![CIRCLE_OF_TWO],
            vec![own("a"), own("b"), circle(&[("a", "b"), ("b", "a")])],
        ),
        (
            vec![CIRCLE_OF_MORE],
            vec![
                own("a"),
                own("b"),
                own("c"),
                circle(&[("a", "b"), ("b", "c"), ("c", "a")]),
            ],
        ),
        (
            vec![CIRCLE_THROUGH_SIBLING],
            vec![
                own("a"),
                create(next(own_task("b", &[]))),
                circle(&[("a", "b")]),
            ],
        ),
        (
            vec![TARGET_BEFORE_GOES],
            vec![
                own("a"),
                own("c"),
                create(next(own_task("b", &[]))),
                delete("c"),
            ],
        ),
        (
            vec![WAITS_FOR_QUESTION_BEFORE, QUESTION_ANSWERED],
            vec![
                put("q", true, 2),
                create(next(own_task("b", &[]))),
                give_state("q", DONE),
            ],
        ),
        (
            vec![NOTE_IS_SKIPPED],
            vec![
                own("a"),
                put("n", false, 3),
                create(next(own_task("b", &[]))),
            ],
        ),
        (
            vec![QUESTION_OPENS_CIRCLE],
            vec![
                own("a"),
                create(next(own_task("b", &[]))),
                circle(&[("a", "b")]),
                put("q", true, 3),
                delete("q"),
            ],
        ),
        (
            vec![COMPUTED_DEFAULT],
            vec![own("a"), prototype(computed(0.0), None)],
        ),
        (
            vec![DEFAULT_BY_PRIORITY],
            vec![own("a"), prototype(computed(7.0), None)],
        ),
        (
            vec![COMPUTED_DELEGATE],
            vec![
                create(delegated_task("a", "Kat", &[])),
                prototype(Minutes::Literal(60.0), Some(computed(7.0))),
            ],
        ),
    ];
    histories.extend(LINK_KINDS.map(|kind| (vec![kind], vec![linked(&[kind])])));
    histories.extend(REQUIRES_KEYS.map(|key| {
        let mut task = after(&["a"], own_task("b", &[]));
        task.requires.key = key;
        (vec![key], vec![own("a"), create(task)])
    }));
    histories
}

/// The kinds of input that the operations bring into the vault `start`.
fn kinds_of(start: &PetriRefState, operations: &[PetriTransition]) -> BTreeSet<&'static str> {
    let mut vault = start.clone();
    let mut kinds = BTreeSet::new();
    for operation in operations {
        kinds.extend(drawn_kinds(&vault, operation));
        let after = PetriRefState::apply(vault.clone(), operation);
        if let PetriTransition::UpdateBlock { id, .. } = operation {
            kinds.extend(after.moves_of_waiting_tasks(&vault, id));
        }
        kinds.extend(after.moves_behind_an_entry(&vault, operation));
        vault = after;
        kinds.extend(vault.requirement_effects());
        kinds.extend(vault.wait_kinds());
    }
    kinds
}

/// The fixed histories, then half of the cases with fresh random input, so that
/// two tests run them side by side.
fn check_half_of_the_drawn_vaults() {
    let config = ProptestConfig {
        failure_persistence: None,
        cases: ProptestConfig::default().cases.div_ceil(2).max(128),
        ..ProptestConfig::default()
    };
    let mut fixed: BTreeSet<&str> = BTreeSet::new();
    for (kinds, operations) in fixed_histories() {
        println!("fixed history: {kinds:?}");
        let start = PetriRefState::with_canaries();
        let brought = kinds_of(&start, &operations);
        for kind in kinds {
            assert!(brought.contains(kind), "{kind:?} is not in {brought:?}");
            fixed.insert(kind);
        }
        PetriSUT::test_sequential(config.clone(), start, operations, None);
    }
    let drawn: RefCell<BTreeMap<&str, usize>> = RefCell::default();
    TestRunner::new(config.clone())
        .run(
            &PetriRefState::sequential_strategy(5..20),
            |(state, operations, seen)| {
                for kind in kinds_of(&state, &operations) {
                    assert!(fixed.contains(kind), "no fixed history for {kind:?}");
                    *drawn.borrow_mut().entry(kind).or_default() += 1;
                }
                PetriSUT::test_sequential(config.clone(), state, operations, seen);
                Ok(())
            },
        )
        .unwrap();
    println!(
        "of {} drawn cases, those with each kind: {:?}",
        config.cases,
        drawn.into_inner()
    );
}

/// `rank_tasks` over one delegated and one own task takes a stored duration
/// exactly when it is a whole number of minutes, from one minute up to ten
/// years. `duration` is a property of the own task, the other names are
/// properties of the prototype. A refusal names the property and the block: the
/// holder of a number, the task that a formula was computed for.
fn check_stored_duration(name: &str, stored: &HValue, minutes: f64) {
    println!("case: {name} = {stored:?}");
    let mut state = PetriRefState::with_canaries();
    for block in state.blocks.values_mut() {
        block.duration_minutes = None;
    }
    let task = state.blocks.get_mut("canary_aaa").unwrap();
    task.executor = Executor::Delegated {
        person: "Ada".to_string(),
    };
    task.content = "@[[Ada]]: write the report".to_string();
    state.prototype_block = Some(BUILT_IN_PROTOTYPE);

    let mut blocks = PetriSUT::rebuild_blocks(&state);
    let holder = blocks
        .iter_mut()
        .find(|b| match name {
            "duration" => b.id == EntityUri::from_raw("canary_zzz"),
            _ => b.properties.contains_key("prototype_for"),
        })
        .unwrap();
    holder.set_property(name, stored.clone());
    let computed = matches!(stored, HValue::String(_));
    let named_id = if computed {
        sut_id("canary_aaa")
    } else {
        holder.id.to_string()
    };
    let outcome = rank_tasks(&blocks);
    if (1.0..=5_256_000.0).contains(&minutes) && minutes.trunc() == minutes {
        let ranked = outcome.expect("whole minutes are accepted").ranked;
        let of_delegation = name == "delegate_duration_minutes";
        let step = |delegation: bool| {
            ranked
                .iter()
                .find(|t| t.label.starts_with("Delegate to") == delegation)
                .unwrap()
        };
        assert_eq!(step(of_delegation).duration_minutes, minutes, "{name}");
        if !of_delegation {
            assert_eq!(step(true).duration_minutes, DELEGATE_MINUTES, "{name}");
        }
    } else {
        let err = if computed {
            let result = outcome.expect("a formula fails for its tasks only");
            let tasks: &[&str] = match name {
                "delegate_duration_minutes" => &["canary_aaa"],
                _ => &["canary_aaa", "canary_zzz"],
            };
            let demanded = tasks.iter().map(|id| sut_id(id)).collect();
            assert_eq!(ids_of_refused(&result.refused), demanded, "{name}");
            let mut refused = result.refused.into_iter();
            refused
                .find(|task| task.block_id == named_id)
                .unwrap()
                .error
        } else {
            let Err(err) = outcome else {
                panic!("{name} = {stored:?} was accepted")
            };
            err.to_string()
        };
        println!("refused: {err}");
        assert!(err.contains(name), "names no property: {err}");
        assert!(err.contains(&named_id), "does not name {named_id}: {err}");
        if computed {
            let value = format!(" {minutes} ");
            assert!(err.contains(&value), "does not name{value}: {err}");
        }
    }
}

/// A formula with the value `minutes`.
fn formula_of(minutes: f64) -> HValue {
    let (plus, minus) = (minutes.max(0.0), (-minutes).max(0.0));
    HValue::String(format!("={plus:?} - {minus:?}"))
}

#[test]
fn stored_durations_are_whole_minutes_in_range() {
    let names = [
        "duration",
        "default_duration_minutes",
        "delegate_duration_minutes",
    ];
    let mut fixed: Vec<(&str, HValue, f64)> = names
        .iter()
        .flat_map(|name| {
            [0.5, 22.5, -10.0, 0.0, 1.0, 5_256_000.0, 5_256_001.0]
                .map(|m| (*name, HValue::Float(m), m))
        })
        .collect();
    for name in &names[1..] {
        fixed.push((name, HValue::String("=30 * 3".to_string()), 90.0));
        for m in [2.5, -5.0, 0.0, 1.0, 5_256_000.0, 5_256_001.0, 1e15] {
            fixed.push((name, formula_of(m), m));
        }
    }
    fixed.retain(|(name, stored, minutes)| {
        std::panic::catch_unwind(|| check_stored_duration(name, stored, *minutes)).is_err()
    });
    assert!(fixed.is_empty(), "fixed cases that fail: {fixed:?}");
    let number = prop_oneof![
        (1u32..=5_256_000).prop_map(f64::from),
        (-20i32..=20).prop_map(|quarters| f64::from(quarters) / 4.0),
        proptest::num::f64::NORMAL,
    ];
    let computed = prop_oneof![
        (1u32..=5_256_000).prop_map(f64::from),
        (-20i32..=20).prop_map(|quarters| f64::from(quarters) / 4.0),
    ];
    let case = prop_oneof![
        3 => (prop::sample::select(names.to_vec()), number)
            .prop_map(|(name, m)| (name, HValue::Float(m), m)),
        1 => (prop::sample::select(names[1..].to_vec()), computed)
            .prop_map(|(name, m)| (name, formula_of(m), m)),
    ];
    proptest!(
        ProptestConfig { failure_persistence: None, ..ProptestConfig::default() },
        |((name, stored, minutes) in case)| check_stored_duration(name, &stored, minutes)
    );
}

thread_local! {
    static ORDERS_READ: Cell<usize> = const { Cell::new(0) };
}

/// A place in a list that counts its copies: the graph copies the place of a
/// `>` task each time it reads what the task waits for.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CountedOrder(usize);

impl Clone for CountedOrder {
    fn clone(&self) -> Self {
        ORDERS_READ.set(ORDERS_READ.get() + 1);
        Self(self.0)
    }
}

/// The places read when the last task of one list of `tasks` gets done and then
/// open again. With `chained` each task waits for the one before it, else only
/// each second one, the last included.
fn places_read_by_one_change(tasks: usize, chained: bool) -> usize {
    let node = |place: usize, keyword: &str| {
        let after = chained || (tasks - 1 - place) % 2 == 0;
        let text = if after { "> a task" } else { "a task" };
        let id = EntityUri::block(&format!("t{place}"));
        let mut block = Block::new_text(id, EntityUri::block("list"), text);
        block.set_property("task_state", HValue::String(keyword.to_string()));
        WaitNode::of(&block, CountedOrder(place)).unwrap()
    };
    let mut graph = WaitGraph::default();
    for place in 0..tasks {
        graph.set(&format!("block:t{place}"), Some(node(place, "TODO")));
    }
    let last = tasks - 1;
    let id = format!("block:t{last}");
    let before = ORDERS_READ.get();
    let done = graph.change(&id, Some(node(last, "DONE")));
    assert_eq!(done, BTreeMap::from([(id.clone(), vec![])]));
    let open = graph.change(&id, Some(node(last, "TODO")));
    let open_target = OpenTarget {
        block_id: format!("block:t{}", last - 1),
        reason: WaitReason::OpenTask,
    };
    assert_eq!(open, BTreeMap::from([(id, vec![open_target])]));
    ORDERS_READ.get() - before
}

/// Fixed sizes, because the claim is about growth: the drawn vaults check the
/// answers of `change`, and none of them is large.
#[test]
fn a_change_reads_only_the_tasks_that_it_can_reach() {
    let [few, more, many] = [2, 101, 10_001].map(|tasks| places_read_by_one_change(tasks, false));
    println!("places read beside 1, 100 and 10,000 other tasks: {few}, {more}, {many}");
    assert_eq!([more, many], [few, few]);

    let [few, more, many] = [2, 101, 10_001].map(|tasks| places_read_by_one_change(tasks, true));
    println!("places read behind 1, 100 and 10,000 tasks in one `>` list: {few}, {more}, {many}");
    assert!(
        many <= more * 101,
        "more than each task a fixed number of times"
    );
}

/// One example: it checks the wiring from the store to the ranking, the drawn
/// vaults check the rule.
#[cfg(feature = "test-helpers")]
#[tokio::test(flavor = "multi_thread")]
async fn a_requirement_in_an_org_file_blocks_its_task_through_the_store() {
    use std::sync::Arc;

    use holon::api::holon_service::HolonService;
    use holon::core::sql_operation_provider::SqlOperationProvider;
    use holon::di::test_helpers::create_test_engine;
    use holon::storage::BLOCK_WRITE_TABLE;
    use holon_api::EntityName;
    use holon_api::TaskState;
    use holon_api::TaskStateWrite;
    use holon_core::OperationProvider;
    use holon_turso::schema_module::SchemaModule;
    use holon_turso::schema_modules::BlockSchemaModule;

    let parsed = parse_org_file(
        Path::new("/vault/tasks.org"),
        "#+TODO: TODO | DONE CANCELLED\n\
         * TODO open\n:PROPERTIES:\n:ID: open\n:END:\n\
         * CANCELLED dropped\n:PROPERTIES:\n:ID: dropped\n:END:\n\
         * DONE done\n:PROPERTIES:\n:ID: done\n:END:\n\
         * TODO waits\n:PROPERTIES:\n:ID: waits\n:REQUIRES: done open\n:END:\n\
         * TODO free\n:PROPERTIES:\n:ID: free\n:REQUIRES: done dropped\n:END:\n\
         * note\n:PROPERTIES:\n:ID: note\n:END:\n\
         * TODO noted\n:PROPERTIES:\n:ID: noted\n:REQUIRES: note\n:END:\n\
         * TODO lost\n:PROPERTIES:\n:ID: lost\n:REQUIRES: nowhere\n:END:\n",
        &EntityUri::no_parent(),
        Path::new("/vault"),
    )
    .unwrap();

    let engine = create_test_engine().await.unwrap();
    let writer = SqlOperationProvider::with_edge_fields(
        engine.db_handle().clone(),
        BLOCK_WRITE_TABLE.to_string(),
        "block".to_string(),
        "block".to_string(),
        BlockSchemaModule.edge_fields(),
        Arc::new(holon_api::SystemClock),
    );
    let document = &parsed.document;
    for (i, block) in std::iter::once(document).chain(&parsed.blocks).enumerate() {
        let mut params =
            holon_orgmode::build_block_params(block, &block.parent_id, &document.id, None);
        params.insert("sort_key".into(), HValue::String(format!("{i:010}")));
        writer
            .execute_operation(&EntityName::new("block"), "create", params)
            .await
            .unwrap();
    }

    let service = HolonService::new(engine);
    let targets_open = BTreeSet::from(["block:free", "block:open"]);
    let targets_done = BTreeSet::from(["block:free", "block:waits"]);
    for (change, demanded) in [
        (None, &targets_open),
        (Some(TaskState::done("DONE")), &targets_done),
        (Some(TaskState::active("TODO")), &targets_open),
    ] {
        let step = format!("the target gets {change:?}");
        if let Some(state) = change {
            let params = holon_api::StorageEntity::from([
                ("id".into(), HValue::String("block:open".into())),
                ("field".into(), HValue::String("task_state".into())),
                ("value".into(), TaskStateWrite::Set(state).to_value()),
            ]);
            writer
                .execute_operation(&EntityName::new("block"), "set_field", params)
                .await
                .unwrap();
        }
        let result = service.rank_tasks().await.unwrap();
        let ranked: BTreeSet<&str> = result.ranked.iter().map(|t| &*t.block_id).collect();
        assert_eq!(&ranked, demanded, "{step}");

        let mut waiting: Vec<(&str, &str, &WaitReason)> = result
            .waiting
            .iter()
            .flat_map(|task| {
                let targets = task.open_targets.iter();
                targets.map(|target| (&*task.block_id, &*target.block_id, &target.reason))
            })
            .collect();
        waiting.sort_by_key(|(task, ..)| *task);
        let mut demanded_waiting = vec![
            ("block:lost", "block:nowhere", &WaitReason::TargetMissing),
            ("block:noted", "block:note", &WaitReason::TargetWithoutState),
        ];
        if !demanded.contains("block:waits") {
            demanded_waiting.push(("block:waits", "block:open", &WaitReason::OpenTask));
        }
        assert_eq!(waiting, demanded_waiting, "{step}");
    }
}

/// The now-query and the ranking share one rule for "done". An example per
/// stored state, because the states are a closed list.
#[cfg(feature = "test-helpers")]
#[tokio::test(flavor = "multi_thread")]
async fn the_now_query_and_the_ranking_free_the_same_tasks() {
    use holon::api::holon_service::HolonService;
    use holon::di::test_helpers::create_test_engine;
    use holon::storage::BLOCK_WRITE_TABLE;
    use holon_api::requires_sql::REQUIRES_DONE_JOINS_SQL;
    use holon_api::requires_sql::requires_done_having_sql;

    let engine = create_test_engine().await.unwrap();
    let db = engine.db_handle().clone();
    let insert = async |id: String, (keyword, category): StoredState| {
        let mut properties = format!("{{\"task_state\":\"{keyword}\"");
        if let Some(category) = category {
            properties.push_str(&format!(",\"task_state_category\":\"{category}\""));
        }
        let insert = format!(
            "INSERT INTO {BLOCK_WRITE_TABLE} (id, parent_id, content, content_type, properties) \
             VALUES ('{id}', 'sentinel:no_parent', '{id}', 'text', '{properties}}}')"
        );
        db.execute(&insert, vec![]).await.unwrap();
    };
    let mut freed = BTreeSet::new();
    for (i, state) in TASK_STATES.into_iter().enumerate() {
        let waits = format!("block:waits-{i}");
        insert(format!("block:target-{i}"), state).await;
        insert(waits.clone(), TODO).await;
        let requires = format!(
            "INSERT INTO block_requires (block_id, required_id) VALUES ('{waits}', \
             'block:target-{i}')"
        );
        db.execute(&requires, vec![]).await.unwrap();
        if in_state(state, own_task("target", &[])).is_completed() {
            freed.insert(waits);
        }
    }

    let now_query = format!(
        "SELECT b.id FROM block b {REQUIRES_DONE_JOINS_SQL} WHERE b.id LIKE 'block:waits-%' {}",
        requires_done_having_sql()
    );
    let rows = engine
        .execute_query(now_query, Default::default(), None)
        .await;
    let now: BTreeSet<String> = rows
        .unwrap()
        .iter()
        .map(|row| row["id"].as_string().unwrap().to_string())
        .collect();
    assert_eq!(now, freed, "now-query");

    let ranking = HolonService::new(engine).rank_tasks().await.unwrap();
    let ranked = ranking.ranked.into_iter().map(|task| task.block_id);
    let ranked: BTreeSet<String> = ranked.filter(|id| id.contains("waits")).collect();
    assert_eq!(ranked, freed, "ranking");
}
