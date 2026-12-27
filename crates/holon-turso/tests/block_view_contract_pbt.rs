//! What a reader of the `block` view relies on: one row per line and none for
//! the sentinel, every `block_raw` column under its name, in its place, with
//! its declared type and its value, then one JSON list per edge field in the
//! order of its values. A list is text in a column without a declared type.
//! It holds when the views are made and after each write to a line or its
//! lists.
//!
//! `block_with_path` shows each line that a root is above of, with its path
//! from that root, and no line whose chain of parents ends at a missing line.
//!
//! The oracle reads the base tables only, sorts the lists and walks the parents
//! itself.

use std::sync::Arc;

use holon_turso::schema_module::EdgeFieldDescriptor;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::BlockHierarchySchemaModule;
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
const ROOT_PARENT: &str = "sentinel:no_parent";
const MOST_LINES: usize = 24;
/// In no order; `json_group_array` has to quote the third.
const TARGETS: [&str; 5] = ["zebra", "apple", "man\"go", "Ärger", "block:b1"];
const TEXTS: [&str; 5] = ["", "x", "it''s", "{\"a\": 1}", "12"];

#[derive(Debug, Clone)]
pub(crate) struct Vault {
    /// Per line and column, which of the column's values it holds.
    lines: Vec<[usize; COLUMNS]>,
    /// (line, edge field, target), in the order of their writes.
    edges: Vec<(usize, usize, usize)>,
    /// The rows that are there before the views are made.
    lines_before: usize,
    edges_before: usize,
    /// The writes after that, with a check after each.
    steps: Vec<Step>,
}

/// `line` picks one of the lines that are there.
#[derive(Debug, Clone)]
enum Step {
    Add([usize; COLUMNS]),
    /// Another value in one column that is not the id or the parent.
    Change {
        line: usize,
        column: usize,
        pick: usize,
    },
    /// One or two (line, parent) in one transaction. The first takes a line
    /// with lines below it, when one can move.
    Move(Vec<(usize, usize)>),
    /// The line and every line below it.
    Delete(usize),
    /// The line alone: the lines below it have no root any more.
    DeleteAlone(usize),
    /// What the last delete took away comes back.
    Undelete,
    /// The whole list of one edge field, as an edit of the line writes it.
    SetList {
        line: usize,
        field: usize,
        targets: Vec<usize>,
    },
}

fn steps() -> impl Strategy<Value = Step> {
    let line = 0..MOST_LINES;
    let targets = (0..TARGETS.len()).collect::<Vec<_>>();
    prop_oneof![
        2 => prop::array::uniform17(0usize..6).prop_map(Step::Add),
        2 => (line.clone(), 2..COLUMNS, 0usize..6)
            .prop_map(|(line, column, pick)| Step::Change { line, column, pick }),
        3 => prop::collection::vec((line.clone(), line.clone()), 1..=2).prop_map(Step::Move),
        1 => line.clone().prop_map(Step::Delete),
        1 => line.clone().prop_map(Step::DeleteAlone),
        2 => Just(Step::Undelete),
        4 => (
            line,
            0..EDGE_FIELDS,
            prop::sample::subsequence(targets, 0..=TARGETS.len()).prop_shuffle(),
        )
            .prop_map(|(line, field, targets)| Step::SetList { line, field, targets }),
    ]
}

pub(crate) fn vaults() -> impl Strategy<Value = Vault> {
    prop::collection::vec(prop::array::uniform17(0usize..6), 1..MOST_LINES)
        .prop_flat_map(|lines| {
            let n = lines.len();
            let edges = prop::collection::vec((0..n, 0..EDGE_FIELDS, 0..TARGETS.len()), 0..24);
            let steps = prop::collection::vec(steps(), 0..16);
            (Just(lines), edges, 0..=n, 0usize..=24, steps)
        })
        .prop_map(|(lines, mut edges, lines_before, edges_before, steps)| {
            let mut seen = std::collections::HashSet::new();
            edges.retain(|edge| seen.insert(*edge));
            Vault {
                lines,
                edges,
                lines_before,
                edges_before,
                steps,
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
        steps: (0..EDGE_FIELDS)
            .flat_map(|field| {
                [vec![4, 2], vec![]].map(|targets| Step::SetList {
                    line: 0,
                    field,
                    targets,
                })
            })
            .chain([
                Step::Change {
                    line: 0,
                    column: 3,
                    pick: 3,
                },
                Step::Add([1; COLUMNS]),
                Step::SetList {
                    line: 2,
                    field: 1,
                    targets: vec![0],
                },
                Step::Move(vec![(2, 0)]),
                Step::Move(vec![(1, 0), (2, 1)]),
                Step::DeleteAlone(1),
                Step::Undelete,
                Step::Delete(0),
                Step::Undelete,
            ])
            .collect(),
    }
}

/// The parent of the line that comes back is gone.
fn a_line_comes_back_below_a_missing_parent() -> Vault {
    Vault {
        lines: vec![[0; COLUMNS], [0; COLUMNS], [1; COLUMNS]],
        edges: vec![(2, 0, 0)],
        lines_before: 3,
        edges_before: 1,
        steps: vec![Step::DeleteAlone(1), Step::Delete(1), Step::Undelete],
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

/// The SQL literal of one of the values a column takes.
fn literal((name, declared, not_null): &(String, String, bool), pick: usize) -> String {
    match (name.as_str(), declared.as_str()) {
        ("collapsed" | "widget_only", _) => (pick % 2).to_string(),
        (_, "INTEGER") => (pick as i64 * 1_000_000_007).to_string(),
        (_, "TEXT") if pick == TEXTS.len() && !not_null => "NULL".to_string(),
        (_, "TEXT") => format!("'{}'", TEXTS[pick % TEXTS.len()]),
        (name, declared) => panic!("no values for column {name} of type {declared}"),
    }
}

/// A line's parent is an older line, so no write makes a cycle; the oldest
/// line is a root.
fn parent_of(older: &[usize], pick: usize) -> String {
    match older {
        [] => ROOT_PARENT.to_string(),
        _ => block_id(older[pick % older.len()]),
    }
}

/// `older` are the lines that are there.
fn insert_line(
    conn: &Arc<Connection>,
    raw: &[(String, String, bool)],
    older: &[usize],
    line: usize,
    picks: &[usize],
) {
    let values: Vec<String> = raw
        .iter()
        .zip(picks)
        .map(|(column, &pick)| match column.0.as_str() {
            "id" => format!("'{}'", block_id(line)),
            "parent_id" => format!("'{}'", parent_of(older, pick)),
            _ => literal(column, pick),
        })
        .collect();
    exec(
        conn,
        &format!("INSERT INTO block_raw VALUES ({})", values.join(", ")),
    );
}

/// The INSERT of each row of `table` whose `column` is `id`.
fn inserts(conn: &Arc<Connection>, table: &str, column: &str, id: &str) -> Vec<String> {
    let sql = format!("SELECT * FROM {table} WHERE {column} = '{id}'");
    conn.prepare(&sql)
        .and_then(|mut statement| statement.run_collect_rows())
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .iter()
        .map(|row| {
            let values: Vec<String> = row
                .iter()
                .map(|value| match value {
                    turso_core::Value::Null => "NULL".to_string(),
                    turso_core::Value::Text(_) => {
                        format!("'{}'", value.to_string().replace('\'', "''"))
                    }
                    other => other.to_string(),
                })
                .collect();
            format!("INSERT INTO {table} VALUES ({})", values.join(", "))
        })
        .collect()
}

/// What the last delete took away: its lines and the writes that bring it back.
#[derive(Default)]
struct Gone {
    lines: Vec<usize>,
    inserts: Vec<String>,
}

fn in_one_transaction(conn: &Arc<Connection>, writes: impl IntoIterator<Item = String>) {
    exec(conn, "BEGIN");
    for write in writes {
        exec(conn, &write);
    }
    exec(conn, "COMMIT");
}

/// `lines` are the lines that are there, the oldest first.
fn has_lines_below(conn: &Arc<Connection>, id: &str) -> bool {
    !rows(
        conn,
        &format!("SELECT id FROM block_raw WHERE parent_id = '{id}'"),
    )
    .is_empty()
}

fn apply(
    conn: &Arc<Connection>,
    raw: &[(String, String, bool)],
    fields: &[EdgeFieldDescriptor],
    lines: &mut Vec<usize>,
    gone: &mut Gone,
    new_line: usize,
    step: &Step,
) {
    if let Step::Add(picks) = step {
        insert_line(conn, raw, lines, new_line, picks);
        lines.push(new_line);
        return;
    }
    if let Step::Undelete = step {
        let Gone {
            lines: back,
            inserts,
        } = std::mem::take(gone);
        // Its parent can be gone, as after `DeleteAlone`.
        conn.set_foreign_keys_enabled(false);
        in_one_transaction(conn, inserts);
        conn.set_foreign_keys_enabled(true);
        lines.extend(back);
        lines.sort_unstable();
        return;
    }
    if lines.is_empty() {
        return;
    }
    match step {
        Step::Add(_) | Step::Undelete => unreachable!("applied above"),
        Step::Change { line, column, pick } => {
            let id = block_id(lines[line % lines.len()]);
            let value = literal(&raw[*column], *pick);
            let name = &raw[*column].0;
            exec(
                conn,
                &format!("UPDATE block_raw SET {name} = {value} WHERE id = '{id}'"),
            );
        }
        Step::Move(moves) => in_one_transaction(
            conn,
            moves.iter().enumerate().map(|(nth, (line, parent))| {
                let above: Vec<usize> = (2..lines.len())
                    .filter(|&at| nth == 0 && has_lines_below(conn, &block_id(lines[at])))
                    .collect();
                let at = match above.as_slice() {
                    [] => line % lines.len(),
                    _ => above[line % above.len()],
                };
                let parent = parent_of(&lines[..at], *parent);
                let id = block_id(lines[at]);
                format!("UPDATE block_raw SET parent_id = '{parent}' WHERE id = '{id}'")
            }),
        ),
        Step::Delete(line) => {
            let mut ids = vec![block_id(lines[line % lines.len()])];
            let mut at = 0;
            while let Some(id) = ids.get(at) {
                let sql = format!("SELECT id FROM block_raw WHERE parent_id = '{id}'");
                let below = conn
                    .prepare(&sql)
                    .and_then(|mut statement| statement.run_collect_rows())
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
                ids.extend(below.iter().map(|row| row[0].to_string()));
                at += 1;
            }
            let inserts = ids
                .iter()
                .flat_map(|id| {
                    let of_line = inserts(conn, "block_raw", "id", id);
                    let of_lists = fields
                        .iter()
                        .flat_map(move |d| inserts(conn, &d.join_table, &d.source_col, id));
                    of_line.into_iter().chain(of_lists)
                })
                .collect();
            in_one_transaction(
                conn,
                ids.iter()
                    .map(|id| format!("DELETE FROM block_raw WHERE id = '{id}'")),
            );
            let (taken, left) = lines
                .iter()
                .partition(|&&line| ids.contains(&block_id(line)));
            *lines = left;
            *gone = Gone {
                lines: taken,
                inserts,
            };
        }
        Step::DeleteAlone(line) => {
            let line = lines.remove(line % lines.len());
            let id = block_id(line);
            *gone = Gone {
                lines: vec![line],
                inserts: inserts(conn, "block_raw", "id", &id),
            };
            // The keys refuse this delete and take the rows of the lists along;
            // without them a store can hold both.
            conn.set_foreign_keys_enabled(false);
            exec(conn, &format!("DELETE FROM block_raw WHERE id = '{id}'"));
            conn.set_foreign_keys_enabled(true);
        }
        Step::SetList {
            line,
            field,
            targets,
        } => {
            let line = lines[line % lines.len()];
            let EdgeFieldDescriptor {
                join_table,
                source_col,
                ..
            } = &fields[*field];
            exec(conn, "BEGIN");
            exec(
                conn,
                &format!(
                    "DELETE FROM {join_table} WHERE {source_col} = '{}'",
                    block_id(line)
                ),
            );
            for target in targets {
                insert_edge(conn, fields, &(line, *field, *target));
            }
            exec(conn, "COMMIT");
        }
    }
}

/// The rows of `block`, computed from the base tables.
fn expected(conn: &Arc<Connection>, fields: &[EdgeFieldDescriptor]) -> Vec<Vec<String>> {
    let text = |value: String| format!("{:?}", turso_core::Value::build_text(value));
    let edges: Vec<Vec<(String, String)>> = fields
        .iter()
        .map(|d| {
            let sql = format!(
                "SELECT {}, {} FROM {}",
                d.source_col, d.target_col, d.join_table
            );
            conn.prepare(&sql)
                .and_then(|mut statement| statement.run_collect_rows())
                .unwrap_or_else(|e| panic!("{sql}: {e}"))
                .into_iter()
                .map(|row| (text(row[0].to_string()), row[1].to_string()))
                .collect()
        })
        .collect();
    rows(
        conn,
        "SELECT * FROM block_raw WHERE id != 'sentinel:no_parent' ORDER BY id",
    )
    .into_iter()
    .map(|mut row| {
        for of_field in &edges {
            let mut list: Vec<&str> = of_field
                .iter()
                .filter(|(source, _)| *source == row[0])
                .map(|(_, target)| target.as_str())
                .collect();
            list.sort_unstable();
            row.push(text(
                serde_json::to_string(&list).expect("a list of strings"),
            ));
        }
        row
    })
    .collect()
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

/// (name, declared type) of the columns of `block_with_path`.
fn path_columns(raw: &[(String, String, bool)]) -> Vec<(String, String)> {
    raw.iter()
        .filter(|(name, ..)| !["marks", "block_type", "_change_origin"].contains(&name.as_str()))
        .map(|(name, declared, _)| (name.clone(), declared.clone()))
        .chain([
            ("path".to_string(), String::new()),
            ("root_id".to_string(), "TEXT".to_string()),
        ])
        .collect()
}

/// The rows of `block_with_path`, computed from `block_raw`.
fn expected_paths(conn: &Arc<Connection>, columns: &[(String, String)]) -> Vec<Vec<String>> {
    let parents: std::collections::HashMap<String, String> = conn
        .prepare("SELECT id, parent_id FROM block_raw")
        .and_then(|mut statement| statement.run_collect_rows())
        .expect("parents")
        .into_iter()
        .map(|row| (row[0].to_string(), row[1].to_string()))
        .collect();
    let mut ids: Vec<&String> = parents.keys().filter(|id| *id != ROOT_PARENT).collect();
    ids.sort_unstable();
    let names: Vec<&str> = columns[..columns.len() - 2]
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    let lines = rows(
        conn,
        &format!(
            "SELECT {} FROM block_raw WHERE id != '{ROOT_PARENT}' ORDER BY id",
            names.join(", ")
        ),
    );
    let text = |value: String| format!("{:?}", turso_core::Value::build_text(value));
    ids.into_iter()
        .zip(lines)
        .filter_map(|(id, mut row)| {
            let mut chain = vec![id];
            while parents[chain[chain.len() - 1]] != ROOT_PARENT {
                let (above, _) = parents.get_key_value(&parents[chain[chain.len() - 1]])?;
                chain.push(above);
            }
            row.push(text(
                chain.iter().rev().map(|id| format!("/{id}")).collect(),
            ));
            row.push(text(chain[chain.len() - 1].clone()));
            Some(row)
        })
        .collect()
}

/// Writes `vault` into a database that has the block tables, with no look at
/// the views between its writes. Leaves foreign keys off.
pub(crate) fn write(conn: &Arc<Connection>, vault: &Vault) {
    let fields = BlockSchemaModule.edge_fields();
    let raw = columns(conn, "block_raw");
    conn.set_foreign_keys_enabled(true);
    let mut lines = Vec::new();
    for (line, picks) in vault.lines.iter().enumerate() {
        insert_line(conn, &raw, &lines, line, picks);
        lines.push(line);
    }
    for edge in &vault.edges {
        insert_edge(conn, &fields, edge);
    }
    let mut gone = Gone::default();
    for (new_line, step) in (vault.lines.len()..).zip(&vault.steps) {
        apply(conn, &raw, &fields, &mut lines, &mut gone, new_line, step);
    }
    conn.set_foreign_keys_enabled(false);
}

async fn check(vault: Vault) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_db, backend, handle, conn) = open(&dir.path().join("vault.db"));
    conn.set_foreign_keys_enabled(true);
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
    let mut lines = Vec::new();
    for (line, picks) in lines_before.iter().enumerate() {
        insert_line(&conn, &raw, &lines, line, picks);
        lines.push(line);
    }
    for (_, edge) in edges_before {
        insert_edge(&conn, &fields, edge);
    }
    BlockMatviewSchemaModule
        .ensure_schema(&handle)
        .await
        .expect("block matview chain");
    BlockHierarchySchemaModule
        .ensure_schema(&handle)
        .await
        .expect("block_with_path");
    for (line, picks) in (vault.lines_before..).zip(lines_after) {
        insert_line(&conn, &raw, &lines, line, picks);
        lines.push(line);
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

    let path_columns = path_columns(&raw);
    prop_assert_eq!(&types(&columns(&conn, "block_with_path")), &path_columns);
    let paths = || rows(&conn, "SELECT * FROM block_with_path ORDER BY id");
    prop_assert_eq!(paths(), expected_paths(&conn, &path_columns));

    let view = || rows(&conn, "SELECT * FROM block ORDER BY id");
    prop_assert_eq!(view().len(), vault.lines.len());
    prop_assert_eq!(view(), expected(&conn, &fields));
    let mut gone = Gone::default();
    for (at, step) in vault.steps.iter().enumerate() {
        apply(
            &conn,
            &raw,
            &fields,
            &mut lines,
            &mut gone,
            vault.lines.len() + at,
            step,
        );
        let seen = view();
        prop_assert_eq!(
            seen.len(),
            lines.len(),
            "lines after step {}: {:?}",
            at,
            step
        );
        prop_assert_eq!(
            seen,
            expected(&conn, &fields),
            "after step {}: {:?}",
            at,
            step
        );
        prop_assert_eq!(
            paths(),
            expected_paths(&conn, &path_columns),
            "paths after step {}: {:?}",
            at,
            step
        );
    }

    handle.shutdown().await.expect("shutdown");
    drop(backend);
    Ok(())
}

#[test]
fn block_shows_every_line_with_its_columns_types_and_sorted_lists() {
    let rt = runtime();
    for vault in [
        every_field_with_three_targets(),
        a_line_comes_back_below_a_missing_parent(),
    ] {
        rt.block_on(check(vault)).unwrap_or_else(|e| panic!("{e}"));
    }
    proptest!(ProptestConfig::with_cases(24), |(vault in vaults())| {
        rt.block_on(check(vault))?;
    });
}
