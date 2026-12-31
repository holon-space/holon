# Connectors: external systems as Layer-1 replicas

This directory holds **integration sidecars** — declarative YAML files, one per
external system, that turn a third-party API into a first-class part of the
Holon block graph. A sidecar is the *only* surface for wiring an external system
in: there is no per-integration Rust (`holon-todoist`, a bespoke REST client, a
hand-written sync provider). Drop a `*.yaml` here (in production,
`~/.config/holon/integrations/`) and the generic connector engine
(`holon-mcp-client`) instantiates the replica.

This is the concrete realization of **Model.md Layer 1** ("the outside world as
replicas") and the `mcp-yaml-sidecars` directive: *MCP clients = declarative
YAML sidecars only.*

**Three independent axes.** *Presence* — whether a build ships the sidecar at
all — is settled here, at compile time: every sidecar in this directory is
compiled into the binary (`crates/holon-mcp-client/src/bundled_sidecars.rs`), and
nothing on disk can introduce a provider the build does not ship. *Enablement*
(the user turned it on) and *configuration* (credentials exist) are user state,
stored per provider in `~/.config/holon/integrations/<provider>.state.toml`
beside the sidecar and read through `holon_mcp_client::IntegrationConfigStore`,
which hands consumers a signal rather than the file. A state file records where
credentials LIVE — an env var, a 0600 file, a keychain entry — never a secret
value.

**The state file is the switch.** An integration runs iff it is bundled AND its
state says `enabled = true`. Copying a `*.yaml` into
`~/.config/holon/integrations/` enables nothing. To switch one on:

```sh
scripts/holon-integration-enable.sh todoist
```

(the script refuses a name this build does not ship, and honours
`HOLON_MCP_INTEGRATIONS_DIR`) — or write the file by hand, ALL of it, since a
partial file is rejected:

```toml
# ~/.config/holon/integrations/todoist.state.toml
schema_version = 1
enabled = true

[configuration]
status = "unconfigured"
```

Every file in that directory that ends up enabling nothing — a `*.yaml` for a
provider that is off or for a name this build does not ship, or a
`*.state.toml` for a name it does not ship — is disclosed at boot with a WARN
and a toast naming the command that would switch it on. The `.toml` extension keeps state
out of the `*.yaml` scan.

**An installed file supplies content, not the schema.** For a provider the build
ships, an installed `*.yaml` overrides the bundled content only when its
`schema_version` matches the running build's `SIDECAR_SCHEMA_VERSION`. Otherwise
the bundled copy runs and the app discloses which installed file was ignored and
why — a copy taken before a format requirement landed can no longer silently
outrank the sidecar the engine was built against. Bump `SIDECAR_SCHEMA_VERSION`
(and every file here) whenever a requirement lands that an older sidecar does
not satisfy.

> Scope note: connectors today are **read-into-the-graph** replicas plus
> **explicitly-declared write tools** for MCP transports. General bidirectional
> sync with **leases / lease-governed external effects** (ADR 0024 Phase 4
> taxonomy) is an **open question** and out of scope — see
> [Open questions](#open-questions).

---

## 1. The mental model

An external system becomes a **replica**: a set of **entities** (resource kinds)
that project into **block-shaped rows** in Turso cache tables, kept fresh by a
**sync policy**, and mutated (where supported) by mapping intents onto the
provider's **tools**. Three mappings define a connector:

| Mapping | Sidecar section | Produces |
|---|---|---|
| **resource → block shape** | `entities.<name>.schema` | a typed cache table + a Holon entity type (a block shape) |
| **op → tool call** | `tools.<name>` | a user-invocable action mapped to a provider tool |
| **sync policy** | `entities.<name>.sync` (+ `views`) | how/when rows are fetched and derived |

The engine is **transport-plural**: the same fetch/extract/map/cache pipeline
runs behind one seam (`McpCallSurface`: `call_tool` + `read_resource`),
regardless of *how* the external system is reached. See
[§4 Transports](#4-transports).

---

## 2. Walkthrough: the Todoist connector

`todoist.yaml` is the fully-converted target — Todoist with no bespoke code.

### resource → block shape

```yaml
entities:
  todoist_tasks:
    short_name: task
    id_column: id
    schema:
      - { name: id,        sql_type: TEXT, primary_key: true }
      - { name: content,   sql_type: TEXT }
      - { name: priority,  sql_type: TEXT }
      - { name: projectId, sql_type: TEXT, indexed: true }
      - { name: parentId,  sql_type: TEXT, indexed: true }
      - { name: labels,    sql_type: TEXT, jsonb: true }
      # ...
```

Each entity becomes a cache table (`<entity_prefix><name>`) and a registered
Holon entity type. The `schema` columns are the block's fields; `id_column` is
the primary key, prefixed at the boundary with the entity's URI scheme so a
Todoist task id round-trips as a real Holon entity id. `parentId`/`projectId`
carry the foreign keys that let PRQL reconstruct the task hierarchy (see
`assets/queries/todoist_hierarchy.prql`).

### op → tool call

```yaml
tools:
  complete-tasks:
    entity: todoist_tasks
    affected_fields: [completed]
    precondition: "completed == false"
    undo: { reversible: false }
  update-tasks:
    entity: todoist_tasks
    affected_fields: [content, description, priority, dueString, labels]
    undo: { tool: update-tasks, capture: [content, description, priority, dueString, labels] }
```

Each `tools.<name>` binds a provider tool to an entity and declares how a Holon
intent maps to it: which fields it affects, what triggers it, its precondition
(dual-evaluated Rhai guard), and its undo policy (irreversible, or an inverse
tool + the fields to capture for the inverse call). Tools with no write
semantics (`find-tasks`, `find-projects`) are declared so the schema/params can
be discovered but carry no mutation.

### sync policy

```yaml
    sync:
      list_tool: find-tasks
      extract_path: tasks
      list_params: { filter: "all" }
      paginate: { request_param: cursor, response_field: nextCursor }
```

`sync` says how to pull the replica: call `find-tasks` and pull the `tasks`
array out of the response. The fetched set is **diffed** against the cache —
inserting new rows, deleting vanished ones — so a server-side format change
surfaces loudly as an error rather than as silent data loss. Derived rollups
are declared under a top-level `views:` block (each becomes a Turso
materialized view; see `claude-history.yaml` for the arg-max idiom).

**`paginate:` and `cursor:` are different things.** They look identical in YAML
and mean opposite lifetimes, so picking the wrong one loses data:

| key | what it is | lifetime |
|---|---|---|
| `paginate:` | a PAGE cursor — how to ask for the next page of ONE result set | followed to exhaustion inside a single fetch, then discarded |
| `cursor:` | a resumable SYNC TOKEN — the provider's "what changed since" marker | persisted across syncs in the sync-token store |

Declaring both is refused at load. If in doubt, ask what the provider does
when you call the tool with no cursor: if it returns the FIRST PAGE of
everything, that is `paginate:`; if it returns EVERYTHING THAT CHANGED since
the token was issued, that is `cursor:`. Todoist's `nextCursor` is pagination.

Declaring a page cursor as `cursor:` is a data-loss bug, not a style choice:
the next sync resumes mid-result-set, and the last page — which carries no
cursor — reaches the full-sync diff as if it were the whole table, deleting
every row it does not carry. See
`docs/Testing/bugfunnel/entries/2026-09-19-pagination-cursor-stored-as-sync-token-truncates-the-replica.md`.

### auth (secrets stay out of YAML)

```yaml
transport:
  http: { uri: https://ai.todoist.net/mcp }   # NOTE: MCP-over-HTTP, see §4
auth:
  static_token: "${TODOIST_API_KEY}"          # ${VAR} expanded from env at startup
```

`${VAR}` references are resolved from the environment (or a layered app-settings
resolver) at connect time and **fail loud if unset** — the secret never lives in
the file.

**Resolved `${VAR}` values are redacted from errors and logs.** Referencing a
variable is what marks its value secret, so every expanded value is stripped
from anything the connector prints — error messages, log lines, toasts — no
matter where it sits. That covers a credential in a URL *path* segment (the
capability-URL shape, `base_url: https://host/c/${CAP_TOKEN}`), which no
query-string stripping would reach, and one an upstream error body echoes back
at us. The match survives URL encoding, so an escaped or partially escaped form
is stripped too. The OAuth2 client secret, refresh token, and minted access
tokens are covered the same way.

Two limits worth knowing when you choose what to put in a variable:

- **Values shorter than 8 bytes are NOT redacted.** A short value collides with
  ordinary words in a message, and rewriting every occurrence of it would make
  errors unreadable while protecting nothing. Do not put a credential that
  short in a sidecar — and if an API issues one, treat its appearance in a log
  as expected.
- **Redaction is deliberately greedy.** A `base_url` that is *entirely* a
  `${VAR}` means errors say `<redacted>/things` instead of naming the host. If
  you want the host to stay readable in diagnostics, put only the secret part
  in the variable (`https://host/c/${CAP_TOKEN}`), not the whole URL. A
  URL-shaped value is additionally registered piece by piece — each path
  segment, query value, and the leading host label — because an upstream that
  quotes only the path it was asked for never repeats the whole URL, and
  matching only the whole string would find nothing while the token stood in
  plain sight. Pieces that read as ordinary lowercase words (`subscriptions`,
  `gmail`) are skipped, so structure stays readable in diagnostics; a
  credential breaks that pattern with a digit, a capital, or a separator.
- **A `!`-marked path segment is stripped WITHOUT being registered.** Some APIs
  carry a bearer credential as the first path segment and rotate it every
  request (`https://host/!<token>/api/…`), which no `${VAR}` can hold and no
  value match can reach. Such a segment is blanked structurally, on the marker,
  in every string the connector emits — including an upstream error body that
  echoes the path back.

---

## 3. What the engine does with a sidecar

At startup `load_integration_configs(dir, store)` walks the BUNDLED providers,
keeps the ones the store has enabled, and for each:

1. `IntegrationFileConfig::into_mcp_config` parses + type-checks it (serde
   `deny_unknown_fields` — a typo'd key fails loud), expanding `${VAR}`.
2. `build_mcp_integration` connects the chosen transport, creates the cache
   tables + entity types from `schema`, registers `tools` as operations, runs
   the initial sync, and subscribes for live updates.
3. `SyncStrategy::fetch_records` (over the `McpCallSurface` seam) fetches records
   for each entity; the engine maps each JSON record → a `DynamicEntity` (block)
   and writes it to the cache.

### The presentation triple

Three optional top-level keys say how the integration APPEARS in the left
sidebar's Integrations section. All three are mirrored into `integration_state`
by `IntegrationStateProjector`, which is what makes them readable from a
`live_query`.

```yaml
display_name: "Claude History"     # else: Title Case of the provider name
icon: robot                        # else: `link`
default_view: claude-history-view  # else: the row has no view to open
```

- `display_name` — free text. Omitted, it is derived from the provider id by
  splitting on `-`, `_` and camelCase humps (`claude-history` → `Claude
  History`).
- `icon` — a glyph name from `holon_api::icon_name::ICON_NAMES`. Parsed at load:
  a name the renderer cannot draw is a hard error, because an unwatched sidecar
  row would otherwise render a silent bullet.
- `default_view` — the **bare** id of a page block (org convention, no `block:`
  prefix), authored in `assets/default/index.org`. Clicking the row dispatches
  `integration.open_default_view`, which focuses that block in region `main`.
  Omitted, the operation refuses by name rather than opening nothing.

---

## 4. Transports

A sidecar that reaches an MCP **server** picks exactly one transport under
`transport:`. All plug into the same connector engine behind the
`McpCallSurface` seam.

| `transport:` key | Reaches | Notes |
|---|---|---|
| `child_process` | an MCP server over stdio | e.g. `claude-history.yaml` |
| `http` | an MCP server over **Streamable HTTP** | e.g. `todoist.yaml`. **`http` = MCP-over-HTTP**, historical name |

A plain HTTP/JSON API has no MCP server and therefore **no `transport:` section
at all**: it is described by the `utcp:` manual plus the `holon:` section
([below](#direct-http-apis-utcp--holon)). A sidecar declares one or the other;
both, or neither, is refused at load.

> Naming caveat: `http` here means *MCP transported over HTTP*, not a generic
> REST call. (UTCP can also describe MCP, so `transport:` stays a set rather
> than a single key, with `graphql` a possible future arm.)

### Direct HTTP APIs: `utcp:` + `holon:`

Use this pair when the external system has **no MCP server** — just a JSON API.
The sidecar then carries two top-level sections:

- **`utcp:`** — a **verbatim UTCP 1.x manual**: the same document a standard
  UTCP client reads, exportable unchanged. Nothing Holon-specific goes inside
  it. Each entry of `tools:` names a tool and states, in its
  `tool_call_template`, the **absolute** `url` and `http_method` that reach it.
- **`holon:`** — everything the standard has no field for: the auth, the poll
  cadence, and, per tool name, the query parameters, request body, response
  codec and the mappings between the peer's JSON and Holon's rows.

A `RestCallSurface` serves those tools behind the `McpCallSurface` seam, so
`sync.list_tool` names a manual tool and the *entire rest of the pipeline is
unchanged*.

```yaml
utcp:
  utcp_version: "1.1.3"
  manual_version: "1.0.0"
  tools:
    - name: list-things
      description: Things owned by one owner.   # optional, for discovery
      tool_call_template:
        call_template_type: http                # only `http` is served
        url: https://api.example.com/things/{ownerId}   # absolute; may be ${VAR}
        http_method: GET

holon:
  auth:                                         # optional
    header: Authorization
    value: "Bearer ${EXAMPLE_TOKEN}"            # env ref only, never a literal secret
  tools:
    list-things:
      query: { limit: "50" }                    # literals or {arg} placeholders
      result_key: things                        # wrap a bare-array body as {things: [...]}

entities:
  ex_things:
    id_column: id
    schema: [ { name: id, sql_type: TEXT, primary_key: true }, ... ]
    sync: { list_tool: list-things, extract_path: things }
```

- **`url` / `query` `{arg}` placeholders** are filled from the tool-call
  arguments at request time (distinct from `${VAR}`, which is a startup-time
  secret/config reference). A missing arg fails loud.
- **`holon.tools` is keyed by the manual's tool name.** A key naming a tool the
  manual never declared is refused at load — a mapping that could never run.
- **`result_key`** bridges REST's arbitrary top-level shapes to the tool-response
  contract: a bare array (`[ {...}, {...} ]`) is wrapped as
  `{ <result_key>: [ ... ] }` so `sync.extract_path` can select it. Omit it when
  the API already returns an object with the field.
- **Response → block shape**: the selected array's objects map field-by-field
  onto the entity `schema`, exactly as for the MCP transports. For a peer whose
  shape does not map field-by-field, `response:` below does the job instead.

#### Auth: `static header` | `oauth2`

`holon.auth:` is one of two arms (secrets never inlined):

```yaml
holon:
  auth:                                         # static-header arm
    header: Authorization
    value: "Bearer ${EXAMPLE_TOKEN}"            # ${VAR} from env / settings
```

```yaml
holon:
  auth:
    oauth2:                                     # OAuth2 refresh-token grant
      token_url: https://oauth2.googleapis.com/token
      client_id_env: GCAL_CLIENT_ID             # or client_id_file
      client_secret_env: GCAL_CLIENT_SECRET     # or client_secret_file
      # ${CONFIG_DIR} is the config dir of the profile that is running
      # (HOLON_CONFIG_DIR when set). A path outside it is refused at load.
      refresh_token_file: ${CONFIG_DIR}/gcal-refresh-token   # mode 0600
      scopes: [https://www.googleapis.com/auth/calendar.readonly]  # informational
```

The `oauth2` arm exchanges a long-lived **refresh token** for short-lived
**access tokens** at `token_url`, caches them in memory (refreshing at ~90% of
their lifetime and once more on a 401), and attaches
`Authorization: Bearer <token>`. Security invariants: access tokens **never**
touch disk (only the refresh token is a file, written by *your* bootstrap
helper, never by Holon); a group/world-readable credential file is **refused
loudly** at startup; no token or secret is ever logged (error messages redact
token-request query strings and never echo request/response bodies). A missing
env var / absent refresh-token file is a disclosed skip ("not configured yet");
a misconfigured one (bad perms, unreadable, empty) is a hard error. Nothing
Google-specific lives in the engine — `gcal.yaml` and `gmail.yaml` are its
consumers, sharing one provider-parameterized
`scripts/google-oauth-bootstrap.sh`.

#### Query enrichment: now-tokens, pagination, field projection

Three generic knobs cover common JSON-API needs (each optional, opt-in):

- **Now-tokens** in any `url`/`query` value: `{now}`, `{now-1d}`, `{now+14d}`,
  `{now+30m}` render to an RFC 3339 UTC timestamp at request time (a rolling
  window without a dynamic clock in YAML). Distinct from `${VAR}` (startup
  secret) and `{arg}` (per-call data); a malformed offset fails loud.
- **Pagination** on a `json` tool follows a response continuation token across
  pages, concatenating each page's item array, bounded fail-loud by `max_pages`:

  ```yaml
  holon:
    tools:
      list-events:
        query: { timeMin: "{now-1d}", timeMax: "{now+14d}", singleEvents: "true" }
        pagination:
          items_path: items          # array concatenated across pages
          next_token_path: nextPageToken
          token_param: pageToken     # sent as ?pageToken=<token> on the next call
          max_pages: 50              # exceeding it (token still present) is a loud error
          # optional: the proof of "nothing". A page without `items_path` is
          # empty only when this field holds this value and no token follows;
          # without it, a page without the list is a loud error.
          empty_when: { field: resultSizeEstimate, equals: 0 }
  ```

- **Field projection** under an entity's `sync:` lifts nested JSON scalars into
  flat, comparable columns (and derives simple flags) — needed when an API
  nests values (e.g. Google's `start.dateTime`):

  ```yaml
  sync:
    list_tool: list-events
    extract_path: items
    project:
      start:   { path: ["start.dateTime", "start.date"] }  # first present wins
      all_day: { exists: "start.date" }                     # 1 if present, else 0
  ```

Worked read-only example: **`jsonplaceholder.yaml`** — the public
`https://jsonplaceholder.typicode.com/posts` API (no auth), exercised
end-to-end against a local mock server in
`crates/holon-mcp-client/tests/rest_transport_mock.rs`.

#### Mapping: `response` and `request` (`jaq` expressions)

`project` handles a response that is already a list of flat-ish records. When a
peer's shape does not map field-by-field — two collections that fold into one
row set, a map keyed by name, a category vocabulary encoded in a string — the
mapping belongs in the sidecar, not in Rust. Two per-tool keys do that, each a
**`jaq` expression** (a `jq` dialect, compiled once at load; a malformed filter
is refused there rather than on the first call):

- **`response`** maps one response document into a **holon-rows JSON Lines
  stream**: the envelope value first, then one value per row. The envelope is
  `{holon_rows: 1, scopes: [ {type, owner_column, owner_value} ]}` and each row
  is `{type: "<scope type>", row: { …cells… }}`. A scope with zero rows is
  legal and load-bearing — it is how the last row of a set gets swept. See
  `crates/holon-rows/src/lib.rs` and `envelope.rs`.
- **`request`** maps a `{scopes, rows}` object into the call's **argument
  object** — the write leg of the same seam. Its single output is what the
  tool's `query`/`body` placeholders are then filled from.

```yaml
holon:
  tools:
    pull_list:
      response: |
        . as $r
        | {holon_rows: 1, scopes: [
            {type: "thing", owner_column: "list", owner_value: "shopping"}
          ]},
          ($r.items[] | {type: "thing", row: {id: .name, list: "shopping", name: .name}})
    commit:
      request: |
        .rows as $rows
        | { commands: [ $rows[] | select(.type == "command") | .row ] }
```

Both expressions fail loud: `error("…")` inside the filter is the right way to
refuse a malformed record, because silently skipping one turns it into a
deletion under replace-scope semantics.

Worked example: **`shopping.yaml`** — a bidirectional peer whose read leg folds
two item collections into one row set and whose write leg turns command rows
into the peer's `commands` array.

#### Freshness: polling (no subscriptions)

A plain HTTP API cannot push `resources/updated` notifications, so a `utcp:`
sidecar runs a **poll-only** background runner: every sync entity is refreshed
on a fixed cadence, and each poll **diffs** against the engine's in-memory
mirror, so an unchanged response applies nothing (no needless cache churn). The
cadence resolves per entity, most specific first:

1. the entity's own `sync.interval` (e.g. `sync: { interval: 60s }`),
2. the manual-wide `holon.poll_interval`,
3. the built-in default (**300s**).

```yaml
utcp:
  utcp_version: "1.1.3"
  manual_version: "1.0.0"
  tools:
    - name: list-things
      tool_call_template:
        call_template_type: http
        url: https://api.example.com/things
        http_method: GET

holon:
  poll_interval: 5m          # manual-wide default cadence for sync entities

entities:
  ex_things:
    id_column: id
    schema: [ { name: id, sql_type: TEXT, primary_key: true }, ... ]
    sync:
      list_tool: list-things
      extract_path: things
      interval: 60s            # overrides poll_interval for THIS entity
```

Both accept an integer (seconds) or a humantime-style string (`"30s"`, `"5m"`,
`"1h"`). REST has no subscription freshness, so leaving both unset does **not**
mean "never refresh" — the 300s default bounds staleness rather than silently
letting the replica go stale.

#### Response formats: `json` | `atom` | `rss` | `ics`

A tool decodes its response body per a `holon.tools.<name>.format:` codec
(default `json`). The manual states a `content_type`; `format` states how Holon
DECODES what arrives, which for a published document is not the same thing. How
you reach the source stays orthogonal to how the response is shaped, so
**a feed or a calendar needs no new transport** — an Atom, RSS or iCalendar
document is fetched exactly like any GET, only the codec differs:

- `format: json` (default) — the JSON path described above.
- `format: atom` — decodes an Atom feed (RFC 4287); each `<entry>` →
  `{ id, title, updated, author, link, content }` (falls back to `<summary>`
  when there is no `<content>`).
- `format: rss` — decodes RSS 2.0; each `<item>` → the same record shape
  (`<guid>`→id falling back to `<link>`, `<pubDate>`→updated,
  `<author>`/`<dc:creator>`→author, `<description>`/`<content:encoded>`→content).
- `format: ics` — decodes an iCalendar document (RFC 5545) into one record per
  OCCURRENCE: `{ id, uid, start, end, all_day, tzid, summary, description,
  location, status, updated }`, plus `recurrence_id` on an override. A `TZID`
  is resolved through the tz database (`chrono-tz`), never by replaying a
  `VTIMEZONE` block's offsets. `RRULE` is expanded within a bounded window,
  `EXDATE` removes an occurrence, and a `RECURRENCE-ID` override lands on the
  same row id as the occurrence it replaces (`uid` without a recurrence,
  `uid@<instant>` with one). This is what makes a calendar published as an `.ics`
  address read replicable with no OAuth client, no consent screen and no
  terminal — see `assets/integrations/ics-calendar.yaml`. `VTODO`, `VJOURNAL`,
  `DURATION` and a `TZID` that is not an IANA zone name are refused LOUDLY
  rather than skipped: under replace-scope semantics a skipped record reads as a
  deletion.

Because a feed is inherently a collection, the decoded entry array is always
wrapped under `result_key` (default `entries`), so `sync.extract_path` selects
it just like the JSON case. The codecs are parse-don't-validate at the boundary:
the root element is asserted to be a feed and malformed XML fails loud; an empty
feed (zero entries) is legitimate.

An `ics` tool additionally declares how far recurrences are expanded:

```yaml
holon:
  tools:
    list-events:
      format: ics
      result_key: entries
      ics_window:
        back: 30d
        forward: 365d
```

The window is the replica's BOUND, not a hint, and it bounds EVERY row: an
expanded occurrence, a one-off event, and a `RECURRENCE-ID` override are all
judged by it alike, so a single meeting from years back is not replicated either.
Two consequences worth stating plainly. A published feed is the whole history, so
without a bound a decade of a daily standup becomes thousands of rows. And
because the replica is replace-scoped, a row that falls outside the window on a
later sync is DROPPED from the replica: with the default `back: 30d`, history
older than a month is deliberately not kept. Raise `back` if you want more.
`back`/`forward` take the same interval spelling as everywhere else (`30d`,
`12h`, `90s`). Reaching the hard per-event occurrence bound FAILS LOUD rather
than truncating, because a silently short expansion reads as a deletion of
everything past the bound.

Feed example sidecar (a blog's Atom feed, no auth):

```yaml
utcp:
  utcp_version: "1.1.3"
  manual_version: "1.0.0"
  tools:
    - name: list-posts
      tool_call_template:
        call_template_type: http
        url: https://blog.example.com/feed.atom
        http_method: GET

holon:
  tools:
    list-posts:
      format: atom          # or: rss
      result_key: entries

entities:
  blog_posts:
    short_name: post
    id_column: id
    schema:
      - { name: id,      sql_type: TEXT, primary_key: true }
      - { name: title,   sql_type: TEXT }
      - { name: updated, sql_type: TEXT }
      - { name: author,  sql_type: TEXT }
      - { name: link,    sql_type: TEXT }
      - { name: content, sql_type: TEXT }
    sync:
      list_tool: list-posts
      extract_path: entries

tools: {}
```

Both codecs are exercised end-to-end against a local mock server (Atom + RSS
fixtures, no network) in `crates/holon-mcp-client/tests/rest_transport_mock.rs`.
XML is decoded with `roxmltree` (a lightweight read-only DOM parser already in
the dependency tree).

---

## Open questions

- **Write-back for `rest`.** The TRANSPORT is not read-only: `HttpMethod` carries
  `GET`, `POST`, `PUT`, `PATCH` and `DELETE`, parsed from the manual's
  `http_method` at load, and a tool may declare a request `body` template (a body
  on a `GET` is refused) plus a `request` mapping that turns a row stream into
  its arguments. What is missing is the REACHABILITY leg: a `rest` integration
  registers a read-only operation provider (`finish_rest_integration`), so a
  dispatch with a non-`read` effect fails loud with "this provider is read-only"
  rather than reaching the wire. Declaring `writes: enabled` and an `effect:` on
  a tool is necessary but not yet sufficient. The general **lease-governed
  external-effect** model (ADR 0024 Phase 4 place-kind taxonomy) governs how such
  a write is admitted once it can be dispatched.
- **`rest` background runner.** ✅ Done — `build_mcp_integration` now wires a
  `rest` sidecar into a **poll-only** background runner (`finish_rest_integration`:
  no MCP peer, no subscriptions, one poll ticker per sync entity; see
  [Freshness](#freshness-polling-no-subscriptions) above). It rejects the
  out-of-scope shapes loudly at connect: `vtable`/`write_through` (needs an MCP
  peer to back the FDW cursor) and `sync.list_resource` (REST serves GET *calls*,
  not MCP resources).
- **Further transports.** `graphql` (and richer UTCP manuals: POST bodies,
  pagination cursors for `rest`) are natural extensions of the same seam.
