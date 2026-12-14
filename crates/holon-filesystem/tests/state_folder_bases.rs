//! The merge bases live in `<vault>/.holon/bases`, inside a vault that other
//! devices write. Whatever is there, the bases change no file but their own
//! base-named files in a real `bases`, and each call fails, naming the path,
//! when a folder on the way or the file it reads is a link, the wrong type
//! or a FIFO.
//!
//! @pbt kind property
//! @pbt gate nextest (holon-filesystem)
#![cfg(unix)]

mod state_folder_support;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use holon_api::EntityUri;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_filesystem::fs_port::RealFileSystem;
use proptest::prelude::*;
use state_folder_support::Entry;
use state_folder_support::Ground;
use state_folder_support::Kind;
use state_folder_support::any_kind;

const NAMES: [&str; 4] = [".holon", "bases", "base", "intent"];
const ORPHAN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// The kinds of `.holon`, `bases`, and the base and the Intent of one row.
#[derive(Debug, Clone, Copy)]
struct Bases {
    holon: Kind,
    bases: Kind,
    base: Kind,
    intent: Kind,
}

impl Bases {
    fn kinds(&self) -> [Kind; 4] {
        [self.holon, self.bases, self.base, self.intent]
    }

    /// How many names exist: each lies in the one before it.
    fn depth(&self) -> usize {
        match (self.holon, self.bases) {
            (Kind::Real, Kind::Real) => 4,
            (Kind::Real, _) => 2,
            _ => 1,
        }
    }

    fn drawn(&self) -> Vec<(&'static str, Kind)> {
        NAMES
            .into_iter()
            .zip(self.kinds())
            .take(self.depth())
            .collect()
    }

    /// Each name as each kind once, the others real; `bases` first, whose
    /// link the sweep would follow.
    fn each_pair() -> Vec<Self> {
        use Kind::Real;
        let real = Self {
            holon: Real,
            bases: Real,
            base: Real,
            intent: Real,
        };
        [1, 0, 2, 3]
            .into_iter()
            .flat_map(|name| {
                let kinds = if name < 2 {
                    state_folder_support::FOLDER_KINDS_LINKS_FIRST
                } else {
                    state_folder_support::KINDS_LINKS_FIRST
                };
                kinds.map(|k| match name {
                    0 => Self { holon: k, ..real },
                    1 => Self { bases: k, ..real },
                    2 => Self { base: k, ..real },
                    _ => Self { intent: k, ..real },
                })
            })
            .collect()
    }
}

fn any_bases() -> impl Strategy<Value = Bases> {
    use Kind::Real;
    prop_oneof![
        1 => any_kind().prop_map(|holon| Bases { holon, bases: Real, base: Real, intent: Real }),
        1 => any_kind().prop_map(|bases| Bases { holon: Real, bases, base: Real, intent: Real }),
        3 => (any_kind(), any_kind())
            .prop_map(|(base, intent)| Bases { holon: Real, bases: Real, base, intent }),
    ]
}

fn row() -> EntityUri {
    EntityUri::file("page.org")
}

fn property(state: Bases) -> Result<(), TestCaseError> {
    let temp = tempfile::tempdir().unwrap();
    let ground = Ground::lay(&temp.path().join("vault"), &temp.path().join("outside"));
    let dir = ground.state().join("bases");
    let base_path = dir.join(BaseSidecars::hash(&row().to_string()));
    let intent_path = base_path.with_extension("intent");
    let paths = [ground.state(), dir.clone(), base_path, intent_path];
    let texts = ["", "", "* base\n", "* intent\n"];
    for (i, kind) in state.kinds().into_iter().enumerate().take(state.depth()) {
        ground.plant(&paths[i], kind, i < 2, texts[i]);
    }
    if state.depth() == 4 {
        std::fs::write(dir.join(ORPHAN), "an orphan base\n").unwrap();
        std::fs::write(dir.join(format!("{ORPHAN}.intent")), "an orphan intent\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "not a base\n").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join(ORPHAN), "deeper\n").unwrap();
    }
    let not_real = |i: usize| i < state.depth() && !state.kinds()[i].is_real_or_absent();
    let bad: Vec<PathBuf> = (0..4)
        .filter(|&i| not_real(i))
        .map(|i| paths[i].clone())
        .collect();
    let folder_bad = not_real(0) || not_real(1);
    let own = |path: &Path, entry: &Entry| match entry {
        Entry::Folder => *path == paths[0] || *path == paths[1],
        _ => {
            path.parent() == Some(dir.as_path())
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(state_folder_support::is_base_name)
        }
    };
    let before = ground.others(own);
    let bases = BaseSidecars::new(&ground.vault, Arc::new(RealFileSystem));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let row = row();
    let wrong = |i: usize| i < state.depth() && state.kinds()[i] == Kind::WrongType;
    let check =
        |step: &str, result: std::io::Result<()>, refused: bool| -> Result<(), TestCaseError> {
            prop_assert_eq!(
                &ground.others(own),
                &before,
                "{} changed a file the bases do not own",
                step
            );
            match result {
                Ok(()) => prop_assert!(!refused, "{} acted past {:?}", step, bad),
                Err(err) => {
                    prop_assert!(refused, "{} failed: {}", step, err);
                    state_folder_support::names_a_bad_path(&err.to_string(), &bad)?;
                }
            }
            Ok(())
        };
    check(
        "sweep",
        runtime.block_on(async { bases.sweep(std::slice::from_ref(&row)).await.map(drop) }),
        folder_bad,
    )?;
    check(
        "intents",
        runtime.block_on(async { bases.intents(std::slice::from_ref(&row)).await.map(drop) }),
        folder_bad || not_real(3),
    )?;
    check(
        "get",
        runtime.block_on(async {
            bases
                .get(&row, &BaseSidecars::hash("* base\n"))
                .await
                .map(drop)
        }),
        folder_bad || not_real(2),
    )?;
    check(
        "put_intent",
        runtime.block_on(async { bases.put_intent(&row, "* next\n").await }),
        folder_bad || wrong(3),
    )?;
    check(
        "put",
        runtime.block_on(async { bases.put(&row, "* next\n").await.map(drop) }),
        folder_bad || wrong(2),
    )?;
    check(
        "drop_intent",
        runtime.block_on(async { bases.drop_intent(&row).await }),
        folder_bad || wrong(3),
    )?;
    if state.depth() == 4 {
        prop_assert!(!dir.join(ORPHAN).exists(), "the sweep left an orphan base");
        prop_assert!(
            !dir.join(format!("{ORPHAN}.intent")).exists(),
            "the sweep left an orphan intent"
        );
    }
    Ok(())
}

#[test]
fn the_bases_change_only_their_own_files_in_a_real_folder() {
    state_folder_support::check_each(
        &NAMES,
        Bases::each_pair(),
        any_bases(),
        128,
        Bases::drawn,
        property,
    );
}
