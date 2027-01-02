//! Does the window stand still for the database or the runtime while a person
//! types? The app starts as in production on a made-up vault. The test holds
//! the database, or each worker of the runtime, and sends each key once.
//!
//! The judge is a relation that holds on any machine: a letter is drawn before
//! the hold ends, and the window waits for nothing. The milliseconds are for
//! the reader only.
//!
//! A test program of its own: the counter of the waits and the panic hook
//! belong to the whole process.
//!
//! One process measures one page and one start:
//! - `WAITS_PAGE`: `none`, or `block-N` / `live-N` for N queries that are drawn
//!   by a live block, or by a `live_query` in a render source; `blockbelow-1` /
//!   `livebelow-1` for `from descendants` in a block above the typed lines,
//!   `livecontext-1` for one that names the page as its context or `wrong-1`
//!   for a query of a table that is not there
//! - `WAITS_VAULT`: this many other pages; the run then counts what each letter
//!   within one line builds again, and holds nothing
//! - `WAITS_DIR`: the folder of the vault and the database; a second process on
//!   the same folder is the second start

#![recursion_limit = "256"]

mod test_init;
#[path = "support/watchdog.rs"]
mod watchdog;

use std::backtrace::Backtrace;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::ThreadId;
use std::time::Duration;
use std::time::Instant;

use gpui::AnyWindowHandle;
use gpui::AssetSource;
use gpui::InputEvent;
use gpui::Keystroke;
use gpui::MouseButton;
use gpui::MouseDownEvent;
use gpui::MouseUpEvent;
use gpui::TestApp;
use gpui::point;
use gpui::px;
use holon::di::DbHandleProvider;
use holon_api::EntityUri;
use holon_api::QueryLanguage;
use holon_api::bridge_thread::BridgeThreadHook;
use holon_api::bridge_thread::install_bridge_thread_hook;
use holon_api::render_types::RenderExpr;
use holon_frontend::FrontendSession;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::McpConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::reactive::WatchContext;
use holon_gpui::di::GpuiModule;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::navigation_state::NavigationState;
use holon_mcp::server::DebugServices;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;

const INDEX_ORG: &str = include_str!("../../../assets/default/index.org");
const JOURNALS_ORG: &str = include_str!("../../../assets/default/Journals.org");
const LINES: [&str; 3] = ["block:w-one", "block:w-two", "block:w-three"];
const WAIT: Duration = Duration::from_secs(60);
/// A letter that is not drawn by then never comes as typed.
const LETTER_WAIT: Duration = Duration::from_secs(15);
/// The first start of a vault with 2,000 pages takes minutes.
const VAULT_BOOT_WAIT: Duration = Duration::from_secs(900);
const HOLD: Duration = Duration::from_millis(1000);

/// One wait of the window's thread for the runtime.
struct Wait {
    site: String,
    begin: Instant,
    end: Option<Instant>,
}

static WINDOW_THREAD: OnceLock<ThreadId> = OnceLock::new();
static WAITS: Mutex<Vec<Wait>> = Mutex::new(Vec::new());
/// The waits that the guard stopped. The app catches the panic of a builder
/// and goes on, so a stopped wait does not end the test by itself.
static STOPPED: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Reading the caller is slow, so it is off while letters are timed.
static NAME_SITES: AtomicBool = AtomicBool::new(false);

thread_local! {
    static BRIDGE_FOR: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn watch_window_thread() {
    WINDOW_THREAD
        .set(std::thread::current().id())
        .expect("one window thread for each process");
    install_bridge_thread_hook(BridgeThreadHook {
        current: || {
            (WINDOW_THREAD.get() == Some(&std::thread::current().id())).then(|| {
                let begin = Instant::now();
                let site = if NAME_SITES.load(Ordering::Relaxed) {
                    callers()
                } else {
                    String::new()
                };
                let mut waits = WAITS.lock().unwrap();
                waits.push(Wait {
                    site,
                    begin,
                    end: None,
                });
                waits.len() as u64 - 1
            })
        },
        enter: |wait| BRIDGE_FOR.set(Some(wait)),
        leave: || {
            let wait = BRIDGE_FOR.take().expect("the bridge entered its wait");
            WAITS.lock().unwrap()[wait as usize].end = Some(Instant::now());
        },
    });
}

fn watch_guard() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let text = info.payload_as_str().unwrap_or_default();
        if text.contains("the thread of the window must not wait") {
            STOPPED.lock().unwrap().push(text.to_string());
        }
        previous(info);
    }));
}

/// The guard stopped nothing so far, and it does stop a wait on this thread.
fn guard_stopped_nothing(name: &str, rt: &tokio::runtime::Runtime) {
    let stopped = std::mem::take(&mut *STOPPED.lock().unwrap());
    assert!(
        stopped.is_empty(),
        "{name}: the guard stopped waits of the window: {stopped:?}"
    );
    let control = std::panic::catch_unwind(|| {
        holon_api::bridge_thread::block_on_runtime("control", rt.handle(), async {})
    });
    assert!(control.is_err(), "{name}: the guard stops a wait");
    assert_eq!(
        STOPPED.lock().unwrap().len(),
        1,
        "{name}: the test sees what the guard stops"
    );
}

/// The functions of Holon above the wait, the nearest first.
fn callers() -> String {
    let trace = Backtrace::force_capture().to_string();
    let names: Vec<&str> = trace
        .lines()
        .filter_map(|line| line.trim().split_once(": "))
        .filter(|(n, _)| n.parse::<u32>().is_ok())
        .map(|(_, name)| name)
        .collect();
    let bridge = names
        .iter()
        .rposition(|name| name.contains("block_on_runtime"))
        .expect("the hook runs below block_on_runtime");
    names[bridge + 1..]
        .iter()
        .filter(|name| name.contains("holon_"))
        .filter(|name| {
            !["core::", "panic", "interpret_uncaught", "dispatch<"]
                .iter()
                .any(|part| name.contains(part))
        })
        .take(40)
        .copied()
        .collect::<Vec<_>>()
        .join(" < ")
}

fn waits_since(mark: usize) -> Vec<(String, Duration)> {
    WAITS.lock().unwrap()[mark..]
        .iter()
        .map(|w| {
            let end = w.end.expect("the window's thread waited for its bridge");
            (w.site.clone(), end - w.begin)
        })
        .collect()
}

fn mark() -> usize {
    WAITS.lock().unwrap().len()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    Database,
    Workers,
}

/// When the key comes, seen from the hold.
#[derive(Clone, Copy, Debug)]
enum Moment {
    /// The first letter in a line, just after the hold began.
    FirstInLine,
    /// A later letter, just after the hold began.
    Later,
    /// 50 ms into a hold that began this long after the letter before, so the
    /// answers to that letter meet the hold.
    AfterLetter(u64),
}

const MOMENTS: [Moment; 6] = [
    Moment::FirstInLine,
    Moment::Later,
    Moment::AfterLetter(5),
    Moment::AfterLetter(40),
    Moment::AfterLetter(120),
    Moment::AfterLetter(300),
];

fn page_org(kind: &str, queries: usize) -> String {
    let below = kind.ends_with("below");
    assert!(!below || queries == 1, "the lines are below one query");
    let stars = if below { "**" } else { "*" };
    let lines: String = [
        ("w-one", "first"),
        ("w-two", "second"),
        ("w-three", "third"),
    ]
    .iter()
    .map(|(id, text)| format!("{stars} {text}\n:PROPERTIES:\n:ID: {id}\n:END:\n"))
    .collect();
    let list = "list(#{item_template: text(col(\"content\"))})";
    let mut blocks = String::new();
    for q in 0..queries {
        // Each query shows typed lines, so letters change its rows,
        // and its own headline, by which the test knows that it is drawn.
        let sql = format!(
            "SELECT id, parent_id, 'Q{q} ' || content AS content FROM block WHERE id IN \
             ('block:w-one', 'block:w-two', 'block:query-{q}') ORDER BY id"
        );
        let own = format!("SELECT id, parent_id, content FROM block WHERE id = 'block:query-{q}'");
        let live = |query: &str| format!("column(live_query(#{{{query}, item_template: {list}}}))");
        let (lang, source, render) = match kind {
            "block" => ("holon_sql", sql, list.to_string()),
            "live" => ("holon_sql", own, live(&format!("sql: \"{sql}\""))),
            "wrong" => (
                "holon_sql",
                own,
                live("sql: \"SELECT id FROM no_such_table\""),
            ),
            "blockbelow" => ("holon_prql", "from descendants".into(), list.to_string()),
            "livebelow" => ("holon_sql", own, live("prql: \"from descendants\"")),
            // Not the bare `from descendants` of the page's own view: the
            // window has one view for each query and context.
            "livecontext" => (
                "holon_sql",
                own,
                live(
                    "prql: \"from descendants | filter content_type != 'none'\", \
                     context: \"block:wpage\"",
                ),
            ),
            other => panic!("WAITS_PAGE names no kind of query: {other}"),
        };
        blocks.push_str(&format!(
            "* query {q}\n:PROPERTIES:\n:ID: query-{q}\n:END:\n\
             #+BEGIN_SRC {lang} :id query-{q}::src::0\n{source}\n#+END_SRC\n\
             #+BEGIN_SRC render :id query-{q}::render::0\n{render}\n#+END_SRC\n"
        ));
    }
    if below {
        format!("#+ID: wpage\n{blocks}{lines}")
    } else {
        format!("#+ID: wpage\n{lines}{blocks}")
    }
}

struct Rig {
    session: Arc<FrontendSession>,
    engine: Arc<ReactiveEngine>,
    db: Arc<dyn DbHandleProvider>,
    bounds: BoundsRegistry,
    window: AnyWindowHandle,
    app: TestApp,
    container: fluxdi::Application,
    rt: tokio::runtime::Runtime,
    pumped: Instant,
    letters: usize,
}

/// Starts the app without its window, on a vault that it makes when there is
/// none.
fn start_app(
    rt: &tokio::runtime::Runtime,
    root: &std::path::Path,
    page: &str,
    others: usize,
) -> fluxdi::Application {
    let (vault, config) = (root.join("vault"), root.join("config"));
    if !vault.exists() {
        std::fs::create_dir_all(&vault).expect("vault");
        std::fs::create_dir_all(&config).expect("config");
        let index = INDEX_ORG.replace(":home: journals", ":home: wpage");
        assert_ne!(index, INDEX_ORG, "the seed index names its home page");
        for (name, body) in [
            ("index.org", index.as_str()),
            ("Journals.org", JOURNALS_ORG),
            ("wpage.org", page),
        ] {
            std::fs::write(vault.join(name), body).expect("seed");
        }
        for n in 0..others {
            let lines: String = (0..10)
                .map(|l| format!("* line {l}\n:PROPERTIES:\n:ID: other-{n}-{l}\n:END:\n"))
                .collect();
            std::fs::write(
                vault.join(format!("other-{n}.org")),
                format!("#+ID: other-{n}\n{lines}"),
            )
            .expect("seed");
        }
    }
    let mut container = fluxdi::Application::new(GpuiModule::new(
        HolonConfig {
            db_path: Some(root.join("holon.db")),
            vault: VaultConfig { root: Some(vault) },
            mcp: McpConfig {
                enabled: Some(false),
            },
            ..Default::default()
        },
        SessionConfig::new(
            holon_api::UiInfo {
                available_widgets: holon_gpui::render_supported_widgets(),
                screen_size: None,
            },
            Arc::new(holon_api::SystemClock),
        ),
        config,
        Default::default(),
    ));
    rt.block_on(container.bootstrap()).expect("bootstrap");
    container
}

impl Rig {
    fn boot(root: &std::path::Path, page: &str, others: usize) -> Self {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        Self::boot_on(rt, root, page, others)
    }

    fn boot_on(
        rt: tokio::runtime::Runtime,
        root: &std::path::Path,
        page: &str,
        others: usize,
    ) -> Self {
        let container = start_app(&rt, root, page, others);
        let injector = container.injector();
        let session = injector.resolve::<FrontendSession>();
        let engine = injector.resolve::<ReactiveEngine>();
        let debug = injector.resolve::<DebugServices>();
        let conditions = (*injector.resolve::<Arc<holon_conditions::ConditionBus>>()).clone();
        let db = injector.resolve::<dyn DbHandleProvider>();
        control(&engine, &db, &rt);
        WAITS.lock().unwrap().clear();
        let bounds = BoundsRegistry::new();
        let mut app = TestApp::with_text_system_and_assets(
            gpui_platform::current_text_system(),
            Arc::new(()) as Arc<dyn AssetSource>,
        );
        let window = app
            .update(|cx| {
                holon_gpui::launch_holon_window_rebindable(
                    session.clone(),
                    engine.clone(),
                    rt.handle().clone(),
                    NavigationState::with_input_router(debug.input_router.clone()),
                    bounds.clone(),
                    Some(debug.clone()),
                    Some(conditions),
                    None,
                    "Holon",
                    cx,
                )
            })
            .expect("the window opens")
            .window();
        app.update(|cx| window.update(cx, |_, window, _| window.activate_window()))
            .expect("the window lives");
        Self {
            session,
            engine,
            db,
            bounds,
            window,
            app,
            container,
            rt,
            pumped: Instant::now(),
            letters: 0,
        }
    }

    /// Runs the window's thread; its timers follow the real time.
    fn pump(&mut self) {
        let now = Instant::now();
        self.app.advance_clock(now - self.pumped);
        self.pumped = now;
        self.app.run_until_parked();
        // Else a drawn frame is readable only when the next one begins.
        self.bounds.flush();
        std::thread::sleep(Duration::from_millis(1));
    }

    fn pump_until(&mut self, limit: Duration, mut met: impl FnMut(&Self) -> bool) -> bool {
        let start = Instant::now();
        loop {
            self.pump();
            if met(self) {
                return true;
            }
            if start.elapsed() > limit {
                return false;
            }
        }
    }

    fn pump_for(&mut self, time: Duration) {
        self.pump_until(time, |_| false);
    }

    fn painted(&self, line: &str) -> Option<String> {
        self.bounds.all_elements().into_iter().find_map(|(_, e)| {
            (e.entity_id.as_deref() == Some(line)
                && matches!(e.widget_type.as_ref(), "editable_text" | "rendered_text")
                && e.has_visible_area())
            .then(|| e.displayed_text.as_deref().map(str::to_string))
            .flatten()
        })
    }

    /// Whether the rows of `query` are in the last drawn frame. The registry
    /// keeps one text for each row id, so each query is known by a row that no
    /// other query of its page shows.
    fn query_drawn(&self, kind: &str, query: usize) -> bool {
        if kind == "wrong" {
            return self.bounds.all_elements().into_iter().any(|(_, e)| {
                e.widget_type.as_ref().starts_with("error")
                    && e.displayed_text
                        .as_deref()
                        .is_some_and(|text| text.contains("no_such_table"))
            });
        }
        let (row, prefix) = match kind {
            "block" | "live" => (format!("block:query-{query}"), format!("Q{query} ")),
            _ => (LINES[0].to_string(), String::new()),
        };
        self.bounds.all_elements().into_iter().any(|(_, e)| {
            e.widget_type.as_ref() == "text"
                && e.entity_id.as_deref() == Some(&*row)
                && e.displayed_text
                    .as_deref()
                    .is_some_and(|text| text.starts_with(&prefix))
        })
    }

    fn stored(&self, line: &str) -> Option<String> {
        self.rt
            .block_on(self.session.block_query().snapshot())
            .expect("a snapshot of the store")
            .iter_blocks()
            .find(|b| b.id.as_str() == line)
            .map(|b| b.content.clone())
    }

    /// Until the store has the painted text and the answers were drawn.
    fn settle(&mut self, line: &str) {
        let line = line.to_string();
        let met = self.pump_until(WAIT, |rig| rig.painted(&line) == rig.stored(&line));
        assert!(
            met,
            "{line} is painted as {:?} and stored as {:?}",
            self.painted(&line),
            self.stored(&line)
        );
        self.pump_for(Duration::from_millis(400));
    }

    fn press(&mut self, key: &str) {
        let key = Keystroke::parse(key).expect("a key");
        let window = self.window;
        self.app
            .update(|cx| window.update(cx, |_, window, cx| window.dispatch_keystroke(key, cx)))
            .expect("the window lives");
    }

    fn type_letter(&mut self) -> char {
        let letter = (b'a' + (self.letters % 26) as u8) as char;
        self.letters += 1;
        self.press(&letter.to_string());
        letter
    }

    /// Puts the caret at the end of the line, as a click and the End key do.
    fn open_line(&mut self, line: &str) {
        let (x, y) = self
            .bounds
            .all_elements()
            .into_iter()
            .find(|(_, e)| {
                e.entity_id.as_deref() == Some(line)
                    && matches!(e.widget_type.as_ref(), "editable_text" | "rendered_text")
                    && e.has_visible_area()
            })
            .map(|(_, e)| e.center())
            .unwrap_or_else(|| panic!("{line} is on screen"));
        let position = point(px(x), px(y));
        let window = self.window;
        self.app
            .update(|cx| {
                window.update(cx, |_, window, cx| {
                    window.dispatch_event(
                        MouseDownEvent {
                            position,
                            button: MouseButton::Left,
                            modifiers: Default::default(),
                            click_count: 1,
                            first_mouse: false,
                        }
                        .to_platform_input(),
                        cx,
                    );
                    window.dispatch_event(
                        MouseUpEvent {
                            position,
                            button: MouseButton::Left,
                            modifiers: Default::default(),
                            click_count: 1,
                        }
                        .to_platform_input(),
                        cx,
                    );
                })
            })
            .expect("the window lives");
        let wanted = line.to_string();
        let met = self.pump_until(WAIT, |rig| {
            rig.engine
                .focused_block()
                .is_some_and(|b| b.as_str() == wanted)
        });
        assert!(met, "the click opens {line}");
        self.pump_for(Duration::from_millis(400));
        self.press("end");
        self.settle(line);
    }

    /// The running watchers and the rows that the engine keeps for them.
    fn kept(&self) -> (usize, usize) {
        (
            self.engine.active_watcher_count(),
            self.engine.watcher_registry_len(),
        )
    }

    /// A view that is dropped before or after its setup leaves no watcher and
    /// no kept rows, whatever its setup waited for at that moment.
    fn dropped_views_leave_nothing(&mut self) {
        let before = self.kept();
        let open = |rig: &Self, n: usize| {
            rig.engine.watch_query_live(
                format!("from descendants | filter content != \"dropped {n}\""),
                QueryLanguage::HolonPrql,
                RenderExpr::FunctionCall {
                    name: "table".into(),
                    args: vec![],
                },
                Some(WatchContext::Within(
                    EntityUri::try_from_raw("block:wpage").expect("a block id"),
                )),
                rig.engine.clone(),
            )
        };
        let view = open(self, 0);
        assert!(
            self.pump_until(WAIT, |rig| rig.kept() == (before.0 + 1, before.1 + 1)),
            "an open view has a watcher and kept rows: {before:?}, {:?}",
            self.kept()
        );
        drop(view);
        assert!(
            self.pump_until(WAIT, |rig| rig.kept() == before),
            "a dropped view: {before:?}, {:?}",
            self.kept()
        );
        let mut n = 0;
        for what in [Held::Database, Held::Workers] {
            for alive in [0, 50, 300, 600].map(Duration::from_millis) {
                n += 1;
                let begins = hold(&self.db, &self.rt, what, HOLD);
                begins.recv_timeout(WAIT).expect("the hold begins");
                let view = open(self, n);
                self.pump_for(alive);
                drop(view);
                self.pump_for(HOLD * 2);
                assert!(
                    self.pump_until(WAIT, |rig| rig.kept() == before),
                    "a view dropped {alive:?} after it opened under a hold of {what:?}: \
                     {before:?}, {:?}",
                    self.kept()
                );
            }
        }
        println!("DROPPED {n} views under a hold, nothing left");
    }

    /// The hold begins while the window's thread goes on with its work.
    fn begin_hold(&mut self, what: Held, time: Duration) -> Instant {
        let begins = hold(&self.db, &self.rt, what, time);
        let start = Instant::now();
        loop {
            if let Ok(began) = begins.try_recv() {
                return began;
            }
            assert!(start.elapsed() < WAIT, "the hold of {what:?} begins");
            self.pump();
        }
    }

    fn letter_under_hold(&mut self, what: Held, moment: Moment) -> Measured {
        let line = match moment {
            Moment::FirstInLine => {
                let line = LINES[self.letters % 2 + 1];
                self.open_line(LINES[0]);
                self.open_line(line);
                line
            }
            _ => {
                self.open_line(LINES[0]);
                self.type_letter();
                self.settle(LINES[0]);
                LINES[0]
            }
        };
        let mut want = self.painted(line).expect("the line is on screen");
        let mark = mark();
        let began = if let Moment::AfterLetter(after) = moment {
            want.push(self.type_letter());
            self.pump_for(Duration::from_millis(after));
            self.begin_hold(what, HOLD)
        } else {
            self.begin_hold(what, HOLD)
        };
        // A person presses at a time of their own, also while the window
        // stands still, so the clock of the letter starts when it is due.
        let due = match moment {
            Moment::AfterLetter(_) => began + Duration::from_millis(50),
            _ => began,
        };
        while Instant::now() < due {
            self.pump();
        }
        want.push(self.type_letter());
        let pressed = due.elapsed();
        let shown = self.pump_until(LETTER_WAIT, |rig| {
            rig.painted(line).as_deref() == Some(&*want)
        });
        let drawn = Instant::now();
        let waits = waits_since(mark);
        let measured = Measured {
            what,
            moment,
            time: shown.then(|| drawn - due),
            before_the_end: shown && drawn < began + HOLD,
            pressed,
            waits: waits.len(),
            longest_wait: waits.iter().map(|w| w.1).max().unwrap_or_default(),
        };
        while Instant::now() < began + HOLD {
            self.pump();
        }
        self.settle(line);
        measured
    }
}

/// Starts a hold; the receiver gets the moment from which it holds.
fn hold(
    db: &Arc<dyn DbHandleProvider>,
    rt: &tokio::runtime::Runtime,
    what: Held,
    time: Duration,
) -> mpsc::Receiver<Instant> {
    let (began, begins) = mpsc::channel();
    match what {
        Held::Database => {
            let db = db.handle();
            rt.spawn(async move {
                // The snapshot closure runs on the database's own task.
                let listener = db
                    .listen_from_snapshot(
                        "SELECT id FROM block_raw LIMIT 1",
                        |_| {},
                        move |_| {
                            began.send(Instant::now()).expect("the test waits");
                            std::thread::sleep(time);
                        },
                    )
                    .await
                    .expect("the database takes the hold");
                db.stop_listening(listener).await.expect("the hold ends");
            });
        }
        Held::Workers => {
            let workers = rt.metrics().num_workers();
            let here = Arc::new(AtomicUsize::new(0));
            for n in 0..workers {
                let (here, began) = (here.clone(), began.clone());
                rt.spawn(async move {
                    here.fetch_add(1, Ordering::SeqCst);
                    while here.load(Ordering::SeqCst) < workers {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                    if n == 0 {
                        began.send(Instant::now()).expect("the test waits");
                    }
                    std::thread::sleep(time);
                });
            }
        }
    }
    begins
}

/// The counter sees a wait, and a wait lasts as long as the hold. Before the
/// window opens, because afterwards its thread refuses to wait.
fn control(engine: &ReactiveEngine, db: &Arc<dyn DbHandleProvider>, rt: &tokio::runtime::Runtime) {
    for what in [Held::Database, Held::Workers] {
        let before = mark();
        let time = HOLD;
        hold(db, rt, what, time)
            .recv_timeout(WAIT)
            .expect("the hold begins");
        engine
            .watch_query(
                "SELECT id FROM block LIMIT 1",
                QueryLanguage::HolonSql,
                None,
            )
            .expect("the control query runs");
        let waits = waits_since(before);
        println!("CONTROL held={what:?} {waits:?}");
        let [(_, waited)] = waits.as_slice() else {
            panic!("the control waits once: {waits:?}");
        };
        assert!(
            *waited > time / 2,
            "a wait of the window's thread lasts as long as the hold of {what:?}: {waited:?}"
        );
    }
}

#[derive(Debug)]
struct Measured {
    what: Held,
    moment: Moment,
    /// From the moment the key is due to the frame that shows it.
    time: Option<Duration>,
    before_the_end: bool,
    /// From that moment to the end of the key's own work in the window.
    pressed: Duration,
    waits: usize,
    longest_wait: Duration,
}

fn ms(time: Duration) -> String {
    format!("{:.1}", time.as_secs_f64() * 1000.0)
}

/// Arms the hang watchdog before libtest runs this process's one test.
#[ctor::ctor]
fn arm_hang_watchdog() {
    watchdog::arm();
}

#[test]
fn a_letter_is_drawn_while_the_database_or_the_workers_are_held() {
    watch_window_thread();
    watch_guard();
    let page = std::env::var("WAITS_PAGE").unwrap_or_else(|_| "live-1".into());
    let (kind, queries) = match page.split_once('-') {
        Some((kind, n)) => (kind, n.parse::<usize>().expect("a number of queries")),
        None => {
            assert_eq!(page, "none", "WAITS_PAGE is none, block-N or live-N");
            ("block", 0)
        }
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let root = std::env::var_os("WAITS_DIR").map_or_else(
        || std::fs::canonicalize(temp.path()).expect("canonical tempdir"),
        PathBuf::from,
    );
    let start = if root.join("holon.db").exists() {
        "second"
    } else {
        "first"
    };
    let name = format!("page={page} start={start}");

    NAME_SITES.store(true, Ordering::Relaxed);
    let others: Option<usize> = std::env::var("WAITS_VAULT")
        .ok() // ALLOW(ok): not given means the runs with a hold
        .map(|n| n.parse().expect("a number of pages"));
    let name = format!("{name} others={}", others.unwrap_or(0));
    let mut rig = Rig::boot(&root, &page_org(kind, queries), others.unwrap_or(0));
    let boot_wait = if others.is_some() {
        VAULT_BOOT_WAIT
    } else {
        WAIT
    };
    let ready = rig.pump_until(boot_wait, |rig| {
        LINES.iter().all(|line| rig.painted(line).is_some())
            && (0..queries).all(|q| rig.query_drawn(kind, q))
    });
    if !ready {
        for (id, e) in rig.bounds.all_elements() {
            println!("DRAWN {name} {id} {} {:?}", e.widget_type, e.displayed_text);
        }
    }
    assert!(
        ready,
        "{name}: each line and each query are drawn; lines {:?}, queries {:?}",
        LINES.map(|line| rig.painted(line)),
        (0..queries)
            .map(|q| rig.query_drawn(kind, q))
            .collect::<Vec<_>>()
    );
    rig.pump_for(Duration::from_secs(2));
    report_count(&name, "-", "start until rest", 0);

    for line in LINES {
        let before = mark();
        rig.open_line(line);
        report_count(&name, line, "click", before);
        for n in 1..=4 {
            let before = mark();
            rig.type_letter();
            rig.settle(line);
            report_count(&name, line, &format!("letter {n}"), before);
        }
    }
    NAME_SITES.store(false, Ordering::Relaxed);
    if others.is_some() {
        count_within_a_line(&mut rig, &name, &root.join("vault").join("wpage.org"));
        guard_stopped_nothing(&name, &rig.rt);
        rig.app.update(|cx| cx.shutdown());
        rig.app.run_until_parked();
        // The end of the process ends the rest of the session.
        std::mem::forget(rig);
        return;
    }

    let mut all = Vec::new();
    for what in [Held::Database, Held::Workers] {
        for moment in MOMENTS {
            let m = rig.letter_under_hold(what, moment);
            println!(
                "HOLD {name} held={:?} moment={:?} letter={} before_the_end={} pressed={} \
                 waits={} longest_wait={}",
                m.what,
                m.moment,
                m.time.map_or("never".into(), ms),
                m.before_the_end,
                ms(m.pressed),
                m.waits,
                ms(m.longest_wait),
            );
            all.push(m);
        }
    }

    rig.dropped_views_leave_nothing();

    let Rig {
        mut app,
        container,
        rt,
        session,
        engine,
        db,
        ..
    } = rig;
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    drop((session, engine, db));
    let injector = container.injector();
    // The forgotten app keeps parts of the session, so the quit can report a
    // database that is still open. The end of this process closes it.
    if let Err(e) = rt.block_on(holon_gpui::running_session::quit(container, injector)) {
        println!("LOOK {name} quit: {e:#}");
    }
    std::mem::forget(app);

    let late: Vec<&Measured> = all
        .iter()
        .filter(|m| !m.before_the_end || m.waits > 0)
        .collect();
    assert!(
        late.is_empty(),
        "{name}: letters for which the window waited: {late:#?}"
    );
    guard_stopped_nothing(&name, &rt);
}

fn report_count(name: &str, line: &str, act: &str, before: usize) {
    let waits = waits_since(before);
    println!("COUNT {name} line={line} act={act:?} waits={}", waits.len());
    for (site, time) in waits {
        println!("  WAIT {} ms at {site}", ms(time));
    }
}

/// What each letter within one line builds again: at the pace of a person, and
/// with a pause until the letter is in the file. The key router builds its
/// path again after each new root, and each query on the way is one wait.
fn count_within_a_line(rig: &mut Rig, name: &str, file: &std::path::Path) {
    let line = LINES[0];
    rig.open_line(line);
    rig.type_letter();
    rig.settle(line);
    for (shape, letters) in [("pace", 30), ("file", 10)] {
        let (mut waits, mut passes) = (Vec::new(), Vec::new());
        for _ in 0..letters {
            let (mark, pass) = (mark(), holon_frontend::reactive::interpretation_passes());
            rig.type_letter();
            if shape == "pace" {
                rig.pump_for(Duration::from_millis(150));
            } else {
                rig.settle(line);
                let text = rig.painted(line).expect("the line is on screen");
                let written = rig.pump_until(WAIT, |_| {
                    std::fs::read_to_string(file)
                        .expect("the page's file")
                        .contains(&text)
                });
                assert!(written, "{text:?} is in the file");
                rig.pump_for(Duration::from_millis(400));
            }
            waits.push(waits_since(mark).len());
            passes.push(holon_frontend::reactive::interpretation_passes() - pass);
        }
        println!("FLOW {name} shape={shape} waits={waits:?} panels_again={passes:?}");
        rig.settle(line);
    }
}

fn execute(rig: &Rig, name: &str, params: &[(&str, &str)]) {
    let params: holon_api::StorageEntity = params
        .iter()
        .map(|(k, v)| (Arc::from(*k), holon_api::Value::String((*v).to_string())))
        .collect();
    let engine = rig.session.operation_engine().expect("operations");
    rig.rt
        .block_on(engine.execute_operation(
            &holon_api::EntityName::new("block"),
            name,
            params,
            holon_api::OpOrigin::User,
        ))
        .unwrap_or_else(|e| panic!("{name}: {e:#}"));
}

/// Two lists of one page show another page with its lines. That page moves
/// while the first list is open; the second list shows it only afterwards.
///
/// One case: the orders of opening and moving are drawn over the watcher
/// itself, in `sync_wait_frees_its_worker.rs` of holon-frontend. This adds the
/// shipped view of an embedded page and the real store.
#[test]
fn a_list_opened_after_a_page_moved_shows_its_lines() {
    arm_hang_watchdog();
    watch_window_thread();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(temp.path()).expect("the vault's folder");
    let sql = |id: &str| format!("SELECT *, 1 AS expand_default FROM block WHERE id = '{id}'");
    let list = |n: usize, id: &str| {
        format!(
            "* query {n}\n:PROPERTIES:\n:ID: query-{n}\n:END:\n\
             #+BEGIN_SRC holon_sql :id query-{n}::src::0\n{}\n#+END_SRC\n\
             #+BEGIN_SRC render :id query-{n}::render::0\n\
             list(#{{item_template: render_entity()}})\n#+END_SRC\n",
            sql(id)
        )
    };
    let page = format!(
        "#+ID: wpage\n{}{}{}{}",
        list(0, "block:other-0"),
        list(1, "block:nothing"),
        "* moves\n:PROPERTIES:\n:ID: moves\n:END:\n** row\n:PROPERTIES:\n:ID: moves-0\n:END:\n",
        "* place\n:PROPERTIES:\n:ID: nothing-below\n:END:\n"
    );
    let mut rig = Rig::boot(&root, &page, 2);
    let lines_drawn = |rig: &Rig| rig.painted("block:other-0-0").is_some();
    assert!(
        rig.pump_until(WAIT, lines_drawn),
        "the first list shows the page with its lines"
    );
    execute(
        &rig,
        "move_block",
        &[("id", "block:other-0"), ("parent_id", "block:other-1")],
    );
    rig.pump_for(Duration::from_secs(6));
    println!(
        "MOVED first list still shows the lines: {}",
        lines_drawn(&rig)
    );
    execute(
        &rig,
        "set_field",
        &[
            ("id", "block:query-1::src::0"),
            ("field", "content"),
            ("value", &sql("block:other-0")),
        ],
    );
    assert!(
        rig.pump_until(WAIT, lines_drawn),
        "the list that was opened after the move shows the lines"
    );

    // A view joins a running watcher and the database is held, so the watcher
    // is still looking for the place of the block when the letter comes. The
    // first list goes empty: `painted` knows one copy of a line.
    execute(
        &rig,
        "set_field",
        &[
            ("id", "block:query-0::src::0"),
            ("field", "content"),
            ("value", &sql("block:nothing")),
        ],
    );
    rig.pump_for(Duration::from_secs(4));
    let before = rig.kept();
    let view_of = |rig: &Rig, id: &str| {
        let text = RenderExpr::FunctionCall {
            name: "table".into(),
            args: vec![],
        };
        rig.engine.watch_query_live(
            // Not the bare `from descendants` of the page's own list: views of
            // one query and context share one template.
            "from descendants | filter content != \"joined\"".into(),
            QueryLanguage::HolonPrql,
            text,
            Some(WatchContext::Within(
                EntityUri::try_from_raw(id).expect("a block id"),
            )),
            rig.engine.clone(),
        )
    };
    let line = "block:other-0-0";
    rig.open_line(line);
    rig.type_letter();
    rig.settle(line);
    // `true`: the block of the query moved, so the watcher starts anew.
    for moved in [false, true] {
        let block = if moved {
            "block:moves"
        } else {
            "block:other-0"
        };
        let first = view_of(&rig, block);
        rig.pump_for(Duration::from_secs(2));
        let one_view = rig.kept();
        if moved {
            execute(
                &rig,
                "move_block",
                &[("id", block), ("parent_id", "block:nothing-below")],
            );
            rig.pump_for(Duration::from_secs(2));
        }
        rig.settle(line);
        let mut want = rig.painted(line).expect("the line is on screen");
        let began = rig.begin_hold(Held::Database, HOLD);
        let mark = mark();
        let second = view_of(&rig, block);
        assert_eq!(first.0, second.0, "two views of one watcher");
        want.push(rig.type_letter());
        let drawn = rig.pump_until(LETTER_WAIT, |rig| {
            rig.painted(line).as_deref() == Some(&*want)
        });
        let in_time = drawn && Instant::now() < began + HOLD;
        let looks = rig
            .engine
            .ui_watermark()
            .owed()
            .iter()
            .any(|owed| owed.contains("place of a new view"));
        let waits = waits_since(mark);
        println!("JOIN moved={moved} in_time={in_time} looks={looks} waits={waits:?}");
        assert!(in_time, "the letter is drawn while the watcher looks");
        assert!(looks, "the watcher is still looking");
        assert!(waits.is_empty(), "the window waited: {waits:?}");
        while Instant::now() < began + HOLD {
            rig.pump();
        }
        rig.settle(line);
        let rows = |rig: &Rig, key| rig.engine.registry_row_ids(key).expect("a watched query");
        let below = if moved { "block:moves-0" } else { line };
        assert!(
            rig.pump_until(WAIT, |rig| rows(rig, &first.0)
                .iter()
                .any(|id| id.as_str() == below)),
            "the watcher shows the row below {block}"
        );
        assert_eq!(rig.kept(), one_view, "a second view adds no watcher");
        drop((first, second));
        assert!(
            rig.pump_until(WAIT, |rig| rig.kept() == before),
            "the views leave nothing: {before:?}, {:?}",
            rig.kept()
        );
    }
    std::mem::forget(rig);
}

/// The database keeps this many views that nobody has open.
const KEPT_IDLE: usize = 20;
/// Views that an earlier session left, far more than are kept.
const LEFT: usize = 60;
/// A held drop goes on by itself after this time, so a window that waits for
/// it comes back and the test can say so. Longer than [`LETTER_WAIT`].
const DROP_HOLD_LIMIT: Duration = Duration::from_secs(20);

struct DropHold {
    begins: mpsc::Sender<()>,
    let_go: mpsc::Receiver<()>,
}

/// Taken by the next drop of a view that the clean-up begins.
static NEXT_DROP: Mutex<Option<DropHold>> = Mutex::new(None);
static DROP_IS_HELD: AtomicBool = AtomicBool::new(false);
static DROPS: AtomicUsize = AtomicUsize::new(0);

/// The database tells its trace of each statement before it runs it, on its
/// own task. Waiting there holds the drop, and with it the database.
struct HoldsDrops;

struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for HoldsDrops {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        if !message
            .0
            .contains("actor_ddl: DROP VIEW IF EXISTS watch_view_")
        {
            return;
        }
        DROPS.fetch_add(1, Ordering::SeqCst);
        let Some(hold) = NEXT_DROP.lock().unwrap().take() else {
            return;
        };
        DROP_IS_HELD.store(true, Ordering::SeqCst);
        hold.begins.send(()).expect("the test waits for the drop");
        let end = hold.let_go.recv_timeout(DROP_HOLD_LIMIT);
        DROP_IS_HELD.store(false, Ordering::SeqCst);
        println!("DROP went on: {end:?}");
    }
}

fn runtime_that_can_hold_drops() -> tokio::runtime::Runtime {
    let filter = tracing_subscriber::filter::Targets::new()
        .with_target("holon_turso", tracing::Level::TRACE);
    let dispatch =
        tracing::Dispatch::new(tracing_subscriber::registry().with(HoldsDrops.with_filter(filter)));
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        // Not the global subscriber: each test program has one already.
        .on_thread_start(move || std::mem::forget(tracing::dispatcher::set_default(&dispatch)))
        .build()
        .expect("runtime")
}

/// A session that opens [`LEFT`] queries and quits. Returns the watch views in
/// its file.
fn leave_views(root: &std::path::Path, page: &str) -> usize {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let container = start_app(&rt, root, page, 0);
    let injector = container.injector();
    let engine = injector.resolve::<ReactiveEngine>();
    let db = injector.resolve::<dyn DbHandleProvider>();
    for n in 0..LEFT {
        let sql = format!("SELECT id FROM block WHERE content = 'left {n}'");
        engine
            .watch_query(&sql, QueryLanguage::HolonSql, None)
            .expect("a query opens");
    }
    let left = views_in_file(&rt, &db);
    drop((engine, db));
    rt.block_on(holon_gpui::running_session::quit(container, injector))
        .expect("the first session quits");
    left
}

fn views_in_file(rt: &tokio::runtime::Runtime, db: &Arc<dyn DbHandleProvider>) -> usize {
    let sql = "SELECT name FROM sqlite_schema WHERE type = 'view' AND name LIKE 'watch_view_%'";
    rt.block_on(db.handle().query(sql, Default::default()))
        .expect("the views in the file")
        .len()
}

/// Types into the open `line` while the next drop of a view is held.
/// `cause` brings the clean-up to that drop.
fn letters_stand_while_a_drop_is_held(
    rig: &mut Rig,
    when: &str,
    line: &str,
    file: &std::path::Path,
    cause: impl FnOnce(&mut Rig),
) {
    let (began, begins) = mpsc::channel();
    let (let_go, waits) = mpsc::channel();
    *NEXT_DROP.lock().unwrap() = Some(DropHold {
        begins: began,
        let_go: waits,
    });
    cause(rig);
    assert!(
        rig.pump_until(WAIT, |_| begins.try_recv().is_ok()),
        "{when}: the clean-up drops a view"
    );
    let db = rig.db.handle();
    let answer = rig.rt.spawn(async move {
        db.query("SELECT id FROM block_raw LIMIT 1", Default::default())
            .await
    });
    let mut want = rig.painted(line).expect("the line is on screen");
    for n in 1..=3 {
        want.push(rig.type_letter());
        let shown = rig.pump_until(LETTER_WAIT, |rig| {
            rig.painted(line).as_deref() == Some(&*want)
        });
        let held = DROP_IS_HELD.load(Ordering::SeqCst);
        assert!(
            shown && held,
            "{when}: letter {n} is not on the screen while the drop of a view is held; \
             painted {:?}, typed {want:?}, the drop is still held: {held}",
            rig.painted(line)
        );
    }
    assert!(
        !answer.is_finished(),
        "{when}: the database answers during the drop, so the test holds nothing"
    );
    let_go.send(()).expect("the drop is held");
    let met = rig.pump_until(WAIT, |rig| {
        rig.stored(line).as_deref() == Some(&*want)
            && std::fs::read_to_string(file)
                .expect("the page's file")
                .contains(&want)
    });
    assert!(
        met,
        "{when}: {want:?} is not saved after the drop; stored {:?}",
        rig.stored(line)
    );
    rig.rt
        .block_on(answer)
        .expect("the query ran")
        .expect("the database answers after the drop");
    println!("HELD {when}: three letters drawn, then saved");
}

/// One case for each of the two states that the clean-up can be in: a process
/// has one window thread, and a start with left views takes seconds. The
/// orders of opening, closing and dropping are drawn in `view_sweep_pbt.rs` of
/// holon-turso.
#[test]
fn a_letter_is_drawn_while_a_view_that_nobody_has_open_is_dropped() {
    watch_window_thread();
    watch_guard();
    let temp = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(temp.path()).expect("canonical tempdir");
    let page = page_org("block", 0);
    let left = leave_views(&root, &page);
    assert!(left >= LEFT, "the first session leaves its views: {left}");

    let mut rig = Rig::boot_on(runtime_that_can_hold_drops(), &root, &page, 0);
    // The clean-up waits for a pause between writes. It gets none until the
    // line is open.
    let no_pause = Arc::new(AtomicBool::new(true));
    let (db, go_on) = (rig.db.handle(), no_pause.clone());
    rig.rt.spawn(async move {
        while go_on.load(Ordering::SeqCst) {
            db.execute_ddl("CREATE TABLE IF NOT EXISTS no_pause (id TEXT)")
                .await
                .expect("a write");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });
    let line = LINES[0];
    assert!(
        rig.pump_until(WAIT, |rig| rig.painted(line).is_some()),
        "the page is drawn"
    );
    rig.open_line(line);
    let file = root.join("vault").join("wpage.org");

    letters_stand_while_a_drop_is_held(&mut rig, "first clean-up", line, &file, |_| {
        no_pause.store(false, Ordering::SeqCst);
    });
    let dropped = DROPS.load(Ordering::SeqCst);
    println!("CLEAN-UP left={left} dropped until saved={dropped}");

    let at_rest = |rig: &Rig| {
        let in_use = rig.db.handle().matview_stats().leased_views as usize;
        views_in_file(&rig.rt, &rig.db) <= in_use + KEPT_IDLE
    };
    assert!(rig.pump_until(WAIT, at_rest), "the first clean-up ends");
    rig.pump_for(Duration::from_secs(3));
    assert!(
        DROPS.load(Ordering::SeqCst) > 1,
        "the held drop was one of several"
    );
    letters_stand_while_a_drop_is_held(&mut rig, "normal state", line, &file, |rig| {
        let before = rig.kept();
        let view = rig.engine.watch_query_live(
            "from descendants | filter content != \"closed again\"".into(),
            QueryLanguage::HolonPrql,
            RenderExpr::FunctionCall {
                name: "table".into(),
                args: vec![],
            },
            Some(WatchContext::Within(
                EntityUri::try_from_raw("block:wpage").expect("a block id"),
            )),
            rig.engine.clone(),
        );
        assert!(
            rig.pump_until(WAIT, |rig| rig.kept().0 > before.0),
            "the view opens"
        );
        rig.pump_for(Duration::from_secs(1));
        drop(view);
    });

    guard_stopped_nothing("drops", &rig.rt);
    rig.app.update(|cx| cx.shutdown());
    rig.app.run_until_parked();
    // The end of the process ends the rest of the session.
    std::mem::forget(rig);
}
