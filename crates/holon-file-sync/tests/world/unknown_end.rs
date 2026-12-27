//! Known limit: an Apply that changed the store ends After, so the core does
//! not know what its take-in wrote. A program pastes a copy of a line, with
//! its id and another word, above the line. The next take-in reads the id two
//! times; the word of the Apply can then stand two times at rest.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_file_sync::notice::Notice;

use super::disk::Fault;
use super::disk::SimDisk;
use super::format::read_outline;
use super::oracle::copied_words;
use super::oracle::words_in;
use super::sides::Rows;

pub const PASTED_ABOVE_UNKNOWN: &str = "a pasted line with the id of a line that an Apply with an unknown end wrote: its word stands two times";

/// The words of the second line with the id, and of the first one.
type Over = (BTreeSet<String>, BTreeSet<String>);

#[derive(Debug, Default)]
pub struct AfterApply {
    /// The text that the take-in read whose Apply changed the store and ended
    /// After; no take-in ended good since then.
    unknown: Option<String>,
    over: Vec<Over>,
}

impl AfterApply {
    /// An Apply of a take-in that read `read` changed the store.
    pub fn applied(&mut self, read: String, fault: Fault) {
        if fault == Fault::After {
            self.unknown = Some(read);
        }
    }

    /// An Apply of a take-in that read `read` ended Done; the store held
    /// `before`.
    pub fn landed(&mut self, read: &str, before: &Rows) {
        if let Some(unknown) = self.unknown.take() {
            self.over.extend(pasted_over(&unknown, read, before));
        }
    }

    pub fn crash(&mut self) {
        self.unknown = None;
    }

    /// The words that may stand one more time at this rest: each word of the
    /// first line stands or is in a kept copy that a notice names.
    pub fn permitted(
        &mut self,
        store: &[String],
        disk: &SimDisk,
        notices: &[Notice],
        told: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let mut times: BTreeMap<&str, usize> = BTreeMap::new();
        for word in store {
            *times.entry(word).or_default() += 1;
        }
        self.over
            .retain(|(second, _)| second.iter().any(|w| times.get(w.as_str()) >= Some(&2)));
        let copied = copied_words(disk, notices, told);
        let kept = |w: &String| times.contains_key(w.as_str()) || copied.contains(w);
        self.over
            .iter()
            .filter(|(_, first)| first.iter().all(kept))
            .flat_map(|(second, _)| second.iter().cloned())
            .collect()
    }
}

/// The ids that `read` has two times: the first line has other words, the
/// second line has the words that `unknown` and the store `before` have there.
fn pasted_over(unknown: &str, read: &str, before: &Rows) -> Vec<Over> {
    let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
    let read = lines(read);
    let mut out = Vec::new();
    for line in lines(unknown) {
        let Some(id) = &line.id else { continue };
        let wrote = words_in(&line.text);
        let at: Vec<_> = read.iter().filter(|l| l.id.as_ref() == Some(id)).collect();
        let [first, second] = at[..] else { continue };
        let uri = EntityUri::block(id);
        let stored = before.has(&uri) && words_in(before.text_of(&uri)) == wrote;
        let second_words = words_in(&second.text);
        if !wrote.is_empty() && stored && second_words == wrote && words_in(&first.text) != wrote {
            out.push((second_words, words_in(&first.text)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use holon_file_sync::notice::About;
    use holon_file_sync::notice::What;
    use holon_file_sync::types::FileKey;

    use super::super::case::page_id;
    use super::super::format::Outline;
    use super::super::format::OutlineLine;
    use super::super::format::write_outline;
    use super::super::oracle::Ledger;
    use super::*;

    fn text(lines: &[(&str, &str)]) -> String {
        let lines = lines
            .iter()
            .map(|(id, text)| OutlineLine {
                outside: Default::default(),
                depth: 0,
                text: text.to_string(),
                shown: None,
                id: Some(id.to_string()),
            })
            .collect();
        write_outline(&Outline {
            lines,
            ..Outline::default()
        })
    }

    /// One input of the check.
    struct Input {
        fault: Fault,
        good_take_in_between: bool,
        read: Vec<(&'static str, &'static str)>,
        copy: Option<bool>,
        at_rest: Vec<&'static str>,
    }

    fn q3() -> Input {
        Input {
            fault: Fault::After,
            good_take_in_between: false,
            read: vec![("u4", "w2"), ("u5", "w13"), ("u5", "w9")],
            copy: Some(true),
            at_rest: vec!["w2", "w9", "w9"],
        }
    }

    /// O8 at rest with the words that the known limit permits.
    fn red(input: Input) -> bool {
        let wrote = text(&[("u4", "w2"), ("u5", "w9")]);
        let before = Rows::of_text(&wrote, &page_id()).unwrap();
        let mut after = AfterApply::default();
        after.applied(wrote.clone(), input.fault);
        if input.good_take_in_between {
            after.landed(&wrote, &before);
        }
        after.landed(&text(&input.read), &before);
        let copy = FileKey::parse("page.kept-1.outline").unwrap();
        let mut disk = SimDisk::default();
        let mut notices = Vec::new();
        if let Some(noticed) = input.copy {
            disk.create(copy.as_str(), &text(&[("u5", "w13")]));
            if noticed {
                notices.push(Notice {
                    about: About::File(copy.clone()),
                    what: What::KeptCopy {
                        at: copy.clone(),
                        lost: Vec::new(),
                        page: None,
                        saved: None,
                    },
                    question: None,
                });
            }
        }
        let store: Vec<String> = input.at_rest.iter().map(|w| w.to_string()).collect();
        let mut copies = BTreeMap::new();
        for word in after.permitted(&store, &disk, &notices, &BTreeSet::new()) {
            *copies.entry(word).or_default() += 1;
        }
        let mut ledger = Ledger::default();
        ledger.copies = copies;
        ledger.check_copies("store", &store, "").is_err()
    }

    #[test]
    fn a_word_of_an_apply_with_an_unknown_end_stands_two_times_only_when_its_line_is_pasted_above()
    {
        assert!(!red(q3()));
        let cases = [
            (
                "no Apply After",
                Input {
                    fault: Fault::None,
                    ..q3()
                },
            ),
            (
                "Apply Before",
                Input {
                    fault: Fault::Before,
                    ..q3()
                },
            ),
            (
                "a good take-in since then",
                Input {
                    good_take_in_between: true,
                    ..q3()
                },
            ),
            ("the first word in no copy", Input { copy: None, ..q3() }),
            (
                "the first word in a copy without a notice",
                Input {
                    copy: Some(false),
                    ..q3()
                },
            ),
            (
                "the word three times",
                Input {
                    at_rest: vec!["w2", "w9", "w9", "w9"],
                    ..q3()
                },
            ),
            (
                "the id one time",
                Input {
                    read: vec![("u4", "w2"), ("u5", "w9")],
                    ..q3()
                },
            ),
            (
                "the second line has the other word",
                Input {
                    read: vec![("u4", "w2"), ("u5", "w9"), ("u5", "w13")],
                    at_rest: vec!["w2", "w13", "w13"],
                    ..q3()
                },
            ),
        ];
        for (name, input) in cases {
            assert!(red(input), "{name}: the check permits it");
        }
    }
}
