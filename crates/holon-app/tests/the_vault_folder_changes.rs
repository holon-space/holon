//! The folder of the vault itself changes while Holon runs: git switches the
//! branch, or the folder goes away and comes back.
//!
//! Examples, not a property test: the kinds of folder are few and all here, and
//! each step waits for a real git or the real clock.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::Value;
use holon_conditions::ConditionBus;
use holon_filesystem::ImageDataProvider;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;

/// Is in the name and in each line of a page of the test, and in no page that
/// Holon brings along.
const OWN: &str = "zq";
/// Shorter than the time between two full listings of a watched vault, so a
/// change that arrives was told by the watcher.
const ARRIVES: Duration = Duration::from_secs(60);
const RESTS: Duration = Duration::from_secs(10);
/// Shorter than the time between two listings of a vault that nobody watches.
const HEARD: Duration = Duration::from_secs(10);

/// File, id of the page, and its lines.
type Page = (&'static str, &'static str, &'static [&'static str]);
/// Id and text of each page and of each line of the test.
type Rows = Vec<(String, String)>;

const FOLDER: Page = ("Folder zq.org", "folder", &["folder zq"]);
const INNER: Page = (
    "Folder zq/Inner zq.org",
    "inner",
    &["inner zq", "second zq"],
);
const STAYS: Page = ("Stays zq.org", "stays", &["stays zq", "also zq"]);
const CHANGES: Page = ("Changes zq.org", "changes", &["one zq", "two zq"]);
const ONLY_MAIN: Page = ("Only main zq.org", "only-main", &["of main zq", "more zq"]);

const INNER_THERE: Page = (INNER.0, INNER.1, &["inner zq there", "second zq"]);
const CHANGES_THERE: Page = (
    CHANGES.0,
    CHANGES.1,
    &["one zq there", "two zq", "three zq"],
);
const ONLY_OTHER: Page = ("Only other zq.org", "only-other", &["of other zq"]);
const NEW: Page = ("Folder zq/New zq.org", "new", &["new zq"]);

const MAIN: &[Page] = &[FOLDER, INNER, STAYS, CHANGES, ONLY_MAIN];
const OTHER: &[Page] = &[FOLDER, INNER_THERE, STAYS, CHANGES_THERE, ONLY_OTHER];

fn files_of(pages: &[Page]) -> BTreeMap<String, String> {
    let text = |(_, page, lines): &Page| {
        let lines = lines
            .iter()
            .enumerate()
            .map(|(n, line)| format!("* {line}\n:PROPERTIES:\n:ID: own-{page}-{n}\n:END:\n"));
        format!("#+ID: own-{page}\n{}", lines.collect::<String>())
    };
    pages
        .iter()
        .map(|page| (page.0.to_string(), text(page)))
        .collect()
}

fn rows_of(pages: &[Page]) -> Rows {
    let mut rows = Rows::new();
    for (file, page, lines) in pages {
        let title = Path::new(file).file_stem().expect("a name");
        let title = title.to_str().expect("a text").to_string();
        rows.push((format!("block:own-{page}"), title));
        for (n, line) in lines.iter().enumerate() {
            rows.push((format!("block:own-{page}-{n}"), line.to_string()));
        }
    }
    rows.sort();
    rows
}

fn write_files(root: &Path, pages: &[Page]) {
    for (file, text) in files_of(pages) {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("make the folder");
        std::fs::write(path, text).expect("write a page");
    }
}

/// The files of the test, and each copy that Holon kept.
fn files_in(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("list the vault") {
            let path = entry.expect("an entry").path();
            let name = path.strip_prefix(root).expect("in the vault");
            let name = name.to_str().expect("a text").to_string();
            if path.is_dir() {
                if name != ".git" {
                    folders.push(path);
                }
            } else if name.contains(OWN) && (!name.starts_with('.') || name.contains("kept")) {
                files.insert(name, std::fs::read_to_string(&path).expect("read a page"));
            }
        }
    }
    files
}

/// The bytes of the images in Holon, by the id of the image.
#[derive(Default)]
struct Images(Mutex<BTreeMap<String, Vec<u8>>>);

#[async_trait]
impl ImageDataProvider for Images {
    async fn read_image_data(&self, id: &EntityUri) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(&id.to_string()).cloned())
    }

    async fn write_image_data(&self, id: &EntityUri, data: Vec<u8>) -> anyhow::Result<()> {
        self.0.lock().unwrap().insert(id.to_string(), data);
        Ok(())
    }
}

struct Holon {
    engine: Arc<holon::api::BackendEngine>,
    injector: fluxdi::Injector,
    bus: Arc<ConditionBus>,
    images: Arc<Images>,
    _session: Arc<holon_frontend::FrontendSession>,
}

impl Holon {
    async fn start(vault: &Path, state: &Path, loro: bool) -> Self {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("warn"))
            .with_ansi(false)
            .with_writer(std::io::stdout)
            .try_init();
        let bus = Arc::new(ConditionBus::new());
        let images = Arc::new(Images::default());
        let bytes = images.clone();
        let (session, engine, injector) = crate::isolated_boot::new_from_config_with_di(
            HolonConfig {
                db_path: Some(state.join("holon.db")),
                vault: VaultConfig {
                    root: Some(vault.to_path_buf()),
                },
                crdt: CrdtPreferences {
                    enabled: Some(loro),
                    ..Default::default()
                },
                ..Default::default()
            },
            SessionConfig::new(
                holon_api::UiInfo::permissive(),
                Arc::new(holon_api::SystemClock),
            ),
            state.to_path_buf(),
            HashSet::new(),
            bus.clone(),
            move |injector| {
                injector.provide::<dyn ImageDataProvider>(fluxdi::Provider::root(move |_| {
                    bytes.clone() as Arc<dyn ImageDataProvider>
                }));
                holon::testing::database_stuck_guard::report_database_stuck_in(injector);
                Ok(())
            },
            |injector| injector.clone(),
        )
        .await
        .expect("Holon starts");
        Self {
            engine,
            injector,
            bus,
            images,
            _session: session,
        }
    }

    async fn rows(&self) -> Rows {
        let rows = self
            .engine
            .db_handle()
            .query("SELECT id, content FROM block_raw", HashMap::new())
            .await
            .expect("read the blocks");
        let mut rows: Rows = rows
            .iter()
            .map(|row| {
                let text = |name: &str| match row.get(name) {
                    Some(Value::String(text)) => text.clone(),
                    Some(Value::Null) | None => String::new(),
                    other => panic!("{name} is {other:?}"),
                };
                (text("id"), text("content"))
            })
            .filter(|(id, text)| id.starts_with("block:own-") || text.contains(OWN))
            .collect();
        rows.sort();
        rows
    }

    fn notices(&self) -> Vec<String> {
        let told = self.bus.current().into_iter().map(|c| {
            let detail = c.reason.detail(&c.subject);
            format!(
                "[{}] {} | {}",
                c.subject,
                detail.headline,
                detail.body.join(" | ")
            )
        });
        told.collect()
    }

    async fn comes_to(&self, pages: &[Page], at: &str) -> Duration {
        self.comes_within(ARRIVES, 0, pages, at).await
    }

    /// Never with fewer rows than `fewest`.
    async fn comes_within(
        &self,
        limit: Duration,
        fewest: usize,
        pages: &[Page],
        at: &str,
    ) -> Duration {
        let (began, wanted) = (Instant::now(), rows_of(pages));
        loop {
            let rows = self.rows().await;
            assert!(rows.len() >= fewest, "{at}: only {rows:#?} stay");
            if rows == wanted {
                println!(
                    "VF {at}: Holon has it after {} ms",
                    began.elapsed().as_millis()
                );
                return began.elapsed();
            }
            assert!(
                began.elapsed() < limit,
                "{at}: Holon has {rows:#?}\ninstead of {wanted:#?}\nand tells {:#?}",
                self.notices()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn stop(self) {
        let stopped = holon_app::shutdown_session(&self.injector);
        let stopped = tokio::time::timeout(Duration::from_secs(60), stopped).await;
        stopped.expect("the stop ends").expect("the stop is good");
    }
}

fn git(at: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(at)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.org"]);
    git
}

fn run_git(at: &Path, args: &[&str]) -> String {
    let done = git(at).args(args).output().expect("start git");
    let said = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "git {args:?}: {said}");
    let out = String::from_utf8(done.stdout).expect("a text");
    out.trim().to_string()
}

#[derive(Clone, Copy, Debug)]
enum Layout {
    VaultIsRepository,
    VaultBelowRepository,
    /// `.git` is a file there.
    LinkedWorktree,
}

/// Two branches; `main` is out. Gives the folder of the vault.
fn repository(place: &Path, layout: Layout, slow: bool) -> PathBuf {
    let top = place.join("repository");
    let below = match layout {
        Layout::VaultBelowRepository => "notes",
        Layout::VaultIsRepository | Layout::LinkedWorktree => "",
    };
    std::fs::create_dir_all(top.join(below)).expect("make the folder");
    run_git(&top, &["init", "-q", "-b", "main"]);
    let commit = |pages: &[Page]| {
        write_files(&top.join(below), pages);
        run_git(&top, &["add", "-A"]);
        run_git(&top, &["commit", "-q", "-m", "pages"]);
    };
    commit(MAIN);
    run_git(&top, &["switch", "-q", "-c", "other"]);
    std::fs::remove_file(top.join(below).join(ONLY_MAIN.0)).expect("take a page out");
    commit(OTHER);
    run_git(&top, &["switch", "-q", "main"]);
    if slow {
        // Git holds its lock and has taken the old file away while this runs.
        run_git(&top, &["config", "filter.slow.smudge", "sleep 3 && cat"]);
        std::fs::write(top.join(".git/info/attributes"), "*.org filter=slow\n")
            .expect("write the attributes");
    }
    if let Layout::LinkedWorktree = layout {
        run_git(&top, &["switch", "-q", "-c", "idle"]);
        run_git(&top, &["worktree", "add", "-q", "../linked", "main"]);
        assert!(place.join("linked/.git").is_file(), "the .git is no file");
        return place.join("linked");
    }
    top.join(below)
}

/// Git switches while Holon runs. No page that both branches have leaves Holon,
/// not even while git has its file taken away.
async fn switches(holon: &Holon, vault: &Path, to: &str, pages: &[Page], slow: bool) {
    let lock = vault.join(run_git(vault, &["rev-parse", "--git-path", "index.lock"]));
    let before = holon.notices();
    let began = Instant::now();
    let mut switch = git(vault)
        .args(["switch", "-q", to])
        .spawn()
        .expect("start git");
    let both = rows_of(&[FOLDER, INNER, STAYS, CHANGES]);
    let both: Vec<_> = both.into_iter().map(|(id, _)| id).collect();
    let (mut locked, mut away, mut missing) = (0, 0, HashSet::new());
    let wanted = rows_of(pages);
    let mut ended = None;
    loop {
        if ended.is_none() {
            locked += usize::from(lock.exists());
            away += usize::from(!vault.join(CHANGES.0).exists());
            if let Some(end) = switch.try_wait().expect("wait for git") {
                assert!(end.success(), "git switch {to}: {end}");
                println!(
                    "VF switch to {to}: git ran {} ms",
                    began.elapsed().as_millis()
                );
                ended = Some(Instant::now());
            }
        }
        let rows = holon.rows().await;
        let there: HashSet<_> = rows.iter().map(|(id, _)| id).collect();
        missing.extend(both.iter().filter(|id| !there.contains(id)).cloned());
        if let Some(ended) = ended {
            if rows == wanted {
                println!(
                    "VF switch to {to}: Holon has it {} ms later",
                    ended.elapsed().as_millis()
                );
                break;
            }
            assert!(
                ended.elapsed() < ARRIVES,
                "{to}: Holon has {rows:#?}\ninstead of {wanted:#?}\nand tells {:#?}",
                holon.notices()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    switch.wait().expect("wait for git");
    println!("VF switch to {to}: looks with the lock {locked}, without the file {away}");
    if slow {
        assert!(locked > 0 && away > 0, "this switch was not slow");
    }
    tokio::time::sleep(RESTS).await;
    assert_eq!(holon.rows().await, wanted, "{to}: it does not stay");
    assert_eq!(
        files_in(vault),
        files_of(pages),
        "{to}: the files are not as git wrote them"
    );
    let mut told = holon.notices();
    told.retain(|notice| !before.contains(notice));
    println!("VF switch to {to}: new notices {told:?}, for a time not in Holon {missing:?}");
    assert!(told.is_empty(), "{to}: needless notices {told:#?}");
    assert!(
        missing.is_empty(),
        "{to}: these left Holon for a time: {missing:?}"
    );
}

async fn git_switches(loro: bool, layout: Layout, slow: bool) {
    let place = tempfile::tempdir().expect("a place");
    let real = place.path().canonicalize().expect("a real path");
    let vault = repository(&real, layout, slow);
    let state = real.join("state");
    std::fs::create_dir(&state).expect("make the folder");
    let holon = Holon::start(&vault, &state, loro).await;
    holon.comes_to(MAIN, "the start").await;
    tokio::time::sleep(RESTS).await;
    assert_eq!(files_in(&vault), files_of(MAIN), "the start changed files");
    switches(&holon, &vault, "other", OTHER, slow).await;
    switches(&holon, &vault, "main", MAIN, slow).await;
    holon.stop().await;
    assert_eq!(files_in(&vault), files_of(MAIN), "the stop changed files");
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Back {
    TheSameFolder,
    /// As a drive that is mounted again: another folder with the same files.
    AnotherFolder,
    /// It takes the place at once, so Holon never finds the vault away.
    AnotherFolderAtOnce,
    /// The same for the folder above the vault, as when a disk is taken out and
    /// put in: the watcher hears nothing of it.
    AnotherFolderAbove,
}

fn copy_folder(from: &Path, to: &Path) {
    let copied = Command::new("cp").arg("-Rp").arg(from).arg(to).status();
    assert!(copied.expect("start cp").success(), "cp fails");
}

async fn the_vault_goes_and_comes(loro: bool, back: Back) {
    let place = tempfile::tempdir().expect("a place");
    let real = place.path().canonicalize().expect("a real path");
    let (above, state) = (real.join("above"), real.join("state"));
    let vault = above.join("vault");
    let aside = real.join("aside");
    std::fs::create_dir(&state).expect("make the folder");
    write_files(&vault, MAIN);
    let holon = Holon::start(&vault, &state, loro).await;
    holon.comes_to(MAIN, "the start").await;
    tokio::time::sleep(RESTS).await;
    let watched: &[Page] = &[FOLDER, INNER, STAYS, CHANGES_THERE, ONLY_MAIN];
    write_files(&vault, &[CHANGES_THERE]);
    holon.comes_to(watched, "a change before").await;
    tokio::time::sleep(RESTS).await;

    let copy = real.join("copy");
    let goes = match back {
        Back::AnotherFolderAbove => &above,
        Back::TheSameFolder | Back::AnotherFolder | Back::AnotherFolderAtOnce => &vault,
    };
    copy_folder(goes, &copy);
    std::fs::rename(goes, &aside).expect("the vault goes");
    if let Back::AnotherFolderAtOnce | Back::AnotherFolderAbove = back {
        std::fs::rename(&copy, goes).expect("the copy comes");
    } else {
        stays_away(&holon, &vault, rows_of(watched).len()).await;
    }
    match back {
        Back::TheSameFolder => std::fs::rename(&aside, &vault).expect("the vault comes"),
        Back::AnotherFolder => copy_folder(&aside, &vault),
        Back::AnotherFolderAtOnce | Back::AnotherFolderAbove => {}
    }

    // At once: the listing after the arming has to find these.
    let changed: &[Page] = &[
        FOLDER,
        INNER_THERE,
        STAYS,
        CHANGES_THERE,
        ONLY_MAIN,
        ONLY_OTHER,
    ];
    write_files(&vault, &[INNER_THERE, ONLY_OTHER]);
    if back == Back::AnotherFolderAbove {
        // The watcher is still at the old folder, and each folder that it tells
        // of asks for a listing.
        std::fs::create_dir(aside.join("vault/asks")).expect("make a folder");
    }
    let all = rows_of(watched).len();
    let at = "changes with the return";
    let first = holon.comes_within(HEARD, all, changed, at).await;
    tokio::time::sleep(RESTS).await;
    println!("VF back: told {:?}", holon.notices());
    assert_eq!(files_in(&vault), files_of(changed), "Holon changed files");

    // At rest: only a watcher tells these so soon.
    let last: &[Page] = &[
        FOLDER,
        INNER,
        STAYS,
        CHANGES_THERE,
        ONLY_MAIN,
        ONLY_OTHER,
        NEW,
    ];
    write_files(&vault, &[INNER, NEW]);
    let at = "changes after the return";
    let second = holon
        .comes_within(HEARD, rows_of(changed).len(), last, at)
        .await;
    println!(
        "VF RESULT loro {loro}, {back:?}: {} ms with the return, {} ms after it",
        first.as_millis(),
        second.as_millis()
    );
    tokio::time::sleep(RESTS).await;
    assert_eq!(files_in(&vault), files_of(last), "Holon changed files");
    let told = holon.notices();
    println!("VF end: told {told:?}");
    let unwatched = |notice: &String| notice.contains("Holon is not told");
    assert!(!told.iter().any(unwatched), "{told:#?}");
    holon.stop().await;
}

async fn stays_away(holon: &Holon, vault: &Path, all: usize) {
    let began = Instant::now();
    let mut fewest = usize::MAX;
    while began.elapsed() < Duration::from_secs(20) {
        fewest = fewest.min(holon.rows().await.len());
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!("VF away: at least {fewest} of {all} rows stay");
    println!("VF away: told {:?}", holon.notices());
    assert_eq!(fewest, all, "rows left Holon with the folder");
    if vault.exists() {
        println!(
            "VF away: Holon made the folder again: {:?}",
            files_in(vault)
        );
        std::fs::rename(vault, vault.with_file_name("made-by-holon")).expect("take it away");
    }
}

/// The page comes in whole and its file stays, although an image of it cannot
/// be read; a notice names the image until it can.
async fn an_image_cannot_be_read(loro: bool) {
    use std::os::unix::fs::PermissionsExt;
    const IMAGE: &str = "img/zq.png";
    const TEXT: &str = "#+ID: own-picture\n\
        * with a picture zq\n:PROPERTIES:\n:ID: own-picture-0\n:END:\n[[file:img/zq.png]]\n\
        * below zq\n:PROPERTIES:\n:ID: own-picture-1\n:END:\n";
    let place = tempfile::tempdir().expect("a place");
    let real = place.path().canonicalize().expect("a real path");
    let (vault, state) = (real.join("vault"), real.join("state"));
    std::fs::create_dir_all(vault.join("img")).expect("make the folder");
    std::fs::create_dir(&state).expect("make the folder");
    let (image, page) = (vault.join(IMAGE), vault.join("Picture zq.org"));
    std::fs::write(&image, "bytes").expect("write the image");
    let rights = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&image, mode).expect("change the rights");
    };
    rights(0o000);
    assert!(std::fs::read(&image).is_err(), "this user reads each file");
    std::fs::write(&page, TEXT).expect("write the page");
    let holon = Holon::start(&vault, &state, loro).await;
    let names_it = || holon.notices().iter().any(|notice| notice.contains(IMAGE));
    let mut texts = ["Picture zq", "with a picture zq", IMAGE, "below zq"];
    texts.sort();
    let began = Instant::now();
    loop {
        let rows = holon.rows().await;
        let mut has: Vec<_> = rows.iter().map(|(_, text)| text.as_str()).collect();
        has.sort();
        if has == texts && names_it() {
            break;
        }
        let told = holon.notices();
        assert!(
            began.elapsed() < Duration::from_secs(60),
            "Holon has {rows:#?}, tells {told:#?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(RESTS).await;
    println!("VF image: told {:?}", holon.notices());
    assert!(names_it(), "the notice does not stay");
    assert_eq!(std::fs::read_to_string(&page).expect("read"), TEXT);
    rights(0o644);
    let began = Instant::now();
    while names_it() {
        let told = holon.notices();
        assert!(began.elapsed() < Duration::from_secs(120), "told {told:#?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!(
        "VF image: the notice went after {} ms",
        began.elapsed().as_millis()
    );
    let bytes: Vec<_> = holon.images.0.lock().unwrap().values().cloned().collect();
    assert_eq!(bytes, [b"bytes"], "the bytes in Holon");
    holon.stop().await;
}

macro_rules! cases {
    ($($name:ident: $case:expr;)*) => {$(
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            $case.await;
        }
    )*};
}

cases! {
    git_switches_in_the_vault_sql: git_switches(false, Layout::VaultIsRepository, false);
    git_switches_in_the_vault_loro: git_switches(true, Layout::VaultIsRepository, false);
    git_switches_slowly_in_the_vault_sql: git_switches(false, Layout::VaultIsRepository, true);
    git_switches_slowly_above_the_vault_loro: git_switches(true, Layout::VaultBelowRepository, true);
    git_switches_slowly_in_a_linked_worktree_sql: git_switches(false, Layout::LinkedWorktree, true);
    git_switches_slowly_in_a_linked_worktree_loro: git_switches(true, Layout::LinkedWorktree, true);
    an_image_cannot_be_read_sql: an_image_cannot_be_read(false);
    an_image_cannot_be_read_loro: an_image_cannot_be_read(true);
    the_vault_goes_and_comes_sql: the_vault_goes_and_comes(false, Back::TheSameFolder);
    the_vault_goes_and_comes_loro: the_vault_goes_and_comes(true, Back::TheSameFolder);
    the_vault_goes_and_another_folder_comes_sql: the_vault_goes_and_comes(false, Back::AnotherFolder);
    the_vault_goes_and_another_folder_comes_loro: the_vault_goes_and_comes(true, Back::AnotherFolder);
    another_folder_takes_the_place_of_the_vault_sql: the_vault_goes_and_comes(false, Back::AnotherFolderAtOnce);
    another_folder_takes_the_place_of_the_vault_loro: the_vault_goes_and_comes(true, Back::AnotherFolderAtOnce);
    another_folder_comes_above_the_vault_sql: the_vault_goes_and_comes(false, Back::AnotherFolderAbove);
    another_folder_comes_above_the_vault_loro: the_vault_goes_and_comes(true, Back::AnotherFolderAbove);
}
