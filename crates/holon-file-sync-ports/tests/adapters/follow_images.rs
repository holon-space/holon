use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_core::FormatRegistry;
use holon_core::file_format::TypedRowSet;
use holon_core::file_format::TypedRowSink;
use holon_file_sync::record::FollowPort;
use holon_file_sync::record::Owed;
use holon_file_sync::store_port::*;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync_ports::adapters::follow::Follow;
use holon_file_sync_ports::adapters::org::OrgFormat;
use holon_filesystem::ImageDataProvider;
use holon_filesystem::RealFileSystem;
use proptest::prelude::*;

/// A store with one page. Only the view is asked for.
pub(super) struct OnePage(pub(super) Vec<StoredBlock>);

#[async_trait]
impl StorePort for OnePage {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        assert_eq!(wants.pages, [self.0[0].block.id.clone()]);
        Ok(StoreView {
            pages: vec![PageView::Loaded {
                doc: StoreDoc::Global,
                mount: None,
                above: Vec::new(),
                blocks: self.0.clone(),
                below: Vec::new(),
            }],
            lines: BTreeMap::new(),
            version: StoreVersion("1".into()),
            holds: Vec::new(),
            has_shares: false,
            older_than_known: false,
        })
    }

    async fn apply(&self, _: StoreChange) -> Result<Applied, EndNotKnown> {
        unreachable!("images change no line")
    }

    async fn apply_decided(
        &self,
        _: &Wants,
        _: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        unreachable!("images change no line")
    }

    async fn save(&self, _: &StoreDoc) -> Result<ChangeNo, Reason> {
        unreachable!("images save no document")
    }

    async fn old_lines(&self, _: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        unreachable!("images move no line")
    }
}

struct NoRows;

#[async_trait]
impl TypedRowSink for NoRows {
    async fn replace_typed_rows(&self, _: &[TypedRowSet]) -> anyhow::Result<()> {
        unreachable!("an org file has no typed rows")
    }
}

#[derive(Default)]
struct Bytes(Mutex<BTreeMap<EntityUri, Vec<u8>>>);

#[async_trait]
impl ImageDataProvider for Bytes {
    async fn read_image_data(&self, id: &EntityUri) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(id).cloned())
    }

    async fn write_image_data(&self, id: &EntityUri, data: Vec<u8>) -> anyhow::Result<()> {
        self.0.lock().unwrap().insert(id.clone(), data);
        Ok(())
    }
}

/// Where an image has bytes before the work.
#[derive(Debug, Clone)]
struct Image {
    on_disk: Option<u8>,
    in_store: Option<u8>,
    outside: bool,
}

fn image() -> impl Strategy<Value = Image> {
    let bytes = || prop::option::of(any::<u8>());
    (bytes(), bytes(), prop::bool::weighted(0.2)).prop_map(|(on_disk, in_store, outside)| Image {
        on_disk,
        in_store,
        outside,
    })
}

fn stored(block: Block) -> StoredBlock {
    StoredBlock {
        place: Place {
            parent: block.parent_id.clone(),
            after: None,
        },
        block,
    }
}

async fn check(images: Vec<Image>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("vault");
    std::fs::create_dir(&root).unwrap();
    let page = EntityUri::block("p");
    let mut head = Block::new_text(page.clone(), EntityUri::no_parent(), "a".to_string());
    head.set_page(true);
    let mut blocks = vec![stored(head)];
    let bytes = Arc::new(Bytes::default());
    for (n, image) in images.iter().enumerate() {
        let up = if image.outside { "../" } else { "" };
        let path = format!("{up}img/{n}.png");
        let id = EntityUri::block(&format!("i{n}"));
        if let Some(byte) = image.on_disk {
            let path = root.join(&path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, [byte]).unwrap();
        }
        if let Some(byte) = image.in_store {
            bytes.0.lock().unwrap().insert(id.clone(), vec![byte]);
        }
        blocks.push(stored(Block::new_image(id, page.clone(), path)));
    }
    let follow = Follow {
        root: root.clone(),
        fs: Arc::new(RealFileSystem),
        store: Arc::new(OnePage(blocks)),
        format: Box::leak(Box::new(OrgFormat::default())),
        formats: Arc::new(FormatRegistry::new(Vec::new()).unwrap()),
        rows: Arc::new(NoRows),
        images: Some(bytes.clone()),
    };
    // The core can ask for the same work again.
    for _ in 0..2 {
        let file = FileKey::parse("a.org").unwrap();
        follow
            .follow(&file, "#+ID: p\n", Owed::Images)
            .await
            .unwrap();
    }
    let read = |path: &Path| path.exists().then(|| std::fs::read(path).unwrap());
    for (n, image) in images.iter().enumerate() {
        let up = if image.outside { "../" } else { "" };
        let on_disk = read(&root.join(format!("{up}img/{n}.png")));
        let in_store = bytes
            .0
            .lock()
            .unwrap()
            .get(&EntityUri::block(&format!("i{n}")))
            .cloned();
        let expected = match image.outside {
            true => (image.on_disk, image.in_store),
            false => {
                let one = image.on_disk.or(image.in_store);
                (one, one)
            }
        };
        let expected = (expected.0.map(|b| vec![b]), expected.1.map(|b| vec![b]));
        assert_eq!((on_disk, in_store), expected, "image {n}: {image:?}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// The file wins, a missing file comes from the store, and nothing outside
    /// the vault is read or written.
    #[test]
    fn the_bytes_of_each_image_are_on_the_disk_and_in_the_store(
        images in prop::collection::vec(image(), 0..=4)
    ) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(check(images));
    }
}
