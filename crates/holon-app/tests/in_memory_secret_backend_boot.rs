//! A session can be told to hold its secrets in RAM, and must say so.
//!
//! Why this exists: the `user-connections` dogfood pass could not drive the
//! keychain half of the credential path at all. The only injectable secret
//! store was reachable in-process (`FrontendSession::use_secret_store`), so a
//! pass driving the BUILT binary had two options — skip those flows, or write
//! the developer's real login keychain. It skipped them, and the "stored in the
//! keychain" wording shipped unverified.
//!
//! What keeps this out of a real install is asserted here as hard as the
//! feature itself: the mode is admitted only over a throwaway config directory
//! (or with an explicit acknowledgement), and when it IS admitted the boot
//! raises a sticky banner. A credential field that silently saves nothing is
//! the degradation this project forbids outright.
//!
//! `holon-secrets` owns the admission RULE and tests it directly; this file
//! pins that a real boot applies it and that the banner reaches the bus.
//!
//! @pbt kind harness
//! @pbt covers in-memory-secret-backend-disclosed — an env-selected in-memory
//! secret backend boots, works, and raises a sticky disclosure

use std::collections::HashSet;
use std::sync::Arc;

use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;

/// A value that could only come from this test, so a leak into the real
/// keychain would be findable. Nothing here ever reaches a platform backend:
/// that is what the assertions are for.
const FIXTURE_SECRET: &str = "SYNTHETIC-fixture-token-not-a-credential";

pub(crate) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build test runtime")
}

pub(crate) async fn boot(
    dir: &std::path::Path,
) -> (Arc<holon_frontend::FrontendSession>, Arc<ConditionBus>) {
    let holon_config = HolonConfig {
        db_path: Some(dir.join("secrets.db")),
        vault: VaultConfig {
            root: Some(dir.to_path_buf()),
        },
        ..Default::default()
    };
    let (session, _engine, bus) = crate::isolated_boot::new_from_config_with_di(
        holon_config,
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            std::sync::Arc::new(holon_api::SystemClock),
        )
        .without_wait(),
        dir.to_path_buf(),
        HashSet::new(),
        std::sync::Arc::new(holon_conditions::ConditionBus::new()),
        |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            Ok(())
        },
        |injector| {
            injector
                .try_resolve::<Arc<ConditionBus>>()
                .map(|b| (*b).clone())
                .expect("the composition root registers a ConditionBus")
        },
    )
    .await
    .expect("the session must boot on the in-memory secret backend");
    (session, bus)
}

#[test]
fn a_throwaway_session_holds_secrets_in_memory_and_discloses_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    // SAFETY: nextest runs each test in its own process, so this variable is
    // this test's alone and is set before the session boots.
    unsafe { std::env::set_var(holon_secrets::BACKEND_ENV, "memory") };

    let (session, bus) = runtime().block_on(boot(dir.path()));

    let key = holon_frontend::preferences::PrefKey::new("todoist.api_key");
    session
        .set_preference(&key, toml::Value::String(FIXTURE_SECRET.to_string()))
        .expect("a secret preference must be storable on the in-memory backend");
    assert!(
        session
            .secret_is_stored(&holon_secrets::secret_account(key.as_str()))
            .unwrap(),
        "and must read back as stored, or the mode exercises nothing"
    );

    let current = bus.subscribe().current;
    let disclosure = current
        .iter()
        .find_map(|c| match &c.reason {
            // Sentence and payload rejoined: the seed file travels beside the
            // sentence now (a cap on prose must never land inside a path), and
            // what these assertions are about is what the banner SAYS in total.
            ConditionKind::SecretsHeldInMemory { why, seed_path } => {
                Some(format!("{why} {}", seed_path.clone().unwrap_or_default()))
            }
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "a session that saves no credential must raise a sticky banner saying so — \
                 without it the user types a token into a field that quietly discards it. The \
                 bus carries {:?}",
                current
                    .iter()
                    .map(|c| c.reason.condition_kind())
                    .collect::<Vec<_>>()
            )
        });
    assert!(
        disclosure.contains("gone when Holon exits"),
        "the banner must say the secrets do not survive the session, which is the fact that \
         changes what the user does; got {disclosure:?}"
    );

    assert!(
        !disclosure.contains(FIXTURE_SECRET),
        "and it must not quote the secret it is talking about"
    );
    drop(session);
}

/// A throwaway session can be handed its secrets at boot, so a pass driving the
/// BUILT app never has to type one into the native masked dialog.
///
/// Two dogfood passes could not verify the "Stored in the keychain" wording for
/// this reason: the dialog is a macOS `display dialog`, which needs System
/// Events, which an agent session does not have. Everything downstream of the
/// dialog — the row, the mask, the `${VAR}` resolver — was therefore driven by
/// nobody. A seed file is the seam that closes that, and it is admitted only
/// where the in-memory backend already is.
///
/// Two accounts, not one: the banner has to say HOW MANY, and a count of one is
/// the number a hard-coded singular would also produce.
#[test]
fn a_seeded_throwaway_session_holds_the_fixture_secrets_and_says_how_many() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seed = dir.path().join("fixture-secrets.toml");
    std::fs::write(
        &seed,
        format!(
            "TODOIST_API_KEY = \"{FIXTURE_SECRET}\"\n\
             \"shopping.list_url\" = \"https://fixture.invalid/list\"\n"
        ),
    )
    .expect("write the seed file");

    // SAFETY: nextest runs each test in its own process, so these variables are
    // this test's alone and are set before the session boots.
    unsafe {
        std::env::set_var(holon_secrets::BACKEND_ENV, "memory");
        std::env::set_var(holon_secrets::BACKEND_SEED_ENV, &seed);
    }

    let (session, bus) = runtime().block_on(boot(dir.path()));

    // Filed under the account the app READS, not under the spelling the file
    // used: `${TODOIST_API_KEY}` and the `todoist.api_key` preference address
    // one entry, and a seed that landed under a third spelling would look
    // stored and resolve to nothing.
    assert!(
        session
            .secret_is_stored(&holon_secrets::secret_account("TODOIST_API_KEY"))
            .unwrap(),
        "a seeded account must read back as stored, or the seam pre-loads nothing a surface can \
         see"
    );
    assert!(
        session
            .secret_is_stored(&holon_secrets::secret_account("shopping.list_url"))
            .unwrap(),
        "and every entry the file names is seeded, not just the first"
    );

    let disclosure = bus
        .subscribe()
        .current
        .iter()
        .find_map(|c| match &c.reason {
            // Sentence and payload rejoined: the seed file travels beside the
            // sentence now (a cap on prose must never land inside a path), and
            // what these assertions are about is what the banner SAYS in total.
            ConditionKind::SecretsHeldInMemory { why, seed_path } => {
                Some(format!("{why} {}", seed_path.clone().unwrap_or_default()))
            }
            _ => None,
        })
        .expect("the in-memory banner is still raised");
    assert!(
        disclosure.contains("2 seeded fixture secrets"),
        "the banner must say how many secrets were planted, because a reader who does not know \
         they are fixtures reads them as their own credentials; got {disclosure:?}"
    );
    assert!(
        !disclosure.contains(FIXTURE_SECRET),
        "and it must not quote what it planted"
    );
    drop(session);
}

/// A seed file naming one account twice stops the BOOT, not just the parse.
///
/// The two spellings fold onto one keychain account, so the second write
/// overwrites the first and the banner counts two seeded secrets for one stored
/// value — a session then reads a field as configured and the credential it
/// resolves is whichever survived by map order. `holon-secrets` owns the rule;
/// this pins that a real boot applies it rather than booting past it.
#[test]
fn a_seed_file_that_names_one_account_twice_refuses_to_boot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seed = dir.path().join("fixture-secrets.toml");
    std::fs::write(
        &seed,
        format!("TODOIST_API_KEY = \"{FIXTURE_SECRET}\"\n\"todoist.api_key\" = \"other\"\n"),
    )
    .expect("write the seed file");
    // SAFETY: nextest runs each test in its own process, so these variables are
    // this test's alone and are set before the session boots.
    unsafe {
        std::env::set_var(holon_secrets::BACKEND_ENV, "memory");
        std::env::set_var(holon_secrets::BACKEND_SEED_ENV, &seed);
    }

    let holon_config = HolonConfig {
        db_path: Some(dir.path().join("secrets.db")),
        vault: VaultConfig {
            root: Some(dir.path().to_path_buf()),
        },
        ..Default::default()
    };
    let booted = runtime().block_on(async {
        crate::isolated_boot::new_from_config_with_di(
            holon_config,
            SessionConfig::new(
                holon_api::UiInfo::permissive(),
                std::sync::Arc::new(holon_api::SystemClock),
            )
            .without_wait(),
            dir.path().to_path_buf(),
            HashSet::new(),
            std::sync::Arc::new(holon_conditions::ConditionBus::new()),
            |injector| {
                holon::testing::database_stuck_guard::report_database_stuck_in(injector);
                Ok(())
            },
            |_| (),
        )
        .await
        .map(|_| ())
    });

    let err = booted.expect_err(
        "a seed file naming one account under two spellings must stop the boot: one of the two \
         values would be silently discarded and the banner would count both",
    );
    let msg = format!("{err:#}");
    assert!(
        msg.contains("TODOIST_API_KEY") && msg.contains("todoist.api_key"),
        "and the refusal must name both spellings so the file can be fixed; got {msg}"
    );
    assert!(
        !msg.contains(FIXTURE_SECRET),
        "and must not quote the secret it refused to plant"
    );
}

/// A seed outside the in-memory backend is a REFUSAL, never a write to the
/// login keychain. This is the one way a fixture value could reach a real
/// keychain, so it is closed in the type of the answer rather than by
/// convention.
#[test]
fn a_seed_without_the_memory_backend_refuses_to_boot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seed = dir.path().join("fixture-secrets.toml");
    std::fs::write(&seed, format!("TODOIST_API_KEY = \"{FIXTURE_SECRET}\"\n"))
        .expect("write the seed file");
    // SAFETY: as above — one process per test, set before the boot.
    unsafe {
        std::env::remove_var(holon_secrets::BACKEND_ENV);
        std::env::set_var(holon_secrets::BACKEND_SEED_ENV, &seed);
    }

    let holon_config = HolonConfig {
        db_path: Some(dir.path().join("secrets.db")),
        vault: VaultConfig {
            root: Some(dir.path().to_path_buf()),
        },
        ..Default::default()
    };
    let booted = runtime().block_on(async {
        crate::isolated_boot::new_from_config_with_di(
            holon_config,
            SessionConfig::new(
                holon_api::UiInfo::permissive(),
                std::sync::Arc::new(holon_api::SystemClock),
            )
            .without_wait(),
            dir.path().to_path_buf(),
            HashSet::new(),
            std::sync::Arc::new(holon_conditions::ConditionBus::new()),
            |injector| {
                holon::testing::database_stuck_guard::report_database_stuck_in(injector);
                Ok(())
            },
            |_| (),
        )
        .await
        .map(|_| ())
    });

    let err = booted.expect_err(
        "a seed file with the platform keychain selected must stop the boot: seeding it would \
         write fixture values into the developer's login keychain",
    );
    let msg = format!("{err:#}");
    assert!(
        msg.contains(holon_secrets::BACKEND_ENV),
        "and the refusal must name the variable that would make the seed admissible; got {msg}"
    );
    assert!(
        !msg.contains(FIXTURE_SECRET),
        "and must not quote the secret it refused to plant"
    );
}

/// The refusal, through a real boot. A config directory that is not obviously
/// throwaway must stop the boot rather than quietly fall back to the login
/// keychain — a fixture that believed it was isolated and was writing real
/// credentials is the outcome the whole seam exists to prevent.
#[test]
fn a_real_config_dir_refuses_to_boot_in_memory() {
    let dir = tempfile::tempdir().expect("tempdir");
    // SAFETY: as above — one process per test, set before the boot.
    unsafe { std::env::set_var(holon_secrets::BACKEND_ENV, "memory") };

    let holon_config = HolonConfig {
        db_path: Some(dir.path().join("secrets.db")),
        ..Default::default()
    };
    let booted = runtime().block_on(async {
        crate::isolated_boot::new_from_config_with_di(
            holon_config,
            SessionConfig::new(
                holon_api::UiInfo::permissive(),
                std::sync::Arc::new(holon_api::SystemClock),
            )
            .without_wait(),
            std::path::PathBuf::from("/Users/someone/.config/holon"),
            HashSet::new(),
            std::sync::Arc::new(holon_conditions::ConditionBus::new()),
            |injector| {
                holon::testing::database_stuck_guard::report_database_stuck_in(injector);
                Ok(())
            },
            |_| (),
        )
        .await
        .map(|_| ())
    });

    let err = booted.expect_err("a non-throwaway config dir must refuse the in-memory backend");
    let msg = format!("{err:#}");
    assert!(
        msg.contains(holon_secrets::BACKEND_UNSAFE_ENV),
        "and the refusal must name the one way to mean it anyway; got {msg}"
    );
}

/// What a share through the shipped wiring sees: the bus, the device identity
/// it waits on, and the share credentials the wiring bound (an `Err` when it
/// bound none).
struct ShareBoot {
    engine: Arc<holon::api::BackendEngine>,
    bus: Arc<ConditionBus>,
    identity: Arc<holon_loro::share_identity::IdentitySlot>,
    credentials: Result<fluxdi::Shared<holon_loro::share_credentials::ShareCredentials>, String>,
    _session: Arc<holon_frontend::FrontendSession>,
}

/// The vault page a share case shares, under a drawn id and title.
fn write_share_page(dir: &std::path::Path, page_id: &str, title: &str) {
    std::fs::write(
        dir.join("share-probe.org"),
        format!(
            "#+ID: {page_id}-doc\n* {title} :Page:\n:PROPERTIES:\n:ID: {page_id}\n:END:\n** \
             Child of {title}\n"
        ),
    )
    .expect("write the share probe vault");
}

/// The shipped boot with NOTHING injected for secrets: no `ShareCredentials`,
/// no `KeychainStore`, no `DeviceKeychain`. Whatever store a share uses is the
/// one the session's secrets setting chose, which is the property under test.
/// `extra_setup` exists only for the blocking-store case below, which says why
/// it injects.
async fn boot_through_the_setting(
    dir: &std::path::Path,
    extra_setup: impl FnOnce(&fluxdi::Injector) + Send + 'static,
) -> ShareBoot {
    let holon_config = HolonConfig {
        db_path: Some(dir.join("share.db")),
        vault: VaultConfig {
            root: Some(dir.to_path_buf()),
        },
        ..Default::default()
    };
    let (session, engine, (bus, identity, credentials)) = holon_app::new_from_config_with_di(
        holon_config,
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            std::sync::Arc::new(holon_api::SystemClock),
        ),
        dir.to_path_buf(),
        HashSet::new(),
        std::sync::Arc::new(holon_conditions::ConditionBus::new()),
        |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            extra_setup(injector);
            Ok(())
        },
        |injector| {
            let bus = injector
                .try_resolve::<Arc<ConditionBus>>()
                .map(|b| (*b).clone())
                .expect("the composition root registers a ConditionBus");
            let identity = injector
                .try_resolve::<Arc<holon_loro::share_identity::IdentitySlot>>()
                .map(|s| (*s).clone())
                .expect("the Loro module registers the identity slot");
            let credentials = injector
                .try_resolve::<holon_loro::share_credentials::ShareCredentials>()
                .map_err(|e| format!("{e}"));
            (bus, identity, credentials)
        },
    )
    .await
    .expect("the session must boot through the secrets setting");
    ShareBoot {
        engine,
        bus,
        identity,
        credentials,
        _session: session,
    }
}

/// `tree.share_subtree` on `page_id`, as the user dispatches it.
async fn share(
    engine: &holon::api::BackendEngine,
    page_id: &str,
) -> anyhow::Result<holon_api::OpOutcome> {
    let params: holon_api::StorageEntity = [
        (
            "id".into(),
            holon_api::Value::String(format!("block:{page_id}")),
        ),
        ("retention".into(), holon_api::Value::String("none".into())),
    ]
    .into_iter()
    .collect();
    engine
        .execute_operation(
            &holon_api::EntityName::new("tree"),
            "share_subtree",
            params,
            holon_api::OpOrigin::User,
        )
        .await
}

/// A loud deadline on a share case, far below the runner's two-minute cap: a
/// share that waits on a keychain prompt must fail here with its name, not be
/// killed by the runner with no word on what hung.
const SHARE_CASE_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(45);

/// One share case: the boot, what the share returned, and what the device key
/// load said first. Fields drop in order, so the session goes before the
/// runtime its tasks run on, and the vault last.
struct ShareCaseRun {
    boot: ShareBoot,
    outcome: anyhow::Result<holon_api::OpOutcome>,
    device_key: Result<(), String>,
    _rt: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

/// Boot over a fresh vault holding the drawn page, wait for the device key's
/// outcome, and share the page.
fn share_case(page_id: &str, title: &str) -> ShareCaseRun {
    let dir = tempfile::tempdir().expect("tempdir");
    write_share_page(dir.path(), page_id, title);
    let rt = runtime();
    let (boot, device_key, outcome) = rt
        .block_on(async {
            tokio::time::timeout(SHARE_CASE_HANG_GUARD, async {
                let boot = boot_through_the_setting(dir.path(), |_| ()).await;
                // The share refuses while the device key is still loading.
                let device_key = boot
                    .identity
                    .loaded()
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                let outcome = share(&boot.engine, page_id).await;
                (boot, device_key, outcome)
            })
            .await
        })
        .unwrap_or_else(|_| {
            panic!(
                "share_subtree on {page_id} did not return within {SHARE_CASE_HANG_GUARD:?}: a \
                 share must return Ok or a named Err, never wait silently"
            )
        });
    ShareCaseRun {
        boot,
        outcome,
        device_key,
        _rt: rt,
        _dir: dir,
    }
}

fn share_page_strategy() -> impl proptest::strategy::Strategy<Value = (String, String)> {
    use proptest::prelude::*;
    ("[a-z]{3,8}", "[A-Z][a-z]{2,8}").prop_map(|(id, title)| (format!("p1668-{id}"), title))
}

/// Under the in-memory setting a share files both of its secrets in the
/// session's in-memory store: it returns Ok, the machine keychain is asked
/// nothing, and the credentials the wiring bound hold the new share's
/// capability.
///
/// One `#[test]` per setting value because the setting is process-global env
/// and nextest runs each test in its own process; the page and the seed are
/// drawn.
#[test]
fn a_share_under_the_memory_setting_never_asks_the_machine_keychain() {
    use proptest::prelude::*;

    let seed_dir = tempfile::tempdir().expect("tempdir");
    let seed = seed_dir.path().join("fixture-secrets.toml");
    std::fs::write(&seed, format!("TODOIST_API_KEY = \"{FIXTURE_SECRET}\"\n"))
        .expect("write the seed file");

    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 3,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(
            &(share_page_strategy(), any::<bool>()),
            |((page_id, title), seeded)| {
                // SAFETY: one process per test (nextest), and the previous
                // case's runtime is dropped, so no thread reads the
                // environment while it changes.
                unsafe {
                    std::env::set_var(holon_secrets::BACKEND_ENV, "memory");
                    if seeded {
                        std::env::set_var(holon_secrets::BACKEND_SEED_ENV, &seed);
                    } else {
                        std::env::remove_var(holon_secrets::BACKEND_SEED_ENV);
                    }
                }
                let run = share_case(&page_id, &title);
                let outcome = run.outcome.as_ref().map_err(|e| {
                    TestCaseError::fail(format!(
                        "a share under the in-memory setting must succeed (seeded: {seeded}); got \
                         {e:#}; device key: {:?}; machine keychain attempts: {}",
                        run.device_key,
                        holon_secrets::machine_keychain_attempts()
                    ))
                })?;
                prop_assert_eq!(
                    holon_secrets::machine_keychain_attempts(),
                    0,
                    "a session under the in-memory setting asked the machine keychain"
                );
                let response = match &outcome.response {
                    Some(holon_api::Value::String(s)) => s,
                    other => {
                        return Err(TestCaseError::fail(format!(
                            "share_subtree returns its ticket as a JSON string; got {other:?}"
                        )));
                    }
                };
                let response: serde_json::Value =
                    serde_json::from_str(response).expect("the share response is JSON");
                let shared_tree_id = response["shared_tree_id"]
                    .as_str()
                    .expect("the response names the shared tree");
                let ticket = holon_loro::ticket::Ticket::decode(
                    response["ticket"]
                        .as_str()
                        .expect("the response carries a ticket"),
                )
                .expect("the ticket decodes");
                let credentials = run.boot.credentials.as_ref().map_err(|e| {
                    TestCaseError::fail(format!(
                        "the wiring must bind the share credentials from the setting: {e}"
                    ))
                })?;
                let filed = credentials.load_capability(shared_tree_id).map_err(|e| {
                    TestCaseError::fail(format!(
                        "the bound credentials must hold the capability the share filed: {e:#}"
                    ))
                })?;
                prop_assert_eq!(
                    filed.as_bytes(),
                    ticket.capability.as_bytes(),
                    "the filed capability is the one the ticket hands out"
                );
                Ok(())
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Under the platform setting a test process (which never holds the
/// login-keychain grant) gets a named refusal from a share, never an Ok and
/// never a hang: the share's secrets go to the platform store, which refuses
/// before it touches the keychain.
#[test]
fn a_share_under_the_platform_setting_is_refused_by_name_in_a_test_process() {
    use proptest::prelude::*;

    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 2,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(
            &(
                share_page_strategy(),
                prop_oneof![Just(None), Just(Some("platform"))],
            ),
            |((page_id, title), setting)| {
                // SAFETY: as above.
                unsafe {
                    std::env::remove_var(holon_secrets::BACKEND_SEED_ENV);
                    match setting {
                        Some(v) => std::env::set_var(holon_secrets::BACKEND_ENV, v),
                        None => std::env::remove_var(holon_secrets::BACKEND_ENV),
                    }
                }
                let attempts_before = holon_secrets::machine_keychain_attempts();
                let run = share_case(&page_id, &title);
                let err = match &run.outcome {
                    Ok(_) => {
                        return Err(TestCaseError::fail(
                            "a test process holds no keychain grant, so a share under the \
                             platform setting cannot have filed its secrets",
                        ));
                    }
                    Err(e) => format!("{e:#}"),
                };
                prop_assert!(
                    err.contains("grant_login_keychain"),
                    "the refusal must name the grant it lacks; got {} (device key: {:?})",
                    err,
                    run.device_key
                );
                prop_assert!(
                    holon_secrets::machine_keychain_attempts() > attempts_before,
                    "the platform setting must reach the machine-keychain seam (and be refused \
                     there); got {} attempts before and after",
                    attempts_before
                );
                Ok(())
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
}

/// How the user answers the held keychain's access prompt.
#[derive(Clone, Copy, Debug)]
enum PromptAnswer {
    Allow,
    Deny,
}

/// A keychain whose `load` blocks until the test releases it: what an OS
/// keychain does while its access prompt is unanswered. Released, it answers
/// as `answer` says.
struct HeldKeychain {
    answer: PromptAnswer,
    entries: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
    released: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
}

const PROMPT_DENIED: &str = "the user denied the keychain access prompt";

impl HeldKeychain {
    fn new(answer: PromptAnswer) -> Self {
        Self {
            answer,
            entries: Default::default(),
            released: Default::default(),
            wake: Default::default(),
        }
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.wake.notify_all();
    }
}

/// Releases the held keychain when the test unwinds, so a failed assertion
/// ends the test instead of leaving a worker blocked until the runner kills it.
struct ReleaseOnDrop(Arc<HeldKeychain>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl holon_secrets::KeychainStore for HeldKeychain {
    fn reaches_machine_keychain(&self) -> bool {
        false
    }
    fn store(&self, account: &str, secret: &[u8]) -> anyhow::Result<()> {
        self.entries
            .lock()
            .unwrap()
            .insert(account.to_string(), secret.to_vec());
        Ok(())
    }
    fn load(&self, account: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.wake.wait(released).unwrap();
        }
        match self.answer {
            PromptAnswer::Allow => Ok(self.entries.lock().unwrap().get(account).cloned()),
            PromptAnswer::Deny => anyhow::bail!("{PROMPT_DENIED} for account {account:?}"),
        }
    }
    fn delete(&self, account: &str) -> anyhow::Result<()> {
        self.entries.lock().unwrap().remove(account);
        Ok(())
    }
}

const SHARE_WAITING_ON_KEYCHAIN: &str = "share-waiting-on-keychain";

/// A share whose keychain read waits on an unanswered prompt says so, leaves
/// the runtime free for other work, and returns once the prompt is answered:
/// Ok when the user allows it, the keychain's own named error when they deny
/// it. Either way the wait's condition is cleared.
///
/// This case injects its share credentials on purpose: the blocking it needs
/// is the OS keychain's behaviour under an access prompt, which a test process
/// cannot produce through the setting (no grant, and it must never reach the
/// login keychain). The device key still comes from the in-memory setting.
///
/// One worker thread, because a keychain call left on the async worker is only
/// observable as a stall when no second worker hides it.
#[test]
fn a_share_waiting_on_the_keychain_says_so_and_leaves_the_runtime_running() {
    held_share(PromptAnswer::Allow);
}

/// The denied twin of the case above: the clear must not hide the error.
#[test]
fn a_denied_keychain_prompt_clears_the_wait_and_fails_the_share_by_name() {
    held_share(PromptAnswer::Deny);
}

fn held_share(answer: PromptAnswer) {
    // SAFETY: one process per test, set before the session boots.
    unsafe { std::env::set_var(holon_secrets::BACKEND_ENV, "memory") };
    let dir = tempfile::tempdir().expect("tempdir");
    write_share_page(dir.path(), "p1668-held", "Held");
    let held = Arc::new(HeldKeychain::new(answer));

    let session_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("build the session runtime");
    // The test's own waits run here, so a stalled session worker cannot stall
    // the deadlines that report it.
    let watch_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build the watch runtime");
    // Declared after both runtimes so it drops, and releases, before them.
    let _release_on_unwind = ReleaseOnDrop(held.clone());

    let injected = held.clone();
    let boot = session_rt.block_on(boot_through_the_setting(dir.path(), move |injector| {
        let store: Arc<dyn holon_secrets::KeychainStore> = injected;
        let credentials = Arc::new(
            holon_loro::share_credentials::ShareCredentials::with_stores(
                store.clone(),
                holon_loro::owner_identity::OwnerCustody::with_keychain(store, "owner/p1668-held"),
            ),
        );
        injector.override_provider::<holon_loro::share_credentials::ShareCredentials>(
            fluxdi::Provider::root(move |_| credentials.clone()),
        );
    }));
    session_rt
        .block_on(boot.identity.loaded())
        .expect("the in-memory setting gives the session a device key");

    let mut changes = boot.bus.subscribe().changes;
    let engine = boot.engine.clone();
    let shared = session_rt.spawn(async move { share(&engine, "p1668-held").await });

    let disclosed = watch_rt.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                match changes.recv().await {
                    Ok(holon_conditions::ConditionChange::Raised(c))
                        if c.reason.condition_kind() == SHARE_WAITING_ON_KEYCHAIN =>
                    {
                        return true;
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
                }
            }
        })
        .await
        .unwrap_or(false)
    });
    let (pong_tx, pong_rx) = tokio::sync::oneshot::channel();
    // A pong after the deadline finds the receiver gone; that late send is the
    // stall the assertion below reports, so its result is not checked here.
    session_rt.spawn(async move { pong_tx.send(()).unwrap_or(()) });
    let runtime_free = watch_rt
        .block_on(async { tokio::time::timeout(std::time::Duration::from_secs(5), pong_rx).await })
        .is_ok();

    held.release();
    let returned = watch_rt
        .block_on(async { tokio::time::timeout(SHARE_CASE_HANG_GUARD, shared).await })
        .map(|joined| joined.expect("the share task does not panic"));

    assert!(
        disclosed && runtime_free,
        "a share waiting on the keychain must raise `{SHARE_WAITING_ON_KEYCHAIN}` and leave the \
         async runtime free; condition raised: {disclosed}, runtime answered a ping: \
         {runtime_free}"
    );
    let outcome = returned.unwrap_or_else(|_| {
        panic!("the share must return once the keychain answers ({SHARE_CASE_HANG_GUARD:?})")
    });
    match (answer, outcome) {
        (PromptAnswer::Allow, outcome) => {
            outcome.unwrap_or_else(|e| panic!("the allowed share must succeed: {e:#}"));
        }
        (PromptAnswer::Deny, Ok(_)) => {
            panic!("a share whose keychain read was denied cannot have succeeded")
        }
        (PromptAnswer::Deny, Err(e)) => {
            let msg = format!("{e:#}");
            assert!(
                msg.contains(PROMPT_DENIED) && msg.contains("owner/p1668-held"),
                "the denied read must reach the op result as the keychain's own error, naming the \
                 account; got {msg}"
            );
        }
    }
    assert!(
        boot.bus
            .current()
            .iter()
            .all(|c| c.reason.condition_kind() != SHARE_WAITING_ON_KEYCHAIN),
        "the wait is over, so its condition must be cleared"
    );
    drop(boot);
    drop(session_rt);
}

/// Which share secret a call reaches first.
#[derive(Clone, Copy, Debug)]
enum ShareSecret {
    Capability,
    OwnerKey,
}

/// Under the platform setting, every share secret the wiring binds is the
/// platform store: a test process (no grant) is refused at the machine-keychain
/// seam for the capability and for the owner key alike. The device key comes
/// from an injected in-memory store, so the share credentials are the first
/// store that the setting decides.
#[test]
fn share_credentials_follow_the_platform_setting_for_every_secret() {
    use proptest::prelude::*;

    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 4,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(
            &(
                prop_oneof![Just(None), Just(Some("platform"))],
                prop_oneof![Just(ShareSecret::Capability), Just(ShareSecret::OwnerKey)],
            ),
            |(setting, secret)| {
                // SAFETY: one process per test (nextest); the previous case's
                // runtime is dropped before the environment changes.
                unsafe {
                    std::env::remove_var(holon_secrets::BACKEND_SEED_ENV);
                    match setting {
                        Some(v) => std::env::set_var(holon_secrets::BACKEND_ENV, v),
                        None => std::env::remove_var(holon_secrets::BACKEND_ENV),
                    }
                }
                let dir = tempfile::tempdir().expect("tempdir");
                let rt = runtime();
                let device: Arc<dyn holon_secrets::KeychainStore> =
                    Arc::new(holon_secrets::InMemoryKeychainStore::new());
                let boot = rt.block_on(boot_through_the_setting(dir.path(), move |injector| {
                    injector.override_provider::<holon_secrets::DeviceKeychain>(
                        fluxdi::Provider::root(move |_| {
                            Arc::new(holon_secrets::DeviceKeychain(device.clone()))
                        }),
                    );
                }));
                let credentials = boot
                    .credentials
                    .as_ref()
                    .map_err(|e| TestCaseError::fail(format!("no bound credentials: {e}")))?;
                let before = holon_secrets::machine_keychain_attempts();
                let result = match secret {
                    ShareSecret::Capability => credentials.load_capability("p1668-v").map(|_| ()),
                    ShareSecret::OwnerKey => {
                        credentials.owner_key(&ConditionBus::new()).map(|_| ())
                    }
                };
                let err = match result {
                    Ok(()) => {
                        return Err(TestCaseError::fail(format!(
                            "{secret:?} under setting {setting:?} succeeded in a test process: \
                             the store is not the platform store"
                        )));
                    }
                    Err(e) => format!("{e:#}"),
                };
                prop_assert!(
                    err.contains("grant_login_keychain"),
                    "{:?} under setting {:?}: the platform store refuses by the grant; got {}",
                    secret,
                    setting,
                    err
                );
                prop_assert!(
                    holon_secrets::machine_keychain_attempts() > before,
                    "{:?}: the call must reach the machine-keychain seam",
                    secret
                );
                drop(boot);
                drop(rt);
                Ok(())
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
}
