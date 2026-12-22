use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use holon_rows::RowMapper;
use serde::Deserialize;
use serde::Serialize;

use crate::bundled_sidecars::BundledSidecar;
use crate::bundled_sidecars::SIDECAR_SCHEMA_VERSION;
use crate::credential_path::CredentialRoot;
use crate::integration_state::Configuration;
use crate::integration_state::ENABLE_COMMAND;
use crate::integration_state::IntegrationConfigStore;
use crate::integration_state::enabling_state_file;
use crate::mcp_integration::AuthMode;
use crate::mcp_integration::McpIntegrationConfig;
use crate::mcp_integration::McpTransport;
use crate::mcp_sidecar::McpSidecar;
use crate::redaction::Redactor;
use crate::rest_oauth2::RestOAuth2Config;
use crate::rest_transport::RestAuth;
use crate::secret_ref::SecretRef;
use crate::secret_ref::TokenRef;

/// The sidecar keys a remedy message may send an author to.
///
/// Named here, beside the structs that parse them, because a remedy that names
/// a key the parser rejects is worse than no remedy: it costs the author a load
/// failure to discover. `sidecar_remedy_keys_are_keys_the_parser_accepts`
/// builds a sidecar out of these very constants and parses it, so the two
/// cannot drift.
pub const MANUAL_TOOLS_KEY: &str = "utcp.tools";
/// Where a tool says which endpoint it is and how it is reached.
pub const CALL_TEMPLATE_KEY: &str = "utcp.tools[].tool_call_template";
/// Where a tool's Holon-side behaviour is declared.
pub const HOLON_TOOLS_KEY: &str = "holon.tools";
/// Where a connection's OAuth2 block lives.
pub const HOLON_OAUTH2_KEY: &str = "holon.auth.oauth2";

fn unique_env<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, String>, D::Error> {
    crate::transition_sidecar::unique_keys(deserializer, "transport.child_process.env")
}

fn unique_holon_tools<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, HolonToolConfig>, D::Error> {
    crate::transition_sidecar::unique_keys(deserializer, "holon.tools")
}

fn unique_body<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    crate::transition_sidecar::unique_json_opt(deserializer, "holon.tools.body")
}

fn unique_query_params<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, String>, D::Error> {
    crate::transition_sidecar::unique_keys(deserializer, "holon.tools.query")
}

/// How a sidecar reaches an MCP *server*: `child_process` over stdio, or
/// `http` over Streamable HTTP. Exactly one must be set.
///
/// A plain HTTP/JSON API has no MCP server and is described instead by the
/// file's `utcp:` manual plus its `holon:` section — see
/// [`IntegrationFileConfig::utcp`].
///
/// Note on naming: `http` here is historical and means *MCP over HTTP*, not a
/// generic REST call.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TransportConfig {
    pub child_process: Option<ChildProcessTransport>,
    pub http: Option<HttpTransport>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChildProcessTransport {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, deserialize_with = "unique_env")]
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HttpTransport {
    pub uri: String,
}

/// What the UTCP manual does not carry, keyed the way the manual is: by tool
/// name.
///
/// The standard describes WHERE a tool lives and what its inputs are named. It
/// carries no request envelope, no query parameters, no cadence and no mapping
/// from a response to anything. Those four are 100% of the runtime behaviour,
/// so they live here, beside the manual rather than inside it — which keeps the
/// `utcp:` section exportable to any standard client unchanged.
///
/// `tools` is a nested map rather than this struct being the tool map directly:
/// a peer that named a tool `auth` or `poll_interval` would otherwise be
/// unrepresentable.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HolonSection {
    /// Sent on every call of this manual. NEVER inline a secret — reference an
    /// env/keychain name via `${VAR}` in `value`.
    #[serde(default)]
    pub auth: Option<RestAuthConfig>,
    /// Default poll cadence for sync entities that declare no per-entity
    /// `sync.interval`. A plain HTTP API pushes nothing, so every sync entity
    /// polls; an unset value falls to the 300s built-in rather than to
    /// "never".  Accepts an integer (seconds) or a humantime-style string
    /// (`"5m"`).
    #[serde(default)]
    pub poll_interval: Option<crate::mcp_sidecar::SyncInterval>,
    /// Keyed by the manual's tool name. A key naming no declared tool is
    /// refused at load.
    #[serde(default, deserialize_with = "unique_holon_tools")]
    pub tools: HashMap<String, HolonToolConfig>,
    /// Set when this connection mirrors a remote LIST: one generic reconciler
    /// then serves it, parameterised by what is declared here
    /// (`crates/holon-connections`). Absent for a connection that only syncs
    /// entities.
    #[serde(default)]
    pub list_sync: Option<holon_connections::ListSyncSpec>,
}

/// One tool's Holon-side behaviour.
///
/// `query` and `body` values may contain `{arg}` placeholders filled from the
/// call arguments at request time — distinct from `${VAR}`, which is a
/// startup-time secret reference resolved in the manual's `url`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HolonToolConfig {
    /// Query parameters; values may be literals or `{arg}` placeholders.
    #[serde(default, deserialize_with = "unique_query_params")]
    pub query: HashMap<String, String>,
    /// JSON request-body template for a writing method. Every string leaf is
    /// placeholder-filled; a leaf that is EXACTLY one placeholder takes the
    /// argument's own JSON value, so an array or object argument arrives with
    /// its type intact. A body on `GET` is a configuration error.
    #[serde(default, deserialize_with = "unique_body")]
    pub body: Option<serde_json::Value>,
    /// Response body codec: `json` (default), `atom`, or `rss`. The manual
    /// states a `content_type`; this states how Holon DECODES what arrives,
    /// which for a syndication feed is not the same thing.
    #[serde(default)]
    pub format: crate::rest_transport::ResponseFormat,
    /// If set, a non-object JSON body is wrapped as `{ result_key: <body> }` so
    /// a `sync.extract_path` can select it (bare-array responses → object). For
    /// `atom`/`rss` the decoded entry array is wrapped under this key (default
    /// `entries`).
    #[serde(default)]
    pub result_key: Option<String>,
    /// Optional response-token pagination (`json` only): follow a continuation
    /// token (e.g. `nextPageToken`) across pages, bounded fail-loud by
    /// `max_pages`.
    #[serde(default)]
    pub pagination: Option<crate::rest_transport::Pagination>,
    /// Dotted path to the version/cursor token in the response of an
    /// optimistic-concurrency API. When set, the value found there is
    /// re-emitted under [`crate::rest_transport::RESPONSE_VERSION_KEY`], so
    /// a caller feeds it into the next request without knowing this
    /// provider's field name. A declared path that finds nothing fails
    /// loud.
    #[serde(default)]
    pub response_version_path: Option<String>,
    /// A `jaq` expression mapping this tool's response into a row stream: the
    /// envelope first, then one value per row
    /// (`crates/holon-rows/src/lib.rs`). This is where a peer's JSON shape
    /// becomes Holon's, in the sidecar rather than in Rust.
    #[serde(default)]
    pub response: Option<String>,
    /// A `jaq` expression mapping a row stream into this tool's call
    /// arguments — the write leg of the same mapping. Its input is
    /// `{scopes, rows}`; its single output is the argument object.
    #[serde(default)]
    pub request: Option<String>,
    /// How far either side of now an `ics` response's recurrences are expanded
    /// (`back`, `forward`; a humantime-style string such as `30d`, or seconds).
    /// Read only by the `ics` codec, and it is the BOUND on the replica: an
    /// occurrence outside the window is not replicated, which a sidecar must
    /// say. Defaults to 30 days back and 365 days forward.
    #[serde(default)]
    pub ics_window: Option<crate::ics::IcsWindow>,
}

/// Auth for a `utcp:` manual's calls. Exactly one arm must be set:
///
/// - a **static header** — `{ header: Authorization, value: "Bearer ${TOKEN}"
///   }` (back-compatible), or
/// - **OAuth2** — `{ oauth2: { token_url, client_id_env, …, refresh_token_file
///   } }` (refresh-token grant; see [`RestOAuth2Config`]).
///
/// Modeled as optional fields (rather than a serde-tagged enum) so both shapes
/// parse cleanly under `deny_unknown_fields` and a mistake yields a precise
/// error at [`RestAuthConfig::resolve`] rather than a "did not match any
/// variant".
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestAuthConfig {
    /// Static-header arm: the header name (e.g. `Authorization`).
    #[serde(default)]
    pub header: Option<String>,
    /// Static-header arm: the header value, parsed as a reference and expanded
    /// at startup. A literal here cannot parse — see [`SecretRef`].
    #[serde(default)]
    pub value: Option<SecretRef>,
    /// OAuth2 arm: refresh-token-grant configuration.
    #[serde(default)]
    pub oauth2: Option<RestOAuth2Config>,
}

impl RestAuthConfig {
    /// Resolve into the runtime [`RestAuth`], expanding `${VAR}` in a static
    /// value and building the OAuth2 provider (reading credential files,
    /// running the 0600 checks) for the OAuth2 arm. Fails loud on an
    /// ambiguous or empty arm; surfaces [`UnresolvedVar`] when an OAuth2
    /// integration is simply not configured yet (disclosed skip).
    fn resolve(
        self,
        lookup: &VarLookup<'_>,
        redactor: &Redactor,
        root: &CredentialRoot,
    ) -> anyhow::Result<RestAuth> {
        match (self.header, self.value, self.oauth2) {
            (Some(header), Some(value), None) => Ok(RestAuth::Static {
                header,
                value: expand_vars(&value.as_written(), lookup, redactor)?,
            }),
            (None, None, Some(oauth2)) => {
                let provider = crate::rest_oauth2::build_provider(&oauth2, lookup, redactor, root)?;
                Ok(RestAuth::OAuth2(provider))
            }
            (None, None, None) => anyhow::bail!(
                "holon.auth is empty — set either a static `{{ header, value }}` or an \
                 `oauth2` block"
            ),
            _ => anyhow::bail!(
                "holon.auth must set EXACTLY ONE of a static `{{ header, value }}` pair \
                 or an `oauth2` block (not a mix)"
            ),
        }
    }
}

/// Authentication configuration (only meaningful for HTTP transport).
///
/// Set `static_token` for bearer auth, or `oauth: true` for OAuth 2.1.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuthConfig {
    /// Parsed, so a literal cannot reach this field: see [`TokenRef`].
    pub static_token: Option<TokenRef>,
    #[serde(default)]
    pub oauth: bool,
}

/// Top-level structure of a provider YAML file in
/// `~/.config/holon/integrations/`.
///
/// Combines transport config with the sidecar entity/tool declarations.
/// The provider name is derived from the filename (stem without `.yaml`).
///
/// This is the type a sidecar FILE is parsed into, bundled files included, and
/// [`Self::from_yaml`] is the only way to get one: it hands the file text to
/// [`McpSidecar::from_yaml`], which is the one parse of the sidecar sections
/// (ruling UFT-sidecar-boundary.a). A second copy of those sections here would
/// launder whatever that parse refuses — a duplicate key above all — into a
/// shape no later check can see.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct IntegrationFileConfig {
    /// Sidecar-format generation this file was authored against. Absent in
    /// every file written before the format was versioned, which is precisely
    /// the population that cannot be trusted to still match the engine — see
    /// [`crate::bundled_sidecars`].
    #[serde(default)]
    pub schema_version: Option<u32>,
    /// What the Integrations sidebar calls this provider. Absent means derive
    /// it from the provider name (`IntegrationStateProjector`), so a sidecar
    /// only carries the key when the derivation would read badly.
    #[serde(default)]
    pub display_name: Option<String>,
    /// The glyph the sidebar row shows. Parsed against the renderer's table at
    /// load, because nobody watches an integration row render and a bad name
    /// would otherwise become a silent bullet.
    #[serde(default)]
    pub icon: Option<holon_api::icon_name::IconName>,
    /// The page `integration.open_default_view` focuses in the main panel — the
    /// BARE id of a block (org convention, no `block:` prefix). Absent means
    /// this integration has no view yet and the operation refuses.
    #[serde(default)]
    pub default_view: Option<String>,
    /// Set for an MCP peer. A plain HTTP/JSON API sets [`Self::utcp`] instead;
    /// setting both, or neither, is refused at load.
    #[serde(default)]
    pub transport: Option<TransportConfig>,
    /// A VERBATIM UTCP 1.x manual. Nothing Holon-specific goes inside it, so
    /// it round-trips to and from any standard client unchanged; what the
    /// standard lacks lives beside it in [`Self::holon`].
    #[serde(default)]
    pub utcp: Option<crate::utcp_manual::UtcpManual>,
    /// The Holon half of a `utcp:` connection: auth, cadence, and per-tool
    /// request/response mapping.
    #[serde(default)]
    pub holon: Option<HolonSection>,
    #[serde(default)]
    pub auth: Option<AuthConfig>,
    /// The sidecar half of this file — entities, tools, views, transitions and
    /// the write policy. serde never fills it: [`Self::from_yaml`] parses it
    /// from the file text, so these sections have one shape and one parse.
    #[serde(skip)]
    sidecar: Option<McpSidecar>,
}

/// Build the direct-HTTP transport from a manual plus its `holon:` section.
///
/// This is where the two halves are married and where every mismatch between
/// them is refused: a `holon:` entry for a tool the manual does not declare, a
/// call template Holon cannot drive, a body on a GET. After this function a
/// [`crate::rest_transport::RestCall`] is a call that can be made.
fn build_rest_transport(
    provider: &str,
    manual: crate::utcp_manual::UtcpManual,
    holon: HolonSection,
    lookup: &VarLookup<'_>,
    redactor: Redactor,
    root: &CredentialRoot,
) -> anyhow::Result<McpTransport> {
    let auth = match holon.auth {
        Some(a) => a.resolve(lookup, &redactor, root)?,
        None => RestAuth::None,
    };
    for name in holon.tools.keys() {
        manual
            .tool(name)
            .with_context(|| format!("holon.tools.{name}"))?;
    }
    if let Some(list_sync) = &holon.list_sync {
        for (field, name) in [
            ("pull_tool", &list_sync.pull_tool),
            ("commit_tool", &list_sync.commit_tool),
        ] {
            manual
                .tool(name)
                .with_context(|| format!("holon.list_sync.{field}"))?;
        }
    }

    let mut calls = HashMap::with_capacity(manual.tools.len());
    // Forward tolerance (the PR-1 rule): a key we do not model is kept and
    // disclosed, never a reason to refuse a manual somebody else published.
    for key in manual.unmodelled_keys() {
        tracing::warn!(
            "sidecar manual carries `{key}`, which this build does not model; it is preserved \
             for export and otherwise ignored"
        );
    }

    for tool in &manual.tools {
        if let Some(why) = tool.tool_call_template.unsupported_reason(&tool.name) {
            tracing::warn!("{why}");
            continue;
        }
        let method = crate::rest_transport::HttpMethod::parse(&tool.tool_call_template.http_method)
            .with_context(|| format!("utcp.tools.{}.tool_call_template.http_method", tool.name))?;
        let cfg = holon.tools.get(&tool.name).cloned().unwrap_or_default();
        // A GET carrying a request body is a mistake in the YAML, not a request
        // anyone meant to make; refusing it here means no call site downstream
        // has to consider the combination.
        anyhow::ensure!(
            !(method == crate::rest_transport::HttpMethod::Get && cfg.body.is_some()),
            "holon.tools.{} declares a request `body` on a GET; a body belongs on \
             POST/PUT/PATCH",
            tool.name
        );
        let compile = |what: &str, src: Option<String>| -> anyhow::Result<Option<Arc<RowMapper>>> {
            src.map(|src| {
                RowMapper::compile(
                    format!("{provider}: holon.tools.{}.{what}", tool.name),
                    &src,
                )
                .map(Arc::new)
            })
            .transpose()
        };
        // The manual's `inputs:` is a JSON Schema document, and an operation
        // descriptor reads its parameters from there. A shape that is not an
        // object is refused here rather than presented as a call that takes no
        // arguments.
        let input_schema = tool
            .inputs
            .as_ref()
            .map(|inputs| {
                serde_json::to_value(inputs)
                    .with_context(|| format!("utcp.tools.{}.inputs", tool.name))?
                    .as_object()
                    .cloned()
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "utcp.tools.{}.inputs does not hold an object, and an input schema \
                             is an object (`type: object` with `properties`) — the call's \
                             parameters are read from here",
                            tool.name
                        )
                    })
            })
            .transpose()?;
        calls.insert(
            tool.name.clone(),
            crate::rest_transport::RestCall {
                method,
                url: parse_secure_url(
                    &format!("the `url` of tool '{}'", tool.name),
                    &expand_vars(&tool.tool_call_template.url, lookup, &redactor)?,
                )?,
                query: cfg.query,
                format: cfg.format,
                ics_window: cfg.ics_window.unwrap_or_default(),
                result_key: cfg.result_key,
                pagination: cfg.pagination,
                body: cfg.body,
                response_version_path: cfg.response_version_path,
                response: compile("response", cfg.response)?,
                request: compile("request", cfg.request)?,
                input_schema,
                description: tool.description.clone(),
            },
        );
    }

    Ok(McpTransport::Rest {
        manual: crate::rest_transport::RestManual {
            auth,
            calls,
            redactor,
        },
        poll_interval: holon.poll_interval,
    })
}

/// Check one manual call's URL and hand it back unchanged.
///
/// A manual's calls carry the connection's auth header, so a cleartext URL
/// puts the token on the wire for anyone on the path, and lets an on-path
/// attacker choose the rows that reach the vault. Loopback is the exception
/// for the reason the consent flow gives it (RFC 8252 §7.3): the request never
/// leaves the machine.
///
/// The refusal names the TOOL and the scheme, never the URL. An expanded URL
/// can BE the credential — the shopping sidecar's whole endpoint is a
/// capability URL — so a message quoting it would write the secret into the
/// log the refusal produces.
pub(crate) fn parse_secure_url(field: &str, expanded: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(expanded.trim()).map_err(|e| {
        anyhow::anyhow!(
            "{field} is not a valid URL ({e}); the URL itself is not quoted here because it may \
             carry a credential"
        )
    })?;
    anyhow::ensure!(
        is_secure_url(&url),
        "{field} uses {}://, but a connection must use https — a cleartext endpoint sends this \
         connection's credentials in the clear and lets anyone on the path choose what lands in \
         the vault. (http:// to a loopback address is the only exception.)",
        url.scheme()
    );
    Ok(expanded.to_string())
}

/// The one rule, so the load-time guard and the redirect policy cannot drift:
/// https anywhere, or http only to this machine.
pub(crate) fn is_secure_url(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        || (url.scheme() == "http" && crate::oauth_bootstrap::is_loopback_host(url))
}

/// Resolves `${VAR}` references in integration config strings.
///
/// Returns the value for a variable name, or `None` if it is not set in this
/// source. Implementors layer sources (env vars, app settings, …); see
/// [`env_var_lookup`] for the default environment-only resolver.
///
/// `Send + Sync` because the consent flow borrows one across an await and is
/// spawned as a background task.
pub type VarLookup<'a> = dyn Fn(&str) -> Option<String> + Send + Sync + 'a;

/// The default resolver: process environment variables only. An env var set to
/// the empty string is treated as unset, so it falls through to other layers.
pub fn env_var_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Typed error for a `${VAR}` reference that no resolver layer could supply.
///
/// Callers can `downcast_ref::<UnresolvedVar>()` on the `anyhow::Error` to
/// distinguish "integration not configured yet" (a missing secret — may be a
/// disclosed skip) from a structurally invalid config (always a hard error).
#[derive(Debug, Clone)]
pub struct UnresolvedVar {
    pub var: String,
}

impl std::fmt::Display for UnresolvedVar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Variable '{}' referenced in config is not set (checked environment and settings)",
            self.var
        )
    }
}

impl std::error::Error for UnresolvedVar {}

impl IntegrationFileConfig {
    /// Every host this file's manual calls, sorted and de-duplicated.
    ///
    /// What a settings row shows so that enabling a connection is a decision
    /// about WHERE it reaches, not only about the name its author chose. Read
    /// off the manual as WRITTEN, before any `${VAR}` is resolved: this runs
    /// on the settings surface, where resolving a variable would mean reading
    /// the credential just to draw a row.
    ///
    /// A URL whose host comes from a variable is reported as that variable
    /// rather than dropped — "this connection calls wherever ${X_URL} points"
    /// is the honest line, and a silently shorter list would read as a
    /// promise that the connection talks to fewer places than it does.
    pub fn manual_hosts(&self) -> Vec<String> {
        let Some(manual) = &self.utcp else {
            return Vec::new();
        };
        let mut hosts: Vec<String> = manual
            .tools
            .iter()
            .map(|t| {
                let url = t.tool_call_template.url.trim();
                match reqwest::Url::parse(url) {
                    Ok(parsed) => parsed
                        .host_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| url.to_string()),
                    Err(_) => url
                        .find("${")
                        .and_then(|start| {
                            url[start..]
                                .find('}')
                                .map(|end| url[start..start + end + 1].to_string())
                        })
                        .unwrap_or_else(|| url.to_string()),
                }
            })
            .collect();
        hosts.sort();
        hosts.dedup();
        hosts
    }

    /// This provider's OAuth2 arm, if it has one.
    ///
    /// Its presence is what makes the CONFIGURATION axis mean something: only
    /// an OAuth provider is credentialed by the consent flow, so only it can be
    /// held back for want of one.
    pub fn oauth2(&self) -> Option<&RestOAuth2Config> {
        self.holon
            .as_ref()
            .and_then(|holon| holon.auth.as_ref())
            .and_then(|auth| auth.oauth2.as_ref())
    }

    /// Parse one sidecar file's text.
    ///
    /// The file's own keys and its sidecar sections are read from the SAME
    /// text, the latter by [`McpSidecar::from_yaml`] — which is also where
    /// every rule over those sections lives, so a file defect is one error
    /// here rather than a surprise at connect.
    pub fn from_yaml(yaml: &str) -> anyhow::Result<Self> {
        let mut config: Self = serde_yaml::from_str(yaml)?;
        config.sidecar = Some(McpSidecar::from_yaml(yaml)?);
        Ok(config)
    }

    /// The sidecar this connection runs.
    pub fn sidecar(&self) -> &McpSidecar {
        self.sidecar
            .as_ref()
            .expect("an IntegrationFileConfig is built by IntegrationFileConfig::from_yaml")
    }

    fn sidecar_yaml(&self) -> String {
        serde_yaml::to_string(self.sidecar()).expect("McpSidecar must be serializable")
    }

    /// Convert into the runtime config, expanding `${VAR}` references in
    /// transport and auth string fields from the process environment.
    ///
    /// The `auth` field is mapped to `AuthMode`; OAuth returns `AuthMode::None`
    /// (the caller upgrades it with a credential store).
    ///
    /// Fails loudly if a referenced variable is unset — secrets (e.g. a
    /// `static_token: "${TODOIST_API_KEY}"`) are kept out of the YAML and
    /// resolved here at startup, so a missing var is surfaced rather than
    /// silently producing an unauthenticated connection.
    pub fn into_mcp_config(
        self,
        provider_name: String,
        root: &CredentialRoot,
    ) -> anyhow::Result<McpIntegrationConfig> {
        self.into_mcp_config_with(provider_name, &env_var_lookup, root)
    }

    /// Like [`into_mcp_config`](Self::into_mcp_config) but with a
    /// caller-supplied variable resolver, so a frontend can layer app
    /// settings on top of the environment (e.g. resolve
    /// `${TODOIST_API_KEY}` from a `todoist.api_key`
    /// setting). `holon-mcp-client` stays agnostic of where values come from.
    pub fn into_mcp_config_with(
        self,
        provider_name: String,
        lookup: &VarLookup<'_>,
        root: &CredentialRoot,
    ) -> anyhow::Result<McpIntegrationConfig> {
        // Every `${VAR}` value is a secret by construction, so expansion and
        // registration are the same pass. The transport and the OAuth2 provider
        // share this one `Redactor`, so a token minted mid-request joins the
        // set that guards every message either of them emits.
        let redactor = Redactor::new();
        let sidecar_yaml = self.sidecar_yaml();

        let auth_mode = match self.auth {
            Some(AuthConfig {
                static_token: Some(token),
                ..
            }) => AuthMode::StaticToken(expand_vars(&token.as_written(), lookup, &redactor)?),
            // OAuth needs a credential store — caller must upgrade this.
            _ => AuthMode::None,
        };

        let mcp = self.transport.unwrap_or(TransportConfig {
            child_process: None,
            http: None,
        });
        let transport = if let Some(cp) = mcp.child_process {
            McpTransport::ChildProcess {
                command: expand_vars(&cp.command, lookup, &redactor)?,
                args: cp
                    .args
                    .iter()
                    .map(|a| expand_vars(a, lookup, &redactor))
                    .collect::<anyhow::Result<Vec<_>>>()?,
                env: cp
                    .env
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), expand_vars(v, lookup, &redactor)?)))
                    .collect::<anyhow::Result<HashMap<_, _>>>()?,
            }
        } else if let Some(http) = mcp.http {
            // The same wire as a manual call: this URI carries `auth_mode`'s
            // token on every request, so it earns the same guard.
            McpTransport::Http {
                uri: parse_secure_url(
                    "`transport.http.uri`",
                    &expand_vars(&http.uri, lookup, &redactor)?,
                )?,
            }
        } else if let Some(manual) = self.utcp {
            let holon = self.holon.unwrap_or_default();
            build_rest_transport(&provider_name, manual, holon, lookup, redactor, root)?
        } else {
            anyhow::bail!(
                "a sidecar must declare either an MCP `transport` (child_process | http) or a \
                 `utcp` manual"
            );
        };

        Ok(McpIntegrationConfig {
            provider_name,
            transport,
            sidecar_yaml,
            auth_mode,
        })
    }
}

/// Expand `${VAR}` references in a config string using `lookup`, registering
/// each resolved value with `redactor`.
///
/// Only the `${VAR}` form is recognized; a bare `$` (or `$VAR` without braces)
/// is left untouched. Fails loudly if a referenced variable is unresolved or
/// the `${` is unterminated — never silently substitutes a default.
fn expand_vars(input: &str, lookup: &VarLookup<'_>, redactor: &Redactor) -> anyhow::Result<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| anyhow::anyhow!("Unterminated '${{' in config value '{input}'"))?;
        let var = &after[..end];
        let value = lookup(var).ok_or_else(|| {
            anyhow::Error::new(UnresolvedVar {
                var: var.to_string(),
            })
        })?;
        redactor.register(&value);
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// An installed sidecar that was NOT used, and why. Carried out of the loader
/// as data so the caller cannot forget to disclose it — a supersede that only
/// logged would be the same silent-staleness defect in a new place.
#[derive(Debug, Clone)]
pub struct SupersededSidecar {
    pub provider: String,
    pub installed_path: PathBuf,
    /// Repo-relative path of the sidecar that was used instead.
    pub bundled_source: &'static str,
    /// Why the installed file could not be honored, in the reader's terms.
    pub incompatibility: String,
}

/// An installed `*.yaml` that enabled nothing, and why. Carried out of the
/// loader as data for the same reason as [`SupersededSidecar`]: a file the user
/// put there deliberately, silently doing nothing, is exactly the failure this
/// crate refuses to ship.
#[derive(Debug, Clone)]
pub struct IgnoredSidecar {
    /// File stem — the provider the file was meant to be.
    pub provider: String,
    pub installed_path: PathBuf,
    pub reason: IgnoredReason,
}

/// Why an installed sidecar produced no provider. Both arms are user-visible;
/// adding a third one will not compile until every disclosure site names it.
#[derive(Debug, Clone)]
pub enum IgnoredReason {
    /// The build ships this provider, but the store does not have it switched
    /// on. Carries the state file to write and the content that switches it on.
    NotEnabled {
        state_path: PathBuf,
        /// The command that writes that file. Composed here so every disclosure
        /// site quotes one instruction that is known to work, rather than each
        /// inventing its own fragment of TOML.
        remedy: String,
        /// The file's content, for a disclosure with room for five lines.
        enabling_state_file: String,
    },
    /// The build ships no sidecar for this name, and no usable file names it
    /// either — so there is nothing to switch on. A leftover state file is the
    /// usual cause.
    NotBundled,
    /// A file named this connection but could not be used, and there is no
    /// bundled copy to fall back to. Carries the reason in the reader's terms
    /// — typically that the file does not declare this build's
    /// `schema_version`, which is what a sidecar written before a format
    /// cutover looks like.
    Unusable { why: String },
}

/// A bundled integration that is switched ON but that this build refuses to
/// run, because the one-time credential setup its sidecar requires has not
/// happened in THIS profile.
///
/// Carried out of the loader as data for the same reason as
/// [`IgnoredSidecar`]: an integration that silently does nothing is
/// indistinguishable from one that is quietly reaching a real account, which
/// is precisely the confusion that let a sandbox sync a live calendar.
#[derive(Debug, Clone)]
pub struct InertIntegration {
    pub provider: String,
    /// The state file whose `configuration` axis says `unconfigured`.
    pub state_path: PathBuf,
    /// Why it is inert, in the reader's terms.
    pub reason: String,
    /// The one affordance that makes it configured.
    pub remedy: String,
}

/// What a scan of the integrations directory yielded.
#[derive(Debug)]
pub struct LoadedIntegrations {
    pub configs: Vec<(String, IntegrationFileConfig)>,
    pub superseded: Vec<SupersededSidecar>,
    pub ignored: Vec<IgnoredSidecar>,
    /// Enabled providers held back for want of credentials — nothing was
    /// connected and nothing was synced for these.
    pub inert: Vec<InertIntegration>,
}

/// Resolve which integrations run, and with what content.
///
/// The three axes stay separate. PRESENCE is settled at compile time by
/// [`crate::bundled_sidecars`], so this iterates the bundled list — a file on
/// disk cannot introduce a provider. ENABLEMENT comes from `store` and nowhere
/// else: an integration runs iff it is bundled AND its state says `enabled`.
/// CONTENT is the bundled sidecar, unless an installed file for that provider
/// declares this build's [`SIDECAR_SCHEMA_VERSION`], which is the deliberate
/// override; an installed file that does not is reported in
/// [`LoadedIntegrations::superseded`] and the bundled copy runs.
///
/// Every installed `*.yaml` that ends up producing no provider — for a disabled
/// provider, or for a name this build does not ship — is reported in
/// [`LoadedIntegrations::ignored`] so the caller discloses it. A missing
/// integrations directory just means no installed files; the store still
/// decides.
/// The CONTENT rule for one provider, in one place: the installed file when it
/// declares this build's [`SIDECAR_SCHEMA_VERSION`], the bundled copy
/// otherwise.
///
/// Returns the config plus, when an installed file was passed over, the reason
/// — which the caller turns into a [`SupersededSidecar`] disclosure. Enablement
/// is a separate axis and is deliberately not consulted here, so a surface that
/// must read a switched-OFF provider's sidecar (the consent flow) gets the same
/// answer the loader would give once it is switched on.
/// What a connection's content resolved to.
///
/// An UNUSABLE introduced connection has no config at all — there is no
/// bundled copy behind it — so this says that in the type rather than handing
/// back an empty `IntegrationFileConfig` that every later stage would have to
/// recognise as meaning nothing.
enum ResolvedContent {
    Usable {
        config: Box<IntegrationFileConfig>,
        /// Set when an installed file was passed over for the bundled copy.
        superseded: Option<String>,
    },
    Unusable {
        why: String,
    },
}

/// Whether an INTRODUCED connection's file survives the content-load rules,
/// and why not when it does not.
///
/// The roster scan settles the rules that read the file NAME and the directory
/// (symlink, duplicate stem, nesting namespace). The rules that read the file's
/// CONTENT — the sidecar format, the identity column, the write policy, the
/// secrets a reference may name — are settled here, by the same
/// [`choose_content_for`] the load path runs. A caller that needs the whole
/// load-time verdict before the app boots (the enable script, through
/// `holon-connection`) asks this, so there is one implementation of the answer
/// and not a roster-shaped half of it.
pub(crate) fn content_verdict(
    entry: &crate::roster::ConnectionEntry,
    file: Option<&(PathBuf, String)>,
) -> anyhow::Result<Result<(), String>> {
    if let Some((_, content)) = file
        && entry.is_introduced()
        && let Err(why) = crate::roster::check_secret_namespace(&entry.name, content)
    {
        return Ok(Err(why));
    }
    match choose_content_for(entry, file)? {
        ResolvedContent::Usable { .. } => Ok(Ok(())),
        ResolvedContent::Unusable { why } => Ok(Err(why)),
    }
}

fn choose_content_for(
    entry: &crate::roster::ConnectionEntry,
    file: Option<&(PathBuf, String)>,
) -> anyhow::Result<ResolvedContent> {
    match &entry.source {
        crate::roster::ConnectionSource::Bundled(bundled) => {
            let (config, superseded) = choose_content(bundled, file)?;
            Ok(ResolvedContent::Usable {
                config: Box::new(config),
                superseded,
            })
        }
        crate::roster::ConnectionSource::Installed { path } => {
            let (_, content) = file.ok_or_else(|| {
                anyhow::anyhow!(
                    "connection '{}' was introduced by '{}', which has since disappeared",
                    entry.name,
                    path.display()
                )
            })?;
            match IntegrationFileConfig::from_yaml(content) {
                Ok(config) if config.schema_version == Some(SIDECAR_SCHEMA_VERSION) => {
                    Ok(ResolvedContent::Usable {
                        config: Box::new(config),
                        superseded: None,
                    })
                }
                other => Ok(ResolvedContent::Unusable {
                    why: format!(
                        "{}, and there is no bundled copy of '{}' to fall back to. {}",
                        incompatibility(content, other.as_ref().err()),
                        entry.name,
                        // The remedy answers the defect the classifier found: a
                        // file that parses needs a re-declaration, not a
                        // repair.
                        if other.is_err() {
                            format!(
                                "Once it parses, it must also declare `schema_version: \
                                 {SIDECAR_SCHEMA_VERSION}`"
                            )
                        } else {
                            format!(
                                "Declare `schema_version: {SIDECAR_SCHEMA_VERSION}` once the file \
                                 matches this format"
                            )
                        }
                    ),
                }),
            }
        }
    }
}

fn choose_content(
    bundled: &'static BundledSidecar,
    file: Option<&(PathBuf, String)>,
) -> anyhow::Result<(IntegrationFileConfig, Option<String>)> {
    let provider = bundled.provider;
    let Some((path, content)) = file else {
        return Ok((parse_bundled(bundled)?.clone(), None));
    };

    // Byte-identical to what we ship: the same file, not an override. Nothing
    // drifted, so nothing to log and nothing to disclose.
    if content == bundled.yaml {
        return Ok((parse_bundled(bundled)?.clone(), None));
    }

    let incompatibility = match IntegrationFileConfig::from_yaml(content) {
        Ok(config) if config.schema_version == Some(SIDECAR_SCHEMA_VERSION) => {
            tracing::info!(
                "[load_integration_configs] Provider '{provider}' is OVERRIDDEN by '{}' \
                 (schema_version {SIDECAR_SCHEMA_VERSION}); the sidecar bundled at '{}' is not used",
                path.display(),
                bundled.source_path
            );
            return Ok((config, None));
        }
        other => incompatibility(content, other.as_ref().err()),
    };
    Ok((parse_bundled(bundled)?.clone(), Some(incompatibility)))
}

/// Why one file's text is not usable as a sidecar of this build's format.
///
/// A file that DECLARES a generation is disclosed as that generation even when
/// its sections also fail to parse: its remedy (replace it, or re-declare it
/// once it matches this format) is not the remedy for a file no version can be
/// read from (fix its content).
fn incompatibility(content: &str, parse_error: Option<&anyhow::Error>) -> String {
    let mismatch = |v: u32| {
        format!(
            "it declares schema_version {v} but this build's sidecar format is schema_version \
             {SIDECAR_SCHEMA_VERSION}"
        )
    };
    match (declared_schema_version(content), parse_error) {
        (Some(v), None) => mismatch(v),
        (Some(v), Some(e)) if v != SIDECAR_SCHEMA_VERSION => {
            format!(
                "{}, and its sections no longer parse against it: {e:#}",
                mismatch(v)
            )
        }
        (Some(v), Some(e)) => {
            format!("it declares schema_version {v} but does not parse against that format: {e:#}")
        }
        (None, None) => format!(
            "it declares no schema_version, and this build's sidecar format is schema_version \
             {SIDECAR_SCHEMA_VERSION}"
        ),
        (None, Some(e)) => format!(
            "it does not parse against this build's sidecar format, so no schema_version could be \
             established: {e:#}"
        ),
    }
}

/// The `schema_version` a file declares, read WITHOUT its sidecar sections, so
/// a file whose sections no longer parse can still be disclosed as the
/// generation it declares. `None` covers both "declares none" and "not even
/// this much is readable" — the caller's parse error separates them.
fn declared_schema_version(yaml: &str) -> Option<u32> {
    #[derive(serde::Deserialize)]
    struct VersionOnly {
        schema_version: Option<u32>,
    }
    // ALLOW(ok): the unreadable case IS one of the two answers this classifier
    // reports; the caller already carries the error that explains it.
    serde_yaml::from_str::<VersionOnly>(yaml)
        .ok()?
        .schema_version
}

/// One provider's governing content, plus whatever the caller must disclose
/// about how it was chosen.
#[derive(Debug)]
pub struct ProviderContent {
    pub config: IntegrationFileConfig,
    /// Set when an installed sidecar was passed over for the bundled copy, and
    /// why. Dropping this on the consent path would let a user edit an
    /// installed sidecar, watch the flow ignore it, and get no hint that it
    /// did — the startup loader discloses the same fact, but a user
    /// configuring an integration is not reading startup logs.
    pub superseded: Option<String>,
}

/// The sidecar content that governs one provider, whether or not it is switched
/// on — what the in-app consent flow reads to learn the provider's OAuth
/// endpoints and where its credentials belong.
/// One provider's content, resolved against a roster and a directory scan the
/// caller ALREADY has.
///
/// The settings list draws every row from one scan through this; going back to
/// [`provider_content`] per row re-read the directory twice for each of them.
pub fn provider_content_from(
    entry: &crate::roster::ConnectionEntry,
    installed: &InstalledSidecars,
) -> anyhow::Result<ProviderContent> {
    let provider = entry.name.as_str();
    let files = installed.get(provider).map(Vec::as_slice).unwrap_or(&[]);
    anyhow::ensure!(
        files.len() <= 1,
        "Integration '{provider}' has {} installed sidecars — delete all but one, there is no rule \
         that picks between them",
        files.len()
    );
    match choose_content_for(entry, files.first())? {
        ResolvedContent::Usable { config, superseded } => Ok(ProviderContent {
            config: *config,
            superseded,
        }),
        ResolvedContent::Unusable { why } => Err(anyhow::anyhow!(
            "the file introducing connection '{provider}' cannot be used: {why}"
        )),
    }
}

pub fn provider_content(dir: &Path, provider: &str) -> anyhow::Result<ProviderContent> {
    let roster = crate::roster::ConnectionRoster::scan(dir)?;
    let entry = roster.get(provider).ok_or_else(|| {
        anyhow::anyhow!(
            "no connection named '{provider}' — this build ships none, and no usable file in \
             '{}' introduces one",
            dir.display()
        )
    })?;
    let installed = scan_installed_sidecars(dir)?;
    let files = installed.get(provider).map(Vec::as_slice).unwrap_or(&[]);
    anyhow::ensure!(
        files.len() <= 1,
        "Integration '{provider}' has {} installed sidecars — delete all but one, there is no rule \
         that picks between them",
        files.len()
    );
    match choose_content_for(entry, files.first())? {
        ResolvedContent::Usable { config, superseded } => Ok(ProviderContent {
            config: *config,
            superseded,
        }),
        // An introduced connection whose file will not read has no content at
        // all. Loud here rather than a derived-name row, because this is what
        // the settings surface and the consent flow both ask.
        ResolvedContent::Unusable { why } => Err(anyhow::anyhow!(
            "the file introducing connection '{provider}' cannot be used: {why}"
        )),
    }
}

pub fn load_integration_configs(
    dir: &Path,
    store: &IntegrationConfigStore,
    root: &CredentialRoot,
) -> anyhow::Result<LoadedIntegrations> {
    let installed = scan_installed_sidecars(dir)?;
    let mut configs = Vec::new();
    let mut superseded = Vec::new();
    let mut ignored = Vec::new();
    let mut inert: Vec<InertIntegration> = Vec::new();

    for entry in store.roster().entries() {
        let provider = entry.name.as_str();
        let files = installed.get(provider).map(Vec::as_slice).unwrap_or(&[]);
        // Two files for a provider that RUNS disagree about what is running,
        // and there is no rule that picks between them. Two for a provider that
        // cannot run are handled below, where they are merely ignored.
        if files.len() > 1 {
            anyhow::bail!(
                "Integration '{provider}' has {} installed sidecars ({}) — delete all but one, \
                 there is no rule that picks between them",
                files.len(),
                files
                    .iter()
                    .map(|(p, _)| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let file = files.first();

        if !store.get(provider)?.enabled {
            if let Some((path, _)) = file {
                ignored.push(IgnoredSidecar {
                    provider: provider.to_string(),
                    installed_path: path.clone(),
                    reason: IgnoredReason::NotEnabled {
                        state_path: store.state_path(provider)?,
                        remedy: enable_remedy(dir, provider),
                        enabling_state_file: enabling_state_file(),
                    },
                });
            }
            continue;
        }

        // An introduced connection's secret namespace, checked on the FILE
        // TEXT before anything is built that could resolve a variable.
        if entry.is_introduced()
            && let Some((path, content)) = file
            && let Err(why) = crate::roster::check_secret_namespace(&entry.name, content)
        {
            ignored.push(IgnoredSidecar {
                provider: provider.to_string(),
                installed_path: path.clone(),
                reason: IgnoredReason::Unusable { why },
            });
            continue;
        }

        let (config, incompatibility) = match choose_content_for(entry, file)? {
            ResolvedContent::Usable { config, superseded } => (*config, superseded),
            ResolvedContent::Unusable { why } => {
                let (path, _) = file.expect("only an installed file can be unusable");
                ignored.push(IgnoredSidecar {
                    provider: provider.to_string(),
                    installed_path: path.clone(),
                    reason: IgnoredReason::Unusable { why },
                });
                continue;
            }
        };

        // Where a provider's secrets may live is decided HERE, at load, before
        // anything is built that could open one. A sidecar naming a location
        // outside the active profile fails the whole load: booting past it
        // would let this instance authenticate as whoever owns that file.
        if let Some(oauth2) = config.oauth2() {
            oauth2.confine(root).with_context(|| {
                format!(
                    "Integration '{provider}' declares a credential outside this profile's \
                     config directory ('{}')",
                    root.path().display()
                )
            })?;

            // CONFIGURATION is a gate, not a label. Enabled says the user wants
            // this integration; only a completed consent flow says this profile
            // may act on the account. Held back here rather than at connect
            // time so no transport exists to reach the network with ambient
            // credentials, and so the registry never reports it Connected.
            if store.get(provider)?.configuration == Configuration::Unconfigured {
                inert.push(InertIntegration {
                    provider: provider.to_string(),
                    state_path: store.state_path(provider)?,
                    reason: format!(
                        "'{provider}' authenticates with OAuth2 and this profile has not \
                         completed its consent flow, so it is switched on but inert: nothing was \
                         connected and nothing was synced."
                    ),
                    remedy: CONFIGURE_REMEDY.to_string(),
                });
                continue;
            }
        }

        if let Some(incompatibility) = incompatibility {
            let (path, _) = file.expect("only an installed file can be incompatible");
            let crate::roster::ConnectionSource::Bundled(bundled) = &entry.source else {
                unreachable!(
                    "an introduced connection resolves to Usable or Unusable; only a BUNDLED one \
                     can supersede an installed file"
                )
            };
            superseded.push(SupersededSidecar {
                provider: provider.to_string(),
                installed_path: path.clone(),
                bundled_source: bundled.source_path,
                incompatibility,
            });
        }
        configs.push((provider.to_string(), config));
    }

    // Files the roster could not turn into a connection at all — an unusable
    // name, or two files claiming one name. A file that DID name a connection
    // is handled above, on the enablement axis.
    for rejected in store.roster().rejected() {
        let provider = rejected
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("<unnamed>")
            .to_string();
        ignored.push(IgnoredSidecar {
            provider,
            installed_path: rejected.path.clone(),
            reason: IgnoredReason::Unusable {
                why: rejected.reason.clone(),
            },
        });
    }

    // A state file for a name this build does not ship is read by nothing. It
    // is the shape a typo takes, so it is disclosed rather than left inert.
    for path in orphan_state_files(dir, store.roster())? {
        let provider = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".state.toml"))
            .expect("orphan_state_files only yields '<provider>.state.toml' paths")
            .to_string();
        ignored.push(IgnoredSidecar {
            provider,
            installed_path: path,
            reason: IgnoredReason::NotBundled,
        });
    }
    // The bundled arm above walks a fixed list, but the unbundled one walks a
    // map, so sort to keep a boot's disclosures in a stable order.
    ignored.sort_by(|a, b| a.installed_path.cmp(&b.installed_path));

    Ok(LoadedIntegrations {
        configs,
        superseded,
        ignored,
        inert,
    })
}

/// The one affordance that runs a provider's consent flow. Named by every
/// inert-integration disclosure so the remedy is a place in the app rather
/// than a file the user has to hand-write.
pub const CONFIGURE_REMEDY: &str = "Settings → Integrations → Configure…, which runs the provider's consent flow and records \
     the credentials for this profile";

/// The exact command that writes `provider`'s state file INTO `dir`.
///
/// The directory is always named, even when it is the default one: this crate
/// cannot tell a default from an override (the default is composed from the
/// config dir, which lives a layer up), and a remedy that quietly writes
/// somewhere other than the path the same disclosure names is worse than no
/// remedy — it looks like it worked.
fn enable_remedy(dir: &Path, provider: &str) -> String {
    format!(
        "HOLON_MCP_INTEGRATIONS_DIR='{}' {ENABLE_COMMAND} {provider}",
        dir.display()
    )
}

/// The installed `*.yaml`/`*.yml` files in `dir`, grouped by file stem, with
/// their content. A missing directory yields nothing. Grouping rather than
/// overwriting keeps the "two files, one provider" case visible to the caller,
/// which is the only place that knows whether it matters.
pub fn scan_installed_sidecars(dir: &Path) -> anyhow::Result<InstalledSidecars> {
    Ok(scan_installed_sidecars_reporting(dir)?.0)
}

/// Installed sidecars grouped by file stem, with each file's content.
pub type InstalledSidecars = HashMap<String, Vec<(PathBuf, String)>>;

/// The scan, plus the files it refused to read.
///
/// A refused file is NOT in the map — every consumer sees the same thing the
/// loader does, namely that it is not there — and is returned separately so
/// exactly one place discloses it.
pub fn scan_installed_sidecars_reporting(
    dir: &Path,
) -> anyhow::Result<(InstalledSidecars, Vec<crate::roster::RejectedFile>)> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(
                "[load_integration_configs] Integrations directory '{}' does not exist — no \
                 installed sidecars",
                dir.display()
            );
            return Ok((HashMap::new(), Vec::new()));
        }
        Err(e) => {
            return Err(anyhow::Error::new(e).context(format!(
                "Failed to read integrations directory '{}'",
                dir.display()
            )));
        }
    };

    let mut installed: InstalledSidecars = HashMap::new();
    let mut rejected: Vec<crate::roster::RejectedFile> = Vec::new();
    for entry in entries {
        let entry = entry
            .with_context(|| format!("Failed to read directory entry in '{}'", dir.display()))?;
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str());
        if ext != Some("yaml") && ext != Some("yml") {
            continue;
        }

        // A SYMLINK is not followed. A link points somewhere the text does
        // not say, so following one would let a file outside this directory
        // decide what a connection calls and which secrets it may name, while
        // the directory listing shows an ordinary entry. The same refusal
        // `CredentialRoot::confine` makes for a credential path, for the same
        // reason.
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                rejected.push(crate::roster::RejectedFile {
                    path: path.clone(),
                    reason: "it is a symbolic link, and a sidecar is read only from a regular \
                             file in this directory — a link would let a file elsewhere decide \
                             what this connection calls and which secrets it may name. Replace \
                             the link with the file itself."
                        .to_string(),
                });
                continue;
            }
            Ok(meta) if !meta.file_type().is_file() => {
                rejected.push(crate::roster::RejectedFile {
                    path: path.clone(),
                    reason: "it is not a regular file".to_string(),
                });
                continue;
            }
            Ok(_) => {}
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "Failed to stat integration config '{}'",
                    path.display()
                )));
            }
        }

        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .with_context(|| {
                format!(
                    "Integration config '{}' has a non-UTF-8 file name",
                    path.display()
                )
            })?
            .to_string();

        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read integration config '{}'", path.display()))?;

        installed.entry(name).or_default().push((path, content));
    }
    for files in installed.values_mut() {
        files.sort_by(|a, b| a.0.cmp(&b.0));
    }
    rejected.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((installed, rejected))
}

/// The `*.state.toml` files in `dir` whose provider this build does not ship.
/// The store only ever looks up the providers it knows, so these are invisible
/// to it — this scan is what makes them findable.
fn orphan_state_files(
    dir: &Path,
    roster: &crate::roster::ConnectionRoster,
) -> anyhow::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(anyhow::Error::new(e).context(format!(
                "Failed to read integrations directory '{}'",
                dir.display()
            )));
        }
    };

    let mut orphans = Vec::new();
    for entry in entries {
        let entry = entry
            .with_context(|| format!("Failed to read directory entry in '{}'", dir.display()))?;
        let path = entry.path();
        let Some(provider) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".state.toml"))
        else {
            continue;
        };
        // Orphan means NO connection of that name — the bundle is no longer
        // the whole answer, so a state file beside the file that introduces
        // its connection is not an orphan.
        if roster.get(provider).is_none() {
            orphans.push(path);
        }
    }
    orphans.sort();
    Ok(orphans)
}

/// The content of `bundled`, parsed once per process.
fn parse_bundled(
    bundled: &'static BundledSidecar,
) -> anyhow::Result<&'static IntegrationFileConfig> {
    match bundled.parsed.get_or_init(|| read_bundled(bundled)) {
        Ok(config) => Ok(config),
        // The stored error cannot be cloned; the text is constant, so a second
        // read gives the same one.
        Err(_) => Err(read_bundled(bundled).expect_err("a constant text fails on every read")),
    }
}

fn read_bundled(bundled: &BundledSidecar) -> anyhow::Result<IntegrationFileConfig> {
    let config = IntegrationFileConfig::from_yaml(bundled.yaml)
        .with_context(|| format!("Bundled sidecar '{}' does not parse", bundled.source_path))?;
    refuse_machine_specific_command(&config, bundled.source_path)?;
    Ok(config)
}

/// Is `command` an absolute filesystem path — a location that exists on the
/// machine that wrote it and nowhere else?
///
/// Judged from the STRING, not from `Path::is_absolute`, which answers for the
/// host running the check: a `/Users/…` command compiled into a build shipped
/// to Windows would read as relative there, and the refusal must not depend on
/// who is compiling.
fn is_absolute_path(command: &str) -> bool {
    if command.starts_with('/') {
        return true;
    }
    let bytes = command.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// Does `value` name somebody's home directory?
///
/// The narrow true subset of "absolute": `/usr/share/dict/words` is the same
/// file on every machine, but anything under a home root is one person's by
/// construction. Only the latter is refused, so the gate stays the width of the
/// defect.
fn is_home_directory_literal(value: &str) -> bool {
    let lowered = value.to_ascii_lowercase();
    if lowered.starts_with("/users/") || lowered.starts_with("/home/") {
        return true;
    }
    // `C:\Users\…` — the drive letter varies, the shape does not.
    let bytes = lowered.as_bytes();
    bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
        && lowered[2..]
            .trim_start_matches(['\\', '/'])
            .starts_with("users")
}

/// A BUNDLED sidecar may not name one machine — not as its child-process
/// command, and not as a home directory in the env it hands that process.
///
/// A bundled sidecar is compiled into the binary and ships to every user, so a
/// path that resolves on the author's machine makes the integration inert
/// everywhere else — it spawns ENOENT, the provider registers as unavailable,
/// and the pages that read it render errors that name none of this (bugfunnel
/// `2026-08-31-bundled-sidecar-hardcodes-developer-local-binary-path`).
///
/// Three portable command forms remain: a bare program name resolved through
/// `PATH`, a path relative to the working directory, and a `${VAR}` the
/// environment supplies. For env VALUES only home directories are refused —
/// `/usr/share/…` is the same file everywhere, so a blanket absolute-path
/// refusal there would be wider than the defect.
///
/// An INSTALLED sidecar under `~/.config/holon/integrations/` is deliberately
/// NOT checked — it describes one machine on purpose, and its author is the
/// person whose machine it is.
fn refuse_machine_specific_command(
    config: &IntegrationFileConfig,
    source_path: &str,
) -> anyhow::Result<()> {
    let Some(child_process) = config
        .transport
        .as_ref()
        .and_then(|t| t.child_process.as_ref())
    else {
        return Ok(());
    };
    // `${VAR}` is expanded from the environment later, so a reference that
    // happens to start with a slash-prefixed variable is still the
    // environment's answer, not the repository's. The same holds for env
    // values, which `into_mcp_config_with` expands the same way.
    // Sorted, because `env` is a HashMap and a sidecar with two bad values
    // would otherwise name a different one on each run.
    let mut env: Vec<_> = child_process.env.iter().collect();
    env.sort();
    for (key, value) in env {
        if !value.contains("${") && is_home_directory_literal(value) {
            anyhow::bail!(
                "Bundled sidecar '{source_path}' sets env '{key}' to the home-directory literal \
                 '{value}'. That directory belongs to one person, so the value is wrong on every \
                 other machine the build reaches. Use ${{HOME}} (or another ${{VAR}} the \
                 environment supplies) instead."
            )
        }
    }
    if child_process.command.contains("${") || !is_absolute_path(&child_process.command) {
        return Ok(());
    }
    anyhow::bail!(
        "Bundled sidecar '{source_path}' names an absolute command path \
         '{}'. A bundled sidecar ships to every user, so a path that resolves on one machine \
         leaves the integration inert on all the others. Use a bare program name (resolved \
         through PATH), a relative path, or a ${{VAR}} the environment supplies.",
        child_process.command
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_child_process_config() {
        let yaml = r#"
transport:
  child_process:
    command: npx
    args: ["-y", "@anthropic/claude-code-history-mcp"]
    env:
      CLAUDE_DATA_DIR: "/Users/martin/.claude"

entities:
  session:
    sync:
      list_resource: "claude-history://projects/{project_id}/sessions"
      uri_params:
        project_id: "-Users-martin-Workspaces-pkm-holon"

tools: {}
"#;
        let config = IntegrationFileConfig::from_yaml(yaml).unwrap();

        let transport = config.transport.as_ref().unwrap();
        let cp = transport.child_process.as_ref().unwrap();
        assert_eq!(cp.command, "npx");
        assert_eq!(cp.args, &["-y", "@anthropic/claude-code-history-mcp"]);
        assert_eq!(cp.env["CLAUDE_DATA_DIR"], "/Users/martin/.claude");
        assert!(transport.http.is_none());

        assert!(config.auth.is_none());
        assert_eq!(config.sidecar().entities.len(), 1);
        assert!(config.sidecar().entities.contains_key("session"));

        let sync = config.sidecar().entities["session"].sync.as_ref().unwrap();
        assert_eq!(
            sync.list_resource.as_deref(),
            Some("claude-history://projects/{project_id}/sessions")
        );
    }

    #[test]
    fn parse_http_config_with_static_token() {
        let yaml = r#"
transport:
  http:
    uri: "https://api.example.com/mcp"

auth:
  static_token: "${TEST_API_KEY}"

entities:
  task:
    short_name: task
    id_column: id
    sync:
      list_tool: get-tasks
      extract_path: tasks

tools:
  complete-task:
    entity: task
    effect: idempotent
    affected_fields: [completed]
"#;
        let config = IntegrationFileConfig::from_yaml(yaml).unwrap();

        let transport = config.transport.as_ref().unwrap();
        let http = transport.http.as_ref().unwrap();
        assert_eq!(http.uri, "https://api.example.com/mcp");
        assert!(transport.child_process.is_none());

        let auth = config.auth.as_ref().unwrap();
        assert_eq!(
            auth.static_token.as_ref().map(|t| t.var()),
            Some("TEST_API_KEY")
        );
        assert!(!auth.oauth);

        assert!(config.sidecar().tools.contains_key("complete-task"));
    }

    #[test]
    fn parse_http_config_with_oauth() {
        let yaml = r#"
transport:
  http:
    uri: "https://api.example.com/mcp"

auth:
  oauth: true
"#;
        let config = IntegrationFileConfig::from_yaml(yaml).unwrap();

        let auth = config.auth.as_ref().unwrap();
        assert!(auth.oauth);
        assert!(auth.static_token.is_none());
    }

    #[test]
    fn into_mcp_config_child_process() {
        let yaml = r#"
transport:
  child_process:
    command: node
    args: ["server.js"]
    env:
      PORT: "3000"

entities:
  item:
    short_name: item
    id_column: id
"#;
        let config = IntegrationFileConfig::from_yaml(yaml).unwrap();
        let mcp_config = config
            .into_mcp_config(
                "test-provider".into(),
                &CredentialRoot::new("/tmp/holon-test-config"),
            )
            .unwrap();

        assert_eq!(mcp_config.provider_name, "test-provider");
        match &mcp_config.transport {
            McpTransport::ChildProcess { command, args, env } => {
                assert_eq!(command, "node");
                assert_eq!(args, &["server.js"]);
                assert_eq!(env["PORT"], "3000");
            }
            other => panic!("expected ChildProcess, got {other:?}"),
        }
        match &mcp_config.auth_mode {
            AuthMode::None => {}
            other => panic!("expected None, got {other:?}"),
        }
    }

    #[test]
    fn into_mcp_config_http_with_token() {
        let yaml = r#"
transport:
  http:
    uri: "https://example.com/mcp"
auth:
  static_token: "${MY_KEY}"
entities: {}
"#;
        let config = IntegrationFileConfig::from_yaml(yaml).unwrap();
        let mcp_config = config
            .into_mcp_config_with(
                "http-provider".into(),
                &|name| (name == "MY_KEY").then(|| "my-key".to_string()),
                &CredentialRoot::new("/tmp/holon-test-config"),
            )
            .unwrap();

        match &mcp_config.transport {
            McpTransport::Http { uri } => assert_eq!(uri, "https://example.com/mcp"),
            other => panic!("expected Http, got {other:?}"),
        }
        match &mcp_config.auth_mode {
            AuthMode::StaticToken(token) => assert_eq!(token, "my-key"),
            other => panic!("expected StaticToken, got {other:?}"),
        }
    }

    #[test]
    fn load_configs_ignores_an_unbundled_yaml_and_skips_non_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("test-provider.yaml");
        std::fs::write(
            &installed,
            r#"
transport:
  child_process:
    command: echo
    args: ["hello"]
entities: {}
"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("readme.txt"), "ignore me").unwrap();

        let store = IntegrationConfigStore::load(dir.path()).unwrap();
        let loaded =
            load_integration_configs(dir.path(), &store, &CredentialRoot::new(dir.path())).unwrap();
        assert!(loaded.configs.is_empty());
        assert_eq!(loaded.ignored.len(), 1, "the .txt is not a sidecar at all");
        assert_eq!(loaded.ignored[0].installed_path, installed);
        // The file NAMES a connection now (presence is a union), so the
        // disclosure says what is wrong with the file rather than "no such
        // provider" — here, that it declares no `schema_version`.
        let reason = format!("{:?}", loaded.ignored[0].reason);
        assert!(
            reason.contains("schema_version"),
            "the disclosure must name what to fix in the file; got: {reason}"
        );
    }

    #[test]
    fn load_configs_malformed_unbundled_yaml_is_ignored_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let bad_path = dir.path().join("bad.yaml");
        std::fs::write(&bad_path, "not: [valid: yaml: config").unwrap();

        let store = IntegrationConfigStore::load(dir.path()).unwrap();
        let loaded = load_integration_configs(dir.path(), &store, &CredentialRoot::new(dir.path()))
            .expect("a file that can enable nothing cannot break the boot either");
        assert!(loaded.configs.is_empty());
        assert_eq!(loaded.ignored[0].installed_path, bad_path);
    }

    #[test]
    fn load_configs_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let store = IntegrationConfigStore::load(dir.path()).unwrap();
        let loaded = load_integration_configs(
            Path::new("/nonexistent/path"),
            &store,
            &CredentialRoot::new("/nonexistent/path"),
        )
        .unwrap();
        assert!(loaded.configs.is_empty());
        assert!(loaded.ignored.is_empty());
    }

    #[test]
    fn two_installed_files_for_one_provider_fail_loud() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gcal.yaml"), "entities: {}\n").unwrap();
        std::fs::write(dir.path().join("gcal.yml"), "entities: {}\n").unwrap();

        let store = IntegrationConfigStore::load(dir.path()).unwrap();
        let err = load_integration_configs(dir.path(), &store, &CredentialRoot::new(dir.path()))
            .expect_err("two files claiming one provider has no winner");
        assert!(format!("{err:#}").contains("installed sidecars"));
    }

    #[test]
    fn minimal_config_with_defaults() {
        let yaml = r#"
transport:
  child_process:
    command: my-server
"#;
        let config = IntegrationFileConfig::from_yaml(yaml).unwrap();
        assert!(config.auth.is_none());
        assert!(config.sidecar().entities.is_empty());
        assert!(config.sidecar().tools.is_empty());
    }

    #[test]
    fn static_token_env_var_is_expanded() {
        // SAFETY: unique var name avoids clashing with other tests/process
        // state.
        unsafe { std::env::set_var("HOLON_TEST_TODOIST_TOKEN", "secret-123") };
        let yaml = r#"
transport:
  http:
    uri: "https://${HOLON_TEST_TODOIST_HOST}/mcp"
auth:
  static_token: "${HOLON_TEST_TODOIST_TOKEN}"
entities: {}
"#;
        unsafe { std::env::set_var("HOLON_TEST_TODOIST_HOST", "ai.todoist.net") };
        let config = IntegrationFileConfig::from_yaml(yaml).unwrap();
        let mcp_config = config
            .into_mcp_config(
                "todoist".into(),
                &CredentialRoot::new("/tmp/holon-test-config"),
            )
            .unwrap();

        match &mcp_config.transport {
            McpTransport::Http { uri } => assert_eq!(uri, "https://ai.todoist.net/mcp"),
            other => panic!("expected Http, got {other:?}"),
        }
        match &mcp_config.auth_mode {
            AuthMode::StaticToken(token) => assert_eq!(token, "secret-123"),
            other => panic!("expected StaticToken, got {other:?}"),
        }
        unsafe { std::env::remove_var("HOLON_TEST_TODOIST_TOKEN") };
        unsafe { std::env::remove_var("HOLON_TEST_TODOIST_HOST") };
    }

    #[test]
    fn missing_env_var_fails_loud() {
        let yaml = r#"
transport:
  http:
    uri: "https://example.com/mcp"
auth:
  static_token: "${HOLON_TEST_DEFINITELY_UNSET_VAR}"
entities: {}
"#;
        let config = IntegrationFileConfig::from_yaml(yaml).unwrap();
        let err = match config
            .into_mcp_config("p".into(), &CredentialRoot::new("/tmp/holon-test-config"))
        {
            Ok(_) => panic!("expected error for unset env var"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("HOLON_TEST_DEFINITELY_UNSET_VAR"),
            "error should name the missing var: {err}"
        );
        let unresolved = err
            .downcast_ref::<UnresolvedVar>()
            .expect("unset var must surface as the typed UnresolvedVar error");
        assert_eq!(unresolved.var, "HOLON_TEST_DEFINITELY_UNSET_VAR");
    }

    #[test]
    fn invalid_config_is_not_unresolved_var() {
        let yaml = r#"
transport: {}
entities: {}
"#;
        let config = IntegrationFileConfig::from_yaml(yaml).unwrap();
        let err = config
            .into_mcp_config("p".into(), &CredentialRoot::new("/tmp/holon-test-config"))
            .expect_err("missing transport must be a hard error");
        assert!(
            err.downcast_ref::<UnresolvedVar>().is_none(),
            "structural config errors must not masquerade as missing secrets: {err}"
        );
    }

    #[test]
    fn no_env_refs_pass_through_unchanged() {
        let redactor = Redactor::new();
        assert_eq!(
            expand_vars("plain-token", &env_var_lookup, &redactor).unwrap(),
            "plain-token"
        );
        // bare $ (no braces) is left untouched
        assert_eq!(
            expand_vars("$HOME/x", &env_var_lookup, &redactor).unwrap(),
            "$HOME/x"
        );
    }

    #[test]
    fn layered_lookup_resolves_from_settings() {
        // Env-less lookup that mimics the frontend's settings layer.
        let lookup = |name: &str| -> Option<String> {
            (name == "TODOIST_API_KEY").then(|| "from-settings".to_string())
        };
        let yaml = r#"
transport:
  http:
    uri: "https://ai.todoist.net/mcp"
auth:
  static_token: "${TODOIST_API_KEY}"
entities: {}
"#;
        let config = IntegrationFileConfig::from_yaml(yaml).unwrap();
        let mcp_config = config
            .into_mcp_config_with(
                "todoist".into(),
                &lookup,
                &CredentialRoot::new("/tmp/holon-test-config"),
            )
            .unwrap();
        match &mcp_config.auth_mode {
            AuthMode::StaticToken(t) => assert_eq!(t, "from-settings"),
            other => panic!("expected StaticToken, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod presentation_fields {
    use super::*;

    const MINIMAL_TRANSPORT: &str = "\ntransport:\n  http:\n    uri: https://example.invalid/mcp\n";

    fn parse(extra: &str) -> anyhow::Result<IntegrationFileConfig> {
        IntegrationFileConfig::from_yaml(&format!("{extra}{MINIMAL_TRANSPORT}"))
    }

    #[test]
    fn all_three_presentation_fields_are_optional() {
        let config = parse("").expect("a sidecar may state none of them");
        assert_eq!(config.display_name, None);
        assert_eq!(config.icon, None);
        assert_eq!(config.default_view, None);
    }

    #[test]
    fn a_sidecar_states_its_own_name_glyph_and_view() {
        let config = parse(
            "display_name: \"Claude History\"\nicon: robot\ndefault_view: claude-history-view\n",
        )
        .expect("all three parse");
        assert_eq!(config.display_name.as_deref(), Some("Claude History"));
        assert_eq!(config.icon.as_ref().map(|i| i.as_str()), Some("robot"));
        assert_eq!(config.default_view.as_deref(), Some("claude-history-view"));
    }

    /// A glyph name nobody draws would render as a bullet with no reader to
    /// notice, so it is refused where it enters instead.
    #[test]
    fn an_icon_the_renderer_cannot_draw_is_refused_at_parse() {
        let err = parse("icon: plug\n").expect_err("an unknown glyph name must not parse");
        let msg = err.to_string();
        assert!(
            msg.contains("plug"),
            "the refusal must name the bad glyph: {msg}"
        );
        assert!(
            msg.contains("ICON_NAMES"),
            "the refusal must say where the valid names are: {msg}"
        );
    }

    /// The bundled acceptance case, read the way the app reads it.
    #[test]
    fn the_bundled_claude_history_sidecar_carries_the_presentation_triple() {
        let bundled = crate::bundled_sidecars::bundled_sidecar("claude-history")
            .expect("claude-history is bundled");
        let config =
            IntegrationFileConfig::from_yaml(bundled.yaml).expect("the bundled sidecar parses");
        assert_eq!(config.display_name.as_deref(), Some("Claude History"));
        assert_eq!(config.icon.as_ref().map(|i| i.as_str()), Some("robot"));
        assert_eq!(config.default_view.as_deref(), Some("claude-history-view"));
    }

    /// D53.c: every bundled sidecar states all three, so every Integrations
    /// row wears a glyph, reads as a name, and opens a page. The fields stay
    /// optional for a user's own sidecar —
    /// `all_three_presentation_fields_are_optional` covers that path.
    #[test]
    fn every_bundled_sidecar_carries_the_presentation_triple() {
        for bundled in crate::bundled_sidecars::BUNDLED_SIDECARS {
            let config = IntegrationFileConfig::from_yaml(bundled.yaml)
                .unwrap_or_else(|e| panic!("{} parses: {e}", bundled.source_path));
            assert!(
                config.display_name.is_some()
                    && config.icon.is_some()
                    && config.default_view.is_some(),
                "{} must state display_name, icon and default_view — got {:?}/{:?}/{:?}",
                bundled.source_path,
                config.display_name,
                config.icon,
                config.default_view,
            );
        }
    }
}

#[cfg(test)]
mod bundled_command_portability {
    use super::*;

    /// The gate the bugfunnel entry asks for: every sidecar this build ships
    /// must be spawnable on a machine that is not the author's.
    #[test]
    fn every_bundled_sidecar_names_a_portable_command() {
        for bundled in crate::bundled_sidecars::BUNDLED_SIDECARS {
            parse_bundled(bundled)
                .unwrap_or_else(|e| panic!("bundled sidecar '{}': {e:#}", bundled.provider));
        }
    }

    /// Every shipped entry is tried, so there is nothing to draw.
    #[test]
    fn a_bundled_sidecar_is_parsed_once() {
        for bundled in crate::bundled_sidecars::BUNDLED_SIDECARS {
            let first = parse_bundled(bundled).expect("a shipped sidecar parses");
            let second = parse_bundled(bundled).expect("a shipped sidecar parses");
            assert!(
                std::ptr::eq(first, second),
                "'{}' was parsed again",
                bundled.provider
            );
        }
    }

    /// The same message on every read: an entry that failed once must not read
    /// as usable later. An example, because no shipped text is broken.
    #[test]
    fn a_bundled_sidecar_that_does_not_parse_is_refused_on_every_read() {
        let bundled: &'static BundledSidecar = Box::leak(Box::new(BundledSidecar {
            provider: "example",
            source_path: "assets/integrations/example.yaml",
            yaml: "schema_version: 2\nholon: [",
            parsed: std::sync::OnceLock::new(),
        }));
        let entry = crate::roster::ConnectionEntry {
            name: crate::provider_name::ProviderName::parse("example").expect("a provider name"),
            source: crate::roster::ConnectionSource::Bundled(bundled),
        };
        let parse_error = IntegrationFileConfig::from_yaml(bundled.yaml)
            .expect_err("the text is broken")
            .to_string();
        for read in 1..=3 {
            let refusal = format!(
                "{:#}",
                provider_content_from(&entry, &InstalledSidecars::new())
                    .expect_err("a broken entry has no content")
            );
            assert!(
                refusal.contains("'assets/integrations/example.yaml' does not parse")
                    && refusal.contains(&parse_error),
                "read {read}: {refusal}"
            );
        }
    }

    /// The shape that shipped: an absolute path into one developer's `target/`
    /// directory. Refused with a message naming the path and the three forms
    /// that would have worked.
    #[test]
    fn an_absolute_command_in_a_bundled_sidecar_is_refused_by_name() {
        let config = IntegrationFileConfig::from_yaml(
            "transport:\n  child_process:\n    command: \
             /Users/someone/Workspaces/ai/claude-code-history-mcp/target/debug/claude-code-history-mcp\n",
        )
        .expect("the yaml itself is well-formed");

        let err = refuse_machine_specific_command(&config, "assets/integrations/example.yaml")
            .expect_err("an absolute command must not survive the bundled boundary")
            .to_string();

        assert!(
            err.contains("target/debug"),
            "the refusal must quote the path: {err}"
        );
        assert!(
            err.contains("PATH"),
            "the refusal must name the remedy: {err}"
        );
    }

    #[test]
    fn the_three_portable_forms_are_accepted() {
        for command in [
            "claude-code-history-mcp",
            "npx",
            "./bin/connector",
            "${CLAUDE_HISTORY_MCP}",
            "${MCP_BIN_DIR}/connector",
        ] {
            let config = IntegrationFileConfig::from_yaml(&format!(
                "transport:\n  child_process:\n    command: \"{command}\"\n"
            ))
            .expect("well-formed yaml");
            refuse_machine_specific_command(&config, "assets/integrations/example.yaml")
                .unwrap_or_else(|e| panic!("{command:?} is portable and must be accepted: {e:#}"));
        }
    }

    /// A Windows drive-letter path is machine-specific too, and the refusal
    /// must not depend on which platform compiled the check.
    #[test]
    fn a_windows_drive_path_is_machine_specific_on_every_host() {
        assert!(is_absolute_path("C:\\Users\\someone\\connector.exe"));
        assert!(is_absolute_path("/opt/connector"));
        assert!(!is_absolute_path("connector"));
        assert!(!is_absolute_path("./connector"));
    }

    /// The line `claude-history.yaml` shipped beside the bad command:
    /// `CLAUDE_DATA_DIR: /Users/martin/.claude`. Reconstructed here rather than
    /// left in the yaml, so the gate keeps describing the defect after the
    /// asset is fixed.
    #[test]
    fn a_home_directory_env_value_in_a_bundled_sidecar_is_refused_by_name() {
        let config = IntegrationFileConfig::from_yaml(
            "transport:\n  child_process:\n    command: claude-code-history-mcp\n    env:\n      \
             CLAUDE_DATA_DIR: \"/Users/martin/.claude\"\n",
        )
        .expect("the yaml itself is well-formed");

        let err = refuse_machine_specific_command(&config, "assets/integrations/example.yaml")
            .expect_err("a home-directory env value must not survive the bundled boundary")
            .to_string();

        assert!(
            err.contains("CLAUDE_DATA_DIR"),
            "the refusal must name the variable: {err}"
        );
        assert!(
            err.contains("/Users/martin/.claude"),
            "the refusal must quote the value: {err}"
        );
        assert!(
            err.contains("${HOME}"),
            "the refusal must name the required form: {err}"
        );
    }

    /// An absolute env value that is NOT under a home directory stays legal —
    /// a system path is the same on every machine, and refusing it would be a
    /// gate wider than the defect.
    #[test]
    fn a_system_absolute_env_value_is_left_alone() {
        for value in ["/usr/share/dict/words", "/etc/ssl/certs", "${HOME}/.claude"] {
            let config = IntegrationFileConfig::from_yaml(&format!(
                "transport:\n  child_process:\n    command: connector\n    env:\n      DATA: \"{value}\"\n"
            ))
            .expect("well-formed yaml");
            refuse_machine_specific_command(&config, "assets/integrations/example.yaml")
                .unwrap_or_else(|e| panic!("{value:?} is not machine-specific: {e:#}"));
        }
    }

    /// A transport with no child process has no command to judge.
    #[test]
    fn an_http_only_sidecar_passes_without_a_command() {
        let config = IntegrationFileConfig::from_yaml(
            "transport:\n  http:\n    uri: https://example.invalid/mcp\n",
        )
        .expect("well-formed yaml");
        refuse_machine_specific_command(&config, "assets/integrations/example.yaml")
            .expect("no child_process means nothing to refuse");
    }
}
