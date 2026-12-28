//! Starts the file sync of a session over what its container binds.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context;
use anyhow::anyhow;
use anyhow::bail;
use fluxdi::Injector;
use fluxdi::Provider;
use fluxdi::Shared;
use holon::core::queryable_cache::QueryableCache;
use holon::di::DbHandleProvider;
use holon::di::DbReady;
use holon::di::schema_providers::HistoryTables;
use holon::sync::MatviewManager;
use holon_api::InjectedClock;
use holon_api::delivery_ledger::SettleVerdict;
use holon_api::delivery_ledger::settle_verdict;
use holon_api::lifecycle::SessionShutdown;
use holon_api::live_data::DeliveryCursor;
use holon_conditions::ConditionBus;
use holon_core::ReadOnlyDocuments;
use holon_core::file_format::TypedRowSink;
use holon_core::resolve_bound_async;
use holon_core::resolve_if_bound_async;
use holon_file_sync::file_port::FilePort;
use holon_file_sync::format::Format;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;
use holon_file_sync_ports::adapters::follow::Follow;
use holon_file_sync_ports::adapters::merge::TextMerge;
use holon_file_sync_ports::adapters::org::OrgFormat;
use holon_file_sync_ports::adapters::org::ShippedPages;
use holon_file_sync_ports::adapters::vault_format::VaultFormat;
use holon_file_sync_ports::disk::DiskFiles;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_file_sync_ports::record_store::RecordStore;
use holon_file_sync_ports::sql_store::SqlStore;
use holon_filesystem::AliasRegistrar;
use holon_filesystem::File;
use holon_filesystem::FileChangeSource;
use holon_filesystem::FileSystem;
use holon_filesystem::ImageDataProvider;
use holon_filesystem::SharesRehydrated;
use holon_loro::LoroBlockOperations;
use holon_loro::loro_share_backend::LoroShareBackend;
use holon_loro_wiring::LoroConfig;
use holon_orgmode::AssetSeedGate;
use holon_orgmode::di::OrgModeConfig;
use holon_orgmode::di::resolve_format_registry;

use super::DocNumbers;
use super::FileSyncHandle;
use super::FileSyncShell;
use super::LoroNumbers;
use super::Ports;
use super::SqlNumbers;
use super::Stage;
use super::StopError;
use super::layers::HookedFiles;
use super::layers::SeededStore;
use super::layers::SessionRecords;
use super::layers::publish_read_only_files;
use super::layers::tell_start_incomplete;
use super::post_write_command::PostWriteCommand;
use super::post_write_command::QUIT_WAITS;
use crate::writeback_remedy::FileSyncNotices;

static MERGE: LazyLock<TextMerge> = LazyLock::new(TextMerge::default);

/// The file sync of the session. The first resolve starts it.
pub struct FileSyncStarted {
    pub handle: FileSyncHandle,
    /// How far the sync heard the changes of the store.
    pub heard: Arc<DeliveryCursor>,
    /// The Loro store contains all that the records of the files have seen.
    pub everyday: bool,
    seeded: Arc<SeededStore>,
    bus: Arc<ConditionBus>,
    root: PathBuf,
    command: Option<PostWriteCommand>,
}

/// The pages of the bundled files, each as the format writes it.
fn shipped(assets: &[(String, String)]) -> anyhow::Result<BTreeMap<PageId, Arc<str>>> {
    let org = OrgFormat::default();
    assets
        .iter()
        .map(|(name, text)| {
            let said = |e: Reason| anyhow!("the bundled page {name}: {}", e.0);
            let file = FileKey::parse(name)?;
            let parsed = org.parse(&file, text).map_err(said)?;
            let page = parsed.page;
            let page = page.with_context(|| format!("the bundled page {name} names no id"))?;
            let rendered = org.render(&file, &parsed.blocks).map_err(said)?;
            Ok((page, rendered.text.into()))
        })
        .collect()
}

/// A test can override [`FilePort`] and [`StorePort`] with a layer around
/// [`DiskFiles`] and around [`LoroStore`] or [`SqlStore`].
pub fn register(injector: &Injector) -> Result<(), fluxdi::Error> {
    injector.provide::<dyn FilePort>(Provider::root_async(|r| async move {
        let formats = resolve_format_registry(&r).await;
        let config = r.resolve::<OrgModeConfig>();
        Arc::new(DiskFiles::open(
            &config.root_directory,
            formats.extensions(),
        )) as Arc<dyn FilePort>
    }));
    injector.provide::<LoroStore>(Provider::root_async(|r| async move {
        let documents = r.resolve::<LoroBlockOperations>().shared_doc_store();
        let shares = r.resolve_async::<Arc<LoroShareBackend>>().await;
        let rows = Arc::new(r.resolve::<dyn DbHandleProvider>().handle());
        let clock = r.resolve::<InjectedClock>().0.clone();
        Shared::new(LoroStore::new(documents, (*shares).clone(), rows, clock))
    }));
    injector.provide::<SqlStore>(Provider::root_async(|r| async move {
        let db = r.resolve::<dyn DbHandleProvider>().handle();
        let store = SqlStore::open(db, r.resolve::<InjectedClock>().0.clone()).await;
        Shared::new(store.unwrap_or_else(|e| panic!("the store of the file sync: {e:#}")))
    }));
    injector.provide::<dyn StorePort>(Provider::root_async(|r| async move {
        if loro_owns_the_blocks(&r) {
            r.resolve_async::<LoroStore>().await as Arc<dyn StorePort>
        } else {
            r.resolve_async::<SqlStore>().await as Arc<dyn StorePort>
        }
    }));

    let (events, answers) = tokio::sync::mpsc::unbounded_channel();
    injector.provide::<FileSyncNotices>(Provider::root(move |r| {
        let bus = r.resolve::<Arc<ConditionBus>>();
        Shared::new(FileSyncNotices::new((*bus).clone(), events.clone()))
    }));

    let answers = Arc::new(Mutex::new(Some(answers)));
    injector.provide::<FileSyncStarted>(Provider::root_async(move |r| {
        let answers = answers.lock().expect("the answers").take();
        let answers = answers.expect("the file sync starts once in a session");
        async move {
            // The children of a share mount are read with the page around it.
            let shares = r.optional_resolve_async::<SharesRehydrated>().await;
            let files_unread = shares.and_then(|shares| shares.files_unread.clone());
            // It makes the table `file`, which the records use.
            r.resolve_async::<QueryableCache<File>>().await;
            // Each save of a record writes into `block_history`.
            r.resolve_async::<DbReady<HistoryTables>>().await;
            let shutdown = r.resolve_async::<SessionShutdown>().await;
            let config = r.resolve::<OrgModeConfig>();
            let root = config.root_directory.clone();
            let clock = r.resolve::<InjectedClock>().0.clone();
            let fs = r.resolve::<dyn FileSystem>();
            let db = r.resolve::<dyn DbHandleProvider>().handle();
            let formats = resolve_format_registry(&r).await;
            let bundled = shipped(&config.seed_assets).unwrap_or_else(|e| panic!("{e:#}"));
            let mut pages = crate::seed::seeded_pages().unwrap_or_else(|e| panic!("{e:#}"));
            pages.retain(|page| !bundled.contains_key(page));
            let shipped = ShippedPages::new(bundled.into());
            let format: &'static VaultFormat = Box::leak(Box::new(VaultFormat::new(
                OrgFormat::new(shipped.clone()),
                formats.clone(),
            )));

            let files = r.resolve_async::<dyn FilePort>().await;
            let seeded = Arc::new(SeededStore {
                store: r.resolve_async::<dyn StorePort>().await,
                files: files.clone(),
                format,
                pages,
                shipped,
                learns: tokio::sync::Mutex::new(true),
            });
            let store: Arc<dyn StorePort> = seeded.clone();
            let numbers: Arc<dyn DocNumbers> = if loro_owns_the_blocks(&r) {
                let numbers = LoroNumbers(r.resolve_async().await, r.resolve_async().await);
                Arc::new(numbers)
            } else {
                Arc::new(SqlNumbers)
            };
            let read_only = resolve_if_bound_async::<Arc<ReadOnlyDocuments>>(
                &r,
                "[file sync] read-only documents",
            );
            let read_only = read_only.await.map(|documents| (*documents).clone());
            let records =
                RecordStore::open(db.clone(), &root, fs.clone(), files.clone(), clock.clone())
                    .await;
            let records = records.unwrap_or_else(|e| panic!("the records of the files: {e}"));
            if let Some(note) = files_unread {
                take_over_the_join(&records, &note)
                    .await
                    .unwrap_or_else(|e| panic!("the page files after the join: {e:#}"));
            }
            if let Some(documents) = &read_only {
                let told = publish_read_only_files(&db, &root, &formats, documents).await;
                told.unwrap_or_else(|e| panic!("the files that are only read: {e:#}"));
            }
            let everyday = loro_owns_the_blocks(&r) && {
                let seen = records.store_versions().await;
                let seen = seen.unwrap_or_else(|e| {
                    // The load of the records tells the user.
                    tracing::warn!("[file sync] the projection waits for the looks: {e}");
                    Default::default()
                });
                let held = r.resolve_async::<LoroStore>().await.holds(&seen).await;
                !seen.is_empty() && held.unwrap_or_else(|e| panic!("the Loro store: {e:#}"))
            };
            let assets = resolve_if_bound_async::<AssetSeedGate>(&r, "[file sync] asset seed");
            let images =
                resolve_if_bound_async::<dyn ImageDataProvider>(&r, "[file sync] image bytes");
            let bus = (*r.resolve::<Arc<ConditionBus>>()).clone();
            let records = SessionRecords {
                format,
                records,
                seeded: assets.await.map(|gate| (*gate).clone()),
                bus: bus.clone(),
                read_only,
                // Only the Loro store has them.
                aliases: r.optional_resolve_async::<dyn AliasRegistrar>().await,
                formats: formats.clone(),
                root: root.clone(),
            };
            let follow = Follow {
                root: root.clone(),
                fs,
                store: store.clone(),
                format,
                formats: formats.clone(),
                rows: resolve_bound_async::<dyn TypedRowSink>(&r, "[file sync] typed rows").await,
                images: images.await,
            };
            let heard = Arc::new(DeliveryCursor::default());
            let command = config.post_write_hook.clone();
            let command =
                command.map(|text| PostWriteCommand::new(text, root.clone(), bus.clone()));
            let shell = FileSyncShell {
                ports: Ports {
                    files: Arc::new(HookedFiles {
                        format,
                        files,
                        command: command.clone(),
                        root: root.clone(),
                    }),
                    store,
                    records: Arc::new(records),
                    follow: Arc::new(follow),
                    format,
                    merge: &*MERGE,
                },
                root: root.clone(),
                formats,
                watcher: r.resolve::<dyn FileChangeSource>(),
                views: r.resolve::<MatviewManager>(),
                heard: heard.clone(),
                numbers,
                notices: r.resolve::<FileSyncNotices>(),
                answers,
                clock,
            };
            let handle = super::start(shell, &shutdown);
            Shared::new(FileSyncStarted {
                handle,
                heard,
                everyday,
                seeded,
                bus,
                root,
                command,
            })
        }
    }));
    Ok(())
}

/// The records hold the fact before the note of the join goes: a stop between
/// the two only tells it again.
async fn take_over_the_join(records: &RecordStore, note: &Path) -> anyhow::Result<()> {
    planted_faults::fault!(
        "holon-app::the-records-of-the-old-store-count-after-a-join",
        records.joined().await?,
        ()
    );
    std::fs::remove_file(note).with_context(|| format!("removing {}", note.display()))
}

fn loro_owns_the_blocks(r: &Injector) -> bool {
    r.try_resolve::<LoroConfig>().is_ok()
}

impl FileSyncStarted {
    /// Until the first take-in of the vault ended. An error when the sync
    /// cannot start or does not run any more.
    pub async fn ready(&self) -> anyhow::Result<()> {
        let mut state = self.handle.state();
        let seen = state
            .wait_for(|s| !matches!(s.stage, Stage::Loading | Stage::FirstLooks))
            .await
            .context("the file sync was cancelled")?;
        match &seen.stage {
            Stage::Ready => Ok(()),
            other => bail!("the file sync does not run: {other:?}"),
        }
    }

    /// Runs the boot seed. A page of it gets a file only when it is changed
    /// afterwards.
    pub async fn seed(&self, seed: impl Future<Output = anyhow::Result<()>>) -> anyhow::Result<()> {
        let end = self.seeded.seed(seed).await;
        let end = end.context("the seeded pages cannot be read").flatten();
        if let Err(e) = &end {
            let step = "seeding the default layout";
            tell_start_incomplete(&self.bus, &self.root, step, format!("{e:#}"));
        }
        end
    }

    /// Until the sync heard each change of the store through the batch
    /// `emitted`, or does not run.
    pub async fn hear_through(&self, views: &MatviewManager, emitted: u64) -> anyhow::Result<()> {
        let mut delivered = views.delivery_changed();
        let mut state = self.handle.state();
        loop {
            delivered.borrow_and_update();
            let runs = matches!(
                state.borrow_and_update().stage,
                Stage::FirstLooks | Stage::Ready
            );
            let routed = || views.delivery_ledger().routed_through();
            let verdict = settle_verdict(&self.heard, Some(emitted), routed, || true);
            if !runs || verdict == SettleVerdict::Settled {
                return Ok(());
            }
            tokio::select! {
                changed = delivered.changed() => changed.context("the router of the changes ended")?,
                changed = state.changed() => if changed.is_err() {
                    return Ok(());
                },
            }
        }
    }

    /// Until the user's command ran after the last write, or [`QUIT_WAITS`] is
    /// over.
    pub async fn finish_command(&self) {
        if let Some(command) = &self.command {
            command.finish(QUIT_WAITS).await;
        }
    }

    pub fn seal(&self) {
        self.handle.seal();
    }

    pub async fn stop(&self, budget: Duration) -> Result<(), StopError> {
        self.handle.stop(budget).await
    }
}
