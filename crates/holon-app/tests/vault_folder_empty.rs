//! A start while the disk of the vault is away, with an empty folder in its
//! place and the database beside the vault: no page goes from Holon.
//!
//! An example, not a PBT: one state of the disk, and each case starts the real
//! app two times.
//!
//! @pbt kind harness
//! @pbt covers vault-away — pages stay when the vault folder is empty

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::time::Duration;

use holon_conditions::ConditionKind;
use holon_conditions::FileSyncKind;

use crate::first_start_shows_home::App;
use crate::first_start_shows_home::start;

const DEADLINE: Duration = Duration::from_secs(60);
const PAGES: [&str; 2] = ["Alpha", "Beta"];

async fn at_rest(app: &App) {
    let sync = app
        .injector
        .resolve_async::<holon_app::file_sync::FileSyncStarted>()
        .await;
    tokio::time::timeout(DEADLINE, sync.handle.wait_at_rest())
        .await
        .expect("the file sync does not come to rest")
        .expect("the file sync runs");
}

async fn blocks(app: &App) -> BTreeMap<String, String> {
    let sql = "SELECT id, content FROM block";
    let rows = app.engine.db_handle().query(sql, HashMap::new()).await;
    let rows = rows.expect("read the blocks");
    let text = |row: &holon_core::storage::types::StorageEntity, key: &str| {
        let value = row.get(key).and_then(|v| v.as_string());
        value.expect("a text").to_string()
    };
    rows.iter()
        .map(|row| (text(row, "id"), text(row, "content")))
        .collect()
}

/// Holon asks what to do with the page `title`, whose file is not there.
fn asks_about(app: &App, title: &str) -> bool {
    let named = format!("“{title}”");
    app.conditions.current().iter().any(|c| {
        matches!(&c.reason, ConditionKind::FileSync(notice)
            if notice.kind == FileSyncKind::NoFile && notice.detail.headline.contains(&named))
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pages_stay_when_the_vault_folder_is_empty() {
    let ground = tempfile::tempdir().expect("a folder");
    let vault = ground.path().join("vault");
    holon_app::vault_lock::ensure_vault_dir(&vault).expect("the vault");
    for title in PAGES {
        let id = title.to_lowercase();
        let text = format!(
            "* Heading of {title}\n:PROPERTIES:\n:ID: {id}\n:END:\n\
             ** A line of {title}\n:PROPERTIES:\n:ID: {id}-1\n:END:\n"
        );
        std::fs::write(vault.join(format!("{title}.org")), text).expect("write a page");
    }
    let app = start(&vault, ground.path(), false, true).await;
    at_rest(&app).await;
    let before = blocks(&app).await;
    assert!(before.contains_key("block:alpha-1"), "{before:?}");
    app.stop().await;

    std::fs::rename(&vault, ground.path().join("aside")).expect("the disk goes away");
    std::fs::create_dir(&vault).expect("its empty mount point");
    let app = start(&vault, ground.path(), false, true).await;
    // The pages stay because the last synced texts lie in the vault
    // (`.holon/bases`), so the sync asks: outside of it they lose this
    // protection.
    let began = std::time::Instant::now();
    let after = loop {
        let after = blocks(&app).await;
        let a_block_went = before.keys().any(|id| !after.contains_key(id));
        if a_block_went || PAGES.iter().all(|title| asks_about(&app, title)) {
            break after;
        }
        assert!(began.elapsed() < DEADLINE, "Holon asks about no page");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let gone = |after: &BTreeMap<String, String>| -> Vec<String> {
        let changed = before
            .iter()
            .filter(|(id, text)| after.get(*id) != Some(text));
        changed.map(|(id, text)| format!("{id} {text:?}")).collect()
    };
    assert_eq!(gone(&after), Vec::<String>::new(), "gone or changed");
    at_rest(&app).await;
    assert_eq!(
        gone(&blocks(&app).await),
        Vec::<String>::new(),
        "gone at rest"
    );
    app.stop().await;
}
