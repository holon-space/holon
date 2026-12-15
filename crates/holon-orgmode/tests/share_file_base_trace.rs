//! Trace validation of the share mount file component against
//! docs/Testing/ModelChecking/ShareFileBase.tla, its actions and invariants.
//!
//! The component emits each spec action it takes as a tracing event (target
//! [`SHARE_FILE_BASE`]); the harness adds the environment's steps (a user's
//! save, a peer's operation, a crash) into the same trace, in order. After
//! each harness step, [`observe`] reads the component's persisted state and
//! the trace's last step carries it as the condition the spec state must
//! meet. tla-checker replays the trace against ShareFileBase_trace.cfg.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use holon_api::entity_uri::EntityUri;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_filesystem::file_sync_controller::SHARE_FILE_BASE;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;

#[derive(Debug)]
pub struct TraceStep {
    action: String,
    conds: Vec<String>,
}

/// The recorded steps of one mount run, and the spec values the
/// environment's steps have drawn so far.
#[derive(Debug, Default)]
pub struct Trace {
    steps: Vec<TraceStep>,
    observed: usize,
    users: usize,
    foreign: usize,
    peers: usize,
    /// The steps of a save the file system port took inside its exchange.
    /// The component reports the exchange only after the port returns, so
    /// they follow its next `SwapWrite`.
    in_exchange: Vec<TraceStep>,
    /// The user's save right after a hold exit read the page. The component
    /// reports that read only later.
    after_exit_read: Vec<TraceStep>,
    /// The boot stopped at an open Intent: the component's next read of the
    /// file is the spec's `Boot`, not its `Watcher`.
    boot_open: bool,
    /// A hold exit read the page; its write is the spec's `WriteExit`, which
    /// also ends an exchange that was open.
    exit_read: bool,
    /// Holon died inside the port: what the component reports until the next
    /// start is no step.
    dead: bool,
}

pub type Sink = Arc<Mutex<Trace>>;

/// `u1`..`u6` are the spec's `Foreign` (the trace cfg), `u7`..`u18` the
/// other user edits; `p1`..`p14` are `P`.
const FOREIGN: usize = 6;
const USERS: usize = 18;
const PEERS: usize = 14;

impl Trace {
    pub fn action_names(&self) -> Vec<String> {
        self.steps.iter().map(|s| s.action.clone()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    fn push(&mut self, action: &str, cond: Option<String>) {
        self.steps.push(TraceStep {
            action: action.to_string(),
            conds: cond.into_iter().collect(),
        });
    }

    fn just_read(&self) -> bool {
        self.steps
            .last()
            .is_some_and(|s| s.action == "Watcher" || s.action == "Boot")
    }

    /// Since its start Holon has not read the page: the spec's mode "boot"
    /// before its first `Boot`. The component holds the page as long.
    pub fn waits_for_the_boot(&self) -> bool {
        self.last_of(&["Crash", "Boot"]) == Some("Crash")
    }

    fn last_of(&self, actions: &[&str]) -> Option<&str> {
        let mut steps = self.steps.iter().rev().map(|s| s.action.as_str());
        steps.find(|s| actions.contains(s))
    }

    /// The component reports an exchange once, after the port returns. The
    /// spec's publish opens the page itself.
    fn exchange(&mut self, end: &str) {
        self.open_page();
        self.push("Exchange", None);
        self.steps.append(&mut self.in_exchange);
        self.push(end, None);
    }

    fn open_page(&mut self) {
        let write = self.last_of(&["StartRender", "WriteExit", "PublishHere"]);
        if write != Some("PublishHere") {
            self.push("OpenPage", None);
        }
    }

    /// The component reports one read. The spec first drops an Intent that the
    /// Base holds already, then reads the page.
    fn boot(&mut self) {
        if self.last_of(&["CommitLeavesIntent", "CloseExchange", "Boot"])
            == Some("CommitLeavesIntent")
        {
            self.push("Boot", None);
        }
        self.push("Boot", None);
    }

    /// The component's step "Boot" says that it read the page, not what came of
    /// it: a write after it shows that the boot did not hold the page.
    fn start_render(&mut self) {
        let since_the_boot = self.steps.iter_mut().rev();
        if let Some(boot) = since_the_boot
            .skip_while(|s| ["PeerOp", "CloseExchange"].contains(&s.action.as_str()))
            .next()
            .filter(|s| s.action == "Boot")
        {
            boot.conds.push("mode' = \"run\"".to_string());
        }
        self.push("StartRender", None);
    }

    /// An environment step with no choice of value: `Boot` of a mount the
    /// component never booted (a live registration, no file), `Crash`,
    /// and the component steps that die inside the file system port.
    pub fn env(&mut self, action: &str) {
        if self.dead && action != "Crash" {
            return;
        }
        match action {
            "StartRender" if std::mem::take(&mut self.exit_read) => self.push("WriteExit", None),
            "StartRender" => self.start_render(),
            "OpenPage" => self.open_page(),
            "SwapWrite" => self.exchange("TakeText"),
            "TakeRefused" => self.exchange("TakeRefused"),
            "DiscardFileEdit" | "KeepCopy" => {
                self.push(action, None);
                self.steps.append(&mut self.after_exit_read);
                self.exit_read = true;
            }
            "CloseExchange" if self.exit_read => {}
            "SwapBack" => {
                assert!(
                    self.in_exchange.is_empty(),
                    "a save inside an exchange would follow its swap back: {:?}",
                    self.in_exchange
                );
                self.push(action, None);
            }
            // With no step since the last read there is no event for the spec's
            // `Watcher`: its `Boot` is the second read of a held file.
            "Watcher" if self.boot_open || self.just_read() || self.waits_for_the_boot() => {
                self.boot()
            }
            "Boot" => self.boot(),
            _ => self.push(action, None),
        }
        match action {
            "Crash" => {
                self.boot_open = false;
                self.exit_read = false;
                self.dead = false;
            }
            "Commit" | "CommitLeavesIntent" => self.boot_open = false,
            _ => {}
        }
    }

    pub fn died(&mut self) {
        self.dead = true;
    }

    /// The boot holds the file at an open Intent.
    pub fn boot_holds(&mut self) {
        self.boot_open = true;
    }

    /// The boot died inside its swap back: the page holds the save and the
    /// slot Holon's text, as after a crash before the exchange.
    pub fn swap_back_died(&mut self) {
        let open = self
            .steps
            .iter()
            .rposition(|s| s.action == "OpenPage")
            .expect("the write that the first crash cut");
        let after = self.steps.split_off(open + 1);
        self.steps
            .extend(after.into_iter().filter(|s| s.action == "PeerOp"));
    }

    /// Another program puts its file at the slot in the next exchange.
    pub fn plant_in_exchange(&mut self) {
        self.in_exchange.push(TraceStep {
            action: "Plant".to_string(),
            conds: Vec::new(),
        });
    }

    /// A user's save of the mount file `path` outside Holon, `by_rename` of a
    /// new file over it: an undo of the edits since its Base when the bytes
    /// are the Base's again. The spec undoes only in place, so an undo by
    /// rename is a new file, then the undo.
    pub fn user_save(&mut self, root: &Path, path: &Path, by_rename: bool) {
        let disk = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("user_save: read {}: {e}", path.display()));
        let undone = base_text(root, path).is_some_and(|base| base == disk);
        if by_rename {
            self.user_edit("UserReplace");
        } else if !undone {
            self.user_edit("UserEdit");
        }
        if undone {
            self.push("UserRevert", None);
        }
    }

    /// A user's save of the mount file `path` between the port's exchange
    /// and its swap back.
    pub fn user_save_in_exchange(&mut self, root: &Path, path: &Path, by_rename: bool) {
        let before = self.steps.len();
        self.user_save(root, path, by_rename);
        self.in_exchange.extend(self.steps.drain(before..));
    }

    /// A user's save of the mount file `path` right after a hold exit read it.
    pub fn user_save_after_exit_read(&mut self, root: &Path, path: &Path, by_rename: bool) {
        let before = self.steps.len();
        self.user_save(root, path, by_rename);
        self.after_exit_read.extend(self.steps.drain(before..));
    }

    /// A user's save of the file outside Holon.
    fn user_edit(&mut self, action: &str) {
        self.users += 1;
        assert!(
            FOREIGN + self.users <= USERS,
            "the trace cfg has {USERS} user values"
        );
        self.push(
            action,
            Some(format!("made' = made \\cup {{u{}}}", FOREIGN + self.users)),
        );
    }

    /// The spec value of the next block of another document the user pastes.
    pub fn foreign_value(&mut self) -> String {
        self.foreign += 1;
        assert!(
            self.foreign <= FOREIGN,
            "the trace cfg has {FOREIGN} foreign values"
        );
        format!("u{}", self.foreign)
    }

    /// The user pastes the foreign block `u` into the file.
    pub fn paste(&mut self, u: &str, by_rename: bool) {
        let action = match by_rename {
            true => "UserReplace",
            false => "UserEdit",
        };
        self.push(action, Some(format!("made' = made \\cup {{{u}}}")));
    }

    pub fn peer_op(&mut self) {
        self.peers += 1;
        assert!(self.peers <= PEERS, "the trace cfg has {PEERS} peer values");
        self.push(
            "PeerOp",
            Some(format!("doc' = doc \\cup {{p{}}}", self.peers)),
        );
    }

    pub fn take_out(&mut self, u: &str) {
        self.push("UserTakeOut", Some(format!("disk' = disk \\ {{{u}}}")));
    }

    pub fn source_cut(&mut self, u: &str) {
        self.push("SourceCut", Some(format!("cut'[{u}] = \"cut\"")));
    }

    pub fn source_read(&mut self, u: &str) {
        self.push("SourceRead", Some(format!("cut'[{u}] = \"read\"")));
    }

    /// The state after the steps since the last observation: the last of
    /// them must reach it. No new step: nothing to attach.
    pub fn observed(&mut self, state: String) -> Result<(), String> {
        if !self.in_exchange.is_empty() {
            return Err(format!(
                "steps inside an exchange that the component never reported: {:?}",
                self.in_exchange
            ));
        }
        if self.steps.len() > self.observed {
            self.steps.last_mut().expect("a new step").conds.push(state);
            self.observed = self.steps.len();
        }
        Ok(())
    }
}

/// The spec's view of the component's persisted state of the mount file
/// `path`: flags and the equalities of its texts, read from the real files.
/// Texts are compared, never mapped to edit sets: the harness draws deletes,
/// moves and overwrites, the spec's users only add.
pub fn observe(root: &Path, path: &Path, held: bool) -> String {
    let base_path = base_path(root, path);
    let read = read_if_present;
    let disk = read(path).unwrap_or_default();
    let base = read(&base_path);
    let intent = read(&base_path.with_extension("intent"));
    let slot = holon_filesystem::fs_port::swap_temp_path(path).expect("a swap temp path");
    let tmp = read(&slot);
    let flag = |b: bool| if b { "TRUE" } else { "FALSE" };
    let rel_of = |a: &str, b: &str| if a == b { "=" } else { "#" };
    let mut conds = vec![
        format!("intentOpen' = {}", flag(intent.is_some())),
        format!("slot' {} \"none\"", if tmp.is_some() { "#" } else { "=" }),
        format!("pageTwo' = {}", flag(names(path) > 1)),
        format!("held' = {}", flag(held)),
        format!("hasBase' = {}", flag(base.is_some())),
    ];
    if let Some(base) = &base {
        conds.push(format!("disk' {} base'", rel_of(&disk, base)));
    }
    if let Some(intent) = &intent {
        conds.push(format!("disk' {} intent'", rel_of(&disk, intent)));
    }
    if let Some(tmp) = &tmp {
        conds.push(format!("slotTwo' = {}", flag(names(&slot) > 1)));
        if let Some(base) = &base {
            conds.push(format!("tmp' {} base'", rel_of(tmp, base)));
        }
        if let Some(intent) = &intent {
            conds.push(format!("tmp' {} intent'", rel_of(tmp, intent)));
        }
    }
    conds.join(" /\\ ")
}

/// How many names the file at `path` has; 0 without a file there.
pub fn names(path: &Path) -> u64 {
    match std::fs::symlink_metadata(path) {
        #[cfg(unix)]
        Ok(meta) => std::os::unix::fs::MetadataExt::nlink(&meta),
        #[cfg(not(unix))]
        Ok(_) => 1,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => panic!("look at {}: {e}", path.display()),
    }
}

fn base_path(root: &Path, path: &Path) -> PathBuf {
    let rel = path
        .strip_prefix(root)
        .expect("the mount file is in the vault");
    let row = EntityUri::file(&rel.to_string_lossy());
    root.join(".holon")
        .join("bases")
        .join(BaseSidecars::hash(&row.to_string()))
}

pub fn base_text(root: &Path, path: &Path) -> Option<String> {
    read_if_present(&base_path(root, path))
}

fn read_if_present(p: &Path) -> Option<String> {
    match std::fs::read_to_string(p) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => panic!("read {}: {e}", p.display()),
    }
}

/// Captures the component's spec actions into `sink` on this thread while
/// the guard lives.
pub fn capture(sink: Sink) -> tracing::subscriber::DefaultGuard {
    struct Capture(Sink);
    struct Action(Option<String>);
    impl tracing::field::Visit for Action {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "action" {
                self.0 = Some(value.to_string());
            }
        }
        fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
    }
    impl<S: tracing::Subscriber> Layer<S> for Capture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut action = Action(None);
            event.record(&mut action);
            let action = action.0.expect("a share_file_base event names its action");
            self.0.lock().unwrap().env(&action);
        }
    }
    let layer = Capture(sink).with_filter(tracing_subscriber::filter::filter_fn(|m| {
        m.target() == SHARE_FILE_BASE
    }));
    tracing::subscriber::set_default(tracing_subscriber::registry().with(layer))
}

fn model_dir() -> PathBuf {
    Path::new(
        &std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR for tests"),
    )
    .join("../../docs/Testing/ModelChecking")
}

pub struct SpecModel {
    prepared: tla_checker::load::Prepared,
    defs: tla_checker::eval::Definitions,
}

impl SpecModel {
    pub fn share_file_base() -> Self {
        let dir = model_dir();
        let tla = dir.join("ShareFileBase.tla");
        let prepared = tla_checker::load::prepare_from_path(
            &tla,
            Some(&dir.join("ShareFileBase_trace.cfg")),
            &[],
        )
        .unwrap_or_else(|e| panic!("tla-checker cannot load {}: {e}", tla.display()));
        let defs = tla_checker::scenario::build_definitions(&prepared.spec);
        Self { prepared, defs }
    }

    /// The names of the action definitions `Next` is a disjunction of.
    pub fn actions(&self) -> BTreeSet<String> {
        use tla_checker::ast::Expr;
        let next = self
            .prepared
            .spec
            .next
            .as_ref()
            .expect("the spec has a Next");
        let mut out = BTreeSet::new();
        let mut disjuncts = vec![next];
        while let Some(e) = disjuncts.pop() {
            if let Expr::Or(a, b) = e {
                disjuncts.extend([a.as_ref(), b.as_ref()]);
                continue;
            }
            let name = self
                .defs
                .iter()
                .find(|(_, (params, body))| params.is_empty() && body.as_ref() == e)
                .map(|(name, _)| name.to_string())
                .unwrap_or_else(|| panic!("a disjunct of Next is no action definition: {e:?}"));
            out.insert(name);
        }
        out
    }

    /// Replays `trace`; a step the spec does not allow is an error that names
    /// the step, its condition and the steps before it.
    pub fn conforms(&self, trace: &Trace) -> Result<(), String> {
        let line = |s: &TraceStep| match s.conds.is_empty() {
            true => format!("action: {}", s.action),
            false => format!("action: {}; {}", s.action, s.conds.join(" /\\ ")),
        };
        let text: String = trace.steps.iter().map(|s| line(s) + "\n").collect();
        let scenario = tla_checker::scenario::parse_scenario(&text)
            .map_err(|e| format!("tla-checker cannot parse the trace: {e}\n{text}"))?;
        let result = tla_checker::scenario::execute_scenario_with(
            &self.prepared.spec,
            &scenario,
            &self.prepared.domains,
            &self.defs,
        )
        .map_err(|e| format!("tla-checker cannot evaluate the trace: {e:?}\n{text}"))?;
        let Some(failure) = result.failure else {
            return Ok(());
        };
        let i = failure.step_index;
        let before: Vec<String> = trace.steps[..i].iter().map(line).collect();
        let after: Vec<String> = trace.steps[i + 1..].iter().map(line).collect();
        let state = result
            .states
            .last()
            .map(|(_, state, _)| format!("{state:?}"))
            .unwrap_or_default();
        Err(format!(
            "step {} is not a step of ShareFileBase: {}\n  step: {}\n  steps before:\n    {}\n  \
             steps after:\n    {}\n  spec state before it: {state}\n  the spec allows: {:?}",
            i + 1,
            failure.message,
            line(&trace.steps[i]),
            before.join("\n    "),
            after.join("\n    "),
            failure.available_actions
        ))
    }
}

/// How often each spec action ran over every replayed trace.
pub static ACTION_COUNTS: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

pub fn count(trace: &Trace) {
    let mut counts = ACTION_COUNTS.lock().unwrap();
    for s in &trace.steps {
        *counts.entry(s.action.clone()).or_default() += 1;
    }
}
