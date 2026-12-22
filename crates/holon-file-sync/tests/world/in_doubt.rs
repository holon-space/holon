//! A stop came between the store change of a take-in and its record, and a
//! program saved the page before the next take-in read it. Nobody can tell the
//! taken text from an edit in Holon then: a value of the store that differs
//! from the last sync stands, the text of the file goes to a kept copy, and no
//! line is deleted. A slot on the disk that a program changed has the text that
//! was taken in last in its saved row. A value of the store that stands there
//! is known as the word of a program: the text of the file stands, and that
//! value goes to a kept copy.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_file_sync::record::Base;

use super::case::page_id;
use super::driver::World;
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
        Some(doubt)
    }

    pub fn check(&self, now: &Rows, in_copies: &BTreeSet<String>) -> Result<(), String> {
        let now = now.values();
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
            None => Ok(()),
        }
    }
}
