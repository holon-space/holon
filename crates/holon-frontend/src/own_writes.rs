//! The texts one editor sent as writes of its line, and what a row of that
//! line may do to the editor while they are on their way.
//!
//! Rows of one line come in the order of the writes, but a row may be left
//! out, and a row from before the first write may still come after it. While a
//! write is open only the last sent text is shown; a foreign row
//! that came meanwhile is held, and once the last write has its answer, one
//! read of the line from the store says what the editor shows.

#[cfg(feature = "pbt")]
use std::sync::atomic::AtomicU64;
#[cfg(feature = "pbt")]
use std::sync::atomic::Ordering;

#[cfg(feature = "pbt")]
static READS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "pbt")]
static LAST_ANSWERS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "pbt")]
static ROWS_HELD: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "pbt")]
static OPEN: AtomicU64 = AtomicU64::new(0);

/// How many reads all editors of this process asked for.
#[cfg(feature = "pbt")]
pub fn reads_asked() -> u64 {
    READS.load(Ordering::Relaxed)
}

/// How many foreign rows all editors of this process held.
#[cfg(feature = "pbt")]
pub fn rows_held() -> u64 {
    ROWS_HELD.load(Ordering::Relaxed)
}

/// How many writes of all editors of this process wait for their answer.
#[cfg(feature = "pbt")]
pub fn writes_open() -> u64 {
    OPEN.load(Ordering::Relaxed)
}

/// How many answers of all editors of this process left no write open.
#[cfg(feature = "pbt")]
pub fn last_answers() -> u64 {
    LAST_ANSWERS.load(Ordering::Relaxed)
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
    /// Oldest first; the first entry is the text shown before them. After a
    /// read, the text read is the last entry.
    sent: Vec<String>,
    /// Index in `sent` of the text of the last read.
    read_at: Option<usize>,
    open: usize,
    /// A write since the last read was refused: its text stays.
    refused: bool,
    /// A read is on its way.
    reading: bool,
    /// A foreign row was held and no read shows it yet.
    held_foreign: bool,
    /// Grows with each sent text.
    typed: u64,
}

impl OwnWrites {
    /// `shown`: the text of the editor before this key.
    pub fn sent(&mut self, shown: &str, text: String) {
        if self.sent.is_empty() {
            self.sent.push(shown.to_string());
        }
        self.sent.push(text);
        #[cfg(feature = "pbt")]
        OPEN.fetch_add(1, Ordering::Relaxed);
        self.open += 1;
        self.typed += 1;
        self.refused = false;
        self.held_foreign |= self.reading;
        self.reading = false;
    }

    /// The answer of one sent write. After the last answer, unless a write
    /// was refused, the line is read once if a foreign row was held.
    pub fn answered(&mut self, accepted: bool) -> Option<ReadTicket> {
        assert!(
            self.open > 0,
            "an answer came with no write of this editor open"
        );
        self.open -= 1;
        #[cfg(feature = "pbt")]
        OPEN.fetch_sub(1, Ordering::Relaxed);
        self.refused |= !accepted;
        #[cfg(feature = "pbt")]
        {
            if self.open == 0 {
                LAST_ANSWERS.fetch_add(1, Ordering::Relaxed);
            }
        }
        if self.open > 0 || self.refused || !self.held_foreign {
            return None;
        }
        self.held_foreign = false;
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

    /// A write since the last sent text was refused.
    pub fn refused(&self) -> bool {
        self.refused
    }

    pub fn row(&mut self, text: &str) -> RowVerdict {
        let Some((last, earlier)) = self.sent.split_last() else {
            return RowVerdict::Show;
        };
        // The store cuts the blanks at the ends of a sent text.
        let own = |sent: &String| {
            sent == text
                || holon_api::content_canonical::canonicalize_stored_content(sent, false) == text
        };
        if own(last) {
            if self.read_at == Some(earlier.len()) {
                self.forget();
            }
            return RowVerdict::Show;
        }
        if let Some(at) = earlier.iter().position(own) {
            self.sent.drain(..=at);
            self.read_at = self.read_at.and_then(|read| read.checked_sub(at + 1));
            return RowVerdict::Drop;
        }
        if self.open > 0 || self.reading || self.refused {
            self.held_foreign = true;
            #[cfg(feature = "pbt")]
            ROWS_HELD.fetch_add(1, Ordering::Relaxed);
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
        /// A key; `true`: its text ends in a blank.
        Send(bool),
        Answer(bool),
        Read(u8),
        /// A row of a sent text that may still come, in write order; `true`:
        /// with the end blank cut as the store cuts it.
        Own(u8, bool),
        Foreign(u8),
    }

    proptest! {
        /// No read while a write is open, at most one read per last answer.
        /// Rows of own texts, also with the end blanks cut, are never held and
        /// ask no read; a row of an earlier text, or of the text shown before
        /// the first of them, is dropped. A foreign row that
        /// came while a write was open, a read was on its way or a write was
        /// refused asks exactly one read at the next last accepted answer; a
        /// read is shown only when no key came after its last answer.
        #[test]
        fn an_earlier_sent_text_never_comes_back(steps in prop::collection::vec(
            prop_oneof![
                3 => any::<bool>().prop_map(Step::Send),
                3 => any::<bool>().prop_map(Step::Answer),
                1 => (0u8..6).prop_map(Step::Read),
                3 => (any::<u8>(), any::<bool>()).prop_map(|(k, cut)| Step::Own(k, cut)),
                1 => (0u8..3).prop_map(Step::Foreign),
            ],
            0..40,
        )) {
            let mut own = OwnWrites::default();
            let mut ticket = None;
            let mut keys = 0u32;
            let mut open = 0usize;
            let mut refused = false;
            let mut reading = false;
            let mut foreign_held = false;
            let (mut reads, mut last_answers) = (0usize, 0usize);
            // The text shown before the first of them, then the sent texts,
            // whose rows may still come.
            let mut coming: Vec<String> = Vec::new();
            let mut shown = String::new();
            // The text of the last shown read while it is in `coming`.
            let mut read_text: Option<String> = None;
            for step in steps {
                match step {
                    Step::Send(blank) => {
                        keys += 1;
                        let text = if blank { format!("t{keys} ") } else { format!("t{keys}") };
                        own.sent(&shown, text.clone());
                        if coming.is_empty() {
                            coming.push(shown.clone());
                        }
                        coming.push(text.clone());
                        shown = text;
                        open += 1;
                        refused = false;
                        foreign_held |= reading;
                        reading = false;
                    }
                    Step::Answer(ok) if open > 0 => {
                        open -= 1;
                        refused |= !ok;
                        let wanted = open == 0 && !refused && foreign_held;
                        let asked = own.answered(ok);
                        prop_assert!(asked.is_none() || open == 0, "a read while a write is open");
                        last_answers += usize::from(open == 0);
                        reads += usize::from(asked.is_some());
                        prop_assert!(reads <= last_answers, "{} reads for {} last answers", reads, last_answers);
                        prop_assert_eq!(asked.is_some(), wanted, "a read iff a foreign row waits");
                        if wanted {
                            // The read asked forgets what came up to the last read.
                            if let Some(at) = read_text
                                .take()
                                .and_then(|r| coming.iter().position(|c| *c == r))
                            {
                                coming.drain(..=at);
                            }
                            foreign_held = false;
                            reading = true;
                            ticket = asked;
                        }
                    }
                    Step::Answer(_) => {}
                    Step::Read(n) => {
                        if let Some(t) = ticket.take() {
                            let text = format!("r{n}");
                            let read = own.read(t, &text);
                            prop_assert_eq!(read, reading, "a read is shown iff no key came since");
                            if read {
                                reading = false;
                                coming = vec![text.clone()];
                                read_text = Some(text.clone());
                                shown = text;
                            }
                        }
                    }
                    Step::Own(k, cut) => {
                        if coming.is_empty() {
                            continue;
                        }
                        let at = usize::from(k) % coming.len();
                        let row = if cut {
                            holon_api::content_canonical::canonicalize_stored_content(&coming[at], false)
                        } else {
                            coming[at].clone()
                        };
                        let verdict = own.row(&row);
                        if at + 1 == coming.len() {
                            prop_assert_eq!(verdict, RowVerdict::Show, "the row of the last text {:?}", row);
                            coming.drain(..at);
                            if read_text.as_ref() == coming.last() {
                                read_text = None;
                            }
                            shown = row;
                        } else {
                            prop_assert_eq!(verdict, RowVerdict::Drop, "the row of an earlier text {:?}", row);
                            if read_text
                                .as_ref()
                                .is_some_and(|r| coming[..=at].contains(r))
                            {
                                read_text = None;
                            }
                            coming.drain(..=at);
                        }
                    }
                    Step::Foreign(n) => {
                        let text = format!("f{n}");
                        // The text shown before the first key: a row of it.
                        if coming.contains(&text) {
                            continue;
                        }
                        let verdict = own.row(&text);
                        if open > 0 || reading || refused {
                            prop_assert_eq!(verdict, RowVerdict::Hold);
                            foreign_held = true;
                        } else {
                            prop_assert_eq!(verdict, RowVerdict::Show);
                            coming.clear();
                            read_text = None;
                            shown = text;
                        }
                    }
                }
            }
        }
    }
}
