//! The user takes a line out of a copy that Holon reported, and Holon then
//! moves the copied heading into the page of that file. The line comes back
//! into the file, and a notice names it. No other line is named.
//!
//! Fixed cases, because each one needs its own order of the user's saves and
//! Holon's changes.

use std::collections::BTreeSet;

use Act::*;

use super::pages_between_lines::each_is_green;
use super::*;

const COPIED: Seed = [
    ("Notes", &["* a", "* b", "* c"]),
    ("Other", &["* e", "** e1", "** e2", "* f", "** f1"]),
];

/// One step, and then rest. A copy comes from Other as it was at the start.
#[derive(Debug)]
enum Act {
    /// The user pastes the heading with its lines, but not these ones, at the
    /// end of the file. Third.org is a new page then.
    Paste(&'static str, &'static str, &'static [&'static str]),
    /// The user takes the line, with the lines below it, out of the file.
    TakeOut(&'static str, &'static str),
    /// The user saves the text that the file had before the last step.
    PutBack(&'static str),
    /// The user moves the line to the end of the file as a top line.
    ToTheTop(&'static str, &'static str),
    /// Holon moves the line below this one.
    Move(&'static str, &'static str),
    /// Holon adds the line x below this one.
    AddX(&'static str),
    Change(&'static str),
    Restart,
}

#[derive(Debug)]
struct Case {
    name: &'static str,
    steps: &'static [Act],
    /// The lines that the notices name, each with its file.
    named: &'static [(&'static str, &'static str)],
    /// The lines of each file at the end, from first to last. The copied
    /// heading stays where the user pasted it, not below the line Holon chose.
    ends: &'static [(&'static str, &'static str)],
}

const CASES: [Case; 12] = [
    Case {
        name: "one line deleted, its heading moved",
        steps: &[
            Paste("Notes", "e", &[]),
            TakeOut("Notes", "e1"),
            Move("e", "b"),
        ],
        named: &[("e1", "Notes")],
        ends: &[("Notes", "a b c e e1 e2"), ("Other", "f f1")],
    },
    Case {
        name: "nobody deleted a line",
        steps: &[Paste("Notes", "e", &[]), Move("e", "b")],
        named: &[],
        ends: &[("Notes", "a b c e e1 e2"), ("Other", "f f1")],
    },
    Case {
        name: "nobody deleted a line, Holon added one that the copy never had",
        steps: &[Paste("Notes", "e", &[]), AddX("e1"), Move("e", "b")],
        named: &[],
        ends: &[("Notes", "a b c e e1 x e2"), ("Other", "f f1")],
    },
    Case {
        name: "a line deleted in each of two copies, one heading moved",
        steps: &[
            Paste("Notes", "e", &[]),
            Paste("Notes", "f", &[]),
            TakeOut("Notes", "e1"),
            TakeOut("Notes", "f1"),
            Move("e", "b"),
        ],
        named: &[("e1", "Notes")],
        ends: &[("Notes", "a b c e e1 e2 f"), ("Other", "f f1")],
    },
    Case {
        name: "two lines deleted below one moved heading",
        steps: &[
            Paste("Notes", "e", &[]),
            TakeOut("Notes", "e1"),
            TakeOut("Notes", "e2"),
            Move("e", "b"),
        ],
        named: &[("e1", "Notes"), ("e2", "Notes")],
        ends: &[("Notes", "a b c e e1 e2"), ("Other", "f f1")],
    },
    Case {
        name: "two lines deleted, one of them in both files",
        steps: &[
            Paste("Notes", "e", &[]),
            TakeOut("Notes", "e1"),
            TakeOut("Notes", "e2"),
            TakeOut("Other", "e2"),
            Move("e", "b"),
        ],
        named: &[("e1", "Notes")],
        ends: &[("Notes", "a b c e e1"), ("Other", "f f1")],
    },
    Case {
        name: "Holon also changed the deleted line",
        steps: &[
            Paste("Notes", "e", &[]),
            TakeOut("Notes", "e1"),
            Change("e1"),
            Move("e", "b"),
        ],
        named: &[("e1", "Notes")],
        ends: &[("Notes", "a b c e e1 e2"), ("Other", "f f1")],
    },
    Case {
        name: "the user put the line back in the next save",
        steps: &[
            Paste("Notes", "e", &[]),
            TakeOut("Notes", "e1"),
            PutBack("Notes"),
            Move("e", "b"),
        ],
        named: &[],
        ends: &[("Notes", "a b c e e1 e2"), ("Other", "f f1")],
    },
    Case {
        name: "two pages with a copy, another line deleted in each",
        steps: &[
            Paste("Notes", "e", &[]),
            Paste("Third", "e", &[]),
            TakeOut("Notes", "e1"),
            TakeOut("Third", "e2"),
            Move("e", "b"),
        ],
        named: &[("e1", "Notes")],
        ends: &[
            ("Notes", "a b c e e1 e2"),
            ("Other", "f f1"),
            ("Third", "e e1"),
        ],
    },
    Case {
        name: "two pages with a copy, only the other one ever had the line",
        steps: &[
            Paste("Notes", "e", &["e1"]),
            Paste("Third", "e", &[]),
            Move("e", "b"),
        ],
        named: &[],
        ends: &[
            ("Notes", "a b c e e1 e2"),
            ("Other", "f f1"),
            ("Third", "e e1 e2"),
        ],
    },
    Case {
        name: "the copy went, and a new one never had the line",
        steps: &[
            Paste("Notes", "e", &[]),
            Paste("Third", "e", &[]),
            TakeOut("Notes", "e"),
            Paste("Notes", "e", &["e1"]),
            Move("e", "b"),
        ],
        named: &[],
        ends: &[
            ("Notes", "a b c e e1 e2"),
            ("Other", "f f1"),
            ("Third", "e e1 e2"),
        ],
    },
    // Holon forgets at its stop what the copy had.
    Case {
        name: "a restart between the deletion and the move",
        steps: &[
            Paste("Notes", "e", &[]),
            TakeOut("Notes", "e1"),
            Restart,
            Move("e", "b"),
        ],
        named: &[],
        ends: &[("Notes", "a b c e e1 e2"), ("Other", "f f1")],
    },
];

const A_TOP_LINE_OF_THE_SAME_FILE: [Case; 1] = [Case {
    name: "the user made the line a top line of the same file",
    steps: &[
        Paste("Notes", "e", &[]),
        ToTheTop("Notes", "e1"),
        Move("e", "b"),
    ],
    named: &[],
    ends: &[("Notes", "a b c e e2 e1"), ("Other", "f f1")],
}];

/// The lines that the notices of `vault` name as back, each with its file.
fn named_back(vault: &Vault) -> Vec<(String, String)> {
    let heard = vault.conditions.heard.lock().unwrap();
    heard
        .iter()
        .filter(|h| h.notice == DELETED_CHANGED)
        .map(|h| {
            let file = Path::new(&h.files[0]).file_stem().unwrap();
            (h.blocks[0].clone(), file.to_string_lossy().into_owned())
        })
        .collect()
}

/// What is wrong with the lines of the files and of the store.
fn end_faults(vault: &Vault, case: &Case, x: Option<&EntityUri>) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut in_files = BTreeSet::new();
    for (file, want) in case.ends {
        let text = std::fs::read_to_string(vault.at(&format!("{file}.org"))).unwrap();
        let lines: Vec<String> = ids_in(&text)
            .iter()
            .filter(|id| **id != page(file))
            .map(|id| if Some(id) == x { "x" } else { id.id() }.to_string())
            .collect();
        if lines.join(" ") != *want {
            wrong.push(format!("{file} has {:?}, wanted {want:?}", lines.join(" ")));
        }
        in_files.extend(lines);
    }
    let in_store: BTreeSet<String> = vault
        .store
        .blocks()
        .iter()
        .filter(|b| !b.is_page())
        .map(|b| if Some(&b.id) == x { "x" } else { b.id.id() }.to_string())
        .collect();
    if in_store != in_files {
        wrong.push(format!(
            "the store has {in_store:?}, the files {in_files:?}"
        ));
    }
    wrong
}

/// Holon adds a line below `parent`.
fn adds_below(vault: &Vault, parent: &EntityUri) -> EntityUri {
    let blocks = vault.store.blocks();
    let nth = (0..blocks.len())
        .find(|n| nth_fitting(&blocks, *n, &|_| true).unwrap().id == *parent)
        .expect("RIG: the store holds the parent");
    assert_eq!(vault.store.edit(&Edit::Add { parent: nth, at: 0 }), 1);
    vault.store.adds.lock().unwrap().last().unwrap().clone()
}

async fn rest(vault: &Vault) {
    vault.settle().await;
    vault.rest_after_scans().await;
}

fn faults(case: &Case) -> Vec<String> {
    on_a_fresh_rig_running(|errors| async move {
        let mut vault = Vault::boot_seeded(&errors, &COPIED, None).await;
        rest(&vault).await;
        let other = std::fs::read_to_string(vault.at("Other.org")).unwrap();
        let mut named = Vec::new();
        let mut before = String::new();
        let mut x = None;
        for step in case.steps {
            let earlier = before.clone();
            let mut save = |file: &str, change: &dyn Fn(&str) -> String| {
                let path = vault.at(&format!("{file}.org"));
                let (text, kind) = match std::fs::read_to_string(&path) {
                    Ok(text) => (text, FileChangeKind::Modify),
                    Err(_) => {
                        let page = page(file);
                        let id = page.id();
                        vault.store.recreate.store(true, Ordering::SeqCst);
                        vault.store.ever.lock().unwrap().insert(page.clone());
                        (
                            format!(":PROPERTIES:\n:ID: {id}\n:END:\n#+TITLE: {file}\n"),
                            FileChangeKind::Create,
                        )
                    }
                };
                user_writes(&vault, &path, &change(&text), kind);
                before = text;
            };
            match step {
                Paste(file, line, without) => {
                    let tree = tree_text(&other, &EntityUri::block(line));
                    let tree = without.iter().fold(tree, |t, line| without_line(&t, line));
                    save(file, &|text| format!("{}\n{tree}", text.trim_end()));
                }
                TakeOut(file, line) => {
                    let line = EntityUri::block(line);
                    save(file, &|text| text.replace(&tree_text(text, &line), ""));
                }
                PutBack(file) => save(file, &|_| earlier.clone()),
                ToTheTop(file, line) => save(file, &|text| {
                    let heading = line_text(text, &EntityUri::block(line)).1.to_string();
                    let left = without_line(text, line);
                    format!("{left}* {}", heading.trim_start_matches(['*', ' ']))
                }),
                Move(line, to) => holon_moves(&vault, line, &EntityUri::block(to), 0),
                AddX(parent) => x = Some(adds_below(&vault, &EntityUri::block(parent))),
                Change(line) => holon_changes(&vault, &EntityUri::block(line), "changed in Holon"),
                Restart => {
                    named.extend(named_back(&vault));
                    stop(&vault).await;
                    vault = start_again(&errors, &vault).await;
                }
            }
            vault.store.deliver();
            rest(&vault).await;
        }
        report(&vault, case.name);
        named.extend(named_back(&vault));
        named.sort();
        let want: Vec<(String, String)> = case
            .named
            .iter()
            .map(|(line, file)| (line.to_string(), file.to_string()))
            .collect();
        let mut wrong = end_faults(&vault, case, x.as_ref());
        for file in ["Notes.org", "Other.org", "Third.org"] {
            if vault.conditions.refuses(file) {
                wrong.push(format!("Holon refuses {file}"));
            }
        }
        if named != want {
            wrong.push(format!("the notices name {named:?}, wanted {want:?}"));
        }
        stop(&vault).await;
        let again = start_again(&errors, &vault).await;
        rest(&again).await;
        let late = end_faults(&again, case, x.as_ref());
        wrong.extend(late.iter().map(|fault| format!("after a restart {fault}")));
        stop(&again).await;
        wrong
    })
}

#[test]
fn a_notice_names_each_line_that_comes_back_into_a_copy() {
    each_is_green(&CASES, faults);
}

/// Holon refuses the page, because it counts the line two times.
#[test]
fn known_red_2163_no_notice_names_a_line_the_user_made_a_top_line() {
    each_is_green(&A_TOP_LINE_OF_THE_SAME_FILE, |case| {
        let mut wrong = faults(case);
        match wrong.iter().position(|w| w == "Holon refuses Notes.org") {
            Some(at) => drop(wrong.remove(at)),
            None => wrong.push("the known red is gone: Holon takes Notes.org".to_string()),
        }
        wrong
    });
}
