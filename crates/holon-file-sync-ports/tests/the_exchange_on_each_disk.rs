//! The atomic exchange of a page file on real disks, with a save of the user at
//! the same time.
//!
//! `HOLON_EXCHANGE_FOLDERS=<folder>=exchanges:<folder>=refuses` names the disks
//! and what each one must do. Without it the temp folder of the host must
//! exchange.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::RealFileSystem;
use holon_filesystem::fs_port::SlotBefore;
use holon_filesystem::fs_port::swap_temp_path;
use proptest::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Disk {
    Exchanges,
    Refuses,
}

/// What the user does while Holon exchanges the file.
#[derive(Clone, Copy, Debug)]
enum User {
    Nothing,
    SavesByRename,
    Deletes,
}

/// Which of the two acts comes first. `SameTime` leaves it to the disk.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Order {
    UserFirst,
    HolonFirst,
    SameTime,
}

fn folders() -> Vec<(PathBuf, Disk)> {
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

fn names(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let mut names: Vec<_> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        // macOS puts the extended attributes of a file there on a disk without them.
        .filter(|n| !n.starts_with("._"))
        .collect();
    names.sort();
    names
}

/// One exchange beside one act of the user. The ends that are permitted are the
/// two orders of the two acts.
fn round(page: &Path, before: &str, holon: &str, user: User, order: Order) -> &'static str {
    let theirs = page.with_file_name("theirs");
    std::fs::write(&theirs, "saved by the user").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let exchange =
        || rt.block_on(RealFileSystem.write_swapping(page, holon.as_bytes(), SlotBefore::Empty));
    let act = || match user {
        User::Nothing => {}
        User::SavesByRename => std::fs::rename(&theirs, page).unwrap(),
        User::Deletes => std::fs::remove_file(page).unwrap(),
    };
    let out = match order {
        Order::UserFirst => {
            act();
            exchange()
        }
        Order::HolonFirst => {
            let out = exchange();
            act();
            out
        }
        Order::SameTime => {
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    start.wait();
                    act();
                });
                start.wait();
                exchange()
            })
        }
    };
    let out = out.unwrap();
    let there = std::fs::read_to_string(page).ok();
    let slot = std::fs::read_to_string(swap_temp_path(page).unwrap()).ok();
    assert_eq!(out, slot, "the text that came off stays in its slot");
    let end = match (user, out.as_deref(), there.as_deref()) {
        (User::Nothing, Some(o), Some(t)) if o == before && t == holon => "alone",
        (User::SavesByRename, Some("saved by the user"), Some(t)) if t == holon => "user first",
        (User::SavesByRename, Some(o), Some("saved by the user")) if o == before => "Holon first",
        (User::Deletes, None, None) => "deleted first",
        (User::Deletes, Some(o), None) if o == before => "deleted after",
        end => panic!("no order of the two acts gives this end: {end:?}"),
    };
    let of_the_other_order: &[_] = match order {
        Order::UserFirst => &["Holon first", "deleted after"],
        Order::HolonFirst => &["user first", "deleted first"],
        Order::SameTime => &[],
    };
    assert!(!of_the_other_order.contains(&end), "{order:?}: {end}");
    end
}

/// Assures: on a disk that exchanges, no save of the user is lost, whichever of
/// the two comes first; on a disk that cannot, the page keeps its text, nothing
/// stays behind and the error says so.
#[test]
fn the_exchange_loses_no_save_or_refuses() {
    for (folder, disk) in folders() {
        let counts = RefCell::new(BTreeMap::<&str, u32>::new());
        let same_time = RefCell::new(BTreeMap::<&str, u32>::new());
        let count = |end| *counts.borrow_mut().entry(end).or_default() += 1;
        let mut runner = proptest::test_runner::TestRunner::default();
        let users = prop_oneof![
            Just(User::Nothing),
            Just(User::SavesByRename),
            Just(User::Deletes)
        ];
        let orders = prop_oneof![
            Just(Order::UserFirst),
            Just(Order::HolonFirst),
            Just(Order::SameTime)
        ];
        let drawn = (".{0,12}", ".{0,4000}", users, orders);
        let result = runner.run(&drawn, |(before, holon, user, order)| {
            let dir = tempfile::tempdir_in(&folder).unwrap();
            let page = dir.path().join("page.org");
            std::fs::write(&page, &before).unwrap();
            if disk == Disk::Exchanges {
                // A text of the page that is the text of the user would hide
                // the order.
                prop_assume!(before != holon && before != "saved by the user");
                let end = round(&page, &before, &holon, user, order);
                if order == Order::SameTime {
                    *same_time.borrow_mut().entry(end).or_default() += 1;
                } else {
                    count(end);
                }
                return Ok(());
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let end = rt.block_on(RealFileSystem.write_swapping(
                &page,
                holon.as_bytes(),
                SlotBefore::Empty,
            ));
            let error = end.expect_err("this disk has no exchange");
            // InvalidInput is EINVAL: the rename into the slot, which comes
            // first, passes on the refusal of the disk as it is.
            prop_assert!(
                matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
                ),
                "{}",
                error
            );
            prop_assert_eq!(std::fs::read_to_string(&page).unwrap(), before);
            prop_assert_eq!(names(dir.path()), ["page.org"]);
            count("refused");
            Ok(())
        });
        let counts = counts.borrow();
        println!("COUNT {disk:?} {}: {counts:?}", folder.display());
        println!("COUNT at the same time: {:?}", same_time.borrow());
        result.unwrap_or_else(|e| panic!("{disk:?} {}: {e}", folder.display()));
        let must = match disk {
            Disk::Exchanges => vec![
                "alone",
                "user first",
                "Holon first",
                "deleted first",
                "deleted after",
            ],
            Disk::Refuses => vec!["refused"],
        };
        for end in must {
            assert!(
                counts.contains_key(end),
                "never came up on {}: {end}",
                folder.display()
            );
        }
    }
}

/// Assures: a new page file is there with its whole text, or nothing is there
/// and the error says that this disk cannot do it. A file that is there keeps
/// its text. The log names which disks can create in one step.
#[test]
fn a_new_file_is_whole_or_refused() {
    for (folder, disk) in folders() {
        let counts = RefCell::new(BTreeMap::<&str, u32>::new());
        let mut runner = proptest::test_runner::TestRunner::default();
        let there = proptest::option::of(".{0,12}");
        let result = runner.run(&(".{0,4000}", there), |(text, there)| {
            let dir = tempfile::tempdir_in(&folder).unwrap();
            let page = dir.path().join("page.org");
            if let Some(there) = &there {
                std::fs::write(&page, there).unwrap();
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let end = rt.block_on(RealFileSystem.write_new(&page, text.as_bytes()));
            let (name, expected) = match (&end, &there) {
                (Ok(()), None) => ("created", Some(&text)),
                (Err(e), Some(t)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    ("kept", Some(t))
                }
                (Err(e), t) if e.kind() == std::io::ErrorKind::Unsupported => {
                    ("refused", t.as_ref())
                }
                other => panic!("no such end: {other:?}"),
            };
            *counts.borrow_mut().entry(name).or_default() += 1;
            let on_disk = std::fs::read_to_string(&page).ok();
            prop_assert_eq!(on_disk.as_ref(), expected);
            prop_assert_eq!(names(dir.path()).len(), usize::from(expected.is_some()));
            Ok(())
        });
        let counts = counts.borrow();
        println!("CREATE {disk:?} {}: {counts:?}", folder.display());
        result.unwrap_or_else(|e| panic!("{disk:?} {}: {e}", folder.display()));
        assert!(
            disk == Disk::Refuses
                || (counts.contains_key("created") && counts.contains_key("kept")),
            "a disk that exchanges also creates in one step: {}",
            folder.display()
        );
    }
}
