use super::*;

#[test]
fn test_value_accessors() {
    let v = Value::Boolean(true);
    assert_eq!(v.as_bool(), Some(true));
    assert_eq!(v.as_i64(), None);

    let v = Value::Integer(42);
    assert_eq!(v.as_i64(), Some(42));
    assert_eq!(v.as_f64(), Some(42.0));

    let v = Value::String("hello".to_string());
    assert_eq!(v.as_string(), Some("hello"));

    let v = Value::Null;
    assert!(v.is_null());
}

/// Wire-format lockdown: `Value` is `#[serde(untagged)]`, so plain JSON
/// primitives round-trip without discriminator tags. If this ever breaks
/// — e.g. someone adds `#[serde(tag = "type")]` — every frontend that
/// deserializes operation params or query rows starts failing. Lock it
/// in with concrete JSON so the test fails at the tag site, not later
/// in an unrelated frontend.
#[test]
fn value_serde_wire_format_is_untagged() {
    // Primitives: serialize as bare JSON, no wrapping object.
    assert_eq!(
        serde_json::to_string(&Value::String("hi".into())).unwrap(),
        r#""hi""#,
    );
    assert_eq!(serde_json::to_string(&Value::Integer(42)).unwrap(), "42",);
    assert_eq!(serde_json::to_string(&Value::Float(3.5)).unwrap(), "3.5",);
    assert_eq!(
        serde_json::to_string(&Value::Boolean(true)).unwrap(),
        "true",
    );
    assert_eq!(serde_json::to_string(&Value::Null).unwrap(), "null");

    // Bare primitives deserialize into the expected variant.
    assert_eq!(
        serde_json::from_str::<Value>(r#""hi""#).unwrap(),
        Value::String("hi".into()),
    );
    assert_eq!(
        serde_json::from_str::<Value>("42").unwrap(),
        Value::Integer(42),
    );
    assert_eq!(
        serde_json::from_str::<Value>("3.5").unwrap(),
        Value::Float(3.5),
    );
    assert_eq!(
        serde_json::from_str::<Value>("true").unwrap(),
        Value::Boolean(true),
    );
    assert_eq!(serde_json::from_str::<Value>("null").unwrap(), Value::Null);

    // Critically: there is NO `{"Text": {"value": "..."}}` or
    // `{"String": "..."}` tagged representation. Any frontend that
    // probes for such a shape is working from a wrong mental model.
    assert!(
        !serde_json::to_string(&Value::String("hi".into()))
            .unwrap()
            .contains("Text"),
    );
    assert!(
        !serde_json::to_string(&Value::String("hi".into()))
            .unwrap()
            .contains("String"),
    );
}

/// Operation params come in as a flat JSON object from frontends:
/// `{"id": "block:foo", "content": "hello"}`. Each value must
/// deserialize into the matching `Value` variant without any tagging.
#[test]
fn value_map_params_round_trip_untagged() {
    use std::collections::HashMap;
    let js_input = r#"{
            "id": "block:foo",
            "content": "hello world",
            "priority": 3,
            "done": true,
            "ratio": 0.5,
            "deleted": null
        }"#;
    let parsed: HashMap<String, Value> = serde_json::from_str(js_input).expect("parse params_json");
    assert_eq!(parsed["id"], Value::String("block:foo".into()));
    assert_eq!(parsed["content"], Value::String("hello world".into()));
    assert_eq!(parsed["priority"], Value::Integer(3));
    assert_eq!(parsed["done"], Value::Boolean(true));
    assert_eq!(parsed["ratio"], Value::Float(0.5));
    assert_eq!(parsed["deleted"], Value::Null);
}

#[test]
fn test_value_from() {
    let v: Value = true.into();
    assert_eq!(v, Value::Boolean(true));

    let v: Value = 42i64.into();
    assert_eq!(v, Value::Integer(42));

    let v: Value = "test".into();
    assert_eq!(v, Value::String("test".to_string()));

    let v: Value = None::<i64>.into();
    assert_eq!(v, Value::Null);

    let v: Value = Some(42).into();
    assert_eq!(v, Value::Integer(42));
}

#[test]
fn test_value_json() {
    let v = Value::Object(
        vec![
            ("name".to_string(), Value::String("test".to_string())),
            ("count".to_string(), Value::Integer(5)),
        ]
        .into_iter()
        .collect(),
    );

    let json = v.to_json_string().expect("finite JSON");
    let parsed = Value::from_json_str(&json).unwrap();
    assert_eq!(v, parsed);
}

#[test]
fn test_value_array() {
    let arr = vec![Value::Integer(1), Value::Integer(2), Value::Integer(3)];
    let v = Value::Array(arr.clone());
    assert_eq!(v.as_array(), Some(&arr));
}

/// Behavioral lockdown for the `Value` accessors that mutation testing
/// found unguarded. Each assertion pins the exact returned payload so a
/// replacement with `None`, `Some(Default)`, a stubbed literal, or a
/// deleted match arm is caught.
#[test]
fn value_accessor_payloads_are_exact() {
    // as_json_value: real parse on the Json variant, None otherwise.
    let jv = Value::Json(r#"{"a":1}"#.to_string());
    assert_eq!(
        jv.as_json_value(),
        Some(serde_json::json!({"a": 1})),
        "must actually parse the Json string, not None/Default",
    );
    assert_eq!(Value::Integer(1).as_json_value(), None);

    // as_string_owned: clones the actual string, None otherwise.
    assert_eq!(
        Value::String("hello".to_string()).as_string_owned(),
        Some("hello".to_string()),
    );
    assert_eq!(Value::Integer(1).as_string_owned(), None);

    // as_datetime_string: returns the stored RFC3339 text verbatim.
    let dt_str = "2020-01-02T03:04:05+00:00";
    assert_eq!(
        Value::DateTime(dt_str.to_string()).as_datetime_string(),
        Some(dt_str),
    );
    assert_eq!(Value::Integer(1).as_datetime_string(), None);

    // as_datetime: parses to the corresponding chrono instant.
    let expected = chrono::DateTime::parse_from_rfc3339(dt_str)
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert_eq!(
        Value::DateTime(dt_str.to_string()).as_datetime(),
        Some(expected),
    );
    assert_eq!(Value::Integer(1).as_datetime(), None);

    // as_object: returns the real map (non-empty), None otherwise.
    let mut m = std::collections::HashMap::new();
    m.insert("k".to_string(), Value::Integer(7));
    let obj = Value::Object(m.clone());
    assert_eq!(obj.as_object(), Some(&m));
    assert_eq!(obj.as_object().map(|o| o.len()), Some(1));
    assert_eq!(Value::Integer(1).as_object(), None);
}

/// Behavioral lockdown for the `TryFrom<Value>` conversions flagged by
/// mutation testing. Pins both the success payload and the boolean
/// integer-truthiness comparison.
#[test]
fn tryfrom_value_conversions_are_exact() {
    // bool: Boolean arm and the `!= 0` truthiness of the Integer arm.
    assert!(bool::try_from(Value::Boolean(true)).unwrap());
    assert!(!bool::try_from(Value::Boolean(false)).unwrap());
    assert!(!bool::try_from(Value::Integer(0)).unwrap());
    assert!(bool::try_from(Value::Integer(5)).unwrap());
    assert!(bool::try_from(Value::String("x".into())).is_err());

    // i32: real value, not Default.
    assert_eq!(i32::try_from(Value::Integer(42)).unwrap(), 42);

    // f64: real value, not Default.
    assert_eq!(f64::try_from(Value::Float(3.5)).unwrap(), 3.5);

    // Vec<T>: real contents, not Default (empty).
    let v: Vec<i64> =
        Vec::try_from(Value::Array(vec![Value::Integer(1), Value::Integer(2)])).unwrap();
    assert_eq!(v, vec![1, 2]);
}

mod float_as_integer {
    use proptest::prelude::*;

    use super::*;

    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;

    fn reads_only_the_same_integer(f: f64) -> Result<(), String> {
        let is_an_i64 = f.is_finite() && f.fract() == 0.0 && (-TWO_POW_63..TWO_POW_63).contains(&f);
        let read = Value::Float(f).as_i64();
        let right = match read {
            Some(i) => is_an_i64 && i as f64 == f,
            None => !is_an_i64,
        };
        if !right {
            return Err(format!("RED {f:?}: as_i64 gives {read:?}"));
        }
        let converted = i64::try_from(Value::Float(f));
        let agrees = match (&converted, read) {
            (Ok(converted), Some(read)) => *converted == read,
            (Err(_), None) => true,
            _ => false,
        };
        if !agrees {
            return Err(format!(
                "RED {f:?}: as_i64 gives {read:?}, try_from {converted:?}"
            ));
        }
        Ok(())
    }

    fn float() -> impl Strategy<Value = f64> {
        prop_oneof![
            any::<u64>().prop_map(f64::from_bits),
            any::<i64>().prop_map(|i| i as f64),
            (-1_000_000_i32..1_000_000, 0.0..1.0_f64).prop_map(|(i, part)| f64::from(i) + part),
        ]
    }

    #[test]
    fn a_float_is_an_integer_only_when_it_is_that_integer() {
        let red: Vec<String> = [
            1.9,
            -1.9,
            0.5,
            -0.5,
            3.0,
            -0.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e300,
            TWO_POW_63,
            -TWO_POW_63,
            9_007_199_254_740_994.0,
        ]
        .into_iter()
        .filter_map(|f| reads_only_the_same_integer(f).err())
        .collect();
        assert!(red.is_empty(), "{red:#?}");

        proptest!(|(f in float())| {
            reads_only_the_same_integer(f).map_err(TestCaseError::fail)?;
        });
    }
}

mod refused_path {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::*;

    #[derive(Debug, Clone, Copy)]
    enum Offence {
        RemovalMarker,
        QuantityMarker,
        KindEnvelope,
        QuantityCell,
        NonFiniteFloat,
    }

    const OFFENCES: [Offence; 5] = [
        Offence::RemovalMarker,
        Offence::QuantityMarker,
        Offence::KindEnvelope,
        Offence::QuantityCell,
        Offence::NonFiniteFloat,
    ];

    impl Offence {
        fn leaf(self) -> Value {
            let marker =
                |key: &str| Value::Object(HashMap::from([(key.to_string(), Value::Boolean(true))]));
            match self {
                Offence::RemovalMarker => marker(REMOVED_MARKER_KEY),
                Offence::QuantityMarker => marker(QUANTITY_MARKER_KEY),
                Offence::KindEnvelope => marker(kind_envelope::KIND_ENVELOPE_KEY),
                Offence::QuantityCell => {
                    let format = FieldFormat::named("tsl_count").unwrap();
                    Value::Quantity(QuantityCell::parse(format, "2kg".to_string()).unwrap())
                }
                Offence::NonFiniteFloat => Value::Float(f64::NAN),
            }
        }

        /// What every check that must refuse this leaf says about `value`.
        fn refusals(self, value: &Value, key: &str) -> Vec<Result<(), String>> {
            match self {
                Offence::RemovalMarker | Offence::QuantityMarker => {
                    vec![value.reject_reserved_marker(key)]
                }
                Offence::KindEnvelope => vec![value.reject_kind_envelope_shape(key)],
                Offence::QuantityCell => vec![value.reject_quantity_cell(key)],
                Offence::NonFiniteFloat => vec![
                    value
                        .reject_non_finite_float(key)
                        .map_err(|e| e.to_string()),
                    value
                        .clone()
                        .try_into_json()
                        .map(|_| ())
                        .map_err(|e| e.under(key).to_string()),
                ],
            }
        }
    }

    /// One container around the offending leaf, from the outside in.
    #[derive(Debug, Clone)]
    enum Step {
        Key(String),
        Index { at: usize, behind: usize },
    }

    fn key(k: &str) -> Step {
        Step::Key(k.to_string())
    }

    const FIRST: Step = Step::Index { at: 0, behind: 0 };

    /// The leaf inside its containers, and the one spelling of its path.
    fn nest(property: &str, steps: &[Step], leaf: Value) -> (Value, String) {
        let value = steps.iter().rev().fold(leaf, |inner, step| match step {
            Step::Key(k) => Value::Object(HashMap::from([
                (k.clone(), inner),
                ("CLEAN".to_string(), Value::Integer(1)),
            ])),
            Step::Index { at, behind } => {
                let mut items = vec![Value::Integer(1); *at];
                items.push(inner);
                items.extend(vec![Value::Null; *behind]);
                Value::Array(items)
            }
        });
        let path = steps
            .iter()
            .fold(property.to_string(), |path, step| match step {
                Step::Key(k) => format!("{path}.{k}"),
                Step::Index { at, .. } => format!("{path}[{at}]"),
            });
        (value, path)
    }

    fn names_the_path(property: &str, steps: &[Step], offence: Offence) -> Result<(), String> {
        let (value, path) = nest(property, steps, offence.leaf());
        for refusal in offence.refusals(&value, property) {
            match refusal {
                Err(text) if text.contains(&format!("'{path}'")) => {}
                other => return Err(format!("RED {offence:?} at '{path}': {other:?}")),
            }
        }
        Ok(())
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            "[a-z0-9]{1,4}".prop_map(Step::Key),
            (0..3_usize, 0..3_usize).prop_map(|(at, behind)| Step::Index { at, behind }),
        ]
    }

    #[test]
    fn every_refusal_spells_the_path_in_one_way() {
        let shapes = [
            vec![],
            vec![FIRST],
            vec![key("a"), FIRST],
            vec![FIRST, key("a")],
            vec![FIRST, FIRST],
        ];
        let mut red = Vec::new();
        for steps in &shapes {
            for offence in OFFENCES {
                red.extend(names_the_path("key", steps, offence).err());
            }
        }
        assert!(red.is_empty(), "{red:#?}");

        for clean in [Value::default_array(), Value::default_object()] {
            for offence in OFFENCES {
                for verdict in offence.refusals(&clean, "key") {
                    assert_eq!(verdict, Ok(()), "{offence:?} in {clean:?}");
                }
            }
        }

        proptest!(|(
            property in "[a-z0-9]{1,4}",
            steps in prop::collection::vec(step(), 0..=4),
            offence in prop::sample::select(OFFENCES.to_vec()),
        )| {
            names_the_path(&property, &steps, offence).map_err(TestCaseError::fail)?;
        });
    }
}
