//! The disk port on the real disk of the host, and on each disk that
//! `HOLON_EXCHANGE_FOLDERS=<folder>=exchanges:<folder>=refuses` names.
//!
//! The oracle is what the test wrote, never what the port says. Each test
//! prints its counts; a case that never came up is red.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::Failure;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::FilePort;
use holon_file_sync::file_port::KeptCopy;
use holon_file_sync::file_port::ListedKind;
use holon_file_sync::file_port::Scope;
use holon_file_sync::file_port::SlotEnd;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::SlotSeen;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Shown;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_file_sync_ports::disk::DiskFiles;
use holon_file_sync_ports::disk::Seams;
use holon_file_sync_ports::disk::Step;
use proptest::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Disk {
    Exchanges,
    Refuses,
}

fn disks() -> Vec<(PathBuf, Disk)> {
    let Ok(list) = std::env::var("HOLON_EXCHANGE_FOLDERS") else {
        return vec![(std::env::temp_dir(), Disk::Exchanges)];
    };
    list.split(':')
        .map(|entry| match entry.rsplit_once('=') {
            Some((path, "exchanges")) => (path.into(), Disk::Exchanges),
            Some((path, "refuses")) => (path.into(), Disk::Refuses),
            _ => panic!("no <folder>=exchanges|refuses: {entry}"),
        })
        .collect()
}

fn exchanging() -> Vec<PathBuf> {
    disks()
        .into_iter()
        .filter(|(_, d)| *d == Disk::Exchanges)
        .map(|(p, _)| p)
        .collect()
}

/// A vault folder below `at`, by its real path, with its mark `.holon/`.
fn vault(at: &Path) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in(at).unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".holon")).unwrap();
    (dir, root)
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
}

fn key(path: &str) -> FileKey {
    FileKey::parse(path).unwrap()
}

fn text_at(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn shown(path: &Path) -> Shown {
    let meta = std::fs::metadata(path).unwrap();
    use std::os::unix::fs::MetadataExt;
    Shown {
        text: std::fs::read_to_string(path).unwrap().into(),
        stamp: Stamp {
            modified_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            size: meta.size(),
            inode: meta.ino(),
        },
    }
}

/// The names in `dir` and below it, without the files that macOS adds on
/// disks without extended attributes.
fn tree(dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if name.starts_with("._") {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            out.extend(
                tree(&entry.path())
                    .into_iter()
                    .map(|n| format!("{name}/{n}")),
            );
        } else {
            out.insert(name);
        }
    }
    out
}

struct Counts(Mutex<BTreeMap<String, u32>>);

impl Counts {
    fn new() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }
    fn add(&self, key: impl Into<String>) {
        *self.0.lock().unwrap().entry(key.into()).or_default() += 1;
    }
    /// Prints the counts; each of `must` must have come up.
    fn check(&self, test: &str, must: &[&str]) {
        let counts = self.0.lock().unwrap();
        println!("COUNT {test}: {counts:?}");
        for key in must {
            assert!(
                counts.get(*key).is_some_and(|n| *n > 0),
                "{test}: never came up: {key}"
            );
        }
    }
}

fn runner(cases: u32) -> proptest::test_runner::TestRunner {
    proptest::test_runner::TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
}

/// The fixed cases first, then `cases` random ones, through one property.
fn fixed_then_random<S: Strategy>(
    fixed: impl IntoIterator<Item = S::Value>,
    cases: u32,
    strategy: S,
    property: impl Fn(S::Value) -> Result<(), TestCaseError>,
) -> Result<(), String> {
    for case in fixed {
        let shown = format!("{case:?}");
        property(case).map_err(|e| format!("fixed case {shown}: {e}"))?;
    }
    runner(cases)
        .run(&strategy, property)
        .map_err(|e| e.to_string())
}

/// What another program does to the page while Holon writes it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Other {
    Nothing,
    /// A new file under another name, then a rename over the page.
    SavesByRename,
    /// Opens the page, empties it and writes its text through the same file.
    SavesInPlace,
    Deletes,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Order {
    OtherFirst,
    HolonFirst,
    SameTime,
}

const THEIRS: &str = "saved by the other program";

fn act(page: &Path, other: Other) {
    match other {
        Other::Nothing => {}
        Other::SavesByRename => {
            let theirs = page.with_file_name("theirs.tmp");
            std::fs::write(&theirs, THEIRS).unwrap();
            std::fs::rename(&theirs, page).unwrap();
        }
        Other::SavesInPlace => {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(page)
            {
                file.write_all(THEIRS.as_bytes()).unwrap();
            }
        }
        Other::Deletes => {
            let _ = std::fs::remove_file(page);
        }
    }
}

/// Assures: on a disk that exchanges, no save of another program is lost and
/// none is replaced unseen, whichever comes first: its text is in the page or
/// in the slot, and `came_off` is what the slot held. On a disk without the
/// exchange nothing changes and the end says that no try will work.
#[test]
fn an_exchange_loses_no_save() {
    for (folder, disk) in disks() {
        let counts = Counts::new();
        let others = prop_oneof![
            Just(Other::Nothing),
            Just(Other::SavesByRename),
            Just(Other::SavesInPlace),
            Just(Other::Deletes)
        ];
        let orders = prop_oneof![
            Just(Order::OtherFirst),
            Just(Order::HolonFirst),
            Just(Order::SameTime)
        ];
        let result = runner(256).run(
            &("[a-z]{1,12}", ".{0,2000}", others, orders),
            |(before, holon, other, order)| {
                prop_assume!(before != holon && holon != THEIRS);
                let (_dir, root) = vault(&folder);
                let page = root.join("page.org");
                std::fs::write(&page, &before).unwrap();
                let port = DiskFiles::open(&root);
                let rt = rt();
                let change = FileChange::Exchange {
                    path: key("page.org"),
                    expect: shown(&page),
                    text: holon.clone().into(),
                };
                if disk == Disk::Refuses {
                    let slot = rt.block_on(port.free_slot(&key("page.org")));
                    prop_assert!(matches!(slot, Err(Failure::Never(_))), "{slot:?}");
                    let end = rt.block_on(port.change(&change, &SlotName(".holon/slots/x".into())));
                    prop_assert!(
                        matches!(end, FileEnd::NotStarted(Failure::Never(_))),
                        "{end:?}"
                    );
                    prop_assert_eq!(text_at(&page), Some(before));
                    prop_assert_eq!(
                        tree(&root)
                            .into_iter()
                            .filter(|n| !n.starts_with(".holon/"))
                            .collect::<Vec<_>>(),
                        ["page.org"]
                    );
                    counts.add("refused");
                    return Ok(());
                }
                let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
                let slot_path = port.slot_path(&slot);
                let exchange = || rt.block_on(port.change(&change, &slot));
                let end = match order {
                    Order::OtherFirst => {
                        act(&page, other);
                        exchange()
                    }
                    Order::HolonFirst => {
                        let end = exchange();
                        act(&page, other);
                        end
                    }
                    Order::SameTime => {
                        let start = Barrier::new(2);
                        std::thread::scope(|s| {
                            s.spawn(|| {
                                start.wait();
                                act(&page, other);
                            });
                            start.wait();
                            exchange()
                        })
                    }
                };
                let (there, in_slot) = (text_at(&page), text_at(&slot_path));
                if let FileEnd::NotStarted(Failure::Now(_)) = &end {
                    prop_assert_eq!(other, Other::Deletes);
                    prop_assert_eq!(&there, &None);
                    prop_assert_eq!(&in_slot, &None);
                    counts.add(format!("{order:?}: deleted first"));
                    return Ok(());
                }
                let FileEnd::Changed {
                    came_off: Some(came_off),
                    now: Some(_),
                } = &end
                else {
                    return Err(TestCaseError::fail(format!("{end:?}")));
                };
                if other != Other::SavesInPlace || order != Order::SameTime {
                    prop_assert_eq!(
                        Some(came_off.text.to_string()),
                        in_slot.clone(),
                        "the text that came off stays in its slot"
                    );
                }
                let ended = match (other, there.as_deref(), in_slot.as_deref()) {
                    (Other::Nothing, Some(t), Some(s)) if t == holon && s == before => "alone",
                    (Other::SavesByRename | Other::SavesInPlace, Some(t), Some(THEIRS))
                        if t == holon =>
                    {
                        "theirs in the slot"
                    }
                    (Other::SavesByRename | Other::SavesInPlace, Some(THEIRS), Some(s))
                        if s == before =>
                    {
                        "theirs in the page"
                    }
                    (Other::Deletes, None, Some(s)) if s == before => "deleted after",
                    end => {
                        return Err(TestCaseError::fail(format!(
                            "no order of the two acts gives this end: {end:?}"
                        )));
                    }
                };
                let of_other_order: &[&str] = match order {
                    Order::OtherFirst => &["theirs in the page", "deleted after"],
                    Order::HolonFirst => &["theirs in the slot"],
                    Order::SameTime => &[],
                };
                prop_assert!(
                    !of_other_order.contains(&ended),
                    "{:?} {:?}: {}",
                    order,
                    other,
                    ended
                );
                counts.add(format!("{order:?}: {ended}"));
                Ok(())
            },
        );
        result.unwrap_or_else(|e| panic!("{disk:?} {}: {e}", folder.display()));
        counts.check(
            &format!("an_exchange_loses_no_save {disk:?} {}", folder.display()),
            match disk {
                Disk::Exchanges => &[
                    "OtherFirst: alone",
                    "OtherFirst: theirs in the slot",
                    "OtherFirst: deleted first",
                    "HolonFirst: theirs in the page",
                    "HolonFirst: deleted after",
                ],
                Disk::Refuses => &["refused"],
            },
        );
    }
}

/// Assures: a new file is there whole, or the port says `NotNew` and the file
/// that was there keeps its text; a removal puts the whole text into the slot.
#[test]
fn a_new_file_never_replaces_and_a_removal_keeps_the_text() {
    for folder in exchanging() {
        let counts = Counts::new();
        let result = runner(128).run(
            &(
                ".{0,2000}",
                proptest::option::of("[a-z]{1,12}"),
                any::<bool>(),
            ),
            |(text, there, remove)| {
                let (_dir, root) = vault(&folder);
                let page = root.join("page.org");
                if let Some(there) = &there {
                    std::fs::write(&page, there).unwrap();
                }
                let port = DiskFiles::open(&root);
                let rt = rt();
                let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
                if remove {
                    let Some(there) = there else { return Ok(()) };
                    let end = rt.block_on(port.change(
                        &FileChange::Remove {
                            path: key("page.org"),
                            expect: shown(&page),
                        },
                        &slot,
                    ));
                    let FileEnd::Changed {
                        came_off: Some(came_off),
                        now: Some(DiskSeen::Gone(_)),
                    } = end
                    else {
                        return Err(TestCaseError::fail(format!("{end:?}")));
                    };
                    prop_assert_eq!(&*came_off.text, there.as_str());
                    prop_assert_eq!(text_at(&port.slot_path(&slot)), Some(there));
                    counts.add("removed");
                    return Ok(());
                }
                let end = rt.block_on(port.change(
                    &FileChange::New {
                        path: key("page.org"),
                        text: text.clone().into(),
                    },
                    &slot,
                ));
                match (&end, &there) {
                    (
                        FileEnd::Changed {
                            came_off: None,
                            now: Some(DiskSeen::Text(now)),
                        },
                        None,
                    ) => {
                        prop_assert_eq!(&*now.text, text.as_str());
                        prop_assert_eq!(text_at(&page), Some(text));
                        counts.add("created");
                    }
                    (FileEnd::NotNew, Some(t)) => {
                        let there = text_at(&page);
                        prop_assert_eq!(there.as_ref(), Some(t));
                        counts.add("not new");
                    }
                    other => return Err(TestCaseError::fail(format!("{other:?}"))),
                }
                prop_assert!(
                    !port.slot_path(&slot).exists(),
                    "Holon's text does not stay in the slot"
                );
                Ok(())
            },
        );
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "a_new_file_never_replaces_and_a_removal_keeps_the_text",
            &["created", "not new", "removed"],
        );
    }
}

/// Assures: the process can end after each step of a change, and a new open
/// finds every text in the page or in the slot, the page whole, and gives a
/// slot name that was never used.
#[test]
fn each_step_can_be_the_last() {
    for folder in exchanging() {
        let counts = Counts::new();
        let steps = prop_oneof![Just(Step::Staged), Just(Step::Moved), Just(Step::Synced)];
        let fixed = (0..3u8)
            .flat_map(|kind| [Step::Staged, Step::Moved, Step::Synced].map(|step| (step, kind)))
            .filter(|case| *case != (Step::Staged, 2))
            .map(|(step, kind)| ("old".to_string(), "NEW".to_string(), step, kind));
        let result = fixed_then_random(
            fixed,
            64,
            ("[a-z]{1,12}", "[A-Z]{1,12}", steps, 0..3u8),
            |(before, holon, last, kind)| {
                let (_dir, root) = vault(&folder);
                let page = root.join("page.org");
                if kind != 0 {
                    std::fs::write(&page, &before).unwrap();
                }
                let change = match kind {
                    0 => FileChange::New {
                        path: key("page.org"),
                        text: holon.clone().into(),
                    },
                    1 => FileChange::Exchange {
                        path: key("page.org"),
                        expect: shown(&page),
                        text: holon.clone().into(),
                    },
                    _ => FileChange::Remove {
                        path: key("page.org"),
                        expect: shown(&page),
                    },
                };
                prop_assume!(kind != 2 || last != Step::Staged);
                let port = DiskFiles::with_seams(
                    &root,
                    Seams {
                        at_step: Some(Box::new(move |step| {
                            assert!(step != last, "the process ends here")
                        })),
                        ..Seams::default()
                    },
                );
                let slot = rt().block_on(port.free_slot(&key("page.org"))).unwrap();
                let slot_path = port.slot_path(&slot);
                let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rt().block_on(port.change(&change, &slot))
                }));
                prop_assert!(ended.is_err(), "the change ended before {last:?}");
                drop(port);
                let port = DiskFiles::open(&root);
                let (there, in_slot) = (text_at(&page), text_at(&slot_path));
                let moved = last != Step::Staged;
                let expected = match (kind, moved) {
                    (0, false) => (None, Some(holon.clone())),
                    (0, true) => (Some(holon.clone()), None),
                    (1, false) => (Some(before.clone()), Some(holon.clone())),
                    (1, true) => (Some(holon.clone()), Some(before.clone())),
                    _ => (None, Some(before.clone())),
                };
                prop_assert_eq!((there, in_slot), expected);
                if moved || kind == 0 {
                    let seen = rt().block_on(port.read_slot(&slot));
                    prop_assert!(
                        matches!(&seen, DiskSeen::Text(_) | DiskSeen::Gone(_)),
                        "{seen:?}"
                    );
                }
                let next = rt().block_on(port.free_slot(&key("page.org"))).unwrap();
                prop_assert_ne!(next, slot);
                counts.add(format!("{kind} {last:?}"));
                Ok(())
            },
        );
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        let must: Vec<String> = (0..3)
            .flat_map(|k| ["Staged", "Moved", "Synced"].map(|s| format!("{k} {s}")))
            .filter(|c| c != "2 Staged")
            .collect();
        counts.check(
            "each_step_can_be_the_last",
            &must.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }
}

/// Assures: an error in the middle of a change leaves the page as it was and
/// no text of Holon behind, also a write into the slot that fails half way.
#[test]
fn an_error_changes_nothing() {
    for folder in exchanging() {
        let counts = Counts::new();
        let result = runner(64).run(&("[a-z]{1,12}", 0..4u8), |(before, error)| {
            let (_dir, root) = vault(&folder);
            let page = root.join("page.org");
            std::fs::write(&page, &before).unwrap();
            let port = DiskFiles::with_seams(
                &root,
                Seams {
                    stage_error: error == 3,
                    ..Seams::default()
                },
            );
            let rt = rt();
            let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
            let change = FileChange::Exchange {
                path: key("page.org"),
                expect: shown(&page),
                text: "new".into(),
            };
            let end = match error {
                // Another file took the name of the slot.
                0 => {
                    std::fs::write(port.slot_path(&slot), "not Holon's").unwrap();
                    let end = rt.block_on(port.change(&change, &slot));
                    let in_slot = text_at(&port.slot_path(&slot));
                    prop_assert_eq!(in_slot.as_deref(), Some("not Holon's"));
                    end
                }
                // The page became a folder.
                1 => {
                    std::fs::remove_file(&page).unwrap();
                    std::fs::create_dir(&page).unwrap();
                    rt.block_on(port.change(&change, &slot))
                }
                // The write into the slot fails half way.
                3 => rt.block_on(port.change(&change, &slot)),
                // The page went.
                _ => {
                    std::fs::remove_file(&page).unwrap();
                    rt.block_on(port.change(&change, &slot))
                }
            };
            prop_assert!(matches!(end, FileEnd::NotStarted(_)), "{end:?}");
            match error {
                1 => prop_assert!(page.is_dir()),
                2 => prop_assert!(!page.exists()),
                _ => prop_assert_eq!(text_at(&page), Some(before)),
            }
            if error != 0 {
                prop_assert!(!port.slot_path(&slot).exists());
            }
            counts.add(format!("error {error}"));
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "an_error_changes_nothing",
            &["error 0", "error 1", "error 2", "error 3"],
        );
    }
}

/// Assures: the switch of the test turns the exchange off, as on a disk without
/// it: no try works, and nothing on the disk changes.
#[test]
fn a_disk_without_the_exchange_writes_nothing() {
    let (_dir, root) = vault(&std::env::temp_dir());
    let page = root.join("page.org");
    std::fs::write(&page, "old").unwrap();
    let port = DiskFiles::with_seams(
        &root,
        Seams {
            no_exchange: true,
            ..Seams::default()
        },
    );
    let rt = rt();
    let slot = rt.block_on(port.free_slot(&key("page.org")));
    assert!(matches!(slot, Err(Failure::Never(_))), "{slot:?}");
    for change in [
        FileChange::Exchange {
            path: key("page.org"),
            expect: shown(&page),
            text: "new".into(),
        },
        FileChange::New {
            path: key("other.org"),
            text: "new".into(),
        },
        FileChange::Remove {
            path: key("page.org"),
            expect: shown(&page),
        },
    ] {
        let end = rt.block_on(port.change(&change, &SlotName(".holon/slots/x".into())));
        assert!(
            matches!(end, FileEnd::NotStarted(Failure::Never(_))),
            "{change:?}: {end:?}"
        );
    }
    assert_eq!(text_at(&page).as_deref(), Some("old"));
    let left: Vec<_> = tree(&root)
        .into_iter()
        .filter(|n| !n.ends_with(".org") || n != "page.org")
        .collect();
    assert!(
        left.iter().all(|n| n.starts_with(".holon/")) && !left.iter().any(|n| n.contains("try.")),
        "{left:?}"
    );
    println!("COUNT a_disk_without_the_exchange_writes_nothing: 3 changes refused");
}

/// Assures: a slot name is never used again, also after a new open, also when
/// the earlier slot was never made or was removed; a late save into an older
/// slot stays there through the next write.
#[test]
fn a_slot_name_is_never_used_again() {
    for folder in exchanging() {
        let counts = Counts::new();
        let result = runner(32).run(
            &proptest::collection::vec((1..4usize, 0..3u8), 1..5),
            |opens| {
                let (_dir, root) = vault(&folder);
                let page = root.join("page.org");
                std::fs::write(&page, "v0").unwrap();
                let rt = rt();
                let mut names = BTreeSet::new();
                let mut late: Option<SlotName> = None;
                for (n, (calls, what)) in opens.into_iter().enumerate() {
                    let port = DiskFiles::open(&root);
                    for call in 0..calls {
                        let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
                        prop_assert!(names.insert(slot.clone()), "used again: {slot:?}");
                        match what {
                            0 => counts.add("never made"),
                            _ => {
                                let text = format!("v{n}-{call}");
                                let end = rt.block_on(port.change(
                                    &FileChange::Exchange {
                                        path: key("page.org"),
                                        expect: shown(&page),
                                        text: text.into(),
                                    },
                                    &slot,
                                ));
                                prop_assert!(matches!(end, FileEnd::Changed { .. }), "{end:?}");
                                if what == 1 {
                                    std::fs::remove_file(port.slot_path(&slot)).unwrap();
                                    counts.add("removed");
                                } else {
                                    std::fs::write(
                                        port.slot_path(&slot),
                                        format!("late {}", slot.0),
                                    )
                                    .unwrap();
                                    late = Some(slot);
                                    counts.add("late save");
                                }
                            }
                        }
                    }
                    if let Some(slot) = &late {
                        prop_assert_eq!(
                            text_at(&port.slot_path(slot)),
                            Some(format!("late {}", slot.0))
                        );
                    }
                }
                Ok(())
            },
        );
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "a_slot_name_is_never_used_again",
            &["never made", "removed", "late save"],
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum Late {
    Nothing,
    OtherLength,
    /// The same length, and the time of the file set back to the time of the
    /// look before: the stamp does not show it.
    SameStamp,
    /// As `SameStamp`, with a byte in the middle that is no text.
    BadByte,
    SecondName,
}

/// Assures: `remove_slot` reads the slot again and removes it only when it
/// holds the decided text; a slot with news keeps its text. A slot
/// with a second name says so. The same for an exchange file of the version
/// before, which is in no listing, and for a text that ends in the middle of
/// a letter: what `read_slot` shows of it is enough to remove it.
#[test]
fn a_slot_with_news_is_never_removed() {
    for folder in exchanging() {
        let counts = Counts::new();
        let lates = prop_oneof![
            Just(Late::Nothing),
            Just(Late::OtherLength),
            Just(Late::SameStamp),
            Just(Late::BadByte),
            Just(Late::SecondName)
        ];
        // The first bytes of "ü", "€" and "😀".
        let cuts = prop_oneof![
            3 => Just(&b""[..]),
            1 => Just(&b"\xC3"[..]),
            1 => Just(&b"\xE2\x82"[..]),
            1 => Just(&b"\xF0\x9F\x98"[..]),
        ];
        let olds = prop_oneof![Just(None), Just(Some("")), Just(Some("notes/"))];
        let drawn = ("[a-z]{2,12}", cuts, lates, olds);
        let result = runner(192).run(&drawn, |(before, cut, late, old)| {
            let (_dir, root) = vault(&folder);
            let page = root.join("page.org");
            std::fs::write(&page, &before).unwrap();
            let port = DiskFiles::open(&root);
            let rt = rt();
            let (slot, came_off) = match old {
                None => {
                    let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
                    let end = rt.block_on(port.change(
                        &FileChange::Exchange {
                            path: key("page.org"),
                            expect: shown(&page),
                            text: "new".into(),
                        },
                        &slot,
                    ));
                    let FileEnd::Changed {
                        came_off: Some(came_off),
                        ..
                    } = end
                    else {
                        return Err(TestCaseError::fail(format!("{end:?}")));
                    };
                    (slot, came_off)
                }
                Some(dir) => {
                    let name = format!("{dir}.page.org.holon-tmp-0-0");
                    std::fs::create_dir_all(root.join(dir)).unwrap();
                    std::fs::write(root.join(&name), &before).unwrap();
                    let listing = rt.block_on(port.list(&Scope::Vault)).unwrap();
                    prop_assert!(
                        listing
                            .files
                            .iter()
                            .all(|l| !l.file.as_str().contains("holon-tmp")),
                        "{:?}",
                        listing.files
                    );
                    let came_off = shown(&root.join(&name));
                    counts.add("of the version before");
                    (SlotName(name), came_off)
                }
            };
            let path = root.join(&slot.0);
            let read = if cut.is_empty() {
                let read = rt.block_on(port.read_slot(&slot));
                prop_assert_eq!(&read, &DiskSeen::Text(came_off.clone()));
                came_off
            } else {
                std::fs::write(&path, [before.as_bytes(), cut].concat()).unwrap();
                match rt.block_on(port.read_slot(&slot)) {
                    DiskSeen::CutInLetter(read) => read,
                    other => return Err(TestCaseError::fail(format!("{other:?}"))),
                }
            };
            prop_assert_eq!(&*read.text, &*before);
            let decided = (read.stamp, TextHash::of(&read.text));
            let seen = rt.block_on(port.look_at_slot(&slot));
            prop_assert_eq!(&seen, &SlotSeen::Stamp(read.stamp));
            let theirs = before.chars().rev().collect::<String>() + "xxxx";
            match late {
                Late::Nothing => {}
                Late::OtherLength => std::fs::write(&path, &theirs).unwrap(),
                Late::SameStamp | Late::BadByte => {
                    let mut same = std::fs::read(&path).unwrap();
                    if let Late::BadByte = late {
                        same[before.len() / 2] = 0xFF;
                    } else {
                        for byte in &mut same[..before.len()] {
                            *byte = if *byte == b'z' { b'a' } else { b'z' };
                        }
                    }
                    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
                    std::fs::write(&path, &same).unwrap();
                    std::fs::File::options()
                        .write(true)
                        .open(&path)
                        .unwrap()
                        .set_modified(modified)
                        .unwrap();
                    let now = rt.block_on(port.look_at_slot(&slot));
                    prop_assert_eq!(
                        &now,
                        &SlotSeen::Stamp(read.stamp),
                        "the stamp does not show it"
                    );
                }
                Late::SecondName => {
                    std::fs::hard_link(&path, root.join("second.org")).unwrap();
                    let now = rt.block_on(port.look_at_slot(&slot));
                    prop_assert!(matches!(now, SlotSeen::SecondName(_)), "{now:?}");
                }
            }
            let held = std::fs::read(&path).unwrap();
            let end = rt.block_on(port.remove_slot(&slot, &decided));
            match (late, &end) {
                (Late::Nothing | Late::SecondName, SlotEnd::Removed) => {
                    prop_assert!(!path.exists());
                    if !cut.is_empty() {
                        counts.add("cut in a letter, removed");
                    }
                }
                (Late::OtherLength | Late::SameStamp | Late::BadByte, SlotEnd::Changed(_)) => {
                    prop_assert_eq!(&std::fs::read(&path).unwrap(), &held);
                    if !cut.is_empty() {
                        counts.add("cut in a letter, with news");
                    }
                }
                other => return Err(TestCaseError::fail(format!("{other:?}"))),
            }
            if let Late::SecondName = late {
                prop_assert_eq!(&std::fs::read(root.join("second.org")).unwrap(), &held);
            }
            counts.add(format!("{late:?}"));
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "a_slot_with_news_is_never_removed",
            &[
                "Nothing",
                "OtherLength",
                "SameStamp",
                "BadByte",
                "SecondName",
                "of the version before",
                "cut in a letter, removed",
                "cut in a letter, with news",
            ],
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Back {
    Free,
    /// Another file has the name of the slot when its text comes back.
    Taken,
    /// The disk refuses the rename.
    Refused,
}

/// Assures: a program that saves into a slot in two parts while Holon removes
/// it loses no word, also when the process ends in the removal or the text
/// cannot get the name of the slot back; then the reason names the path of the
/// text, nothing is overwritten, and the next look, read or removal of the
/// slot finds it.
#[test]
fn a_removal_loses_no_save() {
    const SLOTS: [&str; 2] = [".holon/slots/x.0-1", "sub/.page.org.holon-tmp-0-0"];
    const BACKS: [Back; 3] = [Back::Free, Back::Taken, Back::Refused];
    const ASKS: [Ask; 3] = [Ask::LookAtSlot, Ask::ReadSlot, Ask::RemoveSlot];
    for folder in exchanging() {
        let counts = Counts::new();
        let cases = SLOTS.into_iter().flat_map(|slot| {
            BACKS.into_iter().flat_map(move |back| {
                ASKS.into_iter().flat_map(move |ask| {
                    [(false, false), (false, true), (true, false), (true, true)]
                        .map(|(saves, stops)| (slot, back, ask, saves, stops))
                })
            })
        });
        let cases: Vec<_> = cases.collect();
        let fixed: Vec<_> = cases
            .iter()
            .map(|case| {
                (
                    *case,
                    "text".to_string(),
                    " and".to_string(),
                    " more".to_string(),
                )
            })
            .collect();
        let drawn = (
            prop::sample::select(cases),
            "[a-z]{1,8}",
            "[A-Z]{1,8}",
            "[0-9]{1,8}",
        );
        let result = fixed_then_random(fixed, 32, drawn, |(case, before, first, second)| {
            let (name, back, ask, saves, stops) = case;
            let (_dir, root) = vault(&folder);
            let path = root.join(name);
            let going = root.join(format!("{name}.going"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &before).unwrap();
            let old = shown(&path);
            let decided = (old.stamp, TextHash::of(&old.text));
            let mut program = std::fs::File::options().append(true).open(&path).unwrap();
            let in_gap = Mutex::new(program.try_clone().unwrap());
            let (hook_path, part) = (path.clone(), first.clone());
            let port = DiskFiles::with_seams(
                &root,
                Seams {
                    no_exchange: back == Back::Refused,
                    at_step: Some(Box::new(move |step| {
                        if step != Step::Aside {
                            return;
                        }
                        if saves {
                            in_gap.lock().unwrap().write_all(part.as_bytes()).unwrap();
                        }
                        if back == Back::Taken {
                            std::fs::write(&hook_path, "another file").unwrap();
                        }
                        assert!(!stops, "the process ends here");
                    })),
                    ..Seams::default()
                },
            );
            let slot = SlotName(name.into());
            let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rt().block_on(port.remove_slot(&slot, &decided))
            }));
            let text = if saves {
                program.write_all(second.as_bytes()).unwrap();
                format!("{before}{first}{second}")
            } else {
                before.clone()
            };
            let names_the_path = |reason: &Reason| reason.0.contains(&format!("{name}.going"));
            let aside = match (&end, saves) {
                (Err(_), _) if stops => true,
                (Ok(SlotEnd::Removed), false) if !stops => {
                    prop_assert!(!going.exists());
                    prop_assert_eq!(path.exists(), back == Back::Taken);
                    counts.add("removed");
                    return Ok(());
                }
                (Ok(SlotEnd::Changed(stamp)), true) if !stops && back == Back::Free => {
                    prop_assert_eq!(stamp.inode, old.stamp.inode);
                    false
                }
                (Ok(SlotEnd::Failed(reason)), true) if !stops && back != Back::Free => {
                    prop_assert!(names_the_path(reason), "{reason:?}");
                    true
                }
                _ => return Err(TestCaseError::fail(format!("{end:?}"))),
            };
            let text_is_at = |at: &Path| text_at(at).as_deref() == Some(&*text);
            prop_assert!(text_is_at(if aside { &going } else { &path }), "{text:?}");

            let port = DiskFiles::open(&root);
            let rt = rt();
            let blocked = back == Back::Taken;
            match ask {
                Ask::LookAtSlot => match rt.block_on(port.look_at_slot(&slot)) {
                    SlotSeen::Stamp(stamp) if !blocked => {
                        prop_assert_eq!(stamp, shown(&path).stamp)
                    }
                    SlotSeen::Unreadable(reason) if blocked => {
                        prop_assert!(names_the_path(&reason), "{reason:?}")
                    }
                    other => return Err(TestCaseError::fail(format!("{other:?}"))),
                },
                Ask::ReadSlot => {
                    let there = if blocked {
                        "another file"
                    } else {
                        text.as_str()
                    };
                    let seen = rt.block_on(port.read_slot(&slot));
                    prop_assert!(
                        matches!(&seen, DiskSeen::Text(s) if &*s.text == there),
                        "{seen:?}"
                    );
                }
                Ask::RemoveSlot => match rt.block_on(port.remove_slot(&slot, &decided)) {
                    SlotEnd::Removed if !blocked && !saves => {
                        prop_assert!(!path.exists() && !going.exists());
                        counts.add("removed at the next try");
                        return Ok(());
                    }
                    SlotEnd::Changed(stamp) if !blocked && saves => {
                        prop_assert_eq!(stamp, shown(&path).stamp)
                    }
                    SlotEnd::Failed(reason) if blocked => {
                        prop_assert!(names_the_path(&reason), "{reason:?}")
                    }
                    other => return Err(TestCaseError::fail(format!("{other:?}"))),
                },
                Ask::Read => unreachable!("not drawn"),
            }
            if blocked {
                prop_assert!(text_is_at(&going));
                prop_assert_eq!(text_at(&path), Some("another file".to_owned()));
                std::fs::remove_file(&path).unwrap();
                let seen = rt.block_on(port.look_at_slot(&slot));
                prop_assert!(matches!(seen, SlotSeen::Stamp(_)), "{seen:?}");
            }
            prop_assert!(text_is_at(&path) && !going.exists());
            counts.add(format!("{back:?} {ask:?} saves {saves} stops {stops}"));
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "a_removal_loses_no_save",
            &[
                "removed",
                "removed at the next try",
                "Free LookAtSlot saves true stops false",
                "Free ReadSlot saves true stops true",
                "Free RemoveSlot saves true stops true",
                "Taken LookAtSlot saves true stops false",
                "Taken RemoveSlot saves false stops true",
                "Refused LookAtSlot saves true stops false",
                "Refused ReadSlot saves true stops false",
                "Refused RemoveSlot saves true stops false",
            ],
        );
    }
}

/// Assures: a read gives one whole text that a writer wrote, with the stamp of
/// that file, also while another program writes it in place; `Gone` only when
/// the folder has no such name; a missing folder, or a folder link that leads
/// nowhere, is `FolderNotPresent`; a text that ends in a letter is cut there.
#[test]
fn a_read_is_one_whole_file() {
    for folder in exchanging() {
        let counts = Counts::new();
        let result = runner(64).run(&proptest::collection::vec("[a-z]{0,3000}", 1..6), |texts| {
            let (_dir, root) = vault(&folder);
            let page = root.join("page.org");
            std::fs::write(&page, &texts[0]).unwrap();
            let port = DiskFiles::open(&root);
            let rt = rt();
            let seen = std::thread::scope(|s| {
                s.spawn(|| {
                    for text in &texts {
                        use std::io::Write;
                        let mut file = std::fs::OpenOptions::new()
                            .write(true)
                            .truncate(true)
                            .open(&page)
                            .unwrap();
                        file.write_all(text.as_bytes()).unwrap();
                    }
                });
                rt.block_on(port.read(&key("page.org")))
            });
            match seen {
                DiskSeen::Text(shown) => {
                    prop_assert!(
                        shown.text.is_empty() || texts.iter().any(|t| *t == *shown.text),
                        "a mix: {}",
                        shown.text.len()
                    );
                    prop_assert_eq!(shown.stamp.size as usize, shown.text.len());
                    counts.add("text");
                }
                DiskSeen::Unreadable(_) => counts.add("changed each time"),
                other => return Err(TestCaseError::fail(format!("{other:?}"))),
            }
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check("a_read_is_one_whole_file", &["text"]);

        let (_dir, root) = vault(&folder);
        let port = DiskFiles::open(&root);
        let rt = rt();
        std::fs::create_dir(root.join("sub")).unwrap();
        let gone = rt.block_on(port.read(&key("sub/a.org")));
        assert!(
            matches!(&gone, DiskSeen::Gone(proof) if proof.folder == "sub"),
            "{gone:?}"
        );
        std::os::unix::fs::symlink(root.join("nowhere"), root.join("link")).unwrap();
        let linked = rt.block_on(port.read(&key("link/a.org")));
        assert!(
            matches!(linked, DiskSeen::Unreadable(_)),
            "a folder link that leads nowhere is no proof: {linked:?}"
        );
        std::fs::write(root.join("cut.org"), &"Zoë".as_bytes()[..3]).unwrap();
        let cut = rt.block_on(port.read(&key("cut.org")));
        assert!(
            matches!(&cut, DiskSeen::CutInLetter(s) if &*s.text == "Zo"),
            "{cut:?}"
        );
        std::fs::write(root.join(".away.org.icloud"), "").unwrap();
        let away = rt.block_on(port.read(&key("away.org")));
        assert!(
            matches!(away, DiskSeen::Unreadable(_)),
            "a placeholder is no proof of gone: {away:?}"
        );
    }
}

/// Assures: the listing has each vault file with its kind and stamp, and no
/// file below a dot folder, `.holon/` and `.holon-slots/` too; `still`
/// holds for folders that nobody changed. A folder that cannot be read is named
/// once in `unreadable`, the walk goes on with the folders before and after it,
/// and no file in or below it is read as `Gone`. A folder that can be listed
/// but not entered (mode 444) is named when an entry in it cannot be looked at.
/// A link into such a folder and a link to itself are listed with their own
/// stamp, and their read is `Unreadable`. A folder that goes during the walk is
/// not there, and no error.
#[test]
fn the_listing_has_each_vault_file_and_no_dot_folder() {
    for folder in exchanging() {
        let counts = Counts::new();
        let names = prop_oneof![
            Just("a.org"),
            Just("b.md"),
            Just("a.conflict-20261222T120000Z-000.org"),
            Just("a.sync-conflict-20261222-120000-ABC.org"),
            Just(".c.org.icloud"),
            Just(".hidden.org"),
        ];
        let folders = prop_oneof![
            Just(""),
            Just("sub"),
            Just(".holon-slots"),
            Just("sub/.holon-slots"),
            Just(".holon/slots"),
            Just("a"),
            Just("z"),
            Just("sub/deep"),
        ];
        let locked = prop_oneof![
            2 => Just(None),
            1 => Just(Some(".holon-slots")),
            2 => Just(Some("a")),
            4 => Just(Some("sub")),
            2 => Just(Some("sub/deep")),
            2 => Just(Some("z")),
        ];
        let every_kind = || {
            BTreeSet::from([
                ("", "a.org"),
                ("", "a.conflict-20261222T120000Z-000.org"),
                ("", "a.sync-conflict-20261222-120000-ABC.org"),
                ("", ".c.org.icloud"),
                ("", ".hidden.org"),
                (".holon-slots", "a.org"),
                ("a", "a.org"),
                ("sub", "a.org"),
                ("z", "a.org"),
            ])
        };
        let fixed = [
            (every_kind(), Some("sub"), false, 0o000),
            (every_kind(), Some("sub"), true, 0o000),
            (every_kind(), Some("sub"), false, 0o444),
            (every_kind(), Some("sub"), true, 0o444),
            (every_kind(), Some(".holon-slots"), false, 0o000),
        ];
        let result = fixed_then_random(
            fixed,
            96,
            (
                proptest::collection::btree_set((folders, names), 1..8),
                locked,
                any::<bool>(),
                prop_oneof![Just(0o000), Just(0o444)],
            ),
            |(files, locked, locked_first, mode)| {
                let (_dir, root) = vault(&folder);
                let mut expected = BTreeMap::new();
                // The order of making decides the order of the walk on some
                // disks.
                let make_locked = || {
                    if let Some(locked) = locked {
                        std::fs::create_dir_all(root.join(locked)).unwrap();
                    }
                };
                if locked_first {
                    make_locked();
                }
                for (dir, name) in &files {
                    std::fs::create_dir_all(root.join(dir)).unwrap();
                    std::fs::write(root.join(dir).join(name), "x").unwrap();
                    let rel = |n: &str| {
                        if dir.is_empty() {
                            n.to_string()
                        } else {
                            format!("{dir}/{n}")
                        }
                    };
                    if dir.split('/').any(|p| p.starts_with('.')) {
                        counts.add("in a dot folder");
                        continue;
                    }
                    let kind = match *name {
                        ".hidden.org" => {
                            counts.add("dot file");
                            continue;
                        }
                        ".c.org.icloud" => (rel("c.org"), ListedKind::Placeholder),
                        n if n.contains(".conflict-") => (rel(n), ListedKind::KeptCopy),
                        n if n.contains(".sync-conflict-") => (rel(n), ListedKind::SyncConflict),
                        n => (rel(n), ListedKind::Page),
                    };
                    counts.add(format!("{:?}", kind.1));
                    expected.insert(kind.0, kind.1);
                }
                make_locked();
                // Beside the locked folder: a link into it and a link to
                // itself. Their targets cannot be looked at; they stop only
                // themselves.
                let links = match locked {
                    Some(locked) if !locked.starts_with('.') => {
                        let parent = Path::new(locked).parent().unwrap().to_str().unwrap();
                        let rel = |n: &str| {
                            if parent.is_empty() {
                                n.to_string()
                            } else {
                                format!("{parent}/{n}")
                            }
                        };
                        let (into, itself) = (rel("link-in.org"), rel("loop.org"));
                        std::os::unix::fs::symlink(
                            root.join(locked).join("a.org"),
                            root.join(&into),
                        )
                        .unwrap();
                        std::os::unix::fs::symlink(root.join(&itself), root.join(&itself)).unwrap();
                        expected.insert(into.clone(), ListedKind::Page);
                        expected.insert(itself.clone(), ListedKind::Page);
                        vec![into, itself]
                    }
                    _ => Vec::new(),
                };
                for dir in walk_dirs(&root) {
                    std::fs::File::open(&dir)
                        .unwrap()
                        .set_modified(
                            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000),
                        )
                        .unwrap();
                }
                let below = |file: &str, dir: &str| file.starts_with(&format!("{dir}/"));
                // Mode 000: the folder cannot be listed. Mode 444: it can be
                // listed, but no entry in it can be looked at; it is named when
                // it holds an entry that the listing looks at, and each folder
                // in it is named on its own.
                let mut must_name = BTreeSet::new();
                if let Some(locked) = locked.filter(|l| !l.starts_with('.')) {
                    if mode == 0o000 {
                        must_name.insert(locked.to_string());
                    } else {
                        for (dir, name) in &files {
                            if *dir == locked && *name != ".hidden.org" {
                                must_name.insert(locked.to_string());
                            }
                            if below(dir, locked) && !dir.split('/').any(|p| p.starts_with('.')) {
                                must_name.insert(dir.to_string());
                            }
                        }
                    }
                }
                let (_unlock, in_locked) = match locked {
                    Some(locked) => {
                        let at = root.join(locked);
                        set_mode(&at, mode);
                        let unlock = Unlock(at.clone());
                        assert_eq!(
                            std::fs::File::open(at.join("missing.org"))
                                .map(|_| ())
                                .map_err(|e| e.kind()),
                            Err(std::io::ErrorKind::PermissionDenied),
                            "this user enters a folder of mode {mode:o} (root?): the test cannot run here"
                        );
                        counts.add(format!("mode {mode:o}"));
                        let in_locked: Vec<String> = expected
                            .keys()
                            .filter(|f| below(f, locked))
                            .cloned()
                            .collect();
                        expected.retain(|f, _| !below(f, locked));
                        (Some(unlock), in_locked)
                    }
                    None => (None, Vec::new()),
                };
                let walked = Arc::new(Mutex::new(Vec::new()));
                let port = DiskFiles::with_seams(
                    &root,
                    Seams {
                        in_listing: Some({
                            let walked = walked.clone();
                            Box::new(move |dir: &Path| {
                                walked.lock().unwrap().push(dir.to_path_buf())
                            })
                        }),
                        ..Seams::default()
                    },
                );
                let rt = rt();
                let listing = rt
                    .block_on(port.list(&Scope::Vault))
                    .map_err(|e| TestCaseError::fail(format!("the listing stopped: {e}")))?;
                let got: BTreeMap<String, ListedKind> = listing
                    .files
                    .iter()
                    .map(|l| (l.file.as_str().to_string(), l.kind))
                    .collect();
                prop_assert_eq!(got, expected);
                prop_assert!(listing.still, "nobody changed a folder");
                let mut named: Vec<&str> = listing
                    .unreadable
                    .iter()
                    .map(|u| u.folder.as_str())
                    .collect();
                named.sort();
                match locked {
                    Some(locked) if !locked.starts_with('.') => {
                        prop_assert_eq!(
                            named,
                            must_name.iter().map(String::as_str).collect::<Vec<_>>(),
                            "each folder that cannot be read, once"
                        );
                        if mode == 0o444 && must_name.contains(locked) {
                            counts.add("mode 444, named");
                        }
                        for link in &links {
                            let seen = rt.block_on(port.read(&key(link)));
                            prop_assert!(
                                matches!(seen, DiskSeen::Unreadable(_)),
                                "the link {} whose target cannot be looked at: {:?}",
                                link,
                                seen
                            );
                            counts.add(if link.ends_with("loop.org") {
                                "a link to itself"
                            } else {
                                "a link into it"
                            });
                        }
                        let walked = walked.lock().unwrap();
                        let parent = root.join(locked).parent().unwrap().to_path_buf();
                        let at = walked.iter().position(|d| *d == root.join(locked)).unwrap();
                        let sibling =
                            |d: &PathBuf| d.parent() == Some(&parent) && *d != root.join(locked);
                        if walked[..at].iter().any(sibling) {
                            counts.add("a readable folder before it");
                        }
                        if walked[at + 1..].iter().any(sibling) {
                            counts.add("a readable folder after it");
                        }
                        for file in in_locked
                            .iter()
                            .map(String::as_str)
                            .chain([&*format!("{locked}/missing.org")])
                        {
                            let seen = rt.block_on(port.read(&key(file)));
                            prop_assert!(
                                matches!(seen, DiskSeen::Unreadable(_)),
                                "{} in a folder that cannot be read: {:?}",
                                file,
                                seen
                            );
                            counts.add("read in the folder");
                        }
                    }
                    Some(_) => {
                        prop_assert!(
                            named.is_empty(),
                            "a dot folder is never opened: {:?}",
                            named
                        );
                        counts.add("a dot folder that cannot be read");
                    }
                    None => prop_assert!(named.is_empty(), "{:?}", named),
                }
                Ok(())
            },
        );
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "the_listing_has_each_vault_file_and_no_dot_folder",
            &[
                "in a dot folder",
                "dot file",
                "Page",
                "KeptCopy",
                "SyncConflict",
                "Placeholder",
                "a readable folder before it",
                "a readable folder after it",
                "read in the folder",
                "a dot folder that cannot be read",
                "mode 0",
                "mode 444",
                "mode 444, named",
                "a link to itself",
                "a link into it",
            ],
        );
        let (_dir, root) = vault(&folder);
        drop(_dir);
        let gone = rt().block_on(DiskFiles::open(&root).list(&Scope::Vault));
        assert_eq!(
            gone,
            Err(holon_file_sync::file_port::ListError::FolderNotPresent)
        );

        let (_dir, root) = vault(&folder);
        std::fs::create_dir(root.join("goes")).unwrap();
        std::fs::create_dir(root.join("stays")).unwrap();
        std::fs::write(root.join("stays/a.org"), "x").unwrap();
        let goes = root.join("goes");
        let port = DiskFiles::with_seams(
            &root,
            Seams {
                in_listing: Some(Box::new(move |dir: &Path| {
                    if dir == goes {
                        std::fs::remove_dir(dir).unwrap();
                    }
                })),
                ..Seams::default()
            },
        );
        let listing = rt()
            .block_on(port.list(&Scope::Vault))
            .expect("a folder that went during the walk is not there, no error");
        assert_eq!(
            listing
                .files
                .iter()
                .map(|l| l.file.as_str())
                .collect::<Vec<_>>(),
            vec!["stays/a.org"]
        );
        assert_eq!(listing.unreadable, vec![]);
        assert!(!listing.still, "a folder went during the listing");
    }
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Gives the folder its mode back, so that its temp dir can go.
struct Unlock(PathBuf);

impl Drop for Unlock {
    fn drop(&mut self) {
        set_mode(&self.0, 0o755);
    }
}

fn walk_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![dir.to_path_buf()];
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            out.extend(walk_dirs(&entry.path()));
        }
    }
    out
}

type ListHook = Box<dyn Fn(&Path) + Send + Sync>;

#[derive(Clone, Copy, Debug)]
enum Rename {
    /// A rename directly before the listing and one in the middle of it, in one
    /// folder (the vault folder or one below it).
    InOneFolder { deep: bool },
    /// A move from a folder that is listed later into one that is listed
    /// already, then a wait longer than one step of the clock.
    Across { scope_folders: bool },
}

/// Assures: a listing during which a folder changed is not `still`: a rename in
/// one folder, and a move from a folder listed later into one listed
/// earlier, which no line of the listing shows. The oracle: a `still`
/// listing has each file that is in the listed folders after it. Counts the
/// cases in which the time of the folder did not show the rename in the
/// middle, so that only the step of the clock tells it.
#[test]
fn a_listing_during_a_rename_is_not_still() {
    for (folder, _) in disks() {
        let counts = Arc::new(Counts::new());
        let renames = prop_oneof![
            any::<bool>().prop_map(|deep| Rename::InOneFolder { deep }),
            any::<bool>().prop_map(|scope_folders| Rename::Across { scope_folders }),
        ];
        let result = runner(256).run(&renames, |rename| {
            let (_dir, root) = vault(&folder);
            let step = holon_file_sync_ports::disk::clock_step_ns(&root).unwrap();
            let wait = std::time::Duration::from_nanos(2 * step as u64 + 1_000_000);
            let times = Arc::new(Mutex::new(Vec::new()));
            let seen = times.clone();
            let (hook, scope, listed_folders): (ListHook, _, Vec<PathBuf>) = match rename {
                Rename::InOneFolder { deep } => {
                    let dir = if deep { root.join("sub") } else { root.clone() };
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join("a.org"), "x").unwrap();
                    std::fs::rename(dir.join("a.org"), dir.join("b.org")).unwrap();
                    let in_middle = dir.clone();
                    let hook = move |at: &Path| {
                        if at == in_middle {
                            let before = modified(at);
                            std::fs::rename(at.join("b.org"), at.join("c.org")).unwrap();
                            seen.lock().unwrap().push((before, modified(at)));
                        }
                    };
                    (Box::new(hook), Scope::Vault, walk_dirs(&root))
                }
                Rename::Across {
                    scope_folders: false,
                } => {
                    for (dir, file) in [("x", "p.org"), ("y", "q.org")] {
                        std::fs::create_dir(root.join(dir)).unwrap();
                        std::fs::write(root.join(dir).join(file), "x").unwrap();
                    }
                    set_old(&root);
                    let (top, done) = (root.clone(), Mutex::new(false));
                    let hook = move |at: &Path| {
                        let mut done = done.lock().unwrap();
                        if at == top || *done {
                            return;
                        }
                        *done = true;
                        let (from, file) = if at.ends_with("x") {
                            ("y", "q.org")
                        } else {
                            ("x", "p.org")
                        };
                        std::fs::rename(top.join(from).join(file), top.join(file)).unwrap();
                        std::thread::sleep(wait);
                    };
                    (Box::new(hook), Scope::Vault, walk_dirs(&root))
                }
                Rename::Across {
                    scope_folders: true,
                } => {
                    for dir in ["a", "c", "b"] {
                        std::fs::create_dir(root.join(dir)).unwrap();
                    }
                    std::fs::write(root.join("b/p.org"), "x").unwrap();
                    set_old(&root);
                    let top = root.clone();
                    let hook = move |at: &Path| {
                        if at == top.join("c") {
                            std::fs::rename(top.join("b/p.org"), top.join("a/p.org")).unwrap();
                            std::thread::sleep(wait);
                        }
                    };
                    let scope = Scope::Folders(["a", "c", "b"].map(String::from).to_vec());
                    (
                        Box::new(hook),
                        scope,
                        ["a", "c", "b"].map(|d| root.join(d)).to_vec(),
                    )
                }
            };
            let port = DiskFiles::with_seams(
                &root,
                Seams {
                    in_listing: Some(hook),
                    ..Seams::default()
                },
            );
            let listing = rt().block_on(port.list(&scope)).unwrap();
            let got: BTreeSet<String> = listing
                .files
                .iter()
                .map(|l| l.file.as_str().to_string())
                .collect();
            let now: BTreeSet<String> = listed_folders
                .iter()
                .filter(|d| {
                    !d.strip_prefix(&root)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .starts_with('.')
                })
                .flat_map(|d| {
                    std::fs::read_dir(d)
                        .unwrap()
                        .map(Result::unwrap)
                        .filter(|e| e.file_type().unwrap().is_file())
                        .map(|e| {
                            e.path()
                                .strip_prefix(&root)
                                .unwrap()
                                .to_str()
                                .unwrap()
                                .to_string()
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
            prop_assert!(
                !listing.still || got == now,
                "a still listing lacks a file: listed {got:?}, there {now:?}"
            );
            prop_assert!(!listing.still, "a folder changed in the listing");
            match rename {
                Rename::InOneFolder { .. } => {
                    let times = times.lock().unwrap();
                    prop_assert_eq!(times.len(), 1);
                    counts.add(if times[0].0 == times[0].1 {
                        "in one folder: the time did not show it"
                    } else {
                        "in one folder: the time showed it"
                    });
                }
                Rename::Across { scope_folders } => {
                    counts.add(format!("across, scope folders {scope_folders}"))
                }
            }
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "a_listing_during_a_rename_is_not_still",
            &["across, scope folders false", "across, scope folders true"],
        );
    }
}

/// Sets the time of each folder below `root` far back, so that each is older
/// than one step of the clock.
fn set_old(root: &Path) {
    for dir in walk_dirs(root) {
        std::fs::File::open(&dir)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
            .unwrap();
    }
}

fn modified(path: &Path) -> std::time::SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

/// Assures: the step of the clock that the port assumes is not smaller than the
/// one that the disk shows: two writes in a row get two times at least one step
/// apart, or the same time.
#[test]
fn the_clock_step_of_each_disk_is_not_too_small() {
    for folder in exchanging() {
        let (_dir, root) = vault(&folder);
        let step = holon_file_sync_ports::disk::clock_step_ns(&root).unwrap();
        let file = root.join("t");
        std::fs::write(&file, "0").unwrap();
        let first = std::fs::metadata(&file).unwrap();
        let mut n = 0u64;
        let next = loop {
            n += 1;
            std::fs::write(&file, n.to_string()).unwrap();
            let meta = std::fs::metadata(&file).unwrap();
            if meta.modified().unwrap() != first.modified().unwrap() {
                break meta;
            }
        };
        let seen = next
            .modified()
            .unwrap()
            .duration_since(first.modified().unwrap())
            .unwrap()
            .as_nanos() as i128;
        println!(
            "COUNT clock step {} ({}): seen {seen} ns after {n} writes, assumed {step} ns",
            folder.display(),
            holon_file_sync_ports::disk::disk_kind(&root).unwrap()
        );
    }
}

/// Assures: a kept copy is on the disk with its text; the same text for the
/// same page makes no second copy; a page without a file gets one too.
#[test]
fn a_copy_is_kept_once() {
    for folder in exchanging() {
        let counts = Counts::new();
        let fixed = [true, false].map(|beside| (vec!["a".to_string(); 2], beside));
        let result = fixed_then_random(
            fixed,
            64,
            (proptest::collection::vec("[a-c]{1,3}", 1..6), any::<bool>()),
            |(texts, beside)| {
                let (_dir, root) = vault(&folder);
                let port = DiskFiles::open(&root);
                let page = holon_api::EntityUri::parse("block:p1").unwrap();
                let mut kept: BTreeMap<String, FileKey> = BTreeMap::new();
                for (n, text) in texts.iter().enumerate() {
                    let copy = KeptCopy {
                        beside: beside.then(|| key("sub/page.org")),
                        page: page.clone(),
                        text: text.clone().into(),
                    };
                    let at = rt()
                        .block_on(port.keep(&copy, WallTime(1_766_400_000_000 + n as i64)))
                        .unwrap();
                    let there = text_at(&root.join(at.as_str()));
                    prop_assert_eq!(there.as_deref(), Some(text.as_str()));
                    if let Some(first) = kept.get(text) {
                        prop_assert_eq!(first, &at, "a second copy of the same text");
                        counts.add("same text");
                    } else {
                        prop_assert!(!kept.values().any(|k| *k == at));
                        kept.insert(text.clone(), at);
                        counts.add(if beside { "beside a file" } else { "no file" });
                    }
                }
                Ok(())
            },
        );
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "a_copy_is_kept_once",
            &["same text", "beside a file", "no file"],
        );
    }
}

/// Assures, on this disk: what a name in another case, a name in NFD and a
/// link inside the vault do. On a disk that does not tell case apart (APFS) the
/// other case reads the same file and the listing has the name as it is on the
/// disk; an exchange through a link replaces the link and leaves its target.
#[test]
fn names_and_links() {
    for folder in exchanging() {
        let (_dir, root) = vault(&folder);
        let port = DiskFiles::open(&root);
        let rt = rt();
        std::fs::write(root.join("notes.org"), "lower").unwrap();
        let folds_case = root.join("NOTES.org").exists();
        let other_case = rt.block_on(port.read(&key("NOTES.org")));
        match folds_case {
            true => assert!(
                matches!(&other_case, DiskSeen::Text(s) if &*s.text == "lower"),
                "{other_case:?}"
            ),
            false => assert!(matches!(other_case, DiskSeen::Gone(_)), "{other_case:?}"),
        }
        let nfd = "Cafe\u{301}.org";
        std::fs::write(root.join(nfd), "nfd").unwrap();
        let by_nfc = rt.block_on(port.read(&key("Caf\u{e9}.org")));
        let listing = rt.block_on(port.list(&Scope::Vault)).unwrap();
        let names: BTreeSet<_> = listing
            .files
            .iter()
            .map(|l| l.file.as_str().to_string())
            .collect();
        println!(
            "COUNT names {} ({}): case folded {folds_case}; NFC read of an NFD name: {}; listed: {names:?}",
            folder.display(),
            holon_file_sync_ports::disk::disk_kind(&root).unwrap(),
            matches!(by_nfc, DiskSeen::Text(_))
        );
        assert!(names.contains("notes.org") && !names.contains("NOTES.org"));
        assert_eq!(names.iter().filter(|n| n.starts_with("Caf")).count(), 1);
        let slot = rt.block_on(port.free_slot(&key("NOTES.org"))).unwrap();
        let end = rt.block_on(port.change(
            &FileChange::Exchange {
                path: key("NOTES.org"),
                expect: shown(&root.join("notes.org")),
                text: "upper".into(),
            },
            &slot,
        ));
        let after = rt.block_on(port.list(&Scope::Vault)).unwrap();
        println!(
            "COUNT names: exchange of NOTES.org: {:?}; listed after: {:?}",
            matches!(end, FileEnd::Changed { .. }),
            after
                .files
                .iter()
                .map(|l| l.file.as_str())
                .collect::<Vec<_>>()
        );
        if folds_case {
            assert!(
                matches!(&end, FileEnd::Changed { came_off: Some(c), .. } if &*c.text == "lower"),
                "{end:?}"
            );
        }

        std::fs::write(root.join("target.org"), "target").unwrap();
        std::os::unix::fs::symlink(root.join("target.org"), root.join("link.org")).unwrap();
        let through = rt.block_on(port.read(&key("link.org")));
        assert!(
            matches!(&through, DiskSeen::Text(s) if &*s.text == "target"),
            "{through:?}"
        );
        let listed = |name: &str| {
            rt.block_on(port.list(&Scope::Vault))
                .unwrap()
                .files
                .into_iter()
                .find(|l| l.file.as_str() == name)
                .map(|l| l.stamp)
        };
        let stamp = listed("link.org").expect("the link is listed");
        std::fs::write(root.join("target.org"), "edited behind the link").unwrap();
        assert_ne!(
            listed("link.org"),
            Some(stamp),
            "an edit of the target is seen in the listing"
        );
        let edited = rt.block_on(port.read(&key("link.org")));
        assert!(
            matches!(&edited, DiskSeen::Text(s) if &*s.text == "edited behind the link"),
            "{edited:?}"
        );
        for change in [
            FileChange::Exchange {
                path: key("link.org"),
                expect: shown(&root.join("link.org")),
                text: "new".into(),
            },
            FileChange::Remove {
                path: key("link.org"),
                expect: shown(&root.join("link.org")),
            },
        ] {
            let slot = rt.block_on(port.free_slot(&key("link.org"))).unwrap();
            let end = rt.block_on(port.change(&change, &slot));
            assert!(
                matches!(&end, FileEnd::NotStarted(Failure::Never(_))),
                "a page that is a link is never written: {end:?}"
            );
            assert!(
                std::fs::symlink_metadata(root.join("link.org"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(std::fs::symlink_metadata(port.slot_path(&slot)).is_err());
        }
        assert_eq!(
            text_at(&root.join("target.org")).as_deref(),
            Some("edited behind the link")
        );
        std::fs::remove_file(root.join("target.org")).unwrap();
        let dangling = rt.block_on(port.read(&key("link.org")));
        assert!(
            matches!(dangling, DiskSeen::Unreadable(_)),
            "a link without its target is no proof of gone: {dangling:?}"
        );
        assert!(
            listed("link.org").is_some(),
            "a link without target is listed"
        );
    }
}

/// Assures: the slots of a page on another disk than the vault are on the disk
/// of the page, so the exchange works there. The second disk is a folder
/// that `HOLON_SECOND_DISK` names: a mount point below a vault folder.
#[test]
#[ignore = "needs a second disk inside a vault folder: disk-runs.sh and disk-runs-mac.sh mount one"]
fn a_page_on_another_disk_is_written() {
    let Ok(mount) = std::env::var("HOLON_SECOND_DISK") else {
        panic!(
            "HOLON_SECOND_DISK names no mount point inside a vault folder: this test shows nothing without it"
        );
    };
    let mount = PathBuf::from(mount).canonicalize().unwrap();
    let root = mount.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(root.join(".holon")).unwrap();
    let name = mount.file_name().unwrap().to_str().unwrap().to_string();
    let page = mount.join("page.org");
    std::fs::write(&page, "old").unwrap();
    let port = DiskFiles::open(&root);
    let rt = rt();
    let file = key(&format!("{name}/page.org"));
    let slot = rt.block_on(port.free_slot(&file)).unwrap();
    let end = rt.block_on(port.change(
        &FileChange::Exchange {
            path: file.clone(),
            expect: shown(&page),
            text: "new".into(),
        },
        &slot,
    ));
    assert!(
        matches!(&end, FileEnd::Changed { came_off: Some(c), .. } if &*c.text == "old"),
        "{end:?}"
    );
    assert_eq!(text_at(&page).as_deref(), Some("new"));
    let listing = rt.block_on(port.list(&Scope::Vault)).unwrap();
    assert!(
        !listing
            .files
            .iter()
            .any(|l| l.file.as_str().contains(".holon-slots")),
        "{listing:?}"
    );
    println!(
        "COUNT a_page_on_another_disk_is_written: 1 exchange on {}",
        mount.display()
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Vault {
    Marked,
    /// The files are there, `.holon/` is not: the user or a sync tool deleted
    /// it.
    MarkDeleted,
    /// An empty folder: the mount point of a drive that is not there.
    EmptyMountPoint,
    NoFolder,
}

impl Vault {
    /// Makes this state of the vault at `root`; what goes is at `away` then.
    fn leave(self, root: &Path, away: &Path) {
        match self {
            Vault::Marked => {}
            Vault::MarkDeleted => std::fs::rename(root.join(".holon"), away).unwrap(),
            Vault::EmptyMountPoint => {
                std::fs::rename(root, away).unwrap();
                std::fs::create_dir(root).unwrap();
            }
            Vault::NoFolder => std::fs::rename(root, away).unwrap(),
        }
    }

    fn come_back(self, root: &Path, away: &Path) {
        match self {
            Vault::Marked => {}
            Vault::MarkDeleted => std::fs::rename(away, root.join(".holon")).unwrap(),
            Vault::EmptyMountPoint => {
                std::fs::remove_dir(root).unwrap();
                std::fs::rename(away, root).unwrap();
            }
            Vault::NoFolder => std::fs::rename(away, root).unwrap(),
        }
    }
}

/// Assures: without the mark `.holon/` no file is `Gone` and no listing is a
/// proof; a file that is there is still read; nothing makes `.holon/`.
/// No slot is `Empty`, `Gone` or removed then, and when the vault is back each
/// slot has its text.
#[test]
fn a_vault_without_its_mark_proves_nothing_gone() {
    for folder in exchanging() {
        let counts = Counts::new();
        let vaults = prop_oneof![
            Just(Vault::Marked),
            Just(Vault::MarkDeleted),
            Just(Vault::EmptyMountPoint),
            Just(Vault::NoFolder)
        ];
        let fixed = [
            Vault::Marked,
            Vault::MarkDeleted,
            Vault::EmptyMountPoint,
            Vault::NoFolder,
        ]
        .map(|state| (state, "text".to_string()));
        let result = fixed_then_random(fixed, 32, (vaults, "[a-z]{1,8}"), |(state, text)| {
            let dir = tempfile::tempdir_in(&folder).unwrap();
            let base = dir.path().canonicalize().unwrap();
            let (root, away) = (base.join("vault"), base.join("away"));
            std::fs::create_dir_all(root.join(".holon/slots")).unwrap();
            std::fs::create_dir(root.join("sub")).unwrap();
            std::fs::write(root.join("there.org"), &text).unwrap();
            // The second one is beside its page, so it stays when only
            // `.holon/` goes.
            let slots = [".holon/slots/held", ".there.org.holon-tmp-0-0"].map(|name| {
                std::fs::write(root.join(name), &text).unwrap();
                (SlotName(name.into()), shown(&root.join(name)))
            });
            state.leave(&root, &away);
            let port = DiskFiles::open(&root);
            let rt = rt();
            let free = rt.block_on(port.look_at_slot(&SlotName(".holon/slots/free".into())));
            if state == Vault::Marked {
                prop_assert_eq!(&free, &SlotSeen::Empty);
            } else {
                prop_assert!(matches!(free, SlotSeen::Unreadable(_)), "{free:?}");
            }
            for (slot, held) in &slots {
                let is_there = root.join(&slot.0).exists();
                let seen = rt.block_on(port.look_at_slot(slot));
                let read = rt.block_on(port.read_slot(slot));
                if is_there {
                    prop_assert_eq!(&seen, &SlotSeen::Stamp(held.stamp));
                    prop_assert_eq!(&read, &DiskSeen::Text(held.clone()));
                } else {
                    prop_assert!(
                        matches!(seen, SlotSeen::Unreadable(_)),
                        "{slot:?}: {seen:?}"
                    );
                    prop_assert_eq!(&read, &DiskSeen::FolderNotPresent);
                }
                let decided = (held.stamp, TextHash::of(&held.text));
                let end = rt.block_on(port.remove_slot(slot, &decided));
                if state == Vault::Marked {
                    prop_assert_eq!(&end, &SlotEnd::Removed);
                    let again = rt.block_on(port.remove_slot(slot, &decided));
                    prop_assert_eq!(&again, &SlotEnd::Removed, "nothing is there");
                } else {
                    prop_assert!(matches!(end, SlotEnd::Failed(_)), "{slot:?}: {end:?}");
                }
            }
            let there = rt.block_on(port.read(&key("there.org")));
            let missing = rt.block_on(port.read(&key("missing.org")));
            let below = rt.block_on(port.read(&key("sub/missing.org")));
            let listing = rt.block_on(port.list(&Scope::Vault));
            let slot = rt.block_on(port.free_slot(&key("new.org")));
            let new = rt.block_on(port.change(
                &FileChange::New {
                    path: key("new.org"),
                    text: "new".into(),
                },
                &SlotName(".holon/slots/x".into()),
            ));
            let kept = rt.block_on(port.keep(
                &KeptCopy {
                    beside: Some(key("there.org")),
                    page: holon_api::EntityUri::parse("block:p1").unwrap(),
                    text: "kept".into(),
                },
                WallTime(1_766_400_000_000),
            ));
            if state == Vault::Marked {
                prop_assert!(
                    matches!(&there, DiskSeen::Text(s) if *s.text == *text),
                    "{there:?}"
                );
                prop_assert!(
                    matches!(&missing, DiskSeen::Gone(p) if p.folder.is_empty()),
                    "{missing:?}"
                );
                prop_assert!(
                    matches!(&below, DiskSeen::Gone(p) if p.folder == "sub"),
                    "{below:?}"
                );
                prop_assert!(listing.is_ok() && slot.is_ok() && kept.is_ok());
                prop_assert!(matches!(new, FileEnd::Changed { .. }), "{new:?}");
            } else {
                if state == Vault::MarkDeleted {
                    prop_assert!(
                        matches!(&there, DiskSeen::Text(s) if *s.text == *text),
                        "{there:?}"
                    );
                } else {
                    prop_assert_eq!(&there, &DiskSeen::FolderNotPresent);
                }
                prop_assert_eq!(&missing, &DiskSeen::FolderNotPresent);
                prop_assert_eq!(&below, &DiskSeen::FolderNotPresent);
                prop_assert_eq!(
                    &listing,
                    &Err(holon_file_sync::file_port::ListError::FolderNotPresent)
                );
                prop_assert!(matches!(slot, Err(Failure::Now(_))), "{slot:?}");
                prop_assert!(
                    matches!(new, FileEnd::NotStarted(Failure::Now(_))),
                    "{new:?}"
                );
                prop_assert!(kept.is_err(), "{kept:?}");
                prop_assert!(!root.join(".holon").exists(), "the mark was made");
                prop_assert!(!root.join("new.org").exists());
                prop_assert_eq!(root.exists(), state != Vault::NoFolder);
                state.come_back(&root, &away);
                for (slot, held) in &slots {
                    let read = rt.block_on(port.read_slot(slot));
                    prop_assert_eq!(&read, &DiskSeen::Text(held.clone()), "{:?}", slot);
                }
            }
            counts.add(format!("{state:?}"));
            drop(dir);
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "a_vault_without_its_mark_proves_nothing_gone",
            &["Marked", "MarkDeleted", "EmptyMountPoint", "NoFolder"],
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ask {
    LookAtSlot,
    ReadSlot,
    RemoveSlot,
    Read,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum During {
    /// After the first look at the mark, before the look at the file.
    Goes,
    /// After the look at the file, before the second look at the mark.
    ComesBack,
}

/// Assures: a vault that goes away or comes back during one look never makes a
/// file with a text `Empty` or `Gone`. The cases are few, so each one runs.
#[test]
fn a_vault_that_moves_during_a_look_proves_nothing_gone() {
    let asks = [
        (Ask::LookAtSlot, ".holon/slots/held"),
        (Ask::LookAtSlot, ".page.org.holon-tmp-0-0"),
        (Ask::ReadSlot, ".holon/slots/held"),
        (Ask::ReadSlot, ".page.org.holon-tmp-0-0"),
        (Ask::RemoveSlot, ".holon/slots/held"),
        (Ask::RemoveSlot, ".page.org.holon-tmp-0-0"),
        (Ask::Read, "page.org"),
    ];
    let ways = [Vault::MarkDeleted, Vault::EmptyMountPoint, Vault::NoFolder];
    for folder in exchanging() {
        let counts = Arc::new(Counts::new());
        for ((ask, name), way, during) in asks.into_iter().flat_map(|ask| {
            ways.into_iter()
                .flat_map(move |way| [During::Goes, During::ComesBack].map(|d| (ask, way, d)))
        }) {
            // A removal without the mark at its start does not begin.
            if ask == Ask::RemoveSlot && during == During::ComesBack {
                continue;
            }
            let case = format!("{}: {ask:?} {name} {way:?} {during:?}", folder.display());
            let dir = tempfile::tempdir_in(&folder).unwrap();
            let base = dir.path().canonicalize().unwrap();
            let (root, away) = (base.join("vault"), base.join("away"));
            std::fs::create_dir_all(root.join(".holon/slots")).unwrap();
            // A read lists the folder only when it found no file. So for `Goes`
            // another program saves the file just after that.
            let saved_late = matches!(ask, Ask::Read | Ask::ReadSlot) && during == During::Goes;
            if !saved_late {
                std::fs::write(root.join(name), "text").unwrap();
            }
            if during == During::ComesBack {
                way.leave(&root, &away);
            }
            let held = (ask == Ask::RemoveSlot).then(|| shown(&root.join(name)));
            let once = AtomicBool::new(false);
            let (hook_root, hook_counts) = (root.clone(), counts.clone());
            let port = DiskFiles::with_seams(
                &root,
                Seams {
                    at_step: Some(Box::new(move |step| {
                        let now = match during {
                            During::Goes => Step::MarkSeen,
                            During::ComesBack => Step::Looked,
                        };
                        if step != now || once.swap(true, Ordering::SeqCst) {
                            return;
                        }
                        if saved_late {
                            std::fs::write(hook_root.join(name), "text").unwrap();
                        }
                        match during {
                            During::Goes => way.leave(&hook_root, &away),
                            During::ComesBack => way.come_back(&hook_root, &away),
                        }
                        hook_counts.add(format!("{ask:?} {during:?}"));
                    })),
                    ..Seams::default()
                },
            );
            // Only `.holon/` is away, and the file is not in it.
            let is_there = way == Vault::MarkDeleted && !name.starts_with(".holon/");
            if ask == Ask::LookAtSlot {
                let seen = rt().block_on(port.look_at_slot(&SlotName(name.into())));
                assert!(
                    matches!(
                        (&seen, is_there),
                        (SlotSeen::Stamp(_), true) | (SlotSeen::Unreadable(_), false)
                    ),
                    "{case}: {seen:?}"
                );
                continue;
            }
            if let Some(held) = held {
                let decided = (held.stamp, TextHash::of(&held.text));
                let end = rt().block_on(port.remove_slot(&SlotName(name.into()), &decided));
                assert!(
                    matches!(
                        (&end, is_there),
                        (SlotEnd::Removed, true) | (SlotEnd::Failed(_), false)
                    ),
                    "{case}: {end:?}"
                );
                continue;
            }
            let seen = if ask == Ask::Read {
                rt().block_on(port.read(&key(name)))
            } else {
                rt().block_on(port.read_slot(&SlotName(name.into())))
            };
            match (&seen, is_there) {
                (DiskSeen::Text(shown), true) => assert_eq!(&*shown.text, "text", "{case}"),
                (DiskSeen::FolderNotPresent, false) => {}
                _ => panic!("{case}: {seen:?}"),
            }
        }
        counts.check(
            "a_vault_that_moves_during_a_look_proves_nothing_gone",
            &[
                "LookAtSlot Goes",
                "LookAtSlot ComesBack",
                "ReadSlot Goes",
                "ReadSlot ComesBack",
                "RemoveSlot Goes",
                "Read Goes",
                "Read ComesBack",
            ],
        );
    }
}

/// Assures: a file in a folder below the vault that is not there is `Gone`, and
/// the proof names the nearest folder above it that is there.
#[test]
fn a_missing_folder_makes_its_files_gone() {
    for folder in exchanging() {
        let counts = Counts::new();
        let result = runner(64).run(
            &proptest::collection::vec("[a-c]{1,3}", 1..5).prop_flat_map(|parts| {
                let n = parts.len();
                (Just(parts), 0..n)
            }),
            |(parts, there)| {
                let (_dir, root) = vault(&folder);
                let folders = &parts[..parts.len() - 1];
                let there = there.min(folders.len());
                let present = folders[..there].join("/");
                std::fs::create_dir_all(root.join(&present)).unwrap();
                let file = format!("{}.org", parts.join("/"));
                let seen = rt().block_on(DiskFiles::open(&root).read(&key(&file)));
                prop_assert!(
                    matches!(&seen, DiskSeen::Gone(p) if p.folder == present),
                    "{file}: {seen:?}, nearest folder {present:?}"
                );
                counts.add(if there == folders.len() {
                    "own folder there"
                } else {
                    "a folder missing"
                });
                Ok(())
            },
        );
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "a_missing_folder_makes_its_files_gone",
            &["own folder there", "a folder missing"],
        );
    }
}

/// Assures: a move that gives an error and was done all the same (a network
/// disk) loses no text and says `NotKnown`; one that was not done leaves the
/// page as it was and no slot behind.
#[test]
fn a_move_with_an_error_loses_no_text() {
    for folder in exchanging() {
        let counts = Counts::new();
        let errnos = prop_oneof![
            Just(libc::EIO),
            Just(libc::EEXIST),
            Just(libc::ENOENT),
            Just(libc::EINVAL)
        ];
        let result = runner(128).run(
            &("[a-z]{1,12}", 0..3u8, any::<bool>(), errnos),
            |(before, kind, done, errno)| {
                let (_dir, root) = vault(&folder);
                let page = root.join("page.org");
                if kind != 0 {
                    std::fs::write(&page, &before).unwrap();
                }
                let holon = "Holon's text";
                let change = match kind {
                    0 => FileChange::New {
                        path: key("page.org"),
                        text: holon.into(),
                    },
                    1 => FileChange::Exchange {
                        path: key("page.org"),
                        expect: shown(&page),
                        text: holon.into(),
                    },
                    _ => FileChange::Remove {
                        path: key("page.org"),
                        expect: shown(&page),
                    },
                };
                let port = DiskFiles::with_seams(
                    &root,
                    Seams {
                        move_error: Some((done, errno)),
                        ..Seams::default()
                    },
                );
                let rt = rt();
                let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
                let end = rt.block_on(port.change(&change, &slot));
                let (there, in_slot) = (text_at(&page), text_at(&port.slot_path(&slot)));
                let before = Some(before);
                if done {
                    prop_assert!(matches!(end, FileEnd::NotKnown(_)), "{end:?}");
                    let expected = match kind {
                        0 => (Some(holon.to_string()), None),
                        1 => (Some(holon.to_string()), before),
                        _ => (None, before),
                    };
                    prop_assert_eq!((there, in_slot), expected);
                } else {
                    prop_assert!(
                        matches!(end, FileEnd::NotStarted(_) | FileEnd::NotNew),
                        "{end:?}"
                    );
                    prop_assert_eq!(there, if kind == 0 { None } else { before });
                    prop_assert_eq!(in_slot, None);
                }
                counts.add(format!("kind {kind} done {done}"));
                Ok(())
            },
        );
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        let must: Vec<String> = (0..3)
            .flat_map(|k| [false, true].map(|d| format!("kind {k} done {d}")))
            .collect();
        counts.check(
            "a_move_with_an_error_loses_no_text",
            &must.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }
}

/// Assures: a new page in folders that are not there gets them, below a vault
/// that is there.
#[test]
fn a_new_page_gets_its_folders() {
    for folder in exchanging() {
        let counts = Counts::new();
        let fixed = [vec![], vec!["a".to_string(), "b".to_string()]];
        let drawn = proptest::collection::vec("[a-c]{1,3}", 0..4);
        let result = fixed_then_random(fixed, 32, drawn, |folders| {
            let (_dir, root) = vault(&folder);
            let file = key(&format!(
                "{}page.org",
                folders.iter().map(|f| format!("{f}/")).collect::<String>()
            ));
            let port = DiskFiles::open(&root);
            let rt = rt();
            let slot = rt.block_on(port.free_slot(&file)).unwrap();
            let end = rt.block_on(port.change(
                &FileChange::New {
                    path: file.clone(),
                    text: "new".into(),
                },
                &slot,
            ));
            prop_assert!(matches!(end, FileEnd::Changed { .. }), "{end:?}");
            prop_assert_eq!(text_at(&root.join(file.as_str())), Some("new".to_string()));
            counts.add(if folders.is_empty() {
                "in the vault folder"
            } else {
                "new folders"
            });
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check(
            "a_new_page_gets_its_folders",
            &["in the vault folder", "new folders"],
        );
    }
}

/// Assures: an error that stays until the user changes something is `Never`
/// (a name that is too long, a read-only folder, a file on the way); a page
/// that went is `Now`. Nothing on the disk changes.
#[test]
fn a_lasting_error_is_never() {
    for folder in exchanging() {
        let counts = Counts::new();
        let fixed = (0..4u8).map(|case| (case, "old".to_string()));
        let result = fixed_then_random(fixed, 32, (0..4u8, "[a-z]{1,8}"), |(case, before)| {
            let (_dir, root) = vault(&folder);
            let port = DiskFiles::open(&root);
            let rt = rt();
            let (path, change) = match case {
                0 => {
                    let path = key(&format!("{}.org", "a".repeat(300)));
                    let change = FileChange::New {
                        path: path.clone(),
                        text: before.clone().into(),
                    };
                    (path, change)
                }
                1..=3 => {
                    let path = key(match case {
                        1 => "ro/page.org",
                        2 => "f/page.org",
                        _ => "page.org",
                    });
                    let page = root.join(path.as_str());
                    match case {
                        1 => {
                            std::fs::create_dir(root.join("ro")).unwrap();
                            std::fs::write(&page, &before).unwrap();
                        }
                        2 => std::fs::write(root.join("f"), &before).unwrap(),
                        _ => {}
                    }
                    let expect = Shown {
                        text: before.clone().into(),
                        stamp: Stamp {
                            modified_ns: 0,
                            size: 0,
                            inode: 0,
                        },
                    };
                    let change = FileChange::Exchange {
                        path: path.clone(),
                        expect,
                        text: "new".into(),
                    };
                    (path, change)
                }
                _ => unreachable!(),
            };
            use std::os::unix::fs::PermissionsExt;
            if case == 1 {
                std::fs::set_permissions(root.join("ro"), std::fs::Permissions::from_mode(0o555))
                    .unwrap();
            }
            let slot = rt.block_on(port.free_slot(&path)).unwrap();
            let end = rt.block_on(port.change(&change, &slot));
            if case == 1 {
                std::fs::set_permissions(root.join("ro"), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            let as_root = unsafe { libc::geteuid() } == 0;
            match case {
                1 if as_root => {
                    counts.add("read-only folder, but the test runs as root");
                    return Ok(());
                }
                3 => prop_assert!(
                    matches!(end, FileEnd::NotStarted(Failure::Now(_))),
                    "{end:?}"
                ),
                _ => prop_assert!(
                    matches!(end, FileEnd::NotStarted(Failure::Never(_))),
                    "case {case}: {end:?}"
                ),
            }
            prop_assert!(std::fs::symlink_metadata(port.slot_path(&slot)).is_err());
            if case == 1 {
                prop_assert_eq!(text_at(&root.join("ro/page.org")), Some(before));
            }
            counts.add(format!("case {case}"));
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        counts.check("a_lasting_error_is_never", &["case 0", "case 2", "case 3"]);
    }
}

/// Assures: a name that is no text is left out of the listing, and the other
/// files are listed. A disk that refuses such names (APFS) is counted.
#[test]
fn a_name_that_is_no_text_is_left_out() {
    use std::os::unix::ffi::OsStrExt;
    for folder in exchanging() {
        let (_dir, root) = vault(&folder);
        std::fs::write(root.join("a.org"), "a").unwrap();
        let bad = root.join(std::ffi::OsStr::from_bytes(b"b\xff.org"));
        if let Err(e) = std::fs::write(&bad, "b") {
            println!(
                "COUNT a_name_that_is_no_text_is_left_out {}: the disk refuses it: {e}",
                folder.display()
            );
            continue;
        }
        let listing = rt()
            .block_on(DiskFiles::open(&root).list(&Scope::Vault))
            .unwrap();
        let names: Vec<_> = listing.files.iter().map(|l| l.file.as_str()).collect();
        assert_eq!(names, ["a.org"]);
        println!(
            "COUNT a_name_that_is_no_text_is_left_out {}: left out",
            folder.display()
        );
    }
}
