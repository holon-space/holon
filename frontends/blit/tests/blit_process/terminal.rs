//! `holon-blit` as a process on a pseudo-terminal (`script`), since it needs
//! one to start. Every input is a flag or points into the instance's own state
//! dir, so no setting of the developer's own reaches it. `HOLON_LOG` is unset,
//! as in production: the log is `blit.log` under the instance's `HOME`.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

pub const BOOTING: &str = "Starting blit frontend...";
pub const BOOTED: &str = "Session ready";
pub const SHUT_DOWN: &str = "the session's database is free";

/// The keyboard protocol query `holon-blit` sends before its first frame.
pub const PROTOCOL_QUERY: &str = "\x1b[?u\x1b[c";
/// A protocol terminal's reply: the flags, then the device attributes.
pub const CONFIRMS: &[u8] = b"\x1b[?1u\x1b[?62c";
/// A terminal without the protocol answers only the device attributes.
pub const DOES_NOT_CONFIRM: &[u8] = b"\x1b[?62c";
/// Kitty-encoded chords.
pub const CTRL_Q: &[u8] = b"\x1b[113;5u";
pub const ALT_I: &[u8] = b"\x1b[105;3u";
pub const CTRL_T: &[u8] = b"\x1b[116;5u";
/// The last sequence blit writes when it gives the terminal back: leave the
/// alternate screen.
pub const TERMINAL_RESTORED: &str = "\x1b[?1049l";

const PAGE_ORG: &str = "\
* Stop page
:PROPERTIES:
:ID: stop-page
:END:
";

/// How `holon-blit` gets its terminal.
pub enum Launcher {
    /// The shell execs holon-blit, so it is the terminal's controlling
    /// process and gets its hangup.
    Exec,
    /// The shell ignores SIGHUP and waits for holon-blit, as `nohup` does:
    /// when the terminal dies, holon-blit gets no signal.
    HupIgnoringShell,
    /// The shell waits for holon-blit and records the terminal mode
    /// (`stty -g`) before holon-blit starts and after it exits; see
    /// [`Blit::terminal_modes`].
    ModeRecordingShell,
}

pub struct Blit {
    process: Child,
    mcp_port: u16,
    launcher: Launcher,
    log: PathBuf,
    terminal: PathBuf,
    _vault: tempfile::TempDir,
    _state: tempfile::TempDir,
}

impl Blit {
    pub fn spawn(launcher: Launcher, envs: &[(&str, &str)]) -> Self {
        Self::spawn_with_args(launcher, envs, &[])
    }

    /// `args` go after the flags that point holon-blit at its own state.
    pub fn spawn_with_args(launcher: Launcher, envs: &[(&str, &str)], args: &[&str]) -> Self {
        let vault = tempfile::tempdir().expect("vault dir");
        std::fs::write(vault.path().join("page.org"), PAGE_ORG).expect("write the page");
        let state = tempfile::tempdir().expect("state dir");
        let log = state.path().join(".config/holon/blit.log");
        let terminal = state.path().join("terminal.out");
        // The pseudo-terminal starts at 0 x 0, below the size blit renders at.
        let shell = match launcher {
            Launcher::Exec => "stty rows 40 cols 120 && exec \"$0\" \"$@\"",
            Launcher::HupIgnoringShell => "trap '' HUP; stty rows 40 cols 120; \"$0\" \"$@\"",
            // A Ctrl+C typed on the terminal also reaches the shell; the trap
            // keeps it waiting for holon-blit, and holon-blit gets the default.
            Launcher::ModeRecordingShell => {
                "trap : INT; stty rows 40 cols 120; stty -g > \"$MODE_BEFORE\"; \"$0\" \"$@\"; \
                 stty -g > \"$MODE_AFTER\""
            }
        };
        let mcp_port = free_port();
        let mut command = Command::new("script");
        command
            .args([
                "-q",
                "/dev/null",
                "sh",
                "-c",
                shell,
                env!("CARGO_BIN_EXE_holon-blit"),
            ])
            .stdin(Stdio::piped())
            .stdout(File::create(&terminal).expect("create the terminal capture"))
            .stderr(Stdio::null());
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("HOLON_") || key == "MCP_SERVER_PORT" {
                command.env_remove(key);
            }
        }
        let process = command
            .envs(envs.iter().copied())
            .env(holon_secrets::BACKEND_ENV, "memory")
            .arg("--config-dir")
            .arg(state.path().join("config"))
            .arg("--db-path")
            .arg(state.path().join("holon.db"))
            .arg("--vault-root")
            .arg(vault.path())
            .env("HOME", state.path())
            .env("MCP_SERVER_PORT", mcp_port.to_string())
            .env("TERM", "xterm-256color")
            .env("MODE_BEFORE", state.path().join("mode.before"))
            .env("MODE_AFTER", state.path().join("mode.after"))
            .args(args)
            .spawn()
            .expect("spawn holon-blit");
        Self {
            process,
            mcp_port,
            launcher,
            log,
            terminal,
            _vault: vault,
            _state: state,
        }
    }

    pub fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Everything holon-blit wrote to its terminal.
    pub fn terminal_text(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(&self.terminal).unwrap_or_default()).into_owned()
    }

    /// Type `keys` on the terminal.
    pub fn type_keys(&mut self, keys: &[u8]) {
        use std::io::Write;
        let stdin = self
            .process
            .stdin
            .as_mut()
            .expect("script's stdin is piped");
        stdin.write_all(keys).expect("type on the terminal");
        stdin.flush().expect("flush the typed keys");
    }

    pub fn wait_for_log(&mut self, line: &str) {
        self.wait_until(&format!("the log line `{line}`"), |blit| {
            blit.log_text().contains(line)
        });
    }

    pub fn wait_for_terminal(&mut self, text: &str) {
        self.wait_until(&format!("the terminal text {text:?}"), |blit| {
            blit.terminal_text().contains(text)
        });
    }

    /// Polls `seen` until it holds; a loud hang guard ends the wait.
    fn wait_until(&mut self, what: &str, seen: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(180);
        while !seen(self) {
            if let Some(status) = self.process.try_wait().expect("poll script") {
                panic!(
                    "holon-blit exited before {what} with {status}; log:\n{}",
                    self.log_text()
                );
            }
            assert!(
                Instant::now() < deadline,
                "no {what} within 180 s; log:\n{}",
                self.log_text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The terminal mode before holon-blit started and after it exited, as
    /// `stty -g` prints them; call after [`Blit::wait_for_exit`].
    pub fn terminal_modes(&self) -> (String, String) {
        assert!(
            matches!(self.launcher, Launcher::ModeRecordingShell),
            "only the mode-recording shell records the terminal mode"
        );
        let read = |name: &str| {
            let path = self._state.path().join(name);
            std::fs::read_to_string(&path).unwrap_or_else(|e| {
                panic!(
                    "the shell recorded no terminal mode at {}: {e}; log:\n{}",
                    path.display(),
                    self.log_text()
                )
            })
        };
        (
            without_pending_input(&read("mode.before")),
            without_pending_input(&read("mode.after")),
        )
    }

    pub fn blit_pid(&self) -> String {
        let mut pids = children_of(&self.process.id().to_string());
        if !matches!(self.launcher, Launcher::Exec) {
            assert_eq!(
                pids.len(),
                1,
                "script must run exactly one shell; got {pids:?}"
            );
            pids = children_of(&pids[0]);
        }
        assert_eq!(
            pids.len(),
            1,
            "script must run exactly one holon-blit; got {pids:?}"
        );
        pids.remove(0)
    }

    pub fn signal(&self, name: &str) {
        let sent = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.blit_pid())
            .status()
            .expect("run kill");
        assert!(
            sent.success(),
            "sending SIG{name} to holon-blit failed: {sent}"
        );
    }

    /// Close the terminal the way a closed terminal window does: its master
    /// side dies with `script`.
    pub fn kill_terminal(&mut self) {
        self.process.kill().expect("kill script");
        self.process.wait().expect("reap script");
    }

    /// `script` exits with its child's status.
    pub fn wait_for_exit(&mut self, cause: &str) -> std::process::ExitStatus {
        self.wait_for_exit_within(cause, Duration::from_secs(180))
    }

    /// A loud hang guard ends the wait after `limit`; the drop of `self` then
    /// kills holon-blit.
    pub fn wait_for_exit_within(
        &mut self,
        cause: &str,
        limit: Duration,
    ) -> std::process::ExitStatus {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.process.try_wait().expect("poll script") {
                return status;
            }
            if Instant::now() >= deadline {
                panic!(
                    "holon-blit did not exit within {limit:?} of {cause}; log:\n{}",
                    self.log_text()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// One `tools/call`-style request to the embedded MCP server; the raw
    /// response. Waits for the listener, which binds after the boot.
    pub fn mcp_call(&self, method: &str, params: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(60);
        while let Err(e) = std::net::TcpStream::connect(("127.0.0.1", self.mcp_port)) {
            assert!(
                Instant::now() < deadline,
                "no MCP listener on port {} within 60 s: {e}; log:\n{}",
                self.mcp_port,
                self.log_text()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let init = post(
            self.mcp_port,
            None,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"blit-test","version":"1"}}}"#,
        );
        let session = init
            .split("\r\n\r\n")
            .next()
            .unwrap_or_default()
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| value.trim().to_string())
            })
            .unwrap_or_else(|| panic!("initialize returned no Mcp-Session-Id: {init}"));
        post(
            self.mcp_port,
            Some(&session),
            r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#,
        );
        post(
            self.mcp_port,
            Some(&session),
            &format!(r#"{{"jsonrpc":"2.0","id":2,"method":"{method}","params":{params}}}"#),
        )
    }
}

impl Drop for Blit {
    /// Kills the process group of the instance, so a test that panics leaves
    /// no holon-blit that serves its vault and port.
    fn drop(&mut self) {
        if self.process.try_wait().expect("poll script").is_some() {
            return;
        }
        // `script` runs its child as the leader of a new session; the shell
        // and holon-blit share that child's process group.
        for leader in children_of(&self.process.id().to_string()) {
            let group: libc::pid_t = leader.parse().expect("pgrep prints pids");
            // SAFETY: a plain syscall on a pid.
            if unsafe { libc::killpg(group, libc::SIGKILL) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    eprintln!("killing holon-blit's process group {group}: {error}");
                }
            }
        }
        self.process.kill().expect("kill script");
        self.process.wait().expect("reap script");
    }
}

/// The kernel sets PENDIN in the local flags whenever the terminal goes back
/// to canonical mode, and clears it at the next read; no program sets it.
fn without_pending_input(mode: &str) -> String {
    mode.trim_end()
        .split(':')
        .map(|field| match field.strip_prefix("lflag=") {
            Some(hex) => {
                let flags = libc::tcflag_t::from_str_radix(hex, 16)
                    .unwrap_or_else(|e| panic!("`stty -g` printed lflag={hex}: {e}"));
                format!("lflag={:x}", flags & !libc::PENDIN)
            }
            None => field.to_string(),
        })
        .collect::<Vec<_>>()
        .join(":")
}

pub fn is_alive(pid: &str) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid)
        .stderr(Stdio::null())
        .status()
        .expect("run kill -0")
        .success()
}

/// shortcut: another process can take the port before holon-blit binds it;
/// if races show, let holon-blit bind port 0 and report the port it got.
fn free_port() -> u16 {
    static HANDED_OUT: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());
    let mut handed_out = HANDED_OUT.lock().expect("the handed-out ports");
    loop {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind a port the OS picks")
            .local_addr()
            .expect("read the picked port")
            .port();
        if handed_out.insert(port) {
            return port;
        }
    }
}

fn children_of(parent: &str) -> Vec<String> {
    let out = Command::new("pgrep")
        .arg("-P")
        .arg(parent)
        .output()
        .expect("run pgrep");
    String::from_utf8(out.stdout)
        .expect("pgrep prints pids")
        .lines()
        .map(str::to_string)
        .collect()
}

fn post(port: u16, session: Option<&str>, body: &str) -> String {
    use std::io::Read;
    use std::io::Write;

    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))
        .unwrap_or_else(|e| panic!("connecting to MCP on port {port}: {e}"));
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .expect("set the MCP read timeout");
    let session = session
        .map(|id| format!("Mcp-Session-Id: {id}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nConnection: close\r\n{session}\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .expect("send the MCP request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read the MCP response");
    response
}

/// Cancel: brings blit's input parser back to its ground state from every
/// state [`typed_bytes`] can leave it in, so a following key parses whole.
pub const CANCEL: &[u8] = b"\x18";

/// Keys in the encodings a terminal sends without the keyboard protocol,
/// drawn from the domain of blit's input parser: legacy CSI and SS3 key
/// sequences with modifiers, C0 bytes, DEL and CR (the bytes a cooked
/// terminal edits), `ESC <char>` and printable text.
/// Never bracketed paste (`CSI 200~`): it swallows every later key.
pub fn typed_bytes() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
    use proptest::prelude::*;
    let modifier = prop::option::of(2u8..=8);
    let letter_key = (
        prop::sample::select(b"ABCDHFPQRS".to_vec()),
        modifier.clone(),
    )
        .prop_map(|(end, modifier)| match modifier {
            Some(m) => format!("\x1b[1;{m}{}", end as char).into_bytes(),
            None => format!("\x1b[{}", end as char).into_bytes(),
        });
    let tilde_key = (
        prop::sample::select(vec![
            1u8, 2, 3, 4, 5, 6, 7, 8, 11, 12, 13, 14, 15, 17, 18, 19, 20, 21, 23, 24,
        ]),
        modifier,
    )
        .prop_map(|(code, modifier)| match modifier {
            Some(m) => format!("\x1b[{code};{m}~").into_bytes(),
            None => format!("\x1b[{code}~").into_bytes(),
        });
    let ss3_key =
        prop::sample::select(b"ABCDHFPQRS".to_vec()).prop_map(|end| vec![0x1b, b'O', end]);
    let back_tab = Just(b"\x1b[Z".to_vec());
    let c0 = (0u8..0x20).prop_map(|byte| vec![byte]);
    let line_editing = prop::sample::select(vec![0x7f, b'\r']).prop_map(|byte| vec![byte]);
    let escape_char = (0x20u8..0x7f).prop_map(|byte| vec![0x1b, byte]);
    let text = "[a-zA-Z0-9 é€🙂]{1,4}".prop_map(String::into_bytes);
    prop::collection::vec(
        prop_oneof![
            letter_key,
            tilde_key,
            ss3_key,
            back_tab,
            c0,
            line_editing,
            escape_char,
            text
        ],
        1..8,
    )
    .prop_map(|parts| parts.concat())
}

impl Blit {
    /// The keys the app handled, in order, from its `HOLON_DEBUG_KEYS` trace.
    pub fn handled_keys(&self) -> Vec<String> {
        self.log_text()
            .lines()
            .filter_map(|line| line.find("[key] ").map(|at| line[at..].to_string()))
            .collect()
    }
}
