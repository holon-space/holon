//! A fake external MCP server the production integration module connects to.
//!
//! [`FakeMcpPeer`] serves it over streamable HTTP on a loopback port, and
//! [`FakeMcpPeer::install`] writes its sidecar into a config directory and
//! enables it, so a session booted over that directory connects it like any
//! user integration: `McpIntegrationsModule` → rmcp HTTP client →
//! `McpSyncEngine` → `QueryableCache` → Turso. The drawn
//! [`IntegrationConnectTiming`] decides when the peer starts answering.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use axum::response::IntoResponse;
use holon_mcp_client::IntegrationConfigStore;
use holon_mcp_client::integration_state::Configuration;
use holon_mcp_client::integration_state::IntegrationState;
use holon_pbt_core::capabilities::IntegrationConnectTiming;
use rmcp::RoleServer;
use rmcp::ServerHandler;
use rmcp::model::*;
use rmcp::service::Peer;
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig;
use rmcp::transport::streamable_http_server::tower::StreamableHttpService;
use tokio::sync::watch;
use tracing::Instrument;

/// The integration's provider name: its sidecar file stem.
pub const PROVIDER_NAME: &str = "fake-mcp";
/// The entity the connector writes, and the operation it writes it with.
pub const WRITTEN_ENTITY: &str = "fk_fake_probe";
pub const WRITE_OP: &str = "update_probe";
/// Every entity the sidecar mirrors.
pub const ENTITIES: [&str; 3] = ["fk_fake_probe", "fk_fake_shadow", "fk_fake_readonly"];

/// The name the user sees for the integration.
pub const DISPLAY_NAME: &str = "Fake MCP";

/// What the connector's tools do to one mirrored entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeTool {
    None,
    Read,
    Write,
}

/// One entity the sidecar mirrors, under the key `fake_<name>`.
#[derive(Debug, Clone)]
pub struct FakeEntity {
    pub name: &'static str,
    pub tool: FakeTool,
    /// Whether its rows come from a resource the peer serves.
    pub synced: bool,
}

impl FakeEntity {
    fn resource_uri(&self) -> String {
        format!("fake://{}/items", self.name)
    }

    fn tool_name(&self) -> Option<String> {
        match self.tool {
            FakeTool::None => None,
            FakeTool::Read => Some(format!("find-{}", self.name)),
            FakeTool::Write => Some(format!("update-{}", self.name)),
        }
    }

    /// The operation the connector offers on this entity.
    pub fn op_name(&self) -> Option<String> {
        self.tool_name().map(|tool| tool.replace('-', "_"))
    }
}

/// What the sidecar declares and the peer serves.
#[derive(Debug, Clone)]
pub struct FakeConnector {
    pub prefixed: bool,
    pub entities: Vec<FakeEntity>,
}

impl Default for FakeConnector {
    /// Prefixed on purpose: an unprefixed sidecar whose entity keys have no
    /// underscores is the one corner where the raw key, the canonical
    /// EntityName and the table name coincide, so every lookup succeeds by
    /// accident and no test can see them diverge.
    fn default() -> Self {
        let entity = |name, tool, synced| FakeEntity { name, tool, synced };
        Self {
            prefixed: true,
            entities: vec![
                entity("probe", FakeTool::Write, true),
                entity("shadow", FakeTool::None, false),
                entity("readonly", FakeTool::Read, false),
            ],
        }
    }
}

impl FakeConnector {
    /// The table `entity` is mirrored into.
    pub fn table(&self, entity: &FakeEntity) -> String {
        let prefix = if self.prefixed { "fk_" } else { "" };
        format!("{prefix}fake_{}", entity.name)
    }
}

/// The rows of one resource, as `(id, title)`.
pub type FakeRows = Vec<(String, String)>;

#[derive(Default)]
struct Served {
    rows: HashMap<String, FakeRows>,
    subscribers: Vec<Peer<RoleServer>>,
}

/// An MCP server serving the JSON resources and the tools of a
/// [`FakeConnector`].
#[derive(Clone)]
struct FakeMcpServer {
    connector: Arc<FakeConnector>,
    served: Arc<Mutex<Served>>,
}

impl ServerHandler for FakeMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            capabilities: ServerCapabilities::builder()
                .enable_resources()
                .enable_resources_subscribe()
                .enable_tools()
                .build(),
            server_info: Implementation {
                name: "fake-mcp-server".into(),
                title: None,
                version: "0.1.0".into(),
                icons: None,
                website_url: None,
            },
            ..Default::default()
        }
    }

    async fn list_resources(
        &self,
        _: Option<PaginatedRequestParam>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult {
            meta: None,
            next_cursor: None,
            resources: self
                .connector
                .entities
                .iter()
                .filter(|entity| entity.synced)
                .map(|entity| {
                    Annotated::new(
                        RawResource {
                            uri: entity.resource_uri(),
                            name: format!("Fake {} Items", entity.name),
                            title: None,
                            description: Some("Fake external entities for test stress".to_string()),
                            mime_type: Some("application/json".to_string()),
                            size: None,
                            icons: None,
                            meta: None,
                        },
                        None,
                    )
                })
                .collect(),
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParam,
        _: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, ErrorData> {
        if !self
            .connector
            .entities
            .iter()
            .any(|entity| entity.synced && entity.resource_uri() == request.uri)
        {
            return Err(ErrorData::resource_not_found("Unknown resource", None));
        }
        let served = self.served.lock().unwrap();
        let rows: Vec<serde_json::Value> = served
            .rows
            .get(&request.uri)
            .into_iter()
            .flatten()
            .map(|(id, title)| serde_json::json!({ "id": id, "title": title }))
            .collect();
        Ok(ReadResourceResult {
            contents: vec![ResourceContents::text(
                serde_json::Value::Array(rows).to_string(),
                request.uri,
            )],
        })
    }

    fn subscribe(
        &self,
        _: SubscribeRequestParam,
        context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<(), ErrorData>> + Send + '_ {
        self.served.lock().unwrap().subscribers.push(context.peer);
        std::future::ready(Ok(()))
    }

    /// A tool the sidecar classifies as an entity's write gives the connector
    /// an operation descriptor on that entity, which makes the connector the
    /// entity's write authority.
    fn list_tools(
        &self,
        _: Option<PaginatedRequestParam>,
        _: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        let tool = |name: String| Tool {
            description: Some(format!("Fake tool {name}").into()),
            name: name.into(),
            title: None,
            input_schema: Arc::new(serde_json::Map::new()),
            output_schema: None,
            annotations: None,
            icons: None,
            meta: None,
        };
        std::future::ready(Ok(ListToolsResult::with_all_items(
            self.connector
                .entities
                .iter()
                .filter_map(FakeEntity::tool_name)
                .map(tool)
                .collect(),
        )))
    }
}

/// The sidecar the integration module loads.
fn sidecar_yaml(uri: &str, connector: &FakeConnector) -> String {
    let entities: serde_json::Map<String, serde_json::Value> = connector
        .entities
        .iter()
        .map(|entity| {
            let mut declared = serde_json::json!({
                "id_column": "id",
                "schema": [
                    { "name": "id", "sql_type": "TEXT", "primary_key": true },
                    { "name": "title", "sql_type": "TEXT" },
                ],
            });
            if entity.synced {
                declared["sync"] = serde_json::json!({ "list_resource": entity.resource_uri() });
            }
            (format!("fake_{}", entity.name), declared)
        })
        .collect();
    let tools: serde_json::Map<String, serde_json::Value> = connector
        .entities
        .iter()
        .filter_map(|entity| {
            let mut tool = serde_json::json!({ "entity": format!("fake_{}", entity.name) });
            match entity.tool {
                FakeTool::None => return None,
                FakeTool::Read => tool["effect"] = "read".into(),
                FakeTool::Write => {
                    tool["effect"] = "idempotent".into();
                    tool["affected_fields"] = serde_json::json!(["title"]);
                }
            }
            Some((entity.tool_name()?, tool))
        })
        .collect();
    let mut sidecar = serde_json::json!({
        "schema_version": holon_mcp_client::SIDECAR_SCHEMA_VERSION,
        "display_name": DISPLAY_NAME,
        "transport": { "http": { "uri": uri } },
        "entities": entities,
        "tools": tools,
    });
    if connector.prefixed {
        sidecar["entity_prefix"] = "fk_".into();
    }
    // JSON is YAML.
    sidecar.to_string()
}

/// The span that closes as a request reaches the peer, before its gate.
pub const REQUEST_ARRIVED_SPAN: &str = "fake_mcp_peer.request_arrived";
/// The span that closes once the peer answered a request.
pub const REQUEST_ANSWERED_SPAN: &str = "fake_mcp_peer.request_answered";

/// A loopback HTTP server hosting [`FakeMcpServer`]. Every request waits at
/// the gate until it opens; the server stops when the peer is dropped.
pub struct FakeMcpPeer {
    uri: String,
    timing: IntegrationConnectTiming,
    gate: watch::Sender<bool>,
    server: tokio::task::JoinHandle<()>,
    mcp: FakeMcpServer,
}

impl FakeMcpPeer {
    pub async fn start(timing: IntegrationConnectTiming) -> Self {
        Self::start_serving(timing, FakeConnector::default()).await
    }

    pub async fn start_serving(timing: IntegrationConnectTiming, connector: FakeConnector) -> Self {
        let mcp = FakeMcpServer {
            connector: Arc::new(connector),
            served: Arc::default(),
        };
        let per_session = mcp.clone();
        let (gate, gate_rx) = watch::channel(timing == IntegrationConnectTiming::Instant);
        let service: StreamableHttpService<FakeMcpServer, LocalSessionManager> =
            StreamableHttpService::new(
                move || Ok(per_session.clone()),
                Arc::new(LocalSessionManager::default()),
                StreamableHttpServerConfig::default(),
            );
        let app =
            axum::Router::new()
                .nest_service("/mcp", service)
                .layer(axum::middleware::from_fn(
                    move |request: axum::extract::Request, next: axum::middleware::Next| {
                        let mut gate = gate_rx.clone();
                        async move {
                            tracing::info_span!(REQUEST_ARRIVED_SPAN).in_scope(|| {});
                            // A dropped peer leaves its in-flight connections
                            // running; they answer that the peer is gone.
                            let released = gate.wait_for(|open| *open).await.is_ok();
                            if released {
                                next.run(request)
                                    .instrument(tracing::info_span!(REQUEST_ANSWERED_SPAN))
                                    .await
                            } else {
                                axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                            }
                        }
                    },
                ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake MCP peer");
        let uri = format!(
            "http://{}/mcp",
            listener.local_addr().expect("fake MCP peer address")
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("the fake MCP peer's server failed");
        });
        Self {
            uri,
            timing,
            gate,
            server,
            mcp,
        }
    }

    pub fn timing(&self) -> IntegrationConnectTiming {
        self.timing
    }

    /// Write the sidecar into `<config_dir>/integrations` and enable it.
    pub fn install(&self, config_dir: &Path) {
        let integrations_dir = config_dir.join("integrations");
        std::fs::create_dir_all(&integrations_dir).expect("create the integrations dir");
        std::fs::write(
            integrations_dir.join(format!("{PROVIDER_NAME}.yaml")),
            sidecar_yaml(&self.uri, &self.mcp.connector),
        )
        .expect("install the fake MCP sidecar");
        IntegrationConfigStore::load(&integrations_dir)
            .expect("load the integration config store")
            .set(
                PROVIDER_NAME,
                IntegrationState {
                    enabled: true,
                    configuration: Configuration::Unconfigured,
                },
            )
            .expect("enable the fake MCP integration");
    }

    /// Serve `rows` as the resource of `entity` and tell every subscriber.
    pub async fn publish(&self, entity: &FakeEntity, rows: FakeRows) {
        let uri = entity.resource_uri();
        let subscribers = {
            let mut served = self.mcp.served.lock().unwrap();
            served.rows.insert(uri.clone(), rows);
            served.subscribers.clone()
        };
        for subscriber in subscribers {
            subscriber
                .notify_resource_updated(ResourceUpdatedNotificationParam { uri: uri.clone() })
                .await
                .expect("tell the subscriber that the resource changed");
        }
    }

    /// Open the gate. Fails loud unless the peer was drawn to wait for this.
    pub fn release(&self) {
        assert_eq!(
            self.timing,
            IntegrationConnectTiming::AfterSessionResolve,
            "only a peer drawn to answer after the session resolved is released"
        );
        let was_open = self.gate.send_replace(true);
        assert!(!was_open, "the fake MCP peer was released twice");
    }
}

impl Drop for FakeMcpPeer {
    fn drop(&mut self) {
        self.server.abort();
    }
}
