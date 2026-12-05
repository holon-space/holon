//! `holon-blit` as a process: the keyboard protocol note, keys before the
//! first frame, the stop signals, a dead terminal, stderr and the embedded
//! MCP server. Each run boots its own instance on a temp vault.
//!
//! Example tests, not properties: each case is one boot of the binary on a
//! pseudo-terminal, and the input space is the fixed set of signals and
//! terminal replies listed here.

mod terminal;

use std::time::Duration;
use std::time::Instant;

use holon_blit::kitty_keys::NOTE;
use terminal::ALT_I;
use terminal::BOOTED;
use terminal::BOOTING;
use terminal::Blit;
use terminal::CONFIRMS;
use terminal::CTRL_Q;
use terminal::DOES_NOT_CONFIRM;
use terminal::Launcher;
use terminal::PROTOCOL_QUERY;
use terminal::SHUT_DOWN;
use terminal::TERMINAL_RESTORED;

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
/// keyboard protocol query; it must reach the first frame as the leader key.
#[test]
fn a_key_typed_during_boot_reaches_the_first_frame() {
    let mut blit = Blit::spawn(Launcher::Exec, &[]);
    blit.type_keys(b" ");
    blit.wait_for_terminal(PROTOCOL_QUERY);
    blit.type_keys(CONFIRMS);
    blit.wait_for_terminal("^q Exit");
    blit.type_keys(CTRL_Q);
    let status = blit.wait_for_exit("Ctrl+Q after a key typed during boot");
    assert_shut_down(&blit, status, "Ctrl+Q");
    assert!(
        blit.terminal_text().contains("Leader"),
        "the space typed during boot never reached a frame (no leader status); terminal:\n{}",
        blit.terminal_text()
    );
}
