//! Lines that a person typed over in the file while Holon had another text of
//! them. The record is worked out from its steps, so a save that never came
//! into the page can be left out.

use std::collections::BTreeMap;

use holon_api::EntityUri;

use super::sides::Rows;

/// One line that a person typed over in a file that came off.
#[derive(Debug, Clone)]
pub struct OverSlot {
    pub old: String,
    pub typed: String,
    /// Holon deleted the line, and brought it back with the old text.
    pub back: bool,
    /// After that the store got the typed text, and Holon changed it.
    pub arrived: bool,
}

#[derive(Debug)]
pub enum Step {
    /// A save into a file that came off, over the text `old`.
    Slot {
        old: Rows,
        new: Rows,
        store: Rows,
    },
    /// `half`: the second half of a save, whose first half is a step too.
    Page {
        old: Rows,
        new: Rows,
        half: bool,
    },
    /// Holon brought this line back beside another text of it in the page.
    Beside(EntityUri, OverSlot),
    Holon {
        old: Rows,
        new: Rows,
        back: bool,
    },
}

#[derive(Debug, Default)]
pub struct Overs {
    /// The lines that a person typed over in a file that came off, while the
    /// store had the text from before.
    pub slot: BTreeMap<EntityUri, OverSlot>,
    /// Lines that Holon brought back with the text of the last sync, while the
    /// page has another text of them that nobody took in yet.
    pub page: BTreeMap<EntityUri, OverSlot>,
    /// Lines that a program changed in a slot. `back`: a later save of the page
    /// brought the old text of the slot back.
    pub old_back: BTreeMap<EntityUri, OverSlot>,
    steps: Vec<(u64, Step)>,
}

impl Overs {
    /// `by`: the number of the save, 0 for a step that nothing takes back.
    pub fn add(&mut self, by: u64, step: Step) {
        self.apply(&step);
        self.steps.push((by, step));
    }

    pub fn take_back(&mut self, by: u64) {
        let steps = std::mem::take(self).steps;
        for (of, step) in steps.into_iter().filter(|(of, _)| *of != by) {
            self.add(of, step);
        }
    }

    fn apply(&mut self, step: &Step) {
        match step {
            Step::Slot { old, new, store } => {
                for id in new.ids().filter(|id| old.has(id)) {
                    let typed = new.text_of(id).to_string();
                    let first = OverSlot {
                        old: old.text_of(id).to_string(),
                        typed: typed.clone(),
                        back: false,
                        arrived: false,
                    };
                    let saved = self
                        .old_back
                        .entry(id.clone())
                        .or_insert_with(|| first.clone());
                    (saved.typed, saved.back) = (typed.clone(), false);
                    if let Some(over) = self.slot.get_mut(id) {
                        over.typed = typed;
                    } else if first.old != typed && store.has(id) && store.text_of(id) == first.old
                    {
                        self.slot.insert(id.clone(), first);
                    }
                }
            }
            Step::Page { old, new, half } => {
                for (id, saved) in &mut self.old_back {
                    let both = old.has(id) && new.has(id);
                    saved.back =
                        both && old.text_of(id) != saved.old && new.text_of(id) == saved.old;
                }
                if *half {
                    return;
                }
                // The page has another text of the line too.
                self.slot
                    .retain(|id, over| over.arrived || new.has(id) && new.text_of(id) == over.old);
                self.page.retain(|id, over| {
                    let there = new.has(id) && new.text_of(id) != over.old;
                    if there {
                        over.typed = new.text_of(id).to_string();
                    }
                    there
                });
            }
            Step::Beside(id, over) => _ = self.page.insert(id.clone(), over.clone()),
            Step::Holon { old, new, back } => {
                // Only a removal or a new text of Holon ends the record.
                self.page.retain(|id, _| {
                    new.has(id) && (!old.has(id) || old.text_of(id) == new.text_of(id))
                });
                self.slot.retain(|id, over| {
                    let had = old.has(id) && old.text_of(id) == over.typed;
                    over.arrived |= over.back && had;
                    if over.arrived || !new.has(id) {
                        return true;
                    }
                    over.back |= *back && !old.has(id);
                    new.text_of(id) == over.old
                });
            }
        }
    }
}

/// Holon changes a line that it brought back. The words from before the typing
/// are gone for a reason only when the store had the typed text by then.
#[test]
fn a_typed_text_that_holon_changes_had_arrived_or_not() {
    let id = EntityUri::block("l3");
    let rows = |line: &str| {
        let text = format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{line}");
        Rows::of_text(&text, &super::case::page_id()).unwrap()
    };
    let (w3, w8, w11) = ("- w3 <<l3>>\n", "- w8 <<l3>>\n", "- w11 <<l3>>\n");
    for (before_edit, arrived) in [(w8, true), (w3, false)] {
        let mut overs = Overs::default();
        let holon = |old, new, back| {
            let (old, new) = (rows(old), rows(new));
            Step::Holon { old, new, back }
        };
        overs.add(
            1,
            Step::Slot {
                old: rows(w3),
                new: rows(w8),
                store: rows(w3),
            },
        );
        overs.add(0, holon(w3, "", false));
        overs.add(0, holon("", w3, true));
        overs.add(0, holon(before_edit, w11, false));
        assert_eq!(overs.slot.get(&id).is_some_and(|o| o.arrived), arrived);
    }
}

/// Holon brought l3 back with w3 beside w8 in the page; then a step of Holon.
/// Move with w3 in the store: a step that keeps the text keeps the record.
/// Move with w7 in the store: the store text alone does not end the record.
/// Edit with w3 or w7: a new text of Holon ends it. Delete with w3 or w7: a
/// removal ends it.
#[test]
fn a_line_brought_back_beside_the_page_stays_until_holon_changes_or_removes_it() {
    let id = EntityUri::block("l3");
    let rows = |lines: &str| {
        let text = format!("#+ID: p1\n#+TITLE: page\n{lines}");
        Rows::of_text(&text, &super::case::page_id()).unwrap()
    };
    for store in ["w3", "w7"] {
        let before = format!("- w1 <<l1>>\n- {store} <<l3>>\n");
        for (op, after, stays) in [
            ("move", format!("- {store} <<l3>>\n- w1 <<l1>>\n"), true),
            ("edit", "- w1 <<l1>>\n- w11 <<l3>>\n".to_string(), false),
            ("delete", "- w1 <<l1>>\n".to_string(), false),
        ] {
            let mut overs = Overs::default();
            let over = OverSlot {
                old: "w3".into(),
                typed: "w8".into(),
                back: true,
                arrived: false,
            };
            overs.add(0, Step::Beside(id.clone(), over));
            let (old, new) = (rows(&before), rows(&after));
            overs.add(
                0,
                Step::Holon {
                    old,
                    new,
                    back: false,
                },
            );
            assert_eq!(overs.page.contains_key(&id), stays, "{op}, store {store}");
        }
    }
}
