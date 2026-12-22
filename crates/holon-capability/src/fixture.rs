//! ONE minimal ten-axis profile yaml, shared by every test in this crate.
//!
//! Shared deliberately: two hand-maintained copies of a ten-axis fixture drift,
//! and a drifted fixture is how a test starts certifying something other than
//! what it claims.

use std::collections::BTreeSet;

use holon_api::Value;

use crate::axes::Collision;
use crate::axes::HostedKind;
use crate::axes::IdOrigin;
use crate::axes::IdSpace;
use crate::axes::MultiValueScope;
use crate::axes::MultiValueSemantics;
use crate::axes::Representability;
use crate::axes::SchemaRequirement;
use crate::axes::SiblingOrder;
use crate::certify::MultiValueReadback;
use crate::certify::Readback;

/// A complete, deliberately UNREMARKABLE profile: every axis present, nothing
/// declared that a lossless format would contradict.
pub const MINIMAL: &str = r#"
profile: test
not_yet_certified:
  - clause: tags_attach_existing
    reason: no stub drives the tag probes; the format harnesses do.
  - clause: tags_detach_existing
    reason: no stub drives the tag probes; the format harnesses do.
  - clause: tags_resolution_refuses_unknown
    reason: no stub drives the tag probes; the format harnesses do.
  - clause: tags_mint_new
    reason: no stub drives the tag probes; the format harnesses do.
  # No stub implements these probes; org drives them. Coverage is per-format,
  # and every marker states its reason — a bare marker is a load error.
  - clause: hosted_kinds
    reason: no stub in this crate drives it; the org harness does
  - clause: content_representation
    reason: no stub in this crate drives it; the org harness does
  - clause: content_inline_constructs
    reason: no stub in this crate drives it; the org harness does
  - clause: content_block_constructs
    reason: no stub in this crate drives it; the org harness does
  - clause: property_keys_charset
    reason: no stub in this crate drives it; the org harness does
  - clause: property_keys_collision
    reason: no stub in this crate drives it; the org harness does
  - clause: property_values_multi_value
    reason: no stub in this crate drives it; the org harness does
  - clause: property_values_reference_values
    reason: no stub in this crate drives it; the org harness does
  - clause: ordering_sibling_order
    reason: no stub in this crate drives it; the org harness does
  - clause: ordering_order_key_durable
    reason: no stub in this crate drives it; the org harness does
  - clause: ordering_property_order
    reason: no stub in this crate drives it; the org harness does
  - clause: hierarchy_shape
    reason: no stub in this crate drives it; the org harness does
  - clause: hierarchy_max_depth
    reason: no stub in this crate drives it; the org harness does
  - clause: hierarchy_cycles
    reason: no stub in this crate drives it; the org harness does
  - clause: identity_id_space
    reason: no stub in this crate drives it; the org harness does
  - clause: identity_id_origin
    reason: no stub in this crate drives it; the org harness does
  - clause: identity_id_constraints
    reason: no stub in this crate drives it; the org harness does
  - clause: identity_carriers
    reason: no stub in this crate drives it; the org harness does
  - clause: identity_carrier_disagreement
    reason: no stub in this crate drives it; the org harness does
  - clause: mutation_write_leg
    reason: no stub in this crate drives it; the org harness does
  - clause: mutation_unit_of_write
    reason: no stub in this crate drives it; the org harness does
  - clause: assets_attachments
    reason: no stub in this crate drives it; the org harness does
  - clause: assets_binary_inline
    reason: no stub in this crate drives it; the org harness does
  - clause: assets_extensions
    reason: no stub in this crate drives it; the org harness does
enforced_by:
  # The parse/render code of this crate — the only layer a format-crate
  # certification harness can reach, and therefore the only layer whose
  # clauses may be marked `not_yet_certified` here.
  format:
    - hosted_kinds
    - content_representation
    - content_inline_constructs
    - content_block_constructs
    - property_keys_charset
    - property_keys_case
    - property_keys_reserved_prefixes
    - property_keys_engine_owned_keys
    - property_keys_collision
    - property_keys_schema_required
    - property_values_types
    - property_values_empty_string
    - property_values_null
    - property_values_multi_value
    - property_values_reference_values
    - ordering_sibling_order
    - ordering_order_key_durable
    - ordering_property_order
    - hierarchy_shape
    - hierarchy_max_depth
    - hierarchy_cycles
    - identity_id_space
    - identity_id_origin
    - identity_id_constraints
    - identity_carriers
    - identity_carrier_disagreement
    - mutation_write_leg
    - mutation_unit_of_write
    - assets_attachments
    - assets_binary_inline
    - assets_extensions
    - tags_attach_existing
    - tags_detach_existing
    - tags_resolution_refuses_unknown
    - tags_mint_new
  # The sync controller / consolidator. These are REAL rules that a
  # format-crate probe structurally cannot see; they are not TODOs here.
  # Each deferral NAMES the code that enforces it. A deferral without a site is
  # indistinguishable from a clause nobody looked at, so the loader refuses one.
  sync:
    # `name_chain` bails when an ANCESTOR of a page is absent from the page
    # store — a page whose ancestor is not a page — which IS "a :Page: under a
    # non-page is refused", at resolution time rather than at the edit.
    - clause: hierarchy_constraints
      site: "crates/holon-filesystem/src/sync_ports.rs:277-285 (name_chain ancestor-miss bail)"
    # A rename is a filesystem event; the controller derives the new path from
    # the new title and retires the old one.
    - clause: identity_rename_stability
      site: "crates/holon-filesystem/src/file_sync_controller.rs:573-580 (page-rename path derivation)"
    # Concurrency and merge belong to the consolidator (Model.md layer 2).
    - clause: ordering_concurrent_insert
      site: "crates/holon-loro/src/text_merge_provider.rs:170 (merge_text, 3-way merge path)"
    - clause: mutation_merge_granularity
      site: "crates/holon-loro/src/text_merge_provider.rs:170 (merge_text, 3-way merge path)"
    # Surfacing a conflict is a controller concern, above the format entirely.
    - clause: mutation_conflict_surface
      site: "crates/holon-filesystem/src/file_sync_controller.rs:1042 (3-way merger wiring, no-store conflict path)"
  # The OPERATION layer: `BlockOperations` refuses the edit BEFORE it reaches a
  # file — pre-flight, leaving the tree untouched.
  operation:
    - clause: hierarchy_reparent
      site: "crates/holon-core/src/traits.rs:2429-2440 (move_block page-under-non-page refusal; shared predicate block_op_catalog::page_under_non_page_prohibited; pinned by block_operations_tests.rs:1290, which asserts the tree is UNTOUCHED after the refusal)"
    - clause: hosted_entity_kinds
      site: "crates/holon-app/src/move_guard.rs:destination_hosts_kind (net-guard destination-capability refusal, ADR 0032 §3)"
  # Refused when the TYPE is declared, not when a value is written.
  declaration:
    - clause: computed_live
      site: "crates/holon/src/core/type_declaration.rs:45-81 (declare_type)"
    - clause: computed_persisted
      site: "crates/holon-app/src/type_admission.rs:33-51 (admits + declare_type_admitted; the admission seat sits in holon-app because a format may not read its own profile)"
    - clause: computed_expression_closure
      site: "crates/holon/src/core/type_declaration.rs:45-81 (declare_type)"

fidelity_axes:
  hosted_kinds: [hierarchical]
  hosted_entity_kinds: [block, page, program]
  content:
    representation: opaque_text
    inline_constructs: []
    block_constructs: [paragraph]
  property_keys:
    charset: any
    case: sensitive
    reserved_prefixes: []
    reserved_keys: []
    engine_owned_keys: []
    collision: last_wins
    schema_required: open
  property_values:
    types: [string]
    empty_string: representable
    null: dropped
    multi_value:
      kind: none
    reference_values: none
  ordering:
    sibling_order: file_position
    order_key_durable: derived
    concurrent_insert: positional_conflict
    property_order: preserved
  hierarchy:
    shape: tree
    max_depth: unbounded
    reparent: free
    constraints: []
    cycles: rejected
  identity:
    id_space: opaque_string
    id_origin: authored
    id_constraints: []
    rename_stability: [file_rename, title_rename, move]
    carriers: [drawer_id]
    carrier_disagreement: error
  computed:
    computed_live: full
    computed_persisted:
      kind: string_only
    expression_closure: computation_plus_script
  mutation:
    write_leg: file
    unit_of_write: file
    merge_granularity: file
    conflict_surface: log
  assets:
    attachments: none
    binary_inline: none
    extensions: []

  tags:
    attach_existing: unsupported
    detach_existing: unsupported
    unknown_reference: refused
    mint_new: none
"#;

/// `MINIMAL` with one `old` substring swapped for `new` — the way every test
/// states the ONE clause it is about.
pub fn minimal_with(old: &str, new: &str) -> String {
    swapped(MINIMAL, old, new)
}

fn swapped(yaml: &str, old: &str, new: &str) -> String {
    assert!(
        yaml.contains(old),
        "fixture drift: {old:?} is no longer in the minimal profile"
    );
    yaml.replace(old, new)
}

/// `yaml` without the `not_yet_certified` marker of `clause`.
pub fn without_marker(yaml: &str, clause: &str) -> String {
    let head = format!("  - clause: {clause}\n    reason: ");
    let start = yaml
        .find(&head)
        .unwrap_or_else(|| panic!("fixture drift: {clause} carries no marker"));
    let reason = start + head.len();
    let end = reason + yaml[reason..].find('\n').expect("a reason ends its line") + 1;
    format!("{}{}", &yaml[..start], &yaml[end..])
}

/// The clauses whose probes [`Answers`] scripts. [`Declaration::yaml`] strips
/// their markers, so each one that a run does not drive is a gap.
const SCRIPTED_CLAUSES: [&str; 7] = [
    "hosted_kinds",
    "property_keys_collision",
    "property_values_multi_value",
    "ordering_sibling_order",
    "ordering_order_key_durable",
    "identity_id_space",
    "identity_id_origin",
];

/// The declarations that the answers in [`Answers`] can confirm or falsify.
#[derive(Debug, Clone)]
pub struct Declaration {
    pub collision: Collision,
    pub schema_required: SchemaRequirement,
    pub null: Representability,
    /// `None` is `kind: none`; `Some` is one comma-delimited field.
    pub multi_value: Option<(MultiValueScope, MultiValueSemantics)>,
    pub sibling_order: SiblingOrder,
    pub hosted_kinds: BTreeSet<HostedKind>,
    pub id_space: IdSpace,
    pub id_origin: IdOrigin,
}

impl Declaration {
    /// What [`MINIMAL`] declares.
    pub fn minimal() -> Self {
        Self {
            collision: Collision::LastWins,
            schema_required: SchemaRequirement::Open,
            null: Representability::Dropped,
            multi_value: None,
            sibling_order: SiblingOrder::FilePosition,
            hosted_kinds: BTreeSet::from([HostedKind::Hierarchical]),
            id_space: IdSpace::OpaqueString,
            id_origin: IdOrigin::Authored,
        }
    }

    pub fn yaml(&self) -> String {
        fn word(value: impl serde::Serialize) -> String {
            serde_json::to_string(&value).expect("a declaration serialises")
        }
        let multi_value = match self.multi_value {
            None => "multi_value:\n      kind: none".to_string(),
            Some((scope, semantics)) => format!(
                "multi_value:\n      kind: delimited\n      separators: [\",\"]\n      \
                 semantics: {}\n      scope: {}",
                word(semantics),
                word(scope)
            ),
        };
        let unmarked = SCRIPTED_CLAUSES
            .iter()
            .fold(MINIMAL.to_string(), |yaml, clause| {
                without_marker(&yaml, clause)
            });
        [
            (
                "collision: last_wins",
                format!("collision: {}", word(self.collision)),
            ),
            (
                "schema_required: open",
                format!("schema_required: {}", word(self.schema_required)),
            ),
            ("null: dropped", format!("null: {}", word(self.null))),
            ("multi_value:\n      kind: none", multi_value),
            (
                "sibling_order: file_position",
                format!("sibling_order: {}", word(self.sibling_order)),
            ),
            (
                "hosted_kinds: [hierarchical]",
                format!("hosted_kinds: {}", word(&self.hosted_kinds)),
            ),
            (
                "id_space: opaque_string",
                format!("id_space: {}", word(self.id_space)),
            ),
            (
                "id_origin: authored",
                format!("id_origin: {}", word(self.id_origin)),
            ),
        ]
        .iter()
        .fold(unmarked, |yaml, (old, new)| swapped(&yaml, old, new))
    }
}

/// What a scripted format answers. An `Option` is `None` when the format does
/// not implement that probe.
#[derive(Debug, Clone)]
pub struct Answers {
    /// One entry for each carrier; `Some` is the reason a closed one gives.
    pub boundaries: Vec<Option<String>>,
    pub collide_key: Option<Readback>,
    /// The ids that two ingests of the same authored id end up with.
    pub authored_id: [Option<String>; 2],
    /// The id that a non-uuid, non-path id ends up with.
    pub opaque_id: Option<String>,
    pub sibling_order: Option<Vec<String>>,
    pub writes_order_key: Option<bool>,
    pub observed_kinds: Option<BTreeSet<HostedKind>>,
    pub multi_value: Option<MultiValueReadback>,
    /// An ordinary property whose value contains the separator.
    pub joined: Readback,
    pub null: Readback,
    /// A key that no schema declares.
    pub novel_key: Readback,
}

impl Answers {
    /// One open carrier that keeps what [`MINIMAL`] says it keeps, and no
    /// answer to any optional probe.
    pub fn unimplemented() -> Self {
        Self {
            boundaries: vec![None],
            collide_key: None,
            authored_id: [None, None],
            opaque_id: None,
            sibling_order: None,
            writes_order_key: None,
            observed_kinds: None,
            multi_value: None,
            joined: Readback::Present(Value::String("alpha,beta".to_string())),
            null: Readback::Absent,
            novel_key: Readback::Present(Value::String("carried".to_string())),
        }
    }
}

/// The three property-key lists of axis 3, drawn together.
///
/// Every loadable profile may name any strings here: the loader does not
/// require the lists to be disjoint, so the generator does not either.
#[derive(Debug, Clone, Default)]
pub struct KeyLists {
    pub reserved_prefixes: Vec<String>,
    pub reserved_keys: Vec<String>,
    pub engine_owned_keys: Vec<String>,
}

impl KeyLists {
    /// `MINIMAL` with these lists in axis 3. Each member is a JSON string, so
    /// no drawn spelling can be read as another YAML scalar.
    pub fn minimal_profile_yaml(&self) -> String {
        let flow = |keys: &[String]| serde_json::to_string(keys).expect("strings serialise");
        let yaml = minimal_with(
            "reserved_prefixes: []",
            &format!("reserved_prefixes: {}", flow(&self.reserved_prefixes)),
        )
        .replace(
            "reserved_keys: []",
            &format!("reserved_keys: {}", flow(&self.reserved_keys)),
        )
        .replace(
            "engine_owned_keys: []",
            &format!("engine_owned_keys: {}", flow(&self.engine_owned_keys)),
        );
        assert!(
            yaml.contains(&flow(&self.engine_owned_keys)),
            "fixture drift: the engine-owned list did not land in the profile"
        );
        yaml
    }
}

pub mod strategies {
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::sample::select;
    use proptest::strategy::Union;

    use super::*;

    /// A small alphabet so that a fresh key collides with a listed one often
    /// enough to exercise the boundary between "listed" and "not listed".
    const SPELLING: &str = "[a-c_]{1,4}";

    pub fn key_lists() -> impl Strategy<Value = KeyLists> {
        (
            vec(SPELLING, 0..3),
            vec(SPELLING, 0..3),
            vec(SPELLING, 0..3),
        )
            .prop_map(
                |(reserved_prefixes, reserved_keys, engine_owned_keys)| KeyLists {
                    reserved_prefixes,
                    reserved_keys,
                    engine_owned_keys,
                },
            )
    }

    /// A key to ask about: weight 3 a member of each non-empty list, weight 3
    /// a reserved prefix extended by a suffix, weight 2 a fresh spelling.
    pub fn key_for(lists: &KeyLists) -> BoxedStrategy<String> {
        let mut sources: Vec<(u32, BoxedStrategy<String>)> = vec![(2, SPELLING.boxed())];
        if !lists.reserved_prefixes.is_empty() {
            sources.push((
                3,
                (select(lists.reserved_prefixes.clone()), "[a-c_]{0,3}")
                    .prop_map(|(prefix, suffix)| format!("{prefix}{suffix}"))
                    .boxed(),
            ));
        }
        for members in [&lists.reserved_keys, &lists.engine_owned_keys] {
            if !members.is_empty() {
                sources.push((3, select(members.clone()).boxed()));
            }
        }
        Union::new_weighted(sources).boxed()
    }

    pub fn declaration() -> impl Strategy<Value = Declaration> {
        let multi_value = proptest::option::of((
            select(vec![
                MultiValueScope::AllProperties,
                MultiValueScope::EdgeFieldsOnly,
            ]),
            select(vec![MultiValueSemantics::List, MultiValueSemantics::Set]),
        ));
        (
            select(vec![
                Collision::LastWins,
                Collision::FirstWins,
                Collision::Error,
                Collision::MultiValued,
            ]),
            select(vec![SchemaRequirement::Open, SchemaRequirement::Declared]),
            select(vec![
                Representability::Representable,
                Representability::Dropped,
                Representability::Error,
            ]),
            multi_value,
            select(vec![
                SiblingOrder::FilePosition,
                SiblingOrder::FractionalIndex,
                SiblingOrder::ExplicitInteger,
                SiblingOrder::LinkedList,
                SiblingOrder::Unordered,
            ]),
            kinds(),
            select(vec![
                IdSpace::Uuid,
                IdSpace::OpaqueString,
                IdSpace::PathDerived,
                IdSpace::NameDerived,
                IdSpace::None,
            ]),
            select(vec![
                IdOrigin::Authored,
                IdOrigin::MintedOnWrite,
                IdOrigin::DerivedFromPosition,
            ]),
        )
            .prop_map(
                |(
                    collision,
                    schema_required,
                    null,
                    multi_value,
                    sibling_order,
                    hosted_kinds,
                    id_space,
                    id_origin,
                )| Declaration {
                    collision,
                    schema_required,
                    null,
                    multi_value,
                    sibling_order,
                    hosted_kinds,
                    id_space,
                    id_origin,
                },
            )
    }

    /// Answers of a format with one open carrier. Each optional probe is
    /// unanswered in about one case of four.
    pub fn answers() -> impl Strategy<Value = Answers> {
        let word = |words: &[&str]| select(words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
        let words = |lists: &[&[&str]]| {
            select(
                lists
                    .iter()
                    .map(|l| l.iter().map(|w| w.to_string()).collect::<Vec<_>>())
                    .collect::<Vec<_>>(),
            )
        };
        let authored = || {
            answered(word(&[
                "block:authored-identity",
                "block:pos-1",
                "block:minted-2",
            ]))
        };
        (
            answered(readback()),
            (authored(), authored()),
            answered(word(&["block:not-a-uuid-just-text", "block:minted-3"])),
            answered(words(&[
                &["First", "Second", "Third"],
                &["Second", "First", "Third"],
                &[],
            ])),
            answered(any::<bool>()),
            answered(kinds()),
            answered(prop_oneof![
                3 => words(&[&["beta", "alpha"], &["alpha", "beta"], &["beta,alpha"]])
                    .prop_map(MultiValueReadback::Values),
                1 => Just(MultiValueReadback::Refused { reason: "not an id".to_string() }),
            ]),
            readback(),
            readback(),
            readback(),
        )
            .prop_map(
                |(
                    collide_key,
                    (first_id, second_id),
                    opaque_id,
                    sibling_order,
                    writes_order_key,
                    observed_kinds,
                    multi_value,
                    joined,
                    null,
                    novel_key,
                )| Answers {
                    boundaries: vec![None],
                    collide_key,
                    authored_id: [first_id, second_id],
                    opaque_id,
                    sibling_order,
                    writes_order_key,
                    observed_kinds,
                    multi_value,
                    joined,
                    null,
                    novel_key,
                },
            )
    }

    /// None to three carriers, each open or closed with a reason.
    pub fn boundaries() -> impl Strategy<Value = Vec<Option<String>>> {
        vec(proptest::option::of("[a-z]{1,8} [a-z]{1,8}"), 0..=3)
    }

    /// Present with any value, among them each value that a probe sends.
    pub fn readback() -> impl Strategy<Value = Readback> {
        let sent = ["first", "second", "carried", "alpha,beta"].map(|s| s.to_string());
        prop_oneof![
            4 => prop_oneof![
                2 => Just(Value::Null),
                4 => select(sent.to_vec()).prop_map(Value::String),
                1 => "[a-z]{0,3}".prop_map(Value::String),
                1 => any::<i64>().prop_map(Value::Integer),
                1 => any::<bool>().prop_map(Value::Boolean),
            ]
            .prop_map(Readback::Present),
            1 => Just(Readback::Absent),
            1 => "[a-z]{1,8}".prop_map(|reason| Readback::Refused { reason }),
        ]
    }

    fn kinds() -> impl Strategy<Value = BTreeSet<HostedKind>> {
        proptest::sample::subsequence(
            vec![HostedKind::Hierarchical, HostedKind::FreeStanding],
            0..=2,
        )
        .prop_map(|kinds| kinds.into_iter().collect())
    }

    fn answered<S: Strategy>(answer: S) -> impl Strategy<Value = Option<S::Value>>
    where
        S::Value: Clone,
    {
        proptest::option::weighted(0.75, answer)
    }

    /// A key list set together with a key asked about.
    pub fn lists_and_key() -> impl Strategy<Value = (KeyLists, String)> {
        key_lists().prop_flat_map(|lists| {
            let key = key_for(&lists);
            (Just(lists), key)
        })
    }
}
