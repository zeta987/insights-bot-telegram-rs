//! Keeps one connection for deleted-message checks up in the background.
//!
//! One owner task connects, drives the connection and reconnects with a
//! backoff. Only fixed labels are logged, never errors or panic payloads.
use super::{Rpc, VerifyError};
use futures::FutureExt;
use std::{
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{Instant, sleep, timeout},
};

const MIN_RECONNECT_DELAY: Duration = Duration::from_secs(5);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(5 * 60);
/// A connection that lasted this long was healthy, so the backoff starts over.
const HEALTHY_RUN: Duration = Duration::from_secs(5 * 60);
/// How long after the start callers may wait for the first connection.
const INITIAL_CONNECT_WAIT: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const FORGET_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a connection ended, classified by the connector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Disconnect {
    Transient,
    Revoked,
    WrongAccount,
    FloodWait(Duration),
    Migrate(i32),
}

impl Disconnect {
    fn reason(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Revoked => "revoked",
            Self::WrongAccount => "wrong_account",
            Self::FloodWait(_) => "flood_wait",
            Self::Migrate(_) => "migrate",
        }
    }
}

/// A logged-in connection. It lives as long as `driver`, which the session
/// polls until it resolves or drops to disconnect.
pub(super) struct Active {
    pub rpc: Arc<dyn Rpc>,
    pub driver: Pin<Box<dyn Future<Output = Disconnect> + Send + 'static>>,
}

#[async_trait::async_trait]
pub(super) trait Connector: Send + Sync {
    /// Connects and logs in. Dropping the future abandons the attempt.
    async fn connect(&self) -> Result<Active, Disconnect>;
    /// Forgets the stored login, and with `full` everything else stored for
    /// the account too.
    async fn forget(&self, full: bool) -> Result<(), VerifyError>;
}

enum State {
    /// No first result yet; callers wait. Never entered again once left.
    Waiting,
    Down,
    Up(Arc<dyn Rpc>),
    /// Final.
    Stopped,
}

pub(super) struct Session {
    connector: Arc<dyn Connector>,
    state: Arc<watch::Sender<State>>,
    /// The owner task holds the only receiver, so this closes when it ends.
    owner: watch::Sender<()>,
    started: AtomicBool,
}

impl Session {
    pub(super) fn new(connector: Arc<dyn Connector>) -> Self {
        Self {
            connector,
            state: Arc::new(watch::Sender::new(State::Waiting)),
            owner: watch::Sender::new(()),
            started: AtomicBool::new(false),
        }
    }

    /// Starts connecting in the background. Only the first call counts, and a
    /// stopped session stays stopped. Must be called within a Tokio runtime.
    pub(super) fn start(&self) {
        if self.started.swap(true, Ordering::Relaxed) {
            return;
        }
        let connector = Arc::clone(&self.connector);
        let state = Arc::clone(&self.state);
        let alive = self.owner.subscribe();
        tokio::spawn(async move {
            let _alive = alive;
            tokio::join!(limit_initial_wait(&state), run(connector.as_ref(), &state));
        });
    }

    /// Disconnects for good and releases all waiting callers. A cleanup that
    /// outlasts the stop timeout finishes in the background.
    pub(super) async fn stop(&self) {
        self.state.send_replace(State::Stopped);
        if timeout(STOP_TIMEOUT, self.owner.closed()).await.is_err() {
            tracing::warn!(target: "mtproto", "message verifier session did not stop in time");
        }
    }

    /// Returns the current connection. Waits only until the first connection
    /// attempt settles; the caller applies its own deadline.
    pub(super) async fn connection(&self) -> Result<Arc<dyn Rpc>, VerifyError> {
        until(&self.state, |state| !matches!(state, State::Waiting)).await;
        match &*self.state.borrow() {
            State::Up(rpc) => Ok(Arc::clone(rpc)),
            _ => Err(VerifyError::Unavailable),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.state.send_replace(State::Stopped);
    }
}

async fn until(state: &watch::Sender<State>, reached: fn(&State) -> bool) {
    let mut changes = state.subscribe();
    // This cannot fail: `state` keeps the channel open.
    let _ = changes.wait_for(reached).await;
}

/// Replaces the state unless the session was stopped.
fn publish(state: &watch::Sender<State>, mut next: State) {
    // Swapping drops the previous connection after the lock is released.
    state.send_if_modified(|current| {
        let running = !matches!(current, State::Stopped);
        if running {
            std::mem::swap(current, &mut next);
        }
        running
    });
}

/// Ends the initial wait on time, leaving a slow first attempt running.
async fn limit_initial_wait(state: &watch::Sender<State>) {
    let settled = until(state, |state| !matches!(state, State::Waiting));
    if timeout(INITIAL_CONNECT_WAIT, settled).await.is_err() {
        state.send_if_modified(|current| {
            let waiting = matches!(current, State::Waiting);
            if waiting {
                *current = State::Down;
            }
            waiting
        });
    }
}

async fn run(connector: &dyn Connector, state: &watch::Sender<State>) {
    let mut base = MIN_RECONNECT_DELAY;
    loop {
        let began = Instant::now();
        // Whichever branch wins, the connection is dropped before going on.
        let (fault, reason) = tokio::select! {
            biased;
            () = until(state, |state| matches!(state, State::Stopped)) => return,
            ended = AssertUnwindSafe(serve(connector, state)).catch_unwind() => match ended {
                Ok(fault) => (fault, fault.reason()),
                Err(_) => (Disconnect::Transient, "panic"),
            },
        };
        publish(state, State::Down);

        // Not cut short by stop(), or an unusable login would stay stored.
        match fault {
            Disconnect::Revoked => forget(connector, false).await,
            Disconnect::WrongAccount => forget(connector, true).await,
            _ => {}
        }
        if matches!(*state.borrow(), State::Stopped) {
            return;
        }

        if began.elapsed() >= HEALTHY_RUN {
            base = MIN_RECONNECT_DELAY;
        }
        let wait = reconnect_wait(base, fault);
        tracing::warn!(target: "mtproto",
            reason,
            retry_in_secs = wait.as_secs(),
            "message verifier session disconnected, reconnecting later"
        );
        tokio::select! {
            biased;
            () = until(state, |state| matches!(state, State::Stopped)) => return,
            () = sleep(wait) => {}
        }
        base = (base * 2).min(MAX_RECONNECT_DELAY);
    }
}

/// Runs one connection until it ends.
async fn serve(connector: &dyn Connector, state: &watch::Sender<State>) -> Disconnect {
    match connector.connect().await {
        Ok(Active { rpc, driver }) => {
            publish(state, State::Up(rpc));
            driver.await
        }
        Err(fault) => fault,
    }
}

async fn forget(connector: &dyn Connector, full: bool) {
    let wipe = async { timeout(FORGET_TIMEOUT, connector.forget(full)).await };
    let result = AssertUnwindSafe(wipe).catch_unwind().await;
    if !matches!(result, Ok(Ok(Ok(())))) {
        tracing::warn!(target: "mtproto", full, "failed to forget the stored message verifier session");
    }
}

/// The backoff, or longer if a flood wait asks for at least as much.
fn reconnect_wait(base: Duration, fault: Disconnect) -> Duration {
    match fault {
        Disconnect::FloodWait(asked) if asked >= base => {
            asked.saturating_add(Duration::from_secs(1))
        }
        _ => base,
    }
}

#[cfg(test)]
mod tests;
