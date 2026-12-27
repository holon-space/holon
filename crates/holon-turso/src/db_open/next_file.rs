//! A new database file built beside the stored one, from its rows.

use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::PathBuf;

use turso_core::Numeric;

use super::swap::remove;
use super::*;
use crate::durable_state::swap_files;
use crate::schema_modules::declaration_without_target_fk;
use crate::schema_modules::fixed_view_tables_sql;
use crate::schema_modules::fixed_views;
use crate::sql_utils::sql_statements;
use crate::table_shape::DeclaredTable;
use crate::table_shape::ShapeDiff;

/// Rows in one INSERT. Larger parts are slower: each INSERT brings the views
/// up to date over all its rows.
const PART: usize = 200;

/// Rows after which the log is emptied into the new file. In one transaction
/// the log grows to several times the file; emptied after each part, the copy
/// takes twice as long.
const EMPTY_LOG_AFTER: u64 = 2000;

/// The engine's record of the ids AUTOINCREMENT has given.
const SEQUENCE: &str = "sqlite_sequence";

/// Builds `<db_path>.next` from `old` and returns its path: every table with
/// its rows, and the fixed views. The one table not copied is
/// [`FN_SET_TABLE`], which records the build that made the views of a file.
/// `progress` gets the rows copied and the rows of all tables. On an error
/// `<db_path>.next` is removed; `old` is only read.
pub fn build(
    old: &Arc<Database>,
    db_path: &Path,
    fns: &[ScalarFn],
    progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf> {
    let [next, ..] = swap_files(db_path);
    let path = next.to_string_lossy().into_owned();
    remove(&next)?;
    if let Err(error) = enough_space(db_path).and_then(|()| fill(old, &path, fns, progress)) {
        remove(&next)?;
        return Err(error.classify(&path));
    }
    Ok(next)
}

/// The most the new file and its log take together, as a multiple of the stored
/// file and its log.
const PEAK: u64 = 6;

fn enough_space(db_path: &Path) -> Step<()> {
    let mut needed = 0;
    for file in [
        db_path.to_path_buf(),
        sidecar(&db_path.to_string_lossy(), "-wal"),
    ] {
        needed += match std::fs::metadata(&file) {
            Ok(found) => found.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(invalid(format!("size of {}: {e}", file.display()))),
        };
    }
    needed *= PEAK;
    let folder = db_path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let disk = rustix::fs::statvfs(folder)
        .map_err(|e| invalid(format!("free space of {}: {e}", folder.display())))?;
    let free = disk.f_bavail * disk.f_frsize;
    if free < needed {
        return Err(invalid(format!(
            "a new database file needs {needed} bytes in {}; {free} bytes are free and {} are \
             missing",
            folder.display(),
            needed - free
        )));
    }
    Ok(())
}

fn fill(
    old: &Arc<Database>,
    path: &str,
    fns: &[ScalarFn],
    progress: &mut dyn FnMut(u64, u64),
) -> Step<()> {
    let old = connect(old)?;
    let db = open_file(path, fns)?;
    let new = connect(&db)?;
    let run = |sql: &str| new.execute(sql).map_err(engine(sql));
    run("PRAGMA foreign_keys = OFF")?;
    // Nothing reads this file before the swap has synced it.
    run("PRAGMA synchronous = OFF")?;

    let mut tables = user_tables(&old)?;
    tables.retain(|table| table != FN_SET_TABLE);
    // The views over the edge tables are cheap to fill only while there are
    // no lines.
    tables.sort_by_key(|table| table == "block_raw");
    let mut copied = tables.clone();
    if has_table(&old, SEQUENCE)? {
        copied.push(SEQUENCE.to_string());
    }
    let all = copied
        .iter()
        .try_fold(0, |sum, table| Step::Ok(sum + count(&old, table)?))?;

    in_write_tx(&new, || {
        create_tables(&old, &new, &tables)?;
        for view in fixed_views() {
            run(&format!(
                "CREATE MATERIALIZED VIEW {} AS {}",
                view.name, view.select
            ))?;
            for index in view.index_statements() {
                run(&index)?;
            }
        }
        Ok(())
    })?;
    let empty_log = || rows(&new, "PRAGMA wal_checkpoint(TRUNCATE)");
    let (mut done, mut emptied) = (0, 0);
    for table in &copied {
        if table == SEQUENCE {
            // The copied rows have written their own ids here.
            run(&format!("DELETE FROM {SEQUENCE}"))?;
        }
        copy_rows(&old, &new, table, &mut |rows| {
            done += rows;
            if done - emptied >= EMPTY_LOG_AFTER {
                empty_log()?;
                emptied = done;
            }
            progress(done, all);
            Ok(())
        })?;
    }
    in_write_tx(&new, || write_signature(&new, fns))?;
    empty_log()?;

    for table in &copied {
        let columns = columns(&old, table)?;
        let (stored, built) = (
            content(&old, table, &columns)?,
            content(&new, table, &columns)?,
        );
        if stored != built {
            return Err(invalid(format!(
                "table {table} of the new file differs from the stored one: (rows, sum of their \
                 contents) is {built:?}, not {stored:?}"
            )));
        }
    }
    match verdict(&db, fns)? {
        Verdict::Usable => Ok(()),
        Verdict::Recompute(why) | Verdict::MoveAside(why) => {
            Err(invalid(format!("the new file is unusable: {why}")))
        }
    }
}

/// `tables` with their indexes as `old` declares them, then the tables the
/// fixed views read in the shape this build declares.
fn create_tables(old: &Arc<Connection>, new: &Arc<Connection>, tables: &[String]) -> Step<()> {
    let run = |sql: &str| new.execute(sql).map_err(engine(sql));
    let schema = |sql: &str| DeclaredTable::parse(sql).map_err(|e| invalid(e.to_string()));
    let stored: std::collections::HashMap<String, String> = text_pairs(
        old,
        "SELECT name, sql FROM sqlite_schema WHERE type = 'table' AND sql IS NOT NULL",
    )?
    .into_iter()
    .collect();
    for table in tables {
        let sql = &stored[table];
        run(declaration_without_target_fk(table, sql).unwrap_or(sql))?;
    }
    for (table, sql) in text_pairs(
        old,
        "SELECT tbl_name, sql FROM sqlite_schema WHERE type = 'index' AND sql IS NOT NULL",
    )? {
        if tables.contains(&table) {
            run(&sql)?;
        }
    }
    for statement in fixed_view_tables_sql().flat_map(sql_statements) {
        run(statement)?;
        if !crate::table_shape::is_create_table(statement) {
            continue;
        }
        let declared = schema(statement)?;
        let Some(sql) = stored.get(declared.table()) else {
            continue;
        };
        let diff = ShapeDiff::between(&schema(sql)?.shape(), &declared.shape());
        if !diff.is_lossless() {
            return Err(invalid(format!(
                "the rows of stored table {} do not fit its declaration: {diff}",
                declared.table()
            )));
        }
        for added in &diff.added {
            run(&declared.add_column_sql(added))?;
        }
    }
    Ok(())
}

/// The columns of `table`, quoted, as a SELECT and an INSERT list them.
fn columns(conn: &Arc<Connection>, table: &str) -> Step<Vec<String>> {
    let sql = format!("PRAGMA table_info(\"{table}\")");
    rows(conn, &sql)?
        .iter()
        .map(|row| match row.get(1) {
            Some(Value::Text(name)) => Ok(format!("\"{}\"", name.as_str())),
            other => Err(invalid(format!("{sql}: a name is {other:?}"))),
        })
        .collect()
}

/// Copies the rows of `table` in the order of their rowid, and tells `copied`
/// the size of each part.
fn copy_rows(
    old: &Arc<Connection>,
    new: &Arc<Connection>,
    table: &str,
    copied: &mut dyn FnMut(u64) -> Step<()>,
) -> Step<()> {
    let columns = columns(old, table)?;
    let list = columns.join(", ");
    let mut after = String::new();
    loop {
        let part = rows(
            old,
            &format!("SELECT rowid, {list} FROM \"{table}\" {after} ORDER BY rowid LIMIT {PART}"),
        )?;
        let Some(last) = part.last() else {
            return Ok(());
        };
        let Value::Numeric(Numeric::Integer(rowid)) = last[0] else {
            return Err(invalid(format!("{table}: a rowid is {:?}", last[0])));
        };
        after = format!("WHERE rowid > {rowid}");
        let full = part.len();
        let row = format!("({})", vec!["?"; columns.len()].join(", "));
        let insert = format!(
            "INSERT INTO \"{table}\" ({list}) VALUES {}",
            vec![row; full].join(", ")
        );
        let mut stmt = new
            .prepare(&insert)
            .map_err(engine(format!("copy {table}")))?;
        let values = part.into_iter().flat_map(|row| row.into_iter().skip(1));
        for (at, value) in values.enumerate() {
            stmt.bind_at((at + 1).try_into().expect("positive"), value)
                .map_err(engine(format!("copy {table}: bind")))?;
        }
        stmt.run_ignore_rows()
            .map_err(engine(format!("copy {table}")))?;
        copied(full as u64)?;
        if full < PART {
            return Ok(());
        }
    }
}

/// The row count of `table` and a sum over its rows that does not depend on
/// their order.
fn content(conn: &Arc<Connection>, table: &str, columns: &[String]) -> Step<(u64, u64)> {
    let sql = format!("SELECT {} FROM \"{table}\"", columns.join(", "));
    let (mut count, mut sum) = (0, 0u64);
    conn.prepare(&sql)
        .and_then(|mut stmt| {
            stmt.run_with_row_callback(|row| {
                let mut hasher = DefaultHasher::new();
                for value in row.get_values() {
                    hash(value, &mut hasher);
                }
                count += 1;
                sum = sum.wrapping_add(hasher.finish());
                Ok(())
            })
        })
        .map_err(engine(&sql))?;
    Ok((count, sum))
}

fn hash(value: &Value, hasher: &mut DefaultHasher) {
    match value {
        Value::Null => 0u8.hash(hasher),
        Value::Numeric(Numeric::Integer(n)) => (1u8, n).hash(hasher),
        Value::Numeric(Numeric::Float(f)) => (2u8, f64::from(*f).to_bits()).hash(hasher),
        Value::Text(text) => (3u8, text.as_str()).hash(hasher),
        Value::Blob(bytes) => (4u8, bytes).hash(hasher),
    }
}
