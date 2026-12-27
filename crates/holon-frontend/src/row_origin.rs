//! Parsed origin of a rendered row (parse-don't-validate).
//!
//! A `DataRow` flowing through the render pipeline is one of three origins.
//! Historically the "is this a creation slot" question was answered by
//! string-sniffing the `:__virtual:` infix, scattered across the frontend
//! (`view_event_handler`, `reactive_view`, `shadow_builders`, plus dioxus-web
//! and the PBT bodies). This module parses that shape ONCE into a type so every
//! call site branches on a variant instead of a substring, and the wire
//! encoding lives in exactly one place
//! ([`RowOrigin::creation_placeholder_id`]).
//!
//! Increment A (ADR 0015 / ADR 0016) only distinguishes `Canonical` from
//! `CreationPlaceholder`. The `DisplayPlaced` variant and the [`Occurrence`] /
//! [`OccurrenceId`] types are introduced here but left opaque: Increment B
//! gives `OccurrenceId` its meaning (which display placement produced the row)
//! and the wire carriage. Every construction in this increment defaults to
//! `Canonical`, so the refactor is behavior-preserving.

use holon_api::EntityUri;
use holon_api::entity_profile::VirtualChildConfig;
// `Occurrence` / `OccurrenceId` live in `holon-api` because the
// `ReactiveRowProvider` trait (there) keys its `keyed_rows_signal_vec` item by
// them; a frontend-side definition would be a circular dependency. Re-exported
// here so `holon_frontend::row_origin::Occurrence` (and the `RowOrigin`
// variant below) keep their historical path.
pub use holon_api::{Occurrence, OccurrenceId};

/// The infix that marks a creation-placeholder row's synthetic id. It lives in
/// the **local** part of the URI (not the scheme) so `EntityUri::scheme()`
/// still returns the real entity type and the profile resolver finds the right
/// profile.
const VIRTUAL_MARKER: &str = ":__virtual:";

/// Where a rendered row came from.
///
/// - `Canonical` — a real block; its id is a genuine `EntityUri`.
/// - `CreationPlaceholder` — the empty-collection "type here to create" slot;
///   its id is synthetic and its first edit materializes a real entity under
///   `parent` (`view_event_handler::handle_text_sync`).
/// - `DisplayPlaced` — the SAME real block rendered at a display-only position
///   (ADR 0015 P2 transclusion). Introduced here; **constructed by Increment
///   B**, which gives `OccurrenceId` its meaning and wire encoding. No wire
///   encoding exists yet, so [`RowOrigin::from_id`] never yields this variant
///   in Increment A.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowOrigin {
    Canonical,
    CreationPlaceholder {
        entity_type: String,
        parent: EntityUri,
    },
    DisplayPlaced {
        canonical_id: EntityUri,
        occurrence: OccurrenceId,
    },
}

/// The focus authority's value, parsed.
///
/// A navigation into an empty destination seats the caret on that
/// destination's creation affordance, so the caret can name a rendered row
/// that is not yet a block. Readers that can only act on a real block match on
/// this instead of re-sniffing the id; [`Caret::from_focus`] is the only place
/// that asks [`RowOrigin::is_creation_placeholder`] about a caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caret {
    Unfocused,
    /// The creation affordance holds the caret. The payload is the affordance
    /// id, not a block id — nothing exists under it until the first edit.
    Slot(EntityUri),
    Block(EntityUri),
}

impl Caret {
    pub fn from_focus(focus: Option<&EntityUri>) -> Self {
        match focus {
            None => Caret::Unfocused,
            Some(id) if RowOrigin::from_id(id.as_str()).is_creation_placeholder() => {
                Caret::Slot(id.clone())
            }
            Some(id) => Caret::Block(id.clone()),
        }
    }

    /// The real block the caret sits in, if any. `None` for both the unfocused
    /// caret and a slot caret — a caller that needs the slot to become a block
    /// must birth it (`ReactiveEngine::caret_block_for_edit`).
    pub fn block(&self) -> Option<&EntityUri> {
        match self {
            Caret::Block(id) => Some(id),
            Caret::Unfocused | Caret::Slot(_) => None,
        }
    }
}

impl RowOrigin {
    /// Parse the origin of a row from its `id` field (the render-pipeline wire
    /// format). Increment A distinguishes only `Canonical` vs
    /// `CreationPlaceholder`; `DisplayPlaced` has no wire encoding yet
    /// (Increment B), so it is never produced here.
    ///
    /// The `Canonical` path is a single `split_once` with no allocation — the
    /// same cost as the `.contains(":__virtual:")` sniff it replaces, so
    /// the render hot path is unaffected.
    pub fn from_id(id: &str) -> Self {
        match id.split_once(VIRTUAL_MARKER) {
            Some((scheme, parent_local)) if !scheme.is_empty() && !parent_local.is_empty() => {
                // The "parent" is read from the row's own `id` column, so it is
                // resolved by the one classifier: an id that merely CONTAINS
                // the marker is not a creation slot, and the row binding
                // answers for the value.
                match holon_api::row_id_of_str(&format!("{scheme}:{parent_local}")) {
                    holon_api::RowId::Entity(parent) => RowOrigin::CreationPlaceholder {
                        entity_type: scheme.to_string(),
                        parent,
                    },
                    holon_api::RowId::Absent | holon_api::RowId::Unusable(_) => {
                        RowOrigin::Canonical
                    }
                }
            }
            _ => RowOrigin::Canonical,
        }
    }

    /// Parse the origin from an already-classified row id. The form for a
    /// caller that holds the classification, so the column is not read
    /// twice.
    pub fn from_row_id(id: &holon_api::RowId) -> Self {
        match id {
            holon_api::RowId::Entity(uri) => Self::from_id(uri.as_str()),
            holon_api::RowId::Absent | holon_api::RowId::Unusable(_) => RowOrigin::Canonical,
        }
    }

    /// Parse the origin from a `DataRow`'s `id` field. A row with no `id` is
    /// `Canonical`.
    pub fn from_row(row: &holon_api::widget_spec::DataRow) -> Self {
        Self::from_row_id(&holon_api::row_id_of(row))
    }

    /// The synthetic id a `CreationPlaceholder` renders under. This is the
    /// single source of the `:__virtual:` wire encoding — previously
    /// duplicated in `reactive_view` and `shadow_builders::prelude`.
    pub fn creation_placeholder_id(parent: &EntityUri) -> String {
        format!("{}{VIRTUAL_MARKER}{}", parent.scheme(), parent.id())
    }

    /// Whether this row is the empty-collection creation slot.
    pub fn is_creation_placeholder(&self) -> bool {
        matches!(self, RowOrigin::CreationPlaceholder { .. })
    }

    /// Whether this row is a display-placed occurrence of a real block (ADR
    /// 0015 P2).
    pub fn is_display_placed(&self) -> bool {
        matches!(self, RowOrigin::DisplayPlaced { .. })
    }

    /// Parse origin from a row's `id` AND its [`Occurrence`] context (the
    /// widened row-identity key, ADR 0016 §1). When the occurrence is
    /// [`Placed`](Occurrence::Placed), the row is a display-placed
    /// occurrence regardless of its id — the id is the canonical id (rule
    /// 4: never an id-infix). `from_id` / `from_row` alone
    /// cannot distinguish this because the id is a legitimate canonical
    /// `EntityUri`.
    pub fn from_row_with_occurrence(
        row: &holon_api::widget_spec::DataRow,
        occurrence: &Occurrence,
    ) -> Self {
        match occurrence {
            // No production caller today; the PBT injects a display-placed
            // node directly (`frontend_slice::components`). The id column is
            // still the vault's, so it is resolved by the one classifier and a
            // row that names no entity stays `Canonical`.
            Occurrence::Placed(occ) => match holon_api::row_id_of(row) {
                holon_api::RowId::Entity(canonical_id) => RowOrigin::DisplayPlaced {
                    canonical_id,
                    occurrence: occ.clone(),
                },
                holon_api::RowId::Absent | holon_api::RowId::Unusable(_) => RowOrigin::Canonical,
            },
            Occurrence::Canonical => Self::from_row(row),
        }
    }
}

/// Resolve the parent a creation slot must dispatch `block.create` under, from
/// the collection's **rendered rowset** — NOT from a static container id.
///
/// Bug 2A: the panel's `live_query` context id (`block:default-main-panel`) is
/// the render container, not the query's focus root. Parenting new blocks to it
/// silently mis-parents every top-level create under the panel container. The
/// focus root only materialises at render time in the query result, so it must
/// be read back out of the rows.
///
/// Two rowset shapes carry a creation slot:
/// - **page** (a block and the lines below it): `container` itself is a
///   displayed root → new items parent to it. A query can find its own block
///   below another one; then the roots decide.
/// - **rooted tree** (focus root + descendants, e.g. the main panel's `MATCH
///   (fr:focus_root) … RETURN d`): exactly one row is the forest root (its
///   stated parent is not itself displayed) → new items parent to that root,
///   i.e. `fr.root_id`, the focused block.
///
/// `explicit_container` (the DSL author NAMED the container via
/// `virtual_parent`) switches the whole policy to LogSeq-faithful EMPTY-ONLY
/// (Martin, JRN-2): an EMPTY collection resolves to its named container (a
/// fresh journal day / empty page becomes writable), and a NON-empty one
/// resolves to `None` (no redundant trailing bullet — you add via the existing
/// rows). The page/rooted/multi-root shapes below are the DERIVED
/// (non-explicit) policy, where `container` is NEVER returned blindly (bug 2A)
/// and is `None` when the view was built without a surrounding block.
/// Per the fail-loud contract, on the derived path:
/// - empty / not-yet-resolvable rowset → `None` (no silent mis-parent, bug 2A);
/// - lines of `container` without `container` itself → `None`: its own row is
///   still on the way, or a query picks among its lines and may not show a new
///   one;
/// - a single forest root → parent to that root;
/// - a multi-root forest → gated by `allow_root_creation` (below).
///
/// `allow_root_creation` gates the multi-root forest — a list of top-level
/// entities. Two legitimate multi-root shapes exist: a flat top-level-pages
/// list (every root at the `no_parent` sentinel) and a NESTED-PAGE forest where
/// a page is parented to another page filtered out of this rowset (BugFunnel
/// #67: a subdir page-file roots the date page under a non-`Page` folder-page).
/// Per the links-ruling nested pages are a REPRESENTABLE state, so a mixed
/// forest is legal data, not corruption.
/// - `allow_root_creation = false` (read-only navigation list, e.g. the Pages
///   sidebar): ANY multi-root forest → `None`. No creation slot, so no parent
///   needs resolving; the list no longer renders a phantom
///   `sentinel:__virtual:no_parent` row and no longer PANICS on a nested-page
///   forest at boot (BugFunnel #61 + #67).
/// - `allow_root_creation = true` (editable list opting in via `creation_slot:
///   true`): a new item is a NEW TOP-LEVEL PAGE parented to the `no_parent`
///   sentinel, resolved whenever the forest carries at least one
///   sentinel-rooted anchor (mixed nested-page forests included). A
///   creation-enabled forest whose EVERY root dangles to a real-but-absent
///   parent has no top-level anchor → `None` (no slot), the SAME disposition as
///   the read-only multi-root case. `creation_slot: true` is applied by the
///   default `collection_profile` to EVERY tree, so it does NOT imply a
///   top-level-pages list — any non-top-level focus subtree, or a transient
///   boot-race streaming intermediate, legitimately reaches this shape and must
///   not crash (this fn runs on every signal tick).
///
/// The page and single-root (main panel focus root) shapes are unaffected —
/// they never needed the opt-in.
pub fn resolve_creation_parent(
    rows: &[std::sync::Arc<holon_api::widget_spec::DataRow>],
    container: Option<&EntityUri>,
    allow_root_creation: bool,
    explicit_container: bool,
) -> Option<EntityUri> {
    use holon_api::widget_spec::data_row_parent_id;

    // Ignore any already-appended creation-slot row (idempotent re-resolution).
    let real: Vec<&std::sync::Arc<holon_api::widget_spec::DataRow>> = rows
        .iter()
        .filter(|r| !RowOrigin::from_row(r).is_creation_placeholder())
        .collect();
    if explicit_container {
        // The DSL author EXPLICITLY named the container via `virtual_parent`.
        // LogSeq-faithful semantics (Martin, JRN-2): afford the trailing "type
        // here" bullet ONLY when the collection is EMPTY — a fresh journal day
        // (no blocks yet) becomes writable, while a NON-empty day shows no
        // redundant trailing bullet (you add via its existing rows). This is
        // also what keeps the empty affordance off bug 2A's derived path: only
        // an author-named container resolves an empty collection, and it
        // resolves to nothing when non-empty.
        return container.filter(|_| real.is_empty()).cloned();
    }
    if real.is_empty() {
        // Derived (non-explicit) empty collection: unresolvable — the parent is
        // derived from displayed rows, never the static container (bug 2A).
        return None;
    }

    let ids: std::collections::HashSet<String> = real
        .iter()
        // ALLOW(raw_row_id_column): key — membership set deciding which displayed row is a forest
        // root; compared as text
        .filter_map(|r| r.get("id").and_then(|v| v.as_string()).map(String::from))
        .collect();
    if let Some(container) = container.filter(|c| !ids.contains(c.as_str())) {
        if real
            .iter()
            .any(|r| data_row_parent_id(r).is_some_and(|p| p == *container))
        {
            return None;
        }
    }

    // Rooted-tree shape: the forest root is the row whose stated parent is not
    // itself displayed.
    let roots: Vec<&std::sync::Arc<holon_api::widget_spec::DataRow>> = real
        .iter()
        .filter(|r| match data_row_parent_id(r) {
            None => true,
            Some(p) => !ids.contains(p.as_str()),
        })
        .copied()
        .collect();
    if let Some(container) = container {
        if roots
            .iter()
            .any(|r| holon_api::row_id_of(r).entity().as_ref() == Some(container))
        {
            return Some(container.clone());
        }
    }
    match roots.as_slice() {
        [single] => {
            // A forest root names no parent, and its own id may name no entity
            // (a vault-authored value): the row is still a root, with nothing
            // to re-parent it under.
            holon_api::row_id_of(single).entity()
        }
        // Every real row's parent is present → a cycle; not resolvable yet.
        [] => None,
        many => {
            // A multi-root forest. Two legitimate shapes reach here:
            //  - a top-level-pages list (e.g. the Pages sidebar `WHERE
            //    tag='Page'`), whose roots are parented to the `no_parent`
            //    sentinel; and
            //  - a NESTED-PAGE forest, where a page is parented to another page
            //    that this rowset filters out (BugFunnel #67: a subdir
            //    page-file `Journals/2026-07-10.org` roots the date page under
            //    the `journals` folder-page). CORRECTION (Fork B B1 senior
            //    review, 2026-07-13, Finding C): `block:journals` IS itself a
            //    root `Page` (the `#+ID` of `assets/default/Journals.org`). The
            //    real reason a nested date's parent can still be absent from a
            //    `WHERE tag='Page'` rowset is a QUERY-SCOPE filter (e.g. a
            //    per-folder or single-level listing) excluding the ancestor
            //    row, not the ancestor lacking the tag. Per the links-ruling
            //    nested pages are a REPRESENTABLE state (anchored by id), so a
            //    mixed forest — some roots at the sentinel, some dangling to an
            //    absent-but-real (scope-filtered) parent — is legal data, NOT a
            //    corrupt rowset. Per the 2026-07-13 page-hierarchy interim
            //    ruling, a nested page's ancestors up to root must themselves
            //    all be pages (or the root) — `journals` qualifies.
            //
            // A read-only navigation list (`allow_root_creation = false`, e.g.
            // the sidebar) never offers a creation slot, so it does not need to
            // resolve a parent at all: ANY multi-root forest → `None` (no slot,
            // no panic). This is the fix for the boot panic.
            if !allow_root_creation {
                return None;
            }
            // Creation-enabled list (`creation_slot: true`): a new item is a
            // NEW TOP-LEVEL PAGE, parented to the `no_parent` sentinel. This is
            // only meaningful when the forest actually carries a top-level
            // anchor (at least one sentinel-rooted row); mixed nested-page
            // forests still resolve here as long as ONE root sits at the
            // sentinel.
            let no_parent = EntityUri::no_parent();
            if many.iter().any(|r| {
                data_row_parent_id(r)
                    .map(|p| p == no_parent)
                    .unwrap_or(false)
            }) {
                return Some(no_parent);
            }
            // No `no_parent` anchor in a multi-root forest → offer NO creation
            // slot (`None`), the SAME disposition as the read-only multi-root
            // case above. This is NOT a malformed spec: the default
            // `collection_profile`
            // (assets/default/types/collection_profile.yaml) renders EVERY tree
            // with `creation_slot: true`, so `allow_root_creation` does NOT
            // imply a top-level-pages list. Any non-top-level focus subtree
            // (e.g. `journals::action::0`'s children) legitimately reaches here
            // with all roots dangling to scope-filtered / absent parents — and
            // `resolve_creation_parent` runs on EVERY streaming signal tick
            // (reactive_view.rs), so a transient boot-race intermediate (the
            // ActionEngine action-watcher mints the journal day-block live,
            // concurrent with the journals seed) also transits this shape.
            // There is simply no top-level to anchor a new root under, so no
            // slot is offered until the rowset is coherent; a genuine
            // top-level-pages list still resolves via the sentinel anchor
            // above. A phantom mis-parented slot is never created, and a
            // PERSISTENT wrong-row wiring is still caught by the
            // post-convergence view-model invariants (never silently degraded).
            None
        }
    }
}

/// The parent a creation slot is drawn under and the values its row starts
/// with: [`resolve_creation_parent`], minus a parent the write tier refuses (a
/// read-only page offers no slot) and minus an entity type that declares no
/// new line. The type is that of the parent, or of the top-level rows that a
/// new one joins.
pub fn offered_creation_slot(
    rows: &[std::sync::Arc<holon_api::widget_spec::DataRow>],
    container: Option<&EntityUri>,
    allow_root_creation: bool,
    explicit_container: bool,
    services: &dyn crate::reactive::BuilderServices,
) -> Option<(EntityUri, VirtualChildConfig)> {
    let parent = resolve_creation_parent(rows, container, allow_root_creation, explicit_container)
        .filter(|parent| services.write_tier_admits(parent))?;
    let entity = if parent == EntityUri::no_parent() {
        rows.iter()
            .find(|r| holon_api::widget_spec::data_row_parent_id(r).as_ref() == Some(&parent))
            .and_then(|r| holon_api::row_id_of(r).entity())?
    } else {
        parent.clone()
    };
    let config = services.virtual_child_config(entity.scheme())?;
    Some((parent, config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_placeholder_id_round_trips_through_from_id() {
        // ALLOW(entity_uri_from_raw): test fixture
        let parent = EntityUri::from_raw("block:default-main-panel");
        let id = RowOrigin::creation_placeholder_id(&parent);
        assert_eq!(id, "block:__virtual:default-main-panel");
        match RowOrigin::from_id(&id) {
            RowOrigin::CreationPlaceholder {
                entity_type,
                parent: p,
            } => {
                assert_eq!(entity_type, "block");
                assert_eq!(p.as_str(), "block:default-main-panel");
            }
            other => panic!("expected CreationPlaceholder, got {other:?}"),
        }
    }

    #[test]
    fn a_real_id_is_canonical() {
        assert_eq!(RowOrigin::from_id("block:abc123"), RowOrigin::Canonical);
        // Empty scheme or empty parent local is not a creation slot.
        assert_eq!(RowOrigin::from_id(":__virtual:x"), RowOrigin::Canonical);
        assert_eq!(RowOrigin::from_id("block:__virtual:"), RowOrigin::Canonical);
    }

    #[test]
    fn occurrence_defaults_to_canonical() {
        assert_eq!(Occurrence::default(), Occurrence::Canonical);
    }

    #[test]
    fn canonical_row_with_canonical_occurrence_is_canonical() {
        let mut r = std::collections::HashMap::new();
        r.insert(
            "id".to_string(),
            holon_api::Value::String("block:abc".into()),
        );
        let origin = RowOrigin::from_row_with_occurrence(&r, &Occurrence::Canonical);
        assert_eq!(origin, RowOrigin::Canonical);
    }

    #[test]
    fn canonical_row_with_placed_occurrence_is_display_placed() {
        let canonical = EntityUri::block("some-block");
        let anchor = EntityUri::block("anchor");
        let occ = OccurrenceId::for_placement(&canonical, &anchor);
        let mut r = std::collections::HashMap::new();
        r.insert(
            "id".to_string(),
            holon_api::Value::String(canonical.as_str().into()),
        );
        let origin = RowOrigin::from_row_with_occurrence(&r, &Occurrence::Placed(occ.clone()));
        assert!(origin.is_display_placed());
        match origin {
            RowOrigin::DisplayPlaced {
                canonical_id,
                occurrence,
            } => {
                assert_eq!(canonical_id, canonical);
                assert_eq!(occurrence, occ);
            }
            other => panic!("expected DisplayPlaced, got {other:?}"),
        }
    }

    #[test]
    fn is_display_placed_returns_false_for_canonical() {
        assert!(!RowOrigin::Canonical.is_display_placed());
        let parent = EntityUri::block("p");
        assert!(
            !RowOrigin::CreationPlaceholder {
                entity_type: "block".into(),
                parent: parent.clone(),
            }
            .is_display_placed()
        );
    }

    /// No-write guard (Phase 1a): a display-placed row bears the canonical
    /// block id — NOT a synthetic id like `:__virtual:`.
    /// `RowOrigin::from_id` returns `Canonical` for it, because there is no
    /// infix signature. This is the structural write guard: there is no
    /// id-based "materialize on edit" path for display-placed rows (unlike
    /// `CreationPlaceholder`, whose `:__virtual:` infix triggers
    /// `block.create` in the event handler). Any future serialization path
    /// that accidentally writes a display-placed row would collide with the
    /// existing canonical block row — failing loud at the DB constraint
    /// level (unique id).
    #[test]
    fn display_placed_row_has_canonical_id_not_synthetic() {
        let canonical = EntityUri::block("real-block");
        // A display-placed row renders under the canonical id (ADR 0015 rule 4:
        // never an id-infix). `from_id` sees it as canonical — there is no
        // `:__virtual:` infix to trigger materialization.
        let origin = RowOrigin::from_id(canonical.as_str());
        assert_eq!(origin, RowOrigin::Canonical);
        assert!(!origin.is_display_placed());
        assert!(!origin.is_creation_placeholder());

        // Only through the occurrence context does the distinction become
        // visible (from_row_with_occurrence). This is the typed path — the
        // display-origin marker is metadata, never id-encoding.
        let mut r = std::collections::HashMap::new();
        r.insert(
            "id".to_string(),
            holon_api::Value::String(canonical.as_str().into()),
        );
        let anchor = EntityUri::block("anchor");
        let occ = OccurrenceId::for_placement(&canonical, &anchor);
        let placed = RowOrigin::from_row_with_occurrence(&r, &Occurrence::Placed(occ));
        assert!(placed.is_display_placed());
    }

    /// No-write guard (Phase 1a): verify that the `DisplayPlaced` variant
    /// carries the canonical id, not a synthetic one. The id is always a
    /// real `EntityUri`, so any accidental write would refer to an existing
    /// block.
    #[test]
    fn display_placed_variant_carries_real_entity_uri() {
        let canonical = EntityUri::block("real-block");
        let anchor = EntityUri::block("anchor");
        let occ = OccurrenceId::for_placement(&canonical, &anchor);
        let origin = RowOrigin::DisplayPlaced {
            canonical_id: canonical.clone(),
            occurrence: occ,
        };
        // The canonical_id IS the real block's id — a genuine EntityUri, not a
        // synthetic string. No `:__virtual:` infix, no `block.create` trigger.
        assert!(origin.is_display_placed());
        match origin {
            RowOrigin::DisplayPlaced { canonical_id, .. } => {
                assert_eq!(canonical_id, canonical);
            }
            _ => unreachable!(),
        }
    }

    // ─── resolve_creation_parent (bug 2A) ───────────────────────────────────

    use std::sync::Arc;

    fn row(id: &str, parent: Option<&str>) -> Arc<holon_api::widget_spec::DataRow> {
        let mut r = std::collections::HashMap::new();
        r.insert("id".to_string(), holon_api::Value::String(id.to_string()));
        if let Some(p) = parent {
            r.insert(
                "parent_id".to_string(),
                holon_api::Value::String(p.to_string()),
            );
        }
        Arc::new(r)
    }

    fn uri(s: &str) -> EntityUri {
        // ALLOW(entity_uri_from_raw): test fixture
        EntityUri::from_raw(s)
    }

    /// The panel shape: `MATCH (fr:focus_root),(root)<-[:CHILD_OF*0..N]-(d)`
    /// returns the focus root (level 0) + its descendants. The container is the
    /// panel id, which is NOT a parent of any returned row → the slot must
    /// parent to the focus root, NOT the panel.
    #[test]
    fn panel_tree_resolves_to_focus_root_not_container() {
        let rows = vec![
            row("block:page", Some("block:root-layout")), // focus root (level 0)
            row("block:c1", Some("block:page")),
            row("block:c2", Some("block:page")),
        ];
        let parent =
            resolve_creation_parent(&rows, Some(&uri("block:default-main-panel")), false, false)
                .expect("resolvable");
        assert_eq!(parent.as_str(), "block:page");
    }

    /// An empty focused page still returns its own row (0-hop `d = root`), so
    /// the slot parents to the page even with no children.
    #[test]
    fn empty_focused_page_resolves_to_the_page() {
        let rows = vec![row("block:page", Some("block:root-layout"))];
        let parent =
            resolve_creation_parent(&rows, Some(&uri("block:default-main-panel")), false, false)
                .expect("resolvable");
        assert_eq!(parent.as_str(), "block:page");
    }

    /// An empty rowset with an IMPLICIT (derived-from-rows) container is not
    /// resolvable → `None` (no silent container mis-parent, bug 2A). On the
    /// streaming path this shows no slot until data loads.
    #[test]
    fn empty_rowset_implicit_container_is_unresolvable() {
        assert!(
            resolve_creation_parent(&[], Some(&uri("block:container")), false, false).is_none()
        );
    }

    /// An empty rowset with an EXPLICIT container (`virtual_parent` named by
    /// the author) resolves to that container — the case that lets an EMPTY
    /// LogSeq journal day afford its first bullet. Gated on
    /// `explicit_container=true` so the bug-2A derived path (previous test)
    /// stays `None`.
    #[test]
    fn empty_rowset_explicit_container_resolves_to_container() {
        assert_eq!(
            resolve_creation_parent(&[], Some(&uri("block:the-day")), true, true),
            Some(uri("block:the-day")),
        );
    }

    /// A NON-empty rowset with an EXPLICIT container gets NO slot (LogSeq-
    /// faithful, JRN-2: the trailing bullet appears only on an empty day). The
    /// same rows with an IMPLICIT container still resolve — the empty-only rule
    /// is scoped to author-named containers.
    #[test]
    fn nonempty_explicit_container_gets_no_slot() {
        let rows = vec![
            row("block:the-day", Some("block:journals")),
            row("block:a", Some("block:the-day")),
        ];
        assert!(
            resolve_creation_parent(&rows, Some(&uri("block:the-day")), true, true).is_none(),
            "explicit container + non-empty rowset → no trailing slot"
        );
        // Sanity: the derived (implicit) path over the same rows DOES resolve.
        assert_eq!(
            resolve_creation_parent(&rows, Some(&uri("block:the-day")), true, false),
            Some(uri("block:the-day")),
        );
    }

    /// An already-appended creation-slot row is ignored (idempotent).
    #[test]
    fn creation_slot_row_is_ignored() {
        let rows = vec![
            row("block:page", Some("block:root-layout")),
            row("block:__virtual:page", Some("block:page")),
        ];
        let parent =
            resolve_creation_parent(&rows, Some(&uri("block:default-main-panel")), false, false)
                .expect("resolvable");
        assert_eq!(parent.as_str(), "block:page");
    }

    /// The Pages sidebar (`WHERE tag='Page'`) renders a flat forest of all
    /// top-level pages, each parented to the `no_parent` sentinel. This is a
    /// read-only navigation list that does NOT opt in (`allow_root_creation =
    /// false`), so it gets NO creation slot — no phantom
    /// `sentinel:__virtual:no_parent` row (BugFunnel #61).
    #[test]
    fn top_level_pages_list_without_optin_gets_no_slot() {
        let sentinel = EntityUri::no_parent();
        let rows = vec![
            row("block:pageA", Some(sentinel.as_str())),
            row("block:pageB", Some(sentinel.as_str())),
            row("block:pageC", Some(sentinel.as_str())),
        ];
        assert!(
            resolve_creation_parent(&rows, Some(&uri("block:journals")), false, false).is_none()
        );
    }

    /// An editable top-level-pages list that DOES opt in
    /// (`creation_slot: true`) resolves the forest-root slot to the `no_parent`
    /// sentinel — a "create a new top-level page" slot.
    #[test]
    fn top_level_pages_list_with_optin_resolves_to_no_parent() {
        let sentinel = EntityUri::no_parent();
        let rows = vec![
            row("block:pageA", Some(sentinel.as_str())),
            row("block:pageB", Some(sentinel.as_str())),
            row("block:pageC", Some(sentinel.as_str())),
        ];
        let parent = resolve_creation_parent(&rows, Some(&uri("block:journals")), true, false)
            .expect("resolvable");
        assert_eq!(parent, sentinel);
    }

    /// A read-only list (`allow_root_creation = false`) that renders a
    /// multi-root forest with dangling (real-but-absent) parents — the
    /// shape that used to PANIC — now gets NO slot (`None`). A navigation
    /// list never creates, so a multi-root forest is expected, never
    /// corrupt.
    #[test]
    fn read_only_disjoint_roots_get_no_slot() {
        let rows = vec![
            row("block:p1", Some("block:outsideA")),
            row("block:p2", Some("block:outsideB")),
        ];
        assert!(
            resolve_creation_parent(&rows, Some(&uri("block:default-main-panel")), false, false)
                .is_none()
        );
    }

    /// BugFunnel #67 reproduction at the unit level: a NESTED-PAGE forest. The
    /// Pages sidebar (`WHERE tag='Page'`) renders top-level pages at the
    /// `no_parent` sentinel PLUS a date page parented to the `journals`
    /// folder-page, which is not itself a `Page` and so is absent from the
    /// rowset. That mixed forest (some sentinel roots, one dangling root) used
    /// to PANIC at boot. Read-only (`allow_root_creation = false`) →
    /// `None`, no panic.
    #[test]
    fn nested_page_forest_read_only_gets_no_slot() {
        let sentinel = EntityUri::no_parent();
        let rows = vec![
            row("block:pageA", Some(sentinel.as_str())),
            row("block:journal-2026-07-10", Some("block:journals")), // parent filtered out
        ];
        assert!(
            resolve_creation_parent(&rows, Some(&uri("block:journals-sidebar")), false, false)
                .is_none()
        );
    }

    /// The SAME mixed nested-page forest on an editable list that opts in
    /// (`allow_root_creation = true`) resolves the new-item slot to the
    /// `no_parent` sentinel (a "create a new top-level page" slot), because the
    /// forest carries at least one sentinel-rooted anchor.
    #[test]
    fn nested_page_forest_with_optin_resolves_to_no_parent() {
        let sentinel = EntityUri::no_parent();
        let rows = vec![
            row("block:pageA", Some(sentinel.as_str())),
            row("block:journal-2026-07-10", Some("block:journals")),
        ];
        let parent =
            resolve_creation_parent(&rows, Some(&uri("block:journals-sidebar")), true, false)
                .expect("resolvable");
        assert_eq!(parent, sentinel);
    }

    /// A creation-enabled forest whose EVERY root dangles to a real-but-absent
    /// parent (NO sentinel anchor at all) offers NO creation slot (`None`) —
    /// there is no top-level to anchor a new root under. `creation_slot: true`
    /// is applied by the default `collection_profile` to EVERY tree, so it does
    /// NOT imply a top-level-pages list; this shape is reached by ordinary
    /// non-top-level focus subtrees (and transient boot-race intermediates that
    /// stream through this fn on every signal tick), never only by a malformed
    /// spec. Same disposition as the read-only multi-root case.
    #[test]
    fn creation_enabled_all_dangling_roots_get_no_slot() {
        let rows = vec![
            row("block:p1", Some("block:outsideA")),
            row("block:p2", Some("block:outsideB")),
        ];
        assert!(
            resolve_creation_parent(&rows, Some(&uri("block:default-main-panel")), true, false)
                .is_none()
        );
    }

    /// Boot-race regression (row_origin.rs panic under ActionEngine wiring).
    /// The default `collection_profile`
    /// (assets/default/types/collection_profile.yaml) renders EVERY tree
    /// with `creation_slot: true`, so a NON-top-level focus subtree — here
    /// `journals::action::0`'s streaming collection while the live
    /// action-watcher mints the boot journal day-block — passes through
    /// `resolve_creation_parent` on every signal tick (reactive_view.rs). A
    /// transient / scope-filtered emission carries multiple roots all dangling
    /// to real-but-absent parents (the day page under `block:journals`,
    /// whose parent is not in this rowset) with NO `no_parent` anchor.
    /// `creation_slot: true` does NOT imply a top-level-pages list here, so
    /// this is not a malformed spec: there is simply no top-level to anchor
    /// a new root under, so NO creation slot is offered (`None`) — the same
    /// disposition as the read-only multi-root case. Before the contract
    /// fix this PANICKED at boot, crashing every Todoist/ActionEngine
    /// user's app.
    #[test]
    fn creation_enabled_non_top_level_disjoint_roots_get_no_slot() {
        let rows = vec![
            row(
                "block:61133fe7-d4d5-ab1c-24e4-110da5f42293",
                Some("block:journals"),
            ),
            row("block:journals-day-other", Some("block:journals")),
        ];
        assert!(
            resolve_creation_parent(&rows, Some(&uri("block:journals::action::0")), true, false)
                .is_none(),
            "a non-top-level creation-enabled multi-root forest offers no slot"
        );
    }
}
