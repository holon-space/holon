//! Rig J: the session slot of a mobile process, with windows on their own
//! threads and boots that the test holds.
//!
//! @pbt kind state-machine
//! @pbt covers running-session-slot — at most one boot, every window gets
//! the one session, a failed or panicked boot empties the slot, a window
//! stays responsive and ends at once while a boot runs, the process setup
//! runs once
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone has one
//! session per process and never a second window

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

use futures::executor::LocalPool;
use futures::task::LocalSpawnExt;
use holon::storage::turso::TursoBackend;
use holon_app::BootComponent;
use holon_app::BootError;
use holon_app::BootStage;
use holon_gpui::running_session::SessionSlot;
use holon_gpui::running_session::process_start;
use proptest::prelude::*;

const ANSWER: Duration = Duration::from_secs(10);
const SETTLED: Duration = Duration::from_millis(30);

#[derive(Debug)]
struct Booted {
    boot: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Good,
    Fail,
    Panic,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Event {
    Pause,
    Stop,
    SaveState,
}

#[derive(Clone, Debug)]
enum Op {
    Start,
    End(usize),
    Event(usize, Event),
    Release(Outcome),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => Just(Op::Start),
        2 => any::<usize>().prop_map(Op::End),
        2 => (any::<usize>(), prop_oneof![Just(Event::Pause), Just(Event::Stop), Just(Event::SaveState)])
            .prop_map(|(w, e)| Op::Event(w, e)),
        3 => prop_oneof![
            2 => Just(Outcome::Good),
            1 => Just(Outcome::Fail),
            1 => Just(Outcome::Panic),
        ]
        .prop_map(Op::Release),
    ]
}

enum ToWindow {
    Event(Event),
    End,
}

enum FromWindow {
    /// The window has called, and the call waits for a boot.
    Waits(usize),
    Read(usize, Event),
    Opened(usize, Arc<Booted>),
    Failed(usize, String),
    Gone(usize),
}

/// A boot the test holds until it releases it.
struct HeldBoot {
    window: usize,
    release: mpsc::Sender<Outcome>,
}

struct Boots {
    started: mpsc::Sender<HeldBoot>,
    running: AtomicUsize,
    most_at_once: AtomicUsize,
    count: AtomicUsize,
}

impl Boots {
    fn boot(self: Arc<Self>, window: usize) -> Result<Booted, BootError> {
        let boot = self.count.fetch_add(1, Ordering::SeqCst);
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_at_once.fetch_max(now, Ordering::SeqCst);
        let (release, released) = mpsc::channel();
        self.started
            .send(HeldBoot { window, release })
            .expect("the test listens for boots");
        let outcome = released.recv();
        self.running.fetch_sub(1, Ordering::SeqCst);
        match outcome.expect("the test releases every boot it holds") {
            Outcome::Good => Ok(Booted { boot }),
            Outcome::Fail => Err(BootError::new(
                BootComponent::Config,
                BootStage::ConfigLoad,
                anyhow::anyhow!("planted boot failure {boot}"),
            )),
            Outcome::Panic => panic!("planted boot panic {boot}"),
        }
    }
}

struct Window {
    to: mpsc::Sender<ToWindow>,
    opened: bool,
    failed: bool,
}

fn spawn_window(
    id: usize,
    slot: &'static SessionSlot<Booted>,
    boots: Arc<Boots>,
    report: mpsc::Sender<FromWindow>,
) -> Window {
    let (to, commands) = mpsc::channel();
    std::thread::spawn(move || {
        let mut pool = LocalPool::new();
        let joined = slot.join_or_boot(move || boots.boot(id));
        let result = Arc::new(Mutex::new(None));
        let into = result.clone();
        pool.spawner()
            .spawn_local(async move {
                *into.lock().unwrap() = Some(joined.await);
            })
            .expect("spawn the join");
        pool.run_until_stalled();
        if result.lock().unwrap().is_none() {
            report
                .send(FromWindow::Waits(id))
                .expect("the test listens");
        }
        loop {
            pool.run_until_stalled();
            if let Some(joined) = result.lock().unwrap().take() {
                let sent = match joined {
                    Ok(session) => report.send(FromWindow::Opened(id, session)),
                    Err(e) => report.send(FromWindow::Failed(id, format!("{e}"))),
                };
                sent.expect("the test listens");
            }
            match commands.recv_timeout(Duration::from_millis(2)) {
                Ok(ToWindow::Event(event)) => report
                    .send(FromWindow::Read(id, event))
                    .expect("the test listens"),
                Ok(ToWindow::End) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("window {id} lost the test"),
            }
        }
        drop(pool);
        report.send(FromWindow::Gone(id)).expect("the test listens");
    });
    Window {
        to,
        opened: false,
        failed: false,
    }
}

#[derive(Default, Debug)]
struct Draws {
    end_during_boot: usize,
    second_caller_during_boot: usize,
    failed_then_good: usize,
    panic: usize,
}

#[derive(PartialEq, Eq)]
enum Model {
    Empty,
    Booting,
    Running,
}

struct Case {
    slot: &'static SessionSlot<Booted>,
    boots: Arc<Boots>,
    held_rx: mpsc::Receiver<HeldBoot>,
    from_rx: mpsc::Receiver<FromWindow>,
    from_tx: mpsc::Sender<FromWindow>,
    windows: BTreeMap<usize, Window>,
    next_id: usize,
    model: Model,
    held: Option<HeldBoot>,
    session: Option<Arc<Booted>>,
    failed_boot: bool,
    draws: Draws,
}

impl Case {
    fn new() -> Self {
        let (started, held_rx) = mpsc::channel();
        let (from_tx, from_rx) = mpsc::channel();
        Self {
            slot: Box::leak(Box::new(SessionSlot::new(process_start().clone()))),
            boots: Arc::new(Boots {
                started,
                running: AtomicUsize::new(0),
                most_at_once: AtomicUsize::new(0),
                count: AtomicUsize::new(0),
            }),
            held_rx,
            from_rx,
            from_tx,
            windows: BTreeMap::new(),
            next_id: 0,
            model: Model::Empty,
            held: None,
            session: None,
            failed_boot: false,
            draws: Draws::default(),
        }
    }

    fn answer(&self, what: &str) -> FromWindow {
        self.from_rx
            .recv_timeout(ANSWER)
            .unwrap_or_else(|_| panic!("no window answered within {ANSWER:?}: {what}"))
    }

    fn expect_boot(&mut self, who: &str) {
        let held = self
            .held_rx
            .recv_timeout(ANSWER)
            .unwrap_or_else(|_| panic!("no boot started within {ANSWER:?} after {who}"));
        self.held = Some(held);
        self.model = Model::Booting;
    }

    fn opened(&mut self, id: usize, session: Arc<Booted>) {
        match &self.session {
            Some(s) => assert!(
                Arc::ptr_eq(s, &session),
                "window {id} has session of boot {} beside the session of boot {}",
                session.boot,
                s.boot
            ),
            None => self.session = Some(session),
        }
        self.windows
            .get_mut(&id)
            .expect("an open window lives")
            .opened = true;
    }

    fn waiting(&self) -> Vec<usize> {
        self.windows
            .iter()
            .filter(|(_, w)| !w.opened && !w.failed)
            .map(|(id, _)| *id)
            .collect()
    }

    fn pick(&self, pick: usize) -> Option<usize> {
        let n = self.windows.len();
        (n > 0).then(|| *self.windows.keys().nth(pick % n).expect("in range"))
    }

    fn start(&mut self) {
        let id = self.next_id;
        self.next_id += 1;
        let window = spawn_window(id, self.slot, self.boots.clone(), self.from_tx.clone());
        self.windows.insert(id, window);
        match self.model {
            Model::Empty => {
                self.expect_boot("the first window");
                self.waits(id);
            }
            Model::Booting => {
                self.waits(id);
                self.draws.second_caller_during_boot += 1;
            }
            Model::Running => {
                let mut answer = self.answer("a window on a running session");
                // The boot of an ended window may not be in the slot yet.
                if matches!(answer, FromWindow::Waits(w) if w == id) {
                    answer = self.answer("a window on a running session");
                }
                match answer {
                    FromWindow::Opened(w, s) if w == id => self.opened(id, s),
                    _ => panic!("window {id} did not join the running session"),
                }
            }
        }
    }

    fn waits(&self, id: usize) {
        match self.answer("a window that waits for a boot") {
            FromWindow::Waits(w) if w == id => {}
            _ => panic!("window {id} does not wait for the boot"),
        }
    }

    fn end(&mut self, pick: usize) {
        let Some(id) = self.pick(pick) else {
            return;
        };
        if self.model == Model::Booting {
            self.draws.end_during_boot += 1;
        }
        self.windows[&id]
            .to
            .send(ToWindow::End)
            .expect("the window listens");
        match self.answer("the end of a window") {
            FromWindow::Gone(w) if w == id => {}
            _ => panic!("window {id} did not end at once"),
        }
        self.windows.remove(&id);
    }

    fn event(&mut self, pick: usize, event: Event) {
        let Some(id) = self.pick(pick) else {
            return;
        };
        self.windows[&id]
            .to
            .send(ToWindow::Event(event))
            .expect("the window listens");
        match self.answer("an event") {
            FromWindow::Read(w, read) if w == id && read == event => {}
            _ => panic!("window {id} did not read {event:?}"),
        }
    }

    fn release(&mut self, outcome: Outcome) {
        let Some(held) = self.held.take() else {
            return;
        };
        let booter = held.window;
        held.release
            .send(outcome)
            .expect("the boot waits for its release");
        let waiting = self.waiting();
        match outcome {
            Outcome::Good => {
                if self.failed_boot {
                    self.draws.failed_then_good += 1;
                }
                self.model = Model::Running;
                for _ in &waiting {
                    match self.answer("a window waiting for a good boot") {
                        FromWindow::Opened(w, s) => self.opened(w, s),
                        _ => panic!("a waiting window got no session"),
                    }
                }
            }
            Outcome::Fail | Outcome::Panic => {
                self.failed_boot = true;
                if outcome == Outcome::Panic {
                    self.draws.panic += 1;
                }
                if self.windows.contains_key(&booter) {
                    match self.answer("the window of a failed boot") {
                        FromWindow::Failed(w, error) if w == booter => {
                            let cause = match outcome {
                                Outcome::Panic => "planted boot panic",
                                _ => "planted boot failure",
                            };
                            assert!(error.contains(cause), "{error:?} does not name {cause:?}");
                        }
                        _ => panic!("window {booter} got no error from its failed boot"),
                    }
                    self.windows.get_mut(&booter).expect("lives").failed = true;
                }
                self.model = Model::Empty;
                if waiting.iter().any(|w| *w != booter) {
                    self.expect_boot("a failed boot with waiting windows");
                }
            }
        }
    }

    fn finish(mut self) -> Draws {
        if self.model == Model::Booting {
            self.release(Outcome::Good);
        }
        std::thread::sleep(SETTLED);
        assert_eq!(
            self.boots.most_at_once.load(Ordering::SeqCst),
            if self.boots.count.load(Ordering::SeqCst) == 0 {
                0
            } else {
                1
            },
            "more than one boot ran at a time"
        );
        assert!(
            self.held_rx.try_recv().is_err(),
            "a boot started that no window needed"
        );
        for (id, window) in std::mem::take(&mut self.windows) {
            assert!(
                window.opened || window.failed,
                "window {id} never got the session"
            );
            window.to.send(ToWindow::End).expect("the window listens");
            match self.answer("the last end") {
                FromWindow::Gone(_) => {}
                _ => panic!("window {id} did not end"),
            }
        }
        self.draws
    }
}

fn run_case(ops: &[Op]) -> Draws {
    let mut case = Case::new();
    for op in ops {
        match op {
            Op::Start if case.next_id < 4 => case.start(),
            Op::Start => {}
            Op::End(w) => case.end(*w),
            Op::Event(w, e) => case.event(*w, *e),
            Op::Release(o) => case.release(*o),
        }
    }
    case.finish()
}

/// Holds each event and each outcome of a boot.
fn fixed_case() -> [Op; 11] {
    [
        Op::Start,
        Op::Event(0, Event::Pause),
        Op::Event(0, Event::Stop),
        Op::Event(0, Event::SaveState),
        Op::Release(Outcome::Fail),
        Op::Start,
        Op::Release(Outcome::Panic),
        Op::Start,
        Op::Release(Outcome::Good),
        Op::Start,
        Op::End(0),
    ]
}

#[test]
fn one_session_per_process_whatever_the_windows_do() {
    let fixed = run_case(&fixed_case());
    assert!(
        fixed.failed_then_good > 0 && fixed.panic > 0,
        "the fixed case reaches each outcome of a boot: {fixed:?}"
    );
    let totals = Mutex::new(Draws::default());
    let cases = 512;
    proptest!(ProptestConfig { cases, failure_persistence: None, ..ProptestConfig::default() },
    |(ops in prop::collection::vec(op(), 1..14))| {
        let draws = run_case(&ops);
        let mut t = totals.lock().unwrap();
        t.end_during_boot += usize::from(draws.end_during_boot > 0);
        t.second_caller_during_boot += usize::from(draws.second_caller_during_boot > 0);
        t.failed_then_good += usize::from(draws.failed_then_good > 0);
        t.panic += usize::from(draws.panic > 0);
    });
    let t = totals.into_inner().unwrap();
    eprintln!("rig J draws in {cases} cases: {t:?}");
    for (name, n) in [
        ("an end during the boot", t.end_during_boot),
        (
            "a second caller during the boot",
            t.second_caller_during_boot,
        ),
        ("a failed boot and then a good one", t.failed_then_good),
        ("a panic", t.panic),
    ] {
        assert!(
            n >= 20,
            "required draw '{name}' occurred in {n} of {cases} cases, below 20"
        );
    }
}

/// The platform's panic hook and the panic record are set up per process;
/// a second window must not replace the record's hook.
#[test]
fn a_crash_after_any_number_of_windows_is_recorded() {
    // The panic record stays armed for the process, so its folder does too.
    let record_dir = tempfile::tempdir().expect("tempdir").keep();
    let crash = AtomicUsize::new(0);
    proptest!(ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() },
    |(windows in 1usize..=4)| {
        for _ in 0..windows {
            let record_dir = record_dir.clone();
            holon_gpui::running_session::once_per_process(move || {
                std::panic::set_hook(Box::new(|info| eprintln!("platform hook: {info}")));
                holon_frontend::panic_record::arm(&record_dir);
            });
        }
        let message = format!("slot crash {} after {windows} windows", crash.fetch_add(1, Ordering::SeqCst));
        let thrown = message.clone();
        let crashed = std::thread::Builder::new()
            .name("slot-crash".into())
            .spawn(move || panic!("{thrown}"))
            .expect("spawn")
            .join();
        prop_assert!(crashed.is_err());
        let record = read_record(&record_dir);
        prop_assert_eq!(
            record.message,
            format!("{message} ({})", holon_frontend::panic_record::NOT_SHOWN_NOTE),
            "the crash is not in the panic record"
        );
    });
}

fn read_record(dir: &Path) -> holon_frontend::panic_record::PanicRecord {
    let path = dir.join(holon_frontend::panic_record::RECORD_FILE);
    let bytes = std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "the crash is not in the panic record: read {}: {e}",
            path.display()
        )
    });
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// The booted session lives for the process, so its folder does too.
struct RealBootPaths {
    dir: Option<tempfile::TempDir>,
    config_dir: PathBuf,
    vault: PathBuf,
    db_path: PathBuf,
}

fn real_boot_paths() -> RealBootPaths {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonical tempdir");
    let config_dir = root.join("config");
    let vault = root.join("vault");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::create_dir_all(&vault).expect("vault dir");
    RealBootPaths {
        dir: Some(dir),
        db_path: root.join("db").join("holon.db"),
        config_dir,
        vault,
    }
}

fn real_boot(
    slot: &'static SessionSlot<holon_gpui::running_session::RunningSession>,
    db_path: PathBuf,
    vault: PathBuf,
    config_dir: PathBuf,
) -> Result<Arc<holon_gpui::running_session::RunningSession>, BootError> {
    futures::executor::block_on(slot.join_or_boot(move || {
        holon_gpui::running_session::boot_session(
            Some(db_path),
            Some(vault),
            config_dir,
            Default::default(),
        )
    }))
}

const NO_MCP: &str = "[mcp]\nenabled = false\n";

/// The real boot fails on a holon.toml that does not parse; then the file is
/// repaired. The next window boots again and gets a session.
#[test]
fn a_real_boot_after_a_config_that_does_not_parse() {
    let p = real_boot_paths();
    let slot = Box::leak(Box::new(SessionSlot::new(process_start().clone())));
    std::fs::write(p.config_dir.join("holon.toml"), "[mcp\nenabled = ").expect("write");
    let failed = real_boot(
        slot,
        p.db_path.clone(),
        p.vault.clone(),
        p.config_dir.clone(),
    )
    .err()
    .expect("a holon.toml that does not parse fails the boot");
    assert_eq!(failed.stage, BootStage::ConfigLoad, "{failed}");

    std::fs::write(p.config_dir.join("holon.toml"), NO_MCP).expect("write");
    let first = real_boot(
        slot,
        p.db_path.clone(),
        p.vault.clone(),
        p.config_dir.clone(),
    )
    .unwrap_or_else(|e| panic!("the repaired config boots: {e}"));
    let joined = real_boot(
        slot,
        p.db_path.clone(),
        p.vault.clone(),
        p.config_dir.clone(),
    )
    .expect("the next window joins");
    assert!(
        Arc::ptr_eq(&first, &joined),
        "the next window joins the same session"
    );
}

/// The real boot fails after it took the vault lock (its database path is a
/// directory). The repaired boot takes the same vault, so
/// the failed one must have freed the lock.
#[test]
fn a_real_boot_after_a_boot_that_failed_holding_the_vault_lock() {
    let p = real_boot_paths();
    let slot = Box::leak(Box::new(SessionSlot::new(process_start().clone())));
    std::fs::write(p.config_dir.join("holon.toml"), NO_MCP).expect("write");
    std::fs::create_dir_all(&p.db_path).expect("a directory where the database goes");
    let failed = real_boot(
        slot,
        p.db_path.clone(),
        p.vault.clone(),
        p.config_dir.clone(),
    )
    .err()
    .expect("a database path that is a directory fails the boot");
    // GpuiModule takes the vault lock before it opens the database.
    assert_eq!(failed.component, BootComponent::Turso, "{failed}");

    std::fs::remove_dir(&p.db_path).expect("repair the database path");
    real_boot(
        slot,
        p.db_path.clone(),
        p.vault.clone(),
        p.config_dir.clone(),
    )
    .unwrap_or_else(|e| panic!("the boot after a failed one gets the vault: {e}"));
}

/// The real boot fails after it opened its database, once with an error and
/// once with a panic. The failed boot must own the database no longer when its
/// window hears of it, so that the next boot opens the file itself.
fn a_failed_boot_frees_its_database(plant: impl FnOnce(&RealBootPaths) -> PathBuf, cause: &str) {
    let p = real_boot_paths();
    let slot: &'static SessionSlot<_> =
        Box::leak(Box::new(SessionSlot::new(process_start().clone())));
    std::fs::write(p.config_dir.join("holon.toml"), NO_MCP).expect("write");
    let in_the_way = plant(&p);
    let boot = || {
        real_boot(
            slot,
            p.db_path.clone(),
            p.vault.clone(),
            p.config_dir.clone(),
        )
    };
    let failed = boot().err().expect("the planted path fails the boot");
    let report = failed.structured_report();
    assert!(report.contains(cause), "{report}");
    assert!(
        p.db_path.is_file(),
        "the boot failed before it opened: {report}"
    );

    let next = TursoBackend::open_database(&p.db_path).expect("open the database");
    assert_eq!(
        Arc::strong_count(&next),
        1,
        "the failed boot still owns the database: {report}"
    );
    drop(next);

    std::fs::remove_dir(&in_the_way).expect("repair");
    boot().unwrap_or_else(|e| panic!("the boot after a failed one: {e}"));
}

#[test]
fn a_boot_that_ends_with_an_error_frees_its_database() {
    a_failed_boot_frees_its_database(
        |p| {
            let state = p
                .db_path
                .parent()
                .expect("a database folder")
                .join(".holon");
            let marker = state.join("consolidator");
            std::fs::create_dir_all(&marker).expect("a directory where the marker goes");
            marker
        },
        "consolidator",
    );
}

#[test]
fn a_boot_that_panics_frees_its_database() {
    a_failed_boot_frees_its_database(
        |p| {
            let sidecar = p
                .vault
                .join(".loro")
                .join(holon_loro::loro_sync_controller::SIDECAR_FILENAME);
            std::fs::create_dir_all(&sidecar).expect("a directory where the watermark goes");
            sidecar
        },
        "reading the sync watermark sidecar",
    );
}

/// A task of the failed boot still has the database open after the limit. The
/// next boot refuses to start on that object; the boot after the task succeeds.
#[test]
fn a_boot_beside_a_task_of_the_failed_one_is_refused() {
    let p = real_boot_paths();
    let slot: &'static SessionSlot<_> =
        Box::leak(Box::new(SessionSlot::new(process_start().clone())));
    std::fs::write(p.config_dir.join("holon.toml"), NO_MCP).expect("write");
    let loro_dir = p.vault.join(".loro");
    std::fs::create_dir_all(&loro_dir).expect("loro dir");
    // The boot reads this pipe after it opened its database, and waits there.
    let pipe = loro_dir.join(holon_loro::loro_sync_controller::SIDECAR_FILENAME);
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .expect("run mkfifo");
    assert!(made.success(), "mkfifo: {made}");
    let boot = || {
        real_boot(
            slot,
            p.db_path.clone(),
            p.vault.clone(),
            p.config_dir.clone(),
        )
    };

    let (failed, kept) = std::thread::scope(|scope| {
        let failed = scope.spawn(|| boot().err().expect("the watermark fails the boot"));
        let mut watermark = std::fs::OpenOptions::new()
            .write(true)
            .open(&pipe)
            .expect("the boot reads the pipe");
        let kept = TursoBackend::open_database(&p.db_path).expect("open the database");
        assert!(
            Arc::strong_count(&kept) > 1,
            "the boot waits without its database"
        );
        std::io::Write::write_all(&mut watermark, &[0xff; 16]).expect("write no watermark");
        drop(watermark);
        (failed.join().expect("the first window"), kept)
    });
    let report = failed.structured_report();
    assert!(report.contains("does not decode"), "{report}");
    std::fs::remove_file(&pipe).expect("repair");

    let refused = boot()
        .err()
        .expect("a boot on the database object of the failed one");
    let report = refused.structured_report();
    assert!(
        report.contains("the last start of Holon has not ended"),
        "{report}"
    );
    assert_eq!(
        Arc::strong_count(&kept),
        1,
        "the refused boot opened the database: {report}"
    );

    drop(kept);
    boot().unwrap_or_else(|e| panic!("the boot after the task ended: {e}"));
}

impl Drop for RealBootPaths {
    fn drop(&mut self) {
        std::mem::forget(self.dir.take());
    }
}
