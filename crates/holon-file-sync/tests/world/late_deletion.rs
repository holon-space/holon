//! Holon deletes the page while a job takes a text in: before and after each
//! call of the job, and the call can fail, hang or be the last one before a
//! stop. Only an edit of the file that the store never had brings the page
//! back, with one note.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::record::Base;

use super::calls::Kind;
use super::case::Action;
use super::case::Case;
use super::case::page_id;
use super::disk::Fault;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::fault_cases::Extra;
use super::fault_cases::holon;
use super::fault_cases::late;
use super::fault_cases::open;
use super::fault_cases::save;
use super::fault_cases::typed;
use super::oracle::Side;
use super::oracle::store_words;
use super::oracle::words_in;
use super::page_deleted::page_lives_on;
use super::page_deleted::tells_copy;
use super::property::Start;
use super::property::Want;
use super::property::last_count;
use super::property::run_checked;

/// What the store and the record had of the typed text at the deletion.
#[derive(Debug, Default, Clone)]
pub struct AtDeletion {
    store: BTreeSet<String>,
    knew: bool,
    recorded: bool,
    /// A job saw the page beside the file.
    viewed: bool,
    /// A stop took the deletion back.
    undone: bool,
    /// The page was live again at a stop.
    lived_at_stop: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Text {
    File,
    Slot,
    /// Of a file without a record.
    First,
}

const TOLD_AFTER_STOP: &str = "late deletion: the note comes after a stop";
const UNDONE: &str = "late deletion: a stop took the deletion back";
const GONE: &str = "late deletion: the page stays deleted";
const LIVES: &str = "late deletion: an edit brings the page back";
const NEEDLESS: &str = "late deletion: a kept copy has no new word";
const COPIED: &str = "late deletion: a new slot text is in a copy";
const NO_COPY: &str = "late deletion: the store had the slot text";
const BY_STOP: &str = "late deletion: a stop hides that the store had the text";
const BY_ERROR: &str = "late deletion: an error hides that the store had the text";

impl Case<'_> {
    pub fn delete_seen(&mut self) -> bool {
        let text = self.buffers[0].as_ref().map_or("", |b| &b.text).to_string();
        let words = words_in(&text);
        // The buffer can also have words that Holon typed over since.
        let typed = words
            .iter()
            .filter(|w| self.ledger.words[*w].side == Side::Editor)
            .max_by_key(|w| w[1..].parse::<u32>().expect("a word is w and a number"));
        let store = store_words(&self.world.store, &page_id());
        let records = &self.world.records.disk;
        let base = records.files.iter().find_map(|r| match &r.base {
            Base::Known { text, .. } if r.file == self.world.file => Some(words_in(text)),
            _ => None,
        });
        let seen = AtDeletion {
            knew: typed.is_none_or(|w| store.contains(w)),
            recorded: base.is_some_and(|base| typed.is_none_or(|w| base.contains(w))),
            store: store.clone(),
            viewed: self.world.counts.get("View None") > 0,
            ..AtDeletion::default()
        };
        let did = self.act(&Action::DeletePage);
        self.world.removal.at_deletion = seen;
        did
    }

    pub fn stop_seen(&mut self) {
        let live = |case: &Self| case.world.store.mem.is_live(&page_id());
        let before = live(self);
        self.act(&Action::Crash { back: 0 });
        let after = live(self);
        let seen = &mut self.world.removal.at_deletion;
        seen.lived_at_stop = before && after;
        seen.undone = !before && after;
    }

    pub fn deleted_as_ruled(&mut self, text: Text, doubt: Option<&'static str>) {
        let seen = self.world.removal.at_deletion.clone();
        let end = self.page_end();
        let notes = self.notices_at_rest.iter().filter(|n| page_lives_on(n));
        let notes = notes.count();
        let copy = self.notices_at_rest.iter().any(tells_copy);
        let no_news = |n: &Notice| match &n.what {
            What::KeptCopy { at, .. } => {
                let text = self.world.disk.text(at.as_str());
                text.is_some_and(|text| words_in(text).is_subset(&seen.store))
            }
            _ => false,
        };
        if self.notices_at_rest.iter().any(no_news) {
            self.world.counts.add(NEEDLESS);
        }
        let class = match (text, end.live) {
            _ if seen.undone => Ok(UNDONE),
            (Text::File, true) if seen.lived_at_stop && !seen.recorded && notes == 1 => {
                Ok(TOLD_AFTER_STOP)
            }
            (Text::Slot, false) if seen.knew && !copy => Ok(NO_COPY),
            (Text::Slot, false) if !seen.knew && copy => Ok(COPIED),
            (Text::File, false) if seen.knew => Ok(GONE),
            (Text::File, true) if !seen.knew && notes == 1 => Ok(LIVES),
            (Text::First, false) => Ok(GONE),
            // The judge of each rest knows when this one needs a note.
            (Text::First, true) if !seen.viewed => Ok(LIVES),
            (Text::First, true) => doubt.ok_or(()),
            (Text::Slot, false) if copy => doubt.ok_or(()),
            (Text::File, true) if !seen.recorded && notes == 1 => doubt.ok_or(()),
            _ => Err(()),
        };
        match class {
            Ok(class) => self.world.counts.add(class),
            Err(()) => self.world.violations.push(format!(
                "{text:?}, {doubt:?}, {seen:?}: {end:?}, {notes} notes of its life, copy {copy}"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Then {
    Goes,
    Stop,
    /// At the next save of a record after a store change.
    StopLater,
}

fn cases() -> Vec<Vec<Action>> {
    let mut cases = Vec::new();
    let texts = [
        (Text::File, Some(TextOp::Edit)),
        (Text::File, Some(TextOp::Add)),
        (Text::Slot, Some(TextOp::Edit)),
        (Text::Slot, Some(TextOp::Add)),
        (Text::First, None),
    ];
    let kinds = [
        Kind::View,
        Kind::SaveRecords,
        Kind::Apply,
        Kind::ApplyDecided,
        Kind::Save,
    ];
    let faults = [Fault::None, Fault::Before, Fault::After, Fault::Hang];
    for (text, op) in texts {
        for kind in kinds {
            for earlier in 0..2 {
                for fault in faults {
                    for delete_first in [false, true] {
                        for then in [Then::Goes, Then::Stop, Then::StopLater] {
                            // The rest after a hang starts the process again.
                            let doubt = if then != Then::Goes || fault == Fault::Hang {
                                Some(BY_STOP)
                            } else {
                                (matches!(kind, Kind::Apply | Kind::ApplyDecided)
                                    && fault == Fault::After)
                                    .then_some(BY_ERROR)
                            };
                            let release = |fault| Action::ReleaseKind { kind, fault };
                            let delete = Action::Extra(Extra::DeleteSeen);
                            let mut steps = start_of(text, op);
                            steps.extend((0..earlier).map(|_| release(Fault::None)));
                            if delete_first {
                                steps.extend([Action::RunUntil(kind), delete, release(fault)]);
                            } else {
                                steps.extend([release(fault), delete]);
                            }
                            let stop = Action::Extra(Extra::StopSeen);
                            match then {
                                Then::Goes => {}
                                Then::Stop => steps.push(stop),
                                Then::StopLater => steps.extend([
                                    Action::ReleaseKind {
                                        kind: Kind::Apply,
                                        fault: Fault::None,
                                    },
                                    Action::RunUntil(Kind::SaveRecords),
                                    stop,
                                ]),
                            }
                            steps.extend([
                                Action::Rest,
                                Action::Extra(Extra::DeletedAsRuled(text, doubt)),
                            ]);
                            cases.push(steps);
                        }
                    }
                }
            }
        }
    }
    cases
}

fn start_of(text: Text, op: Option<TextOp>) -> Vec<Action> {
    let typed = op.map(|op| typed(0, op, 1));
    match text {
        Text::File => vec![
            open(0),
            typed.unwrap(),
            save(0),
            Action::RunUntil(Kind::Read),
        ],
        Text::Slot => vec![
            open(0),
            holon(HolonOp::Edit, 0),
            Action::Rest,
            typed.unwrap(),
            late(0),
            // Before the next look at the slot the core is at rest.
            Action::Advance { ms: 600_100 },
            Action::RunUntil(Kind::ReadSlot),
        ],
        Text::First => vec![Action::AtOnce, holon(HolonOp::Edit, 0)],
    }
}

/// Assures the end of the page for each moment of the deletion beside a job,
/// where the random steps meet only a few.
#[test]
fn only_an_edit_that_the_store_never_had_brings_a_deleted_page_back() {
    const CLASSES: [&str; 9] = [
        NEEDLESS,
        TOLD_AFTER_STOP,
        UNDONE,
        GONE,
        LIVES,
        COPIED,
        NO_COPY,
        BY_STOP,
        BY_ERROR,
    ];
    let cases = cases();
    let next = AtomicUsize::new(0);
    let counts = Mutex::new(BTreeMap::<&str, u64>::new());
    let reds = Mutex::new(BTreeMap::new());
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some(steps) = cases.get(at / 2) else {
                        return;
                    };
                    let org = at % 2 == 1;
                    if let Err(e) =
                        run_checked(org, Start::Both, false, steps, Want::Nothing, false)
                    {
                        reds.lock()
                            .unwrap()
                            .insert(at, format!("org {org} {steps:?}\n{e}"));
                    }
                    let mut counts = counts.lock().unwrap();
                    for class in CLASSES {
                        *counts.entry(class).or_default() += last_count(class);
                    }
                }
            });
        }
    });
    let reds = reds.into_inner().unwrap();
    let counts = counts.into_inner().unwrap();
    println!("{} runs: {counts:#?}", 2 * cases.len());
    let mut kinds = BTreeMap::<String, Vec<usize>>::new();
    for (at, red) in &reds {
        let what = red.lines().nth(1).unwrap_or_default().to_string();
        kinds.entry(what).or_default().push(*at);
    }
    for (what, at) in &kinds {
        println!("RED {} times, first {}: {what}", at.len(), at[0]);
    }
    for at in kinds.values().map(|at| at[0]).take(6) {
        println!("---- {at}: {}", reds[&at]);
    }
    assert!(
        reds.is_empty(),
        "{} of {} runs are red",
        reds.len(),
        2 * cases.len()
    );
    for class in CLASSES {
        assert!(counts[class] > 0, "no run reached: {class}");
    }
}
