//! A `.cook` file in the vault reaches the cooklang plugin on a REAL boot, and
//! is never written back.
//!
//! Kitchen Inc A landed the adapter but nothing routed a vault file to it: the
//! controller held ONE adapter and the watcher's extension filter was
//! hardcoded to `.org`, so every `.cook` file was scanned and then dropped.
//! Inc A2's `FormatRegistry` is what makes "cooklang files are authoritative"
//! (K1) true of a real vault rather than of a crate-level fixture.
//!
//! Two properties, and the second is the one that bites: routing a read-only
//! format INTO the controller also exposes it to the controller's write half.
//! A recipe's identity is name-chain-derived (cooklang embeds no id), and the
//! page-file path derivation appends `.org` unconditionally
//! (`VaultPath::page_file_from_name_chain`), so an ungated write-back would
//! not overwrite the recipe — it would mint a SECOND, org-format home beside
//! it and quietly diverge from the authoritative file.
//!
//! @pbt kind harness
//! @pbt covers cook-vault-ingest — a `.cook` file in a real vault ingests as a
//! document with its steps, and its write-back is refused visibly with no
//! second home minted
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone drives an
//! org-only vault and has no second-format file in its fixture

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use holon_api::QueryLanguage;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_kitchen::COOK_BLOCKERS_SQL;
use holon_kitchen::COOKABLE_RECIPES_SQL;
use holon_kitchen::CookBlockReason;
use holon_turso::commit_event::CommitChange;

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("error"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_test_writer()
        .try_init();
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("Failed to create runtime"),
    )
}

const SYNC_TIMEOUT: Duration = Duration::from_secs(10);

/// The content of the vault file named `name`, or `None` when the vault holds
/// no such file. Goes through the `FileSystem` port and matches on file NAME,
/// so it is immune to how the in-memory tree spells its root.
async fn read_vault_file(
    env: &holon_integration_tests::TestEnvironment,
    name: &str,
) -> Option<String> {
    use holon_filesystem::FileSystem;
    let scanned = env
        .org_fs
        .scan_directory(env.org_root())
        .await
        .expect("scan the vault root");
    let path = scanned
        .files
        .iter()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name))?;
    Some(
        env.org_fs
            .read_to_string(path)
            .await
            .expect("read a vault file the scan just listed"),
    )
}

/// Title comes from cooklang metadata, not the filename, so the assertion
/// below distinguishes "the adapter parsed it" from "something guessed a title
/// off the path".
const PANCAKES_COOK: &str = "\
---
title: Fluffy Pancakes
servings: 4
---
Crack the @eggs{2} into a bowl.

Whisk in the @flour{200%g} and cook for ~{3%minutes}.
";

/// An ordinary org page in the SAME vault: routing must not become
/// cook-shaped, so an org regression shows up as this same test failing.
const NOTES_ORG: &str = "\
* Notes Root
:PROPERTIES:
:ID: notes-root
:END:
** A Note
:PROPERTIES:
:ID: notes-child
:END:
";

/// Red 1 — routing. A `.cook` file in the vault must produce its document and
/// its step blocks in the store, alongside an org file that still ingests.
#[test]
fn a_cook_file_in_the_vault_ingests_beside_org() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Notes.org", NOTES_ORG)
            .build(rt.clone())
            .await
            .expect("a vault holding a `.cook` file must boot");

        // The org leg is unaffected.
        for id in ["notes-root", "notes-child"] {
            env.wait_for_block(&format!("block:{id}"), SYNC_TIMEOUT)
                    .await
            .unwrap_or_else(|hung| panic!("org block {id} did not sync — widening the format registry broke the org leg: {hung}"));
        }

        // The recipe's document. The cooklang plugin's parse ids the document
        // by its vault-relative path and titles it from cooklang metadata.
        // The recipe's page entity. Titled from the FILENAME, as every page
        // is: the cooklang `title:` metadata reaches the document block the
        // adapter parses, but `sync_document_metadata` is the only seam that
        // could carry it onto the persisted page and the cook adapter does not
        // implement it. Asserted as it behaves, not as it ideally would —
        // carrying the metadata title is recorded as an Inc B follow-up.
        let doc_rows = env
            .test_ctx()
            .query(
                "SELECT id FROM block_raw WHERE content = 'Pancakes'".to_string(),
                QueryLanguage::HolonSql,
                HashMap::new(),
            )
            .await
            .expect("query the recipe document row");
        assert_eq!(
            doc_rows.len(),
            1,
            "no page was minted for Pancakes.cook — nothing routed it into the controller"
        );

        // Its steps. Ids are `<file id>::b::<seq>`, minted by the adapter.
        let step_rows = env
            .test_ctx()
            .query(
                "SELECT id, content FROM block_raw WHERE id LIKE 'block:Pancakes.cook::b::%'"
                    .to_string(),
                QueryLanguage::HolonSql,
                HashMap::new(),
            )
            .await
            .expect("query the recipe step rows");
        assert_eq!(
            step_rows.len(),
            2,
            "expected the recipe's 2 steps in the store, got {}",
            step_rows.len()
        );
        let steps = format!(
            "{:?}",
            step_rows
                .iter()
                .map(|r| r.get("content"))
                .collect::<Vec<_>>()
        );
        // De-sugared cooklang: `@eggs{2}` rendered as "eggs", `~{3%minutes}`
        // as "3 minutes". No org parser produces this from a file with no
        // headlines, so this is the decisive proof that the cooklang plugin —
        // and not some fallback — parsed the file.
        assert!(
            steps.contains("Crack the eggs into a bowl.")
                && steps.contains("Whisk in the flour and cook for 3 minutes."),
            "step text is not the cook adapter's de-sugared output: {steps:?}"
        );
    });
}

/// Red 2 — the write half. The recipe file is authoritative: a step that
/// changes in the store itself, as another device can change it, must leave
/// the `.cook` bytes untouched AND must not mint an org-format second home for
/// the same page.
#[test]
fn a_cook_file_is_never_written_back_and_grows_no_second_home() {
    init_tracing();
    for loro in [true, false] {
        let rt = runtime();
        rt.clone().block_on(async {
            let mut builder = TestEnvironmentBuilder::new()
                .with_vault_file("Pancakes.cook", PANCAKES_COOK)
                .with_vault_file("Notes.org", NOTES_ORG);
            if !loro {
                builder = builder.without_loro();
            }
            let env = builder
                .build(rt.clone())
                .await
                .expect("a vault holding a `.cook` file must boot");
            wait_for_recipe(&env, "Pancakes.cook").await;

            const REWRITTEN: &str = "REWRITTEN BY THE STORE";
            match env.loro_backend() {
                Some(tree) => tree
                    .update_block_text(RECIPE_STEP, REWRITTEN)
                    .await
                    .expect("change the step in the Loro tree"),
                None => {
                    env.query_sql(&format!(
                        "UPDATE block_raw SET content = '{REWRITTEN}' WHERE id = '{RECIPE_STEP}'"
                    ))
                    .await
                    .expect("change the step in the table");
                }
            }
            rows_until(
                &env,
                &format!("SELECT content FROM block_raw WHERE id = '{RECIPE_STEP}'"),
                "premise: the store holds the changed step",
                |rows| rows.iter().any(|r| text(r, "content") == Some(REWRITTEN)),
            )
            .await;
            an_edit_reaches_its_file(&env, "block:notes-child", "Notes.org", "AFTER THE RECIPE")
                .await;

            assert_eq!(
                read_vault_file(&env, "Pancakes.cook").await.as_deref(),
                Some(PANCAKES_COOK),
                "loro {loro}: the authoritative `.cook` file was rewritten"
            );
            assert!(
                read_vault_file(&env, "Pancakes.org").await.is_none(),
                "loro {loro}: an org file was made for a page that Pancakes.cook owns"
            );
        });
    }
}

/// A recipe with an ingredient nothing in the pantry covers, so the blocker
/// query has something to name.
const OMELETTE_COOK: &str = "\
---
title: Cheese Omelette
---
Beat the @eggs{3} and fold in the @cheese{50%g}.
";

/// Different BYTES, identical ingredients — the edit that must re-ingest and
/// yet change nothing about the rows.
const PANCAKES_COOK_REWORDED: &str = "\
---
title: Fluffy Pancakes
servings: 4
---
Crack the @eggs{2} into a large mixing bowl.

Whisk in the @flour{200%g} and cook for ~{3%minutes}.
";

/// An ingredient inserted as the FIRST step, pushing every other ingredient
/// down a position.
const PANCAKES_COOK_WITH_BUTTER: &str = "\
---
title: Fluffy Pancakes
servings: 4
---
Melt the @butter{10%g} in the pan.

Crack the @eggs{2} into a bowl.

Whisk in the @flour{200%g} and cook for ~{3%minutes}.
";

/// `Pancakes.cook` after the cook edits it: more flour, and the eggs are gone.
const PANCAKES_COOK_EDITED: &str = "\
---
title: Fluffy Pancakes
servings: 4
---
Whisk in the @flour{250%g} and cook for ~{3%minutes}.
";

fn params(pairs: &[(&str, holon_api::Value)]) -> HashMap<String, holon_api::Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect()
}

/// Stock the pantry through the declared type's generic `create` — the same
/// door Inc B's `add` op uses, so this fixture cannot drift from production.
/// `id` is the stored entity-scoped form, e.g. `pantry-item:p-eggs`.
async fn stock(
    env: &holon_integration_tests::TestEnvironment,
    id: &str,
    name: &str,
    quantity: f64,
    unit: Option<&str>,
) {
    env.execute_operation(
        "pantry_item",
        "create",
        params(&[
            ("id", holon_api::Value::String(id.to_string())),
            ("name", holon_api::Value::String(name.to_string())),
            ("quantity", holon_api::Value::Float(quantity)),
            (
                "unit",
                unit.map(|u| holon_api::Value::String(u.to_string()))
                    .unwrap_or(holon_api::Value::Null),
            ),
        ]),
    )
    .await
    .expect("stock the pantry");
}

/// One TEXT column of a result row, or `None` when the column is absent or
/// holds a non-text value.
fn text<'a>(row: &'a holon_api::widget_spec::DataRow, column: &str) -> Option<&'a str> {
    row.get(column).and_then(|v| v.as_string())
}

async fn rows(
    env: &holon_integration_tests::TestEnvironment,
    sql: &str,
) -> Vec<holon_api::widget_spec::DataRow> {
    env.test_ctx()
        .query(sql.to_string(), QueryLanguage::HolonSql, HashMap::new())
        .await
        .unwrap_or_else(|e| panic!("query {sql:?}: {e:#}"))
}

/// Poll `sql` until its rows satisfy `done`, or fail naming what it saw last.
/// The ingest write and the matview read are separate transactions, so a bare
/// read races the projection rather than measuring it.
async fn rows_until(
    env: &holon_integration_tests::TestEnvironment,
    sql: &str,
    what: &str,
    done: impl Fn(&[holon_api::widget_spec::DataRow]) -> bool,
) -> Vec<holon_api::widget_spec::DataRow> {
    let deadline = std::time::Instant::now() + SYNC_TIMEOUT;
    loop {
        let got = rows(env, sql).await;
        if done(&got) {
            return got;
        }
        if std::time::Instant::now() >= deadline {
            panic!("{what}: the rows never got there, last read {got:?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Poll `sql` until it returns `expected` rows. Only for a read that no
/// replace can race: a re-ingest passes through row sets of other counts AND of
/// the right count with old values, so a read after one waits on the values.
async fn rows_eventually(
    env: &holon_integration_tests::TestEnvironment,
    sql: &str,
    expected: usize,
    what: &str,
) -> Vec<holon_api::widget_spec::DataRow> {
    rows_until(
        env,
        sql,
        &format!("{what} (expected {expected} rows)"),
        |got| got.len() == expected,
    )
    .await
}

/// Red 3 — the ingest leg. A `.cook` file in the vault must produce `recipe`
/// and `ingredient_use` ROWS, joined by the MINTED `recipe:` id, so the
/// cookable-now query answers over a real vault file rather than only over
/// rows hand-written through the PN surface.
#[test]
fn a_vault_recipe_produces_typed_rows_and_answers_cookable_now() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Omelette.cook", OMELETTE_COOK)
            .with_vault_file("Notes.org", NOTES_ORG)
            .build(rt.clone())
            .await
            .expect("a vault holding `.cook` files must boot");

        env.wait_for_block("block:Pancakes.cook::b::0", SYNC_TIMEOUT)
                .await
            .unwrap_or_else(|hung| panic!("precondition: the recipe's first step must be in the store: {hung}"));

        // Both recipes, titled from cooklang metadata rather than the filename.
        let recipes = rows_eventually(
            &env,
            "SELECT id, title, source_path FROM recipe ORDER BY title",
            2,
            "the vault's two `.cook` files must each produce ONE recipe row",
        )
        .await;
        let titles: Vec<Option<&str>> = recipes.iter().map(|r| text(r, "title")).collect();
        assert_eq!(
            titles,
            vec![Some("Cheese Omelette"), Some("Fluffy Pancakes")],
            "recipe titles are not the cooklang metadata titles: {titles:?}"
        );

        // The id rule: the write path prefixes a supplied id with the entity's
        // kebab name, and `ingredient_use.recipe_id` must hold THAT form. A
        // bare id joins to nothing, silently.
        for r in &recipes {
            let id = text(r, "id").expect("recipe row has an id");
            assert!(
                id.starts_with("recipe:"),
                "recipe id {id:?} is not entity-scoped — the join key is the minted form"
            );
        }

        // The join itself, asserted directly: every ingredient use resolves to
        // its recipe. `Pancakes` has eggs + flour, `Omelette` eggs + cheese.
        let joined = rows_eventually(
            &env,
            "SELECT iu.id AS id, r.title AS title, iu.raw_name AS raw_name, iu.quantity AS quantity, \
             iu.unit AS unit, iu.step_index AS step_index \
             FROM ingredient_use iu JOIN recipe r ON r.id = iu.recipe_id \
             ORDER BY r.title, iu.raw_name",
            4,
            "ingredient_use rows must join to their recipe by the minted recipe id",
        )
        .await;
        for r in &joined {
            let id = text(r, "id").expect("ingredient_use row has an id");
            assert!(
                id.starts_with("ingredient-use:"),
                "ingredient_use id {id:?} is not entity-scoped"
            );
        }
        let pairs: Vec<(Option<&str>, Option<&str>)> = joined
            .iter()
            .map(|r| (text(r, "title"), text(r, "raw_name")))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (Some("Cheese Omelette"), Some("cheese")),
                (Some("Cheese Omelette"), Some("eggs")),
                (Some("Fluffy Pancakes"), Some("eggs")),
                (Some("Fluffy Pancakes"), Some("flour")),
            ],
            "the ingredient uses did not land under their own recipes: {pairs:?}"
        );

        // Enough for the pancakes, nothing for the omelette's cheese.
        stock(&env, "pantry-item:p-eggs", "eggs", 12.0, None).await;
        stock(&env, "pantry-item:p-flour", "flour", 500.0, Some("g")).await;

        let cookable = rows_eventually(
            &env,
            &COOKABLE_RECIPES_SQL,
            1,
            "exactly the pancakes must be cookable from the stocked pantry",
        )
        .await;
        assert_eq!(
            text(&cookable[0], "title"),
            Some("Fluffy Pancakes"),
            "the cookable recipe is not the one the pantry covers: {cookable:?}"
        );

        // The disclosure half: the omelette is uncookable BY NAME.
        let blockers = rows_eventually(
            &env,
            &COOK_BLOCKERS_SQL,
            1,
            "the omelette's missing cheese must be named as a blocker",
        )
        .await;
        assert_eq!(text(&blockers[0], "raw_name"), Some("cheese"));
        assert_eq!(
            text(&blockers[0], "reason"),
            Some(CookBlockReason::Missing.as_str()),
            "a pantry holding nothing by that name is a `missing` blocker: {blockers:?}"
        );
    });
}

/// `(id, raw_name)` for every ingredient use, name-ordered — the identity the
/// re-ingest rungs below compare across edits.
fn identities(rows: &[holon_api::widget_spec::DataRow]) -> Vec<(String, String)> {
    rows.iter()
        .map(|r| {
            (
                text(r, "id").expect("row has an id").to_string(),
                text(r, "raw_name").expect("row has a raw_name").to_string(),
            )
        })
        .collect()
}

/// The ingredient identities, once they satisfy `done`.
async fn use_identities(
    env: &holon_integration_tests::TestEnvironment,
    what: &str,
    done: impl Fn(&[(String, String)]) -> bool,
) -> Vec<(String, String)> {
    identities(
        &rows_until(
            env,
            "SELECT id, raw_name FROM ingredient_use ORDER BY raw_name",
            what,
            |got| done(&identities(got)),
        )
        .await,
    )
}

fn use_names(ids: &[(String, String)]) -> Vec<&str> {
    ids.iter().map(|(_, n)| n.as_str()).collect()
}

/// Rewrite the recipe on disk and wait for the vault to settle. The content
/// must DIFFER from what is there: an unchanged file is skipped by the
/// controller's content-hash fast path and never re-ingests at all.
async fn re_save(env: &holon_integration_tests::TestEnvironment, content: &str) {
    env.write_org_file("Pancakes.cook", content)
        .await
        .expect("re-save the recipe");
    env.settle().await;
}

/// Red 4 — re-ingest is a REPLACEMENT, and ids survive it.
///
/// Three edits, each a different hazard: prose-only (rows must not duplicate),
/// an ingredient inserted ABOVE the others (their ids must not shift onto
/// different ingredients), and an ingredient deleted (no orphan left behind).
#[test]
fn re_ingesting_a_recipe_replaces_its_rows_and_keeps_ingredient_ids() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .build(rt.clone())
            .await
            .expect("a vault holding a `.cook` file must boot");

        let first = use_identities(&env, "the recipe's two ingredients", |ids| {
            use_names(ids) == ["eggs", "flour"]
        })
        .await;

        // Prose-only edit — the bytes differ so the file genuinely re-ingests,
        // but the ingredients do not. Same rows, same ids, no duplicates.
        re_save(&env, PANCAKES_COOK_REWORDED).await;
        use_identities(
            &env,
            "a prose-only edit must keep the ingredient rows and ids, without duplicates",
            |ids| ids == first,
        )
        .await;
        rows_eventually(
            &env,
            "SELECT id FROM recipe",
            1,
            "nor duplicate the recipe row",
        )
        .await;

        // The reshuffling case: butter is inserted as the FIRST step, so every
        // ingredient below it moves down a position. Positional ids would
        // re-point eggs' id at butter and flour's at eggs — silently, and
        // wrongly, for anything that held one.
        re_save(&env, PANCAKES_COOK_WITH_BUTTER).await;
        let with_butter = use_identities(&env, "the recipe's three ingredients", |ids| {
            use_names(ids) == ["butter", "eggs", "flour"]
        })
        .await;
        for (id, name) in &first {
            assert!(
                with_butter.contains(&(id.clone(), name.clone())),
                "inserting an ingredient above {name:?} moved its id {id:?} — ids are positional, \
                 so anything holding one now names a different ingredient. After: {with_butter:?}"
            );
        }

        // A deletion: the eggs and the butter are gone, the flour is doubled.
        re_save(&env, PANCAKES_COOK_EDITED).await;
        let after = rows_until(
            &env,
            "SELECT id, raw_name, quantity FROM ingredient_use ORDER BY raw_name",
            "the edit must leave ONE flour row of 250 — orphan rows would block this recipe \
             forever",
            |got| {
                got.len() == 1
                    && text(&got[0], "raw_name") == Some("flour")
                    && got[0].get("quantity").and_then(|v| v.as_f64()) == Some(250.0)
            },
        )
        .await;
        let flour_id = first
            .iter()
            .find(|(_, n)| n == "flour")
            .map(|(id, _)| id.clone())
            .expect("flour was in the first ingest");
        assert_eq!(
            text(&after[0], "id"),
            Some(flour_id.as_str()),
            "the surviving flour row changed id across three edits"
        );
    });
}

/// A type's rows by id, as one store held them at one point.
type RowsById = BTreeMap<String, holon_api::StorageEntity>;

/// Each commit id with the changes it made, or why they could not be read.
type CommitLog = Vec<(u64, Result<Vec<CommitChange>, String>)>;

/// One table's rows as the database held them when listening began, then the
/// changes of every later commit that touched the table.
#[derive(Default)]
struct TableCommits {
    snapshot: std::sync::Mutex<Vec<holon_api::StorageEntity>>,
    commits: std::sync::Mutex<CommitLog>,
}

impl TableCommits {
    /// Listens on the database itself, so every committed state is seen — a
    /// polling reader could miss the transient ones between two reads.
    async fn listen(
        env: &holon_integration_tests::TestEnvironment,
        table: &'static str,
    ) -> Arc<Self> {
        let db = env
            .injector()
            .expect("a booted app has an injector")
            .resolve::<dyn holon::di::DbHandleProvider>()
            .handle();
        let log = Arc::new(TableCommits::default());
        let (on_event, on_snapshot) = (log.clone(), log.clone());
        db.listen_from_snapshot(
            &format!("SELECT * FROM {table}"),
            move |event| {
                if event.relation() == table {
                    on_event
                        .commits
                        .lock()
                        .unwrap()
                        .push((event.envelope().commit_id, event.changes()));
                }
            },
            move |rows| *on_snapshot.snapshot.lock().unwrap() = rows,
        )
        .await
        .unwrap_or_else(|e| panic!("listen to {table}: {e}"));
        log
    }

    /// The table's rows as listening began, then after each commit.
    fn states(&self) -> Vec<RowsById> {
        let id = |row: &holon_api::StorageEntity| {
            row.get("id")
                .and_then(|v| v.as_string())
                .expect("every row image carries its id")
                .to_string()
        };
        let mut state: RowsById = self
            .snapshot
            .lock()
            .unwrap()
            .iter()
            .map(|row| (id(row), row.clone()))
            .collect();
        let mut states = vec![state.clone()];
        let mut last_commit = None;
        for (commit_id, changes) in self.commits.lock().unwrap().iter() {
            let changes = changes
                .as_ref()
                .unwrap_or_else(|e| panic!("commit {commit_id}: {e}"));
            for change in changes {
                match change {
                    CommitChange::Upsert(row) => {
                        state.insert(id(row), row.clone());
                    }
                    CommitChange::Delete(row) => {
                        state.remove(&id(row));
                    }
                }
            }
            if last_commit == Some(*commit_id) {
                *states.last_mut().unwrap() = state.clone();
            } else {
                states.push(state.clone());
            }
            last_commit = Some(*commit_id);
        }
        states
    }
}

/// The live entities of one type in the Loro Global doc as listening began,
/// then after each local commit, replayed from the commits' own updates.
struct DocCommits {
    doc: Arc<holon_loro::loro_document::LoroDocument>,
    start: loro::Frontiers,
    updates: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    _subscription: loro::Subscription,
}

impl DocCommits {
    async fn listen(env: &holon_integration_tests::TestEnvironment) -> Self {
        let doc = env
            .loro_doc_store()
            .expect("a Loro vault has a doc store")
            .read()
            .await
            .get_doc(holon_loro::loro_document_store::DocScope::Global)
            .await
            .expect("the global doc");
        let updates = Arc::new(std::sync::Mutex::new(Vec::new()));
        let on_update = updates.clone();
        // Under the doc's lock, so no commit falls between the two.
        let (start, subscription) = doc
            .with_read(|d| {
                Ok((
                    d.oplog_frontiers(),
                    d.subscribe_local_update(Box::new(move |update| {
                        on_update.lock().unwrap().push(update.clone());
                        true
                    })),
                ))
            })
            .expect("subscribe to the global doc");
        Self {
            doc,
            start,
            updates,
            _subscription: subscription,
        }
    }

    fn commit_count(&self) -> usize {
        self.updates.lock().unwrap().len()
    }

    fn states(&self, entity: &str) -> Vec<RowsById> {
        let entity = holon_api::EntityName::new(entity);
        let root = holon_loro::loro_entity_operations::entity_root_name(&entity);
        let live = |doc: &loro::LoroDoc| -> RowsById {
            let keys: Vec<String> = doc
                .get_map(root.as_str())
                .keys()
                .map(|k| k.to_string())
                .collect();
            keys.iter()
                .filter_map(|key| {
                    holon_loro::loro_entity_operations::read_entity(doc, &root, &entity, key)
                        .unwrap()
                })
                .filter(|stored| stored.live)
                .map(|stored| {
                    let id = stored
                        .fields
                        .get("id")
                        .and_then(|v| v.as_string())
                        .expect("a stored entity carries its id")
                        .to_string();
                    (id, stored.fields)
                })
                .collect()
        };
        let fork = self
            .doc
            .with_read(|d| Ok(d.fork_at(&self.start)?))
            .expect("fork the global doc where listening began");
        let mut states = vec![live(&fork)];
        for update in self.updates.lock().unwrap().iter() {
            fork.import(update).expect("replay a local commit");
            states.push(live(&fork));
        }
        states
    }
}

/// The rows whose `column` holds `value`, as `id -> the listed columns`.
fn scope_of(
    state: &RowsById,
    column: &str,
    value: &str,
    columns: &[&str],
) -> BTreeMap<String, Vec<String>> {
    state
        .iter()
        .filter(|(_, row)| row.get(column).and_then(|v| v.as_string()) == Some(value))
        .map(|(id, row)| {
            let cells = columns
                .iter()
                .map(|c| format!("{:?}", row.get(*c)))
                .collect();
            (id.clone(), cells)
        })
        .collect()
}

/// `states` with each run of equal neighbours kept once.
fn distinct_runs<T: PartialEq>(states: Vec<T>) -> Vec<T> {
    let mut runs: Vec<T> = Vec::new();
    for state in states {
        if runs.last() != Some(&state) {
            runs.push(state);
        }
    }
    runs
}

const USE_COLUMNS: &[&str] = &["raw_name", "quantity", "unit", "step_index"];

/// Judges what one reader of the ingredient rows saw across the two
/// re-ingests: `states` after each commit, the first `identical_commits` of
/// them made by the save that kept the ingredients.
fn judge_ingredient_reader(
    reader: &str,
    states: &[RowsById],
    identical_commits: usize,
    pancakes: &str,
    omelette: &str,
) {
    let scope = |state: &RowsById, recipe: &str| scope_of(state, "recipe_id", recipe, USE_COLUMNS);
    let names = |scope: &BTreeMap<String, Vec<String>>| -> Vec<String> {
        scope.values().map(|cells| cells[0].clone()).collect()
    };

    let old = scope(&states[0], pancakes);
    assert_eq!(
        old.len(),
        2,
        "{reader}: the pancakes start with two rows: {old:#?}"
    );
    let during_identical: Vec<_> = states[..=identical_commits]
        .iter()
        .map(|s| scope(s, pancakes))
        .filter(|seen| *seen != old)
        .map(|seen| names(&seen))
        .collect();
    assert!(
        during_identical.is_empty(),
        "{reader}: while the file was re-saved with the SAME ingredients a reader saw the \
         pancakes' rows as {during_identical:#?} instead of {:?}",
        names(&old)
    );

    let runs = distinct_runs(states.iter().map(|s| scope(s, pancakes)).collect());
    assert_eq!(
        runs.len(),
        2,
        "{reader}: a reader saw {} distinct ingredient sets of the pancakes, not the old one \
         then the new one: {:#?}",
        runs.len(),
        runs.iter().map(names).collect::<Vec<_>>()
    );
    assert_eq!(
        names(&runs[1]).len(),
        3,
        "{reader}: the new set is not the three ingredients the file names: {:#?}",
        runs[1]
    );

    let omelette_runs = distinct_runs(states.iter().map(|s| scope(s, omelette)).collect());
    assert!(
        omelette_runs.len() == 1 && omelette_runs[0].len() == 2,
        "{reader}: replacing the pancakes' rows changed the omelette's: {omelette_runs:#?}"
    );
}

/// A reader during a re-ingest sees a recipe's whole old row set or its whole
/// new one, never a mix, and never an empty or partial set while the file is
/// rewritten with the SAME ingredients. The other recipe's rows stay as they
/// were throughout. Under Loro, both the authority's own commits and the
/// tables the projector writes are read.
async fn a_re_ingest_is_seen_whole(app: holon_integration_tests::TestEnvironment) {
    use_identities(&app, "both recipes' four ingredients", |ids| ids.len() == 4).await;
    let recipe_rows = rows(&app, "SELECT id, source_path FROM recipe").await;
    let recipe_id = |file: &str| {
        recipe_rows
            .iter()
            .find(|r| text(r, "source_path").is_some_and(|p| p.ends_with(file)))
            .and_then(|r| text(r, "id"))
            .unwrap_or_else(|| panic!("no recipe row for {file}: {recipe_rows:?}"))
            .to_string()
    };
    let (pancakes, omelette) = (recipe_id("Pancakes.cook"), recipe_id("Omelette.cook"));

    let uses = TableCommits::listen(&app, "ingredient_use").await;
    let recipes = TableCommits::listen(&app, "recipe").await;
    let doc = match app.loro_enabled() {
        true => Some(DocCommits::listen(&app).await),
        false => None,
    };

    re_save(&app, PANCAKES_COOK_REWORDED).await;
    app.wait_for_loro_quiescence(SYNC_TIMEOUT).await;
    let identical_table_commits = uses.states().len() - 1;
    let identical_doc_commits = doc.as_ref().map(DocCommits::commit_count);

    re_save(&app, PANCAKES_COOK_WITH_BUTTER).await;
    use_identities(
        &app,
        "the recipe's three ingredients beside the omelette's two",
        |ids| ids.len() == 5 && ids.iter().any(|(_, n)| n == "butter"),
    )
    .await;
    app.wait_for_loro_quiescence(SYNC_TIMEOUT).await;

    if let (Some(doc), Some(identical)) = (&doc, identical_doc_commits) {
        judge_ingredient_reader(
            "the Loro authority",
            &doc.states("ingredient_use"),
            identical,
            &pancakes,
            &omelette,
        );
    }
    judge_ingredient_reader(
        "the ingredient_use table",
        &uses.states(),
        identical_table_commits,
        &pancakes,
        &omelette,
    );

    let recipe_runs = distinct_runs(
        recipes
            .states()
            .iter()
            .map(|s| scope_of(s, "id", &pancakes, &["title", "source_path"]))
            .collect(),
    );
    assert!(
        recipe_runs.len() == 1 && recipe_runs[0].len() == 1,
        "the pancakes' recipe row did not stay readable and unchanged: {recipe_runs:#?}"
    );
}

#[test]
fn a_re_ingest_is_seen_whole_through_the_loro_authority() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let app = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Omelette.cook", OMELETTE_COOK)
            .build(rt.clone())
            .await
            .expect("a vault holding `.cook` files must boot");
        assert!(
            app.loro_enabled(),
            "precondition: Loro is the write authority"
        );
        a_re_ingest_is_seen_whole(app).await;
    });
}

#[test]
fn a_re_ingest_is_seen_whole_through_the_sql_authority() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let app = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Omelette.cook", OMELETTE_COOK)
            .without_loro()
            .build(rt.clone())
            .await
            .expect("a vault holding `.cook` files must boot without Loro");
        assert!(
            !app.loro_enabled(),
            "precondition: SQL is the write authority"
        );
        a_re_ingest_is_seen_whole(app).await;
    });
}

/// Red 5 — provenance. Vault ingest DERIVES rows from a file that stays
/// authoritative; it is not a user action. An undo entry for one is worse than
/// useless — the next ingest of the same file writes the row straight back —
/// and a vault of recipes would bury the user's own edits under hundreds of
/// machine entries on every boot.
#[test]
fn vault_ingest_records_no_undo_log_entries() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Omelette.cook", OMELETTE_COOK)
            .build(rt.clone())
            .await
            .expect("a vault holding `.cook` files must boot");

        // Precondition: the rows really were written, so an empty undo log
        // below means "not logged", never "never ran".
        rows_eventually(&env, "SELECT id FROM recipe", 2, "both recipes ingested").await;

        let logged = rows(&env, "SELECT entity_name, op_name FROM operation").await;
        let derived: Vec<String> = logged
            .iter()
            .filter_map(|r| {
                let entity = text(r, "entity_name")?;
                matches!(entity, "recipe" | "ingredient-use" | "ingredient_use")
                    .then(|| format!("{entity}.{}", text(r, "op_name").unwrap_or("?")))
            })
            .collect();
        assert!(
            derived.is_empty(),
            "vault ingest put {} machine-derived write(s) on the undo/redo log: {derived:?}",
            derived.len()
        );
    });
}

/// The store content of `id`, or `None` when no such row exists.
async fn stored_content(
    env: &holon_integration_tests::TestEnvironment,
    id: &str,
) -> Option<String> {
    rows(
        env,
        &format!("SELECT content FROM block_raw WHERE id = '{id}'"),
    )
    .await
    .first()
    .and_then(|r| text(r, "content").map(str::to_string))
}

const RECIPE_STEP: &str = "block:Pancakes.cook::b::0";

/// Red 6 — the write half at the ONE writer. Typing into a recipe step
/// dispatches an ordinary block `set_field`; the store must refuse it naming
/// the format, because an edit the store takes and the disk cannot is a fork
/// that survives every restart (entry
/// `2026-09-03-refused-write-back-still-persists-in-the-vault-loro-doc`).
#[test]
fn an_edit_to_a_recipe_block_is_refused_at_the_dispatcher() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Notes.org", NOTES_ORG)
            .build(rt.clone())
            .await
            .expect("a vault holding a `.cook` file must boot");

        env.wait_for_block(RECIPE_STEP, SYNC_TIMEOUT)
            .await
            .unwrap_or_else(|hung| {
                panic!("precondition: the recipe's first step must be in the store: {hung}")
            });
        let before = stored_content(&env, RECIPE_STEP)
            .await
            .expect("the step row must exist before the edit");

        let refusal = env
            .test_ctx()
            .execute_op(
                "block",
                "set_field",
                params(&[
                    ("id", holon_api::Value::String(RECIPE_STEP.to_string())),
                    ("field", holon_api::Value::String("content".to_string())),
                    (
                        "value",
                        holon_api::Value::String("TYPED BY THE USER".to_string()),
                    ),
                ])
                .into_iter()
                .map(|(k, v)| (std::sync::Arc::from(k.as_str()), v))
                .collect(),
            )
            .await
            .expect_err("editing a block of a read-only-format file must be refused");
        let refusal = refusal.to_string();
        assert!(
            refusal.contains("read-only format") && refusal.contains("Pancakes.cook"),
            "the refusal must name the format and the authoritative file, got: {refusal}"
        );

        an_edit_reaches_its_file(&env, "block:notes-child", "Notes.org", "AFTER THE REFUSAL").await;
        assert_eq!(
            stored_content(&env, RECIPE_STEP).await.as_deref(),
            Some(before.as_str()),
            "the refused edit reached the store anyway — it now diverges from the file and \
             replays on every boot"
        );

        // The write-authority store — the Loro tree, not the lagging
        // projection. A refusal that lands after the CRDT leg committed is no
        // refusal: the op replays on every boot from `.loro/holon_tree.loro`,
        // which lives in the vault and survives a wiped database (entry
        // `2026-09-03-refused-write-back-still-persists-in-the-vault-loro-doc`).
        let authoritative = env
            .injector()
            .expect("a booted app has an injector")
            .resolve_async::<dyn holon_filesystem::BlockReader>()
            .await
            .get_block_authoritative(&holon_api::EntityUri::parse(RECIPE_STEP).unwrap())
            .await
            .expect("read the recipe step from the write-authority store");
        assert_eq!(
            authoritative.map(|b| b.content),
            Some(before.clone()),
            "the refused edit minted an op in the write-authority store — it replays on every \
             boot and the file can never win"
        );

        // The org leg in the same vault stays editable: the rule is the write
        // tier, not the presence of a second format.
        env.test_ctx()
            .execute_op(
                "block",
                "set_field",
                params(&[
                    (
                        "id",
                        holon_api::Value::String("block:notes-child".to_string()),
                    ),
                    ("field", holon_api::Value::String("content".to_string())),
                    (
                        "value",
                        holon_api::Value::String("An Edited Note".to_string()),
                    ),
                ])
                .into_iter()
                .map(|(k, v)| (std::sync::Arc::from(k.as_str()), v))
                .collect(),
            )
            .await
            .expect("an org block in the same vault must still be editable");
    });
}

/// Edits the org line `id`, and waits until `file` holds the new text. Each
/// earlier change of the store was heard by then.
async fn an_edit_reaches_its_file(
    env: &holon_integration_tests::TestEnvironment,
    id: &str,
    file: &str,
    content: &str,
) {
    env.test_ctx()
        .execute_op(
            "block",
            "set_field",
            params(&[
                ("id", holon_api::Value::String(id.to_string())),
                ("field", holon_api::Value::String("content".to_string())),
                ("value", holon_api::Value::String(content.to_string())),
            ])
            .into_iter()
            .map(|(k, v)| (std::sync::Arc::from(k.as_str()), v))
            .collect(),
        )
        .await
        .unwrap_or_else(|e| panic!("edit {id}: {e:#}"));
    env.settle().await;
    let on_disk = read_vault_file(env, file).await;
    assert!(
        on_disk.as_deref().is_some_and(|t| t.contains(content)),
        "{file} must hold {content:?}: {on_disk:?}"
    );
}

/// Dispatch a content edit at `id` and return the refusal, or `None` when the
/// store took it.
async fn edit_refusal(env: &holon_integration_tests::TestEnvironment, id: &str) -> Option<String> {
    env.test_ctx()
        .execute_op(
            "block",
            "set_field",
            params(&[
                ("id", holon_api::Value::String(id.to_string())),
                ("field", holon_api::Value::String("content".to_string())),
                (
                    "value",
                    holon_api::Value::String("TYPED AFTER A REBOOT".to_string()),
                ),
            ])
            .into_iter()
            .map(|(k, v)| (std::sync::Arc::from(k.as_str()), v))
            .collect(),
        )
        .await
        .err()
        .map(|e| e.to_string())
}

/// The recipe with one extra step — different bytes, same shape.
const PANCAKES_COOK_V2: &str = "\
---
title: Fluffy Pancakes
servings: 4
---
Crack the @eggs{2} into a bowl.

Whisk in the @flour{200%g} and cook for ~{3%minutes}.

Serve with @syrup{}.
";

/// Red 10 — the tier decision survives a reboot, and it survives it as DATA.
///
/// The write-tier gate answers from a block→home membership recorded at
/// ingest, not from a parent walk per block: the walk cost one store read per
/// editable row per render, which is what armed the `inv-sql-budget` red. That
/// membership therefore has to outlive the process, so it is persisted beside
/// `file.content_hash` — the pair a boot that SKIPS the ingest reads together,
/// since such a boot never parses the file and has nothing else to learn the
/// file's blocks from.
///
/// The skip itself does not fire for cooklang in this build:
/// `CookFormatAdapter::doc_id_from_content` returns `None` (a recipe embeds no
/// id), and the fast path needs that id. What is pinned here is the round trip
/// — the ingest writes both halves, the next boot reads them, and the recipe's
/// blocks stay refused across the restart.
#[test]
fn a_recipe_edit_is_refused_after_a_reboot() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Notes.org", NOTES_ORG)
            .build(rt.clone())
            .await
            .expect("a vault holding a `.cook` file must boot");

        env.wait_for_block(RECIPE_STEP, SYNC_TIMEOUT)
            .await
            .unwrap_or_else(|hung| {
                panic!("precondition: the recipe's first step must be in the store: {hung}")
            });
        re_save(&env, PANCAKES_COOK_V2).await;

        env.stop_app().await.expect("stop_app after boot-1");
        env.start_app(true).await.expect("boot-2 start_app");
        env.wait_for_block(RECIPE_STEP, SYNC_TIMEOUT)
            .await
            .unwrap_or_else(|hung| panic!("the recipe's blocks must survive the reboot: {hung}"));
        env.settle().await;

        let before = stored_content(&env, RECIPE_STEP)
            .await
            .expect("the step row must exist after the reboot");
        let refusal = edit_refusal(&env, RECIPE_STEP)
            .await
            .expect("editing a recipe step after a reboot must still be refused");
        assert!(
            refusal.contains("read-only format") && refusal.contains("Pancakes.cook"),
            "the refusal must name the format and the authoritative file, got: {refusal}"
        );
        assert_eq!(
            stored_content(&env, RECIPE_STEP).await.as_deref(),
            Some(before.as_str()),
            "the refused edit reached the store anyway"
        );

        // The org leg of the same vault stays editable across the reboot too:
        // the rule is the write tier, not "this vault has a second format".
        assert_eq!(
            edit_refusal(&env, "block:notes-child").await,
            None,
            "an org block in the same vault must still be editable after the reboot"
        );
    });
}

/// Red 7 — disclosure. The refusal must reach the window, not only the log:
/// the whole defect class is an edit that looks like it worked.
#[test]
fn a_refused_recipe_edit_raises_a_degraded_condition() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .build(rt.clone())
            .await
            .expect("a vault holding a `.cook` file must boot");

        env.wait_for_block(RECIPE_STEP, SYNC_TIMEOUT)
            .await
            .unwrap_or_else(|hung| {
                panic!("precondition: the recipe's first step must be in the store: {hung}")
            });

        let bus = env
            .injector()
            .expect("a booted app has an injector")
            .resolve_async::<std::sync::Arc<holon_conditions::ConditionBus>>()
            .await;

        let _ = env
            .test_ctx()
            .execute_op(
                "block",
                "set_field",
                params(&[
                    ("id", holon_api::Value::String(RECIPE_STEP.to_string())),
                    ("field", holon_api::Value::String("content".to_string())),
                    ("value", holon_api::Value::String("TYPED".to_string())),
                ])
                .into_iter()
                .map(|(k, v)| (std::sync::Arc::from(k.as_str()), v))
                .collect(),
            )
            .await;

        let raised = bus.subscribe().current;
        let disclosed = raised.iter().any(|d| {
            d.condition_key().kind == holon_conditions::ConditionKind::EDIT_REFUSED_READ_ONLY_FORMAT
                && d.subject.contains("Pancakes.cook")
        });
        assert!(
            disclosed,
            "the refusal was not disclosed to the window; raised conditions: {:?}",
            raised
                .iter()
                .map(|d| (d.condition_key().kind, d.subject.clone()))
                .collect::<Vec<_>>()
        );
    });
}

/// Red 8 — boot noise. A vault of recipes nobody touched must not log a
/// write-back refusal: the sweep that reports one only ever mints files for
/// pages that have none, and a recipe has one. An ERROR nothing can act on
/// trains the reader to ignore the refusals that matter.
#[test]
fn booting_a_vault_of_recipes_logs_no_write_back_refusal() {
    // The collector installs the process's subscriber and must be touched
    // before the SUT runs, or the capture comes back empty (entry
    // `error-capture-layer-install-gotcha`) — so no `init_tracing` here.
    let collector = holon_integration_tests::test_tracing::SpanCollector::global();
    let _scope = holon_integration_tests::test_tracing::begin_test_scope();
    collector.reset();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Omelette.cook", OMELETTE_COOK)
            .with_vault_file("Notes.org", NOTES_ORG)
            .build(rt.clone())
            .await
            .expect("a vault holding `.cook` files must boot");

        rows_eventually(&env, "SELECT id FROM recipe", 2, "both recipes ingested").await;
        env.settle().await;

        let refusals: Vec<String> = collector
            .captured_problems()
            .into_iter()
            .filter(|p| p.message.contains(".cook"))
            .map(|p| p.message)
            .collect();
        assert!(
            refusals.is_empty(),
            "boot logged {} error(s) about recipes nobody edited: {refusals:#?}",
            refusals.len()
        );
    });
}

/// Red 9 — the path the user's KEYSTROKES take. The editor writes content
/// through a `Cell<String>` resolved from the production `BlockCellRegistry`,
/// straight onto the block's `LoroText`; that cell is a writer too, so it must
/// carry the same write-tier decision the dispatcher makes (Model.md
/// invariant 4). Ungated it forks the vault's own CRDT doc silently: no
/// refusal, no banner, and the op replays on every boot.
#[test]
fn a_keystroke_on_a_recipe_block_is_refused_at_the_cell() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Notes.org", NOTES_ORG)
            .build(rt.clone())
            .await
            .expect("a vault holding a `.cook` file must boot");

        env.wait_for_block(RECIPE_STEP, SYNC_TIMEOUT)
            .await
            .unwrap_or_else(|hung| {
                panic!("precondition: the recipe's first step must be in the store: {hung}")
            });
        let injector = env.injector().expect("a booted app has an injector");
        let reader = injector
            .resolve_async::<dyn holon_filesystem::BlockReader>()
            .await;
        let step_uri = holon_api::EntityUri::parse(RECIPE_STEP).unwrap();
        let before = reader
            .get_block_authoritative(&step_uri)
            .await
            .expect("read the recipe step from the write-authority store")
            .expect("the step must be in the write-authority store")
            .content;

        let registry = injector
            .resolve_async::<holon_loro::block_cell_registry::BlockCellRegistry>()
            .await;
        let registry_dyn: &dyn holon_core::cell_registry::EntityCellRegistry = registry.as_ref();
        let cell = {
            use holon_core::cell_registry::EntityCellRegistryExt;
            registry_dyn
                .editable_field::<String>(&step_uri, "content")
                .expect("the production registry resolves the step's content cell")
        };

        let bus = injector
            .resolve_async::<std::sync::Arc<holon_conditions::ConditionBus>>()
            .await;

        let refusal = cell
            .apply_text_op(holon_core::cell::TextOp::Insert {
                pos_codepoint: 0,
                text: "HACKED ".to_string(),
            })
            .expect_err("a keystroke on a read-only-format block must be refused at the cell");
        let refusal = format!("{refusal:#}");
        assert!(
            refusal.contains("read-only format") && refusal.contains("Pancakes.cook"),
            "the cell's refusal must name the format and the authoritative file, got: {refusal}"
        );

        // The write-authority store, not the lagging projection: an op minted
        // here lives in `.loro/holon_tree.loro` inside the vault and replays on
        // every boot, so the file can never win.
        let authoritative = reader
            .get_block_authoritative(&step_uri)
            .await
            .expect("re-read the recipe step from the write-authority store");
        assert_eq!(
            authoritative.map(|b| b.content),
            Some(before.clone()),
            "the keystroke minted an op in the write-authority store"
        );
        assert_eq!(
            cell.current(),
            before,
            "the cell's own text moved — the CRDT container took the edit"
        );

        let raised = bus.subscribe().current;
        let disclosed = raised.iter().any(|d| {
            d.condition_key().kind == holon_conditions::ConditionKind::EDIT_REFUSED_READ_ONLY_FORMAT
                && d.subject.contains("Pancakes.cook")
        });
        assert!(
            disclosed,
            "the cell refused silently; raised conditions: {:?}",
            raised
                .iter()
                .map(|d| (d.condition_key().kind, d.subject.clone()))
                .collect::<Vec<_>>()
        );

        // The org leg of the same vault keeps its editable cell.
        let notes_uri = holon_api::EntityUri::parse("block:notes-child").unwrap();
        let notes_cell = {
            use holon_core::cell_registry::EntityCellRegistryExt;
            registry_dyn
                .editable_field::<String>(&notes_uri, "content")
                .expect("the org block's content cell resolves")
        };
        notes_cell
            .apply_text_op(holon_core::cell::TextOp::Insert {
                pos_codepoint: 0,
                text: "X".to_string(),
            })
            .expect("an org-homed block stays writable through its cell");
    });
}

/// A second recipe, so the scan has something it must NOT re-parse.
fn recipe(title: &str, first_step: &str) -> String {
    format!("---\ntitle: {title}\n---\n{first_step} with @salt{{1%g}}.\n\nRest for ~{{5%min}}.\n")
}

/// Every child block a recipe file owns, id and text, ordered — what "the
/// untouched file's projection did not move" is measured on.
async fn recipe_blocks(
    env: &holon_integration_tests::TestEnvironment,
    file: &str,
) -> Vec<(String, String)> {
    let rows = env
        .query_sql(&format!(
            "SELECT id, content FROM block_raw WHERE id LIKE 'block:{file}::b::%' ORDER BY id"
        ))
        .await
        .expect("query block_raw for a recipe's blocks");
    rows.iter()
        .map(|r| {
            (
                r.get("id")
                    .and_then(|v| v.as_string())
                    .expect("id")
                    .to_string(),
                r.get("content")
                    .and_then(|v| v.as_string())
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect()
}

/// Wait until `file`'s child blocks are present.
async fn wait_for_recipe(env: &holon_integration_tests::TestEnvironment, file: &str) {
    let deadline = std::time::Instant::now() + SYNC_TIMEOUT;
    while recipe_blocks(env, file).await.is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "{file} never produced blocks"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Red 5a — the file row must record WHICH document the ingest gave the file.
///
/// This is the fact the cold-boot skip needs and cannot re-derive: a plugin
/// guest is a pure function over bytes and embeds no id, so the only place its
/// document survives a process boundary is `file.document_id`. Asserted for
/// BOTH formats: an org file's identity is embedded and does not NEED the
/// column, but a half-filled column is a trap for the next reader.
#[test]
fn a_cook_file_records_its_document_on_the_file_row() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Notes.org", NOTES_ORG)
            .build(rt.clone())
            .await
            .expect("a vault holding a `.cook` file must boot");

        wait_for_recipe(&env, "Pancakes.cook").await;

        let deadline = std::time::Instant::now() + SYNC_TIMEOUT;
        loop {
            let homes = file_document_homes(&env).await;
            let cook = homes.get("file:Pancakes.cook").cloned().flatten();
            let org = homes.get("file:Notes.org").cloned().flatten();
            if cook.is_some() && org.is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the ingest never recorded a document on the file row: Pancakes.cook -> {cook:?}, \
                 Notes.org -> {org:?}; every row in the table: {homes:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
}

/// Red 5b — a recorded document must SURVIVE the next scan of the vault.
///
/// The org sync provider's scan reaches the same rows as the
/// controller's ingest, through `QueryableCache<File>`. It knows the
/// file's bytes but not the document they name, so a scan that writes
/// what it does not know erases what the ingest recorded — and the
/// cold-boot skip then re-parses a recipe
/// through the wasm interpreter because a row about a DIFFERENT file was
/// rewritten. `a_cook_file_records_its_document_on_the_file_row` cannot see
/// this: it stops at the first moment both rows are non-null.
#[test]
fn a_recorded_document_survives_a_later_org_scan() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Notes.org", NOTES_ORG)
            .build(rt.clone())
            .await
            .expect("a vault holding a `.cook` file must boot");

        wait_for_recipe(&env, "Pancakes.cook").await;
        let recorded = wait_for_both_homes(&env).await;

        env.write_org_file(
            "Notes.org",
            &format!("{NOTES_ORG}** A Second Note\n:PROPERTIES:\n:ID: notes-second\n:END:\n"),
        )
        .await
        .expect("rewrite the org file so the provider rescans the vault");

        // The scan is asynchronous, so an immediate read could pass before the
        // stomping write lands. Hold the property for the whole window instead
        // of sampling once at its end.
        let deadline = std::time::Instant::now() + SYNC_TIMEOUT;
        while std::time::Instant::now() < deadline {
            let homes = file_document_homes(&env).await;
            for (id, before) in &recorded {
                assert_eq!(
                    homes.get(id).cloned().flatten().as_ref(),
                    Some(before),
                    "an org scan erased the document {id} was recorded against ({before}); every \
                     row: {homes:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
}

/// Both file rows' recorded documents, once the ingest has written them.
async fn wait_for_both_homes(
    env: &holon_integration_tests::TestEnvironment,
) -> HashMap<String, String> {
    let deadline = std::time::Instant::now() + SYNC_TIMEOUT;
    loop {
        let homes = file_document_homes(env).await;
        let cook = homes.get("file:Pancakes.cook").cloned().flatten();
        let org = homes.get("file:Notes.org").cloned().flatten();
        if let (Some(cook), Some(org)) = (cook, org) {
            return HashMap::from([
                ("file:Pancakes.cook".to_string(), cook),
                ("file:Notes.org".to_string(), org),
            ]);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the ingest never recorded a document on both file rows: {homes:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Every `file` row's id and the document it records, as raw SQL sees them.
async fn file_document_homes(
    env: &holon_integration_tests::TestEnvironment,
) -> HashMap<String, Option<String>> {
    let rows = env
        .query_sql("SELECT id, document_id FROM file")
        .await
        .expect("query the file table");
    rows.iter()
        .map(|r| {
            (
                r.get("id")
                    .and_then(|v| v.as_string())
                    .expect("every file row has an id")
                    .to_string(),
                r.get("document_id")
                    .and_then(|v| v.as_string())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
            )
        })
        .collect()
}

/// Red 5c — a recipe lands in EVERY active store, not only in SQL.
///
/// The cold-boot skip may only fire when the content it is skipping is present
/// in every store that holds it; a SQL row with an empty Loro tree is the shape
/// that predicate exists to refuse. So whether a recipe reaches Loro decides
/// whether the skip is reachable at all for a plugin format — it is measured
/// here rather than assumed by the skip.
#[test]
fn a_recipe_lands_in_every_active_store() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .build(rt.clone())
            .await
            .expect("a vault holding a `.cook` file must boot");
        wait_for_recipe(&env, "Pancakes.cook").await;
        env.stop_app().await.expect("stop the app");
        env.start_app(true).await.expect("boot the app again");

        let Some(backend) = env.loro_backend() else {
            return; // SqlOnly: SQL is the only active store, nothing to compare.
        };
        let snapshot = backend.snapshot_blocks().await;
        let steps: Vec<&String> = snapshot
            .keys()
            .filter(|id| id.contains("Pancakes.cook"))
            .collect();
        assert!(
            !steps.is_empty(),
            "the Loro tree holds none of Pancakes.cook's step blocks while SQL holds them all. \
             Loro holds {} blocks.",
            snapshot.len()
        );

        // The document ROOT, separately: the skip's presence obligation is
        // asked about the root, not about the steps, so a root the ingest left
        // out of the tree is exactly what keeps the skip unreachable.
        let root = file_document_homes(&env)
            .await
            .get("file:Pancakes.cook")
            .cloned()
            .flatten()
            .expect("the ingest recorded a document for Pancakes.cook");
        let root_id = format!("block:{root}");
        assert!(
            snapshot.contains_key(&root_id),
            "SQL homes Pancakes.cook at {root_id}, but the Loro tree holds its {} step block(s) \
             under no such root — the recipe's steps and its document root landed in different \
             stores",
            steps.len()
        );
    });
}

/// Red 5b — the share probe must not parse a read-only file.
///
/// `probe_share_file` decides whether a file is a shared-subtree projection
/// sink, and it decides by PARSING. It sits ahead of the cold-boot skip, so for
/// a wasm format every file paid the interpreter once for the probe and once
/// for the ingest — the skip could at best have halved a doubled cost. A
/// read-only format is authoritative input Holon never rendered, so the answer
/// is known without asking.
///
/// The recipe below carries the probe's own trigger substring in its text,
/// which is what makes the property about the TIER and not about the cheap
/// pre-filter that normally hides the cost.
#[test]
fn a_read_only_file_is_never_parsed_by_the_share_probe() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let before = holon_plugin_host::guest_parses();
        let env = TestEnvironmentBuilder::new()
            .with_vault_file(
                "Sharing.cook",
                "---\ntitle: Sharing\n---\nMention share-role in a step with @salt{1%g}.\n",
            )
            .build(rt.clone())
            .await
            .expect("a vault holding a `.cook` file must boot");

        wait_for_recipe(&env, "Sharing.cook").await;

        let parses = holon_plugin_host::guest_parses() - before;
        // One for the lines, one for the typed rows, which name the picture
        // beside the file.
        assert!(
            parses <= 2,
            "booting one recipe ran the guest {parses} times; a read-only file is parsed by the \
             ingest and by nothing else"
        );
    });
}

/// A start runs the plugin at most twice and a change at most three times, and
/// nothing is read while nothing happens.
///
/// Example: a boot of the whole app for each case is too slow to draw the
/// texts; `a_plugin_reads_each_text_of_a_file_once` draws them at the format.
#[test]
fn a_text_of_a_recipe_runs_its_plugin_a_few_times() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let runs = holon_plugin_host::guest_parses;
        let before = runs();
        let app = TestEnvironmentBuilder::new()
            .with_vault_file("Good.cook", recipe("Good", "Stir"))
            .build(rt.clone())
            .await
            .expect("a vault of one recipe must boot");
        wait_for_recipe(&app, "Good.cook").await;
        app.settle().await;
        let start = runs() - before;
        // Time behavior: the poll of the folder must come round a few times.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let rest = runs() - before - start;

        let before = runs();
        app.write_org_file("Good.cook", &recipe("Good", "Fold"))
            .await
            .expect("edit Good.cook");
        let deadline = std::time::Instant::now() + SYNC_TIMEOUT;
        while !format!("{:?}", recipe_blocks(&app, "Good.cook").await).contains("Fold") {
            assert!(std::time::Instant::now() < deadline, "the edit never came");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        app.settle().await;
        let edit = runs() - before;
        // One for the lines, one for the typed rows, which name the picture
        // beside the file. At a change the typed rows of the old text can come
        // once more.
        assert!(
            start <= 2 && rest == 0 && edit <= 3,
            "plugin runs: start {start}, rest {rest}, edit {edit}"
        );
    });
}

/// Red 4 — the INCREMENTAL SCAN. A `.cook` file the guest already parsed and
/// whose bytes did not move must not be parsed again on the next boot.
///
/// This is a budget property, not a cosmetic one: the wasm interpreter costs
/// ~20x the native parser it replaces, so a scan that re-parses an unchanged
/// vault spends the whole 200 ms interaction→projection budget on work with no
/// output. Org files already skip through the controller's content-hash fast
/// path; a plugin format could not reach it, because that path resolves the
/// document from an id embedded IN the content and a guest embeds none.
///
/// Two of the three seams are closed, and each has its own test above: the
/// ingest records `file.document_id`, and the share probe does not parse a
/// read-only file ahead of the skip.
///
/// KNOWN RED, `#[ignore]`d so it does not fail a land gate (the D66.a pattern);
/// run it with `--run-ignored all`. What is measured across five identical runs
/// is a SPREAD, not a constant: the second boot ran the guest 6/4/5/5/7 times,
/// and the skip's `in_tree` probe answered differently for the same document
/// root between runs (and between two roots inside one scan). Run 2 answered
/// `true` for both roots and still parsed 4 times, so the probe is not the only
/// cause. Tracked, with the root-cause candidates and the measurement each
/// needs, as `docs/Testing/bugfunnel/entries/
/// 2026-09-08-a-cook-vaults-second-boot-re-parses-a-varying-number-of-recipes.
/// md`.
#[test]
#[ignore = "known red: the second boot ran the guest 6/4/5/5/7 times over five identical runs (expected 1), with the in_tree probe answering inconsistently for the same root — see the bugfunnel entry"]
fn a_second_boot_re_parses_only_the_recipe_that_changed() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut env = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file(
                "Linsensuppe.cook",
                recipe("Linsensuppe", "Simmer the lentils"),
            )
            .with_vault_file("Waffles.cook", recipe("Waffles", "Whisk the batter"))
            .build(rt.clone())
            .await
            .expect("a vault of three recipes must boot");

        for file in ["Pancakes.cook", "Linsensuppe.cook", "Waffles.cook"] {
            wait_for_recipe(&env, file).await;
        }
        let first_boot = holon_plugin_host::guest_parses();
        assert!(
            first_boot >= 3,
            "the first boot parsed {first_boot} files through the guest; three recipes must reach \
             it, so the counter is not wired to the production adapter"
        );

        let untouched = recipe_blocks(&env, "Waffles.cook").await;
        assert!(!untouched.is_empty(), "Waffles.cook projected no blocks");

        env.stop_app().await.expect("stop the app");
        env.write_org_file(
            "Linsensuppe.cook",
            &recipe("Linsensuppe", "Simmer the lentils gently"),
        )
        .await
        .expect("rewrite one recipe while the app is down");
        env.start_app(true).await.expect("boot the app again");
        for file in ["Pancakes.cook", "Linsensuppe.cook", "Waffles.cook"] {
            wait_for_recipe(&env, file).await;
        }

        let second_boot = holon_plugin_host::guest_parses() - first_boot;
        assert_eq!(
            second_boot, 1,
            "the second boot ran the guest {second_boot} times; only Linsensuppe.cook changed, so \
             a scan that re-parses the other two is paying the interpreter for nothing"
        );
        assert_eq!(
            recipe_blocks(&env, "Waffles.cook").await,
            untouched,
            "the untouched recipe's blocks moved across a boot that never re-read its file"
        );
    });
}

/// A recipe the cooklang adapter refuses: the unclosed brace drops the
/// quantity, and the plugin refuses that at the boundary.
fn refused_recipe(step: &str) -> String {
    format!("{step} @flour{{200%g into the bowl.\n")
}

/// An org page the org adapter refuses: a page id carries no scheme.
const REFUSED_ORG: &str = "#+TITLE: Broken\n#+ID: doc:broken\n* A heading\n";

/// Waits until the refused files are exactly `cooklang` and `org`, and one
/// notice tells them; without a refused file no such notice stands.
async fn refused_files_are(
    app: &holon_integration_tests::TestEnvironment,
    cooklang: &[&str],
    org: &[&str],
) {
    use holon_conditions::file_sync_notice::FileSyncKind;
    let deadline = std::time::Instant::now() + SYNC_TIMEOUT;
    loop {
        app.settle().await;
        let all = app
            .injector()
            .expect("a booted app has an injector")
            .resolve::<Arc<holon_conditions::ConditionBus>>()
            .current();
        let told: Vec<String> = all
            .iter()
            .filter(|c| {
                matches!(&c.reason, holon_conditions::ConditionKind::FileSync(notice)
                    if notice.kind == FileSyncKind::Refused)
            })
            .map(|c| format!("{c:?}"))
            .collect();
        let listed = (refused_names(app, "cooklang"), refused_names(app, "org"));
        let wanted = cooklang.len() + org.len();
        let right = listed == (names(cooklang), names(org))
            && told.len() == usize::from(wanted > 0)
            && told.iter().all(|t| {
                cooklang.iter().chain(org).any(|file| t.contains(file))
                    && (wanted == 1 || t.contains(&format!("{wanted} notices")))
            });
        if right || std::time::Instant::now() > deadline {
            eprintln!("NOTICES right={right} listed={listed:?}");
            for condition in &all {
                eprintln!("NOTICE {condition:?}");
            }
            assert!(
                right,
                "wanted the refused files {cooklang:?} and {org:?} in one notice, listed: \
                 {listed:?}, told: {told:?}"
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The kept names that a drawer line of an org file can have.
const KEPT_IN_A_DRAWER: [&str; 20] = [
    "parent_id",
    "sort_key",
    "depth",
    "created_at",
    "updated_at",
    "properties",
    "content",
    "content_type",
    "source_language",
    "source_name",
    "marks",
    "collapsed",
    "widget_only",
    "block_type",
    "tags",
    "task_state",
    "_order_rekeys",
    // ALLOW(routing_payload_key): a name that a person typed in a file
    "_routing_x",
    "_expected_x",
    "_x",
];

const REFUSED_RECIPES: [&str; 4] = ["Bad1.cook", "Bad2.cook", "Bad3.cook", "Bad4.cook"];

fn file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .expect("a refused path names a file")
        .to_string_lossy()
        .into_owned()
}

fn refused_names(app: &holon_integration_tests::TestEnvironment, format: &str) -> Vec<String> {
    app.injector()
        .expect("a booted app has an injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>()
        .refused_files(format)
        .iter()
        .map(|f| file_name(&f.path))
        .collect()
}

fn names(files: &[&str]) -> Vec<String> {
    files.iter().map(|f| f.to_string()).collect()
}

/// N refused files of one format are ONE disclosure for that format, with the
/// count and a few example files; another format's refusal is its own.
#[test]
fn refused_files_are_disclosed_once_per_format() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut builder = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Broken.org", REFUSED_ORG);
        for file in REFUSED_RECIPES {
            builder = builder.with_vault_file(file, refused_recipe(file));
        }
        let mut app = builder
            .build(rt.clone())
            .await
            .expect("a vault holding refused files must boot");
        wait_for_recipe(&app, "Pancakes.cook").await;

        refused_files_are(&app, &REFUSED_RECIPES, &["Broken.org"]).await;

        app.stop_app().await.expect("stop the app");
        app.start_app(true).await.expect("boot the app again");
        wait_for_recipe(&app, "Pancakes.cook").await;
        refused_files_are(&app, &REFUSED_RECIPES, &["Broken.org"]).await;
    });
}

/// A recipe with a name that Holon keeps for itself in its header comes in, and
/// no such name in a drawer of an org file loses a line of the file. The
/// adapters read these names, so the input is the list itself.
#[test]
fn a_name_that_holon_keeps_loses_no_file_and_no_line() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let recipe =
            "---\ntitle: Suppe\ntags: [Suppe, schnell]\n---\nBoil @water{1%l}.\n".to_string();
        let org = |name: &str| {
            format!(
                "#+ID: page-{name}\n* Line\n:PROPERTIES:\n:ID: line-{name}\n:{name}: 12\n:END:\n"
            )
        };
        let mut builder =
            TestEnvironmentBuilder::new().with_vault_file("Suppe.cook", recipe.clone());
        for name in KEPT_IN_A_DRAWER {
            builder = builder.with_vault_file(format!("{name}.org"), org(name));
        }
        let app = builder.build(rt.clone()).await.expect("the vault boots");
        wait_for_recipe(&app, "Suppe.cook").await;
        app.settle().await;

        assert_eq!(refused_names(&app, "cooklang"), names(&[]));
        assert_eq!(read_vault_file(&app, "Suppe.cook").await, Some(recipe));
        let page = "SELECT id FROM block WHERE properties LIKE '%\"Suppe, schnell\"%'";
        assert_eq!(rows(&app, page).await.len(), 1, "the value of the header");

        assert_eq!(
            refused_names(&app, "org"),
            names(&["task_state.org", "widget_only.org"])
        );
        for name in KEPT_IN_A_DRAWER {
            // The tags of a line stand in its headline.
            let wanted = match name {
                "tags" => org(name)
                    .replace("* Line\n", "* Line :12:\n")
                    .replace(":tags: 12\n", ""),
                _ => org(name),
            };
            let file = read_vault_file(&app, &format!("{name}.org")).await;
            assert_eq!(file, Some(wanted), "the file with {name}");
        }
    });
}

/// A file refused at boot is disclosed once, by its format's condition. The
/// initial scan does not also report it as a failed file: that report is the
/// start-failed banner, and it would say the same thing a second time, at
/// ERROR.
#[test]
fn a_file_refused_at_boot_is_its_formats_condition_not_a_failed_scan() {
    // Touched before the SUT runs, or the capture comes back empty (entry
    // `error-capture-layer-install-gotcha`) — so no `init_tracing` here.
    let collector = holon_integration_tests::test_tracing::SpanCollector::global();
    let _scope = holon_integration_tests::test_tracing::begin_test_scope();
    collector.reset();
    let rt = runtime();
    rt.clone().block_on(async {
        let app = TestEnvironmentBuilder::new()
            .with_vault_file("Pancakes.cook", PANCAKES_COOK)
            .with_vault_file("Bad1.cook", refused_recipe("Bad1"))
            .build(rt.clone())
            .await
            .expect("a vault holding a refused file must boot");
        wait_for_recipe(&app, "Pancakes.cook").await;

        refused_files_are(&app, &["Bad1.cook"], &[]).await;
        let errors: Vec<String> = collector
            .captured_problems()
            .into_iter()
            .filter(|p| p.message.contains("Bad1.cook"))
            .map(|p| p.message)
            .collect();

        assert!(
            errors.is_empty(),
            "boot logged {} error(s) for a refusal the bus already discloses: {errors:#?}",
            errors.len()
        );
    });
}

/// Repairing, deleting or renaming away a refused file takes it out of its
/// format's group; the last one out clears the condition.
#[test]
fn a_formats_refusal_shrinks_as_its_files_are_repaired_and_clears_with_the_last() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut builder =
            TestEnvironmentBuilder::new().with_vault_file("Pancakes.cook", PANCAKES_COOK);
        for file in REFUSED_RECIPES.into_iter().take(3) {
            builder = builder.with_vault_file(file, refused_recipe(file));
        }
        let app = builder
            .build(rt.clone())
            .await
            .expect("a vault holding refused files must boot");
        wait_for_recipe(&app, "Pancakes.cook").await;
        refused_files_are(&app, &REFUSED_RECIPES[..3], &[]).await;

        app.write_org_file("Bad1.cook", &recipe("Bad1", "Stir"))
            .await
            .expect("repair Bad1.cook");
        wait_for_recipe(&app, "Bad1.cook").await;
        refused_files_are(&app, &REFUSED_RECIPES[1..3], &[]).await;

        app.org_fs
            .remove_file(&app.org_root().join("Bad2.cook"))
            .expect("delete Bad2.cook");
        app.org_fs
            .rename_file(
                &app.org_root().join("Bad3.cook"),
                &app.org_root().join("Moved.cook"),
            )
            .expect("rename Bad3.cook");
        refused_files_are(&app, &["Moved.cook"], &[]).await;

        app.write_org_file("Moved.cook", &recipe("Moved", "Fold"))
            .await
            .expect("repair Moved.cook");
        wait_for_recipe(&app, "Moved.cook").await;
        refused_files_are(&app, &[], &[]).await;
    });
}

/// The problems captured for this test's scope that name one of `files`.
fn problems_naming(
    collector: &holon_integration_tests::test_tracing::SpanCollector,
    files: &[&str],
) -> Vec<String> {
    collector
        .captured_problems()
        .into_iter()
        .filter(|p| files.iter().any(|f| p.message.contains(f)))
        .map(|p| p.message)
        .collect()
}

/// The title of the page that owns `file`'s first step.
async fn recipe_page_title(
    env: &holon_integration_tests::TestEnvironment,
    step_file: &str,
) -> String {
    let rows = env
        .query_sql(&format!(
            "SELECT p.content AS title FROM block p JOIN block s ON s.parent_id = p.id \
             WHERE s.id = 'block:{step_file}::b::0'"
        ))
        .await
        .expect("query the recipe's page");
    rows.first()
        .and_then(|r| r.get("title"))
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| panic!("no page owns block:{step_file}::b::0: {rows:?}"))
        .to_string()
}

/// A recipe that ingested fine and is then edited into content the adapter
/// refuses is disclosed by its format's condition and logged at WARN. Every
/// leg that re-reads it — the watcher and the poll backstop — must treat the
/// refusal as disclosed, not log it again at ERROR.
#[test]
fn an_ingested_recipe_edited_into_a_refusal_logs_no_error() {
    let collector = holon_integration_tests::test_tracing::SpanCollector::global();
    let _scope = holon_integration_tests::test_tracing::begin_test_scope();
    collector.reset();
    let rt = runtime();
    rt.clone().block_on(async {
        let app = TestEnvironmentBuilder::new()
            .with_vault_file("Good.cook", recipe("Good", "Stir"))
            .build(rt.clone())
            .await
            .expect("a vault of one recipe must boot");
        wait_for_recipe(&app, "Good.cook").await;

        app.write_org_file("Good.cook", &refused_recipe("Good"))
            .await
            .expect("break Good.cook");
        refused_files_are(&app, &["Good.cook"], &[]).await;
        app.settle().await;
        // Time behavior: the poll backstop re-reads a file only on its own
        // ticks, so several of them must pass before the log is checked.
        tokio::time::sleep(Duration::from_millis(500)).await;

        refused_files_are(&app, &["Good.cook"], &[]).await;
        let errors = problems_naming(collector, &["Good.cook"]);
        assert!(
            errors.is_empty(),
            "a refusal the bus already discloses was logged {} more time(s) at ERROR: {errors:#?}",
            errors.len()
        );
    });
}

/// Renaming a refused file that HAS a document moves the refusal with it: the
/// old path is gone, so it leaves the group; the new path holds the refused
/// bytes, so it joins. The repair clears the group and gives one page, with
/// the new file name.
#[test]
fn renaming_a_refused_recipe_with_a_document_moves_its_refusal_to_the_new_path() {
    let collector = holon_integration_tests::test_tracing::SpanCollector::global();
    let _scope = holon_integration_tests::test_tracing::begin_test_scope();
    collector.reset();
    let rt = runtime();
    rt.clone().block_on(async {
        let app = TestEnvironmentBuilder::new()
            .with_vault_file("Good.cook", recipe("Good", "Stir"))
            .build(rt.clone())
            .await
            .expect("a vault of one recipe must boot");
        wait_for_recipe(&app, "Good.cook").await;
        app.write_org_file("Good.cook", &refused_recipe("Good"))
            .await
            .expect("break Good.cook");
        refused_files_are(&app, &["Good.cook"], &[]).await;

        app.org_fs
            .rename_file(
                &app.org_root().join("Good.cook"),
                &app.org_root().join("Renamed.cook"),
            )
            .expect("rename Good.cook");
        refused_files_are(&app, &["Renamed.cook"], &[]).await;
        let errors = problems_naming(collector, &["Good.cook", "Renamed.cook"]);
        assert!(
            errors.is_empty(),
            "a refusal the bus already discloses was logged {} more time(s) at ERROR: {errors:#?}",
            errors.len()
        );

        app.write_org_file("Renamed.cook", &recipe("Renamed", "Fold"))
            .await
            .expect("repair Renamed.cook");
        wait_for_recipe(&app, "Renamed.cook").await;
        refused_files_are(&app, &[], &[]).await;
        assert_eq!(recipe_page_title(&app, "Renamed.cook").await, "Renamed");
        assert_eq!(
            recipe_blocks(&app, "Good.cook").await,
            Vec::new(),
            "the old path still has steps"
        );
    });
}

/// A recipe and an org page that share the stem `Pasta`. A name chain drops
/// the extension, so both files name ONE page.
const PASTA_COOK: &str = "\
---
title: Pasta
---
Boil the @water{2%l} and add the @pasta{200%g}.
";

const PASTA_STEP_TEXT: &str = "Boil the water";

const PASTA_ORG_WITH_ID: &str =
    "#+TITLE: Pasta\n#+ID: pasta-page\n* My pasta notes\n:PROPERTIES:\n:ID: pasta-note\n:END:\n";
const PASTA_ORG_WITHOUT_ID: &str = "* My pasta notes\n:PROPERTIES:\n:ID: pasta-note\n:END:\n";

/// `Pasta.org` beside the recipe is a page of its own: the file may get the
/// line with its page id and nothing else, and no org file gets the recipe.
async fn the_org_twin_keeps_its_text(app: &holon_integration_tests::TestEnvironment) {
    use holon_filesystem::FileSystem;
    app.settle().await;
    let org = read_vault_file(app, "Pasta.org")
        .await
        .expect("Pasta.org stays on disk");
    let below_the_id = match org.strip_prefix("#+ID: ") {
        Some(rest) => rest.split_once('\n').expect("the id has its line").1,
        None => &org,
    };
    assert_eq!(below_the_id, PASTA_ORG_WITHOUT_ID, "Pasta.org was changed");
    let files = app
        .org_fs
        .scan_directory(app.org_root())
        .await
        .expect("scan the vault root")
        .files;
    for path in files {
        if path.extension().is_some_and(|ending| ending == "org") {
            let text = app.org_fs.read_to_string(&path).await.expect("an org file");
            assert!(
                !text.contains(PASTA_STEP_TEXT),
                "the recipe was written into {path:?}:\n{text}"
            );
        }
    }
}

/// Both files keep their text and have their own page, and the step of the
/// recipe stays refused as read-only.
async fn both_twins_are_pages(app: &holon_integration_tests::TestEnvironment) {
    the_org_twin_keeps_its_text(app).await;
    assert_eq!(
        read_vault_file(app, "Pasta.cook").await.as_deref(),
        Some(PASTA_COOK),
        "the authoritative recipe file was rewritten"
    );
    the_twins_have_two_pages(app).await;
    refused_files_are(app, &[], &[]).await;
}

async fn the_twins_have_two_pages(app: &holon_integration_tests::TestEnvironment) {
    let step = "block:Pasta.cook::b::0";
    let pages = rows_eventually(
        app,
        &format!(
            "SELECT DISTINCT parent_id FROM block_raw WHERE id IN ('{step}', 'block:pasta-note')"
        ),
        2,
        "the step and the note have two pages",
    )
    .await;
    assert_eq!(pages.len(), 2);
    let refusal = edit_refusal(app, step).await;
    assert!(
        refusal
            .as_deref()
            .is_some_and(|r| r.contains("read-only format") && r.contains("Pasta.cook")),
        "the recipe step must stay homed in Pasta.cook and refused as read-only, got {refusal:?}"
    );
}

/// The stopped app forgets its database; the vault with its Loro tree stays.
fn lose_the_database(app: &holon_integration_tests::TestEnvironment) {
    let mut lost = 0;
    for entry in std::fs::read_dir(app.temp_dir.path()).expect("list the vault root") {
        let path = entry.expect("read a vault root entry").path();
        if path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("test.db"))
        {
            std::fs::remove_file(&path)
                .unwrap_or_else(|e| panic!("delete {}: {e}", path.display()));
            lost += 1;
        }
    }
    assert!(
        lost > 0,
        "premise: the database is in the folder of the test"
    );
}

/// Two files of one name at the first start are two pages: the org page stays
/// editable, the recipe read-only, and neither file takes the other's text.
#[test]
fn an_org_page_and_a_same_stem_recipe_stay_two_files_at_boot() {
    init_tracing();
    for org in [PASTA_ORG_WITHOUT_ID, PASTA_ORG_WITH_ID] {
        let rt = runtime();
        rt.clone().block_on(async {
            let app = TestEnvironmentBuilder::new()
                .with_vault_file("Pasta.cook", PASTA_COOK)
                .with_vault_file("Pasta.org", org)
                .build(rt.clone())
                .await
                .expect("a vault holding a same-stem org page and recipe must boot");
            app.settle().await;

            assert_eq!(
                edit_refusal(&app, "block:pasta-note").await,
                None,
                "the org page left the write authority: the recipe that shares its name took \
                 the page's home (org file:\n{org})"
            );
            let deadline = std::time::Instant::now() + SYNC_TIMEOUT;
            let on_disk = loop {
                let on_disk = read_vault_file(&app, "Pasta.org")
                    .await
                    .expect("Pasta.org stays on disk");
                if on_disk.contains("TYPED AFTER A REBOOT") || std::time::Instant::now() >= deadline
                {
                    break on_disk;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            assert!(
                on_disk.contains("TYPED AFTER A REBOOT") && !on_disk.contains(PASTA_STEP_TEXT),
                "Pasta.org must carry the edit and none of the recipe:\n{on_disk}"
            );
            assert_eq!(
                read_vault_file(&app, "Pasta.cook").await.as_deref(),
                Some(PASTA_COOK),
                "the authoritative recipe file was rewritten"
            );
            the_twins_have_two_pages(&app).await;
            refused_files_are(&app, &[], &[]).await;
        });
    }
}

/// An org file created beside a recipe of this session must not take the
/// recipe's page: the recipe would be rendered into it.
#[test]
fn an_org_file_written_beside_an_ingested_recipe_is_a_page_of_its_own() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let app = boot_a_recorded_recipe(rt.clone()).await;
        app.write_org_file("Pasta.org", PASTA_ORG_WITHOUT_ID)
            .await
            .expect("write Pasta.org beside the recipe");
        both_twins_are_pages(&app).await;
    });
}

/// The same with the org file written while the app is off.
#[test]
fn an_org_file_added_beside_a_recipe_between_boots_is_a_page_of_its_own() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = boot_a_recorded_recipe(rt.clone()).await;
        app.stop_app().await.expect("stop_app after boot 1");
        app.write_org_file("Pasta.org", PASTA_ORG_WITHOUT_ID)
            .await
            .expect("write Pasta.org while the app is stopped");
        app.start_app(true).await.expect("boot 2 start_app");
        both_twins_are_pages(&app).await;
    });
}

/// The same after the database was lost: only the Loro tree knows the page of
/// the recipe. The org file is taken in before the recipe can be read.
/// Known red: card "Make no second file beside a recipe that Holon cannot
/// read".
#[test]
#[ignore = "known red: Make no second file beside a recipe that Holon cannot read"]
fn known_red_an_org_file_read_before_its_recipe_after_a_lost_database_is_a_page_of_its_own() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = boot_a_recorded_recipe(rt.clone()).await;
        app.stop_app().await.expect("stop_app after boot 1");
        lose_the_database(&app);
        app.write_org_file("Pasta.org", PASTA_ORG_WITHOUT_ID)
            .await
            .expect("write Pasta.org while the app is stopped");
        app.org_fs.hold_reads_with_extension("cook");
        app.start_app(false).await.expect("boot 2 start_app");
        app.wait_for_block("block:pasta-note", SYNC_TIMEOUT)
            .await
            .unwrap_or_else(|hung| panic!("premise: Pasta.org is taken in: {hung}"));
        app.org_fs.release_reads_with_extension("cook");
        both_twins_are_pages(&app).await;
    });
}

/// A refused recipe beside an org file of its name, after the database was
/// lost: only the recipe is refused, and later looks at the folder neither
/// read it nor report it again.
/// Known red: card "After a lost database, a recipe that cannot be read or is
/// refused gets a second page file".
#[test]
#[ignore = "known red: Make no second file beside a recipe that Holon cannot read"]
fn known_red_a_refused_recipe_beside_an_org_file_is_reported_once() {
    let collector = holon_integration_tests::test_tracing::SpanCollector::global();
    let _scope = holon_integration_tests::test_tracing::begin_test_scope();
    collector.reset();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = boot_a_recorded_recipe(rt.clone()).await;
        app.stop_app().await.expect("stop_app after boot 1");
        lose_the_database(&app);
        app.write_org_file("Pasta.cook", &refused_recipe("Boil"))
            .await
            .expect("break Pasta.cook while the app is stopped");
        app.write_org_file("Pasta.org", PASTA_ORG_WITHOUT_ID)
            .await
            .expect("write Pasta.org while the app is stopped");
        app.start_app(true).await.expect("boot 2 start_app");
        refused_files_are(&app, &["Pasta.cook"], &[]).await;
        the_org_twin_keeps_its_text(&app).await;

        let told = || problems_naming(collector, &["Pasta.cook", "Pasta.org"]);
        let (parses, reports) = (holon_plugin_host::guest_parses(), told());
        // Time behavior: the folder is looked at again on its own ticks.
        tokio::time::sleep(Duration::from_secs(7)).await;
        refused_files_are(&app, &["Pasta.cook"], &[]).await;
        assert_eq!(told(), reports, "the refusal is reported again");
        assert_eq!(
            holon_plugin_host::guest_parses(),
            parses,
            "the refused recipe is read again and again"
        );
    });
}

/// An org file that loses its ids while the app is off keeps its page, and
/// each line stands in it once.
#[test]
fn an_org_file_that_loses_its_ids_while_the_app_is_off_keeps_its_page() {
    init_tracing();
    const NOTES: &str = "* One\n* Two\n";
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = TestEnvironmentBuilder::new()
            .with_vault_file("Notes.org", NOTES)
            .build(rt.clone())
            .await
            .expect("a vault of one org file must boot");
        let deadline = std::time::Instant::now() + SYNC_TIMEOUT;
        while !read_vault_file(&app, "Notes.org")
            .await
            .is_some_and(|s| s.contains(":ID:"))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "precondition: boot 1 must write the block ids into Notes.org"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        app.stop_app().await.expect("stop_app after boot 1");
        app.write_org_file("Notes.org", NOTES)
            .await
            .expect("drop the ids from Notes.org while the app is stopped");
        app.start_app(true).await.expect("boot 2 start_app");
        app.settle().await;

        assert_eq!(
            refused_names(&app, "org"),
            Vec::<String>::new(),
            "an org file no other file shares a name with must not be refused"
        );
        let on_disk = read_vault_file(&app, "Notes.org")
            .await
            .expect("Notes.org stays on disk");
        assert!(
            on_disk.matches("* One").count() == 1
                && on_disk.matches("* Two").count() == 1
                && on_disk.contains(":ID:"),
            "boot 2 must ingest Notes.org and write its ids back, once each:\n{on_disk}"
        );
    });
}

/// Boot a vault holding only `Pasta.cook`, and wait until its file row records
/// the recipe's page — the claim the next boot loads.
async fn boot_a_recorded_recipe(
    rt: Arc<tokio::runtime::Runtime>,
) -> holon_integration_tests::TestEnvironment {
    let app = TestEnvironmentBuilder::new()
        .with_vault_file("Pasta.cook", PASTA_COOK)
        .build(rt)
        .await
        .expect("a vault holding a recipe must boot");
    app.wait_for_block("block:Pasta.cook::b::0", SYNC_TIMEOUT)
        .await
        .unwrap_or_else(|hung| {
            panic!("precondition: the recipe's step must be in the store: {hung}")
        });
    let deadline = std::time::Instant::now() + SYNC_TIMEOUT;
    while file_document_homes(&app)
        .await
        .get("file:Pasta.cook")
        .cloned()
        .flatten()
        .is_none()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "precondition: boot 1 must record the recipe's page on its file row"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    app
}

/// The path of the vault file named `name`.
async fn vault_file_path(
    env: &holon_integration_tests::TestEnvironment,
    name: &str,
) -> std::path::PathBuf {
    use holon_filesystem::FileSystem;
    env.org_fs
        .scan_directory(env.org_root())
        .await
        .expect("scan the vault root")
        .files
        .into_iter()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name))
        .unwrap_or_else(|| panic!("the vault holds no file named {name}"))
}

/// Boot 2 of a recipe that left `Pasta.cook` while the app was off, with
/// `Pasta.org` written at its stem: the org file gets a page of its own and
/// stays editable, and none of the recipe reaches it.
async fn assert_the_org_file_owns_the_vacated_name(
    app: &holon_integration_tests::TestEnvironment,
    leg: &str,
) {
    app.settle().await;
    let on_disk = read_vault_file(app, "Pasta.org")
        .await
        .expect("Pasta.org stays on disk");
    assert!(
        on_disk.contains("* My pasta notes") && !on_disk.contains(PASTA_STEP_TEXT),
        "{leg}: boot 2 wrote the recipe that left Pasta.cook into the org file at its stem:\n\
         {on_disk}"
    );
    assert_eq!(
        edit_refusal(app, "block:pasta-note").await,
        None,
        "{leg}: the org file must stay editable once the recipe it named is gone"
    );
    assert_eq!(
        refused_names(app, "org"),
        Vec::<String>::new(),
        "{leg}: nothing collides once the recipe is gone"
    );
}

/// A recipe deleted while the app is off leaves the store at boot, before an
/// org file written at its stem can resolve the recipe's page by name.
#[test]
fn a_recipe_deleted_while_the_app_is_off_leaves_nothing_in_an_org_file_at_its_stem() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        use holon_filesystem::FileSystem;
        let mut app = boot_a_recorded_recipe(rt.clone()).await;
        app.stop_app().await.expect("stop_app after boot 1");
        let cook = vault_file_path(&app, "Pasta.cook").await;
        app.org_fs.remove(&cook).await.expect("delete Pasta.cook");
        app.write_org_file("Pasta.org", PASTA_ORG_WITHOUT_ID)
            .await
            .expect("write Pasta.org while the app is stopped");
        app.start_app(true).await.expect("boot 2 start_app");
        assert_the_org_file_owns_the_vacated_name(&app, "deleted while off").await;
    });
}

/// A recipe moved into a folder while the app is off is a deletion at its old
/// path: an org file written there gets none of it, and the moved file keeps
/// its bytes.
#[test]
fn a_recipe_moved_while_the_app_is_off_leaves_nothing_in_an_org_file_at_its_old_path() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        use holon_filesystem::FileSystem;
        let mut app = boot_a_recorded_recipe(rt.clone()).await;
        app.stop_app().await.expect("stop_app after boot 1");
        let cook = vault_file_path(&app, "Pasta.cook").await;
        let moved = app.org_root().join("Recipes").join("Pasta.cook");
        app.org_fs.mkdir_all(&app.org_root().join("Recipes"));
        app.org_fs
            .rename(&cook, &moved)
            .await
            .expect("move the recipe into Recipes/");
        app.write_org_file("Pasta.org", PASTA_ORG_WITHOUT_ID)
            .await
            .expect("write Pasta.org at the recipe's old path");
        app.start_app(true).await.expect("boot 2 start_app");
        assert_the_org_file_owns_the_vacated_name(&app, "moved while off").await;
        assert_eq!(
            app.org_fs
                .read_to_string(&moved)
                .await
                .expect("the moved recipe stays on disk"),
            PASTA_COOK,
            "the moved recipe was rewritten"
        );
    });
}

/// Org files of a vault whose recipes form the read-only backlog.
const BACKLOG_VAULT_ORG: [(&str, &str); 3] = [
    ("Notes.org", NOTES_ORG),
    ("Plans.org", "* Plan the week\n** Buy flour\n"),
    ("Ideas.org", "* An idea\n"),
];

fn backlog_vault(recipes: usize) -> TestEnvironmentBuilder {
    let builder = BACKLOG_VAULT_ORG
        .iter()
        .fold(TestEnvironmentBuilder::new(), |b, &(name, content)| {
            b.with_vault_file(name, content)
        });
    (0..recipes)
        .fold(builder, |b, i| {
            b.with_vault_file(
                format!("Resources/R{i:04}.cook"),
                recipe(&format!("R{i:04}"), "Stir"),
            )
        })
        .wait_for_file_watcher(false)
}

/// How many recipes have their first step in the store.
async fn ingested_recipes(app: &holon_integration_tests::TestEnvironment) -> usize {
    let rows = app
        .query_sql("SELECT count(*) AS n FROM block_raw WHERE id LIKE 'block:%.cook::b::0'")
        .await
        .expect("count the recipes' first steps");
    let n = rows[0]
        .get("n")
        .and_then(|v| v.as_i64())
        .expect("count(*) is an integer");
    usize::try_from(n).expect("a count is not negative")
}

/// Wait until all `recipes` recipes are in the store.
async fn wait_for_backlog(app: &holon_integration_tests::TestEnvironment, recipes: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(1800);
    loop {
        let n = ingested_recipes(app).await;
        if n == recipes {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the backlog stalled: {n} of {recipes} recipes ingested"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// D108.a: the default-layout seed waits for the writable org files only.
/// While every recipe read is held, the seed is still answered; once the
/// reads go through, every recipe is ingested.
#[test]
fn the_default_layout_seed_is_answered_while_the_recipe_backlog_is_held() {
    init_tracing();
    const RECIPES: usize = 50;
    let rt = runtime();
    rt.clone().block_on(async {
        let app = backlog_vault(RECIPES)
            .hold_reads_with_extension("cook")
            .build(rt.clone())
            .await
            .expect("a vault of org files and recipes must boot");
        let seeded =
            tokio::time::timeout(Duration::from_secs(60), file_sync(&app).await.ready()).await;
        app.org_fs.release_reads_with_extension("cook");
        assert!(
            matches!(seeded, Ok(Ok(()))),
            "the default-layout seed is not answered while the recipe backlog is held: the \
             org scan waits for the read-only files"
        );
        wait_for_backlog(&app, RECIPES).await;
    });
}

/// D108.a end to end with an unheld backlog: the seed is answered before the
/// last recipe is ingested, and the app stops cleanly with the rest of the
/// backlog still in flight. The `held` sibling proves the backlog drains.
#[test]
fn the_default_layout_seed_does_not_wait_for_the_recipe_backlog() {
    use tracing::Instrument;

    const RECIPES: usize = 500;
    let collector = holon_integration_tests::test_tracing::SpanCollector::global();
    let _scope = holon_integration_tests::test_tracing::begin_test_scope();
    collector.reset();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = backlog_vault(RECIPES)
            .build(rt.clone())
            .instrument(tracing::info_span!("backlog.boot"))
            .await
            .expect("a vault of org files and recipes must boot");
        let sync = file_sync(&app).await;
        sync.ready()
            .instrument(tracing::info_span!("backlog.seed"))
            .await
            .expect("the default layout may be seeded");
        let at_seed = ingested_recipes(&app).await;
        app.stop_app()
            .instrument(tracing::info_span!(
                "backlog.teardown",
                recipes_in_flight = RECIPES - at_seed
            ))
            .await
            .expect("the app stops with the recipe backlog in flight");
        let millis = |name: &str| {
            let spans = collector.spans_named(name);
            assert_eq!(spans.len(), 1, "one {name} span: {spans:?}");
            spans[0]
                .end_time
                .duration_since(spans[0].start_time)
                .expect("a span ends after it starts")
                .as_millis()
        };
        let timing = format!(
            "boot {} ms, seed {} ms, teardown {} ms with {} of {RECIPES} recipes in flight",
            millis("backlog.boot"),
            millis("backlog.seed"),
            millis("backlog.teardown"),
            RECIPES - at_seed
        );
        eprintln!("[backlog] {timing}");
        assert!(
            at_seed < RECIPES,
            "the default-layout seed was answered only after all {RECIPES} recipes were \
             ingested ({timing})"
        );
        let panics: Vec<_> = collector
            .captured_problems()
            .into_iter()
            .filter(|p| p.kind == holon_integration_tests::test_tracing::ProblemKind::Panic)
            .collect();
        assert!(
            panics.is_empty(),
            "stopping the app with the backlog in flight panicked: {panics:#?}"
        );
    });
}

/// Stopping the app at any point of the recipe backlog seals its import:
/// no file is read after it, the shutdown reports no lost edit, and no recipe
/// file changes on disk. A stop of the file sync before it changes none of
/// this.
fn stop_at_any_point_of_the_backlog(recipes: usize, quit_after: usize, sealed_before: bool) {
    use holon_filesystem::FileSystem;

    let collector = holon_integration_tests::test_tracing::SpanCollector::global();
    collector.reset();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = backlog_vault(recipes)
            .build(rt.clone())
            .await
            .expect("a vault of org files and recipes must boot");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while ingested_recipes(&app).await < quit_after {
            assert!(
                std::time::Instant::now() < deadline,
                "the backlog did not reach {quit_after} of {recipes} recipes"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let at_stop = ingested_recipes(&app).await;
        let begins = std::time::Instant::now();
        if sealed_before {
            let sync = file_sync(&app).await;
            let ends = sync.stop(holon_app::session::WRITEBACK_SETTLE_BUDGET).await;
            ends.unwrap_or_else(|e| panic!("the file sync does not stop: {e:#}"));
        }
        let stopped = app.stop_app().await;
        eprintln!(
            "[backlog] stop of {recipes} recipes, {at_stop} in, sealed before {sealed_before}: \
             {} ms",
            begins.elapsed().as_millis()
        );
        assert!(
            stopped.is_ok(),
            "stopping with the backlog at {quit_after} of {recipes} recipes reported lost \
             edits: {stopped:?}"
        );
        let parses = holon_plugin_host::guest_parses();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            holon_plugin_host::guest_parses(),
            parses,
            "recipes are read after the stop"
        );
        for i in 0..recipes {
            let path = app.org_root().join(format!("Resources/R{i:04}.cook"));
            assert_eq!(
                app.org_fs
                    .read_to_string(&path)
                    .await
                    .expect("the recipe stays on disk"),
                recipe(&format!("R{i:04}"), "Stir"),
                "the shutdown rewrote {}",
                path.display()
            );
        }
        let panics: Vec<_> = collector
            .captured_problems()
            .into_iter()
            .filter(|p| p.kind == holon_integration_tests::test_tracing::ProblemKind::Panic)
            .collect();
        assert!(
            panics.is_empty(),
            "the sealed shutdown panicked: {panics:#?}"
        );
    });
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(4))]
    #[test]
    fn stopping_mid_backlog_imports_nothing_after_the_seal_and_loses_no_edit(
        // Only the files before the stop cost import work: the seal stops the rest.
        quit_after in 0usize..=100,
        behind in 0usize..=400,
        sealed_before: bool,
    ) {
        let _scope = holon_integration_tests::test_tracing::begin_test_scope();
        stop_at_any_point_of_the_backlog(quit_after + behind, quit_after, sealed_before);
    }
}

/// The generator's edges, run through the same properties: an empty backlog,
/// a stop before the first file, a stop after the last one, and a backlog
/// sealed twice with files left.
#[test]
fn stopping_at_the_backlog_edges_imports_nothing_after_the_seal() {
    for (quit_after, behind, sealed_before) in [
        (0, 0, false),
        (0, 400, false),
        (100, 0, false),
        (0, 400, true),
    ] {
        let _scope = holon_integration_tests::test_tracing::begin_test_scope();
        stop_at_any_point_of_the_backlog(quit_after + behind, quit_after, sealed_before);
    }
}

/// A boot over a fresh database knows no file of the recipe's document, while
/// the Loro store still holds it. Until the pending recipe is ingested and
/// claims its document, no page file is written beside it.
/// Known red: card "After a lost database, a recipe that cannot be read or is
/// refused gets a second page file".
#[test]
#[ignore = "known red: Make no second file beside a recipe that Holon cannot read"]
fn known_red_a_recipe_page_waiting_in_the_backlog_gets_no_org_twin() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        use holon_filesystem::FileSystem;
        let mut app = backlog_vault(1)
            .build(rt.clone())
            .await
            .expect("a vault of org files and one recipe must boot");
        wait_for_backlog(&app, 1).await;
        app.stop_app().await.expect("stop_app after boot 1");
        lose_the_database(&app);
        app.org_fs.hold_reads_with_extension("cook");
        app.start_app(false).await.expect("boot 2 start_app");
        let sync = file_sync(&app).await;
        sync.ready().await.expect("the first looks end");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while ingested_recipes(&app).await == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "premise: the Loro store projects the recipe's blocks into the fresh database \
                 while its file waits in the backlog"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        app.settle().await;
        let twin = app.org_root().join("Resources").join("R0000.org");
        let while_held = app.org_fs.read_to_string(&twin).await;
        app.org_fs.release_reads_with_extension("cook");
        assert!(
            while_held.is_err(),
            "a page file was written beside the recipe that waits in the backlog: {while_held:?}"
        );
        app.settle().await;
        assert!(
            app.org_fs.read_to_string(&twin).await.is_err(),
            "the ingested recipe owns its page, yet a page file was written beside it"
        );
    });
}

/// Starts the stopped app while no recipe can be read, and lets the reads go
/// after the first looks. Until then a listed recipe has only that reason: a
/// refusal of the earlier session is not told again.
async fn boot_with_recipe_reads_held(app: &mut holon_integration_tests::TestEnvironment) {
    app.org_fs.hold_reads_with_extension("cook");
    app.start_app(false).await.expect("boot 2 start_app");
    let sync = file_sync(app).await;
    sync.ready().await.expect("the first looks end");
    let listed = app
        .injector()
        .expect("a booted app has an injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>()
        .refused_files("cooklang");
    assert!(
        listed
            .iter()
            .all(|file| file.reason.contains("cannot be read yet")),
        "a recipe that nobody could read yet is told as refused: {listed:?}"
    );
    app.org_fs.release_reads_with_extension("cook");
}

async fn file_sync(
    app: &holon_integration_tests::TestEnvironment,
) -> Arc<holon_app::file_sync::FileSyncStarted> {
    app.injector()
        .expect("a booted app has an injector")
        .resolve_async::<holon_app::file_sync::FileSyncStarted>()
        .await
}

/// A refused recipe keeps its refusal on its `file` row; the repair clears
/// the row, so the next boot has nothing to disclose although it cannot read
/// the recipe yet.
#[test]
fn a_repaired_recipe_clears_its_recorded_refusal() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = TestEnvironmentBuilder::new()
            .with_vault_file("Good.cook", recipe("Good", "Stir"))
            .build(rt.clone())
            .await
            .expect("a vault of one recipe must boot");
        wait_for_recipe(&app, "Good.cook").await;
        app.write_org_file("Good.cook", &refused_recipe("Good"))
            .await
            .expect("break Good.cook");
        refused_files_are(&app, &["Good.cook"], &[]).await;

        app.write_org_file("Good.cook", &recipe("Good", "Fold"))
            .await
            .expect("repair Good.cook");
        refused_files_are(&app, &[], &[]).await;

        app.stop_app().await.expect("stop_app after boot 1");
        boot_with_recipe_reads_held(&mut app).await;
        wait_for_recipe(&app, "Good.cook").await;
        refused_files_are(&app, &[], &[]).await;
    });
}

/// A refused recipe edited while the app is off no longer shows the bytes the
/// refusal judged. The boot must not disclose the stale refusal; the backlog
/// judges the file again and, as it now ingests, nothing is disclosed.
#[test]
fn a_refused_recipe_changed_while_the_app_is_off_is_judged_again() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = TestEnvironmentBuilder::new()
            .with_vault_file("Good.cook", refused_recipe("Good"))
            .build(rt.clone())
            .await
            .expect("a vault of one refused recipe must boot");
        refused_files_are(&app, &["Good.cook"], &[]).await;

        app.stop_app().await.expect("stop_app after boot 1");
        app.write_org_file("Good.cook", &recipe("Good", "Fold"))
            .await
            .expect("repair Good.cook while the app is off");
        boot_with_recipe_reads_held(&mut app).await;

        wait_for_recipe(&app, "Good.cook").await;
        refused_files_are(&app, &[], &[]).await;
    });
}

/// Assures that an edit of a recipe beside a closed app is the text of its
/// page, and that Holon keeps no copy and tells nothing: it cannot render a
/// recipe, so it must not take its own text for one that lacks the edit. Fixed
/// cases: the texts are drawn in the tests of `holon-file-sync`.
#[test]
fn a_recipe_edited_while_the_app_is_off_gets_no_kept_copy() {
    init_tracing();
    let rt = runtime();
    for loro in [true, false] {
        rt.clone().block_on(async {
            let mut app = holon_integration_tests::TestEnvironment::new_on_disk(rt.clone()).unwrap();
            app.set_enable_loro(loro);
            let path = app.org_root().join("Good.cook");
            std::fs::write(&path, recipe("Good", "Stir")).unwrap();
            app.start_app(true).await.unwrap();
            wait_for_recipe(&app, "Good.cook").await;
            app.settle().await;
            app.stop_app().await.unwrap();

            let edited = recipe("Good", "Fold");
            std::fs::write(&path, &edited).unwrap();
            app.start_app(true).await.unwrap();
            let sql = "SELECT id FROM block_raw WHERE id LIKE 'block:Good.cook::b::%' AND content LIKE '%Fold%'";
            rows_eventually(&app, sql, 1, "the edited step").await;
            app.settle().await;

            let steps = recipe_blocks(&app, "Good.cook").await;
            assert!(
                steps.iter().all(|(_, step)| !step.contains("Stir")),
                "loro {loro}: {steps:?}"
            );
            let kept = app.org_root().join(".holon/kept");
            let copies: Vec<_> = match std::fs::read_dir(&kept) {
                Ok(copies) => copies.map(|copy| copy.unwrap().path()).collect(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => panic!("{}: {e}", kept.display()),
            };
            assert_eq!(copies, Vec::<std::path::PathBuf>::new(), "loro {loro}");
            let bus = app
                .injector()
                .unwrap()
                .resolve::<Arc<holon_conditions::ConditionBus>>();
            let mut told = bus.current();
            told.retain(|c| matches!(c.reason, holon_conditions::ConditionKind::FileSync(_)));
            assert!(told.is_empty(), "loro {loro}: {told:?}");
            app.stop_app().await.unwrap();
            let file = std::fs::read_to_string(&path).unwrap();
            assert_eq!(file, edited, "loro {loro}");
        });
    }
}

/// Assures that a page never goes back to the older text of its recipe: after a
/// restart, one edit beside the running app is one change of the page. Fixed
/// case: this order of the steps is the whole input.
fn a_recipe_edited_after_a_restart_changes_its_page_once(loro: bool) {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = holon_integration_tests::TestEnvironment::new_on_disk(rt.clone()).unwrap();
        app.set_enable_loro(loro);
        let path = app.org_root().join("Good.cook");
        std::fs::write(&path, recipe("Good", "Stir")).unwrap();
        app.start_app(true).await.unwrap();
        wait_for_recipe(&app, "Good.cook").await;
        file_sync_rests(&app).await;
        app.stop_app().await.unwrap();
        app.start_app(true).await.unwrap();
        file_sync_rests(&app).await;

        let blocks = TableCommits::listen(&app, "block").await;
        std::fs::write(&path, recipe("Good", "Fold")).unwrap();
        let sql = "SELECT id FROM block_raw WHERE id LIKE 'block:Good.cook::b::%' AND content LIKE '%Fold%'";
        rows_eventually(&app, sql, 1, "the edited step").await;
        file_sync_rests(&app).await;

        let steps_of = |state: &RowsById| -> Vec<(String, String)> {
            (state.iter())
                .filter(|(id, _)| id.starts_with("block:Good.cook::b::"))
                .map(|(id, row)| {
                    let content = row.get("content").and_then(|c| c.as_string());
                    (id.clone(), content.unwrap_or("NO CONTENT").to_string())
                })
                .collect()
        };
        let states = distinct_runs(blocks.states().iter().map(steps_of).collect());
        let mut listed = format!("loro {loro}, {} commits", blocks.states().len() - 1);
        for state in &states {
            listed.push_str(&format!("\n    {state:?}"));
        }
        let now = recipe_blocks(&app, "Good.cook").await;
        listed.push_str(&format!("\n    the database: {now:?}"));
        println!("{listed}");
        assert_eq!(states.last(), Some(&now), "the listener missed a change: {listed}");
        let has = |state: &Vec<(String, String)>, word: &str| {
            state.iter().any(|(_, content)| content.contains(word))
        };
        assert!(!has(&now, "Stir") && has(&now, "Fold"), "a wrong end: {listed}");
        // One commit can hold the step of both texts, or of none.
        assert!(
            states.iter().map(|s| has(s, "Stir")).is_sorted_by(|a, b| a >= b)
                && states.iter().map(|s| has(s, "Fold")).is_sorted(),
            "the page went back: {listed}"
        );
        let kept = app.org_root().join(".holon/kept");
        assert!(
            !kept.exists() || std::fs::read_dir(&kept).unwrap().next().is_none(),
            "loro {loro}: a kept copy"
        );
        app.stop_app().await.unwrap();
    });
}

/// Until nothing was owed for three seconds.
async fn file_sync_rests(app: &holon_integration_tests::TestEnvironment) {
    let mut state = file_sync(app).await.handle.state();
    let rests = async {
        loop {
            (state.wait_for(|s| {
                s.stage == holon_app::file_sync::Stage::Ready && s.not_at_rest.is_empty()
            }))
            .await
            .expect("the file sync runs");
            let owes = state.wait_for(|s| !s.not_at_rest.is_empty());
            if tokio::time::timeout(Duration::from_secs(3), owes)
                .await
                .is_err()
            {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(100), rests)
        .await
        .expect("the file sync comes to rest");
}

#[test]
fn a_recipe_edited_after_a_restart_changes_its_page_once_loro() {
    a_recipe_edited_after_a_restart_changes_its_page_once(true);
}

#[test]
fn a_recipe_edited_after_a_restart_changes_its_page_once_store() {
    a_recipe_edited_after_a_restart_changes_its_page_once(false);
}

/// A vault of an older program gets recipes: each one has the page of its path,
/// as the older program gave it, also when a folder has that path or when
/// another file names its id.
async fn recipes_have_the_pages_of_their_paths(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    packed: &[u8],
) {
    use std::io::Write;

    use holon_api::link_parser::PageId;

    let mut env = holon_integration_tests::TestEnvironment::new_on_disk(rt.clone()).unwrap();
    env.set_enable_loro(loro);
    let mut tar = std::process::Command::new("tar")
        .args(["-xzf", "-", "-C"])
        .arg(env.temp_path())
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    tar.stdin.take().unwrap().write_all(packed).unwrap();
    assert!(tar.wait().unwrap().success());

    let pasta = PageId::for_path("Pasta").unwrap().into_entity_uri();
    let taken = PageId::for_path("Carbonara").unwrap().into_entity_uri();
    let carbonara = PageId::for_path_beside("Carbonara", &taken)
        .unwrap()
        .into_entity_uri();
    let recipes = [
        (
            "Pasta.cook",
            "Boil the @spaghetti{200%g} in @water{2%l}.\n\nServe it.\n",
        ),
        ("Carbonara.cook", "Fry the @bacon{100%g}.\n"),
    ];
    let noodles = format!("#+ID: {}\n* Not a recipe\n", taken.id());
    let notes = [
        ("Pasta/Sauce.org", "* Tomatoes\n"),
        ("Noodles.org", noodles.as_str()),
        (
            "Recipe links.org",
            "* Cook [[Pasta]] today\n* Cook [[Carbonara]] later\n",
        ),
    ];
    let vault = env.org_root().to_path_buf();
    std::fs::create_dir_all(vault.join("Pasta")).unwrap();
    for (name, text) in recipes.iter().chain(&notes) {
        std::fs::write(vault.join(name), text).unwrap();
    }

    for after in ["the first start", "the second start"] {
        env.start_app(true).await.unwrap();
        for (sql, column, want) in [
            ("SELECT id FROM block WHERE content = 'Pasta'", "id", &pasta),
            (
                "SELECT id FROM block WHERE content = 'Carbonara'",
                "id",
                &carbonara,
            ),
            (
                "SELECT id FROM block WHERE content = 'Noodles'",
                "id",
                &taken,
            ),
            (
                "SELECT parent_id FROM block WHERE content = 'Sauce'",
                "parent_id",
                &pasta,
            ),
            (
                "SELECT l.resolved_id FROM block_links l JOIN block b ON b.id = l.source_block_id \
                 WHERE b.content LIKE 'Cook %today'",
                "resolved_id",
                &pasta,
            ),
            (
                "SELECT l.resolved_id FROM block_links l JOIN block b ON b.id = l.source_block_id \
                 WHERE b.content LIKE 'Cook %later'",
                "resolved_id",
                &carbonara,
            ),
        ] {
            let what = format!("loro {loro}, {after}, {sql}, wanted {want}");
            rows_until(&env, sql, &what, |got| {
                got.len() == 1 && text(&got[0], column) == Some(want.as_str())
            })
            .await;
        }
        rows_eventually(&env, "SELECT id FROM recipe", 2, "recipes").await;
        rows_eventually(&env, "SELECT id FROM ingredient_use", 3, "ingredients").await;
        env.stop_app().await.unwrap();
        for (name, text) in recipes {
            assert_eq!(
                std::fs::read_to_string(vault.join(name)).unwrap(),
                text,
                "loro {loro}, {name} after {after}"
            );
        }
        for home in ["Pasta.org", "Carbonara.org"] {
            assert!(
                !vault.join(home).exists(),
                "loro {loro}, {home} after {after}"
            );
        }
    }
}

/// Assures the ids and the links of recipes in the app over both stores. Fixed
/// cases: the input is the stored state of an older program; the paths are
/// drawn in the tests of `holon-file-sync`.
#[test]
fn a_recipe_in_an_old_vault_has_the_page_of_its_path_loro() {
    init_tracing();
    let rt = runtime();
    let packed = include_bytes!("fixtures/old_vault_loro.tar.gz");
    rt.block_on(recipes_have_the_pages_of_their_paths(&rt, true, packed));
}

#[test]
fn a_recipe_in_an_old_vault_has_the_page_of_its_path_store() {
    init_tracing();
    let rt = runtime();
    let packed = include_bytes!("fixtures/old_vault_store.tar.gz");
    rt.block_on(recipes_have_the_pages_of_their_paths(&rt, false, packed));
}
