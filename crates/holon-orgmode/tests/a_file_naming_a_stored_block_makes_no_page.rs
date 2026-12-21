//! A file whose `#+ID:` names a block the store holds as a non-page block
//! (a page Holon turned into a block, its old file not yet removed) makes no
//! page of it: Holon's change stands, the whole file goes into a conflict copy
//! and a notice names the block. The file stays; a later ingest of it, or a
//! restart, makes no new copy; a restart over a changed file makes one. An id
//! the store does not hold still makes its page. An id the store holds as a
//! page takes the normal ingest, also while the page list does not show the
//! page yet.
//!
//! @pbt kind harness
//! @pbt covers stale-page-file-reingest — a page Holon turned into a block is
//! not made a page again by its old file

use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_filesystem::IngestOutcome;
use holon_filesystem::fs_port::walk_directory;
use org_vault_double::DOC_ID;
use org_vault_double::vault;
use proptest::prelude::*;

use crate::org_vault_double;

const E_ID: &str = "20261221T120000";

#[derive(Clone, Copy, Debug)]
enum Stored {
    Absent,
    Page,
    /// The page list follows the store with a delay.
    PageNotListed,
    Block,
}

#[derive(Clone, Debug)]
struct Case {
    stored: Stored,
    in_folder: bool,
    lines: Vec<String>,
    /// A line the user adds to the file before the restart.
    added_before_restart: Option<String>,
}

async fn run(case: &Case) -> Option<String> {
    let mut v = vault();
    let e = EntityUri::block(E_ID);
    let notes = EntityUri::block(DOC_ID);
    match case.stored {
        Stored::Absent => {}
        Stored::Page | Stored::PageNotListed => {
            let mut page = Block::new_text(e.clone(), EntityUri::no_parent(), "E");
            page.set_page(true);
            v.put(page);
            if matches!(case.stored, Stored::PageNotListed) {
                v.docs.by_id.lock().unwrap().remove(&e);
            }
        }
        Stored::Block => v.put(Block::new_text(e.clone(), notes.clone(), "E")),
    }
    let root = v.path.parent().unwrap().to_path_buf();
    let dir = if case.in_folder {
        root.join("Notes")
    } else {
        root.clone()
    };
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("E.org");
    let mut text = format!(":PROPERTIES:\n:ID: {E_ID}\n:END:\n#+TITLE: E\n");
    for line in &case.lines {
        text.push_str(&format!("* {line}\n"));
    }
    std::fs::write(&path, &text).unwrap();

    let outcome = match v.controller.on_file_changed(&path).await {
        Ok(outcome) => outcome,
        Err(err) => return Some(format!("the ingest failed: {err:#}")),
    };
    let calls = v.disclosures.calls();
    let page = v.docs.by_id.lock().unwrap().get(&e).cloned();
    let stored = v.store.lock().unwrap().get(&e).cloned();
    let overruled = calls.contains(&format!("overruled {e}"));
    let copies_now = || -> Vec<String> {
        std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| holon_core::conflict_copy::is_copy_of(p, &path))
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect()
    };
    let copies = copies_now();
    let failure = match case.stored {
        Stored::Absent | Stored::Page | Stored::PageNotListed => {
            let mut lines = case.lines.clone();
            lines.sort();
            let mut read_in: Vec<String> = v
                .store
                .lock()
                .unwrap()
                .values()
                .filter(|b| b.parent_id == e)
                .map(|b| b.content.clone())
                .collect();
            read_in.sort();
            if !page.as_ref().is_some_and(Block::is_page) {
                Some(format!("no page {e} after the ingest: {page:?}"))
            } else if overruled || !copies.is_empty() {
                Some(format!("the file's page was overruled: copies {copies:?}"))
            } else if outcome != IngestOutcome::Ingested || read_in != lines {
                Some(format!(
                    "the file was not read in: the store has {read_in:?}"
                ))
            } else {
                None
            }
        }
        Stored::Block => {
            if page.is_some() || !stored.as_ref().is_some_and(|b| !b.is_page()) {
                Some(format!(
                    "the file made the block {e} a page: registry {page:?}, store {stored:?}"
                ))
            } else if stored.as_ref().map(|b| &b.parent_id) != Some(&notes) {
                Some(format!("the block {e} moved: {stored:?}"))
            } else if copies != [text.clone()] {
                Some(format!(
                    "no single conflict copy holds the whole file {text:?}: {copies:?}"
                ))
            } else if !overruled {
                Some(format!("no notice names {e}"))
            } else if outcome != IngestOutcome::Ingested {
                Some(format!(
                    "the file is held back from write-back: {outcome:?}"
                ))
            } else if let Err(err) = v.controller.on_file_changed(&path).await {
                Some(format!("the second ingest failed: {err:#}"))
            } else if copies_now() != copies {
                Some(format!(
                    "a later ingest made a new copy: {:?}",
                    copies_now()
                ))
            } else {
                let mut expected = copies.clone();
                if let Some(line) = &case.added_before_restart {
                    let changed = format!("{text}* {line}\n");
                    std::fs::write(&path, &changed).unwrap();
                    expected.push(changed);
                }
                expected.sort();
                let sorted_copies = || {
                    let mut now = copies_now();
                    now.sort();
                    now
                };
                match boot(&v).await {
                    Err(err) => Some(err),
                    Ok(()) if sorted_copies() != expected => Some(format!(
                        "a restart made other copies than {expected:?}: {:?}",
                        sorted_copies()
                    )),
                    Ok(()) => None,
                }
            }
        }
    };
    failure.map(|f| format!("{f}; outcome {outcome:?}, disclosures {calls:?}"))
}

/// The boot over every file of the vault the formats handle, as the
/// file-sync task runs it.
async fn boot(v: &org_vault_double::Vault) -> Result<(), String> {
    let root = v.path.parent().unwrap();
    let mut controller = v.restart();
    controller
        .initialize()
        .await
        .map_err(|e| format!("initialize: {e:#}"))?;
    controller.begin_initial_scan();
    let formats = holon_orgmode::file_sync_controller::org_only_format_registry();
    for path in walk_directory(root)
        .files
        .into_iter()
        .filter(|p| formats.handles(p))
    {
        let _ingested = controller
            .on_file_changed(&path)
            .await
            .map_err(|e| format!("scan {}: {e:#}", path.display()))?;
    }
    controller
        .finish_initial_scan(30_000)
        .await
        .map_err(|e| format!("finish the scan: {e:#}"))
}

fn check(case: &Case) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    if let Some(failure) = rt.block_on(run(case)) {
        panic!("{case:?}: {failure}");
    }
}

fn case_strategy() -> impl Strategy<Value = Case> {
    (
        prop_oneof![
            Just(Stored::Absent),
            Just(Stored::Page),
            Just(Stored::PageNotListed),
            Just(Stored::Block)
        ],
        any::<bool>(),
        prop::collection::vec("[a-z]{1,8}( [a-z]{1,8})?", 0..3),
        prop::option::of("[a-z]{1,8}"),
    )
        .prop_map(|(stored, in_folder, lines, added_before_restart)| Case {
            stored,
            in_folder,
            lines,
            added_before_restart,
        })
}

#[test]
fn a_file_naming_a_stored_block_makes_no_page_of_it() {
    check(&Case {
        stored: Stored::PageNotListed,
        in_folder: false,
        lines: vec!["a line".into()],
        added_before_restart: None,
    });
    proptest!(ProptestConfig {
        cases: 48,
        failure_persistence: None,
        ..ProptestConfig::default()
    }, |(case in case_strategy())| check(&case));
}
