//! End-to-end test of the direct-HTTP transport against a LOCAL mock HTTP
//! server (no network). Proves that a `utcp:` + `holon:` sidecar drives the
//! SAME connector read path (`SyncStrategy::fetch_records` over
//! `McpCallSurface`) as the MCP transports, producing Layer-1 replica records
//! from a plain JSON API.
//!
//! The mock is a tiny hand-rolled hyper-free HTTP/1.1 server on a `TcpListener`
//! so the test pulls in no new dependency.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;

use async_trait::async_trait;
use holon_api::Change;
use holon_api::DynamicEntity;
use holon_api::EntityUri;
use holon_api::StreamPosition;
use holon_api::SyncTokenUpdate;
use holon_api::Value;
use holon_core::DataSource;
use holon_core::EntityCache;
use holon_core::SyncTokenStore;
use holon_mcp_client::IntegrationFileConfig;
use holon_mcp_client::McpSidecar;
use holon_mcp_client::McpSyncEngine;
use holon_mcp_client::McpTransport;
use holon_mcp_client::SyncEvent;
use holon_mcp_client::SyncGate;
use holon_mcp_client::SyncLoopTuning;
use holon_mcp_client::mcp_call_surface::McpCallSurface;
use holon_mcp_client::rest_transport::RestCallSurface;
use holon_mcp_client::spawn_sync_event_loop;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

/// These fixtures declare no credential files, so the root only has to exist;
/// the confinement it enforces is exercised in `credential_confinement.rs`.
fn test_credential_root() -> holon_mcp_client::CredentialRoot {
    holon_mcp_client::CredentialRoot::new("/tmp/holon-rest-transport-mock-config")
}

// ---------------------------------------------------------------------------
// Minimal mock HTTP server
// ---------------------------------------------------------------------------

/// A running mock server: base URL plus the raw request heads it received.
struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

const ATOM_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Mock Atom</title>
  <entry>
    <id>urn:uuid:a1</id>
    <title>Atom one</title>
    <updated>2026-07-12T10:00:00Z</updated>
    <author><name>Ada</name></author>
    <link rel="alternate" href="https://example.com/a1"/>
    <content>Body A</content>
  </entry>
  <entry>
    <id>urn:uuid:a2</id>
    <title>Atom two</title>
    <updated>2026-07-11T09:00:00Z</updated>
    <link href="https://example.com/a2"/>
    <summary>Summary B</summary>
  </entry>
</feed>"#;

const RSS_BODY: &str = r#"<?xml version="1.0"?>
<rss version="2.0">
  <channel>
    <title>Mock RSS</title>
    <item>
      <guid>r-1</guid>
      <title>RSS one</title>
      <pubDate>Sat, 12 Jul 2026 10:00:00 GMT</pubDate>
      <link>https://example.com/r1</link>
      <description>RSS body one</description>
    </item>
  </channel>
</rss>"#;

/// The ICS fixture, dated RELATIVE TO NOW so it cannot rot: recurrence
/// expansion is bounded by a window anchored on the clock, so a fixture with
/// hard-coded dates silently falls outside that window as time passes.
///
/// Anchored in UTC rather than a `TZID`, so the expected instants are plain
/// arithmetic. The zone-dependent cases (summer vs winter offsets, all-day
/// dates across a zone boundary, an unresolvable `TZID`) are decoded against a
/// FIXED clock in `crates/holon-mcp-client/src/ics.rs`, where an exact
/// expectation cannot drift.
///
/// The shape is Google's: an RRULE with an EXDATE, a RECURRENCE-ID override, an
/// all-day VALUE=DATE event, escaped TEXT, and a folded line. Every property
/// line starts at column 0. The folded continuation begins with TWO spaces, and
/// that is deliberate: the first is the fold marker RFC 5545 strips on
/// unfolding, the second is the space the TEXT itself holds between "fold" and
/// "across". A continuation with one space unfolds to "foldacross".
fn ics_body() -> String {
    let today = chrono::Utc::now().date_naive();
    let compact = |days: i64| (today + chrono::Duration::days(days)).format("%Y%m%d");
    format!(
        r#"BEGIN:VCALENDAR
PRODID:-//Google Inc//Google Calendar 70.9054//EN
VERSION:2.0
CALSCALE:GREGORIAN
METHOD:PUBLISH
X-WR-CALNAME:Mock
BEGIN:VEVENT
DTSTART:{d0}T100000Z
DTEND:{d0}T110000Z
RRULE:FREQ=WEEKLY;COUNT=3
EXDATE:{d7}T100000Z
UID:weekly-1@example.com
DESCRIPTION:Line one\nLine two\, with comma
LOCATION:Room 1\; Building A
STATUS:CONFIRMED
SUMMARY:Weekly sync
END:VEVENT
BEGIN:VEVENT
DTSTART:{d14}T140000Z
DTEND:{d14}T153000Z
UID:weekly-1@example.com
RECURRENCE-ID:{d14}T100000Z
SUMMARY:Weekly sync (moved)
END:VEVENT
BEGIN:VEVENT
DTSTART;VALUE=DATE:{d3}
DTEND;VALUE=DATE:{d4}
UID:allday-1@example.com
SUMMARY:All day event with a very long summary that an exporter will fold
{tab} across two physical lines
END:VEVENT
BEGIN:VEVENT
DTSTART:{d5}T120000Z
DTEND:{d5}T130000Z
UID:utc-1@example.com
SUMMARY:UTC event
END:VEVENT
END:VCALENDAR
"#,
        d0 = compact(0),
        d3 = compact(3),
        d4 = compact(4),
        d5 = compact(5),
        d7 = compact(7),
        d14 = compact(14),
        // RFC 5545 section 3.1: the fold marker is "a single white space
        // character (space or horizontal tab)", so a tab must unfold the same
        // way a space does. The space AFTER the tab belongs to the TEXT.
        tab = "\t",
    )
}

/// The RFC 3339 instant of day `days` from today on the fixture's daily grid.
fn ics_day(days: i64) -> String {
    let date = chrono::Utc::now().date_naive() + chrono::Duration::days(days);
    date.format("%Y-%m-%d").to_string()
}

/// One VEVENT, years before the window, and no recurrence. A one-off must be
/// bounded by `ics_window` exactly as an expansion is.
fn ics_old_body() -> String {
    let long_ago = (chrono::Utc::now().date_naive() - chrono::Duration::days(400)).format("%Y%m%d");
    format!(
        r#"BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:long-ago@example.com
DTSTART:{long_ago}T100000Z
DTEND:{long_ago}T110000Z
SUMMARY:Years ago
END:VEVENT
END:VCALENDAR
"#
    )
}

/// An ICS body whose only VEVENT carries a TZID this build cannot resolve.
const ICS_BAD_TZID_BODY: &str = r#"BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
DTSTART;TZID=W. Europe Standard Time:20261005T120000
DTEND;TZID=W. Europe Standard Time:20261005T130000
UID:windows-tz@example.com
SUMMARY:Windows zone name
END:VEVENT
END:VCALENDAR
"#;

/// An ICS body carrying a VTODO, which this build does not model.
const ICS_VTODO_BODY: &str = r#"BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VTODO
UID:todo-1@example.com
SUMMARY:Buy milk
END:VTODO
END:VCALENDAR
"#;

/// Route a request path to a canned body (JSON or XML). Returns the body text.
fn route(path: &str) -> String {
    if path.starts_with("/posts") {
        // Bare array — the real JSONPlaceholder shape; exercises `result_key`.
        serde_json::json!([
            {"userId": 1, "id": 1, "title": "first", "body": "hello"},
            {"userId": 2, "id": 2, "title": "second", "body": "world"},
        ])
        .to_string()
    } else if path.contains("/users/") {
        serde_json::json!([{"userId": 7, "id": 99, "title": "scoped", "body": "b"}]).to_string()
    } else if path.starts_with("/feed.atom") {
        ATOM_BODY.to_string()
    } else if path.starts_with("/feed.rss") {
        RSS_BODY.to_string()
    } else if path.starts_with("/feed.ics") {
        ics_body()
    } else if path.starts_with("/feed-badtzid.ics") {
        ICS_BAD_TZID_BODY.to_string()
    } else if path.starts_with("/feed-old.ics") {
        ics_old_body()
    } else if path.starts_with("/feed-vtodo.ics") {
        ICS_VTODO_BODY.to_string()
    } else {
        serde_json::json!([]).to_string()
    }
}

async fn start_mock() -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_bg = requests.clone();

    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => break,
            };
            let requests_bg = requests_bg.clone();
            tokio::spawn(async move {
                // Read the request head (until CRLFCRLF). GET has no body.
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    let n = match socket.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                requests_bg.lock().unwrap().push(head);

                let body = route(&path);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });

    MockServer {
        base_url: format!("http://{addr}"),
        requests,
    }
}

// ---------------------------------------------------------------------------
// Test token store (ToolSync without a cursor never touches it)
// ---------------------------------------------------------------------------

struct NoopTokenStore;

#[async_trait]
impl SyncTokenStore for NoopTokenStore {
    async fn load_token(&self, _: &str) -> holon_core::Result<Option<StreamPosition>> {
        Ok(None)
    }
    async fn save_token(&self, _: &str, _: StreamPosition) -> holon_core::Result<()> {
        Ok(())
    }
    async fn clear_all_tokens(&self) -> holon_core::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

fn surface_from(
    yaml: &str,
    entity: &str,
    lookup: &holon_mcp_client::integration_config::VarLookup<'_>,
) -> RestCallSurface {
    let cfg = IntegrationFileConfig::from_yaml(yaml).expect("sidecar parses");
    let mcp_cfg = cfg
        .into_mcp_config_with(entity.to_string(), lookup, &test_credential_root())
        .expect("into_mcp_config");
    match mcp_cfg.transport {
        McpTransport::Rest { manual, .. } => RestCallSurface::new(manual),
        other => panic!("expected rest transport, got {other:?}"),
    }
}

#[tokio::test]
async fn rest_transport_fetches_records_via_shared_sync_path() {
    let mock = start_mock().await;
    let yaml = format!(
        r#"
utcp:
  utcp_version: "1.1.3"
  manual_version: "1.0.0"
  tools:
    - name: list-posts
      tool_call_template:
        call_template_type: http
        url: {base}/posts
        http_method: GET
holon:
  tools:
    list-posts:
      result_key: posts
entities:
  jp_posts:
    id_column: id
    schema:
      - {{ name: id, sql_type: TEXT, primary_key: true }}
      - {{ name: userId, sql_type: INTEGER }}
      - {{ name: title, sql_type: TEXT }}
      - {{ name: body, sql_type: TEXT }}
    sync:
      list_tool: list-posts
      extract_path: posts
tools: {{}}
"#,
        base = mock.base_url
    );

    let cfg = IntegrationFileConfig::from_yaml(&yaml).expect("parse");
    let strategy = cfg.sidecar().entities["jp_posts"]
        .sync
        .as_ref()
        .expect("sync present")
        .into_strategy()
        .expect("strategy");

    let surface = surface_from(&yaml, "jsonplaceholder", &|_| None);
    let store = NoopTokenStore;

    let result = strategy
        .fetch_records(&surface, &store, "jsonplaceholder.jp_posts")
        .await
        .expect("fetch_records via rest transport");

    assert_eq!(result.records.len(), 2, "expected two posts");
    let ids: Vec<i64> = result
        .records
        .iter()
        .map(|r| r.get("id").and_then(|v| v.as_i64()).expect("id"))
        .collect();
    assert_eq!(ids, vec![1, 2]);
    assert_eq!(
        result.records[0].get("title").and_then(|v| v.as_str()),
        Some("first")
    );
    assert!(result.new_cursor.is_none());

    // The mock actually received a GET /posts.
    let reqs = mock.requests.lock().unwrap();
    assert!(
        reqs.iter().any(|r| r.starts_with("GET /posts")),
        "mock never saw GET /posts; saw {reqs:?}"
    );
}

async fn fetch_feed(
    format: &str,
    path: &str,
    base: &str,
) -> Vec<serde_json::Map<String, serde_json::Value>> {
    let yaml = format!(
        r#"
utcp:
  utcp_version: "1.1.3"
  manual_version: "1.0.0"
  tools:
    - name: list-feed
      tool_call_template:
        call_template_type: http
        url: {base}{path}
        http_method: GET
holon:
  tools:
    list-feed:
      format: {format}
      result_key: entries
entities:
  feed_items:
    id_column: id
    schema:
      - {{ name: id, sql_type: TEXT, primary_key: true }}
      - {{ name: title, sql_type: TEXT }}
      - {{ name: updated, sql_type: TEXT }}
      - {{ name: author, sql_type: TEXT }}
      - {{ name: link, sql_type: TEXT }}
      - {{ name: content, sql_type: TEXT }}
    sync:
      list_tool: list-feed
      extract_path: entries
tools: {{}}
"#
    );
    let cfg = IntegrationFileConfig::from_yaml(&yaml).expect("parse");
    let strategy = cfg.sidecar().entities["feed_items"]
        .sync
        .as_ref()
        .expect("sync")
        .into_strategy()
        .expect("strategy");
    let surface = surface_from(&yaml, "feed", &|_| None);
    strategy
        .fetch_records(&surface, &NoopTokenStore, "feed.feed_items")
        .await
        .expect("fetch feed")
        .records
}

/// The sidecar an ICS feed is driven through, carrying the columns the ICS
/// decoder emits.
fn ics_feed_yaml(base: &str, path: &str) -> String {
    format!(
        r#"
utcp:
  utcp_version: "1.1.3"
  manual_version: "1.0.0"
  tools:
    - name: list-feed
      tool_call_template:
        call_template_type: http
        url: {base}{path}
        http_method: GET
holon:
  tools:
    list-feed:
      format: ics
      result_key: entries
      ics_window:
        back: 30d
        forward: 365d
entities:
  ics_events:
    id_column: id
    schema:
      - {{ name: id, sql_type: TEXT, primary_key: true }}
      - {{ name: uid, sql_type: TEXT }}
      - {{ name: recurrence_id, sql_type: TEXT, nullable: true }}
      - {{ name: summary, sql_type: TEXT, nullable: true }}
      - {{ name: start, sql_type: TEXT, nullable: true }}
      - {{ name: end, sql_type: TEXT, nullable: true }}
      - {{ name: all_day, sql_type: INTEGER, nullable: true }}
      - {{ name: location, sql_type: TEXT, nullable: true }}
      - {{ name: description, sql_type: TEXT, nullable: true }}
      - {{ name: status, sql_type: TEXT, nullable: true }}
    sync:
      list_tool: list-feed
      extract_path: entries
tools: {{}}
"#
    )
}

/// Fetch an ICS feed through the real sync path, returning the Result rather
/// than panicking, so a missing codec reads as a failed assertion naming it
/// instead of a panic inside the harness.
async fn try_fetch_ics(
    path: &str,
    base: &str,
) -> anyhow::Result<Vec<serde_json::Map<String, serde_json::Value>>> {
    let yaml = ics_feed_yaml(base, path);
    let cfg = IntegrationFileConfig::from_yaml(&yaml)?;
    let strategy = cfg.sidecar().entities["ics_events"]
        .sync
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("the ICS sidecar declares no sync block"))?
        .into_strategy()?;
    let mcp_cfg = cfg.into_mcp_config_with(
        "ics_calendar".to_string(),
        &|_| None,
        &test_credential_root(),
    )?;
    let surface = match mcp_cfg.transport {
        McpTransport::Rest { manual, .. } => RestCallSurface::new(manual),
        other => anyhow::bail!("expected the rest transport, got {other:?}"),
    };
    Ok(strategy
        .fetch_records(&surface, &NoopTokenStore, "ics_calendar.ics_events")
        .await?
        .records)
}

/// The record whose `id` is `id`, if present.
fn record<'a>(
    records: &'a [serde_json::Map<String, serde_json::Value>],
    id: &str,
) -> Option<&'a serde_json::Map<String, serde_json::Value>> {
    records
        .iter()
        .find(|r| r.get("id").and_then(|v| v.as_str()) == Some(id))
}

/// The Google-shaped fixture decodes: recurrence expands, the EXDATE is
/// honored, the RECURRENCE-ID override stands in for its own occurrence, an
/// all-day event is distinguished, TEXT is unescaped and a folded line is
/// rejoined. Red before the `ics` codec exists: the sidecar refuses
/// `format: ics` as an unknown response format.
#[tokio::test]
async fn rest_transport_decodes_ics_feed_via_shared_sync_path() {
    let mock = start_mock().await;
    let records = try_fetch_ics("/feed.ics", &mock.base_url).await;
    assert!(
        records.is_ok(),
        "an `ics` response format must be a codec the sidecar can declare: {:?}",
        records.err()
    );
    let records = records.expect("checked above");

    // weekly-1 asks for three occurrences, one is EXDATEd out, and one is
    // replaced by its override. So TWO rows, not four: the EXDATE removed one
    // and the override did not add one.
    let weekly = records
        .iter()
        .filter(|r| r["uid"].as_str() == Some("weekly-1@example.com"))
        .count();
    assert_eq!(
        weekly, 2,
        "expected two surviving occurrences: {records:#?}"
    );

    // The first occurrence is keyed by its instant and carries the event's
    // length.
    let first_id = format!("weekly-1@example.com@{}T10:00:00Z", ics_day(0));
    let first =
        record(&records, &first_id).unwrap_or_else(|| panic!("{first_id} missing: {records:#?}"));
    assert_eq!(first["start"], format!("{}T10:00:00Z", ics_day(0)));
    assert_eq!(first["end"], format!("{}T11:00:00Z", ics_day(0)));
    assert_eq!(first["summary"], "Weekly sync");
    assert_eq!(first["status"], "CONFIRMED");
    assert_eq!(first["all_day"], 0);
    assert!(
        first.get("recurrence_id").is_none(),
        "a generated occurrence carries no recurrence_id"
    );
    // Escaped TEXT is unescaped.
    assert_eq!(first["description"], "Line one\nLine two, with comma");
    assert_eq!(first["location"], "Room 1; Building A");

    // The EXDATEd occurrence is absent.
    let exdated = format!("weekly-1@example.com@{}T10:00:00Z", ics_day(7));
    assert!(
        record(&records, &exdated).is_none(),
        "the EXDATE must remove its occurrence"
    );

    // The override stands in for its occurrence: the same key, carrying its own
    // moved times, so a moved instance shows the time it was moved TO.
    let overridden_id = format!("weekly-1@example.com@{}T10:00:00Z", ics_day(14));
    let overridden = record(&records, &overridden_id)
        .unwrap_or_else(|| panic!("{overridden_id} missing: {records:#?}"));
    assert_eq!(overridden["start"], format!("{}T14:00:00Z", ics_day(14)));
    assert_eq!(overridden["end"], format!("{}T15:30:00Z", ics_day(14)));
    assert_eq!(overridden["summary"], "Weekly sync (moved)");
    assert_eq!(
        overridden["recurrence_id"],
        format!("{}T10:00:00Z", ics_day(14))
    );

    assert_eq!(
        records.len(),
        4,
        "two weekly occurrences, one all-day and one UTC: {records:#?}"
    );

    // All-day: a date-only start, an exclusive end, all_day = 1. The date is
    // the one AS WRITTEN, which is why the fixture needs no zone for it.
    let allday = record(&records, "allday-1@example.com").expect("the all-day event");
    assert_eq!(allday["all_day"], 1);
    assert_eq!(allday["start"], ics_day(3));
    assert_eq!(allday["end"], ics_day(4));
    assert_eq!(
        allday["summary"],
        "All day event with a very long summary that an exporter will fold across two physical \
         lines",
        "a folded line must be rejoined"
    );

    // A UTC DATE-TIME keeps its instant.
    let utc = record(&records, "utc-1@example.com").expect("the UTC event");
    assert_eq!(utc["start"], format!("{}T12:00:00Z", ics_day(5)));
    assert_eq!(utc["all_day"], 0);

    let reqs = mock.requests.lock().unwrap();
    assert!(
        reqs.iter().any(|r| r.starts_with("GET /feed.ics")),
        "mock never saw GET /feed.ics; saw {reqs:?}"
    );
}

/// The window is the replica's BOUND, proved end to end: a one-off event from
/// over a year ago is not replicated, exactly as an expansion outside the
/// window is not.
#[tokio::test]
async fn a_one_off_event_outside_the_ics_window_is_not_replicated() {
    let mock = start_mock().await;
    let records = try_fetch_ics("/feed-old.ics", &mock.base_url)
        .await
        .expect("the feed decodes; it is the WINDOW that drops the row");
    assert!(
        records.is_empty(),
        "a one-off 400 days back is outside a 30d-back/365d-forward window: {records:#?}"
    );
}

/// A TZID this build cannot resolve fails the feed loudly, naming it. It is
/// never skipped: under replace-scope a skipped record reads as a deletion.
#[tokio::test]
async fn an_unresolvable_ics_tzid_fails_loud() {
    let mock = start_mock().await;
    let err = try_fetch_ics("/feed-badtzid.ics", &mock.base_url)
        .await
        .expect_err("an unresolvable TZID must fail the feed");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("W. Europe Standard Time"),
        "the refusal must name the TZID it could not resolve: {msg}"
    );
}

/// A VTODO is not modelled, so the feed fails loud rather than silently
/// dropping the component.
#[tokio::test]
async fn an_ics_vtodo_fails_loud() {
    let mock = start_mock().await;
    let err = try_fetch_ics("/feed-vtodo.ics", &mock.base_url)
        .await
        .expect_err("a VTODO must fail the feed");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("VTODO"),
        "the refusal must name the unmodelled component: {msg}"
    );
}

#[tokio::test]
async fn rest_transport_decodes_atom_feed_via_shared_sync_path() {
    let mock = start_mock().await;
    let records = fetch_feed("atom", "/feed.atom", &mock.base_url).await;
    assert_eq!(records.len(), 2, "expected two atom entries");
    assert_eq!(
        records[0].get("id").and_then(|v| v.as_str()),
        Some("urn:uuid:a1")
    );
    assert_eq!(
        records[0].get("title").and_then(|v| v.as_str()),
        Some("Atom one")
    );
    assert_eq!(
        records[0].get("author").and_then(|v| v.as_str()),
        Some("Ada")
    );
    assert_eq!(
        records[0].get("link").and_then(|v| v.as_str()),
        Some("https://example.com/a1")
    );
    assert_eq!(
        records[0].get("content").and_then(|v| v.as_str()),
        Some("Body A")
    );
    // Second entry falls back to <summary>.
    assert_eq!(
        records[1].get("content").and_then(|v| v.as_str()),
        Some("Summary B")
    );
}

#[tokio::test]
async fn rest_transport_decodes_rss_feed_via_shared_sync_path() {
    let mock = start_mock().await;
    let records = fetch_feed("rss", "/feed.rss", &mock.base_url).await;
    assert_eq!(records.len(), 1, "expected one rss item");
    assert_eq!(records[0].get("id").and_then(|v| v.as_str()), Some("r-1"));
    assert_eq!(
        records[0].get("title").and_then(|v| v.as_str()),
        Some("RSS one")
    );
    assert_eq!(
        records[0].get("link").and_then(|v| v.as_str()),
        Some("https://example.com/r1")
    );
    assert_eq!(
        records[0].get("content").and_then(|v| v.as_str()),
        Some("RSS body one")
    );
}

#[tokio::test]
async fn rest_transport_sends_auth_header_and_fills_path_placeholder() {
    let mock = start_mock().await;
    // Secret referenced by env name only — never inlined.
    // SAFETY: single-threaded test setup before any concurrent env access.
    unsafe {
        std::env::set_var("REST_TEST_TOKEN", "s3cr3t");
    }
    let yaml = format!(
        r#"
utcp:
  utcp_version: "1.1.3"
  manual_version: "1.0.0"
  tools:
    - name: user-posts
      tool_call_template:
        call_template_type: http
        url: {base}/users/{{userId}}/posts
        http_method: GET
holon:
  auth:
    header: Authorization
    value: "Bearer ${{REST_TEST_TOKEN}}"
entities: {{}}
tools: {{}}
"#,
        base = mock.base_url
    );

    let surface = surface_from(
        &yaml,
        "scoped",
        &holon_mcp_client::integration_config::env_var_lookup,
    );

    // Drive call_tool directly through the McpCallSurface seam.
    use holon_mcp_client::mcp_call_surface::McpCallSurface;
    use rmcp::model::CallToolRequestParam;
    let mut args = serde_json::Map::new();
    args.insert("userId".into(), serde_json::json!("7"));
    let out = surface
        .call_tool(CallToolRequestParam {
            name: "user-posts".into(),
            arguments: Some(args),
        })
        .await
        .expect("call_tool");
    let structured = out.structured_content.expect("structured content");
    // No result_key -> body passed through as a bare array.
    assert!(structured.is_array());

    let reqs = mock.requests.lock().unwrap();
    let head = reqs
        .iter()
        .find(|r| r.starts_with("GET /users/7/posts"))
        .unwrap_or_else(|| panic!("path placeholder not filled; saw {reqs:?}"));
    assert!(
        head.contains("authorization: Bearer s3cr3t")
            || head.contains("Authorization: Bearer s3cr3t"),
        "auth header missing; head was:\n{head}"
    );
}

#[tokio::test]
async fn rest_transport_read_resource_fails_loud() {
    let mock = start_mock().await;
    let yaml = format!(
        "utcp:\n  utcp_version: \"1.1.3\"\n  manual_version: \"1.0.0\"\n  tools:\n    - name: \
             x\n      tool_call_template:\n        call_template_type: http\n        url: \
             {base}/posts\n        http_method: GET\nentities: {{}}\ntools: {{}}\n",
        base = mock.base_url
    );
    let surface = surface_from(&yaml, "p", &|_| None);
    use holon_mcp_client::mcp_call_surface::McpCallSurface;
    use rmcp::model::ReadResourceRequestParam;
    let err = surface
        .read_resource(ReadResourceRequestParam {
            uri: "foo://bar".into(),
        })
        .await
        .expect_err("read_resource must fail on rest transport");
    assert!(
        err.to_string().contains("does not support MCP resources"),
        "unexpected error: {err}"
    );
}

#[test]
fn shipped_jsonplaceholder_sidecar_parses_as_rest() {
    // The committed example file is a valid rest-transport sidecar.
    let path = format!(
        "{}/../../assets/integrations/jsonplaceholder.yaml",
        std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time")
    );
    let yaml = std::fs::read_to_string(path).expect("read jsonplaceholder.yaml");
    let cfg = IntegrationFileConfig::from_yaml(&yaml).expect("example parses");
    let mcp_cfg = cfg
        .into_mcp_config("jsonplaceholder".to_string(), &test_credential_root())
        .expect("into_mcp_config");
    match mcp_cfg.transport {
        McpTransport::Rest {
            manual,
            poll_interval,
        } => {
            let call = manual.calls.get("list-posts").expect("list-posts declared");
            assert_eq!(call.url, "https://jsonplaceholder.typicode.com/posts");
            // Shipped example sets no poll_interval → resolves to the 300s
            // default.
            assert!(poll_interval.is_none());
        }
        other => panic!("expected rest transport, got {other:?}"),
    }
}

#[test]
fn unknown_transport_field_is_rejected() {
    // deny_unknown_fields: a typo'd transport key fails loud at parse.
    let yaml = "transport:\n  htttp:\n    uri: x\nentities: {}\ntools: {}\n";
    let err = IntegrationFileConfig::from_yaml(yaml).unwrap_err();
    assert!(err.to_string().contains("htttp") || err.to_string().contains("unknown field"));
}

#[test]
fn rest_poll_interval_parses() {
    // The manual-wide default cadence parses (humantime string) and threads
    // onto the resolved transport variant.
    let yaml = r#"
utcp:
  utcp_version: "1.1.3"
  manual_version: "1.0.0"
  tools:
    - name: x
      tool_call_template:
        call_template_type: http
        url: https://x/p
        http_method: GET
holon:
  poll_interval: 90s
entities: {}
tools: {}
"#;
    let cfg = IntegrationFileConfig::from_yaml(yaml).expect("parse");
    let mcp_cfg = cfg
        .into_mcp_config("p".to_string(), &test_credential_root())
        .expect("into_mcp_config");
    match mcp_cfg.transport {
        McpTransport::Rest { poll_interval, .. } => {
            assert_eq!(
                poll_interval.expect("poll_interval set").duration(),
                std::time::Duration::from_secs(90)
            );
        }
        other => panic!("expected rest transport, got {other:?}"),
    }
}

#[test]
fn unknown_field_under_holon_is_rejected() {
    // deny_unknown_fields on HolonSection: a typo under `holon:` fails loud at
    // parse rather than being silently ignored.
    let yaml = "utcp:\n  utcp_version: \"1.1.3\"\n  manual_version: \"1.0.0\"\n  tools: \
                     []\nholon:\n  poll_intervall: 90s\nentities: {}\ntools: {}\n";
    let err = IntegrationFileConfig::from_yaml(yaml).unwrap_err();
    assert!(
        err.to_string().contains("poll_intervall") || err.to_string().contains("unknown field"),
        "unexpected error: {err}"
    );
}

// ---------------------------------------------------------------------------
// Controllable mock + counting cache: end-to-end poll-runner drive
// ---------------------------------------------------------------------------

/// Mutable server state so a test can swap the response body and force a 500 to
/// prove the poll loop's failure survival and mirror-reuse (no re-apply when
/// nothing changed).
struct MockState {
    body: String,
    force_500: bool,
}

struct ControlledMock {
    base_url: String,
    state: Arc<Mutex<MockState>>,
}

impl ControlledMock {
    fn set_body(&self, body: impl Into<String>) {
        self.state.lock().unwrap().body = body.into();
    }
    fn set_force_500(&self, on: bool) {
        self.state.lock().unwrap().force_500 = on;
    }
}

async fn start_controlled_mock(initial_body: impl Into<String>) -> ControlledMock {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let state = Arc::new(Mutex::new(MockState {
        body: initial_body.into(),
        force_500: false,
    }));
    let state_bg = state.clone();

    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => break,
            };
            let state_bg = state_bg.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    let n = match socket.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let (body, force_500) = {
                    let s = state_bg.lock().unwrap();
                    (s.body.clone(), s.force_500)
                };
                let response = if force_500 {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: \
                     close\r\n\r\n"
                        .to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                         {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });

    ControlledMock {
        base_url: format!("http://{addr}"),
        state,
    }
}

/// An in-memory `EntityCache` that also counts `apply_batch` invocations, so a
/// test can prove (a) the initial sync applies once, (b) an unchanged poll does
/// NOT re-apply (mirror-reuse), and (c) a changed poll applies exactly the
/// delta. Rows are keyed by a canonicalized entity URI so create/update/delete
/// stay consistent with the engine's mirror.
struct CountingCache {
    rows: Mutex<HashMap<String, DynamicEntity>>,
    apply_batch_calls: AtomicUsize,
    id_col: String,
}

impl CountingCache {
    fn new(id_col: &str) -> Self {
        Self {
            rows: Mutex::new(HashMap::new()),
            apply_batch_calls: AtomicUsize::new(0),
            id_col: id_col.to_string(),
        }
    }

    fn apply_batch_calls(&self) -> usize {
        self.apply_batch_calls.load(SeqCst)
    }

    fn len(&self) -> usize {
        self.rows.lock().unwrap().len()
    }

    fn title_of(&self, canonical_id: &str) -> Option<String> {
        self.rows
            .lock()
            .unwrap()
            .get(canonical_id)
            .and_then(|e| e.get("title"))
            .and_then(|v| v.as_string().map(String::from))
    }

    /// Canonical key from a raw (already scheme-prefixed) id string.
    fn key_from_raw(raw: &str) -> String {
        // ALLOW(entity_uri_from_raw): test cache keying mirrors the sync engine
        EntityUri::from_raw(raw).to_string()
    }

    fn key_of_entity(&self, e: &DynamicEntity) -> String {
        let raw = match e.get(&self.id_col) {
            // The sync engine always writes the id column as a scheme-prefixed
            // string (see `record_to_entity`), so this is the only live arm.
            Some(Value::String(s)) => s.clone(),
            other => panic!(
                "entity id column '{}' is not a prefixed string: {other:?}",
                self.id_col
            ),
        };
        Self::key_from_raw(&raw)
    }
}

#[async_trait]
impl DataSource<DynamicEntity> for CountingCache {
    async fn get_all(&self) -> holon_core::Result<Vec<DynamicEntity>> {
        Ok(self.rows.lock().unwrap().values().cloned().collect())
    }
    async fn get_by_id(&self, id: &str) -> holon_core::Result<Option<DynamicEntity>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .get(&Self::key_from_raw(id))
            .cloned())
    }
}

#[async_trait]
impl EntityCache<DynamicEntity> for CountingCache {
    async fn get_all_ids(&self) -> holon_core::Result<Vec<EntityUri>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .map(|e| self.key_of_entity(e))
            // ALLOW(entity_uri_from_raw): canonical key round-trips to a URI
            .map(|k| EntityUri::from_raw(&k))
            .collect())
    }

    async fn apply_batch(
        &self,
        changes: &[Change<DynamicEntity>],
        // ALLOW(unused_param): trait-required by EntityCache; test cache stores
        // no token.
        _sync_token: Option<&SyncTokenUpdate>,
    ) -> holon_core::Result<()> {
        self.apply_batch_calls.fetch_add(1, SeqCst);
        let mut rows = self.rows.lock().unwrap();
        for change in changes {
            match change {
                Change::Created { data, .. } => {
                    rows.insert(self.key_of_entity(data), data.clone());
                }
                Change::Updated { id, data, .. } => {
                    rows.insert(Self::key_from_raw(id), data.clone());
                }
                Change::Deleted { id, .. } => {
                    rows.remove(&Self::key_from_raw(id));
                }
                Change::FieldsChanged { .. } => {
                    unreachable!("mcp sync never emits FieldsChanged")
                }
            }
        }
        Ok(())
    }

    async fn upsert(&self, item: &DynamicEntity) -> holon_core::Result<()> {
        self.rows
            .lock()
            .unwrap()
            .insert(self.key_of_entity(item), item.clone());
        Ok(())
    }

    async fn delete(&self, id: &str) -> holon_core::Result<()> {
        self.rows.lock().unwrap().remove(&Self::key_from_raw(id));
        Ok(())
    }
}

fn posts_body(first_title: &str) -> String {
    serde_json::json!([
        {"userId": 1, "id": 1, "title": first_title, "body": "hello"},
        {"userId": 2, "id": 2, "title": "second", "body": "world"},
    ])
    .to_string()
}

fn poll_runner_yaml(base: &str) -> String {
    format!(
        r#"
utcp:
  utcp_version: "1.1.3"
  manual_version: "1.0.0"
  tools:
    - name: list-posts
      tool_call_template:
        call_template_type: http
        url: {base}/posts
        http_method: GET
holon:
  tools:
    list-posts:
      result_key: posts
entities:
  jp_posts:
    id_column: id
    schema:
      - {{ name: id, sql_type: TEXT, primary_key: true }}
      - {{ name: userId, sql_type: INTEGER }}
      - {{ name: title, sql_type: TEXT }}
      - {{ name: body, sql_type: TEXT }}
    sync:
      list_tool: list-posts
      extract_path: posts
tools: {{}}
"#
    )
}

/// Poll every 10ms until `cond` holds or the deadline passes; returns whether
/// it held. Real time (the RestCallSurface does real socket IO).
async fn wait_until<F: Fn() -> bool>(cond: F) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    cond()
}

#[tokio::test]
async fn rest_poll_runner_syncs_reuses_mirror_and_survives_failure() {
    let mock = start_controlled_mock(posts_body("first")).await;
    let yaml = poll_runner_yaml(&mock.base_url);

    let cfg = IntegrationFileConfig::from_yaml(&yaml).expect("parse cfg");
    let strategy = cfg.sidecar().entities["jp_posts"]
        .sync
        .as_ref()
        .expect("sync present")
        .into_strategy()
        .expect("strategy");
    let sidecar: McpSidecar = serde_yaml::from_str(&yaml).expect("parse sidecar");

    let manual = match cfg
        .into_mcp_config_with("jp".to_string(), &|_| None, &test_credential_root())
        .expect("into_mcp_config")
        .transport
    {
        McpTransport::Rest { manual, .. } => manual,
        other => panic!("expected rest transport, got {other:?}"),
    };
    let surface: Arc<dyn McpCallSurface> = Arc::new(RestCallSurface::new(manual));

    let cache = Arc::new(CountingCache::new("id"));
    let mut caches: HashMap<String, Arc<dyn EntityCache<DynamicEntity>>> = HashMap::new();
    caches.insert("jp_posts".to_string(), cache.clone());
    let mut strategies: HashMap<String, Box<dyn holon_mcp_client::SyncStrategy>> = HashMap::new();
    strategies.insert("jp_posts".to_string(), strategy);

    let engine = Arc::new(McpSyncEngine::new(
        surface,
        None,
        strategies,
        caches,
        Arc::new(NoopTokenStore),
        "jp".to_string(),
        sidecar.clone(),
        Vec::new(),
        None,
    ));

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<SyncEvent>();
    let _loop = spawn_sync_event_loop(
        rx,
        // The `rest` transport has no peer, so no inbound notices.
        None,
        engine.clone(),
        SyncGate::opened(),
        SyncLoopTuning::test(),
    );

    // Canonical ids for post 1 / 2 under the "jp_posts" scheme.
    let scheme = sidecar.prefixed_name("jp_posts").as_str().to_string();
    let id1 = CountingCache::key_from_raw(&format!("{scheme}:1"));

    // T1: initial full sync — 2 posts land via exactly one apply_batch.
    tx.send(SyncEvent::SyncAll).unwrap();
    assert!(
        wait_until(|| cache.apply_batch_calls() == 1 && cache.len() == 2).await,
        "initial sync should apply once and land 2 rows (applies={}, len={})",
        cache.apply_batch_calls(),
        cache.len()
    );
    assert_eq!(cache.title_of(&id1).as_deref(), Some("first"));

    // T2: unchanged body → the mirror diff is empty → NO re-apply.
    tx.send(SyncEvent::PollTick("jp_posts".into())).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(
        cache.apply_batch_calls(),
        1,
        "unchanged poll must not re-apply (mirror reuse)"
    );

    // T2b: body changed → exactly the delta (one Updated) applies.
    mock.set_body(posts_body("first-EDITED"));
    tx.send(SyncEvent::PollTick("jp_posts".into())).unwrap();
    assert!(
        wait_until(|| cache.apply_batch_calls() == 2).await,
        "changed poll should apply the delta (applies={})",
        cache.apply_batch_calls()
    );
    assert_eq!(cache.title_of(&id1).as_deref(), Some("first-EDITED"));
    assert_eq!(cache.len(), 2, "an update must not change row count");

    // T3: forced 500 → fetch fails, applies unchanged, loop SURVIVES.
    mock.set_force_500(true);
    tx.send(SyncEvent::PollTick("jp_posts".into())).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(
        cache.apply_batch_calls(),
        2,
        "a 500 must not apply anything"
    );

    // Restore 200 with a fresh delta → the next tick lands (loop alive).
    mock.set_force_500(false);
    mock.set_body(posts_body("first-RECOVERED"));
    tx.send(SyncEvent::PollTick("jp_posts".into())).unwrap();
    assert!(
        wait_until(|| cache.apply_batch_calls() == 3).await,
        "loop must survive the 500 and apply the next delta (applies={})",
        cache.apply_batch_calls()
    );
    assert_eq!(cache.title_of(&id1).as_deref(), Some("first-RECOVERED"));
}

// ---------------------------------------------------------------------------
// An empty answer empties the rows only when the service says "nothing"
// ---------------------------------------------------------------------------

/// One way an answer of the drawn mail service is broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Broken {
    /// `{"error":{"code":500}}` with status 200.
    ErrorObject,
    /// `{"resultSizeEstimate":0,"nextPageToken":"x"}`.
    ProofWithToken,
    /// `{"resultSizeEstimate":3}`: no list, and the estimate says there is
    /// mail.
    NonZeroEstimate,
    /// The proof field with a value of another type.
    ProofOfOtherType,
    /// `{"threads":null}`.
    NullList,
    /// The list key holds a string.
    ListOfOtherType,
}

/// One read of the mail service: the unread mails it holds, how it pages
/// them, and whether one of its pages is broken.
#[derive(Debug, Clone)]
struct Round {
    mails: std::collections::BTreeSet<u8>,
    page_size: usize,
    /// "Nothing" answered as `{"threads":[]}` instead of without the list.
    empty_as_list: bool,
    /// A page full to its size is followed by one more page that holds only
    /// the proof of "nothing".
    trailing_proof_page: bool,
    /// The broken form and the page it replaces (taken modulo the page count).
    broken: Option<(Broken, usize)>,
}

#[derive(Debug, Clone)]
struct InboxCase {
    /// The calls keep the shipped `empty_when`; without it, no proof counts.
    declared: bool,
    rounds: Vec<Round>,
}

impl Round {
    /// The pages of a good answer, for the list under `key`.
    fn good_pages(
        &self,
        key: &str,
        record: &dyn Fn(u8) -> serde_json::Value,
    ) -> Vec<serde_json::Value> {
        let mails: Vec<u8> = self.mails.iter().copied().collect();
        let nothing = || {
            if self.empty_as_list {
                serde_json::json!({ key: [], "resultSizeEstimate": 0 })
            } else {
                serde_json::json!({ "resultSizeEstimate": 0 })
            }
        };
        if mails.is_empty() {
            return vec![nothing()];
        }
        let chunks: Vec<&[u8]> = mails.chunks(self.page_size).collect();
        let full_last = chunks.last().is_some_and(|c| c.len() == self.page_size);
        let mut pages: Vec<serde_json::Value> = chunks
            .iter()
            .map(|c| {
                serde_json::json!({
                    key: c.iter().map(|m| record(*m)).collect::<Vec<_>>(),
                    "resultSizeEstimate": mails.len(),
                })
            })
            .collect();
        if self.trailing_proof_page && full_last {
            pages.push(serde_json::json!({ "resultSizeEstimate": 0 }));
        }
        let n = pages.len();
        for (i, page) in pages.iter_mut().enumerate() {
            if i + 1 < n {
                page["nextPageToken"] = serde_json::json!((i + 1).to_string());
            }
        }
        pages
    }

    fn pages(&self, key: &str, record: &dyn Fn(u8) -> serde_json::Value) -> Vec<serde_json::Value> {
        let mut pages = self.good_pages(key, record);
        if let Some((form, at)) = self.broken {
            let at = at % pages.len();
            let next = pages[at].get("nextPageToken").cloned();
            let mut bad = match form {
                Broken::ErrorObject => serde_json::json!({ "error": { "code": 500 } }),
                Broken::ProofWithToken => {
                    serde_json::json!({ "resultSizeEstimate": 0, "nextPageToken": "x" })
                }
                Broken::NonZeroEstimate => serde_json::json!({ "resultSizeEstimate": 3 }),
                Broken::ProofOfOtherType => serde_json::json!({ "resultSizeEstimate": "0" }),
                Broken::NullList => serde_json::json!({ key: null, "resultSizeEstimate": 0 }),
                Broken::ListOfOtherType => {
                    serde_json::json!({ key: "x", "resultSizeEstimate": 0 })
                }
            };
            if let (Some(next), None) = (next, bad.get("nextPageToken")) {
                bad["nextPageToken"] = next;
            }
            if form == Broken::ProofWithToken {
                // The token leads to a real page, so a client that follows it
                // instead of refusing this one reads to the end without error.
                bad["nextPageToken"] = serde_json::json!((at + 1).to_string());
                if at + 1 == pages.len() {
                    pages.push(serde_json::json!({ key: [], "resultSizeEstimate": 0 }));
                }
            }
            pages[at] = bad;
        }
        pages
    }

    /// The read succeeds exactly when every page is understood.
    fn understood(&self, declared: bool) -> bool {
        let pages = self.good_pages("k", &|m| serde_json::json!(m));
        let proof_only = pages.iter().any(|p| p.get("k").is_none());
        self.broken.is_none() && (declared || !proof_only)
    }
}

/// The served pages of the current round, per path.
type InboxPages = Arc<Mutex<HashMap<String, Vec<serde_json::Value>>>>;

/// A local mail service: answers `GET <path>?…&pageToken=<i>` with page `i`
/// of the pages set for `<path>`.
async fn start_inbox_mock(pages: InboxPages) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let pages = pages.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = socket.read(&mut tmp).await.expect("read request");
                    assert!(n > 0, "request ended before its head");
                    buf.extend_from_slice(&tmp[..n]);
                }
                let head = String::from_utf8_lossy(&buf);
                let target = head.split_whitespace().nth(1).expect("request target");
                let url = url::Url::parse(&format!("http://mock{target}")).expect("target url");
                let page: usize = url
                    .query_pairs()
                    .find(|(k, _)| k == "pageToken")
                    .map_or(0, |(_, v)| v.parse().expect("a page token this mock gave"));
                let body = pages.lock().unwrap()[url.path()][page].to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.expect("write");
            });
        }
    });
    format!("http://{addr}")
}

/// The shipped Gmail file, pointed at `base`, without its login. `declared`
/// false strips `empty_when` from both calls.
fn shipped_gmail_against(base: &str, declared: bool) -> String {
    let yaml = holon_mcp_client::bundled_sidecar("gmail")
        .expect("gmail is shipped")
        .yaml
        .replace("https://gmail.googleapis.com", base);
    let mut doc: serde_yaml::Value = serde_yaml::from_str(&yaml).expect("gmail.yaml parses");
    let holon = doc["holon"].as_mapping_mut().expect("holon block");
    holon.remove("auth").expect("gmail.yaml declares its login");
    for call in ["list-unread-threads", "list-unread-messages"] {
        let pg = holon["tools"][call]["pagination"]
            .as_mapping_mut()
            .expect("paged call");
        assert!(pg.contains_key("empty_when"), "{call} declares empty_when");
        if !declared {
            pg.remove("empty_when");
        }
    }
    serde_yaml::to_string(&doc).expect("yaml")
}

const THREADS_PATH: &str = "/gmail/v1/users/me/threads";
const MESSAGES_PATH: &str = "/gmail/v1/users/me/messages";

#[derive(Default)]
struct InboxCounts {
    some_to_none: usize,
    none_to_some: usize,
    none_twice: usize,
    proof_on_later_page: usize,
    broken: HashMap<Broken, usize>,
}

impl InboxCounts {
    fn tally(&mut self, case: &InboxCase) {
        let mut before: Option<bool> = None;
        for r in &case.rounds {
            let none = r.mails.is_empty();
            match before {
                Some(false) if none => self.some_to_none += 1,
                Some(true) if none => self.none_twice += 1,
                Some(true) => self.none_to_some += 1,
                _ => {}
            }
            if r.trailing_proof_page && !none && r.mails.len() % r.page_size == 0 {
                self.proof_on_later_page += 1;
            }
            if let Some((form, _)) = r.broken {
                *self.broken.entry(form).or_default() += 1;
            }
            if r.understood(case.declared) {
                before = Some(none);
            }
        }
    }

    fn assert_none_zero(&self) {
        let all = [
            ("some to none", self.some_to_none),
            ("none to some", self.none_to_some),
            ("none twice", self.none_twice),
            ("proof on a later page", self.proof_on_later_page),
        ];
        for (name, n) in all {
            println!("count {name}: {n}");
            assert!(n > 0, "no round drew: {name}");
        }
        for form in [
            Broken::ErrorObject,
            Broken::ProofWithToken,
            Broken::NonZeroEstimate,
            Broken::ProofOfOtherType,
            Broken::NullList,
            Broken::ListOfOtherType,
        ] {
            let n = self.broken.get(&form).copied().unwrap_or(0);
            println!("count broken {form:?}: {n}");
            assert!(n > 0, "no round drew the broken form {form:?}");
        }
    }
}

/// After an understood answer the rows equal the service's mails; after any
/// other answer the read is an error and the rows stay as they were.
fn run_inbox_case(case: &InboxCase) -> Result<(), proptest::test_runner::TestCaseError> {
    use proptest::prop_assert;
    use proptest::prop_assert_eq;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let pages: InboxPages = Arc::new(Mutex::new(HashMap::new()));
        let base = start_inbox_mock(pages.clone()).await;
        let yaml = shipped_gmail_against(&base, case.declared);
        let cfg = IntegrationFileConfig::from_yaml(&yaml).expect("parse gmail");
        let sidecar = cfg.sidecar().clone();
        let manual = match cfg
            .into_mcp_config_with("gmail".into(), &|_| None, &test_credential_root())
            .expect("into_mcp_config")
            .transport
        {
            McpTransport::Rest { manual, .. } => manual,
            other => panic!("expected rest transport, got {other:?}"),
        };
        let entities = [("thread", THREADS_PATH), ("message", MESSAGES_PATH)];
        let mut caches: HashMap<String, Arc<dyn EntityCache<DynamicEntity>>> = HashMap::new();
        let mut strategies: HashMap<String, Box<dyn holon_mcp_client::SyncStrategy>> =
            HashMap::new();
        let mut counting = HashMap::new();
        for (entity, _) in entities {
            let cache = Arc::new(CountingCache::new("id"));
            caches.insert(entity.into(), cache.clone());
            counting.insert(entity, cache);
            strategies.insert(
                entity.into(),
                sidecar.entities[entity]
                    .sync
                    .as_ref()
                    .expect("sync")
                    .into_strategy()
                    .expect("strategy"),
            );
        }
        let engine = McpSyncEngine::new(
            Arc::new(RestCallSurface::new(manual)),
            None,
            strategies,
            caches,
            Arc::new(NoopTokenStore),
            "gmail".into(),
            sidecar.clone(),
            Vec::new(),
            None,
        );
        let ids_of = |entity: &str| -> std::collections::BTreeSet<String> {
            counting[entity].rows.lock().unwrap().keys().cloned().collect()
        };
        let want_of = |entity: &str, mails: &std::collections::BTreeSet<u8>| {
            let scheme = sidecar.prefixed_name(entity).as_str().to_string();
            mails
                .iter()
                .map(|m| CountingCache::key_from_raw(&format!("{scheme}:m{m}")))
                .collect::<std::collections::BTreeSet<_>>()
        };

        for (i, round) in case.rounds.iter().enumerate() {
            {
                let mut served = pages.lock().unwrap();
                served.insert(
                    THREADS_PATH.into(),
                    round.pages("threads", &|m| {
                        serde_json::json!({ "id": format!("m{m}"), "snippet": "s", "historyId": "1" })
                    }),
                );
                served.insert(
                    MESSAGES_PATH.into(),
                    round.pages("messages", &|m| {
                        serde_json::json!({ "id": format!("m{m}"), "threadId": format!("m{m}") })
                    }),
                );
            }
            for (entity, _) in entities {
                let before = ids_of(entity);
                let outcome = engine.sync_entity_by_name(entity).await;
                if round.understood(case.declared) {
                    prop_assert!(outcome.is_ok(), "round {i} {entity}: {outcome:?}");
                    prop_assert_eq!(ids_of(entity), want_of(entity, &round.mails), "round {} {}", i, entity);
                } else {
                    prop_assert!(outcome.is_err(), "round {i} {entity}: a broken answer was taken");
                    prop_assert_eq!(ids_of(entity), before, "round {} {}: rows changed", i, entity);
                }
            }
        }
        Ok(())
    })
}

fn inbox_round() -> impl proptest::strategy::Strategy<Value = Round> {
    use proptest::prelude::*;
    let broken = prop_oneof![
        Just(Broken::ErrorObject),
        Just(Broken::ProofWithToken),
        Just(Broken::NonZeroEstimate),
        Just(Broken::ProofOfOtherType),
        Just(Broken::NullList),
        Just(Broken::ListOfOtherType),
    ];
    (
        prop_oneof![
            1 => proptest::collection::btree_set(0u8..8, 1..6),
            1 => Just(std::collections::BTreeSet::new()),
        ],
        1usize..4,
        any::<bool>(),
        any::<bool>(),
        proptest::option::weighted(0.3, (broken, 0usize..3)),
    )
        .prop_map(
            |(mails, page_size, empty_as_list, trailing_proof_page, broken)| Round {
                mails,
                page_size,
                empty_as_list,
                trailing_proof_page,
                broken,
            },
        )
}

#[test]
fn an_empty_answer_empties_the_rows_only_when_the_service_says_nothing() {
    use proptest::prelude::*;
    let one = |m: u8| Round {
        mails: [m].into(),
        page_size: 2,
        empty_as_list: false,
        trailing_proof_page: false,
        broken: None,
    };
    let none = Round {
        mails: Default::default(),
        ..one(0)
    };
    let broken = |form| Round {
        broken: Some((form, 0)),
        ..one(1)
    };
    let fixed = [
        // One thread and one message, then `{"resultSizeEstimate":0}`.
        InboxCase {
            declared: true,
            rounds: vec![one(1), none.clone()],
        },
        // The broken forms, each after one mail.
        InboxCase {
            declared: true,
            rounds: vec![
                one(1),
                broken(Broken::ErrorObject),
                broken(Broken::ProofWithToken),
                broken(Broken::NonZeroEstimate),
                broken(Broken::NullList),
            ],
        },
        // A last page without a list after a full page.
        InboxCase {
            declared: true,
            rounds: vec![Round {
                mails: [1, 2].into(),
                trailing_proof_page: true,
                ..one(0)
            }],
        },
        // Without the declaration "nothing" is not understood.
        InboxCase {
            declared: false,
            rounds: vec![one(1), none],
        },
    ];
    let mut counts = InboxCounts::default();
    for case in &fixed {
        counts.tally(case);
        if let Err(e) = run_inbox_case(case) {
            panic!("fixed case {case:?}: {e}");
        }
    }
    let strategy = (
        proptest::prop_oneof![4 => Just(true), 1 => Just(false)],
        proptest::collection::vec(inbox_round(), 1..6),
    )
        .prop_map(|(declared, rounds)| InboxCase { declared, rounds });
    let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases: 48,
        ..proptest::test_runner::Config::default()
    });
    let counts = std::cell::RefCell::new(counts);
    runner
        .run(&strategy, |case| {
            counts.borrow_mut().tally(&case);
            run_inbox_case(&case)
        })
        .unwrap_or_else(|e| panic!("{e}"));
    counts.borrow().assert_none_zero();
}
