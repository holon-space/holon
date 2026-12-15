//! Changes to the store of an app that is stopped.

use holon_api::EntityUri;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_integration_tests::TestEnvironment;
use holon_turso::turso::ConnectOpts;
use holon_turso::turso::TursoBackend;

/// The merge bases of the vault files.
pub fn bases(app: &TestEnvironment) -> BaseSidecars {
    BaseSidecars::new(app.org_root(), app.org_fs.clone())
}

/// Leaves the row of `file`, the file of the page `own-notes`, with or without
/// a merge base. Only while Holon is stopped: its stop records the base of a
/// file with an open edit again.
pub async fn keep_base(app: &TestEnvironment, file: &str, based: bool) {
    let recorded = {
        let db =
            TursoBackend::open_database(app.temp_path().join("test.db")).expect("open the store");
        let store = db.connect(ConnectOpts::new()).expect("connect");
        if !based {
            store
                .execute(format!(
                    "UPDATE file SET base_hash = '' WHERE name = '{file}'"
                ))
                .expect("take the base away");
        }
        let found = format!(
            "SELECT base_hash FROM file WHERE name = '{file}' AND document_id = 'own-notes'"
        );
        let found = store
            .prepare(&found)
            .and_then(|mut rows| rows.run_collect_rows())
            .expect("read the row");
        assert_eq!(found.len(), 1, "{file}");
        found[0][0].to_string()
    };
    let base = bases(app)
        .get(&EntityUri::file(file), &recorded)
        .await
        .expect("read the base");
    assert_eq!(
        base.is_some(),
        based,
        "{file}: the row records {recorded:?}"
    );
}

/// Lets the row of `file` record the page `own-notes` and the content
/// `content_hash`. A merge base that the row has stays.
pub fn record_page(app: &TestEnvironment, file: &str, content_hash: &str) {
    let db = TursoBackend::open_database(app.temp_path().join("test.db")).expect("open the store");
    let store = db.connect(ConnectOpts::new()).expect("connect");
    let row = EntityUri::file(file);
    for sql in [
        format!(
            "INSERT OR IGNORE INTO file \
             (id, name, parent_id, document_id, content_hash, base_hash) \
             VALUES ('{row}', '{file}', '.', 'own-notes', '{content_hash}', '')"
        ),
        format!(
            "UPDATE file SET document_id = 'own-notes', content_hash = '{content_hash}' \
             WHERE id = '{row}'"
        ),
    ] {
        store
            .execute(&sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    }
}
