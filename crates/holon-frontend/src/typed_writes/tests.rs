use std::collections::BTreeMap;
use std::collections::BTreeSet;

use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use super::*;

const BLOCKS: [&str; 2] = ["a", "b"];

/// One thing that happens between editor and store.
#[derive(Debug, Clone, Copy)]
enum Event {
    /// Type a new letter at `at` (modulo the length).
    Insert {
        block: usize,
        at: usize,
        source: bool,
    },
    /// Delete the letter at `at`.
    Delete {
        block: usize,
        at: usize,
    },
    /// An operation on one block, or on all.
    Op {
        block: Option<usize>,
    },
    Accept {
        block: usize,
    },
    Refuse {
        block: usize,
    },
    /// The store fails, and nobody knows if it wrote.
    Fail {
        block: usize,
        wrote: bool,
    },
    Overdue {
        block: usize,
    },
    Leave {
        block: usize,
    },
    /// Another device types a letter into the stored text.
    Remote {
        block: usize,
        at: usize,
    },
    /// The editor takes over the stored text.
    Adopt {
        block: usize,
    },
}

fn event() -> impl Strategy<Value = Event> {
    let block = || 0..BLOCKS.len();
    prop_oneof![
        8 => (block(), 0..6usize, prop::bool::weighted(0.2))
            .prop_map(|(block, at, source)| Event::Insert { block, at, source }),
        3 => (block(), 0..6usize).prop_map(|(block, at)| Event::Delete { block, at }),
        2 => prop::option::weighted(0.7, block()).prop_map(|block| Event::Op { block }),
        5 => block().prop_map(|block| Event::Accept { block }),
        3 => block().prop_map(|block| Event::Refuse { block }),
        1 => (block(), any::<bool>()).prop_map(|(block, wrote)| Event::Fail { block, wrote }),
        1 => block().prop_map(|block| Event::Overdue { block }),
        1 => block().prop_map(|block| Event::Leave { block }),
        1 => (block(), 0..6usize).prop_map(|(block, at)| Event::Remote { block, at }),
        1 => block().prop_map(|block| Event::Adopt { block }),
    ]
}

/// What the store does with a write: the letters that `value` adds to
/// `before` go in, the letters that it lacks go out, others stay.
fn splice(stored: &str, before: &str, value: &str) -> String {
    let mut out: Vec<char> = stored
        .chars()
        .filter(|c| !before.contains(*c) || value.contains(*c))
        .collect();
    let mut previous = None;
    for c in value.chars() {
        if !before.contains(c) {
            let at = previous
                .and_then(|p| out.iter().position(|o| *o == p))
                .map_or(0, |i| i + 1);
            out.insert(at, c);
        }
        previous = Some(c);
    }
    out.into_iter().collect()
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum OpFate {
    Waits,
    Ran,
    Failed,
}

struct OpSeen {
    block: Option<usize>,
    /// The changes typed before the operation, in the blocks it touches.
    letters: Vec<Change>,
    /// How many texts were given up before the operation came.
    lost_before: usize,
    fate: OpFate,
}

/// One letter that a key put in or took out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Change {
    block: usize,
    letter: char,
    typed: bool,
}

#[derive(Default)]
struct World {
    writes: TypedWrites<usize, (), usize>,
    stored: [String; 2],
    editor: [String; 2],
    on_the_way: BTreeMap<usize, Typed<(), ()>>,
    ops: Vec<OpSeen>,
    changes: Vec<Change>,
    remote: BTreeSet<char>,
    given_up: Vec<UnsavedText>,
    /// Per key: what it changed, whether it is source, and its answers.
    keys: Vec<(Change, bool, Vec<bool>)>,
    /// Blocks whose write on the way was shown as overdue.
    shown: BTreeSet<usize>,
    adopted: bool,
    sends: usize,
    presses: usize,
    next_letter: u32,
}

fn index(block: &str) -> usize {
    BLOCKS.iter().position(|b| *b == block).unwrap()
}

/// Whether one of the lost texts shows this change.
fn names(lost: &[UnsavedText], change: &Change) -> bool {
    lost.iter().any(|text| {
        index(&text.block) == change.block
            && text.value.contains(change.letter) == change.typed
            && text.before.contains(change.letter) != change.typed
    })
}

impl World {
    fn letter(&mut self) -> char {
        self.next_letter += 1;
        char::from_u32(0x4e00 + self.next_letter).unwrap()
    }

    fn is_in(&self, change: &Change) -> bool {
        self.stored[change.block].contains(change.letter) == change.typed
    }

    fn is_given_up(&self, change: &Change) -> bool {
        names(&self.given_up, change)
    }

    fn perform(
        &mut self,
        steps: Steps<usize, (), usize>,
        answer: Option<bool>,
    ) -> Result<(), String> {
        for step in steps {
            match step {
                Step::Send(typed) => {
                    let block = index(&typed.block);
                    self.sends += 1;
                    for c in typed.value.chars().filter(|c| !typed.before.contains(*c)) {
                        if self.stored[block].contains(c) {
                            return Err(format!("the letter {c} is sent a second time"));
                        }
                    }
                    if self.on_the_way.insert(block, typed).is_some() {
                        return Err(format!("two writes of block {block} are on the way"));
                    }
                }
                Step::Run(op) => {
                    let waits = self.ops.iter().position(|o| o.fate == OpFate::Waits);
                    if waits != Some(op) {
                        return Err(format!("operation {op} overtakes {waits:?}"));
                    }
                    let known = &self.given_up[..self.ops[op].lost_before];
                    for change in &self.ops[op].letters {
                        if !self.is_in(change) && !names(known, change) {
                            return Err(format!("operation {op} runs without {change:?}"));
                        }
                    }
                    self.ops[op].fate = OpFate::Ran;
                }
                Step::Fail(op, unsaved) => {
                    let touched = self.ops[op].block;
                    if touched.is_some_and(|b| b != index(&unsaved.block)) {
                        return Err(format!("operation {op} fails for {unsaved:?}"));
                    }
                    self.ops[op].fate = OpFate::Failed;
                }
                Step::Answer(keys) => {
                    let ok = answer.ok_or("an answer to keys without one of the store")?;
                    for key in keys {
                        self.keys[key].2.push(ok);
                    }
                }
                Step::GiveUp(text) | Step::Doubt(text) => self.given_up.push(text),
            }
        }
        Ok(())
    }

    fn key(
        &mut self,
        block: usize,
        value: String,
        change: Change,
        source: bool,
    ) -> Result<(), String> {
        let before = std::mem::replace(&mut self.editor[block], value.clone());
        self.changes.push(change);
        self.keys.push((change, source, Vec::new()));
        let steps = self.writes.key(Typed {
            block: BLOCKS[block].to_string(),
            before,
            value,
            source,
            payload: (),
            keys: vec![self.keys.len() - 1],
        });
        self.perform(steps, None)
    }

    fn answer(&mut self, block: usize, accept: bool) -> Result<(), String> {
        let Some(write) = self.on_the_way.remove(&block) else {
            return Ok(());
        };
        self.shown.remove(&block);
        let steps = if accept {
            self.stored[block] = splice(&self.stored[block], &write.before, &write.value);
            for (change, source, _) in &self.keys {
                let carried = change.block == block
                    && write.value.contains(change.letter) == change.typed
                    && write.before.contains(change.letter) != change.typed;
                if carried && *source && !write.source {
                    return Err(format!("the write of {change:?} lost its source channel"));
                }
            }
            self.writes.accepted(BLOCKS[block])
        } else {
            self.writes.refused(BLOCKS[block])
        };
        self.perform(steps, Some(accept))
    }

    fn act(&mut self, event: Event) -> Result<(), String> {
        match event {
            Event::Insert { block, at, source } => {
                let letter = self.letter();
                let mut text: Vec<char> = self.editor[block].chars().collect();
                text.insert(at % (text.len() + 1), letter);
                let change = Change {
                    block,
                    letter,
                    typed: true,
                };
                self.key(block, text.into_iter().collect(), change, source)
            }
            Event::Delete { block, at } => {
                let mut text: Vec<char> = self.editor[block].chars().collect();
                if text.is_empty() {
                    return Ok(());
                }
                let letter = text.remove(at % text.len());
                let change = Change {
                    block,
                    letter,
                    typed: false,
                };
                self.key(block, text.into_iter().collect(), change, false)
            }
            Event::Op { block } => {
                let touches = match block {
                    Some(block) => Touches::Blocks([BLOCKS[block].to_string()].into()),
                    None => Touches::All,
                };
                let letters = self
                    .latest_changes()
                    .filter(|c| block.is_none_or(|b| b == c.block))
                    .collect();
                self.ops.push(OpSeen {
                    block,
                    letters,
                    lost_before: self.given_up.len(),
                    fate: OpFate::Waits,
                });
                self.presses += 1;
                let steps = self.writes.op(touches, self.ops.len() - 1);
                self.perform(steps, None)
            }
            Event::Accept { block } => self.answer(block, true),
            Event::Refuse { block } => self.answer(block, false),
            Event::Fail { block, wrote } => {
                let Some(write) = self.on_the_way.remove(&block) else {
                    return Ok(());
                };
                self.shown.remove(&block);
                if wrote {
                    self.stored[block] = splice(&self.stored[block], &write.before, &write.value);
                }
                let told = self.given_up.len();
                let steps = self.writes.uncertain(BLOCKS[block]);
                self.perform(steps, Some(false))?;
                if self.given_up.len() == told {
                    return Err(format!("nobody is told about {:?}", write.value));
                }
                Ok(())
            }
            Event::Overdue { block } => {
                let first = self.on_the_way.contains_key(&block) && self.shown.insert(block);
                let shown = self.writes.overdue(BLOCKS[block]).is_some();
                if shown != first {
                    return Err(format!("overdue block {block}: shown {shown}, due {first}"));
                }
                Ok(())
            }
            Event::Leave { block } => {
                self.presses += 1;
                let steps = self.writes.leave(Some(BLOCKS[1 - block]));
                self.perform(steps, None)
            }
            Event::Remote { block, at } => {
                let letter = self.letter();
                self.remote.insert(letter);
                let mut text: Vec<char> = self.stored[block].chars().collect();
                text.insert(at % (text.len() + 1), letter);
                self.stored[block] = text.into_iter().collect();
                Ok(())
            }
            Event::Adopt { block } => {
                self.adopted = true;
                self.editor[block] = self.stored[block].clone();
                Ok(())
            }
        }
    }

    /// The last word of the person on each letter.
    fn latest_changes(&self) -> impl Iterator<Item = Change> + use<> {
        let mut latest = BTreeMap::new();
        for change in &self.changes {
            latest.insert((change.block, change.letter), *change);
        }
        latest.into_values()
    }

    /// Close, then let the store answer everything, `refusals` times with no.
    fn close(&mut self, mut refusals: usize) -> Result<(), String> {
        self.presses += 1;
        let steps = self.writes.close();
        self.perform(steps, None)?;
        while let Some(block) = self.on_the_way.keys().next().copied() {
            let accept = refusals == 0;
            refusals = refusals.saturating_sub(1);
            self.answer(block, accept)?;
        }
        Ok(())
    }

    /// Whoever has no answer waits in the store or is counted as held back.
    fn check_held_back(&self) -> Result<(), String> {
        let keys = self.keys.iter().filter(|(_, _, a)| a.is_empty()).count();
        let ops = self.ops.iter().filter(|o| o.fate == OpFate::Waits).count();
        let (open, held_back) = (keys + ops, self.writes.held_back());
        if held_back > open || open > held_back + self.on_the_way.len() {
            return Err(format!(
                "{held_back} held back, {open} without an answer, {} on the way",
                self.on_the_way.len()
            ));
        }
        Ok(())
    }

    fn check_at_rest(&self) -> Result<(), String> {
        if !self.writes.unconfirmed().is_empty() {
            return Err(format!("text waits for nothing: {:?}", self.writes));
        }
        if let Some(op) = self.ops.iter().position(|o| o.fate == OpFate::Waits) {
            return Err(format!("operation {op} waits for nothing"));
        }
        for change in self.latest_changes() {
            let copies = self.stored[change.block].matches(change.letter).count();
            if copies > 1 {
                return Err(format!("{copies} copies of {change:?}"));
            }
            if !self.is_in(&change) && !self.is_given_up(&change) {
                return Err(format!("{change:?} is lost without a word"));
            }
        }
        for (n, (change, _, answers)) in self.keys.iter().enumerate() {
            match answers[..] {
                [true] => {}
                [false] => {}
                _ => return Err(format!("key {n} ({change:?}) has the answers {answers:?}")),
            }
        }
        if self.given_up.is_empty() && !self.adopted {
            for block in 0..BLOCKS.len() {
                let stored: String = self.stored[block]
                    .chars()
                    .filter(|c| !self.remote.contains(c))
                    .collect();
                if stored != self.editor[block] {
                    return Err(format!(
                        "block {block}: the store holds {stored}, the editor {}",
                        self.editor[block]
                    ));
                }
            }
        }
        // A key sends once, a press at most two times per block.
        let limit = self.keys.len() + 2 * BLOCKS.len() * self.presses;
        if self.sends > limit {
            return Err(format!(
                "{} sends, at most {limit} have a reason",
                self.sends
            ));
        }
        Ok(())
    }
}

fn run(events: &[Event], refusals_at_close: usize) -> Result<World, String> {
    let mut world = World::default();
    for event in events {
        world.act(*event)?;
        world.check_held_back()?;
    }
    world.close(refusals_at_close)?;
    world.check_at_rest()?;
    Ok(world)
}

fn insert(block: usize) -> Event {
    Event::Insert {
        block,
        at: usize::MAX,
        source: false,
    }
}

/// Each case reaches a state that the random events can miss.
fn fixed_cases() -> Vec<(&'static str, Vec<Event>, usize)> {
    use Event::*;
    let (key, no, yes) = (insert(0), Refuse { block: 0 }, Accept { block: 0 });
    let op = Op { block: Some(0) };
    vec![
        (
            "keys join while a write is on the way",
            vec![key, key, key, yes],
            0,
        ),
        (
            "a refused write joins the waiting keys",
            vec![key, key, no],
            0,
        ),
        ("a held text goes with the next key", vec![key, no, key], 0),
        ("refused at leave", vec![key, no, Leave { block: 0 }, no], 0),
        ("refused at close", vec![key, no], 9),
        ("an operation waits, then runs", vec![key, op, yes], 0),
        ("an operation fails with its text", vec![key, op, no, no], 0),
        (
            "undo fails with the text of one block",
            vec![key, insert(1), Op { block: None }, no, no],
            0,
        ),
        ("a key behind an operation", vec![key, op, key, no, no], 0),
        (
            "a store text replaces held letters",
            vec![key, no, Adopt { block: 0 }, key],
            0,
        ),
        (
            "a store text replaces letters on the way",
            vec![key, Adopt { block: 0 }, key, no],
            0,
        ),
        (
            "the store fails after it wrote",
            vec![
                key,
                op,
                key,
                Fail {
                    block: 0,
                    wrote: true,
                },
            ],
            0,
        ),
        (
            "the store fails before it wrote",
            vec![
                key,
                op,
                key,
                Fail {
                    block: 0,
                    wrote: false,
                },
            ],
            0,
        ),
        (
            "the answer is late",
            vec![key, Overdue { block: 0 }, key, Overdue { block: 0 }, yes],
            0,
        ),
        (
            "a keyword is typed and taken back",
            vec![
                key,
                Insert {
                    block: 0,
                    at: 0,
                    source: true,
                },
                Delete { block: 0, at: 0 },
                yes,
            ],
            0,
        ),
    ]
}

#[test]
fn typed_text_reaches_the_store_once_and_in_order() {
    for (name, events, refusals) in fixed_cases() {
        run(&events, refusals).unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    let seen = std::cell::RefCell::new([0usize; 5]);
    let mut runner = TestRunner::new(Config {
        cases: 4096,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(
            &(prop::collection::vec(event(), 1..60), 0..4usize),
            |(events, refusals)| {
                let world = run(&events, refusals).map_err(TestCaseError::fail)?;
                let mut seen = seen.borrow_mut();
                seen[0] += usize::from(world.sends < world.keys.len());
                seen[1] += usize::from(!world.given_up.is_empty());
                seen[2] += usize::from(world.ops.iter().any(|o| o.fate == OpFate::Ran));
                seen[3] += usize::from(world.ops.iter().any(|o| o.fate == OpFate::Failed));
                seen[4] += usize::from(world.given_up.is_empty() && !world.adopted);
                Ok(())
            },
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
    let seen = seen.into_inner();
    println!("joined, given up, op ran, op failed, compared with the editor: {seen:?}");
    assert!(
        seen.iter().all(|n| *n > 100),
        "too few cases of a kind: {seen:?}"
    );
}
