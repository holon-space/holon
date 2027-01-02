//! Which DBSP state tables a database holds that no live view of its own
//! circuit version owns. A view owns the tables
//! `{DBSP_TABLE_PREFIX}{version}_{key}` whose key is the view name, or the
//! view name followed by `__n<node>` or `__b<branch>` and a suffix. A view's
//! version is the one in its marker table
//! `{DBSP_METADATA_TABLE_PREFIX}{version}_{view}`.

use std::collections::HashMap;

use holon_api::Value;
use turso_core::schema::DBSP_METADATA_TABLE_PREFIX;
use turso_core::schema::DBSP_TABLE_PREFIX;

use crate::turso::DbHandle;

/// `{version}_{view}` split out of a table name that starts with `prefix`.
fn version_and_view<'a>(prefix: &str, table: &'a str) -> (u32, &'a str) {
    let (version, view) = table
        .strip_prefix(prefix)
        .and_then(|rest| rest.split_once('_'))
        .unwrap_or_else(|| {
            panic!("{table} is not a table name of the form {prefix}<version>_<view>")
        });
    let version = version.parse().unwrap_or_else(|e| {
        panic!("{table}: the circuit version {version:?} is not a number: {e}")
    });
    (version, view)
}

fn owns(view: &str, key: &str) -> bool {
    key.strip_prefix(view).is_some_and(|rest| {
        rest.is_empty()
            || ["__n", "__b"].iter().any(|tag| {
                rest.strip_prefix(tag)
                    .is_some_and(|id| id.starts_with(|c: char| c.is_ascii_digit()))
            })
    })
}

/// Whether `table`, a DBSP state table name, belongs to `view`.
pub(crate) fn is_state_of(table: &str, view: &str) -> bool {
    owns(view, version_and_view(DBSP_TABLE_PREFIX, table).1)
}

/// State tables whose view is not in `live_views`, or whose circuit version
/// is not the version of the live view that owns them. `live_views` holds
/// each live materialized view with its version; the engine keeps views of
/// different versions side by side.
pub fn left_behind(state_tables: &[String], live_views: &[(String, u32)]) -> Vec<String> {
    state_tables
        .iter()
        .filter(|table| {
            let (version, key) = version_and_view(DBSP_TABLE_PREFIX, table);
            !live_views
                .iter()
                .any(|(view, current)| owns(view, key) && *current == version)
        })
        .cloned()
        .collect()
}

/// [`left_behind`] over what `handle`'s database holds right now. One query,
/// because a view that is made between two looks left behind.
pub async fn left_behind_in(handle: &DbHandle) -> Vec<String> {
    let schema: Vec<(String, String)> = handle
        .query("SELECT type, name FROM sqlite_schema", HashMap::new())
        .await
        .unwrap_or_else(|e| panic!("read the schema: {e}"))
        .iter()
        .map(|row| match (row.get("type"), row.get("name")) {
            (Some(Value::String(kind)), Some(Value::String(name))) => (kind.clone(), name.clone()),
            other => panic!("a row of the schema is {other:?}"),
        })
        .collect();
    let named = |kind: &str, prefix: &str| -> Vec<String> {
        schema
            .iter()
            .filter(|(of, name)| of == kind && name.starts_with(prefix))
            .map(|(_, name)| name.clone())
            .collect()
    };
    let views = named("view", "");
    let live_views: Vec<(String, u32)> = named("table", DBSP_METADATA_TABLE_PREFIX)
        .iter()
        .map(|marker| version_and_view(DBSP_METADATA_TABLE_PREFIX, marker))
        .filter(|(_, view)| views.iter().any(|v| v == view))
        .map(|(version, view)| (view.to_string(), version))
        .collect();
    planted_faults::fault!(
        "holon-turso::left-behind-finds-nothing",
        left_behind(&named("table", DBSP_TABLE_PREFIX), &live_views),
        Vec::new()
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use proptest::prelude::*;

    use super::*;
    use crate::turso::TursoBackend;

    const VIEWS: [&str; 4] = ["block", "block_with_path", "blocks", "a"];
    const SUFFIXES: [&str; 5] = ["", "__n3", "__n12__a4", "__n7__r", "__b1"];

    /// Whether the view is live, its current version, and its state tables as
    /// (suffix index, version).
    type View = (bool, u32, Vec<(usize, u32)>);

    /// One [`View`] per view of [`VIEWS`].
    fn database() -> impl Strategy<Value = Vec<View>> {
        proptest::collection::vec(
            (
                any::<bool>(),
                0u32..4,
                proptest::collection::vec((0..SUFFIXES.len(), 0u32..4), 0..5),
            ),
            VIEWS.len(),
        )
    }

    fn left_behind_is_exactly_dropped_or_other_version(db: &[View]) -> Result<(), TestCaseError> {
        let mut tables = Vec::new();
        let mut expected = Vec::new();
        let mut live = Vec::new();
        for (view, (is_live, current, owned)) in VIEWS.iter().zip(db) {
            if *is_live {
                live.push((view.to_string(), *current));
            }
            for (suffix, version) in owned {
                let table = format!("{DBSP_TABLE_PREFIX}{version}_{view}{}", SUFFIXES[*suffix]);
                if !tables.contains(&table) {
                    if !*is_live || version != current {
                        expected.push(table.clone());
                    }
                    tables.push(table);
                }
            }
        }
        prop_assert_eq!(left_behind(&tables, &live), expected);
        Ok(())
    }

    /// A view without a state table, one that counts, and a recursive one.
    const QUERIES: [&str; 3] = [
        "SELECT id, parent FROM item WHERE parent IS NOT NULL",
        "SELECT parent, count(*) AS n FROM item GROUP BY parent",
        "WITH RECURSIVE down AS (SELECT id, parent FROM item WHERE parent IS NULL UNION ALL \
         SELECT i.id, i.parent FROM item i JOIN down d ON i.parent = d.id) \
         SELECT id, parent FROM down",
    ];

    /// What happened to a view that was made before the check.
    #[derive(Debug, Clone, Copy)]
    enum Fate {
        Lives,
        /// Dropped by the engine, which takes the state along.
        Dropped,
        /// Its row in the schema is gone, its state is not.
        Lost,
        /// It lives beside a state table of another circuit version.
        OtherVersion,
    }

    fn fate() -> impl Strategy<Value = Fate> {
        prop_oneof![
            Just(Fate::Lives),
            Just(Fate::Dropped),
            Just(Fate::Lost),
            Just(Fate::OtherVersion),
        ]
    }

    async fn make(handle: &DbHandle, name: &str, query: usize) {
        let sql = format!("CREATE MATERIALIZED VIEW {name} AS {}", QUERIES[query]);
        handle.execute_ddl(&sql).await.expect("make a view");
    }

    async fn state_tables(handle: &DbHandle) -> BTreeSet<String> {
        let sql = format!(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND \
             substr(name, 1, {}) = '{DBSP_TABLE_PREFIX}'",
            DBSP_TABLE_PREFIX.len()
        );
        let rows = handle.query(&sql, HashMap::new()).await.expect("tables");
        rows.iter()
            .map(|row| match row.get("name") {
                Some(Value::String(name)) => name.clone(),
                other => panic!("a table is named {other:?}"),
            })
            .collect()
    }

    /// The engine refuses such a statement outside of its own nested ones.
    fn edit_as_the_engine(db: &Arc<turso_core::Database>, sql: &str) {
        let conn = db.connect(turso_core::ConnectOpts::new()).expect("connect");
        conn.start_nested();
        conn.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        conn.end_nested();
    }

    /// Checks a database with the views `before`, each by its index in
    /// [`QUERIES`], and again at rest. Makes `during` while the first check
    /// runs, each view after that many other queries. Returns what it found.
    async fn finds_exactly_the_leftovers(
        before: &[(usize, Fate)],
        during: &[(usize, usize)],
    ) -> Result<BTreeSet<String>, TestCaseError> {
        let db = TursoBackend::open_database(":memory:").expect("a database");
        let (cdc, _) = tokio::sync::broadcast::channel(1024);
        let (_backend, handle) = TursoBackend::new(db.clone(), cdc).expect("the actor");
        handle
            .execute_ddl("CREATE TABLE item (id TEXT PRIMARY KEY, parent TEXT)")
            .await
            .expect("make the table");
        let mut left = BTreeSet::new();
        for (i, (query, fate)) in before.iter().enumerate() {
            let name = format!("before_{i}");
            let others = state_tables(&handle).await;
            make(&handle, &name, *query).await;
            match fate {
                Fate::Lives => {}
                Fate::Dropped => {
                    let drop = format!("DROP VIEW {name}");
                    handle.execute_ddl(&drop).await.expect("drop a view");
                }
                Fate::Lost => {
                    let all = state_tables(&handle).await;
                    left.extend(all.difference(&others).cloned());
                    edit_as_the_engine(
                        &db,
                        &format!(
                            "DELETE FROM sqlite_schema WHERE type = 'view' AND name = '{name}'"
                        ),
                    );
                }
                Fate::OtherVersion => {
                    let table = format!("{DBSP_TABLE_PREFIX}999_{name}");
                    edit_as_the_engine(&db, &format!("CREATE TABLE {table} (k INTEGER)"));
                    left.insert(table);
                }
            }
        }
        let (found, ()) = tokio::join!(left_behind_in(&handle), async {
            for (i, (query, others)) in during.iter().enumerate() {
                for _ in 0..*others {
                    let other = handle.query("SELECT id FROM item", HashMap::new());
                    other.await.expect("another query");
                }
                make(&handle, &format!("during_{i}"), *query).await;
            }
        });
        for (found, when) in [
            (found, "while views are made"),
            (left_behind_in(&handle).await, "at rest"),
        ] {
            prop_assert_eq!(
                found.into_iter().collect::<BTreeSet<_>>(),
                left.clone(),
                "the state that no live view owns, {}",
                when
            );
        }
        Ok(left)
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 32, failure_persistence: None, ..ProptestConfig::default() })]

        #[test]
        fn the_check_finds_each_leftover_and_no_view_that_is_made_meanwhile(
            before in proptest::collection::vec((0..QUERIES.len(), fate()), 0..4),
            during in proptest::collection::vec((0..QUERIES.len(), 0usize..4), 1..4),
        ) {
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            // The recursive view, made right after the first read.
            runtime.block_on(finds_exactly_the_leftovers(&[], &[(2, 0)]))?;
            for (query, fate) in [(1, Fate::Lost), (2, Fate::Lost), (0, Fate::OtherVersion)] {
                let left = runtime.block_on(finds_exactly_the_leftovers(&[(query, fate)], &[]))?;
                prop_assert!(!left.is_empty(), "query {} leaves state behind: {:?}", query, fate);
            }
            runtime.block_on(finds_exactly_the_leftovers(&before, &during))?;
        }
    }

    proptest! {
        #[test]
        fn exactly_the_tables_of_dropped_views_or_of_another_version_are_left_behind(
            db in database()
        ) {
            // A non-recursive view at version 2 beside a recursive one at version 3.
            left_behind_is_exactly_dropped_or_other_version(&[
                (true, 2, vec![(1, 2)]),
                (true, 3, vec![(3, 3), (3, 2)]),
                (false, 0, vec![]),
                (false, 0, vec![]),
            ])?;
            left_behind_is_exactly_dropped_or_other_version(&db)?;
        }
    }
}
