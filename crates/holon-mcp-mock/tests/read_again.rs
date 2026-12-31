//! A change made in the other app reaches Holon after at most the read time of
//! its list: its own `sync.interval`, else the change notices of a server that
//! can subscribe, else the default read time. Driven through the real connect
//! (`build_mcp_integration_over_io`) against an in-process server on a paused
//! tokio clock.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use holon::di::DbHandleCacheFactory;
use holon_api::StreamPosition;
use holon_api::Value;
use holon_core::SyncTokenStore;
use holon_mcp_client::IntegrationFileConfig;
use holon_mcp_client::McpSidecar;
use holon_mcp_client::SyncGate;
use holon_mcp_client::SyncHealth;
use holon_mcp_client::build_mcp_integration_over_io;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use rmcp::ErrorData as McpError;
use rmcp::Peer;
use rmcp::RoleServer;
use rmcp::ServerHandler;
use rmcp::ServiceExt as _;
use rmcp::model::*;
use rmcp::service::RequestContext;

/// The engine's default read time for a list without notices.
const DEFAULT_READ: Duration = Duration::from_secs(300);
/// `SyncLoopTuning::default().max_coalesce`: the longest a batch waits.
const MAX_COALESCE: Duration = Duration::from_secs(10);

struct NoTokens;

#[async_trait::async_trait]
impl SyncTokenStore for NoTokens {
    async fn save_token(&self, _: &str, _: StreamPosition) -> holon_core::Result<()> {
        Ok(())
    }
    async fn load_token(&self, _: &str) -> holon_core::Result<Option<StreamPosition>> {
        Ok(None)
    }
    async fn clear_all_tokens(&self) -> holon_core::Result<()> {
        Ok(())
    }
}

type Rows = BTreeMap<String, String>;

/// Where a list is served: a tool (`name`, the key of its array) or a
/// resource URI.
#[derive(Debug, Clone)]
enum Route {
    Tool { name: String, key: String },
    Resource { uri: String },
}

/// The other app: lists the test changes, served over MCP. It sends a notice
/// for a subscribed resource after each change, when it can subscribe.
#[derive(Clone)]
struct OtherApp {
    can_subscribe: bool,
    routes: Arc<Vec<Route>>,
    lists: Arc<Mutex<Vec<Rows>>>,
    /// The lists whose reads the app refuses.
    refused: Arc<Mutex<HashSet<usize>>>,
    subscribed: Arc<Mutex<HashSet<String>>>,
    peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
    /// Per list: the other columns of a record, and the column of its text.
    shapes: Arc<Vec<(serde_json::Map<String, serde_json::Value>, &'static str)>>,
}

impl OtherApp {
    fn new(
        can_subscribe: bool,
        routes: Vec<Route>,
        lists: Vec<Rows>,
        shapes: Vec<(serde_json::Map<String, serde_json::Value>, &'static str)>,
    ) -> Self {
        Self {
            can_subscribe,
            routes: Arc::new(routes),
            lists: Arc::new(Mutex::new(lists)),
            refused: Arc::new(Mutex::new(HashSet::new())),
            subscribed: Arc::new(Mutex::new(HashSet::new())),
            peer: Arc::new(Mutex::new(None)),
            shapes: Arc::new(shapes),
        }
    }

    fn rows_json(&self, list: usize) -> Vec<serde_json::Value> {
        let (others, text) = &self.shapes[list];
        self.lists.lock().unwrap()[list]
            .iter()
            .map(|(id, t)| {
                let mut record = others.clone();
                record.insert("id".into(), id.clone().into());
                record.insert((*text).into(), t.clone().into());
                serde_json::Value::Object(record)
            })
            .collect()
    }

    async fn change(&self, list: usize, op: &Op) {
        match op {
            Op::Put(id, title) => {
                self.lists.lock().unwrap()[list].insert(id.clone(), title.clone());
            }
            Op::Remove(id) => {
                self.lists.lock().unwrap()[list].remove(id);
            }
        }
        let Route::Resource { uri } = &self.routes[list] else {
            return;
        };
        if !self.subscribed.lock().unwrap().contains(uri) {
            return;
        }
        let peer = self
            .peer
            .lock()
            .unwrap()
            .clone()
            .expect("a subscriber's peer");
        peer.notify_resource_updated(ResourceUpdatedNotificationParam { uri: uri.clone() })
            .await
            .expect("notice sent");
    }
}

impl ServerHandler for OtherApp {
    fn get_info(&self) -> ServerInfo {
        let capabilities = if self.can_subscribe {
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_resources_subscribe()
                .build()
        } else {
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build()
        };
        ServerInfo {
            capabilities,
            ..Default::default()
        }
    }

    fn list_tools(
        &self,
        _: Option<PaginatedRequestParam>,
        _: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, McpError>> + Send + '_ {
        let tools = self
            .routes
            .iter()
            .filter_map(|r| match r {
                Route::Tool { name, .. } => Some(Tool {
                    name: name.clone().into(),
                    title: None,
                    description: None,
                    input_schema: Arc::new(serde_json::Map::new()),
                    output_schema: None,
                    annotations: None,
                    icons: None,
                    meta: None,
                }),
                Route::Resource { .. } => None,
            })
            .collect();
        std::future::ready(Ok(ListToolsResult::with_all_items(tools)))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParam,
        _: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<CallToolResult, McpError>> + Send + '_ {
        let found = self.routes.iter().enumerate().find_map(|(i, r)| match r {
            Route::Tool { name, key } if *name == request.name => Some((i, key.clone())),
            _ => None,
        });
        let answer = match found {
            Some((list, _)) if self.refused.lock().unwrap().contains(&list) => {
                Err(McpError::internal_error("refused", None))
            }
            Some((list, key)) => {
                let mut body = serde_json::Map::new();
                body.insert(key, serde_json::Value::Array(self.rows_json(list)));
                Ok(CallToolResult::success(vec![Content::text(
                    serde_json::Value::Object(body).to_string(),
                )]))
            }
            None => Err(McpError::invalid_params(
                format!("no tool '{}'", request.name),
                None,
            )),
        };
        std::future::ready(answer)
    }

    fn read_resource(
        &self,
        request: ReadResourceRequestParam,
        _: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ReadResourceResult, McpError>> + Send + '_ {
        let found = self
            .routes
            .iter()
            .position(|r| matches!(r, Route::Resource { uri } if *uri == request.uri));
        let answer = match found {
            Some(list) if self.refused.lock().unwrap().contains(&list) => {
                Err(McpError::internal_error("refused", None))
            }
            Some(list) => {
                let body = serde_json::to_string(&self.rows_json(list)).unwrap();
                Ok(ReadResourceResult {
                    contents: vec![ResourceContents::text(body, request.uri)],
                })
            }
            None => Err(McpError::resource_not_found(
                format!("no resource '{}'", request.uri),
                None,
            )),
        };
        std::future::ready(answer)
    }

    fn subscribe(
        &self,
        request: SubscribeRequestParam,
        ctx: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<(), McpError>> + Send + '_ {
        assert!(
            self.can_subscribe,
            "subscribe sent to a server that cannot subscribe"
        );
        self.subscribed.lock().unwrap().insert(request.uri);
        *self.peer.lock().unwrap() = Some(ctx.peer);
        std::future::ready(Ok(()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    ToolList,
    ResourceList,
}

#[derive(Debug, Clone)]
struct Entity {
    kind: Kind,
    own_secs: Option<u64>,
}

#[derive(Debug, Clone)]
enum Op {
    Put(String, String),
    Remove(String),
}

#[derive(Debug, Clone)]
struct Step {
    wait_secs: u64,
    list: usize,
    op: Op,
}

/// One connection: its sidecar, where each of its entities is served, the
/// first state of the lists, and the outside changes after the first read.
#[derive(Debug, Clone)]
struct Case {
    sidecar_yaml: String,
    entities: Vec<String>,
    routes: Vec<Route>,
    /// The column each entity keeps the drawn text in.
    text_columns: Vec<&'static str>,
    /// Read time of each list per the contract; `None` = its notices.
    read_times: Vec<Option<Duration>>,
    can_subscribe: bool,
    initial: Vec<Rows>,
    steps: Vec<Step>,
}

fn drawn_case(
    entities: Vec<Entity>,
    can_subscribe: bool,
    initial: Vec<Rows>,
    steps: Vec<Step>,
) -> Case {
    let mut yaml = String::from("entity_prefix: \"d_\"\nentities:\n");
    let mut routes = Vec::new();
    let mut read_times = Vec::new();
    for (i, e) in entities.iter().enumerate() {
        yaml.push_str(&format!(
            "  e{i}:\n    id_column: id\n    schema:\n      - {{ name: id, sql_type: TEXT, \
             primary_key: true }}\n      - {{ name: title, sql_type: TEXT }}\n"
        ));
        let interval = e
            .own_secs
            .map(|s| format!(", interval: {s}"))
            .unwrap_or_default();
        let route = match e.kind {
            Kind::ToolList => {
                yaml.push_str(&format!(
                    "    sync: {{ list_tool: list-e{i}, extract_path: items{interval} }}\n"
                ));
                Route::Tool {
                    name: format!("list-e{i}"),
                    key: "items".into(),
                }
            }
            Kind::ResourceList => {
                yaml.push_str(&format!(
                    "    sync: {{ list_resource: \"mock://e{i}\"{interval} }}\n"
                ));
                Route::Resource {
                    uri: format!("mock://e{i}"),
                }
            }
        };
        routes.push(route);
        read_times.push(match (e.own_secs, e.kind, can_subscribe) {
            (Some(own), _, _) => Some(Duration::from_secs(own)),
            (None, Kind::ResourceList, true) => None,
            (None, _, _) => Some(DEFAULT_READ),
        });
    }
    yaml.push_str("tools: {}\n");
    Case {
        sidecar_yaml: yaml,
        entities: (0..entities.len()).map(|i| format!("e{i}")).collect(),
        text_columns: vec!["title"; entities.len()],
        routes,
        read_times,
        can_subscribe,
        initial,
        steps,
    }
}

/// The shipped Todoist file, its transport replaced by the in-process server.
fn shipped_todoist_case(steps: Vec<Step>) -> Case {
    let bundled = holon_mcp_client::bundled_sidecar("todoist").expect("todoist is shipped");
    let sidecar_yaml = IntegrationFileConfig::from_yaml(bundled.yaml)
        .expect("shipped todoist parses")
        .into_mcp_config_with(
            "todoist".into(),
            &|_| Some("unused".into()),
            &holon_mcp_client::CredentialRoot::new("/tmp/holon-read-again"),
        )
        .expect("shipped todoist config")
        .sidecar_yaml;
    let rows = |pairs: &[(&str, &str)]| -> Rows {
        pairs
            .iter()
            .map(|(id, t)| (id.to_string(), t.to_string()))
            .collect()
    };
    Case {
        sidecar_yaml,
        entities: vec!["todoist_tasks".into(), "todoist_projects".into()],
        text_columns: vec!["content", "name"],
        routes: vec![
            Route::Tool {
                name: "find-tasks".into(),
                key: "tasks".into(),
            },
            Route::Tool {
                name: "find-projects".into(),
                key: "projects".into(),
            },
        ],
        read_times: vec![Some(DEFAULT_READ), Some(DEFAULT_READ)],
        can_subscribe: false,
        initial: vec![rows(&[("t1", "buy milk")]), rows(&[("p1", "Inbox")])],
        steps,
    }
}

async fn setup_db() -> DbHandle {
    let (backend, handle) = TursoBackend::new_in_memory().await.expect("in-memory db");
    std::mem::forget(backend);
    holon_turso::schema_module::SchemaModule::ensure_schema(
        &holon_turso::schema_modules::CoreSchemaModule,
        &handle,
    )
    .await
    .expect("core schema");
    handle
}

/// A value for each column of `entity` other than its id and text, so a
/// record fills every NOT NULL column the schema declares.
fn other_columns(
    sidecar: &McpSidecar,
    entity: &str,
    text: &str,
) -> serde_json::Map<String, serde_json::Value> {
    sidecar.entities[entity]
        .schema
        .iter()
        .filter(|f| f.name != "id" && f.name != text)
        .map(|f| {
            let v = match f.sql_type.as_str() {
                "INTEGER" => serde_json::json!(0),
                "TEXT" if f.is_jsonb => serde_json::json!([]),
                "TEXT" => serde_json::json!(""),
                other => panic!("no value for sql_type {other}"),
            };
            (f.name.clone(), v)
        })
        .collect()
}

/// The rows Holon holds for `entity`, as (id, text).
async fn holon_rows(db: &DbHandle, sidecar: &McpSidecar, entity: &str, text: &str) -> Rows {
    let table = sidecar.prefixed_name(entity).table_name();
    let scheme = format!("{}:", sidecar.prefixed_name(entity).as_str());
    let rows = db
        .query(
            &format!("SELECT id, {text} AS t FROM {table}"),
            HashMap::new(),
        )
        .await
        .expect("row query");
    rows.iter()
        .map(|r| {
            let id = match r.get("id") {
                Some(Value::String(s)) => s
                    .strip_prefix(&scheme)
                    .unwrap_or_else(|| panic!("{table}.id {s} lacks the scheme {scheme}"))
                    .to_string(),
                other => panic!("{table}.id: {other:?}"),
            };
            let t = match r.get("t") {
                Some(Value::String(s)) => s.clone(),
                other => panic!("{table}.{text}: {other:?}"),
            };
            (id, t)
        })
        .collect()
}

#[derive(Default)]
struct Counts {
    tool_without_interval: AtomicUsize,
    resource_without_notices: AtomicUsize,
    own_interval: AtomicUsize,
    mix: AtomicUsize,
    change_after_first_read: AtomicUsize,
}

impl Counts {
    fn tally(&self, case: &Case) {
        let mut kinds = HashSet::new();
        for (route, read) in case.routes.iter().zip(&case.read_times) {
            match (route, read) {
                (Route::Tool { .. }, Some(d)) if *d == DEFAULT_READ => {
                    self.tool_without_interval.fetch_add(1, Relaxed);
                }
                (Route::Resource { .. }, Some(d)) if *d == DEFAULT_READ && !case.can_subscribe => {
                    self.resource_without_notices.fetch_add(1, Relaxed);
                }
                _ => {}
            }
            if read.is_some_and(|d| d != DEFAULT_READ) {
                self.own_interval.fetch_add(1, Relaxed);
            }
            kinds.insert((matches!(route, Route::Tool { .. }), read.is_some()));
        }
        if kinds.len() > 1 {
            self.mix.fetch_add(1, Relaxed);
        }
        if !case.steps.is_empty() {
            self.change_after_first_read.fetch_add(1, Relaxed);
        }
    }

    fn assert_none_zero(&self) {
        let all = [
            ("list tool without interval", &self.tool_without_interval),
            (
                "resource on a server without notices",
                &self.resource_without_notices,
            ),
            ("own interval", &self.own_interval),
            ("mix", &self.mix),
            (
                "outside change after the first read",
                &self.change_after_first_read,
            ),
        ];
        for (name, n) in all {
            let n = n.load(Relaxed);
            println!("count {name}: {n}");
            assert!(n > 0, "no run drew: {name}");
        }
    }
}

/// Connect, take the first read, apply the outside changes at their drawn
/// times, then wait the longest read time and the collection window: every
/// list Holon holds equals the other app's.
fn run_case(case: &Case) -> Result<(), TestCaseError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime");
    rt.block_on(async {
        let sidecar = McpSidecar::from_yaml(&case.sidecar_yaml).expect("case sidecar parses");
        let shapes = case
            .entities
            .iter()
            .zip(&case.text_columns)
            .map(|(entity, text)| (other_columns(&sidecar, entity, text), *text))
            .collect();
        let app = OtherApp::new(
            case.can_subscribe,
            case.routes.clone(),
            case.initial.clone(),
            shapes,
        );
        let (client_io, server_io) = tokio::io::duplex(1 << 20);
        let server = app.clone();
        tokio::spawn(async move {
            let running = server.serve(server_io).await.expect("server handshake");
            let _ = running.waiting().await;
        });
        let db = setup_db().await;
        let integration = build_mcp_integration_over_io(
            client_io,
            sidecar.clone(),
            "drawn".into(),
            db.clone(),
            Arc::new(DbHandleCacheFactory::new(db.clone())),
            Arc::new(NoTokens),
            SyncGate::opened(),
        )
        .await
        .expect("connect");
        integration.request_initial_sync().expect("initial sync");
        tokio::time::sleep(MAX_COALESCE + Duration::from_secs(1)).await;
        for (i, entity) in case.entities.iter().enumerate() {
            prop_assert_eq!(
                holon_rows(&db, &sidecar, entity, case.text_columns[i]).await,
                case.initial[i].clone(),
                "first read of {}",
                entity
            );
        }

        for step in &case.steps {
            tokio::time::sleep(Duration::from_secs(step.wait_secs)).await;
            app.change(step.list, &step.op).await;
        }
        let longest = case
            .read_times
            .iter()
            .flatten()
            .max()
            .copied()
            .unwrap_or_default();
        tokio::time::sleep(longest + MAX_COALESCE + Duration::from_secs(1)).await;

        let want = app.lists.lock().unwrap().clone();
        for (i, entity) in case.entities.iter().enumerate() {
            prop_assert_eq!(
                holon_rows(&db, &sidecar, entity, case.text_columns[i]).await,
                want[i].clone(),
                "{} ({:?}, read time {:?}, server can subscribe: {}) after the last change",
                entity,
                &case.routes[i],
                case.read_times[i],
                case.can_subscribe
            );
        }
        drop(integration);
        Ok(())
    })
}

fn rows_strategy() -> impl Strategy<Value = Rows> {
    proptest::collection::btree_map("[a-e]", "[a-z]{1,4}", 0..4)
}

fn case_strategy() -> impl Strategy<Value = Case> {
    let entity = (
        prop_oneof![Just(Kind::ToolList), Just(Kind::ResourceList)],
        proptest::option::of(20u64..400),
    )
        .prop_map(|(kind, own_secs)| Entity { kind, own_secs });
    (proptest::collection::vec(entity, 1..4), any::<bool>()).prop_flat_map(
        |(entities, can_subscribe)| {
            let n = entities.len();
            let op = prop_oneof![
                ("[a-e]", "[a-z]{1,4}").prop_map(|(id, t)| Op::Put(id, t)),
                "[a-e]".prop_map(Op::Remove),
            ];
            let step = (0u64..700, 0..n, op).prop_map(|(wait_secs, list, op)| Step {
                wait_secs,
                list,
                op,
            });
            (
                proptest::collection::vec(rows_strategy(), n),
                proptest::collection::vec(step, 0..6),
            )
                .prop_map(move |(initial, steps)| {
                    drawn_case(entities.clone(), can_subscribe, initial, steps)
                })
        },
    )
}

#[test]
fn an_outside_change_reaches_holon_within_the_read_time_of_its_list() {
    let counts = Counts::default();
    let put = |list, id: &str, t: &str| Step {
        wait_secs: 40,
        list,
        op: Op::Put(id.into(), t.into()),
    };
    let fixed = [
        shipped_todoist_case(vec![put(0, "t2", "call mum"), put(1, "p2", "Work")]),
        drawn_case(
            vec![
                Entity {
                    kind: Kind::ResourceList,
                    own_secs: None,
                },
                Entity {
                    kind: Kind::ToolList,
                    own_secs: None,
                },
            ],
            true,
            vec![Rows::new(), Rows::new()],
            vec![put(0, "a", "x"), put(1, "b", "y")],
        ),
    ];
    for case in &fixed {
        counts.tally(case);
        if let Err(e) = run_case(case) {
            panic!("fixed case {case:?}: {e}");
        }
    }

    let mut runner = TestRunner::new(Config {
        cases: 24,
        ..Config::default()
    });
    runner
        .run(&case_strategy(), |case| {
            counts.tally(&case);
            run_case(&case)
        })
        .unwrap_or_else(|e| panic!("{e}"));
    counts.assert_none_zero();
}

/// The full sync, the timer and the change notice give one list the same name,
/// so a good read by one of them clears what another saw fail. An example
/// suffices: the ways to read a list are these three.
#[tokio::test(start_paused = true)]
async fn a_list_refused_at_first_reads_failing_until_a_notice_reads_it() {
    let case = drawn_case(
        vec![
            Entity {
                kind: Kind::ResourceList,
                own_secs: Some(300),
            },
            Entity {
                kind: Kind::ToolList,
                own_secs: Some(60),
            },
        ],
        true,
        vec![Rows::new(), Rows::new()],
        vec![],
    );
    let sidecar = McpSidecar::from_yaml(&case.sidecar_yaml).expect("case sidecar parses");
    let app = OtherApp::new(
        true,
        case.routes.clone(),
        case.initial.clone(),
        vec![(serde_json::Map::new(), "title"); 2],
    );
    app.refused.lock().unwrap().insert(0);
    let (client_io, server_io) = tokio::io::duplex(1 << 20);
    let server = app.clone();
    tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("server handshake");
        let _ = running.waiting().await;
    });
    let db = setup_db().await;
    let integration = build_mcp_integration_over_io(
        client_io,
        sidecar.clone(),
        "drawn".into(),
        db.clone(),
        Arc::new(DbHandleCacheFactory::new(db.clone())),
        Arc::new(NoTokens),
        SyncGate::opened(),
    )
    .await
    .expect("connect");
    let health = integration.sync_engine.health();
    integration.request_initial_sync().expect("initial sync");
    app.change(1, &Op::Put("a".into(), "x".into())).await;

    tokio::time::sleep(Duration::from_secs(400)).await;
    assert_eq!(
        holon_rows(&db, &sidecar, "e1", "title").await,
        Rows::from([("a".into(), "x".into())]),
        "the other list is read"
    );
    assert_eq!(health.get(), SyncHealth::Failing, "e0 was never read");

    app.refused.lock().unwrap().clear();
    app.change(0, &Op::Put("b".into(), "y".into())).await;
    tokio::time::sleep(MAX_COALESCE + Duration::from_secs(1)).await;
    assert_eq!(
        holon_rows(&db, &sidecar, "e0", "title").await,
        Rows::from([("b".into(), "y".into())]),
        "the notice led to a read"
    );
    assert_eq!(health.get(), SyncHealth::Healthy, "every list was read");
}
