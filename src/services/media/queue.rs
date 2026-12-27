//! One bounded position per chat/message, even while its edit is being
//! composed. A replacement never resets the deadline of a running position.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc, watch},
    time::Instant,
};

type Key = (i64, i64);
type Version<T> = Arc<Option<T>>;
type Pending<T> = (Key, watch::Receiver<Version<T>>);
pub(super) const CAPACITY: usize = 100;
const DEADLINE: Duration = Duration::from_secs(180);

pub(super) struct Slots<T> {
    waiting: mpsc::Sender<Pending<T>>,
    incoming: AsyncMutex<mpsc::Receiver<Pending<T>>>,
    current: Mutex<HashMap<Key, watch::Sender<Version<T>>>>,
    idle: Notify,
}

pub(super) struct Ticket<T> {
    pub(super) key: Key,
    rx: watch::Receiver<Version<T>>,
    pub(super) deadline: Instant,
}

impl<T> Ticket<T> {
    pub(super) fn current(&mut self) -> Version<T> {
        self.rx.borrow_and_update().clone()
    }
    pub(super) async fn changed(&mut self) -> bool {
        self.rx.changed().await.is_ok()
    }
}

/// Dropping the edit on a failed write must also retire its own reservation.
pub(crate) struct Pause<'a, T> {
    slots: &'a Slots<T>,
    key: Key,
    token: Version<T>,
}

impl<T> Pause<'_, T> {
    pub(super) fn publish(self, job: T) -> bool {
        let map = self.slots.current.lock().expect("media queue");
        let Some(tx) = map.get(&self.key) else {
            return false;
        };
        if !Arc::ptr_eq(&tx.borrow(), &self.token) {
            return false;
        }
        tx.send_replace(Arc::new(Some(job)));
        true
    }
}
impl<T> Drop for Pause<'_, T> {
    fn drop(&mut self) {
        self.slots
            .remove_if(self.key, |tx| Arc::ptr_eq(&tx.borrow(), &self.token));
    }
}

impl<T> Slots<T> {
    pub(super) fn new() -> Self {
        let (waiting, incoming) = mpsc::channel(CAPACITY);
        Self {
            waiting,
            incoming: AsyncMutex::new(incoming),
            current: Mutex::default(),
            idle: Notify::new(),
        }
    }

    pub(super) fn submit(&self, key: Key, job: T) -> bool {
        let mut map = self.current.lock().expect("media queue");
        let version = Arc::new(Some(job));
        if let Some(tx) = map.get(&key) {
            tx.send_replace(version);
            return true;
        }
        let (tx, rx) = watch::channel(version);
        if self.waiting.try_send((key, rx)).is_err() {
            return false;
        }
        map.insert(key, tx);
        true
    }

    pub(super) fn pause(&self, key: Key) -> Option<Pause<'_, T>> {
        let map = self.current.lock().expect("media queue");
        let tx = map.get(&key)?;
        let token = Arc::new(None);
        tx.send_replace(token.clone());
        Some(Pause {
            slots: self,
            key,
            token,
        })
    }

    pub(super) fn active(&self, key: Key) -> Option<Version<T>> {
        let map = self.current.lock().expect("media queue");
        Some(map.get(&key)?.borrow().clone())
    }

    pub(super) async fn next(&self) -> Ticket<T> {
        let (key, rx) = self
            .incoming
            .lock()
            .await
            .recv()
            .await
            .expect("media inbox closed after worker shutdown");
        Ticket {
            key,
            rx,
            deadline: Instant::now() + DEADLINE,
        }
    }

    pub(super) fn owns(&self, ticket: &Ticket<T>, version: &Version<T>) -> bool {
        let map = self.current.lock().expect("media queue");
        map.get(&ticket.key)
            .is_some_and(|tx| Arc::ptr_eq(&tx.borrow(), version))
    }

    /// A worker may see an edit between returning from the final await
    /// and acquiring the registry lock.
    pub(super) fn retire(&self, ticket: &Ticket<T>, version: &Version<T>) -> bool {
        self.remove_if(ticket.key, |tx| Arc::ptr_eq(&tx.borrow(), version))
    }

    pub(super) fn expire(&self, ticket: &Ticket<T>) {
        self.remove_if(ticket.key, |tx| tx.subscribe().same_channel(&ticket.rx));
    }

    fn remove_if(&self, key: Key, check: impl FnOnce(&watch::Sender<Version<T>>) -> bool) -> bool {
        let mut map = self.current.lock().expect("media queue");
        if !map.get(&key).is_some_and(check) {
            return false;
        }
        map.remove(&key);
        if map.is_empty() {
            self.idle.notify_waiters();
        }
        true
    }

    pub(super) async fn wait_idle(&self) {
        loop {
            let done = self.idle.notified();
            if self.current.lock().expect("media queue").is_empty() {
                return;
            }
            done.await;
        }
    }

    pub(super) async fn close(&self) {
        let mut incoming = self.incoming.lock().await;
        incoming.close();
        self.current.lock().expect("media queue").clear();
        while incoming.try_recv().is_ok() {}
        self.idle.notify_waiters();
    }
}

#[cfg(test)]
mod tests;
