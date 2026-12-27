//! TEMPORARY: the first line of a code block that a person types.
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_conditions::ConditionBus;
use holon_core::storage::types::StorageEntity;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_loro::share_credentials::ShareCredentials;

/// The texts are compared first, so that a refused stop does not hide them.
static NOT_STOPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn all_stopped() {
    assert!(
        !NOT_STOPPED.load(std::sync::atomic::Ordering::Relaxed),
        "a session did not stop"
    );
}

struct Session {
    engine: Arc<holon::api::BackendEngine>,
    injector: fluxdi::Injector,
    _session: Arc<holon_frontend::FrontendSession>,
    bus: Arc<ConditionBus>,
}

struct Device {
    vault: tempfile::TempDir,
    state: tempfile::TempDir,
}

impl Device {
    fn new(files: &[Case], block: bool) -> Self {
        let vault = tempfile::tempdir().expect("the vault");
        for case in files {
            std::fs::write(vault.path().join(case.file()), case.text(block))
                .expect("write the page");
        }
        Self {
            vault,
            state: tempfile::tempdir().expect("the state"),
        }
    }

    async fn boot(&self) -> Session {
        let state = self.state.path();
        let credentials = Arc::new(ShareCredentials::in_memory(&state.to_string_lossy()));
        let bus = Arc::new(ConditionBus::new());
        let config = HolonConfig {
            db_path: Some(state.join("holon.db")),
            vault: VaultConfig {
                root: Some(self.vault.path().to_path_buf()),
            },
            ..Default::default()
        };
        let (session, engine, injector) = crate::isolated_boot::new_from_config_with_di(
            config,
            SessionConfig::new(
                holon_api::UiInfo::permissive(),
                Arc::new(holon_api::SystemClock),
            ),
            state.to_path_buf(),
            HashSet::new(),
            bus.clone(),
            move |injector| {
                injector.override_provider::<ShareCredentials>(fluxdi::Provider::root(move |_| {
                    credentials.clone()
                }));
                Ok(())
            },
            |injector| injector.clone(),
        )
        .await
        .expect("a session");
        Session {
            engine,
            injector,
            _session: session,
            bus,
        }
    }
}

impl Session {
    async fn op(&self, entity: &str, name: &str, params: &[(&str, &str)]) -> Option<Value> {
        let params: StorageEntity = params
            .iter()
            .map(|(k, v)| ((*k).into(), Value::String((*v).into())))
            .collect();
        self.engine
            .execute_operation(&EntityName::new(entity), name, params, OpOrigin::User)
            .await
            .unwrap_or_else(|e| panic!("{entity}.{name}: {e:#}"))
            .response
    }

    async fn row(&self, id: &str) -> String {
        let sql = format!("SELECT content FROM block_raw WHERE id = '{id}'");
        let rows = self
            .engine
            .db_handle()
            .query(&sql, HashMap::new())
            .await
            .expect("the row");
        rows[0]["content"].as_string().expect("a text").to_string()
    }

    /// Writes the whole text of the row and the word. Returns the row's text.
    async fn sets(&self, id: &str, word: &str) -> String {
        let old = self.row(id).await;
        self.op(
            "block",
            "set_field",
            &[
                ("id", id),
                ("field", "content"),
                ("value", &format!("{old} {word}")),
            ],
        )
        .await;
        old
    }

    /// The sync hears of a change within the seconds. Then it comes to rest.
    async fn rests(&self, seconds: u64) {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        let sync = self
            .injector
            .resolve_async::<holon_app::file_sync::FileSyncStarted>()
            .await;
        tokio::time::timeout(Duration::from_secs(240), sync.handle.wait_at_rest())
            .await
            .expect("the file sync comes to rest")
            .expect("the file sync runs");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    async fn stop(self) {
        if let Err(e) = holon_app::shutdown_session(&self.injector).await {
            println!("SRC NOT STOPPED | {e:?}");
            NOT_STOPPED.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

const HEADS: [(&str, &str); 14] = [
    ("both", "#+begin_src python -n :var a=1 :var b=2\n"),
    ("n", "#+begin_src python -n\n"),
    ("r", "#+begin_src python -r\n"),
    ("vars", "#+begin_src python :var a=1 :var b=2\n"),
    ("words", "#+begin_src python foo bar\n"),
    (
        "results",
        "#+begin_src python :results output :exports both\n",
    ),
    (
        "above",
        "#+NAME: n1\n#+HEADER: :var c=3\n#+begin_src python :results output\n",
    ),
    ("bare", "#+begin_src\n"),
    ("nolang", "#+begin_src :var a=1 -n\n"),
    ("idlang", "#+begin_src :id ID\n"),
    ("idtwo", "#+begin_src  :id ID\n"),
    ("varid", "#+begin_src :var :id ID\n"),
    ("switchid", "#+begin_src python -n :id ID -r\n"),
    ("hasid", "#+begin_src python -n :id ID :var a=1 :var b=2\n"),
];
const PLACES: [(&str, &str); 4] = [
    ("withid", "* place\n:PROPERTIES:\n:ID: ID-place\n:END:\n"),
    ("noid", "* place\n"),
    ("nested", "* outer\n** place\n"),
    ("page", ""),
];

/// One page file with one code block and a last headline that Holon edits.
struct Case {
    name: String,
    head: String,
    place: String,
}

impl Case {
    fn all() -> Vec<Case> {
        let mut all = vec![];
        for (place, above) in PLACES {
            for (head, line) in HEADS {
                let name = format!("{place}-{head}");
                all.push(Case {
                    head: line.replace("ID", &format!("{name}-src")),
                    place: above
                        .replace("ID", &name)
                        .replace(&format!(":{name}:"), ":ID:"),
                    name,
                });
            }
        }
        all
    }
    fn file(&self) -> String {
        format!("{}.org", self.name)
    }
    fn text(&self, block: bool) -> String {
        let name = &self.name;
        let block = if block {
            format!("{}x = '{name}'\n#+end_src\n", self.head)
        } else {
            String::new()
        };
        format!(
            "#+ID: {name}-page\n{}{block}* last\n:PROPERTIES:\n:ID: {name}-last\n:END:\n",
            self.place
        )
    }
}

/// Prints each file that is not the one of the look before.
fn look(when: &str, device: &Device, cases: &[Case], seen: &mut HashMap<String, String>) {
    for case in cases {
        let text =
            std::fs::read_to_string(device.vault.path().join(case.file())).expect("the page file");
        if seen.get(&case.name) != Some(&text) {
            println!("SRC {when} | {} | {text:?}", case.name);
            seen.insert(case.name.clone(), text);
        } else {
            println!("SRC {when} | {} | SAME", case.name);
        }
    }
}

async fn acts(typed: bool) {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .try_init();
    let how = if typed { "typed" } else { "there" };
    let cases = Case::all();
    let mut seen = HashMap::new();
    let device = Device::new(&cases, !typed);
    look(&format!("{how} 0 start"), &device, &cases, &mut seen);
    let s = device.boot().await;
    s.rests(15).await;
    if typed {
        look(&format!("{how} 1 loaded"), &device, &cases, &mut seen);
        for case in &cases {
            std::fs::write(device.vault.path().join(case.file()), case.text(true))
                .expect("the save");
        }
        look(&format!("{how} 2 saved"), &device, &cases, &mut seen);
        s.rests(20).await;
    }
    look(&format!("{how} 3 by itself"), &device, &cases, &mut seen);
    for case in &cases {
        s.sets(&format!("block:{}-last", case.name), "edited").await;
    }
    s.rests(20).await;
    look(
        &format!("{how} 4 another line edited in Holon"),
        &device,
        &cases,
        &mut seen,
    );
    for case in &cases {
        let sql = format!(
            "SELECT id FROM block_raw WHERE content LIKE 'x = ''{}''%'",
            case.name
        );
        let rows = s
            .engine
            .db_handle()
            .query(&sql, HashMap::new())
            .await
            .expect("the code block");
        let ids: Vec<&str> = rows
            .iter()
            .map(|r| r["id"].as_string().expect("an id"))
            .collect();
        println!("SRC {how} ids | {} | {ids:?}", case.name);
        assert_eq!(ids.len(), 1, "{}", case.name);
        s.sets(ids[0], "# more").await;
    }
    s.rests(20).await;
    look(
        &format!("{how} 5 the code edited in Holon"),
        &device,
        &cases,
        &mut seen,
    );
    for notice in s.bus.current() {
        println!("SRC {how} notice | {notice:?}");
    }
    let sql = "SELECT id, source_language FROM block_raw WHERE content LIKE 'x = ''%-bare''%'";
    for row in s
        .engine
        .db_handle()
        .query(sql, HashMap::new())
        .await
        .expect("the bare blocks")
    {
        println!("SRC {how} bare language | {row:?}");
    }
    s.stop().await;
    look(
        &format!("{how} 6 after the quit"),
        &device,
        &cases,
        &mut seen,
    );
    let s = device.boot().await;
    s.rests(15).await;
    look(&format!("{how} 7 second start"), &device, &cases, &mut seen);
    s.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typed_while_it_runs() {
    acts(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn there_before_the_start() {
    acts(false).await;
}

/// What a person does in an editor with an old page.
const EDITS: [&str; 4] = ["elsewhere", "typed", "deleted", "cut"];
const ABOVE: &str = "#+begin_src sh -v\nabove\n#+end_src\n";
const OLD_FILES: [&str; 2] = ["srcline-old-vault.tar.gz", "srcline-old-state.tar.gz"];

fn old_cases() -> Vec<Case> {
    let mut all = vec![];
    for edit in EDITS {
        for mut case in Case::all() {
            if [
                "both", "n", "above", "hasid", "bare", "idlang", "idtwo", "varid", "switchid",
            ]
            .iter()
            .any(|head| case.name.ends_with(&format!("-{head}")))
            {
                let name = format!("{edit}-{}", case.name);
                case.head = case.head.replace(&case.name, &name);
                case.place = case.place.replace(&case.name, &name);
                if edit == "deleted" {
                    case.place.push_str(ABOVE);
                }
                case.name = name;
                all.push(case);
            }
        }
    }
    all
}

/// The text after the edit: the block without the lines above it, and its new
/// place.
fn edited(case: &Case, text: &str) -> String {
    let first = text
        .find(case.head.split([' ', '\n']).next().unwrap())
        .expect("the block");
    match case.name.split('-').next().unwrap() {
        "typed" => format!("{}{ABOVE}{}", &text[..first], &text[first..]),
        "deleted" => {
            // Its first line can have an id by now.
            let at = text
                .find(ABOVE.lines().next().unwrap())
                .expect("the block above");
            let end = at + text[at..].find("#+end_src\n").expect("its end") + "#+end_src\n".len();
            format!("{}{}", &text[..at], &text[end..])
        }
        "cut" => {
            let end =
                first + text[first..].find("#+end_src\n").expect("the end") + "#+end_src\n".len();
            format!("{}{}{}", &text[..first], &text[end..], &text[first..end])
        }
        _ => text.to_string(),
    }
}

async fn old_acts(who: &str, device: &Device, cases: &[Case], seen: &mut HashMap<String, String>) {
    let s = device.boot().await;
    s.rests(20).await;
    look(&format!("{who} 1 nobody edits"), device, cases, seen);
    for page in &several() {
        let text =
            std::fs::read_to_string(device.vault.path().join(page.file())).expect("the page file");
        println!(
            "SRC {who} 1 nobody edits | {} | {}",
            page.name,
            if text == page.text() {
                "SAME"
            } else {
                text.as_str()
            }
        );
    }
    println!(
        "SRC {who} 1 nobody edits | {} files | {} notices",
        s_files(device),
        s.bus.current().len()
    );
    for case in cases {
        let path = device.vault.path().join(case.file());
        let text = std::fs::read_to_string(&path).expect("the page file");
        let new = edited(case, &text);
        if new != text {
            std::fs::write(&path, &new).expect("the save");
        }
        seen.insert(case.name.clone(), new);
    }
    for page in &several() {
        page.act(&s, device).await;
    }
    s.rests(20).await;
    look(
        &format!("{who} 2 edited in the editor"),
        device,
        cases,
        seen,
    );
    for page in &several() {
        page.judge(&format!("{who} 2 after the act"), device);
    }
    for case in cases {
        s.sets(&format!("block:{}-last", case.name), "edited").await;
    }
    for page in &several() {
        s.sets(&format!("block:{}-last", page.name), "edited").await;
    }
    s.rests(20).await;
    for page in &several() {
        page.judge(&format!("{who} 3 another line edited in Holon"), device);
    }
    look(
        &format!("{who} 3 another line edited in Holon"),
        device,
        cases,
        seen,
    );
    for notice in s.bus.current() {
        println!("SRC {who} notice | {notice:?}");
    }
    s.stop().await;
}

/// Makes the store for `old_store_is_opened`, and shows the same acts with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_store_is_made() {
    let cases = old_cases();
    let mut seen = HashMap::new();
    let device = Device::new(&cases, true);
    for page in &several() {
        std::fs::write(device.vault.path().join(page.file()), page.text()).expect("write the page");
    }
    look("make 0 start", &device, &cases, &mut seen);
    let s = device.boot().await;
    s.rests(20).await;
    let rows = s
        .engine
        .db_handle()
        .query(
            "SELECT id FROM block_raw WHERE content LIKE 'x = %' ORDER BY id",
            HashMap::new(),
        )
        .await
        .expect("the code blocks");
    println!(
        "SRC make ids | {:?}",
        rows.iter()
            .map(|r| r["id"].as_string().unwrap())
            .collect::<Vec<_>>()
    );
    s.stop().await;
    look("make 1 stopped", &device, &cases, &mut seen);
    for (name, dir) in OLD_FILES
        .iter()
        .zip([device.vault.path(), device.state.path()])
    {
        let pack =
            format!("echo BEGIN-{name}; tar -cf - . | gzip -9 | base64 -w 160; echo END-{name}");
        let out = std::process::Command::new("sh")
            .args(["-c", &pack])
            .current_dir(dir)
            .output()
            .expect("tar");
        assert!(out.status.success());
        println!("{}", String::from_utf8(out.stdout).unwrap());
    }
    old_acts("same", &device, &cases, &mut seen).await;
}

/// The device with a store that another program made.
fn device_of(files: [&str; 2]) -> Device {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .try_init();
    let device = Device::new(&[], true);
    for (name, dir) in files.iter().zip([device.vault.path(), device.state.path()]) {
        let from =
            std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").expect("the crate folder"))
                .join("tests")
                .join(name);
        assert!(
            std::process::Command::new("tar")
                .arg("-xzf")
                .arg(from)
                .arg("-C")
                .arg(dir)
                .status()
                .expect("tar")
                .success()
        );
    }
    device
}

/// The pages of [`old_cases`] that the store has.
fn cases_of(device: &Device) -> Vec<Case> {
    let mut cases = old_cases();
    cases.retain(|case| device.vault.path().join(case.file()).exists());
    println!("SRC pages with one block in the old store: {}", cases.len());
    assert!(cases.len() >= 80);
    cases
}

/// Whether `new` is `old`, or `old` with ` :id <id>` added to first lines of
/// code blocks.
fn only_ids_added(old: &str, new: &str) -> bool {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.split('\n').collect(), new.split('\n').collect());
    old.len() == new.len()
        && old.iter().zip(&new).all(|(old, new)| {
            old == new
                || (old.starts_with("#+begin_src ")
                    && !old.contains(":id ")
                    && new
                        .strip_prefix(old)
                        .and_then(|rest| rest.strip_prefix(" :id "))
                        .is_some_and(|id| !id.contains(' ')))
        })
}

fn words(line: &str) -> Vec<String> {
    let mut words: Vec<String> = line
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    words.sort();
    words
}

/// Whether only lines that main wrote for a code block are other ones: each
/// first line is the typed line again, with the id that main's line has and
/// with each word of it, and each last line has the typed letters again.
fn only_typed_words_back(old: &str, new: &str, typed: &[String]) -> bool {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.split('\n').collect(), new.split('\n').collect());
    old.len() == new.len()
        && old.iter().zip(&new).all(|(old, new)| {
            if old == new {
                return true;
            }
            if *old == "#+END_SRC" {
                return *new == "#+end_src";
            }
            let Some((_, rest)) = old
                .strip_prefix("#+BEGIN_SRC ")
                .and_then(|line| line.split_once(":id "))
            else {
                return false;
            };
            let id = rest.split(' ').next().unwrap();
            let mut left = words(new);
            let none_gone = words(old).iter().all(|word| {
                left.iter()
                    .position(|w| w == word)
                    .map(|at| left.remove(at))
                    .is_some()
            });
            none_gone && typed.iter().any(|line| *new == format!("{line} :id {id}"))
        })
}

/// Main had refused the last save of these pages and taken in half of it: its
/// store has the code twice before the first start, and no text says which one
/// the person wants. Holon shows both and tells it. Card: "Pair the lines of a
/// page again when the old program had refused its last save".
const REFUSED_BY_MAIN: [&str; 2] = ["above-noid-bare", "above-page-results"];

/// The first lines of the code blocks as the person typed them on this page.
fn typed_lines(name: &str) -> Vec<String> {
    let blocks: Vec<String> = match (
        rewritten_cases().into_iter().find(|case| case.name == name),
        rewritten_several()
            .into_iter()
            .find(|page| page.name == name),
    ) {
        (Some(case), _) => vec![case.head, ABOVE.to_string()],
        (_, Some(page)) => page.blocks(),
        _ => vec![NO_PAGE_ID.to_string()],
    };
    blocks
        .iter()
        .map(|block| {
            block
                .lines()
                .find(|line| line.starts_with("#+begin_src"))
                .expect("a first line")
                .to_string()
        })
        .collect()
}

/// Two starts with a store of another program, and nobody edits.
async fn two_starts(who: &str, files: [&str; 2]) {
    let device = device_of(files);
    let cases = cases_of(&device);
    let pages: Vec<(String, String)> = cases
        .iter()
        .map(|c| (c.name.clone(), c.file()))
        .chain(several().iter().map(|p| (p.name.clone(), p.file())))
        .collect();
    let texts = || -> Vec<String> {
        pages
            .iter()
            .map(|(_, file)| {
                std::fs::read_to_string(device.vault.path().join(file)).expect("the page file")
            })
            .collect()
    };
    let written_at = || -> Vec<std::time::SystemTime> {
        pages
            .iter()
            .map(|(_, file)| {
                std::fs::metadata(device.vault.path().join(file))
                    .expect("the page file")
                    .modified()
                    .expect("a time")
            })
            .collect()
    };
    let mut before = texts();
    let mut times = written_at();
    let mut blocks_before: Option<Vec<String>> = None;
    let mut wrong = vec![];
    for start in 1..=2 {
        let s = device.boot().await;
        s.rests(20).await;
        let sql = "SELECT id, parent_id, content FROM block_raw WHERE content_type = 'source' ORDER BY id";
        let rows = s
            .engine
            .db_handle()
            .query(sql, HashMap::new())
            .await
            .expect("the code blocks");
        let blocks: Vec<String> = rows
            .iter()
            .map(|r| {
                ["id", "parent_id", "content"]
                    .map(|c| r[c].as_string().expect("a text").trim().to_string())
                    .join(" < ")
            })
            .collect();
        for block in &blocks {
            println!("SRC {who} start {start} block | {block}");
        }
        for case in &cases {
            let count = blocks
                .iter()
                .filter(|b| b.ends_with(&format!("x = '{}'", case.name)))
                .count();
            if count != 1 {
                wrong.push(format!("start {start} {}: {count} blocks", case.name));
            }
        }
        for notice in s.bus.current() {
            println!("SRC {who} start {start} notice | {notice:?}");
        }
        s.stop().await;
        let after = texts();
        for (((name, _), old), new) in pages.iter().zip(&before).zip(&after) {
            let good = old == new;
            println!(
                "SRC {who} start {start} | {name} | {}",
                if good {
                    "SAME".into()
                } else {
                    format!("CHANGED {old:?} -> {new:?}")
                }
            );
            if !good {
                wrong.push(format!("start {start} {name}: changed"));
            }
        }
        if blocks_before.as_ref().is_some_and(|b| *b != blocks) {
            wrong.push("the second start changed the blocks".into());
        }
        blocks_before = Some(blocks);
        let now = written_at();
        let again = now
            .iter()
            .zip(&times)
            .filter(|(now, old)| now != old)
            .count();
        println!("SRC {who} start {start} | {again} files written");
        if again > 0 {
            wrong.push(format!("start {start}: {again} files written"));
        }
        times = now;
        before = after;
    }
    // An editor puts a block above, then Holon edits another line and the code.
    let s = device.boot().await;
    s.rests(15).await;
    let id_of = async |case: &Case| -> Vec<String> {
        let sql = format!(
            "SELECT id FROM block_raw WHERE content LIKE 'x = ''{}''%'",
            case.name
        );
        let rows = s
            .engine
            .db_handle()
            .query(&sql, HashMap::new())
            .await
            .expect("the code block");
        rows.iter()
            .map(|r| r["id"].as_string().expect("an id").to_string())
            .collect()
    };
    let first = |text: &str, case: &Case| text.find(case.head.split([' ', '\n']).next().unwrap());
    let mut ids = vec![];
    for case in &cases {
        ids.push(id_of(case).await);
        let path = device.vault.path().join(case.file());
        let text = std::fs::read_to_string(&path).expect("the page file");
        let Some(at) = first(&text, case) else {
            wrong.push(format!("edit {}: no first line", case.name));
            continue;
        };
        std::fs::write(&path, format!("{}{ABOVE}{}", &text[..at], &text[at..])).expect("the save");
    }
    s.rests(25).await;
    for (case, ids) in cases.iter().zip(&ids) {
        if id_of(case).await != *ids || ids.len() != 1 {
            wrong.push(format!(
                "edit {}: {ids:?} is now {:?}",
                case.name,
                id_of(case).await
            ));
            continue;
        }
        s.sets(&format!("block:{}-last", case.name), "edited").await;
        s.sets(&ids[0], "# more").await;
    }
    s.rests(25).await;
    s.stop().await;
    for (case, old) in cases.iter().zip(&before) {
        let new =
            std::fs::read_to_string(device.vault.path().join(case.file())).expect("the page file");
        let Some(at) = first(old, case) else { continue };
        let code = format!("x = '{}'", case.name);
        let rest = old[at..]
            .replacen(&code, &format!("{code} # more"), 1)
            .replacen("* last", "* last edited", 1);
        let want = format!("{}{ABOVE}{rest}", &old[..at]);
        let good = only_ids_added(&want, &new);
        println!(
            "SRC {who} edits | {} | {}",
            case.name,
            if good {
                "GOOD".into()
            } else {
                format!("BAD {want:?} -> {new:?}")
            }
        );
        if !good {
            wrong.push(format!("edit {}: file", case.name));
        }
    }
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    all_stopped();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn main_store_two_starts() {
    two_starts("twomain", OLD_FILES).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_store_is_opened() {
    let mut seen = HashMap::new();
    let device = device_of(OLD_FILES);
    let cases = cases_of(&device);
    look("new 0 start", &device, &cases, &mut seen);
    old_acts("new", &device, &cases, &mut seen).await;
}

fn s_files(device: &Device) -> usize {
    std::fs::read_dir(device.vault.path())
        .expect("the vault")
        .count()
}

/// A page with three code blocks without ids; the first two have the same code.
struct Several {
    name: String,
    act: &'static str,
    heading_has_id: bool,
}

const FIRSTS: [&str; 3] = [
    "#+begin_src python -n",
    "#+begin_src python -r",
    "#+begin_src python -n :var a=1 :var b=2",
];

fn several() -> Vec<Several> {
    let acts = [
        "file_adds",
        "file_deletes",
        "file_moves",
        "holon_adds",
        "holon_deletes",
        "holon_moves",
    ];
    let all = acts
        .into_iter()
        .flat_map(|act| [true, false].map(|has| (act, has)));
    all.map(|(act, heading_has_id)| Several {
        name: format!("several-{act}-{heading_has_id}"),
        act,
        heading_has_id,
    })
    .collect()
}

impl Several {
    fn file(&self) -> String {
        format!("{}.org", self.name)
    }
    fn code(&self, nth: usize) -> String {
        format!(
            "{} {}\n",
            if nth == 2 { "other" } else { "same" },
            self.name
        )
    }
    fn blocks(&self) -> Vec<String> {
        (0..3)
            .map(|n| format!("{}\n{}#+end_src\n", FIRSTS[n], self.code(n)))
            .collect()
    }
    fn text(&self) -> String {
        let name = &self.name;
        let drawer = if self.heading_has_id {
            format!(":PROPERTIES:\n:ID: {name}-place\n:END:\n")
        } else {
            String::new()
        };
        format!(
            "#+ID: {name}-page\n* place {name}\n{drawer}{}* last\n:PROPERTIES:\n:ID: {name}-last\n:END:\n",
            self.blocks().concat()
        )
    }
    async fn ids(&self, s: &Session, content: &str) -> Vec<(String, String)> {
        let sql = format!(
            "SELECT id, parent_id FROM block_raw WHERE content LIKE '{content} {}%' ORDER BY sort_key",
            self.name
        );
        let rows = s
            .engine
            .db_handle()
            .query(&sql, HashMap::new())
            .await
            .expect("the code blocks");
        rows.iter()
            .map(|r| {
                (
                    r["id"].as_string().unwrap().to_string(),
                    r["parent_id"].as_string().unwrap().to_string(),
                )
            })
            .collect()
    }
    async fn act(&self, s: &Session, device: &Device) {
        let path = device.vault.path().join(self.file());
        let text = std::fs::read_to_string(&path).expect("the page file");
        // The file can have ids by now, so its own blocks are taken.
        let at = text
            .find("#+")
            .and_then(|_| text.to_ascii_lowercase().find("#+begin_src"))
            .expect("the first block");
        let end = text.find("* last").expect("the last line");
        let blocks: Vec<&str> = text[at..end].split_inclusive("#+end_src\n").collect();
        assert_eq!(blocks.len(), 3, "{text:?}");
        let save = |blocks: String| {
            std::fs::write(&path, format!("{}{blocks}{}", &text[..at], &text[end..]))
                .expect("the save")
        };
        match self.act {
            "file_adds" => save(format!("{ABOVE}{}", blocks.concat())),
            "file_deletes" => save(blocks[1..].concat()),
            "file_moves" => save([blocks[2], blocks[0], blocks[1]].concat()),
            _ => {
                let same = self.ids(s, "same").await;
                assert_eq!(same.len(), 2, "{same:?}");
                let parent = same[0].1.as_str();
                match self.act {
                    "holon_adds" => {
                        let id = format!("block:{}-new", self.name);
                        s.op(
                            "block",
                            "create",
                            &[
                                ("id", &id),
                                ("parent_id", parent),
                                ("content", "added"),
                                ("content_type", "source"),
                                ("source_language", "sh"),
                            ],
                        )
                        .await;
                        s.op("block", "move_block", &[("id", &id), ("parent_id", parent)])
                            .await;
                    }
                    "holon_deletes" => {
                        s.op("block", "delete", &[("id", &same[0].0)]).await;
                    }
                    _ => {
                        let other = self.ids(s, "other").await;
                        s.op(
                            "block",
                            "move_block",
                            &[("id", &other[0].0), ("parent_id", parent)],
                        )
                        .await;
                    }
                }
            }
        }
    }
    /// Says of each block of the page whether its first line is the one typed.
    fn judge(&self, when: &str, device: &Device) {
        let text =
            std::fs::read_to_string(device.vault.path().join(self.file())).expect("the page file");
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| {
                l.to_ascii_lowercase().starts_with("#+begin_src ")
                    && l.split_whitespace().nth(1) != Some("sh")
            })
            .collect();
        let want: &[usize] = match self.act {
            "file_adds" | "holon_adds" => &[0, 1, 2],
            "file_deletes" | "holon_deletes" => &[1, 2],
            _ => &[2, 0, 1],
        };
        let kept = |got: &str, first: &str| {
            got.strip_prefix(first).is_some_and(|rest| {
                rest.is_empty()
                    || rest
                        .strip_prefix(" :id ")
                        .is_some_and(|id| !id.contains(' '))
            })
        };
        let good = lines.len() == want.len()
            && lines.iter().zip(want).all(|(got, n)| kept(got, FIRSTS[*n]));
        println!(
            "SRC {when} | {} | {} | {text:?}",
            self.name,
            if good {
                "FIRST LINES KEPT"
            } else {
                "FIRST LINES CHANGED"
            }
        );
    }
}

/// The page, the first line and a field; `field` changes from `old` to `new` in
/// Holon.
struct Change {
    name: &'static str,
    head: &'static str,
    line: &'static str,
    field: &'static str,
    value: &'static str,
    old: &'static str,
    new: &'static str,
}

const CHANGES: [Change; 6] = [
    Change {
        name: "args",
        head: "python :id ID :results output",
        line: "src",
        field: "_source_header_args",
        value: "{\"results\":\"value\"}",
        old: ":results output",
        new: ":results value",
    },
    Change {
        name: "ownarg",
        head: "python :id ID :colour red",
        line: "src",
        field: "colour",
        value: "blue",
        old: ":colour red",
        new: ":colour blue",
    },
    Change {
        name: "code",
        head: "python :id ID",
        line: "src",
        field: "content",
        value: "changed = 1",
        old: "x = 'code'",
        new: "changed = 1",
    },
    Change {
        name: "codenoid",
        head: "python",
        line: "",
        field: "content",
        value: "changed = 1",
        old: "x = 'codenoid'",
        new: "changed = 1",
    },
    Change {
        name: "headtext",
        head: "python :id ID",
        line: "place",
        field: "content",
        value: "place changed",
        old: "* place\n",
        new: "* place changed\n",
    },
    Change {
        name: "headprop",
        head: "python :id ID",
        line: "place",
        field: "colour",
        value: "blue",
        old: "headprop-place\n",
        new: "headprop-place\n:colour: blue\n",
    },
];

/// A change in Holon is the only change of the file, but for the letters of the
/// block's two lines.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_field_changed_in_holon_is_written() {
    let device = Device::new(&[], true);
    let path = |change: &Change| device.vault.path().join(format!("{}.org", change.name));
    let read = |change: &Change| std::fs::read_to_string(path(change)).expect("the page file");
    for change in &CHANGES {
        let name = change.name;
        let head = change.head.replace("ID", &format!("{name}-src"));
        std::fs::write(path(change), format!("#+ID: {name}-page\n* place\n:PROPERTIES:\n:ID: {name}-place\n:END:\n#+begin_src {head}\nx = '{name}'\n#+end_src\n* last\n:PROPERTIES:\n:ID: {name}-last\n:END:\n")).expect("write the page");
    }
    let s = device.boot().await;
    s.rests(20).await;
    let before: Vec<String> = CHANGES.iter().map(&read).collect();
    for change in &CHANGES {
        let id = match change.line {
            "" => {
                let sql = format!(
                    "SELECT id FROM block_raw WHERE content LIKE 'x = ''{}''%'",
                    change.name
                );
                let rows = s
                    .engine
                    .db_handle()
                    .query(&sql, HashMap::new())
                    .await
                    .expect("the code block");
                assert_eq!(rows.len(), 1, "{}", change.name);
                rows[0]["id"].as_string().expect("an id").to_string()
            }
            line => format!("block:{}-{line}", change.name),
        };
        s.op(
            "block",
            "set_field",
            &[
                ("id", &id),
                ("field", change.field),
                ("value", change.value),
            ],
        )
        .await;
    }
    s.rests(25).await;
    s.stop().await;
    let letters = |text: &str| {
        text.replace("#+BEGIN_SRC", "#+begin_src")
            .replace("#+END_SRC", "#+end_src")
    };
    let mut wrong = vec![];
    for (change, before) in CHANGES.iter().zip(&before) {
        assert_eq!(before.matches(change.old).count(), 1, "{before:?}");
        let (want, got) = (
            before.replace(change.old, change.new),
            letters(&read(change)),
        );
        println!(
            "SRC field | {} | {}",
            change.name,
            if got == want {
                "WRITTEN".into()
            } else {
                format!("WRONG {want:?} -> {got:?}")
            }
        );
        if got != want {
            wrong.push(change.name);
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
    all_stopped();
}

/// A heading with a code block is cut from page A and pasted into page B in an
/// editor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cut_into_another_page() {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .try_init();
    let device = Device::new(&[], true);
    let mut all = vec![];
    for (head, line) in [
        ("n", "#+begin_src python -n\n"),
        ("bare", "#+begin_src\n"),
        ("idlang", "#+begin_src :id x\n"),
        ("plain", "#+begin_src python :var a=1\n"),
        ("control", "#+begin_src python :id ID-src\n"),
    ] {
        for a_first in [true, false] {
            for wait in [0, 10] {
                let name = format!("cut-{head}-{a_first}-{wait}");
                all.push((name.clone(), line.replace("ID", &name), a_first, wait));
            }
        }
    }
    let path = |name: &str, page: &str| device.vault.path().join(format!("{name}-{page}.org"));
    let keeps = |name: &str, page: &str| {
        format!(
            "#+ID: {name}-{page}-page\n* keeps\n:PROPERTIES:\n:ID: {name}-{page}-keeps\n:END:\n"
        )
    };
    let read =
        |name: &str, page: &str| std::fs::read_to_string(path(name, page)).expect("the page file");
    for (name, head, ..) in &all {
        std::fs::write(path(name, "a"), format!("{}* moved\n:PROPERTIES:\n:ID: {name}-moved\n:END:\n{head}code {name}.\n#+end_src\n", keeps(name, "a"))).expect("write the page");
        std::fs::write(path(name, "b"), keeps(name, "b")).expect("write the page");
    }
    let s = device.boot().await;
    s.rests(20).await;
    let saves: Vec<_> = all
        .iter()
        .map(|(name, _, a_first, wait)| {
            let old = read(name, "a");
            let at = old.find("* moved").expect("the heading");
            let mut saves = [
                (path(name, "a"), old[..at].to_string()),
                (
                    path(name, "b"),
                    format!("{}{}", read(name, "b"), &old[at..]),
                ),
            ];
            if !a_first {
                saves.reverse();
            }
            (saves, *wait)
        })
        .collect();
    for (saves, wait) in &saves {
        std::fs::write(&saves[0].0, &saves[0].1).expect("the save");
        if *wait == 0 {
            std::fs::write(&saves[1].0, &saves[1].1).expect("the save");
        }
    }
    tokio::time::sleep(Duration::from_secs(10)).await;
    for (saves, wait) in &saves {
        if *wait > 0 {
            std::fs::write(&saves[1].0, &saves[1].1).expect("the save");
        }
    }
    s.rests(40).await;
    let mut wrong = vec![];
    for (name, ..) in &all {
        let sql = format!("SELECT id, parent_id FROM block_raw WHERE content LIKE 'code {name}.%'");
        let rows = s
            .engine
            .db_handle()
            .query(&sql, HashMap::new())
            .await
            .expect("the code blocks");
        let rows: Vec<String> = rows
            .iter()
            .map(|r| {
                format!(
                    "{} < {}",
                    r["id"].as_string().unwrap(),
                    r["parent_id"].as_string().unwrap()
                )
            })
            .collect();
        let (a, b) = (read(name, "a"), read(name, "b"));
        let counts = [&a, &b].map(|text| text.matches(&format!("code {name}.")).count());
        println!("SRC cut | {name} | files a, b: {counts:?} | {rows:?} | {b:?}");
        if counts != [0, 1] || rows.len() != 1 {
            wrong.push(name.clone());
        }
    }
    for notice in s.bus.current() {
        println!("SRC cut notice | {notice:?}");
    }
    s.stop().await;
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// Main rewrote the first lines itself, before its store was packed.
const REWRITTEN_FILES: [&str; 2] = [
    "srcline-rewritten-vault.tar.gz",
    "srcline-rewritten-state.tar.gz",
];

/// Pages for: main only rewrote them; a block was added above; another line was
/// edited in Holon.
fn rewritten_cases() -> Vec<Case> {
    let mut all = vec![];
    for how in ["only", "above", "edited"] {
        for mut case in Case::all() {
            let name = format!("{how}-{}", case.name);
            case.head = case.head.replace(&case.name, &name);
            case.place = case.place.replace(&case.name, &name);
            case.name = name;
            all.push(case);
        }
    }
    // Main cannot stop with this page: it mints the id of the block twice.
    all.retain(|case| case.name != "above-nested-bare");
    all
}

/// Pages with three code blocks, one of which main adds, deletes or moves in
/// Holon: "rest" pages stay so, the line of an "edit" page is edited before our
/// first start, that of a "control" page while main still runs.
fn rewritten_several() -> Vec<Several> {
    let all = ["rest", "edit", "control"]
        .into_iter()
        .flat_map(|how| ["holon_adds", "holon_deletes", "holon_moves"].map(|act| (how, act)));
    all.map(|(how, act)| Several {
        name: format!("{how}-{act}"),
        act,
        heading_has_id: true,
    })
    .collect()
}

const NO_PAGE_ID: &str = "#+begin_src python -n :var a=1 :var b=2\nx = 'nopageid'\n#+end_src\n* last\n:PROPERTIES:\n:ID: nopageid-last\n:END:\n";

/// The first python line of the page with `-n 10` behind the language.
fn with_ten(text: &str) -> String {
    let at = text
        .to_ascii_lowercase()
        .find("#+begin_src python")
        .expect("a python block")
        + "#+begin_src python".len();
    format!("{} -n 10{}", &text[..at], &text[at..])
}

/// Waits until each page has its record of this program.
async fn all_recorded(who: &str, s: &Session, pages: &[String]) {
    let mut have = 0;
    for _ in 0..240 {
        let sql = "SELECT id FROM file_sync WHERE json_extract(record, '$.row.Record') IS NOT NULL";
        let rows = s
            .engine
            .db_handle()
            .query(sql, HashMap::new())
            .await
            .expect("the records");
        let ids: Vec<&str> = rows
            .iter()
            .map(|row| row["id"].as_string().expect("an id"))
            .collect();
        have = pages
            .iter()
            .filter(|page| {
                ids.iter().any(|id| {
                    id.trim_start_matches("file:").trim_start_matches('/') == format!("{page}.org")
                })
            })
            .count();
        if have == pages.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!(
        "SRC {who} | {have} of {} pages have their record",
        pages.len()
    );
    assert_eq!(have, pages.len(), "{who}: pages without a record");
    s.rests(5).await;
}

async fn print_rows(who: &str, s: &Session) {
    let sql = "SELECT id, parent_id, content, properties FROM block_raw WHERE content_type = 'source' ORDER BY content, id";
    for row in s
        .engine
        .db_handle()
        .query(sql, HashMap::new())
        .await
        .expect("the code blocks")
    {
        println!(
            "SRC {who} row | {:?} | {:?} < {:?} | {:?}",
            row["content"], row["id"], row["parent_id"], row["properties"]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewritten_store_is_opened() {
    let device = device_of(REWRITTEN_FILES);
    let several = rewritten_several()
        .into_iter()
        .map(|page| page.name)
        .filter(|name| !name.starts_with("edit-"));
    let cases: Vec<String> = rewritten_cases()
        .into_iter()
        .map(|case| case.name)
        .chain(several)
        .chain(["nopageid".to_string()])
        .collect();
    let path = |name: &String| device.vault.path().join(format!("{name}.org"));
    let texts = || -> Vec<String> {
        cases
            .iter()
            .map(|case| std::fs::read_to_string(path(case)).expect("the page file"))
            .collect()
    };
    let times = || -> Vec<std::time::SystemTime> {
        cases
            .iter()
            .map(|case| {
                std::fs::metadata(path(case))
                    .expect("the page file")
                    .modified()
                    .expect("a time")
            })
            .collect()
    };
    let mut before = texts();
    let mut wrong = 0;
    for step in [
        "1 first start",
        "2 second start",
        "3 another line edited in Holon",
    ] {
        let written_at = times();
        let s = device.boot().await;
        s.rests(15).await;
        all_recorded(&format!("Y3 {step}"), &s, &cases).await;
        if step.starts_with('3') {
            for case in &cases {
                s.sets(&format!("block:{case}-last"), "again").await;
            }
            let edited = || {
                texts()
                    .iter()
                    .filter(|text| {
                        text.lines().any(|line| {
                            line.starts_with("* last") && line.trim_end().ends_with(" again")
                        })
                    })
                    .count()
            };
            for _ in 0..180 {
                if edited() == cases.len() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            println!(
                "SRC Y3 {step} | the edit is in the file on {} of {} pages",
                edited(),
                cases.len()
            );
            wrong += cases.len() - edited();
            s.rests(5).await;
        }
        let mut doubled = 0;
        for case in cases
            .iter()
            .filter(|case| !case.starts_with("rest-") && !case.starts_with("control-"))
        {
            let sql = format!(
                "SELECT id FROM block_raw WHERE content_type = 'source' AND content LIKE 'x = ''{case}''%'"
            );
            let rows = s
                .engine
                .db_handle()
                .query(&sql, HashMap::new())
                .await
                .expect("the code block");
            let want = if REFUSED_BY_MAIN.contains(&case.as_str()) {
                2
            } else {
                1
            };
            if rows.len() != want {
                doubled += 1;
                println!("SRC Y3 {step} | {case} | {} ROWS {rows:?}", rows.len());
            }
        }
        let refused = s
            .bus
            .current()
            .iter()
            .filter(|notice| format!("{notice:?}").contains("kind: Refused"))
            .count();
        println!(
            "SRC Y3 {step} | {doubled} pages without the right number of rows, {refused} notices of a refusal"
        );
        wrong += doubled + refused;
        print_rows(&format!("Y3 {step}"), &s).await;
        let notices: Vec<String> = s
            .bus
            .current()
            .iter()
            .map(|notice| format!("{notice:?}"))
            .collect();
        for notice in &notices {
            println!("SRC Y3 {step} notice | {notice}");
        }
        s.stop().await;
        let after = texts();
        let mut changed = 0;
        for ((case, old), new) in cases.iter().zip(&before).zip(&after) {
            let last = |line: &str| {
                if line.starts_with("* last") && step.starts_with('3') {
                    format!("{line} again")
                } else {
                    line.to_string()
                }
            };
            let want: Vec<String> = old.split('\n').map(last).collect();
            let got: Vec<String> = new.split('\n').map(str::to_string).collect();
            if want != got {
                let comes_back = only_typed_words_back(old, new, &typed_lines(case));
                let is_refused = REFUSED_BY_MAIN.contains(&case.as_str());
                let told = notices.iter().any(|notice| {
                    notice.contains("kind: LinesStay") && notice.contains(case.as_str())
                });
                let none_gone = words(old).iter().all(|word| words(new).contains(word));
                let allowed = step.starts_with('1')
                    && if is_refused {
                        told && none_gone
                    } else {
                        comes_back
                    };
                if !allowed {
                    changed += 1;
                }
                let gone: Vec<&String> = want.iter().filter(|line| !got.contains(line)).collect();
                let come: Vec<&String> = got.iter().filter(|line| !want.contains(line)).collect();
                println!(
                    "SRC Y3 {step} | {case} | {} {gone:?} -> {come:?}",
                    if is_refused {
                        "REFUSED BY MAIN"
                    } else if comes_back {
                        "WORDS BACK"
                    } else {
                        "CHANGED"
                    }
                );
            }
        }
        let written = times()
            .iter()
            .zip(&written_at)
            .filter(|(now, old)| now != old)
            .count();
        println!(
            "SRC Y3 {step} | {changed} of {} pages changed without a reason, {written} files written",
            cases.len()
        );
        wrong += changed;
        before = after;
    }
    assert_eq!(wrong, 0);
    all_stopped();
}

/// Edits of the first line of a code block in an editor, after Holon has seen
/// the block.
const LINE_EDITS: [&str; 6] = ["count", "gone", "value", "results", "header", "none"];

fn line_edited(edit: &str, text: &str) -> String {
    let at = text
        .to_ascii_lowercase()
        .find("#+begin_src")
        .expect("the block");
    let end = at + text[at..].find('\n').expect("a line");
    let line = &text[at..end];
    let new = match edit {
        "count" => line.replacen(" -n", " -n 10", 1),
        "gone" => line.replacen(" -n", "", 1),
        "value" => line.replacen(":var a=1", ":var a=5", 1),
        "results" => format!("{line} :results output"),
        "header" => format!("#+HEADER: :var c=3\n{line}"),
        _ => line.to_string(),
    };
    format!("{}{new}{}", &text[..at], &text[end..])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edited_in_the_editor() {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .try_init();
    let mut cases = vec![];
    for came in ["typed", "there"] {
        for holon in ["running", "closed"] {
            for (place, above) in &PLACES[..2] {
                for edit in LINE_EDITS {
                    let name = format!("{came}-{holon}-{place}-{edit}");
                    let place = above.replace("ID-place", &format!("{name}-place"));
                    cases.push(Case {
                        head: "#+begin_src python -n :var a=1 :var b=2\n".into(),
                        place,
                        name,
                    });
                }
            }
        }
    }
    let device = Device::new(&[], true);
    let path = |case: &Case| device.vault.path().join(case.file());
    let read = |case: &Case| std::fs::read_to_string(path(case)).expect("the page file");
    for case in &cases {
        std::fs::write(path(case), case.text(case.name.starts_with("there")))
            .expect("write the page");
    }
    let mut saved: HashMap<String, String> = HashMap::new();
    let edit = |holon: &str, saved: &mut HashMap<String, String>| {
        for case in cases.iter().filter(|case| case.name.contains(holon)) {
            let old = read(case);
            let new = line_edited(case.name.rsplit('-').next().unwrap(), &old);
            println!(
                "SRC editor saved | {} | {} | {new:?}",
                case.name,
                if new == old { "NO CHANGE" } else { "CHANGE" }
            );
            std::fs::write(path(case), &new).expect("the save");
            saved.insert(case.name.clone(), new);
        }
    };
    let mut wrong = vec![];
    let mut judge = |when: &str, saved: &HashMap<String, String>| {
        for case in &cases {
            let Some(want) = saved.get(&case.name) else {
                continue;
            };
            let got = read(case);
            let good = only_ids_added(want, &got);
            println!(
                "SRC editor {when} | {} | {}",
                case.name,
                if good {
                    "STAYS".into()
                } else {
                    format!("CHANGED {want:?} -> {got:?}")
                }
            );
            if !good {
                wrong.push(format!("{when} {}", case.name));
            }
        }
    };
    let s = device.boot().await;
    s.rests(10).await;
    for case in cases.iter().filter(|case| case.name.starts_with("typed")) {
        std::fs::write(path(case), case.text(true)).expect("the save");
    }
    s.rests(12).await;
    edit("-running-", &mut saved);
    s.rests(15).await;
    judge("1 after the edit", &saved);
    for notice in s.bus.current() {
        println!("SRC editor 1 notice | {notice:?}");
    }
    s.stop().await;
    edit("-closed-", &mut saved);
    for start in ["2 next start", "3 last start"] {
        let s = device.boot().await;
        s.rests(12).await;
        judge(start, &saved);
        for notice in s.bus.current() {
            println!("SRC editor {start} notice | {notice:?}");
        }
        s.stop().await;
    }
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    all_stopped();
}

/// Org read the id of these lines as the value of `-n`. The edit makes it
/// readable, so the block counts as a new one, and the old one comes back below
/// it with a notice. No word goes. Card: "Keep one code block when you edit its
/// first line before the first start".
const TWICE_AFTER_THE_EDIT: [&str; 4] = [
    "only-withid-hasid",
    "only-withid-switchid",
    "only-page-hasid",
    "only-page-switchid",
];

/// The person edits the line that main wrote, before the first start of this
/// program.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewritten_store_is_edited_first() {
    let device = device_of(REWRITTEN_FILES);
    let mut cases = rewritten_cases();
    cases.retain(|case| case.name.starts_with("only-"));
    let path = |case: &Case| device.vault.path().join(case.file());
    let read = |case: &Case| std::fs::read_to_string(path(case)).expect("the page file");
    let mut saved = vec![];
    for case in &cases {
        let old = read(case);
        let at = old
            .to_ascii_lowercase()
            .find("#+begin_src")
            .expect("the block");
        let end = at + old[at..].find('\n').expect("a line");
        let line = &old[at..end];
        let Some((before, after)) = line.split_once(" :id ").filter(|_| line.contains("python"))
        else {
            println!("SRC Y3 first | {} | not edited: {line:?}", case.name);
            continue;
        };
        let (id, rest) = after.split_once(' ').unwrap_or((after, ""));
        let rest = if rest.is_empty() {
            String::new()
        } else {
            format!(" {rest}")
        };
        let new = format!(
            "{}{before} -n 10 :id {id} :var a=5{rest}{}",
            &old[..at],
            &old[end..]
        );
        std::fs::write(path(case), &new).expect("the save");
        let end_of_block = |text: &str| {
            text.to_ascii_lowercase()
                .find("#+end_src\n")
                .expect("the end of the block")
                + "#+end_src\n".len()
        };
        let want = if TWICE_AFTER_THE_EDIT.contains(&case.name.as_str()) {
            let (above, below) = new.split_at(end_of_block(&new));
            format!("{above}{}{below}", &old[at..end_of_block(&old)])
        } else {
            new
        };
        saved.push((case, want));
    }
    assert!(saved.len() >= 20, "{}", saved.len());
    let names: Vec<String> = saved.iter().map(|(case, _)| case.name.clone()).collect();
    let mut wrong = vec![];
    for start in 1..=2 {
        let s = device.boot().await;
        s.rests(20).await;
        all_recorded(&format!("Y3 first start {start}"), &s, &names).await;
        let notices: Vec<String> = s
            .bus
            .current()
            .iter()
            .map(|notice| format!("{notice:?}"))
            .collect();
        for notice in &notices {
            println!("SRC Y3 first start {start} notice | {notice}");
        }
        // The notice names only the newest pages, so all are counted.
        let told = format!(
            "{} notices of this kind stand",
            TWICE_AFTER_THE_EDIT.len() + REFUSED_BY_MAIN.len()
        );
        if !notices
            .iter()
            .any(|notice| notice.contains("kind: LinesStay") && notice.contains(&told))
        {
            wrong.push(format!("{start} not {told}"));
        }
        s.stop().await;
        for (case, want) in &saved {
            let got = read(case);
            println!(
                "SRC Y3 first start {start} | {} | {}",
                case.name,
                if got == *want {
                    "AS WANTED".into()
                } else {
                    format!("CHANGED {want:?} -> {got:?}")
                }
            );
            if got != *want {
                wrong.push(format!("{start} {}", case.name));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} wrong: {wrong:#?}",
        wrong.len(),
        saved.len()
    );
    all_stopped();
}

/// The person edits a line that main rewrote below the same headline, before
/// the first start of this program.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewritten_store_line_edited_below_the_same_headline() {
    let device = device_of(REWRITTEN_FILES);
    let names: Vec<String> = rewritten_several()
        .into_iter()
        .map(|page| page.name)
        .filter(|name| name.starts_with("edit-"))
        .collect();
    let path = |name: &String| device.vault.path().join(format!("{name}.org"));
    let read = |name: &String| std::fs::read_to_string(path(name)).expect("the page file");
    let saved: Vec<String> = names.iter().map(|name| with_ten(&read(name))).collect();
    for (name, text) in names.iter().zip(&saved) {
        std::fs::write(path(name), text).expect("the save");
    }
    let copies_of = |name: &String| -> Vec<String> {
        let folder = device.vault.path().join(".holon/kept");
        if !folder.exists() {
            return vec![];
        }
        let paths = std::fs::read_dir(folder)
            .expect("the kept copies")
            .map(|entry| entry.expect("a kept copy").path());
        paths
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&format!("{name}."))
            })
            .map(|path| std::fs::read_to_string(path).expect("a kept copy"))
            .collect()
    };
    let mut after_first = vec![];
    let mut wrong = vec![];
    for start in 1..=2 {
        let s = device.boot().await;
        s.rests(20).await;
        all_recorded(&format!("Y3 same start {start}"), &s, &names).await;
        for notice in s.bus.current() {
            println!("SRC Y3 same start {start} notice | {notice:?}");
        }
        let notices: Vec<String> = s
            .bus
            .current()
            .iter()
            .map(|notice| format!("{notice:?}"))
            .collect();
        s.stop().await;
        for (name, want) in names.iter().zip(&saved) {
            let got = read(name);
            println!(
                "SRC Y3 same start {start} | {name} | {}",
                if got == *want {
                    "STAYS".into()
                } else {
                    format!("CHANGED {want:?} -> {got:?}")
                }
            );
            if start == 1 {
                after_first.push(got.clone());
            }
            let line = want
                .lines()
                .find(|line| line.contains("python -n 10"))
                .expect("the edited line");
            let copies = copies_of(name);
            let in_a_copy = copies.len() == 1 && copies[0].lines().any(|kept| kept == line);
            let is_told = notices
                .iter()
                .any(|notice| notice.contains("kind: KeptCopy") && notice.contains(name.as_str()));
            let good = if got == *want {
                copies.is_empty()
            } else {
                in_a_copy && (is_told || start == 2)
            };
            if !good || !after_first.contains(&got) {
                wrong.push(format!(
                    "{start} {name}: {} copies, line in full {in_a_copy}, told {is_told}",
                    copies.len()
                ));
            }
        }
    }
    let out = std::process::Command::new("grep")
        .arg("-rnaI")
        .args(["-e", "python -n 10"])
        .arg(device.vault.path())
        .arg(device.state.path())
        .output()
        .expect("grep");
    println!(
        "SRC Y3 same where the edited lines are:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
    all_stopped();
}

/// The file names the old block by the id of its place, and a person types
/// blocks without an id above it while Holon runs: no page is refused, no text
/// is gone or doubled, no id is there twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn typed_at_the_place_of_a_written_id() {
    let plain = "#+begin_src sh";
    let switch = "#+begin_src python -n";
    let pages = [
        ("plain", vec![plain]),
        ("switch", vec![switch]),
        ("both", vec![switch, plain]),
    ];
    let name = |page: &str| format!("placeid-{page}");
    let text = |page: &str, typed: &[&str]| {
        let name = name(page);
        let above: String = typed
            .iter()
            .enumerate()
            .map(|(n, first)| format!("{first}\nnew{n} {name}\n#+end_src\n"))
            .collect();
        format!(
            "#+ID: {name}-page\n* place\n:PROPERTIES:\n:ID: {name}-place\n:END:\n{above}#+begin_src python :id {name}-place::src::0\nold {name}\n#+end_src\n* last\n:PROPERTIES:\n:ID: {name}-last\n:END:\n"
        )
    };
    let device = Device::new(&[], true);
    let path = |page: &str| device.vault.path().join(format!("{}.org", name(page)));
    for (page, _) in &pages {
        std::fs::write(path(page), text(page, &[])).expect("write the page");
    }
    let s = device.boot().await;
    s.rests(15).await;
    for (page, typed) in &pages {
        std::fs::write(path(page), text(page, typed)).expect("the save");
    }
    s.rests(20).await;
    for (page, _) in &pages {
        println!(
            "SRC placeid 1 saved | {page} | {:?}",
            std::fs::read_to_string(path(page)).expect("the page file")
        );
    }
    for (page, _) in &pages {
        s.sets(&format!("block:{}-last", name(page)), "edited")
            .await;
    }
    s.rests(20).await;
    let notices: Vec<String> = s
        .bus
        .current()
        .iter()
        .map(|notice| format!("{notice:?}"))
        .collect();
    for notice in &notices {
        println!("SRC placeid notice | {notice}");
    }
    let mut wrong = vec![];
    for (page, typed) in &pages {
        let name = name(page);
        let text = std::fs::read_to_string(path(page)).expect("the page file");
        println!("SRC placeid 2 edited in Holon | {page} | {text:?}");
        let sql = format!("SELECT id, content FROM block_raw WHERE content LIKE '% {name}%'");
        let rows = s
            .engine
            .db_handle()
            .query(&sql, HashMap::new())
            .await
            .expect("the code blocks");
        println!("SRC placeid rows | {page} | {rows:?}");
        let mut check = |good: bool, what: &str| {
            if !good {
                wrong.push(format!("{page}: {what}"));
            }
        };
        check(
            text.contains("* last edited"),
            "the edit in Holon is not in the file",
        );
        check(
            rows.len() == typed.len() + 1,
            "the store has not one row for each block",
        );
        let lines: Vec<&str> = text.lines().collect();
        let first_of = |code: String| -> Vec<&str> {
            lines
                .windows(2)
                .filter(|two| two[1] == code)
                .map(|two| two[0])
                .collect()
        };
        let old = first_of(format!("old {name}"));
        check(
            old == [format!("#+begin_src python :id {name}-place::src::0")],
            "the line of the old block",
        );
        for (n, first) in typed.iter().enumerate() {
            let got = first_of(format!("new{n} {name}"));
            check(got.len() == 1, "a typed block does not stand once");
            // The notice names the page and the field; the word itself stays in
            // the store.
            let told = notices.iter().any(|notice| {
                notice.contains(&name) && notice.contains("on the first line of a code block")
            });
            check(
                got.iter()
                    .all(|got| got.starts_with(first) || (*first == switch && told)),
                "words of a typed line are gone without a notice",
            );
        }
        let mut ids: Vec<&str> = lines
            .iter()
            .filter_map(|line| line.split_once(":id "))
            .map(|(_, id)| id.split(' ').next().unwrap())
            .collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        check(ids.len() == count, "an id stands twice");
        let want = typed.iter().filter(|first| **first == switch).count();
        let held = with_typed_line(&s, &name).await;
        println!("SRC placeid | {page} | -n in the store on {held} of {want} blocks");
        check(held == want, "-n is not in the store");
    }
    s.stop().await;
    let s = device.boot().await;
    s.rests(20).await;
    for (page, typed) in &pages {
        let want = typed.iter().filter(|first| **first == switch).count();
        let held = with_typed_line(&s, &name(page)).await;
        println!(
            "SRC placeid next start | {page} | -n in the store on {held} of {want} blocks | {:?}",
            std::fs::read_to_string(path(page)).expect("the page file")
        );
        if held != want {
            wrong.push(format!(
                "{page}: -n is not in the store after the next start"
            ));
        }
    }
    s.stop().await;
    assert!(wrong.is_empty(), "{wrong:#?}");
    all_stopped();
}

/// How many code blocks of the page have `python -n` in the kept lines of the
/// store.
async fn with_typed_line(s: &Session, name: &str) -> usize {
    let sql = format!(
        "SELECT properties FROM block_raw WHERE content_type = 'source' AND content LIKE '% {name}%'"
    );
    let rows = s
        .engine
        .db_handle()
        .query(&sql, HashMap::new())
        .await
        .expect("the code blocks");
    rows.iter()
        .filter(|row| format!("{:?}", row["properties"]).contains("python -n"))
        .count()
}

const TWO_FILES: [&str; 2] = ["srcline-two-vault.tar.gz", "srcline-two-state.tar.gz"];
const TWO_LINE: &str = "#+begin_src python -n";

/// Two `python -n` blocks without ids; a third one comes above them, from the
/// file or from Holon.
struct Two {
    name: String,
    act: &'static str,
    code: &'static str,
    place: &'static str,
}

fn two_pages() -> Vec<Two> {
    let mut all = vec![];
    for act in ["file", "holon"] {
        for code in ["equal", "other", "three"] {
            for place in ["withid", "noid", "page"] {
                all.push(Two {
                    name: format!("two-{act}-{code}-{place}"),
                    act,
                    code,
                    place,
                });
            }
        }
    }
    all
}

impl Two {
    fn file(&self) -> String {
        format!("{}.org", self.name)
    }
    /// The code of the new block and of the two old ones.
    fn codes(&self) -> [String; 3] {
        let words = match self.code {
            "equal" => ["new", "same", "same"],
            "other" => ["new", "one", "two"],
            _ => ["same"; 3],
        };
        words.map(|word| format!("{word} {}", self.name))
    }
    fn block(code: &str) -> String {
        format!("{TWO_LINE}\n{code}\n#+end_src\n")
    }
    fn text(&self) -> String {
        let name = &self.name;
        let place = match self.place {
            "withid" => format!("* place\n:PROPERTIES:\n:ID: {name}-place\n:END:\n"),
            "noid" => "* place\n".into(),
            _ => String::new(),
        };
        let [_, one, two] = self.codes();
        format!(
            "#+ID: {name}-page\n{place}{}{}* last\n:PROPERTIES:\n:ID: {name}-last\n:END:\n",
            Self::block(&one),
            Self::block(&two)
        )
    }
    async fn rows(&self, s: &Session) -> Vec<[String; 3]> {
        let sql = format!(
            "SELECT id, parent_id, content FROM block_raw WHERE content_type = 'source' AND content LIKE '% {}%' ORDER BY sort_key",
            self.name
        );
        let rows = s
            .engine
            .db_handle()
            .query(&sql, HashMap::new())
            .await
            .expect("the code blocks");
        rows.iter()
            .map(|r| {
                ["id", "parent_id", "content"]
                    .map(|c| r[c].as_string().expect("a text").trim().to_string())
            })
            .collect()
    }
    async fn act(&self, s: &Session, device: &Device) {
        let new = &self.codes()[0];
        if self.act == "holon" {
            let parent = self.rows(s).await[0][1].clone();
            let id = format!("block:{}-new", self.name);
            s.op(
                "block",
                "create",
                &[
                    ("id", &id),
                    ("parent_id", &parent),
                    ("content", new),
                    ("content_type", "source"),
                    ("source_language", "python"),
                ],
            )
            .await;
            s.op(
                "block",
                "move_block",
                &[("id", &id), ("parent_id", &parent)],
            )
            .await;
            return;
        }
        let path = device.vault.path().join(self.file());
        let text = std::fs::read_to_string(&path).expect("the page file");
        let at = text
            .to_ascii_lowercase()
            .find("#+begin_src")
            .expect("the first block");
        std::fs::write(
            &path,
            format!("{}{}{}", &text[..at], Self::block(new), &text[at..]),
        )
        .expect("the save");
    }
}

/// Two equal blocks whose first line cannot take an id, and Holon adds a block
/// above them: the page is not written, a notice says so, and the store has
/// all. Card: "Write a page with two equal code blocks when Holon adds a block
/// above them".
const REFUSED_EQUAL_BLOCKS: [&str; 4] = [
    "two-holon-equal-withid",
    "two-holon-equal-page",
    "two-holon-three-withid",
    "two-holon-three-page",
];

/// The act on each page, an edit of another line in Holon, and a second start.
async fn two_blocks(who: &str, device: &Device, refused: &[&str]) {
    let pages = two_pages();
    let read = |page: &Two| {
        std::fs::read_to_string(device.vault.path().join(page.file())).expect("the page file")
    };
    let mut wrong = vec![];
    let texts_at_first: Vec<String> = pages.iter().map(&read).collect();
    let mut texts_before = vec![];
    let mut rows_before = vec![];
    for start in 1..=2 {
        let s = device.boot().await;
        s.rests(20).await;
        if start == 1 {
            for page in &pages {
                println!(
                    "SRC {who} 0 before | {} | {:?} | {:?}",
                    page.name,
                    read(page),
                    page.rows(&s).await
                );
                page.act(&s, device).await;
            }
            s.rests(25).await;
            for page in &pages {
                println!(
                    "SRC {who} 1 after the act | {} | {:?} | {:?}",
                    page.name,
                    read(page),
                    page.rows(&s).await
                );
                s.sets(&format!("block:{}-last", page.name), "edited").await;
            }
            s.rests(25).await;
        }
        let notices: Vec<String> = s
            .bus
            .current()
            .iter()
            .map(|notice| format!("{notice:?}"))
            .collect();
        for notice in &notices {
            println!("SRC {who} start {start} notice | {notice}");
        }
        let mut without_n = 0;
        for (n, page) in pages.iter().enumerate() {
            let (name, text, rows) = (&page.name, read(page), page.rows(&s).await);
            println!("SRC {who} start {start} end | {name} | {text:?} | {rows:?}");
            let mut check = |good: bool, what: &str| {
                if !good {
                    wrong.push(format!("start {start} {name}: {what}"));
                }
            };
            let mut want = page.codes().to_vec();
            let lines: Vec<&str> = text.lines().collect();
            let in_file: Vec<String> = lines
                .iter()
                .filter(|line| {
                    line.ends_with(name.as_str())
                        && !line.starts_with('#')
                        && !line.starts_with(':')
                })
                .map(|line| line.to_string())
                .collect();
            let is_refused = refused.contains(&name.as_str());
            if is_refused {
                check(
                    text == texts_at_first[n],
                    "the page is refused, but its file changed",
                );
                check(
                    s.row(&format!("block:{name}-last")).await.trim_end() == "last edited",
                    "the edit in Holon is not in the store",
                );
                let same = format!("same {name}");
                let equal: Vec<&String> = rows
                    .iter()
                    .filter(|row| row[2] == same)
                    .map(|row| &row[0])
                    .collect();
                let remedy = if equal.len() == 2 {
                    "Make the two different, or delete one of them."
                } else {
                    "Make them different, or delete all of them except one."
                };
                let start_of_words = format!("{name}.org: code blocks with the same code: ");
                let told = notices
                    .iter()
                    .filter_map(|notice| notice.split_once(&start_of_words))
                    .any(|(_, rest)| {
                        let words = rest.split('"').next().unwrap();
                        words.ends_with(remedy)
                            && words.matches("(block:").count() == equal.len()
                            && equal
                                .iter()
                                .all(|id| words.contains(&format!("#+begin_src python ({id})")))
                    });
                check(
                    told,
                    "the notice does not name the equal blocks and what to do",
                );
            } else {
                check(
                    in_file == want,
                    "not each block once and in its place in the file",
                );
                check(
                    lines.iter().any(|line| line.trim_end() == "* last edited"),
                    "the edit in Holon is not in the file",
                );
            }
            want.sort();
            let mut in_store: Vec<String> = rows.iter().map(|row| row[2].clone()).collect();
            in_store.sort();
            check(in_store == want, "not each block once in the store");
            let typed = if page.act == "file" { 3 } else { 2 };
            let kept = lines
                .iter()
                .filter(|line| line.to_ascii_lowercase().starts_with(TWO_LINE))
                .count();
            let held = with_typed_line(&s, name).await;
            println!(
                "SRC {who} start {start} | {name} | -n in the store on {held} of {typed} blocks"
            );
            check(held >= typed, "-n is not in the store");
            if kept != typed {
                println!("SRC {who} start {start} | {name} | -n on {kept} of {typed} lines");
                without_n += 1;
            }
            let told_refused = notices.iter().any(|notice| {
                notice.contains("kind: Refused") && notice.contains(&format!("{name}.org"))
            });
            check(
                told_refused == is_refused,
                if is_refused {
                    "not refused any more: take it from REFUSED_EQUAL_BLOCKS"
                } else {
                    "refused"
                },
            );
            let mut ids: Vec<&str> = lines
                .iter()
                .filter_map(|line| line.split_once(":id "))
                .map(|(_, id)| id.split(' ').next().unwrap())
                .collect();
            let count = ids.len();
            ids.sort_unstable();
            ids.dedup();
            check(ids.len() == count, "an id stands twice");
            if start == 1 {
                texts_before.push(text);
                rows_before.push(rows);
            } else {
                check(texts_before[n] == text, "the second start changed the file");
                check(
                    rows_before[n] == rows,
                    "the second start changed the blocks",
                );
            }
        }
        // The notice names the field and only the newest pages, so all pages
        // are counted. The word stays in the store.
        let told = format!("{without_n} notices of this kind stand");
        if without_n > 0
            && !notices.iter().any(|notice| {
                notice.contains("kind: NotInFormat")
                    && notice.contains("on the first line of a code block")
                    && notice.contains(&told)
            })
        {
            wrong.push(format!("start {start}: -n is not in the file of {without_n} pages, and no notice counts them"));
        }
        // A stop tells the pages whose text in Holon is not in the file.
        let stopped = holon_app::shutdown_session(&s.injector).await;
        let told = stopped
            .as_ref()
            .err()
            .map(|e| format!("{e:?}"))
            .unwrap_or_default();
        println!("SRC {who} start {start} stop | {told}");
        let named: HashSet<&str> = pages
            .iter()
            .filter(|page| told.contains(&page.file()))
            .map(|page| page.name.as_str())
            .collect();
        if stopped.is_ok() != refused.is_empty() || named != refused.iter().copied().collect() {
            wrong.push(format!(
                "start {start}: the stop does not name exactly the refused pages: {told}"
            ));
        }
    }
    println!("SRC {who} | {} pages, {} wrong", pages.len(), wrong.len());
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
}

fn two_device() -> Device {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .try_init();
    let device = Device::new(&[], true);
    for page in &two_pages() {
        std::fs::write(device.vault.path().join(page.file()), page.text()).expect("write the page");
    }
    device
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_blocks_of_a_new_store() {
    two_blocks("two new", &two_device(), &REFUSED_EQUAL_BLOCKS).await;
    all_stopped();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_blocks_of_mains_store() {
    two_blocks("two old", &device_of(TWO_FILES), &[]).await;
    all_stopped();
}

/// Words of a first line that a person wrote, on lines whose id names another
/// place.
struct Y4 {
    name: String,
    edit: &'static str,
    while_it_runs: bool,
    words: Vec<&'static str>,
}

const Y4_DRAWER: &str = "* place\n:PROPERTIES:\n:ID: ";

impl Y4 {
    fn path(&self, device: &Device) -> std::path::PathBuf {
        device.vault.path().join(format!("{}.org", self.name))
    }
    fn read(&self, device: &Device) -> String {
        std::fs::read_to_string(self.path(device)).expect("the page file")
    }
    /// The edit in the editor; `false` when the text has no place for it.
    fn save(&self, device: &Device) -> bool {
        let old = self.read(device);
        let new = match self.edit {
            "type-n" => old.replacen("#+BEGIN_SRC python :id", "#+BEGIN_SRC python -n :id", 1),
            _ => match old.find(Y4_DRAWER) {
                Some(at) => {
                    let end = at
                        + old[at..].find(":END:\n").expect("the end of the drawer")
                        + ":END:\n".len();
                    format!("{}{}", &old[..at], &old[end..])
                }
                None => old.clone(),
            },
        };
        println!(
            "SRC Y4 saved | {} | {} | {new:?}",
            self.name,
            if new == old { "NO CHANGE" } else { "CHANGE" }
        );
        if new != old {
            std::fs::write(self.path(device), &new).expect("the save");
        }
        new != old
    }
}

/// Prints the file, the rows and the notices of each page, and returns where a
/// word is in no place that a person finds.
async fn y4_look(
    when: &str,
    s: &Session,
    device: &Device,
    pages: &[Y4],
    edited: &HashSet<String>,
) -> Vec<String> {
    let notices: Vec<String> = s
        .bus
        .current()
        .iter()
        .map(|notice| format!("{notice:?}"))
        .collect();
    let mut wrong = vec![];
    for page in pages {
        let text = page.read(device);
        let sql = format!(
            "SELECT id, parent_id, content, properties FROM block_raw WHERE content_type = 'source' AND content LIKE '%''{}''%'",
            page.name
        );
        let rows = s
            .engine
            .db_handle()
            .query(&sql, HashMap::new())
            .await
            .expect("the code blocks");
        println!("SRC Y4 {when} file | {} | {text:?}", page.name);
        for row in &rows {
            println!(
                "SRC Y4 {when} row | {} | {:?} < {:?} | {:?}",
                page.name, row["id"], row["parent_id"], row["properties"]
            );
        }
        for notice in notices.iter().filter(|notice| notice.contains(&page.name)) {
            println!("SRC Y4 {when} notice | {} | {notice}", page.name);
        }
        if !edited.contains(&page.name) {
            continue;
        }
        let told = notices.iter().any(|notice| {
            notice.contains(&page.name) && notice.contains("on the first line of a code block")
        });
        let kept: String = rows
            .iter()
            .map(|row| format!("{:?}", row["properties"]))
            .collect();
        for word in &page.words {
            let in_file = text.contains(&format!(" {word}")) || text.contains(&format!("\n{word}"));
            // The id of a page can have `-n` too.
            let in_store = if *word == "-n" {
                kept.contains(" -n") || kept.contains("\"-n")
            } else {
                kept.contains(word)
            };
            println!(
                "SRC Y4 {when} WORD | {} | {} | {word:?} | file {in_file} | store {in_store} | told {told}",
                page.name, page.edit
            );
            if !in_file && !(in_store && told) {
                wrong.push(format!(
                    "{when} {} {word:?}: store {in_store}, told {told}",
                    page.name
                ));
            }
        }
        let codes = text.matches(&format!("x = '{}'", page.name)).count();
        if codes != 1 || rows.len() != 1 {
            wrong.push(format!(
                "{when} {}: the code is {codes} times in the file, {} rows",
                page.name,
                rows.len()
            ));
        }
    }
    for notice in notices
        .iter()
        .filter(|notice| !pages.iter().any(|page| notice.contains(&page.name)))
    {
        println!(
            "SRC Y4 {when} other notice | {}",
            notice.chars().take(300).collect::<String>()
        );
    }
    wrong
}

/// The edits while Holon runs and while it is closed; an edit of another line
/// in Holon after each; the edit again; a last start.
async fn y4(who: &str, device: &Device, pages: &[Y4]) {
    let mut edited = HashSet::new();
    let mut wrong = vec![];
    let s = device.boot().await;
    s.rests(25).await;
    wrong.extend(y4_look(&format!("{who} 0 before"), &s, device, pages, &edited).await);
    for page in pages.iter().filter(|page| page.while_it_runs) {
        if page.save(device) {
            edited.insert(page.name.clone());
        }
    }
    s.rests(25).await;
    wrong.extend(
        y4_look(
            &format!("{who} 1 after the edit"),
            &s,
            device,
            pages,
            &edited,
        )
        .await,
    );
    for page in pages.iter().filter(|page| page.while_it_runs) {
        s.sets(&format!("block:{}-last", page.name), "one").await;
    }
    s.rests(25).await;
    wrong.extend(
        y4_look(
            &format!("{who} 2 another line edited in Holon"),
            &s,
            device,
            pages,
            &edited,
        )
        .await,
    );
    for page in pages
        .iter()
        .filter(|page| page.while_it_runs && page.edit == "type-n")
    {
        page.save(device);
    }
    s.rests(25).await;
    wrong.extend(y4_look(&format!("{who} 3 typed again"), &s, device, pages, &edited).await);
    s.stop().await;
    for page in pages.iter().filter(|page| !page.while_it_runs) {
        if page.save(device) {
            edited.insert(page.name.clone());
        }
    }
    let s = device.boot().await;
    s.rests(25).await;
    wrong.extend(y4_look(&format!("{who} 4 next start"), &s, device, pages, &edited).await);
    for page in pages {
        s.sets(&format!("block:{}-last", page.name), "two").await;
    }
    s.rests(25).await;
    wrong.extend(
        y4_look(
            &format!("{who} 5 all edited in Holon"),
            &s,
            device,
            pages,
            &edited,
        )
        .await,
    );
    s.stop().await;
    let s = device.boot().await;
    s.rests(25).await;
    wrong.extend(y4_look(&format!("{who} 6 last start"), &s, device, pages, &edited).await);
    s.stop().await;
    println!(
        "SRC Y4 {who} | {} of {} pages edited, {} wrong",
        edited.len(),
        pages.len(),
        wrong.len()
    );
    assert_eq!(edited.len(), pages.len(), "an edit had no place");
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Main's store: lines that main wrote with an id of an older headline, and
/// typed lines below a headline that goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn y4_mains_store() {
    let device = y4_device();
    let page = |name: &str, edit, while_it_runs, words: &[&'static str]| Y4 {
        name: name.into(),
        edit,
        while_it_runs,
        words: words.to_vec(),
    };
    let pages = [
        page("only-noid-both", "type-n", true, &["-n"]),
        page("only-noid-n", "type-n", true, &["-n"]),
        page("only-nested-n", "type-n", true, &["-n"]),
        page("only-noid-vars", "type-n", false, &["-n"]),
        page("only-nested-both", "type-n", false, &["-n"]),
        page("only-withid-n", "headline-goes", true, &["-n"]),
        page(
            "only-withid-both",
            "headline-goes",
            true,
            &["-n", ":var a=1", ":var b=2"],
        ),
        page(
            "only-withid-vars",
            "headline-goes",
            true,
            &[":var a=1", ":var b=2"],
        ),
        page(
            "only-withid-above",
            "headline-goes",
            true,
            &["#+HEADER: :var c=3"],
        ),
        page("edited-withid-n", "headline-goes", false, &["-n"]),
        page(
            "edited-withid-both",
            "headline-goes",
            false,
            &["-n", ":var a=1", ":var b=2"],
        ),
        page(
            "edited-withid-vars",
            "headline-goes",
            false,
            &[":var a=1", ":var b=2"],
        ),
    ];
    // On the pages of `only-` another headline stands above, so the block goes
    // below that one.
    for page in pages
        .iter()
        .filter(|page| page.edit == "headline-goes" && page.while_it_runs)
    {
        let text = page.read(&device);
        let zed = format!(
            "* zed\n:PROPERTIES:\n:ID: {}-zed\n:END:\n{Y4_DRAWER}",
            page.name
        );
        assert!(text.contains(Y4_DRAWER), "{text}");
        std::fs::write(page.path(&device), text.replacen(Y4_DRAWER, &zed, 1)).expect("the save");
    }
    y4("mains store", &device, &pages).await;
}

/// The headline of a typed line goes, in a store that this program made.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn y4_new_store() {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .try_init();
    let device = Device::new(&[], true);
    let mut pages = vec![];
    for (when, while_it_runs) in [("runs", true), ("closed", false)] {
        for (above, zed) in [
            ("zed", "* zed\n:PROPERTIES:\n:ID: NAME-zed\n:END:\n"),
            ("page", ""),
        ] {
            for (head, line, words) in [
                ("n", "#+begin_src python -n\n", vec!["-n"]),
                (
                    "vars",
                    "#+begin_src python :var a=1 :var b=2\n",
                    vec![":var a=1", ":var b=2"],
                ),
                (
                    "both",
                    "#+begin_src python -n :var a=1 :var b=2\n",
                    vec!["-n", ":var a=1", ":var b=2"],
                ),
            ] {
                let name = format!("new-{when}-{above}-{head}");
                let place = format!("{zed}{Y4_DRAWER}NAME-place\n:END:\n").replace("NAME", &name);
                let case = Case {
                    head: line.into(),
                    place,
                    name: name.clone(),
                };
                std::fs::write(device.vault.path().join(case.file()), case.text(true))
                    .expect("write the page");
                pages.push(Y4 {
                    name,
                    edit: "headline-goes",
                    while_it_runs,
                    words,
                });
            }
        }
    }
    y4("new store", &device, &pages).await;
}

fn y4_device() -> Device {
    device_of(REWRITTEN_FILES)
}
