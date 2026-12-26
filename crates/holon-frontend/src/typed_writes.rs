//! The order of typed text on its way to the store.
//!
//! Of each block at most one write is on the way. Keys typed meanwhile join
//! into one waiting write, so its `before` is always the text the store was
//! last sent and not a text the store may refuse. [`TypedWrites`] is pure: an
//! event goes in, the [`Step`]s to perform come out.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;

/// Text that a person typed over `before`. `K` waits for the answer, `P` is
/// what the store needs besides the two texts.
#[derive(Debug, Clone)]
pub struct Typed<K, P> {
    pub block: String,
    pub before: String,
    pub value: String,
    /// The text is vault syntax that the store parses. Sticky when keys join:
    /// a keyword typed and taken back needs the parse to clear the task state.
    pub source: bool,
    pub payload: P,
    pub keys: Vec<K>,
}

/// Text that did not get into the store and is not sent again.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UnsavedText {
    pub block: String,
    pub before: String,
    pub value: String,
}

/// The blocks whose typed text an operation must come after.
#[derive(Debug, Clone)]
pub enum Touches {
    All,
    Blocks(HashSet<String>),
}

impl Touches {
    fn covers(&self, block: &str) -> bool {
        match self {
            Touches::All => true,
            Touches::Blocks(blocks) => blocks.contains(block),
        }
    }
}

#[derive(Debug)]
pub enum Step<K, P, O> {
    /// Send this write; its answer comes back through
    /// [`TypedWrites::accepted`], [`TypedWrites::refused`] or
    /// [`TypedWrites::uncertain`].
    Send(Typed<(), P>),
    /// Start the operation now, before any later step.
    Run(O),
    /// Do not start the operation: text it builds on is not in the store.
    Fail(O, UnsavedText),
    /// The answer that just arrived is the one for these keys.
    Answer(Vec<K>),
    /// Tell the person that this text is lost.
    GiveUp(UnsavedText),
    /// Tell the person that this text may be lost.
    Doubt(UnsavedText),
}

pub type Steps<K, P, O> = Vec<Step<K, P, O>>;

#[derive(Debug)]
struct Waiting<K, P> {
    typed: Typed<K, P>,
    /// Refused, and kept until a key, a leave, a close or an operation gives
    /// a reason to try again.
    held: bool,
    /// Something needs the text in the store now: no more holding.
    pressed: bool,
}

#[derive(Debug)]
struct OnTheWay<K, P> {
    typed: Typed<K, P>,
    pressed: bool,
    /// It was pressed when it was sent, so a refusal is final.
    last_try: bool,
    overdue: bool,
}

#[derive(Debug)]
enum Turn<K, P, O> {
    Text(Waiting<K, P>),
    Op(Touches, O),
}

#[derive(Debug)]
pub struct TypedWrites<K, P, O> {
    turns: VecDeque<Turn<K, P, O>>,
    on_the_way: HashMap<String, OnTheWay<K, P>>,
}

impl<K, P, O> Default for TypedWrites<K, P, O> {
    fn default() -> Self {
        Self {
            turns: VecDeque::new(),
            on_the_way: HashMap::new(),
        }
    }
}

impl<K, P> Typed<K, P> {
    fn unsaved(&self) -> UnsavedText {
        UnsavedText {
            block: self.block.clone(),
            before: self.before.clone(),
            value: self.value.clone(),
        }
    }

    /// `later` was typed on top of this text: one write for both.
    fn join(self, later: Self) -> Self {
        assert_eq!(self.value, later.before, "only adjoining texts join");
        let mut keys = self.keys;
        keys.extend(later.keys);
        Self {
            before: self.before,
            source: self.source || later.source,
            keys,
            ..later
        }
    }
}

impl<K, P: Clone, O> TypedWrites<K, P, O> {
    pub fn key(&mut self, typed: Typed<K, P>) -> Steps<K, P, O> {
        let mut steps = Vec::new();
        match self.last_open_text(&typed.block) {
            Some(at) if self.text(at).typed.value == typed.before => {
                let earlier = self.take_text(at);
                let joined = Waiting {
                    typed: earlier.typed.join(typed),
                    held: false,
                    pressed: earlier.pressed,
                };
                self.turns.insert(at, Turn::Text(joined));
            }
            open => {
                // The editor took another text from the store since, so no
                // later key can carry the held letters.
                if let Some(at) = open.filter(|at| self.text(*at).held) {
                    steps.push(Step::GiveUp(self.take_text(at).typed.unsaved()));
                }
                self.turns.push_back(Turn::Text(Waiting {
                    typed,
                    held: false,
                    pressed: false,
                }));
            }
        }
        self.advance(steps)
    }

    /// An operation starts after all typed text it touches and after every
    /// operation that already waits.
    pub fn op(&mut self, touches: Touches, op: O) -> Steps<K, P, O> {
        self.press(|block| touches.covers(block));
        self.turns.push_back(Turn::Op(touches, op));
        self.advance(Vec::new())
    }

    /// The caret is in `focused` now, so the person left every other block.
    pub fn leave(&mut self, focused: Option<&str>) -> Steps<K, P, O> {
        self.press(|block| Some(block) != focused);
        self.advance(Vec::new())
    }

    /// The store closes soon.
    pub fn close(&mut self) -> Steps<K, P, O> {
        self.press(|_| true);
        self.advance(Vec::new())
    }

    pub fn accepted(&mut self, block: &str) -> Steps<K, P, O> {
        let done = self.landed(block);
        self.advance(vec![Step::Answer(done.typed.keys)])
    }

    /// The store wrote nothing.
    pub fn refused(&mut self, block: &str) -> Steps<K, P, O> {
        let OnTheWay {
            mut typed,
            pressed,
            last_try,
            ..
        } = self.landed(block);
        let next = self.first_open_text(block);
        if let Some(at) = next.filter(|at| self.text(*at).typed.before == typed.value) {
            let later = self.take_text(at);
            let joined = Waiting {
                typed: typed.join(later.typed),
                held: false,
                pressed: pressed || later.pressed,
            };
            self.turns.insert(at, Turn::Text(joined));
            return self.advance(Vec::new());
        }
        if next.is_some() || last_try {
            let unsaved = typed.unsaved();
            return self.end(typed.keys, unsaved.clone(), Step::GiveUp(unsaved));
        }
        let steps = if pressed {
            Vec::new()
        } else {
            vec![Step::Answer(std::mem::take(&mut typed.keys))]
        };
        self.turns.push_front(Turn::Text(Waiting {
            typed,
            held: !pressed,
            pressed,
        }));
        self.advance(steps)
    }

    /// Nobody knows if the store wrote. Sending the text again could put its
    /// letters in two times.
    pub fn uncertain(&mut self, block: &str) -> Steps<K, P, O> {
        let typed = self.landed(block).typed;
        let unsaved = typed.unsaved();
        self.end(typed.keys, unsaved.clone(), Step::Doubt(unsaved))
    }

    /// The keys get their answer, and no operation runs on the missing text.
    fn end(&mut self, keys: Vec<K>, unsaved: UnsavedText, told: Step<K, P, O>) -> Steps<K, P, O> {
        let mut steps = vec![Step::Answer(keys), told];
        steps.extend(self.fail_ops_on(&unsaved));
        self.advance(steps)
    }

    /// The limit passed without an answer. The write stays on the way: only
    /// its answer tells if the letters are in. Returns the text to show, once.
    pub fn overdue(&mut self, block: &str) -> Option<UnsavedText> {
        let write = self.on_the_way.get_mut(block)?;
        (!std::mem::replace(&mut write.overdue, true)).then(|| write.typed.unsaved())
    }

    /// The keys whose text the write on the way for `block` carries, oldest
    /// first. Empty when a refusal has answered them.
    pub fn keys_on_the_way(&self, block: &str) -> &[K] {
        &self.on_the_way[block].typed.keys
    }

    /// All text that the store has not confirmed, oldest first in each block.
    pub fn unconfirmed(&self) -> Vec<UnsavedText> {
        let waiting = self.turns.iter().filter_map(|turn| match turn {
            Turn::Text(waiting) => Some(waiting.typed.unsaved()),
            Turn::Op(..) => None,
        });
        self.on_the_way
            .values()
            .map(|write| write.typed.unsaved())
            .chain(waiting)
            .collect()
    }

    /// Keys and operations without a call of their own into the store: they
    /// wait here, or an earlier key of the same write has the call.
    pub fn held_back(&self) -> usize {
        let waiting = self.turns.iter().map(|turn| match turn {
            Turn::Text(waiting) => waiting.typed.keys.len(),
            Turn::Op(..) => 1,
        });
        let joined = self
            .on_the_way
            .values()
            .map(|write| write.typed.keys.len().saturating_sub(1));
        waiting.chain(joined).sum()
    }

    fn landed(&mut self, block: &str) -> OnTheWay<K, P> {
        self.on_the_way
            .remove(block)
            .unwrap_or_else(|| panic!("an answer for {block}, which has no write on the way"))
    }

    fn text(&self, at: usize) -> &Waiting<K, P> {
        match &self.turns[at] {
            Turn::Text(waiting) => waiting,
            Turn::Op(..) => panic!("turn {at} is an operation, not text"),
        }
    }

    fn take_text(&mut self, at: usize) -> Waiting<K, P> {
        match self.turns.remove(at) {
            Some(Turn::Text(waiting)) => waiting,
            _ => panic!("turn {at} is not text"),
        }
    }

    /// The last waiting text of `block`, unless an operation on the block
    /// waits behind it.
    fn last_open_text(&self, block: &str) -> Option<usize> {
        let at = self.turns.iter().rposition(|turn| turn.concerns(block))?;
        matches!(self.turns[at], Turn::Text(_)).then_some(at)
    }

    /// The first waiting text of `block`, unless an operation on the block
    /// waits before it.
    fn first_open_text(&self, block: &str) -> Option<usize> {
        let at = self.turns.iter().position(|turn| turn.concerns(block))?;
        matches!(self.turns[at], Turn::Text(_)).then_some(at)
    }

    fn press(&mut self, covers: impl Fn(&str) -> bool) {
        for (block, write) in &mut self.on_the_way {
            write.pressed |= covers(block);
        }
        for turn in &mut self.turns {
            match turn {
                Turn::Text(waiting) if covers(&waiting.typed.block) => {
                    waiting.pressed = true;
                    waiting.held = false;
                }
                _ => {}
            }
        }
    }

    fn fail_ops_on(&mut self, unsaved: &UnsavedText) -> Steps<K, P, O> {
        let mut failed = Vec::new();
        for turn in std::mem::take(&mut self.turns) {
            match turn {
                Turn::Op(touches, op) if touches.covers(&unsaved.block) => {
                    failed.push(Step::Fail(op, unsaved.clone()))
                }
                turn => self.turns.push_back(turn),
            }
        }
        failed
    }

    /// Start every turn that waits for nothing any more, in order.
    fn advance(&mut self, mut steps: Steps<K, P, O>) -> Steps<K, P, O> {
        let mut op_waits = false;
        for turn in std::mem::take(&mut self.turns) {
            let waits = match &turn {
                Turn::Text(waiting) => {
                    waiting.held
                        || self.on_the_way.contains_key(&waiting.typed.block)
                        || self.turns.iter().any(|t| t.concerns(&waiting.typed.block))
                }
                // Text that waits has a write on the way or an operation before
                // it.
                Turn::Op(touches, _) => {
                    op_waits || self.on_the_way.keys().any(|block| touches.covers(block))
                }
            };
            if waits {
                op_waits |= matches!(turn, Turn::Op(..));
                self.turns.push_back(turn);
                continue;
            }
            match turn {
                Turn::Op(_, op) => steps.push(Step::Run(op)),
                Turn::Text(Waiting { typed, pressed, .. }) => {
                    steps.push(Step::Send(Typed {
                        block: typed.block.clone(),
                        before: typed.before.clone(),
                        value: typed.value.clone(),
                        source: typed.source,
                        payload: typed.payload.clone(),
                        keys: Vec::new(),
                    }));
                    self.on_the_way.insert(
                        typed.block.clone(),
                        OnTheWay {
                            typed,
                            pressed,
                            last_try: pressed,
                            overdue: false,
                        },
                    );
                }
            }
        }
        steps
    }
}

impl<K, P, O> Turn<K, P, O> {
    fn concerns(&self, block: &str) -> bool {
        match self {
            Turn::Text(waiting) => waiting.typed.block == block,
            Turn::Op(touches, _) => touches.covers(block),
        }
    }
}

mod queue;
pub mod unsaved_text;
pub use queue::KEEP_ACCEPTED;
pub use queue::StoreBroken;
pub use queue::TypedNotice;
pub(crate) use queue::WriteQueue;

#[cfg(test)]
mod tests;
