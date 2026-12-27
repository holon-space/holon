//! Lines that a take-in brings in again, because an earlier one ended after
//! its Apply and before its record was saved.

use std::collections::BTreeSet;

use holon_api::EntityUri;

use super::format::read_outline;

/// The texts of the lines without an id in the text of such a take-in, and the
/// lines that the store had when its call failed.
#[derive(Debug, Default)]
pub struct Unsaved {
    ends: Vec<(BTreeSet<String>, BTreeSet<EntityUri>)>,
    /// The lines that came in again.
    pub again: BTreeSet<EntityUri>,
}

impl Unsaved {
    pub fn failed(&mut self, text: &str, store: BTreeSet<EntityUri>) {
        let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
        let bare = lines.into_iter().filter(|l| l.id.is_none());
        self.ends.push((bare.map(|l| l.text).collect(), store));
    }

    pub fn record_saved(&mut self) {
        self.ends.clear();
    }

    /// An Apply of a take-in landed, and now the store has this line.
    pub fn landed(&mut self, line: &EntityUri, text: &str) {
        if self
            .ends
            .iter()
            .any(|(bare, store)| bare.contains(text) && !store.contains(line))
        {
            self.again.insert(line.clone());
        }
    }
}

#[test]
fn a_line_comes_in_again_only_after_a_take_in_whose_record_was_not_saved() {
    for form in 0..32 {
        let [failed, in_store, with_id, other_text, saved] =
            [0, 1, 2, 3, 4].map(|b| form >> b & 1 == 1);
        let line = EntityUri::block("new");
        let id = if with_id { " <<l3>>" } else { "" };
        let text = format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n- w3{id}\n");
        let mut store = BTreeSet::from([EntityUri::block("l1"), EntityUri::block("l3")]);
        if in_store {
            store.insert(line.clone());
        }
        let mut unsaved = Unsaved::default();
        if failed {
            unsaved.failed(&text, store);
        }
        if saved {
            unsaved.record_saved();
        }
        unsaved.landed(&line, if other_text { "w4" } else { "w3" });
        assert_eq!(
            unsaved.again.contains(&line),
            failed && !in_store && !with_id && !other_text && !saved,
            "failed {failed}, in the store {in_store}, with an id {with_id}, another text {other_text}, a record saved {saved}"
        );
    }
}
