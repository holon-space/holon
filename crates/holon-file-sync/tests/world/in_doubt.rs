//! A stop came between the store change of a take-in and its record, and a
//! program saved the page before the next take-in read it. Nobody can tell the
//! taken text from an edit in Holon then: a value of the store that differs
//! from the last sync stands, the text of the file goes to a kept copy, and no
//! line is deleted. A slot on the disk that a program changed has the text that
//! was taken in last in its saved row. A value of the store that stands there
//! is known as the word of a program: the text of the file stands, and that
//! value goes to a kept copy.
//!
//! While the store has the version of the saved record, the marked text did not
//! land. The save is an edit like each other then: a line that it cuts goes.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_file_sync::notice::Notice;
use holon_file_sync::record::Base;
use holon_file_sync::record::TakenText;

use super::case::page_id;
use super::driver::World;
use super::notices::lines_stay;
use super::oracle::words_in;
use super::sides::Rows;

type Value = (String, Option<String>);

#[derive(Debug, Clone)]
pub struct InDoubt {
    /// The text that the program saved.
    pub text: String,
    /// The lines with an id that must stand at rest.
    stands: BTreeMap<EntityUri, Value>,
    /// The words of the texts that do not stand.
    copies: BTreeSet<String>,
    /// The lines that only the store has: a stopped take-in made them.
    only_tried: BTreeSet<EntityUri>,
    cut: Option<Cut>,
}

/// The lines that the save cuts while the store lacks the marked text.
#[derive(Debug, Clone)]
struct Cut {
    lines: BTreeSet<EntityUri>,
    /// The number of the last store change at the save.
    at: u64,
    /// The take-ins that changed the store before the save.
    took: usize,
}

impl InDoubt {
    /// The program saves `text` over the page. `None`: nothing is in doubt.
    pub fn of(world: &World, text: &str) -> Option<Self> {
        let record = world
            .records
            .disk
            .files
            .iter()
            .find(|r| r.file == world.file)?;
        let Base::Known { text: base, .. } = &record.base else {
            return None;
        };
        if world
            .in_doubt
            .as_ref()
            .is_none_or(|d| !d.of_another(Some(&text.to_string())))
            || world.read_first
        {
            return None;
        }
        let page = page_id();
        let base = Rows::of_text(base, &page)?.values();
        let file = Rows::of_text(text, &page)?.values();
        let store = Rows::of_store(&world.store, &page).values();
        let slots: Vec<_> = (world.disk.slots().iter())
            .filter_map(|slot| world.records.disk.slots.iter().find(|r| r.name == *slot))
            .filter(|row| row.changed.is_some())
            .filter_map(|row| match &row.old {
                Base::Known { text, .. } => Rows::of_text(text, &page),
                _ => None,
            })
            .map(|rows| rows.values())
            .collect();
        let mut doubt = InDoubt {
            text: text.to_string(),
            stands: BTreeMap::new(),
            copies: BTreeSet::new(),
            only_tried: (store.keys())
                .filter(|id| !file.contains_key(id) && !base.contains_key(id))
                .cloned()
                .collect(),
            cut: None,
        };
        for id in file.keys().chain(store.keys()) {
            let (old, here, there) = (base.get(id), file.get(id), store.get(id));
            let value = match (here, there) {
                (Some(here), Some(there)) => {
                    let of_file =
                        |old: &str, here: &str, there: &str| here == there || old == there;
                    let old = old.cloned().unwrap_or_default();
                    let in_slot =
                        (slots.iter()).any(|slot| slot.get(id).is_some_and(|v| v.0 == there.0));
                    let clear = of_file(&old.0, &here.0, &there.0);
                    let text = clear || in_slot;
                    if !clear && in_slot {
                        doubt.copies.extend(words_in(&there.0));
                    }
                    if !text {
                        doubt.copies.extend(words_in(&here.0));
                    }
                    let shown = here.1 == there.1 || old.1 == there.1;
                    if !shown {
                        doubt.copies.extend(here.1.iter().flat_map(|s| words_in(s)));
                    }
                    (
                        if text { &here.0 } else { &there.0 }.clone(),
                        if shown { &here.1 } else { &there.1 }.clone(),
                    )
                }
                (Some(only), None) | (None, Some(only)) => only.clone(),
                (None, None) => unreachable!("an id of one of both"),
            };
            doubt.stands.insert(id.clone(), value);
        }
        let not_landed = matches!(record.being_taken_in, Some(TakenText::Known(_)))
            && record.open_write.is_none()
            && record.store.as_ref() == Some(&world.store.mem.version_text());
        if not_landed {
            // A program that saved the line in a slot can bring it back.
            let in_slot = |id: &EntityUri| slots.iter().any(|slot| slot.contains_key(id));
            let lines: BTreeSet<_> = (store.keys())
                .filter(|id| !file.contains_key(id) && !in_slot(id))
                .cloned()
                .collect();
            doubt.stands.retain(|id, _| !lines.contains(id));
            doubt.cut = Some(Cut {
                lines,
                at: world.store.change_no,
                took: world.took.len(),
            });
        }
        Some(doubt)
    }

    /// The line that only a stopped take-in made stands, and no notice names
    /// it.
    pub fn stays_in_silence(&self, now: &Rows, notices: &[Notice]) -> bool {
        let told = |id| (notices.iter()).any(|n| lines_stay(n).is_some_and(|l| l.contains(id)));
        self.only_tried.iter().any(|id| now.has(id) && !told(id))
    }

    /// Gives the name of what was judged.
    pub fn check(
        &self,
        now: &Rows,
        in_copies: &BTreeSet<String>,
        world: &World,
    ) -> Result<&'static str, String> {
        let now = now.values();
        let mut judged = "a save after a stop in a take-in judged";
        if let Some(cut) = self.cut.as_ref().filter(|cut| !cut.lines.is_empty()) {
            let took = (world.took[cut.took..].iter()).find(|(text, _)| *text == self.text);
            let before = took.map_or(world.store.change_no, |(_, before)| *before);
            if before == cut.at {
                judged = "a cut after a take-in that did not land holds";
                if let Some(id) = cut.lines.iter().find(|id| now.contains_key(id)) {
                    return Err(format!(
                        "the take-in before the save did not land and the store did not change: the cut line {id} must go"
                    ));
                }
            } else {
                // The take-in read the store before or after that change.
                judged = "a cut after a take-in that did not land, and the store changed before the next one";
            }
        }
        for (id, value) in &self.stands {
            if now.get(id) != Some(value) {
                return Err(format!(
                    "after a stop in a take-in {id} must be {value:?}, at rest it is {:?}",
                    now.get(id)
                ));
            }
        }
        match self.copies.difference(in_copies).next() {
            Some(word) => Err(format!(
                "after a stop in a take-in {word} of the file is in no kept copy"
            )),
            None => Ok(judged),
        }
    }
}
