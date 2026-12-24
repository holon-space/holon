//! Computed fields that read each other in a circle are refused wherever a type
//! or a profile brings them in, and a refusal changes nothing: not the
//! registered type, not the file.
//!
//! @pbt kind property
//! @pbt covers computed-field-cycle-refused — `check` and `register` refuse the
//!   same types, and a refused profile leaves its type as it was
//! @pbt covers virtual-child-found-by-every-spelling — the creation defaults of
//!   an entity are found from each spelling of its name

use std::cell::Cell;
use std::collections::BTreeMap;

use common::admit_one;
use holon_api::TypeDefinition;
use holon_conditions::ConditionBus;
use holon_profiles::TypeRegistry;
use holon_profiles::VaultProfileAdmission;
use holon_profiles::create_default_registry;
use holon_profiles::parse_entity_profile;
use holon_profiles::parse_profile_yaml;
use holon_profiles::type_profiles_from_registry;
use proptest::prelude::*;

use crate::common;

const FIELDS: usize = 4;
type Reads = Vec<(usize, usize)>;

fn source(field: usize, reads: &Reads) -> String {
    reads
        .iter()
        .filter(|(from, _)| *from == field)
        .fold("1".to_string(), |s, (_, to)| format!("{s} * f{to}"))
}

fn profile_yaml(fields: std::ops::Range<usize>, reads: &Reads) -> String {
    let computed: String = fields
        .map(|i| format!("  f{i}: '{}'\n", source(i, reads)))
        .collect();
    format!("entity_name: thing\ncomputed:\n{computed}")
}

fn type_with_computed(fields: std::ops::Range<usize>, reads: &Reads) -> TypeDefinition {
    let mut type_def = TypeDefinition::new(
        "thing",
        vec![holon_api::FieldSchema::new("id", "TEXT").primary_key()],
    );
    for i in fields {
        let name = format!("f{i}");
        let spec = holon_api::ComputedSpec::parse(
            &name,
            &source(i, reads),
            holon_api::ComputedTier::ComputedLive,
            &holon_api::computation::FieldTypes::new(),
            &rhai::Engine::new(),
        )
        .expect("the drawn field compiles");
        type_def.fields.push(holon_api::FieldSchema {
            name,
            sql_type: "NUMERIC".to_string(),
            lifetime: holon_api::FieldLifetime::Computed {
                spec: Box::new(spec),
            },
            ..Default::default()
        });
    }
    type_def
}

#[derive(Debug, PartialEq)]
enum Outcome {
    TypeRefused,
    ProfileRefused,
    Accepted,
}

/// The type declares the first `in_type` fields, the profile the others.
/// Whether a set of fields has a cycle is asked of `parse_entity_profile`,
/// whose order is held against a reachability table in the crate's own tests.
fn declare_then_apply(in_type: usize, reads: &Reads) -> Outcome {
    let circular = |fields| parse_entity_profile(&profile_yaml(fields, reads)).is_err();
    let registry = TypeRegistry::new();
    let type_def = type_with_computed(0..in_type, reads);

    let checked = registry.check(&type_def).map_err(|e| format!("{e:#}"));
    let registered = registry.register(type_def).map_err(|e| format!("{e:#}"));
    assert_eq!(checked, registered, "check and register disagree");
    assert_eq!(registered.is_err(), circular(0..in_type));
    if registered.is_err() {
        assert!(registry.get("thing").is_none());
        return Outcome::TypeRefused;
    }

    let stored = || serde_yaml::to_string(&registry.get("thing").expect("registered")).unwrap();
    let before = stored();
    let profile = parse_profile_yaml(&profile_yaml(in_type..FIELDS, reads)).expect("it parses");
    let applied = registry.apply_parsed_profile(profile);
    assert_eq!(applied.is_err(), circular(0..FIELDS), "{applied:?}");
    match applied {
        Err(_) => {
            assert_eq!(stored(), before, "a refused profile changed its type");
            Outcome::ProfileRefused
        }
        Ok(()) => Outcome::Accepted,
    }
}

#[test]
fn a_cycle_is_refused_and_changes_nothing() {
    for (in_type, reads, expected) in [
        (2, vec![(0, 1), (1, 0)], Outcome::TypeRefused),
        (1, vec![(0, 1), (1, 0)], Outcome::ProfileRefused),
        (0, vec![(0, 1), (1, 0)], Outcome::ProfileRefused),
        (2, vec![(0, 0), (1, 0), (3, 1)], Outcome::Accepted),
    ] {
        assert_eq!(declare_then_apply(in_type, &reads), expected, "{reads:?}");
    }

    let counts = [Cell::new(0), Cell::new(0), Cell::new(0)];
    proptest!(|(
        in_type in 0..FIELDS,
        reads in proptest::collection::vec((0..FIELDS, 0..FIELDS), 0..7)
    )| {
        let count = &counts[declare_then_apply(in_type, &reads) as usize];
        count.set(count.get() + 1);
    });
    println!("type refused, profile refused, accepted: {counts:?}");
    assert!(counts.iter().all(|c| c.get() > 0), "{counts:?}");
}

/// Two computed fields that read each other are a cycle: the profile must be
/// refused, not panic the parser (or the vault admitter at boot).
#[test]
fn a_computed_field_cycle_is_refused_not_a_panic() {
    let yaml = "entity_name: block\ncomputed:\n  a_flag: 'b_flag'\n  b_flag: 'a_flag'\n";
    let parsed = std::panic::catch_unwind(|| parse_entity_profile(yaml).map(|_| ()));
    assert!(
        matches!(parsed, Ok(Err(_))),
        "a cyclic profile must be an Err, got a panic or an accepted profile"
    );
    let registry = create_default_registry().expect("default registry loads");
    let admitted = std::panic::catch_unwind(|| admit_one(&registry, "block:cyclic", yaml));
    assert!(
        matches!(admitted, Ok(Err(_))),
        "the vault admitter must refuse a cyclic profile, not panic"
    );
}

/// An example, not a property: the file is one fixed input, and the admission
/// of drawn contents has its own property.
#[test]
fn a_refused_profile_file_keeps_its_bytes_over_two_starts() {
    let vault = tempfile::tempdir().expect("tempdir");
    let home = vault.path().join(holon_profiles::VAULT_PROFILE_HOME);
    std::fs::create_dir_all(&home).expect("create the type home");
    let file = home.join("circle.yaml");
    let written = "# mine\nentity_name: block\ncomputed: {a_flag: b_flag,   b_flag: a_flag}\n";
    std::fs::write(&file, written).expect("write the profile");

    for _start in 0..2 {
        let registry = create_default_registry().expect("default registry loads");
        registry.load_vault_profile_home(vault.path(), &ConditionBus::new());
        let candidates: BTreeMap<String, String> = registry
            .vault_profile_file_rows()
            .iter()
            .map(|row| {
                let text = |key: &str| row[key].as_string().expect("a text cell").to_string();
                (text("id"), text("content"))
            })
            .collect();
        let admissions = registry.vault_profile_admitter()(&candidates);
        assert!(
            matches!(
                admissions.values().collect::<Vec<_>>()[..],
                [VaultProfileAdmission::Refused { error, .. }]
                    if error.contains("a_flag -> b_flag -> a_flag")
            ),
            "{admissions:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), written);
    }
}

fn joined(words: &[String], separators: &[bool]) -> String {
    words
        .iter()
        .zip(
            separators
                .iter()
                .map(|hyphen| if *hyphen { "-" } else { "_" }),
        )
        .fold(String::new(), |name, (word, separator)| {
            if name.is_empty() {
                word.clone()
            } else {
                format!("{name}{separator}{word}")
            }
        })
}

/// `registered`, `declared` and `asked` are spellings of one entity's name.
fn assert_virtual_child_is_found(registered: &str, declared: &str, asked: &str) {
    let registry = TypeRegistry::new();
    registry
        .register(TypeDefinition::new(registered, vec![]))
        .expect("register the type");
    let profile = parse_profile_yaml(&format!(
        "entity_name: '{declared}'\nvirtual_child: {{ defaults: {{ content: hello }} }}\n\
         variants:\n  - name: any\n    render: 'text(col(\"id\"))'\n"
    ))
    .expect("the profile parses");
    registry.apply_parsed_profile(profile).expect("it applies");

    assert!(
        registry.virtual_child_config(asked).is_some(),
        "'{asked}' has no virtual child, declared for '{declared}'"
    );
    let profiles = type_profiles_from_registry(&registry, &ConditionBus::new());
    assert!(
        profiles[0].virtual_child.is_some(),
        "the profile of '{registered}' has no virtual child, declared for '{declared}'"
    );
}

#[test]
fn a_virtual_child_is_found_from_each_spelling_of_the_entity() {
    assert_virtual_child_is_found("cc_session", "cc-session", "cc_session");
    let spelling = || proptest::collection::vec(any::<bool>(), 4);
    proptest!(|(
        words in proptest::collection::vec("[a-z]{1,4}", 1..=4),
        (registered, declared, asked) in (spelling(), spelling(), spelling())
    )| {
        assert_virtual_child_is_found(
            &joined(&words, &registered),
            &joined(&words, &declared),
            &joined(&words, &asked),
        );
    });
}
