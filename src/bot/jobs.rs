//! Long operations outlive a single update but always finish before database shutdown.
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::oneshot, task::JoinSet};

#[derive(Clone)]
pub struct BackgroundJobs(Arc<Mutex<Option<JoinSet<()>>>>);

impl Default for BackgroundJobs {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Some(JoinSet::new()))))
    }
}

impl BackgroundJobs {
    /// A dropped completion receiver does not detach the job from its owner.
    pub fn spawn(
        &self,
        work: impl Future<Output = ()> + Send + 'static,
    ) -> Option<oneshot::Receiver<()>> {
        let mut state = self.0.lock().expect("background job registry");
        let jobs = state.as_mut()?;
        while let Some(result) = jobs.try_join_next() {
            if result.is_err() {
                tracing::error!("background task failed");
            }
        }
        let (done, completion) = oneshot::channel();
        jobs.spawn(async move {
            work.await;
            let _ = done.send(());
        });
        Some(completion)
    }

    /// Stop accepting new work and wait for accepted jobs. The deadline
    /// bounds a stuck network operation, then we await actual cancellation.
    pub async fn drain(&self) {
        self.drain_for(Duration::from_secs(30)).await;
    }

    async fn drain_for(&self, budget: Duration) {
        let jobs = self.0.lock().expect("background job registry").take();
        let Some(mut jobs) = jobs else {
            return;
        };
        if tokio::time::timeout(budget, async {
            while let Some(result) = jobs.join_next().await {
                if result.is_err() {
                    tracing::error!("background task failed");
                }
            }
        })
        .await
        .is_err()
        {
            tracing::warn!(
                remaining = jobs.len(),
                "cancelling background jobs at shutdown deadline"
            );
            jobs.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dropped_completion_stays_in_the_registry_and_drain_closes_admission() {
        let jobs = BackgroundJobs::default();
        let (done, finished) = oneshot::channel();
        drop(jobs.spawn(async move {
            let _ = done.send(17);
        }));
        jobs.drain().await;
        assert_eq!(finished.await.unwrap(), 17);
        assert!(jobs.spawn(async {}).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_cancels_and_joins_stuck_work() {
        let jobs = BackgroundJobs::default();
        let (ready, entered) = oneshot::channel();
        let completion = jobs
            .spawn(async move {
                let _ = ready.send(());
                std::future::pending::<()>().await;
            })
            .unwrap();
        entered.await.unwrap();
        jobs.drain_for(Duration::from_secs(3)).await;
        assert!(completion.await.is_err());
    }
}
