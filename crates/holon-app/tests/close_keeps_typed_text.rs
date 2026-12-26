//! Text that a person typed is in the store after the quit, or in a file
//! beside the database.
//!
//! @pbt covers close-keeps-typed-text — for each answer of the store to typed
//! text (accepts, refuses, answers late, never answers, breaks for good and
//! forgets what it accepted but did not save), over two sessions on one
//! directory: no letter is lost, the quit ends in time, a
//! file that cannot be written is an error with the text in it, and text for a
//! broken store is in the file before the quit

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use fluxdi::Provider;
use futures::FutureExt;
use futures::future::BoxFuture;
use holon_api::BEFORE_TEXT_PARAM;
use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::OpOutcome;
use holon_api::OperationDescriptor;
use holon_api::OperationEngine;
use holon_api::SourceKeystroke;
use holon_api::StorageEntity;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::admission::OpRequest;
use holon_api::admission::Ticket;
use holon_core::storage::BlockQuerySource;
use holon_core::storage::BlockSnapshot;
use holon_core::storage::FocusRoot;
use holon_frontend::FrontendSession;
use holon_frontend::SessionParts;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_frontend::platform::BootDisclosure;
use holon_frontend::platform::BootStep;
use holon_frontend::platform::PlatformCapabilities;
use holon_frontend::reactive::BuilderServicesSlot;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::reactive::RenderInterpreterInjectorExt;
use holon_frontend::reactive::make_interpret_fn;
use holon_frontend::typed_writes::UnsavedText;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

pub const UNSAVED_FILE: &str = "holon.unsaved-text.jsonl";
/// The person feels the quit; the store of this test has nothing to save.
const QUIT_WITHIN: Duration = Duration::from_secs(6);
const BLOCKS: [&str; 2] = ["block:a", "block:b"];

#[derive(Debug, Clone, Copy)]
enum Answer {
    Accept {
        after_ms: u64,
    },
    Refuse {
        after_ms: u64,
    },
    Never,
    /// The store takes no text from now on: an error, or a panic.
    Break {
        after_ms: u64,
        panics: bool,
    },
}

#[derive(Debug, Clone, Copy)]
struct Key {
    block: usize,
    then_wait_ms: u64,
}

#[derive(Debug, Clone)]
struct Session {
    keys: Vec<Key>,
    /// One for each write, then `rest` for all others.
    answers: Vec<Answer>,
    rest: Answer,
    /// The place of the file is taken, so it cannot be written.
    file_blocked: bool,
    /// The time from the answer of the store to its save.
    saves_after_ms: u64,
    /// The store breaks after the last key, and no key tells it.
    breaks_before_quit: bool,
}

fn session() -> impl Strategy<Value = Session> {
    let answer = || {
        prop_oneof![
            4 => (0..9_000u64).prop_map(|after_ms| Answer::Accept { after_ms }),
            3 => (0..3_000u64).prop_map(|after_ms| Answer::Refuse { after_ms }),
            1 => Just(Answer::Never),
            1 => (0..3_000u64, any::<bool>())
                .prop_map(|(after_ms, panics)| Answer::Break { after_ms, panics }),
        ]
    };
    let key =
        (0..BLOCKS.len(), prop_oneof![Just(0), 0..2_000u64]).prop_map(|(block, then_wait_ms)| {
            Key {
                block,
                then_wait_ms,
            }
        });
    (
        prop::collection::vec(key, 0..8),
        prop::collection::vec(answer(), 0..6),
        answer(),
        prop::bool::weighted(0.2),
        prop_oneof![Just(0), 0..60_000u64],
        prop::bool::weighted(0.3),
    )
        .prop_map(
            |(keys, answers, rest, file_blocked, saves_after_ms, breaks_before_quit)| Session {
                keys,
                answers,
                rest,
                file_blocked,
                saves_after_ms,
                breaks_before_quit,
            },
        )
}

fn fixed_sessions() -> Vec<[Session; 2]> {
    let of = |answers: &[Answer], rest, file_blocked| Session {
        keys: vec![
            Key {
                block: 0,
                then_wait_ms: 100,
            },
            Key {
                block: 1,
                then_wait_ms: 0,
            },
            Key {
                block: 0,
                then_wait_ms: 0,
            },
        ],
        answers: answers.to_vec(),
        rest,
        file_blocked,
        saves_after_ms: 0,
        breaks_before_quit: false,
    };
    let unsaved = |session: Session, breaks_before_quit| Session {
        // Each key has its answer before the next one, and before the break.
        keys: session
            .keys
            .iter()
            .map(|key| Key {
                then_wait_ms: 100,
                ..*key
            })
            .collect(),
        saves_after_ms: 60_000,
        breaks_before_quit,
        ..session
    };
    let now = Answer::Accept { after_ms: 0 };
    let on_the_way = Answer::Accept { after_ms: 1_000 };
    let late = Answer::Accept { after_ms: 20_000 };
    let refuse = Answer::Refuse { after_ms: 10 };
    let break_now = Answer::Break {
        after_ms: 0,
        panics: false,
    };
    let panic_now = Answer::Break {
        after_ms: 0,
        panics: true,
    };
    let break_late = Answer::Break {
        after_ms: 1_000,
        panics: false,
    };
    vec![
        [of(&[], now, false), of(&[], on_the_way, false)],
        [of(&[], refuse, false), of(&[], refuse, false)],
        [of(&[], Answer::Never, false), of(&[], refuse, false)],
        [of(&[], late, false), of(&[], now, false)],
        [of(&[refuse, refuse], now, false), of(&[], now, false)],
        [of(&[], refuse, true), of(&[], Answer::Never, true)],
        [of(&[], refuse, false), of(&[], refuse, true)],
        [of(&[break_now], now, false), of(&[panic_now], now, false)],
        [of(&[now, break_now], now, false), of(&[], now, false)],
        [
            of(&[refuse, refuse, panic_now], now, true),
            of(&[], now, false),
        ],
        [of(&[], break_late, true), of(&[], now, false)],
        [
            unsaved(of(&[], now, false), true),
            unsaved(of(&[], now, true), true),
        ],
        [
            unsaved(of(&[now, now, break_now], now, false), false),
            unsaved(of(&[now, now, panic_now], now, true), false),
        ],
    ]
}

/// Answers typed text as the script says.
struct Store {
    stored: Arc<Mutex<BTreeMap<String, String>>>,
    /// Each accepted letter of this session, with its time and block.
    accepted: Arc<Mutex<Vec<(tokio::time::Instant, String, char)>>>,
    saves_after: Duration,
    answers: Mutex<VecDeque<Answer>>,
    rest: Answer,
    broken: Arc<AtomicBool>,
    /// Each text that met the broken store.
    met_broken: Arc<Mutex<Vec<(String, String)>>>,
}

/// The store breaks: what it accepted and did not save is gone.
fn break_store(
    broken: &AtomicBool,
    stored: &Mutex<BTreeMap<String, String>>,
    accepted: &Mutex<Vec<(tokio::time::Instant, String, char)>>,
    saves_after: Duration,
) {
    if broken.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut stored = stored.lock().unwrap();
    for (at, block, letter) in accepted.lock().unwrap().iter() {
        if at.elapsed() < saves_after {
            let text = stored.get_mut(block).expect("the store accepted a letter");
            text.retain(|c| c != *letter);
        }
    }
}

#[async_trait::async_trait]
impl OperationEngine for Store {
    fn execute_operation(
        &self,
        _entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
        _origin: OpOrigin,
    ) -> BoxFuture<'static, anyhow::Result<OpOutcome>> {
        assert_eq!(op_name, "set_field");
        let text = |key: &str| {
            params
                .get(key)
                .and_then(|v| v.as_string())
                .expect("a typed write has its texts")
                .to_string()
        };
        let (block, before, value) = (text("id"), text(BEFORE_TEXT_PARAM), text("value"));
        let stored = Arc::clone(&self.stored);
        let answer = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(self.rest);
        let broken = Arc::clone(&self.broken);
        let met_broken = Arc::clone(&self.met_broken);
        let accepted = Arc::clone(&self.accepted);
        let saves_after = self.saves_after;
        async move {
            let after_ms = match answer {
                Answer::Accept { after_ms }
                | Answer::Refuse { after_ms }
                | Answer::Break { after_ms, .. } => after_ms,
                Answer::Never => std::future::pending().await,
            };
            tokio::time::sleep(Duration::from_millis(after_ms)).await;
            if matches!(answer, Answer::Break { .. }) {
                break_store(&broken, &stored, &accepted, saves_after);
            }
            if broken.load(Ordering::SeqCst) {
                met_broken.lock().unwrap().push((block, value));
                if matches!(answer, Answer::Break { panics: true, .. }) {
                    panic!("forced: the store is broken");
                }
                return Err(anyhow::anyhow!("the store is broken"));
            }
            match answer {
                Answer::Accept { .. } => {
                    let mut stored = stored.lock().unwrap();
                    let typed = value.chars().filter(|c| !before.contains(*c));
                    let mut accepted = accepted.lock().unwrap();
                    let now = tokio::time::Instant::now();
                    accepted.extend(typed.clone().map(|c| (now, block.clone(), c)));
                    stored.entry(block).or_default().extend(typed);
                    Ok(OpOutcome::proven(None))
                }
                Answer::Refuse { .. } => Err(anyhow::anyhow!("the store refuses")),
                Answer::Never | Answer::Break { .. } => unreachable!("answered above"),
            }
        }
        .boxed()
    }

    fn admit(&self, _: OpRequest) -> anyhow::Result<Ticket> {
        unreachable!("typed text goes through execute_operation")
    }
    fn run(&self, _: Ticket) -> BoxFuture<'static, anyhow::Result<OpOutcome>> {
        unreachable!("typed text goes through execute_operation")
    }
    fn commit_keystroke(
        &self,
        _: SourceKeystroke,
    ) -> BoxFuture<'static, anyhow::Result<OpOutcome>> {
        unreachable!("this test types content")
    }
    async fn available_operations(&self, _: &str) -> Vec<OperationDescriptor> {
        Vec::new()
    }
    async fn has_operation(&self, _: &str, _: &str) -> bool {
        false
    }
    async fn undo(&self) -> anyhow::Result<UndoOutcome> {
        unreachable!("this test does not undo")
    }
    async fn redo(&self) -> anyhow::Result<UndoOutcome> {
        unreachable!("this test does not undo")
    }
    async fn can_undo(&self) -> bool {
        false
    }
    async fn can_redo(&self) -> bool {
        false
    }
}

/// The parts of a session that the quit looks at, over `store`.
fn session_over(dir: &Path, store: Store) -> (fluxdi::Injector, Arc<FrontendSession>) {
    let injector = fluxdi::Injector::root();
    holon_app::vault_lock::SessionVault::Absent.register(&injector);
    let shutdown = Arc::new(holon_api::lifecycle::SessionShutdown::new());
    let source = Arc::new(holon_core::storage::from_sync(|| {
        Ok(BlockSnapshot::from_ordered(
            Vec::new(),
            Vec::<FocusRoot>::new(),
        ))
    })) as Arc<dyn BlockQuerySource>;
    let config = HolonConfig {
        db_path: Some(dir.join("holon.db")),
        ..Default::default()
    };
    let disclosure = BootDisclosure::new(PlatformCapabilities::current());
    disclosure.performed(BootStep::ThemeAndPreferences);
    disclosure.performed(BootStep::PublishErrorTracker);
    let broken = Arc::clone(&store.broken);
    let mut parts = SessionParts::with_capabilities(
        None,
        Arc::clone(&source),
        Some(Arc::new(store)),
        Arc::new(holon_loro_wiring::loro_ui_watcher::LoroUiWatcher::new(
            Arc::clone(&source),
        )),
        holon_loro_wiring::loro_ui_watcher::build_turso_free_profile_resolver(
            source,
            holon_profiles::create_default_registry().expect("the default types"),
            &shutdown,
            Arc::new(holon_conditions::ConditionBus::new()),
        ),
        holon_api::link_parser::LinkTargetClassifier::default(),
        disclosure.finish(),
    );
    parts.holon_config = config.clone();
    parts.config_dir = dir.to_path_buf();
    parts.store_broken =
        Arc::new(move || std::future::ready(broken.load(Ordering::SeqCst)).boxed());
    let session = Arc::new(FrontendSession::from_parts(parts));
    injector.provide::<holon_api::lifecycle::SessionShutdown>(Provider::root(move |_| {
        Arc::clone(&shutdown)
    }));
    injector.provide::<holon::di::StorageSelector>(Provider::root(|_| {
        Arc::new(holon::di::StorageSelector::LoroMemory)
    }));
    let config = Arc::new(config);
    injector.provide::<HolonConfig>(Provider::root(move |_| Arc::clone(&config)));
    let config_dir = Arc::new(holon_app::ConfigDir(dir.to_path_buf()));
    injector.provide::<holon_app::ConfigDir>(Provider::root(move |_| Arc::clone(&config_dir)));
    let provided = Arc::clone(&session);
    injector.provide::<FrontendSession>(Provider::root(move |_| Arc::clone(&provided)));
    (injector, session)
}

pub fn type_text(
    session: &FrontendSession,
    block: &str,
    before: &str,
    value: &str,
) -> BoxFuture<'static, anyhow::Result<OpOutcome>> {
    let param = |key: &str, value: &str| (key.to_string(), Value::String(value.to_string()));
    session.execute_operation(
        &EntityName::new("block"),
        "set_field",
        HashMap::from([
            param("id", block),
            param("field", "content"),
            param(BEFORE_TEXT_PARAM, before),
            param("value", value),
        ]),
    )
}

pub fn unsaved_texts(file: &Path) -> Vec<UnsavedText> {
    if !file.exists() {
        return Vec::new();
    }
    std::fs::read_to_string(file)
        .expect("read the unsaved texts")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("each line is one unsaved text"))
        .collect()
}

async fn check(sessions: [Session; 2]) {
    let dir = tempfile::tempdir().expect("a state dir");
    let file = dir.path().join(UNSAVED_FILE);
    let aside = dir.path().join("aside");
    let stored: Arc<Mutex<BTreeMap<String, String>>> = Arc::default();
    let mut letters = (0x4E00..).map(|c| char::from_u32(c).expect("a letter"));

    for script in sessions {
        let earlier = unsaved_texts(&file);
        let all_in_time =
            !script.breaks_before_quit
                && script.answers.iter().chain([&script.rest]).all(
                    |answer| matches!(answer, Answer::Accept { after_ms } if *after_ms <= 1_000),
                );
        let broken: Arc<AtomicBool> = Arc::default();
        let accepted: Arc<Mutex<Vec<_>>> = Arc::default();
        let saves_after = Duration::from_millis(script.saves_after_ms);
        let met_broken: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let (injector, session) = session_over(
            dir.path(),
            Store {
                stored: Arc::clone(&stored),
                accepted: Arc::clone(&accepted),
                saves_after,
                answers: Mutex::new(script.answers.into()),
                rest: script.rest,
                broken: Arc::clone(&broken),
                met_broken: Arc::clone(&met_broken),
            },
        );
        let mut on_screen = stored.lock().unwrap().clone();
        let mut typed: Vec<(String, char)> = Vec::new();
        let mut keys = tokio::task::JoinSet::new();
        for key in script.keys {
            let block = BLOCKS[key.block].to_string();
            let letter = letters.next().expect("enough letters");
            let text = on_screen.entry(block.clone()).or_default();
            let before = text.clone();
            text.push(letter);
            keys.spawn(type_text(&session, &block, &before, text));
            typed.push((block, letter));
            tokio::time::sleep(Duration::from_millis(key.then_wait_ms)).await;
        }

        if script.breaks_before_quit {
            break_store(&broken, &stored, &accepted, saves_after);
        }

        let at_once = unsaved_texts(&file);
        for (block, text) in met_broken.lock().unwrap().iter() {
            assert!(
                at_once[earlier.len()..]
                    .iter()
                    .any(|kept| kept.block == *block && kept.value == *text),
                "the broken store did not take {text} of {block}, and before the quit the file \
                 has only {at_once:?}"
            );
        }

        let had_file = file.exists();
        if script.file_blocked {
            if had_file {
                std::fs::rename(&file, &aside).expect("move the file aside");
            }
            std::fs::create_dir(&file).expect("take the place of the file");
        }
        let quit = tokio::time::Instant::now();
        let closed = holon_app::shutdown_session(&injector).await;
        assert!(
            quit.elapsed() <= QUIT_WITHIN,
            "the quit took {:?}",
            quit.elapsed()
        );
        // The end of the process: no late answer reaches the next session.
        keys.shutdown().await;
        let in_store = stored.lock().unwrap().clone();
        if script.file_blocked {
            std::fs::remove_dir(&file).expect("nothing is in the place of the file");
            if had_file {
                std::fs::rename(&aside, &file).expect("move the file back");
            }
        }

        let kept = unsaved_texts(&file);
        assert_eq!(
            kept.get(..earlier.len()),
            Some(&earlier[..]),
            "the texts of an earlier quit stay"
        );
        let last_kept = |block: &str| {
            kept[earlier.len()..]
                .iter()
                .rev()
                .find(|text| text.block == block)
                .map(|text| &text.value)
        };
        let missing: Vec<&(String, char)> = typed
            .iter()
            .filter(|(block, letter)| {
                !in_store
                    .get(block)
                    .is_some_and(|text| text.contains(*letter))
            })
            .collect();
        // Text for a broken store can be in the file since before the block.
        let nowhere: Vec<&&(String, char)> = missing
            .iter()
            .filter(|(block, _)| last_kept(block) != Some(&on_screen[block]))
            .collect();
        if script.file_blocked && !nowhere.is_empty() {
            let error = format!("{:#}", closed.expect_err("text is lost without an error"));
            for (block, _) in nowhere {
                assert!(
                    error.contains(&on_screen[block]) && error.contains(UNSAVED_FILE),
                    "the error does not have the text of {block}: {error}"
                );
            }
            continue;
        }
        if !script.file_blocked {
            closed.expect("the quit keeps the text, so it succeeds");
        }
        for (block, letter) in missing {
            assert_eq!(
                last_kept(block),
                Some(&on_screen[block]),
                "{letter} of {block} is not in the store, and the whole text is not in the file"
            );
        }
        assert!(
            !all_in_time || kept.len() == earlier.len(),
            "the store took all text, so nothing is unsaved: {kept:?}"
        );
    }
}

#[test]
fn a_quit_loses_no_typed_text() {
    let run = |sessions| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("a runtime")
            .block_on(check(sessions))
    };
    fixed_sessions().into_iter().for_each(run);
    TestRunner::new(Config::with_cases(64))
        .run(&[session(), session()], |sessions| {
            run(sessions);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
}

const VAULT_ORG: &str = "\
* Close page
:PROPERTIES:
:ID: close-page
:END:
** Before
:PROPERTIES:
:ID: close-child
:END:
";

async fn boot(vault: &Path, state: &Path) -> (fluxdi::Injector, Arc<FrontendSession>) {
    let (session, _engine, injector) = crate::isolated_boot::new_from_config_with_di(
        HolonConfig {
            db_path: Some(state.join("holon.db")),
            vault: VaultConfig {
                root: Some(vault.to_path_buf()),
            },
            ..Default::default()
        },
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            Arc::new(holon_api::SystemClock),
        ),
        state.to_path_buf(),
        HashSet::new(),
        Arc::new(holon_conditions::ConditionBus::new()),
        |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            // The `ReactiveEngine` needs the interpreter that a frontend
            // installs.
            let slot = injector.resolve::<BuilderServicesSlot>();
            injector.set_render_interpreter(make_interpret_fn(slot.0.clone()));
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the session boots");
    (injector, session)
}

/// What a frontend shows as failed when it starts to show failures.
fn first_failures(injector: &fluxdi::Injector) -> Vec<String> {
    let shown: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&shown);
    injector
        .resolve::<ReactiveEngine>()
        .set_op_failure_sink(Arc::new(move |text| sink.lock().unwrap().push(text)));
    let shown = shown.lock().unwrap().clone();
    shown
}

/// Not a PBT: the property above draws the answers of the store; this shows
/// that the shipped wiring gives the quit its session and its folder, that text
/// on the way and text that waits behind it still reach the page file, and that
/// the next start names the file.
#[tokio::test(flavor = "multi_thread")]
async fn the_shipped_app_keeps_text_typed_just_before_the_quit() {
    let vault = tempfile::tempdir().expect("a vault dir");
    let state = tempfile::tempdir().expect("a state dir");
    let page: PathBuf = vault.path().join("page.org");
    let file = state.path().join(UNSAVED_FILE);
    std::fs::write(&page, VAULT_ORG).expect("write the page");

    let (injector, session) = boot(vault.path(), state.path()).await;
    assert_eq!(first_failures(&injector), Vec::<String>::new());
    let letters = ["Before", "Before t", "Before the q", "Before the quit"];
    let typed: Vec<_> = letters
        .windows(2)
        .map(|pair| type_text(&session, "block:close-child", pair[0], pair[1]))
        .collect();
    assert_eq!(
        session.held_back_writes(),
        2,
        "the first letters are on the way, the later ones wait at the quit"
    );
    let refused = type_text(&session, "block:never-made", "", "No place for this");
    holon_app::shutdown_session(&injector)
        .await
        .expect("the quit succeeds");
    drop((typed, refused, session, injector));

    let on_disk = std::fs::read_to_string(&page).expect("read the page");
    assert!(on_disk.contains("** Before the quit"), "{on_disk}");
    let kept = unsaved_texts(&file);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].value, "No place for this");

    let (injector, _session) = boot(vault.path(), state.path()).await;
    let shown = first_failures(&injector);
    assert!(
        shown.len() == 1 && shown[0].contains(&file.display().to_string()),
        "the start does not name the file: {shown:?}"
    );
    holon_app::shutdown_session(&injector)
        .await
        .expect("the second quit succeeds");
    assert_eq!(
        unsaved_texts(&file),
        kept,
        "a start and a quit keep the file"
    );
}
