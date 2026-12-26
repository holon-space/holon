//! One hosted net: its executor behind a [`Shell`], its shell effects and its
//! probes, and the loop that runs them.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use holon_net::exec::Cause;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::ExecError;
use holon_net::file::EffectSpec;
use holon_net::file::NetFile;
use holon_net::file::Outcome;
use holon_net::load::NetLoadError;
use holon_net::load::net_def;
use holon_net::probe::ProbeOutcome;
use holon_net::probe::Probes;
use holon_net_shell::Shell;
use holon_net_shell::effect::Ended;
use holon_net_shell::effect::Runner;
use holon_net_shell::probe;
use tokio::sync::mpsc;

use crate::NetdError;

pub struct HostedNet {
    pub(crate) file: NetFile,
    pub(crate) shell: Shell,
    runner: Runner,
    probes: Mutex<Probes>,
}

/// A run that ended, for the loop to hand back to the net.
enum RunEnded {
    Effect(EffectRequest, EffectResult),
    Probe(String, ProbeOutcome),
}

impl HostedNet {
    /// Loads the net file at `path`. Its shell effects keep their pid file
    /// as `<state_dir>/<net>.pid`. `loaded` maps the names of the nets this
    /// start loaded to their files: a net of the same name is refused before
    /// it opens that pid file.
    pub fn load(
        path: &Path,
        state_dir: &Path,
        loaded: &BTreeMap<String, String>,
    ) -> Result<Self, NetdError> {
        let shown = path.display().to_string();
        let text = std::fs::read_to_string(path).map_err(|e| NetLoadError::Unreadable {
            path: shown.clone(),
            message: e.to_string(),
        })?;
        let file = NetFile::parse(&text).map_err(|_| {
            net_def(&shown, &text, |t| {
                unreachable!("a refused file has no transition {t}")
            })
            .err()
            .expect("net_def refuses the file NetFile::parse refuses")
        })?;
        let net = net_def(&shown, &text, |t| crate::logic(&file.transitions[t]))?;
        let shell = Shell::new(net).map_err(|source| NetdError::Net {
            path: shown.clone(),
            source,
        })?;
        if let Some(first) = loaded.get(&file.name) {
            return Err(NetdError::DuplicateNet {
                path: shown,
                name: file.name.clone(),
                first: first.clone(),
            });
        }
        let (runner, leftovers) = Runner::open(state_dir.join(format!("{}.pid", file.name)))
            .map_err(|source| NetdError::Shell {
                net: file.name.clone(),
                source,
            })?;
        for group in leftovers {
            tracing::warn!(
                net = %file.name,
                "a shell effect of a netd that died is still running: process group {} ({} {})",
                group.pgid,
                group.transition,
                group.subject
            );
        }
        let probes = Mutex::new(Probes::new(&file.probes, shell.now()));
        Ok(Self {
            file,
            shell,
            runner,
            probes,
        })
    }

    pub fn name(&self) -> &str {
        &self.file.name
    }

    pub(crate) fn probes(&self) -> MutexGuard<'_, Probes> {
        self.probes
            .lock()
            .expect("the probe state lock is poisoned")
    }

    /// Runs every probe once and commits its facts: the marking a start
    /// serves from.
    pub async fn probe_once(&self) -> Result<(), NetdError> {
        let due = self.probes().due(self.shell.now());
        for (probe, command) in due {
            let outcome = probe::run(&command).await;
            self.settle_probe(&probe, outcome)?;
        }
        Ok(())
    }

    fn settle_probe(&self, probe: &str, outcome: ProbeOutcome) -> Result<(), NetdError> {
        self.shell
            .apply(|exec, now| self.probes().settle(exec, probe, outcome, now))
            .map_err(|e| self.stopped(e))
    }

    fn stopped(&self, e: ExecError) -> NetdError {
        NetdError::Stopped {
            net: self.file.name.clone(),
            message: e.to_string(),
        }
    }

    /// Runs the net's effects and probes as they come due, until the net
    /// stops with an error.
    pub async fn drive(self: Arc<Self>) -> Result<(), NetdError> {
        let (ended, mut ends) = mpsc::unbounded_channel();
        loop {
            for request in self.shell.step().map_err(|e| self.stopped(e))? {
                let (net, ended) = (Arc::clone(&self), ended.clone());
                tokio::spawn(async move {
                    let result = net.run_effect(&request).await;
                    let _ = ended.send(RunEnded::Effect(request, result));
                });
            }
            let due = self.probes().due(self.shell.now());
            for (probe, command) in due {
                let ended = ended.clone();
                tokio::spawn(async move {
                    let outcome = probe::run(&command).await;
                    let _ = ended.send(RunEnded::Probe(probe, outcome));
                });
            }
            let probe_due = self.probes().next_due();
            tokio::select! {
                end = ends.recv() => match end.expect("the loop holds a sender") {
                    RunEnded::Effect(request, result) => self
                        .shell
                        .complete(&request, result)
                        .map_err(|e| self.stopped(e))?,
                    RunEnded::Probe(probe, outcome) => self.settle_probe(&probe, outcome)?,
                },
                () = self.shell.due(probe_due) => {}
            }
        }
    }

    /// The result of one attempt. A run without an exit code, killed by its
    /// command timeout or a signal, may have done part of its work, so its
    /// outcome is unknown and the transition's receiver decides.
    async fn run_effect(&self, request: &EffectRequest) -> EffectResult {
        let spec = &self.file.transitions[&*request.transition];
        let effect = spec
            .effect
            .as_ref()
            .expect("the executor asks for effects of effect transitions only");
        let EffectSpec::Shell(shell) = &self.file.effects[effect];
        let finished = match self.runner.run(shell, request).await {
            Ok(finished) => finished,
            Err(e) => return EffectResult::Failed(Cause::definite(e.to_string())),
        };
        let log = finished.log_path.display();
        match finished.ended {
            Ended::Exited { code, outcome } => match outcome {
                Outcome::Done => EffectResult::Done(crate::outputs(spec)(&request.subject)),
                Outcome::Failed => {
                    EffectResult::Failed(Cause::retryable(format!("exit {code}, log {log}")))
                }
                Outcome::OutcomeUnknown => {
                    EffectResult::Unknown(Cause::definite(format!("exit {code}, log {log}")))
                }
            },
            ended => EffectResult::Unknown(Cause::definite(format!(
                "{ended:?} without an exit code, log {log}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);
    /// More than the grain of tokio's timers.
    const MARGIN: Duration = Duration::from_millis(10);

    /// Not a property test: at rest the loop has one input, the time of the
    /// next probe, and the property test of `Shell::due` draws that time.
    ///
    /// The clock is paused only while no probe runs. A paused clock jumps to
    /// the command's timeout while the runtime waits for the process.
    #[tokio::test]
    async fn the_loop_makes_no_step_until_the_next_probe() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let seen = dir.path().join("seen.jsonl");
        let net = dir.path().join("rest.yaml");
        let text = format!(
            r#"name: rest
places:
  Seen:
    capacity: register
transitions: {{}}
probes:
  seen:
    command:
      argv: [/bin/cat, seen.jsonl]
      working_dir: {}
      env_allow: []
      timeout: 10s
    interval: 1h
    facts_into: Seen
    subject_field: id
"#,
            dir.path().display()
        );
        fs::write(&net, text).expect("the net file is writable");
        fs::write(&seen, "{\"id\":\"first\"}\n").expect("the probe file is writable");
        let host = HostedNet::load(&net, dir.path(), &BTreeMap::new()).expect("the net loads");
        let host = Arc::new(host);
        let facts = |host: &HostedNet| {
            assert_eq!(
                host.probes().conditions(),
                vec![],
                "every probe run is good"
            );
            host.shell.read(|exec| {
                ["first", "second"].map(|id| exec.tokens().token("Seen", id).is_some())
            })
        };
        host.probe_once().await.expect("the net quiesces");
        assert_eq!(facts(&host), [true, false]);

        tokio::time::pause();
        let due = host.probes().next_due().expect("the probe waits");
        let loop_ = tokio::spawn(Arc::clone(&host).drive());
        tokio::time::sleep(MARGIN).await;
        let mut steps = host.shell.subscribe();
        let at_start = *steps.borrow_and_update();
        tokio::time::sleep(due - host.shell.now() - MARGIN).await;
        assert!(host.shell.now() >= HOUR - MARGIN, "the hour passed");
        assert_eq!(
            *steps.borrow_and_update() - at_start,
            0,
            "the steps of the loop in an hour at rest"
        );

        fs::write(&seen, "{\"id\":\"second\"}\n").expect("the probe file is writable");
        tokio::time::resume();
        while facts(&host) != [false, true] {
            tokio::time::timeout(Duration::from_secs(30), steps.changed())
                .await
                .expect("the probe runs again after its interval")
                .expect("the shell lives");
        }
        loop_.abort();
    }
}

#[cfg(test)]
mod endless {
    use super::*;

    /// `put` on a ring of automatic firings: netd stops the net loudly.
    #[tokio::test]
    async fn a_net_that_never_quiesces_stops_after_a_put() {
        for ring in [2, 3, 5] {
            let dir = tempfile::tempdir().unwrap();
            let mut text = String::from("name: ring\nplaces:\n");
            for i in 0..ring {
                text += &format!("  P{i}:\n    capacity: register\n");
            }
            text += "transitions:\n";
            for i in 0..ring {
                text += &format!(
                    "  T{i}:\n    trigger: auto\n    priority: 0\n    consumes:\n    - P{i}\n    produces:\n    - P{}\n",
                    (i + 1) % ring
                );
            }
            let path = dir.path().join("ring.yaml");
            std::fs::write(&path, text).unwrap();
            let host = Arc::new(HostedNet::load(&path, dir.path(), &BTreeMap::new()).unwrap());
            let loop_ = tokio::spawn(Arc::clone(&host).drive());
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            // The call of the tool `put`.
            let put = host.shell.apply(|exec, now| {
                exec.write("P0", "a", Default::default(), now)
                    .map(holon_net::exec::Stepped::from)
            });
            let end = tokio::time::timeout(std::time::Duration::from_secs(10), loop_).await;
            println!("ring {ring}: put {put:?}; the loop: {end:?}");
            assert!(
                matches!(end, Ok(Ok(Err(NetdError::Stopped { .. })))),
                "ring {ring}: put {put:?}, and the loop of the net sleeps on: {end:?}"
            );
        }
    }
}
