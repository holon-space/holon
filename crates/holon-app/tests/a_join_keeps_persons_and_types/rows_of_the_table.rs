//! Rows of an own type that only the table has, from before the document held
//! typed rows, or with a value that only the table has: a join shows them, or
//! keeps them in a table that a notice names.
//! The type takes rows after it, and a second join leaves the kept table alone.
//!
//! @pbt kind harness
//! @pbt covers rows-of-the-table-outlive-a-join — for each drawn set of own
//! types, no row that only the table has is gone after the join

use proptest::prelude::*;

use super::*;

/// One type that both devices declare.
#[derive(Debug, Clone)]
struct OwnType {
    /// Each owner declares one more field than the one before.
    differs: bool,
    /// Rows of this device in its document and its table.
    in_document: usize,
    /// Rows of this device in its table only, before each join.
    in_table: usize,
    /// One more row in the table only, with the id of the owner's row.
    owners_id: bool,
    /// The table has another title than the document for one row that both
    /// have.
    other_value: bool,
    /// The database holds the table that an earlier join would have left.
    left_before: bool,
}

#[derive(Debug, Clone)]
struct Case {
    types: Vec<OwnType>,
    /// The process of the start that joins dies as soon as the new table of one
    /// type has its rows. Its notice dies with it.
    dies: bool,
}

const LEFT_BEFORE: &str = "a row from before";
const OTHER_VALUE: &str = "only in the table";

fn own_type() -> impl Strategy<Value = OwnType> {
    let rows = || prop_oneof![1 => Just(0usize), 2 => 1..4usize];
    let flag = proptest::bool::ANY;
    (
        proptest::bool::weighted(0.75),
        rows(),
        rows(),
        flag,
        flag,
        flag,
    )
        .prop_map(
            |(differs, in_document, in_table, owners_id, other_value, left_before)| OwnType {
                differs,
                in_document,
                in_table,
                // A type that stays takes the owner's row of one id.
                owners_id: owners_id && differs,
                // The start that joins writes the document's rows of such a
                // type.
                other_value: other_value && differs,
                left_before,
            },
        )
}

fn case() -> impl Strategy<Value = Case> {
    let dies = proptest::bool::weighted(if CAN_DIE { 0.25 } else { 0.0 });
    (proptest::collection::vec(own_type(), 1..6), dies)
        .prop_map(|(types, dies)| Case { types, dies })
}

const CAN_DIE: bool = cfg!(all(unix, feature = "crash-injection"));
/// The folder of [`a_start_that_dies`].
const DYING_DIR: &str = "HOLON_TEST_DYING_START_DIR";

/// Not a check of its own: the start that dies, in its own process.
#[cfg(all(unix, feature = "crash-injection"))]
#[test]
fn a_start_that_dies() {
    let Ok(dir) = std::env::var(DYING_DIR) else {
        return;
    };
    holon_filesystem::crash_injection::arm("typed_rows_written");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(boot(Path::new(&dir)));
}

fn die_in_a_start(dir: &Path) {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_join_keeps_persons_and_types::rows_of_the_table::a_start_that_dies",
            "--nocapture",
        ])
        .env(DYING_DIR, dir)
        .output()
        .expect("a process");
    assert_eq!(
        out.status.code(),
        None,
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn id(name: &str, row: &str) -> String {
    format!("{}:{row}", name.replace('_', "-"))
}

impl OwnType {
    fn only_in_table(&self, name: &str, join: usize) -> BTreeMap<String, String> {
        let mut rows: BTreeMap<_, _> = (0..self.in_table)
            .map(|n| {
                (
                    id(name, &format!("t{join}{n}")),
                    format!("table {join} {n}"),
                )
            })
            .collect();
        if self.owners_id {
            rows.insert(id(name, &format!("owner{join}")), "table owner".to_string());
        }
        rows
    }

    fn in_document(&self, name: &str) -> BTreeMap<String, String> {
        (0..self.in_document)
            .map(|n| (id(name, &format!("d{n}")), format!("document {n}")))
            .collect()
    }
}

/// What this device must show and keep of one type.
struct Expected<'a> {
    name: String,
    of: &'a OwnType,
    shown: BTreeMap<String, String>,
    /// The rows of its table when the last join began.
    at_join: BTreeMap<String, String>,
    /// The rows of each table that a join set aside, as first read.
    kept: BTreeMap<String, BTreeMap<String, String>>,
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

    async fn table_comes_to_show(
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

    async fn indexes(&self, table: &str) -> usize {
        let sql = format!(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL \
             AND tbl_name = '{table}'"
        );
        let rows = (self.engine.db_handle())
            .query(&sql, Default::default())
            .await;
        rows.expect("the indexes").len()
    }

    fn notices_of(&self, name: &str) -> Vec<String> {
        (self.bus.current().iter())
            .filter(|c| c.subject == name)
            .map(|c| format!("{:?}", c.reason.detail(&c.subject)))
            .collect()
    }
}

/// The fields that the owner of each join declares for a type that differs.
const OWNERS_FIELDS: [&[&str]; 2] = [&["title", "colour"], &["title", "colour", "weight"]];
const STARTS: [&str; 3] = ["the start that joins", "one more start", "a third start"];

/// Every difference between what this device held and what it has after each of
/// two joins.
async fn differences(case: &Case) -> Vec<String> {
    let own_dir = tempfile::tempdir().unwrap();
    let mut joiner = boot(own_dir.path()).await;
    let mut expected: Vec<Expected> = (case.types.iter().enumerate())
        .map(|(n, of)| {
            let name = format!("gen_t{n}");
            let shown = of.in_document(&name);
            Expected {
                name,
                of,
                shown,
                at_join: BTreeMap::new(),
                kept: BTreeMap::new(),
            }
        })
        .collect();
    for Expected {
        name, of, shown, ..
    } in &mut expected
    {
        joiner.declare(name, &["title"]).await;
        for (id, title) in &*shown {
            joiner.row(name, id, title).await;
        }
        if of.left_before {
            let left = format!("{name}_raw__quarantined");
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

    let mut red = Vec::new();
    for (join, owners_fields) in OWNERS_FIELDS.into_iter().enumerate() {
        let owner_dir = tempfile::tempdir().unwrap();
        let owner = boot(owner_dir.path()).await;
        owner.page(&format!("owner-page-{join}")).await;
        for Expected {
            name,
            of,
            shown,
            at_join,
            ..
        } in &mut expected
        {
            let theirs: &[&str] = if of.differs {
                owners_fields
            } else {
                &["title"]
            };
            let owners_row = id(name, &format!("owner{join}"));
            owner.declare(name, theirs).await;
            owner.row(name, &owners_row, "owner").await;
            let raw = format!("{name}_raw");
            let reached = joiner.table_comes_to_show(&raw, shown).await;
            assert_eq!(reached, None, "before join {join}");
            for (id, title) in of.only_in_table(name, join) {
                joiner
                    .sql(&format!(
                        "INSERT INTO {raw} (id, title) VALUES ('{id}', '{title}')"
                    ))
                    .await;
            }
            *at_join = shown.clone();
            at_join.extend(of.only_in_table(name, join));
            for id in shown.keys().take(usize::from(of.other_value)) {
                joiner
                    .sql(&format!(
                        "UPDATE {raw} SET title = '{OTHER_VALUE}' WHERE id = '{id}'"
                    ))
                    .await;
                at_join.insert(id.clone(), OTHER_VALUE.to_string());
            }
            if of.differs {
                shown.clear();
            } else {
                shown.extend(of.only_in_table(name, join));
            }
            shown.insert(owners_row, "owner".to_string());
        }
        if join > 0 {
            // Holon refuses to pair a device again while it holds this record.
            let record = joiner.store_dir().join(pairing_swap::RECORD_NAME);
            std::fs::remove_file(record).expect("the record of the join before");
        }
        copy_from(&joiner, &owner).await;
        let before = joiner.tables().await;
        for (n, start) in STARTS.into_iter().enumerate() {
            joiner.stop().await;
            let dies = case.dies && n == 0;
            if dies {
                die_in_a_start(own_dir.path());
            }
            joiner = boot(own_dir.path()).await;
            let at = format!("join {join}, {start}");
            let failed = joiner.session.boot_report().failed();
            if !failed.is_empty() {
                red.push(format!("{at}: failed steps {failed:?}"));
            }
            let tables = joiner.tables().await;
            for of_type in &mut expected {
                red.extend(
                    (of_type
                        .differences(&joiner, n == 0 && !dies, &before, &tables)
                        .await)
                        .into_iter()
                        .map(|difference| format!("{at}: {difference}")),
                );
                let Expected { name, shown, .. } = of_type;
                let new = id(name, &format!("new{join}{n}"));
                joiner.row(name, &new, "new").await;
                shown.insert(new, "new".to_string());
                let missing = joiner.table_comes_to_show(name, shown).await;
                red.extend(missing.map(|missing| format!("{at}, a new row: {missing}")));
            }
        }
        owner.stop().await;
    }
    joiner.stop().await;
    red
}

impl Expected<'_> {
    /// `tells`: this start tells of the rows. Its notice is dismissed here.
    async fn differences(
        &mut self,
        joiner: &Device,
        tells: bool,
        before: &[String],
        tables: &[String],
    ) -> Vec<String> {
        let (name, of) = (&self.name, self.of);
        let mut red = Vec::new();
        red.extend(joiner.table_comes_to_show(name, &self.shown).await);
        let raw = format!("{name}_raw");
        // The one field that is indexed is the title.
        let indexes = joiner.indexes(&raw).await;
        if indexes != 1 {
            red.push(format!("{raw} has {indexes} indexes, wanted 1"));
        }
        let sets_aside = of.differs && !self.at_join.is_empty();
        let new: Vec<&String> = (tables.iter())
            .filter(|table| table.starts_with(&raw) && !before.contains(table))
            .collect();
        let notices = joiner.notices_of(name);
        match new.as_slice() {
            [] if !sets_aside => {}
            [place] if sets_aside => {
                let held = joiner.titles(place).await;
                if held != self.at_join {
                    red.push(format!("{place} holds {held:?}, not {:?}", self.at_join));
                }
                self.kept.entry(place.to_string()).or_insert(held);
                if tells {
                    let count = format!("{} rows", self.at_join.len());
                    let told =
                        |n: &String| [name.as_str(), &count, place].iter().all(|t| n.contains(t));
                    if !matches!(notices.as_slice(), [only] if told(only)) {
                        red.push(format!("{count} in {place}, told: {notices:?}"));
                    }
                }
            }
            new => red.push(format!(
                "{:?} of {name} are in no table that is shown; new tables {new:?}",
                self.at_join
            )),
        }
        if !(tells && sets_aside) && !notices.is_empty() {
            red.push(format!("nothing to tell of {name}: {notices:?}"));
        }
        for condition in joiner.bus.current() {
            if condition.subject == *name {
                joiner.bus.clear(&condition.condition_key());
            }
        }
        for (place, rows) in &self.kept {
            let held = joiner.titles(place).await;
            if held != *rows {
                red.push(format!("{place} holds {held:?}, before {rows:?}"));
            }
        }
        if of.left_before {
            let left = joiner.titles(&format!("{raw}__quarantined")).await;
            if left != rows(&[&[(id(name, "left").as_str(), LEFT_BEFORE)]]) {
                red.push(format!("the table from before holds {left:?}"));
            }
        }
        red
    }
}

fn check_the_fixed_types(dies: bool) {
    let of = |differs, in_document, in_table, owners_id, left_before| OwnType {
        differs,
        in_document,
        in_table,
        owners_id,
        other_value: false,
        left_before,
    };
    let types = vec![
        of(true, 1, 2, false, false),
        of(true, 0, 0, true, true),
        of(true, 2, 0, false, false),
        of(false, 1, 2, false, false),
        OwnType {
            other_value: true,
            ..of(true, 1, 0, false, false)
        },
        of(true, 0, 0, false, false),
    ];
    let case = Case { types, dies };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let red = runtime.block_on(differences(&case));
    println!("1 fixed case");
    assert!(red.is_empty(), "{case:?}\n  {}", red.join("\n  "));
}

/// One case takes seconds, so each is a test of its own.
fn check_a_drawn_case() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let config = proptest::test_runner::Config {
        failure_persistence: None,
        max_shrink_iters: 8,
        ..proptest::test_runner::Config::with_cases(1)
    };
    let result = proptest::test_runner::TestRunner::new(config).run(&case(), |case| {
        println!("a drawn case: {case:?}");
        let red = runtime.block_on(differences(&case));
        prop_assert!(red.is_empty(), "{}", red.join("\n"));
        Ok(())
    });
    if let Err(red) = result {
        panic!("{red}");
    }
}

#[test]
fn a_join_loses_no_row_that_only_the_table_has_in_the_fixed_case() {
    check_the_fixed_types(false);
}

#[test]
fn a_join_loses_no_row_that_only_the_table_has_when_its_start_dies() {
    check_the_fixed_types(CAN_DIE);
}

#[test]
fn a_join_loses_no_row_that_only_the_table_has_part_1() {
    check_a_drawn_case();
}

#[test]
fn a_join_loses_no_row_that_only_the_table_has_part_2() {
    check_a_drawn_case();
}

#[test]
fn a_join_loses_no_row_that_only_the_table_has_part_3() {
    check_a_drawn_case();
}

#[test]
fn a_join_loses_no_row_that_only_the_table_has_part_4() {
    check_a_drawn_case();
}
