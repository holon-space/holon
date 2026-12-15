//! A page that the user renames or moves in Holon takes its file along, a file
//! that the user renames stays the page's file, and a new page gets a file
//! from its title. After each of them an edit in Holon and an edit in the file
//! both arrive.
//!
//! Runs every case of its input space, so there is nothing to draw.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use holon_api::Value;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_integration_tests::polling::Probe;
use holon_integration_tests::polling::wait_until;

const PAGE_ORG: &str = "#+ID: own-notes\n\
     * First note\n:PROPERTIES:\n:ID: own-note-1\n:END:\n\
     * Last note\n:PROPERTIES:\n:ID: own-note-2\n:END:\n\
     ** Below it\n:PROPERTIES:\n:ID: own-note-3\n:END:\n";
const PAGE_FILE: &str = "My notes.org";
const FOLDER_ORG: &str = "#+ID: own-folder\n* In the folder\n";
const HANG: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    Retitled,
    /// Only the case or the spaces of the title change.
    Respelled(&'static str),
    MovedUnderAPage,
    FileRenamed,
    FileMoved,
    NewPage,
}

impl Change {
    /// The path of the page's file after the change.
    fn file(self) -> String {
        let file = match self {
            // The file system finds the old file under the new name.
            Self::Respelled(title) if title.eq_ignore_ascii_case("My notes") => PAGE_FILE,
            Self::Respelled(title) => return format!("{title}.org"),
            Self::Retitled | Self::FileRenamed => "Diary.org",
            Self::MovedUnderAPage | Self::FileMoved => "Folder/My notes.org",
            Self::NewPage => "My notes/Last note.org",
        };
        file.to_string()
    }

    /// The block of the page that the user edits in Holon.
    fn edited(self) -> &'static str {
        match self {
            Self::NewPage => "own-note-3",
            _ => "own-note-1",
        }
    }
}

async fn texts(app: &TestEnvironment) -> BTreeMap<String, String> {
    let scanned = app.org_fs.scan_directory(app.org_root()).await;
    let mut texts = BTreeMap::new();
    for path in scanned.expect("scan the vault").files {
        let text = app.org_fs.read_to_string(&path).await.expect("read");
        let root = app.org_file_path("");
        let name = path.strip_prefix(&root).unwrap_or(&path);
        texts.insert(name.display().to_string(), text);
    }
    texts
}

async fn start_again(app: &mut TestEnvironment) {
    app.stop_app().await.expect("stop");
    app.start_app(true).await.expect("start");
    app.settle().await;
}

async fn make(app: &TestEnvironment, change: Change) {
    let operation = |op: &'static str, params: &[(&str, &str)]| {
        let params: HashMap<String, Value> = params
            .iter()
            .map(|(key, value)| (key.to_string(), Value::String(value.to_string())))
            .collect();
        app.execute_operation("block", op, params)
    };
    let page_file = app.org_file_path(PAGE_FILE);
    match change {
        Change::Retitled => app.update_block_content("own-notes", "Diary").await,
        Change::Respelled(title) => app.update_block_content("own-notes", title).await,
        Change::MovedUnderAPage => {
            operation(
                "move_block",
                &[("id", "block:own-notes"), ("parent_id", "block:own-folder")],
            )
            .await
        }
        Change::NewPage => {
            operation("convert_block_to_page", &[("target", "block:own-note-2")]).await
        }
        Change::FileRenamed | Change::FileMoved => {
            let to = app.org_file_path(&change.file());
            app.org_fs.mkdir_all(to.parent().expect("a folder"));
            app.org_fs
                .rename(&page_file, &to)
                .await
                .map_err(anyhow::Error::from)
        }
    }
    .unwrap_or_else(|e| panic!("{change:?}: {e:#}"));
    app.settle().await;
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Restart {
    Never,
    BeforeTheChange,
    AfterTheChange,
}

async fn check(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    change: Change,
    restart: Restart,
) -> Vec<String> {
    let mut builder = TestEnvironmentBuilder::new()
        .with_org_file(PAGE_FILE, PAGE_ORG)
        .with_org_file("Folder.org", FOLDER_ORG);
    if !loro {
        builder = builder.without_loro();
    }
    let mut app = builder.build(rt.clone()).await.expect("first boot");
    app.settle().await;
    if restart == Restart::BeforeTheChange {
        start_again(&mut app).await;
    }
    make(&app, change).await;
    if restart == Restart::AfterTheChange {
        start_again(&mut app).await;
    }

    let mut broken = Vec::new();
    app.update_block_content(change.edited(), "Edited in Holon")
        .await
        .expect("edit in Holon");
    let written = wait_until("the edit is in the page's file", HANG, || async {
        let texts = texts(&app).await;
        match texts.get(&change.file()) {
            Some(text) if text.contains("Edited in Holon") => Probe::Reached(text.clone()),
            _ => Probe::NotYet(format!("{texts:#?}")),
        }
    });
    let text = match written.await {
        Ok(text) => text,
        Err(e) => return vec![format!("{e}")],
    };
    app.write_org_file(&change.file(), &format!("{text}* Edited in the file\n"))
        .await
        .expect("edit the file");
    let read = wait_until("the edit in the file is read in", HANG, || async {
        let sql = "SELECT id FROM block_raw WHERE content = 'Edited in the file'";
        match app.query_sql(sql).await.expect("query").len() {
            1 => Probe::Reached(()),
            n => Probe::NotYet(format!("{n} blocks")),
        }
    });
    if let Err(e) = read.await {
        broken.push(format!("{e}"));
    }
    app.settle().await;
    let texts = texts(&app).await;
    let holders: Vec<_> = texts
        .iter()
        .filter(|(_, text)| text.contains("Edited in"))
        .map(|(name, _)| name.as_str())
        .collect();
    if holders != [change.file()] {
        broken.push(format!("the page is in {holders:?}"));
    }
    let stays = change == Change::NewPage || change.file() == PAGE_FILE;
    if stays != texts.contains_key(PAGE_FILE) {
        broken.push(format!("the files are {:?}", texts.keys()));
    }
    broken
}

fn check_all(modes: &[bool], changes: &[Change], restarts: &[Restart]) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    for &loro in modes {
        for &change in changes {
            for &restart in restarts {
                let found = rt.block_on(check(&rt, loro, change, restart));
                let case = format!("loro {loro}, {change:?}, restart {restart:?}");
                println!("[case] {case} broken: {found:?}");
                broken.extend(found.into_iter().map(|b| format!("{case}: {b}")));
            }
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

#[allow(clippy::module_inception)]
mod a_pages_file_follows_its_page {
    use super::Change;
    use super::Restart;
    use super::check_all;

    #[test]
    fn after_a_change() {
        let changes = [
            Change::Retitled,
            Change::MovedUnderAPage,
            Change::FileRenamed,
            Change::FileMoved,
            Change::NewPage,
        ];
        let restarts = [Restart::Never, Restart::AfterTheChange];
        check_all(&[true, false], &changes, &restarts);
    }

    fn respelled(loro: bool, title: &'static str) {
        let restarts = [
            Restart::Never,
            Restart::BeforeTheChange,
            Restart::AfterTheChange,
        ];
        check_all(&[loro], &[Change::Respelled(title)], &restarts);
    }

    #[test]
    fn loro_and_another_case() {
        respelled(true, "my notes");
    }

    #[test]
    fn loro_and_other_spaces() {
        respelled(true, "My  notes");
    }

    #[test]
    fn loro_and_another_case_and_other_spaces() {
        respelled(true, "my  notes");
    }

    #[test]
    fn store_and_another_case() {
        respelled(false, "my notes");
    }

    #[test]
    fn store_and_other_spaces() {
        respelled(false, "My  notes");
    }

    #[test]
    fn store_and_another_case_and_other_spaces() {
        respelled(false, "my  notes");
    }
}
