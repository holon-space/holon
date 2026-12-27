//! The place "starting" of a Holon process: the step that its start runs now.

use futures_signals::signal::Mutable;
use futures_signals::signal::Signal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartStep {
    /// Opens the store and the services.
    Opening,
    /// Brings the pages of two paired devices together.
    Joining,
    /// Reads the files of the vault.
    ReadingFiles,
}

#[derive(Debug, Default)]
struct Steps {
    named: Vec<StartStep>,
    ended: bool,
}

/// Empty while no start runs. Clones share the place.
#[derive(Clone, Debug, Default)]
pub struct Starting(Mutable<Steps>);

impl Starting {
    pub fn runs(&self, step: StartStep) {
        let mut steps = self.0.lock_mut();
        if steps.ended {
            *steps = Steps::default();
        }
        if steps.named.last() != Some(&step) {
            steps.named.push(step);
        }
    }

    /// The pages are there, or the start failed.
    pub fn ended(&self) {
        self.0.lock_mut().ended = true;
    }

    /// The step that runs now. A reader can miss a short one.
    pub fn signal(&self) -> impl Signal<Item = Option<StartStep>> + Unpin + use<> {
        self.0.signal_ref(|steps| {
            let now = steps.named.last().copied();
            now.filter(|_| !steps.ended)
        })
    }

    /// Every step of the latest start in its order, once that start ended.
    pub fn all_steps(&self) -> impl Signal<Item = Option<Vec<StartStep>>> + Unpin + use<> {
        self.0.signal_ref(|steps| {
            (steps.ended && !steps.named.is_empty()).then(|| steps.named.clone())
        })
    }
}
