//! The user pastes a copy of e with its lines into Notes.org and gives one of
//! these lines another place. Holon then moves e into Notes. A line that
//! Notes.org holds outside the copy stays only there. Holon refuses the file
//! until a restart, because it counts that line two times (#2163).
//!
//! Fixed cases, because each one needs its own order of the user's saves and
//! Holon's changes.

use Act::*;

use super::*;

const COPIED: Seed = [
    ("Notes", &["* a", "* b", "* c"]),
    ("Other", &["* e", "** e1", "** e2", "* f"]),
];
const E1: &str = "* e1\n:PROPERTIES:\n:ID: e1\n:END:\n";

/// One step, and then rest.
enum Act {
    /// The user saves this change of the file. A file that is not there is a
    /// new page.
    Save(&'static str, fn(&str) -> String),
    /// Holon adds the line x below this one.
    AddX(&'static str),
}

fn e1_to_the_top(text: &str) -> String {
    format!("{}{E1}", without_line(text, "e1"))
}

fn e1_below_a(text: &str) -> String {
    let left = without_line(text, "e1");
    let (start, a) = line_text(&left, &EntityUri::block("a"));
    let (before, after) = left.split_at(start + a.len());
    format!("{before}*{E1}{after}")
}

/// What is wrong with the lines of the files and of the store. `ends` has the
/// lines directly below each line or page that has some, from first to last. x
/// is a line of `adds`.
fn faults(vault: &Vault, adds: &[EntityUri], ends: &[(&str, &str, &str)]) -> Vec<String> {
    let named = |ids: &[EntityUri]| {
        let name = |id: &EntityUri| if adds.contains(id) { "x" } else { id.id() }.to_string();
        ids.iter().map(name).collect::<Vec<_>>().join(" ")
    };
    let mut wrong = Vec::new();
    let mut stated = Vec::new();
    for (path, page) in vault.files().values().map(|path| {
        let page = path.file_stem().unwrap().to_string_lossy().into_owned();
        (path, page)
    }) {
        let file = format!("{page}.org");
        if vault.conditions.refuses(&file) {
            wrong.push(format!("Holon refuses {file}"));
        }
        for (id, lines) in groups_in(&std::fs::read_to_string(path).unwrap()) {
            if !lines.is_empty() {
                stated.push((page.clone(), id.id().to_string(), named(&lines)));
            }
        }
    }
    let mut want: Vec<_> = ends
        .iter()
        .map(|(page, id, lines)| (page.to_string(), id.to_string(), lines.to_string()))
        .collect();
    stated.sort();
    want.sort();
    if stated != want {
        wrong.push(format!("the files state {stated:?}, wanted {want:?}"));
    }
    let blocks = vault.store.blocks();
    for (_, id, lines) in ends.iter().filter(|(page, ..)| *page != "Third") {
        let held = named(&children_of(&blocks, &EntityUri::block(id)));
        if held != *lines {
            wrong.push(format!(
                "the store has {held:?} below {id}, wanted {lines:?}"
            ));
        }
    }
    wrong
}

const REFUSED: &str = "Holon refuses Notes.org";

/// The user pastes e with its lines, `acts` come, and Holon moves e below b.
/// The heading stays where the user pasted it. At rest the vault has the faults
/// that begin with `known_red` and no others, after a restart it has none.
fn ends_with(
    acts: &'static [Act],
    known_red: &'static [&'static str],
    ends: &'static [(&'static str, &'static str, &'static str)],
) {
    on_a_fresh_rig_running(|errors| async move {
        let vault = Vault::boot_seeded(&errors, &COPIED, None).await;
        deliver_and_rest(&vault).await;
        let other = std::fs::read_to_string(vault.at("Other.org")).unwrap();
        paste_and_rest(&vault, &tree_text(&other, &EntityUri::block("e"))).await;
        for act in acts {
            match act {
                Save(file, change) => {
                    let path = vault.at(&format!("{file}.org"));
                    let (text, kind) = if path.exists() {
                        let text = std::fs::read_to_string(&path).unwrap();
                        (text, FileChangeKind::Modify)
                    } else {
                        let page = page(file);
                        let id = page.id();
                        let text = format!(":PROPERTIES:\n:ID: {id}\n:END:\n#+TITLE: {file}\n");
                        vault.store.recreate.store(true, Ordering::SeqCst);
                        vault.store.ever.lock().unwrap().insert(page);
                        (text, FileChangeKind::Create)
                    };
                    user_writes(&vault, &path, &change(&text), kind);
                }
                AddX(parent) => {
                    added_below(&vault, &EntityUri::block(parent));
                }
            }
            deliver_and_rest(&vault).await;
        }
        report(&vault, "before Holon moves e");
        holon_moves_e_below_b(&vault).await;
        report(&vault, "rest");
        let adds = vault.store.adds.lock().unwrap().clone();
        let wrong = faults(&vault, &adds, ends);
        stop(&vault).await;
        let again = start_again(&errors, &vault).await;
        again.rest_after_scans().await;
        report(&again, "restarted");
        let late = faults(&again, &adds, ends);
        stop(&again).await;
        assert!(late.is_empty(), "after a restart {}", late.join("\n"));
        assert!(
            wrong.len() == known_red.len()
                && wrong
                    .iter()
                    .zip(known_red)
                    .all(|(is, red)| is.starts_with(red)),
            "wanted {known_red:?}, got {}",
            wrong.join("\n")
        );
    });
}

#[test]
fn known_red_2163_a_page_with_a_line_made_a_top_line_is_refused_after_holons_move() {
    ends_with(
        &[Save("Notes", e1_to_the_top)],
        &[REFUSED],
        &[
            ("Notes", "notes-page", "a b c e e1"),
            ("Notes", "e", "e2"),
            ("Other", "other-page", "f"),
        ],
    );
}

#[test]
fn known_red_2163_a_page_with_a_line_put_below_another_is_refused_after_holons_move() {
    ends_with(
        &[Save("Notes", e1_below_a)],
        &[REFUSED],
        &[
            ("Notes", "notes-page", "a b c e"),
            ("Notes", "a", "e1"),
            ("Notes", "e", "e2"),
            ("Other", "other-page", "f"),
        ],
    );
}

/// Notes.org does not hold e1 itself, so the store's e1 comes back there.
#[test]
fn a_line_the_user_put_into_another_file_comes_back_when_holon_moves_its_old_heading() {
    ends_with(
        &[
            Save("Notes", |text| without_line(text, "e1")),
            Save("Third", |text| format!("{text}{E1}")),
        ],
        &[],
        &[
            ("Notes", "notes-page", "a b c e"),
            ("Notes", "e", "e1 e2"),
            ("Other", "other-page", "f"),
            ("Third", "third-page", "e1"),
        ],
    );
}

/// The store keeps e2, and Notes.org gets it at the restart.
#[test]
fn known_red_2163_a_deleted_line_comes_back_into_a_refused_page_only_after_a_restart() {
    ends_with(
        &[Save("Notes", |text| {
            e1_to_the_top(&without_line(text, "e2"))
        })],
        &[REFUSED, "the files state"],
        &[
            ("Notes", "notes-page", "a b c e e1"),
            ("Notes", "e", "e2"),
            ("Other", "other-page", "f"),
        ],
    );
}

/// Notes.org gets x only at the restart.
#[test]
fn known_red_2163_a_page_with_holons_line_below_a_new_top_line_is_refused_after_holons_move() {
    ends_with(
        &[Save("Notes", e1_to_the_top), AddX("e1")],
        &[REFUSED, "the files state"],
        &[
            ("Notes", "notes-page", "a b c e e1"),
            ("Notes", "e", "e2"),
            ("Notes", "e1", "x"),
            ("Other", "other-page", "f"),
        ],
    );
}
