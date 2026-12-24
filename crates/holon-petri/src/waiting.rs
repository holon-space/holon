//! Which open task waits for which targets, and why.
//!
//! [`WaitGraph`] holds one node per block, so that a session can follow single
//! block changes. A change costs the open tasks that the block, its next
//! sibling and the tasks waiting for it wait for in turn, not the whole vault.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::ops::Bound;
use std::rc::Rc;

use holon_api::Value;
use holon_api::block::Block;
use holon_api::types::TaskState;

use crate::PetriError;
use crate::distinct;
use crate::parse_content_prefixes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingTask {
    pub block_id: String,
    pub label: String,
    /// Never empty.
    pub open_targets: Vec<OpenTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTarget {
    pub block_id: String,
    pub reason: WaitReason,
}

/// Why a target keeps a task waiting. Only `OpenTask` ends when somebody does
/// a task; the others need a change of the requirement or of its target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitReason {
    OpenTask,
    TargetMissing,
    TargetWithoutState,
    /// The target also waits for this task. `members` are all tasks that wait
    /// for each other here, sorted by id.
    Circle {
        members: Vec<String>,
    },
}

impl WaitReason {
    /// The name in an answer to a program.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenTask => "open_task",
            Self::TargetMissing => "target_missing",
            Self::TargetWithoutState => "target_without_state",
            Self::Circle { .. } => "circle",
        }
    }

    /// Empty for each reason but a circle.
    pub fn circle_members(&self) -> &[String] {
        match self {
            Self::Circle { members } => members,
            Self::OpenTask | Self::TargetMissing | Self::TargetWithoutState => &[],
        }
    }
}

/// What a block is for the tasks that wait for it. `K` orders siblings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitNode<K> {
    WithoutState,
    /// It ends with an answer, whatever it requires itself.
    OpenQuestion(Place<K>),
    Task(WaitTask<K>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitTask<K> {
    done: bool,
    requires: Vec<String>,
    after_sibling: bool,
    place: Place<K>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place<K> {
    parent: String,
    order: K,
}

impl<K> WaitNode<K> {
    /// `None` for a block that a `>` task behind it skips.
    fn place(&self) -> Option<&Place<K>> {
        match self {
            Self::WithoutState => None,
            Self::OpenQuestion(place) => Some(place),
            Self::Task(task) => Some(&task.place),
        }
    }

    pub fn of(block: &Block, order: K) -> Result<Self, PetriError> {
        let Some(state) = stored_task_state(block)? else {
            return Ok(Self::WithoutState);
        };
        let place = Place {
            parent: block.parent_id.to_string(),
            order,
        };
        if state.is_open_question() {
            return Ok(Self::OpenQuestion(place));
        }
        let (_, after_sibling, _, _) = parse_content_prefixes(&block.content);
        Ok(Self::Task(WaitTask {
            done: state.is_done(),
            requires: distinct(block.requires.iter().map(|id| id.to_string())),
            after_sibling,
            place,
        }))
    }
}

/// `None` for a block that is no task.
pub(crate) fn stored_task_state(block: &Block) -> Result<Option<TaskState>, PetriError> {
    let refused = |field: &str, detail: String| PetriError::UnexpectedPropertyType {
        block_id: block.id.to_string(),
        field: field.to_string(),
        detail,
    };
    let keyword = match block.properties.get("task_state") {
        None => return Ok(None),
        Some(Value::String(keyword)) => keyword,
        Some(other) => return Err(refused("task_state", format!("{other:?}"))),
    };
    TaskState::from_stored(keyword, block.properties.get("task_state_category"))
        .map(Some)
        .map_err(|detail| refused("task_state_category", detail))
}

/// The members of the circle that each task in one belongs to.
type Circles = HashMap<String, Rc<Vec<String>>>;

pub struct WaitGraph<K> {
    nodes: HashMap<String, WaitNode<K>>,
    siblings: HashMap<String, BTreeSet<(K, String)>>,
    required_by: HashMap<String, BTreeSet<String>>,
}

impl<K> Default for WaitGraph<K> {
    fn default() -> Self {
        Self {
            nodes: HashMap::new(),
            siblings: HashMap::new(),
            required_by: HashMap::new(),
        }
    }
}

impl<K: Ord + Clone> WaitGraph<K> {
    /// Sets what `id` is; `None` when the block does not exist.
    pub fn set(&mut self, id: &str, node: Option<WaitNode<K>>) {
        let old = self.nodes.remove(id);
        if let Some(place) = old.as_ref().and_then(WaitNode::place) {
            let list = self.siblings.get_mut(&place.parent).unwrap();
            assert!(list.remove(&(place.order.clone(), id.to_string())));
            if list.is_empty() {
                self.siblings.remove(&place.parent);
            }
        }
        if let Some(WaitNode::Task(old)) = &old {
            for target in &old.requires {
                let tasks = self.required_by.get_mut(target).unwrap();
                tasks.remove(id);
                if tasks.is_empty() {
                    self.required_by.remove(target);
                }
            }
        }
        if let Some(place) = node.as_ref().and_then(WaitNode::place) {
            let list = self.siblings.entry(place.parent.clone()).or_default();
            list.insert((place.order.clone(), id.to_string()));
        }
        if let Some(WaitNode::Task(new)) = &node {
            for target in &new.requires {
                let tasks = self.required_by.entry(target.clone()).or_default();
                tasks.insert(id.to_string());
            }
        }
        self.nodes.extend(node.map(|node| (id.to_string(), node)));
    }

    /// [`set`](Self::set), and the open targets of each task that the change
    /// can reach. A task that waits for nothing now has an empty list.
    pub fn change(
        &mut self,
        id: &str,
        node: Option<WaitNode<K>>,
    ) -> BTreeMap<String, Vec<OpenTarget>> {
        if self.nodes.get(id) == node.as_ref() {
            return BTreeMap::new();
        }
        let mut near = BTreeSet::from([id.to_string()]);
        for node in [self.nodes.get(id), node.as_ref()] {
            if let Some(place) = node.and_then(WaitNode::place) {
                near.extend(self.next_sibling(id, place));
            }
        }
        let mut reached = near.clone();
        reached.extend(self.required_by.get(id).into_iter().flatten().cloned());
        reached.extend(self.circles(&near).into_keys());
        self.set(id, node);
        reached.extend(self.circles(&near).into_keys());

        let circles = self.circles(&reached);
        reached
            .into_iter()
            .map(|task| {
                let targets = self.open_targets(&task, &circles);
                (task, targets)
            })
            .collect()
    }

    /// Each open task that waits, with its open targets.
    pub fn waiting(&self) -> BTreeMap<String, Vec<OpenTarget>> {
        let circles = self.circles(self.nodes.keys());
        self.nodes
            .keys()
            .map(|id| (id.clone(), self.open_targets(id, &circles)))
            .filter(|(_, targets)| !targets.is_empty())
            .collect()
    }

    /// The targets of a task, done ones too: what it requires, then the task
    /// or open question before it when its text starts with `>`. Each target
    /// once, because two arcs of a transition never bind one token.
    pub(crate) fn targets(&self, id: &str) -> Vec<String> {
        let Some(WaitNode::Task(task)) = self.nodes.get(id) else {
            return Vec::new();
        };
        let mut targets = task.requires.clone();
        if task.after_sibling {
            let end = (task.place.order.clone(), id.to_string());
            let before = self.siblings[&task.place.parent].range(..end).next_back();
            targets.extend(
                before
                    .map(|(_, sibling)| sibling.clone())
                    .filter(|sibling| !task.requires.contains(sibling)),
            );
        }
        targets
    }

    fn open_targets(&self, id: &str, circles: &Circles) -> Vec<OpenTarget> {
        if !self.is_open_task(id) {
            return Vec::new();
        }
        let reason = |target: &str| match self.nodes.get(target) {
            None => Some(WaitReason::TargetMissing),
            Some(WaitNode::WithoutState) => Some(WaitReason::TargetWithoutState),
            Some(WaitNode::OpenQuestion(_)) => Some(WaitReason::OpenTask),
            Some(WaitNode::Task(task)) if task.done => None,
            Some(WaitNode::Task(_)) => Some(match circles.get(id) {
                Some(members) if members.iter().any(|member| member == target) => {
                    WaitReason::Circle {
                        members: members.to_vec(),
                    }
                }
                _ => WaitReason::OpenTask,
            }),
        };
        self.targets(id)
            .into_iter()
            .filter_map(|block_id| {
                let reason = reason(&block_id)?;
                Some(OpenTarget { block_id, reason })
            })
            .collect()
    }

    fn is_open_task(&self, id: &str) -> bool {
        matches!(self.nodes.get(id), Some(WaitNode::Task(task)) if !task.done)
    }

    fn next_sibling(&self, id: &str, place: &Place<K>) -> Option<String> {
        let start = (place.order.clone(), id.to_string());
        self.siblings
            .get(&place.parent)?
            .range((Bound::Excluded(start), Bound::Unbounded))
            .next()
            .map(|(_, sibling)| sibling.clone())
    }

    fn open_tasks_awaited(&self, id: &str) -> Vec<String> {
        let mut targets = self.targets(id);
        targets.retain(|target| self.is_open_task(target));
        targets
    }

    /// The circles in all that `roots` wait for (Tarjan). A loop with its own
    /// stack, because a list of `>` tasks can be longer than the call stack.
    fn circles<'a>(&self, roots: impl IntoIterator<Item = &'a String>) -> Circles {
        struct Visit {
            id: String,
            targets: Vec<String>,
            waits_for_itself: bool,
            low: usize,
        }
        let mut circles = Circles::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut unassigned: Vec<String> = Vec::new();
        let mut assigned: BTreeSet<String> = BTreeSet::new();
        for root in roots {
            let mut path: Vec<Visit> = Vec::new();
            let mut enter = Some(root.clone()).filter(|id| self.is_open_task(id));
            loop {
                if let Some(id) = enter.take()
                    && !index.contains_key(&id)
                {
                    let low = index.len();
                    index.insert(id.clone(), low);
                    unassigned.push(id.clone());
                    let targets = self.open_tasks_awaited(&id);
                    path.push(Visit {
                        waits_for_itself: targets.contains(&id),
                        id,
                        targets,
                        low,
                    });
                }
                let Some(visit) = path.last_mut() else { break };
                if let Some(target) = visit.targets.pop() {
                    match index.get(&target) {
                        None => enter = Some(target),
                        Some(_) if assigned.contains(&target) => {}
                        Some(&seen) => visit.low = visit.low.min(seen),
                    }
                    continue;
                }
                let visit = path.pop().unwrap();
                if let Some(waiter) = path.last_mut() {
                    waiter.low = waiter.low.min(visit.low);
                }
                if visit.low == index[&visit.id] {
                    let start = unassigned.iter().rposition(|id| *id == visit.id).unwrap();
                    let mut members = unassigned.split_off(start);
                    assigned.extend(members.iter().cloned());
                    if members.len() > 1 || visit.waits_for_itself {
                        members.sort();
                        let members = Rc::new(members);
                        circles.extend(members.iter().map(|id| (id.clone(), members.clone())));
                    }
                }
            }
        }
        circles
    }
}
