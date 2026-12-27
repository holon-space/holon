//! Links increment 2 — `block_links` junction + `backlinks` IVM matview,
//! driven through the PRODUCTION write path (`SqlOperationProvider`), against
//! the REAL schema (`LinkSchemaModule`, which owns both the junction and the
//! matview).
//!
//! Covered:
//! 1. create with a dangling `Name` link mark → junction row, `resolved_id`
//!    NULL, no backlinks row (lazy page creation — no placeholder minted);
//! 2. writing a Page-tagged block re-resolves dangling rows it satisfies (the
//!    dangling→resolved trigger) and the backlinks matview maintains
//!    INCREMENTALLY (row appears without any re-populate);
//! 3. a `parent/leaf` name chain resolves by leaf suffix;
//! 4. clearing marks removes the junction row and the backlinks row (IVM
//!    removal);
//! 5. deleting the target page un-resolves inbound links (soft targets:
//!    dangling is representable, no FK).

use std::collections::HashMap;
use std::sync::Arc;

use holon::core::SqlOperationProvider;
use holon::storage::schema_module::EdgeFieldDescriptor;
use holon::storage::schema_module::SchemaModule;
use holon::storage::turso::TursoBackend;
use holon_api::EntityName;
use holon_api::EntityRef;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::Value;
use holon_core::OperationProvider;
use holon_turso::schema_modules::CoreSchemaModule;
use holon_turso::schema_modules::LinkSchemaModule;

const ENTITY: &str = "block";
const TABLE: &str = "block_raw";

fn tags_descriptor() -> EdgeFieldDescriptor {
    EdgeFieldDescriptor {
        entity: ENTITY.to_string(),
        field: holon_api::EdgeField::Tags,
        join_table: "block_tags".to_string(),
        source_col: "block_id".to_string(),
        target_col: "tag".to_string(),
    }
}

async fn setup_schema(handle: &holon::storage::turso::DbHandle) {
    // Bind the PRODUCTION core schema module, not a hand-listed subset: it
    // silently rots behind the real schema, and re-running only its DDL drops
    // the `sentinel:no_parent` FK-anchor seed that every root block needs.
    CoreSchemaModule
        .ensure_schema(handle)
        .await
        .expect("CoreSchemaModule schema");
    handle
        .execute_ddl(
            "CREATE TABLE block_tags (
                block_id TEXT NOT NULL,
                tag TEXT NOT NULL,
                PRIMARY KEY (block_id, tag),
                FOREIGN KEY (block_id) REFERENCES block_raw(id) ON DELETE CASCADE
            )",
        )
        .await
        .expect("block_tags table");
    // The REAL increment-2 schema: block_links junction + backlinks matview.
    LinkSchemaModule
        .ensure_schema(handle)
        .await
        .expect("LinkSchemaModule schema");
}

fn provider(handle: holon::storage::turso::DbHandle) -> Arc<SqlOperationProvider> {
    Arc::new(SqlOperationProvider::with_edge_fields(
        handle,
        TABLE.to_string(),
        ENTITY.to_string(),
        ENTITY.to_string(),
        vec![tags_descriptor()],
        std::sync::Arc::new(holon_api::SystemClock),
    ))
}

fn name_link_marks(name: &str, start: usize, end: usize) -> String {
    holon_api::marks_to_json(&[MarkSpan::new(
        start,
        end,
        InlineMark::Link {
            target: EntityRef::Name {
                name: name.to_string(),
            },
            label: name.to_string(),
        },
    )])
}

fn create_params(id: &str, content: &str) -> holon_api::StorageEntity {
    let mut p: holon_api::StorageEntity = HashMap::new();
    p.insert("id".into(), Value::String(format!("block:{id}")));
    p.insert("content".into(), Value::String(content.to_string()));
    p
}

async fn links_rows(
    handle: &holon::storage::turso::DbHandle,
    source: &str,
) -> Vec<(String, String, Option<String>)> {
    let sql = format!(
        "SELECT target, kind, resolved_id FROM block_links WHERE source_block_id = \
         'block:{source}' ORDER BY target, kind"
    );
    let rows = handle.query(&sql, HashMap::new()).await.expect("query");
    rows.into_iter()
        .map(|r| {
            let target = r
                .get("target")
                .and_then(|v| v.as_string())
                .expect("target")
                .to_string();
            let kind = r
                .get("kind")
                .and_then(|v| v.as_string())
                .expect("kind")
                .to_string();
            let resolved = match r.get("resolved_id") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_string().expect("resolved_id string").to_string()),
            };
            (target, kind, resolved)
        })
        .collect()
}

async fn backlinks_rows(handle: &holon::storage::turso::DbHandle, target: &str) -> Vec<String> {
    let sql = format!("SELECT id FROM backlinks WHERE target_id = 'block:{target}' ORDER BY id");
    let rows = handle
        .query(&sql, HashMap::new())
        .await
        .expect("backlinks query");
    rows.into_iter()
        .map(|r| {
            r.get("id")
                .and_then(|v| v.as_string())
                .expect("id")
                .to_string()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn block_links_junction_and_backlinks_matview_lifecycle() {
    let (_backend, handle) = TursoBackend::new_in_memory()
        .await
        .expect("in-memory turso");
    setup_schema(&handle).await;
    let provider = provider(handle.clone());
    let entity: EntityName = ENTITY.to_string().into();

    // 1. Source block with a dangling wiki-name link.
    let mut p = create_params("src", "see Linked Page here");
    p.insert(
        "marks".into(),
        Value::String(name_link_marks("Linked Page", 4, 15)),
    );
    provider
        .execute_operation(&entity, "create", p)
        .await
        .expect("create src");
    assert_eq!(
        links_rows(&handle, "src").await,
        vec![("Linked Page".to_string(), "page".to_string(), None)],
        "dangling name link must land as a page-kind row with NULL resolved_id"
    );

    // 2. Creating the page resolves the dangling row and the backlinks matview
    //    maintains incrementally.
    let mut p = create_params("target-page", "Linked Page");
    p.insert(
        "tags".into(),
        Value::Array(vec![Value::String("Page".to_string())]),
    );
    provider
        .execute_operation(&entity, "create", p)
        .await
        .expect("create page");
    assert_eq!(
        links_rows(&handle, "src").await,
        vec![(
            "Linked Page".to_string(),
            "page".to_string(),
            Some("block:target-page".to_string())
        )],
        "page write must re-resolve the dangling link"
    );
    assert_eq!(
        backlinks_rows(&handle, "target-page").await,
        vec!["block:src".to_string()],
        "backlinks matview must show src referencing the page (incremental)"
    );

    // 3. A parent/leaf chain resolves by leaf suffix at write time (page
    //    already exists here).
    let mut p = create_params("src2", "see Projects/Linked Page too");
    p.insert(
        "marks".into(),
        Value::String(name_link_marks("Projects/Linked Page", 4, 24)),
    );
    provider
        .execute_operation(&entity, "create", p)
        .await
        .expect("create src2");
    assert_eq!(
        links_rows(&handle, "src2").await,
        vec![(
            "Projects/Linked Page".to_string(),
            "page".to_string(),
            Some("block:target-page".to_string())
        )],
        "name-chain leaf suffix must resolve to the existing page"
    );
    assert_eq!(
        backlinks_rows(&handle, "target-page").await,
        vec!["block:src".to_string(), "block:src2".to_string()],
    );

    // 4. Clearing marks removes the junction row AND the backlinks row.
    let mut p: holon_api::StorageEntity = HashMap::new();
    p.insert("id".into(), Value::String("block:src2".to_string()));
    p.insert("field".into(), Value::String("marks".to_string()));
    p.insert("value".into(), Value::Null);
    provider
        .execute_operation(&entity, "set_field", p)
        .await
        .expect("clear marks");
    assert_eq!(links_rows(&handle, "src2").await, vec![]);
    assert_eq!(
        backlinks_rows(&handle, "target-page").await,
        vec!["block:src".to_string()],
        "backlinks matview must drop src2 after its link is removed (IVM removal)"
    );

    // 5. Deleting the page un-resolves inbound links (soft target → dangling
    //    again) and empties its backlinks.
    let mut p: holon_api::StorageEntity = HashMap::new();
    p.insert("id".into(), Value::String("block:target-page".to_string()));
    provider
        .execute_operation(&entity, "delete", p)
        .await
        .expect("delete page");
    assert_eq!(
        links_rows(&handle, "src").await,
        vec![("Linked Page".to_string(), "page".to_string(), None)],
        "deleting the target must un-resolve inbound links"
    );
    assert_eq!(
        backlinks_rows(&handle, "target-page").await,
        Vec::<String>::new()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn id_form_links_resolve_trivially_and_externals_are_skipped() {
    let (_backend, handle) = TursoBackend::new_in_memory()
        .await
        .expect("in-memory turso");
    setup_schema(&handle).await;
    let provider = provider(handle.clone());
    let entity: EntityName = ENTITY.to_string().into();

    let marks = holon_api::marks_to_json(&[
        MarkSpan::new(
            0,
            3,
            InlineMark::Link {
                target: EntityRef::from_uri(&holon_api::EntityUri::block("other")),
                label: "abc".to_string(),
            },
        ),
        MarkSpan::new(
            4,
            7,
            InlineMark::Link {
                target: EntityRef::External {
                    url: "https://example.com".to_string(),
                },
                label: "ext".to_string(),
            },
        ),
    ]);
    let mut p = create_params("src", "abc ext");
    p.insert("marks".into(), Value::String(marks));
    provider
        .execute_operation(&entity, "create", p)
        .await
        .expect("create src");
    assert_eq!(
        links_rows(&handle, "src").await,
        vec![(
            "block:other".to_string(),
            "block".to_string(),
            Some("block:other".to_string())
        )],
        "id-form link resolves trivially; external URL links are not block links"
    );
}

/// Links by title in one batch of the writer, whatever the order of its ops.
mod batch_links {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;

    use holon_core::BatchOp;
    use holon_core::EventOrigin;
    use holon_core::OriginTaggedWrites;
    use proptest::prelude::*;

    use super::*;

    const TITLES: [&str; 3] = ["Pasta", "Quince", "Medlar"];

    #[derive(Debug, Clone, Copy)]
    enum Step {
        /// Creates the page of this title, or writes it again.
        Page(usize),
        /// Creates this line with a link to the title, or changes its link.
        Line(usize, usize),
        DeletePage(usize),
    }
    use Step::*;

    #[derive(Debug, Clone)]
    struct Case {
        before: Vec<Step>,
        batch: Vec<Step>,
    }

    /// What the steps leave: at most one page has a title at a time.
    #[derive(Default)]
    struct Model {
        pages: BTreeMap<usize, String>,
        lines: BTreeMap<usize, usize>,
        created: usize,
        /// Pages written since `written` was cleared, and if one was deleted.
        written: BTreeSet<String>,
        deleted_a_written_page: bool,
    }

    impl Model {
        fn op(&mut self, step: Step) -> Option<(&'static str, holon_api::StorageEntity)> {
            match step {
                Page(title) => {
                    let known = self.pages.get(&title).cloned();
                    let id = known.clone().unwrap_or_else(|| {
                        self.created += 1;
                        format!("page-{}", self.created)
                    });
                    self.pages.insert(title, id.clone());
                    self.written.insert(id.clone());
                    let mut params = create_params(&id, TITLES[title]);
                    let tags = vec![Value::String("Page".to_string())];
                    params.insert("tags".into(), Value::Array(tags));
                    Some((known.map_or("create", |_| "update"), params))
                }
                Line(line, title) => {
                    let known = self.lines.insert(line, title).is_some();
                    let name = TITLES[title];
                    let mut params = create_params(&format!("line-{line}"), &format!("see {name}"));
                    let marks = name_link_marks(name, 4, 4 + name.len());
                    params.insert("marks".into(), Value::String(marks));
                    Some((if known { "update" } else { "create" }, params))
                }
                DeletePage(title) => {
                    let id = self.pages.remove(&title)?;
                    self.deleted_a_written_page |= self.written.contains(&id);
                    let id = Value::String(format!("block:{id}"));
                    Some(("delete", HashMap::from([("id".into(), id)])))
                }
            }
        }

        fn links(&self) -> BTreeMap<String, Option<String>> {
            (self.lines.iter())
                .map(|(line, title)| {
                    let page = self.pages.get(title).map(|id| format!("block:{id}"));
                    (format!("block:line-{line}"), page)
                })
                .collect()
        }
    }

    async fn stored_links(
        handle: &holon::storage::turso::DbHandle,
    ) -> BTreeMap<String, Option<String>> {
        let sql = "SELECT source_block_id, resolved_id FROM block_links";
        let rows = handle.query(sql, HashMap::new()).await.expect("links");
        rows.iter()
            .map(|row| {
                let text = |column| row.get(column).and_then(|v| v.as_string());
                let line = text("source_block_id").expect("a source").to_string();
                (line, text("resolved_id").map(str::to_string))
            })
            .collect()
    }

    /// The links after `case`, its batch as one batch or op by op, against the
    /// model.
    async fn links_follow_the_titles(case: &Case, as_batch: bool) -> Result<(), String> {
        let (_backend, handle) = TursoBackend::new_in_memory().await.expect("turso");
        setup_schema(&handle).await;
        let provider = provider(handle.clone());
        let entity = EntityName::new(ENTITY);
        let mut model = Model::default();
        let one_by_one = |ops: Vec<(&'static str, holon_api::StorageEntity)>| async {
            for (op, params) in ops {
                let done = provider.execute_operation(&entity, op, params).await;
                done.unwrap_or_else(|e| panic!("{op} in {case:?}: {e}"));
            }
        };
        one_by_one(case.before.iter().filter_map(|s| model.op(*s)).collect()).await;
        let start = stored_links(&handle).await;
        if start != model.links() {
            return Err(format!(
                "before the batch: {start:?}, wanted {:?}",
                model.links()
            ));
        }

        model.written.clear();
        model.deleted_a_written_page = false;
        let ops: Vec<_> = case.batch.iter().filter_map(|s| model.op(*s)).collect();
        if as_batch {
            let ops = (ops.into_iter())
                .map(|(op, params)| BatchOp::data(op, params))
                .collect();
            let done = provider
                .execute_batch_with_origin(&entity, ops, EventOrigin::Loro)
                .await;
            if let Err(e) = done {
                // A page written and deleted in one batch has a tag without a
                // row: the store refuses the whole batch.
                assert!(model.deleted_a_written_page, "{case:?}: {e}");
                let now = stored_links(&handle).await;
                return (now == start)
                    .then_some(())
                    .ok_or_else(|| format!("refused, but {start:?} became {now:?}"));
            }
        } else {
            one_by_one(ops).await;
        }
        let (now, wanted) = (stored_links(&handle).await, model.links());
        (now == wanted)
            .then_some(())
            .ok_or_else(|| format!("{now:?}, wanted {wanted:?}"))
    }

    fn steps(len: std::ops::RangeInclusive<usize>) -> impl Strategy<Value = Vec<Step>> {
        let step = prop_oneof![
            3 => (0..TITLES.len()).prop_map(Page),
            4 => (0..3usize, 0..TITLES.len()).prop_map(|(line, title)| Line(line, title)),
            2 => (0..TITLES.len()).prop_map(DeletePage),
        ];
        proptest::collection::vec(step, len)
    }

    /// The steps of a batch: a projection names each line once.
    fn batch() -> impl Strategy<Value = Vec<Step>> {
        steps(1..=8).prop_map(|mut steps| {
            let mut lines = BTreeSet::new();
            steps.retain(|step| !matches!(step, Line(line, _) if !lines.insert(*line)));
            steps
        })
    }

    fn fixed(before: &[Step], batch: &[Step]) -> Case {
        Case {
            before: before.to_vec(),
            batch: batch.to_vec(),
        }
    }

    #[test]
    fn a_batch_links_each_line_to_the_page_of_its_title() {
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        let check = |case: &Case| -> Result<(), String> {
            for (way, as_batch) in [("one by one", false), ("one batch", true)] {
                runtime
                    .block_on(links_follow_the_titles(case, as_batch))
                    .map_err(|e| format!("{way}: {case:?}: {e}"))?;
            }
            Ok(())
        };
        let wrong: Vec<String> = [
            fixed(&[], &[Page(0), Line(0, 0)]),
            fixed(&[], &[Line(0, 0), Page(0)]),
            fixed(&[Page(0)], &[Line(0, 0)]),
            fixed(&[], &[Line(0, 0)]),
            fixed(&[Page(0)], &[Line(0, 0), DeletePage(0)]),
            fixed(&[Page(0)], &[DeletePage(0), Line(0, 0)]),
            fixed(&[], &[Page(0), Line(0, 0), DeletePage(0)]),
            fixed(&[Page(0), Line(0, 0)], &[DeletePage(0), Page(0)]),
            fixed(&[Page(0)], &[DeletePage(0), Page(0), Line(0, 0)]),
        ]
        .iter()
        .filter_map(|case| check(case).err())
        .collect();
        assert!(
            wrong.is_empty(),
            "{} wrong:\n{}",
            wrong.len(),
            wrong.join("\n")
        );

        let config = ProptestConfig {
            cases: 64,
            failure_persistence: None,
            ..ProptestConfig::default()
        };
        proptest!(config, |(before in steps(0..=5), batch in batch())| {
            check(&Case { before, batch }).map_err(TestCaseError::fail)?;
        });
    }
}
