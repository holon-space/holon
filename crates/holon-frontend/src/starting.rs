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

/// Empty while no start runs. Clones share the place.
#[derive(Clone, Debug, Default)]
pub struct Starting(Mutable<Option<StartStep>>);

impl Starting {
    pub fn runs(&self, step: StartStep) {
        self.0.set_neq(Some(step));
    }

    /// The pages are there, or the start failed.
    pub fn ended(&self) {
        self.0.set_neq(None);
    }

    pub fn signal(&self) -> impl Signal<Item = Option<StartStep>> + Unpin + use<> {
        self.0.signal()
    }
}
