//! Lets a test reach the clean-up of idle watch views without a real wait.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon_api::TestClock;
use holon_api::Timings;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use tokio::sync::broadcast;

/// The idle views that the database keeps.
pub const KEPT: usize = 20;

const NEWER: &str = "watch_view_newer_";

/// An in-memory database with the limits of the app, and the clock of its
/// actor.
pub fn in_memory() -> (DbHandle, TestClock) {
    let clock = TestClock::new(0);
    let (backend, db) = TursoBackend::new_with_timings(
        TursoBackend::open_database(":memory:").expect("in-memory database"),
        broadcast::channel(1024).0,
        &Timings::default(),
        Arc::new(clock.clone()),
    )
    .expect("backend");
    // Dropping the backend would end the actor in the middle of the test.
    std::mem::forget(backend);
    (db, clock)
}

pub async fn exists(db: &DbHandle, view: &str) -> bool {
    !db.query(
        &format!("SELECT name FROM sqlite_master WHERE type='view' AND name='{view}'"),
        HashMap::new(),
    )
    .await
    .expect("look for a view")
    .is_empty()
}

/// True for a view that only [`clean_up`] made.
pub fn is_newer(view: &str) -> bool {
    view.starts_with(NEWER)
}

fn newer(n: usize) -> String {
    format!("{NEWER}{n}")
}

/// Make [`KEPT`] + 1 newer idle views over `table` and let the quiet time pass,
/// so the actor starts to drop the oldest idle views.
pub async fn start_clean_up(db: &DbHandle, clock: &TestClock, table: &str) {
    for n in 0..=KEPT {
        let select = format!("SELECT id FROM {table} WHERE id = '{n}'");
        let grant = db
            .acquire_view_lease(&newer(n), &select)
            .await
            .expect("lease a newer view");
        db.release_view_lease(&newer(n), grant);
    }
    // A round trip: the actor has noted the time of the last CREATE.
    exists(db, &newer(0)).await;
    clock.jump(Timings::default().idle_view_quiet);
}

/// [`start_clean_up`], and wait for its end. The oldest idle view goes first,
/// so when the first of the newer ones is gone the clean-up has passed each
/// view that was idle before.
pub async fn clean_up(db: &DbHandle, clock: &TestClock, table: &str) {
    start_clean_up(db, clock, table).await;
    let asked = Instant::now();
    while exists(db, &newer(0)).await {
        assert!(
            asked.elapsed() < Duration::from_secs(20),
            "the clean-up does not end: {} stays beside {KEPT} newer idle views",
            newer(0)
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}
