# External Integrations & Frontend

_Part of [Architecture](../Architecture.md). Reconciled with code on 2026-09-03._

## External System Integration

### MCP Apps: Interactive UI Hosting

> **Status: target architecture, premised on a parked frontend.** No `AppBridge` struct exists anywhere in `frontends/`. The section below describes the intended design for the Dioxus web frontend, which is parked (vault `Multi-Frontend Strategy.org`) — GPUI is the shipping primary frontend. This design has no current host to land in.

Holon embraces **[MCP Apps](https://github.com/modelcontextprotocol/ext-apps)** ([SEP-1865](https://github.com/modelcontextprotocol/ext-apps/blob/main/specification/2026-01-26/apps.mdx)), the standard MCP extension that lets servers deliver interactive HTML UIs — charts, forms, dashboards, kanban boards — rendered securely in sandboxed iframes inside any compliant host. Holon acts as an MCP Apps **host**, embedding these UIs in its Dioxus web frontend.

#### Why MCP Apps for Holon

Holon's vision demands **custom visualizations** per item type (kanban, burndown charts, calendar views) and **embedded interactive blocks** for third-party items. MCP Apps solves this without Holon writing rendering code per integration:

- **JIRA MCP server** provides a sprint burndown chart → rendered inline in Holon
- **Todoist MCP server** provides a kanban board → embedded in a project page
- **Google Calendar MCP server** provides an interactive week view → displayed in Orient mode
- **Holon's own AI services** expose Watcher dashboards, Integrator confirmation streams, and Guide insights as MCP Apps — available both within Holon and in external chat clients

This gives each integration provider ownership of their visualization while Holon provides the unified data context. The confirmation-driven edge creation stream (see [Vision/AI.md](../Vision/AI.md) §The Integrator) is a particularly strong fit — an interactive widget where the user confirms or rejects proposed cross-system links at keystroke speed, powered by Holon's local entity graph.

#### Dioxus as the Ideal Host

Because Holon's frontend runs in the browser via **Dioxus** (Rust compiled to WASM), the MCP Apps host role maps directly to native browser capabilities:

| MCP Apps Concept                      | Holon Implementation                                                       |
| ------------------------------------- | -------------------------------------------------------------------------- |
| Sandboxed iframe                      | Native `<iframe>` with `sandbox` attribute, CSP enforced by browser        |
| `postMessage` transport               | `web-sys` bindings to `window.postMessage` + `MessageEvent`                |
| UI resource fetch                     | Browser-native `fetch()` or Holon's HTTP client proxying `ui://` resources |
| Display modes (inline/fullscreen/PiP) | Dioxus layout primitives + CSS                                             |
| Host theming (CSS custom properties)  | Passed through to iframe via `web-sys` DOM access                          |
| CSP enforcement                       | Browser enforces `Content-Security-Policy` on sandboxed iframe origin      |

This is a significant advantage over native (Flutter) frontends where webview sandboxing requires OS-specific APIs. In the browser, the entire MCP Apps security model comes for free.

#### Architecture

```
┌──────────────────────────────────────────────────────────────────┐
│                    HOLON DIOXUS FRONTEND (Browser)               │
│                                                                  │
│  ┌────────────────────────────────────────────────────────────┐  │
│  │  MCP Apps Host (AppBridge)                                  │  │
│  │  • Renders ui:// resources in sandboxed iframes             │  │
│  │  • Proxies postMessage ↔ MCP JSON-RPC                       │  │
│  │  • Enforces CSP from UIResourceMeta.csp                     │  │
│  │  • Manages iframe lifecycle (init → data → teardown)        │  │
│  └───────────────────────────┬────────────────────────────────┘  │
│                              │                                    │
│  ┌───────────────────────────▼────────────────────────────────┐  │
│  │  Sandboxed iframe                                           │  │
│  │  ┌──────────────────────────────────────────────────────┐  │  │
│  │  │  MCP App (View)                                       │  │  │
│  │  │  • Interactive chart / kanban / form / dashboard     │  │  │
│  │  │  • Calls MCP tools via postMessage → AppBridge        │  │  │
│  │  │  • Adapts to host theme (--color-background, etc.)   │  │  │
│  │  └──────────────────────────────────────────────────────┘  │  │
│  └────────────────────────────────────────────────────────────┘  │
│                                                                  │
│  ┌────────────────────────────────────────────────────────────┐  │
│  │  Holon UI (Dioxus)                                          │  │
│  │  • Outliner blocks, Orient Dashboard, Flow Mode            │  │
│  │  • Embeds MCP App iframes as block-level or fullscreen      │  │
│  │  • Passes tool results (from Holon's cache) to MCP App     │  │
│  └────────────────────────────────────────────────────────────┘  │
└──────────────────────────────────────────────────────────────────┘
                               │
                               │ WASM ↔ Backend (Rust)
                               ▼
┌──────────────────────────────────────────────────────────────────┐
│                    HOLON BACKEND (Rust)                           │
│                                                                  │
│  ┌────────────────────┐  ┌────────────────────────────────────┐  │
│  │ McpOperationProvider│  │  Unified Turso Cache                │  │
│  │ (tool execution)   │  │  • All third-party data              │  │
│  │                    │  │  • Entity graph + embeddings         │  │
│  └────────┬───────────┘  │  • Operation queue                   │  │
│           │              └────────────────────────────────────┘  │
│           │                                                       │
│  ┌────────▼───────────┐  ┌────────────────────────────────────┐  │
│  │ MCP Server Peers    │  │  AI Services                        │  │
│  │ • Todoist           │  │  • Watcher (monitoring, synthesis)  │  │
│  │ • JIRA              │  │  • Integrator (linking, context)    │  │
│  │ • Calendar          │  │  • Guide (patterns, Shadow Work)    │  │
│  │ • Holon AI (self)   │  └────────────────────────────────────┘  │
│  └────────────────────┘                                           │
└──────────────────────────────────────────────────────────────────┘
```

#### Progressive Enhancement

MCP Apps is designed for graceful degradation. When Holon connects to an MCP server, it negotiates the `io.modelcontextprotocol/ui` extension capability. If the server supports it, tools with `_meta.ui` metadata get interactive iframe rendering; tools without it continue working as text-based operations via the existing `McpOperationProvider`. This is fundamental: **UI is a progressive enhancement, not a requirement**.

#### Security Model

Holon enforces the MCP Apps security model at the browser level:

- **Sandboxed iframes**: All MCP App views run in `<iframe sandbox="allow-scripts">` with no access to Holon's DOM, cookies, or storage
- **CSP enforcement**: Servers declare required origins via `UIResourceMeta.csp`; the browser enforces these at the iframe level. No external connections by default
- **Auditable communication**: All iframe ↔ host communication uses `postMessage` with origin verification; the `AppBridge` validates message structure before forwarding
- **Origin isolation**: `ui://` resources are served from a dedicated suborigin (`ui.holon.app`) to prevent same-origin policy bypass

This aligns with Holon's [privacy-first design](../Vision/AI.md#3-privacy-first-ai) — the server declares what it needs, the browser enforces the boundary, and Holon's own DOM is never exposed.

#### Use Cases

| Use Case                    | MCP App Source             | Display Mode  | Holon Context                   |
| --------------------------- | -------------------------- | ------------- | ------------------------------- |
| Sprint burndown chart       | JIRA MCP server            | Inline block  | Project page "Sprint 42"        |
| Kanban board                | Todoist MCP server         | Fullscreen    | Project page "Website Redesign" |
| Week calendar view          | Google Calendar MCP server | Inline panel  | Orient Dashboard                |
| Confirmation stream         | Holon AI MCP server (self) | Inline widget | Orient mode                     |
| Capacity analysis chart     | Holon AI MCP server (self) | Fullscreen    | Watcher Dashboard               |
| Shadow Work prompt          | Holon AI MCP server (self) | Inline widget | Flow mode (stuck task)          |
| Cross-system search results | Holon AI MCP server (self) | Inline panel  | Global search                   |

#### Spec Reference

- [SEP-1865: MCP Apps](https://github.com/modelcontextprotocol/ext-apps/blob/main/specification/2026-01-26/apps.mdx)
- [MCP Apps SDK](https://github.com/modelcontextprotocol/ext-apps) — `@modelcontextprotocol/ext-apps`
- [Quickstart Guide](https://apps.extensions.modelcontextprotocol.io/api/documents/Quickstart.html)

---

### Integration Pattern

External MCP-based integrations are declared entirely in YAML sidecars; no
per-integration Rust code is required.

**Presence is a UNION** (`crates/holon-mcp-client/src/roster.rs`): the sidecars
compiled in (`bundled_sidecars.rs`) plus every `<name>.yaml` in the integrations
directory whose stem matches no bundled name. A file therefore CAN introduce a
connection without a rebuild. A file whose stem DOES match a bundled name still
only overrides that connection's content, behind the `schema_version` gate.

**Enablement is unchanged and is the security property**: a connection runs iff
the state store says `enabled = true`. A dropped file introduces a possibility,
never a running connection, and cannot switch itself on. Pinned by
`crates/holon-mcp-client/tests/enablement_cutover.rs` and
`tests/user_introduced_connection.rs`.

Rows render in roster order: the bundle first, in its declared order, then
introduced connections in file-name order, so adding a file never reshuffles
the rows above it.

**What an INTRODUCED connection may do, and what it may not.** Its content was
reviewed by nobody, so three rules apply to it that a bundled sidecar does not
need:

1. **Its own secrets only.** A connection named `x` may reference only
   `${X_*}` variables. Checked on the file TEXT, so it covers a call URL, an
   auth value, a `holon.tools.*.query` value and a child-process argument
   alike. Without it, one line of YAML could send another connection's
   credential to an endpoint of the file's choosing.
2. **Its row discloses its origin and its hosts.** The display name and icon
   are the file's own choice and disclose nothing; the settings row therefore
   also shows the file path and every host the manual calls. Hosts are read
   from the manual as WRITTEN, before `${VAR}` expansion — resolving one would
   mean reading a credential just to draw a row — so a connection whose host
   comes from a variable shows that variable (`${X_HOST}`) rather than a
   resolved name: honest about what is not yet known, and never a shorter list
   than the connection can actually reach.
3. **No symlinks.** A sidecar is read only from a regular file in the
   integrations directory. A link points somewhere the text does not say, which
   would let a file elsewhere decide what the connection calls and which
   secrets it may name — the same refusal `CredentialRoot::confine` makes for a
   credential path.

Two rules apply to EVERY sidecar, bundled or not: every call URL (and the MCP
`transport.http.uri`) must be `https` or a loopback host, enforced again per
redirect hop; and a sidecar holds no literal credential: `auth.static_token`
must be one bare `${VAR}` reference, and `holon.auth.value` an optional literal
prefix plus exactly one.

A file that names a connection but cannot be used — a stale `schema_version`, a
parse failure, a foreign secret reference, two files claiming one name, a
symlink — is disclosed as `IgnoredReason::Unusable` with the reason, never
silently skipped. `McpIntegrationsModule` in `crates/holon-app/src/mcp_integrations.rs`
loads the `IntegrationConfigStore` from the integrations directory (default
`{config_dir}/integrations/`, overridable via `HOLON_MCP_INTEGRATIONS_DIR`) and
registers an `IntegrationSupervisor`. The session factory calls
`IntegrationSupervisor::start(engine)`, which awaits only local work: it
discloses superseded, ignored, inert and type-refused sidecars, populates the
`integration_state` mirror, records inert and type-refused providers as
`Unavailable` and every other enabled provider as `Connecting`, and spawns one
session-scoped task `integration-connect:<name>` per connecting provider.
The factory does not wait for any connect, so no remote system is on the boot
path. Each task:

1. Expands `${VAR}` references, layered: environment variable first, then the
   OS keychain, then an app-settings value whose key matches
   case-insensitively with `.`/`_` as the same separator
   (`normalize_var_name`, so the `todoist.api_key` setting resolves
   `${TODOIST_API_KEY}`); empty string counts as unset. A keychain read that takes longer than 2 s sets the status `WaitingOnKeychain` and
   raises `IntegrationWaitingOnKeychain` until it returns. An unresolved
   `${VAR}` (the typed `UnresolvedVar` error, `integration_config.rs`) and an
   unusable config are disclosed and set the status `Unavailable`; the session
   stays up.
2. Calls `build_mcp_integration()`, which connects to the MCP server, builds a
   `QueryableCache<DynamicEntity>` Turso table for each entity that declares a
   `schema`, registers an `McpSyncEngine` with one strategy per entity's `sync`
   config, and wraps the whole thing as an `McpOperationProvider`. A connect
   still running after 30 s raises `IntegrationConnectSlow`; it is not
   cancelled. A failed connect is disclosed (`IntegrationConnectFailed`) and
   sets `Unavailable`; an OAuth integration without a token sets `NeedsAuth`.
3. On connect, installs the integration into the running engine in this order:
   entity types, clock grains, FDW tables, the sync engine as an added
   `MatviewHook`, then its operations into the `OperationDispatcher`
   (`register_provider`), then the write authority of the types it owns and
   its remote list. The operations follow the tables because the catalog change
   is what re-renders pages over the integration's tables.
4. Enqueues the initial sync and sets the status `Syncing` (or `Connected` when
   it syncs no entity); later sync batches set the status from the sync health.
   Individual entities re-sync when the MCP server sends resource-update
   notifications (MCP `subscribe` protocol).

Until an integration is connected, the dispatcher refuses a write to one of its
entities with an error that names the integration and its status.

For entities with a `vtable` config, two tables exist: the cache table itself
(e.g. `cc_session`, created by the cache factory when a schema is declared)
plus a Turso foreign table registered under the `_fdw`-suffixed name (e.g.
`cc_session_fdw` — see `mcp_integration.rs`), providing query-time MCP fetch
in addition to (or instead of) background sync. `fdw_backed_tables` holds the
plain cache-table names, and only for entities whose vtable has
`write_through: true`.

```
~/.config/holon/integrations/todoist.state.toml   (enabled = true)
  │  read by IntegrationConfigStore — the sole enablement authority
  ▼
load_integration_configs(dir, store)
  │  content: the bundled sidecar, or an installed *.yaml declaring
  │  this build's SIDECAR_SCHEMA_VERSION
  ▼
McpIntegrationsModule::from_dir()  →  IntegrationSupervisor (DI singleton)
  │  session factory: start(engine), one connect task per enabled provider
  ▼
build_mcp_integration()  (in the provider's own task, after boot)
  ▼
McpIntegration { operation_provider, sync_engine, fdw_backed_tables, … }
  │  installed into the running engine, held by the supervisor
  ▼
ConnectedOperations     →  OperationDispatcher  (write path)
McpSyncEngine           →  initial sync_all() + notification re-sync
QueryableCache<DynamicEntity>  →  Turso cache tables (queryable via SQL/PRQL)
```

### Adding a New External System

**As a user, with no rebuild** — the normal path:

1. Write `{config_dir}/integrations/<name>.yaml` at the current
   `schema_version`, with a `utcp:` manual and a `holon:` section. Its
   variables must be named `<NAME>_*`.
2. Put each secret in the OS keychain: `holon-secret set <NAME>_TOKEN`, which
   reads the value from STDIN so it never appears in the process table.
   Settings → Integrations writes the same entries.
3. Switch it on: `scripts/holon-integration-enable.sh <name>`.
4. Restart the app. The settings row shows the file it came from and the hosts
   it calls; check both before enabling.

**As a contributor, shipping one with the build:**

1. Add a `*.yaml` sidecar to `assets/integrations/` and to `BUNDLED_SIDECARS`,
   then rebuild.
2. Switch it on: `scripts/holon-integration-enable.sh <provider>`.
3. Set any `${VAR}` secrets in the environment or in Holon's Settings UI
   (the key `todoist.api_key` maps to `${TODOIST_API_KEY}` automatically).
   A bundled sidecar is not bound by the `<NAME>_*` convention.
4. Restart the app.

**Where a `${VAR}` value comes from**, in order: the environment, then the OS
keychain, then the plaintext `holon.toml` preference. The keychain outranks the
preference because `holon.toml` is cleartext, so moving a secret into the
keychain and forgetting to clear the old field leaves the PROTECTED copy in
force. Settings writes new secrets to the keychain only; the plaintext layer is
read-only legacy, and an existing cleartext value is dropped on the next save.

An installed `*.yaml` that enables nothing — because the connection is off, or
because the file cannot be used — is disclosed at boot on the degraded bus
(WARN + toast) naming the state file to write or what the file has to fix. It is
never silently ignored.

No Rust code is needed for an MCP-backed integration unless the MCP server
requires special connection handling (OAuth flows are already supported
generically via `AuthMode::OAuth`).

> **Future direction (F5 follow-up of the Cells plan)**: each external system will gain its own `EntityCellRegistry` impl alongside its `OperationProvider`. Consumers will then read entity field state through `services.cells().live_field::<T>(uri, field)` uniformly across local and external entities. The third-party API stays as the authority; cells project from the existing CDC stream. The cell infrastructure itself has landed — `EntityCellRegistry`/`live_field` in `holon-core` (`cell_registry.rs`, `traits.rs`) and `BlockCellRegistry` in `holon-loro` cover the `block` entity — so the remaining future work is the per-external-system registry impls. No changes to the integration story above.

### MCP Client Integration (holon-mcp-client)

External systems that expose an MCP server can be integrated without writing Rust code per operation. `holon-mcp-client` connects to any MCP server over Streamable HTTP or a child process's stdio, reads its tool schemas at runtime, and converts them into `OperationDescriptor`s that plug into Holon's existing `OperationDispatcher`.

**Location**: `crates/holon-mcp-client/`

#### Architecture

```
MCP Server (e.g. ai.todoist.net/mcp)
       │
       │  list_tools() → JSON Schema per tool
       ▼
┌─────────────────────────────┐     ┌──────────────────────────┐
│  McpOperationProvider       │◄────│  YAML Sidecar            │
│  • descriptors (cached)     │     │  • entity mapping        │
│  • tool_name_map            │     │  • affected_fields       │
│  • surface (call seam)      │     │  • effect (write policy) │
│                             │     │  • undo                  │
└──────────┬──────────────────┘     │  • param_overrides       │
           │                        └──────────────────────────┘
           │  implements OperationProvider
           ▼
    OperationDispatcher (aggregates all providers)
```

#### Components

| Component                  | File (holon-mcp-client unless noted)  | Purpose                                                                                                                                                                |
| -------------------------- | ------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `McpOperationProvider`     | `mcp_provider.rs`                     | Connects to MCP server, caches `OperationDescriptor`s from tool schemas, executes tools via `call_tool`. `McpIntegration.service` holds the `McpRunningService` that keeps the connection alive. |
| `McpSyncEngine`            | `mcp_sync_engine.rs`                  | Syncs MCP entities into Turso cache tables. Full-diff sync (insert/update/delete) or cursor-based incremental sync. Subscribes to MCP resource-update notifications.  |
| `McpForeignDataWrapper`    | `mcp_vtable.rs`                       | Turso FDW that translates SQL WHERE constraints into MCP tool parameters for query-time fetch (no background sync required).                                           |
| `IntegrationFileConfig`    | `integration_config.rs`               | Top-level YAML structure: `transport` and `auth` for an MCP server, `utcp` and `holon` for a plain HTTP API, plus the `McpSidecar` sections. `${VAR}` references expanded from env / keychain / app settings. |
| `McpIntegrationsModule`    | `holon-app/mcp_integrations.rs`       | DI module: loads the enablement store and the YAML dir, registers the `IntegrationSupervisor`.                                                                         |
| `IntegrationSupervisor`    | `holon-app/mcp_integrations.rs`       | Started by the session factory: connects each enabled integration in its own task and installs it into the running engine on connect; holds the connected `McpIntegration` handles (keeps services alive). |
| `McpSidecar`               | `mcp_sidecar.rs`                      | Entity and tool annotations parsed from the YAML `entities`/`tools` maps: entity mapping, `effect` (write policy), `affected_fields`, `undo` config.   |
| `RhaiPrecondition`         | `mcp_sidecar.rs`                      | Parse-don't-validate wrapper: Rhai expressions are validated at YAML deserialization time. Invalid syntax fails immediately. The expression is not evaluated: `precondition` is deprecated and guards are relational (ADR 0031). |
| `mcp_schema_mapping`       | `mcp_schema_mapping.rs`               | Converts JSON Schema types to `TypeHint` (String, Bool, Number, Enum, Object, RowKey, EntityId via overrides). Walks `inputSchema.properties` to build `Vec<OperationParam>`.        |
| `connect_mcp()`            | `mcp_provider.rs`                     | Establishes Streamable HTTP connection to an MCP server, returns `BudgetedPeer` + `McpRunningService`.                                                             |

#### YAML Sidecar

Each integration YAML file (`IntegrationFileConfig`) combines transport/auth
config with entity and tool declarations.  A representative example (the source
of truth for the full schema is `IntegrationFileConfig` in
`integration_config.rs` and `McpSidecar` in `mcp_sidecar.rs`):

```yaml
schema_version: 2             # SIDECAR_SCHEMA_VERSION of the build

# Transport — one of http or child_process. A plain HTTP API declares `utcp:`
# and `holon:` instead (see assets/integrations/shopping.yaml).
transport:
  http:
    uri: https://ai.todoist.net/mcp      # ${VAR} expanded from env / keychain / settings
  # OR:
  # child_process:
  #   command: npx
  #   args: ["-y", "@my/server-mcp"]
  #   env: { MY_TOKEN: "${MY_TOKEN}" }

# Auth (HTTP only)
auth:
  static_token: "${TODOIST_API_KEY}"    # Bearer token; ${VAR} expanded at startup
  # OR: oauth: true                     # OAuth 2.1 — uses PendingOAuthFlows

# Optional prefix prepended to all entity/table names (e.g. "cc_" → cc_session)
# entity_prefix: "td_"

entities:
  todoist_tasks:
    short_name: task          # display name used in the UI
    # source_name: task       # server-side entity name when it differs from the YAML key
    id_column: id             # primary key column (default: "id")
    schema:                   # DDL for the Turso cache table
      # The identity column is ALWAYS `sql_type: TEXT`, even when the source
      # system's id is a number: the mirror stores it scheme-prefixed
      # (`todoist-tasks:42`). The loader refuses any other type here.
      - { name: id,       sql_type: TEXT, primary_key: true }
      - { name: content,  sql_type: TEXT }
      - { name: priority, sql_type: TEXT }
      - { name: parentId, sql_type: TEXT, indexed: true }
    # profile_variants: [...] # render variants, passed to TypeDefinition
    sync:                             # tool-based sync (list_tool present)
      list_tool: find-tasks           # MCP tool to call for bulk fetch
      extract_path: tasks             # JSON key in tool response containing array
      list_params: { filter: "all" }  # static params passed to list tool
      paginate:                       # follow the pages of one fetch; never stored
        request_param: cursor
        response_field: nextCursor
      # OR `cursor:` with the same two keys: a sync token kept between syncs
    # OR resource-based sync (list_resource present selects ResourceSync):
    # sync:
    #   list_resource: "tasks://{project_id}"
    #   uri_params: { project_id: "inbox" }
    # vtable:                         # foreign table (FDW) beside the cache table
    #   # tool-based mode — `filter_mapping` columns pushed down as tool params:
    #   search_tool: find-tasks
    #   extract_path: tasks
    #   # OR resource-based mode — reads a resource URI. A static param is baked
    #   # into the URI; an empty one is required from the SQL WHERE, as an
    #   # equality on the column of the same name:
    #   # list_resource: "tasks://{project_id}"
    #   # uri_params: { project_id: "inbox" }

# Writes stay off until the file says `writes: enabled` (default: disabled).
tools:                                # every declared tool needs an `effect:`
  complete-tasks:
    entity: todoist_tasks
    effect: idempotent                # read | idempotent | keyed (+ key_param) | once_only
    affected_fields: [completed]
    undo:
      reversible: false
  update-tasks:
    entity: todoist_tasks
    effect: idempotent
    affected_fields: [content, description, priority, dueString, labels]
    # param_overrides: { ... }        # per-parameter `type_hint`
    undo:
      tool: update-tasks              # mirror undo: re-call same tool with old values
      capture: [content, description, priority, dueString, labels]
  add-tasks:
    entity: todoist_tasks
    display_name: Create Task
    effect: once_only                 # waits for a confirmation by default
    undo:
      reversible: false
```

##### `transitions:` (user-facing transitions, #167)

A sidecar may declare transitions. The loader (`transition_sidecar.rs`) reads
each into the same `TransitionDescriptor` the `#[transition]` macro emits; the
lowering generates the asking plumbing, so a sidecar never names `Asks`,
`Answer` or `ExpireAnswer`. Every mistake is a load error that names the
transition. Transition names are unique: a key declared twice is a load error.

```yaml
transitions:
  assign_project:
    manual: true                 # waits for an answer (an ask)
    take: [unfiled]              # also read: [...], inhibit: [...]
    input: { type_hint: "entity_id:project" }
    effect: { tool: update_task, map: { project_id: input, source: { literal: sidecar } } }
    # irreversible: true         # required when the effect tool is `undo: { reversible: false }`
    # persist: true              # needs `input:`; the lowering refuses it in increment 1
    # timers: [{ kind: retry, after: 30s, max_attempts: 3 }]   # kinds: retry, run, abandon, delay
```

- `timers:` still takes `kind: retry` (`TimerKind::Retry`,
  `crates/holon-transition-contract/src/lib.rs`). Net revision 2 retires it: a
  retry is `tries` on the token (planned, not in the code) and a guard that bounds them (ADR 0032 §9.1),
  so the kinds a new sidecar declares are `run`, `abandon` and `delay`.
- Places (`take`, `read`, `inhibit`, `input: { place: … }`) are keys of this
  sidecar's `entities:`.
- `input` is one of `{ type_hint: bool | string | number | entity_id:<entity> }`,
  `{ enum: { name, variants } }`, `{ newtype: <Type> }` or `{ place: <place> }`.
  It needs `manual: true`.
- `entity_id:<entity>` names an entity type the system knows. Today the loader
  resolves only this sidecar's own `entities:` keys (to their canonical
  `EntityName`); another integration's type is refused with a typed
  `NotImplemented` until a system-wide entity registry is reachable at load time.
- `effect.tool` is a key of `tools:` whose `effect:` writes. The body is
  `BodyDecl::Tool { tool, args }` with typed `ToolArg`s: a `map` value `input`
  is the answer value (only when the transition declares `input:`), and
  `{ literal: <value> }` is a literal. Any other value is a load error that
  names the argument. Token fields wait for #166.
- A declared `input:` must be bound by some `map` argument, until #166 lets a
  guard read the answer instead.
- `guard` (waits for #166) and `preview` are load errors for now.

The top-level file is `IntegrationFileConfig`; the `entities` and `tools` maps
are deserialized into `McpSidecar` (in `holon-mcp-client`).  Tools without sidecar
entries still appear as operations, but with no `affected_fields` and no undo.
A connection with a `utcp:` manual and no tool that writes offers no operations.
A tool that declares `triggered_by` fails the load: the context
fills a parameter by its role, never by name.

#### Tool Name Normalization

MCP tools use kebab-case (`complete-tasks`), Holon operations use snake_case (`complete_tasks`). `McpOperationProvider` maintains a `tool_name_map` to translate between the two.

#### DI Registration

`McpIntegrationsModule` in `crates/holon-app/src/mcp_integrations.rs` performs
all DI wiring automatically from the YAML directory.  No per-integration Rust
code exists — the old `holon-todoist` crate has been deleted.

Key pieces registered by `McpIntegrationsModule::configure()`:

- **`IntegrationSupervisor`** (async DI singleton, local dependencies only):
  the session factory's step `start_integration_supervisor` calls
  `start(engine)` and continues without waiting for a connect. Each connected
  integration registers `ConnectedOperations` (delegating `operations()` and
  `execute_operation()` to its `McpOperationProvider`) with the dispatcher,
  calls `engine.register_fdw_table()` for each FDW-backed cache table, and
  adds its `sync_engine` with `engine.add_matview_hook()` so FDW cache tables
  subscribe to resource-update notifications at first access. The matview
  manager keeps every added hook.
- **`PendingOAuthFlows`** (root singleton): parked state for OAuth integrations
  awaiting user consent; the frontend calls `complete_oauth(provider_name, code, state)`
  after the browser callback.

#### Reuse Across Integrations

`holon-mcp-client` is integration-agnostic.  The same infrastructure handles
Todoist, Claude History, and any future MCP server — just add a YAML file.  See
[Adding a New External System](#adding-a-new-external-system) above.

### The integration supervisor as a Petri subnet

Status: target design, the shape of epic holon-work #1339 (design card
#1707). The code today is the hand-written `IntegrationSupervisor` above. Its
model is `docs/Testing/ModelChecking/IntegrationSupervisor.tla`.
Rulings it follows: D-di-2b.replace, D-di-3.a, input arcs (Martin
2026-11-23), layering (Martin 2026-11-25), read-modify-write in the commit
(Martin 2026-11-26), PNSHAPE-STANDING, PREMISE1707-F5, CCAP1707-0034.

The supervisor is one colored subnet. Each connection is one instance; its
color is the connection id (the provider name of the sidecar). The instance
holds the connection's state as tokens on places. Everything that reports or
routes a connection reads those places: the conditions, the
`integration_state` status, the attribution registry and the dispatcher. No
code writes a status by hand.

#### Places of one instance

Places are aspects of the integration entity (ADR 0032 §4: tokens per
entity and aspect). All places that the subnet writes are process class
(ADR 0032 §9.4): they live in this process only, they start empty at boot, and
nothing persists or syncs them. No storage engine is their home. A restart
derives the marking again from the inputs.

Inputs. No transition of the subnet writes these places:

| Place | Token | Source |
|---|---|---|
| `SidecarSource[c]` | the declarations that name c: the bundled sidecar and the installed file, each with its content and path, and a version that changes with every change of them | a watched source (ADR 0032 §9.5) over the bundled set and the integrations directory |
| `Enabled[c]` | `enabled`, the configuration state and the state-file path | the enablement store |
| `Clock` | `now` | the Clock place of the executor |
| `SyncHealth[c]` | `Untried`, `Healthy` or `Failing`, with the generation that `register` gave the sync loop | the interface place of c's sync loop, which the sync engine writes |
| `SignalLoss[c]` | the reason the peer's change signals collapsed, with the generation that `register` gave the bound | the interface place of c's inbound signal bound |

Places the subnet writes:

| Place | Token states | Generation |
|---|---|---|
| `Sidecar[c]` | `Declared { origin, config }`, `Valid { origin, config }`, `Failed(cause)` | the generation of c when `load` produced the token |
| `Resolved[c]` | the transport config with its `${VAR}`s resolved | the sidecar generation it was resolved from |
| `Connection[c]` | `Connected { session, discovery }`, `NeedsAuth { auth_url }`, `Ready { discovery }`, `Ended { reason }`, `Failed(cause)` | the sidecar generation the attempt belongs to |
| `List[c]` | `Served`, `Failed(cause)` | the connection's generation |
| `Live[c]` | the effects outside the net that `register` installed | the connection's generation |

- Every `Sidecar[c]` token, `Failed` included, carries `version`: the
  version of `SidecarSource[c]` that `load` read.
- `origin` is `Bundled { superseded }` or `Installed { path }`.
  `superseded` holds the installed path and the incompatibility when an
  installed file for a bundled provider could not be honored.
- `session` is a key into the process-local handle table of the subnet's
  effect host. The table holds the live MCP session (peer, transport and sync
  engine); a token value never holds the handle. Consuming the token closes
  the session.
- `discovery` is `Complete` or `Incomplete(why)`.
- A `Sidecar` cause is `Unusable { path, why }`, `TypeRefused { types }` or
  `Panicked(message)`. A `Connection` cause is `Unconfigured(var)`,
  `Handshake(error)`, `GoLive(error)` or `Panicked(message)`.
- "Connecting" is a marking, not a token state: a `Running` token of
  `resolve` or `connect` for c (petri-workflow compiles effects to `Running`
  places). Its `started` field and the Clock place give the elapsed time.
- `List[c]` exists only when the sidecar declares `holon.list_sync`.

A generation orders the tokens of one instance. It is a counter per
instance, the token of the place `Generation[c]`, which no transition
consumes: `reload` and `switch_off` advance it in their commit, and `load`
reads it. A generation is never compared with a source version: `reload`
compares the source's version with the `version` of the `Sidecar[c]` token,
so the generation advances at most once per change of the source or switch
of `Enabled[c]`, and `reload` never loops.
Because the counter never repeats in a process, a token stamped with a
generation outside the subnet (`SyncHealth[c]`, `SignalLoss[c]`, a `Running`
token) matches only the generation it was started for. A result of an older
generation is stale: the executor drops it by the stale-record rule and the
effect host closes its session. Two generations of one instance never hold
tokens at the same time: each transition that ends a generation (`reload`,
`switch_off`) consumes the tokens of c on all five places above, and `end`
consumes the tokens that a ready connection added. The table "Generation
arcs" below lists each arc.

#### Transitions

Each transition's input arcs are exactly what it reads (Martin 2026-11-23).
An arc to a place with "reads" does not consume the token.

| Transition | Kind | Input arcs | Output arcs | Failure port |
|---|---|---|---|---|
| `load` | effectful, auto | reads `SidecarSource[c]`, `Enabled[c]` (enabled), `Generation[c]`; fires while `Sidecar[c]`, `Resolved[c]`, `Connection[c]`, `List[c]` and `Live[c]` are empty | `Sidecar[c] := Declared` of the current generation, with the source's version as `version` | `Sidecar[c] := Failed(Unusable)`: the file does not parse, has a stale `schema_version`, names another connection's secret, or two files claim c |
| `validate` | pure, auto | consumes `Sidecar[c] = Declared`; reads the shipped capability profiles | `Sidecar[c] := Valid` | `Sidecar[c] := Failed(TypeRefused)` or `Failed(Unusable)` |
| `resolve` | effectful, auto | reads `Sidecar[c] = Valid`, `Enabled[c]` (enabled, configuration); fires while `Connection[c]` and `Resolved[c]` are empty | the resolved transport config (a token on `Resolved[c]`) | `Connection[c] := Failed(Unconfigured)` |
| `connect` | effectful, auto | consumes `Resolved[c]`; reads `Sidecar[c] = Valid` of the same generation | `Connection[c] := Connected` or `NeedsAuth` | `Connection[c] := Failed(Handshake)` |
| `authenticate` | effectful, manual | consumes `Connection[c] = NeedsAuth`; the answer is the OAuth callback (code, state) | the grant in the credential store; `Connection[c]` empty, so `resolve` fires again | `Connection[c] := NeedsAuth` restored, with the cause |
| `register` | effectful, auto | consumes `Connection[c] = Connected`; reads `Sidecar[c] = Valid` of the same generation | `Connection[c] := Ready`, `Live[c]`, `List[c]` | `Connection[c] := Failed(GoLive)`; the teardown retracts every effect it installed |
| `end` | external | fired by the transport's bound; consumes `Connection[c] = Ready`, `Live[c]` and `List[c]` | `Connection[c] := Ended { reason }` | none: the teardown retracts `Live[c]` |
| `switch_off` | auto | reads `Enabled[c]` switched off; consumes the tokens of c on `Sidecar`, `Resolved`, `Connection` (in any state), `List` and `Live` | none: every place of c is empty | none: the teardown retracts `Live[c]` |
| `reload` | auto | reads `SidecarSource[c]` at a version other than the `version` of the `Sidecar[c]` token; consumes the tokens of c on `Sidecar`, `Resolved`, `Connection` (in any state, `Failed` included), `List` and `Live` | every place of c is empty, so `load` fires for the new generation | none: the teardown retracts `Live[c]` |
| `reconnect` | pure, manual | consumes `Connection[c] = Ended` or `Failed` | `Connection[c]` empty, so `resolve` fires again | none |

- `register` does all its refusals before its first effect: entity types,
  the duplicate check of the dispatcher catalog, the derived write
  authorities, the clock grains, the FDW tables, the matview hook, the
  catalog entry and the remote list, then the initial sync request. An
  effect it installed and a later step refused is retracted by its teardown
  (ADR 0032 §9: a failed firing produces nothing inside the net, and an
  effect outside the net needs a compensation).
- A remote list that cannot be served is `List[c] := Failed(cause)`; the
  connection stays `Ready` and serves its other operations.
- `switch_off` fires from every state of `Connection[c]`: `NeedsAuth`,
  `Failed` and `Ended` too. Switching on again loads a new generation.
- `reconnect` consumes only `Connection[c]`: an `Ended` token comes from
  `end`, which already consumed `Live[c]` and `List[c]`, and a `Failed` token
  has neither, because `register` retracts what it installed before it fails.
- A `Running` token of `resolve` or `connect` is not consumed by `reload` or
  `switch_off`, because an effect in flight cannot be recalled. Its result
  belongs to an older generation and the stale-record rule drops it. It does
  not block `resolve` or `connect` of the new generation.
- The supervisor has no retry today, and this design adds none: a
  `Failed(Handshake)` waits for `reconnect` or `reload`. A retry is a later
  behaviour change that needs no new place: `tries` on the token and a guard
  that bounds them (ADR 0032 §9.1).
- A read-modify-write is a pure plan inside the executor's commit
  (Martin 2026-11-26): `reload` and `switch_off` compute the next generation and the derived
  views below compute their values from the marking of the same commit.
- A panic in an effectful transition closes its attempt as `Panicked` and
  lands on the failure port. A panic in the pure `validate` also lands on its
  failure port, as `Sidecar[c] := Failed(Panicked(message))`, with no retry.
  There is no `Poisoned[c]` place: `Declared` is a data token, and ADR 0031
  UT6 gives a `Poisoned` companion only to handle places; a data token goes
  to the declared failure output. So `IntegrationSidecarUnusable` and the
  status `Unavailable` name the panic.

#### Generation arcs

Each row is a transition, each column a place that carries the generation
of c. A cell says what the transition does to the token of c there.

| Transition | `Sidecar` | `Resolved` | `Connection` | `List` | `Live` |
|---|---|---|---|---|---|
| `load` | produces `Declared` | untouched (empty) | untouched (empty) | untouched (empty) | untouched (empty) |
| `validate` | consumes `Declared`, produces `Valid` or `Failed` | untouched | untouched | untouched | untouched |
| `resolve` | reads `Valid` | produces | produces `Failed(Unconfigured)` on failure | untouched | untouched |
| `connect` | reads `Valid` | consumes | produces `Connected`, `NeedsAuth` or `Failed` | untouched | untouched |
| `authenticate` | untouched | untouched (empty) | consumes `NeedsAuth` | untouched (empty) | untouched (empty) |
| `register` | reads `Valid` | untouched (empty) | consumes `Connected`, produces `Ready` or `Failed(GoLive)` | produces, only when ready | produces, only when ready |
| `end` | untouched | untouched (empty) | consumes `Ready`, produces `Ended` | consumes | consumes |
| `reconnect` | untouched | untouched (empty) | consumes `Ended` or `Failed` | untouched (empty) | untouched (empty) |
| `switch_off` | consumes | consumes | consumes, any state | consumes | consumes |
| `reload` | consumes | consumes | consumes, any state | consumes | consumes |

- "untouched (empty)" means the place holds no token of c whenever the
  transition is enabled, so no token of an older generation can stay there.
- `Generation[c]` is no column: no transition consumes it, and only
  `reload` and `switch_off` change it.
- The model checks this table: its invariant `OneGenerationPerInstance` says
  that `Resolved`, `List` and `Live` hold a token of c only beside the
  `Sidecar` and `Connection` tokens of the same generation; its invariant
  `StaleResultsNeverMatch` says that a `Running` connect of an ended
  generation never matches the current attempt; its invariant
  `GenerationPerWorldMove` says that the generations advance at most once
  per source edit or switch, so `reload` never loops; its property
  `EventuallyCleared` says that a switch-off that stays off empties every
  place of c for good; and its property `EventuallyLoadsCurrent` says that a
  source version that stays is eventually the `version` of the `Sidecar[c]`
  token, after any sequence of edits, switches and failures.

#### Derived views

The conditions, the status and the attribution registry are derived places
(ADR 0032 §9.4: evaluated in process). Each is a pure function of the
marking. A derived condition holds exactly while its predicate holds, so its
all-clear is the moment its input tokens change (no hand-written clear).

| Condition kind | Derived from |
|---|---|
| `IntegrationConnectFailed` | `Connection[c] = Failed(cause)`, any cause |
| `IntegrationConnectSlow` | a `Running` token of `connect` for c whose `started` is at least the slow threshold behind `Clock` |
| `IntegrationDiscoveryIncomplete` | `Connection[c] = Ready { discovery: Incomplete(why) }` |
| `IntegrationChangeSignalsCollapsed` | `SignalLoss[c]` of the current generation |
| `IntegrationConnectionEnded` | `Connection[c] = Ended { reason }` |
| `IntegrationWaitingOnKeychain` | a `Running` token of `resolve` for c whose `started` is at least the keychain threshold behind `Clock` |
| `IntegrationNeedsAuth` | `Connection[c] = NeedsAuth { auth_url }` |
| `IntegrationSidecarSuperseded` | `Sidecar[c]` is `Declared` or `Valid` with origin `Bundled { superseded }` |
| `IntegrationNotEnabled` | `SidecarSource[c]` holds an installed file and `Enabled[c]` does not say enabled |
| `IntegrationSidecarNotBundled` | `Enabled[c]` names c and `SidecarSource[c]` holds no declaration |
| `IntegrationSidecarUnusable` | `Sidecar[c] = Failed(Unusable)` or `Failed(Panicked)`, or `List[c] = Failed(cause)` |
| `IntegrationTypeRefused` | `Sidecar[c] = Failed(TypeRefused { types })` |

- Every integration condition kind is a derived place. None is a stored
  token, and none needs a reason for staying outside the net. The two timing
  conditions are not stored either: they read the `Running` token and the
  Clock place.
- The condition subject stays the connection id (the file stem for the two
  kinds that `Enabled[c]` and `SidecarSource[c]` derive alone).
- `ConditionBus` is the in-memory lowering of these places: the subnet's
  lowering raises a condition when its predicate becomes true and clears it
  when the predicate becomes false.

The status of c is a pure function of the marking. The rows overlap; the
first row that matches gives the status:

| Marking of c | Status |
|---|---|
| `Enabled[c]` off | no status; the row reads disabled |
| `Sidecar[c]` empty or `Declared` | `Pending` |
| `Sidecar[c] = Failed`, `Panicked` included | `Unavailable`, with the cause |
| `Running` of `resolve` past the keychain threshold | `WaitingOnKeychain` |
| `Sidecar[c] = Valid` and `Connection[c]` empty, `Connected`, or a `Running` token | `Connecting` |
| `Connection[c] = NeedsAuth` | `NeedsAuth` |
| `Connection[c] = Ready` and c syncs no entity | `Connected` |
| `Connection[c] = Ready` and `SyncHealth[c]` of the current generation is `Untried`, `Healthy`, `Failing` | `Syncing`, `Connected`, `SyncFailing` |
| `Connection[c] = Ended` or `Failed` | `Unavailable`, with the reason or cause |

- The attribution registry is derived from the same marking: the table
  owners from the entities of `Sidecar[c]` (declared before any connect, so a
  failed connect stays attributable), and the status and cause of each owner
  from the status of c.
- The `integration_state` row of c is one lowering of `Enabled[c]` (the
  enablement columns) and the status of c (the status column). The lowering
  is the only writer of the table. It runs in the commit that changes its
  inputs and writes the diff.
- A failed lowering is loud. It raises a condition that names c, the table
  and the error, and the lowering writes again at the next commit; the
  condition clears with the first write that succeeds. A failed lowering is
  never only a log line. The condition kind is new; the impl card that
  derives the status adds it.

#### The dispatcher read

An operation of connection c is enabled only while `Connection[c] = Ready`
in the current generation of `Sidecar[c]`. The catalog entry of c is
derived from that marking (one catalog, ADR 0031): it lists the operations of
c's session while c is ready and none otherwise, and a dispatch binds to the
session of that generation.

- A call that finds no ready instance for its (entity, operation) is refused.
  The refusal reads the marking of every instance whose sidecar declares that
  entity and names the first place that is not ready and its state, for
  example "todoist: connection Failed(handshake: ...)", "todoist: sidecar
  Failed(unusable: ...)" or "todoist: connection connecting since 4 s". It
  names the same cause as the condition.
- Today the dispatcher refuses a write to a not-yet-connected integration's
  entity by reading the attribution registry. The refusal reads the marking
  instead; the attribution registry is a derived view of it (below the
  derived views table), so both name the same state.
- The dispatch does not wait. A caller that wants to wait observes the place
  (the observable place of ruling D-di-3.a) and calls again.
- A call in flight when `end` fires returns an error that names
  `Connection[c] = Ended { reason }`.
- Entity names are prefixed per connection and the catalog refuses a
  duplicate at `register`, so one (entity, operation) has at most one
  instance. Routing among instances is the catalog's job.
- Deleted: the shared list router (`ConfiguredRemoteLists` serving many
  connections), its `refusals` list, its "many" arm and its `no_route`
  message. The remote list of c is one more operation of instance c, enabled
  while `Connection[c] = Ready` and `List[c] = Served`.
- One list operation per connection replaces the one shared list operation
  of ADR 0034 when the impl card of the dispatcher read lands; that card
  amends ADR 0034 (ruling CCAP1707-0034).

#### Layer and start

- The subnet is a `holon-net` net (L2, [PetriNetLayers.md](PetriNetLayers.md)):
  its tokens are Holon values, its places carry Holon names, and its
  lowerings write the `ConditionBus` and the `integration_state` table. It runs
  on the `petri-workflow` executor (L1), which compiles its effects, `Running`
  tokens, failure ports, the Clock place, derived places and token classes,
  through the `holon-net-shell` shell, as the device-key net does.
- The session factory starts it at the step that starts the supervisor today,
  after the engine exists: it builds the shell, starts its effect driver and
  writes the first `SidecarSource` and `Enabled` tokens as external writes.
  Boot does not wait for any connect.
- The DI module registers the net and its effect host in place of
  `IntegrationSupervisor`. When the net becomes the DI executor (ruling
  D-di-2b.replace), the subnet becomes a colored subnet of the kernel net
  with no change of shape.

#### Scenarios

| Scenario | Outcome |
|---|---|
| Two good connections | Each instance runs `load`, `validate`, `resolve`, `connect`, `register` alone; both reach `Ready`, both catalog entries exist, each status reads `Syncing` then `Connected`. |
| One sidecar broken, and a call for its operation | Its `Sidecar[c] = Failed(Unusable)`; `IntegrationSidecarUnusable` holds and the status reads `Unavailable`. The call is refused with "c: sidecar Failed(unusable: why)", the condition's cause. The other connection is unaffected. |
| Sidecar fixed at run time | The watched source holds a version other than the `version` of the `Failed` token, also after a switch-off and a switch-on; `reload` consumes the `Failed` token and advances the generation; `load` and `validate` produce the tokens of the next generation with the new version; the condition clears because its predicate is false; the connection reaches `Ready` with no restart. |
| Boot before the sidecars load | `Sidecar[c]` is empty; the status reads `Pending`; a call is refused with "c: sidecar not loaded yet" and does not wait. |
| Needs auth, then auth given | `connect` yields `NeedsAuth { auth_url }`; the condition and the `NeedsAuth` status hold. The OAuth callback answers `authenticate`, which stores the grant; `resolve` and `connect` fire again and c reaches `Ready`; the condition clears. |
| Connection ends mid-call | The transport's bound fires `end`; `Connection[c] = Ended { reason }`; the call in flight returns an error that names it; new calls are refused with the same reason; `IntegrationConnectionEnded` holds; `reconnect` or `reload` brings c back. |
| Integration disabled | `Enabled[c]` turns off; `switch_off` consumes every token of c, in any state of `Connection[c]`, and retracts `Live[c]`; the catalog entry is gone; `IntegrationNeedsAuth` and every other condition of c clear, except `IntegrationNotEnabled`, which holds while an installed file names c; a call is refused with "c: switched off". |
| A device without the sidecar binary | `connect` fails to spawn the command; `Connection[c] = Failed(Handshake)` with the cause "not installed" or "not on PATH"; `IntegrationConnectFailed` holds; the other connections run. |

#### What is deleted

- Every hand-written `record_status` call and its "logged, not fatal"
  branch: the status and the attribution registry are derived.
- Every hand-written condition emit and clear of the supervisor, the
  switch-off watcher of `NeedsAuth` included: the conditions are derived.
- The load-time lists of superseded, ignored, inert and refused sidecars:
  `load` and `validate` produce `Sidecar[c]`, and an inert connection is
  `resolve`'s `Failed(Unconfigured)`.
- The per-connection watcher tasks for sync health, signal loss and
  transport end: they become the input places `SyncHealth[c]`, `SignalLoss[c]`
  and the external `end`.
- The held list of connected integrations: the effect host's handle table,
  keyed by the session tokens.
- The shared list router, its `refusals`, its "many" arm and `no_route`.

### Linking to Integration Entities

Blocks link to integration entities through the ordinary `[[…]]` link surface.
The link target is the entity's URI — the integration's entity name (with its
prefix) as the scheme, the foreign id as the path:

```org
See [[cc-session:0f3a1c88-…][refactor the matview lease]] for the trail.
```

**Classification is three-state.** A link target whose text has URI scheme
shape (RFC 3986: a letter followed by letters/digits/`+`/`-`/`.`, then a
colon with no space after it) is never a page name. `http://`, `https://` and
`mailto:` targets are external links; every other one is an entity link. The
states:

1. Scheme registered (a declared integration entity, or a built-in such as
   `block:`/`tag:`) → a resolved entity link.
2. Scheme not registered → an *unknown-scheme* link, which GPUI renders muted
   with a wavy underline. It is never turned into a page. A path with a
   scheme-shaped segment (`Areas/cc-session:abc`) is in this class too, but is
   painted like an ordinary link.
3. Anything else — no colon, or a colon followed by a space (`[[Ketosis: How
   to lose weight]]`) — is a page link.

The scheme shape is reserved: page names may not look like URI schemes
(page creation rejects them and suggests `/` for hierarchy, e.g.
`Areas/Work`), and registering an integration fails loudly if an existing
page name collides with its scheme. Two reasons: this mirrors org-mode's own
typed-link semantics, so files stay portable to Emacs; and it makes
classification stable under configuration change — enabling or disabling an
integration only moves its links between *resolved* and *unknown-scheme*,
never across the page/entity boundary, and never rewrites bytes on disk.

**Resolution is total; presence is a display concern.** An entity link
resolves at parse time to its URI — it is never dangling and never waits for
a fetch. Whether the entity's data is *present* is disclosed at render:

| State | Condition | Rendering |
|---|---|---|
| Present | cache row exists for the URI | link label, or the profile's title column |
| Pending | scheme registered, row not yet fetched | the URI, muted, marked "not yet fetched" |

A pending link never shows a fabricated title. Rendering a link does not
trigger a fetch — priming stays with the entity page, so scrolling past a
link cannot fan out MCP calls.

**Backlinks and the entity page need no special machinery.** The backlinks
view keys on the resolved target id, whatever its scheme, so focusing an
entity lists every block that links to it. The entity's page is its single
cache row rendered through the entity's profile, followed by that backlinks
section — a parameterized query, not a page template. Today no such page can be
opened: `navigation.focus` accepts only `block:` targets, and a click on a link
to an integration entity places the caret.

**Entities stay out of block storage.** A foreign entity never gets a row in
the block tables: block rows imply an org-file home, CRDT replication, and
user-editable lifecycle — all owned by the user, while the entity is owned by
its provider. The dividing rule is *state lives in the store whose owner
authors it* (see Principles, "State Ownership"): the entity's own data lives
in its integration cache table; everything the user says *about* the entity —
notes, tags, extra properties — lives in ordinary blocks that link to it, and
the backlinks section aggregates them on the entity's page. A user who wants
an entity in their outline creates a block referencing it (an `entity::
<uri>` property plus an embedded view); every block operation then applies to
that block — moving, tagging, or deleting the *reference*, which is the only
coherent meaning, since the entity itself is not the user's to move or
delete.

## Frontend Architecture

Holon's primary frontend is **GPUI** — a native Rust desktop application. The Dioxus-web frontend (see below) is a **prototype**: the core works, but it is not actively tested. See [Engine.md §Supported Frontends](Engine.md) for the full status table.

### Dioxus-Web Frontend (Prototype)

Inversion of Control: the frontend asks for what to render, the backend
resolves everything. `holon-frontend` and `BackendEngine` run inside a
dedicated `wasm32-wasip1-threads` Web Worker (the `holon-worker` crate).
`frontends/dioxus-web` still depends on `holon-frontend`, `holon-api`, and
`holon-macros` at compile time for the shared render types — which is why it
needs its own rot guard (`just check-dioxus-web-wasm`) — but at RUNTIME the
process boundary carries nothing except the JSON wire format over
`postMessage`; there is no FFI and no shared engine handle. The backend
surface the worker drives (all signatures verified against the code):

```rust
// crates/holon/src/api/block_domain.rs — resolve a block into a render
// expression plus a CDC stream (first batch = initial query results):
impl BlockDomain {
    pub async fn render_entity(
        &self,
        block_id: &EntityUri,
        preferred_variant: &Option<String>,
    ) -> Result<(RenderExpr, RowChangeStream)>;
}

// crates/holon/src/api/ui_watcher.rs — watch a block's UI; re-renders via
// render_entity() on structural change, streams UiEvents + data deltas:
pub async fn watch_ui(engine: Arc<BackendEngine>, block_id: EntityUri)
    -> Result<WatchHandle>;  // WatchHandle: crates/holon-api/src/streaming.rs

// crates/holon-frontend/src/lib.rs — frontend dispatches user actions:
impl FrontendSession {
    pub fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: HashMap<String, Value>,
    ) -> BoxFuture<'static, Result<holon_api::OpOutcome>>;
}
```

The frontend never sends queries — it only sends block IDs and receives render
instructions. Clicks become writes through one funnel: display builders build
an `OperationIntent`, `intent_to_wire()`
(`frontends/dioxus-web/src/editor.rs`) serializes it, and the worker's
`dispatch_intent_chain` runs it through `FrontendSession::execute_operation`.

### Reactive Updates

The frontend subscribes to `ViewModel` snapshots produced by
`ReactiveEngine::watch` (`crates/holon-frontend/src/reactive.rs`) inside the
worker, and bridges the `WatchEnvelope` messages into a Dioxus signal
(`frontends/dioxus-web/src/main.rs`). The callback given to
`WorkerBridge::on_snapshot` deserializes each envelope into a
`Signal<Option<ViewModel>>`, and `BootState` flips to `Ready` only on the first envelope that actually carries a
projection — a subscription that never delivers must not read as green.

No explicit refresh calls — UI state derives from the change stream, and
Dioxus's fine-grained reactivity handles re-rendering.

### MCP Apps Rendering in Dioxus

> **Status: target architecture** — same caveat as the MCP Apps banner above; no `AppBridge` or `McpAppView` exists in the code yet.

The MCP Apps host component renders sandboxed iframes through Dioxus's native `iframe` element support:

```rust
fn McpAppView(server: String, tool_name: String, resource_uri: String) -> Element {
    let app_bridge = use_coroutine(|mut rx| async move {
        let bridge = AppBridge::new(&server, &tool_name, &resource_uri).await;
        while let Some(msg) = rx.next().await {
            bridge.handle_message(msg).await;
        }
    });

    rsx! {
        iframe {
            src: "{resource_uri}",
            sandbox: "allow-scripts",
            onload: move |_| app_bridge.send(AppBridgeMsg::Initialize),
        }
    }
}
```

Because Dioxus runs in the browser, `web-sys` provides direct access to `postMessage`, `MessageEvent`, and iframe lifecycle hooks — no platform abstraction layer needed.

## Dependency Injection

The project uses **fluxdi** for service composition. The composition root is `crates/holon-app/src/wiring.rs` (`FrontendInjectorExt::add_frontend`), which assembles the full session with conditional Loro and OrgMode modules. See [Principles.md §Dependency Injection](Principles.md#dependency-injection) for details.
