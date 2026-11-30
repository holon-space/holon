//! A test-provided hold on the boot's share rehydration.
//!
//! Only a test provides it; a container without one rehydrates at once. With
//! one, the boot reports that it reached the rehydration and waits there until
//! the test releases it, so a test can place the rehydration at a chosen point
//! of the boot order by events, not by time.

use std::sync::Arc;

use tokio::sync::watch;

#[derive(Clone)]
pub struct ShareRehydrationHold {
    reached: Arc<watch::Sender<bool>>,
    released: Arc<watch::Sender<bool>>,
}

impl Default for ShareRehydrationHold {
    fn default() -> Self {
        Self {
            reached: Arc::new(watch::channel(false).0),
            released: Arc::new(watch::channel(false).0),
        }
    }
}

impl ShareRehydrationHold {
    /// Returns when the boot has reached the rehydration.
    pub async fn reached(&self) {
        self.reached
            .subscribe()
            .wait_for(|r| *r)
            .await
            .expect("the hold owns its sender");
    }

    pub fn release(&self) {
        self.released.send_replace(true);
    }

    /// The boot's side: report the arrival, then wait for the release.
    pub(crate) async fn pass(&self) {
        self.reached.send_replace(true);
        self.released
            .subscribe()
            .wait_for(|r| *r)
            .await
            .expect("the hold owns its sender");
    }
}
