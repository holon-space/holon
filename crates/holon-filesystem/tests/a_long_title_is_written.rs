//! A page is written whenever the file system accepts its own file name: the
//! names of its temp files never decide it, they stay hidden, and Holon still
//! knows its own replacement by them.
//!
//! The judge of a name is a real folder of this host. Linux file systems count
//! bytes and keep every spelling apart; APFS counts UTF-16 units and names one
//! file by all spellings of a name.
//!
//! @pbt kind property
//! @pbt gate nextest (holon-filesystem)
#![cfg(unix)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use holon_filesystem::FileChangeKind;
use holon_filesystem::RawFsSignal;
use holon_filesystem::RenamePairing;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::RealFileSystem;
use holon_filesystem::fs_port::SlotBefore;
use holon_filesystem::fs_port::atomic_temp_path;
use holon_filesystem::fs_port::swap_temp_path;
use holon_filesystem::fs_port::walk_directory;
use holon_filesystem::in_memory::InMemoryFileSystem;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

const LIMIT: usize = 255;

fn units(name: &str) -> usize {
    match cfg!(target_vendor = "apple") {
        true => name.encode_utf16().count(),
        false => name.len(),
    }
}

/// The lengths at which the fate of a temp name changes: both fit, only the
/// exchange name fits, neither fits with its target in full.
const BANDS: [(usize, usize); 3] = [(1, 217), (218, 240), (241, LIMIT)];

const LETTERS: [char; 4] = ['b', '\u{df}', '\u{6f22}', '\u{1f600}'];

/// Letters whose spellings (letter case, normalization) differ in length, and
/// some whose upper case is another file.
const SPELLED: [&str; 14] = [
    "e\u{301}",
    "\u{df}",
    "\u{1e9e}",
    "\u{149}",
    "\u{1f0}",
    "\u{390}",
    "\u{fb01}",
    "\u{fb03}",
    "\u{1fb3}",
    "\u{3c2}",
    "\u{130}",
    "\u{131}",
    "\u{ac01}",
    "\u{2f804}",
];

/// `letters` (at most what fits) inside a name of exactly `len` units, which
/// ends as a page file does when there is room.
fn name_of(len: usize, letters: &[&str]) -> String {
    let end = if len > 4 { ".org" } else { "" };
    let mut body = String::new();
    for letter in letters {
        if units(&body) + units(letter) + units(end) <= len {
            body.push_str(letter);
        }
    }
    let fill = len - units(&body) - units(end);
    format!("{}{body}{end}", "a".repeat(fill))
}

fn any_name() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        4 => proptest::sample::select(LETTERS.to_vec()).prop_map(String::from),
        2 => proptest::sample::select(SPELLED.to_vec()).prop_map(String::from),
        1 => proptest::sample::select(vec![
            ".holon-tmp-".to_string(),
            ".holon-tmp-0-0".to_string(),
            "~".to_string(),
        ]),
    ];
    (
        proptest::sample::select(BANDS.to_vec()).prop_flat_map(|(from, to)| from..=to),
        proptest::collection::vec(piece, 0..260),
    )
        .prop_map(|(len, pieces)| {
            name_of(len, &pieces.iter().map(String::as_str).collect::<Vec<_>>())
        })
}

fn fixed_names() -> Vec<String> {
    let lengths = [1, 5, 217, 218, 230, 240, 241, 250, LIMIT];
    let mut names: Vec<String> = lengths
        .iter()
        .flat_map(|len| {
            LETTERS.map(|letter| {
                let letter = letter.to_string();
                name_of(*len, &vec![letter.as_str(); LIMIT])
            })
        })
        .collect();
    names.extend(lengths.map(|len| name_of(len, &[".holon-tmp-0-0"])));
    names
}

/// Runs `check` on the fixed names and then on random ones, and prints how
/// many names of each band it saw, all and with letters of several bytes.
fn for_each_name(check: impl Fn(&str) -> Result<(), TestCaseError>) {
    let seen = RefCell::new(BTreeMap::<(usize, usize), (usize, usize)>::new());
    let counted = |name: &str| {
        let band = BANDS
            .into_iter()
            .find(|(from, to)| (*from..=*to).contains(&units(name)))
            .unwrap();
        let mut seen = seen.borrow_mut();
        let count = seen.entry(band).or_default();
        count.0 += 1;
        count.1 += usize::from(!name.is_ascii());
        drop(seen);
        check(name)
    };
    for name in fixed_names() {
        counted(&name).unwrap_or_else(|e| panic!("{} units, {name:?}: {e}", units(&name)));
    }
    TestRunner::new(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&any_name(), |name| counted(&name))
    .unwrap_or_else(|e| panic!("{e}"));
    for band in BANDS {
        let (all, several_bytes) = seen.borrow()[&band];
        println!("names of {band:?} units: {all}, with letters of several bytes: {several_bytes}");
        assert!(several_bytes > 0, "no name of {band:?} has such a letter");
    }
}

fn now<T>(work: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(work)
}

fn file_name(path: &Path) -> &str {
    path.file_name().unwrap().to_str().unwrap()
}

#[test]
fn a_temp_name_is_accepted_where_its_target_is() {
    for_each_name(|name| {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join(name);
        std::fs::write(&target, "* page\n")
            .map_err(|e| TestCaseError::fail(format!("no valid case: {e}")))?;
        let slot = swap_temp_path(&target).unwrap();
        let staged = [(); 2].map(|()| atomic_temp_path(&target).unwrap());
        prop_assert_ne!(&staged[0], &staged[1], "a staged name comes twice");
        prop_assert_eq!(&slot, &swap_temp_path(&target).unwrap());
        for temp in [&slot, &staged[0]] {
            prop_assert_eq!(temp.parent(), target.parent());
            prop_assert_ne!(temp, &target);
            prop_assert!(file_name(temp).starts_with('.'), "not hidden: {temp:?}");
            prop_assert!(!file_name(temp).ends_with(".org"), "a page name: {temp:?}");
            let made = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(temp);
            prop_assert!(made.is_ok(), "{temp:?}: {:?}", made.err());
        }
        let pages: &[PathBuf] = match name.starts_with('.') {
            true => &[],
            false => std::slice::from_ref(&target),
        };
        prop_assert_eq!(walk_directory(dir.path()).files, pages);
        Ok(())
    });
}

/// Whether `.{name}{end}` is short enough in every spelling that names the same
/// file on this host.
fn fits(name: &str, end: &str) -> bool {
    let short = |name: &str| units(&format!(".{name}{end}")) <= LIMIT;
    short(name) && (cfg!(not(target_vendor = "apple")) || short(&holon_api::caseless_fold(name)))
}

/// An exchange that an earlier version of Holon left open is found only under
/// the name that version gave it.
#[test]
fn a_temp_name_that_fits_carries_its_target_in_full() {
    let dir = tempfile::tempdir().unwrap();
    for_each_name(|name| {
        let target = dir.path().join(name);
        let full = format!(".{name}.holon-tmp-0-0");
        let slot = swap_temp_path(&target).unwrap();
        prop_assert_eq!(file_name(&slot) == full, fits(name, ".holon-tmp-0-0"));
        // The number has up to 20 digits, so near the limit the draw decides.
        let longest = format!(".holon-tmp-{}-{}", std::process::id(), u64::MAX);
        if fits(name, &longest) {
            let staged = atomic_temp_path(&target).unwrap();
            let start = format!(".{name}.holon-tmp-{}-", std::process::id());
            let number = file_name(&staged).strip_prefix(&start);
            prop_assert!(
                number.is_some_and(|n| n.parse::<u64>().is_ok()),
                "{staged:?}"
            );
        }
        Ok(())
    });
}

/// Two targets share an exchange name exactly when the host names one file by
/// both.
#[test]
fn an_exchange_name_belongs_to_one_file() {
    let check = |a: &str, b: &str| -> Result<bool, TestCaseError> {
        let dir = tempfile::tempdir().unwrap();
        let [a, b] = [a, b].map(|name| dir.path().join(name));
        std::fs::write(&a, "a").unwrap();
        if std::fs::symlink_metadata(&b)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::InvalidFilename)
        {
            return Ok(false);
        }
        let one_file = b.exists();
        let slots = [&a, &b].map(|page| swap_temp_path(page).unwrap());
        std::fs::write(&slots[0], "slot of a")
            .map_err(|e| TestCaseError::fail(format!("the slot of {a:?}: {e}")))?;
        prop_assert_eq!(slots[1].exists(), one_file, "{:?} and {:?}", a, b);
        Ok(true)
    };
    let long = "a".repeat(226);
    for (a, b) in [
        // One start, another end.
        (
            format!("{long}{long}")[..250].to_string() + "1.org",
            format!("{long}{long}")[..250].to_string() + "2.org",
        ),
        (
            format!("{long}{}x.org", "\u{df}".repeat(12)),
            format!("{long}{}y.org", "\u{df}".repeat(12)),
        ),
        // Letter case and normalization, both names too long.
        (
            format!("{long}{}.org", "B".repeat(20)),
            format!("{long}{}.org", "b".repeat(20)),
        ),
        (
            format!("{}{}.org", "a".repeat(239), "\u{e4}\u{e4}"),
            format!("{}{}.org", "a".repeat(239), "a\u{308}a\u{308}"),
        ),
        // Only the decomposed name is too long.
        (
            format!("{long}{}.org", "\u{e4}".repeat(8)),
            format!("{long}{}.org", "a\u{308}".repeat(8)),
        ),
        (
            format!("{long}{}.org", "a\u{308}".repeat(8)),
            format!("{long}{}.org", "\u{e4}".repeat(8)),
        ),
        // The composed upper case is one unit longer, just over the limit.
        (
            format!("{}e\u{301}\u{df}e\u{301}.org", "a".repeat(233)),
            format!("{}E\u{301}SSE\u{301}.org", "A".repeat(233)),
        ),
        // The folded spelling is the shorter one, and only it has room.
        (
            format!("{}{}.org", "a".repeat(227), "\u{2f804}".repeat(6)),
            format!("{}{}.org", "a".repeat(227), "\u{4f60}".repeat(6)),
        ),
    ] {
        assert!(
            check(&a, &b).unwrap_or_else(|e| panic!("{e}")),
            "{a} / {b} is no valid case"
        );
    }
    let mut runner = TestRunner::new(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(&(any_name(), 0..4), |(name, spelling)| {
            let other = match spelling {
                0 => name.to_uppercase(),
                1 => name.to_lowercase(),
                2 => holon_api::caseless_fold(&name),
                _ => {
                    let mut letters: Vec<char> = name.chars().collect();
                    let at = letters.len().saturating_sub(5);
                    letters[at] = if letters[at] == 'x' { 'y' } else { 'x' };
                    letters.into_iter().collect()
                }
            };
            check(&name, &other).map(drop)
        })
        .unwrap_or_else(|e| panic!("{e}"));
}

fn file_systems() -> [(&'static str, Box<dyn FileSystem>); 2] {
    [
        ("real", Box::new(RealFileSystem)),
        ("in-memory", Box::new(InMemoryFileSystem::new())),
    ]
}

/// The whole life of a page file: made, changed by an exchange that is found
/// again by the page's name, changed by a replacement.
#[test]
fn a_page_with_a_long_title_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let systems = file_systems();
    for (_, fs) in &systems {
        now(fs.create_dir_all(dir.path())).unwrap();
    }
    for_each_name(|name| {
        let page = dir.path().join(name);
        for (which, fs) in &systems {
            now(async {
                fs.write_new(&page, b"* made\n").await?;
                let out = fs
                    .write_swapping(&page, b"* exchanged\n", SlotBefore::Empty)
                    .await?;
                assert_eq!(out.as_deref(), Some("* made\n"), "{which}: swapped out");
                let slot = fs.read_exchange_slot(&page, None).await?;
                assert_eq!(
                    slot.map(|slot| slot.text).as_deref(),
                    Some("* made\n"),
                    "{which}: the slot"
                );
                assert_eq!(fs.read_to_string(&page).await?, "* exchanged\n", "{which}");
                fs.remove(&swap_temp_path(&page)?).await?;
                fs.write(&page, b"* replaced\n").await?;
                assert_eq!(fs.read_to_string(&page).await?, "* replaced\n", "{which}");
                assert_eq!(
                    fs.list_dir(dir.path())?,
                    std::slice::from_ref(&page),
                    "{which}: files left"
                );
                fs.remove(&page).await
            })
            .map_err(|e: std::io::Error| TestCaseError::fail(format!("{which}: {e}")))?;
        }
        Ok(())
    });
}

/// A title past the limit of the file system is refused by an error that
/// names the page, and nothing is left beside it.
#[test]
fn a_title_that_is_too_long_itself_is_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let check = |name: &str| -> Result<(), TestCaseError> {
        let page = dir.path().join(name);
        for (which, fs) in file_systems() {
            now(fs.create_dir_all(dir.path())).unwrap();
            for written in [
                now(fs.write_new(&page, b"* new\n")),
                now(fs.write(&page, b"* new\n")),
            ] {
                let e = written.expect_err(which);
                prop_assert_eq!(
                    e.kind(),
                    std::io::ErrorKind::InvalidFilename,
                    "{}: {}",
                    which,
                    e
                );
                prop_assert!(e.to_string().contains(name), "{which} names no page: {e}");
            }
            prop_assert_eq!(fs.list_dir(dir.path()).unwrap(), Vec::<PathBuf>::new());
        }
        Ok(())
    };
    for letter in LETTERS {
        check(&name_of(
            LIMIT + 1,
            &vec![letter.to_string().as_str(); LIMIT],
        ))
        .unwrap_or_else(|e| panic!("{letter}: {e}"));
    }
    proptest!(
        ProptestConfig { cases: 32, failure_persistence: None, ..ProptestConfig::default() },
        |(len in LIMIT + 1..400, letter in proptest::sample::select(LETTERS.to_vec()))| {
            check(&name_of(len, &vec![letter.to_string().as_str(); 400]))?;
        }
    );
}

/// How a watcher reports one rename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Told {
    Both,
    Halves,
}

/// The changes that `moved` (a page renamed by its user) and `written` (a page
/// that Holon replaces) come out as. `order` picks which rename the next
/// signal is of.
fn told(
    moved: [&str; 2],
    written: &str,
    how: [Told; 2],
    order: &[bool],
) -> Vec<(String, FileChangeKind)> {
    let dir = Path::new("/vault");
    let written = dir.join(written);
    let renames = [
        moved.map(|name| dir.join(name)),
        [atomic_temp_path(&written).unwrap(), written.clone()],
    ];
    let mut signals = [0, 1].map(|i| {
        let [from, to] = renames[i].clone();
        match how[i] {
            Told::Both => vec![RawFsSignal::RenameBoth { from, to }],
            Told::Halves => vec![RawFsSignal::RenameFrom(from), RawFsSignal::RenameTo(to)],
        }
        .into_iter()
    });
    let mut pairing = RenamePairing::new();
    let mut out = Vec::new();
    let picks = order.iter().copied().chain([false, false, true, true]);
    for pick in picks {
        if let Some(signal) = signals[usize::from(pick)].next() {
            out.extend(pairing.classify(&signal, Instant::now(), &|p| {
                p.extension().is_some_and(|e| e == "org")
            }));
        }
    }
    out.into_iter()
        .map(|(path, kind)| (file_name(&path).to_string(), kind))
        .collect()
}

/// The replacement of a long page is told as that of a short one, in every
/// order beside a rename; and the renamed page keeps its rename.
#[test]
fn a_replacement_of_a_long_page_takes_no_rename_of_another() {
    const SHORT: &str = "written.org";
    let kinds = [Told::Both, Told::Halves];
    let orders: Vec<Vec<bool>> = (0..16u8)
        .map(|bits| (0..4).map(|i| bits >> i & 1 == 1).collect())
        .collect();
    for_each_name(|name| {
        if !name.ends_with(".org") || name.starts_with('.') {
            return Ok(());
        }
        // The user's page has the same start; no drawn name has a z.
        let to = format!("{}z.org", name.chars().take(100).collect::<String>());
        for how in kinds.iter().flat_map(|a| kinds.map(|b| [*a, b])) {
            for order in &orders {
                let long = told(["a.org", &to], name, how, order);
                let short = told(["a.org", &to], SHORT, how, order);
                let short: Vec<_> = short
                    .into_iter()
                    .map(|(n, kind)| (if n == SHORT { name.to_string() } else { n }, kind))
                    .collect();
                prop_assert_eq!(&long, &short, "{:?} in the order {:?}", how, order);
                // A rename that starts while a replacement is under way takes
                // the next target; every other order keeps the two apart.
                let starts_between = how == [Told::Halves; 2] && {
                    let order: Vec<bool> = order
                        .iter()
                        .copied()
                        .chain([false, false, true, true])
                        .collect();
                    let at = |half: bool, n: usize| {
                        order
                            .iter()
                            .enumerate()
                            .filter(|(_, o)| **o == half)
                            .nth(n)
                            .unwrap()
                            .0
                    };
                    at(true, 0) < at(false, 0)
                        && at(false, 0) < at(true, 1)
                        && at(true, 1) < at(false, 1)
                };
                if !starts_between {
                    let from = PathBuf::from("/vault/a.org");
                    prop_assert!(
                        long.contains(&(to.clone(), FileChangeKind::Rename { from })),
                        "{long:?}"
                    );
                    prop_assert!(
                        long.contains(&(name.to_string(), FileChangeKind::Create)),
                        "{long:?}"
                    );
                }
            }
        }
        Ok(())
    });
}

/// The temp name of one long page is not that of another: a rename onto the
/// other is told as a rename.
#[test]
fn a_replacement_is_known_only_for_its_own_page() {
    let dir = Path::new("/vault");
    let [own, other] = ["1.org", "2.org"].map(|end| dir.join(format!("{}{end}", "a".repeat(250))));
    let staged = atomic_temp_path(&own).unwrap();
    let relevant = |p: &Path| p.extension().is_some_and(|e| e == "org");
    let both = |to: &Path| {
        RenamePairing::new().classify(
            &RawFsSignal::RenameBoth {
                from: staged.clone(),
                to: to.to_path_buf(),
            },
            Instant::now(),
            &relevant,
        )
    };
    assert_eq!(both(&own), [(own.clone(), FileChangeKind::Create)]);
    let rename = FileChangeKind::Rename {
        from: staged.clone(),
    };
    assert_eq!(both(&other), [(other.clone(), rename)]);

    let from = dir.join("a.org");
    let mut pairing = RenamePairing::new();
    let mut tell = |signal| pairing.classify(&signal, Instant::now(), &relevant);
    assert_eq!(tell(RawFsSignal::RenameFrom(from.clone())), []);
    assert_eq!(tell(RawFsSignal::RenameFrom(staged.clone())), []);
    let rename = FileChangeKind::Rename { from };
    assert_eq!(
        tell(RawFsSignal::RenameTo(other.clone())),
        [(other, rename)]
    );
}
