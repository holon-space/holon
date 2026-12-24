//! A session that ended owns its database no longer, so a restart inside one
//! process reads the file again, as a new process does.
//!
//! Example-based: the inputs are the closed product of rig, end, Loro and log,
//! and every member runs as a test of its own name.
//!
//! @pbt kind harness
//! @pbt covers restart-reads-file — an ended session leaves its database
//! without an owner, and the next session sees a row another process wrote
//! between the two

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;

use fluxdi::Injector;
use fluxdi::Provider;
use fluxdi::Shared;
use holon::api::BackendEngine;
use holon::api::net_guard::NetGuard;
use holon::api::operation_dispatcher::OperationDispatcher;
use holon::di::DatabasePathConfig;
use holon::storage::turso::ConnectOpts;
use holon::storage::turso::DbHandle;
use holon::storage::turso::TursoBackend;
use holon_api::EntityUri;
use holon_api::Value;
use holon_core::OperationProvider;
use holon_core::file_format::TypedRowSink;
use holon_orgmode::OrgSyncIdleSignal;
use tokio::runtime::Runtime;

use crate::TestEnvironment;
use crate::pbt::frontend_slice::components::HeadlessFrontendComponent;
use crate::pbt::frontend_slice::components::RebootGap;

const PAGE_FILE: &str = "restart-page.org";
const PAGE_ID: &str = "restart-page";
const PAGE: &str = "#+TITLE: Restart page\n#+ID: restart-page\n* First note\n";

/// How long an ended session may take to let go of its database.
const FREE_WITHIN: Duration = Duration::from_secs(10);
const SETTLE_WITHIN: Duration = Duration::from_secs(30);

thread_local! {
    static BETWEEN_SESSIONS: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

/// Where both rigs stand when the old session is dropped, before they look at
/// its database themselves.
pub(crate) fn between_sessions() {
    if let Some(run) = BETWEEN_SESSIONS.take() {
        run();
    }
}

#[derive(Clone, Copy)]
enum Rig {
    TestEnvironment,
    HeadlessFrontendComponent,
}

#[derive(Clone, Copy)]
enum End {
    Stop,
    Crash,
}

#[derive(Clone, Copy)]
struct Kind {
    rig: Rig,
    end: End,
    loro: bool,
}

/// What the other process leaves of the write-ahead log.
#[derive(Clone, Copy, PartialEq)]
enum Log {
    Kept,
    Emptied,
}

enum Running {
    TestEnvironment(Box<TestEnvironment>),
    HeadlessFrontendComponent(Box<HeadlessFrontendComponent>),
}

impl Running {
    async fn start(kind: Kind, runtime: Arc<Runtime>) -> Self {
        match kind.rig {
            Rig::TestEnvironment => {
                let app = TestEnvironment::new(runtime).expect("create the environment");
                app.set_enable_loro(kind.loro);
                app.write_org_file(PAGE_FILE, PAGE)
                    .await
                    .expect("write the page");
                app.start_app(true).await.expect("start the app");
                Self::TestEnvironment(Box::new(app))
            }
            Rig::HeadlessFrontendComponent => Self::HeadlessFrontendComponent(Box::new(
                HeadlessFrontendComponent::new_with_loro(
                    &[(PAGE_FILE, PAGE)],
                    Duration::from_millis(300),
                    kind.loro,
                )
                .await,
            )),
        }
    }

    fn injector(&self) -> Injector {
        match self {
            Self::TestEnvironment(app) => app.injector().expect("the app runs").clone(),
            Self::HeadlessFrontendComponent(component) => component.injector(),
        }
    }

    fn database(&self) -> DbHandle {
        let engine = self.injector().resolve::<BackendEngine>();
        engine.db_handle().clone()
    }

    /// End the session, run `between`, start the next session on the same
    /// files.
    async fn restart(&mut self, end: End, between: impl FnOnce() + 'static) {
        wait_for_the_write_back(&self.injector()).await;
        BETWEEN_SESSIONS.set(Some(Box::new(between)));
        match self {
            Self::TestEnvironment(app) => {
                match end {
                    End::Stop => app.stop_app().await,
                    End::Crash => app.kill_app().await,
                }
                .expect("end the session");
                app.start_app(true).await.expect("start the app again");
            }
            Self::HeadlessFrontendComponent(component) => {
                component
                    .reboot_through(match end {
                        End::Stop => RebootGap::Nothing,
                        End::Crash => RebootGap::Crashed {
                            doc: EntityUri::block(PAGE_ID),
                            retitle: None,
                            owed: false,
                        },
                    })
                    .await;
            }
        }
        assert!(
            BETWEEN_SESSIONS.take().is_none(),
            "the rig never stood between its two sessions"
        );
    }
}

/// A crash of the component states what the write-back owes, so it must owe
/// nothing here.
async fn wait_for_the_write_back(injector: &Injector) {
    let idle = injector.resolve::<OrgSyncIdleSignal>();
    let settled = async {
        loop {
            let progressed = idle.progressed();
            if idle.writeback_unsettled().is_empty() {
                return;
            }
            progressed.await;
        }
    };
    if tokio::time::timeout(SETTLE_WITHIN, settled).await.is_err() {
        panic!(
            "the write-back is not settled after {SETTLE_WITHIN:?}: {:?}",
            idle.writeback_unsettled()
        );
    }
}

/// One at a time: a crash arms a point that belongs to the whole process, and
/// the end of any other session would take it.
fn run<F: Future<Output = ()>>(test: impl FnOnce(Arc<Runtime>) -> F) {
    static ALONE: Mutex<()> = Mutex::new(());
    let _alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("build the runtime"),
    );
    runtime.block_on(test(runtime.clone()));
}

/// Lives as long as the container it is registered in.
struct ContainerLife;

struct Service {
    name: String,
    holds_the_container: Box<dyn Fn() -> bool>,
}

impl Service {
    fn new<T: ?Sized + 'static>(name: String, service: &Arc<T>, container: usize) -> Self {
        let service = Arc::downgrade(service);
        Self {
            name,
            holds_the_container: Box::new(move || {
                service
                    .upgrade()
                    .is_some_and(|service| has_a_field_on(&*service, container))
            }),
        }
    }
}

const _: () = assert!(size_of::<Injector>() == size_of::<usize>());

/// Every clone of `injector` is this same word.
fn address_of(injector: &Injector) -> usize {
    // SAFETY: an `Injector` is one `Arc`, and the assertion above pins its
    // size.
    unsafe { std::mem::transmute_copy::<Injector, usize>(injector) }
}

/// Whether `service` itself, not something behind a pointer, holds the
/// container at address `container`.
fn has_a_field_on<T: ?Sized>(service: &T, container: usize) -> bool {
    let first = std::ptr::from_ref(service).cast::<usize>();
    first.is_aligned()
        && (0..size_of_val(service) / size_of::<usize>()).any(|word| {
            // SAFETY: the word is aligned and lies inside `service`.
            unsafe { first.add(word).read_volatile() == container }
        })
}

/// A session seen through weak pointers, so that watching it does not keep it.
struct Witness {
    database_owners: Box<dyn Fn() -> usize>,
    container: Weak<ContainerLife>,
    services: Vec<Service>,
}

impl Witness {
    async fn of(injector: &Injector) -> Self {
        let path = injector.resolve::<DatabasePathConfig>().path.clone();
        let database =
            Arc::downgrade(&TursoBackend::open_database(&path).expect("the open database"));
        assert!(
            database.strong_count() > 0,
            "the witness must watch the object of the session, not one of its own"
        );

        injector.provide::<ContainerLife>(Provider::root(|_| Shared::new(ContainerLife)));
        let container = Arc::downgrade(&injector.resolve::<ContainerLife>());

        let address = address_of(injector);
        let mut services = vec![
            Service::new(
                "NetGuard".into(),
                &injector.resolve_async::<dyn NetGuard>().await,
                address,
            ),
            Service::new(
                "TypedRowSink".into(),
                &injector.resolve_async::<dyn TypedRowSink>().await,
                address,
            ),
        ];
        // The dispatcher and not the container's set: a type can add a provider
        // of its own to the dispatcher.
        let dispatcher = injector.resolve_async::<OperationDispatcher>().await;
        for provider in dispatcher.providers() {
            let operations: Vec<String> = provider
                .operations()
                .iter()
                .take(3)
                .map(|op| format!("{}.{}", op.entity_name, op.name))
                .collect();
            services.push(Service::new(
                format!("OperationProvider of {operations:?}"),
                &provider,
                address,
            ));
        }
        Self {
            database_owners: Box::new(move || database.strong_count()),
            container,
            services,
        }
    }

    /// Panics naming the owners when the session still has its database.
    fn assert_the_database_is_free(&self) {
        let ended = Instant::now();
        while (self.database_owners)() > 0 && ended.elapsed() < FREE_WITHIN {
            std::thread::sleep(Duration::from_millis(10));
        }
        let owners = (self.database_owners)();
        if owners == 0 {
            return;
        }
        let holders: Vec<&str> = self
            .services
            .iter()
            .filter(|service| (service.holds_the_container)())
            .map(|service| service.name.as_str())
            .collect();
        let kept_by = match (self.container.upgrade(), holders.as_slice()) {
            (None, _) => "its container is gone, so the owner is outside of it".to_string(),
            (Some(_), []) => "its container is alive, and none of the watched services holds it \
                              in a field: look for a stored closure or another service"
                .to_string(),
            (Some(_), holders) => {
                format!("its container is alive, held by {}", holders.join(", "))
            }
        };
        panic!(
            "{owners} owner(s) of the database {FREE_WITHIN:?} after the end of its session, \
             expected 0; {kept_by}"
        );
    }
}

/// Two ends in a row: the second session boots over a filled store, the first
/// over an empty one.
fn an_ended_session_frees_its_database(kind: Kind) {
    run(async |runtime| {
        let mut app = Running::start(kind, runtime).await;
        for _ in 0..2 {
            let witness = Witness::of(&app.injector()).await;
            app.restart(kind.end, move || witness.assert_the_database_is_free())
                .await;
        }
    });
}

fn a_restart_reads_a_row_of_another_process(kind: Kind, log: Log) {
    run(async |runtime| {
        let mut app = Running::start(kind, runtime).await;
        let path = app.injector().resolve::<DatabasePathConfig>().path.clone();
        let database = app.database();
        database
            .execute_ddl("CREATE TABLE restart_outside (id TEXT PRIMARY KEY, v TEXT)")
            .await
            .expect("create the table");
        database
            .query(
                "INSERT INTO restart_outside VALUES ('r', 'inside')",
                HashMap::new(),
            )
            .await
            .expect("write the row");
        drop(database);

        app.restart(kind.end, move || write_from_another_process(&path, log))
            .await;

        let rows = app
            .database()
            .query(
                "SELECT v FROM restart_outside WHERE id = 'r'",
                HashMap::new(),
            )
            .await
            .expect("read the row");
        assert_eq!(
            rows,
            vec![HashMap::from([(
                "v".into(),
                Value::String("outside".into())
            )])],
            "the restarted session must read the row the other process wrote"
        );
    });
}

const CHILD_DB: &str = "HOLON_RESTART_CHILD_DB";
const CHILD_EMPTIES_LOG: &str = "HOLON_RESTART_CHILD_EMPTIES_LOG";

fn write_from_another_process(path: &Path, log: Log) {
    // `--exact` matches the test's path below the crate root.
    let (_crate_root, module) = module_path!().split_once("::").expect("a test module");
    let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"));
    child
        .args([
            "--exact",
            &format!("{module}::the_other_process"),
            "--nocapture",
        ])
        .env(CHILD_DB, path)
        // The free lock is part of what the test proves.
        .env_remove("LIMBO_DISABLE_FILE_LOCK");
    if log == Log::Emptied {
        child.env(CHILD_EMPTIES_LOG, "1");
    }
    let out = child.output().expect("run the other process");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && text.contains("1 passed"),
        "the other process could not write the database of the ended session: {text}"
    );
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    let left = std::fs::metadata(&wal)
        .unwrap_or_else(|e| panic!("size of {}: {e}", wal.display()))
        .len();
    assert_eq!(
        left == 0,
        log == Log::Emptied,
        "the other process left a log of {left} bytes"
    );
}

/// Writes only as the child of [`write_from_another_process`].
#[test]
fn the_other_process() {
    let Some(path) = std::env::var_os(CHILD_DB) else {
        return;
    };
    let database = TursoBackend::open_database(PathBuf::from(path))
        .unwrap_or_else(|e| panic!("open refused: {e}"));
    let connection = database.connect(ConnectOpts::new()).expect("connect");
    connection
        .execute("UPDATE restart_outside SET v = 'outside' WHERE id = 'r'")
        .expect("write the row");
    if std::env::var_os(CHILD_EMPTIES_LOG).is_some() {
        connection
            .prepare("PRAGMA wal_checkpoint(TRUNCATE)")
            .and_then(|mut checkpoint| checkpoint.run_collect_rows())
            .expect("empty the log");
    }
}

/// Without this a change of the container's layout would leave every owner
/// without a name.
#[test]
fn a_service_with_the_container_in_a_field_is_named() {
    struct Holder {
        _before: String,
        _container: Injector,
    }
    let container = Injector::root();
    let address = address_of(&container);
    let holder = Arc::new(Holder {
        _before: String::new(),
        _container: container.clone(),
    });
    assert!((Service::new("holder".into(), &holder, address).holds_the_container)());

    let other = Arc::new(Holder {
        _before: String::new(),
        _container: Injector::root(),
    });
    assert!(!(Service::new("other".into(), &other, address).holds_the_container)());
}

macro_rules! kinds {
    ($($name:ident: $rig:ident, $end:ident, loro $loro:literal;)*) => {$(
        mod $name {
            use super::*;

            const KIND: Kind = Kind { rig: Rig::$rig, end: End::$end, loro: $loro };

            #[test]
            fn frees_its_database() {
                an_ended_session_frees_its_database(KIND);
            }

            #[test]
            fn reads_the_file_with_its_log() {
                a_restart_reads_a_row_of_another_process(KIND, Log::Kept);
            }

            #[test]
            fn reads_the_file_with_an_emptied_log() {
                a_restart_reads_a_row_of_another_process(KIND, Log::Emptied);
            }
        }
    )*};
}

kinds! {
    environment_stop: TestEnvironment, Stop, loro false;
    environment_stop_loro: TestEnvironment, Stop, loro true;
    environment_crash: TestEnvironment, Crash, loro false;
    environment_crash_loro: TestEnvironment, Crash, loro true;
    component_stop: HeadlessFrontendComponent, Stop, loro false;
    component_stop_loro: HeadlessFrontendComponent, Stop, loro true;
    component_crash: HeadlessFrontendComponent, Crash, loro false;
    component_crash_loro: HeadlessFrontendComponent, Crash, loro true;
}
