//! Settings renders on a process that may not use the OS keychain and was
//! handed no secret store, and says that it cannot read the store.
//!
//! An Android or iOS build never granted the keychain, so opening Settings
//! crashed the app (#1585). The session must bind the platform store anyway:
//! that store refuses every operation in an ungranted process, and the refusal
//! is what Settings shows.
//!
//! Example-based, not a PBT: the input is one boot state (real DI wiring, no
//! grant, no injected store), and a boot per case buys nothing. The store-state
//! space is drawn in `crates/holon-frontend/tests/secret_custody_rows.rs`.
//!
//! @pbt kind harness
//! @pbt covers settings-without-secret-store — an ungranted session with no
//! injected store renders Settings with every secret row unreadable and refuses
//! a secret write loudly

use holon_api::Value;
use holon_frontend::preferences::PrefKey;

#[test]
fn settings_render_and_refuse_secret_writes_when_the_store_cannot_be_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(
        holon_frontend::platform_keychain_forbidden(),
        "a test binary never holds the keychain grant"
    );
    // SAFETY: nextest runs each test in its own process, so this variable is
    // this test's alone and is cleared before the session boots.
    unsafe { std::env::remove_var(holon_secrets::BACKEND_ENV) };

    let (session, _bus) = crate::in_memory_secret_backend_boot::runtime()
        .block_on(crate::in_memory_secret_backend_boot::boot(dir.path()));

    let (_expr, rows) = session.preferences_render_data();
    let secret_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.get("pref_type").and_then(|v| v.as_string()) == Some("secret"))
        .collect();
    assert!(
        !secret_rows.is_empty(),
        "the schema declares secret preferences"
    );
    for row in secret_rows {
        let key = row
            .get("key")
            .and_then(|v| v.as_string())
            .unwrap_or_default();
        assert_eq!(
            row.get("secret_stored"),
            Some(&Value::Boolean(false)),
            "{key}: an unreadable store holds nothing this row may claim"
        );
        let cause = match row.get("secret_unreadable") {
            Some(Value::String(cause)) => cause,
            other => {
                panic!("{key}: the row must carry why the store cannot be read, got {other:?}")
            }
        };
        assert!(
            cause.contains("refusing"),
            "{key}: the disclosure names the store's refusal, got {cause:?}"
        );
    }

    let err = session
        .set_preference(
            &PrefKey::new("todoist.api_key"),
            toml::Value::String("SYNTHETIC-never-stored".into()),
        )
        .expect_err("a secret write against a refusing store must fail, never pass silently");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("NOT stored") && msg.contains("refusing"),
        "the error says the secret was not stored and why: {msg}"
    );
    assert!(
        !msg.contains("SYNTHETIC-never-stored"),
        "the error must not quote the value"
    );
}
