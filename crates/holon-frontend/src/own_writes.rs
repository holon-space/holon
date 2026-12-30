//! The texts one editor sent as writes of its line, and what a row of that
//! line may do to the editor while they are on their way.
//!
//! Rows of one line come in the order of the writes, but a row may be left
//! out. While a write is open only the last sent text is shown; once the last
//! write has its answer, one read of the line from the store says what the
//! editor shows.

#[cfg(feature = "pbt")]
use std::sync::atomic::AtomicU64;
#[cfg(feature = "pbt")]
use std::sync::atomic::Ordering;

#[cfg(feature = "pbt")]
static READS: AtomicU64 = AtomicU64::new(0);

/// How many reads all editors of this process asked for.
#[cfg(feature = "pbt")]
pub fn reads_asked() -> u64 {
    READS.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowVerdict {
    Show,
    /// The text of an earlier write of this editor.
    Drop,
    /// Another text while a write of this editor is open: the read after
    /// the last answer decides.
    Hold,
}

/// The right to show the text of one read, if nothing was typed since.
#[must_use]
#[derive(Debug)]
pub struct ReadTicket(u64);

#[derive(Debug, Default)]
pub struct OwnWrites {
    /// Oldest first. After a read, the text read is the last entry.
    sent: Vec<String>,
    /// Index in `sent` of the text of the last read.
    read_at: Option<usize>,
    open: usize,
    /// A write since the last read was refused: its text stays.
    refused: bool,
    /// A read is on its way.
    reading: bool,
    /// Grows with each sent text.
    typed: u64,
}

impl OwnWrites {
    pub fn sent(&mut self, text: String) {
        self.sent.push(text);
        self.open += 1;
        self.typed += 1;
        self.refused = false;
        self.reading = false;
    }

    /// The answer of one sent write. After the last answer, unless a write
    /// was refused, the line is read once.
    pub fn answered(&mut self, accepted: bool) -> Option<ReadTicket> {
        assert!(
            self.open > 0,
            "an answer came with no write of this editor open"
        );
        self.open -= 1;
        self.refused |= !accepted;
        if self.open > 0 || self.refused {
            return None;
        }
        if let Some(at) = self.read_at.take() {
            self.sent.drain(..=at);
        }
        self.reading = true;
        #[cfg(feature = "pbt")]
        READS.fetch_add(1, Ordering::Relaxed);
        Some(ReadTicket(self.typed))
    }

    /// The text that the read of `ticket` found. `true`: show it.
    pub fn read(&mut self, ticket: ReadTicket, text: &str) -> bool {
        if ticket.0 != self.typed || !self.reading {
            return false;
        }
        self.reading = false;
        self.sent.push(text.to_string());
        self.read_at = Some(self.sent.len() - 1);
        true
    }

    pub fn row(&mut self, text: &str) -> RowVerdict {
        let Some((last, earlier)) = self.sent.split_last() else {
            return RowVerdict::Show;
        };
        if text == last {
            if self.read_at == Some(earlier.len()) {
                self.forget();
            }
            return RowVerdict::Show;
        }
        if let Some(at) = earlier.iter().position(|sent| sent == text) {
            self.sent.drain(..=at);
            self.read_at = self.read_at.and_then(|read| read.checked_sub(at + 1));
            return RowVerdict::Drop;
        }
        if self.open > 0 || self.reading || self.refused {
            return RowVerdict::Hold;
        }
        self.forget();
        RowVerdict::Show
    }

    fn forget(&mut self) {
        self.sent.clear();
        self.read_at = None;
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[derive(Debug, Clone)]
    enum Step {
        Send(u8),
        Answer(bool),
        Read(u8),
        Row(u8),
    }

    fn text(n: u8) -> String {
        format!("t{n}")
    }

    proptest! {
        /// A row of a text sent before the last one is never shown while a
        /// later text of this editor may still come, and a read is shown only
        /// when no key came after its last answer. A refused write since the
        /// last sent text asks no read.
        #[test]
        fn an_earlier_sent_text_never_comes_back(steps in prop::collection::vec(
            prop_oneof![
                3 => (0u8..6).prop_map(Step::Send),
                2 => any::<bool>().prop_map(Step::Answer),
                1 => (0u8..6).prop_map(Step::Read),
                3 => (0u8..6).prop_map(Step::Row),
            ],
            0..40,
        )) {
            let mut own = OwnWrites::default();
            let mut ticket = None;
            let mut typed: Vec<String> = Vec::new();
            let mut refused = false;
            for step in steps {
                match step {
                    Step::Send(n) => {
                        own.sent(text(n));
                        typed.push(text(n));
                        refused = false;
                    }
                    Step::Answer(ok) if own.open > 0 => {
                        refused |= !ok;
                        let asked = own.answered(ok);
                        prop_assert!(asked.is_none() || own.open == 0);
                        prop_assert!(asked.is_none() || !refused, "a refused write asked a read");
                        ticket = asked.or(ticket);
                    }
                    Step::Answer(_) => {}
                    Step::Read(n) => {
                        if let Some(t) = ticket.take() {
                            let fresh = t.0 == own.typed;
                            let shown = own.read(t, &text(n));
                            prop_assert!(!shown || (fresh && own.open == 0));
                        }
                    }
                    Step::Row(n) => {
                        let row = text(n);
                        let open = own.open;
                        let verdict = own.row(&row);
                        if open > 0 && typed.last() != Some(&row) {
                            prop_assert_ne!(verdict, RowVerdict::Show);
                        }
                    }
                }
            }
        }
    }
}
