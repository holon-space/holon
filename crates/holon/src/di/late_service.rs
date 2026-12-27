//! A service that is built from the services that need it.

use std::sync::Arc;
use std::sync::Weak;

use anyhow::Context as _;
use anyhow::Result;
use tokio::sync::watch;

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
const SAY_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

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
    /// The service, after a wait for its factory, however long that takes: the
    /// factory can build every view of a big database. The log says what waits.
    /// `user` names the operation there and in the error of a service that is
    /// gone.
    pub async fn get(&self, user: &str) -> Result<Arc<T>> {
        let name = std::any::type_name::<T>();
        let mut place = self.0.clone();
        let mut filled = std::pin::pin!(place.wait_for(Option::is_some));
        // The browser's main thread has no tokio timer.
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        let filled = {
            let mut waited = std::time::Duration::ZERO;
            loop {
                // ALLOW(physical_time): a log interval; a test clock may stand
                // still
                match tokio::time::timeout(SAY_EVERY, &mut filled).await {
                    Ok(filled) => break filled,
                    Err(_) => {
                        waited += SAY_EVERY;
                        tracing::warn!("{user} waits for {name} to be built, since {waited:?}");
                    }
                }
            }
        };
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

    #[tokio::test(start_paused = true)]
    async fn a_long_build_is_waited_for_and_the_log_says_who_waits_for_what() {
        let (log, _scope) = crate::core::operation_log::tests::secret_params::capture_logs();
        let place = LateService::<str>::new();
        let reference = place.reference();
        let service: Arc<str> = Arc::from("built");
        let build = async {
            tokio::time::sleep(std::time::Duration::from_secs(615)).await;
            place.fill(&service);
        };
        let (answer, ()) = tokio::join!(reference.get("move_block"), build);

        assert_eq!(&*answer.unwrap(), "built");
        let text = log.text();
        let ages: Vec<&str> = text
            .lines()
            .filter_map(|l| l.split_once("move_block waits for str to be built, since "))
            .map(|(_, age)| age)
            .collect();
        let expected: Vec<String> = (1..=20).map(|n| format!("{}s", n * 30)).collect();
        assert_eq!(ages, expected, "{text}");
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
