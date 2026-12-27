//! The answers of the user, and the files that Holon or the disk refuses, in a
//! vault with several files.

use holon_file_sync::decide::Asked;
use holon_file_sync::notice::Answer as Given;
use holon_file_sync::notice::By;
use holon_file_sync::notice::Choice;

use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Stats;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";

impl Files {
    pub(super) fn remember_questions(&mut self) {
        for question in self.stands.iter().filter_map(|n| n.question.clone()) {
            if self.asked.iter().any(|(old, ..)| *old == question) {
                continue;
            }
            let page = match &question.asked {
                Asked::Page(page) => Some(page.id().to_string()),
                Asked::File(file) => self.page_at(file.as_str()).or_else(|| {
                    let known = self.known.get(file.as_str())?;
                    read_outline(known).ok()?.page
                }),
            };
            // A new file without a text has no page yet.
            let page = page.unwrap_or_default();
            // The question is about the page that Holon read, not about the
            // one of now.
            let now = self.store_view().remove(&page).unwrap_or_default();
            let lines = self.core_read.get(&page).unwrap_or(&now).clone();
            if lines != now {
                *self.done.entry(READ_THEN_CHANGED.into()).or_default() += 1;
            }
            self.asked.push((question, page, lines));
        }
    }

    /// The questions that stand and are about other lines than their page has.
    pub(super) fn questions_about_older_lines(&self) -> impl Iterator<Item = String> {
        let now = self.store_view();
        let stand = self.stands.iter().filter_map(|n| n.question.as_ref());
        let asked = stand.map(|q| self.asked.iter().find(|(old, ..)| old == q).unwrap());
        asked
            .filter(|(q, ..)| matches!(q.asked, Asked::Page(_)))
            .filter(|(_, page, lines)| now.get(page).is_some_and(|there| there != lines))
            .map(|(q, page, lines)| format!("{q:?} was asked about {lines:?}, now {:?}", now[page]))
            .collect::<Vec<_>>()
            .into_iter()
    }

    pub(super) fn answer(&mut self, at: usize, accept: bool, late: bool) {
        let stands = |q: &Question| self.stands.iter().any(|n| n.question.as_ref() == Some(q));
        let can: Vec<_> = match late {
            // The user still sees the question before the last one.
            true => (self.asked.iter().rev())
                .find(|(q, ..)| !stands(q))
                .or(self.asked.last())
                .into_iter()
                .collect(),
            false => self.asked.iter().filter(|(q, ..)| stands(q)).collect(),
        };
        let Some((question, page, lines)) = can.get(at % can.len().max(1)).copied().cloned() else {
            return;
        };
        let what = if stands(&question) {
            ANSWERED
        } else {
            ANSWERED_LATE
        };
        *self.done.entry(what.into()).or_default() += 1;
        if let Asked::File(file) = &question.asked {
            self.ledger.answered.insert(file.as_str().into());
        }
        let wanted = match accept {
            true => Choice::AcceptRemoval,
            false => Choice::RewriteFromStore,
        };
        let choice = match question.choices.contains(&wanted) {
            true => wanted,
            false => question.choices[0],
        };
        match (choice, &question.asked) {
            (Choice::AcceptRemoval, _) => _ = self.accepted.insert(page, lines),
            (Choice::RewriteFromStore, Asked::File(file)) => {
                self.wanted_back.insert(file.as_str().into(), page);
            }
            _ => {}
        }
        self.tell(Event::Answer(
            question.asked,
            Given {
                choice,
                saw: question.saw,
                by: By::User,
            },
        ));
    }

    /// The user accepted the removal of the lines that the question was about,
    /// and of no other ones: a page with other lines must not go. A line that
    /// Holon had changed can stay.
    pub(super) fn accepted_removal(&mut self, before: &View, blocks: &StoreState) {
        let after = self.store_view();
        for (page, lines) in self.accepted.clone() {
            if before.get(&page) == after.get(&page) {
                continue;
            }
            self.accepted.remove(&page);
            let leaves = after.get(&page).is_some_and(|left| !left.is_empty());
            let forgets = planted_faults::fault!(
                "holon-file-sync::judge-forgets-an-accepted-removal-that-leaves-a-line",
                false,
                leaves
            );
            if forgets || before.get(&page) != Some(&lines) {
                continue;
            }
            self.removed = blocks.subtree(&EntityUri::block(&page));
            let mut only_this = before.clone();
            match after.get(&page) {
                Some(left) => _ = only_this.insert(page.clone(), left.clone()),
                None => {
                    let words: Vec<_> = lines.iter().flat_map(|l| word_list(&l.text)).collect();
                    let kept = self.disk.vault_files().into_iter().any(|name| {
                        let text = self.disk.text(&name).unwrap();
                        name.contains(".kept-") && words.iter().all(|w| word_list(text).contains(w))
                    });
                    if kept {
                        *self.done.entry(ANSWER_KEEPS.into()).or_default() += 1;
                    }
                    only_this.remove(&page);
                    self.ledger.deleted_in_holon(&page);
                }
            }
            self.ledger.did(Side::Holon, before, &only_this);
            let what = if leaves {
                ANSWER_LEAVES
            } else {
                ANSWER_REMOVES
            };
            *self.done.entry(what.into()).or_default() += 1;
        }
    }

    pub(super) fn undo_removal(&mut self) -> Option<()> {
        let blocks = std::mem::take(&mut self.removed);
        let gone = (blocks.into_iter()).filter(|b| !self.store.mem.is_live(&b.block.id));
        let writes: Vec<_> = gone
            .map(|block| BlockWrite::Create {
                block: Box::new(block),
                moved_from: None,
            })
            .collect();
        if writes.is_empty() {
            return None;
        }
        self.holon(&writes)?;
        *self.done.entry(REMOVAL_UNDONE.into()).or_default() += 1;
        Some(())
    }

    pub(super) fn bad_text(&mut self, page: &str, at: usize) -> Option<()> {
        let page = EntityUri::block(page);
        if !self.store.mem.is_live(&page) {
            return None;
        }
        let line = self.store.mem.subtree(&page).get(at + 1)?.block.id.clone();
        let files = self.page_files().into_iter();
        let homes = files.filter(|name| self.page_at(name).as_deref() == Some(page.id()));
        self.ledger.were_bad.extend(homes.collect::<Vec<_>>());
        let word = self.ledger.new_word();
        self.holon(&[BlockWrite::SetField {
            block: line,
            field: BlockWriteField::Content,
            value: Some(Value::String(super::super::format::bad_line_text(&word))),
        }])
    }

    /// The user took the deletion of the lines back.
    pub(super) fn emptied_file_is_back(&mut self, name: &str, before: &View) {
        let Some(page) = self.wanted_back.get(name).cloned() else {
            return;
        };
        let after = self.files_view();
        let empty = |view: &View| view.get(&page).is_none_or(Vec::is_empty);
        if empty(before) && !empty(&after) {
            self.wanted_back.remove(name);
            self.ledger.did(Side::Outside, before, &after);
            *self.done.entry(ANSWER_WRITES.into()).or_default() += 1;
        }
    }

    pub(super) fn is_read_only(&self, change: &FileChange) -> bool {
        self.ledger.refuses(change.path().as_str())
    }

    /// Counts the lines that go into a second file, and the end of the double.
    pub(super) fn look_at_second_files(&mut self, step: Step, to: &str) {
        let refused = self.stands.iter().any(|n| {
            matches!((&n.about, &n.what), (About::File(f), What::Refused(Cause::SecondFile { .. })) if f.as_str() == to)
        });
        if matches!(step, Step::Carry(_) | Step::PasteBlock(_)) && refused {
            self.into_refused.insert(to.into());
            *self.done.entry(INTO_REFUSED.into()).or_default() += 1;
        }
        for name in self.into_refused.clone() {
            let Some(page) = self.page_at(&name) else {
                self.into_refused.remove(&name);
                continue;
            };
            let files = self.page_files();
            let same = files
                .iter()
                .filter(|f| self.page_at(f).as_ref() == Some(&page));
            if same.count() == 1 {
                self.into_refused.remove(&name);
                *self.done.entry(REFUSED_ENDS.into()).or_default() += 1;
            }
        }
    }
}

fn into_c(from: &'static str, at: usize, what: CarryWhat) -> Carried {
    Carried {
        from,
        at,
        to: C,
        to_at: 0,
        what,
        paste_first: false,
        between: 0,
        typed: None,
    }
}

/// All cases in all orders, in both formats; each count must come.
fn meet(cases: impl IntoIterator<Item = Vec<Step>>, counts: &[&str]) {
    let mut stats = Stats::default();
    for steps in cases {
        for org in [false, true] {
            stats.case(&Case {
                org,
                merges: true,
                orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            });
        }
    }
    for what in counts {
        let came = stats.done.keys().any(|name| name.starts_with(*what));
        assert!(came, "never came: {what}");
    }
    stats.report();
}

fn asks(gone: bool) -> Vec<Step> {
    let mut steps = vec![Holon("p1", Op::Append, 0)];
    match gone {
        true => steps.push(DeleteFile(A)),
        false => steps.extend([Edit(A, Op::Delete, 0); 3]),
    }
    steps.push(Rest);
    steps
}

/// Assures that each answer does what it says, while another page changes.
#[test]
fn files_each_answer_to_each_question() {
    let cases = [true, false].into_iter().flat_map(|gone| {
        [true, false].map(|accept| {
            let answer = Answer {
                at: 0,
                accept,
                late: false,
            };
            [
                asks(gone),
                vec![Holon("p2", Op::Append, 0), answer, Edit(B, Op::Add, 0)],
            ]
            .concat()
        })
    });
    meet(
        cases,
        &[ANSWERED, ANSWER_REMOVES, ANSWER_KEEPS, ANSWER_WRITES],
    );
}

/// Assures that an answer about other texts than those of now takes nothing.
#[test]
fn files_an_answer_to_a_question_that_is_not_true_any_more() {
    let cases = [true, false].into_iter().flat_map(move |gone| {
        let file = if gone { BringBack } else { Edit(A, Op::Add, 0) };
        [Holon("p1", Op::Append, 1), Holon("p1", Op::Add, 0), file]
            .into_iter()
            .flat_map(move |change| {
                [vec![change], vec![change, Go(4)], vec![change, Rest]]
                    .into_iter()
                    .flat_map(move |between| {
                        [true, false].map(|accept| {
                            let answer = Answer {
                                at: 0,
                                accept,
                                late: true,
                            };
                            [asks(gone), between.clone(), vec![answer]].concat()
                        })
                    })
            })
    });
    meet(cases, &[ANSWERED, ANSWERED_LATE]);
}

/// Assures that a line in a refused second file is on a page when the double
/// goes, whichever of the two files goes.
#[test]
fn files_a_line_goes_into_a_refused_second_file() {
    let cases = [CarryWhat::CutAlone, CarryWhat::Copy]
        .into_iter()
        .flat_map(|what| {
            [A, C].into_iter().flat_map(move |goes| {
                [vec![], vec![Go(5)], vec![Rest], vec![Rest, Crash(0)]].map(|between| {
                    let start = vec![CopyFile(A, C), Rest, Carry(into_c(B, 0, what))];
                    [start, between, vec![DeleteFile(goes)]].concat()
                })
            })
        });
    meet(cases, &[INTO_REFUSED, REFUSED_ENDS]);
}

/// Assures that a file that the disk refuses gets its text, or goes, when the
/// disk takes changes again, also after a restart.
#[test]
fn files_a_path_that_is_read_only_for_a_time() {
    let changes = [Holon("p1", Op::Append, 0), DeletePage("p1")];
    let cases = changes.into_iter().flat_map(|change| {
        [vec![], vec![Crash(0)]].map(|stop| {
            let start = vec![ReadOnly(A, true), change, Go(30)];
            [start, stop, vec![ReadOnly("", false), Rest]].concat()
        })
    });
    let told = vec![
        ReadOnly(A, true),
        Holon("p1", Op::Append, 0),
        Rest,
        ReadOnly("", false),
    ];
    meet(
        cases.chain([told]),
        &[REFUSES_A_CHANGE, "CAME Refused(DiskRefuses"],
    );
}

/// Assures that an accepted removal takes no line that came after the core read
/// the page: before the question came, and between the answer and its removal.
#[test]
fn files_an_answer_takes_no_line_that_came_after_the_read_of_the_core() {
    let newer = Holon("p1", Op::Add, 0);
    let view = |times| vec![Fails(Kind::View, Fault::None); times];
    let cases = [true, false].into_iter().flat_map(|gone| {
        let before = [1, 2, 3].into_iter().flat_map(move |views| {
            [1, 4, 40].map(|times| {
                let mut steps = asks(gone);
                steps.pop();
                steps.extend(view(views));
                steps.extend([newer, Go(times), YES_LATE, Rest, YES]);
                steps
            })
        });
        let during =
            [0, 1, 2].map(|views| [asks(gone), vec![YES], view(views), vec![newer]].concat());
        before.chain(during).collect::<Vec<_>>()
    });
    meet(
        cases,
        &[READ_THEN_CHANGED, ANSWERED, ANSWERED_LATE, ANSWER_REMOVES],
    );
}

const YES: Step = Answer {
    at: 0,
    accept: true,
    late: false,
};
const YES_LATE: Step = Answer {
    at: 0,
    accept: true,
    late: true,
};

/// Assures that a page or its lines are in a file again when the user takes the
/// accepted removal back.
#[test]
fn files_an_accepted_removal_is_taken_back() {
    let cases = [true, false].into_iter().flat_map(|gone| {
        [vec![Go(4)], vec![Rest], vec![Rest, Crash(0)]]
            .into_iter()
            .flat_map(move |between| {
                [vec![], vec![Holon("p1", Op::Append, 0)]].map(|after| {
                    [
                        asks(gone),
                        vec![YES],
                        between.clone(),
                        vec![UndoRemoval],
                        after,
                    ]
                    .concat()
                })
            })
    });
    let cases =
        cases.flat_map(|steps: Vec<Step>| [[vec![NoHidden], steps.clone()].concat(), steps]);
    meet(cases, &[ANSWER_REMOVES, ANSWER_LEAVES, REMOVAL_UNDONE]);
}

/// Assures that a read-only folder is told, loses nothing, and gets all changes
/// when it takes them again.
#[test]
fn files_a_folder_that_is_read_only_for_a_time() {
    let lock = ReadOnly("", true);
    let changes = [
        vec![Holon("p1", Op::Append, 0)],
        vec![DeletePage("p1")],
        vec![NewPage("p4")],
        vec![Holon("p1", Op::Append, 0), Edit(A, Op::Replace, 0)],
        vec![NewFile("+0", None)],
        vec![NewFile("+0", None), Wait(600_000)],
    ];
    let cases = changes.into_iter().flat_map(|change| {
        [vec![], vec![Crash(0)]].map(|stop| {
            [
                vec![lock],
                change.clone(),
                vec![Go(30)],
                stop,
                vec![ReadOnly("", false), Rest],
            ]
            .concat()
        })
    });
    let told = vec![lock, Holon("p1", Op::Append, 0), Rest, ReadOnly("", false)];
    meet(
        cases.chain([told]),
        &[REFUSES_A_CHANGE, "CAME Refused(DiskRefuses"],
    );
}

/// Assures that no word is lost while only the folder of the kept copies takes
/// no file: the look that needs a copy waits with a notice, and goes on after
/// it.
#[test]
fn files_a_folder_of_kept_copies_that_is_read_only_for_a_time() {
    let second = [NewFile(C, Some("n1")), Rest];
    let typed: [&[Step]; 3] = [
        &[],
        &[Holon("p1", Op::Append, 0), Rest],
        &[Holon("p1", Op::Replace, 0), Rest],
    ];
    let cases = typed.into_iter().flat_map(|typed| {
        [
            vec![Rest],
            vec![Rest, Crash(0), Rest],
            vec![Rest, Holon("p1", Op::Append, 1), Rest],
        ]
        .map(|until| {
            let went = [ReadOnly(KEPT_FOLDER, true), DeleteFile(A), Crash(0)];
            [
                &second,
                typed,
                &went,
                &until[..],
                &[ReadOnly("", false), Rest],
            ]
            .concat()
        })
    });
    meet(cases, &[REFUSES_A_COPY, COPY_AFTER_ALL]);
}

/// Assures that a line that the format cannot write is named, that the page
/// still takes the edits of its file, and that the file gets the repaired text.
#[test]
fn files_a_line_that_the_format_cannot_write() {
    let repair = Holon("p1", Op::Replace, 0);
    let bad = BadText("p1", 0);
    let cases = [
        vec![bad],
        vec![bad, Rest, repair],
        vec![bad, repair],
        vec![bad, Go(5), repair],
        vec![bad, Rest, Edit(A, Op::Add, 1), Rest, repair],
        vec![bad, Rest, Crash(0), Rest, repair],
        vec![bad, Rest, Holon("p2", Op::Append, 0), DeletePage("p1")],
    ];
    meet(cases, &["CAME Refused(CannotWrite"]);
}
