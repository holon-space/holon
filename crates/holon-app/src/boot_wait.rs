//! The wait of a frontend for its boot.

use std::future::Future;
use std::time::Duration;

use crate::BootComponent;
use crate::BootError;
use crate::BootStage;

pub async fn finish_boot(
    limit: Duration,
    boot: impl Future<Output = Result<(), fluxdi::Error>>,
) -> Result<(), BootError> {
    match tokio::time::timeout(limit, boot).await {
        Err(_) => Err(BootError::new(
            BootComponent::Session,
            BootStage::SessionResolve,
            anyhow::anyhow!("Bootstrap timed out after {limit:?}"),
        )),
        Ok(Err(e)) => Err(BootError::from_bootstrap_error(e)),
        Ok(Ok(())) => {
            tracing::info!("Session ready");
            Ok(())
        }
    }
}
