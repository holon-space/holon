//! Turso DI wiring for the frontend session (relocated from
//! `holon-frontend::frontend_module` in storage de-leak Stage 6).
//!
//! `FrontendInjectorExt::add_frontend()` registers all frontend-specific
//! services (ThemeRegistry, conditional modules, FrontendSession factory)
//! so that callers can `injector.resolve_async::<FrontendSession>().await`.
//!
//! **Relationship to the PBT `CapMap` (ADR 0019 §5) — NESTED, not parallel.**
//! This `fluxdi` wiring *assembles the real application*. The PBT composition
//! spine (`holon_pbt_core::composition::CapMap`) is a capability-*disclosure
//! facade* that wraps a fluxdi-assembled app: the headless PBT host boots this
//! exact wiring via `new_from_config_with_di` and exposes the result as
//! `Sut*`/`Ref*` capabilities. `CapMap` does NOT duplicate this wiring, and
//! prod does NOT boot through `CapMap`. The two DI containers must stay
//! separate — see ADR 0019 (do-not-unify).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use anyhow::Result;
use fluxdi::Injector;
use fluxdi::Module;
use fluxdi::ModuleLifecycleFuture;
use fluxdi::Provider;
use fluxdi::Shared;
use holon::api::BackendEngine;
use holon::di::DbHandleProvider;
use holon_core::CrudAuthority;
use holon_core::OperationProvider;
use holon_frontend::FrontendSession;
use holon_frontend::SessionParts;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::platform::BootDisclosure;
use holon_frontend::platform::BootStep;
use holon_frontend::platform::PlatformCapabilities;
use holon_frontend::preferences::PrefKey;
use holon_frontend::preferences::{self};
use holon_frontend::render_services::register_render_services;
#[cfg(not(target_arch = "wasm32"))]
use holon_frontend::starting::StartStep;
use holon_frontend::theme;
use holon_loro::LoroBlockOperations;
use holon_loro::PublishErrorTracker;
use holon_loro_wiring::EventInfraModule;
use holon_loro_wiring::LoroConfig;
use holon_loro_wiring::LoroModule;
#[cfg(not(target_arch = "wasm32"))]
use holon_loro_wiring::loro_module::JoinAtStart;

use crate::file_sync::FileSyncStarted;
use crate::mcp_integrations::IntegrationSupervisor;

/// Configuration directory path, stored in DI.
#[derive(Clone, Debug)]
pub struct ConfigDir(pub PathBuf);

/// Preference keys locked by CLI/env (read-only in UI), stored in DI.
#[derive(Clone, Debug)]
pub struct LockedKeys(pub HashSet<PrefKey>);

/// Extension trait for registering all frontend services in DI.
pub trait FrontendInjectorExt {
    /// Register all frontend services.
    ///
    /// After calling this, `injector.resolve_async::<FrontendSession>()`
    /// returns a fully initialized session with all conditional modules
    /// wired.
    fn add_frontend(
        &self,
        holon_config: HolonConfig,
        session_config: SessionConfig,
        config_dir: PathBuf,
        locked_keys: HashSet<PrefKey>,
    ) -> Result<()>;
}

impl FrontendInjectorExt for Injector {
    // arch-gap: PN-DI-READS
    fn add_frontend(
        &self,
        holon_config: HolonConfig,
        session_config: SessionConfig,
        config_dir: PathBuf,
        locked_keys: HashSet<PrefKey>,
    ) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let vault = self
                .try_resolve::<crate::vault_lock::SessionVault>()
                .map_err(|e| {
                    anyhow::anyhow!(
                        "add_frontend: the composition must acquire and register its \
                         SessionVault before it opens the DB: {e}"
                    )
                })?;
            vault.assert_holds(holon_config.vault.root.as_deref());
        }

        let db_path = holon_config.resolve_db_path(&config_dir);

        // Ledger of which boot steps this assembly actually performs. Steps
        // that a `#[cfg]` compiles out — or that the hand-mirrored worker
        // assembly never had — are warned about by `finish()` at the end of the
        // session factory, so a silently missing feature becomes a startup log
        // line.
        let disclosure = BootDisclosure::new(PlatformCapabilities::current());

        // Lets a legacy-loro-state rejection name this process's actual files.
        holon_loro::mergeable_child::disclose_migration_paths(
            holon_loro::mergeable_child::MigrationPaths {
                db_path: db_path.clone(),
                crdt_storage_dir: holon_config.resolve_crdt_storage_dir(&config_dir),
            },
        );

        // Register configs as singletons (pre-wrap in Arc for non-Clone types)
        let holon_config_arc: Shared<HolonConfig> = Shared::new(holon_config.clone());
        self.provide::<HolonConfig>(Provider::root({
            let c = holon_config_arc;
            move |_| c.clone()
        }));
        let session_config_arc: Shared<SessionConfig> = Shared::new(session_config.clone());
        self.provide::<SessionConfig>(Provider::root({
            let c = session_config_arc;
            move |_| c.clone()
        }));
        self.provide::<ConfigDir>(Provider::root({
            let d = config_dir.clone();
            move |_| Shared::new(ConfigDir(d.clone()))
        }));
        self.provide::<LockedKeys>(Provider::root({
            let k = locked_keys.clone();
            move |_| Shared::new(LockedKeys(k.clone()))
        }));

        // Boot-ordering gate for provider syncs. Starts `DeferredUntilScan`;
        // the `post_ready` scan barrier opens it once the org initial scan has
        // finished, so MCP/provider syncs never contend with boot ingest on the
        // serialized DatabaseActor.
        self.provide::<holon_core::SyncGate>(Provider::root({
            let gate = holon_core::SyncGate::new();
            move |_| Shared::new(gate.clone())
        }));

        self.provide::<holon_loro_wiring::ProjectionGate>(Provider::root(|_| {
            Shared::new(holon_loro_wiring::ProjectionGate(
                holon_core::SyncGate::new(),
            ))
        }));

        for note in &session_config.boot_notes {
            self.resolve::<Arc<holon_conditions::ConditionBus>>()
                .emit(note.clone());
        }

        // The secrets setting, read ONCE for the session: every store below
        // derives from it, so a fixture session over a temp vault never files a
        // secret — integration, device key, or share — in the login keychain.
        // A fixture asking for the in-memory stores gets a banner with them,
        // because a credential field that saves nothing must say so. On the
        // platform keychain `session_secret_store` stays `None`, which is what
        // `FrontendSession` binds for itself and what every in-process test
        // fixture overrides.
        #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
        let mut session_secret_store: Option<Arc<dyn holon_secrets::KeychainStore>> = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let secrets = holon_secrets::SecretsBackend::from_env(&config_dir)?;
            let store: Arc<dyn holon_secrets::KeychainStore> = secrets
                .store(holon_secrets::INTEGRATION_SECRET_SERVICE)
                .into();
            if let Some(disclosure) = secrets.disclosure() {
                self.resolve::<Arc<holon_conditions::ConditionBus>>().emit(
                    holon_conditions::Condition {
                        subject: "secrets".to_string(),
                        reason: holon_conditions::ConditionKind::SecretsHeldInMemory {
                            why: disclosure.headline.clone(),
                            seed_path: disclosure.seed_path.clone(),
                        },
                    },
                );
                session_secret_store = Some(store.clone());
            }
            self.provide::<dyn holon_secrets::KeychainStore>(Provider::root(move |_| {
                store.clone()
            }));
            let device_store: Arc<dyn holon_secrets::KeychainStore> =
                secrets.store(holon_secrets::DEVICE_KEY_SERVICE).into();
            self.provide::<holon_secrets::DeviceKeychain>(Provider::root(move |_| {
                Shared::new(holon_secrets::DeviceKeychain(device_store.clone()))
            }));
            let share_credentials = Shared::new(
                holon_loro::share_credentials::ShareCredentials::with_stores(
                    secrets
                        .store(holon_loro::share_credentials::SHARE_CAPABILITY_SERVICE)
                        .into(),
                    holon_loro::owner_identity::OwnerCustody::with_keychain(
                        secrets
                            .store(holon_loro::owner_identity::OWNER_KEYCHAIN_SERVICE)
                            .into(),
                        holon_loro::owner_identity::FOUNDING_DEVICE_ACCOUNT,
                    ),
                ),
            );
            self.provide::<holon_loro::share_credentials::ShareCredentials>(Provider::root(
                move |_| share_credentials.clone(),
            ));
        }

        // ThemeRegistry + PreferenceDefs
        let post_write_hook = holon_config.hooks.post_org_write.clone();

        let theme_registry = theme::ThemeRegistry::load(None);
        let mut preference_defs = preferences::define_preferences(&theme_registry);
        // A connection a user installed names its own credentials, so its
        // fields cannot be a compile-time list. Appended here, where the
        // integrations directory is already known, so the schema the settings
        // surface renders covers every connection this boot can run.
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = holon_config.resolve_mcp_integrations_dir(&config_dir) {
            preference_defs.extend(preferences::introduced_secret_preferences(
                &crate::introduced_secrets::introduced_secret_fields(&dir),
            ));
        }
        // Two secret keys folding onto one keychain account means one
        // connection authenticates with the other's credential. Bundled keys
        // are checked by a test; an introduced connection's are data, so the
        // check has to run at boot.
        preferences::assert_secret_accounts_are_distinct(&preference_defs)?;
        self.provide::<theme::ThemeRegistry>(Provider::root({
            let tr = Shared::new(theme_registry);
            move |_| tr.clone()
        }));
        self.provide::<Vec<preferences::PreferenceDef>>(Provider::root({
            let pd = Shared::new(preference_defs);
            move |_| pd.clone()
        }));
        disclosure.performed(BootStep::ThemeAndPreferences);

        // UiInfo
        self.provide::<holon_api::UiInfo>(Provider::root({
            let ui = session_config.ui_info.clone();
            move |_| Shared::new(ui.clone())
        }));
        disclosure.performed(BootStep::UiInfo);

        // Conditional modules
        let orgmode_root = holon_config.vault.root.clone();
        // Read before the vault branch consumes `orgmode_root`: the guard
        // bindings at the end of this function need to know which guards the
        // vault branch bound (SEC-bound.a).
        let vault_wired = orgmode_root.is_some();
        let loro_enabled = holon_config.crdt_enabled();
        let loro_storage_dir = holon_config.crdt.storage_dir.clone();
        // Derived ONCE and reused for both LoroConfig and the epoch guard's
        // durable-state descriptor, so the guard always protects/wipes the dir
        // Loro actually writes.
        let loro_dir = loro_storage_dir
            .clone()
            .or_else(|| orgmode_root.as_ref().map(|r| r.join(".loro")))
            .unwrap_or_else(|| db_path.parent().unwrap_or(&db_path).join(".loro"));

        // Model.md invariant 10: consolidator handover is an epoch, not a
        // runtime lookup. Fail loud if a durable vault was consolidated by a
        // different mode than the one configured now (escape hatch:
        // HOLON_CONSOLIDATOR_MIGRATE=1). The identity comes from the same
        // SessionCapabilities pin the rest of the session uses; each component
        // describes its own durable footprint.
        #[cfg(not(target_arch = "wasm32"))]
        let joins;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let configured =
                holon_api::capability::SessionCapabilities::detect_and_pin(loro_enabled)
                    .consolidator_id();
            let turso_state = holon_turso::durable_state::TursoDurableState::new(&db_path);
            let loro_state =
                holon_loro::durable_state::LoroDurableState::new(&loro_dir, loro_enabled);
            // Marker home: next to the durable db, or (ephemeral db + durable
            // CRDT) next to the CRDT dir — it must survive the migrate wipe.
            let marker_dir = holon_turso::durable_state::instance_state_root(&db_path)
                .or_else(|| loro_dir.parent().map(|p| p.join(".holon")));
            crate::consolidator_epoch::guard_consolidator_epoch(
                marker_dir.as_deref(),
                &configured,
                &[&turso_state, &loro_state],
            )?;
            disclosure.performed(BootStep::ConsolidatorEpochGuard);
            // The join itself discloses a marker that cannot be read.
            joins = loro_enabled
                && matches!(
                    holon_loro::pairing_swap::read_marker(&loro_dir),
                    Ok(Some(_))
                );
            if joins {
                session_config.starting.runs(StartStep::Joining);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let mcp_integrations_dir = holon_config.resolve_mcp_integrations_dir(&config_dir);

        // Event infrastructure (needed by Loro and OrgMode)
        if loro_enabled || orgmode_root.is_some() {
            EventInfraModule
                .configure(self)
                .map_err(|e| anyhow::anyhow!("Failed to register EventInfraModule: {}", e))?;
        }

        // SqlOnly is a deliberate mode, and the entities it drops must say so.
        // `LoroShareBackend` serves `tree` only inside the branch below, so
        // with the layer off `tree.share_subtree` would otherwise fail as a
        // bare missing registration — indistinguishable from a broken build.
        if !loro_enabled {
            tracing::warn!(
                "[wiring] CRDT layer disabled (crdt.enabled = false) — sharing and offline merge \
                 are unavailable in this session"
            );
            self.provide::<holon::api::operation_dispatcher::UnavailableEntities>(Provider::root(
                |_| {
                    Shared::new(holon::api::operation_dispatcher::UnavailableEntities::new(
                        [
                            (
                                holon_loro::loro_share_backend::TREE_ENTITY,
                                "the CRDT layer is off (`crdt.enabled = false`); sharing needs it"
                                    .to_string(),
                            ),
                            (
                                "device",
                                "the CRDT layer is off (`crdt.enabled = false`); pairing a second \
                                 device replicates Loro documents, so it needs it"
                                    .to_string(),
                            ),
                        ],
                    ))
                },
            ));
        }

        // Loro CRDT (must be before OrgMode so OrgMode can detect it)
        if loro_enabled {
            let loro_dir = loro_dir.clone();
            let loro_peer_id = session_config.loro_peer_id;
            self.provide::<LoroConfig>(Provider::root(move |_| {
                Shared::new(LoroConfig::new(loro_dir.clone()).with_peer_id(loro_peer_id))
            }));
            LoroModule
                .configure(self)
                .map_err(|e| anyhow::anyhow!("Failed to register LoroModule: {}", e))?;

            // BlockCellRegistry is registered by LoroModule above; no
            // additional registration needed here. Installing it on a
            // `ReactiveEngine` is a separate step through
            // [`crate::install_block_cell_registry`] — one function, so a
            // harness cannot boot a subtly different frontend than production.
            // Installers today: the TUI and the headless PBT slice. The GPUI
            // app does NOT (D113.a) — neither at start-up nor on MCP reset — so
            // its keystrokes take the on-blur funnel.

            // Loro-backed alias registrar (doc_id ↔ path). The file
            // sync resolves `dyn AliasRegistrar` from DI; in the Turso
            // container the Loro module owns the doc store, so the registrar is
            // derived from `LoroBlockOperations` here at the composition root
            // (only the wiring crate may name a concrete backend) —
            // holon-orgmode stays storage-agnostic.
            self.provide::<dyn holon_filesystem::AliasRegistrar>(Provider::root(|resolver| {
                let ops = resolver.resolve::<LoroBlockOperations>();
                Arc::new(crate::loro_seams::LoroAliasRegistrar {
                    doc_store: ops.shared_doc_store(),
                }) as Arc<dyn holon_filesystem::AliasRegistrar>
            }));

            // Block-CRUD authority: when Loro is enabled it owns block CRUD
            // (the source of truth the SQL projection mirrors), so register the
            // Loro provider as the `CrudAuthority`. The org file-sync wiring
            // resolves this marker to pick the authority without naming a
            // concrete backend (SqlOnly registers none and falls back to its
            // local SQL provider).
            self.provide::<CrudAuthority>(Provider::root(|resolver| {
                let ops = resolver.resolve::<LoroBlockOperations>();
                Shared::new(CrudAuthority(ops as Arc<dyn OperationProvider>))
            }));
        }

        // wasm32 has no vault, hence no read-only document.
        #[cfg(target_arch = "wasm32")]
        self.provide::<dyn holon_core::WriteTierAuthority>(Provider::root(|_| {
            Arc::new(holon_core::NoReadOnlyDocuments) as Arc<dyn holon_core::WriteTierAuthority>
        }));

        // OrgMode (native-only — holon-orgmode uses tokio::fs + tokio::process)
        #[cfg(not(target_arch = "wasm32"))]
        if orgmode_root.is_none() {
            disclosure.absent_by_config(BootStep::OrgModeIngest, "no vault root configured");
            // No vault means no file formats, so no document is read-only.
            self.provide::<dyn holon_core::WriteTierAuthority>(Provider::root(|_| {
                Arc::new(holon_core::NoReadOnlyDocuments) as Arc<dyn holon_core::WriteTierAuthority>
            }));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(root) = orgmode_root {
            use holon_orgmode::di::OrgModeConfig;

            use crate::turso_seams::OrgModeModule;

            // Ensure the org root exists on the real disk so the config-time
            // canonicalize below resolves. The default-document
            // seeding happens later through the FileSystem port (ADR 0011) —
            // see `seed_assets` and OrgModeModule's factory. "index.org" is
            // deliberately excluded from the sidebar query, so the seed uses
            // a different filename (notes.org).
            if !root.exists() {
                std::fs::create_dir_all(&root).map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to create org root directory {}: {e}",
                        root.display()
                    )
                })?;
            }

            let mut org_config = OrgModeConfig::new(root);
            org_config.post_write_hook = post_write_hook;
            org_config.seed_assets = holon_frontend::DEFAULT_ASSETS
                .iter()
                .map(|a| (a.filename.to_string(), a.content.to_string()))
                .collect();
            self.provide::<OrgModeConfig>(Provider::root(move |_| Shared::new(org_config.clone())));

            // The vault's file formats. Org is the one built in — it is read
            // AND written, and its renderer is the write leg. Every other
            // format arrives as a bundled sidecar plus a wasm guest, so
            // nothing in Rust names cooklang. The markdown adapters are
            // deliberately NOT here: both claim `md`, which the registry
            // refuses at construction until a vault-flavor discriminator picks
            // between them (D56.a).
            let mut adapters: Vec<std::sync::Arc<dyn holon_core::file_format::FileFormatAdapter>> =
                vec![std::sync::Arc::new(
                    holon_orgmode::file_format::OrgFormatAdapter::new(),
                )];
            for plugin in holon_plugin_host::PluginFormatAdapter::bundled(
                holon_plugin_host::PluginLimits::default(),
            )
            .map_err(|e| anyhow::anyhow!("bundled vault format plugins: {e:#}"))?
            {
                adapters.push(std::sync::Arc::new(plugin));
            }
            let formats = std::sync::Arc::new(
                holon_core::FormatRegistry::new(adapters)
                    .map_err(|e| anyhow::anyhow!("vault format registry: {e}"))?,
            );
            self.provide::<holon_core::FormatRegistry>(Provider::root(move |_| formats.clone()));

            // Which documents the formats above refuse to write. The file
            // sync fills it as it records each document's home; the
            // operation dispatcher's write-tier gate reads it.
            self.provide::<Arc<holon_core::ReadOnlyDocuments>>(Provider::root(|_| {
                Shared::new(Arc::new(holon_core::ReadOnlyDocuments::new()))
            }));
            self.provide::<dyn holon_core::WriteTierAuthority>(Provider::root(|resolver| {
                let documents = resolver.resolve::<Arc<holon_core::ReadOnlyDocuments>>();
                let bus = resolver.resolve::<Arc<holon_conditions::ConditionBus>>();
                Arc::new(crate::read_only_format_gate::ReadOnlyFormatGate::new(
                    (*documents).clone(),
                    (*bus).clone(),
                )) as Arc<dyn holon_core::WriteTierAuthority>
            }));

            OrgModeModule
                .configure(self)
                .map_err(|e| anyhow::anyhow!("Failed to register OrgModeModule: {}", e))?;
            disclosure.performed(BootStep::OrgModeIngest);
        }

        // MCP integrations (native-only). External providers (Todoist, etc.)
        // are configured here from `{config_dir}/integrations/*.yaml`.
        #[cfg(not(target_arch = "wasm32"))]
        if mcp_integrations_dir.is_none() {
            disclosure.absent_by_config(
                BootStep::McpIntegrations,
                "no MCP integrations directory configured",
            );
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref dir) = mcp_integrations_dir {
            let module = crate::mcp_integrations::McpIntegrationsModule::from_dir(dir, &config_dir);
            module
                .configure(self)
                .map_err(|e| anyhow::anyhow!("Failed to register McpIntegrationsModule: {}", e))?;
            disclosure.performed(BootStep::McpIntegrations);
        }

        // FrontendSession factory — resolves all dependencies from DI
        #[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
        let wait_for_ready = session_config.wait_for_ready;
        #[cfg(not(target_arch = "wasm32"))]
        let starting = session_config.starting.clone();
        let disclosure = disclosure.clone();
        self.provide::<FrontendSession>(Provider::root_async(move |resolver| {
            let disclosure = disclosure.clone();
            #[cfg(not(target_arch = "wasm32"))]
            let starting = starting.clone();
            let session_secret_store = session_secret_store.clone();
            use tracing::Instrument;
            async move {
                tracing::info!("[FrontendSession] factory: entering");
                let engine = async { resolver.resolve_async::<BackendEngine>().await }
                    .instrument(tracing::info_span!(
                        "di.factory.FrontendSession.resolve_engine"
                    ))
                    .await;
                tracing::info!("[FrontendSession] factory: BackendEngine resolved");

                // Say what the open did to the database files.
                let opened = resolver.resolve::<holon::storage::db_open::BootOpenOutcome>();
                for change in &opened.0.0 {
                    use holon::storage::db_open::OpenChange;
                    let reason = match change {
                        OpenChange::MovedAside { reason, backup } => {
                            holon_conditions::ConditionKind::DatabaseMovedAside {
                                reason: reason.clone(),
                                backup: backup.display().to_string(),
                            }
                        }
                        OpenChange::OwnedStateKept {
                            backup,
                            kept,
                            cleared,
                        } => holon_conditions::ConditionKind::DatabaseOwnedStateKept {
                            backup: backup.display().to_string(),
                            kept: kept
                                .iter()
                                .map(|(table, rows)| format!("{table}: {rows} rows"))
                                .collect(),
                            cleared: cleared.iter().map(|what| what.to_string()).collect(),
                        },
                        OpenChange::OwnedStateLost { backup, kinds, why } => {
                            holon_conditions::ConditionKind::DatabaseOwnedStateLost {
                                backup: backup.display().to_string(),
                                kinds: kinds.iter().map(|what| what.to_string()).collect(),
                                why: why.clone(),
                            }
                        }
                        OpenChange::LogMovedAside { reason, backup } => {
                            holon_conditions::ConditionKind::DatabaseLogMovedAside {
                                reason: reason.clone(),
                                backup: backup.display().to_string(),
                            }
                        }
                        OpenChange::CoordinationFileMovedAside { reason, backup } => {
                            holon_conditions::ConditionKind::DatabaseCoordinationFileMovedAside {
                                reason: reason.clone(),
                                backup: backup.display().to_string(),
                            }
                        }
                        OpenChange::ViewsDropped { reason, views } => {
                            holon_conditions::ConditionKind::DatabaseViewsDropped {
                                reason: reason.clone(),
                                views: views.clone(),
                            }
                        }
                        OpenChange::NotRenewed { why } => {
                            holon_conditions::ConditionKind::DatabaseNotRenewed { why: why.clone() }
                        }
                        OpenChange::LockWaited { waited_ms } => {
                            holon_conditions::ConditionKind::DatabaseLockWaited {
                                waited_ms: *waited_ms,
                            }
                        }
                    };
                    let bus = resolver.resolve::<Arc<holon_conditions::ConditionBus>>();
                    bus.emit(holon_conditions::Condition {
                        subject: "database".to_string(),
                        reason,
                    });
                }

                // D116.a: undo does not survive a restart. The engine cleared
                // the previous session's journal as it read it; disclose that,
                // because a person who typed before the restart would otherwise
                // press cmd-z and get nothing with no explanation.
                let discarded = engine.undo_entries_discarded_at_boot();
                if discarded > 0 {
                    let bus = resolver.resolve::<Arc<holon_conditions::ConditionBus>>();
                    bus.emit(holon_conditions::Condition {
                        subject: "undo".to_string(),
                        reason: holon_conditions::ConditionKind::UndoHistoryClearedAtBoot {
                            entries: discarded,
                        },
                    });
                }

                // The text half of the user's one undo stack (D115.A). Only a
                // CRDT session has one; on SqlOnly the journal replays inverse
                // operations for everything, which is why undo keeps working
                // there at all.
                if let Ok(store) = resolver.try_resolve::<holon_loro::LoroDocumentStore>() {
                    // A HANDLE, not the manager: the manager does not exist at
                    // boot and must not, because a Loro subscriber on the
                    // ingest path costs roughly double the vault-scale wall
                    // time. The first editor cell arms it; this resolves it
                    // whenever the journal asks.
                    let delegate: std::sync::Arc<dyn holon_core::TextUndoDelegate> =
                        std::sync::Arc::new(holon_loro::LazyTextUndo::new((*store).clone()));
                    engine
                        .install_text_undo(delegate)
                        .expect("the text-undo delegate is installed exactly once per session");
                    tracing::info!("[FrontendSession] factory: text-undo delegate installed");
                }

                // Integrations connect in the background; each one installs its
                // tables, hooks and operations into this engine when it
                // connects.
                #[cfg(not(target_arch = "wasm32"))]
                async {
                    match resolver.try_resolve_async::<IntegrationSupervisor>().await {
                        Ok(supervisor) => {
                            supervisor.start(engine.clone()).await;
                            disclosure.performed(BootStep::McpFdwTables);
                        }
                        Err(e) if e.kind == fluxdi::ErrorKind::ServiceNotProvided => disclosure
                            .absent_by_config(
                                BootStep::McpFdwTables,
                                "no MCP integration supervisor in this container",
                            ),
                        Err(e) => disclosure.failed(BootStep::McpFdwTables, e),
                    }
                }
                .instrument(tracing::info_span!(
                    "di.factory.FrontendSession.start_integration_supervisor"
                ))
                .await;

                // An unregistered tracker is the plain case; a fresh one then
                // records this session's publish failures.
                let error_tracker: PublishErrorTracker =
                    match resolver.try_resolve::<PublishErrorTracker>() {
                        Ok(tracker) => {
                            disclosure.performed(BootStep::PublishErrorTracker);
                            (*tracker).clone()
                        }
                        Err(e) if e.kind == fluxdi::ErrorKind::ServiceNotProvided => {
                            disclosure.performed(BootStep::PublishErrorTracker);
                            PublishErrorTracker::new()
                        }
                        Err(e) => {
                            disclosure.failed(BootStep::PublishErrorTracker, e);
                            PublishErrorTracker::new()
                        }
                    };
                #[cfg(not(target_arch = "wasm32"))]
                let file_sync = match resolver.try_resolve_async::<FileSyncStarted>().await {
                    Ok(started) => {
                        disclosure.performed(BootStep::FileWatcherReadySignal);
                        Some(started)
                    }
                    Err(e) if e.kind == fluxdi::ErrorKind::ServiceNotProvided => {
                        disclosure.absent_by_config(
                            BootStep::FileWatcherReadySignal,
                            "no file sync in this configuration",
                        );
                        None
                    }
                    Err(e) => {
                        disclosure.failed(BootStep::FileWatcherReadySignal, e);
                        None
                    }
                };
                #[cfg(not(target_arch = "wasm32"))]
                let (tell_ready, ready) = tokio::sync::watch::channel(None);
                #[cfg(not(target_arch = "wasm32"))]
                let ready_signal = file_sync.as_ref().map(|_| ready);

                // Transition DB to ready
                async {
                    match resolver.try_resolve::<dyn DbHandleProvider>() {
                        Ok(db_handle_provider) => {
                            match db_handle_provider.handle().transition_to_ready().await {
                                Ok(()) => disclosure.performed(BootStep::TransitionDbToReady),
                                Err(e) => disclosure.failed(
                                    BootStep::TransitionDbToReady,
                                    format!("the DB actor is still in boot mode: {e}"),
                                ),
                            }
                        }
                        Err(e) if e.kind == fluxdi::ErrorKind::ServiceNotProvided => {}
                        Err(e) => disclosure.failed(BootStep::TransitionDbToReady, e),
                    }
                }
                .instrument(tracing::info_span!(
                    "di.factory.FrontendSession.transition_to_ready"
                ))
                .await;

                // A type declared at runtime outlives its boot: its rows are
                // stored, so it is declared again before any write can reach
                // it.
                async {
                    let profiles = holon_capability::registry::shipped_profiles()
                        .expect("the shipped capability profiles must parse");
                    let authority = resolver
                        .resolve_async::<dyn holon_core::TypeWriteAuthority>()
                        .await;
                    let registry = resolver.resolve::<holon_profiles::TypeRegistry>();
                    let redeclared = async {
                        let projection = match resolver
                            .try_resolve_async::<holon_loro::loro_sync_controller::LoroProjection>()
                            .await
                        {
                            Ok(projection) => Some(projection),
                            Err(e) if e.kind == fluxdi::ErrorKind::ServiceNotProvided => None,
                            Err(e) => return Err(e.to_string()),
                        };
                        let owed = match &projection {
                            Some(projection) => projection
                                .typed_rows_owed()
                                .map_err(|e| format!("{e:#}"))?
                                .map(|joined| (projection, joined)),
                            None => None,
                        };
                        let views = match &owed {
                            Some((projection, joined)) => {
                                let ddl = engine.matview_manager().ddl_mutex();
                                let _ddl = ddl.lock().await;
                                let views = crate::type_admission::drop_replaced_type_tables(
                                    joined,
                                    authority.as_ref(),
                                    engine.db_handle(),
                                    &resolver.resolve::<Arc<holon_conditions::ConditionBus>>(),
                                )
                                .await?;
                                projection
                                    .replaced_tables_are_gone()
                                    .map_err(|e| format!("{e:#}"))?;
                                views
                            }
                            None => Vec::new(),
                        };
                        #[cfg(feature = "crash-injection")]
                        holon_filesystem::crash_injection::place();
                        let declared = crate::type_admission::redeclare_stored_types(
                            &profiles,
                            authority.as_ref(),
                            engine.db_handle(),
                            &registry,
                            &engine.get_dispatcher(),
                            &resolver.resolve::<holon::di::schema_providers::UnservedTypes>(),
                        )
                        .await;
                        #[cfg(feature = "crash-injection")]
                        holon_filesystem::crash_injection::place();
                        let filled = match &projection {
                            Some(projection) => projection
                                .fill_typed_rows(
                                    &holon::core::type_declaration::types_in_the_document(
                                        &registry,
                                        &engine.get_dispatcher(),
                                    ),
                                )
                                .await
                                .map_err(|e| format!("filling the typed tables: {e:#}")),
                            None => Ok(()),
                        };
                        #[cfg(feature = "crash-injection")]
                        holon_filesystem::crash_injection::place();
                        let remade =
                            crate::type_admission::remake_views(&views, engine.db_handle()).await;
                        #[cfg(feature = "crash-injection")]
                        holon_filesystem::crash_injection::place();
                        let failed: Vec<String> = [declared, filled, remade]
                            .into_iter()
                            .filter_map(Result::err)
                            .collect();
                        if failed.is_empty() {
                            Ok(())
                        } else {
                            Err(failed.join("\n"))
                        }
                    };
                    match redeclared.await {
                        Ok(()) => disclosure.performed(BootStep::RedeclareStoredTypes),
                        Err(why) => disclosure.failed(BootStep::RedeclareStoredTypes, why),
                    }
                }
                .instrument(tracing::info_span!(
                    "di.factory.FrontendSession.redeclare_stored_types"
                ))
                .await;

                // Mirror the enablement store into `integration_state`, which
                // the seeded left-sidebar Integrations section queries. Runs
                // here rather than in the (lazily resolved) integration
                // registry: a container that never touches an integration would
                // otherwise render the section empty with everything switched
                // on. Absent view model = no integrations directory configured,
                // and an empty section is then the truth.
                #[cfg(not(target_arch = "wasm32"))]
                async {
                    match resolver
                        .try_resolve::<crate::integrations_settings::IntegrationsSettingsVm>()
                    {
                        Ok(vm) => {
                            let shutdown = resolver
                                .resolve_async::<holon_api::lifecycle::SessionShutdown>()
                                .await;
                            let started = async {
                                injected_step_failure(step_failure::INTEGRATION_STATE_PROJECTION)?;
                                std::sync::Arc::new(
                                    crate::integration_projection::IntegrationStateProjector::new(
                                        engine.db_handle().clone(),
                                        vm,
                                    ),
                                )
                                .start(shutdown.as_ref())
                                .await
                            }
                            .await;
                            match started {
                                Ok(()) => {
                                    disclosure.performed(BootStep::IntegrationStateProjection)
                                }
                                Err(e) => disclosure
                                    .failed(BootStep::IntegrationStateProjection, format!("{e:#}")),
                            }
                        }
                        Err(e) if e.kind == fluxdi::ErrorKind::ServiceNotProvided => disclosure
                            .absent_by_config(
                                BootStep::IntegrationStateProjection,
                                "no integrations directory configured",
                            ),
                        Err(e) => disclosure.failed(BootStep::IntegrationStateProjection, e),
                    }
                }
                .instrument(tracing::info_span!(
                    "di.factory.FrontendSession.project_integration_state"
                ))
                .await;

                // Start action watchers — streaming discovery picks up action
                // blocks as the org ingest and the boot seed insert them.
                #[cfg(not(target_arch = "wasm32"))]
                async {
                    let shutdown = resolver
                        .resolve_async::<holon_api::lifecycle::SessionShutdown>()
                        .await;
                    let started = async {
                        injected_step_failure(step_failure::START_ACTION_WATCHERS)?;
                        holon::api::action_watcher::start_action_watchers(engine.clone(), shutdown)
                            .await
                    }
                    .await;
                    match started {
                        Ok(()) => disclosure.performed(BootStep::StartActionWatchers),
                        Err(e) => {
                            disclosure.failed(BootStep::StartActionWatchers, format!("{e:#}"))
                        }
                    }
                }
                .instrument(tracing::info_span!(
                    "di.factory.FrontendSession.start_action_watchers"
                ))
                .await;

                // Seed the default layout once the org initial scan has
                // ingested the vault (D83.a: the files own their blocks, the
                // seed only fills in what they lack). Then wait for orgmode
                // readiness and resolve the Loro sync controller, so its
                // outbound Loro → SQL projector starts after the seed.
                //
                // Production (`wait_for_ready=false`): spawn this in the
                // background so the window paints immediately and data
                // streams in via the reactive layer.
                // Tests (`wait_for_ready=true`): await before returning so
                // assertions see fully-seeded state.
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let resolver_bg = resolver.clone();
                    let engine_bg = engine.clone();
                    let seed_step = disclosure.in_background(BootStep::SeedDefaultLayout);
                    let post_ready_step = disclosure.in_background(BootStep::PostReady);
                    let seed_running = engine.layout_seed().begin();
                    // The seed waits until the scan has read the whole vault.
                    if vault_wired {
                        starting.runs(StartStep::ReadingFiles);
                    }
                    let post_ready_work = async move {
                        let scanned = || {
                            // The seed also writes the joined pages into the
                            // store.
                            if joins && resolver_bg.resolve::<JoinAtStart>().joined {
                                starting.runs(StartStep::Joining);
                            }
                        };
                        let mut failures: Vec<String> = Vec::new();
                        // An edit in an everyday start does not wait for the
                        // first looks at the files.
                        let everyday = file_sync.as_ref().is_some_and(|sync| sync.everyday);
                        if everyday {
                            failures.extend(start_projection(&resolver_bg).await);
                        }
                        let seeded =
                            boot_seed(&resolver_bg, &engine_bg, file_sync.as_deref(), scanned)
                                .instrument(tracing::info_span!(
                                    "di.factory.FrontendSession.seed_default_layout"
                                ))
                                .await;
                        tell_ready.send_replace(Some(seeded.clone()));
                        let has_seed = planted_faults::fault!(
                            "holon-app::home-never-comes-after-the-seeding",
                            seeded.is_ok(),
                            false
                        );
                        match seeded {
                            Ok(()) => seed_step.performed(),
                            Err(why) => seed_step.failed(why),
                        }
                        // Org initial scan is done (success, degraded, or no
                        // org module at all) — the serialized DatabaseActor is
                        // no longer saturated by boot ingest. Open the sync
                        // gate so deferred provider syncs run against an idle
                        // actor. Opened on EVERY path so a deferred sync always
                        // eventually runs (fail-loud: never a silent
                        // never-sync).
                        match resolver_bg.try_resolve::<holon_core::SyncGate>() {
                            Ok(gate) => {
                                gate.open();
                                tracing::info!("[post_ready] org scan complete — sync gate opened");
                            }
                            Err(e) => failures.push(format!(
                                "the sync gate did not resolve, so deferred MCP syncs fall back \
                                 to the 600s watchdog: {e}"
                            )),
                        }
                        if !everyday {
                            failures.extend(start_projection(&resolver_bg).await);
                        }
                        // Last: nothing else waits while the layout comes.
                        if has_seed {
                            let home = boot_home(&resolver_bg, file_sync.as_deref()).await;
                            failures.extend(home.err().map(|e| format!("{e:#}")));
                        }
                        drop(seed_running);
                        if failures.is_empty() {
                            post_ready_step.performed();
                        } else {
                            post_ready_step.failed(failures.join("; "));
                        }
                    }
                    .instrument(tracing::info_span!(
                        "di.factory.FrontendSession.post_ready",
                        wait_for_ready = wait_for_ready
                    ));

                    if wait_for_ready {
                        post_ready_work.await;
                    } else {
                        // It reads the store, so a shutdown during boot must
                        // join it rather than race the actor close. It ends at
                        // the latest when the file sync does.
                        resolver
                            .resolve_async::<holon_api::lifecycle::SessionShutdown>()
                            .await
                            .spawn("boot-post-ready", post_ready_work);
                    }
                }

                let config_dir_val = resolver.resolve::<ConfigDir>();
                let theme_registry = resolver.resolve::<theme::ThemeRegistry>();
                let preference_defs = resolver.resolve::<Vec<preferences::PreferenceDef>>();
                let holon_config = resolver.resolve::<HolonConfig>();
                let locked_keys = resolver.resolve::<LockedKeys>();
                // Registry-backed: it answers for entity types registered after
                // boot (an MCP sidecar connecting) without re-wiring.
                let link_classifier =
                    (*resolver.resolve::<holon_api::link_parser::LinkTargetClassifier>()).clone();
                disclosure.performed(BootStep::RegistryLinkClassifier);

                let profiles = engine.profile_resolver().clone();
                let query_engine = Some(engine.clone() as Arc<dyn holon::api::QueryEngine>);
                let operation_engine = Some(engine.clone() as Arc<dyn holon::api::OperationEngine>);
                let ui_watcher = engine.clone() as Arc<dyn holon::api::UiWatcher>;
                // The block read seam over Turso's CDC mirrors. Built here so
                // `block_query()` is total across both wirings (the no-Turso
                // arm builds a `LoroBlockQuerySource`); consumers read blocks
                // uniformly through the capability with no backend branch.
                let block_query = Arc::new(
                    holon::sync::turso_block_query_source::TursoBlockQuerySource::watch_default(
                        &engine,
                    )
                    .await
                    .expect(
                        "boot [component=turso stage=session-resolve]: FrontendSession factory: \
                         TursoBlockQuerySource::watch_default failed (the `block` + `focus_roots` \
                         matviews must exist by this point)",
                    ),
                )
                    as Arc<dyn holon_core::storage::BlockQuerySource>;
                let device_joins = resolver
                    .optional_resolve_async::<Arc<dyn holon_api::DeviceJoins>>()
                    .await
                    .map(|joins| (*joins).clone());
                let session = FrontendSession::from_parts(SessionParts {
                    device_joins,
                    query_engine,
                    block_query,
                    operation_engine,
                    ui_watcher,
                    profiles,
                    link_classifier,
                    error_tracker,
                    ready_signal,
                    preference_defs,
                    theme_registry,
                    holon_config: (*holon_config).clone(),
                    config_dir: config_dir_val.0.clone(),
                    locked_keys: locked_keys.0.clone(),
                    // Closes the ledger and logs every step that never ran.
                    // Required by SessionParts, so it cannot be dropped.
                    boot_report: disclosure.finish(),
                });
                if let Some(store) = session_secret_store {
                    session.use_secret_store(store).expect(
                        "the session is one statement old and cannot have resolved its secret \
                         store yet",
                    );
                }
                Shared::new(session)
            }
            .instrument(tracing::info_span!("di.factory.FrontendSession"))
        }));

        // Render stack (slot + shared shadow interpreter + ReactiveEngine
        // factory) — backend-agnostic, lives in holon-frontend.
        register_render_services(self);

        // SEC-bound.a — the app binds every guard itself, so nothing fills one
        // in for it and a guard left out stops the boot naming the type. The
        // write-tier gate is bound by the vault branches above (the real gate,
        // or `NoReadOnlyDocuments` where there is no vault), and the block
        // write authority by `LoroModule` when the CRDT layer is on; these are
        // the rest.
        self.provide::<holon::di::RootOwnsGuardComposition>(Provider::root(|_| {
            Shared::new(holon::di::RootOwnsGuardComposition)
        }));
        // Nothing in the tree mints or persists a share policy yet, so the
        // explicit no-op IS the policy. `holon-sharing` registering a
        // `PolicyOverlayEnforcer` replaces this line, it does not slip past it.
        self.provide::<dyn holon_core::BoundaryEnforcer>(Provider::root(|_| {
            Arc::new(holon_core::InertBoundaryEnforcer) as Arc<dyn holon_core::BoundaryEnforcer>
        }));
        // The net gate's real placement policy is `MoveGuard`, which
        // `OrgModeModule` contributes because deciding a destination's
        // capability needs both homes' profiles. With no vault there is no
        // such module, so the gate is explicitly inert rather than absent.
        if !vault_wired || cfg!(target_arch = "wasm32") {
            self.provide::<dyn holon::api::net_guard::NetGuard>(Provider::root(|_| {
                Arc::new(holon::api::net_guard::InertNetGuard)
                    as Arc<dyn holon::api::net_guard::NetGuard>
            }));
        }
        if !loro_enabled {
            // No CRDT store, so the SQL tables ARE the pre-write state the
            // shape gate reads. Saying it here keeps the choice in the wiring,
            // and the shared provider carries the authority's boot audit with
            // it (`block_type` values the tables hold unreadably).
            self.provide::<dyn holon_core::WriteAuthorityReads>(
                holon::di::sql_block_write_authority(),
            );
            self.provide::<dyn holon_core::TypeWriteAuthority>(
                holon::di::sql_type_write_authority(),
            );
        }

        Ok(())
    }
}

/// Reusable module for frontend services: config, conditional modules, session
/// factory.
///
/// - `configure()`: registers all frontend services via
///   [`FrontendInjectorExt::add_frontend`]
/// - `on_start()`: resolves `FrontendSession` (triggers the async factory
///   chain)
///
/// Compose this into frontend-specific modules via explicit delegation
/// (not `imports()`, which creates child injector scopes).
pub struct HolonFrontendModule {
    pub holon_config: HolonConfig,
    pub session_config: SessionConfig,
    pub config_dir: PathBuf,
    pub locked_keys: HashSet<PrefKey>,
}

impl Module for HolonFrontendModule {
    fn configure(&self, injector: &Injector) -> std::result::Result<(), fluxdi::Error> {
        injector
            .add_frontend(
                self.holon_config.clone(),
                self.session_config.clone(),
                self.config_dir.clone(),
                self.locked_keys.clone(),
            )
            .map_err(|e| {
                fluxdi::Error::module_lifecycle_failed(
                    "HolonFrontendModule",
                    "configure",
                    &e.to_string(),
                )
            })
    }

    fn on_start(&self, injector: Shared<Injector>) -> ModuleLifecycleFuture {
        Box::pin(async move {
            let _session = injector.resolve_async::<FrontendSession>().await;
            Ok(())
        })
    }
}

/// Lets the projection loop go, and says why it did not start. Resolving
/// starts the controller; a SqlOnly session has none.
#[cfg(not(target_arch = "wasm32"))]
async fn start_projection(resolver: &Injector) -> Option<String> {
    let gate = resolver.resolve::<holon_loro_wiring::ProjectionGate>();
    gate.0.open();
    let started = resolver.try_resolve_async::<holon_loro::LoroSyncControllerHandle>();
    match started.await {
        Ok(_) => None,
        Err(e) if e.kind == fluxdi::ErrorKind::ServiceNotProvided => None,
        Err(e) => Some(format!("the Loro sync controller did not start: {e}")),
    }
}

/// The boot seed of the default layout, after the first take-in when the
/// container has a vault. Never seeds over a vault that nobody could read.
#[cfg(not(target_arch = "wasm32"))]
async fn boot_seed(
    resolver: &Injector,
    engine: &Arc<BackendEngine>,
    file_sync: Option<&FileSyncStarted>,
    scanned: impl FnOnce(),
) -> Result<(), String> {
    let seeds = async {
        if let Some(file_sync) = file_sync {
            file_sync.ready().await.map_err(|e| {
                format!("the default layout was not seeded, because no file was read: {e:#}")
            })?;
            scanned();
        }
        let seed = async {
            injected_step_failure(step_failure::SEED_DEFAULT_LAYOUT)?;
            seed_and_project_default_layout(resolver, engine, file_sync).await
        };
        let seeded = match file_sync {
            Some(file_sync) => file_sync.seed(seed).await,
            None => seed.await,
        };
        seeded.map_err(|e: anyhow::Error| format!("seed_default_layout failed: {e:#}"))
    };
    let outcome: Result<(), String> = seeds.await;
    if let Err(msg) = &outcome {
        tracing::error!("boot [component=session stage=boot-seed]: {msg}");
    }
    outcome
}

/// The points where a test makes a boot step fail before the step runs.
pub mod step_failure {
    pub const INTEGRATION_STATE_PROJECTION: &str = "integration_state_projection";
    pub const START_ACTION_WATCHERS: &str = "start_action_watchers";
    pub const SEED_DEFAULT_LAYOUT: &str = "seed_default_layout";
}

/// `Err` when a test armed `point`; a build without `crash-injection` has no
/// such point.
#[cfg(not(target_arch = "wasm32"))]
#[cfg_attr(not(feature = "crash-injection"), allow(unused_variables))]
fn injected_step_failure(point: &'static str) -> Result<()> {
    #[cfg(feature = "crash-injection")]
    if holon_filesystem::crash_injection::fires(point) {
        anyhow::bail!("[crash-injection] boot step `{point}` fails");
    }
    Ok(())
}

/// A read that hangs must not keep Home away.
#[cfg(not(target_arch = "wasm32"))]
const LAYOUT_READ_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The files that hold the root layout and whose text is not in the store. One
/// that cannot be read now is none of them.
#[cfg(not(target_arch = "wasm32"))]
async fn layouts_not_in_the_store(
    resolver: &Injector,
    file_sync: Option<&FileSyncStarted>,
) -> Vec<holon_file_sync::types::FileKey> {
    let (Some(file_sync), Ok(cfg), Ok(fs)) = (
        file_sync,
        resolver.try_resolve::<holon_orgmode::di::OrgModeConfig>(),
        resolver.try_resolve::<dyn holon_filesystem::FileSystem>(),
    ) else {
        return Vec::new();
    };
    let waiting = file_sync.handle.state().borrow().texts_waiting.clone();
    let clock = resolver.resolve::<holon_api::InjectedClock>().0.clone();
    let mut layouts = Vec::new();
    for file in waiting {
        let path = cfg.root_directory.join(file.as_str());
        let read =
            holon_api::ClockExt::timeout(&*clock, LAYOUT_READ_LIMIT, fs.read_to_string(&path));
        match read.await {
            Ok(Ok(content)) if holds_the_root_layout(&file, &content) => layouts.push(file),
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!("is {file:?} the layout? {e:#}"),
            Err(e) => tracing::warn!("is {file:?} the layout? {e:#}"),
        }
    }
    layouts
}

/// A page that only quotes the id does not hold the layout. A damaged text can.
#[cfg(not(target_arch = "wasm32"))]
fn holds_the_root_layout(file: &holon_file_sync::types::FileKey, text: &str) -> bool {
    use holon_file_sync::format::Format as _;
    let org = holon_file_sync_ports::adapters::org::OrgFormat::default();
    let root = holon_api::root_layout_block_uri();
    match org.parse(file, text) {
        Ok(parsed) => parsed.blocks.iter().any(|line| line.block.id == root),
        Err(_) => org.ids_in(text).contains(&root),
    }
}

#[cfg(not(target_arch = "wasm32"))]
async fn seed_and_project_default_layout(
    resolver: &Injector,
    engine: &Arc<BackendEngine>,
    file_sync: Option<&FileSyncStarted>,
) -> Result<()> {
    let ordering = resolver
        .resolve_async::<dyn holon_core::block_ordering::BlockOrdering>()
        .await;
    // A user `index.org` whose root heading carries `:ID: root-layout` is THE
    // layout (the well-known `block:root-layout` contract) — suppress the
    // default seed. An index.org WITHOUT that id never takes the layout over,
    // so the default must still seed (otherwise there would be no layout at
    // all). The same holds for each file whose text is not in the store yet,
    // because the store cannot say that a layout stands there. Checked through
    // the FileSystem port (in-memory test FS included).
    let user_layout_file_exists = match (
        resolver.try_resolve::<holon_orgmode::di::OrgModeConfig>(),
        resolver.try_resolve::<dyn holon_filesystem::FileSystem>(),
    ) {
        (Ok(cfg), Ok(fs)) => {
            let by_name = fs
                .read_to_string(&cfg.root_directory.join("index.org"))
                .await
                .is_ok_and(|content| content.contains(":ID: root-layout"));
            by_name
                || planted_faults::fault!(
                    "holon-app::the-default-layout-comes-over-a-waiting-one",
                    !layouts_not_in_the_store(resolver, file_sync)
                        .await
                        .is_empty(),
                    false
                )
        }
        _ => false,
    };
    // Copy-on-write: a materialized `__default__.org` on disk is the durable
    // "user modified the seed layout" marker. When present, that file WINS —
    // the org scan owns `__default__` and `seed_default_layout` must NOT
    // re-seed/replace it. When absent, the bundled layout is
    // seeded unless the store holds a layout.
    let default_org_exists = match (
        resolver.try_resolve::<holon_orgmode::di::OrgModeConfig>(),
        resolver.try_resolve::<dyn holon_filesystem::FileSystem>(),
    ) {
        (Ok(cfg), Ok(fs)) => fs
            .read_to_string(&cfg.root_directory.join("__default__.org"))
            .await
            .is_ok(),
        _ => false,
    };
    crate::seed::seed_default_layout(
        engine,
        ordering,
        user_layout_file_exists,
        default_org_exists,
    )
    .await?;

    // The shell renders the seeded layout without waiting for the gated
    // projection loop.
    flush_projection(resolver).await;
    Ok(())
}

/// Projects what the Loro store holds into the SQL sink (`block_raw`). It uses
/// the shared, *unarmed* projection (creates flow, deletes withheld), which the
/// controller later runs. A SqlOnly session has none.
#[cfg(not(target_arch = "wasm32"))]
async fn flush_projection(resolver: &Injector) {
    if let Some(projection) = resolver
        .optional_resolve_async::<dyn holon_core::DownstreamProjection>()
        .await
    {
        match projection.flush().await {
            Err(e) => tracing::warn!(
                "[FrontendSession] projection flush failed (run-loop will \
                 reconcile): {e:#}"
            ),
            Ok(pass) if pass.withheld() > 0 => tracing::warn!(
                "[FrontendSession] projection flush withheld {} FK-ungrounded op(s) \
                 (run-loop will reconcile)",
                pass.withheld()
            ),
            Ok(_) => {}
        }
    }
}

/// Shows the Home page in a blank Main. The layout that names it can come from
/// an `index.org`, whose blocks arrive after the first looks at the files: so
/// this waits for Home, at most until the file sync rests or does not run.
#[cfg(not(target_arch = "wasm32"))]
async fn boot_home(resolver: &Injector, file_sync: Option<&FileSyncStarted>) -> Result<()> {
    let main = holon_api::Region::Main;
    let failed = |e| anyhow::anyhow!("boot Go Home: {e}");
    let navigation = resolver
        .resolve_async::<holon::navigation::NavigationProvider>()
        .await;
    let mut layouts = Vec::new();
    if let Some(file_sync) = file_sync {
        if navigation.is_blank(main).await.map_err(failed)? {
            layouts = layouts_not_in_the_store(resolver, Some(file_sync)).await;
            let then = "Home comes when Holon can take it in";
            tell_home_waits(resolver, &navigation, &layouts, then).await?;
            let views = resolver.resolve::<holon::sync::MatviewManager>();
            let mut delivered = views.delivery_changed();
            let mut state = file_sync.handle.state();
            loop {
                delivered.borrow_and_update();
                let no_more_comes = state.borrow_and_update().no_more_comes();
                if no_more_comes {
                    flush_projection(resolver).await;
                }
                if no_more_comes || navigation.home_page().await.map_err(failed)?.is_ok() {
                    break;
                }
                tokio::select! {
                    changed = delivered.changed() => changed.context("the router of the changes ended")?,
                    changed = state.changed() => if changed.is_err() {
                        break;
                    },
                }
            }
        }
    }
    navigation.go_home_if_blank(main).await.map_err(failed)?;
    let then = "mend it, then start Holon again";
    tell_home_waits(resolver, &navigation, &layouts, then).await
}

/// Names the files of the user that hold Home back.
#[cfg(not(target_arch = "wasm32"))]
async fn tell_home_waits(
    resolver: &Injector,
    navigation: &holon::navigation::NavigationProvider,
    layouts: &[holon_file_sync::types::FileKey],
    then: &str,
) -> Result<()> {
    if layouts.is_empty() {
        return Ok(());
    }
    let bus = resolver.resolve::<Arc<holon_conditions::ConditionBus>>();
    let subject = holon_conditions::condition_bus::HOME_SUBJECT.to_string();
    let home = navigation
        .home_page()
        .await
        .map_err(|e| anyhow::anyhow!("look for Home: {e}"))?;
    if home.is_ok() {
        bus.clear(&holon_conditions::ConditionKey {
            subject,
            kind: holon_conditions::ConditionKind::HOME_NOT_SET,
        });
        return Ok(());
    }
    let files: Vec<&str> = layouts.iter().map(|file| file.as_str()).collect();
    let cause = format!(
        "Home waits for {}: the layout in it is not in Holon yet; {then}",
        files.join(", ")
    );
    bus.emit(holon_conditions::Condition {
        subject,
        reason: holon_conditions::ConditionKind::HomeNotSet { cause },
    });
    Ok(())
}
