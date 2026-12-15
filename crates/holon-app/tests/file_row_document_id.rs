//! `file.document_id` is restored at boot as the document the file was
//! recorded against: the id written comes back as the same id, and text that
//! names no document is refused by name instead of becoming another id. One
//! document has one recorded file. `file.exchange_inode` comes back as the
//! same number under the same rule.

use std::collections::HashMap;
use std::sync::Arc;

use holon::core::queryable_cache::QueryableCache;
use holon::di::test_helpers::create_test_engine_with_setup;
use holon::storage::DbHandle;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_app::turso_seams::CacheBlockReader;
use holon_filesystem::BlockReader;
use holon_filesystem::File;
use holon_filesystem::FileProjection;
use proptest::prelude::*;

async fn reader() -> (CacheBlockReader, DbHandle) {
    let engine = create_test_engine_with_setup(":memory:".into(), |_| Ok(()))
        .await
        .unwrap();
    let db = engine.db_handle().clone();
    let mut block_raw = Block::type_definition();
    block_raw.name = "block_raw".to_string();
    let cache = Arc::new(
        QueryableCache::<Block>::new(db.clone(), block_raw)
            .await
            .unwrap(),
    );
    (CacheBlockReader::new(cache), db)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_document_is_restored_as_the_same_id() {
    let (reader, _db) = reader().await;
    let documents = [
        "block:notes-doc",
        "block:a#b",
        "block:a?b",
        "block::split-1",
        "block:a:b",
        "file:Notes/Sub.org",
        "file:Pancakes.cook",
    ];
    for (n, raw) in documents.iter().enumerate() {
        let projection = FileProjection {
            content_hash: format!("hash-{n}"),
            base_hash: format!("base-hash-{n}"),
            document_id: Some(EntityUri::parse(raw).unwrap()),
            read_only_blocks: Vec::new(),
            exchange_inode: None,
        };
        reader
            .persist_file_projection(
                &EntityUri::file(&format!("f{n}.org")),
                &format!("f{n}.org"),
                ".",
                &projection,
            )
            .await
            .unwrap_or_else(|e| panic!("{raw}: {e:#}"));
    }
    let restored: HashMap<String, Option<EntityUri>> = reader
        .load_file_projections()
        .await
        .unwrap_or_else(|e| panic!("{e:#}"))
        .into_iter()
        .map(|(file, p)| (file.to_string(), p.document_id))
        .collect();
    for (n, raw) in documents.iter().enumerate() {
        let file = EntityUri::file(&format!("f{n}.org")).to_string();
        assert_eq!(
            restored[&file].as_ref().map(EntityUri::as_str),
            Some(*raw),
            "{file} was recorded against {raw}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_text_that_names_no_document_is_refused_by_name() {
    for text in [":x", "a b", "café", "a%zz", "a#b", "block:"] {
        let (reader, db) = reader().await;
        let mut row = HashMap::new();
        row.insert("doc".to_string(), Value::String(text.to_string()));
        db.query(
            "INSERT INTO file (id, name, parent_id, content_hash, document_id) VALUES \
             ('file:bad.org', 'bad.org', '.', 'h', $doc)",
            row,
        )
        .await
        .unwrap();
        let restored = tokio::spawn(async move { reader.load_file_projections().await })
            .await
            .unwrap_or_else(|panic| panic!("restoring {text:?} panicked: {panic}"));
        match restored {
            Ok(rows) => panic!("{text:?} was restored as {:?}", rows[0].1.document_id),
            Err(e) => {
                let msg = format!("{e:#}");
                assert!(
                    msg.contains(&format!("{text:?}")) && msg.contains("file:bad.org"),
                    "the refusal names the text and the file: {msg}"
                );
            }
        }
    }
}

/// How a row of the `file` table gets its state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    Written,
    /// As an older Holon wrote it: the other rows of the page stay.
    ByOlderHolon,
    /// The database refuses the row of the file.
    Refused,
}

#[derive(Debug, Clone)]
struct RowWrite {
    how: How,
    file: usize,
    document: Option<usize>,
    hash: u8,
    read_only: bool,
    exchange_inode: Option<u64>,
}

fn row_writes() -> impl Strategy<Value = Vec<RowWrite>> {
    let how = prop_oneof![
        3 => Just(How::Written),
        2 => Just(How::ByOlderHolon),
        2 => Just(How::Refused),
    ];
    let write = (
        how,
        0..3usize,
        proptest::option::weighted(0.9, 0..2usize),
        any::<u8>(),
        any::<bool>(),
        proptest::option::weighted(0.3, any::<u64>()),
    )
        .prop_map(
            |(how, file, document, hash, read_only, exchange_inode)| RowWrite {
                how,
                file,
                document,
                hash,
                read_only,
                exchange_inode,
            },
        );
    proptest::collection::vec(write, 1..8)
}

type Rows = HashMap<EntityUri, FileProjection>;

/// `taken.org` is the name of a row in each case, and names are unique in the
/// database of this test. So the row of a file of that name is refused after
/// the statement before it ran.
async fn check_row_writes(
    reader: &CacheBlockReader,
    db: &DbHandle,
    case: usize,
    writes: &[RowWrite],
) -> Result<(), TestCaseError> {
    let taken = format!("case-{case}-taken.org");
    let uri = |name: &str| EntityUri::file(name);
    let mut expected = Rows::new();
    let nothing = FileProjection {
        content_hash: "taken".into(),
        base_hash: String::new(),
        document_id: None,
        read_only_blocks: Vec::new(),
        exchange_inode: None,
    };
    reader
        .persist_file_projection(&uri(&taken), &taken, ".", &nothing)
        .await
        .unwrap();
    expected.insert(uri(&taken), nothing);
    for write in writes {
        let name = format!("case-{case}-file-{}.org", write.file);
        let row = FileProjection {
            content_hash: format!("hash-{}", write.hash),
            base_hash: format!("base-{}", write.hash),
            document_id: write
                .document
                .map(|d| EntityUri::block(&format!("case-{case}-page-{d}"))),
            read_only_blocks: Vec::from_iter(
                write
                    .read_only
                    .then(|| EntityUri::block(&format!("case-{case}-block"))),
            ),
            exchange_inode: write.exchange_inode,
        };
        match write.how {
            How::Written => {
                reader
                    .persist_file_projection(&uri(&name), &name, ".", &row)
                    .await
                    .unwrap_or_else(|e| panic!("write {name}: {e:#}"));
                row.take_page_from(expected.values_mut());
                expected.insert(uri(&name), row.clone());
            }
            How::ByOlderHolon => {
                // An older Holon writes no inode, and its update keeps the one
                // there.
                let row = FileProjection {
                    read_only_blocks: Vec::new(),
                    exchange_inode: expected.get(&uri(&name)).and_then(|row| row.exchange_inode),
                    ..row.clone()
                };
                let document = row
                    .document_id
                    .as_ref()
                    .map_or(String::new(), |d| File::document_id_text(d).unwrap());
                let sql = [
                    ("id", uri(&name).to_string()),
                    ("name", name.clone()),
                    ("hash", row.content_hash.clone()),
                    ("base", row.base_hash.clone()),
                    ("doc", document),
                ];
                let params = sql.map(|(k, v)| (k.to_string(), Value::String(v)));
                db.query(
                    "INSERT INTO file (id, name, parent_id, content_hash, document_id, base_hash) \
                     VALUES ($id, $name, '.', $hash, NULLIF($doc, ''), $base) \
                     ON CONFLICT(id) DO UPDATE SET content_hash = excluded.content_hash, \
                     document_id = excluded.document_id, read_only_blocks = NULL, \
                     base_hash = excluded.base_hash",
                    HashMap::from(params),
                )
                .await
                .unwrap();
                expected.insert(uri(&name), row);
            }
            How::Refused => {
                let refused = format!("case-{case}-refused.org");
                let written = reader
                    .persist_file_projection(&uri(&refused), &taken, ".", &row)
                    .await;
                prop_assert!(written.is_err(), "the database refuses {refused}");
            }
        }
        let stored: Rows = reader
            .load_file_projections()
            .await
            .unwrap_or_else(|e| panic!("{e:#}"))
            .into_iter()
            .filter(|(file, _)| file.as_str().contains(&format!("case-{case}-")))
            .collect();
        prop_assert_eq!(&stored, &expected, "after {:?}", write);
        if let (How::Written, Some(page)) = (write.how, &row.document_id) {
            let files = stored
                .values()
                .filter(|row| row.document_id.as_ref() == Some(page));
            prop_assert_eq!(files.count(), 1, "the files recorded for {}", page);
        }
    }
    Ok(())
}

/// The `file` table holds what `FileProjection::take_page_from` says, which is
/// the rule that the store doubles of the file-sync tests apply. A refused
/// write changes no row, so a page never loses its last one.
#[test]
fn a_document_is_recorded_for_the_last_file_that_recorded_it() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (reader, db) = rt.block_on(reader());
    rt.block_on(db.query(
        "CREATE UNIQUE INDEX one_row_per_name ON file (name)",
        HashMap::new(),
    ))
    .unwrap();
    // The cases share one database, so each has its own names.
    let cases = std::cell::Cell::new(0);
    let check = |writes: &[RowWrite]| {
        let case = cases.replace(cases.get() + 1);
        rt.block_on(check_row_writes(&reader, &db, case, writes))
    };

    let write = |how, file| RowWrite {
        how,
        file,
        document: Some(0),
        hash: 1,
        read_only: false,
        exchange_inode: None,
    };
    check(&[
        write(How::ByOlderHolon, 0),
        write(How::ByOlderHolon, 1),
        write(How::Refused, 2),
        write(How::Written, 1),
        write(How::Refused, 2),
    ])
    .unwrap_or_else(|e| panic!("two rows of one page: {e}"));
    check(&[
        RowWrite {
            exchange_inode: Some(7),
            ..write(How::Written, 0)
        },
        write(How::Written, 1),
    ])
    .unwrap_or_else(|e| panic!("a page taken from a row with an open exchange: {e}"));
    proptest!(
        ProptestConfig { cases: 64, failure_persistence: None, ..ProptestConfig::default() },
        |(writes in row_writes())| { check(&writes)?; }
    );
}

/// Inodes over the whole `u64` range: some filesystems set the top bit.
fn an_inode() -> impl Strategy<Value = Option<u64>> {
    prop_oneof![
        Just(None),
        prop::sample::select(vec![0, i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX])
            .prop_map(Some),
        any::<u64>().prop_map(Some),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    /// Each write of a row restores as its own inode, and a recorded hash
    /// clears it.
    #[test]
    fn a_recorded_exchange_inode_is_restored_until_a_hash_is_recorded(
        writes in prop::collection::vec(an_inode(), 1..5),
    ) {
        tokio::runtime::Runtime::new().unwrap().block_on(async move {
            let (reader, _db) = reader().await;
            let file = EntityUri::file("f.org");
            let restored = || async {
                let rows = reader.load_file_projections().await.unwrap();
                assert_eq!(rows.len(), 1);
                rows[0].1.exchange_inode
            };
            for exchange_inode in writes {
                let projection = FileProjection {
                    content_hash: String::new(),
                    base_hash: "base".to_string(),
                    document_id: Some(EntityUri::parse("block:doc").unwrap()),
                    read_only_blocks: Vec::new(),
                    exchange_inode,
                };
                reader
                    .persist_file_projection(&file, "f.org", ".", &projection)
                    .await
                    .unwrap();
                assert_eq!(restored().await, exchange_inode);
            }
            reader.record_file_hash(&file, "hash", "base").await.unwrap();
            assert_eq!(restored().await, None);
        });
    }

    #[test]
    fn stored_text_that_is_no_inode_is_refused_by_name(
        text in prop_oneof![
            Just(String::new()),
            Just("-1".to_string()),
            Just("18446744073709551616".to_string()),
            Just(" 1".to_string()),
            "[a-z]{1,4}[0-9]{0,3}",
        ],
    ) {
        tokio::runtime::Runtime::new().unwrap().block_on(async move {
            let (reader, db) = reader().await;
            db.query(
                "INSERT INTO file (id, name, parent_id, content_hash, exchange_inode) VALUES \
                 ('file:bad.org', 'bad.org', '.', 'h', $inode)",
                HashMap::from([("inode".to_string(), Value::String(text.clone()))]),
            )
            .await
            .unwrap();
            let refused = match reader.load_file_projections().await {
                Ok(rows) => panic!("{text:?} was restored as {:?}", rows[0].1.exchange_inode),
                Err(e) => format!("{e:#}"),
            };
            assert!(
                refused.contains(&format!("{text:?}")) && refused.contains("file:bad.org"),
                "the refusal names the text and the file: {refused}"
            );
        });
    }
}
