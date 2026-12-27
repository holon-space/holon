//! The typed rows and the images that follow from the text of a file.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use anyhow::anyhow;
use anyhow::bail;
use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_core::FormatRegistry;
use holon_core::file_format::TypedRowSink;
use holon_file_sync::format::Format;
use holon_file_sync::record::FollowPort;
use holon_file_sync::record::Owed;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_filesystem::FileSystem;
use holon_filesystem::ImageDataProvider;
use holon_filesystem::VaultPath;

pub struct Follow {
    pub root: PathBuf,
    pub fs: Arc<dyn FileSystem>,
    pub store: Arc<dyn StorePort>,
    pub format: &'static dyn Format,
    /// The formats that declare typed rows.
    pub formats: Arc<FormatRegistry>,
    pub rows: Arc<dyn TypedRowSink>,
    /// `None`: this app keeps no bytes of images, and only the links sync.
    pub images: Option<Arc<dyn ImageDataProvider>>,
}

#[async_trait]
impl FollowPort for Follow {
    async fn follow(&self, file: &FileKey, text: &str, what: Owed) -> Result<(), Reason> {
        let done = match what {
            Owed::Rows => self.follow_rows(file, text).await,
            Owed::Images => self.follow_images(file, text).await,
            Owed::HistoryEntry(_) | Owed::Command(_) => {
                unreachable!("{what:?} is no work of this port")
            }
        };
        done.map_err(|e| Reason(format!("{}: {e:#}", file.as_str())))
    }
}

impl Follow {
    async fn follow_rows(&self, file: &FileKey, text: &str) -> anyhow::Result<()> {
        let path = self.root.join(file.as_str());
        let parsed =
            self.formats
                .require(&path)?
                .parse(&path, text, &EntityUri::no_parent(), &self.root)?;
        self.rows
            .replace_typed_rows(&parsed.typed_rows)
            .await
            .context("write the typed rows")
    }

    /// A file that is there gives its bytes to the store; one that is missing
    /// comes from there.
    async fn follow_images(&self, file: &FileKey, text: &str) -> anyhow::Result<()> {
        let Some(images) = &self.images else {
            return Ok(());
        };
        for image in self.images_of(file, text).await? {
            let path = self.root.join(&image.content);
            let path = match VaultPath::inside(&self.root, path) {
                Ok(path) => path.into_path_buf(),
                Err(e) => {
                    tracing::warn!(
                        "the image {} of {} does not sync: {e:#}",
                        image.id,
                        file.as_str()
                    );
                    continue;
                }
            };
            if self.fs.exists(&path) {
                let bytes = self
                    .fs
                    .read(&path)
                    .await
                    .with_context(|| format!("read the image {}", path.display()))?;
                images
                    .write_image_data(&image.id, bytes)
                    .await
                    .with_context(|| format!("store the image {}", path.display()))?;
                continue;
            }
            let Some(bytes) = images
                .read_image_data(&image.id)
                .await
                .with_context(|| format!("load the image {}", path.display()))?
            else {
                tracing::info!("nobody has the bytes of the image {}", path.display());
                continue;
            };
            let folder = path.parent().expect("an image is below the vault");
            self.fs
                .create_dir_all(folder)
                .await
                .with_context(|| format!("make the folder {}", folder.display()))?;
            planted_faults::fault!(
                "holon-file-sync-ports::missing-image-is-not-written",
                self.fs.write(&path, &bytes).await,
                Ok(())
            )
            .with_context(|| format!("write the image {}", path.display()))?;
        }
        Ok(())
    }

    /// The image lines of the page. A text shows no id at an image, so they
    /// come from the store.
    async fn images_of(&self, file: &FileKey, text: &str) -> anyhow::Result<Vec<Block>> {
        let page = self
            .format
            .parse(file, text)?
            .page
            .ok_or_else(|| anyhow!("the text does not name its page yet"))?;
        let wants = Wants {
            pages: vec![page.clone()],
            ..Wants::default()
        };
        let view = self.store.view(&wants).await?;
        match view.pages.into_iter().next() {
            Some(PageView::Loaded { blocks, .. }) => Ok(blocks
                .into_iter()
                .map(|line| line.block)
                .filter(Block::is_image_block)
                .collect()),
            Some(PageView::Absent) => Ok(Vec::new()),
            other => bail!("the page {page} cannot be read now: {other:?}"),
        }
    }
}
