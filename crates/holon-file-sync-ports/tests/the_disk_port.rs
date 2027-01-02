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
use holon_file_sync::file_port::WithoutAnswer;
use holon_file_sync::listing::Known;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Shown;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_file_sync_ports::disk::DiskFiles;
use holon_file_sync_ports::disk::Seams;
use holon_file_sync_ports::disk::Step;
use holon_filesystem::FileSystem;
use holon_filesystem::RealFileSystem;
use holon_filesystem::VaultFilter;
use proptest::prelude::*;

/// A folder on a disk, and how a page is written there.
#[derive(Clone, Debug)]
struct Ground {
    folder: PathBuf,
    /// The disk has the exchange, and the port uses it.
    exchanges: bool,
    /// The test turns the exchange off on a disk that has it.
    switched: bool,
    /// The test lets the disk refuse the sync of a folder.
    no_folder_sync: bool,
}

impl std::ops::Deref for Ground {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.folder
    }
}

impl Ground {
    fn seams(&self) -> Seams {
        Seams {
            no_exchange: self.switched,
            folder_sync_error: self.no_folder_sync.then_some(libc::EINVAL),
            ..Seams::default()
        }
    }

    fn open(&self, root: &Path) -> DiskFiles {
        DiskFiles::with_seams(root, ENDINGS, self.seams())
    }
}

/// Each disk as it is, and each disk with the exchange also without it: with
/// and without the sync of a folder.
fn grounds() -> Vec<Ground> {
    let disks = match std::env::var("HOLON_EXCHANGE_FOLDERS") {
        Err(_) => vec![(std::env::temp_dir(), true)],
        Ok(list) => (list.split(':'))
            .map(|entry| match entry.rsplit_once('=') {
                Some((path, "exchanges")) => (path.into(), true),
                Some((path, "refuses")) => (path.into(), false),
                _ => panic!("no <folder>=exchanges|refuses: {entry}"),
            })
            .collect(),
    };
    (disks.into_iter())
        .flat_map(|(folder, exchanges)| {
            let as_it_is = Ground {
                folder,
                exchanges,
                switched: false,
                no_folder_sync: false,
            };
            let without = |no_folder_sync| {
                exchanges.then(|| Ground {
                    exchanges: false,
                    switched: true,
                    no_folder_sync,
                    ..as_it_is.clone()
                })
            };
            let without = [without(false), without(true)];
            std::iter::once(as_it_is).chain(without.into_iter().flatten())
        })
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

/// The endings of the formats that the vaults of these tests have.
const ENDINGS: [&str; 2] = ["org", "md"];

/// Longer than one step of the clock of each disk.
const CLOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(25);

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
        young: false,
    }
}

/// `seen` is the text and the stamp of `held`. How young it is depends on the
/// moment of the read.
fn is_text(seen: &DiskSeen, held: &Shown) -> bool {
    matches!(seen, DiskSeen::Text(s) if s.text == held.text && s.stamp == held.stamp)
}

/// The text of each file outside `.holon/`, by its path.
fn texts(root: &Path) -> BTreeMap<String, String> {
    (tree(root).into_iter())
        .filter(|n| !n.starts_with(".holon/"))
        .map(|n| {
            let text = std::fs::read_to_string(root.join(&n)).unwrap();
            (n, text)
        })
        .collect()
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

/// The fixed cases first, each with its own error, then `cases` random ones,
/// through one property.
fn fixed_then_random<S: Strategy>(
    fixed: impl IntoIterator<Item = S::Value>,
    cases: u32,
    strategy: S,
    property: impl Fn(S::Value) -> Result<(), TestCaseError>,
) -> Result<(), String> {
    let red: Vec<_> = (fixed.into_iter())
        .filter_map(|case| {
            let shown = format!("{case:?}");
            let error = property(case).err()?;
            Some(format!("fixed case {shown}: {error}"))
        })
        .collect();
    if !red.is_empty() {
        return Err(red.join("\n"));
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
    /// At this step of the write.
    At(Step),
}

const THEIRS: &str = "saved by the other program";

/// True when a save went through: its text was in the file `page`.
fn act(page: &Path, other: Other) -> bool {
    match other {
        Other::Nothing => false,
        Other::SavesByRename => {
            let theirs = page.with_file_name("theirs.tmp");
            std::fs::write(&theirs, THEIRS).unwrap();
            std::fs::rename(&theirs, page).unwrap();
            true
        }
        Other::SavesInPlace => {
            let opened = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(page);
            match opened {
                Ok(mut file) => {
                    file.write_all(THEIRS.as_bytes()).unwrap();
                    true
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => panic!("open {} to save in place: {e}", page.display()),
            }
        }
        Other::Deletes => {
            let _ = std::fs::remove_file(page);
            false
        }
    }
}

/// The steps at which a write of a page can end, or another program can act.
fn steps_of(folder: &Ground) -> &'static [Step] {
    match folder.exchanges {
        true => &[Step::Staged, Step::Moved, Step::Synced],
        false => &[
            Step::Spare,
            Step::Off,
            Step::Created,
            Step::Written,
            Step::Synced,
        ],
    }
}

/// Assures: no save of another program is lost and none is replaced unseen,
/// whichever comes first and at each step of the write: its text is in the page
/// or in the slot, and `came_off` is what the slot held. The same for a new
/// page, and on a disk without the exchange.
#[test]
fn an_exchange_loses_no_save() {
    for folder in grounds() {
        let counts = Counts::new();
        let others = [
            Other::Nothing,
            Other::SavesByRename,
            Other::SavesInPlace,
            Other::Deletes,
        ];
        let orders: Vec<_> = [Order::OtherFirst, Order::HolonFirst, Order::SameTime]
            .into_iter()
            .chain(steps_of(&folder).iter().copied().map(Order::At))
            .collect();
        let fixed: Vec<_> = (orders.iter())
            .flat_map(|order| others.map(|other| (*order, other)))
            .flat_map(|(order, other)| {
                [Some("before".to_string()), None]
                    .map(|before| (before, "Holon's text".to_string(), other, order))
            })
            .collect();
        let drawn = (
            proptest::option::weighted(0.8, "[a-z]{1,12}"),
            ".{0,2000}",
            prop::sample::select(others.to_vec()),
            prop::sample::select(orders),
        );
        let result = fixed_then_random(fixed, 256, drawn, |(before, holon, other, order)| {
            prop_assume!(before.as_ref() != Some(&holon) && holon != THEIRS);
            let (_dir, root) = vault(&folder);
            let page = root.join("page.org");
            if let Some(before) = &before {
                std::fs::write(&page, before).unwrap();
            }
            let saved = Arc::new(AtomicBool::new(false));
            let act = {
                let (page, saved) = (page.clone(), saved.clone());
                move || {
                    saved.fetch_or(act(&page, other), Ordering::SeqCst);
                }
            };
            let at_step = act.clone();
            let port = DiskFiles::with_seams(
                &root,
                ENDINGS,
                Seams {
                    at_step: Some(Box::new(move |step| {
                        if order == Order::At(step) {
                            at_step();
                        }
                    })),
                    ..folder.seams()
                },
            );
            let rt = rt();
            let change = match &before {
                Some(_) => FileChange::Exchange {
                    path: key("page.org"),
                    expect: shown(&page),
                    text: holon.clone().into(),
                },
                None => FileChange::New {
                    path: key("page.org"),
                    text: holon.clone().into(),
                },
            };
            let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
            let slot_path = port.slot_path(&slot);
            let write = || rt.block_on(port.change(&change, &slot));
            let end = match order {
                Order::OtherFirst => {
                    act();
                    write()
                }
                Order::HolonFirst => {
                    let end = write();
                    act();
                    end
                }
                Order::At(_) => write(),
                Order::SameTime => {
                    let start = Barrier::new(2);
                    std::thread::scope(|s| {
                        s.spawn(|| {
                            start.wait();
                            act();
                        });
                        start.wait();
                        write()
                    })
                }
            };
            let (there, in_slot) = (text_at(&page), text_at(&slot_path));
            let kind = if before.is_some() { "" } else { "new page, " };
            if let FileEnd::NotNew = &end {
                match &before {
                    Some(_) => prop_assert_eq!((other, &there), (Other::Deletes, &None)),
                    None => prop_assert_eq!(
                        (other, there.as_deref()),
                        (Other::SavesByRename, Some(THEIRS))
                    ),
                }
                prop_assert_eq!(&in_slot, &None);
                counts.add(format!("{kind}{order:?}: not new"));
                return Ok(());
            }
            let FileEnd::Changed {
                came_off,
                now: Some(_),
            } = &end
            else {
                return Err(TestCaseError::fail(format!("{end:?}")));
            };
            if other != Other::SavesInPlace || order != Order::SameTime {
                prop_assert_eq!(
                    came_off.as_ref().map(|c| c.text.to_string()),
                    in_slot.clone(),
                    "the text that came off stays in its slot"
                );
            }
            // Both programs write into the new file of a disk without the
            // exchange: each text of theirs is there, Holon's is in its store.
            let is_mixed = |text: &str| {
                let (before, after) = (text.strip_suffix(THEIRS), text.strip_prefix(THEIRS));
                before.is_some_and(|ours| ours == holon)
                    || after.is_some_and(|ours| holon.ends_with(ours))
            };
            let ended = match (other, there.as_deref(), in_slot.as_deref()) {
                (_, Some(t), s) if t == holon && s == before.as_deref() => "alone",
                (Other::SavesByRename | Other::SavesInPlace, Some(t), Some(THEIRS))
                    if t == holon =>
                {
                    "theirs in the slot"
                }
                (Other::SavesByRename | Other::SavesInPlace, Some(THEIRS), s)
                    if s == before.as_deref() =>
                {
                    "theirs in the page"
                }
                (Other::Deletes, None, s) if s == before.as_deref() => "deleted after",
                (Other::SavesInPlace, Some(t), s)
                    if is_mixed(t)
                        && s == before.as_deref()
                        && order == Order::SameTime
                        && !folder.exchanges =>
                {
                    "both in the page"
                }
                end => {
                    return Err(TestCaseError::fail(format!(
                        "no order of the two acts gives this end: {end:?}"
                    )));
                }
            };
            prop_assert!(
                !(ended == "alone" && saved.load(Ordering::SeqCst)),
                "the save of the other program is in no place: {}{:?} {:?}, page {:?}, slot {:?}",
                kind,
                order,
                other,
                there,
                in_slot
            );
            let impossible: &[&str] = match (order, other) {
                (Order::OtherFirst, Other::SavesByRename | Other::SavesInPlace)
                    if before.is_some() =>
                {
                    &["alone", "theirs in the page"]
                }
                (Order::OtherFirst, _) => &["theirs in the page", "deleted after"],
                (Order::HolonFirst, Other::Nothing) => &[],
                (Order::HolonFirst, _) => &["alone", "theirs in the slot"],
                (Order::At(_) | Order::SameTime, _) => &[],
            };
            prop_assert!(
                !impossible.contains(&ended),
                "{:?} {:?}: {}",
                order,
                other,
                ended
            );
            counts.add(format!("{kind}{order:?}: {ended}"));
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        let mut must = vec![
            "OtherFirst: alone",
            "OtherFirst: theirs in the slot",
            "OtherFirst: not new",
            "HolonFirst: theirs in the page",
            "HolonFirst: deleted after",
            "new page, OtherFirst: alone",
            "new page, OtherFirst: not new",
            "new page, HolonFirst: theirs in the page",
        ];
        let of_the_method: &[&str] = match folder.exchanges {
            true => &[
                "At(Staged): theirs in the slot",
                "At(Moved): theirs in the page",
                "new page, At(Staged): not new",
            ],
            false => &[
                "At(Spare): theirs in the slot",
                "At(Spare): not new",
                "new page, At(Spare): not new",
                "At(Off): alone",
                "At(Off): theirs in the page",
                "At(Created): theirs in the page",
                "At(Created): deleted after",
                "At(Written): theirs in the page",
                "new page, At(Created): theirs in the page",
            ],
        };
        must.extend(of_the_method);
        counts.check(&format!("an_exchange_loses_no_save {folder:?}"), &must);
    }
}

/// Assures: a new file is there whole, or the port says `NotNew` and the file
/// that was there keeps its text; a removal puts the whole text into the slot.
#[test]
fn a_new_file_never_replaces_and_a_removal_keeps_the_text() {
    for folder in grounds() {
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
                let port = folder.open(&root);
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check(
            "a_new_file_never_replaces_and_a_removal_keeps_the_text",
            &["created", "not new", "removed"],
        );
    }
}

/// Assures: the process can end after each step of a change, and a new open
/// finds every text of the page in the page, under its new name or in the slot,
/// by the usual look and read of the slot. A slot name is never used again, and
/// the next write makes the page whole without a loss.
#[test]
fn each_step_can_be_the_last() {
    const KINDS: [&str; 4] = ["new", "exchange", "remove", "rename"];
    for folder in grounds() {
        let counts = Counts::new();
        let is_step_of = |kind: &str, step: Step| match step {
            Step::Staged => matches!(kind, "new" | "exchange"),
            Step::Off => kind != "new",
            Step::Spare | Step::Created | Step::Written => kind != "remove",
            _ => true,
        };
        let cases: Vec<_> = (KINDS.into_iter())
            .flat_map(|kind| steps_of(&folder).iter().map(move |step| (kind, *step)))
            .filter(|(kind, step)| is_step_of(kind, *step))
            .collect();
        let fixed: Vec<_> = (cases.iter())
            .map(|case| ("old".to_string(), "NEW".to_string(), *case))
            .collect();
        let result = fixed_then_random(
            fixed,
            64,
            (
                "[a-z]{1,12}",
                "[A-Z]{1,12}",
                prop::sample::select(cases.clone()),
            ),
            |(before, holon, (kind, last))| {
                let (_dir, root) = vault(&folder);
                let (page, other) = (root.join("page.org"), root.join("other.org"));
                let (path, text) = (key("page.org"), Arc::<str>::from(holon.as_str()));
                if kind != "new" {
                    std::fs::write(&page, &before).unwrap();
                }
                let change = match kind {
                    "new" => FileChange::New { path, text },
                    "exchange" => FileChange::Exchange {
                        path,
                        expect: shown(&page),
                        text,
                    },
                    "remove" => FileChange::Remove {
                        path,
                        expect: shown(&page),
                    },
                    _ => FileChange::Move {
                        path,
                        expect: shown(&page),
                        to: key("other.org"),
                    },
                };
                let port = DiskFiles::with_seams(
                    &root,
                    ENDINGS,
                    Seams {
                        at_step: Some(Box::new(move |step| {
                            assert!(step != last, "the process ends here")
                        })),
                        ..folder.seams()
                    },
                );
                let slot = rt().block_on(port.free_slot(&key("page.org"))).unwrap();
                let slot_path = port.slot_path(&slot);
                let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rt().block_on(port.change(&change, &slot))
                }));
                prop_assert!(ended.is_err(), "the change ended before {last:?}");
                drop(port);
                let port = folder.open(&root);
                let at_ends = [&page, &other, &slot_path].map(|at| text_at(at));
                let at_ends = at_ends.each_ref().map(|text| text.as_deref());
                let (old, new) = (Some(before.as_str()), Some(holon.as_str()));
                let expected = match (kind, last, folder.exchanges) {
                    ("new", Step::Staged | Step::Spare, _) => [None, None, new],
                    ("new", Step::Created, _) => [Some(""), None, None],
                    ("new", ..) => [new, None, None],
                    ("exchange", Step::Staged | Step::Spare, _) => [old, None, new],
                    ("exchange", Step::Off, _) => [None, None, old],
                    ("exchange", Step::Created, _) => [Some(""), None, old],
                    ("exchange", ..) => [new, None, old],
                    ("remove", ..) => [None, None, old],
                    (_, Step::Spare, _) => [old, None, old],
                    (_, Step::Created, _) => [old, Some(""), None],
                    (_, Step::Written, _) => [old, old, None],
                    (_, _, true) => [None, old, None],
                    (_, _, false) => [None, old, old],
                };
                prop_assert_eq!(at_ends, expected);
                let rt = rt();
                let looked = rt.block_on(port.look_at_slot(&slot));
                let read = rt.block_on(port.read_slot(&slot));
                match expected[2] {
                    Some(text) => {
                        prop_assert_eq!(looked, SlotSeen::Stamp(shown(&slot_path).stamp));
                        prop_assert!(
                            matches!(&read, DiskSeen::Text(s) if &*s.text == text),
                            "{read:?}"
                        );
                    }
                    None => {
                        prop_assert_eq!(looked, SlotSeen::Empty);
                        prop_assert!(matches!(read, DiskSeen::Gone(_)), "{read:?}");
                    }
                }
                let next = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
                prop_assert_ne!(&next, &slot);
                let (path, text) = (key("page.org"), Arc::from("the next write"));
                let again = match expected[0] {
                    Some(_) => FileChange::Exchange {
                        path,
                        expect: shown(&page),
                        text,
                    },
                    None => FileChange::New { path, text },
                };
                let end = rt.block_on(port.change(&again, &next));
                prop_assert!(matches!(end, FileEnd::Changed { .. }), "{end:?}");
                let now = [&page, &other, &slot_path, &port.slot_path(&next)].map(|at| text_at(at));
                let now = now.each_ref().map(|text| text.as_deref());
                let whole = Some("the next write");
                prop_assert_eq!(now, [whole, expected[1], expected[2], expected[0]]);
                counts.add(format!("{kind} {last:?}"));
                Ok(())
            },
        );
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        let must: Vec<String> = (cases.iter())
            .map(|(kind, step)| format!("{kind} {step:?}"))
            .collect();
        counts.check(
            &format!("each_step_can_be_the_last {folder:?}"),
            &must.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Trouble {
    /// Another file took the name of the slot.
    SlotTaken,
    PageIsFolder,
    PageGone,
    /// No space for a new text of the page.
    Full,
    /// No space for a new page.
    FullNew,
    /// No space for the new file of a page that gets another name, on a disk
    /// without the exchange.
    FullName,
    /// Another program took the space after Holon tried it.
    FullLater,
}

/// Assures: an error in the middle of a change leaves the page as it was and
/// no text of Holon behind, also a write that finds no space: the same change
/// is done when there is space again. A space that goes during a write without
/// the exchange cuts the new page: the end is not known, and the old text is in
/// the slot.
#[test]
fn an_error_changes_nothing() {
    for folder in grounds() {
        let counts = Counts::new();
        let mut troubles = vec![
            Trouble::SlotTaken,
            Trouble::PageIsFolder,
            Trouble::PageGone,
            Trouble::Full,
            Trouble::FullNew,
        ];
        if !folder.exchanges {
            troubles.extend([Trouble::FullName, Trouble::FullLater]);
        }
        let fixed: Vec<_> = troubles.iter().map(|t| ("old".to_string(), *t)).collect();
        let drawn = ("[a-z]{1,12}", prop::sample::select(troubles.clone()));
        let result = fixed_then_random(fixed, 128, drawn, |(before, trouble)| {
            let (_dir, root) = vault(&folder);
            let page = root.join("page.org");
            std::fs::write(&page, &before).unwrap();
            let old = shown(&page);
            std::fs::create_dir(root.join("page")).unwrap();
            std::fs::write(root.join("page/below.org"), "below").unwrap();
            let port = DiskFiles::with_seams(
                &root,
                ENDINGS,
                Seams {
                    stage_error: matches!(
                        trouble,
                        Trouble::Full | Trouble::FullNew | Trouble::FullName
                    ),
                    full_later: trouble == Trouble::FullLater,
                    ..folder.seams()
                },
            );
            let rt = rt();
            let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
            let slot_path = port.slot_path(&slot);
            let change = match trouble {
                Trouble::FullNew => FileChange::New {
                    path: key("other.org"),
                    text: "new".into(),
                },
                Trouble::FullName => FileChange::Move {
                    path: key("page.org"),
                    expect: old,
                    to: key("other.org"),
                },
                _ => FileChange::Exchange {
                    path: key("page.org"),
                    expect: old,
                    text: "new".into(),
                },
            };
            match trouble {
                Trouble::SlotTaken => std::fs::write(&slot_path, "not Holon's").unwrap(),
                Trouble::PageIsFolder => {
                    std::fs::remove_file(&page).unwrap();
                    std::fs::create_dir(&page).unwrap();
                }
                Trouble::PageGone => std::fs::remove_file(&page).unwrap(),
                _ => {}
            }
            let was = texts(&root);
            let end = rt.block_on(port.change(&change, &slot));
            counts.add(format!("{trouble:?}"));
            let in_slot = text_at(&slot_path);
            if trouble == Trouble::FullLater {
                prop_assert!(matches!(end, FileEnd::NotKnown(_)), "{end:?}");
                prop_assert_eq!(in_slot, Some(before));
                return Ok(());
            }
            prop_assert_eq!(&texts(&root), &was);
            prop_assert_eq!(page.is_dir(), trouble == Trouble::PageIsFolder);
            let left = (trouble == Trouble::SlotTaken).then(|| "not Holon's".to_string());
            prop_assert_eq!(in_slot, left);
            if trouble == Trouble::PageGone {
                prop_assert_eq!(end, FileEnd::NotNew);
                return Ok(());
            }
            let FileEnd::NotStarted(why) = end else {
                return Err(TestCaseError::fail(format!("{end:?}")));
            };
            if !matches!(
                trouble,
                Trouble::Full | Trouble::FullNew | Trouble::FullName
            ) {
                return Ok(());
            }
            let no_space = std::io::Error::from_raw_os_error(libc::ENOSPC).to_string();
            prop_assert!(
                matches!(&why, Failure::Now(why) if why.0.contains(&no_space)),
                "{why:?}"
            );
            let port = folder.open(&root);
            let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
            let end = rt.block_on(port.change(&change, &slot));
            prop_assert!(matches!(end, FileEnd::Changed { .. }), "{end:?}");
            let wanted = match trouble {
                Trouble::FullNew => [
                    ("other.org", "new"),
                    ("page.org", before.as_str()),
                    ("page/below.org", "below"),
                ]
                .to_vec(),
                Trouble::FullName => {
                    [("other.org", before.as_str()), ("other/below.org", "below")].to_vec()
                }
                _ => [("page.org", "new"), ("page/below.org", "below")].to_vec(),
            };
            let wanted = wanted
                .into_iter()
                .map(|(at, text)| (at.into(), text.into()));
            prop_assert_eq!(texts(&root), wanted.collect::<BTreeMap<String, String>>());
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        let must: Vec<String> = troubles.iter().map(|t| format!("{t:?}")).collect();
        counts.check(
            &format!("an_error_changes_nothing {folder:?}"),
            &must.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }
}

/// Assures: on a disk without the exchange that has no plain rename, or two
/// numbers for one file, or a device that fails, no try works, and nothing on
/// the disk changes. No PBT: each kind of change is here.
#[test]
fn a_disk_that_cannot_write_in_steps_writes_nothing() {
    let no_exchange = || Seams {
        no_exchange: true,
        ..Seams::default()
    };
    let no_rename = Seams {
        no_rename: true,
        ..no_exchange()
    };
    let other_number = Seams {
        other_number: true,
        ..no_exchange()
    };
    let device_fails = Seams {
        folder_sync_error: Some(libc::EIO),
        ..no_exchange()
    };
    writes_nothing(no_rename, |why| matches!(why, Failure::Never(_)));
    writes_nothing(other_number, |why| matches!(why, Failure::Never(_)));
    writes_nothing(device_fails, |why| matches!(why, Failure::Now(_)));
    println!("COUNT a_disk_that_cannot_write_in_steps_writes_nothing: 3 disks, 4 changes each");
}

fn writes_nothing(seams: Seams, is_right: fn(&Failure) -> bool) {
    let (_dir, root) = vault(&std::env::temp_dir());
    let page = root.join("page.org");
    std::fs::write(&page, "old").unwrap();
    let port = DiskFiles::with_seams(&root, ENDINGS, seams);
    let rt = rt();
    let slot = rt.block_on(port.free_slot(&key("page.org")));
    assert!(matches!(&slot, Err(why) if is_right(why)), "{slot:?}");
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
        FileChange::Move {
            path: key("page.org"),
            expect: shown(&page),
            to: key("other.org"),
        },
    ] {
        let end = rt.block_on(port.change(&change, &SlotName(".holon/slots/x".into())));
        assert!(
            matches!(&end, FileEnd::NotStarted(why) if is_right(why)),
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
}

/// Assures: a slot name is never used again, also after a new open, also when
/// the earlier slot was never made or was removed; a late save into an older
/// slot stays there through the next write.
#[test]
fn a_slot_name_is_never_used_again() {
    for folder in grounds() {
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
                    let port = folder.open(&root);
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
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
    for folder in grounds() {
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
            let port = folder.open(&root);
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
                    let listing = rt.block_on(port.list(&Scope::Vault, None)).unwrap();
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
                prop_assert!(is_text(&read, &came_off), "{read:?}");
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
            let end = rt.block_on(port.remove_slot(&slot, &decided, WithoutAnswer::Stays));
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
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
    for folder in grounds() {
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
                ENDINGS,
                Seams {
                    no_rename: back == Back::Refused,
                    // Else the open file of the program keeps the slot.
                    no_answer: true,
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
                    ..folder.seams()
                },
            );
            let slot = SlotName(name.into());
            let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rt().block_on(port.remove_slot(&slot, &decided, WithoutAnswer::Goes))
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

            drop((port, program));
            let port = folder.open(&root);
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
                Ask::RemoveSlot => {
                    match rt.block_on(port.remove_slot(&slot, &decided, WithoutAnswer::Stays)) {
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
                    }
                }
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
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

/// How a program opens a page.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Opens {
    Appends,
    ReadsAndWrites,
    Reads,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Does {
    Writes,
    Closes,
    /// It is killed, and the system closes its files.
    Ends,
}

/// Another program that has the page open.
struct OtherProgram {
    child: std::process::Child,
    answers: std::io::BufReader<std::process::ChildStdout>,
    writes: bool,
}

impl OtherProgram {
    fn start(page: &Path, opens: Opens) -> Self {
        let how = match opens {
            Opens::Appends => ">>",
            Opens::ReadsAndWrites => "<>",
            Opens::Reads => "<",
        };
        let script = format!(
            r#"exec 3{how}"$1"; echo open
            while read -r what; do
                case "$what" in
                    close) exec 3>&- ;;
                    *) while read -r _ <&3; do :; done 2>/dev/null; printf %s "$what" >&3 ;;
                esac
                echo done
            done"#
        );
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", &script, "sh"])
            .arg(page)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let answers = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut program = Self {
            child,
            answers,
            writes: opens != Opens::Reads,
        };
        program.answers("open");
        program
    }

    fn answers(&mut self, want: &str) {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut self.answers, &mut line).unwrap();
        assert_eq!(line.trim_end(), want);
    }

    fn asked(&mut self, what: &str) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{what}").unwrap();
        self.answers("done");
    }

    /// What it added to the end of its file.
    fn does(&mut self, does: Does, word: &str) -> String {
        match does {
            Does::Writes if self.writes => {
                self.asked(word);
                return word.to_string();
            }
            Does::Writes => {}
            Does::Closes if self.child.stdin.is_some() => {
                self.asked("close");
                self.writes = false;
            }
            Does::Closes => {}
            Does::Ends => {
                self.child.kill().unwrap();
                self.child.wait().unwrap();
                self.child.stdin = None;
                self.writes = false;
            }
        }
        String::new()
    }
}

impl Drop for OtherProgram {
    fn drop(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

/// Assures with other processes: an old file stays while one of them can write
/// into it, and each of its later texts reaches it; one that only reads, that
/// closed or that ended does not keep it; what a program wrote just before the
/// question is not removed; and without an answer the file goes only when the
/// caller says so.
#[test]
fn an_old_file_stays_while_a_program_can_write_into_it() {
    use Does::*;
    use Opens::*;
    for folder in grounds() {
        let counts = Counts::new();
        let case = |opens: &[Opens], first: &[(usize, Does)], asked: &[(usize, Does)]| {
            let knows = |knows| (opens.to_vec(), first.to_vec(), asked.to_vec(), knows);
            [
                knows((true, WithoutAnswer::Stays)),
                knows((true, WithoutAnswer::Goes)),
                knows((false, WithoutAnswer::Stays)),
                knows((false, WithoutAnswer::Goes)),
            ]
        };
        let fixed = vec![
            case(&[Appends], &[], &[]),
            case(&[ReadsAndWrites], &[(0, Writes)], &[]),
            case(&[Reads], &[], &[]),
            case(&[Appends], &[(0, Closes)], &[]),
            case(&[Appends], &[(0, Ends)], &[]),
            case(&[Appends], &[], &[(0, Writes), (0, Closes)]),
            case(&[Appends], &[], &[(0, Writes), (0, Ends)]),
            case(&[Appends, Appends], &[(0, Closes)], &[]),
            case(&[Reads, Appends], &[], &[(1, Closes)]),
        ]
        .into_iter()
        .flatten();
        let opens = prop::sample::select(vec![Appends, ReadsAndWrites, Reads]);
        let acts = || {
            let does = prop::sample::select(vec![Writes, Closes, Ends]);
            prop::collection::vec((0..2_usize, does), 0..3)
        };
        let knows = (
            prop::bool::weighted(0.75),
            prop::sample::select(vec![WithoutAnswer::Stays, WithoutAnswer::Goes]),
        );
        let drawn = (prop::collection::vec(opens, 1..=2), acts(), acts(), knows);
        let result = fixed_then_random(fixed, 32, drawn, |(opens, first, asked, knows)| {
            let (answers, without_answer) = knows;
            let (_dir, root) = vault(&folder);
            let page = root.join("page.org");
            std::fs::write(&page, "old").unwrap();
            let programs = opens.iter().map(|opens| OtherProgram::start(&page, *opens));
            let programs = Arc::new(Mutex::new(Vec::from_iter(programs)));
            let text = Arc::new(Mutex::new("old".to_string()));
            let act = {
                let (programs, text) = (programs.clone(), text.clone());
                move |acts: &[(usize, Does)], word: &str| {
                    for (n, does) in acts {
                        if let Some(program) = programs.lock().unwrap().get_mut(*n) {
                            *text.lock().unwrap() += &program.does(*does, word);
                        }
                    }
                }
            };
            let in_question = act.clone();
            let port = DiskFiles::with_seams(
                &root,
                ENDINGS,
                Seams {
                    no_answer: !answers,
                    at_step: Some(Box::new(move |step| {
                        if step == Step::Asks {
                            in_question(&asked, "-asked");
                        }
                    })),
                    ..folder.seams()
                },
            );
            let rt = rt();
            let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
            let end = rt.block_on(port.change(
                &FileChange::Exchange {
                    path: key("page.org"),
                    expect: shown(&page),
                    text: "new".into(),
                },
                &slot,
            ));
            prop_assert!(matches!(end, FileEnd::Changed { .. }), "{end:?}");
            let path = root.join(&slot.0);
            act(&first, "-first");
            let was = shown(&path);
            let decided = (was.stamp, TextHash::of(&was.text));
            let end = rt.block_on(port.remove_slot(&slot, &decided, without_answer));
            let writes = programs.lock().unwrap().iter().any(|p| p.writes);
            let news = *text.lock().unwrap() != *was.text;
            let may_go = without_answer == WithoutAnswer::Goes;
            match (&end, answers) {
                (SlotEnd::NoAnswer, false) if !may_go => counts.add("no answer, stays"),
                (SlotEnd::Changed(_), false) if may_go && news => {}
                (SlotEnd::Removed, false) if may_go && !news => {
                    counts.add("no answer, goes");
                    prop_assert!(!path.exists());
                    return Ok(());
                }
                (SlotEnd::InUse(names), true) if writes => {
                    prop_assert!(
                        matches!(&names[..], [name] if name.ends_with("sh")),
                        "{names:?}"
                    );
                    counts.add("in use");
                }
                (SlotEnd::Changed(_), true) if !writes && news => counts.add("wrote and closed"),
                (SlotEnd::Removed, true) if !writes && !news => {
                    counts.add(match opens.contains(&Reads) {
                        true => "only read",
                        false => "closed",
                    });
                    prop_assert!(!path.exists());
                    return Ok(());
                }
                _ => return Err(TestCaseError::fail(format!("writes {writes}: {end:?}"))),
            }
            act(&[(0, Writes), (1, Writes)], "-later");
            prop_assert_eq!(&text_at(&path), &Some(text.lock().unwrap().clone()));
            act(&[(0, Closes), (1, Closes)], "");
            let now = shown(&path);
            let decided = (now.stamp, TextHash::of(&now.text));
            let port = folder.open(&root);
            let end = rt.block_on(port.remove_slot(&slot, &decided, WithoutAnswer::Stays));
            prop_assert_eq!(end, SlotEnd::Removed);
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check(
            "an_old_file_stays_while_a_program_can_write_into_it",
            &[
                "in use",
                "only read",
                "closed",
                "wrote and closed",
                "no answer, stays",
                "no answer, goes",
            ],
        );
    }
}

/// Assures on macOS, where the programs of other users are in no list: an old
/// file into which another user may write goes only when the caller says so.
/// The five rights are the whole input, so none is drawn.
#[cfg(target_os = "macos")]
#[test]
fn an_old_file_that_others_may_write_has_no_answer() {
    let rights = [
        (["600"].as_slice(), false),
        (&["620"], true),
        (&["602"], true),
        (&["+a", "everyone allow read"], false),
        (&["+a", "everyone allow append"], true),
    ];
    for (change, others_write) in rights {
        let (_dir, root) = vault(&grounds()[0]);
        let page = root.join("page.org");
        std::fs::write(&page, "old").unwrap();
        let chmod = std::process::Command::new("/bin/chmod")
            .args(change)
            .arg(&page)
            .status();
        assert!(chmod.unwrap().success(), "{change:?}");
        let port = grounds()[0].open(&root);
        let rt = rt();
        let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
        let exchange = FileChange::Exchange {
            path: key("page.org"),
            expect: shown(&page),
            text: "new".into(),
        };
        let end = rt.block_on(port.change(&exchange, &slot));
        assert!(matches!(end, FileEnd::Changed { .. }), "{end:?}");
        let was = shown(&root.join(&slot.0));
        let decided = (was.stamp, TextHash::of(&was.text));
        let remove = |without| rt.block_on(port.remove_slot(&slot, &decided, without));
        let end = remove(WithoutAnswer::Stays);
        if others_write {
            assert_eq!(end, SlotEnd::NoAnswer, "{change:?}");
            assert_eq!(remove(WithoutAnswer::Goes), SlotEnd::Removed, "{change:?}");
        } else {
            assert_eq!(end, SlotEnd::Removed, "{change:?}");
        }
    }
}

/// From here on the system refuses this process the metadata of `path`.
#[cfg(target_os = "macos")]
fn hide_from_this_process(path: &Path) {
    unsafe extern "C" {
        fn sandbox_init(
            profile: *const libc::c_char,
            flags: u64,
            error: *mut *mut libc::c_char,
        ) -> libc::c_int;
    }
    let profile = format!("(version 1)(allow default)(deny file-read-metadata (literal {path:?}))");
    let profile = std::ffi::CString::new(profile).unwrap();
    let mut error = std::ptr::null_mut();
    // SAFETY: a NUL-terminated text and a place for the error.
    assert_eq!(unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) }, 0);
}

/// Assures on macOS: an open file that the system hides from Holon takes the
/// answer only from itself. When it is the old file, there is no answer; when
/// it is another one, a writer of the old file is found and without one it
/// goes. A program that shows only pipes is not known. The five cases are
/// the whole input, so none is drawn. Each has its own process, as nothing
/// takes the hiding back.
#[cfg(target_os = "macos")]
#[test]
fn a_hidden_open_file_takes_the_answer_only_from_itself() {
    const CASE: &str = "HOLON_TEST_HIDDEN_FILE";
    let Ok(case) = std::env::var(CASE) else {
        for case in [
            "old",
            "old written",
            "other",
            "other written",
            "other alone",
        ] {
            // The other programs have it open too, and it is not hidden.
            let errors = tempfile::NamedTempFile::new().unwrap();
            let name = "the_disk_port::a_hidden_open_file_takes_the_answer_only_from_itself";
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CASE, case)
                .stderr(match case {
                    "other alone" => std::process::Stdio::piped(),
                    _ => errors.reopen().unwrap().into(),
                })
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&run.stdout);
            assert!(
                run.status.success() && said.contains("1 passed"),
                "{case}: {said}{}{}",
                String::from_utf8_lossy(&run.stderr),
                std::fs::read_to_string(errors.path()).unwrap()
            );
        }
        return;
    };
    let (_dir, root) = vault(&grounds()[0]);
    let (page, other) = (root.join("page.org"), root.join("other.txt"));
    std::fs::write(&page, "old").unwrap();
    std::fs::write(&other, "other").unwrap();
    let _holds_other = OtherProgram::start(&other, Opens::Appends);
    let _holds_page =
        (case.ends_with("written")).then(|| OtherProgram::start(&page, Opens::Appends));
    let port = grounds()[0].open(&root);
    let rt = rt();
    let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
    let exchange = FileChange::Exchange {
        path: key("page.org"),
        expect: shown(&page),
        text: "new".into(),
    };
    let end = rt.block_on(port.change(&exchange, &slot));
    assert!(matches!(end, FileEnd::Changed { .. }), "{end:?}");
    let old = root.join(&slot.0);
    let was = shown(&old);
    let decided = (was.stamp, TextHash::of(&was.text));
    let hidden = if case.starts_with("old") {
        &old
    } else {
        &other
    };
    hide_from_this_process(hidden);
    let refused = std::fs::metadata(hidden).unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EPERM));
    let end = rt.block_on(port.remove_slot(&slot, &decided, WithoutAnswer::Stays));
    match case.as_str() {
        "other" => assert_eq!(end, SlotEnd::Removed),
        "other written" => assert!(matches!(end, SlotEnd::InUse(_)), "{end:?}"),
        _ => assert_eq!(end, SlotEnd::NoAnswer),
    }
}

fn make_pipe(at: &Path) {
    let name = std::ffi::CString::new(at.to_str().unwrap()).unwrap();
    // SAFETY: a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

/// What has the name of a slot, or its second name.
#[derive(Clone, Copy, Debug, PartialEq)]
enum AtSlot {
    File,
    Link,
    /// To a name where nothing is.
    LinkToNothing,
    Folder,
    Pipe,
}

/// Assures: the first look at a slot, the read of its text and its removal
/// refuse all that is no regular file, both looks with the same words; no
/// answer has the text of the other file, and that file and the entry stay. The
/// same for the look of a write at what came off.
#[test]
fn a_slot_that_is_no_regular_file_is_refused() {
    use std::os::unix::fs::MetadataExt;
    const KINDS: [AtSlot; 5] = [
        AtSlot::File,
        AtSlot::Link,
        AtSlot::LinkToNothing,
        AtSlot::Folder,
        AtSlot::Pipe,
    ];
    for folder in grounds() {
        let counts = Counts::new();
        let fixed =
            KINDS.map(|kind| [false, true].map(|second| (kind, second, "the other".into())));
        let drawn = (
            prop::sample::select(KINDS.to_vec()),
            any::<bool>(),
            "[a-z]{8,40}",
        );
        let result = fixed_then_random(fixed.concat(), 32, drawn, |(kind, second, text)| {
            let (_dir, root) = vault(&folder);
            let other = root.join("other.org");
            std::fs::write(&other, &text).unwrap();
            let port = folder.open(&root);
            let rt = rt();
            let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
            let path = port.slot_path(&slot);
            let at = match second {
                true => PathBuf::from(format!("{}.going", path.display())),
                false => path.clone(),
            };
            match kind {
                AtSlot::File => std::fs::write(&at, &text).unwrap(),
                AtSlot::Link => std::os::unix::fs::symlink(&other, &at).unwrap(),
                AtSlot::LinkToNothing => {
                    std::os::unix::fs::symlink(root.join("nothing"), &at).unwrap()
                }
                AtSlot::Folder => std::fs::create_dir(&at).unwrap(),
                AtSlot::Pipe => make_pipe(&at),
            }
            let entry = std::fs::symlink_metadata(&at).unwrap().ino();
            let read = rt.block_on(port.read_slot(&slot));
            let looked = rt.block_on(port.look_at_slot(&slot));
            let decided = (shown(&other).stamp, TextHash::of(&text));
            let removed = rt.block_on(port.remove_slot(&slot, &decided, WithoutAnswer::Stays));
            if kind == AtSlot::File {
                prop_assert!(is_text(&read, &shown(&path)), "{read:?}");
                prop_assert_eq!(looked, SlotSeen::Stamp(shown(&path).stamp));
                prop_assert!(matches!(removed, SlotEnd::Changed(_)), "{removed:?}");
            } else {
                let answers = format!("{read:?} {looked:?} {removed:?}");
                prop_assert!(!answers.contains(&text), "{answers}");
                let (DiskSeen::Unreadable(read), SlotSeen::Unreadable(looked)) = (read, looked)
                else {
                    return Err(TestCaseError::fail(answers));
                };
                prop_assert_eq!(read, looked);
                prop_assert!(matches!(removed, SlotEnd::Failed(_)), "{removed:?}");
            }
            prop_assert_eq!(std::fs::symlink_metadata(&path).unwrap().ino(), entry);
            prop_assert_eq!(text_at(&other), Some(text));
            counts.add(format!("{kind:?}, second name {second}"));
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        let must = KINDS.map(|kind| [false, true].map(|s| format!("{kind:?}, second name {s}")));
        let must = must.concat();
        counts.check(
            "a_slot_that_is_no_regular_file_is_refused",
            &must.iter().map(String::as_str).collect::<Vec<_>>(),
        );

        let (_dir, root) = vault(&folder);
        let (page, other) = (root.join("page.org"), root.join("other.org"));
        std::fs::write(&page, "before").unwrap();
        std::fs::write(&other, "the other").unwrap();
        let (slots, target) = (root.join(".holon/slots"), other.clone());
        let port = DiskFiles::with_seams(
            &root,
            ENDINGS,
            Seams {
                at_step: Some(Box::new(move |step| {
                    if step == Step::Synced {
                        let slot = std::fs::read_dir(&slots).unwrap().next().unwrap();
                        let slot = slot.unwrap().path();
                        std::fs::remove_file(&slot).unwrap();
                        std::os::unix::fs::symlink(&target, &slot).unwrap();
                    }
                })),
                ..folder.seams()
            },
        );
        let rt = rt();
        let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
        let change = FileChange::Exchange {
            path: key("page.org"),
            expect: shown(&page),
            text: "new".into(),
        };
        let end = rt.block_on(port.change(&change, &slot));
        assert!(
            matches!(&end, FileEnd::NotKnown(why) if !why.0.contains("the other")),
            "{folder:?}: {end:?}"
        );
        assert_eq!(text_at(&other).as_deref(), Some("the other"));
    }
}

/// Assures: a read gives one whole text that a writer wrote, with the stamp of
/// that file, also while another program writes it in place; `Gone` only when
/// the folder has no such name; a missing folder, or a folder link that leads
/// nowhere, is `FolderNotPresent`; a text that ends in a letter is cut there.
#[test]
fn a_read_is_one_whole_file() {
    for folder in grounds() {
        let counts = Counts::new();
        let result = runner(64).run(&proptest::collection::vec("[a-z]{0,3000}", 1..6), |texts| {
            let (_dir, root) = vault(&folder);
            let page = root.join("page.org");
            std::fs::write(&page, &texts[0]).unwrap();
            let port = folder.open(&root);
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check("a_read_is_one_whole_file", &["text"]);

        let (_dir, root) = vault(&folder);
        let port = folder.open(&root);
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

/// Assures: the listing has the pages that the walk of the `ignore` crate has,
/// whatever rules stand above the vault, at its root and in its folders, and
/// none behind a link to a folder. The filter, which the watcher asks, says the
/// same of a file that is there and of one that went.
#[test]
fn the_listing_skips_what_gitignore_names() {
    const ABOVE: &str = "outer";
    const VAULT: &str = "outer/target/x/vault";
    let counts = Counts::new();
    let rules = || {
        let rule = proptest::sample::select(vec![
            "scratch.org",
            "deep/",
            "*.org",
            "/a.org",
            "sub",
            "**/target/",
            "vault/",
            "target/**",
            "/target/x/vault/sub/",
            "!a.org",
            "!*.org",
            "!sub/",
            "!deep/a.org",
        ]);
        proptest::collection::vec(rule, 0..4)
    };
    // The folder of the rules, below the folder of the test.
    let places = || {
        proptest::sample::select(vec![
            (ABOVE, ".gitignore"),
            (VAULT, ".gitignore"),
            (VAULT, ".ignore"),
            (VAULT, ".git/info/exclude"),
            ("outer/target/x/vault/sub", ".gitignore"),
            ("outer/target/x/vault/sub", ".ignore"),
            ("outer/target/x/vault/sub/deep", ".gitignore"),
        ])
    };
    let repositories =
        proptest::sample::subsequence(vec![ABOVE, VAULT, "outer/target/x/vault/sub"], 0..=3);
    let folders = prop_oneof![Just(""), Just("sub"), Just("sub/deep")];
    let names = prop_oneof![Just("a.org"), Just("scratch.org")];
    let every_file = || {
        ["", "sub", "sub/deep"]
            .into_iter()
            .flat_map(|dir| ["a.org", "scratch.org"].map(|name| (dir, name)))
            .collect::<BTreeSet<_>>()
    };
    let fixed = [
        (vec![VAULT], vec![((VAULT, ".gitignore"), vec!["deep/"])]),
        (
            vec![VAULT],
            vec![(
                ("outer/target/x/vault/sub", ".gitignore"),
                vec!["scratch.org"],
            )],
        ),
        // A folder above the vault is ignored.
        (
            vec![ABOVE],
            vec![((ABOVE, ".gitignore"), vec!["**/target/"])],
        ),
        // A folder takes back what the root ignores.
        (
            vec![VAULT],
            vec![
                ((VAULT, ".gitignore"), vec!["*.org"]),
                (("outer/target/x/vault/sub", ".gitignore"), vec!["!a.org"]),
            ],
        ),
    ]
    .map(|(repositories, rules)| (every_file(), repositories, BTreeMap::from_iter(rules)));
    let result = fixed_then_random(
        fixed,
        256,
        (
            proptest::collection::btree_set((folders, names), 1..6),
            repositories,
            proptest::collection::btree_map(places(), rules(), 0..5),
        ),
        |(files, repositories, rules)| {
            let dir = tempfile::tempdir().unwrap();
            let above = dir.path().canonicalize().unwrap();
            let root = above.join(VAULT);
            for made in [".holon", "sub/deep"] {
                std::fs::create_dir_all(root.join(made)).unwrap();
            }
            for repository in repositories {
                std::fs::create_dir_all(above.join(repository).join(".git/info")).unwrap();
            }
            for (dir, name) in &files {
                std::fs::write(root.join(dir).join(name), "x").unwrap();
            }
            std::os::unix::fs::symlink(root.join("sub"), root.join("link")).unwrap();
            for ((dir, name), rules) in rules {
                let file = above.join(dir).join(name);
                if file.parent().unwrap().is_dir() {
                    std::fs::write(file, rules.join("\n")).unwrap();
                }
            }
            let rt = rt();
            let scanned: BTreeSet<String> = rt
                .block_on(RealFileSystem.scan_directory(&root))
                .unwrap()
                .files
                .iter()
                .map(|p| p.strip_prefix(&root).unwrap().display().to_string())
                .collect();
            let listed: BTreeSet<String> = rt
                .block_on(DiskFiles::open(&root, ENDINGS).list(&Scope::Vault, None))
                .unwrap()
                .files
                .iter()
                .map(|f| f.file.as_str().to_string())
                .collect();
            if scanned.len() < files.len() {
                counts.add("a page that gitignore names");
            }
            if !scanned.is_empty() {
                counts.add("a page beside it");
            }
            prop_assert_eq!(&listed, &scanned);
            let filter = VaultFilter::for_root(&root);
            for went in [false, true] {
                let heard: BTreeSet<String> = files
                    .iter()
                    .map(|(dir, name)| root.join(dir).join(name))
                    .filter(|file| filter.admits(file))
                    .map(|p| p.strip_prefix(&root).unwrap().display().to_string())
                    .collect();
                prop_assert_eq!(&heard, &scanned, "the files went: {}", went);
                if !went {
                    for (dir, name) in &files {
                        std::fs::remove_file(root.join(dir).join(name)).unwrap();
                    }
                }
            }
            Ok(())
        },
    );
    result.unwrap();
    counts.check(
        "the_listing_skips_what_gitignore_names",
        &["a page that gitignore names", "a page beside it"],
    );
}

/// Assures: the listing has each vault file with its kind and stamp, and no
/// file below a dot folder, `.holon/` and `.holon-slots/` too; `still`
/// holds for folders that nobody changed. A folder that cannot be read is named
/// once in `unreadable`, the walk goes on with the folders before and after it,
/// and no file in or below it is read as `Gone`. A folder that can be listed
/// but not entered (mode 444) is named when an entry in it cannot be looked at;
/// then nothing in or below it is listed.
/// A link into such a folder and a link to itself are listed with their own
/// stamp, and their read is `Unreadable`. A folder that goes during the walk is
/// not there, and no error. A file that no format handles is in no listing.
/// One page that cannot be read (mode 000) stops only itself: the listing is a
/// proof all the same, has the text of each other page, and names no folder.
#[test]
fn the_listing_has_each_vault_file_and_no_dot_folder() {
    for folder in grounds() {
        let counts = Counts::new();
        let names = prop_oneof![
            Just("a.org"),
            Just("b.md"),
            Just("a.conflict-20261222T120000Z-000.org"),
            Just("a.sync-conflict-20261222-120000-ABC.org"),
            Just(".c.org.icloud"),
            Just(".hidden.org"),
            Just("B.ORG"),
            Just("p.png"),
            Just("org"),
            Just(".p.png.icloud"),
            Just(SHUT),
        ];
        let no_page = |name: &str| ["p.png", "org", ".p.png.icloud"].contains(&name);
        let folders = prop_oneof![
            Just(""),
            Just("sub"),
            Just(".holon-slots"),
            Just("sub/.holon-slots"),
            Just(".holon/slots"),
            Just(".holon/kept/sub"),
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
                ("", "p.png"),
                ("", SHUT),
                (".holon-slots", "a.org"),
                (".holon/kept/sub", "a.org"),
                (".holon/kept/sub", ".c.org.icloud"),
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
                proptest::collection::btree_set((folders, names), 1..12),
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
                    let at = root.join(dir).join(name);
                    std::fs::write(&at, "x").unwrap();
                    if *name == SHUT {
                        set_old(&at);
                        set_mode(&at, 0o000);
                    }
                    let rel = |n: &str| {
                        if dir.is_empty() {
                            n.to_string()
                        } else {
                            format!("{dir}/{n}")
                        }
                    };
                    if dir.starts_with(".holon/kept") {
                        if !no_page(name) {
                            let name = if *name == ".c.org.icloud" {
                                "c.org"
                            } else {
                                *name
                            };
                            expected.insert(rel(name), ListedKind::KeptCopy);
                            counts.add("in the folder of the kept copies");
                        }
                        continue;
                    }
                    if dir.split('/').any(|p| p.starts_with('.')) {
                        counts.add("in a dot folder");
                        continue;
                    }
                    let kind = match *name {
                        ".hidden.org" => {
                            counts.add("dot file");
                            continue;
                        }
                        n if no_page(n) => {
                            counts.add("a file of no format");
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
                set_all_old(&root);
                let below = |file: &str, dir: &str| file.starts_with(&format!("{dir}/"));
                // Mode 000: the folder cannot be listed. Mode 444: it can be
                // listed, but no entry in it can be looked at; it is named when
                // it holds an entry that the listing looks at, else each folder
                // in it is.
                let mut must_name = BTreeSet::new();
                if let Some(locked) = locked.filter(|l| !l.starts_with('.')) {
                    if mode == 0o000 {
                        must_name.insert(locked.to_string());
                    } else {
                        let is_looked_at = files.iter().any(|(dir, name)| {
                            *dir == locked && *name != ".hidden.org" && !no_page(name)
                        });
                        if is_looked_at {
                            must_name.insert(locked.to_string());
                        } else {
                            let in_it = files.iter().map(|(dir, _)| *dir);
                            must_name.extend(
                                in_it
                                    .filter(|d| below(d, locked) && !d.contains("/."))
                                    .map(str::to_string),
                            );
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
                    ENDINGS,
                    Seams {
                        in_listing: Some({
                            let walked = walked.clone();
                            Box::new(move |dir: &Path| {
                                walked.lock().unwrap().push(dir.to_path_buf())
                            })
                        }),
                        ..folder.seams()
                    },
                );
                let rt = rt();
                let listing = rt
                    .block_on(port.list(&Scope::Vault, None))
                    .map_err(|e| TestCaseError::fail(format!("the listing stopped: {e}")))?;
                let mut walked = walked.lock().unwrap().clone();
                let mut once = BTreeSet::new();
                walked.retain(|dir| once.insert(dir.clone()));
                let pages = || (listing.files.iter()).filter(|l| l.kind == ListedKind::Page);
                // The core knows no text, or each one, or that each read hangs.
                for (known, reads) in [
                    (Known::new(), true),
                    (
                        pages().map(|l| (l.file.clone(), Some(l.stamp))).collect(),
                        false,
                    ),
                    (pages().map(|l| (l.file.clone(), None)).collect(), false),
                ] {
                    let full = rt.block_on(port.list(&Scope::Vault, Some(known))).unwrap();
                    prop_assert!(full.still, "nobody changed a file: {full:?}");
                    prop_assert_eq!(&full.files, &listing.files);
                    prop_assert_eq!(&full.unreadable, &listing.unreadable);
                    let read: Vec<_> = full.texts.keys().collect();
                    let must: Vec<_> = pages().map(|l| &l.file).filter(|_| reads).collect();
                    prop_assert_eq!(read, must);
                    for (file, seen) in &full.texts {
                        let name = file.as_str();
                        if name.ends_with(SHUT) {
                            prop_assert!(
                                matches!(seen, DiskSeen::Unreadable(r) if r.0.contains(name)),
                                "{seen:?}"
                            );
                            counts.add("a page that cannot be read");
                        } else if !links.iter().any(|l| l == name) {
                            prop_assert!(
                                matches!(seen, DiskSeen::Text(s) if &*s.text == "x"),
                                "{name}: {seen:?}"
                            );
                            counts.add("a page read by the listing");
                        }
                    }
                }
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check(
            "the_listing_has_each_vault_file_and_no_dot_folder",
            &[
                "in a dot folder",
                "in the folder of the kept copies",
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
                "a file of no format",
                "a page that cannot be read",
                "a page read by the listing",
            ],
        );
        let (_dir, root) = vault(&folder);
        drop(_dir);
        let gone = rt().block_on(folder.open(&root).list(&Scope::Vault, None));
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
            ENDINGS,
            Seams {
                in_listing: Some(Box::new(move |dir: &Path| {
                    if dir == goes {
                        std::fs::remove_dir(dir).unwrap();
                    }
                })),
                ..folder.seams()
            },
        );
        let listing = rt()
            .block_on(port.list(&Scope::Vault, None))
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

/// A page with mode 000.
const SHUT: &str = "shut.org";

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

/// Assures: a listing of names during which a folder changed is not `still`: a
/// rename in one folder, and a move from a folder listed later into one listed
/// earlier, which no line of the listing shows. A listing that also reads looks
/// again, and can be `still` then. The oracle: a `still`
/// listing has each file that is in the listed folders after it. Counts the
/// cases in which the time of the folder did not show the rename in the
/// middle, so that only the step of the clock tells it.
#[test]
fn a_listing_during_a_rename_is_not_still() {
    for folder in grounds() {
        let counts = Arc::new(Counts::new());
        let renames = prop_oneof![
            any::<bool>().prop_map(|deep| Rename::InOneFolder { deep }),
            any::<bool>().prop_map(|scope_folders| Rename::Across { scope_folders }),
        ];
        let result = runner(256).run(&(renames, any::<bool>()), |(rename, reads)| {
            let (_dir, root) = vault(&folder);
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
                        if at == in_middle && seen.lock().unwrap().is_empty() {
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
                    set_all_old(&root);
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
                        std::thread::sleep(CLOCK_WAIT);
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
                    set_all_old(&root);
                    let top = root.clone();
                    let hook = move |at: &Path| {
                        if at == top.join("c") && top.join("b/p.org").exists() {
                            std::fs::rename(top.join("b/p.org"), top.join("a/p.org")).unwrap();
                            std::thread::sleep(CLOCK_WAIT);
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
                ENDINGS,
                Seams {
                    in_listing: Some(hook),
                    ..folder.seams()
                },
            );
            let listing = rt()
                .block_on(port.list(&scope, reads.then(Known::new)))
                .unwrap();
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
            prop_assert!(!listing.still || reads, "a folder changed in the listing");
            if listing.still {
                counts.add("still after another look");
            }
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check(
            "a_listing_during_a_rename_is_not_still",
            &[
                "across, scope folders false",
                "across, scope folders true",
                "still after another look",
            ],
        );
    }
}

fn set_old(path: &Path) {
    std::fs::File::open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
        .unwrap();
}

/// Sets the time of each folder and file from `root` on far back, so that each
/// is older than one step of the clock. A file that cannot be opened stays.
fn set_all_old(root: &Path) {
    for dir in walk_dirs(root) {
        for entry in std::fs::read_dir(&dir).unwrap().map(Result::unwrap) {
            if entry.file_type().unwrap().is_file() && entry.file_name() != SHUT {
                set_old(&entry.path());
            }
        }
        set_old(&dir);
    }
}

fn modified(path: &Path) -> std::time::SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

/// Assures: after a text that is not young, a save of the same length gets
/// another stamp, so equal stamps are equal texts. A text gets old by itself,
/// and one whose time the clock of the disk has not reached is young.
#[test]
fn a_save_after_a_text_that_is_not_young_has_another_stamp() {
    for folder in grounds() {
        let counts = Counts::new();
        let drawn = (0..12_000u64, any::<bool>());
        let result = runner(128).run(&drawn, |(wait_us, ahead)| {
            let (_dir, root) = vault(&folder);
            let page = root.join("page.org");
            let port = folder.open(&root);
            let read = || match rt().block_on(port.read(&key("page.org"))) {
                DiskSeen::Text(shown) => shown,
                other => panic!("{other:?}"),
            };
            std::fs::write(&page, "one").unwrap();
            if ahead {
                let hour = std::time::Duration::from_secs(3600);
                let file = std::fs::File::options().write(true).open(&page).unwrap();
                file.set_modified(std::time::SystemTime::now() + hour)
                    .unwrap();
                prop_assert!(read().young);
                counts.add("ahead of the clock");
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_micros(wait_us));
            let one = read();
            std::fs::write(&page, "two").unwrap();
            let two = shown(&page);
            prop_assert!(one.young || one.stamp != two.stamp, "{one:?} {two:?}");
            counts.add(if one.young { "young" } else { "old" });
            // A disk that stood still at the clock look has a longer step.
            let mut waits = (0..400).map(|_| std::thread::sleep(CLOCK_WAIT));
            prop_assert!(waits.any(|()| !read().young), "it gets old");
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check(
            "a_save_after_a_text_that_is_not_young_has_another_stamp",
            &["ahead of the clock", "old"],
        );
    }
}

/// What stands in the place of a folder that a kept copy needs.
#[derive(Clone, Copy, Debug, PartialEq)]
enum InTheWay {
    /// To a folder outside the vault, with a file in it.
    Link,
    File,
    /// The folder itself, but nobody can write into it.
    ReadOnly,
}

/// The part number `depth` of `parts` (each below the one before) is in the way
/// while `during` runs. Then all is as before.
fn in_the_way<T>(way: InTheWay, parts: &[PathBuf], depth: usize, during: impl FnOnce() -> T) -> T {
    let part = &parts[depth];
    let away = tempfile::tempdir().unwrap();
    let theirs = away.path().join("theirs");
    std::fs::create_dir(&theirs).unwrap();
    std::fs::write(theirs.join("a.txt"), "not ours").unwrap();
    let above = part.parent().unwrap();
    if !above.exists() {
        return during();
    }
    if way == InTheWay::ReadOnly {
        if !part.exists() {
            return during();
        }
        set_mode(part, 0o555);
        let _unlock = Unlock(part.clone());
        return during();
    }
    let aside = above.join("aside");
    let was_there = part.exists();
    if was_there {
        std::fs::rename(part, &aside).unwrap();
    }
    match way {
        InTheWay::Link => std::os::unix::fs::symlink(&theirs, part).unwrap(),
        _ => std::fs::write(part, "in the way").unwrap(),
    }
    let done = during();
    assert_eq!(
        texts(&theirs),
        BTreeMap::from([("a.txt".to_string(), "not ours".to_string())]),
        "written through the link"
    );
    if way == InTheWay::File {
        assert_eq!(text_at(part).as_deref(), Some("in the way"));
    }
    std::fs::remove_file(part).unwrap();
    if was_there {
        std::fs::rename(&aside, part).unwrap();
    }
    done
}

/// Assures: a kept copy is on the disk with its text; the same text for the
/// same page makes no second copy; a page without a file gets one too. With a
/// link, a file or a read-only folder in the way the copy fails with the path,
/// nothing is written elsewhere, and after the repair the copy is kept.
#[test]
fn a_copy_is_kept_once() {
    for folder in grounds() {
        let counts = Counts::new();
        let twice = || vec!["a".to_string(); 2];
        let ways = [InTheWay::Link, InTheWay::File, InTheWay::ReadOnly];
        let mut fixed = vec![(twice(), true, None), (twice(), false, None)];
        for way in ways {
            for depth in 0..3 {
                let texts = ["a", "b"].map(str::to_string).to_vec();
                // `.holon` that is read-only stops only the first copy.
                let when = usize::from(way != InTheWay::ReadOnly || depth > 0);
                fixed.push((texts, depth % 2 == 0, Some((way, depth, when))));
            }
        }
        let way = (
            proptest::sample::select(ways.to_vec()),
            0..3usize,
            0..6usize,
        );
        let result = fixed_then_random(
            fixed,
            64,
            (
                proptest::collection::vec("[a-c]{1,3}", 1..6),
                any::<bool>(),
                proptest::option::of(way),
            ),
            |(texts, beside, way)| {
                let (_dir, root) = vault(&folder);
                let port = folder.open(&root);
                let page = holon_api::EntityUri::parse("block:p1").unwrap();
                let mut kept: BTreeMap<String, FileKey> = BTreeMap::new();
                for (n, text) in texts.iter().enumerate() {
                    let copy = KeptCopy {
                        why: None,
                        beside: beside.then(|| key("sub/page.org")),
                        page: page.clone(),
                        text: text.clone().into(),
                        lost: Vec::new(),
                    };
                    let keep =
                        || rt().block_on(port.keep(&copy, WallTime(1_766_400_000_000 + n as i64)));
                    if let Some((way, depth, _)) = way.filter(|(.., when)| when % texts.len() == n)
                    {
                        let below = if beside { "sub" } else { "pages" };
                        let parts = [".holon", ".holon/kept", &format!(".holon/kept/{below}")]
                            .map(|part| root.join(part));
                        let next = parts.get(depth + 1);
                        // A folder in the way needs its parent, a read-only one
                        // itself.
                        let is_in_the_way = match way {
                            InTheWay::ReadOnly => {
                                parts[depth].exists()
                                    && next.map_or(!kept.contains_key(text), |next| !next.exists())
                            }
                            _ => parts[depth].parent().unwrap().exists(),
                        };
                        let end = in_the_way(way, &parts, depth, keep);
                        if is_in_the_way {
                            let Err(Reason(why)) = end else {
                                return Err(TestCaseError::fail(format!("{way:?}: {end:?}")));
                            };
                            let named = parts[0].display().to_string();
                            prop_assert!(why.contains(&named), "{way:?}: {why}");
                            counts.add(format!("{way:?} at part {depth}"));
                        } else {
                            prop_assert!(end.is_ok(), "{way:?}: {end:?}");
                        }
                    }
                    let at = keep().unwrap();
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check(
            "a_copy_is_kept_once",
            &[
                "same text",
                "beside a file",
                "no file",
                "Link at part 0",
                "Link at part 1",
                "Link at part 2",
                "File at part 0",
                "File at part 1",
                "File at part 2",
                "ReadOnly at part 0",
                "ReadOnly at part 2",
            ],
        );
    }
}

/// What has the name of a kept copy.
#[derive(Clone, Copy, Debug, PartialEq)]
enum AtCopy {
    File,
    Link,
    Pipe,
    /// Of the other file.
    SecondName,
}

/// Assures: only a regular file with one name is taken as the copy that is
/// there already. Beside anything else a new copy is written, once; the entry
/// and the other file stay, and a later save of the other file changes no copy.
#[test]
fn a_kept_copy_is_a_regular_file_with_one_name() {
    use std::os::unix::fs::MetadataExt;
    const KINDS: [AtCopy; 4] = [AtCopy::File, AtCopy::Link, AtCopy::Pipe, AtCopy::SecondName];
    let now = WallTime(1_766_400_000_000);
    for folder in grounds() {
        let counts = Counts::new();
        let fixed = KINDS.map(|kind| (kind, "same".to_string()));
        let drawn = (prop::sample::select(KINDS.to_vec()), "[a-z]{1,40}");
        let result = fixed_then_random(fixed, 32, drawn, |(kind, text)| {
            let (_dir, root) = vault(&folder);
            let other = root.join("other.org");
            std::fs::write(&other, &text).unwrap();
            let copies = root.join(".holon/kept/sub");
            std::fs::create_dir_all(&copies).unwrap();
            let at = holon_core::conflict_copy::path_for(&copies.join("page.org"), now.0, 0);
            match kind {
                AtCopy::File => std::fs::write(&at, &text).unwrap(),
                AtCopy::Link => std::os::unix::fs::symlink(&other, &at).unwrap(),
                AtCopy::Pipe => make_pipe(&at),
                AtCopy::SecondName => std::fs::hard_link(&other, &at).unwrap(),
            }
            let entry = std::fs::symlink_metadata(&at).unwrap().ino();
            let port = folder.open(&root);
            let copy = KeptCopy {
                why: None,
                beside: Some(key("sub/page.org")),
                page: holon_api::EntityUri::parse("block:p1").unwrap(),
                text: text.clone().into(),
                lost: Vec::new(),
            };
            let keep = || {
                rt().block_on(port.keep(&copy, now))
                    .map_err(|Reason(why)| TestCaseError::fail(why))
            };
            let kept = keep()?;
            let path = root.join(kept.as_str());
            prop_assert_eq!(path == at, kind == AtCopy::File, "kept at {:?}", kept);
            let meta = std::fs::symlink_metadata(&path).unwrap();
            prop_assert!(meta.is_file() && meta.nlink() == 1, "{meta:?}");
            prop_assert_eq!(std::fs::symlink_metadata(&at).unwrap().ino(), entry);
            prop_assert_eq!(text_at(&other), Some(text.clone()));
            std::fs::write(&other, THEIRS).unwrap();
            prop_assert_eq!(text_at(&path), Some(text));
            prop_assert_eq!(keep()?, kept, "a second copy of the same text");
            counts.add(format!("{kind:?}"));
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check(
            "a_kept_copy_is_a_regular_file_with_one_name",
            &["File", "Link", "Pipe", "SecondName"],
        );
    }
}

/// Assures, on this disk: what a name in another case, a name in NFD and a
/// link inside the vault do. Another spelling than the one that the listing
/// shows is `Gone`, also on a disk that does not tell them apart (APFS); an
/// exchange through a link replaces the link and leaves its target.
#[test]
fn names_and_links() {
    for folder in grounds() {
        let (_dir, root) = vault(&folder);
        let port = folder.open(&root);
        let rt = rt();
        std::fs::write(root.join("notes.org"), "lower").unwrap();
        let folds_case = root.join("NOTES.org").exists();
        let other_case = rt.block_on(port.read(&key("NOTES.org")));
        assert!(matches!(other_case, DiskSeen::Gone(_)), "{other_case:?}");
        let nfd = "Cafe\u{301}.org";
        std::fs::write(root.join(nfd), "nfd").unwrap();
        let by_nfc = rt.block_on(port.read(&key("Caf\u{e9}.org")));
        let listing = rt.block_on(port.list(&Scope::Vault, None)).unwrap();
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
        assert_eq!(
            matches!(by_nfc, DiskSeen::Text(_)),
            names.contains("Caf\u{e9}.org"),
            "{by_nfc:?}"
        );
        let slot = rt.block_on(port.free_slot(&key("NOTES.org"))).unwrap();
        let end = rt.block_on(port.change(
            &FileChange::Exchange {
                path: key("NOTES.org"),
                expect: shown(&root.join("notes.org")),
                text: "upper".into(),
            },
            &slot,
        ));
        let after = rt.block_on(port.list(&Scope::Vault, None)).unwrap();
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
            let listed: BTreeSet<_> = (after.files.iter())
                .map(|l| l.file.as_str().to_string())
                .collect();
            assert_eq!(listed, names, "the page keeps the spelling of its name");
        }

        std::fs::write(root.join("target.org"), "target").unwrap();
        std::os::unix::fs::symlink(root.join("target.org"), root.join("link.org")).unwrap();
        let through = rt.block_on(port.read(&key("link.org")));
        assert!(
            matches!(&through, DiskSeen::Text(s) if &*s.text == "target"),
            "{through:?}"
        );
        let listed = |name: &str| {
            rt.block_on(port.list(&Scope::Vault, None))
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
    let port = DiskFiles::open(&root, ENDINGS);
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
    let listing = rt.block_on(port.list(&Scope::Vault, None)).unwrap();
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
    for folder in grounds() {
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
            let dir = tempfile::tempdir_in(&*folder).unwrap();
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
            let port = folder.open(&root);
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
                    prop_assert!(is_text(&read, held), "{read:?}");
                } else {
                    prop_assert!(
                        matches!(seen, SlotSeen::Unreadable(_)),
                        "{slot:?}: {seen:?}"
                    );
                    prop_assert_eq!(&read, &DiskSeen::FolderNotPresent);
                }
                let decided = (held.stamp, TextHash::of(&held.text));
                let end = rt.block_on(port.remove_slot(slot, &decided, WithoutAnswer::Stays));
                if state == Vault::Marked {
                    prop_assert_eq!(&end, &SlotEnd::Removed);
                    let again = rt.block_on(port.remove_slot(slot, &decided, WithoutAnswer::Stays));
                    prop_assert_eq!(&again, &SlotEnd::Removed, "nothing is there");
                } else {
                    prop_assert!(matches!(end, SlotEnd::Failed(_)), "{slot:?}: {end:?}");
                }
            }
            let there = rt.block_on(port.read(&key("there.org")));
            let missing = rt.block_on(port.read(&key("missing.org")));
            let below = rt.block_on(port.read(&key("sub/missing.org")));
            let listing = rt.block_on(port.list(&Scope::Vault, None));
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
                    why: None,
                    beside: Some(key("there.org")),
                    page: holon_api::EntityUri::parse("block:p1").unwrap(),
                    text: "kept".into(),
                    lost: Vec::new(),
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
                    prop_assert!(is_text(&read, held), "{slot:?}: {read:?}");
                }
            }
            counts.add(format!("{state:?}"));
            drop(dir);
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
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
    for folder in grounds() {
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
            let dir = tempfile::tempdir_in(&*folder).unwrap();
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
                ENDINGS,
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
                    ..folder.seams()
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
                let end = rt().block_on(port.remove_slot(
                    &SlotName(name.into()),
                    &decided,
                    WithoutAnswer::Stays,
                ));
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
    for folder in grounds() {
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
                let seen = rt().block_on(folder.open(&root).read(&key(&file)));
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check(
            "a_missing_folder_makes_its_files_gone",
            &["own folder there", "a folder missing"],
        );
    }
}

/// Assures: a move that gives an error and was done all the same (a network
/// disk) loses no text and says `NotKnown`; one that was not done leaves the
/// page as it was and no slot behind. A [`FileChange::Move`] that was not done
/// leaves the pages below it at their place too.
#[test]
fn a_move_with_an_error_loses_no_text() {
    for folder in grounds() {
        let counts = Counts::new();
        let errnos = prop_oneof![
            Just(libc::EIO),
            Just(libc::EEXIST),
            Just(libc::ENOENT),
            Just(libc::EINVAL)
        ];
        let result = runner(128).run(
            &("[a-z]{1,12}", 0..4u8, any::<bool>(), errnos),
            |(before, kind, done, errno)| {
                // Without the exchange a new page needs no rename.
                prop_assume!(kind != 0 || folder.exchanges);
                let (_dir, root) = vault(&folder);
                let page = root.join("page.org");
                if kind != 0 {
                    std::fs::write(&page, &before).unwrap();
                }
                if kind == 3 {
                    std::fs::create_dir(root.join("page")).unwrap();
                    std::fs::write(root.join("page/below.org"), "below").unwrap();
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
                    2 => FileChange::Remove {
                        path: key("page.org"),
                        expect: shown(&page),
                    },
                    _ => FileChange::Move {
                        path: key("page.org"),
                        expect: shown(&page),
                        to: key("other.org"),
                    },
                };
                let port = DiskFiles::with_seams(
                    &root,
                    ENDINGS,
                    Seams {
                        move_error: Some((done, errno)),
                        ..folder.seams()
                    },
                );
                let rt = rt();
                let slot = rt.block_on(port.free_slot(&key("page.org"))).unwrap();
                let end = rt.block_on(port.change(&change, &slot));
                let (there, in_slot) = (text_at(&page), text_at(&port.slot_path(&slot)));
                if kind == 3 && !folder.exchanges {
                    prop_assert!(matches!(end, FileEnd::NotKnown(_)), "{end:?}");
                    let mut expected = BTreeMap::from([
                        ("other.org".to_string(), before.clone()),
                        ("other/below.org".to_string(), "below".to_string()),
                    ]);
                    if !done {
                        expected.insert("page.org".to_string(), before.clone());
                    }
                    prop_assert_eq!(texts(&root), expected);
                    prop_assert_eq!(in_slot, done.then_some(before));
                    counts.add(format!("kind {kind} done {done}"));
                    return Ok(());
                }
                if kind == 3 {
                    let name = if done { "other" } else { "page" };
                    let expected = BTreeMap::from([
                        (format!("{name}.org"), before.clone()),
                        (format!("{name}/below.org"), "below".to_string()),
                    ]);
                    prop_assert_eq!(texts(&root), expected);
                }
                let before = Some(before);
                if done {
                    prop_assert!(matches!(end, FileEnd::NotKnown(_)), "{end:?}");
                    let expected = match kind {
                        0 => (Some(holon.to_string()), None),
                        1 if !folder.exchanges => (None, before),
                        1 => (Some(holon.to_string()), before),
                        2 => (None, before),
                        _ => (None, None),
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        let must: Vec<String> = (u8::from(!folder.exchanges)..4)
            .flat_map(|k| [false, true].map(|d| format!("kind {k} done {d}")))
            .collect();
        counts.check(
            "a_move_with_an_error_loses_no_text",
            &must.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Free,
    /// Another page has the name.
    Taken,
    /// The name stands for a page that is not on this disk now.
    Placeholder,
    /// Only the folder of its name is there, with another page in it.
    FolderTaken,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PageAt {
    There,
    Missing,
    Link,
}

/// Assures: a page gets another name with its text, and the pages in the folder
/// of its own name go with it, also into folders that are not there yet and to
/// another spelling of its name. Never over another page and never into the
/// folder of another one. A change that is not done leaves each file as it was.
#[test]
fn a_page_gets_another_name_with_the_pages_below() {
    const NAMES: [&str; 3] = ["Bar", "new/deep/Bar", "foo"];
    const TARGETS: [Target; 4] = [
        Target::Free,
        Target::Taken,
        Target::Placeholder,
        Target::FolderTaken,
    ];
    for folder in grounds() {
        let counts = Counts::new();
        let cases: Vec<_> = (NAMES.into_iter())
            .flat_map(|name| TARGETS.map(|target| (name, target)))
            .flat_map(|(name, target)| {
                [PageAt::There, PageAt::Missing, PageAt::Link].map(|from| (name, target, from))
            })
            // On a disk that folds names these would be the page itself.
            .filter(|(name, target, _)| *name != "foo" || *target == Target::Free)
            .collect();
        let fixed: Vec<_> = (cases.iter())
            .flat_map(|case| [(*case, vec![]), (*case, vec!["a.org", "deep/b.org"])])
            .collect();
        let below = prop::sample::subsequence(vec!["a.org", "b.png", "deep/b.org"], 0..=3);
        let drawn = (prop::sample::select(cases), below);
        let result = fixed_then_random(fixed, 32, drawn, |((name, target, from), below)| {
            let (_dir, root) = vault(&folder);
            let write = |path: &str, text: &str| {
                let at = root.join(path);
                std::fs::create_dir_all(at.parent().unwrap()).unwrap();
                std::fs::write(at, text).unwrap();
            };
            for page in &below {
                write(&format!("Foo/{page}"), page);
            }
            let page = root.join("Foo.org");
            match from {
                PageAt::There => write("Foo.org", "the page"),
                PageAt::Missing => {}
                PageAt::Link => {
                    write("target.org", "behind the link");
                    std::os::unix::fs::symlink(root.join("target.org"), &page).unwrap();
                }
            }
            let to = format!("{name}.org");
            match target {
                Target::Free => {}
                Target::Taken => write(&to, "theirs"),
                Target::Placeholder => {
                    let (dir, own) = name.rsplit_once('/').unwrap_or(("", name));
                    write(
                        format!("{dir}/.{own}.org.icloud").trim_start_matches('/'),
                        "",
                    );
                }
                Target::FolderTaken => write(&format!("{name}/theirs.org"), "theirs"),
            }
            let before = texts(&root);
            let port = folder.open(&root);
            let rt = rt();
            let slot = rt.block_on(port.free_slot(&key("Foo.org"))).unwrap();
            let change = FileChange::Move {
                path: key("Foo.org"),
                expect: Shown {
                    text: "the page".into(),
                    stamp: Stamp {
                        modified_ns: 0,
                        size: 8,
                        inode: 0,
                    },
                    young: false,
                },
                to: key(&to),
            };
            let end = rt.block_on(port.change(&change, &slot));
            let is_taken = matches!(target, Target::Taken | Target::Placeholder);
            let mut expected = before.clone();
            if from == PageAt::There && !is_taken {
                let FileEnd::Changed {
                    came_off,
                    now: Some(DiskSeen::Text(now)),
                } = &end
                else {
                    return Err(TestCaseError::fail(format!("{end:?}")));
                };
                prop_assert_eq!(&*now.text, "the page");
                prop_assert_eq!(
                    came_off.as_ref().map(|c| c.text.to_string()),
                    text_at(&port.slot_path(&slot))
                );
                // Another spelling of its own name is one step on each disk.
                let is_respelled = name == "foo" && root.join("FOO.org").exists();
                let by_slot = !folder.exchanges && !is_respelled;
                prop_assert_eq!(
                    came_off.as_ref().map(|c| &*c.text),
                    by_slot.then_some("the page")
                );
                expected = (before.into_iter())
                    .map(|(path, text)| match path.strip_prefix("Foo/") {
                        _ if path == "Foo.org" => (to.clone(), text),
                        Some(page) if target != Target::FolderTaken => {
                            (format!("{name}/{page}"), text)
                        }
                        _ => (path, text),
                    })
                    .collect();
                counts.add(format!("{name} {target:?}, below {}", !below.is_empty()));
            } else if from == PageAt::Link && target != Target::Placeholder {
                prop_assert!(
                    matches!(end, FileEnd::NotStarted(Failure::Never(_))),
                    "{end:?}"
                );
                counts.add("a link");
            } else {
                prop_assert_eq!(&end, &FileEnd::NotNew);
                counts.add("not new");
            }
            prop_assert_eq!(texts(&root), expected);
            if !matches!(end, FileEnd::Changed { .. }) {
                prop_assert!(!port.slot_path(&slot).exists());
            }
            Ok(())
        });
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check(
            "a_page_gets_another_name_with_the_pages_below",
            &[
                "Bar Free, below true",
                "new/deep/Bar Free, below true",
                "foo Free, below true",
                "Bar FolderTaken, below true",
                "Bar Free, below false",
                "a link",
                "not new",
            ],
        );
    }
}

/// Assures: a new page in folders that are not there gets them, below a vault
/// that is there.
#[test]
fn a_new_page_gets_its_folders() {
    for folder in grounds() {
        let counts = Counts::new();
        let fixed = [vec![], vec!["a".to_string(), "b".to_string()]];
        let drawn = proptest::collection::vec("[a-c]{1,3}", 0..4);
        let result = fixed_then_random(fixed, 32, drawn, |folders| {
            let (_dir, root) = vault(&folder);
            let file = key(&format!(
                "{}page.org",
                folders.iter().map(|f| format!("{f}/")).collect::<String>()
            ));
            let port = folder.open(&root);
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check(
            "a_new_page_gets_its_folders",
            &["in the vault folder", "new folders"],
        );
    }
}

/// Assures: an error that stays until the user changes something is `Never`
/// (a name that is too long, a read-only folder, a file on the way); a page
/// that went is `NotNew`. Nothing on the disk changes.
#[test]
fn a_lasting_error_is_never() {
    for folder in grounds() {
        let counts = Counts::new();
        let fixed = (0..4u8).map(|case| (case, "old".to_string()));
        let result = fixed_then_random(fixed, 32, (0..4u8, "[a-z]{1,8}"), |(case, before)| {
            let (_dir, root) = vault(&folder);
            let port = folder.open(&root);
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
                        young: false,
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
                3 => prop_assert_eq!(end, FileEnd::NotNew),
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
        result.unwrap_or_else(|e| panic!("{folder:?}: {e}"));
        counts.check("a_lasting_error_is_never", &["case 0", "case 2", "case 3"]);
    }
}

/// Assures: a name that is no text is left out of the listing, and the other
/// files are listed. A disk that refuses such names (APFS) is counted.
#[test]
fn a_name_that_is_no_text_is_left_out() {
    use std::os::unix::ffi::OsStrExt;
    for folder in grounds() {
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
            .block_on(folder.open(&root).list(&Scope::Vault, None))
            .unwrap();
        let names: Vec<_> = listing.files.iter().map(|l| l.file.as_str()).collect();
        assert_eq!(names, ["a.org"]);
        println!(
            "COUNT a_name_that_is_no_text_is_left_out {}: left out",
            folder.display()
        );
    }
}

/// Assures: disk work that cannot begin because the runtime ended says so and
/// waits, without a panic. No property test: the end of the runtime is the only
/// input.
#[test]
fn disk_work_after_the_end_of_the_runtime_warns_and_waits() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let said = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Mutex::new(std::fs::File::create(&log).unwrap()))
        .finish();
    let port = DiskFiles::open(dir.path(), ENDINGS);
    let file = key("page.org");
    let ended = rt();
    let handle = ended.handle().clone();
    drop(ended);
    let _in_runtime = handle.enter();
    let mut read = port.read(&file);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let polled = tracing::subscriber::with_default(said, || read.as_mut().poll(&mut context));
    assert!(polled.is_pending(), "{polled:?}");
    let said = std::fs::read_to_string(&log).unwrap();
    assert!(
        said.contains("the runtime ended before this disk work began"),
        "{said:?}"
    );
}
