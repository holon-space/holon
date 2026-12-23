//! The user moves b out of Notes.org into Other.org with a cut and a paste. A
//! heading c can go the same way: its paste was read before, so that Other.org
//! holds a reported copy of c when Holon reads the cut.
//!
//! Fixed cases, because each one needs its own order of the user's saves and
//! Holon's reads.

use std::collections::BTreeSet;

use Saves::*;
use holon_filesystem::crash_injection;

use super::pages_between_lines::each_is_green;
use super::*;

const WITH_X: Seed = [
    ("Notes", &["* a", "* b", "** x", "* c"]),
    ("Other", &["* e", "* f"]),
];
const WITHOUT_X: Seed = [
    ("Notes", &["* a", "* b", "* c"]),
    ("Other", &["* e", "* f"]),
];

/// The order in which Holon hears of the two saves.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Saves {
    /// Both saves are on disk before Holon reads one of them.
    CutThenPaste,
    PasteThenCut,
    /// Holon is at rest between the two saves.
    CutRestPaste,
    PasteRestCut,
}

#[derive(Debug)]
struct Case {
    /// Holon added x below b just before the cut, and its write of Notes.org
    /// with x waits until the save. Else x stands in Notes.org from the start.
    holon_adds_x: bool,
    /// The user pastes b with the lines that Notes.org has below it.
    whole: bool,
    /// The user moves c too.
    c_too: bool,
    saves: Saves,
    /// The lines of Notes.org and of Other.org at rest, `b(x)` for x below b.
    files: [&'static str; 2],
    /// The lines of the two pages in the store.
    store: [&'static str; 2],
    /// Each notice with the line that it names.
    notices: &'static [&'static str],
}

/// Notices that end an earlier one.
const GOOD_NEWS: [&str; 3] = [
    "block_in_one_file_again",
    "ingest_recovered",
    "writeback_faithful",
];
const TWO_B: &str = "block_in_two_files b";
const TWO_C: &str = "block_in_two_files c";
const CHANGED_B: &str = "deleted_block_changed_in_holon b";

/// Other.org is asked to adopt because of its copy of c, and takes b with it,
/// which never stood in two files.
const PASTED_BESIDE_A_COPY: [Case; 1] = [Case {
    holon_adds_x: false,
    whole: true,
    c_too: true,
    saves: CutThenPaste,
    files: ["a", "e f c b(x)"],
    store: ["a", "e f c b(x)"],
    notices: &[TWO_C],
}];

/// The user cuts b with x, and pastes b alone.
const PASTED_WITHOUT_X: [Case; 8] = [
    Case {
        holon_adds_x: false,
        whole: false,
        c_too: false,
        saves: CutThenPaste,
        files: ["a c", "e f b"],
        store: ["a c", "e f b"],
        notices: &[],
    },
    Case {
        holon_adds_x: false,
        whole: false,
        c_too: true,
        saves: CutThenPaste,
        files: ["a b(x)", "e f c b"],
        store: ["a b(x)", "e f c"],
        notices: &[TWO_B, TWO_C, "deletion_undone x"],
    },
    Case {
        holon_adds_x: false,
        whole: false,
        c_too: false,
        saves: CutRestPaste,
        files: ["a c", "e f b"],
        store: ["a c", "e f b"],
        notices: &[],
    },
    Case {
        holon_adds_x: false,
        whole: false,
        c_too: true,
        saves: CutRestPaste,
        files: ["a", "e f c b"],
        store: ["a", "e f c b"],
        notices: &[TWO_C],
    },
    Case {
        holon_adds_x: false,
        whole: false,
        c_too: false,
        saves: PasteThenCut,
        files: ["a c", "e f b"],
        store: ["a c", "e f b"],
        notices: &[TWO_B],
    },
    Case {
        holon_adds_x: false,
        whole: false,
        c_too: true,
        saves: PasteThenCut,
        files: ["a", "e f c b"],
        store: ["a", "e f c b"],
        notices: &[TWO_B, TWO_C],
    },
    Case {
        holon_adds_x: false,
        whole: false,
        c_too: false,
        saves: PasteRestCut,
        files: ["a c", "e f b"],
        store: ["a c", "e f b"],
        notices: &[TWO_B],
    },
    Case {
        holon_adds_x: false,
        whole: false,
        c_too: true,
        saves: PasteRestCut,
        files: ["a", "e f c b"],
        store: ["a", "e f c b"],
        notices: &[TWO_B, TWO_C],
    },
];

/// The user never saw x, so the cut and the paste are of b as the file had it.
const PASTED_WITHOUT_HOLONS_X: [Case; 8] = [
    Case {
        holon_adds_x: true,
        whole: true,
        c_too: false,
        saves: CutThenPaste,
        files: ["a b(x) c", "e f b"],
        store: ["a b(x) c", "e f"],
        notices: &[TWO_B, CHANGED_B],
    },
    Case {
        holon_adds_x: true,
        whole: true,
        c_too: true,
        saves: CutThenPaste,
        files: ["a b(x)", "e f c b"],
        store: ["a b(x)", "e f c"],
        notices: &[TWO_B, TWO_C],
    },
    Case {
        holon_adds_x: true,
        whole: true,
        c_too: false,
        saves: CutRestPaste,
        files: ["a b(x) c", "e f b"],
        store: ["a b(x) c", "e f"],
        notices: &[TWO_B, CHANGED_B],
    },
    Case {
        holon_adds_x: true,
        whole: true,
        c_too: true,
        saves: CutRestPaste,
        files: ["a b(x)", "e f c b"],
        store: ["a b(x)", "e f c"],
        notices: &[TWO_B, TWO_C, CHANGED_B],
    },
    Case {
        holon_adds_x: true,
        whole: true,
        c_too: false,
        saves: PasteThenCut,
        files: ["a b(x) c", "e f b"],
        store: ["a b(x) c", "e f"],
        notices: &[TWO_B, CHANGED_B],
    },
    Case {
        holon_adds_x: true,
        whole: true,
        c_too: true,
        saves: PasteThenCut,
        files: ["a b(x)", "e f c b"],
        store: ["a b(x)", "e f c"],
        notices: &[TWO_B, TWO_C],
    },
    Case {
        holon_adds_x: true,
        whole: true,
        c_too: false,
        saves: PasteRestCut,
        files: ["a c", "e f b(x)"],
        store: ["a c", "e f b(x)"],
        notices: &[TWO_B],
    },
    Case {
        holon_adds_x: true,
        whole: true,
        c_too: true,
        saves: PasteRestCut,
        files: ["a", "e f c b(x)"],
        store: ["a", "e f c b(x)"],
        notices: &[TWO_B, TWO_C],
    },
];

const FILES: [&str; 2] = ["Notes", "Other"];

/// The lines below `parent`, each with the lines below it in brackets.
fn shape(below: &dyn Fn(&EntityUri) -> Vec<EntityUri>, parent: &EntityUri) -> String {
    let lines: Vec<String> = below(parent)
        .iter()
        .map(|line| match shape(below, line).as_str() {
            "" => line.id().to_string(),
            under => format!("{}({under})", line.id()),
        })
        .collect();
    lines.join(" ")
}

/// The lines of the two files, and of their pages in the store. `new` is the id
/// of the x that Holon added.
fn lines_now(vault: &Vault, new: Option<&str>) -> [Vec<String>; 2] {
    let named = |shape: String| match new {
        Some(new) => shape.replace(new, "x"),
        None => shape,
    };
    let blocks = vault.store.blocks();
    let in_file = |file: &&str| {
        let text = std::fs::read_to_string(vault.at(&format!("{file}.org"))).unwrap();
        let groups = groups_in(&text);
        let below = |id: &EntityUri| {
            let of_id = groups.iter().filter(|(parent, _)| parent == id);
            of_id.flat_map(|(_, lines)| lines.clone()).collect()
        };
        named(shape(&below, &page(file)))
    };
    let in_store = |file: &&str| named(shape(&|id| children_of(&blocks, id), &page(file)));
    [
        FILES.iter().map(in_file).collect(),
        FILES.iter().map(in_store).collect(),
    ]
}

fn append(vault: &Vault, tree: &str) {
    let other = vault.at("Other.org");
    let text = std::fs::read_to_string(&other).unwrap();
    std::fs::write(&other, format!("{}\n{tree}", text.trim_end_matches('\n'))).unwrap();
}

fn faults(case: &Case) -> Vec<String> {
    on_a_fresh_rig_running(|errors| async move {
        let seed = if case.holon_adds_x {
            &WITHOUT_X
        } else {
            &WITH_X
        };
        let vault = Vault::boot_seeded(&errors, seed, None).await;
        vault.store.recreate.store(true, Ordering::SeqCst);
        deliver_and_rest(&vault).await;
        let (notes, other) = (vault.at("Notes.org"), vault.at("Other.org"));
        let hears = |path: &PathBuf| {
            let told = vault.saves.send(path.clone(), FileChangeKind::Modify);
            told.unwrap();
        };
        let text = std::fs::read_to_string(&notes).unwrap();
        let (b, c) = (EntityUri::block("b"), EntityUri::block("c"));
        let (b_tree, c_tree) = (tree_text(&text, &b), tree_text(&text, &c));
        let pasted = if case.whole {
            &b_tree
        } else {
            line_text(&text, &b).1
        };
        if case.c_too {
            append(&vault, &c_tree);
            hears(&other);
            deliver_and_rest(&vault).await;
        }

        let hold_x = async || {
            if !case.holon_adds_x {
                return None;
            }
            let turn = RENDER_HOLD_TURN.lock().await;
            crash_injection::hold_next_render(std::fs::canonicalize(&notes).unwrap());
            let x = added_below(&vault, &b).0.id().to_string();
            vault.store.deliver();
            let held = async {
                while !crash_injection::render_held() {
                    vault.tick().await;
                }
            };
            tokio::time::timeout(Duration::from_secs(20), held)
                .await
                .expect("RIG: Holon does not write Notes.org with x");
            Some((x, turn))
        };
        let release_x = |held: Option<(String, _)>| {
            held.map(|(x, _turn)| {
                crash_injection::release_render();
                x
            })
        };
        let cut = || {
            let left = text.replace(&b_tree, "");
            let left = if case.c_too {
                left.replace(&c_tree, "")
            } else {
                left
            };
            std::fs::write(&notes, left).unwrap();
        };
        vault.close_poll_gate().await;
        let new = match case.saves {
            CutThenPaste | PasteThenCut => {
                let held = hold_x().await;
                cut();
                append(&vault, pasted);
                let mut order = [&notes, &other];
                if case.saves == PasteThenCut {
                    order.reverse();
                }
                order.into_iter().for_each(hears);
                release_x(held)
            }
            CutRestPaste => {
                let held = hold_x().await;
                cut();
                hears(&notes);
                let new = release_x(held);
                vault.open_poll_gate_after_events().await;
                deliver_and_rest(&vault).await;
                vault.close_poll_gate().await;
                append(&vault, pasted);
                hears(&other);
                new
            }
            PasteRestCut => {
                append(&vault, pasted);
                hears(&other);
                vault.open_poll_gate_after_events().await;
                deliver_and_rest(&vault).await;
                vault.close_poll_gate().await;
                let held = hold_x().await;
                cut();
                hears(&notes);
                release_x(held)
            }
        };
        vault.open_poll_gate_after_events().await;
        deliver_and_rest(&vault).await;
        report(&vault, &format!("{case:?}"));

        let mut wrong = Vec::new();
        let [files, store] = lines_now(&vault, new.as_deref());
        if files != case.files {
            wrong.push(format!("the files have {files:?}"));
        }
        if store != case.store {
            wrong.push(format!("the store has {store:?}"));
        }
        let x_lives = case.store.iter().any(|lines| lines.contains('x'));
        let x = EntityUri::block(new.as_deref().unwrap_or("x"));
        if vault.store.world.block(&x).is_some() != x_lives {
            wrong.push(format!("x in the store: {}", !x_lives));
        }
        let heard: BTreeSet<String> = vault
            .conditions
            .heard
            .lock()
            .unwrap()
            .iter()
            .filter(|h| !GOOD_NEWS.contains(&h.notice))
            .map(|h| format!("{} {}", h.notice, h.blocks[0]))
            .collect();
        let want: BTreeSet<String> = case.notices.iter().map(|n| n.to_string()).collect();
        if heard != want {
            wrong.push(format!("the notices are {heard:?}"));
        }
        for (line, path) in [("a", &notes), ("e", &other)] {
            let later = format!("{line} changed later");
            holon_changes(&vault, &EntityUri::block(line), &later);
            vault.store.deliver();
            vault.settle().await;
            if !std::fs::read_to_string(path).unwrap().contains(&later) {
                wrong.push(format!("the later change of {line} is not in its file"));
            }
        }
        stop(&vault).await;
        wrong
    })
}

#[test]
fn a_heading_pasted_beside_a_reported_copy_is_kept_and_holon_still_writes() {
    each_is_green(&PASTED_BESIDE_A_COPY, faults);
}

#[test]
fn a_heading_cut_with_its_line_and_pasted_alone_has_one_end_for_each_order() {
    each_is_green(&PASTED_WITHOUT_X, faults);
}

#[test]
fn a_heading_moved_before_its_file_shows_holons_new_line_keeps_that_line() {
    each_is_green(&PASTED_WITHOUT_HOLONS_X, faults);
}
