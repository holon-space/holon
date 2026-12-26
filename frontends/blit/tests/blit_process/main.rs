//! `holon-blit` as a process: the keyboard protocol note, keys before the
//! first frame, the stop signals, a dead terminal, stderr and the embedded
//! MCP server. Each run boots its own instance on a temp vault.
//!
//! Example tests, except one property: each case is one boot of the binary
//! on a pseudo-terminal, and the input space is the fixed set of signals and
//! terminal replies listed here. The typed keys are the one input space that
//! is drawn.

mod sort_notice;
mod terminal;

use std::cell::Cell;
use std::time::Duration;
use std::time::Instant;

use holon_blit::kitty_keys::NOTE;
use proptest::prelude::*;
use terminal::ALT_I;
use terminal::BOOTED;
use terminal::BOOTING;
use terminal::Blit;
use terminal::CANCEL;
use terminal::CONFIRMS;
use terminal::CTRL_Q;
use terminal::CTRL_T;
use terminal::DOES_NOT_CONFIRM;
use terminal::Launcher;
use terminal::PROTOCOL_QUERY;
use terminal::SHUT_DOWN;
use terminal::TERMINAL_RESTORED;
use terminal::typed_bytes;

fn assert_shut_down(blit: &Blit, status: std::process::ExitStatus, cause: &str) {
    let log = blit.log_text();
    assert!(
        status.success() && log.contains(SHUT_DOWN),
        "{cause} must end holon-blit through the session shutdown with status 0, got {status}; \
         log:\n{log}"
    );
    assert!(
        blit.terminal_text().contains(TERMINAL_RESTORED),
        "{cause} must give the terminal back (leave the alternate screen); log:\n{log}"
    );
}

#[test]
fn a_terminal_without_the_keyboard_protocol_shows_the_note() {
    let mut blit = Blit::spawn(Launcher::Exec, &[]);
    blit.wait_for_terminal(PROTOCOL_QUERY);
    blit.type_keys(DOES_NOT_CONFIRM);
    blit.wait_for_terminal(NOTE);
    blit.signal("TERM");
    let status = blit.wait_for_exit("SIGTERM");
    assert_shut_down(&blit, status, "SIGTERM");
}

/// The key arrives in the same write as the reply, so it is queued before the
/// session draws its first frame.
#[test]
fn a_confirming_terminal_shows_no_note_and_a_key_before_the_first_frame_applies() {
    let mut blit = Blit::spawn(Launcher::Exec, &[]);
    blit.wait_for_terminal(PROTOCOL_QUERY);
    blit.type_keys(&[CONFIRMS, CTRL_Q].concat());
    let status = blit.wait_for_exit("Ctrl+Q typed before the first frame");
    assert_shut_down(&blit, status, "Ctrl+Q before the first frame");
    let screen = blit.terminal_text();
    assert!(
        !screen.contains(NOTE),
        "a terminal that confirms the protocol must not show the note"
    );
}

fn a_signal_quits_through_the_session_shutdown(name: &str, after: &str) {
    let mut blit = Blit::spawn(Launcher::Exec, &[]);
    blit.wait_for_log(after);
    blit.signal(name);
    let status = blit.wait_for_exit(&format!("SIG{name}"));
    let log = blit.log_text();
    assert!(
        status.success() && log.contains(SHUT_DOWN),
        "SIG{name} after `{after}` must end holon-blit through the session shutdown with status \
         0, got {status}; log:\n{log}"
    );
}

#[test]
fn sigint_ends_holon_blit_through_the_session_shutdown() {
    a_signal_quits_through_the_session_shutdown("INT", BOOTED);
}

#[test]
fn sighup_ends_holon_blit_through_the_session_shutdown() {
    a_signal_quits_through_the_session_shutdown("HUP", BOOTED);
}

#[test]
fn sigterm_during_boot_ends_holon_blit_through_the_session_shutdown() {
    a_signal_quits_through_the_session_shutdown("TERM", BOOTING);
}

#[test]
fn a_dead_terminal_ends_holon_blit_through_the_session_shutdown() {
    let mut blit = Blit::spawn(Launcher::HupIgnoringShell, &[]);
    blit.wait_for_log(BOOTED);
    let pid = blit.blit_pid();
    blit.kill_terminal();

    let deadline = Instant::now() + Duration::from_secs(60);
    while terminal::is_alive(&pid) {
        if Instant::now() >= deadline {
            std::process::Command::new("kill")
                .arg("-KILL")
                .arg(&pid)
                .status()
                .expect("kill the orphaned holon-blit");
            panic!(
                "holon-blit still ran 60 s after its terminal died, holding the vault; log:\n{}",
                blit.log_text()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let log = blit.log_text();
    assert!(
        log.contains(SHUT_DOWN),
        "a dead terminal must end holon-blit through the session shutdown; log:\n{log}"
    );
}

/// Alt+i (indent) reports on stderr under `HOLON_DEBUG_CHORD`.
#[test]
fn mcp_serves_and_a_stderr_write_while_drawing_lands_in_the_log() {
    let mut blit = Blit::spawn(Launcher::Exec, &[("HOLON_DEBUG_CHORD", "1")]);
    blit.wait_for_terminal(PROTOCOL_QUERY);
    blit.type_keys(CONFIRMS);
    blit.wait_for_log(BOOTED);

    let tools = blit.mcp_call("tools/list", "{}");
    assert!(
        tools.contains(r#""result""#) && tools.contains("execute_operation"),
        "the embedded MCP server must list its tools: {tools}"
    );

    blit.type_keys(ALT_I);
    let written = "[chord] indent:";
    blit.wait_for_log(written);
    blit.signal("TERM");
    let status = blit.wait_for_exit("SIGTERM");
    assert!(
        !blit.terminal_text().contains(written),
        "a stderr write while holon-blit draws must not reach the terminal"
    );
    assert_shut_down(&blit, status, "SIGTERM");
}

/// A space typed while holon-blit boots is queued on the terminal before the
/// keyboard protocol query; it must reach the app as its first key.
#[test]
fn a_key_typed_during_boot_reaches_the_first_frame() {
    let mut blit = Blit::spawn(Launcher::Exec, &[("HOLON_DEBUG_KEYS", "1")]);
    blit.type_keys(b" ");
    blit.wait_for_terminal(PROTOCOL_QUERY);
    blit.type_keys(CONFIRMS);
    blit.wait_for_terminal("^q Exit");
    blit.type_keys(CTRL_Q);
    let status = blit.wait_for_exit("Ctrl+Q after a key typed during boot");
    assert_shut_down(&blit, status, "Ctrl+Q");
    let keys = blit.handled_keys();
    assert!(
        keys.first().is_some_and(|key| key.contains("Char(' ')")),
        "the space typed during boot never reached the app; handled keys: {keys:?}"
    );
}

/// When the test types the keys.
#[derive(Debug, Clone, Copy)]
enum Typed {
    /// While holon-blit boots, before the keyboard protocol query. Keys typed
    /// before holon-blit starts belong to the shell, so the test types them
    /// once the boot has logged its start.
    BeforeTheQuery,
    /// While the keyboard protocol probe waits for its reply.
    WhileTheProbeWaits,
    AfterTheFirstFrame,
}

/// Types `keys` at `when`, then quits; the keys the app handled, in order.
fn handled_keys(keys: &[u8], when: Typed) -> Vec<String> {
    let mut blit = Blit::spawn(Launcher::Exec, &[("HOLON_DEBUG_KEYS", "1")]);
    let reply = match when {
        Typed::BeforeTheQuery => {
            blit.wait_for_log(BOOTING);
            blit.type_keys(keys);
            CONFIRMS.to_vec()
        }
        Typed::WhileTheProbeWaits => [keys, CONFIRMS].concat(),
        Typed::AfterTheFirstFrame => CONFIRMS.to_vec(),
    };
    blit.wait_for_terminal(PROTOCOL_QUERY);
    blit.type_keys(&reply);
    blit.wait_for_terminal("^q Exit");
    match when {
        Typed::AfterTheFirstFrame => blit.type_keys(&[keys, CANCEL, CTRL_Q].concat()),
        _ => blit.type_keys(&[CANCEL, CTRL_Q].concat()),
    }
    let status = blit.wait_for_exit(&format!("Ctrl+Q after keys typed {when:?}"));
    assert_shut_down(&blit, status, "Ctrl+Q after the typed keys");
    blit.handled_keys()
}

/// The session's parser is the one decoder: keys typed while holon-blit
/// boots are handled as the same keys typed after the first frame.
fn boot_keys_are_the_session_keys(keys: &[u8], during_boot: Typed) {
    let (after_first_frame, during) = std::thread::scope(|scope| {
        let after = scope.spawn(|| handled_keys(keys, Typed::AfterTheFirstFrame));
        let during = handled_keys(keys, during_boot);
        (
            after.join().expect("the run typed after the first frame"),
            during,
        )
    });
    assert_eq!(
        during, after_first_frame,
        "{keys:?} typed {during_boot:?} were handled differently than after the first frame"
    );
}

/// The bytes the terminal turns into signals during the boot (Ctrl+C, Ctrl+\\,
/// Ctrl+Z); after the first frame they are keys. The aborted-boot property
/// types Ctrl+C during the boot.
const SIGNAL_BYTES: &[u8] = &[0x03, 0x1c, 0x1a];

#[test]
fn fixed_keys_typed_before_the_query_are_handled_as_after_the_first_frame() {
    for keys in [
        b"a\r".as_slice(),
        b"ab\x7f",
        b" \x1b[Z",
        b" \x1b[1;5B",
        b" \x1b[1;2A",
        // Ctrl+S: as flow control it would stop the terminal's output.
        b"\x13",
    ] {
        boot_keys_are_the_session_keys(keys, Typed::BeforeTheQuery);
    }
}

#[test]
fn fixed_keys_typed_while_the_probe_waits_are_handled_as_after_the_first_frame() {
    for keys in [
        b" \x1b[Z".as_slice(),
        b" \x1b[1;5B",
        b" \x1b[1;2A",
        b"\x11\x1bi",
    ] {
        boot_keys_are_the_session_keys(keys, Typed::WhileTheProbeWaits);
    }
}

fn drawn_boot_keys_are_the_session_keys(during_boot: Typed) {
    let cases_with_typed_keys = Cell::new(0);
    proptest!(
        ProptestConfig {
            cases: 6,
            failure_persistence: None,
            ..ProptestConfig::default()
        },
        |(keys in typed_bytes())| {
            let keys: Vec<u8> = match during_boot {
                Typed::BeforeTheQuery => {
                    keys.into_iter().filter(|b| !SIGNAL_BYTES.contains(b)).collect()
                }
                _ => keys,
            };
            boot_keys_are_the_session_keys(&keys, during_boot);
            if !keys.is_empty() {
                cases_with_typed_keys.set(cases_with_typed_keys.get() + 1);
            }
        }
    );
    assert!(
        cases_with_typed_keys.get() > 0,
        "no drawn case typed a key {during_boot:?}"
    );
}

#[test]
fn drawn_keys_typed_before_the_query_are_handled_as_after_the_first_frame() {
    // Six drawn cases can hold no Enter, the one key that ICRNL changes.
    boot_keys_are_the_session_keys(b"a\r", Typed::BeforeTheQuery);
    drawn_boot_keys_are_the_session_keys(Typed::BeforeTheQuery);
}

#[test]
fn drawn_keys_typed_while_the_probe_waits_are_handled_as_after_the_first_frame() {
    drawn_boot_keys_are_the_session_keys(Typed::WhileTheProbeWaits);
}

/// How a run of holon-blit ends.
#[derive(Debug, Clone, Copy)]
enum Ending {
    /// Ctrl+Q after the first frame.
    Quit,
    /// An unknown flag fails the boot.
    BootError,
    Panic,
    Signal(&'static str),
    /// Ctrl+C typed during the boot.
    TypedCtrlC,
}

const ENDINGS: [Ending; 7] = [
    Ending::Quit,
    Ending::BootError,
    Ending::Panic,
    Ending::Signal("INT"),
    Ending::Signal("TERM"),
    Ending::Signal("HUP"),
    Ending::TypedCtrlC,
];

/// Boots holon-blit, types `keys` during the boot, ends it by `ending`; the
/// terminal mode afterwards must be the mode before the start.
fn the_terminal_gets_its_mode_back(ending: Ending, keys: &[u8]) {
    let (envs, args): (&[(&str, &str)], &[&str]) = match ending {
        Ending::BootError => (&[], &["--no-such-flag"]),
        Ending::Panic => (&[("HOLON_BLIT_PANIC_DURING_BOOT", "1")], &[]),
        _ => (&[], &[]),
    };
    let mut blit = Blit::spawn_with_args(Launcher::ModeRecordingShell, envs, args);
    match ending {
        Ending::Quit => {
            blit.wait_for_log(BOOTING);
            blit.type_keys(keys);
            blit.wait_for_terminal(PROTOCOL_QUERY);
            blit.type_keys(CONFIRMS);
            blit.wait_for_terminal("^q Exit");
            blit.type_keys(&[CANCEL, CTRL_Q].concat());
        }
        Ending::BootError | Ending::Panic => {}
        Ending::Signal(name) => {
            blit.wait_for_log(BOOTING);
            blit.type_keys(keys);
            blit.signal(name);
        }
        Ending::TypedCtrlC => {
            blit.wait_for_log(BOOTING);
            blit.type_keys(&[keys, b"\x03"].concat());
        }
    }
    blit.wait_for_exit(&format!("{ending:?}"));
    let (before, after) = blit.terminal_modes();
    assert_eq!(
        after,
        before,
        "holon-blit ended by {ending:?} left the terminal in another mode; log:\n{}",
        blit.log_text()
    );
}

#[test]
fn every_ending_gives_the_terminal_its_mode_back() {
    for ending in ENDINGS {
        the_terminal_gets_its_mode_back(ending, b"");
    }
    proptest!(
        ProptestConfig {
            cases: 4,
            failure_persistence: None,
            ..ProptestConfig::default()
        },
        |(ending in prop::sample::select(ENDINGS.to_vec()), keys in typed_bytes())| {
            let keys: Vec<u8> = keys.into_iter().filter(|b| !SIGNAL_BYTES.contains(b)).collect();
            the_terminal_gets_its_mode_back(ending, &keys)
        }
    );
}

/// A test whose holon-blit does not exit ends at the hang guard; it leaves no
/// holon-blit behind. A stopped holon-blit stands for a hung one: it does not
/// end on its own when its terminal goes.
#[test]
fn a_hung_run_leaves_no_holon_blit_behind() {
    for launcher in [Launcher::Exec, Launcher::ModeRecordingShell] {
        let mut blit = Blit::spawn(launcher, &[]);
        blit.wait_for_log(BOOTING);
        let pid = blit.blit_pid();
        blit.signal("STOP");
        let guarded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            blit.wait_for_exit_within("nothing that ends it", Duration::ZERO);
        }));
        // A killed process is gone once its parent reaped it.
        let deadline = Instant::now() + Duration::from_secs(30);
        while terminal::is_alive(&pid) {
            if Instant::now() >= deadline {
                std::process::Command::new("kill")
                    .arg("-KILL")
                    .arg(&pid)
                    .status()
                    .expect("kill the orphaned holon-blit");
                panic!("holon-blit {pid} still ran 30 s after its test ended");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(guarded.is_err(), "the hang guard must fail the test");
    }
}

/// Without the keyboard protocol, the session's parser drops C0 bytes, so a
/// legacy Ctrl+Q typed while the probe waits does not quit, as after the
/// first frame.
#[test]
fn a_legacy_ctrl_q_typed_while_the_probe_waits_does_not_quit() {
    let mut blit = Blit::spawn(Launcher::Exec, &[("HOLON_DEBUG_KEYS", "1")]);
    blit.wait_for_terminal(PROTOCOL_QUERY);
    blit.type_keys(&[b"\x11".as_slice(), DOES_NOT_CONFIRM].concat());
    blit.wait_for_terminal(NOTE);
    blit.type_keys(CTRL_T);
    blit.wait_for_log("[key] Bound(KeyMatch { key: Char('t'), modifiers: Modifiers { ctrl: true");
    let keys = blit.handled_keys();
    assert!(
        keys.iter().all(|key| !key.contains("Char('q')")),
        "a legacy Ctrl+Q typed during boot reached the app: {keys:?}"
    );
    blit.signal("TERM");
    let status = blit.wait_for_exit("SIGTERM");
    assert_shut_down(&blit, status, "SIGTERM");
}
