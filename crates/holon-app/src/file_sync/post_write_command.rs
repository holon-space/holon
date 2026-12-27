//! The user's command after a file write, such as `jj new`: at most one run
//! at a time, because runs beside each other can put older bytes back into
//! the vault. After the last write there is always one whole run that
//! started after it.
//!
//! ```text
//! WriteWantsCommand + CommandFree --RunCommand--> CommandFree
//! ```
//!
//! `WriteWantsCommand` is one token with the paths of all writes since the
//! last start, percent-encoded because a path need not be UTF-8.
//! `CommandFree` holds the cause of the standing notice, empty when the last
//! run succeeded.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::io::Read;
use std::io::Seek;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use holon_api::Value;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKey;
use holon_conditions::ConditionKind;
use holon_net::exec::Body;
use holon_net::exec::Class;
use holon_net::exec::Content;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::NetDef;
use holon_net::exec::Output;
use holon_net::exec::Reader;
use holon_net::exec::Receiver;
use holon_net::exec::Stepped;
use holon_net::exec::Subject;
use holon_net::exec::TransitionDef;
use holon_net::exec::Trigger;
use holon_net_shell::Shell;
use percent_encoding::AsciiSet;
use percent_encoding::CONTROLS;
use percent_encoding::percent_decode_str;
use percent_encoding::percent_encode;

const WANTED: &str = "WriteWantsCommand";
const FREE: &str = "CommandFree";
const RUN: &str = "RunCommand";

const PATHS: &str = "paths";
const NOTICE: &str = "notice";

/// The net's only subject: the vault.
const VAULT: &str = "vault";

/// A run that takes longer is disclosed.
const LONG_RUN: Duration = Duration::from_secs(60);

/// How long a quit waits for the command.
pub const QUIT_WAITS: Duration = Duration::from_secs(5);

/// The most bytes of paths one run gets. Linux refuses to start a process
/// with a variable of 128 KiB.
const PATHS_PER_RUN: usize = 100_000;

fn net() -> NetDef {
    holon_net::exec::new_net()
        .place(WANTED, Class::Process)
        .register(FREE, Class::Process)
        .transition(
            TransitionDef::new(
                RUN,
                Trigger::Auto,
                Arc::new(|r: &mut Reader<'_>, s: &Subject| {
                    let paths = r.field(WANTED, s.as_str(), PATHS)?;
                    let notice = r.field(FREE, s.as_str(), NOTICE)?;
                    Some(Content::from([
                        (PATHS.to_string(), paths),
                        (NOTICE.to_string(), notice),
                    ]))
                }),
                Body::Effectful(Receiver::None),
            )
            .consumes(WANTED)
            .consumes(FREE)
            .fact(FREE),
        )
}

fn content(field: &str, text: String) -> Content {
    Content::from([(field.to_string(), Value::String(text))])
}

fn text<'a>(content: &'a Content, field: &str) -> &'a str {
    match content.get(field) {
        Some(Value::String(text)) => text,
        other => panic!("the token of the command holds no text '{field}': {other:?}"),
    }
}

#[derive(Clone)]
pub struct PostWriteCommand(Arc<Inner>);

struct Inner {
    command: String,
    root: PathBuf,
    bus: Arc<ConditionBus>,
    net: Shell,
}

impl std::fmt::Debug for PostWriteCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostWriteCommand").finish_non_exhaustive()
    }
}

impl PostWriteCommand {
    pub fn new(command: String, root: PathBuf, bus: Arc<ConditionBus>) -> Self {
        let net = Shell::new(net()).expect("the net of the command after a write is well-formed");
        net.write(FREE, VAULT, content(NOTICE, String::new()));
        Self(Arc::new(Inner {
            command,
            root,
            bus,
            net,
        }))
    }

    /// Holon wrote or removed `path`. Returns at once; the command runs on
    /// its own task.
    pub fn wanted(&self, path: &Path) {
        let path = encoded(path);
        self.0
            .net
            .apply(|exec, now| {
                let mut paths: Vec<&str> = match exec.tokens().token(WANTED, VAULT) {
                    Some(token) => text(token.record(), PATHS).lines().collect(),
                    None => Vec::new(),
                };
                paths.retain(|p| *p != path);
                paths.push(&path);
                let paths = content(PATHS, paths.join("\n"));
                exec.write(WANTED, VAULT, paths, now).map(Stepped::from)
            })
            .expect("a write to the net of the command has quiescence");
        self.start();
    }

    /// Waits until no run is going on and none is owed, at most `within`.
    /// Past that the run goes on by itself.
    pub async fn finish(&self, within: Duration) {
        let net = &self.0.net;
        let mut progress = net.subscribe();
        let at_rest = async {
            while !net.read(|exec| exec.tokens().token(FREE, VAULT).is_some()) {
                progress.changed().await.expect("the net is alive");
            }
        };
        // ALLOW(physical_time): a bound on another program's run
        if tokio::time::timeout(within, at_rest).await.is_err() {
            tracing::warn!(
                "[PostWriteCommand] `{}` still runs after {within:?}; the quit does not wait \
                 longer and does not stop it",
                self.0.command
            );
        }
    }

    fn start(&self) {
        let requests = self
            .0
            .net
            .step()
            .expect("the net of the command has quiescence");
        for request in requests {
            tokio::spawn(self.clone().run(request));
        }
    }

    async fn run(self, request: EffectRequest) {
        let mut notice = text(&request.input, NOTICE).to_string();
        for paths in per_run(text(&request.input, PATHS)) {
            self.run_once(&paths, &mut notice).await;
        }
        let free = Output::new(FREE, &request.subject, content(NOTICE, notice));
        self.0
            .net
            .complete(&request, EffectResult::Done(vec![free]))
            .expect("the run was started by this net");
        self.start();
    }

    async fn run_once(&self, paths: &[&str], notice: &mut String) {
        let mut run = std::pin::pin!(self.execute(paths));
        // ALLOW(physical_time): a bound on another program's run
        let ended = match tokio::time::timeout(LONG_RUN, &mut run).await {
            Ok(ended) => ended,
            Err(_) => {
                let cause = format!(
                    "it has run for more than {} seconds. Holon starts it again only when this \
                     run ends",
                    LONG_RUN.as_secs()
                );
                self.disclose(cause, notice);
                run.await
            }
        };
        match ended {
            Ok(()) => {
                tracing::info!("[PostWriteCommand] succeeded for {} file(s)", paths.len());
                if !notice.is_empty() {
                    notice.clear();
                    self.0.bus.clear(&ConditionKey {
                        subject: self.0.root.display().to_string(),
                        kind: ConditionKind::POST_WRITE_COMMAND_FAILED,
                    });
                }
            }
            Err(e) => self.disclose(format!("{e:#}"), notice),
        }
    }

    async fn execute(&self, paths: &[&str]) -> anyhow::Result<()> {
        // A file and not a pipe: a run that outlives Holon would die of a
        // write to a closed pipe.
        let mut errors = tempfile::tempfile()?;
        let paths: Vec<OsString> = paths.iter().map(|p| decoded(p)).collect();
        let status = tokio::process::Command::new("sh")
            .arg("-l")
            .arg("-c")
            .arg(&self.0.command)
            .current_dir(&self.0.root)
            .env("HOLON_FILE", paths.last().expect("a run has a write"))
            .env("HOLON_FILES", paths.join(OsStr::new("\n")))
            .stdout(std::process::Stdio::null())
            .stderr(errors.try_clone()?)
            .status()
            .await?;
        if status.success() {
            return Ok(());
        }
        errors.rewind()?;
        let mut bytes = Vec::new();
        errors.read_to_end(&mut bytes)?;
        let said = String::from_utf8_lossy(&bytes);
        let last = said.lines().rfind(|line| !line.trim().is_empty());
        anyhow::bail!("{status}: {}", last.unwrap_or("it wrote no error text"))
    }

    fn disclose(&self, cause: String, notice: &mut String) {
        let Inner {
            command, root, bus, ..
        } = &*self.0;
        tracing::warn!("[PostWriteCommand] `{command}`: {cause}");
        if *notice == cause {
            return;
        }
        bus.emit(Condition {
            subject: root.display().to_string(),
            reason: ConditionKind::PostWriteCommandFailed {
                command: command.clone(),
                cause: cause.clone(),
            },
        });
        *notice = cause;
    }
}

fn encoded(path: &Path) -> String {
    const ESCAPED: &AsciiSet = &CONTROLS.add(b'%');
    percent_encode(path.as_os_str().as_encoded_bytes(), ESCAPED).to_string()
}

fn decoded(path: &str) -> OsString {
    // SAFETY: the bytes come from `as_encoded_bytes` in `encoded`.
    unsafe { OsString::from_encoded_bytes_unchecked(percent_decode_str(path).collect()) }
}

/// `paths`, one per line, in parts of at most [`PATHS_PER_RUN`] bytes.
fn per_run(paths: &str) -> Vec<Vec<&str>> {
    let mut runs = vec![Vec::new()];
    let mut bytes = 0;
    for path in paths.lines() {
        bytes += path.len() + 1;
        if bytes > PATHS_PER_RUN {
            runs.push(Vec::new());
            bytes = path.len() + 1;
        }
        runs.last_mut().expect("a run").push(path);
    }
    runs
}

#[cfg(test)]
mod tests;
