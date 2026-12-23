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

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use chrono::DateTime;
use chrono::Utc;
use holon::petri::Engine;
use holon::petri::Executor;
use holon::petri::PrototypeValue;
use holon::petri::SelfDescriptor;
use holon::petri::TaskMarking;
use holon::petri::TaskNet;
use holon::petri::default_prototype_props;
use holon::petri::materialize_at;
use holon::petri::rank_tasks;
use holon::petri::rhai_ident_fragment;
use holon_api::EntityUri;
use holon_api::Priority;
use holon_api::Value as HValue;
use holon_api::block::Block;
use holon_api::computation::Computation;
use holon_api::types::DependsOn;
use holon_engine::Marking;
use holon_engine::NetDef;
use holon_engine::TokenState;
use holon_engine::TransitionDef;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

const DONE_KEYWORDS: &[&str] = &["DONE", "CANCELLED", "CLOSED"];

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
    task_state: String,
    priority: Option<Priority>,
    deadline: Option<String>,
    duration_minutes: Option<i64>,
    depends_on: DependsOn,
    position: usize,
}

impl RefBlock {
    fn is_completed(&self) -> bool {
        DONE_KEYWORDS.contains(&self.task_state.as_str())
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

#[derive(Clone, Debug)]
struct RefPrototypeBlock {
    properties: BTreeMap<String, PrototypeValue>,
}

#[derive(Clone, Debug)]
struct PetriRefState {
    blocks: BTreeMap<String, RefBlock>,
    self_block: Option<RefSelfBlock>,
    prototype_block: Option<RefPrototypeBlock>,
    counter: usize,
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
                task_state: "TODO".to_string(),
                priority: None,
                deadline: None,
                duration_minutes: Some(60),
                depends_on: DependsOn::default(),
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
                task_state: "TODO".to_string(),
                priority: Some(Priority::A),
                deadline: None,
                duration_minutes: Some(60),
                depends_on: DependsOn::default(),
                position: 1,
            },
        );
        Self {
            blocks,
            self_block: None,
            prototype_block: None,
            counter: 2,
        }
    }

    fn active_block_ids(&self) -> Vec<String> {
        self.blocks
            .values()
            .filter(|b| !b.is_completed())
            .map(|b| b.id.clone())
            .collect()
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
        let mut ids: BTreeSet<String> = block.depends_on.iter().cloned().collect();
        if block.has_sequential_dep {
            ids.extend(find_previous_sibling(self, block).map(|id| sut_id(&id)));
        }
        ids
    }

    /// The open tasks that wait for no open task.
    fn ready_blocks(&self) -> Vec<&RefBlock> {
        let done: BTreeSet<String> = self
            .completed_block_ids()
            .iter()
            .map(|id| sut_id(id))
            .collect();
        self.blocks
            .values()
            .filter(|b| !b.is_completed() && self.dependencies(b).is_subset(&done))
            .collect()
    }

    fn delegated_blocks(&self) -> Vec<&RefBlock> {
        self.blocks
            .values()
            .filter(|b| !b.is_completed() && is_delegated(b))
            .collect()
    }

    fn effective_prototype_props(&self) -> BTreeMap<String, PrototypeValue> {
        let engine = rhai::Engine::new();
        let mut props = default_prototype_props(&engine);
        if let Some(ref pb) = self.prototype_block {
            for (k, v) in &pb.properties {
                props.insert(k.clone(), v.clone());
            }
        }
        props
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

const TASK_STATES: &[&str] = &["TODO", "DOING", "DONE", "CANCELLED"];
const PRIORITIES: &[Priority] = &[Priority::C, Priority::B, Priority::A];
const DEADLINES: &[&str] = &[
    "<2026-02-01 Sun>",
    "<2026-02-20 Fri>",
    "<2026-03-15 Sun>",
    "<2026-04-01 Wed>",
    "<2026-06-15 Mon>",
    "<2026-12-31 Thu>",
];

fn gen_task_state() -> BoxedStrategy<String> {
    prop::sample::select(
        TASK_STATES
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
    )
    .boxed()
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

        let dep_strat = depends_on_strategy(&all_ids);

        (
            parent_strat,
            structured_content_strategy(counter, all_ids),
            gen_task_state(),
            gen_priority(),
            gen_deadline(),
            prop::option::of(1i64..240),
            dep_strat,
        )
            .prop_map(
                move |(
                    parent_id,
                    (content, base_text, has_sequential_dep, executor, is_question, wiki_links),
                    task_state,
                    priority,
                    deadline,
                    duration,
                    dep,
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
                        depends_on: dep.clone(),
                    }
                },
            )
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

    fn gen_delete_block(&self) -> Option<BoxedStrategy<PetriTransition>> {
        let id_strat = gen_id_from(&self.active_block_ids())?;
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
        (
            prop::sample::select(vec![30.0, 60.0, 90.0, 120.0]),
            prop::option::of(prop::sample::select(vec![1.0, 2.0, 15.0])),
            prop::sample::select(vec![1.0, 3.0, 5.0, 7.0]),
            prop::sample::select(vec![50.0, 100.0, 200.0, 500.0]),
        )
            .prop_map(|(dur, delegate, buf, pen)| PetriTransition::SetPrototype {
                default_duration_minutes: dur,
                delegate_duration_minutes: delegate,
                deadline_buffer_days: buf,
                deadline_penalty: pen,
            })
            .boxed()
    }

    fn gen_fire_transition(&self) -> Option<BoxedStrategy<PetriTransition>> {
        if self.blocks.is_empty() {
            return None;
        }
        let blocks = PetriSUT::rebuild_blocks(self);
        let prototype_props = self.effective_prototype_props();
        let self_desc = self.effective_self();
        let (net, marking) = materialize_at(&blocks, &self_desc, &prototype_props, Utc::now())
            .expect("materialize_at");
        let engine = Engine::new();
        let enabled = engine
            .enabled(&net, &marking)
            .expect("petri nets use only exact-match preconds; enablement cannot fail");
        let ranked = engine
            .rank(&net, &marking, &enabled)
            .expect("petri net ranking should not fail for materialized nets");
        let ranked_ids: Vec<String> = ranked
            .iter()
            .map(|r| r.binding.transition_id.clone())
            .filter(|id| !id.ends_with("_delegate"))
            .collect();
        let id_strat = gen_id_from(&ranked_ids)?;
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
        task_state: String,
        priority: Option<Priority>,
        deadline: Option<String>,
        duration: Option<i64>,
        depends_on: DependsOn,
    },
    UpdateBlock {
        id: String,
        new_priority: Option<Priority>,
        new_deadline: Option<String>,
        new_state: Option<String>,
    },
    DeleteBlock {
        id: String,
    },
    SetSelfBlock {
        mental_slots_capacity: i64,
    },
    SetPrototype {
        default_duration_minutes: f64,
        delegate_duration_minutes: Option<f64>,
        deadline_buffer_days: f64,
        deadline_penalty: f64,
    },
    /// Fire a specific PN transition by ID and verify invariants.
    /// The ID is chosen by the generator from the ranked enabled set.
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
        Just(PetriRefState::with_canaries()).boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let mut strategies: Vec<BoxedStrategy<PetriTransition>> = vec![
            state.gen_create_block(),
            PetriRefState::gen_set_self_block(),
            PetriRefState::gen_set_prototype(),
        ];
        strategies.extend(state.gen_update_block());
        strategies.extend(state.gen_delete_block());
        strategies.extend(state.gen_fire_transition());

        prop::strategy::Union::new(strategies).boxed()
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
                depends_on,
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
                        task_state: task_state.clone(),
                        priority: *priority,
                        deadline: deadline.clone(),
                        duration_minutes: *duration,
                        depends_on: depends_on.clone(),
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
                        block.task_state = s.clone();
                    }
                }
            }
            PetriTransition::DeleteBlock { id } => {
                state.blocks.remove(id);
            }
            PetriTransition::SetSelfBlock {
                mental_slots_capacity,
            } => {
                state.self_block = Some(RefSelfBlock {
                    mental_slots_capacity: *mental_slots_capacity,
                });
            }
            PetriTransition::SetPrototype {
                default_duration_minutes,
                delegate_duration_minutes,
                deadline_buffer_days,
                deadline_penalty,
            } => {
                let mut props = BTreeMap::new();
                props.insert(
                    "default_duration_minutes".to_string(),
                    PrototypeValue::Literal(*default_duration_minutes),
                );
                if let Some(minutes) = delegate_duration_minutes {
                    props.insert(
                        "delegate_duration_minutes".to_string(),
                        PrototypeValue::Literal(*minutes),
                    );
                }
                props.insert(
                    "deadline_buffer_days".to_string(),
                    PrototypeValue::Literal(*deadline_buffer_days),
                );
                props.insert(
                    "deadline_penalty".to_string(),
                    PrototypeValue::Literal(*deadline_penalty),
                );
                state.prototype_block = Some(RefPrototypeBlock { properties: props });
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
            PetriTransition::DeleteBlock { id } => {
                state.blocks.contains_key(id) && !id.starts_with("canary_")
            }
            PetriTransition::SetSelfBlock { .. } => true,
            PetriTransition::SetPrototype { .. } => true,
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

/// No dependency, one, two, or one id two times.
fn depends_on_strategy(block_ids: &[String]) -> BoxedStrategy<DependsOn> {
    let ids: Vec<String> = block_ids.iter().map(|id| sut_id(id)).collect();
    prop_oneof![
        3 => prop::collection::vec(prop::sample::select(ids.clone()), 0..=2),
        1 => prop::sample::select(ids).prop_map(|id| vec![id.clone(), id]),
    ]
    .prop_map(DependsOn::from)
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
    prototype_props: &BTreeMap<String, PrototypeValue>,
) {
    check_self_token(ref_state, marking, self_desc);
    check_no_duplicate_token_ids(marking);
    check_a_double_token_id_is_refused(marking);
    check_no_duplicate_transition_ids(net);
    check_active_task_transition_bijection(ref_state, net);
    check_completed_tasks(ref_state, net, marking);
    check_transition_labels_clean(ref_state, net);
    check_transition_durations(ref_state, net, prototype_props);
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

/// `rank_tasks` gives the delegation step of each open delegated task and each
/// own task that waits for no open task, once each and nothing else. After the
/// delegation steps the delegated tasks that wait for no open task can fire
/// too.
fn check_ready_tasks_are_ranked(
    ref_state: &PetriRefState,
    blocks: &[Block],
    net: &TaskNet,
    marking: &TaskMarking,
) {
    let mut ranked: Vec<String> = rank_tasks(blocks)
        .expect("the text of a task cannot make the ranking fail")
        .ranked
        .into_iter()
        .map(|task| task.block_id)
        .collect();
    ranked.sort();
    let delegated = ref_state.delegated_blocks();
    let ready = ref_state.ready_blocks();
    let mut demanded: Vec<String> = ready
        .iter()
        .filter(|b| !is_delegated(b))
        .chain(&delegated)
        .map(|b| sut_id(&b.id))
        .collect();
    demanded.sort();
    assert_eq!(ranked, demanded, "ranked tasks (left), ready tasks (right)");

    let engine = Engine::new();
    let mut answered = marking.clone();
    let steps = engine.enabled(net, marking).expect("exact preconds");
    for block in &delegated {
        let step = format!("{}_delegate", sut_id(&block.id));
        let binding = steps.iter().find(|b| b.transition_id == step).unwrap();
        engine
            .fire(net, &mut answered, binding, 0)
            .expect("a delegation step fires");
    }
    let enabled = engine.enabled(net, &answered).expect("exact preconds");
    let mut tasks: Vec<String> = enabled
        .iter()
        .map(|b| b.transition_id.clone())
        .filter(|id| !id.ends_with("_delegate"))
        .collect();
    tasks.sort();
    let mut demanded: Vec<String> = ready.iter().map(|b| sut_id(&b.id)).collect();
    demanded.sort();
    assert_eq!(
        tasks, demanded,
        "tasks that can fire after the delegation steps (left), ready tasks (right)"
    );
    for binding in enabled
        .iter()
        .filter(|b| !b.transition_id.ends_with("_delegate"))
    {
        engine
            .fire(net, &mut answered.clone(), binding, 1)
            .unwrap_or_else(|e| panic!("firing {}: {e}", binding.transition_id));
    }
}

/// A link is only text for the ranking: the vault without links has the same
/// order and the same scores.
fn check_links_do_not_change_the_ranking(
    ref_state: &PetriRefState,
    net: &TaskNet,
    marking: &TaskMarking,
) {
    let scores = |net: &TaskNet, marking: &TaskMarking| -> Vec<(String, u64, u64)> {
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
    };
    let mut plain = ref_state.clone();
    for block in plain.blocks.values_mut() {
        *block = block.without_links();
    }
    let (plain_net, plain_marking) = materialize_state(&plain, marking.clock());
    assert_eq!(
        scores(net, marking),
        scores(&plain_net, &plain_marking),
        "ranking with links (left) and without (right)"
    );
}

fn materialize_state(ref_state: &PetriRefState, now: DateTime<Utc>) -> (TaskNet, TaskMarking) {
    materialize_at(
        &PetriSUT::rebuild_blocks(ref_state),
        &ref_state.effective_self(),
        &ref_state.effective_prototype_props(),
        now,
    )
    .expect("materialize_at")
}

/// What holds for every vault. The behaviour comes before the structure of the
/// net, so that a failure names what the user sees.
fn check_vault(ref_state: &PetriRefState) -> (TaskNet, TaskMarking) {
    let (net, marking) = materialize_state(ref_state, Utc::now());
    let blocks = PetriSUT::rebuild_blocks(ref_state);
    check_ready_tasks_are_ranked(ref_state, &blocks, &net, &marking);
    check_links_do_not_change_the_ranking(ref_state, &net, &marking);
    check_all_invariants(
        ref_state,
        &net,
        &marking,
        &ref_state.effective_self(),
        &ref_state.effective_prototype_props(),
    );
    (net, marking)
}

/// The SUT mints EntityUris from raw ids, so a reference-model id `x` surfaces
/// as `block:x` in transition ids, ranked block ids, and token attributes.
fn sut_id(ref_id: &str) -> String {
    EntityUri::from_raw(ref_id).to_string()
}

/// Find the previous sibling (same parent, position just before this block).
fn find_previous_sibling(ref_state: &PetriRefState, block: &RefBlock) -> Option<String> {
    let mut siblings: Vec<&RefBlock> = ref_state
        .blocks
        .values()
        .filter(|b| b.parent_id == block.parent_id && b.position < block.position)
        .collect();
    siblings.sort_by_key(|b| b.position);
    siblings.last().map(|b| b.id.clone())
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

fn check_transition_durations(
    ref_state: &PetriRefState,
    net: &TaskNet,
    prototype_props: &BTreeMap<String, PrototypeValue>,
) {
    let default_duration = prototype_props
        .get("default_duration_minutes")
        .and_then(|v| v.as_literal())
        .unwrap_or(60.0);

    for block in ref_state.blocks.values() {
        if block.is_completed() {
            continue;
        }
        let transition = net.transition(&sut_id(&block.id)).unwrap();
        let expected = block
            .duration_minutes
            .map(|m| m as f64)
            .unwrap_or(default_duration);
        assert!(
            f64::from(transition.duration_minutes()) == expected,
            "Task {} duration: got {}, expected {}",
            block.id,
            transition.duration_minutes(),
            expected
        );
    }
}

fn check_dependency_arcs(ref_state: &PetriRefState, net: &TaskNet) {
    for block in ref_state.blocks.values() {
        if block.is_completed() {
            continue;
        }
        let transition = net.transition(&sut_id(&block.id)).unwrap();

        let mut arcs: Vec<&str> = transition
            .inputs()
            .iter()
            .filter(|i| i.token_type == "completion")
            .map(|i| match i.precond.get("source_task") {
                Some(holon_engine::PrecondSpec::Exact(id)) => id.as_str(),
                other => panic!("dependency arc of {} has precond {other:?}", block.id),
            })
            .collect();
        arcs.sort();
        let demanded = ref_state.dependencies(block);
        assert_eq!(
            arcs,
            demanded.iter().map(String::as_str).collect::<Vec<_>>(),
            "dependency arcs of task {} (left), its dependencies (right)",
            block.id
        );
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

/// The duration of a delegation step when the prototype names none: written out
/// so that a changed default in the product disagrees with it.
const DELEGATE_MINUTES: f64 = 5.0;

fn check_delegation(ref_state: &PetriRefState, net: &TaskNet, marking: &TaskMarking) {
    let delegate_minutes = ref_state
        .prototype_block
        .as_ref()
        .and_then(|block| block.properties.get("delegate_duration_minutes"))
        .map_or(DELEGATE_MINUTES, |v| v.as_literal().unwrap());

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
                delegate_minutes,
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
/// The transition_id is chosen by the PBT generator from the ranked enabled
/// set.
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

/// Verify the objective expression references every active task.
fn check_objective_references_all_tasks(ref_state: &PetriRefState, net: &TaskNet) {
    let obj = net.objective_expr();
    for id in ref_state.active_block_ids() {
        let completion_ref = format!("completed_{}", rhai_ident_fragment(&sut_id(&id)));
        assert!(
            obj.source.contains(&completion_ref),
            "Objective expr must reference '{}' for active task {}. Got: {}",
            completion_ref,
            id,
            obj.source
        );
    }
}

/// Exercise rank_tasks() end-to-end: builds blocks, calls rank_tasks, checks
/// result.
fn check_rank_tasks_e2e(ref_state: &PetriRefState, blocks: &[Block]) {
    let result = rank_tasks(blocks).expect("rank_tasks should succeed for generated blocks");

    // mental_slots.occupied == count of DOING blocks
    let doing_count = ref_state
        .blocks
        .values()
        .filter(|b| b.task_state == "DOING")
        .count();
    assert_eq!(
        result.mental_slots.occupied, doing_count,
        "mental_slots.occupied must match DOING task count"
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
}

impl PetriSUT {
    fn rebuild_blocks(ref_state: &PetriRefState) -> Vec<Block> {
        let mut blocks: Vec<&RefBlock> = ref_state.blocks.values().collect();
        blocks.sort_by_key(|b| b.position);
        let mut result: Vec<Block> = blocks
            .into_iter()
            .map(|rb| {
                let mut block = Block::new_text(
                    EntityUri::from_raw(&rb.id),
                    EntityUri::from_raw(&rb.parent_id),
                    &rb.content,
                );
                block.set_property("task_state", HValue::String(rb.task_state.clone()));
                if let Some(p) = rb.priority {
                    block.set_property("priority", HValue::Integer(p.rank() as i64));
                }
                if let Some(ref d) = rb.deadline {
                    block.set_property("deadline", HValue::String(d.clone()));
                }
                if let Some(dur) = rb.duration_minutes {
                    block.set_property("duration", HValue::Integer(dur));
                }
                if !rb.depends_on.is_empty() {
                    block.set_property("depends_on", HValue::String(rb.depends_on.to_csv()));
                }
                block
            })
            .collect();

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

        // Add prototype block if present
        if let Some(ref pb) = ref_state.prototype_block {
            let mut proto_block = Block::new_text(
                EntityUri::block("__prototype__"),
                EntityUri::block("__meta__"),
                "Task Prototype",
            );
            proto_block.set_property("prototype_for", HValue::String("task".to_string()));
            for (k, v) in &pb.properties {
                match v {
                    PrototypeValue::Literal(f) => {
                        proto_block.set_property(k, HValue::Float(*f));
                    }
                    PrototypeValue::Computed(comp) => {
                        // The generator only inserts Literals into the
                        // prototype block today; a Script round-trips via its
                        // Rhai source. A typed computed has no source string —
                        // unreachable here.
                        let src = match comp {
                            Computation::Script(e) => e.source.clone(),
                            other => panic!(
                                "prototype block has no typed computeds to serialize: {other:?}"
                            ),
                        };
                        proto_block.set_property(k, HValue::String(format!("={src}")));
                    }
                }
            }
            result.push(proto_block);
        }

        result
    }
}

impl StateMachineTest for PetriSUT {
    type SystemUnderTest = Self;
    type Reference = PetriRefState;

    fn init_test(ref_state: &<Self::Reference as ReferenceStateMachine>::State) -> Self {
        Self {
            blocks: Self::rebuild_blocks(ref_state),
        }
    }

    fn apply(
        mut state: Self,
        ref_state: &<Self::Reference as ReferenceStateMachine>::State,
        transition: <Self::Reference as ReferenceStateMachine>::Transition,
    ) -> Self {
        state.blocks = Self::rebuild_blocks(ref_state);

        let (net, marking) = check_vault(ref_state);

        // On FireTransition, exercise the engine end-to-end
        if let PetriTransition::FireTransition { ref transition_id } = transition {
            check_engine_invariants(&net, &marking);
            check_fire_invariants(ref_state, &net, &marking, transition_id);
            check_ranking_reflects_priority(ref_state, &net, &marking);
            check_objective_references_all_tasks(ref_state, &net);
            check_rank_tasks_e2e(ref_state, &state.blocks);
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
        task_state: "TODO".to_string(),
        priority: None,
        deadline: None,
        duration_minutes: None,
        depends_on: DependsOn::default(),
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
    let ids: Vec<String> = ids.iter().map(|id| sut_id(id)).collect();
    RefBlock {
        depends_on: DependsOn::from(ids),
        ..task
    }
}

fn done(task: RefBlock) -> RefBlock {
    RefBlock {
        task_state: "DONE".to_string(),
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
    ];
    for kind in LINK_KINDS {
        let link = link(&link_target(kind, 0, "a"));
        let person = "M".to_string();
        let question = open_task("a", Executor::Delegated { person }, true, &[link.clone()]);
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

fn check_fixed_vault(tasks: &[RefBlock], ranked: &[&str]) {
    let mut state = PetriRefState::with_canaries();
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
    let (net, marking) = check_vault(&state);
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

/// The kinds of input that a drawn block brings into a case.
fn drawn_kinds(operation: &PetriTransition) -> Vec<&'static str> {
    let PetriTransition::CreateBlock {
        wiki_links,
        depends_on,
        ..
    } = operation
    else {
        return vec![];
    };
    let mut kinds: Vec<&str> = wiki_links.iter().map(|l| l.kind).collect();
    if let [first, second] = wiki_links.as_slice() {
        if first.target == second.target && !first.target.is_empty() {
            kinds.push(SAME_LINK);
        } else if first.target.replace(['/', ' '], "_") == second.target.replace(['/', ' '], "_") {
            kinds.push(TWO_SPELLINGS);
        }
    }
    if let [first, second] = depends_on.as_slice() {
        kinds.push(if first == second {
            SAME_DEPENDENCY
        } else {
            TWO_DEPENDENCIES
        });
    }
    kinds
}

const SAME_LINK: &str = "one link twice";
const TWO_SPELLINGS: &str = "two spellings of a link";
const SAME_DEPENDENCY: &str = "one dependency twice";
const TWO_DEPENDENCIES: &str = "two dependencies";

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
fn petri_e2e_pbt_first_half() {
    check_half_of_the_drawn_vaults();
}

#[test]
fn petri_e2e_pbt_second_half() {
    check_half_of_the_drawn_vaults();
}

/// Half of the cases with fresh random input, so that two tests run them side
/// by side. Fewer than 128 cases can miss a kind that is demanded below.
fn check_half_of_the_drawn_vaults() {
    let config = ProptestConfig {
        failure_persistence: None,
        cases: ProptestConfig::default().cases.div_ceil(2).max(128),
        ..ProptestConfig::default()
    };
    let drawn: RefCell<BTreeMap<&str, usize>> = RefCell::default();
    TestRunner::new(config.clone())
        .run(
            &PetriRefState::sequential_strategy(5..20),
            |(state, operations, seen)| {
                for kind in operations.iter().flat_map(drawn_kinds) {
                    *drawn.borrow_mut().entry(kind).or_default() += 1;
                }
                PetriSUT::test_sequential(config.clone(), state, operations, seen);
                Ok(())
            },
        )
        .unwrap();
    let drawn = drawn.into_inner();
    println!("drawn blocks of each kind: {drawn:?}");
    let demanded: BTreeSet<&str> = LINK_KINDS
        .into_iter()
        .chain([SAME_LINK, TWO_SPELLINGS, SAME_DEPENDENCY, TWO_DEPENDENCIES])
        .collect();
    assert_eq!(
        drawn.keys().copied().collect::<BTreeSet<_>>(),
        demanded,
        "the generator never drew a kind"
    );
}

/// `rank_tasks` over one delegated and one own task takes a stored duration
/// exactly when it is a whole number of minutes, from one minute up to ten
/// years. `duration` is a property of the own task, the other names are
/// properties of the prototype. A refusal names the block and the property.
fn check_stored_duration(name: &str, stored: &HValue) {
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
    state.prototype_block = Some(RefPrototypeBlock {
        properties: BTreeMap::new(),
    });

    let mut blocks = PetriSUT::rebuild_blocks(&state);
    let holder = blocks
        .iter_mut()
        .find(|b| match name {
            "duration" => b.id == EntityUri::from_raw("canary_zzz"),
            _ => b.properties.contains_key("prototype_for"),
        })
        .unwrap();
    holder.set_property(name, stored.clone());
    let holder_id = holder.id.to_string();
    let outcome = rank_tasks(&blocks);
    let expected = match (name, stored) {
        (_, HValue::Float(m)) => ((1.0..=5_256_000.0).contains(m) && m.trunc() == *m).then_some(*m),
        ("default_duration_minutes", HValue::String(_)) => Some(60.0),
        _ => None,
    };
    if let Some(minutes) = expected {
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
        let Err(err) = outcome else {
            panic!("{name} = {stored:?} was accepted")
        };
        println!("refused: {err}");
        assert!(err.contains(name), "names no property: {err}");
        assert!(err.contains(&holder_id), "does not name {holder_id}: {err}");
    }
}

#[test]
fn stored_durations_are_whole_minutes_in_range() {
    let names = [
        "duration",
        "default_duration_minutes",
        "delegate_duration_minutes",
    ];
    let mut fixed: Vec<(&str, HValue)> = names
        .iter()
        .flat_map(|name| {
            [0.5, 22.5, -10.0, 0.0, 1.0, 5_256_000.0, 5_256_001.0]
                .map(|m| (*name, HValue::Float(m)))
        })
        .collect();
    for name in &names[1..] {
        fixed.push((name, HValue::String("=2.0 + 3.0".to_string())));
    }
    fixed.retain(|(name, stored)| {
        std::panic::catch_unwind(|| check_stored_duration(name, stored)).is_err()
    });
    assert!(fixed.is_empty(), "fixed cases that fail: {fixed:?}");
    let number = prop_oneof![
        (1u32..=5_256_000).prop_map(f64::from),
        (-20i32..=20).prop_map(|quarters| f64::from(quarters) / 4.0),
        proptest::num::f64::NORMAL,
    ]
    .prop_map(HValue::Float);
    let computed = (1u32..=500).prop_map(|m| HValue::String(format!("={m}.0 * 1.0")));
    let case = prop_oneof![
        3 => (prop::sample::select(names.to_vec()), number),
        1 => (prop::sample::select(names[1..].to_vec()), computed),
    ];
    proptest!(
        ProptestConfig { failure_persistence: None, ..ProptestConfig::default() },
        |((name, stored) in case)| check_stored_duration(name, &stored)
    );
}
