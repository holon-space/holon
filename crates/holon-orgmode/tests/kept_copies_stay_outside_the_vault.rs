//! A kept copy lies under `<vault root>/.holon/kept/`: no walk
//! and no watcher event reaches it, so a restart's boot scan ingests nothing
//! of it, even an org file of headlines with ids. Copies made in the same
//! millisecond keep the source file name and never replace each other.
//!
//! @pbt kind harness
//! @pbt covers kept-copy-outside-the-vault — copies of drawn source files (also
//! .org), several per call and per millisecond: never walked, never admitted
//! by the watcher's filter, the boot leaves the store unchanged, the names are
//! distinct and keep the source name
//! @pbt gate nextest (holon-orgmode, test binary `main`)

use std::collections::BTreeSet;
use std::path::PathBuf;

use holon_filesystem::VaultFilter;
use holon_filesystem::fs_port::walk_directory;
use proptest::prelude::*;

use crate::org_vault_double::Vault;
use crate::org_vault_double::vault;

/// A vault file's path below the root, and the texts kept of it per call.
#[derive(Debug, Clone)]
struct Keep {
    rel: PathBuf,
    calls: Vec<Vec<String>>,
}

fn any_keep() -> impl Strategy<Value = Keep> {
    let dir = prop::option::of(prop::sample::select(vec!["sub", "a b", "sub/deep"]));
    let stem = "[a-z][a-z0-9 _-]{0,12}";
    let ext = prop::sample::select(vec!["org", "md", "txt"]);
    // An org text of a headline with an id: ingested, it would add a block.
    let text = prop_oneof![0u32..3, 3u32..1000]
        .prop_map(|n| format!("* kept {n}\n:PROPERTIES:\n:ID: kept-{n}\n:END:\nbody {n}\n"));
    let calls = prop::collection::vec(prop::collection::vec(text, 1..4), 1..4);
    (dir, stem, ext, calls).prop_map(|(dir, stem, ext, calls)| {
        let name = PathBuf::from(format!("{stem}.{ext}"));
        Keep {
            rel: dir.map_or(name.clone(), |d| PathBuf::from(d).join(&name)),
            calls,
        }
    })
}

/// Each stored block as (id, parent, content).
fn store(v: &Vault) -> BTreeSet<(String, String, String)> {
    v.store
        .lock()
        .unwrap()
        .values()
        .map(|b| {
            (
                b.id.as_str().to_string(),
                b.parent_id.as_str().to_string(),
                b.content.clone(),
            )
        })
        .collect()
}

/// The boot over every file the walk yields, as the file-sync task runs it.
async fn boot(v: &Vault) -> Result<(), String> {
    let root = v.path.parent().unwrap();
    let mut controller = v.restart();
    controller
        .initialize()
        .await
        .map_err(|e| format!("initialize: {e:#}"))?;
    controller.begin_initial_scan();
    for path in walk_directory(root).files {
        let _ = controller
            .on_file_changed(&path)
            .await
            .map_err(|e| format!("scan {}: {e:#}", path.display()))?;
    }
    controller
        .finish_initial_scan(30_000)
        .await
        .map_err(|e| format!("finish the scan: {e:#}"))
}

async fn kept_copies_stay_outside(keep: &Keep) -> Result<(), String> {
    let mut v = vault();
    boot(&v).await?;
    let before = store(&v);
    let root = v.path.parent().unwrap().to_path_buf();
    let source = root.join(&keep.rel);
    let mut copies: Vec<(PathBuf, String)> = Vec::new();
    for texts in &keep.calls {
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let made = v
            .controller
            .keep_copy(&source, &refs, holon_conditions::KeptCopy::HeldText)
            .await
            .map_err(|e| format!("keep a copy of {}: {e:#}", source.display()))?;
        if made.len() != texts.len() {
            return Err(format!("{} texts gave the copies {made:?}", texts.len()));
        }
        copies.extend(made.into_iter().zip(texts.iter().cloned()));
    }
    let kept_dir = root.join(".holon").join("kept");
    let stem = source.file_stem().unwrap().to_str().unwrap();
    let names: BTreeSet<&PathBuf> = copies.iter().map(|(c, _)| c).collect();
    let kept: BTreeSet<&String> = copies.iter().map(|(_, text)| text).collect();
    if names.len() != kept.len() {
        return Err(format!("not one copy for each different text: {copies:?}"));
    }
    let filter = VaultFilter::for_root(&root);
    for (copy, text) in &copies {
        let held = std::fs::read_to_string(copy).map_err(|e| format!("read {copy:?}: {e}"))?;
        if held != *text {
            return Err(format!("{copy:?} holds {held:?}, not {text:?}"));
        }
        let name = copy.file_name().unwrap().to_str().unwrap();
        if copy.parent() != kept_dir.join(&keep.rel).parent() || !name.starts_with(stem) {
            return Err(format!(
                "{copy:?} is not named after {source:?} in {kept_dir:?}"
            ));
        }
        if filter.admits(copy) {
            return Err(format!(
                "the watcher's filter admits the kept copy {copy:?}"
            ));
        }
    }
    let walked: Vec<PathBuf> = walk_directory(&root)
        .files
        .into_iter()
        .filter(|f| f.starts_with(&kept_dir))
        .collect();
    if !walked.is_empty() {
        return Err(format!("the walk yields kept copies {walked:?}"));
    }
    boot(&v).await?;
    let after = store(&v);
    match after == before {
        true => Ok(()),
        false => Err(format!(
            "the boot changed the store: added {:?}, removed {:?}",
            after.difference(&before).collect::<Vec<_>>(),
            before.difference(&after).collect::<Vec<_>>()
        )),
    }
}

#[test]
fn kept_copies_stay_outside_the_vault() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    proptest!(ProptestConfig::with_cases(16), |(keep in any_keep())| {
        rt.block_on(kept_copies_stay_outside(&keep)).map_err(TestCaseError::fail)?;
    });
}
