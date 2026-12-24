//! Every stop signal quits the GUI the way closing its window does: the session
//! writes back what it owes, saves, closes and gives up the vault before the
//! process exits. A signal during boot lets the boot finish, then takes the
//! same shutdown, and no window opens.
//!
//! @pbt kind harness
//! @pbt covers gui-quit-shutdown — SIGINT, SIGTERM and SIGHUP, during boot or
//! while the window is open, end `holon-gpui` through `shutdown_session` with
//! exit status 0

use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::pause;
use crate::pbt_harness::settle::poll_until;

const VAULT_ORG: &str = "\
* Stop page
:PROPERTIES:
:ID: stop-page
:END:
";

const BOOTING: &str = "Starting GPUI frontend...";
const BOOTED: &str = "Session ready";
const SHUT_DOWN: &str = "the session's database is free";

struct Gui {
    child: Child,
    log: std::path::PathBuf,
    _vault: tempfile::TempDir,
    _state: tempfile::TempDir,
}

impl Gui {
    fn spawn() -> Self {
        let vault = tempfile::tempdir().expect("vault dir");
        std::fs::write(vault.path().join("page.org"), VAULT_ORG).expect("write the page");
        let state = tempfile::tempdir().expect("state dir");
        let log = state.path().join("holon-gpui.log");

        // Every input is a flag or points into the state dir, so no setting of
        // the developer's own reaches this instance. The binary holds the
        // keychain grant, so its secrets stay in memory, off the login
        // keychain.
        let mut command = Command::new(env!("CARGO_BIN_EXE_holon-gpui"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("HOLON_") || key == "MCP_SERVER_PORT" {
                command.env_remove(key);
            }
        }
        let child = command
            .arg("--config-dir")
            .arg(state.path().join("config"))
            .arg("--db-path")
            .arg(state.path().join("holon.db"))
            .arg("--vault-root")
            .arg(vault.path())
            .arg("--mcp-enabled")
            .arg("false")
            .env("HOME", state.path())
            .env(holon_secrets::BACKEND_ENV, "memory")
            .env("HOLON_LOG", format!("file://{}", log.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn holon-gpui");
        Self {
            child,
            log,
            _vault: vault,
            _state: state,
        }
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_for_log(&mut self, line: &str) {
        let logged = poll_until(HANG_DEADLINE, || {
            let text = self.log_text();
            if text.contains(line) {
                return true;
            }
            if let Some(status) = self.child.try_wait().expect("poll holon-gpui") {
                panic!("holon-gpui exited before `{line}` with {status}; log:\n{text}");
            }
            false
        });
        assert!(
            logged,
            "holon-gpui did not log `{line}` within {HANG_DEADLINE:?}; log:\n{}",
            self.log_text()
        );
    }

    fn signal(&self, name: &str) {
        // The child is not reaped yet, so its pid cannot name another process.
        let sent = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .expect("run kill");
        assert!(
            sent.success(),
            "sending SIG{name} to holon-gpui failed: {sent}"
        );
    }

    fn wait_for_exit(&mut self, name: &str) -> std::process::ExitStatus {
        let mut status = None;
        poll_until(HANG_DEADLINE, || {
            status = self.child.try_wait().expect("poll holon-gpui");
            status.is_some()
        });
        status.unwrap_or_else(|| {
            self.child.kill().expect("kill the hung holon-gpui");
            panic!(
                "holon-gpui did not exit within {HANG_DEADLINE:?} of SIG{name}; log:\n{}",
                self.log_text()
            );
        })
    }
}

fn a_signal_to_the_open_window_quits_through_the_session_shutdown(name: &str) {
    let mut gui = Gui::spawn();
    gui.wait_for_log(BOOTED);
    // The window opens after the boot; a signal before the app runs would
    // test the boot, not the quit.
    pause(HANG_DEADLINE.at_most(Duration::from_secs(3)));
    gui.signal(name);
    let status = gui.wait_for_exit(name);
    let text = gui.log_text();
    assert!(
        status.success() && text.contains(SHUT_DOWN),
        "SIG{name} must end holon-gpui through the session shutdown with status 0, got \
         {status}; log:\n{text}"
    );
}

fn a_signal_during_boot_quits_through_the_session_shutdown(name: &str) {
    let mut gui = Gui::spawn();
    gui.wait_for_log(BOOTING);
    gui.signal(name);
    let status = gui.wait_for_exit(name);
    let text = gui.log_text();
    assert!(
        status.success() && text.contains(SHUT_DOWN),
        "SIG{name} during boot must end holon-gpui through the session shutdown with status \
         0, got {status}; log:\n{text}"
    );
    assert!(
        text.contains("during boot, shutting the session down"),
        "a GUI stopped during boot must not open its window; log:\n{text}"
    );
}

#[test]
fn ctrl_c_ends_the_gui_through_the_session_shutdown() {
    a_signal_to_the_open_window_quits_through_the_session_shutdown("INT");
}

#[test]
fn sigterm_ends_the_gui_through_the_session_shutdown() {
    a_signal_to_the_open_window_quits_through_the_session_shutdown("TERM");
}

#[test]
fn sighup_ends_the_gui_through_the_session_shutdown() {
    a_signal_to_the_open_window_quits_through_the_session_shutdown("HUP");
}

#[test]
fn ctrl_c_during_boot_ends_the_gui_through_the_session_shutdown() {
    a_signal_during_boot_quits_through_the_session_shutdown("INT");
}

#[test]
fn sigterm_during_boot_ends_the_gui_through_the_session_shutdown() {
    a_signal_during_boot_quits_through_the_session_shutdown("TERM");
}
