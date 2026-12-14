//! The folder of the undone deletions and the folder id are values.
//! Every org folder of today gives the undone-deletions file of the base, and
//! only the canonical text of a UUID is a folder id.
#![cfg(unix)]

use std::path::Path;
use std::path::PathBuf;

use holon_filesystem::RealFileSystem;
use holon_filesystem::SyncFolders;
use holon_filesystem::folder_id::FolderId;
use holon_filesystem::undone_deletions_file;
use holon_filesystem::undone_deletions_file::UndoneDeletionRecord;
use proptest::prelude::*;

#[derive(Clone, Copy, Debug)]
enum Spelling {
    Direct,
    /// Through a link to the temp folder, so the given path is not canonical.
    ThroughLink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Loro {
    None,
    Folder,
    PlainFile,
}

#[derive(Clone, Debug)]
struct OrgFolder {
    segments: Vec<String>,
    exists: bool,
    spelling: Spelling,
    loro: Loro,
}

fn org_folder() -> impl Strategy<Value = OrgFolder> {
    (
        prop::collection::vec("[a-zA-Z0-9 _-]{1,8}", 0..3),
        any::<bool>(),
        prop_oneof![Just(Spelling::Direct), Just(Spelling::ThroughLink)],
        prop_oneof![Just(Loro::None), Just(Loro::Folder), Just(Loro::PlainFile)],
    )
        .prop_map(|(segments, exists, spelling, loro)| OrgFolder {
            // The temp folder itself always exists, so no segments means it
            // does.
            exists: exists || segments.is_empty(),
            loro: if exists || segments.is_empty() {
                loro
            } else {
                Loro::None
            },
            segments,
            spelling,
        })
}

fn record() -> impl Strategy<Value = UndoneDeletionRecord> {
    (
        "[a-z0-9-]{1,12}",
        "[a-z0-9-]{1,12}",
        "[a-z]{1,8}\\.org",
        prop::collection::vec("[a-z]{1,8}\\.org", 0..3),
        "[0-9a-f]{8}",
    )
        .prop_map(
            |(block, root, file, copy_files, put_back)| UndoneDeletionRecord {
                block,
                root,
                file: file.into(),
                copy_files: copy_files.into_iter().map(PathBuf::from).collect(),
                put_back,
            },
        )
}

/// The base derivation, without `CanonicalPath`: the controller's canonical
/// org folder, then `.loro/undone-deletions.json`.
fn base_file(real_root: &Path, segments: &[String]) -> PathBuf {
    segments
        .iter()
        .fold(std::fs::canonicalize(real_root).unwrap(), |p, s| p.join(s))
        .join(".loro")
        .join("undone-deletions.json")
}

fn tree(root: &Path) -> Vec<(PathBuf, bool)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let is_dir = path.is_dir();
            if is_dir {
                stack.push(path.clone());
            }
            out.push((path, is_dir));
        }
    }
    out.sort();
    out
}

fn check(folder: OrgFolder, records: Vec<UndoneDeletionRecord>) -> Result<(), TestCaseError> {
    let tmp = tempfile::tempdir().unwrap();
    let links = tempfile::tempdir().unwrap();
    let given_root = match folder.spelling {
        Spelling::Direct => tmp.path().to_path_buf(),
        Spelling::ThroughLink => {
            let link = links.path().join("alias");
            std::os::unix::fs::symlink(tmp.path(), &link).unwrap();
            link
        }
    };
    let real_org = folder
        .segments
        .iter()
        .fold(tmp.path().to_path_buf(), |p, s| p.join(s));
    let given_org = folder.segments.iter().fold(given_root, |p, s| p.join(s));
    if folder.exists {
        std::fs::create_dir_all(&real_org).unwrap();
    }
    match folder.loro {
        Loro::None => {}
        Loro::Folder => std::fs::create_dir(real_org.join(".loro")).unwrap(),
        Loro::PlainFile => std::fs::write(real_org.join(".loro"), b"stopper").unwrap(),
    }

    let dir = SyncFolders::of_org_folder(given_org).undone_deletions;
    let expected = base_file(tmp.path(), &folder.segments);
    prop_assert_eq!(undone_deletions_file::path(&dir), expected.clone());

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let before = tree(tmp.path());
    let saved = rt.block_on(undone_deletions_file::save(&RealFileSystem, &dir, &records));
    if folder.loro == Loro::PlainFile {
        prop_assert!(saved.is_err(), "a plain file at .loro holds no folder");
        prop_assert_eq!(tree(tmp.path()), before);
        prop_assert_eq!(
            std::fs::read(real_org.join(".loro")).unwrap(),
            b"stopper".to_vec()
        );
        return Ok(());
    }
    saved.unwrap();
    let on_disk: Vec<UndoneDeletionRecord> =
        serde_json::from_str(&std::fs::read_to_string(&expected).unwrap()).unwrap();
    prop_assert_eq!(&on_disk, &records);
    let loaded = rt
        .block_on(undone_deletions_file::load(&RealFileSystem, &dir))
        .unwrap();
    prop_assert_eq!(&loaded, &records);
    let written: Vec<PathBuf> = tree(tmp.path())
        .into_iter()
        .filter(|entry| !before.contains(entry))
        .map(|(path, _)| path)
        .collect();
    let mut allowed: Vec<PathBuf> = vec![real_org.join(".loro").join("undone-deletions.json")];
    if folder.loro == Loro::None {
        allowed.push(real_org.join(".loro"));
    }
    if !folder.exists {
        let mut p = tmp.path().to_path_buf();
        for s in &folder.segments {
            p = p.join(s);
            allowed.push(p.clone());
        }
    }
    for path in written {
        prop_assert!(
            allowed.contains(&path),
            "an unexpected write at {}",
            path.display()
        );
    }
    Ok(())
}

proptest! {
    /// Each org folder of today (spelled canonical or not, existing or not,
    /// `.loro` none, folder or plain file) puts the undone deletions where
    /// the base put them, and nowhere else.
    #[test]
    fn the_undone_deletions_stay_where_the_base_kept_them(
        folder in org_folder(),
        records in prop::collection::vec(record(), 0..4),
    ) {
        check(folder, records)?;
    }
}

/// An independent spelling of the rule: five groups of 8-4-4-4-12 lower-case
/// hex digits, joined by hyphens.
fn legal(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups.iter().all(|g| {
            g.chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        })
}

fn canonical_uuid() -> impl Strategy<Value = String> {
    any::<[u8; 16]>().prop_map(|b| {
        let hex = b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        )
    })
}

fn folder_id_text() -> impl Strategy<Value = String> {
    prop_oneof![
        canonical_uuid(),
        (canonical_uuid(), 0usize..36).prop_map(|(t, i)| {
            let mut s: Vec<char> = t.chars().collect();
            s[i] = s[i].to_ascii_uppercase();
            s.into_iter().collect()
        }),
        canonical_uuid().prop_map(|t| format!("{t}\n")),
        canonical_uuid().prop_map(|t| format!(" {t}")),
        (canonical_uuid(), 0usize..36).prop_map(|(mut t, i)| {
            t.remove(i);
            t
        }),
        (canonical_uuid(), 0usize..36, any::<char>()).prop_map(|(t, i, c)| {
            let mut s: Vec<char> = t.chars().collect();
            s[i] = c;
            s.into_iter().collect()
        }),
        (canonical_uuid(), 0usize..37, any::<char>()).prop_map(|(t, i, c)| {
            let mut s: Vec<char> = t.chars().collect();
            s.insert(i, c);
            s.into_iter().collect()
        }),
        ".{0,40}",
    ]
}

proptest! {
    /// A folder id parses iff its text is the canonical text of a UUID; a
    /// valid id comes back byte-equal, an invalid one fails with its text.
    #[test]
    fn only_the_canonical_text_of_a_uuid_is_a_folder_id(text in folder_id_text()) {
        match FolderId::parse(&text) {
            Ok(id) => {
                prop_assert!(legal(&text), "{:?} parsed", text);
                prop_assert_eq!(id.as_str(), text.as_str());
                prop_assert_eq!(id.to_string(), text);
            }
            Err(e) => {
                prop_assert!(!legal(&text), "{:?} was refused: {:#}", text, e);
                let message = format!("{e:#}");
                let quoted = format!("{text:?}");
                prop_assert!(message.contains(&quoted), "{} does not name {}", message, quoted);
            }
        }
    }
}
