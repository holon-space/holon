//! What a reader of the `block` view relies on: one row per line and none for
//! the sentinel, every `block_raw` column under its name, in its place, with
//! its declared type and its value, then one JSON list per edge field in the
//! order of its values. A list is text in a column without a declared type.
//!
//! The oracle reads the base tables only and sorts the lists itself.

use std::sync::Arc;

use holon_turso::schema_module::EdgeFieldDescriptor;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::BlockMatviewSchemaModule;
use holon_turso::schema_modules::BlockSchemaModule;
use holon_turso::schema_modules::CoreSchemaModule;
use proptest::prelude::*;
use turso_core::Connection;

use crate::block_with_path_upkeep_scaling::block_id;
use crate::block_with_path_upkeep_scaling::exec;
use crate::block_with_path_upkeep_scaling::open;
use crate::block_with_path_upkeep_scaling::runtime;

const EDGE_FIELDS: usize = 4;
const COLUMNS: usize = 17;
/// In no order; `json_group_array` has to quote the third.
const TARGETS: [&str; 5] = ["zebra", "apple", "man\"go", "Ärger", "block:b1"];
const TEXTS: [&str; 5] = ["", "x", "it''s", "{\"a\": 1}", "12"];

#[derive(Debug, Clone)]
struct Vault {
    /// Per line and column, which of the column's values it holds.
    lines: Vec<[usize; COLUMNS]>,
    /// (line, edge field, target), in the order of their writes.
    edges: Vec<(usize, usize, usize)>,
    /// The rows that are there before the views are made.
    lines_before: usize,
    edges_before: usize,
}

fn vaults() -> impl Strategy<Value = Vault> {
    prop::collection::vec(prop::array::uniform17(0usize..6), 1..8)
        .prop_flat_map(|lines| {
            let n = lines.len();
            let edges = prop::collection::vec((0..n, 0..EDGE_FIELDS, 0..TARGETS.len()), 0..24);
            (Just(lines), edges, 0..=n, 0usize..=24)
        })
        .prop_map(|(lines, mut edges, lines_before, edges_before)| {
            let mut seen = std::collections::HashSet::new();
            edges.retain(|edge| seen.insert(*edge));
            Vault {
                lines,
                edges,
                lines_before,
                edges_before,
            }
        })
}

fn every_field_with_three_targets() -> Vault {
    Vault {
        lines: vec![[0; COLUMNS], [5; COLUMNS]],
        edges: (0..EDGE_FIELDS)
            .flat_map(|field| [0, 1, 3].map(|target| (0, field, target)))
            .collect(),
        lines_before: 1,
        edges_before: 6,
    }
}

fn rows(conn: &Arc<Connection>, sql: &str) -> Vec<Vec<String>> {
    conn.prepare(sql)
        .and_then(|mut statement| statement.run_collect_rows())
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .into_iter()
        .map(|row| row.iter().map(|value| format!("{value:?}")).collect())
        .collect()
}

/// (name, declared type, NOT NULL) of each column.
fn columns(conn: &Arc<Connection>, relation: &str) -> Vec<(String, String, bool)> {
    conn.prepare(format!("PRAGMA table_info({relation})"))
        .and_then(|mut statement| statement.run_collect_rows())
        .unwrap_or_else(|e| panic!("columns of {relation}: {e}"))
        .into_iter()
        .map(|row| {
            (
                row[1].to_string(),
                row[2].to_string(),
                row[3].to_string() == "1",
            )
        })
        .collect()
}

fn insert_line(
    conn: &Arc<Connection>,
    raw: &[(String, String, bool)],
    line: usize,
    picks: &[usize],
) {
    let values: Vec<String> = raw
        .iter()
        .zip(picks)
        .map(
            |((name, declared, not_null), &pick)| match (name.as_str(), declared.as_str()) {
                ("id", _) => format!("'{}'", block_id(line)),
                ("parent_id", _) if line == 0 => "'sentinel:no_parent'".to_string(),
                ("parent_id", _) => format!("'{}'", block_id(pick % line)),
                ("collapsed" | "widget_only", _) => (pick % 2).to_string(),
                (_, "INTEGER") => (pick as i64 * 1_000_000_007).to_string(),
                (_, "TEXT") if pick == TEXTS.len() && !not_null => "NULL".to_string(),
                (_, "TEXT") => format!("'{}'", TEXTS[pick % TEXTS.len()]),
                (name, declared) => panic!("no values for column {name} of type {declared}"),
            },
        )
        .collect();
    exec(
        conn,
        &format!("INSERT INTO block_raw VALUES ({})", values.join(", ")),
    );
}

fn insert_edge(
    conn: &Arc<Connection>,
    fields: &[EdgeFieldDescriptor],
    &(line, field, target): &(usize, usize, usize),
) {
    let EdgeFieldDescriptor {
        join_table,
        source_col,
        target_col,
        ..
    } = &fields[field];
    exec(
        conn,
        &format!(
            "INSERT INTO {join_table} ({source_col}, {target_col}) VALUES ('{}', '{}')",
            block_id(line),
            TARGETS[target]
        ),
    );
}

async fn check(vault: Vault) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_db, backend, handle, conn) = open(&dir.path().join("vault.db"));
    CoreSchemaModule.ensure_schema(&handle).await.expect("core");
    BlockSchemaModule
        .ensure_schema(&handle)
        .await
        .expect("junctions");
    let fields = BlockSchemaModule.edge_fields();
    prop_assert_eq!(fields.len(), EDGE_FIELDS);
    let raw = columns(&conn, "block_raw");
    prop_assert_eq!(raw.len(), COLUMNS);

    let (lines_before, lines_after) = vault.lines.split_at(vault.lines_before);
    // An edge needs its line.
    let (edges_before, edges_after): (Vec<_>, Vec<_>) = vault
        .edges
        .iter()
        .enumerate()
        .partition(|(at, edge)| *at < vault.edges_before && edge.0 < vault.lines_before);
    for (line, picks) in lines_before.iter().enumerate() {
        insert_line(&conn, &raw, line, picks);
    }
    for (_, edge) in edges_before {
        insert_edge(&conn, &fields, edge);
    }
    BlockMatviewSchemaModule
        .ensure_schema(&handle)
        .await
        .expect("block matview chain");
    for (line, picks) in lines_after.iter().enumerate() {
        insert_line(&conn, &raw, vault.lines_before + line, picks);
    }
    for (_, edge) in edges_after {
        insert_edge(&conn, &fields, edge);
    }

    let types = |of: &[(String, String, bool)]| -> Vec<(String, String)> {
        of.iter()
            .map(|(name, declared, _)| (name.clone(), declared.clone()))
            .collect()
    };
    let mut expected_columns = types(&raw);
    expected_columns.extend(
        fields
            .iter()
            .map(|d| (d.field.column().to_string(), String::new())),
    );
    prop_assert_eq!(types(&columns(&conn, "block")), expected_columns);

    let expected: Vec<Vec<String>> = rows(
        &conn,
        "SELECT * FROM block_raw WHERE id != 'sentinel:no_parent' ORDER BY id",
    )
    .into_iter()
    .enumerate()
    .map(|(line, mut row)| {
        for field in 0..EDGE_FIELDS {
            let mut list: Vec<&str> = vault
                .edges
                .iter()
                .filter(|edge| (edge.0, edge.1) == (line, field))
                .map(|edge| TARGETS[edge.2])
                .collect();
            list.sort_unstable();
            let list = serde_json::to_string(&list).expect("a list of strings");
            row.push(format!("{:?}", turso_core::Value::build_text(list)));
        }
        row
    })
    .collect();
    prop_assert_eq!(expected.len(), vault.lines.len());
    prop_assert_eq!(rows(&conn, "SELECT * FROM block ORDER BY id"), expected);

    handle.shutdown().await.expect("shutdown");
    drop(backend);
    Ok(())
}

#[test]
fn block_shows_every_line_with_its_columns_types_and_sorted_lists() {
    let rt = runtime();
    rt.block_on(check(every_field_with_three_targets()))
        .unwrap_or_else(|e| panic!("{e}"));
    proptest!(ProptestConfig::with_cases(24), |(vault in vaults())| {
        rt.block_on(check(vault))?;
    });
}
