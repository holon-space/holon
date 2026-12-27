# archlint — Architecture Linter

*Part of [Architecture](../Architecture.md)*

## What it is

`archlint` is a fast, layered linter that enforces holon's architectural
rules. It lives at the repo root in `archlint/` and runs in three places:

1. **Per-edit hook** — wired into Claude Code's `PostToolUse` (matcher
   `Write|Edit|MultiEdit`). Every file write triggers `archlint hook`,
   which lints the changed file in ~150 ms and surfaces violations
   inline. The wiring is in `.claude/settings.local.json`, which is
   git-ignored: each checkout sets it up for itself.
2. **Landing gate** — `just landing-gate` runs `archlint --all` through
   `just analyze-arch`, and again through `just gate-arch`: the test
   `archlint_all_passes` in
   `crates/holon-architecture-tests/tests/architecture_rules.rs` shells
   out to `archlint --all` and panics with the diagnostic on failure.
   The GitHub CI workflows do not run it.
3. **On-demand** — `archlint check FILE`, `archlint --all`,
   `archlint dylint`, `archlint discover` for ad-hoc runs.

`archlint` replaces the previous ~1100-line cargo arch-test
implementation. The cargo path was too slow for a per-edit hook (some
tests took 30+ minutes) and couldn't drive the same rules from a
single source of truth.

## Three rule layers

```
┌──────────────────────────────────────────────────────────┐
│                  archlint check FILE                     │
│                  archlint hook                           │
│                  archlint --all                          │
└─────────────┬────────────────────────────────────────────┘
              │
   ┌──────────┴──────────┬────────────────────┐
   ▼                     ▼                    ▼
┌──────────┐     ┌──────────────┐    ┌──────────────────┐
│ ast-grep │     │  ripgrep     │    │  dylint cdylib   │
│   YAML   │     │  smell TOML  │    │ archlint dylint  │
│ ─────────│     │ ─────────────│    │ ─────────────────│
│ rules/   │     │ smells/      │    │ dylint/<name>/   │
│ ~5–50 ms │     │ <10 ms       │    │ ~1–2 s warm      │
│ per file │     │ per file     │    │ per crate; 70 s  │
│          │     │              │    │ cold cascade     │
│ CST      │     │ raw text     │    │ rustc HIR + type │
│ shapes   │     │ regex        │    │ resolution       │
└──────────┘     └──────────────┘    └──────────────────┘
```

| Need | Use |
|---|---|
| Match a textual pattern in source | smell (TOML) |
| Match a CST shape (no type info needed) | ast-grep YAML |
| Distinguish `Result.ok()` from `Option.ok()` | dylint |
| Resolve trait impls / call paths | dylint |
| Cross-function flow analysis | dylint |

Default to ast-grep when in doubt — it's an order of magnitude faster
to author and run. dylint is the right tool when correctness genuinely
depends on type information.

The first two layers run in `archlint --all` and the per-edit hook
(combined budget ~2 s for the full repo). The dylint layer runs only
via `archlint dylint` because it actually compiles target code with
`cargo check`; warm-cache cost is seconds-per-crate, cold cascade is
tens of seconds.

## File layout

```
archlint/
├── archlint                  # bash wrapper (picks Python ≥ 3.11)
├── archlint.py               # the runner
├── sgconfig.yml              # ast-grep config (ruleDirs: [rules])
├── rules/                    # ast-grep YAML rules — one file per rule
│   ├── ok.yml                                  # `.ok()` defensive pattern
│   ├── filter_map_ok.yml                       # `filter_map(|_| ... .ok())`
│   ├── unwrap_or_default.yml                   # `serde_json::from_*().unwrap_or_default()`
│   ├── no-block-on-in-async.yml                # block_on inside async fn
│   ├── no-jsonb-as-string.yml                  # `.as_string()` on jsonb cols
│   ├── no-panic-in-guard-sql.yml               # panic/assert in a guard-SQL builder
│   └── no-underscore-params.yml                # `fn f(_x: T)` masking unused
├── smells/                   # ripgrep regex smells (TOML) — smell ids in the production table below
│   ├── words.toml            # vocabulary smells (fallback / compatibility / …)
│   ├── imports.toml          # crate-boundary import + manifest smells
│   ├── focus.toml            # focus/navigation mutation smells
│   ├── entity_uri.toml       # EntityUri parse-boundary smells
│   ├── block_writes.toml     # sole_block_writer (single raw-SQL writer for block tables)
│   ├── order_minting.toml    # order_minting (fractional-index minting monopoly)
│   ├── identity_minting.toml # identity_minting (entity-id minting monopoly)
│   ├── physical_time.toml    # physical_time (clock reads outside the Clock port)
│   ├── file_access.toml      # file_access (the file sync core opens no file)
│   ├── keychain_grant.toml   # login_keychain_grant_callers
│   ├── frontend_builders.toml # platform-builder smells
│   └── pbt_transitions.toml  # PBT transition / SUT-handle discipline smells
├── dylint/                   # type-aware Rust lints (cdylib via dylint 5.0)
│   ├── README.md
│   ├── result_to_none/                       # `match r { Ok(x) => Some(x), Err(_) => None }`
│   ├── error_to_option_via_ok_question/      # `expr.ok()?` in Option-returning fn
│   ├── unit_error_type/                      # `Result<T, ()>`
│   ├── hardcoded_table_name/                 # matview names as bare literals
│   └── serde_skip_default_on_deserialize/    # silently-defaulted Deserialize fields
├── baseline.txt              # accepted violations; `--all` fails on new and on stale entries
└── cache/
    └── jsonb-fields.json     # built by `archlint discover`; auto-refreshed
                              # when crates/**/*.rs is newer than cache mtime
```

## Suppression — the ALLOW protocol

Most rules emit a diagnostic that names a canonical ALLOW tag in its
own message text (e.g. `// ALLOW(block_on): <reason>`). archlint
auto-discovers these tags by scanning each rule's message — there is
no side-table of aliases. This means the canonical name lives with the
rule definition, and renaming the rule id doesn't break existing
suppressions in the codebase.

A diagnostic is suppressed when:

- The rule id appears as `// ALLOW(<rule_id>)`, OR
- Any tag mentioned via `ALLOW(<tag>)` in the rule's message appears as
  `// ALLOW(<tag>)`,

on the same line, in the block of `//` comment lines directly above the
match start, or on any line within the matched span (multi-line ast-grep
matches are common). In a `Cargo.toml` only the same line counts.

`archlint --all` also accepts each violation that `archlint/baseline.txt`
lists. A baseline entry that does not fire any more is an error;
`archlint --update-baseline` rewrites the file. `check` and `hook` do not
read the baseline.

For dylint lints, the standard rustc attribute applies:
`#[allow(<lint_name>)]`.

## How to add a rule

### Add an ast-grep YAML rule

```sh
$EDITOR archlint/rules/<rule_id>.yml
```

Schema:

```yaml
id: my-rule
language: rust
severity: error
message: |
  What it catches and why. End with:
  To suppress: `// ALLOW(my_rule_tag): <reason>`
rule:
  pattern: $EXPR.something()
  # optional `inside:` / `not:` / `constraints:`
```

The runner reads `archlint/rules/*.yml` automatically. No registry
to update. The ALLOW tag is whatever you put in the message.

### Add a regex smell

```sh
$EDITOR archlint/smells/<group>.toml
```

```toml
[[smell]]
id = "my_smell"
pattern = '\bsuspicious_word\b'
files = "**/*.rs"
exclude = ["frontends/mcp/**"]
case_sensitive = false
message = """
What this catches. To suppress: // ALLOW(my_smell): <reason>
"""
```

### Add a dylint lint

```sh
cd archlint/dylint
cargo dylint new --isolate <lint_name>
```

Implement `LateLintPass` in `src/lib.rs`, write a UI fixture in
`ui/main.rs`, copy actual stderr to `ui/main.stderr` to bless. The
runner picks up new lints by directory presence — no registry update.

See `archlint/dylint/README.md` for the full conventions.

## Configuration knobs

| Flag / env | Effect |
|---|---|
| `archlint --format=json` | Stable JSON shape on stdout: `{version, violations, files_scanned, diagnostics: [{id, file, line, message}]}`. Always emitted, even at 0 violations. |
| `archlint dylint --no-deps` | Forwarded to `cargo dylint --no-deps`; skip workspace-mate packages when running on a single crate. |
| `archlint dylint --abort-on-failure` | Opt out of `--keep-going`; bail on first per-crate failure. |
| `CARGO_NET_GIT_FETCH_WITH_CLI=true` | Set automatically for `archlint dylint` to bypass macOS libgit2 SSL flakiness. |

## Performance budget

| Scenario | Wall time |
|---|---|
| Per-file hook (ast-grep + smells, single .rs) | ~150 ms |
| `archlint --all` (full repo, ~700 .rs files) | ~2 s |
| `archlint dylint`, warm, no source change (small crate) | ~1.8 s |
| `archlint dylint`, warm, after edit | ~1.5 s |
| `archlint dylint`, cold cascade (one-time) | ~70 s |
| `cargo test --workspace` (the wrapper) | ~2.1 s |

The 10-second `PostToolUse` hook timeout has ~7 s of headroom on the
fastest path.

## Production rule set (current)

This table is a hand-maintained inventory and rots. Regenerate it from the
definitions: `grep '^id = ' archlint/smells/*.toml`,
`grep '^id:' archlint/rules/*.yml`, `ls archlint/dylint/`.

| Rule id | Layer | Tag | Maps to |
|---|---|---|---|
| `no-underscore-params` | ast-grep | `unused_param` | unused-variable warning suppression hygiene |
| `no-block-on-in-async` | ast-grep | `block_on` | `tokio::Runtime::block_on` inside async deadlocks |
| `jsonb-as-string` | ast-grep | `jsonb_as_string` | `Value::as_string()` on `#[jsonb]` cols always returns None |
| `no-panic-in-guard-sql` | ast-grep | — | `panic!` / `assert!` / `unreachable!` in a guard-SQL function of `holon-pattern` |
| `ok` | ast-grep | `ok` | `.ok()` on Result discards the error |
| `filter_map_ok` | ast-grep | `filter_map_ok` | `iter.filter_map(\|_\| ... .ok())` drops errors silently |
| `unwrap_or_default` | ast-grep | `unwrap_or_default` | `serde_json::from_*().unwrap_or_default()` masks corrupt data |
| `loro` / `turso` | smell | `loro` / `turso` | `holon-orgmode` must not import Loro/Turso directly |
| `platform` | smell | `platform` | `holon-frontend` must be platform-agnostic |
| `raw_sql_in_frontend` | smell | `sql` | Frontends must not contain raw SQL (mcp exempt) |
| `frontend-provider-dep` | smell | `frontend-provider-dep` | Frontend Cargo.toml must not depend on provider crates |
| `frontend-storage-backend` | smell | `frontend-storage-backend` | `holon-frontend` must not import Loro/Turso/RowChangeStream |
| `frontend-raw-sql` | smell | `frontend-raw-sql` | No raw SQL in `holon-frontend` (storage-agnostic ViewModel layer) |
| `orgmode-raw-sql` | smell | `orgmode-raw-sql` | No raw SQL in `holon-orgmode`; the SQL-backed seam impls live in `holon-app` |
| `orgmode-holon-dep` / `orgmode-holon-dep-manifest` | smell | same as id | `holon-orgmode` must not depend on the `holon` engine crate (source imports / Cargo.toml) |
| `mcp-client-holon-dep` / `mcp-client-holon-dep-manifest` | smell | same as id | `holon-mcp-client` must not import the `holon` engine crate (source imports / Cargo.toml) |
| `global_registry` | smell | `global_registry` | No `Arc<RwLock<HashMap<String, Entity<…>>>>` registries |
| `api-storage-backend` / `api-storage-backend-manifest` | smell | same as id | `holon-api` and its satellite crates must not depend on Loro/Turso (source imports / Cargo.toml) |
| `api-frontend-dep` | smell | `api-frontend-dep` | `holon-api` and its satellite crates must not import a frontend toolkit |
| `decision-core-no-home` | smell | `decision-core-no-home` | `holon-api/src/decision.rs` must not name `Block`, `decision_block` or `task_state` |
| `dd_outside_holon_views` / `dd_outside_holon_views_manifest` | smell | same as id | Only `holon-views` uses `differential-dataflow` / `timely` (source / Cargo.toml) |
| `fallback` | smell | `fallback` | The word "fallback" usually means a hidden failure mode |
| `compatibility` | smell | `compatibility` | "Compatibility" usually means a backwards-compat shim to delete |
| `direct_focus_mutation` | smell | `direct_focus_mutation` | `ui_state.set_focus(...)` outside the canonical setter |
| `navigation_execute_op` | smell | `navigation_execute_op` | `execute_op("navigation", ...)` outside the provider |
| `focus-no-from-raw` | smell | `focus-no-from-raw` | `EntityUri::from_raw` in the focus/navigation routing layer |
| `entity_uri_from_raw` | smell | `entity_uri_from_raw` | `EntityUri::from_raw` outside true parse boundaries |
| `entity_uri_parse_default` | smell | `entity_uri_parse_default` | `EntityUri::parse(..).unwrap_or[_else](..)` silently substituting a default |
| `entity_uri_block_panics_on_bad_input` | smell | `entity_uri_block_panics_on_bad_input` | `EntityUri::block(..)` as a parse fallback, or `EntityUri::block("")` |
| `raw_row_id_column` | smell | `raw_row_id_column` | Raw read of a row's `id` column in `holon-api`, `holon-frontend` or the GPUI and TUI frontends — use `holon_api::row_id_of` |
| `raw_block_id_widget_param` | smell | `raw_block_id_widget_param` | `block_id: String` in a shadow-builder signature |
| `builder-click-intent-map` | smell | `builder-click-intent-map` | A platform builder that resolves click modifiers itself instead of `click_intents` |
| `routing_payload_key` | smell | `routing_payload_key` | `"_routing_*"` string literals — typed `Event` fields should be used instead |
| `sort_key_writer` | smell | `sort_key_writer` | Producer-side `sort_key` write in `holon-orgmode` — emit `after_block_id` instead |
| `order_minting` | smell | `order_minting` | `gen_key_between` / `new_child_anchor` outside the sibling-set's order owner (Model.md invariants 2/10) |
| `identity_minting` | smell | `identity_minting` | `EntityUri::block_random` / `Uuid::new_v4` outside `holon-api/src/identity_minting.rs` and the listed exemptions |
| `sole_block_writer` | smell | `sole_block_writer` | Raw SQL write to `block`/`block_raw` outside the sanctioned single writer |
| `deleted_cell_symbol` | smell | `deleted_cell_symbol` | Pre-Phase-2 symbols reappearing (`BlockContentResolver`, `live_content`, watermark fields) |
| `loro_doc_escape` | smell | `loro_doc_escape` | Raw `LoroDocument::doc()` — use `with_read` / `with_write` |
| `login_keychain_grant_callers` | smell | `login_keychain_grant_callers` | `grant_login_keychain` called outside a shipped entry point |
| `physical_time` | smell | `physical_time` | A direct clock read or timer (`Instant::now`, `SystemTime::now`, `tokio::time::sleep`, `thread::sleep`, …) outside the `Clock` port in `holon-api/src/clock.rs`; product code only, test code excluded |
| `file_access` | smell | `file_access` | `crates/holon-file-sync/src` opens a file (`std::fs`, `tokio::fs`, `File::open`, …) instead of returning an Effect for the shell's `FilePort`; test modules excluded. It reads text, not types: `Path::exists()` is not seen |
| `pbt-transition-helper-concrete-ref` | smell | `pbt-transition-helper-concrete-ref` | PBT transition helpers binding to concrete `ReferenceState` instead of capability traits |
| `pbt-slice-invariant-foreign-module` | smell | `pbt-slice-invariant-foreign-module` | Slice test importing `Inv*` from outside `invariants::bodies::` |
| `pbt-transition-apply-intent` | smell | `pbt-transition-apply-intent` | PBT transition bodies calling `.apply_intent(...)` (bypasses user-input pipeline) |
| `pbt-sut-handle-frontend-simulation` | smell | `pbt-sut-handle-frontend-simulation` | `interpret_pure` / `HeadlessBuilderServices::new` / `EditorViewModel::from_view_model` in SUT handle |
| `no-handoff-md-at-repo-root` | hardcoded | — | `HANDOFF_*.md` at the repo root is forbidden (AC-7) |
| `catch_unwind_debug` | hardcoded | `catch_unwind_debug` | `catch_unwind` + `debug!()` swallowing panics |
| `no-scattered-match-as-str` | aggregate (--all only) | — | Same string set in `match s.as_str()` across 3+ files → use enum |
| `result_to_none` | dylint | `result_to_none` | `match r { Ok(x) => Some(x), Err(_) => None }` |
| `error_to_option_via_ok_question` | dylint | `error_to_option_via_ok_question` | `expr.ok()?` where expr: Result and fn returns Option |
| `unit_error_type` | dylint | `unit_error_type` | `Result<T, ()>` carries no error info |
| `hardcoded_table_name` | dylint | `hardcoded_table_name` | matview/junction names as bare string literals |
| `serde_skip_default_on_deserialize` | dylint | `serde_skip_default_on_deserialize` | `#[serde(skip*)]` on `derive(Deserialize)` field |

### Cell-architecture rules (added by the Cells plan)

These gates lock in the Cells architecture (see [Storage](Storage.md), [Sync](Sync.md), [Operations](Operations.md)). They land per phase and tighten as fields move to cells.

| Rule id | Status | Layer | Tag | What it catches |
|---------|--------|-------|-----|-----------------|
| `deleted_cell_symbol` | **Implemented** (smells/words.toml) | smell | `deleted_cell_symbol` | `BlockContentResolver` / `live_content` / `set_live_content` / `EditableTextProvider` / `with_content_resolver` / `_expected_*` watermark fields reappearing in source |
| `sole_block_writer` | **Implemented** (smells/block_writes.toml) | smell | `sole_block_writer` | Direct `INSERT INTO` / `UPDATE` / `DELETE FROM` on `block` or `block_raw` outside the Loro projection and the SQL block operations |
| `no-block-content-resolver` | Planned | ast-grep | `no_block_content_resolver` | Re-introducing any `*ContentResolver` trait or struct for blocks |
| `cells-only-constructed-in-registry-layer` | Planned | ast-grep | `cells_construct` | `Cell::new` and cell backing constructors callable only from cell-registry code + tests |
| `no-raw-mutable-for-cell-fields` | Planned | ast-grep | `cell_field_mutable` | `Mutable<T>` for entity field types outside cell-registry crates (deny-list grows per migrated field) |
| `no-inbound-loro-sync-runtime` | Planned | smell | `loro_inbound_runtime` | Re-introducing the runtime SQL→Loro inbound subscription path; only startup seeding is allowed |

## Related

- `CLAUDE.md` — the "Fail Loud, Never Fake" and
  "Parse, Don't Validate" philosophies that the lints encode.
- `crates/holon-architecture-tests/tests/architecture_rules.rs` —
  the cargo wrapper that runs `archlint --all` in `just gate-arch`,
  beside structural tests that are written in Rust.
- `archlint/dylint/README.md` — when to choose dylint vs ast-grep,
  how to add a new lint, measured per-lint cost.
- `devlog/2026-05-05-archlint-prototype.md` — the initial design
  notes and parity matrix vs the previous cargo arch-tests.
