//! What the secret store says reaches every settings secret row, readable or
//! not.
//!
//! The store states a session can hold: an injected store with or without a
//! value per key, a store that refuses every operation (the Android and iOS
//! fallback), and the ungranted platform store of a test binary. Each is
//! crossed with the legacy plaintext values in `holon.toml`, and observed in
//! the row data and in the interpreted `pref_field` node a renderer paints.
//! A refusing store must yield rows that read as not set and carry the cause;
//! A mobile build boots in exactly that state, which runs first as a fixed
//! case.
//!
//! @pbt kind property
//! @pbt covers secret-custody-rows — store state x legacy plaintext values ->
//! `secret_stored` / `secret_unreadable` on the row and on the rendered node
//! @pbt slips-if-removed an unreadable store renders as a plain "Not set", or
//! the cause never reaches the node a renderer paints

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use holon_api::Value;
use holon_api::widget_spec::DataRow;
use holon_frontend::RenderContext;
use holon_frontend::StubBuilderServices;
use holon_frontend::preferences::PrefKey;
use holon_frontend::preferences::define_preferences;
use holon_frontend::preferences::preferences_render_expr;
use holon_frontend::preferences::preferences_to_rows;
use holon_frontend::preferences::secret_custody;
use holon_frontend::preferences::secret_keys;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive_view_model::ReactiveViewModel;
use holon_frontend::theme::ThemeRegistry;
use holon_secrets::KeychainStore;
use proptest::prelude::*;

/// Synthetic. Must never appear in a disclosure.
const SECRET: &str = "SYNTHETIC-custody-value";

#[derive(Clone, Debug)]
enum Store {
    /// Per secret key in sorted order: nothing, an empty value, or a value.
    Readable(Vec<Option<bool>>),
    Refusing,
    UngrantedPlatform,
}

#[derive(Clone, Debug)]
struct Case {
    store: Store,
    /// Per secret key in sorted order: the legacy plaintext value, if any.
    legacy: Vec<Option<bool>>,
}

fn value(non_empty: bool) -> &'static str {
    if non_empty { SECRET } else { "" }
}

fn sorted_secret_keys(defs: &[holon_frontend::preferences::PreferenceDef]) -> Vec<PrefKey> {
    let mut keys: Vec<PrefKey> = secret_keys(defs).into_iter().collect();
    keys.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    keys
}

fn build_store(store: &Store, keys: &[PrefKey]) -> Box<dyn KeychainStore> {
    match store {
        Store::Readable(entries) => {
            let kc = holon_secrets::InMemoryKeychainStore::new();
            for (key, entry) in keys.iter().zip(entries) {
                if let Some(non_empty) = entry {
                    kc.store(
                        &holon_secrets::secret_account(key.as_str()),
                        value(*non_empty).as_bytes(),
                    )
                    .unwrap();
                }
            }
            Box::new(kc)
        }
        Store::Refusing => Box::new(holon_secrets::UnavailableKeychainStore::new()),
        Store::UngrantedPlatform => {
            assert!(
                !holon_secrets::login_keychain_granted(),
                "a test binary never holds the grant, so this store refuses before any backend call"
            );
            holon_secrets::platform_keychain(holon_secrets::INTEGRATION_SECRET_SERVICE)
        }
    }
}

fn pref_fields(node: &Arc<ReactiveViewModel>, out: &mut HashMap<String, Arc<ReactiveViewModel>>) {
    if node.widget_name().as_deref() == Some("pref_field") {
        if let Some(Value::String(key)) = node.props.lock_ref().get("key").cloned() {
            out.insert(key, node.clone());
        }
    }
    for child in &node.children {
        pref_fields(child, out);
    }
}

fn check(case: &Case) {
    let defs = define_preferences(&ThemeRegistry::load(None));
    let keys = sorted_secret_keys(&defs);
    let store = build_store(&case.store, &keys);
    let current: HashMap<PrefKey, toml::Value> = keys
        .iter()
        .zip(&case.legacy)
        .filter_map(|(k, v)| v.map(|ne| (k.clone(), toml::Value::String(value(ne).into()))))
        .collect();

    let custody = secret_custody(&defs, store.as_ref());
    let rows = preferences_to_rows(&defs, &current, &HashSet::new(), &custody);
    let data: Vec<Arc<DataRow>> = rows.iter().cloned().map(Arc::new).collect();
    let tree = Arc::new(StubBuilderServices::new().interpret(
        &preferences_render_expr(&defs),
        &RenderContext::default().with_data_rows(data),
    ));
    let mut nodes = HashMap::new();
    pref_fields(&tree, &mut nodes);

    for row in &rows {
        let key = row
            .get("key")
            .and_then(|v| v.as_string())
            .unwrap()
            .to_string();
        let unreadable = row.get("secret_unreadable");
        let stored = row.get("secret_stored") == Some(&Value::Boolean(true));
        match keys.iter().position(|k| k.as_str() == key) {
            None => {
                assert!(
                    unreadable.is_none() && !stored,
                    "{key}: not a secret: {row:?}"
                );
            }
            Some(i) => {
                let legacy = case.legacy[i] == Some(true);
                match &case.store {
                    Store::Readable(entries) => {
                        assert!(
                            unreadable.is_none(),
                            "{key}: the store is readable: {row:?}"
                        );
                        assert_eq!(stored, legacy || entries[i] == Some(true), "{key}: {row:?}");
                    }
                    Store::Refusing | Store::UngrantedPlatform => {
                        let Some(Value::String(cause)) = unreadable else {
                            panic!("{key}: a refusing store must be disclosed: {row:?}");
                        };
                        assert!(cause.contains("refusing"), "{key}: cause {cause:?}");
                        assert!(!cause.contains(SECRET), "{key}: the cause quotes a value");
                        assert_eq!(stored, legacy, "{key}: only plaintext can be held: {row:?}");
                    }
                }
            }
        }
        let node = nodes
            .get(&key)
            .unwrap_or_else(|| panic!("{key}: no pref_field node in the settings tree"));
        assert_eq!(
            node.props.lock_ref().get("secret_unreadable"),
            unreadable,
            "{key}: the node a renderer paints must carry the row's disclosure"
        );
    }
}

fn case_strategy() -> impl Strategy<Value = Case> {
    let n = sorted_secret_keys(&define_preferences(&ThemeRegistry::load(None))).len();
    let entries = || proptest::collection::vec(proptest::option::of(any::<bool>()), n);
    let store = prop_oneof![
        entries().prop_map(Store::Readable),
        Just(Store::Refusing),
        Just(Store::UngrantedPlatform),
    ];
    (store, entries()).prop_map(|(store, legacy)| Case { store, legacy })
}

#[test]
fn every_secret_row_says_what_the_store_says() {
    let n = sorted_secret_keys(&define_preferences(&ThemeRegistry::load(None))).len();
    // A mobile boot: no grant, no injected store, nothing stored anywhere.
    check(&Case {
        store: Store::UngrantedPlatform,
        legacy: vec![None; n],
    });
    proptest!(ProptestConfig::with_cases(64), |(case in case_strategy())| check(&case));
}
