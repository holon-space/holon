//! The user's command after a file write never runs beside itself, and the
//! last write is always followed by a whole run. A failure is one notice,
//! which the next good run ends.
//!
//! @pbt kind harness
//! @pbt covers post-write-command — one run at a time, no write without a
//! later run, each written page named once and the newest last, one notice
//! per failure, against the start and end lines the command itself writes
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone sets no command

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon_api::EntityUri;
use holon_conditions::HolonChange;
use proptest::prelude::*;

use super::FileSyncController;
use super::writeback::disk_generation_tests::controller_over;
use crate::post_write_command::PATHS_PER_RUN;
use crate::post_write_command::PostWriteCommand;
use crate::post_write_command::QUIT_WAITS;
use crate::post_write_command::per_run;
use crate::sync_ports::WritebackDisclosure;

/// Takes the next line of `plan` as its length and exit code. Its lines in
/// `log` stand in one order with the writes the test puts there.
const EXAMPLE: &str = r#"
export LC_ALL=C
n=$(($(grep -c '^start' log) + 1))
echo "start $$ $(printf %s "$HOLON_FILES" | tr '\n' ',') $HOLON_FILE" >> log
set -- $(sed -n "${n}p" plan) 0 0
sleep "$1"
[ "$2" = 0 ] || printf 'first line\nboom %s\n\n' "$2" >&2
echo "end $$ $2" >> log
exit "$2"
"#;

/// The notices of the command, in order. No other port is reached.
#[derive(Default)]
struct Notices(Mutex<Vec<String>>);

impl Notices {
    fn seen(&self) -> Vec<String> {
        self.0.lock().expect("notices").clone()
    }
}

impl WritebackDisclosure for Notices {
    fn post_write_command_failed(&self, _: &Path, command: &str, cause: &str) {
        assert!(!command.is_empty());
        self.0.lock().expect("notices").push(cause.to_string());
    }
    fn file_condition_cleared(&self, _: &Path, kind: &'static str) {
        self.0
            .lock()
            .expect("notices")
            .push(format!("ended {kind}"));
    }
    fn writeback_degraded(&self, _: &str) {
        unimplemented!("no write-back here")
    }
    fn writeback_stalled(&self, _: &Path, _: &str) {
        unimplemented!("no write-back here")
    }
    fn writeback_resumed(&self, _: &Path) {
        unimplemented!("no write-back here")
    }
    fn ingest_refused(&self, _: &Path, _: &str, _: &str) {
        unimplemented!("no ingest here")
    }
    fn ingest_recovered(&self, _: &Path) {
        unimplemented!("no ingest here")
    }
    fn vault_file_emptied(&self, _: &Path, _: &str) {
        unimplemented!("no ingest here")
    }
    fn writeback_lossy(&self, _: &Path, _: &str) {
        unimplemented!("no write-back here")
    }
    fn writeback_faithful(&self, _: &Path) {
        unimplemented!("no write-back here")
    }
    fn block_in_two_files(
        &self,
        _: &EntityUri,
        _: &EntityUri,
        _: Option<&Path>,
        _: &[&Path],
        _: bool,
    ) {
        unimplemented!("no ingest here")
    }
    fn block_in_one_file_again(&self, _: &EntityUri) {
        unimplemented!("no ingest here")
    }
    fn deleted_block_kept_in_file(&self, _: &EntityUri, _: &Path) {
        unimplemented!("no ingest here")
    }
    fn deleted_block_gone_from_file(&self, _: &EntityUri) {
        unimplemented!("no ingest here")
    }
    fn deletion_undone(&self, _: &EntityUri, _: &Path, _: &[&Path]) {
        unimplemented!("no ingest here")
    }
    fn undone_deletion_resolved(&self, _: &EntityUri) {
        unimplemented!("no ingest here")
    }
    fn deletion_ended_by_edit(&self, _: &EntityUri, _: &Path) {
        unimplemented!("no ingest here")
    }
    fn companion_page_id_overruled(&self, _: &str, _: &EntityUri, _: &EntityUri) {
        unimplemented!("no ingest here")
    }
    fn deleted_block_changed_in_holon(&self, _: &EntityUri, _: &Path) {
        unimplemented!("no ingest here")
    }
    fn file_edit_overruled(&self, _: &EntityUri, _: &Path, _: &str, _: HolonChange, _: &Path) {
        unimplemented!("no ingest here")
    }
    fn holon_edit_overruled(&self, _: &EntityUri, _: &Path, _: &str, _: &[String], _: &Path) {
        unimplemented!("no ingest here")
    }
    fn vault_sync_not_started(&self, _: &Path, _: &str) {
        unimplemented!("no ingest here")
    }
    fn vault_state_unreadable(&self, _: &Path, _: &Path, _: &str) {
        unimplemented!("no ingest here")
    }
    fn vault_start_incomplete(&self, _: &Path, _: &str, _: &str) {
        unimplemented!("no ingest here")
    }
    fn vault_backlog_ingesting(&self, _: &Path, _: usize, _: usize) {
        unimplemented!("no ingest here")
    }
    fn vault_backlog_ingested(&self, _: &Path) {
        unimplemented!("no ingest here")
    }
    fn written_files_unrecorded(&self, _: &Path, _: &[&Path], _: &str) {
        unimplemented!("no ingest here")
    }
    fn written_files_recorded(&self, _: &Path) {
        unimplemented!("no ingest here")
    }
}

const ENDED: &str = "ended post-write-command-failed";

fn vault(root: &Path, command: &str) -> (FileSyncController, PostWriteCommand, Arc<Notices>) {
    let notices = Arc::new(Notices::default());
    let command = PostWriteCommand::new(
        command.to_string(),
        root.to_path_buf(),
        Some(notices.clone()),
    );
    let controller = controller_over(root).with_post_write_command(command.clone());
    (controller, command, notices)
}

/// The notices that runs with the exit codes in `log` give.
fn expected_notices(log: &[String]) -> Vec<String> {
    let mut notices = Vec::new();
    let mut standing = None;
    for line in log.iter().filter(|l| l.starts_with("end")) {
        let exit = line.rsplit(' ').next().expect("an exit code");
        let cause = (exit != "0").then(|| format!("exit status: {exit}: boom {exit}"));
        if cause != standing {
            notices.push(cause.clone().unwrap_or(ENDED.to_string()));
        }
        standing = cause;
    }
    notices
}

#[derive(Debug, Clone)]
struct Write {
    pause_ms: u64,
    page: usize,
}

/// The file names of the pages; a name need not be UTF-8.
const PAGE_NAMES: [&[u8]; 4] = [b"p.org", b"caf\xe9.org", b"caf\xc3\xa9.org", b"50%25.org"];

#[derive(Debug, Clone)]
struct Run {
    length_ms: u64,
    exit: i32,
}

fn writes() -> impl Strategy<Value = Vec<Write>> {
    prop::collection::vec(
        (
            prop_oneof![3 => Just(0), 2 => 1..60u64],
            0..PAGE_NAMES.len(),
        )
            .prop_map(|(pause_ms, page)| Write { pause_ms, page }),
        1..14,
    )
}

fn runs() -> impl Strategy<Value = Vec<Run>> {
    prop::collection::vec(
        (0..80u64, 0..3i32).prop_map(|(length_ms, exit)| Run { length_ms, exit }),
        12,
    )
}

fn append(log: &Path, line: &[u8]) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(log)
        .and_then(|mut f| f.write_all(&[line, b"\n"].concat()))
        .expect("append to the log");
}

/// Bytes that are not ASCII stand as `\xNN`.
fn lines_of(log: &Path) -> Vec<String> {
    let log = std::fs::read(log).expect("read the log");
    let lines = log.split_inclusive(|b| *b == b'\n');
    lines
        .map(|l| l.trim_ascii_end().escape_ascii().to_string())
        .collect()
}

/// Longer than all runs of a case take on a busy machine, so a run that still
/// goes after it is a fault.
const AT_REST_WAITS: Duration = Duration::from_secs(30);

/// Asks the command until no run goes and none is owed, then reads the log.
async fn at_rest(command: &PostWriteCommand, log: &Path) -> Vec<String> {
    command.finish(AT_REST_WAITS).await;
    let lines = lines_of(log);
    let of = |word: &str| lines.iter().filter(|l| l.starts_with(word)).count();
    assert_eq!(of("start"), of("end"), "a run still goes: {lines:#?}");
    lines
}

/// Each path once, in the order of its last write.
fn each_once<'a>(writes: &[&'a str]) -> Vec<&'a str> {
    let mut paths: Vec<&str> = Vec::new();
    for path in writes {
        paths.retain(|p| p != path);
        paths.push(path);
    }
    paths
}

/// The rules the lines of one case break.
fn broken(log: &[String]) -> Vec<&'static str> {
    let mut broken = Vec::new();
    let mut running: Vec<&str> = Vec::new();
    let mut writes: Vec<&str> = Vec::new();
    // How many writes the runs have taken. The line of a write stands before
    // its hand-over, so with one page written again more than one count fits.
    let mut taken = BTreeSet::from([0]);
    for line in log {
        let words: Vec<&str> = line.split(' ').collect();
        match words[..] {
            ["write", path] => writes.push(path),
            ["start", pid, files, newest] => {
                if !running.is_empty() {
                    broken.push("two runs at once");
                }
                running.push(pid);
                let files: Vec<&str> = files.split(',').filter(|f| !f.is_empty()).collect();
                taken = taken
                    .iter()
                    .flat_map(|from| (from + 1..=writes.len()).map(move |to| (*from, to)))
                    .filter(|(from, to)| each_once(&writes[*from..*to]) == files)
                    .map(|(_, to)| to)
                    .collect();
                if taken.is_empty() || files.last() != Some(&newest) {
                    broken.push("a run does not name the writes since the last start");
                }
            }
            ["end", pid, _] => running.retain(|r| *r != pid),
            _ => panic!("no line of this test: {line:?}"),
        }
    }
    let last = |word: &str| log.iter().rposition(|l| l.starts_with(word));
    if last("start") < last("write") {
        broken.push("no run after the last write");
    }
    if !taken.contains(&writes.len()) {
        broken.push("a write that no run names");
    }
    broken.sort();
    broken.dedup();
    broken
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        max_shrink_iters: 40,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn the_command_runs_alone_and_after_the_last_write(writes in writes(), runs in runs(), quit_after in 0..14usize) {
        let dir = tempfile::tempdir().expect("a temp vault");
        let root = dir.path();
        let plan: String = runs
            .iter()
            .map(|r| format!("{} {}\n", r.length_ms as f64 / 1000.0, r.exit))
            .collect();
        std::fs::write(root.join("plan"), plan).expect("write the plan");
        let log = root.join("log");
        std::fs::write(&log, "").expect("write the log");
        let (lines, at_quit, notices) = runtime().block_on(async {
            let (controller, command, notices) = vault(root, EXAMPLE);
            let mut at_quit = None;
            for (n, write) in writes.iter().enumerate() {
                tokio::time::sleep(Duration::from_millis(write.pause_ms)).await;
                let name = PAGE_NAMES[write.page];
                append(&log, &[b"write ", name].concat());
                let path = PathBuf::from(OsString::from_vec(name.to_vec()));
                controller.run_post_write_hook(&path);
                if n == quit_after {
                    command.finish(AT_REST_WAITS).await;
                    at_quit = Some(lines_of(&log));
                }
            }
            (at_rest(&command, &log).await, at_quit, notices.seen())
        });
        if let Some(lines) = at_quit {
            let last = lines.last().expect("a write");
            prop_assert!(last.starts_with("end"), "the quit did not wait\n{}", lines.join("\n"));
            let broken = broken(&lines);
            prop_assert!(broken.is_empty(), "at the quit: {broken:?}\n{}", lines.join("\n"));
        }
        prop_assert_eq!(notices, expected_notices(&lines));
        let broken = broken(&lines);
        prop_assert!(broken.is_empty(), "{broken:?}\n{}", lines.join("\n"));
    }

    /// Linux starts no process with a larger variable.
    #[test]
    fn many_paths_are_split_and_none_is_lost(
        lengths in prop::collection::vec(prop_oneof![1..200usize, 20_000..60_000usize], 1..40),
    ) {
        let paths: Vec<String> = lengths.iter().map(|n| "p".repeat(*n)).collect();
        let joined = paths.join("\n");
        let runs = per_run(&joined);
        prop_assert!(runs.iter().all(|r| !r.is_empty() && r.join("\n").len() < PATHS_PER_RUN));
        prop_assert_eq!(runs.concat(), paths);
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime")
}

/// The path of jj. The command runs in a login shell, whose search path can
/// differ from the one of this process.
fn jj() -> String {
    let found = std::process::Command::new("sh")
        .args(["-c", "command -v jj"])
        .output()
        .expect("run sh");
    assert!(
        found.status.success(),
        "this test needs jj on the PATH: it checks what jj does to the files"
    );
    String::from_utf8(found.stdout)
        .expect("a UTF-8 path")
        .trim()
        .to_string()
}

/// Not a property test: the fault is in the order of the steps inside
/// concurrent jj processes, which no generator draws.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jj_new_after_each_write_never_puts_older_bytes_back() {
    const BURSTS: usize = 50;
    const PAGES: usize = 4;
    let jj = jj();
    let dir = tempfile::tempdir().expect("a temp folder");
    let root = dir.path().join("vault");
    std::fs::create_dir(&root).expect("make the vault");
    let config = dir.path().join("jj.toml");
    std::fs::write(
        &config,
        "user.name = \"a\"\nuser.email = \"a@b.c\"\nsnapshot.auto-update-stale = true\n",
    )
    .expect("write");
    for n in 0..200 {
        std::fs::write(root.join(format!("f{n}.org")), format!("file {n}\n")).expect("write");
    }
    let page = |n: usize| root.join(format!("page{n}.org"));
    let mut newest = [0; PAGES];
    for n in 0..PAGES {
        std::fs::write(page(n), "0").expect("write");
    }
    for args in [&["git", "init", "--colocate"][..], &["new"][..]] {
        let made = std::process::Command::new(&jj)
            .args(args)
            .current_dir(&root)
            .env("JJ_CONFIG", &config)
            .output()
            .expect("run jj");
        assert!(made.status.success(), "jj {args:?}: {made:?}");
    }
    let log = dir.path().join("log");
    std::fs::write(&log, "").expect("write the log");
    // The runs change a file of the repository: with files at rest, runs side
    // by side do not put older bytes back.
    let command = format!(
        "echo start >> '{log}'; JJ_CONFIG='{config}' '{jj}' new 2>> jj.err; rc=$?; \
         echo \"end $rc\" >> '{log}'; exit $rc",
        log = log.display(),
        config = config.display(),
    );
    let (controller, command, _) = vault(&root, &command);

    let mut older = Vec::new();
    let mut look = |when: String, newest: &[usize; PAGES]| {
        for (n, value) in newest.iter().enumerate() {
            let held = std::fs::read_to_string(page(n)).expect("read a page");
            if held != value.to_string() {
                older.push(format!("{when}: page {n} holds {held}, newest is {value}"));
            }
        }
    };
    let mut lines = Vec::new();
    for burst in 1..=BURSTS {
        for n in 0..PAGES {
            newest[n] = burst;
            let staged = dir.path().join("staged");
            std::fs::write(&staged, burst.to_string()).expect("write");
            std::fs::rename(&staged, page(n)).expect("rename");
            controller.run_post_write_hook(&page(n));
            look(format!("burst {burst}, after page {n}"), &newest);
        }
        lines = at_rest(&command, &log).await;
        look(format!("at rest after burst {burst}"), &newest);
    }
    let failed = lines
        .iter()
        .filter(|l| l.starts_with("end") && *l != "end 0");
    println!(
        "{} runs, {} failed, {} older reads",
        lines.len() / 2,
        failed.count(),
        older.len()
    );
    assert!(
        older.is_empty(),
        "older bytes came back:\n{}",
        older.join("\n")
    );
}

/// Runs until the test writes the file `go`.
const WAITS: &str = "echo start >> log; while [ ! -e go ]; do sleep 0.01; done; echo end >> log";

/// Not a property test: the one input is a quit that gives up on the run.
#[test]
fn a_quit_that_gives_up_leaves_the_run_alive() {
    let dir = tempfile::tempdir().expect("a temp vault");
    let root = dir.path();
    let log = root.join("log");
    std::fs::write(&log, "").expect("write the log");
    let runtime = runtime();
    runtime.block_on(async {
        let (controller, command, _) = vault(root, WAITS);
        controller.run_post_write_hook(Path::new("a.org"));
        while lines_of(&log).is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        command.finish(Duration::from_millis(100)).await;
    });
    drop(runtime);
    let after_the_quit = lines_of(&log);
    std::fs::write(root.join("go"), "").expect("let the command end");
    assert_eq!(after_the_quit, ["start"], "the run still goes");
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while lines_of(&log).len() < 2 {
        assert!(
            std::time::Instant::now() < until,
            "the run did not reach its end"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Not a property test: the one input is the time limit. The clock is paused
/// until the notice, so it jumps to the limit while the command waits for `go`.
#[tokio::test(start_paused = true)]
async fn a_command_that_does_not_end_gives_a_notice_and_no_second_run() {
    let dir = tempfile::tempdir().expect("a temp vault");
    let root = dir.path();
    let log = root.join("log");
    std::fs::write(&log, "").expect("write the log");
    let (controller, command, notices) = vault(root, WAITS);
    let started = std::time::Instant::now();
    let real_wait = || {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "nothing happens"
        );
        tokio::time::sleep(Duration::from_millis(100))
    };

    controller.run_post_write_hook(Path::new("a.org"));
    while notices.seen().is_empty() || lines_of(&log).is_empty() {
        real_wait().await;
    }
    tokio::time::resume();
    controller.run_post_write_hook(Path::new("b.org"));
    let warned = root.join("warned");
    let warnings = std::fs::File::create(&warned).expect("create the file of the warnings");
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Arc::new(warnings))
        .with_ansi(false)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    command.finish(Duration::from_millis(200)).await;
    drop(guard);
    let warned = std::fs::read_to_string(warned).expect("read the warnings");
    assert!(
        warned.contains("the quit does not wait longer"),
        "the quit gave up without a word: {warned:?}"
    );
    assert_eq!(lines_of(&log), ["start"], "no run beside the first one");
    assert_eq!(notices.seen().len(), 1);
    assert!(
        notices.seen()[0].contains("60 seconds"),
        "{:?}",
        notices.seen()
    );

    std::fs::write(root.join("go"), "").expect("let the command end");
    while lines_of(&log).len() < 4 {
        real_wait().await;
    }
    command.finish(QUIT_WAITS).await;
    assert_eq!(lines_of(&log), ["start", "end", "start", "end"]);
    assert_eq!(notices.seen()[1..], [ENDED.to_string()]);
}
