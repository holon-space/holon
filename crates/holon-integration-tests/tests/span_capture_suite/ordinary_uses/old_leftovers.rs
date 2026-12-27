//! Row 1 with leftovers: the program before kept a copy of an edit, undid a
//! deletion, refused two files, could not save an edit, or shared a page.

use holon_conditions::Condition;

use super::*;

const LORO: &[u8] = include_bytes!("../../fixtures/old_leftovers_loro.tar.gz");
const STORE: &[u8] = include_bytes!("../../fixtures/old_leftovers_store.tar.gz");
const SHARE: &[u8] = include_bytes!("../../fixtures/old_leftovers_share.tar.gz");

/// Longer than Holon waits before a copied line gets its own id.
const COPIES_SETTLE: Duration = Duration::from_secs(35);
const TWO_STARTS: Duration = Duration::from_secs(115);

/// The old program held this edit, and its file did not.
const UNSAVED: &str = "Unsaved/Unsaved page.org";
const UNSAVED_WORD: &str = "word111";
/// This file holds a copy of two lines of `Day page.org`.
const COPIED: &str = "Overview.org";
/// A deleted line of this page is back.
const PUT_BACK: &str = "Day page";

const NO_SYNC: [FileSyncKind; 5] = [
    FileSyncKind::WriteWaits,
    FileSyncKind::RecordNotSaved,
    FileSyncKind::TextWaitsInSlot,
    FileSyncKind::CannotStart,
    FileSyncKind::Stopped,
];

fn conditions(vault: &Vault) -> Vec<Condition> {
    let bus = vault.app.injector().expect("Holon runs");
    let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
    bus.current()
}

fn kind(condition: &Condition) -> Option<FileSyncKind> {
    match &condition.reason {
        ConditionKind::FileSync(notice) => Some(notice.kind),
        _ => None,
    }
}

/// The made up words of a text; no id holds one.
fn made_up(text: &str) -> impl Iterator<Item = String> {
    let ours = words(text).filter(|word| word.starts_with("word"));
    ours.map(str::to_string)
}

/// The lines without the ids, the marks of a share and the drawers: a file
/// gets the ids that it lacks, and no file has the mark of a share.
fn user_lines(text: &str) -> Vec<&str> {
    let own = [":PROPERTIES:", ":ID:", ":shared-tree-id:", ":END:", "#+ID:"];
    let by_user = |line: &&str| !own.iter().any(|start| line.starts_with(start));
    text.lines().filter(by_user).collect()
}

/// The ids of the copied lines, each with the other file that has it.
fn shared_ids(files: &Files) -> Vec<(&String, &str)> {
    let ids = |text| str::lines(text).filter(|line| line.starts_with(":ID:"));
    let copied: BTreeSet<&str> = ids(&files[COPIED].text).collect();
    let others = files.iter().filter(|(name, _)| *name != COPIED);
    others
        .flat_map(|(name, file)| ids(&file.text).map(move |id| (name, id)))
        .filter(|(_, id)| copied.contains(id))
        .collect()
}

/// The faults of the present state. `held`: the words that the old program
/// held in its files and in its store.
async fn faults(vault: &Vault, old: &Files, held: &BTreeSet<String>) -> Result<Vec<String>> {
    let files = vault.files()?;
    let conditions = conditions(vault);
    let told = |what: &str| {
        let mut all = conditions.iter();
        all.any(|condition| format!("{condition:?}").contains(what))
    };
    let store = vault.store().await?;
    let in_store: BTreeSet<String> = (store.iter_blocks())
        .flat_map(|block| made_up(&block.content).collect::<Vec<_>>())
        .collect();
    let in_files: BTreeSet<String> = (files.values())
        .flat_map(|file| made_up(&file.text))
        .collect();
    let mut faults = Vec::new();
    for word in held {
        if !in_files.contains(word) && !in_store.contains(word) {
            faults.push(format!("WORD GONE: {word}"));
        }
    }
    for (name, file) in &files {
        let only_here: Vec<String> = made_up(&file.text)
            .filter(|word| !in_store.contains(word))
            .collect();
        if !only_here.is_empty() && !told(name) {
            faults.push(format!("NOT TOLD: {name:?} alone holds {only_here:?}"));
        }
        if name.starts_with(KEPT) && !told(name) {
            faults.push(format!("COPY NOT NAMED: {name:?}"));
        }
    }
    if let Some(unsaved) = files.get(UNSAVED)
        && !unsaved.text.contains(UNSAVED_WORD)
    {
        faults.push(format!("STILL NOT SAVED: {UNSAVED_WORD}"));
    }
    if old.contains_key(COPIED) {
        for (name, id) in shared_ids(&files) {
            faults.push(format!("SAME ID: {COPIED:?} and {name:?} hold {id:?}"));
        }
        let put_back = |condition: &Condition| {
            kind(condition) == Some(FileSyncKind::PutBack)
                && format!("{condition:?}").contains(PUT_BACK)
        };
        if !conditions.iter().any(put_back) {
            faults.push(format!("NOT TOLD: a deleted line of {PUT_BACK} is back"));
        }
    }
    let waits = conditions
        .iter()
        .filter(|condition| kind(condition).is_some_and(|kind| NO_SYNC.contains(&kind)));
    faults.extend(waits.map(|condition| format!("HOLON WAITS: {condition:?}")));
    Ok(faults)
}

async fn two_starts(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    packed: &[u8],
    in_store_only: &[&str],
) -> Result<Vec<String>> {
    let mut vault = Vault::unpack(rt, loro, packed)?;
    let old = vault.files()?;
    let mut held: BTreeSet<String> = old.values().flat_map(|file| made_up(&file.text)).collect();
    held.extend(in_store_only.iter().map(|word| word.to_string()));
    let mut before = old.clone();
    let mut told_before = None;
    for (after, wait) in [
        ("the first start", COPIES_SETTLE),
        ("the second start", LATE),
    ] {
        vault.app.start_app(true).await?;
        tokio::time::sleep(wait).await;
        vault.stops_to_change(after).await?;
        for condition in conditions(&vault) {
            println!("[left] NOTICE after {after}: {condition:?}");
        }
        let found = faults(&vault, &old, &held).await?;
        let found = found
            .into_iter()
            .map(|fault| format!("{fault} after {after}"));
        vault.broken.extend(found);

        let now = vault.files()?;
        for (name, file) in &now {
            if before.get(name).is_none_or(|was| was.text != file.text) {
                println!("[left] CHANGED by {after}: {name:?}: {:?}", file.text);
            }
        }
        let (mut must_stay, mut is) = (before.clone(), now.clone());
        // The start of a day makes the journal page of that day.
        is.retain(|name, _| before.contains_key(name) || !name.starts_with("Journals"));
        if told_before.is_none() {
            must_stay.remove(UNSAVED);
            is.remove(UNSAVED);
            let copied_ids: BTreeSet<&str> = if before.contains_key(COPIED) {
                shared_ids(&before).into_iter().map(|(_, id)| id).collect()
            } else {
                BTreeSet::new()
            };
            for (name, was) in &before {
                let new = now.get(name).filter(|new| new.text != was.text);
                // Only a copied line may get another id.
                let keeps_ids = |new: &&File| {
                    let mut ids = was.text.lines().filter(|line| line.contains("ID: "));
                    ids.all(|id| {
                        name == COPIED && copied_ids.contains(id)
                            || new.text.lines().any(|line| line == id)
                    })
                };
                let same = |new: &File| user_lines(&new.text) == user_lines(&was.text);
                if new.filter(keeps_ids).is_some_and(same) {
                    must_stay.remove(name);
                    is.remove(name);
                }
            }
        }
        vault.same_files(&must_stay, &is, after);
        before = vault.nothing(now).await?;

        let told: BTreeSet<String> = conditions(&vault)
            .iter()
            .filter(|condition| kind(condition).is_some())
            .map(|condition| format!("{condition:?}"))
            .collect();
        if let Some(was) = told_before.replace(told.clone()) {
            for notice in was.symmetric_difference(&told) {
                let what = if told.contains(notice) { "NEW" } else { "GONE" };
                vault
                    .broken
                    .push(format!("NOTICE {what} after {after}: {notice}"));
            }
        }
        vault.stop().await?;
    }
    Ok(vault.broken)
}

fn check_old(name: &str, loro: bool, packed: &[u8], in_store_only: &[&str]) {
    let rt = runtime();
    let start = std::time::Instant::now();
    let broken = rt.block_on(async {
        tokio::time::timeout(TWO_STARTS, two_starts(&rt, loro, packed, in_store_only))
            .await
            .expect("the case ends")
            .unwrap_or_else(|e| panic!("{name}: {e:#}"))
    });
    report(&format!("old leftovers, {name}"), start, &broken);
    assert!(broken.is_empty(), "{broken:#?}");
}

/// Fixed cases: the only input is the stored state of an older program.
#[test]
fn row_1_old_vault_with_leftovers_loro() {
    check_old("loro", true, LORO, &[UNSAVED_WORD]);
}

#[test]
fn row_1_old_vault_with_leftovers_store() {
    check_old("store", false, STORE, &[UNSAVED_WORD]);
}

#[test]
fn row_1_old_vault_with_leftovers_share() {
    check_old("share", true, SHARE, &[]);
}

const SHARED: &str = "Shared page.org";
/// A line of `Own page.org`, pasted into the file of the shared page with other
/// words.
const PASTED: &str = "* word64 pasted\n:PROPERTIES:\n:ID: own-own-1\n:END:\n";

/// The file of the shared page and its `file` row as the program before leaves
/// them when it holds the file for a pasted line and nobody answered.
fn hold_for_a_pasted_line(vault: &Vault) -> Result<()> {
    use holon_turso::turso::ConnectOpts;
    use holon_turso::turso::TursoBackend;

    let path = vault.app.org_root().join(SHARED);
    let text = std::fs::read_to_string(&path)? + PASTED;
    std::fs::write(&path, &text)?;
    let written = std::fs::metadata(&path)?.modified()?;
    let cell = serde_json::json!({
        "format": "org",
        "reason": "the file of the shared page block:own-shared declares blocks of another \
                   document (block:own-own-1); reading it in moves them into the shared page, to \
                   every peer. Held: publish them here as new blocks, edit the file, or rewrite \
                   it from Holon to drop the file edits",
        "modified_ns": u64::try_from(written.duration_since(std::time::UNIX_EPOCH)?.as_nanos())?,
        "len": text.len(),
    });
    let row = EntityUri::file(SHARED);
    let db = TursoBackend::open_database(vault.app.temp_path().join("test.db"))?;
    let store = db.connect(ConnectOpts::new())?;
    store.execute(format!(
        "UPDATE file SET ingest_refusal = '{cell}' WHERE id = '{row}'"
    ))?;
    let changed = store.changes();
    anyhow::ensure!(changed == 1, "{changed} rows of {row}");
    Ok(())
}

/// What is wrong after `when`: each word of the two pages is once in the files,
/// at its page, and in the store, and no question about the file stands.
async fn faults_of_a_held_page(vault: &Vault, when: &str) -> Result<Vec<String>> {
    let mut faults = Vec::new();
    let files = vault.files()?;
    let store = vault.store().await?;
    for (word, home) in [
        ("word61", SHARED),
        ("word161", SHARED),
        ("word62", SHARED),
        ("word64", SHARED),
        ("word63", "Own page.org"),
    ] {
        let homes: Vec<&String> = files
            .iter()
            .filter(|(name, _)| !name.starts_with(KEPT))
            .flat_map(|(name, file)| {
                let times = made_up(&file.text).filter(|found| found == word).count();
                std::iter::repeat_n(name, times)
            })
            .collect();
        if homes != [home] {
            faults.push(format!("{word} IS IN {homes:?} after {when}"));
        }
        let lines = store
            .iter_blocks()
            .filter(|block| made_up(&block.content).any(|found| found == word))
            .count();
        if lines != 1 {
            faults.push(format!("{word} IS IN {lines} LINES of Holon after {when}"));
        }
    }
    for condition in conditions(vault) {
        println!("[held] NOTICE after {when}: {condition:?}");
        let asks = match &condition.reason {
            ConditionKind::ShareFileHeld { .. } => true,
            ConditionKind::FileSync(notice) => notice.question.is_some(),
            _ => false,
        };
        if asks && format!("{condition:?}").contains("Shared page") {
            faults.push(format!("A QUESTION STANDS after {when}: {condition:?}"));
        }
    }
    Ok(faults)
}

/// Fixed case, no draw: the only input is the stored state of an older program.
/// It asked about the held file of a shared page; Holon starts, the owner ends
/// the share, Holon starts again.
#[test]
#[ignore = "known red: Make no copy of an old held page when no word would be lost"]
fn row_1_an_old_held_page_keeps_both_texts_when_its_share_ends() {
    let rt = runtime();
    let start = std::time::Instant::now();
    let broken = rt.block_on(async {
        let mut vault = Vault::unpack(&rt, true, SHARE).expect("the old vault");
        hold_for_a_pasted_line(&vault).expect("the hold");
        let steps = async {
            vault.app.start_app(true).await?;
            tokio::time::sleep(COPIES_SETTLE).await;
            vault.stops_to_change("the first start").await?;
            let mut faults = faults_of_a_held_page(&vault, "the first start").await?;
            tree_op(&vault.app, "unshare", &[("id", "block:own-shared")]).await;
            vault.stops_to_change("the end of the share").await?;
            faults.extend(faults_of_a_held_page(&vault, "the end of the share").await?);
            vault.stop().await?;
            vault.app.start_app(true).await?;
            tokio::time::sleep(LATE).await;
            vault.stops_to_change("the second start").await?;
            faults.extend(faults_of_a_held_page(&vault, "the second start").await?);
            vault.stop().await?;
            anyhow::Ok(faults)
        };
        tokio::time::timeout(TWO_STARTS, steps)
            .await
            .expect("the case ends")
            .unwrap_or_else(|e| panic!("{e:#}"))
    });
    report("old held page, end of its share", start, &broken);
    assert!(broken.is_empty(), "{broken:#?}");
}
