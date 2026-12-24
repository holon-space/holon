//! Who still has the database of a session open.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;

use anyhow::Result;
use turso_core::Database;

/// How long an ended session may take to let go of its database when the same
/// process opens the file again.
pub const FREE_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);
/// The last owner tells nobody that it goes, so the wait looks again and again.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
const LOOK_EVERY: std::time::Duration = std::time::Duration::from_millis(10);

/// The database that a container opened, seen without keeping it open.
#[derive(Clone)]
pub struct SessionDatabase {
    path: PathBuf,
    open: Weak<Database>,
}

impl SessionDatabase {
    pub fn new(path: PathBuf, database: &Arc<Database>) -> Self {
        Self {
            path,
            open: Arc::downgrade(database),
        }
    }

    /// How many strong pointers keep the database open in this process.
    pub fn owners(&self) -> usize {
        self.open.strong_count()
    }

    /// Call it after the session ended and its container is dropped. While an
    /// owner is left, the next open of the file in this process gets the same
    /// object and does not read the file, so that is an error.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub async fn freed(&self, within: std::time::Duration) -> Result<()> {
        let gone = async {
            while self.owners() > 0 {
                // ALLOW(physical_time): it looks for real tasks to end
                tokio::time::sleep(LOOK_EVERY).await;
            }
        };
        // ALLOW(physical_time): a hang guard; a test clock may stand still
        tokio::time::timeout(within, gone).await.map_err(|_| {
            anyhow::anyhow!(
                "{} owner(s) of the database {} {within:?} after the end of its session, \
                 expected 0",
                self.owners(),
                self.path.display()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::turso::TursoBackend;

    // Not property-based: a database has an owner at the limit or it has none.
    #[tokio::test(start_paused = true)]
    async fn a_database_is_freed_by_its_last_owner_and_a_kept_one_is_an_error() {
        let path = PathBuf::from(":memory:");
        let database = TursoBackend::open_database(&path).expect("open");
        let second_owner = database.clone();
        let session = SessionDatabase::new(path, &database);

        let kept = session
            .freed(FREE_WITHIN)
            .await
            .expect_err("two owners")
            .to_string();
        assert!(
            kept.starts_with("2 owner(s) of the database :memory: "),
            "{kept}"
        );

        drop(database);
        tokio::spawn(async move {
            tokio::time::sleep(FREE_WITHIN / 2).await;
            drop(second_owner);
        });
        session
            .freed(FREE_WITHIN)
            .await
            .expect("the last owner goes in the limit");
    }
}
