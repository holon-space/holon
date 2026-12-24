//! A service that is built from the services that need it.

use std::sync::Arc;
use std::sync::Weak;

use anyhow::Context as _;
use anyhow::Result;
use tokio::sync::watch;

/// It only tells a service that nobody builds from one that is slow to build.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
const BUILD_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

/// The place a container keeps for `T` until `T`'s factory ends. A part of `T`
/// takes a [`LateRef`] from it, because the finished `T` cannot exist when the
/// part is built.
pub struct LateService<T: ?Sized>(watch::Sender<Option<Weak<T>>>);

impl<T: ?Sized> LateService<T> {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(watch::Sender::new(None))
    }

    /// Called once, at the end of `T`'s factory.
    pub fn fill(&self, service: &Arc<T>) {
        let before = self.0.send_replace(Some(Arc::downgrade(service)));
        assert!(
            before.is_none(),
            "{} was built twice in one container",
            std::any::type_name::<T>()
        );
    }

    pub fn reference(&self) -> LateRef<T> {
        LateRef(self.0.subscribe())
    }
}

/// Weak on purpose: `T` owns the holder of this reference, so a strong pointer
/// would keep both alive after their container.
pub struct LateRef<T: ?Sized>(watch::Receiver<Option<Weak<T>>>);

impl<T: ?Sized> Clone for LateRef<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: ?Sized> LateRef<T> {
    /// The service, after a wait for its factory when that still runs. `user`
    /// names the operation in the error of a service that is gone or that
    /// nobody builds.
    pub async fn get(&self, user: &str) -> Result<Arc<T>> {
        let name = std::any::type_name::<T>();
        let mut place = self.0.clone();
        let filled = place.wait_for(Option::is_some);
        // The browser's main thread has no tokio timer.
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        // ALLOW(physical_time): a hang guard; a test clock may stand still
        let filled = tokio::time::timeout(BUILD_LIMIT, filled)
            .await
            .with_context(|| {
                format!("{user}: nothing built {name} in this container within {BUILD_LIMIT:?}")
            })?;
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        let filled = filled.await;
        let service = filled
            .with_context(|| format!("{user}: the container ended before it built {name}"))?
            .clone()
            .expect("the wait ends on a filled place");
        service
            .upgrade()
            .with_context(|| format!("{user}: {name} is gone, its session has ended"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Not property-based: the place has four states and each has its test line.

    #[tokio::test]
    async fn a_reference_answers_for_each_state_of_its_place() {
        let place = LateService::<str>::new();
        let early = place.reference();
        let waiting = tokio::spawn({
            let early = early.clone();
            async move { early.get("early").await.map(|s| s.to_string()) }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished(), "an unfilled place has no answer");

        let service: Arc<str> = Arc::from("built");
        place.fill(&service);
        assert_eq!(waiting.await.unwrap().unwrap(), "built");
        assert_eq!(Arc::strong_count(&service), 1, "the place owns nothing");

        drop(place);
        assert_eq!(&*early.get("late").await.unwrap(), "built");

        drop(service);
        let gone = early.get("move_block").await.unwrap_err().to_string();
        assert!(gone.starts_with("move_block: "), "{gone}");
    }

    #[tokio::test]
    async fn a_container_that_ends_unbuilt_releases_the_waiting_operation() {
        let place = LateService::<str>::new();
        let reference = place.reference();
        drop(place);
        let error = reference.get("declare_type").await.unwrap_err();
        assert!(error.to_string().starts_with("declare_type: "), "{error}");
    }
}
