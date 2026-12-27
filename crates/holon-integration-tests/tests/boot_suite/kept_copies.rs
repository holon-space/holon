//! The copies that Holon keeps of a text that no page shows.

use std::sync::Arc;

use holon_conditions::ConditionKind;
use holon_conditions::FileSyncKind;
use holon_conditions::FileSyncNotice;
use holon_conditions::RefusedFile;
use holon_core::conflict_copy::is_conflict_copy;
use holon_integration_tests::TestEnvironment;

pub const KEPT: &str = ".holon/kept";

#[derive(Clone, Debug)]
pub struct Copy {
    /// Its path below the vault.
    pub name: String,
    pub text: String,
    /// Whether a notice of this session says that Holon kept it.
    pub told: bool,
}

/// All copies, also those beside the page files.
pub fn copies(app: &TestEnvironment) -> Vec<Copy> {
    let notices = file_sync_notices(app);
    let root = app.org_root();
    let mut folders = vec![root.to_path_buf()];
    let mut copies = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("list a folder of the vault") {
            let path = entry.expect("an entry of the vault").path();
            if path.is_dir() {
                folders.push(path);
            } else if is_conflict_copy(&path) {
                let name = path.strip_prefix(root).expect("below the vault");
                let name = name.to_string_lossy().to_string();
                copies.push(Copy {
                    told: notices.iter().any(|notice| says_kept(notice, &name)),
                    text: std::fs::read_to_string(&path).expect("read a copy"),
                    name,
                });
            }
        }
    }
    copies.sort_by(|a, b| a.name.cmp(&b.name));
    copies
}

pub fn file_sync_notices(app: &TestEnvironment) -> Vec<FileSyncNotice> {
    let injector = app.injector().expect("injector");
    let bus = injector.resolve::<Arc<holon_conditions::ConditionBus>>();
    let reasons = bus.current().into_iter().map(|c| c.reason);
    reasons
        .filter_map(|reason| match reason {
            ConditionKind::FileSync(notice) => Some(notice),
            _ => None,
        })
        .collect()
}

/// The paths of all files below the vault, in order.
fn names(app: &TestEnvironment) -> Vec<String> {
    let root = app.org_root();
    let mut folders = vec![root.to_path_buf()];
    let mut names = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("list a folder of the vault") {
            let path = entry.expect("an entry of the vault").path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let name = path.strip_prefix(root).expect("below the vault");
                names.push(name.to_string_lossy().to_string());
            }
        }
    }
    names.sort();
    names
}

/// Each file whose text Holon does not take, with the words of its notice.
pub fn refused_files(app: &TestEnvironment) -> Vec<RefusedFile> {
    let notices = file_sync_notices(app);
    let mut refused = Vec::new();
    for name in names(app) {
        for notice in notices.iter().filter(|notice| says_refused(notice, &name)) {
            refused.push(RefusedFile {
                path: app.org_file_path(&name).display().to_string(),
                reason: format!(
                    "{}\n{}",
                    notice.detail.headline,
                    notice.detail.body.join("\n")
                ),
            });
        }
    }
    refused
}

/// Whether the notice says that Holon kept the copy `name`.
pub fn says_kept(notice: &FileSyncNotice, name: &str) -> bool {
    let detail = &notice.detail;
    matches!(
        notice.kind,
        FileSyncKind::KeptCopy | FileSyncKind::GoneAtStart
    ) && (detail.headline.contains(name) || detail.body.iter().any(|line| line.contains(name)))
}

/// Whether the notice says that Holon does not take the text of the file.
pub fn says_refused(notice: &FileSyncNotice, file: &str) -> bool {
    let detail = &notice.detail;
    let kinds = [FileSyncKind::Refused, FileSyncKind::SecondFile];
    kinds.contains(&notice.kind)
        && (detail.headline.starts_with(&format!("{file} "))
            || detail.headline.contains(&format!(" of {file} "))
            || detail
                .body
                .iter()
                .any(|line| line.starts_with(&format!("{file}: "))))
}

/// Whether the notice says that no edit in Holon reaches the refused file.
pub fn says_not_written(notice: &FileSyncNotice, file: &str) -> bool {
    let says = "writes nothing into it until the file is correct";
    says_refused(notice, file) && notice.detail.headline.contains(says)
}

/// Whether a notice names all of `files`.
pub fn names_all(notices: &[FileSyncNotice], files: &[&str]) -> bool {
    notices.iter().any(|notice| {
        let said = format!(
            "{}\n{}",
            notice.detail.headline,
            notice.detail.body.join("\n")
        );
        files.iter().all(|file| said.contains(file))
    })
}

/// The id of the page that the text of a file names.
pub fn page_id(text: &str) -> Option<&str> {
    text.lines().find_map(|line| line.strip_prefix("#+ID: "))
}

/// Whether the notice says that the page has no file.
pub fn says_no_file(notice: &FileSyncNotice, title: &str) -> bool {
    let detail = &notice.detail;
    let page = format!("page \u{201c}{title}\u{201d}");
    notice.kind == FileSyncKind::NoFile
        && (detail.headline.contains(&format!("{page} has no file"))
            || detail.headline.contains(&format!("The file of the {page}"))
            || detail
                .body
                .iter()
                .any(|line| line.starts_with(&format!("the {page}: "))))
}

/// Whether the notice names the page `title`, or its file.
pub fn names_page(notice: &FileSyncNotice, title: &str) -> bool {
    let names = [format!("\u{201c}{title}\u{201d}"), format!("{title}.org")];
    let detail = &notice.detail;
    std::iter::once(&detail.headline)
        .chain(&detail.body)
        .any(|text| names.iter().any(|name| text.contains(name)))
}
