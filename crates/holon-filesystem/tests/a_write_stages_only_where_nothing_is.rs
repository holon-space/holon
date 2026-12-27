//! Each write of the file sync stages its bytes in a new file beside the
//! target, in a vault that other devices write. Whatever another device puts
//! at that staging name between its naming and its making, the write changes
//! no file but its own and still lands.
//!
//! @pbt kind property
//! @pbt covers staging-name — a link (symbolic or hard), a folder, a FIFO or a
//! file at the staging name of put, put_intent, write_new and write_swapping:
//! no other file changes, the write lands
//! @pbt covers exchange-slot-write — a link (symbolic or hard) left at the
//! exchange slot before write_new and write_swapping: no other file changes,
//! the write lands; a first exchange, which puts no save back, writes nothing
//! and leaves the slot as it is
//! @pbt covers exchange-slot-read — a page with one name or two, a save in
//! place or by rename before the exchange, another entry at the slot before
//! the read: write_swapping returns the text the page last held, or fails
//! naming the slot; no other file changes
//! @pbt gate nextest (holon-filesystem, feature `crash-injection`)
#![cfg(all(unix, feature = "crash-injection"))]

mod state_folder_support;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use holon_api::entity_uri::EntityUri;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_filesystem::crash_injection::ExchangeMoment;
use holon_filesystem::crash_injection::act_in_exchanges_of;
use holon_filesystem::crash_injection::stop_acting_in_exchanges_of;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::RealFileSystem;
use holon_filesystem::fs_port::SlotBefore;
use holon_filesystem::fs_port::swap_temp_path;
use proptest::prelude::*;
use state_folder_support::Entry;
use state_folder_support::FILE_KINDS;
use state_folder_support::Ground;
use state_folder_support::Kind;

struct Vault {
    path: PathBuf,
    _folder: tempfile::TempDir,
}

fn vault() -> Vault {
    let folder = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(folder.path())
        .unwrap()
        .join("Notes.org");
    std::fs::write(&path, "#+TITLE: Notes\n* a line\n").unwrap();
    Vault {
        path,
        _folder: folder,
    }
}

/// Where the page file has its second name, a hard link.
#[derive(Clone, Copy, Debug)]
enum SecondName {
    InTheVault,
    OutsideTheVault,
}

/// How the user's editor saves the page file.
#[derive(Clone, Copy, Debug)]
enum SaveBy {
    InPlace,
    /// A new file goes over the page, which then has one name.
    Rename,
}

impl SaveBy {
    fn write(self, page: &Path, text: &[u8]) -> std::io::Result<()> {
        match self {
            SaveBy::InPlace => std::fs::write(page, text),
            SaveBy::Rename => {
                let new = page.with_file_name("the editor's new file");
                std::fs::write(&new, text)?;
                std::fs::rename(&new, page)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Op {
    Put,
    PutIntent,
    WriteNew,
    WriteSwapping,
}

const WRITES: [Op; 4] = [Op::Put, Op::PutIntent, Op::WriteNew, Op::WriteSwapping];
const NAMES: [&str; 4] = ["put", "put_intent", "write_new", "write_swapping"];

/// What another device or a crash can leave at the exchange slot of the
/// file before write_new and write_swapping stage anything.
const SLOT_KINDS: [Kind; 5] = [
    Kind::Absent,
    Kind::LinkToFile,
    Kind::HardLinkToFile,
    Kind::LinkInsideTheVault,
    Kind::HardLinkInsideTheVault,
];

type Case = (Op, Kind, Kind, String);

fn drawn(&(write, kind, _, _): &Case) -> Vec<(&'static str, Kind)> {
    vec![(NAMES[write as usize], kind)]
}

fn a_write_lands_and_changes_only_its_own_files(
    (write, kind, at_slot, text): Case,
) -> Result<(), TestCaseError> {
    let v = vault();
    let outside = tempfile::tempdir().unwrap();
    let root = v.path.parent().unwrap().to_path_buf();
    let ground = Ground::lay(&root, &outside.path().join("outside"));
    let state = ground.state();
    let row = EntityUri::file("page.org");
    let base = state
        .join("bases")
        .join(BaseSidecars::hash(&row.to_string()));
    let new = root.join("new.org");
    let slot = match write {
        Op::WriteNew => swap_temp_path(&new).unwrap(),
        _ => swap_temp_path(&v.path).unwrap(),
    };
    if matches!(write, Op::WriteNew | Op::WriteSwapping) {
        ground.plant(&slot, at_slot, false, "left by a crash\n");
    }
    let target: PathBuf = match write {
        Op::Put => base.clone(),
        Op::PutIntent => base.with_extension("intent"),
        Op::WriteNew => new.clone(),
        Op::WriteSwapping => v.path.clone(),
    };
    let folders = [state.clone(), state.join("bases")];
    let own = |path: &Path, entry: &Entry| match (write, entry) {
        (_, Entry::Folder) => folders.iter().any(|f| f == path),
        (Op::WriteSwapping, _) => *path == target || *path == slot,
        _ => *path == target,
    };
    let before = ground.others(own);
    let staged = ground.plant_at_staging_names(&root, kind);
    let sidecars = BaseSidecars::new(&root, Arc::new(RealFileSystem));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let landed: std::io::Result<PathBuf> = runtime.block_on(async {
        match write {
            Op::Put => sidecars.put(&row, &text).await.map(|_| target.clone()),
            Op::PutIntent => sidecars
                .put_intent(&row, &text)
                .await
                .map(|()| target.clone()),
            Op::WriteNew => RealFileSystem
                .write_new(&new, text.as_bytes())
                .await
                .map(|()| target.clone()),
            Op::WriteSwapping => {
                let holds = |p: &Path| state_folder_support::entry_of(p);
                let (page, left) = (holds(&v.path), holds(&slot));
                let first = RealFileSystem
                    .write_swapping(&v.path, text.as_bytes(), SlotBefore::Empty)
                    .await;
                match at_slot {
                    Kind::Absent => first.map(|_| target.clone()),
                    _ => {
                        let refused = first.map_err(|e| e.kind());
                        assert_eq!(refused, Err(std::io::ErrorKind::AlreadyExists));
                        assert_eq!((holds(&v.path), holds(&slot)), (page, left));
                        RealFileSystem
                            .write_swapping(&v.path, text.as_bytes(), SlotBefore::Save)
                            .await
                            .map(|_| target.clone())
                    }
                }
            }
        }
    });
    let planted = staged.planted.lock().unwrap().clone();
    drop(staged);
    let mut expected = before;
    expected.extend(planted.clone());
    prop_assert_eq!(
        &ground.others(own),
        &expected,
        "the {:?} write changed a file it does not own",
        write
    );
    prop_assert_eq!(
        planted.is_empty(),
        kind == Kind::Absent,
        "the {:?} write was staged at no name",
        write
    );
    let landed = landed.map_err(|e| {
        TestCaseError::fail(format!("the {write:?} write failed past {kind:?}: {e:#}"))
    })?;
    prop_assert_eq!(
        std::fs::read_to_string(&landed).unwrap(),
        text,
        "the {:?} write did not land at {}",
        write,
        landed.display()
    );
    Ok(())
}

/// Every write family that stages a file: each as each kind at its staging
/// name, the exchanges past each kind at the slot, then random draws.
#[test]
fn a_write_stages_only_where_nothing_is() {
    let text = || "* text\n".to_string();
    let fixed = FILE_KINDS
        .into_iter()
        .flat_map(|kind| WRITES.map(|write| (write, kind, Kind::Absent, text())))
        .chain(SLOT_KINDS.into_iter().flat_map(|at_slot| {
            [Op::WriteNew, Op::WriteSwapping].map(|write| (write, Kind::Absent, at_slot, text()))
        }))
        .collect();
    state_folder_support::check_each_of(
        &FILE_KINDS,
        &NAMES,
        fixed,
        (
            proptest::sample::select(WRITES.to_vec()),
            state_folder_support::any_file_kind(),
            proptest::sample::select(SLOT_KINDS.to_vec()),
            "[a-z* \n]{1,40}",
        ),
        32,
        drawn,
        a_write_lands_and_changes_only_its_own_files,
    );
}

#[derive(Debug, Clone)]
struct Exchanged {
    second_name: Option<SecondName>,
    save: Option<SaveBy>,
    /// What another program puts at the slot in place of the old page file.
    at_the_read: Option<Kind>,
    /// The page's text, the save and Holon's text.
    texts: [String; 3],
}

const LEFT: &str = "left by a crash\n";

fn an_exchange_returns_only_the_text_of_the_page(case: Exchanged) -> Result<(), TestCaseError> {
    let Exchanged {
        second_name,
        save,
        at_the_read,
        texts: [held, saved, ours],
    } = case;
    let v = vault();
    let outside = tempfile::tempdir().unwrap();
    let root = v.path.parent().unwrap().to_path_buf();
    let ground = Ground::lay(&root, &outside.path().join("outside"));
    let slot = swap_temp_path(&v.path).unwrap();
    std::fs::write(&v.path, &held).unwrap();
    let second = second_name.map(|at| match at {
        SecondName::InTheVault => root.join("inner/page.bak"),
        SecondName::OutsideTheVault => ground.outside.join("page.bak"),
    });
    if let Some(second) = &second {
        std::fs::hard_link(&v.path, second).unwrap();
    }
    let own = |path: &Path, _: &Entry| *path == v.path || *path == slot;
    let before = ground.others(|path, entry| own(path, entry) || Some(path) == second.as_deref());
    if let Some(save) = save {
        let text = saved.clone();
        act_in_exchanges_of(
            v.path.clone(),
            ExchangeMoment::BeforeTheExchange,
            Arc::new(move |page: &Path| save.write(page, text.as_bytes()).unwrap()),
        );
    }
    let ground = Arc::new(ground);
    if let Some(kind) = at_the_read {
        let (ground, slot) = (ground.clone(), slot.clone());
        act_in_exchanges_of(
            v.path.clone(),
            ExchangeMoment::BeforeTheRead,
            Arc::new(move |_: &Path| {
                ground.unplant(&slot);
                ground.plant(&slot, kind, false, LEFT);
            }),
        );
    }
    let returned = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(RealFileSystem.write_swapping(&v.path, ours.as_bytes(), SlotBefore::Empty));
    stop_acting_in_exchanges_of(&v.path);
    let last_held = match save {
        Some(_) => &saved,
        None => &held,
    };
    match at_the_read {
        None | Some(Kind::Real) => {
            let expected = match at_the_read {
                None => last_held.as_str(),
                Some(_) => LEFT,
            };
            let returned = returned.map_err(|e| TestCaseError::fail(format!("refused: {e:#}")))?;
            prop_assert_eq!(returned.as_deref(), Some(expected), "the returned text");
            prop_assert_eq!(
                state_folder_support::entry_of(&slot),
                Some(Entry::File(expected.as_bytes().to_vec())),
                "the slot"
            );
        }
        Some(kind) => {
            let e = match returned {
                Err(e) => e,
                Ok(text) => {
                    return Err(TestCaseError::fail(format!(
                        "the exchange took {text:?} from a {kind:?} at the slot"
                    )));
                }
            };
            state_folder_support::names_a_bad_path(&e.to_string(), std::slice::from_ref(&slot))?;
            // Each of these kinds says that the page was not written.
            prop_assert!(
                !matches!(
                    e.kind(),
                    std::io::ErrorKind::Unsupported
                        | std::io::ErrorKind::AlreadyExists
                        | std::io::ErrorKind::ReadOnlyFilesystem
                        | std::io::ErrorKind::PermissionDenied
                ),
                "the refusal is of kind {:?}: {e}",
                e.kind()
            );
            let same = tempfile::tempdir().unwrap();
            let same = same.path().join("same");
            ground.plant(&same, kind, false, LEFT);
            prop_assert_eq!(
                state_folder_support::entry_of(&slot),
                state_folder_support::entry_of(&same),
                "Holon changed the entry at the slot"
            );
        }
    }
    prop_assert_eq!(
        std::fs::read_to_string(&v.path).unwrap(),
        ours,
        "the page holds Holon's text"
    );
    if let Some(second) = &second {
        let expected = match save {
            Some(SaveBy::InPlace) => &saved,
            Some(SaveBy::Rename) | None => &held,
        };
        prop_assert_eq!(
            &std::fs::read_to_string(second).unwrap(),
            expected,
            "the second name"
        );
    }
    prop_assert_eq!(
        ground.others(|path, entry| own(path, entry) || Some(path) == second.as_deref()),
        before,
        "the exchange changed a file it does not own"
    );
    Ok(())
}

/// Every save before every exchange of a page with one name and with two, each
/// entry at the slot before the read, then random draws.
#[test]
fn an_exchange_reads_the_slot_only_as_the_page_file() {
    let second_names = [
        None,
        Some(SecondName::InTheVault),
        Some(SecondName::OutsideTheVault),
    ];
    let saves = [None, Some(SaveBy::InPlace), Some(SaveBy::Rename)];
    let case = |second_name, save, at_the_read| Exchanged {
        second_name,
        save,
        at_the_read,
        texts: ["* held\n", "* saved\n", "* ours\n"].map(String::from),
    };
    let fixed = second_names
        .into_iter()
        .flat_map(|second_name| saves.map(|save| case(second_name, save, None)))
        .chain(FILE_KINDS.map(|kind| case(None, None, Some(kind))))
        .collect();
    state_folder_support::check_each_of(
        &FILE_KINDS,
        &["slot"],
        fixed,
        (
            proptest::sample::select(second_names.to_vec()),
            proptest::sample::select(saves.to_vec()),
            proptest::option::of(state_folder_support::any_file_kind()),
            proptest::array::uniform3("[a-z* \n]{1,40}"),
        )
            .prop_map(|(second_name, save, at_the_read, texts)| Exchanged {
                second_name,
                save,
                at_the_read,
                texts,
            }),
        48,
        |case| {
            case.at_the_read
                .map(|kind| ("slot", kind))
                .into_iter()
                .collect()
        },
        an_exchange_returns_only_the_text_of_the_page,
    );
}
