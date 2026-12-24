//! The person saves a file, and at any call that the read of the file makes to
//! the store, Holon takes a line out of the file: it makes the line a page,
//! moves it to another page, deletes it, or makes the page of the file a line.
//! At rest each word the person typed stands in the store or in a notice with
//! its copy, a line the person deleted is gone or has a notice, and the page
//! still takes changes.
//!
//! @pbt kind harness
//! @pbt covers a-saved-word-stays — a text saved just before Holon takes its
//! line out of the file is not lost

use std::path::PathBuf;

use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_filesystem::BlockDelta;
use org_vault_double::DOC_ID;
use org_vault_double::Tree;
use org_vault_double::Vault;
use org_vault_double::vault;
use org_vault_double::vault_with_history;
use proptest::prelude::*;

use crate::org_vault_double;

const LINE: &str = "20260908T090001";
const BELOW: &str = "20260908T090001c";
const WITNESS: &str = "20260908T090002";
const OTHER: &str = "20261225T120000";
const TYPED: &str = "typed";

#[derive(Clone, Copy, Debug)]
enum Save {
    Word,
    WordBelow,
    NewLineBelow,
    DeletedLineBelow,
}

const SAVES: [Save; 4] = [
    Save::Word,
    Save::WordBelow,
    Save::NewLineBelow,
    Save::DeletedLineBelow,
];

#[derive(Clone, Copy, Debug)]
enum Act {
    TagPage,
    /// The line leaves its page as it becomes one.
    TurnIntoPage,
    Move,
    Delete,
    /// The page of the saved file becomes a line of the page `Other`.
    PageToLine,
}

const ACTS: [Act; 5] = [
    Act::TagPage,
    Act::TurnIntoPage,
    Act::Move,
    Act::Delete,
    Act::PageToLine,
];

#[derive(Clone, Copy, Debug)]
struct Case {
    save: Save,
    act: Act,
    /// The calls to the store that the read makes before Holon acts.
    calls: usize,
    /// The store merges texts itself, as the CRDT does.
    history: bool,
}

fn id(raw: &str) -> EntityUri {
    EntityUri::block(raw)
}

fn drawer(raw: &str) -> String {
    format!(":PROPERTIES:\n:ID: {raw}\n:END:\n")
}

fn notes(save: Option<Save>) -> String {
    let word = |typed| if typed { " typed" } else { "" };
    let mut text = format!(
        "{}#+TITLE: Notes\n* Buy milk{}\n{}",
        drawer(DOC_ID),
        word(matches!(save, Some(Save::Word))),
        drawer(LINE)
    );
    if !matches!(save, Some(Save::DeletedLineBelow)) {
        text += &format!(
            "** Oat{}\n{}",
            word(matches!(save, Some(Save::WordBelow))),
            drawer(BELOW)
        );
    }
    if matches!(save, Some(Save::NewLineBelow)) {
        text += "** Rye typed\n";
    }
    text + "* Call the dentist\n" + &drawer(WITNESS)
}

impl Act {
    fn run(self, tree: &Tree) {
        let row = |raw| tree.store.lock().unwrap()[&id(raw)].clone();
        match self {
            Act::TagPage | Act::TurnIntoPage => {
                let mut line = row(LINE);
                line.set_page(true);
                if matches!(self, Act::TurnIntoPage) {
                    line.parent_id = EntityUri::no_parent();
                }
                tree.put(line);
            }
            Act::Move => {
                let mut line = row(LINE);
                line.parent_id = id(OTHER);
                tree.put(line);
            }
            Act::Delete => {
                let below = tree.children.lock().unwrap().remove(&id(LINE));
                for gone in below.unwrap_or_default().iter().chain([&id(LINE)]) {
                    tree.forget(gone);
                }
            }
            Act::PageToLine => {
                let mut page = row(DOC_ID);
                page.set_page(false);
                page.parent_id = id(OTHER);
                tree.put(page);
            }
        }
    }
}

async fn read(v: &mut Vault, path: &PathBuf) {
    // A read that a change in Holon overtook ends in an error and comes again.
    if let Err(e) = v.controller.on_file_changed(path).await {
        eprintln!("the read of {} comes again: {e:#}", path.display());
    }
}

/// The write-back hears that `block` is in `doc` now, or left it.
async fn hears(v: &mut Vault, doc: &str, block: &str, leaves: bool) {
    let doc = id(doc);
    let row = v.store.lock().unwrap().get(&id(block)).cloned();
    let delta = match row {
        Some(block) if !leaves => BlockDelta::Upsert { block, prev: None },
        _ => BlockDelta::Remove(id(block)),
    };
    v.controller.seed_holder_from_authority(&doc).await.unwrap();
    if let Err(e) = v.controller.on_block_changed(&doc, &delta).await {
        eprintln!("the write of {doc} waits: {e:#}");
    }
    v.controller.drive_writeback_net().await.unwrap();
}

async fn hears_the_act(v: &mut Vault, act: Act) {
    match act {
        Act::TagPage | Act::TurnIntoPage => {
            hears(v, DOC_ID, BELOW, true).await;
            hears(v, DOC_ID, LINE, true).await;
            hears(v, LINE, LINE, false).await;
        }
        Act::Move => {
            hears(v, DOC_ID, LINE, true).await;
            hears(v, OTHER, LINE, false).await;
        }
        Act::Delete => hears(v, DOC_ID, LINE, true).await,
        Act::PageToLine => hears(v, OTHER, DOC_ID, false).await,
    }
}

fn org_files(v: &Vault) -> Vec<(PathBuf, String)> {
    let formats = holon_orgmode::file_sync_controller::org_only_format_registry();
    holon_filesystem::fs_port::walk_directory(v.path.parent().unwrap())
        .files
        .into_iter()
        .filter(|p| formats.handles(p))
        .map(|p| (p.clone(), std::fs::read_to_string(p).unwrap()))
        .collect()
}

async fn run(case: Case) {
    let mut v = match case.history {
        true => vault_with_history(),
        false => vault(),
    };
    let mut other = Block::new_text(id(OTHER), EntityUri::no_parent(), "Other");
    other.set_page(true);
    v.put(other);
    let other = v.path.with_file_name("Other.org");
    std::fs::write(
        &other,
        format!("{}#+TITLE: Other\n* Tea\n{}", drawer(OTHER), drawer("tea")),
    )
    .unwrap();
    std::fs::write(&v.path, notes(None)).unwrap();
    let path = v.path.clone();
    for file in [&path, &other] {
        v.controller
            .on_file_changed(file)
            .await
            .expect("the first read");
    }

    std::fs::write(&path, notes(Some(case.save))).unwrap();
    let tree = v.tree();
    v.docs
        .between
        .after(case.calls, move || case.act.run(&tree));
    read(&mut v, &path).await;
    if let Some(act) = v.docs.between.left() {
        act();
    }
    hears_the_act(&mut v, case.act).await;
    for _ in 0..3 {
        for (file, _) in org_files(&v) {
            read(&mut v, &file).await;
        }
        v.controller.drive_writeback_net().await.unwrap();
    }
    // The next change of each page writes its file whole.
    let witness = match case.act {
        Act::PageToLine => OTHER,
        _ => DOC_ID,
    };
    for (doc, line) in [(witness, WITNESS), (OTHER, "tea")] {
        let changed = {
            let mut store = v.store.lock().unwrap();
            let row = store.get_mut(&id(line)).expect("a line nobody touched");
            row.content += " in Holon";
            row.content.clone()
        };
        hears(&mut v, doc, line, false).await;
        let files = org_files(&v);
        assert!(
            files.iter().any(|(_, text)| text.contains(&changed)),
            "{changed:?} is in no file: {files:#?}"
        );
    }
    check(&v, case);
}

fn check(v: &Vault, case: Case) {
    let store = v.store.lock().unwrap();
    let rows: Vec<String> = store
        .values()
        .map(|b| format!("{} {:?} below {}", b.id, b.content, b.parent_id))
        .collect();
    let calls = v.disclosures.calls();
    let noticed = calls
        .iter()
        .any(|c| c.starts_with("overruled") || c.starts_with("put back"));
    let copies: Vec<String> = std::fs::read_dir(v.path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|p| holon_core::conflict_copy::is_copy_of(p, &v.path))
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    let kept = match case.save {
        Save::DeletedLineBelow => !store.contains_key(&id(BELOW)) || noticed,
        _ => {
            store.values().any(|b| b.content.contains(TYPED))
                || noticed && copies.iter().any(|text| text.contains(TYPED))
        }
    };
    assert!(
        kept,
        "{case:?}: what the person saved is lost: rows {rows:#?}, notices {calls:#?}, copies \
         {copies:#?}, files {:#?}",
        org_files(v)
    );
    if !matches!(case.act, Act::Delete) {
        let line = &store[&id(LINE)];
        assert!(line.content.starts_with("Buy milk"), "{line:?}");
        let place = match case.act {
            Act::TurnIntoPage => EntityUri::no_parent(),
            Act::Move => id(OTHER),
            _ => id(DOC_ID),
        };
        assert_eq!(line.parent_id, place, "{case:?}: Holon's change is undone");
        assert_eq!(
            line.is_page(),
            matches!(case.act, Act::TagPage | Act::TurnIntoPage),
            "{case:?}: Holon's change is undone"
        );
    }
}

fn lost(case: Case) -> Option<String> {
    let run = std::panic::AssertUnwindSafe(|| {
        tokio::runtime::Runtime::new().unwrap().block_on(run(case))
    });
    let panic = std::panic::catch_unwind(run).err()?;
    let text = panic.downcast_ref::<String>().cloned();
    Some(text.unwrap_or_else(|| "a panic without a text".into()))
}

#[test]
#[ignore = "a table for reading"]
fn table() {
    for history in [true, false] {
        for act in ACTS {
            for save in SAVES {
                let mut line = String::new();
                for calls in 0..40 {
                    let case = Case {
                        save,
                        act,
                        calls,
                        history,
                    };
                    line.push(match lost(case) {
                        None => '.',
                        Some(e) if e.contains("is lost") => 'L',
                        Some(e) if e.contains("is undone") => 'U',
                        Some(e) if e.contains("in no file") => 'F',
                        Some(_) => '?',
                    });
                }
                println!("TABLE {history} {act:?} {save:?} {line}");
            }
        }
    }
}
