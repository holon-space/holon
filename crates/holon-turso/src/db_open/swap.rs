//! The new file built beside the stored one takes its place.
//!
//! Files beside `<db>`, each a whole database without a log:
//! - `.next`: the new file. After a stop right behind the exchange it is the
//!   replaced one, told apart by having no log.
//! - `.ready`: the new file while the swap needs two renames. Together with
//!   `.before` it says that the stored file has left its place.
//! - `.before`: the replaced file.
//! - `.before-started`: the replaced file after one good start.

use std::collections::HashMap;
use std::fs::File;

use rustix::fs::FlockOperation;
use rustix::fs::RenameFlags;
use rustix::io::Errno;

use super::*;
use crate::durable_state::swap_files;
use crate::matview_manager::view_sql_tokens;
use crate::schema_modules::fixed_views;

/// Whether `db` holds lines and lacks a fixed view in this build's text.
pub fn views_are_stale(db: &Arc<Database>) -> Step<bool> {
    let conn = connect(db)?;
    if !has_table(&conn, "block_raw")? || rows(&conn, "SELECT 1 FROM block_raw LIMIT 1")?.is_empty()
    {
        return Ok(false);
    }
    let tokens = |sql: &str| view_sql_tokens(sql).map_err(|e| invalid(format!("{e:#}")));
    let stored: HashMap<String, String> = view_rows(&conn)?.into_iter().collect();
    for view in fixed_views() {
        let declared = format!("CREATE MATERIALIZED VIEW {} AS {}", view.name, view.select);
        match stored.get(&view.name) {
            Some(sql) if tokens(sql)? == tokens(&declared)? => {}
            _ => return Ok(true),
        }
    }
    Ok(false)
}

/// Replaces the file at `path`, open as `old`, by a new one with the same rows
/// and this build's fixed views, and closes both. On an error the stored file
/// is in its place, whole. Where the system cannot exchange two files, the
/// next [`finish`] puts the new file in place.
pub fn renew(
    old: Arc<Database>,
    path: &str,
    fns: &[ScalarFn],
    progress: &mut dyn FnMut(u64, u64),
) -> Result<()> {
    let link = std::fs::symlink_metadata(path).map_err(|e| file_error("read", path, e))?;
    if link.is_symlink() {
        return Err(StorageError::DatabaseError(format!(
            "{path} is a symbolic link, and a swap would replace the link, not the file"
        )));
    }
    let [_, ready, ..] = swap_files(Path::new(path));
    let next = next_file::build(&old, Path::new(path), fns, progress)?;
    swap(old, path, &next).map_err(|error| {
        let error = error.classify(path);
        match remove(&next).and_then(|()| remove(&ready)) {
            Ok(()) => error,
            Err(left) => StorageError::DatabaseError(format!("{error}; {left}")),
        }
    })
}

fn swap(old: Arc<Database>, path: &str, next: &Path) -> Step<()> {
    let db = Path::new(path);
    #[cfg(test)]
    fault::at(fault::Cut::Built)?;
    rows(&connect(&old)?, "PRAGMA wal_checkpoint(TRUNCATE)")?;
    let stamp = || {
        let found = std::fs::metadata(db).map_err(io("read", db))?;
        Step::Ok((found.len(), found.modified().map_err(io("read", db))?))
    };
    let checked = stamp()?;
    drop(old);

    // Another process that opens either file from here on finds it locked and
    // tries again, so none keeps writing to a file that left its place.
    let (Some(old_file), Some(new_file)) = (lock(db)?, lock(next)?) else {
        return Err(invalid(format!("{path} or its new file is gone")));
    };
    if stamp()? != checked {
        return Err(invalid(format!(
            "another process wrote to {path} while the new file was built"
        )));
    }
    let access = old_file.metadata().map_err(io("read", db))?.permissions();
    new_file
        .set_permissions(access)
        .map_err(io("set the access rights of", next))?;
    for (file, held) in [(db, &old_file), (next, &new_file)] {
        drop_empty_log(file)?;
        held.sync_all().map_err(io("sync", file))?;
    }
    sync_folder(path)?;
    #[cfg(test)]
    fault::at(fault::Cut::Closed)?;

    match exchange(next, db) {
        Ok(()) => {
            if let Err(error) = keep_replaced(path, next) {
                tracing::error!(
                    "[open_database] {path} is the new file, but the replaced one did not get its \
                     name: {error}"
                );
            }
            Ok(())
        }
        Err(e) if [Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS].contains(&e) => {
            tracing::info!(
                "[open_database] {path}: the system cannot exchange two files here ({e}); using \
                 two renames"
            );
            give_up_place(path, next)
        }
        Err(e) => Err(invalid(format!(
            "exchange {path} and {}: {e}",
            next.display()
        ))),
    }
}

fn exchange(next: &Path, db: &Path) -> std::result::Result<(), Errno> {
    #[cfg(test)]
    if fault::exchange_is_refused() {
        return Err(Errno::INVAL);
    }
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        next,
        rustix::fs::CWD,
        db,
        RenameFlags::EXCHANGE,
    )
}

/// After the exchange: `replaced` is the file that was at `path`.
fn keep_replaced(path: &str, replaced: &Path) -> Step<()> {
    #[cfg(test)]
    fault::at(fault::Cut::Exchanged)?;
    let [_, _, before, started] = swap_files(Path::new(path));
    rename(replaced, &before)?;
    remove(&started)?;
    sync_folder(path)?;
    tracing::info!(
        "[open_database] {path} is a new file with this version's views. The replaced file stays \
         as {} until the second good start",
        before.display()
    );
    Ok(())
}

/// The first of the two renames; [`finish`] does the second.
fn give_up_place(path: &str, next: &Path) -> Step<()> {
    let [_, ready, before, started] = swap_files(Path::new(path));
    remove(&before)?;
    remove(&started)?;
    sync_folder(path)?;
    rename(next, &ready)?;
    sync_folder(path)?;
    #[cfg(test)]
    fault::at(fault::Cut::Readied)?;
    rename(Path::new(path), &before)
}

/// Ends a swap that stopped between its two renames. Runs before anything
/// opens `path`, because that would create an empty database there. A database
/// another process created in the meantime is moved aside, as the result says.
pub fn finish(path: &str) -> Step<Option<OpenChange>> {
    let db = Path::new(path);
    let [_, ready, before, _] = swap_files(db);
    if !ready.exists() {
        return Ok(None);
    }
    #[cfg(test)]
    fault::at(fault::Cut::Halfway)?;
    let _held = [lock(&ready)?, lock(db)?, lock(&before)?];
    // The process that held the locks may have ended the swap.
    if !ready.exists() {
        return Ok(None);
    }
    if !before.exists() {
        tracing::info!("[open_database] {path}: a swap stopped before it began; the file stays");
        remove(&ready)?;
        return Ok(None);
    }
    let moved = match db.exists() {
        true => Some(move_database_aside(
            "another Holon created it while a new file was about to take this place".to_string(),
            db,
            path,
            &free_backup_stem(db, path),
        )?),
        false => None,
    };
    // The replaced file had no log when it left.
    drop_empty_log(db)?;
    rename(&ready, db)?;
    sync_folder(path)?;
    tracing::info!(
        "[open_database] {path} is a new file with this version's views, put in place by the \
         second of two renames. The replaced file stays as {} until the second good start",
        before.display()
    );
    Ok(moved)
}

/// The file at `path` is usable and has this build's views: the second such
/// start after a swap deletes the replaced file.
pub fn count_good_start(path: &str) {
    if let Err(error) = age_replaced(path) {
        tracing::error!("[open_database] {path}: the replaced file is still there: {error}");
    }
}

fn age_replaced(path: &str) -> Step<()> {
    let [next, _, before, started] = swap_files(Path::new(path));
    let unfinished = sidecar(&next.to_string_lossy(), LOG_SUFFIX).exists();
    if unfinished {
        remove(&next)?;
    }
    let replaced = [&next, &before].into_iter().find(|file| file.exists());
    if let Some(replaced) = replaced {
        rename(replaced, &started)?;
        remove(&before)?;
        tracing::info!(
            "[open_database] {path}: first good start after the swap; the replaced file stays as \
             {} until the next one",
            started.display()
        );
    } else if started.exists() {
        remove(&started)?;
        tracing::info!(
            "[open_database] {path}: second good start after the swap; deleted the replaced file \
             {}",
            started.display()
        );
    } else {
        return Ok(());
    }
    sync_folder(path)
}

/// Removes the side files of `db`, whose log must hold nothing.
fn drop_empty_log(db: &Path) -> Step<()> {
    let log = sidecar(&db.to_string_lossy(), LOG_SUFFIX);
    match std::fs::metadata(&log) {
        Ok(found) if found.len() > 0 => {
            return Err(invalid(format!(
                "{} still holds {} bytes",
                log.display(),
                found.len()
            )));
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io("read", &log)(e)),
        _ => {}
    }
    for file in database_files(db) {
        if file != db {
            remove_file(&file)?;
        }
    }
    Ok(())
}

/// Removes every file of the database at `db`.
fn remove(db: &Path) -> Result<()> {
    for file in database_files(db) {
        remove_file(&file)?;
    }
    Ok(())
}

fn remove_file(file: &Path) -> Result<()> {
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(file_error("remove", file, e)),
        _ => Ok(()),
    }
}

/// `file` with the lock the engine takes, or `None` when there is no such file.
/// The lock ends when any handle this process has on the file closes.
fn lock(file: &Path) -> Step<Option<File>> {
    let held = match File::options().read(true).write(true).open(file) {
        Ok(held) => held,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io("open", file)(e)),
    };
    match rustix::fs::fcntl_lock(&held, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(held)),
        Err(e) if [Errno::WOULDBLOCK, Errno::ACCESS].contains(&e) => {
            Err(engine("lock")(LimboError::LockingError(format!(
                "Failed locking file '{}'. File is locked by another process",
                file.display()
            ))))
        }
        Err(e) => Err(io("lock", file)(e.into())),
    }
}

fn rename(from: &Path, to: &Path) -> Step<()> {
    std::fs::rename(from, to).map_err(|e| {
        invalid(format!(
            "rename {} to {}: {e}",
            from.display(),
            to.display()
        ))
    })
}

fn sync_folder(path: &str) -> Step<()> {
    let folder = Path::new(path)
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(folder)
        .and_then(|folder| folder.sync_all())
        .map_err(io("sync the folder", folder))
}

fn io<'a>(doing: &'a str, file: &'a Path) -> impl FnOnce(std::io::Error) -> OpenError + 'a {
    move |e| file_error(doing, file, e).into()
}

fn file_error(doing: &str, file: impl AsRef<Path>, e: std::io::Error) -> StorageError {
    StorageError::DatabaseError(format!("{doing} {}: {e}", file.as_ref().display()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::LazyLock;

    use proptest::prelude::*;
    use tempfile::TempDir;

    use super::fault::Cut;
    use super::fault::Fault;
    use super::*;
    use crate::durable_state::BEFORE;
    use crate::durable_state::BEFORE_STARTED;
    use crate::schema_module::SchemaModule;
    use crate::schema_modules::*;
    use crate::turso::TursoBackend;

    const LINES: usize = 230;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Stop {
        /// The process ends while the rows are copied.
        Copying,
        At(Cut, Fault),
    }

    #[derive(Debug, Clone, Copy)]
    enum Start {
        New {
            stop: Option<Stop>,
            /// The system refuses to exchange two files.
            refused: bool,
        },
        /// An older version runs: it has another text of one view, or not that
        /// view, and writes a row.
        Old { view_absent: bool },
    }

    #[derive(Debug, PartialEq)]
    enum Ended {
        Opened,
        Failed,
        Crashed,
    }

    type Rows = BTreeMap<String, Vec<String>>;

    fn exec(conn: &Arc<Connection>, sql: &str) {
        conn.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn insert(conn: &Arc<Connection>, table: &str, i: usize) {
        let values: Vec<String> = rows(conn, &format!("PRAGMA table_info(\"{table}\")"))
            .unwrap()
            .iter()
            .map(|column| match (&column[1], &column[2]) {
                (_, Value::Text(kind)) if kind.as_str() == "INTEGER" => i.to_string(),
                (_, Value::Text(kind)) if kind.as_str() == "REAL" => format!("{i}.5"),
                (Value::Text(name), _) => format!("'{}-{i}'", name.as_str()),
                other => panic!("{table}: {other:?}"),
            })
            .collect();
        exec(
            conn,
            &format!("INSERT INTO \"{table}\" VALUES ({})", values.join(", ")),
        );
    }

    fn dump(db: &Arc<Database>) -> Rows {
        let conn = connect(db).unwrap();
        let mut tables = user_tables(&conn).unwrap();
        tables.retain(|table| table != FN_SET_TABLE);
        if has_table(&conn, "sqlite_sequence").unwrap() {
            tables.push("sqlite_sequence".to_string());
        }
        tables
            .into_iter()
            .map(|table| {
                let mut held: Vec<String> = rows(&conn, &format!("SELECT * FROM \"{table}\""))
                    .unwrap()
                    .iter()
                    .map(|row| format!("{row:?}"))
                    .collect();
                held.sort();
                (table, held)
            })
            .collect()
    }

    /// What the schema step of a boot leaves of the fixed views.
    fn make_views(db: &Arc<Database>) {
        let conn = connect(db).unwrap();
        let stored = view_rows(&conn).unwrap();
        in_write_tx(&conn, || drop_views(&conn, stored)).unwrap();
        for view in fixed_views() {
            exec(
                &conn,
                &format!("CREATE MATERIALIZED VIEW {} AS {}", view.name, view.select),
            );
        }
    }

    /// The files of a store with every table a boot makes, each with rows, and
    /// the last of them only in the log.
    static STORE: LazyLock<(TempDir, Rows)> = LazyLock::new(|| {
        let made = tempfile::tempdir().unwrap();
        let path = made.path().join("holon.db");
        let db = TursoBackend::open_database(&path).unwrap();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (backend, handle) =
                TursoBackend::new(db.clone(), tokio::sync::broadcast::channel(64).0).unwrap();
            let mut pending: Vec<&dyn SchemaModule> = vec![
                &CoreSchemaModule,
                &BlockSchemaModule,
                &BlockRequirementEdgesSchemaModule,
                &LinkSchemaModule,
                &BlockMatviewSchemaModule,
                &TrustProposalsSchemaModule,
                &BlockHierarchySchemaModule,
                &NavigationSchemaModule,
                &SyncStateSchemaModule,
                &IntegrationStateSchemaModule,
                &OperationsSchemaModule,
                &HistorySchemaModule,
                &BlockDerivedSchemaModule,
                &AutomationsJournalSchemaModule,
                &JournalDayPagesSchemaModule,
                &JournalFeedSchemaModule,
                &IdentitySchemaModule,
            ];
            let mut ready = HashSet::new();
            while !pending.is_empty() {
                let next = pending
                    .iter()
                    .position(|module| module.requires().iter().all(|r| ready.contains(r)))
                    .expect("a schema module whose requirements are met");
                let module = pending.remove(next);
                module.ensure_schema(&handle).await.unwrap();
                module.initialize_data(&handle).await.unwrap();
                ready.extend(module.provides());
            }
            handle.shutdown().await.unwrap();
            drop(backend);
        });
        let conn = connect(&db).unwrap();
        exec(&conn, "PRAGMA foreign_keys = OFF");
        exec(&conn, "CREATE TABLE note_raw (id TEXT PRIMARY KEY, n REAL)");
        let present = user_tables(&conn).unwrap();
        for lost in crate::table_classes::lost_tables() {
            if !present.iter().any(|table| table == lost) {
                exec(&conn, &format!("CREATE TABLE {lost} (id TEXT, n INTEGER)"));
            }
        }
        for table in user_tables(&conn).unwrap() {
            if table != "block_raw" && count(&conn, &table).unwrap() == 0 {
                insert(&conn, &table, 1);
            }
        }
        for i in 0..LINES {
            exec(
                &conn,
                &format!(
                    "INSERT INTO block_raw (id, parent_id, sort_key, content) VALUES
                     ('b{i}', 'b{}', 'A{i}', 'line {i}')",
                    i / 3
                ),
            );
        }
        let held = dump(&db);
        assert!(held.contains_key("sqlite_sequence"));
        for (table, rows) in &held {
            assert!(!rows.is_empty(), "{table} has no row to lose");
        }
        let copy = tempfile::tempdir().unwrap();
        for file in std::fs::read_dir(made.path()).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), copy.path().join(file.file_name())).unwrap();
        }
        let log = std::fs::metadata(copy.path().join("holon.db-wal")).unwrap();
        assert!(log.len() > 0, "the last rows must be in the log");
        (copy, held)
    });

    /// One vault over several starts, and the rows it must hold.
    struct Vault {
        folder: TempDir,
        path: PathBuf,
        rows: Rows,
        written: usize,
        /// An older version made an empty database where none was.
        made_empty: bool,
        /// The next start of this version needs a new file.
        stale: bool,
    }

    impl Vault {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            for file in std::fs::read_dir(STORE.0.path()).unwrap() {
                let file = file.unwrap();
                std::fs::copy(file.path(), folder.path().join(file.file_name())).unwrap();
            }
            Self {
                path: folder.path().join("holon.db"),
                folder,
                rows: STORE.1.clone(),
                written: 1,
                made_empty: false,
                stale: false,
            }
        }

        fn has(&self, end: &str) -> bool {
            sidecar(self.path.to_str().unwrap(), end).exists()
        }

        fn run(&mut self, start: Start) -> Ended {
            match start {
                Start::New { stop, refused } => self.new_version(stop, refused),
                Start::Old { view_absent } => {
                    self.old_version(view_absent);
                    Ended::Opened
                }
            }
        }

        fn new_version(&mut self, stop: Option<Stop>, refused: bool) -> Ended {
            fault::refuse_exchange(refused);
            let planted = match stop {
                Some(Stop::At(cut, fault)) => Some(fault::plant(cut, fault)),
                _ => None,
            };
            let opened = std::panic::catch_unwind(|| {
                open(&self.path, scalar_fns::ALL, WhenHeld::Wait, &mut |_, _| {
                    assert_ne!(stop, Some(Stop::Copying), "the process ends here");
                })
            });
            drop(planted);
            fault::refuse_exchange(false);
            let (db, outcome) = match opened {
                Ok(Ok(opened)) => opened,
                Ok(Err(e)) => {
                    assert!(matches!(stop, Some(Stop::At(_, Fault::Error))), "{e}");
                    return Ended::Failed;
                }
                Err(_) => {
                    assert!(matches!(
                        stop,
                        Some(Stop::Copying | Stop::At(_, Fault::Crash))
                    ));
                    return Ended::Crashed;
                }
            };
            assert_eq!(dump(&db), self.rows, "{outcome:?}");
            let refused = |change: &OpenChange| matches!(change, OpenChange::NotRenewed { .. });
            assert_eq!(
                views_are_stale(&db).unwrap(),
                outcome.0.iter().any(refused),
                "a file without this version's views is disclosed: {outcome:?}"
            );
            if stop.is_none() {
                assert_eq!(
                    outcome.0.len(),
                    usize::from(self.made_empty),
                    "only the database made in the gap is disclosed: {outcome:?}"
                );
                for end in [".next", ".next-wal", ".next-tshm", ".ready", ".before-wal"] {
                    assert!(!self.has(end), "{end} is left");
                }
                assert!(
                    !self.stale || self.has(BEFORE) || self.has(BEFORE_STARTED),
                    "the replaced file is gone at the first start with the new one"
                );
            }
            if outcome.0.iter().any(refused) {
                make_views(&db);
            }
            self.made_empty = false;
            self.stale = false;
            Ended::Opened
        }

        fn old_version(&mut self, view_absent: bool) {
            let place_is_empty = !self.path.exists();
            let db = open_file(self.path.to_str().unwrap(), scalar_fns::ALL).unwrap();
            let conn = connect(&db).unwrap();
            if place_is_empty {
                self.made_empty = true;
                for statements in fixed_view_tables_sql() {
                    for sql in crate::sql_utils::sql_statements(statements) {
                        exec(&conn, sql);
                    }
                }
                record_signature(&db, scalar_fns::ALL).unwrap();
            }
            if self.made_empty {
                return exec(
                    &conn,
                    "INSERT OR IGNORE INTO block_raw (id, parent_id, content) VALUES
                     ('b1', 'b0', 'from the org files')",
                );
            }
            assert_eq!(dump(&db), self.rows, "an older version finds every row");
            let view = fixed_views().pop().unwrap().name;
            if view_rows(&conn)
                .unwrap()
                .iter()
                .any(|(name, _)| *name == view)
            {
                exec(&conn, &format!("DROP VIEW {view}"));
            }
            if !view_absent {
                exec(
                    &conn,
                    &format!("CREATE MATERIALIZED VIEW {view} AS SELECT id FROM block_raw"),
                );
            }
            self.written += 1;
            insert(&conn, "undo_log", 100 + self.written);
            self.rows = dump(&db);
            self.stale = true;
        }
    }

    const CLEAN: Start = Start::New {
        stop: None,
        refused: false,
    };

    /// Every start finds every row of every table, also after stops, and a
    /// start without a stop leaves nothing of an earlier one.
    fn no_start_loses_a_row(starts: &[Start]) -> Vec<Ended> {
        let mut vault = Vault::new();
        let ended = starts.iter().map(|start| vault.run(*start)).collect();
        assert_eq!(vault.run(CLEAN), Ended::Opened);
        ended
    }

    fn start() -> impl Strategy<Value = Start> {
        let cut = prop_oneof![
            Just(Cut::Built),
            Just(Cut::Closed),
            Just(Cut::Exchanged),
            Just(Cut::Readied),
            Just(Cut::Halfway),
        ];
        let fault = prop_oneof![Just(Fault::Error), Just(Fault::Crash)];
        let stop = prop_oneof![
            1 => Just(None),
            1 => Just(Some(Stop::Copying)),
            6 => (cut, fault).prop_map(|(cut, fault)| Some(Stop::At(cut, fault))),
        ];
        prop_oneof![
            3 => (stop, any::<bool>()).prop_map(|(stop, refused)| Start::New { stop, refused }),
            2 => any::<bool>().prop_map(|view_absent| Start::Old { view_absent }),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]
        #[test]
        fn no_order_of_starts_and_stops_loses_a_row(
            starts in proptest::collection::vec(start(), 1..7),
        ) {
            no_start_loses_a_row(&starts);
        }
    }

    /// After any starts and stops, a wipe of the durable state leaves nothing
    /// from which the next start could bring the rows back.
    fn a_wipe_is_final(starts: &[Start]) {
        let mut vault = Vault::new();
        for start in starts {
            vault.run(*start);
        }
        for file in TursoDurableState::new(&vault.path).durable_paths() {
            remove_file(&file).unwrap();
        }
        let db = TursoBackend::open_database(&vault.path).unwrap();
        assert!(!has_table(&connect(&db).unwrap(), "block_raw").unwrap());
        for end in [".next", ".ready", BEFORE, BEFORE_STARTED] {
            assert!(!vault.has(end), "{end} outlives the wipe");
        }
    }

    #[test]
    fn a_wipe_leaves_nothing_of_a_swap() {
        let half = Start::New {
            stop: Some(Stop::At(Cut::Halfway, Fault::Crash)),
            refused: true,
        };
        a_wipe_is_final(&[Start::Old { view_absent: true }, half]);
        proptest!(ProptestConfig::with_cases(24), |(
            starts in proptest::collection::vec(start(), 1..7),
        )| a_wipe_is_final(&starts));
    }

    /// The fixed cases of the property: every step of a swap as the place
    /// where the process ends or fails, each followed by a start of this
    /// version or of an older one first.
    #[test]
    fn a_stop_at_any_step_of_a_swap_loses_nothing() {
        let old = Start::Old { view_absent: true };
        let mut cases = vec![(Stop::Copying, false), (Stop::Copying, true)];
        for fault in [Fault::Error, Fault::Crash] {
            for (cut, refused) in [
                (Cut::Built, false),
                (Cut::Closed, false),
                (Cut::Exchanged, false),
                (Cut::Readied, true),
                (Cut::Halfway, true),
            ] {
                cases.push((Stop::At(cut, fault), refused));
            }
        }
        for (stop, refused) in cases {
            for between in [&[][..], &[old], &[old, old]] {
                let stopped = Start::New {
                    stop: Some(stop),
                    refused,
                };
                let ended = no_start_loses_a_row(&[&[old, stopped], between].concat());
                let expected = match stop {
                    Stop::Copying | Stop::At(_, Fault::Crash) => Ended::Crashed,
                    Stop::At(Cut::Halfway, _) => Ended::Failed,
                    Stop::At(..) => Ended::Opened,
                };
                assert_eq!(ended[1], expected, "{stop:?}");
            }
        }
    }

    /// Example-based: one count of starts, over both ways to swap.
    #[test]
    fn the_replaced_file_goes_at_the_second_good_start() {
        for refused in [false, true] {
            let mut vault = Vault::new();
            vault.run(Start::Old { view_absent: false });
            let start = Start::New {
                stop: None,
                refused,
            };
            for (step, left) in [
                ("the swap", Some(BEFORE)),
                ("the first good start", Some(BEFORE_STARTED)),
                ("the second good start", None),
            ] {
                assert_eq!(vault.run(start), Ended::Opened);
                for end in [BEFORE, BEFORE_STARTED] {
                    assert_eq!(vault.has(end), left == Some(end), "{end} after {step}");
                }
                if let Some(end) = left {
                    let copy = vault.folder.path().join("read.db");
                    std::fs::copy(sidecar(vault.path.to_str().unwrap(), end), &copy).unwrap();
                    let db = open_file(copy.to_str().unwrap(), scalar_fns::ALL).unwrap();
                    assert_eq!(dump(&db), vault.rows, "{end} after {step}");
                    drop(db);
                    remove(&copy).unwrap();
                }
            }
        }
    }

    /// Example-based: the check itself has its own drawn stores; this is what
    /// the open does with its answer.
    #[test]
    fn a_new_file_that_differs_never_takes_the_place() {
        let mut vault = Vault::new();
        vault.run(Start::Old { view_absent: true });
        let path = vault.path.to_str().unwrap();
        let (db, outcome) = open(
            &vault.path,
            scalar_fns::ALL,
            WhenHeld::Wait,
            &mut |done, all| {
                if done == all {
                    let db = open_file(path, scalar_fns::ALL).unwrap();
                    insert(&connect(&db).unwrap(), "undo_log", 99);
                }
            },
        )
        .unwrap();
        let [OpenChange::NotRenewed { why }] = outcome.0.as_slice() else {
            panic!("the kept file is disclosed: {outcome:?}");
        };
        assert!(why.contains("undo_log"), "{why}");
        vault.rows.get_mut("undo_log").unwrap().push(String::new());
        let held = dump(&db);
        assert_eq!(
            held["undo_log"].len(),
            vault.rows["undo_log"].len(),
            "the stored file is still the one written to"
        );
        for end in [".next", BEFORE] {
            assert!(!vault.has(end), "{end}");
        }
        make_views(&db);
        drop(db);
        vault.rows = held;
        vault.stale = false;
        vault.run(CLEAN);
        assert!(!vault.has(BEFORE), "the file is good now, so it stays");
    }
}
