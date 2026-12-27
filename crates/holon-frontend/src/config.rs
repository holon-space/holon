//! Layered configuration with source tracking.
//!
//! Uses `premortem` for declarative source merging and `clap` for CLI parsing.
//! Both derive from the same struct (`HolonConfig`), so adding a new config
//! field automatically gets CLI + env var + TOML support.
//!
//! **Precedence** (higher number wins):
//! 1. Defaults (compiled into the binary)
//! 2. `holon.toml` file (in config dir)
//! 3. CLI arguments / environment variables (via clap → `ClapSource`)
//!
//! Values from layer 3 are "locked" — the settings UI shows them as read-only.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use premortem::Config;
use premortem::ConfigEnv;
use premortem::ConfigErrors;
use premortem::error::SourceErrorKind;
use premortem::source::ConfigValues;
use premortem::source::Source;
use premortem::trace::TracedConfig;
use premortem::value::ConfigValue;
use serde::Deserialize;
use serde::Serialize;

use crate::preferences::PrefKey;

// ---------------------------------------------------------------------------
// HolonConfig — the single source of truth
// ---------------------------------------------------------------------------

/// Top-level configuration. Derives both `clap::Args` (CLI) and
/// `serde::Deserialize` (TOML / premortem). Adding a field here automatically
/// gives it CLI + env + file support.
/// On wasm32 targets, the clap derive is omitted.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(not(target_arch = "wasm32"), derive(clap::Parser))]
#[cfg_attr(
    not(target_arch = "wasm32"),
    command(author, version, about = "Holon personal knowledge manager")
)]
// Fail loud on stale config keys: a renamed section (e.g. an old `[orgmode]` /
// `[loro]` from before the Vault/Crdt rename) would otherwise deserialize to
// defaults and silently boot against the wrong vault root. `load_runtime`
// turns the resulting error into a migration message.
#[serde(deny_unknown_fields)]
pub struct HolonConfig {
    /// Config directory (determines holon.toml location and default db_path).
    /// Not stored in holon.toml itself.
    #[cfg_attr(not(target_arch = "wasm32"), arg(long, env = "HOLON_CONFIG_DIR"))]
    #[serde(skip)]
    pub config_dir: Option<PathBuf>,

    /// Preference keys whose value is a SECRET and therefore never written to
    /// `holon.toml`, which is plaintext. Populated at startup from the
    /// preference schema; `#[serde(skip)]` because it is a fact about the
    /// schema, not user config.
    #[cfg_attr(not(target_arch = "wasm32"), arg(skip))]
    #[serde(skip)]
    pub secret_keys: HashSet<PrefKey>,

    /// Database file path (default: `{config_dir}/holon.db`)
    #[cfg_attr(not(target_arch = "wasm32"), arg(long, env = "HOLON_DB_PATH"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_path: Option<PathBuf>,

    #[cfg_attr(not(target_arch = "wasm32"), command(flatten))]
    #[serde(default)]
    pub vault: VaultConfig,

    #[cfg_attr(not(target_arch = "wasm32"), command(flatten))]
    #[serde(default)]
    pub crdt: CrdtPreferences,

    /// Storage substrate the DI container is assembled with (ADR 0004 Phase 9).
    /// `turso` (default) is the full substrate; `loro_memory` assembles a
    /// Turso-free container (no SQL/GQL/PRQL). Set programmatically or in
    /// holon.toml; not a CLI flag.
    #[cfg_attr(not(target_arch = "wasm32"), arg(skip))]
    #[serde(default)]
    pub storage: holon_api::capability::StorageSelector,

    #[cfg_attr(not(target_arch = "wasm32"), command(flatten))]
    #[serde(default)]
    pub ui: UiConfig,

    #[cfg_attr(not(target_arch = "wasm32"), command(flatten))]
    #[serde(default)]
    pub mcp: McpConfig,

    #[cfg_attr(not(target_arch = "wasm32"), command(flatten))]
    #[serde(default)]
    pub hooks: HooksConfig,

    /// MCP integrations directory (default: `{config_dir}/integrations`)
    #[cfg_attr(
        not(target_arch = "wasm32"),
        arg(long, env = "HOLON_MCP_INTEGRATIONS_DIR")
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_integrations_dir: Option<PathBuf>,

    /// Flat key-value store for all preferences. Keys use dotted notation
    /// ("ui.theme"). This is the canonical store that the settings UI
    /// reads/writes.
    #[cfg_attr(not(target_arch = "wasm32"), arg(skip))]
    #[serde(
        default,
        skip_serializing_if = "HashMap::is_empty",
        deserialize_with = "crate::preferences::deserialize_preferences"
    )]
    pub preferences: HashMap<PrefKey, toml::Value>,
}

impl premortem::validate::Validate for HolonConfig {
    fn validate(&self) -> premortem::error::ConfigValidation<()> {
        premortem::Validation::Success(())
    }
}

/// The vault: the tree of structured-text files (.org / .md) the app syncs.
/// Named after the substrate concept, not a concrete file format.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(not(target_arch = "wasm32"), derive(clap::Args))]
#[serde(deny_unknown_fields)]
pub struct VaultConfig {
    /// Root directory of the vault (scanned recursively for structured-text
    /// files).
    #[cfg_attr(
        not(target_arch = "wasm32"),
        arg(long = "vault-root", env = "HOLON_VAULT_ROOT")
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
}

/// Preferences for the CRDT (collaborative / offline-merge) storage layer.
/// Named after the substrate concept, not the concrete CRDT engine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(not(target_arch = "wasm32"), derive(clap::Args))]
#[serde(deny_unknown_fields)]
pub struct CrdtPreferences {
    /// Enable the CRDT layer.
    #[cfg_attr(
        not(target_arch = "wasm32"),
        arg(long = "crdt-enabled", env = "HOLON_CRDT_ENABLED")
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// CRDT storage directory (default: `{vault_root}/.loro` or
    /// `{config_dir}/.loro`).
    #[cfg_attr(
        not(target_arch = "wasm32"),
        arg(long = "crdt-storage-dir", env = "HOLON_CRDT_STORAGE_DIR")
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_dir: Option<PathBuf>,
}

/// Preferences for the embedded MCP server (the debug/automation control
/// surface every frontend launches on loopback by default).
///
/// Security-conscious users can disable it entirely (`mcp.enabled = false`) to
/// remove that attack surface: with it off, the frontend boots with NO MCP
/// server — nothing listens, no MCP task is spawned. Default is ON so existing
/// behavior is unchanged.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(not(target_arch = "wasm32"), derive(clap::Args))]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    /// Launch the embedded MCP server at boot. Default: `true` (unchanged
    /// behavior). Set to `false` to boot with no MCP server / no listener —
    /// attack-surface reduction. Boot-time on/off only; not per-tool.
    // `id` MUST be set explicitly: clap derive defaults the argument id to the
    // FIELD NAME (`enabled`), and `CrdtPreferences.enabled` is also flattened
    // into `HolonConfig` — two args with id `enabled` make clap `debug_assert`
    // at Command-build time, panicking EVERY CLI parse (incl. `--help`). The
    // `long`/`env` rename does not change the id; only `id` does. Guarded by
    // `clap_command_arg_ids_are_unique` below.
    #[cfg_attr(
        not(target_arch = "wasm32"),
        arg(id = "mcp_enabled", long = "mcp-enabled", env = "HOLON_MCP_ENABLED")
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(not(target_arch = "wasm32"), derive(clap::Args))]
pub struct UiConfig {
    /// Color theme name
    #[cfg_attr(
        not(target_arch = "wasm32"),
        arg(long = "ui-theme", env = "HOLON_UI_THEME")
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,

    /// Frosted glass window effect (macOS Big Sur+ / Windows 11+)
    #[cfg_attr(
        not(target_arch = "wasm32"),
        arg(long = "ui-glass-background", env = "HOLON_UI_GLASS_BACKGROUND")
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glass_background: Option<bool>,

    /// Per-widget UI state (open/closed, dimensions). Not settable via CLI.
    #[cfg_attr(not(target_arch = "wasm32"), arg(skip))]
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub widgets: HashMap<String, WidgetState>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(not(target_arch = "wasm32"), derive(clap::Args))]
pub struct HooksConfig {
    /// Shell command that Holon runs in the vault folder after it writes or
    /// removes a file. One run at a time: writes during a run are followed by
    /// one more run. HOLON_FILES holds the paths of all writes since the start
    /// of the last run, one per line, and HOLON_FILE the newest one. Very many
    /// paths are split over several runs, one after the other, and HOLON_FILE
    /// is then the newest path of its own part. Holon cannot wait for a
    /// command, such as `jj`, that you or another program starts by hand in the
    /// same repository at the same moment.
    #[cfg_attr(
        not(target_arch = "wasm32"),
        arg(long = "hooks-post-org-write", env = "HOLON_HOOKS_POST_ORG_WRITE")
    )]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_org_write: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct WidgetState {
    #[serde(default = "default_true")]
    pub open: bool,
    #[serde(default)]
    pub width: Option<f32>,
    #[serde(default)]
    pub height: Option<f32>,
}

fn default_true() -> bool {
    true
}

impl Default for WidgetState {
    fn default() -> Self {
        Self {
            open: true,
            width: None,
            height: None,
        }
    }
}

// ---------------------------------------------------------------------------
// SessionConfig — programmatic, per-frontend
// ---------------------------------------------------------------------------

/// Configuration that varies per frontend and is NOT user-facing.
/// Not stored in holon.toml, not settable via CLI.
#[derive(Clone)]
pub struct SessionConfig {
    /// Which widgets this frontend supports + screen dimensions.
    pub ui_info: holon_api::UiInfo,
    /// Wait for file watcher readiness before returning from
    /// `FrontendSession::new`. Mostly used by tests that assert on final
    /// state.
    pub wait_for_ready: bool,
    /// Peer id this session's Loro documents are minted under. `None` = the
    /// `HOLON_LORO_PEER_ID` env / random fallback. Set it when more than one
    /// session lives in ONE process: the env var is process-global, so two
    /// sessions reading it would author under the SAME peer id and their CRDT
    /// histories would silently fail to converge.
    pub loro_peer_id: Option<u64>,
    pub timings: std::sync::Arc<holon_api::Timings>,
    pub clock: std::sync::Arc<dyn holon_api::Clock>,
    /// Conditions found before the session existed, which its wiring raises.
    pub boot_notes: Vec<holon_conditions::Condition>,
    /// Where the start says which step it runs.
    pub starting: crate::starting::Starting,
}

impl SessionConfig {
    pub fn new(ui_info: holon_api::UiInfo, clock: std::sync::Arc<dyn holon_api::Clock>) -> Self {
        Self {
            ui_info,
            wait_for_ready: true,
            loro_peer_id: None,
            timings: Default::default(),
            clock,
            boot_notes: Vec::new(),
            starting: Default::default(),
        }
    }

    pub fn with_starting(mut self, starting: crate::starting::Starting) -> Self {
        self.starting = starting;
        self
    }

    pub fn with_boot_notes(
        mut self,
        notes: impl IntoIterator<Item = holon_conditions::Condition>,
    ) -> Self {
        self.boot_notes.extend(notes);
        self
    }

    pub fn without_wait(mut self) -> Self {
        self.wait_for_ready = false;
        self
    }

    pub fn with_loro_peer_id(mut self, peer_id: u64) -> Self {
        self.loro_peer_id = Some(peer_id);
        self
    }

    pub fn with_timings(mut self, timings: holon_api::Timings) -> Self {
        self.timings = std::sync::Arc::new(timings);
        self
    }
}

// ---------------------------------------------------------------------------
// ClapSource — feeds clap-parsed values into premortem
// ---------------------------------------------------------------------------

/// A premortem `Source` that injects values parsed by clap (CLI args + env
/// vars). Only non-None fields are emitted, so unspecified args don't override
/// the TOML file.
pub struct ClapSource(HolonConfig);

impl ClapSource {
    pub fn new(parsed: HolonConfig) -> Self {
        Self(parsed)
    }
}

impl Source for ClapSource {
    fn name(&self) -> &str {
        "cli"
    }

    fn load(&self, _: &dyn ConfigEnv) -> std::result::Result<ConfigValues, ConfigErrors> {
        let table = toml::Value::try_from(&self.0).map_err(|e| {
            ConfigErrors::from(premortem::error::ConfigError::SourceError {
                source_name: "cli".into(),
                kind: SourceErrorKind::Other {
                    message: e.to_string(),
                },
            })
        })?;
        let mut values = ConfigValues::empty();
        flatten_toml("", &table, &mut values);
        Ok(values)
    }
}

/// Recursively flatten a TOML table into dotted-path `ConfigValues`.
/// Skips empty tables (which represent None options after skip_serializing_if).
fn flatten_toml(prefix: &str, value: &toml::Value, out: &mut ConfigValues) {
    match value {
        toml::Value::Table(map) => {
            for (k, v) in map {
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten_toml(&path, v, out);
            }
        }
        toml::Value::String(s) => {
            out.insert(prefix.to_string(), ConfigValue::anonymous(s.as_str()));
        }
        toml::Value::Boolean(b) => {
            out.insert(prefix.to_string(), ConfigValue::anonymous(*b));
        }
        toml::Value::Integer(i) => {
            out.insert(prefix.to_string(), ConfigValue::anonymous(*i));
        }
        toml::Value::Float(f) => {
            out.insert(prefix.to_string(), ConfigValue::anonymous(*f));
        }
        toml::Value::Array(_) | toml::Value::Datetime(_) => {
            out.insert(
                prefix.to_string(),
                ConfigValue::anonymous(value.to_string()),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Config loading pipeline
// ---------------------------------------------------------------------------

/// Resolve the config directory from CLI/env or fall back to platform default.
pub fn resolve_config_dir(cli_override: Option<&Path>) -> PathBuf {
    if let Some(dir) = cli_override {
        return dir.to_path_buf();
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".config/holon");
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("holon");
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".config/holon");
        }
    }

    PathBuf::from(".holon")
}

/// Load configuration from the premortem pipeline:
/// `Defaults → holon.toml → ClapSource(CLI+env)`
///
/// Returns the traced config (for source queries), the set of locked
/// preference keys, and the condition boot must raise when `holon.toml`
/// cannot be used: a dangling link boots on the defaults and writes nothing.
pub fn load_config(
    config_dir: &Path,
    cli_parsed: HolonConfig,
) -> Result<(
    TracedConfig<HolonConfig>,
    HashSet<PrefKey>,
    Option<holon_conditions::Condition>,
)> {
    std::fs::create_dir_all(config_dir)?;

    let toml_path = config_dir.join("holon.toml");
    let boot_note = dangling_link_target(&toml_path)?.map(|target| holon_conditions::Condition {
        subject: holon_conditions::condition_bus::CONFIG_SUBJECT.to_string(),
        reason: holon_conditions::ConditionKind::ConfigFileUnusable {
            path: toml_path.display().to_string(),
            cause: dangling_link_message(&toml_path, &target),
        },
    });

    let mut builder = Config::<HolonConfig>::builder()
        .source(premortem::sources::Defaults::from(HolonConfig::default()));
    if boot_note.is_none() {
        // First run: a missing config file is not an error. Persist the
        // built-in defaults so the rest of the pipeline reads a real file (and
        // the user has something to edit), and disclose it via an info line. A
        // PRESENT but malformed file is NOT first run — it falls through to
        // `Toml::file`, which surfaces the parse error loudly below.
        if !toml_path.exists() {
            save_config(config_dir, &HolonConfig::default())?;
            tracing::info!(
                "first run: created default config at {}",
                toml_path.display()
            );
        }

        // The layered pipeline addresses values by dotted PATH, so a key
        // written both flat and nested collapses to one path and premortem
        // keeps whichever it saw last — a silent winner this crate never gets
        // to see. Re-read the raw file through the same guard the direct parse
        // uses, so both boot paths refuse the ambiguity identically.
        PreferencesProbe::check(&toml_path)?;
        builder = builder.source(premortem::sources::Toml::file(&toml_path));
    }

    let traced = builder
        .source(ClapSource::new(cli_parsed))
        .build_traced()
        .map_err(|errors| anyhow::anyhow!("Config errors: {errors}"))?;

    let locked = extract_locked_keys(&traced);

    Ok((traced, locked, boot_note))
}

/// The text a symlink `path` points to, when no file stands behind it.
fn dangling_link_target(path: &Path) -> Result<Option<PathBuf>> {
    use anyhow::Context;

    if !path.is_symlink() || path.exists() {
        return Ok(None);
    }
    std::fs::read_link(path)
        .map(Some)
        .with_context(|| format!("Failed to read the link {}", path.display()))
}

fn dangling_link_message(path: &Path, target: &Path) -> String {
    format!(
        "{} is a symlink to {}, which does not exist",
        path.display(),
        target.display()
    )
}

/// Reads nothing but `[preferences]`, so `load_config` can apply the same
/// duplicate-key refusal the direct parse gets for free.
#[derive(Deserialize)]
struct PreferencesProbe {
    #[serde(
        default,
        deserialize_with = "crate::preferences::deserialize_preferences"
    )]
    #[allow(dead_code)]
    preferences: HashMap<PrefKey, toml::Value>,
}

/// Whether a deserializer error is one `deserialize_preferences` raised itself,
/// as opposed to a plain shape error (a wrong type, a broken table).
fn is_preference_complaint(message: &str) -> bool {
    message.starts_with(crate::preferences::INVALID_PREFERENCE_KEY)
        || message.contains(crate::preferences::DUPLICATE_PREFERENCE_KEY)
}

impl PreferencesProbe {
    fn check(toml_path: &Path) -> Result<()> {
        use anyhow::Context;

        let raw = std::fs::read_to_string(toml_path)
            .with_context(|| format!("Failed to read {}", toml_path.display()))?;
        // Only a preference-key complaint is this probe's to report; anything
        // else wrong with the file is premortem's to describe, in its own
        // vocabulary, with the source tracing this probe does not have.
        //
        // Matched on the error's MESSAGE, never on `to_string()`: that renders
        // the echoed source line too, so `preferences = 5` would carry the word
        // "preferences" into the match and lose premortem's tracing.
        match toml::from_str::<Self>(&raw) {
            Ok(_) => Ok(()),
            Err(e) if is_preference_complaint(e.message()) => Err(anyhow::anyhow!(
                "Failed to parse {}: {e}",
                toml_path.display()
            )),
            Err(_) => Ok(()),
        }
    }
}

/// Extract preference keys whose final value came from the "cli" source
/// (CLI args or env vars — both fed through ClapSource).
/// Iterates ALL traced paths so new fields are automatically covered.
fn extract_locked_keys(traced: &TracedConfig<HolonConfig>) -> HashSet<PrefKey> {
    traced
        .traces()
        .filter(|(_, trace)| trace.final_value.source.source == "cli")
        .map(|(path, _)| PrefKey::new(path))
        .collect()
}

// ---------------------------------------------------------------------------
// Config persistence (runtime preference changes)
// ---------------------------------------------------------------------------

/// Save the full HolonConfig to `holon.toml`. On wasm32, logs a visible
/// warning and no-ops — config persistence is not supported.
pub fn save_config(config_dir: &Path, config: &HolonConfig) -> Result<()> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (config_dir, config);
        tracing::warn!(
            "[HolonConfig] config save not supported on wasm32 — using in-memory config"
        );
        Ok(())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use anyhow::Context;

        let path = config_dir.join("holon.toml");
        let content = toml::to_string_pretty(config)?;
        holon_filesystem::fs_port::write_durable_blocking(&resolve_link(&path)?, content.as_bytes())
            .with_context(|| format!("Failed to write {}", path.display()))
    }
}

/// The file a save replaces: `path`, or the file its symlink points to, so a
/// user's link survives the rename. A link with no file behind it is an `Err`.
#[cfg(not(target_arch = "wasm32"))]
fn resolve_link(path: &Path) -> Result<PathBuf> {
    use anyhow::Context;

    let is_link = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("Failed to stat {}", path.display())),
    };
    if !is_link {
        return Ok(path.to_path_buf());
    }
    let target = std::fs::read_link(path)
        .with_context(|| format!("Failed to read the link {}", path.display()))?;
    std::fs::canonicalize(path).with_context(|| dangling_link_message(path, &target))
}

/// The table in `path`; a missing file is an empty table, a file that does not
/// parse is an `Err` naming the path.
#[cfg(not(target_arch = "wasm32"))]
fn read_table(path: &Path) -> Result<toml::Table> {
    use anyhow::Context;

    match std::fs::read_to_string(path) {
        Ok(content) => content
            .parse::<toml::Table>()
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(e) => Err(e).with_context(|| format!("Failed to read {}", path.display())),
    }
}

// ---------------------------------------------------------------------------
// Resolved accessors
// ---------------------------------------------------------------------------

impl HolonConfig {
    pub fn resolve_db_path(&self, config_dir: &Path) -> PathBuf {
        self.db_path
            .clone()
            .unwrap_or_else(|| config_dir.join("holon.db"))
    }

    /// The typed text that the store did not take before a quit. Beside the
    /// database, because the store has just refused it.
    pub fn resolve_unsaved_text_file(&self, config_dir: &Path) -> PathBuf {
        self.resolve_db_path(config_dir)
            .with_extension("unsaved-text.jsonl")
    }

    pub fn resolve_mcp_integrations_dir(&self, config_dir: &Path) -> Option<PathBuf> {
        Some(
            self.mcp_integrations_dir
                .clone()
                .unwrap_or_else(|| config_dir.join("integrations")),
        )
    }

    pub fn resolve_crdt_storage_dir(&self, config_dir: &Path) -> PathBuf {
        self.crdt
            .storage_dir
            .clone()
            // CRDT state defaults under the vault root. Keep the `.loro` dir name
            // byte-identical so existing on-disk CRDT state is not orphaned.
            .or_else(|| self.vault.root.as_ref().map(|r| r.join(".loro")))
            .unwrap_or_else(|| config_dir.join(".loro"))
    }

    /// Whether the CRDT layer is wired. Defaults to `true` on every platform:
    /// sharing and offline merge live behind it, and a desktop booting without
    /// it cannot share with a phone at all. `crdt.enabled = false` in
    /// `holon.toml` (or `HOLON_CRDT_ENABLED=false` / `--crdt-enabled=false`)
    /// selects SqlOnly, which stays a first-class mode.
    pub fn crdt_enabled(&self) -> bool {
        self.crdt.enabled.unwrap_or(true)
    }

    /// Whether the embedded MCP server should launch at boot. Defaults to
    /// `true` (unchanged behavior); set `mcp.enabled = false` in `holon.toml`
    /// (or `HOLON_MCP_ENABLED=false` / `--mcp-enabled=false`) to boot with no
    /// MCP server — no listener, no MCP task (attack-surface reduction).
    pub fn mcp_enabled(&self) -> bool {
        self.mcp.enabled.unwrap_or(true)
    }

    pub fn glass_background(&self) -> bool {
        self.ui.glass_background.unwrap_or(false)
    }
}

// ---------------------------------------------------------------------------
// Runtime persistence (load / save / preferences)
// ---------------------------------------------------------------------------

impl HolonConfig {
    /// Load config from `{config_dir}/holon.toml`.
    ///
    /// A missing file is the first run, not an error, and yields the built-in
    /// defaults. A file that is present but unreadable or malformed — including
    /// an invalid preference key — is an `Err`, never a silent default: booting
    /// on defaults would run against the wrong vault and drop every stored
    /// credential. On wasm32 there is no file to read.
    pub fn load_runtime(config_dir: &Path) -> Result<Self> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = config_dir;
            tracing::warn!(
                "[HolonConfig] config file loading not supported on wasm32 — using built-in \
                 defaults"
            );
            return Ok(Self::default());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            use anyhow::Context;

            let path = config_dir.join("holon.toml");
            let content = match std::fs::read_to_string(&path) {
                Ok(content) => content,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
                Err(e) => {
                    return Err(e).with_context(|| format!("Failed to read {}", path.display()));
                }
            };
            toml::from_str(&content).with_context(|| {
                let hint = if content.contains("[orgmode]")
                    || content.contains("[loro]")
                    || content.contains("root_directory")
                {
                    "\n\nConfig keys were renamed: `[orgmode]` → `[vault]` (root_directory → \
                     root), `[loro]` → `[crdt]`. Update holon.toml to the new section names."
                } else {
                    ""
                };
                format!("Failed to parse {}{}", path.display(), hint)
            })
        }
    }

    /// Boot config for a platform launch that pins its paths programmatically
    /// (mobile: iOS / Android) instead of reading them from CLI/env.
    ///
    /// Desktop boots through [`load_config`], which layers the persisted
    /// `holon.toml` over the built-in defaults via premortem — so a preference
    /// set in a prior session (e.g. `ui.theme = "dracula"`) is applied at boot.
    /// Mobile does NOT go through `load_config`; it must load the persisted
    /// config the same way, or every restart boots the built-in defaults and
    /// silently discards the user's saved theme (dogfood 2026-07-19).
    ///
    /// Starts from [`Self::load_runtime`] (persisted file → typed config; first
    /// run with no file → built-in defaults; a MALFORMED file panics loud,
    /// never a silent default), then applies the platform overrides that
    /// are *not* user preferences: the platform-resolved db/vault paths
    /// (only when the caller actually resolved one — `None` never clobbers
    /// a persisted value) and the unconditional mobile CRDT opt-in. A
    /// missing `ui.theme` key falls through to the documented default theme
    /// downstream — that default is not a swallowed error.
    pub fn load_runtime_with_platform_overrides(
        config_dir: &Path,
        db_path: Option<PathBuf>,
        vault_root: Option<PathBuf>,
        crdt_enabled: bool,
    ) -> Result<Self> {
        let mut config = Self::load_runtime(config_dir)?;
        if db_path.is_some() {
            config.db_path = db_path;
        }
        if vault_root.is_some() {
            config.vault.root = vault_root;
        }
        config.crdt.enabled = Some(crdt_enabled);
        Ok(config)
    }

    /// Save config to `{config_dir}/holon.toml`, preserving any keys not owned
    /// by HolonConfig. A file that does not parse, or that holds a non-table
    /// where the config writes a table, is an `Err` and stays untouched. On
    /// wasm32, logs a visible warning and no-ops — config persistence is not
    /// supported.
    ///
    /// Returns `Err` (never panics/aborts) when the config dir can't be created
    /// or the file can't be written — e.g. on Android when the config dir
    /// resolves under a read-only filesystem. A preference write that cannot
    /// persist MUST surface a visible degraded-mode notice and keep the app
    /// alive, never SIGABRT the process (fail-loud, not fail-fatal).
    pub fn save_runtime(&self, config_dir: &Path) -> anyhow::Result<()> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = config_dir;
            tracing::warn!(
                "[HolonConfig] config save not supported on wasm32 — using in-memory config"
            );
            Ok(())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            use anyhow::Context;

            let path = config_dir.join("holon.toml");

            let mut table = read_table(&path)?;

            let our_toml = toml::to_string_pretty(self).context("Failed to serialize config")?;
            let mut our_table: toml::Table = our_toml
                .parse::<toml::Table>()
                .context("Failed to re-parse serialized config")?;

            // A credential never reaches this file. Stripped HERE, at the one
            // place bytes are written, rather than at each call site that
            // might set one — the keychain is where the value went.
            self.strip_secret_preferences(&mut our_table);

            for (k, v) in our_table {
                if let (toml::Value::Table(_), Some(old)) = (&v, table.get(&k)) {
                    anyhow::ensure!(
                        old.is_table(),
                        "{}: cannot set {k}: {k} is a {}, not a table",
                        path.display(),
                        old.type_str()
                    );
                }
                table.insert(k, v);
            }

            let content = toml::to_string_pretty(&table).context("Failed to serialize config")?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create config dir {}", parent.display()))?;
            }
            holon_filesystem::fs_port::write_durable_blocking(
                &resolve_link(&path)?,
                content.as_bytes(),
            )
            .with_context(|| format!("Failed to write {}", path.display()))?;
            Ok(())
        }
    }

    /// Remove every declared secret key from a serialized config table.
    ///
    /// Operates on the TABLE rather than on `self`: the in-memory map keeps
    /// the value for the running session (the integration that needs it is
    /// already built from it), and only the on-disk copy is denied.
    #[cfg(not(target_arch = "wasm32"))]
    fn strip_secret_preferences(&self, table: &mut toml::Table) {
        let Some(toml::Value::Table(prefs)) = table.get_mut("preferences") else {
            return;
        };
        for key in &self.secret_keys {
            prefs.remove(key.as_str());
        }
    }

    /// Declare which preference keys hold secrets.
    ///
    /// Called once at startup from the preference schema. Until it is called
    /// every key counts as ordinary config, which is the safe direction only
    /// because the caller is the composition root and cannot forget without
    /// the settings surface losing its secret fields too.
    pub fn set_secret_keys(&mut self, keys: HashSet<PrefKey>) {
        self.secret_keys = keys;
    }

    /// Whether `key`'s value belongs in the keychain rather than in
    /// `holon.toml`.
    pub fn is_secret_preference(&self, key: &PrefKey) -> bool {
        self.secret_keys.contains(key)
    }

    /// Read a preference value, returning `None` if not set.
    pub fn get_preference(&self, key: &PrefKey) -> Option<&toml::Value> {
        self.preferences.get(key)
    }

    /// Set a preference value and mirror it into the matching typed field.
    pub fn set_preference(&mut self, key: &PrefKey, value: toml::Value) {
        match key.as_str() {
            "ui.theme" => {
                self.ui.theme = match &value {
                    toml::Value::String(s) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                };
            }
            "ui.glass_background" => {
                self.ui.glass_background = Some(matches!(&value, toml::Value::Boolean(true)));
            }
            _ => {}
        }
        self.preferences.insert(key.clone(), value);
    }
}

#[cfg(all(test, unix))]
mod live_link_boot_pbt {
    use proptest::prelude::*;

    use super::*;

    /// A config dir whose `holon.toml` is a link, through `hops` more links,
    /// to an existing `real.toml` that sets `db_path`.
    #[derive(Debug, Clone)]
    struct LiveLink {
        absolute: bool,
        hops: usize,
    }

    fn live_link() -> impl Strategy<Value = LiveLink> {
        (any::<bool>(), 0..3usize).prop_map(|(absolute, hops)| LiveLink { absolute, hops })
    }

    proptest! {
        #[test]
        fn boot_reads_the_file_behind_a_live_holon_toml_link(l in live_link()) {
            let dir = tempfile::tempdir().unwrap();
            let cfg = dir.path().join("cfg");
            let real_dir = dir.path().join("real");
            std::fs::create_dir(&cfg).unwrap();
            std::fs::create_dir(&real_dir).unwrap();
            let target = real_dir.join("real.toml");
            std::fs::write(&target, "db_path = \"/from/the/linked/file.db\"\n").unwrap();
            let mut next = if l.absolute {
                target.clone()
            } else {
                PathBuf::from("real/real.toml")
            };
            for hop in 0..l.hops {
                let name = format!("hop{hop}.toml");
                std::os::unix::fs::symlink(&next, dir.path().join(&name)).unwrap();
                next = if l.absolute {
                    dir.path().join(&name)
                } else {
                    PathBuf::from(&name)
                };
            }
            if !l.absolute {
                next = PathBuf::from("..").join(next);
            }
            std::os::unix::fs::symlink(&next, cfg.join("holon.toml")).unwrap();

            let (traced, _, note) = load_config(&cfg, HolonConfig::default())
                .map_err(|e| TestCaseError::fail(format!("{l:?}: boot aborts: {e:#}")))?;
            prop_assert!(note.is_none(), "{:?}: a live link raised {:?}", l, note);
            prop_assert_eq!(
                traced.into_inner().db_path,
                Some(PathBuf::from("/from/the/linked/file.db")),
                "{:?}: boot ignored the linked file", l
            );
        }
    }
}

#[cfg(all(test, unix))]
mod dangling_link_boot_pbt {
    //! The link layouts repeat the `dangling_link` layouts of
    //! `holon_toml_link_pbt`.
    use proptest::prelude::*;

    use super::*;

    /// A config dir whose `holon.toml` is a link, through `hops` more links,
    /// to `real.toml` that does not exist; its directory may be missing too.
    #[derive(Debug, Clone)]
    struct DanglingLink {
        absolute: bool,
        hops: usize,
        target_dir_exists: bool,
    }

    fn dangling_link() -> impl Strategy<Value = DanglingLink> {
        (any::<bool>(), 0..3usize, any::<bool>()).prop_map(|(absolute, hops, target_dir_exists)| {
            DanglingLink {
                absolute,
                hops,
                target_dir_exists,
            }
        })
    }

    fn build(l: &DanglingLink) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cfg");
        std::fs::create_dir(&cfg).unwrap();
        let real_dir = dir.path().join("real");
        if l.target_dir_exists {
            std::fs::create_dir(&real_dir).unwrap();
        }
        let target = real_dir.join("real.toml");
        // `next` is the link text as seen from `dir`; the hops live in `dir`.
        let mut next = if l.absolute {
            target.clone()
        } else {
            PathBuf::from("real/real.toml")
        };
        for hop in 0..l.hops {
            let name = format!("hop{hop}.toml");
            std::os::unix::fs::symlink(&next, dir.path().join(&name)).unwrap();
            next = if l.absolute {
                dir.path().join(&name)
            } else {
                PathBuf::from(&name)
            };
        }
        if !l.absolute {
            next = PathBuf::from("..").join(next);
        }
        std::os::unix::fs::symlink(&next, cfg.join("holon.toml")).unwrap();
        (dir, cfg, target)
    }

    proptest! {
        #[test]
        fn boot_on_a_dangling_link_runs_on_defaults_and_discloses_it(l in dangling_link()) {
            let (_dir, cfg, target) = build(&l);
            let link = cfg.join("holon.toml");
            let link_text = std::fs::read_link(&link).unwrap();

            let (traced, _, note) = load_config(&cfg, HolonConfig::default())
                .map_err(|e| TestCaseError::fail(format!("{l:?}: boot aborts: {e:#}")))?;

            prop_assert_eq!(
                toml::Value::try_from(traced.into_inner()).unwrap(),
                toml::Value::try_from(HolonConfig::default()).unwrap(),
                "{:?}: boot did not run on the defaults", l
            );
            prop_assert_eq!(std::fs::read_link(&link).unwrap(), link_text.clone(), "{:?}: boot changed the link", l);
            prop_assert!(!target.exists(), "{l:?}: boot wrote {}", target.display());

            let note = note.ok_or_else(|| TestCaseError::fail(format!("{l:?}: no condition")))?;
            let holon_conditions::ConditionKind::ConfigFileUnusable { path, cause } = &note.reason else {
                return Err(TestCaseError::fail(format!("{l:?}: wrong condition {:?}", note.reason)));
            };
            prop_assert_eq!(path, &link.display().to_string());
            let detail = note.reason.detail(&note.subject);
            let shown = format!("{} {}", detail.headline, detail.body.join(" "));
            for named in [link.display().to_string(), link_text.display().to_string()] {
                prop_assert!(shown.contains(&named), "{l:?}: the condition does not name {named}: {shown}");
            }
            prop_assert!(cause.contains(&link_text.display().to_string()));
            prop_assert!(shown.contains("defaults") && shown.contains("Repoint"), "{l:?}: no fix in {shown}");

            // A later save still refuses rather than replacing the link.
            prop_assert!(HolonConfig::default().save_runtime(&cfg).is_err(), "{l:?}: a later save succeeded");
            prop_assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_serializes_to_minimal_toml() {
        let config = HolonConfig::default();
        let toml_str = toml::to_string_pretty(&config).unwrap();
        assert!(
            !toml_str.contains("root = "),
            "None fields should be skipped: {toml_str}"
        );
    }

    #[test]
    fn flatten_toml_produces_dotted_paths() {
        let config = HolonConfig {
            vault: VaultConfig {
                root: Some(PathBuf::from("/org")),
            },
            ui: UiConfig {
                theme: Some("dracula".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let table = toml::Value::try_from(&config).unwrap();
        let mut values = ConfigValues::empty();
        flatten_toml("", &table, &mut values);

        assert!(values.contains("vault.root"));
        assert!(values.contains("ui.theme"));
    }

    /// A happy-path `save_runtime` persists and returns `Ok`.
    #[test]
    fn save_runtime_persists_and_returns_ok() {
        let dir = tempfile::tempdir().unwrap();
        let config = HolonConfig {
            ui: UiConfig {
                theme: Some("dracula".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        config
            .save_runtime(dir.path())
            .expect("save_runtime must succeed on a writable dir");
        let content = std::fs::read_to_string(dir.path().join("holon.toml")).unwrap();
        assert!(content.contains("dracula"), "persisted config: {content}");
    }

    /// Regression for the Android SIGABRT (dogfood 2026-07-19): a config dir on
    /// an UNWRITABLE parent must make `save_runtime` return `Err` — NOT panic /
    /// abort the process. A preference that cannot persist has to keep the app
    /// alive so the frontend can surface a visible degraded-mode notice.
    #[cfg(unix)]
    #[test]
    fn save_runtime_unwritable_parent_returns_err_not_panic() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        // Read+execute but NOT write: create_dir_all of a child must fail.
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let config_dir = root.path().join("nested-config");

        let result = HolonConfig::default().save_runtime(&config_dir);

        // Restore write bits so the tempdir can be cleaned up.
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = result.expect_err("unwritable parent must surface an Err, never panic");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("config dir") || msg.contains("nested-config"),
            "error must name the failed config dir: {msg}"
        );
    }

    mod save_runtime_pbt {
        use proptest::prelude::*;
        use proptest::test_runner::TestCaseError;
        use proptest::test_runner::TestRunner;

        use super::*;

        /// The top-level keys `HolonConfig` writes, so generated files collide
        /// with the save, plus keys it never writes.
        const KEYS: &[&str] = &[
            "ui",
            "vault",
            "crdt",
            "storage",
            "mcp",
            "hooks",
            "preferences",
            "db_path",
            "theme",
            "root",
        ];

        fn key() -> impl Strategy<Value = String> {
            prop_oneof![
                proptest::sample::select(KEYS).prop_map(String::from),
                "[a-z._ \"-]{0,3}",
            ]
        }

        fn value() -> impl Strategy<Value = toml::Value> {
            let leaf = prop_oneof![
                "[a-z \"\\\\\n]{0,4}".prop_map(toml::Value::String),
                any::<i64>().prop_map(toml::Value::Integer),
                any::<bool>().prop_map(toml::Value::Boolean),
                // NaN is left out: NaN != NaN, so `Value` equality cannot judge
                // it.
                (proptest::num::f64::NORMAL
                    | proptest::num::f64::SUBNORMAL
                    | proptest::num::f64::ZERO
                    | proptest::num::f64::INFINITE)
                    .prop_map(toml::Value::Float),
                proptest::sample::select(
                    &[
                        "1979-05-27T07:32:00Z",
                        "1979-05-27T00:32:00.999999-07:00",
                        "1979-05-27T07:32:00",
                        "1979-05-27",
                        "07:32:00",
                    ][..]
                )
                .prop_map(|d| toml::Value::Datetime(d.parse().unwrap())),
            ];
            leaf.prop_recursive(3, 24, 4, |inner| {
                prop_oneof![
                    proptest::collection::vec(inner.clone(), 0..3).prop_map(toml::Value::Array),
                    proptest::collection::btree_map(key(), inner, 0..4)
                        .prop_map(|m| toml::Value::Table(m.into_iter().collect())),
                ]
            })
        }

        fn table() -> impl Strategy<Value = toml::Table> {
            proptest::collection::btree_map(key(), value(), 0..6)
                .prop_map(|m| m.into_iter().collect())
        }

        /// The bytes of `holon.toml` before the save; `None` is a missing file.
        fn file_before() -> impl Strategy<Value = Option<Vec<u8>>> {
            let rendered = table()
                .prop_map(|t| toml::to_string_pretty(&t).unwrap())
                .boxed();
            prop_oneof![
                Just(None),
                rendered.clone().prop_map(|s| Some(s.into_bytes())),
                (
                    rendered.clone(),
                    proptest::sample::select(&["\n[", "\n= =", "\nbroken ="][..])
                )
                    .prop_map(|(s, stray)| Some(format!("{s}{stray}").into_bytes())),
                rendered.prop_map(|s| {
                    let mut bytes = s.into_bytes();
                    bytes.push(0xff);
                    Some(bytes)
                }),
            ]
        }

        /// Every key `PrefKey::parse` accepts; the narrow alphabet makes keys
        /// share dotted prefixes (`a`, `a.a`, `a_.a`).
        fn pref_key() -> impl Strategy<Value = String> {
            prop_oneof![
                "[a_]([a._]{0,4}[a_])?",
                "[A-Za-z0-9_ä]([A-Za-z0-9._ä]{0,6}[A-Za-z0-9_ä])?",
                Just("ui.theme".to_string()),
            ]
        }

        fn preferences() -> impl Strategy<Value = (HashMap<String, toml::Value>, Vec<String>)> {
            (
                proptest::collection::hash_map(pref_key(), value(), 0..4),
                proptest::collection::vec(pref_key(), 0..2),
            )
                .prop_flat_map(|(prefs, extra)| {
                    let keys: Vec<String> = prefs.keys().cloned().chain(extra).collect();
                    let n = keys.len();
                    (Just(prefs), proptest::sample::subsequence(keys, 0..=n))
                })
        }

        fn config() -> impl Strategy<Value = HolonConfig> {
            (
                proptest::option::of("[a-z]{1,5}"),
                proptest::option::of("/[a-z]{1,4}"),
                proptest::option::of("/[a-z]{1,4}"),
                preferences(),
            )
                .prop_map(|(theme, root, db, (prefs, secrets))| HolonConfig {
                    ui: UiConfig {
                        theme,
                        ..Default::default()
                    },
                    vault: VaultConfig {
                        root: root.map(PathBuf::from),
                    },
                    db_path: db.map(PathBuf::from),
                    preferences: prefs
                        .into_iter()
                        .map(|(k, v)| (PrefKey::new(&k), v))
                        .collect(),
                    secret_keys: secrets.iter().map(|k| PrefKey::new(k)).collect(),
                    ..Default::default()
                })
        }

        /// Whether `holon.toml` is a symlink to the file that holds the bytes.
        fn link() -> impl Strategy<Value = bool> {
            #[cfg(unix)]
            return any::<bool>();
            #[cfg(not(unix))]
            return Just(false);
        }

        /// `Ok`: every top-level key the save does not set keeps its value,
        /// every key it sets holds the config's value, and a symlinked
        /// `holon.toml` stays a link. `Err`: the file is byte-identical and the
        /// message names the path. A link with no file behind it is an `Err`
        /// that also names the target.
        fn check_save(
            before: Option<&[u8]>,
            link: bool,
            config: &HolonConfig,
        ) -> Result<(), String> {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("holon.toml");
            let target = if link {
                dir.path().join("real.toml")
            } else {
                path.clone()
            };
            #[cfg(unix)]
            if link {
                std::os::unix::fs::symlink(&target, &path).unwrap();
            }
            if let Some(bytes) = before {
                std::fs::write(&target, bytes).unwrap();
            }
            let mut ours: toml::Table = toml::to_string_pretty(config).unwrap().parse().unwrap();
            if let Some(toml::Value::Table(prefs)) = ours.get_mut("preferences") {
                prefs.retain(|k, _| !config.is_secret_preference(&PrefKey::new(k)));
            }

            let parse_error = before.and_then(|bytes| match std::str::from_utf8(bytes) {
                Ok(text) => text
                    .parse::<toml::Table>()
                    .err()
                    .map(|e| e.message().to_string()),
                Err(_) => Some(String::new()),
            });
            let expected = match (before, &parse_error) {
                (None, _) if link => None,
                (None, _) => Some(ours.clone()),
                (Some(_), Some(_)) => None,
                (Some(bytes), None) => {
                    let mut table: toml::Table =
                        std::str::from_utf8(bytes).unwrap().parse().unwrap();
                    let collides = ours.iter().any(|(k, v)| {
                        v.is_table() && table.get(k).is_some_and(|old| !old.is_table())
                    });
                    (!collides).then(|| {
                        table.extend(ours.clone());
                        table
                    })
                }
            };

            match (expected, config.save_runtime(dir.path())) {
                (Some(expected), Ok(())) => {
                    let after: toml::Table = std::fs::read_to_string(&path)
                        .unwrap()
                        .parse()
                        .map_err(|e| format!("saved file does not parse: {e}"))?;
                    if after != expected {
                        return Err(format!("after save:\n{after:#?}\nexpected:\n{expected:#?}"));
                    }
                    let is_link = std::fs::symlink_metadata(&path)
                        .unwrap()
                        .file_type()
                        .is_symlink();
                    if is_link != link {
                        return Err(format!("symlink before: {link}, after: {is_link}"));
                    }
                }
                (None, Err(e)) => {
                    let after = match std::fs::read(&target) {
                        Ok(bytes) => Some(bytes),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                        Err(e) => panic!("read {}: {e}", target.display()),
                    };
                    if after.as_deref() != before {
                        return Err(format!("refused save changed the file: {e:#}"));
                    }
                    let message = format!("{e:#}");
                    if !message.contains(&path.display().to_string()) {
                        return Err(format!("error does not name the path: {message}"));
                    }
                    if link && before.is_none() && !message.contains(&target.display().to_string())
                    {
                        return Err(format!("error does not name the link target: {message}"));
                    }
                    if let Some(toml_message) = parse_error.filter(|m| !m.is_empty()) {
                        if !message.contains(&toml_message) {
                            return Err(format!(
                                "error does not carry the toml message {toml_message:?}: {message}"
                            ));
                        }
                    }
                }
                (expected, actual) => {
                    return Err(format!(
                        "expected {}, got {actual:?}",
                        if expected.is_some() { "Ok" } else { "Err" }
                    ));
                }
            }
            Ok(())
        }

        #[test]
        fn save_keeps_every_key_it_does_not_set_or_refuses_without_writing() {
            let theme = |t: &str| HolonConfig {
                ui: UiConfig {
                    theme: Some(t.into()),
                    ..Default::default()
                },
                ..Default::default()
            };
            let static_cases: [(&[u8], HolonConfig); 2] = [
                (b"[ui]\ntheme = \"x\"\nbroken =", theme("y")),
                (b"ui = \"x\"\n\n[vault]\nroot = \"/org\"\n", theme("y")),
            ];
            for (before, config) in &static_cases {
                if let Err(e) = check_save(Some(before), false, config) {
                    panic!("static case {:?}: {e}", String::from_utf8_lossy(before));
                }
            }
            #[cfg(unix)]
            verify_probe_symlink_survives_save();

            let mut runner = TestRunner::default();
            if let Err(e) = runner.run(
                &(file_before(), link(), config()),
                |(before, link, config)| {
                    check_save(before.as_deref(), link, &config).map_err(TestCaseError::fail)
                },
            ) {
                panic!("{e}");
            }
        }

        #[cfg(unix)]
        fn verify_probe_symlink_survives_save() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("real.toml");
            std::fs::write(&target, "[vault]\nroot = \"/org\"\n").unwrap();
            let cfg_dir = dir.path().join("cfg");
            std::fs::create_dir(&cfg_dir).unwrap();
            std::os::unix::fs::symlink(&target, cfg_dir.join("holon.toml")).unwrap();
            let mut c = HolonConfig::default();
            c.ui.theme = Some("dark".into());
            c.save_runtime(&cfg_dir).unwrap();
            let meta = std::fs::symlink_metadata(cfg_dir.join("holon.toml")).unwrap();
            let real = std::fs::read_to_string(&target).unwrap();
            eprintln!(
                "SYMLINK is_symlink={} real_has_dark={}",
                meta.file_type().is_symlink(),
                real.contains("dark")
            );
            assert!(meta.file_type().is_symlink(), "save replaced the symlink");
        }
    }

    #[test]
    fn resolve_db_path_defaults_to_config_dir() {
        let config = HolonConfig::default();
        let dir = Path::new("/home/user/.config/holon");
        assert_eq!(config.resolve_db_path(dir), dir.join("holon.db"));
    }

    #[test]
    fn resolve_db_path_uses_explicit() {
        let config = HolonConfig {
            db_path: Some(PathBuf::from("/custom/db.sqlite")),
            ..Default::default()
        };
        let dir = Path::new("/home/user/.config/holon");
        assert_eq!(
            config.resolve_db_path(dir),
            PathBuf::from("/custom/db.sqlite")
        );
    }

    /// First run: a fresh config dir with no `holon.toml` must NOT fail. It
    /// boots from built-in defaults and persists them to disk, and a second
    /// load reads that file back to an identical config (round-trip).
    #[test]
    fn first_run_creates_default_config_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let toml_path = dir.path().join("holon.toml");
        assert!(!toml_path.exists(), "precondition: no config file yet");

        let (traced1, _, _) = load_config(dir.path(), HolonConfig::default())
            .expect("first run must load from defaults, not fail");
        let config1 = traced1.into_inner();

        assert!(
            toml_path.exists(),
            "first run must persist a default config"
        );
        let on_disk_first = std::fs::read_to_string(&toml_path).unwrap();

        // Loaded config equals built-in defaults.
        assert_eq!(
            toml::to_string_pretty(&config1).unwrap(),
            toml::to_string_pretty(&HolonConfig::default()).unwrap(),
            "first-run config must equal built-in defaults"
        );

        // Second load reads the now-present file back identically and does not
        // mutate it.
        let (traced2, _, _) =
            load_config(dir.path(), HolonConfig::default()).expect("second load must succeed");
        let config2 = traced2.into_inner();
        let on_disk_second = std::fs::read_to_string(&toml_path).unwrap();

        assert_eq!(
            on_disk_first, on_disk_second,
            "second load must not rewrite the config file"
        );
        assert_eq!(
            toml::to_string_pretty(&config1).unwrap(),
            toml::to_string_pretty(&config2).unwrap(),
            "config must round-trip identically across loads"
        );
    }

    /// DESKTOP boot path: `load_config` (Defaults → holon.toml → CLI/env) must
    /// apply a `ui.theme` persisted in `holon.toml`. Proves the desktop path is
    /// NOT affected by the boot-theme regression (that one is mobile-only).
    #[test]
    fn load_config_applies_persisted_ui_theme() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("holon.toml"), "[ui]\ntheme = \"dracula\"\n").unwrap();

        let (traced, _, _) = load_config(dir.path(), HolonConfig::default())
            .expect("load_config must succeed for a valid config");
        assert_eq!(
            traced.into_inner().ui.theme.as_deref(),
            Some("dracula"),
            "desktop boot (load_config) must apply the persisted ui.theme"
        );
    }

    /// DESKTOP boot path: a preference persisted in `holon.toml` must survive
    /// the load. The settings UI writes every preference into the
    /// `[preferences]` map, and integrations resolve `${VAR}` from that map, so
    /// a map that arrives empty means every credential typed into Settings is
    /// silently forgotten on restart.
    #[test]
    fn load_config_applies_persisted_preferences() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("holon.toml"),
            "[preferences]\n\"shopping.list_url\" = \"https://shop.example/c/tok-SYNTHETIC/api\"\n\"ui.theme\" = \"dracula\"\n",
        )
        .unwrap();

        let (traced, _, _) = load_config(dir.path(), HolonConfig::default())
            .expect("load_config must succeed for a valid config");
        let prefs = traced.into_inner().preferences;

        assert_eq!(
            prefs
                .get(&PrefKey::new("shopping.list_url"))
                .and_then(|v| v.as_str()),
            Some("https://shop.example/c/tok-SYNTHETIC/api"),
            "the persisted preference must survive the desktop boot load. whole map: {prefs:?}"
        );
        assert_eq!(
            prefs
                .get(&PrefKey::new("ui.theme"))
                .and_then(|v| v.as_str()),
            Some("dracula"),
            "a dotted key must not be split into nested tables. whole map: {prefs:?}"
        );
    }

    /// A key written in both shapes has no defensible winner — which value the
    /// app ran on would depend on map iteration order, and for a credential
    /// that is two different secrets.
    #[test]
    fn a_preference_set_in_both_shapes_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("holon.toml"),
            "[preferences]\n\"shopping.list_url\" = \"https://a.example/1\"\n\n[preferences.shopping]\nlist_url = \"https://b.example/2\"\n",
        )
        .unwrap();

        let err = load_config(dir.path(), HolonConfig::default())
            .expect_err("a key set twice must not load")
            .to_string();
        // Two separate claims, because `toml` wraps a custom deserializer error
        // in its own span rendering: that the refusal came from the preference
        // probe, and that the prose inside it names the key and both values.
        assert!(
            err.contains(crate::preferences::DUPLICATE_PREFERENCE_KEY),
            "the refusal must carry the probe's marker, not be a generic parse failure: {err}"
        );
        assert!(
            err.contains(
                "preference \"shopping.list_url\" is set twice in holon.toml — once as a dotted \
                 key and once as a nested table, with values \"https://a.example/1\" and \
                 \"https://b.example/2\". Keep one of the two."
            ),
            "the error must name the offending key and both values, as prose: {err}"
        );
    }

    /// A `[preferences]` that is not a table is a shape error, not a key
    /// complaint. The probe must not claim it: premortem describes it with the
    /// file/line tracing the probe does not have.
    #[test]
    fn a_malformed_preferences_table_is_left_to_premortem() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("holon.toml"), "preferences = 5\n").unwrap();

        let err = load_config(dir.path(), HolonConfig::default())
            .expect_err("a non-table preferences value must not load")
            .to_string();
        assert!(
            err.contains("Config errors"),
            "premortem must be the one to report it, not the probe: {err}"
        );
    }

    /// MOBILE boot path: a malformed preference key must come back as an error
    /// the caller can report, not abort the process from inside a deserializer.
    #[test]
    fn load_runtime_returns_err_for_an_invalid_preference_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("holon.toml"),
            "[preferences]\n\"not a key\" = \"x\"\n",
        )
        .unwrap();

        let err = HolonConfig::load_runtime(dir.path())
            .expect_err("an invalid preference key must not load")
            .to_string();
        assert!(
            err.contains("Failed to parse"),
            "the error must name the file it could not parse: {err}"
        );
    }

    /// MOBILE boot path regression (dogfood 2026-07-19): mobile built its
    /// `HolonConfig` from `::default()`, so a `ui.theme` persisted by the
    /// settings UI was ignored on restart (booted `holonLight`). The boot
    /// config must read the persisted `ui.theme`, while platform-resolved
    /// paths and the mobile CRDT opt-in still override.
    #[test]
    fn mobile_boot_applies_persisted_ui_theme() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("holon.toml"), "[ui]\ntheme = \"dracula\"\n").unwrap();

        let config = HolonConfig::load_runtime_with_platform_overrides(
            dir.path(),
            Some(PathBuf::from("/data/holon.db")),
            None,
            true,
        )
        .expect("valid config");

        assert_eq!(
            config.ui.theme.as_deref(),
            Some("dracula"),
            "mobile boot must apply the persisted ui.theme, not reset to default"
        );
        assert_eq!(
            config.db_path,
            Some(PathBuf::from("/data/holon.db")),
            "platform-resolved db_path must still override"
        );
        assert_eq!(
            config.crdt.enabled,
            Some(true),
            "mobile CRDT opt-in must still apply"
        );
    }

    /// First-run mobile boot (no persisted file yet) must NOT fail and must
    /// land on the built-in default theme (`ui.theme == None` → default
    /// downstream).
    #[test]
    fn mobile_boot_first_run_defaults_theme_and_keeps_overrides() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!dir.path().join("holon.toml").exists());

        let config = HolonConfig::load_runtime_with_platform_overrides(
            dir.path(),
            None,
            Some(PathBuf::from("/vault")),
            true,
        )
        .expect("first run is not an error");

        assert_eq!(
            config.ui.theme, None,
            "no persisted theme → default downstream"
        );
        assert_eq!(config.vault.root, Some(PathBuf::from("/vault")));
        assert_eq!(config.crdt.enabled, Some(true));
    }

    /// A PRESENT but malformed config file is NOT first run — it must fail loud
    /// (surface the parse error), never silently fall back to defaults.
    #[test]
    fn malformed_config_fails_loud() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("holon.toml"),
            "this is = = not valid toml [[[\n",
        )
        .unwrap();

        let result = load_config(dir.path(), HolonConfig::default());
        let err = result.expect_err("malformed config must fail loud, not fall back to defaults");
        assert!(
            err.to_string().contains("Config errors"),
            "error must surface the config parse failure: {err}"
        );
    }

    /// The shipped desktop default enables the CRDT layer, the same value
    /// mobile force-applies at its boot seam. Without it a desktop
    /// instance registers no `LoroModule`, so `tree.share_subtree` has no
    /// provider and a desktop→phone share is impossible until the user finds a
    /// config key nothing points them at. SqlOnly stays reachable as an
    /// explicit opt-out (`crdt.enabled = false`), never as the default.
    #[test]
    fn desktop_default_enables_crdt() {
        assert!(
            HolonConfig::default().crdt_enabled(),
            "the built-in default must enable the CRDT layer — sharing depends on it"
        );
    }

    /// First run: no `holon.toml` on disk. The resolved default must be the
    /// same one `HolonConfig::default()` carries, not a second default that
    /// only the file-absent path sees.
    #[test]
    fn first_run_with_no_config_file_enables_crdt() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!dir.path().join("holon.toml").exists());

        let config = HolonConfig::load_runtime(dir.path()).expect("first run is not an error");
        assert!(
            config.crdt_enabled(),
            "a first-run desktop boot must resolve CRDT enabled"
        );
    }

    /// The opt-out is still an opt-out: an explicit `false` wins over the
    /// default.
    #[test]
    fn explicit_false_still_disables_crdt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("holon.toml"), "[crdt]\nenabled = false\n").unwrap();

        let config = HolonConfig::load_runtime(dir.path()).expect("valid config");
        assert!(
            !config.crdt_enabled(),
            "`crdt.enabled = false` must still select SqlOnly — it is the documented opt-out"
        );
    }

    /// The clap `Command` built from `HolonConfig` must have unique argument
    /// ids across ALL flattened sub-structs. clap derive uses the FIELD NAME as
    /// the arg id (not the `long` rename), so two flattened fields both named
    /// `enabled` (`CrdtPreferences.enabled` + `McpConfig.enabled`) collide and
    /// clap `debug_assert`s at Command-build time — i.e. every CLI parse
    /// (including `--help`) panics on launch. cargo check and struct-only DI
    /// tests cannot see this (it is a runtime assert on the built Command), so
    /// this is the guard for it — and for the NEXT flattened `enabled` too.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn clap_command_arg_ids_are_unique() {
        use clap::CommandFactory;
        HolonConfig::command().debug_assert();
    }

    /// `--mcp-enabled false` must land in `mcp.enabled` (proves the flag is
    /// wired to the field, not just id-deconflicted).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn clap_mcp_enabled_flag_parses_into_field() {
        use clap::Parser;
        let cfg = HolonConfig::try_parse_from(["holon", "--mcp-enabled", "false"])
            .expect("parse must succeed");
        assert_eq!(cfg.mcp.enabled, Some(false));
        assert!(!cfg.mcp_enabled(), "--mcp-enabled false must disable");

        let cfg_on = HolonConfig::try_parse_from(["holon", "--mcp-enabled", "true"])
            .expect("parse must succeed");
        assert_eq!(cfg_on.mcp.enabled, Some(true));
        assert!(cfg_on.mcp_enabled());
    }

    /// Env parse + absent-default, in ONE test. `HOLON_MCP_ENABLED` is a
    /// process-global mutated here; splitting the env assertion from the absent
    /// assertion lets the two run in parallel and the "absent" parse observe
    /// the env test's half-set var (`Some(false)` instead of `None`).
    /// Keeping both in a single test is the only serialization that holds —
    /// this is the sole test that touches `HOLON_MCP_ENABLED`, and
    /// explicit-flag tests override env so they are unaffected regardless
    /// of ordering.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn clap_mcp_enabled_env_and_absent_default() {
        use clap::Parser;

        // Absent flag/env → None, and `mcp_enabled()` defaults to TRUE
        // (opt-out). Asserted BEFORE any env mutation.
        let absent = HolonConfig::try_parse_from(["holon"]).expect("parse must succeed");
        assert_eq!(absent.mcp.enabled, None, "absent flag → None");
        assert!(absent.mcp_enabled(), "absent → default enabled (TRUE)");

        // `HOLON_MCP_ENABLED=false` (env) must land in `mcp.enabled`.
        unsafe {
            std::env::set_var("HOLON_MCP_ENABLED", "false");
        }
        let from_env = HolonConfig::try_parse_from(["holon"]).expect("parse must succeed");
        unsafe {
            std::env::remove_var("HOLON_MCP_ENABLED");
        }
        assert_eq!(
            from_env.mcp.enabled,
            Some(false),
            "HOLON_MCP_ENABLED=false must disable via env"
        );
        assert!(!from_env.mcp_enabled());
    }

    /// HYP-5: a pre-rename `[orgmode]` section must fail loud with a migration
    /// hint, not silently deserialize to defaults (wrong vault root, no error).
    #[test]
    #[should_panic(expected = "renamed")]
    fn stale_orgmode_section_fails_loud() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("holon.toml"),
            "[orgmode]\nroot_directory = \"/org\"\n",
        )
        .unwrap();
        HolonConfig::load_runtime(dir.path()).expect("valid config");
    }
}

#[cfg(all(test, unix))]
mod holon_toml_link_pbt {
    use proptest::prelude::*;

    use super::*;

    /// A config dir whose `holon.toml` is a link, through `hops` more links,
    /// to `real.toml` that does not exist; its directory may be missing too.
    #[derive(Debug, Clone)]
    struct DanglingLink {
        absolute: bool,
        hops: usize,
        target_dir_exists: bool,
    }

    fn dangling_link() -> impl Strategy<Value = DanglingLink> {
        (any::<bool>(), 0..3usize, any::<bool>()).prop_map(|(absolute, hops, target_dir_exists)| {
            DanglingLink {
                absolute,
                hops,
                target_dir_exists,
            }
        })
    }

    fn build(l: &DanglingLink) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cfg");
        std::fs::create_dir(&cfg).unwrap();
        let real_dir = dir.path().join("real");
        if l.target_dir_exists {
            std::fs::create_dir(&real_dir).unwrap();
        }
        let target = real_dir.join("real.toml");
        // `next` is the link text as seen from `dir`; the hops live in `dir`.
        let mut next = if l.absolute {
            target.clone()
        } else {
            PathBuf::from("real/real.toml")
        };
        for hop in 0..l.hops {
            let name = format!("hop{hop}.toml");
            std::os::unix::fs::symlink(&next, dir.path().join(&name)).unwrap();
            next = if l.absolute {
                dir.path().join(&name)
            } else {
                PathBuf::from(&name)
            };
        }
        if !l.absolute {
            next = PathBuf::from("..").join(next);
        }
        std::os::unix::fs::symlink(&next, cfg.join("holon.toml")).unwrap();
        (dir, cfg, target)
    }

    proptest! {
        #[test]
        fn save_config_keeps_a_dangling_link_or_refuses(l in dangling_link()) {
            let (_dir, cfg, target) = build(&l);
            let result = save_config(&cfg, &HolonConfig::default());
            let still_link = std::fs::symlink_metadata(cfg.join("holon.toml")).unwrap().file_type().is_symlink();
            prop_assert!(still_link, "{l:?}: save_config replaced the link ({result:?})");
            if result.is_err() {
                prop_assert!(!target.exists(), "{l:?}: refused save wrote {}", target.display());
            }
        }

        #[test]
        fn boot_survives_a_dangling_holon_toml_link(l in dangling_link()) {
            let (_dir, cfg, _target) = build(&l);
            let result = load_config(&cfg, HolonConfig::default());
            prop_assert!(result.is_ok(), "{l:?}: boot aborts: {:#}", result.err().unwrap());
        }
    }
}
