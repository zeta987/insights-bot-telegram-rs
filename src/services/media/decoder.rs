//! Keep blocking work in the shutdown set even if its request times out.
use anyhow::{Context, Result};
use std::sync::{Arc, Mutex};
use tokio::{
    sync::{Semaphore, oneshot},
    task::JoinSet,
};

pub(crate) struct Decoder {
    slots: Arc<Semaphore>,
    running: Mutex<JoinSet<()>>,
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(super::WORKERS)),
            running: Mutex::new(JoinSet::new()),
        }
    }
}

impl Decoder {
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        let slot = self.slots.clone().acquire_owned().await?;
        let (tx, rx) = oneshot::channel();
        {
            let mut running = self.running.lock().expect("decoder jobs");
            anyhow::ensure!(!self.slots.is_closed(), "media decoder has stopped");
            while running.try_join_next().is_some() {}
            running.spawn_blocking(move || {
                // A timeout can drop rx, but cannot preempt a running decoder.
                let _slot = slot;
                if !tx.is_closed() {
                    let _ = tx.send(work());
                }
            });
        }
        rx.await.context("media processing failed")
    }

    pub(crate) async fn shutdown(&self) {
        self.slots.close();
        let mut running = std::mem::take(&mut *self.running.lock().expect("decoder jobs"));
        running.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::Decoder;
    use std::{
        sync::{Arc, Barrier},
        time::Duration,
    };
    use tokio::sync::oneshot;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_retains_both_decoder_slots_and_drains_running_work() {
        let decoder = Arc::new(Decoder::default());
        let barrier = Arc::new(Barrier::new(3));
        for _ in 0..2 {
            let (tx, rx) = oneshot::channel();
            let worker = decoder.clone();
            let release = barrier.clone();
            let task = tokio::spawn(async move {
                worker
                    .run(move || {
                        tx.send(()).unwrap();
                        release.wait();
                    })
                    .await
            });
            rx.await.unwrap();
            task.abort();
            assert!(task.await.is_err());
        }
        let blocked = tokio::time::timeout(Duration::from_millis(50), decoder.run(|| 7)).await;
        let mut drain = Box::pin(decoder.shutdown());
        let waiting = tokio::time::timeout(Duration::from_millis(50), &mut drain).await;
        barrier.wait();
        assert!(blocked.is_err(), "abandoned work must not free a slot");
        assert!(
            waiting.is_err(),
            "shutdown returned before the blocking tasks finished"
        );
        tokio::time::timeout(Duration::from_secs(3), drain)
            .await
            .unwrap();
        assert!(decoder.run(|| 5).await.is_err());
    }
    #[tokio::test]
    async fn decoder_does_not_run_work_on_the_async_executor() {
        let current = std::thread::current().id();
        let decoder = Decoder::default();
        assert_ne!(
            decoder.run(|| std::thread::current().id()).await.unwrap(),
            current
        );
        decoder.shutdown().await;
    }
}
