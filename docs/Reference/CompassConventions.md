# Compass Property Conventions

The Compass layer (docs/Vision/LongTerm.md §"The Compass Layer: Intention as
Data") stores intention as ordinary blocks. Five drawer keys carry the whole
schema; everything else is content.

## The key set

| Key | Value grammar | Example |
|---|---|---|
| `compass` | the item type: `mission`, `problem`, `goal`, `strategy`, `challenge`, `dimension-current`, `dimension-ideal` | `:compass: goal` |
| `contributes-to` | space- or comma-separated bare block IDs; omit the key when the item advances nothing | `:contributes-to: compass-m1` |
| `last-reviewed` | ISO date or ISO datetime | `:last-reviewed: 2026-08-11` |
| `provenance` | `explicit` \| `inferred` \| `deduced` | `:provenance: explicit` |
| `review-cadence` | ISO-8601 duration | `:review-cadence: P30D` |

`contributes-to` (formerly `leads-to`) encodes one edge of the spine
`task → strategy → goal → mission`. Problems point at the mission they serve,
challenges at the strategy that works on them, a dimension's current state at its
ideal state, and an ideal state at its mission.

## The rules

1. **Lowercase kebab-case.** Never take the name of a key that Holon owns. The
   parser reads a typed key (`TypedDrawerKey`: `ID`, `REQUIRES`, `TAGS`,
   `COLLAPSED`, `WIDGET_ONLY`, `priority`, ...) in any case, so lowercase does
   not prevent a collision. The drawer also leaves out the names that
   `is_hidden_drawer_key` lists (`SCHEDULED`, `TODO`, `level`, ...).
2. **Never prefix a key with `_`.** In a block's property bag these keys are
   Holon's own. A `_` key that a file holds is stored behind a `\`
   (`AuthoredKey`) and is written back. An operation of a user or an agent
   is refused when it writes a key that the parser (`PARSER_CARRIERS`) or the
   engine (`ENGINE_OWNED_PARAM_KEYS`) owns; another `_` key that it writes stays
   in the store and does not reach the file.
3. **Never author an empty value.** The parser keeps a key without a value as
   an empty value, which says nothing. Omit the whole key instead — for
   `contributes-to` that is how the empty edge set is written, exactly as for
   `:REQUIRES:`. The legacy `none` sentinel still parses to the empty set, and
   the renderer drops it on write-back.
4. **Author the drawer in ASCII-alphabetical order, after `:ID:`.** Authored
   drawer order is replayed from `_drawer_order`, which the `_`-prefix filter
   removes from the DRAWER only — the carrier persists in the stored properties
   bag on both production write legs, the Loro projection writer and the
   file-ingest param builder, and comes back on the store-origin render path
   (pinned by `crates/holon-app/tests/org_store_org_round_trip.rs`; strip the
   carrier by hand and the same renderer alphabetizes). Alphabetical authoring is
   therefore a determinism convention, not a loss mitigation: it makes the
   template identical to the renderer's carrier-less fallback, so documents
   stay byte-stable even where a carrier is absent (a block that did
   not come from a file). The sort is byte-wise, so uppercase keys sort first:
   `ID`, `TEMPLATE`, `TEMPLATE_VARS`, `compass`, `contributes-to`,
   `last-reviewed`, `provenance`, `review-cadence`.
5. **Values are opaque text.** Multiword values, ISO datetimes, org links, and
   org markup characters survive verbatim. No escaping is needed.

## Why

The recommended key set is pinned by
`recommended_compass_key_set_is_byte_stable` in
`crates/holon-org-format/tests/compass_property_key_probe.rs`.

`contributes-to` is a TYPED EDGE, not a drawer string: the parser lifts it into
`Block.contributes_to` at the boundary and the renderer rebuilds the key from
the junction-hydrated set, with the scheme stripped and the ids sorted (the
junction hydration is unordered, so a sorted canonical form is what makes the
round trip deterministic). Authoring form is therefore BARE IDS only — the
`[[Page Name]]` link form names no block id, and the parser refuses a file that
uses it here. Pinned by `compass_edges_survive_the_store_as_typed_edges`
in `crates/holon-app/tests/org_store_org_round_trip.rs`.

Underscores in identifiers do NOT get mangled.

`crates/holon-app/tests/org_store_org_round_trip.rs` drives a real
pair (parse → SqlOperationProvider → Turso → CacheBlockReader → OrgRenderer)
through both production write legs — the Loro projection writer and the
org-ingest param builder — and pins that authored drawer order survives.

## Relation to Vision §3.1

docs/Vision.md §3.1 names the freshness triple `provenance` / `last_updated` /
`review_cadence`. The Compass spelling is `last-reviewed` and `review-cadence`:
kebab-case per rule 1, and `last-reviewed` rather than `last_updated` because
the Watcher's question is when a human last CONFIRMED the item, not when bytes
last changed.

## Templates

`assets/default/Compass.org` ships one template per item type, plus the
life-dimension current/ideal pair. Each declares its slots in
`:TEMPLATE_VARS:`; `reviewed` has no default so instantiation fails loudly
rather than minting a stale review date.

## `contributes-to` vs `requires` (ruled 2026-08-11)

Two different modal strengths, two different homes — do not conflate:

- `contributes-to` (`Block.contributes_to`, `block_contributes_to` junction):
  CONTRIBUTION. Doing X advances Y; neither necessary nor sufficient. It is there
  for the agenda query ("what advances goal X" = reverse closure over
  `block_contributes_to.target_id`), which is not built yet.
- `requires` (the EXISTING typed edge, `Block.requires`,
  `crates/holon-api/src/block.rs`, `block_requires` junction table):
  NECESSITY. Y requires X means missing X blocks Y. Drives
  scheduling/blocking queries. Compass items needing a hard dependency use
  this existing field — never a new drawer key for it.

Using `requires` for contribution hides optional work from the agenda; using
`contributes-to` for necessity fakes hard dependencies out of soft ones.

## The layered contribution model (ruled 2026-08-11, PN dimension)

`contributes-to` is ONE QUERY SURFACE fed by three sources, distinguished by the
existing provenance ladder. Today the first source is built; the other two are
the target:

1. `explicit` — authored drawer property (the org files here).
2. `inferred` — Guide/Integrator suggestions; soft edges are the only safe
   target for inference (an inferred hard blocker would be a guess with veto
   power).
3. `deduced` — derived from the Petri Net where token semantics exist:
   reachability from a task's done-transition along output arcs to the place a
   measurable goal is bound to (goal metric = place marking + threshold).
   Three grades: structural (arc path exists — graph closure), algebraic
   (arc-weight product → quantified contribution, e.g. €5000/month), behavioral
   (holon-engine simulation, needed when competing transitions drain the same
   place). Freshness metadata (`last-reviewed`, `review-cadence`) governs
   re-derivation.

The PN grounds the hard/soft distinction itself: INPUT arcs are `requires`
(transition cannot fire without the token — enabling condition, the existing
typed edge), OUTPUT-arc reachability is soft contribution. Two relations =
the two arc directions of a transition; derivation refines the soft edge
where nets are modeled, authored edges cover everything unquantified.
