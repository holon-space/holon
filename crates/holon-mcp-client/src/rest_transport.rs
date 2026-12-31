//! Direct HTTP-API transport (`transport: rest`), a second transport behind the
//! same [`McpCallSurface`] seam the MCP transports use.
//!
//! Where the `http`/`child_process` transports reach a *server that speaks
//! MCP*, the `rest` transport reaches a plain HTTP/JSON API directly, using a
//! UTCP-manual-style description in the sidecar (base URL + per-tool endpoint
//! specs). A [`RestCallSurface`] makes that API look like an MCP call surface:
//! it translates `call_tool(name, args)` into an HTTP request per the manual
//! and packages the JSON response as a `CallToolResult`. Everything downstream
//! — the [`SyncStrategy`](crate::mcp_sync_strategy) fetch path, record
//! extraction, schema mapping, cache writing — is unchanged. One connector
//! engine, plural transports.
//!
//! Reads and writes: `GET`, `POST`, `PUT`, `PATCH` and `DELETE`, with an
//! optional JSON request-body template and an optional response-version path
//! for an optimistic-concurrency API. All three are declared in the sidecar, so
//! a provider gains a write leg without engine work. The method is parsed into
//! [`HttpMethod`] at startup, so an unknown one is refused where the YAML is
//! read rather than at the first call.
//!
//! Secrets are never inlined: `base_url` and the optional auth header value are
//! `${VAR}`-expanded from the environment at startup (see
//! [`crate::integration_config`]), so the YAML references env/keychain names
//! only.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use holon_rows::RowMapper;
use rmcp::model::CallToolRequestParam;
use rmcp::model::CallToolResult;
use rmcp::model::Content;
use rmcp::model::ErrorData;
use rmcp::model::ReadResourceRequestParam;
use rmcp::model::ReadResourceResult;
use rmcp::service::ServiceError;
use serde::Deserialize;
use serde::Serialize;
use tracing::warn;

use crate::mcp_call_surface::DeclaredCall;
use crate::mcp_call_surface::McpCallSurface;
use crate::redaction::Redactor;
use crate::rest_oauth2::OAuth2TokenProvider;

/// A single HTTP endpoint: one tool of the sidecar's `utcp:` manual, married
/// with that tool's `holon:` entry.
///
/// `url`, `query` and `body` values may contain `{arg}` placeholders that are
/// filled from the tool-call arguments at request time. This is distinct from
/// the `${VAR}` env syntax, which is expanded once at startup: `{arg}` is
/// per-call data, `${VAR}` is a secret/config reference.
#[derive(Clone)]
pub struct RestCall {
    pub method: HttpMethod,
    /// The manual's absolute `url`, `${VAR}` already resolved. It may itself
    /// be secret — a capability URL carries its credential in a path segment —
    /// so it is never displayed except through [`RestManual::redactor`].
    pub url: String,
    pub query: HashMap<String, String>,
    /// How to decode the response body before extraction. `json` is the default
    /// (back-compat); `atom`/`rss`/`ics` decode a published document into the
    /// same record shape (see [`ResponseFormat`]).
    pub format: ResponseFormat,
    /// How far either side of now an `ics` recurrence is expanded. Carried on
    /// the call rather than read from the clock at decode time, so the window a
    /// sidecar declared is the window that is used.
    pub ics_window: crate::ics::IcsWindow,
    /// For `json`: if set, a non-object body (e.g. a bare array) is wrapped as
    /// `{ result_key: <body> }` so a `sync.extract_path` can select it. This is
    /// the response→block-shape adapter: REST APIs return arbitrary top-level
    /// shapes, the tool-response contract wants an object.
    ///
    /// For `atom`/`rss`: the decoded entry array is always wrapped under this
    /// key (a feed is inherently a collection); defaults to `entries` when
    /// unset.
    pub result_key: Option<String>,
    /// Optional response-token pagination (`json` only). When set, the call
    /// follows the provider's continuation token across pages, concatenating
    /// each page's item array, up to a hard, fail-loud `max_pages` bound.
    pub pagination: Option<Pagination>,
    /// JSON request-body template, placeholder-filled per call. See
    /// [`crate::integration_config::RestCallConfig::body`].
    pub body: Option<serde_json::Value>,
    /// Dotted path to this provider's version/cursor token in the response. See
    /// [`crate::integration_config::HolonToolConfig::response_version_path`].
    pub response_version_path: Option<String>,
    /// Compiled response→rows mapping, when the sidecar declares one.
    pub response: Option<Arc<RowMapper>>,
    /// Compiled rows→arguments mapping, the write leg of the same seam.
    pub request: Option<Arc<RowMapper>>,
    /// The manual's `inputs:` document, kept so an operation descriptor can be
    /// synthesized from what the manual publishes about this call. `None` when
    /// the manual publishes none.
    pub input_schema: Option<serde_json::Map<String, serde_json::Value>>,
    /// The manual's own description of this call, carried for the descriptor
    /// the UI renders.
    pub description: Option<String>,
}

impl std::fmt::Debug for RestCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Manual (not derived) because `url` can carry a credential in a path
        // segment and a derived Debug would print it into a panic message.
        f.debug_struct("RestCall")
            .field("method", &self.method)
            .field("query", &self.query.keys().collect::<Vec<_>>())
            .field("format", &self.format)
            .field("maps_response", &self.response.is_some())
            .finish()
    }
}
/// The key an extracted [`RestCall::response_version_path`] is re-emitted
/// under, the same for every provider so a caller carries no provider-specific
/// field name into its own concurrency handling.
pub const RESPONSE_VERSION_KEY: &str = "_version";

/// The HTTP methods this transport issues, parsed from the sidecar's `method`
/// string once at startup so no call site can be reached with a method the
/// request builder cannot serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl HttpMethod {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.to_ascii_uppercase().as_str() {
            "GET" => Ok(Self::Get),
            "POST" => Ok(Self::Post),
            "PUT" => Ok(Self::Put),
            "PATCH" => Ok(Self::Patch),
            "DELETE" => Ok(Self::Delete),
            _ => anyhow::bail!(
                "'{raw}' is not a method the rest transport issues (GET, POST, PUT, PATCH, DELETE)"
            ),
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

impl std::fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<HttpMethod> for reqwest::Method {
    fn from(method: HttpMethod) -> Self {
        match method {
            HttpMethod::Get => reqwest::Method::GET,
            HttpMethod::Post => reqwest::Method::POST,
            HttpMethod::Put => reqwest::Method::PUT,
            HttpMethod::Patch => reqwest::Method::PATCH,
            HttpMethod::Delete => reqwest::Method::DELETE,
        }
    }
}

/// Response-token pagination for a `json` [`RestCall`] (e.g. Google's
/// `nextPageToken`). Generic: a token found at `next_token_path` in one
/// response is sent as the `token_param` query parameter on the next request;
/// each page's `items_path` array is concatenated. Bounded by `max_pages` — if
/// a continuation token still remains at the bound, the call FAILS LOUD rather
/// than looping unbounded (an unbounded external pull is never silently
/// truncated).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pagination {
    /// JSON key of the array to concatenate across pages (e.g. `items`).
    pub items_path: String,
    /// JSON key holding the continuation token in the response (e.g.
    /// `nextPageToken`). Absent/empty ⇒ last page.
    pub next_token_path: String,
    /// Query-parameter name to send the continuation token as on the next
    /// request (e.g. `pageToken`).
    pub token_param: String,
    /// Hard upper bound on pages fetched. Exceeding it with a token still
    /// present is a loud error.
    pub max_pages: u32,
    /// How the service says "nothing": a page without `items_path` counts as
    /// empty only when it carries this proof. Without one, it is an error.
    #[serde(default)]
    pub empty_when: Option<EmptyProof>,
}

/// A field and the value it holds when the service has no items (Gmail:
/// `resultSizeEstimate` = 0). An error object answered with status 200 holds
/// no such field, so it never empties the rows.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyProof {
    pub field: String,
    pub equals: serde_json::Value,
}

/// How a [`RestCall`] authenticates. Static header and OAuth2 are orthogonal
/// arms behind the same request path.
#[derive(Clone)]
pub enum RestAuth {
    /// No auth.
    None,
    /// A fixed `(header, value)` sent on every request. The value is
    /// env-resolved at startup and may be a bearer token; never logged.
    Static { header: String, value: String },
    /// OAuth2 refresh-token grant: a per-request `Authorization: Bearer` from a
    /// cached, auto-refreshed access token. Shared (`Arc`) so all calls of an
    /// integration share one token cache.
    OAuth2(Arc<OAuth2TokenProvider>),
}

impl std::fmt::Debug for RestAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Redact secret material in every arm.
        match self {
            RestAuth::None => write!(f, "None"),
            RestAuth::Static { header, .. } => {
                write!(f, "Static {{ header: {header:?}, value: <redacted> }}")
            }
            RestAuth::OAuth2(p) => write!(f, "OAuth2({p:?})"),
        }
    }
}

impl RestAuth {
    fn is_oauth2(&self) -> bool {
        matches!(self, RestAuth::OAuth2(_))
    }
}

/// How a [`RestCall`] response body is decoded into records.
///
/// `Json` is the default and back-compatible. `Atom`/`Rss`/`Ics` decode a
/// published document (a fixed, standardized schema) into an array of record
/// objects with the same field-per-column contract the JSON path uses, so the
/// transport axis (mcp | rest) stays orthogonal to the body codec (json | atom
/// | rss | ics). Parse-don't-validate: the codec is chosen at the boundary and
/// malformed input fails loud.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ResponseFormat {
    #[default]
    Json,
    Atom,
    Rss,
    /// iCalendar (RFC 5545), decoded by [`crate::ics`]. A calendar feed is
    /// read-only by nature, which is what makes this the zero-OAuth rung: the
    /// provider's own published address needs no client, no consent and no
    /// token.
    Ics,
}

/// A UTCP-manual, resolved and ready to serve calls. Built by
/// [`crate::integration_config::IntegrationFileConfig::into_mcp_config_with`]
/// with `base_url` and any credentials already resolved from the environment /
/// keychain / files.
#[derive(Clone)]
pub struct RestManual {
    /// How requests authenticate ([`RestAuth::None`] for a public API).
    pub auth: RestAuth,
    pub calls: HashMap<String, RestCall>,
    /// The `${VAR}` values this manual resolved. Every string the transport
    /// logs or returns as an error passes through it.
    pub redactor: Redactor,
}

impl std::fmt::Debug for RestManual {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Manual (not derived) so the auth secret never lands in a debug/log
        // line even when a `McpTransport::Rest { .. }` is printed in a panic.
        // The URLs are SHOWN, redacted: which endpoint a manual serves is what
        // makes a debug line worth reading, and a capability token inside one
        // leaves as `<redacted>` like every other resolved secret.
        f.debug_struct("RestManual")
            .field("auth", &self.auth)
            .field("calls", &self.redacted_calls())
            .finish()
    }
}

impl RestManual {
    /// Each call as `NAME METHOD URL`, with every resolved secret stripped.
    /// Sorted, because a `HashMap` would name them in a different order each
    /// run and a diagnostic that reorders itself is hard to compare.
    fn redacted_calls(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .calls
            .iter()
            .map(|(name, call)| {
                format!(
                    "{name} {} {}",
                    call.method,
                    self.redactor.redact_url(&call.url)
                )
            })
            .collect();
        lines.sort();
        lines
    }
}

/// [`McpCallSurface`] over a plain HTTP/JSON API described by a [`RestManual`].
pub struct RestCallSurface {
    manual: RestManual,
    client: reqwest::Client,
}

impl std::fmt::Debug for RestCallSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestCallSurface")
            .field("auth", &self.manual.auth)
            .field("calls", &self.manual.redacted_calls())
            .finish()
    }
}

impl RestCallSurface {
    pub fn new(manual: RestManual) -> Self {
        Self {
            manual,
            client: crate::secure_client::secure_http_client(),
        }
    }

    /// Build the surface with a caller-supplied client (used by tests that need
    /// a specific timeout, and to avoid a per-surface client in hot paths).
    pub fn with_client(manual: RestManual, client: reqwest::Client) -> Self {
        Self { manual, client }
    }

    /// Each call this manual publishes, as an operation descriptor needs it.
    ///
    /// The set is [`RestManual::calls`], so it holds exactly the calls this
    /// build can drive: a tool whose call template is unsupported was skipped
    /// at load and is absent here rather than presented as an operation that
    /// could never run.
    pub fn declared_calls(&self) -> Vec<DeclaredCall> {
        self.manual
            .calls
            .iter()
            .map(|(name, call)| DeclaredCall {
                name: name.clone(),
                description: call.description.clone(),
                input_schema: call.input_schema.clone(),
            })
            .collect()
    }

    /// The single exit for everything this transport says out loud. `msg` may
    /// carry a request URL, an echoed response body, or an upstream error
    /// string; each can contain a resolved secret, so all of them leave through
    /// here.
    fn safe(&self, msg: String) -> String {
        self.manual.redactor.redact(&msg)
    }

    /// A request URL, safe to place inside a [`Self::safe`] message.
    fn safe_url(&self, url: &str) -> String {
        self.manual.redactor.redact_url(url)
    }

    fn err(&self, msg: String) -> anyhow::Error {
        anyhow::Error::msg(self.safe(msg))
    }

    async fn do_call(&self, params: CallToolRequestParam) -> anyhow::Result<serde_json::Value> {
        let name = params.name.as_ref();
        let call = self.manual.calls.get(name).ok_or_else(|| {
            anyhow::anyhow!(
                "rest transport: no call named '{name}' in the manual (known: {:?})",
                self.manual.calls.keys().collect::<Vec<_>>()
            )
        })?;

        let args = params.arguments.unwrap_or_default();
        let url = fill_placeholders(&call.url, &args)
            .map_err(|e| anyhow::anyhow!("rest transport: call '{name}' url: {e}"))?;

        let mut query: Vec<(String, String)> = Vec::with_capacity(call.query.len());
        for (k, v) in &call.query {
            let filled = fill_placeholders(v, &args)
                .map_err(|e| anyhow::anyhow!("rest transport: call '{name}' query '{k}': {e}"))?;
            query.push((k.clone(), filled));
        }

        // Pagination (json only) follows a continuation token across pages.
        if let Some(pg) = &call.pagination {
            if call.format != ResponseFormat::Json {
                anyhow::bail!(
                    "rest transport: call '{name}' sets pagination, which is only supported for \
                     `format: json` (atom/rss/ics documents are single)"
                );
            }
            return self.fetch_paginated(name, &url, &query, pg).await;
        }

        let request_body =
            match &call.body {
                Some(template) => Some(fill_body(template, &args).map_err(|e| {
                    anyhow::anyhow!("rest transport: call '{name}' request body: {e}")
                })?),
                None => None,
            };

        let body = self
            .send_with_auth_retry(name, call.method, &url, &query, request_body.as_ref())
            .await?;

        let structured = match call.format {
            ResponseFormat::Json => {
                let parsed: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
                    let preview: String = body.chars().take(200).collect();
                    self.err(format!(
                        "rest transport: {} {} body is not JSON: {e} (body: {preview})",
                        call.method,
                        self.safe_url(&url)
                    ))
                })?;
                // Wrap non-object bodies so a `sync.extract_path` can select
                // them.
                match &call.result_key {
                    Some(key) => {
                        let mut obj = serde_json::Map::new();
                        obj.insert(key.clone(), parsed);
                        serde_json::Value::Object(obj)
                    }
                    None => parsed,
                }
            }
            ResponseFormat::Atom | ResponseFormat::Rss => {
                let entries = parse_feed(call.format, &body).map_err(|e| {
                    self.err(format!(
                        "rest transport: {} {}: {e}",
                        call.method,
                        self.safe_url(&url)
                    ))
                })?;
                // A feed is inherently a collection; always wrap under the key
                // so `sync.extract_path` can select it (default `entries`).
                let key = call.result_key.as_deref().unwrap_or("entries");
                let mut obj = serde_json::Map::new();
                obj.insert(key.to_string(), serde_json::Value::Array(entries));
                serde_json::Value::Object(obj)
            }
            ResponseFormat::Ics => {
                // The window is anchored on the clock at decode time, which is
                // the only moment "now" is a fact.
                let entries = crate::ics::decode(&body, call.ics_window, chrono::Utc::now())
                    .map_err(|e| {
                        self.err(format!(
                            "rest transport: {} {}: {e:#}",
                            call.method,
                            self.safe_url(&url)
                        ))
                    })?;
                let key = call.result_key.as_deref().unwrap_or("entries");
                let mut obj = serde_json::Map::new();
                obj.insert(key.to_string(), serde_json::Value::Array(entries));
                serde_json::Value::Object(obj)
            }
        };
        self.attach_response_version(name, call, structured, &url)
    }

    /// Re-emit the value at the call's declared `response_version_path` under
    /// [`RESPONSE_VERSION_KEY`]. A declared path that finds nothing is a loud
    /// failure: the caller asked for a concurrency token, and continuing
    /// without one would let the next write be based on a version nobody
    /// read.
    fn attach_response_version(
        &self,
        name: &str,
        call: &RestCall,
        structured: serde_json::Value,
        url: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let Some(path) = &call.response_version_path else {
            return Ok(structured);
        };
        let mut object = match structured {
            serde_json::Value::Object(o) => o,
            other => {
                return Err(self.err(format!(
                    "rest transport: call '{name}' declares response_version_path '{path}', but                      {} answered a non-object body ({other})",
                    self.safe_url(url)
                )));
            }
        };
        let found = crate::mcp_sync_strategy::lookup_dotted(&object, path)
            .cloned()
            .ok_or_else(|| {
                self.err(format!(
                    "rest transport: call '{name}' declares response_version_path '{path}', but                      the response from {} carries nothing there",
                    self.safe_url(url)
                ))
            })?;
        object.insert(RESPONSE_VERSION_KEY.to_string(), found);
        Ok(serde_json::Value::Object(object))
    }

    /// Issue one request, attaching auth per [`RestAuth`] and the JSON body
    /// when the call declares one. `force_token_refresh` forces a fresh
    /// OAuth2 access token (used on a 401 retry). Returns the response
    /// status and body; never includes a bearer token in any error.
    async fn send_request(
        &self,
        method: HttpMethod,
        url: &str,
        query: &[(String, String)],
        body: Option<&serde_json::Value>,
        force_token_refresh: bool,
    ) -> anyhow::Result<(reqwest::StatusCode, String)> {
        let mut req = self.client.request(method.into(), url).query(query);
        if let Some(body) = body {
            req = req.json(body);
        }
        req = match &self.manual.auth {
            RestAuth::None => req,
            RestAuth::Static { header, value } => req.header(header.as_str(), value.as_str()),
            RestAuth::OAuth2(provider) => {
                let token = if force_token_refresh {
                    provider.force_refresh().await?
                } else {
                    provider.access_token().await?
                };
                // The bearer token lives only in this header — never in the
                // URL, query, or any error string below.
                req.header("Authorization", format!("Bearer {token}"))
            }
        };
        let resp = req.send().await.map_err(|e| {
            self.err(format!(
                "rest transport: {method} {} failed: {}",
                self.safe_url(url),
                crate::secure_client::describe(e)
            ))
        })?;
        let status = resp.status();
        let body = crate::secure_client::read_text(resp).await.map_err(|e| {
            self.err(format!(
                "rest transport: reading body of {method} {}: {e:#}",
                self.safe_url(url),
            ))
        })?;
        Ok((status, body))
    }

    /// A request that, for OAuth2 auth, transparently refreshes the token once
    /// on a 401 and retries — recovering from a token the server rejected
    /// before we thought it expired. Non-2xx (after any retry) fails loud.
    ///
    /// The retry re-sends the body, which is safe only because it is rebuilt
    /// from the same arguments and the peer never saw the first attempt: a 401
    /// means the request was rejected before it was applied.
    async fn send_with_auth_retry(
        &self,
        name: &str,
        method: HttpMethod,
        url: &str,
        query: &[(String, String)],
        body: Option<&serde_json::Value>,
    ) -> anyhow::Result<String> {
        let (status, text) = self.send_request(method, url, query, body, false).await?;
        if status == reqwest::StatusCode::UNAUTHORIZED && self.manual.auth.is_oauth2() {
            warn!(
                "{}",
                self.safe(format!(
                    "rest transport: call '{name}' {method} {} returned 401 — refreshing OAuth2 \
                     token and retrying once",
                    self.safe_url(url)
                ))
            );
            let (status2, text2) = self.send_request(method, url, query, body, true).await?;
            if !status2.is_success() {
                let preview: String = text2.chars().take(200).collect();
                return Err(self.err(format!(
                    "rest transport: call '{name}' {method} {} still failed after token refresh: \
                     HTTP {status2}: {preview}",
                    self.safe_url(url)
                )));
            }
            return Ok(text2);
        }
        if !status.is_success() {
            let preview: String = text.chars().take(200).collect();
            return Err(self.err(format!(
                "rest transport: call '{name}' {method} {} returned HTTP {status}: {preview}",
                self.safe_url(url)
            )));
        }
        Ok(text)
    }

    /// Follow a continuation token across pages, concatenating each page's
    /// `items_path` array, bounded by `max_pages` (fail loud if a token still
    /// remains at the bound). Returns the LAST page's object with `items_path`
    /// replaced by the accumulated array, so a `sync.extract_path` selecting
    /// `items_path` sees every record.
    async fn fetch_paginated(
        &self,
        name: &str,
        url: &str,
        base_query: &[(String, String)],
        pg: &Pagination,
    ) -> anyhow::Result<serde_json::Value> {
        if pg.max_pages == 0 {
            anyhow::bail!("rest transport: call '{name}' pagination.max_pages must be >= 1");
        }
        let mut items: Vec<serde_json::Value> = Vec::new();
        let mut token: Option<String> = None;

        for _page in 0..pg.max_pages {
            let mut query = base_query.to_vec();
            if let Some(t) = &token {
                query.push((pg.token_param.clone(), t.clone()));
            }
            let body = self
                .send_with_auth_retry(name, HttpMethod::Get, url, &query, None)
                .await?;
            let parsed: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
                let preview: String = body.chars().take(200).collect();
                self.err(format!(
                    "rest transport: GET {} body is not JSON: {e} (body: {preview})",
                    self.safe_url(url)
                ))
            })?;
            let obj = parsed.as_object().ok_or_else(|| {
                anyhow::anyhow!(
                    "rest transport: call '{name}' paginated response must be a JSON object with \
                     an '{}' array",
                    pg.items_path
                )
            })?;
            let next = obj
                .get(&pg.next_token_path)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());

            match obj.get(&pg.items_path) {
                Some(serde_json::Value::Array(page_items)) => {
                    items.extend(page_items.iter().cloned());
                }
                Some(other) => anyhow::bail!(
                    "rest transport: call '{name}' paginated response holds '{}' but it is not \
                     an array: {other}",
                    pg.items_path
                ),
                None => {
                    let proven = pg
                        .empty_when
                        .as_ref()
                        .is_some_and(|p| obj.get(&p.field) == Some(&p.equals));
                    if !proven || next.is_some() {
                        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
                        anyhow::bail!(
                            "rest transport: call '{name}' paginated response missing '{}' array \
                             and it is not a declared empty answer (empty_when: {:?}, next page \
                             token: {}, keys: {keys:?})",
                            pg.items_path,
                            pg.empty_when,
                            next.is_some()
                        );
                    }
                }
            }

            if next.is_none() {
                // Last page: return this page's object with the accumulated
                // items so a `sync.extract_path` on `items_path` sees them all.
                let mut out = obj.clone();
                out.insert(pg.items_path.clone(), serde_json::Value::Array(items));
                return Ok(serde_json::Value::Object(out));
            }
            token = next;
        }

        anyhow::bail!(
            "rest transport: call '{name}' pagination exceeded max_pages={} (a continuation token \
             remained at '{}'); refusing to loop unbounded — raise max_pages or narrow the query",
            pg.max_pages,
            pg.next_token_path
        )
    }
}

#[async_trait]
impl McpCallSurface for RestCallSurface {
    /// The rows one call's response maps to, per the sidecar's `response`
    /// filter.
    ///
    /// A call with no declared mapping is a loud failure rather than an empty
    /// result: a caller that asked for rows and received none would read the
    /// silence as "the peer serves nothing", which under replace-scope
    /// semantics deletes everything that call owns.
    fn map_response(
        &self,
        call_name: &str,
        response: &serde_json::Value,
    ) -> anyhow::Result<Vec<holon_core::file_format::TypedRowSet>> {
        let call = self.manual.calls.get(call_name).ok_or_else(|| {
            anyhow::anyhow!(
                "rest transport: no call named '{call_name}' in the manual (known: {:?})",
                self.manual.calls.keys().collect::<Vec<_>>()
            )
        })?;
        let mapper = call.response.as_ref().ok_or_else(|| {
            anyhow::anyhow!("rest transport: call '{call_name}' declares no `response` mapping")
        })?;
        mapper
            .map_to_row_sets(response)
            .map_err(|e| self.err(format!("{e:#}")))
    }

    /// The call arguments a row stream maps to, per the sidecar's `request`
    /// filter — the write leg of [`Self::map_response`].
    fn map_request(
        &self,
        call_name: &str,
        rows: &serde_json::Value,
    ) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
        let call = self.manual.calls.get(call_name).ok_or_else(|| {
            anyhow::anyhow!(
                "rest transport: no call named '{call_name}' in the manual (known: {:?})",
                self.manual.calls.keys().collect::<Vec<_>>()
            )
        })?;
        let mapper = call.request.as_ref().ok_or_else(|| {
            anyhow::anyhow!("rest transport: call '{call_name}' declares no `request` mapping")
        })?;
        let mut produced = mapper.map(rows).map_err(|e| self.err(format!("{e:#}")))?;
        match produced.len() {
            1 => match produced.remove(0) {
                serde_json::Value::Object(args) => Ok(args),
                other => Err(self.err(format!(
                    "rest transport: call '{call_name}' request mapping produced {other}, not an \
                     argument object"
                ))),
            },
            n => Err(self.err(format!(
                "rest transport: call '{call_name}' request mapping produced {n} values; a call \
                 takes exactly one argument object"
            ))),
        }
    }

    async fn call_tool(
        &self,
        params: CallToolRequestParam,
    ) -> Result<CallToolResult, ServiceError> {
        let name = params.name.to_string();
        match self.do_call(params).await {
            Ok(structured) => {
                // Also emit a text block so servers/consumers that ignore
                // `structured_content` still see the payload.
                let text =
                    serde_json::to_string(&structured).unwrap_or_else(|_| structured.to_string());
                Ok(CallToolResult {
                    content: vec![Content::text(text)],
                    structured_content: Some(structured),
                    is_error: None,
                    meta: None,
                })
            }
            Err(e) => Err(ServiceError::McpError(ErrorData::internal_error(
                format!("rest transport call '{name}': {e}"),
                None,
            ))),
        }
    }

    async fn read_resource(
        &self,
        params: ReadResourceRequestParam,
    ) -> Result<ReadResourceResult, ServiceError> {
        Err(ServiceError::McpError(ErrorData::internal_error(
            format!(
                "rest transport does not support MCP resources (requested '{}'); declare the \
                 read as a GET tool under {} and name it from sync.list_tool instead",
                params.uri,
                crate::integration_config::MANUAL_TOOLS_KEY
            ),
            None,
        )))
    }
}

/// Replace `{name}` placeholders in `input`. A placeholder is resolved as:
///
/// 1. a **now-token** (`{now}`, `{now-1d}`, `{now+14d}`, `{now+2h}`, …) →
///    rendered as an RFC 3339 UTC timestamp at request time, or
/// 2. an **argument** from `args` (path/query data from the tool call).
///
/// Fails loud on an unfilled placeholder — a missing argument or a malformed
/// now-token must never silently produce a malformed URL. (This is distinct
/// from `${VAR}`, which is a startup-time secret/config reference.)
fn fill_placeholders(
    input: &str,
    args: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after
            .find('}')
            .ok_or_else(|| anyhow::anyhow!("unterminated '{{' in '{input}'"))?;
        let key = &after[..end];
        let rendered = if let Some(ts) = render_now_token(key)? {
            ts
        } else {
            let value = args.get(key).ok_or_else(|| {
                anyhow::anyhow!("no argument '{key}' supplied for placeholder in '{input}'")
            })?;
            match value {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            }
        };
        out.push_str(&rendered);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Fill a JSON request-body template from the tool-call arguments.
///
/// Every string leaf is placeholder-filled as elsewhere in the manual, with one
/// addition: a leaf that is EXACTLY one argument placeholder is replaced by
/// that argument's own JSON value, so an array or object argument keeps its
/// type instead of being stringified. A now-token is always rendered as text,
/// since it has no argument to take a type from.
fn fill_body(
    template: &serde_json::Value,
    args: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<serde_json::Value> {
    match template {
        serde_json::Value::String(text) => match sole_argument_placeholder(text)? {
            Some(key) => args.get(key).cloned().ok_or_else(|| {
                anyhow::anyhow!("no argument named '{key}' for the placeholder '{{{key}}}'")
            }),
            None => Ok(serde_json::Value::String(fill_placeholders(text, args)?)),
        },
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| fill_body(item, args))
            .collect::<anyhow::Result<Vec<_>>>()
            .map(serde_json::Value::Array),
        serde_json::Value::Object(fields) => fields
            .iter()
            .map(|(k, v)| Ok((k.clone(), fill_body(v, args)?)))
            .collect::<anyhow::Result<serde_json::Map<_, _>>>()
            .map(serde_json::Value::Object),
        other => Ok(other.clone()),
    }
}

/// The argument name of a string that is nothing but one `{placeholder}`, or
/// `None` when the string is literal text, mixed text, or a now-token.
fn sole_argument_placeholder(text: &str) -> anyhow::Result<Option<&str>> {
    let Some(inner) = text.strip_prefix('{').and_then(|t| t.strip_suffix('}')) else {
        return Ok(None);
    };
    if inner.contains('{') || inner.contains('}') {
        return Ok(None);
    }
    Ok(render_now_token(inner)?.is_none().then_some(inner))
}

/// Render a now-relative time token to an RFC 3339 UTC timestamp
/// (`YYYY-MM-DDThh:mm:ssZ`), or `None` if `key` is not a now-token.
///
/// Grammar: `now` optionally followed by a signed offset `('+'|'-') <int>
/// ('d'|'h'|'m'|'s')`, e.g. `now`, `now-1d`, `now+14d`, `now+30m`. A malformed
/// offset on an otherwise `now…` key is a loud error (never silently treated as
/// a literal argument name). Uses the project clock seam so it is deterministic
/// under test.
fn render_now_token(key: &str) -> anyhow::Result<Option<String>> {
    let offset = if key == "now" {
        chrono::Duration::zero()
    } else if let Some(spec) = key.strip_prefix("now") {
        // spec must start with '+' or '-'; otherwise this isn't a now-token
        // (e.g. an arg literally named "nowhere").
        let sign = match spec.chars().next() {
            Some('+') => 1,
            Some('-') => -1,
            _ => return Ok(None),
        };
        let rest = &spec[1..];
        let unit = rest.chars().last().ok_or_else(|| {
            anyhow::anyhow!("malformed now-token '{{{key}}}': missing unit (expected d/h/m/s)")
        })?;
        let n: i64 = rest[..rest.len() - 1].parse().map_err(|_| {
            anyhow::anyhow!("malformed now-token '{{{key}}}': expected now±<int><d|h|m|s>")
        })?;
        let magnitude = match unit {
            'd' => chrono::Duration::days(n),
            'h' => chrono::Duration::hours(n),
            'm' => chrono::Duration::minutes(n),
            's' => chrono::Duration::seconds(n),
            other => anyhow::bail!(
                "malformed now-token '{{{key}}}': unknown unit '{other}' (expected d/h/m/s)"
            ),
        };
        magnitude * sign
    } else {
        return Ok(None);
    };

    let now =
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(holon_api::clock::now_millis())
            .ok_or_else(|| anyhow::anyhow!("clock returned an out-of-range timestamp"))?;
    let at = now + offset;
    Ok(Some(at.format("%Y-%m-%dT%H:%M:%SZ").to_string()))
}

// ---------------------------------------------------------------------------
// Syndication-feed codecs (Atom RFC 4287 / RSS 2.0)
//
// Both decode a standardized, fixed-schema XML document into the SAME record
// shape the JSON path produces — a Vec of objects with stable keys
// (id/title/updated/author/link/content) — so a feed maps onto block-shape
// columns exactly like a JSON API. Parse-don't-validate: the root element is
// asserted to be a feed at the boundary; anything else fails loud. An empty
// feed (zero entries) is legitimate and yields an empty array.
// ---------------------------------------------------------------------------

fn parse_feed(format: ResponseFormat, body: &str) -> anyhow::Result<Vec<serde_json::Value>> {
    let doc = roxmltree::Document::parse(body).map_err(|e| {
        let preview: String = body.chars().take(200).collect();
        anyhow::anyhow!("malformed XML feed: {e} (body: {preview})")
    })?;
    let root = doc.root_element().tag_name().name().to_string();

    let records = match format {
        ResponseFormat::Atom => {
            if root != "feed" {
                anyhow::bail!("expected an Atom <feed> root element, got <{root}>");
            }
            doc.descendants()
                .filter(|n| n.is_element() && n.tag_name().name() == "entry")
                .map(atom_entry_to_record)
                .collect()
        }
        ResponseFormat::Rss => {
            if root != "rss" {
                anyhow::bail!("expected an RSS <rss> root element, got <{root}>");
            }
            doc.descendants()
                .filter(|n| n.is_element() && n.tag_name().name() == "item")
                .map(rss_item_to_record)
                .collect()
        }
        ResponseFormat::Json | ResponseFormat::Ics => {
            unreachable!("parse_feed is only called for atom/rss")
        }
    };
    Ok(records)
}

/// Map an Atom `<entry>` (RFC 4287) to a record object.
fn atom_entry_to_record(entry: roxmltree::Node<'_, '_>) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    put(&mut obj, "id", child_text(entry, "id"));
    put(&mut obj, "title", child_text(entry, "title"));
    put(&mut obj, "updated", child_text(entry, "updated"));
    // <author> is an element carrying a <name> child.
    let author = entry
        .children()
        .find(|c| c.is_element() && c.tag_name().name() == "author")
        .and_then(|a| child_text(a, "name"));
    put(&mut obj, "author", author);
    put(&mut obj, "link", atom_link(entry));
    // Prefer full <content>, fall back to <summary>.
    put(
        &mut obj,
        "content",
        child_text(entry, "content").or_else(|| child_text(entry, "summary")),
    );
    serde_json::Value::Object(obj)
}

/// Atom links are `<link href="..." rel="..."/>`; prefer `alternate` (or no
/// rel).
fn atom_link(entry: roxmltree::Node<'_, '_>) -> Option<String> {
    let links: Vec<_> = entry
        .children()
        .filter(|c| c.is_element() && c.tag_name().name() == "link")
        .collect();
    links
        .iter()
        .find(|l| l.attribute("rel").is_none_or(|r| r == "alternate"))
        .or_else(|| links.first())
        .and_then(|l| l.attribute("href"))
        .map(|s| s.to_string())
}

/// Map an RSS 2.0 `<item>` to the same record shape as
/// [`atom_entry_to_record`].
fn rss_item_to_record(item: roxmltree::Node<'_, '_>) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    // guid is the stable id; fall back to the link.
    put(
        &mut obj,
        "id",
        child_text(item, "guid").or_else(|| child_text(item, "link")),
    );
    put(&mut obj, "title", child_text(item, "title"));
    put(&mut obj, "updated", child_text(item, "pubDate"));
    // <author>, or the widely-used <dc:creator> (local name "creator").
    put(
        &mut obj,
        "author",
        child_text(item, "author").or_else(|| child_text(item, "creator")),
    );
    // In RSS the link is element text (not an attribute).
    put(&mut obj, "link", child_text(item, "link"));
    // <description>, or <content:encoded> (local name "encoded").
    put(
        &mut obj,
        "content",
        child_text(item, "description").or_else(|| child_text(item, "encoded")),
    );
    serde_json::Value::Object(obj)
}

/// Text of the first child element with the given local name
/// (namespace-agnostic), trimmed; `None` when absent or empty.
fn child_text(node: roxmltree::Node<'_, '_>, local: &str) -> Option<String> {
    node.children()
        .find(|c| c.is_element() && c.tag_name().name() == local)
        .and_then(|c| c.text())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn put(obj: &mut serde_json::Map<String, serde_json::Value>, key: &str, val: Option<String>) {
    if let Some(v) = val {
        obj.insert(key.to_string(), serde_json::Value::String(v));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[(&str, &str)]) -> serde_json::Map<String, serde_json::Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string())))
            .collect()
    }

    #[test]
    fn fill_placeholders_substitutes() {
        let out = fill_placeholders("/users/{id}/posts", &args(&[("id", "42")])).unwrap();
        assert_eq!(out, "/users/42/posts");
    }

    #[test]
    fn fill_placeholders_no_placeholders_is_identity() {
        let out = fill_placeholders("/posts", &args(&[])).unwrap();
        assert_eq!(out, "/posts");
    }

    #[test]
    fn fill_placeholders_missing_arg_fails_loud() {
        let err = fill_placeholders("/users/{id}", &args(&[])).unwrap_err();
        assert!(err.to_string().contains("no argument 'id'"), "{err}");
    }

    #[test]
    fn fill_placeholders_unterminated_fails_loud() {
        let err = fill_placeholders("/users/{id", &args(&[("id", "1")])).unwrap_err();
        assert!(err.to_string().contains("unterminated"), "{err}");
    }

    // --- now-token rendering ---------------------------------------------

    fn parse_rfc3339(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap_or_else(|e| panic!("'{s}' is not RFC3339: {e}"))
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn now_token_renders_rfc3339_utc() {
        let out = fill_placeholders("timeMin={now}", &args(&[])).unwrap();
        let ts = out.strip_prefix("timeMin=").unwrap();
        assert!(ts.ends_with('Z'), "expected UTC 'Z' suffix: {ts}");
        let parsed = parse_rfc3339(ts);
        let now = chrono::Utc::now();
        assert!(
            (parsed - now).num_seconds().abs() < 120,
            "now-token far from now: {ts}"
        );
    }

    #[test]
    fn now_token_applies_signed_offsets() {
        let out = fill_placeholders("a={now-1d}&b={now+14d}&c={now+30m}", &args(&[])).unwrap();
        // Parse the three timestamps back out.
        let parts: Vec<&str> = out.split(['&', '=']).collect();
        let minus1d = parse_rfc3339(parts[1]);
        let plus14d = parse_rfc3339(parts[3]);
        let plus30m = parse_rfc3339(parts[5]);
        assert!(
            plus14d > plus30m && plus30m > minus1d,
            "ordering wrong: {out}"
        );
        // ~15 days between now-1d and now+14d.
        assert_eq!((plus14d - minus1d).num_days(), 15);
    }

    #[test]
    fn now_token_malformed_offset_fails_loud() {
        let err = fill_placeholders("t={now+xyz}", &args(&[])).unwrap_err();
        assert!(err.to_string().contains("now-token"), "{err}");
    }

    #[test]
    fn non_now_key_is_treated_as_arg_not_time() {
        // A literal arg whose name merely starts with "now" (no +/- offset) is
        // still an argument lookup, never a time token.
        let out = fill_placeholders("/{nowhere}", &args(&[("nowhere", "x")])).unwrap();
        assert_eq!(out, "/x");
    }

    const ATOM_SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Example Feed</title>
  <entry>
    <id>urn:uuid:1</id>
    <title>First post</title>
    <updated>2026-07-12T10:00:00Z</updated>
    <author><name>Ada</name></author>
    <link rel="alternate" href="https://example.com/1"/>
    <content type="html">Body one</content>
  </entry>
  <entry>
    <id>urn:uuid:2</id>
    <title>Second post</title>
    <updated>2026-07-11T09:00:00Z</updated>
    <link href="https://example.com/2"/>
    <summary>Just a summary</summary>
  </entry>
</feed>"#;

    const RSS_SAMPLE: &str = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <channel>
    <title>Example Channel</title>
    <item>
      <guid>post-1</guid>
      <title>RSS first</title>
      <pubDate>Sat, 12 Jul 2026 10:00:00 GMT</pubDate>
      <dc:creator>Grace</dc:creator>
      <link>https://example.com/r1</link>
      <description>RSS body one</description>
    </item>
    <item>
      <title>RSS second</title>
      <link>https://example.com/r2</link>
    </item>
  </channel>
</rss>"#;

    #[test]
    fn parse_atom_extracts_entries() {
        let entries = parse_feed(ResponseFormat::Atom, ATOM_SAMPLE).unwrap();
        assert_eq!(entries.len(), 2);
        let e0 = &entries[0];
        assert_eq!(e0["id"], "urn:uuid:1");
        assert_eq!(e0["title"], "First post");
        assert_eq!(e0["updated"], "2026-07-12T10:00:00Z");
        assert_eq!(e0["author"], "Ada");
        assert_eq!(e0["link"], "https://example.com/1");
        assert_eq!(e0["content"], "Body one");
        // Second entry: no author/content — falls back to <summary>, link has
        // no rel.
        let e1 = &entries[1];
        assert_eq!(e1["content"], "Just a summary");
        assert_eq!(e1["link"], "https://example.com/2");
        assert!(e1.get("author").is_none());
    }

    #[test]
    fn parse_rss_extracts_items() {
        let items = parse_feed(ResponseFormat::Rss, RSS_SAMPLE).unwrap();
        assert_eq!(items.len(), 2);
        let i0 = &items[0];
        assert_eq!(i0["id"], "post-1");
        assert_eq!(i0["title"], "RSS first");
        assert_eq!(i0["updated"], "Sat, 12 Jul 2026 10:00:00 GMT");
        assert_eq!(i0["author"], "Grace"); // dc:creator
        assert_eq!(i0["link"], "https://example.com/r1");
        assert_eq!(i0["content"], "RSS body one");
        // Second item: no guid → id falls back to link.
        assert_eq!(items[1]["id"], "https://example.com/r2");
    }

    #[test]
    fn parse_feed_malformed_xml_fails_loud() {
        let err = parse_feed(ResponseFormat::Atom, "<feed><entry>unclosed").unwrap_err();
        assert!(err.to_string().contains("malformed XML"), "{err}");
    }

    #[test]
    fn parse_feed_wrong_root_fails_loud() {
        let err = parse_feed(ResponseFormat::Atom, "<html><body>nope</body></html>").unwrap_err();
        assert!(err.to_string().contains("expected an Atom <feed>"), "{err}");
        let err = parse_feed(ResponseFormat::Rss, ATOM_SAMPLE).unwrap_err();
        assert!(err.to_string().contains("expected an RSS <rss>"), "{err}");
    }

    #[test]
    fn empty_feed_is_legitimate() {
        let empty = r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>x</title></feed>"#;
        let entries = parse_feed(ResponseFormat::Atom, empty).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn response_format_defaults_to_json() {
        assert_eq!(ResponseFormat::default(), ResponseFormat::Json);
        let f: ResponseFormat = serde_yaml::from_str("atom").unwrap();
        assert_eq!(f, ResponseFormat::Atom);
    }
}
