//! The wait of a frontend for its boot.

use std::future::Future;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use crate::BootError;

pub const SAY_EVERY: Duration = Duration::from_secs(30);

/// Waits until `boot` ends, however long that takes: one database statement can
/// run for minutes without a sign. Every `say_every` the log says that the
/// start still runs and which database command it waits for.
pub async fn finish_boot(
    say_every: Duration,
    boot: impl Future<Output = Result<(), fluxdi::Error>>,
) -> Result<(), BootError> {
    let started = Instant::now();
    let (_booting, ended) = mpsc::channel::<()>();
    // Its own thread: opening the database blocks the thread that polls `boot`.
    std::thread::spawn(move || {
        while ended.recv_timeout(say_every) == Err(mpsc::RecvTimeoutError::Timeout) {
            let commands = holon_turso::running_commands();
            tracing::info!(
                "The start still runs, since {} s; {}",
                started.elapsed().as_secs(),
                if commands.is_empty() {
                    "no database command runs".to_string()
                } else {
                    format!("the database runs {}", commands.join(", "))
                }
            );
        }
    });
    boot.await.map_err(BootError::from_bootstrap_error)?;
    tracing::info!("Session ready");
    Ok(())
}
