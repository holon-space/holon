//! Dependency injection pieces of org mode that know no database:
//! [`OrgModeConfig`], the seed of the default pages, the file formats and the
//! ports of the vault.

use std::path::PathBuf;
use std::sync::Arc;

use fluxdi::Injector;
use fluxdi::Provider;
use fluxdi::Shared;
use holon_filesystem::BlockReader;
use holon_filesystem::DocumentManager;

use crate::org_renderer::OrgRenderer;

type GateSlot = tokio::sync::watch::Sender<Option<Result<(), String>>>;

/// Configuration for OrgMode integration
#[derive(Clone, Debug)]
pub struct OrgModeConfig {
    /// Root directory containing .org files
    pub root_directory: PathBuf,
    /// Shell command to run after each org file write (e.g. "jj new").
    /// Runs in root_directory with HOLON_FILE env var set to the written path.
    pub post_write_hook: Option<String>,
    /// `(filename, content)` documents seeded through the `FileSystem` port
    /// when no org file in the vault declares their `#+ID` (ADR 0011). Filled
    /// by the app wiring from `holon_frontend::DEFAULT_ASSETS`; empty = no
    /// seeding.
    pub seed_assets: Vec<(String, String)>,
}

impl OrgModeConfig {
    pub fn new(root_directory: PathBuf) -> Self {
        // Canonicalize to resolve symlinks (e.g., /var -> /private/var on
        // macOS) This ensures path comparisons work correctly when file watcher
        // reports canonicalized paths
        let root_directory = std::fs::canonicalize(&root_directory).unwrap_or(root_directory);
        Self {
            root_directory,
            post_write_hook: None,
            seed_assets: Vec::new(),
        }
    }
}

/// An app started from the macOS Dock may hold 256 open files.
const READS_AT_ONCE: usize = 8;

/// Write each of `config.seed_assets` whose `#+ID` no org file in the vault
/// declares, through the `FileSystem` port. Keyed on the id, not the file name,
/// so a page the user moved into another file is not written a second time.
/// Never writes over an existing file at the asset's path.
/// Reads each file only up to its first headline, where the id carriers end.
/// Must finish before the file sync lists the vault.
///
/// Errs, and writes nothing more, when an asset has no page and a file cannot
/// be read: the page may stand in that file.
pub async fn seed_default_org_assets(
    fs: &dyn holon_filesystem::FileSystem,
    config: &OrgModeConfig,
) -> anyhow::Result<()> {
    use anyhow::Context;
    use holon_core::FileFormatAdapter;

    if config.seed_assets.is_empty() {
        return Ok(());
    }
    let root = &config.root_directory;
    let org = crate::file_format::OrgFormatAdapter::new();
    let scanned = crate::file_format::scan_directory(
        fs,
        root,
        &crate::file_format::org_only_format_registry(),
    )
    .await
    .with_context(|| format!("scanning {}", root.display()))?;
    let mut declared = std::collections::HashSet::new();
    let mut unread = None;
    for files in scanned.files.chunks(READS_AT_ONCE) {
        let headers = files.iter().map(|path| async move {
            let header = fs
                .read_lines_until(path, holon_org_format::is_headline)
                .await;
            (path, header)
        });
        for (path, header) in futures::future::join_all(headers).await {
            let header = match header {
                Ok(header) => header,
                Err(e) => {
                    unread.get_or_insert((path, e));
                    continue;
                }
            };
            match org.doc_id_from_content(&header) {
                Ok(Some(id)) => {
                    declared.insert(id);
                }
                Ok(None) => {}
                // The scan that follows raises this file's error where the
                // user sees it.
                Err(e) => tracing::warn!(
                    file = %path.display(),
                    "the seed cannot read this file's `#+ID`, so it does not count as holding a \
                     seeded page: {e:#}"
                ),
            }
        }
    }
    fs.create_dir_all(root)
        .await
        .with_context(|| format!("creating {}", root.display()))?;
    for (filename, content) in &config.seed_assets {
        let id = org
            .doc_id_from_content(content)
            .with_context(|| format!("bundled asset {filename}"))?
            .with_context(|| format!("bundled asset {filename} declares no `#+ID`"))?;
        if declared.contains(&id) {
            continue;
        }
        let path = root.join(filename);
        if fs.exists(&path) {
            tracing::warn!(
                file = %path.display(),
                "a file at the bundled asset's path declares no `#+ID: {id}`; the seed keeps \
                 that file and does not write the asset"
            );
            continue;
        }
        if let Some((file, e)) = &unread {
            anyhow::bail!(
                "Holon did not write its default page {filename}, because it could not read {} \
                 ({e})",
                file.display()
            );
        }
        fs.write(&path, content.as_bytes())
            .await
            .with_context(|| format!("writing {filename}"))?;
    }
    Ok(())
}

/// Answered once the bundled assets are on disk, so the file sync never lists
/// a vault the asset seed is still writing. A container that
/// seeds assets in the background registers it and answers it exactly once.
#[derive(Clone)]
pub struct AssetSeedGate(GateSlot);

impl AssetSeedGate {
    pub fn new() -> Self {
        Self(tokio::sync::watch::channel(None).0)
    }

    pub fn answer(&self, outcome: Result<(), String>) {
        self.0.send_replace(Some(outcome));
    }

    pub async fn wait(&self) -> Result<(), String> {
        let mut outcome = self.0.subscribe();
        let answer = outcome
            .wait_for(Option::is_some)
            .await
            .expect("the gate holds its own sender")
            .clone();
        answer.expect("wait_for returned on Some")
    }
}

impl Default for AssetSeedGate {
    fn default() -> Self {
        Self::new()
    }
}

/// The container's registered file formats.
///
/// A container that binds a [`FormatRegistry`] (the app wiring does, with
/// org + cook) gets it verbatim. Otherwise the vault is single-format: a
/// container may still override the ONE adapter, and failing that it is org.
pub async fn resolve_format_registry(resolver: &Injector) -> Arc<holon_core::FormatRegistry> {
    if let Some(registry) = holon_core::resolve_if_bound_async::<holon_core::FormatRegistry>(
        resolver,
        "[OrgModeModule] vault format registry",
    )
    .await
    {
        return registry;
    }

    let classifier = holon_core::resolve_if_bound_async::<
        holon_api::link_parser::LinkTargetClassifier,
    >(resolver, "[OrgModeModule] vault link classifier")
    .await
    .map(|c| (*c).clone());
    let adapter = holon_core::resolve_if_bound_async::<dyn holon_core::FileFormatAdapter>(
        resolver,
        "[OrgModeModule] vault format adapter",
    )
    .await
    .unwrap_or_else(|| {
        // The container binds a registry-backed classifier; without one the
        // adapter falls back to the built-in entity schemes.
        let classifier = classifier.unwrap_or_default();
        Arc::new(crate::file_format::OrgFormatAdapter::with_classifier(
            classifier,
        )) as Arc<dyn holon_core::FileFormatAdapter>
    });
    Arc::new(
        holon_core::FormatRegistry::new(vec![adapter])
            .expect("one adapter cannot contest its own extensions"),
    )
}

// arch-gap: PN-DI-READS
/// The file system, its watcher and the renderer of org text, each only where
/// the container did not bind its own.
pub fn register_vault_ports(injector: &Injector) -> std::result::Result<(), fluxdi::Error> {
    use tracing::info;

    // FileSystem port (ADR 0011): default-bind the real-disk adapter.
    // First binding wins in fluxdi, so a test harness that registered an
    // in-memory FileSystem before this module keeps its binding — that
    // case is expected and disclosed below, any other provide error is not.
    match injector.try_provide::<dyn holon_filesystem::FileSystem>(Provider::root(|_| {
        Arc::new(holon_filesystem::RealFileSystem) as Arc<dyn holon_filesystem::FileSystem>
    })) {
        Ok(()) => {}
        // Published fluxdi (dev @ 24b6eebb) models this as a struct
        // `Error { kind, .. }`, not an enum variant.
        Err(e) if matches!(e.kind, fluxdi::ErrorKind::ProviderAlreadyRegistered) => {
            info!(
                "[OrgModeModule] dyn FileSystem already bound — keeping the existing \
                 (test-override) binding"
            );
        }
        Err(e) => return Err(e),
    }

    // FileChangeSource port (ADR 0011): default-bind the notify adapter.
    // Same first-binding-wins override contract as dyn FileSystem above.
    // The rename-pairing buffer inside the adapter gates on the vault's
    // extensions, so it is built from the registry rather than from `.org`:
    // otherwise a `.cook` rename reads as a foreign interposer.
    match injector.try_provide::<dyn holon_filesystem::FileChangeSource>(Provider::root(
        |resolver| {
            // SYNC resolve, deliberately: this port is also resolved from sync
            // contexts, and an async provider makes every one of those fail
            // with `AsyncFactoryRequiresAsyncResolve`. The composition root
            // binds the registry with a sync provider; a container binding
            // none watches org alone.
            let extensions: Vec<String> =
                match holon_core::resolve_if_bound::<holon_core::FormatRegistry>(
                    resolver,
                    "[OrgModeModule] vault watcher extensions",
                ) {
                    Some(formats) => formats.extensions().map(|e| e.to_string()).collect(),
                    None => vec!["org".to_string()],
                };
            Arc::new(holon_filesystem::NotifyWatcher::new_unarmed_for_extensions(
                extensions,
            )) as Arc<dyn holon_filesystem::FileChangeSource>
        },
    )) {
        Ok(()) => {}
        Err(e) if matches!(e.kind, fluxdi::ErrorKind::ProviderAlreadyRegistered) => {
            info!(
                "[OrgModeModule] dyn FileChangeSource already bound — keeping the existing \
                 (test-override) binding"
            );
        }
        Err(e) => return Err(e),
    }

    // Register OrgRenderer
    injector.provide::<OrgRenderer>(Provider::root(|_resolver| Shared::new(OrgRenderer)));

    // For callers that show a page as its file would hold it (the `render_org`
    // MCP tool).
    injector.provide::<holon_filesystem::WritebackRenderer>(Provider::root_async(
        |resolver| async move {
            Shared::new(holon_filesystem::WritebackRenderer::new(
                resolver.resolve_async::<dyn BlockReader>().await,
                resolver.resolve_async::<dyn DocumentManager>().await,
                resolve_format_registry(&resolver).await,
            ))
        },
    ));

    Ok(())
}
