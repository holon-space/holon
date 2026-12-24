//! A vault profile is refused when it is loaded, or every row of its entity
//! gets an answer: the matching variant with the highest priority, else the
//! empty `default` profile an entity without a profile has.
//!
//! @pbt kind property
//! @pbt covers profile-refused-or-renders-every-row — no admitted profile
//!   leaves a row without a render profile

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use holon_api::ProfileVariant;
use holon_api::TypeDefinition;
use holon_api::UiInfo;
use holon_api::Value;
use holon_api::entity_profile::ProfileResolving;
use holon_api::live_data::LiveData;
use holon_conditions::ConditionBus;
use holon_profiles::LiveEntities;
use holon_profiles::ProfileResolver;
use holon_profiles::TypeRegistry;
use holon_profiles::VaultProfileAdmission;
use holon_profiles::parse_entity_profile;
use holon_profiles::type_profiles_from_registry;
use proptest::prelude::*;

const TYPE_DEFAULT: &str = "type_default";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Declared {
    NoType,
    TypeWithoutVariants,
    TypeWithDefault,
}

#[derive(Debug, Clone)]
struct Variant {
    /// `Some(b)`: matches a row whose flag is `b`.
    condition: Option<bool>,
    /// Drawn with the widget that a [`Case::narrow_frontend`] does not have.
    wide: bool,
}

#[derive(Debug, Clone)]
struct Case {
    declared: Declared,
    /// `(a reads b, b reads a)` of the computed fields `a` and `b`, if any.
    computed: Option<(bool, bool)>,
    /// Highest priority first.
    variants: Vec<Variant>,
    narrow_frontend: bool,
}

fn case() -> impl Strategy<Value = Case> {
    let variant = (proptest::option::of(any::<bool>()), any::<bool>())
        .prop_map(|(condition, wide)| Variant { condition, wide });
    (
        prop_oneof![
            Just(Declared::NoType),
            Just(Declared::TypeWithoutVariants),
            Just(Declared::TypeWithDefault)
        ],
        proptest::option::of((any::<bool>(), any::<bool>())),
        proptest::collection::vec(variant, 0..=3),
        any::<bool>(),
    )
        .prop_map(|(declared, computed, variants, narrow_frontend)| Case {
            declared,
            computed,
            variants,
            narrow_frontend,
        })
}

impl Case {
    fn yaml(&self) -> String {
        let mut yaml = "entity_name: thing\n".to_string();
        if let Some((a_reads_b, b_reads_a)) = self.computed {
            let source = |reads: bool, other: &str| match reads {
                true => format!("{other} * 2"),
                false => "1".to_string(),
            };
            yaml += &format!(
                "computed:\n  a: '{}'\n  b: '{}'\n",
                source(a_reads_b, "b"),
                source(b_reads_a, "a")
            );
        }
        if !self.variants.is_empty() {
            yaml += "variants:\n";
        }
        // Written lowest priority first, so the order in the file is not the
        // order of the priorities.
        for (i, variant) in self.variants.iter().enumerate().rev() {
            yaml += &format!("  - name: v{i}\n    priority: {}\n", 10 - i);
            if let Some(flag) = variant.condition {
                yaml += &format!("    condition: 'is_def_var(\"flag\") && flag == {flag}'\n");
            }
            yaml += match variant.wide {
                true => "    render: 'row(text(col(\"id\")))'\n",
                false => "    render: 'text(col(\"id\"))'\n",
            };
        }
        yaml
    }

    fn registry(&self) -> TypeRegistry {
        let registry = TypeRegistry::new();
        if self.declared != Declared::NoType {
            let mut type_def = TypeDefinition::new(
                "thing",
                vec![holon_api::FieldSchema::new("id", "TEXT").primary_key()],
            );
            if self.declared == Declared::TypeWithDefault {
                type_def.profile_variants.push(ProfileVariant {
                    name: TYPE_DEFAULT.to_string(),
                    priority: -1,
                    condition: None,
                    render: "text(col(\"id\"))".to_string(),
                });
            }
            registry.register(type_def).expect("register the type");
        }
        registry
    }

    fn must_be_refused(&self) -> bool {
        let every_row_has_a_variant = self.variants.is_empty()
            || self.variants.iter().any(|v| v.condition.is_none())
            || self.declared == Declared::TypeWithDefault;
        self.computed == Some((true, true)) || !every_row_has_a_variant
    }

    /// The name of the render profile a row with `flag` gets.
    fn expected(&self, flag: Option<bool>) -> String {
        let drawn = |v: &Variant| !(self.narrow_frontend && v.wide);
        let matches = |v: &Variant| v.condition.is_none() || v.condition == flag;
        self.variants
            .iter()
            .position(|v| !self.must_be_refused() && drawn(v) && matches(v))
            .map(|i| format!("v{i}"))
            .unwrap_or_else(|| match self.declared {
                Declared::TypeWithDefault => TYPE_DEFAULT.to_string(),
                _ => "default".to_string(),
            })
    }
}

#[derive(Default)]
struct Counts {
    refused: Cell<u32>,
    matched: Cell<u32>,
    default: Cell<u32>,
}

fn add_one(count: &Cell<u32>) {
    count.set(count.get() + 1);
}

fn assert_refused_or_every_row_answered(case: &Case, counts: &Counts) {
    let registry = case.registry();
    let id = "block:thing-profile".to_string();
    let admission = registry.vault_profile_admitter()(&BTreeMap::from([(id.clone(), case.yaml())]))
        .remove(&id)
        .expect("the admitter answers every candidate");
    assert_eq!(
        matches!(admission, VaultProfileAdmission::Refused { .. }),
        case.must_be_refused(),
        "{admission:?}\n{}",
        case.yaml()
    );
    let in_effect = match admission {
        VaultProfileAdmission::InEffect(profile) => vec![profile],
        VaultProfileAdmission::Refused { .. } => {
            add_one(&counts.refused);
            vec![]
        }
    };

    let conditions = Arc::new(ConditionBus::new());
    let type_profiles = type_profiles_from_registry(&registry, &conditions);
    let rows = in_effect.iter().map(|_| HashMap::new()).collect();
    let profiles = in_effect.clone();
    let source = LiveData::new(
        rows,
        move |_| Ok(id.clone()),
        move |_| Ok(profiles[0].clone()),
    );
    let ui_info = UiInfo {
        available_widgets: match case.narrow_frontend {
            true => HashSet::from(["text".to_string()]),
            false => HashSet::new(),
        },
        screen_size: None,
    };
    let resolver = ProfileResolver::with_type_profiles(
        source,
        ui_info,
        LiveEntities::new(),
        HashMap::new(),
        type_profiles,
        registry.vault_profile_claims(),
        conditions,
    );

    for flag in [Some(true), Some(false), None] {
        let mut row = HashMap::from([("id".to_string(), Value::String("thing:one".to_string()))]);
        if let Some(flag) = flag {
            row.insert("flag".to_string(), Value::Boolean(flag));
        }
        let expected = case.expected(flag);
        let (with_computed, computed) = resolver.resolve_with_computed(&row);
        let (with_variants, computed_too) = resolver.resolve_with_variants(&row);
        assert_eq!(resolver.resolve(&row).name, expected, "{flag:?}");
        assert_eq!(with_computed.name, expected, "{flag:?}");
        assert_eq!(with_variants.name, expected, "{flag:?}");

        let computed_names: &[&str] = match case.computed {
            Some(_) if !in_effect.is_empty() => &["a", "b"],
            _ => &[],
        };
        for values in [computed, computed_too] {
            let mut names: Vec<_> = values.keys().map(String::as_str).collect();
            names.sort();
            assert_eq!(names, computed_names, "computed values of {flag:?}");
        }
        add_one(match expected.as_str() {
            "default" => &counts.default,
            _ => &counts.matched,
        });
    }
}

fn variant(condition: Option<bool>, wide: bool) -> Variant {
    Variant { condition, wide }
}

fn plain(declared: Declared, variants: Vec<Variant>) -> Case {
    Case {
        declared,
        computed: None,
        variants,
        narrow_frontend: false,
    }
}

#[test]
fn a_profile_is_refused_or_renders_every_row() {
    let runtime = tokio::runtime::Runtime::new().expect("build the runtime");
    let _entered = runtime.enter();
    let counts = Counts::default();

    let when_set = || variant(Some(true), false);
    for case in [
        plain(Declared::NoType, vec![]),
        plain(Declared::NoType, vec![when_set()]),
        plain(Declared::TypeWithoutVariants, vec![when_set()]),
        plain(Declared::TypeWithDefault, vec![when_set()]),
        plain(Declared::NoType, vec![when_set(), variant(None, false)]),
        Case {
            computed: Some((true, false)),
            ..plain(Declared::NoType, vec![])
        },
        Case {
            computed: Some((true, true)),
            ..plain(Declared::NoType, vec![])
        },
        Case {
            narrow_frontend: true,
            ..plain(Declared::NoType, vec![when_set(), variant(None, true)])
        },
    ] {
        assert_refused_or_every_row_answered(&case, &counts);
    }

    proptest!(|(case in case())| {
        assert_refused_or_every_row_answered(&case, &counts);
    });
    let Counts {
        refused,
        matched,
        default,
    } = counts;
    println!("refused {refused:?}, rows matched {matched:?}, rows with default {default:?}");
    assert!(refused.get() > 0 && matched.get() > 0 && default.get() > 0);
}

/// A vault profile whose every variant is conditional is admitted; a row of
/// its entity that matches none must not panic the resolver.
#[tokio::test]
async fn a_row_matching_no_variant_does_not_panic_the_resolver() {
    let yaml = "entity_name: thing\nvariants:\n  - name: flagged\n    condition: 'flag == true'\n    render: 'text(col(\"id\"))'\n";
    let profile = parse_entity_profile(yaml).expect("a conditional-only profile parses");
    let resolver = ProfileResolver::with_type_profiles(
        holon_api::live_data::LiveData::new(
            Vec::new(),
            |_| Ok(String::new()),
            |_| anyhow::bail!("no profile source"),
        ),
        holon_api::UiInfo::default(),
        holon_profiles::LiveEntities::new(),
        HashMap::new(),
        vec![profile],
        holon_profiles::TypeRegistry::new().vault_profile_claims(),
        std::sync::Arc::new(holon_conditions::ConditionBus::new()),
    );
    let row = HashMap::from([
        ("id".to_string(), Value::String("thing:one".to_string())),
        ("flag".to_string(), Value::Boolean(false)),
    ]);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| resolver.resolve(&row)));
    assert!(
        outcome.is_ok(),
        "the resolver panicked on a row no variant matches"
    );
}

#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields<'a>(&'a mut String);
        impl tracing::field::Visit for Fields<'_> {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.push_str(&format!(" {}={v:?}", f.name()));
            }
        }
        if *event.metadata().level() == tracing::Level::WARN {
            let mut line = String::new();
            event.record(&mut Fields(&mut line));
            self.0.lock().expect("warnings").push(line);
        }
    }
}

/// An example, not a property: what the rows get is drawn above; this assures
/// that the author can read why.
#[test]
fn a_frontend_without_the_widget_of_the_last_resort_is_warned_about_once() {
    use tracing_subscriber::layer::SubscriberExt;

    let warnings = Warnings::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("build the runtime");
    let _entered = runtime.enter();
    tracing::subscriber::with_default(subscriber, || {
        for declared in [Declared::NoType, Declared::TypeWithDefault] {
            let case = Case {
                narrow_frontend: true,
                ..plain(
                    declared,
                    vec![variant(Some(true), false), variant(None, true)],
                )
            };
            assert_refused_or_every_row_answered(&case, &Counts::default());
        }
    });
    let mut warnings = warnings.0.lock().expect("warnings");
    warnings.retain(|line| line.contains("missing_widgets"));
    let [warning] = &warnings[..] else {
        panic!("one warning, for the entity without a default: {warnings:?}");
    };
    for needle in ["thing", "v1", "row"] {
        assert!(warning.contains(needle), "{needle} is missing: {warning}");
    }
}
