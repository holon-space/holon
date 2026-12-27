//! Rows of an own type that only the table has, from before the document held
//! typed rows: a join shows them, or keeps them in a table that a notice names.
//!
//! @pbt kind harness
//! @pbt covers rows-of-the-table-outlive-a-join — for each drawn set of own
//! types, no row that only the table has is gone after the join

use proptest::prelude::*;

use super::*;

/// One type that both devices declare.
#[derive(Debug, Clone)]
struct OwnType {
    /// The owner declares one more field.
    differs: bool,
    /// Rows of this device in its document and its table.
    in_document: usize,
    /// Rows of this device in its table only.
    in_table: usize,
    /// One more row in the table only, with the id of the owner's row.
    owners_id: bool,
    /// The database holds the table that an earlier join would have left.
    left_before: bool,
}

const LEFT_BEFORE: &str = "a row from before";

fn own_type() -> impl Strategy<Value = OwnType> {
    let rows = || prop_oneof![1 => Just(0usize), 2 => 1..4usize];
    let flag = proptest::bool::ANY;
    (proptest::bool::weighted(0.75), rows(), rows(), flag, flag).prop_map(
        |(differs, in_document, in_table, owners_id, left_before)| OwnType {
            differs,
            in_document,
            in_table,
            // A type that stays takes the owner's row of one id.
            owners_id: owners_id && differs,
            left_before,
        },
    )
}

fn id(name: &str, row: &str) -> String {
    format!("{}:{row}", name.replace('_', "-"))
}

impl OwnType {
    fn only_in_table(&self, name: &str) -> BTreeMap<String, String> {
        let mut rows: BTreeMap<_, _> = (0..self.in_table)
            .map(|n| (id(name, &format!("t{n}")), format!("table {n}")))
            .collect();
        if self.owners_id {
            rows.insert(id(name, "owner"), "table owner".to_string());
        }
        rows
    }

    fn in_document(&self, name: &str) -> BTreeMap<String, String> {
        (0..self.in_document)
            .map(|n| (id(name, &format!("d{n}")), format!("document {n}")))
            .collect()
    }
}

impl Device {
    async fn sql(&self, sql: &str) {
        let db = self.engine.db_handle();
        db.execute(sql, vec![])
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    }

    async fn titles(&self, table: &str) -> BTreeMap<String, String> {
        let sql = format!("SELECT id, title FROM \"{table}\"");
        let rows = (self.engine.db_handle())
            .query(&sql, Default::default())
            .await
            .unwrap_or_else(|e| panic!("reading {table}: {e:#}"));
        let text = |row: &StorageEntity, key: &str| row[key].as_string().expect("text").to_string();
        rows.iter()
            .map(|row| (text(row, "id"), text(row, "title")))
            .collect()
    }

    async fn tables(&self) -> Vec<String> {
        let sql = "SELECT name FROM sqlite_master WHERE type = 'table'";
        let rows = (self.engine.db_handle())
            .query(sql, Default::default())
            .await
            .expect("the tables");
        rows.iter()
            .map(|row| row["name"].as_string().expect("text").to_string())
            .collect()
    }

    async fn comes_to_show(
        &self,
        table: &str,
        wanted: &BTreeMap<String, String>,
    ) -> Option<String> {
        let mut shown = BTreeMap::new();
        for _ in 0..100 {
            shown = self.titles(table).await;
            if shown == *wanted {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Some(format!("{table} shows {shown:?}, wanted {wanted:?}"))
    }

    fn notices_of(&self, name: &str) -> Vec<String> {
        (self.bus.current().iter())
            .filter(|c| c.subject == name)
            .map(|c| format!("{:?}", c.reason.detail(&c.subject)))
            .collect()
    }
}

/// Every difference between what this device held and what it has after the
/// join.
async fn differences(types: &[OwnType]) -> Vec<String> {
    let (own_dir, owner_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let owner = boot(owner_dir.path()).await;
    let joiner = boot(own_dir.path()).await;
    let named: Vec<(String, &OwnType)> = (types.iter().enumerate())
        .map(|(n, of)| (format!("gen_t{n}"), of))
        .collect();
    owner.page("owner-page").await;
    for (name, of) in &named {
        let theirs: &[&str] = if of.differs {
            &["title", "colour"]
        } else {
            &["title"]
        };
        owner.declare(name, theirs).await;
        owner.row(name, &id(name, "owner"), "owner").await;
        joiner.declare(name, &["title"]).await;
        for (id, title) in of.in_document(name) {
            joiner.row(name, &id, &title).await;
        }
        let raw = format!("{name}_raw");
        let reached = joiner.comes_to_show(&raw, &of.in_document(name)).await;
        assert_eq!(reached, None, "before the join");
        for (id, title) in of.only_in_table(name) {
            joiner
                .sql(&format!(
                    "INSERT INTO {raw} (id, title) VALUES ('{id}', '{title}')"
                ))
                .await;
        }
        if of.left_before {
            let left = format!("{raw}__quarantined");
            joiner
                .sql(&format!("CREATE TABLE {left} (id TEXT, title TEXT)"))
                .await;
            joiner
                .sql(&format!(
                    "INSERT INTO {left} VALUES ('{}', '{LEFT_BEFORE}')",
                    id(name, "left")
                ))
                .await;
        }
    }
    copy_from(&joiner, &owner).await;
    let before = joiner.tables().await;
    joiner.stop().await;

    let mut red = Vec::new();
    for start in ["the start that joins", "one more start"] {
        let joiner = boot(own_dir.path()).await;
        let failed = joiner.session.boot_report().failed();
        if !failed.is_empty() {
            red.push(format!("{start}: failed steps {failed:?}"));
        }
        let tables = joiner.tables().await;
        for (name, of) in &named {
            let only_in_table = of.only_in_table(name);
            let mut wanted = rows(&[&[(id(name, "owner").as_str(), "owner")]]);
            if !of.differs {
                wanted.extend(of.in_document(name));
                wanted.extend(only_in_table.clone());
            }
            let shown = joiner.comes_to_show(name, &wanted).await;
            red.extend(shown.map(|shown| format!("{start}: {shown}")));

            let raw = format!("{name}_raw");
            let new: Vec<&String> = (tables.iter())
                .filter(|table| table.starts_with(&raw) && !before.contains(table))
                .collect();
            let notices = joiner.notices_of(name);
            let kept = of.differs && !only_in_table.is_empty();
            match new.as_slice() {
                [] if !kept => {}
                [place] if kept => {
                    let held = joiner.titles(place).await;
                    if !only_in_table
                        .iter()
                        .all(|(id, title)| held.get(id) == Some(title))
                    {
                        red.push(format!(
                            "{start}: {place} holds {held:?}, not {only_in_table:?}"
                        ));
                    }
                    let count = format!("{} row", only_in_table.len());
                    let told = (notices.iter())
                        .filter(|n| [name.as_str(), &count, place].iter().all(|t| n.contains(t)))
                        .count();
                    if told != usize::from(start == "the start that joins") {
                        red.push(format!("{start}: {count} in {place}, told: {notices:?}"));
                    }
                }
                new => red.push(format!(
                    "{start}: {only_in_table:?} of {name} are in no table that is shown; new \
                     tables {new:?}"
                )),
            }
            if !kept && !notices.is_empty() {
                red.push(format!("{start}: nothing to tell of {name}: {notices:?}"));
            }
            if of.left_before {
                let left = joiner.titles(&format!("{raw}__quarantined")).await;
                if left != rows(&[&[(id(name, "left").as_str(), LEFT_BEFORE)]]) {
                    red.push(format!("{start}: the table from before holds {left:?}"));
                }
            }
        }
        joiner.stop().await;
    }
    owner.stop().await;
    red
}

#[test]
fn a_join_loses_no_row_that_only_the_table_has() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let of = |differs, in_document, in_table, owners_id, left_before| OwnType {
        differs,
        in_document,
        in_table,
        owners_id,
        left_before,
    };
    let fixed = [vec![
        of(true, 1, 2, false, false),
        of(true, 0, 0, true, true),
        of(true, 2, 0, false, false),
        of(false, 1, 2, false, false),
    ]];
    let mut red = Vec::new();
    for case in &fixed {
        for difference in runtime.block_on(differences(case)) {
            red.push(format!("{case:?}\n  {difference}"));
        }
    }
    assert!(red.is_empty(), "{}", red.join("\n"));
    let config = proptest::test_runner::Config {
        failure_persistence: None,
        max_shrink_iters: 8,
        ..proptest::test_runner::Config::with_cases(4)
    };
    let types = proptest::collection::vec(own_type(), 1..6);
    let result = proptest::test_runner::TestRunner::new(config).run(&types, |types| {
        let red = runtime.block_on(differences(&types));
        prop_assert!(red.is_empty(), "{}", red.join("\n"));
        Ok(())
    });
    if let Err(red) = result {
        panic!("{red}");
    }
}
