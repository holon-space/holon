---
id: 2026-11-30-settings-crash-without-keychain-grant
date: 2026-11-30
gap: ENVIRONMENT
model: none
status: FIXED
summary: >-
  Opening Settings on Android panicked: the session asserted that the
  process holds the keychain grant before it bound its secret store, and no
  mobile entry point grants it.
---

## Bug
Martin opened Settings on his Android phone and the app crashed. Logcat
showed the `FrontendSession::secret_store` assert: "this process refuses the
OS keychain, and this session had no secret store injected".

## Root cause
`FrontendSession::secret_store` (`crates/holon-frontend/src/lib.rs`) asserted
`!platform_keychain_forbidden()` before it bound the platform store. Only the
desktop `main`s call `holon_secrets::grant_login_keychain`; `android_main` and
the iOS entry `gpui_ios_register_app` (`frontends/gpui/src/mobile.rs`) do not.
The assert was a test-leak guard on the render path, and it duplicated the
guard that `GrantedKeychain::admit` already applies to every operation. The
wasm worker and the no-Turso boot path build sessions without a store too.

## Missing piece
Every test session gets an injected store from the harness, and no test
booted a session the way a mobile entry point does: no grant and no injected
store. No Android or iOS rung runs the Settings render.

## Remedy
The assert is gone. A session without a store binds the platform store, which
refuses every operation in an ungranted process. Settings shows that refusal
on each secret row, and a secret write returns the error. Both mobile entry
points grant the keychain. Tests:
`crates/holon-app/tests/settings_without_secret_store.rs` boots with no grant
and no store (red on the base with the panic),
`crates/holon-frontend/tests/secret_custody_rows.rs` draws the store states,
and `frontends/gpui/tests/settings_unreadable_secret_store_windowed.rs` paints
the disclosure at phone width. The test harness exits non-zero when a process
asked the machine's keychain for anything, so a missing store binding still
fails loud.
