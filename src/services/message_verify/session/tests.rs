//! Connection lifecycle tests. Every connector call, driver and cleanup is
//! answered by the test through a channel of its own. The paused clock only
//! moves once all tasks are idle, so waits are exact and never race the session.
use super::*;
use crate::services::message_verify::{AccessHash, ChannelInfo, MessagePage, Rpc, VerifyError};
use std::{future::pending, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, timeout},
};

/// Bounds every wait in virtual time; longer than any delay under test.
const LIMIT: Duration = Duration::from_secs(3600);
const TICK: Duration = Duration::from_millis(1);

const fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

enum Outcome<T> {
    Return(T),
    Panic,
}

/// An operation whose control channel was dropped never completes.
async fn resolve<T>(outcome: Option<Outcome<T>>) -> T {
    match outcome {
        Some(Outcome::Return(value)) => value,
        Some(Outcome::Panic) => panic!("synthetic panic"),
        None => pending().await,
    }
}

fn answer<T>(reply: oneshot::Sender<Outcome<T>>, outcome: Outcome<T>) {
    assert!(reply.send(outcome).is_ok(), "the operation was dropped");
}

/// Identifies its connection through the channel it reports.
struct TaggedRpc(i64);

#[async_trait::async_trait]
impl Rpc for TaggedRpc {
    async fn get_channels(&self, _: i64, _: AccessHash) -> Result<Vec<ChannelInfo>, VerifyError> {
        Ok(vec![ChannelInfo::Forbidden(self.0)])
    }

    async fn get_channel_messages(
        &self,
        _: i64,
        _: AccessHash,
        _: &[i32],
    ) -> Result<MessagePage, VerifyError> {
        Ok(MessagePage::NotModified)
    }

    async fn get_messages(&self, _: &[i32]) -> Result<MessagePage, VerifyError> {
        Ok(MessagePage::NotModified)
    }
}

struct Attempt {
    at: Instant,
    reply: oneshot::Sender<Outcome<Result<Active, Disconnect>>>,
}

impl Attempt {
    fn serve(self, tag: i64) -> Link {
        let (end, mut ended) = mpsc::unbounded_channel();
        let active = Active {
            rpc: Arc::new(TaggedRpc(tag)),
            driver: Box::pin(async move { resolve(ended.recv().await).await }),
        };
        answer(self.reply, Outcome::Return(Ok(active)));
        Link(end)
    }
}

/// Controls the driver of one connection.
struct Link(mpsc::UnboundedSender<Outcome<Disconnect>>);

impl Link {
    fn end(&self, outcome: Outcome<Disconnect>) {
        assert!(self.0.send(outcome).is_ok(), "the driver was dropped");
    }

    fn is_dropped(&self) -> bool {
        self.0.is_closed()
    }
}

struct Wipe {
    full: bool,
    reply: oneshot::Sender<Outcome<Result<(), VerifyError>>>,
}

enum Event {
    Connect(Attempt),
    Forget(Wipe),
}

struct FakeConnector(mpsc::UnboundedSender<Event>);

#[async_trait::async_trait]
impl Connector for FakeConnector {
    async fn connect(&self) -> Result<Active, Disconnect> {
        let (reply, outcome) = oneshot::channel();
        let at = Instant::now();
        let _ = self.0.send(Event::Connect(Attempt { at, reply }));
        resolve(outcome.await.ok()).await
    }

    async fn forget(&self, full: bool) -> Result<(), VerifyError> {
        let (reply, outcome) = oneshot::channel();
        let _ = self.0.send(Event::Forget(Wipe { full, reply }));
        resolve(outcome.await.ok()).await
    }
}

/// Connector calls in the order the session made them.
struct Events(mpsc::UnboundedReceiver<Event>);

impl Events {
    async fn next(&mut self) -> Event {
        timeout(LIMIT, self.0.recv())
            .await
            .expect("the session never called the connector")
            .expect("the session dropped the connector")
    }

    async fn connect(&mut self) -> Attempt {
        match self.next().await {
            Event::Connect(attempt) => attempt,
            Event::Forget(_) => panic!("expected a connection attempt, got a wipe"),
        }
    }

    async fn forget(&mut self) -> Wipe {
        match self.next().await {
            Event::Forget(wipe) => wipe,
            Event::Connect(_) => panic!("expected a wipe, got a connection attempt"),
        }
    }

    /// Lets `duration` pass, and with it all work that is ready before then,
    /// during which the session must not call the connector.
    async fn quiet_for(&mut self, duration: Duration) {
        if let Ok(Some(_)) = timeout(duration, self.0.recv()).await {
            panic!("unexpected connector call");
        }
    }
}

fn setup() -> (Session, Events) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let session = Session::new(Arc::new(FakeConnector(sender)));
    (session, Events(receiver))
}

/// A started session whose first connection is published with tag 1.
async fn connected() -> (Session, Events, Link) {
    let (session, mut events) = setup();
    session.start();
    let link = events.connect().await.serve(1);
    assert_eq!(tag(&session).await, Ok(1));
    (session, events, link)
}

/// A session whose first connection just ended with `fault`, either once it
/// was published or while it was still logging in.
async fn disconnected(fault: Disconnect, published: bool) -> (Session, Events) {
    if published {
        let (session, events, link) = connected().await;
        link.end(Outcome::Return(fault));
        return (session, events);
    }
    let (session, mut events) = setup();
    session.start();
    let attempt = events.connect().await;
    answer(attempt.reply, Outcome::Return(Err(fault)));
    (session, events)
}

/// The tag of the connection a caller gets.
async fn tag(session: &Session) -> Result<i64, VerifyError> {
    let rpc = timeout(LIMIT, session.connection())
        .await
        .expect("connection() never settled")?;
    match rpc.get_channels(0, AccessHash(0)).await?.as_slice() {
        [ChannelInfo::Forbidden(tag)] => Ok(*tag),
        other => panic!("unexpected channels: {other:?}"),
    }
}

async fn assert_down(session: &Session) {
    let asked = Instant::now();
    assert_eq!(tag(session).await, Err(VerifyError::Unavailable));
    assert_eq!(asked.elapsed(), Duration::ZERO, "the caller had to wait");
}

async fn stop(session: &Session) {
    timeout(LIMIT, session.stop())
        .await
        .expect("stop() never returned");
}

async fn assert_stopped(session: &Session, events: &mut Events) {
    assert_down(session).await;
    events.quiet_for(LIMIT).await;
    assert_down(session).await;
}

async fn serve_and_check(
    session: &Session,
    events: &mut Events,
    attempt: Attempt,
    expected: i64,
) -> Link {
    let link = attempt.serve(expected);
    events.quiet_for(TICK).await;
    assert_eq!(tag(session).await, Ok(expected));
    link
}

#[tokio::test(start_paused = true)]
async fn calls_before_start_wait_for_the_first_connection() {
    let (session, mut events) = setup();
    // The 20s initial wait must not begin before start().
    assert!(timeout(secs(30), session.connection()).await.is_err());

    let (found, _link) = tokio::join!(tag(&session), async {
        events.quiet_for(TICK).await;
        session.start();
        events.connect().await.serve(1)
    });
    assert_eq!(found, Ok(1));
}

#[tokio::test(start_paused = true)]
async fn stop_before_start_releases_waiters_for_good() {
    let (session, mut events) = setup();
    let began = Instant::now();
    let (found, ()) = tokio::join!(tag(&session), async {
        events.quiet_for(TICK).await;
        stop(&session).await;
    });
    assert_eq!(found, Err(VerifyError::Unavailable));
    assert_eq!(began.elapsed(), TICK);

    session.start();
    assert_stopped(&session, &mut events).await;
}

#[tokio::test(start_paused = true)]
async fn the_initial_wait_ends_after_twenty_seconds_but_the_attempt_goes_on() {
    let (session, mut events) = setup();
    events.quiet_for(secs(30)).await;
    let began = Instant::now();
    session.start();
    let attempt = events.connect().await;
    assert_eq!(attempt.at, began);

    // A shorter caller deadline ends only that call.
    assert!(timeout(secs(3), session.connection()).await.is_err());
    assert_eq!(began.elapsed(), secs(3));

    assert_eq!(tag(&session).await, Err(VerifyError::Unavailable));
    assert_eq!(began.elapsed(), secs(20));
    assert_down(&session).await;

    // The slow attempt is neither dropped nor repeated, and still counts.
    events.quiet_for(secs(60)).await;
    serve_and_check(&session, &mut events, attempt, 1).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_or_panicking_first_attempt_releases_waiters_and_is_retried() {
    for outcome in [Outcome::Return(Err(Disconnect::Transient)), Outcome::Panic] {
        let (session, mut events) = setup();
        session.start();
        let attempt = events.connect().await;
        let began = attempt.at;
        let (first, second, ()) = tokio::join!(tag(&session), tag(&session), async {
            events.quiet_for(TICK).await;
            answer(attempt.reply, outcome);
        });
        assert_eq!(first, Err(VerifyError::Unavailable));
        assert_eq!(second, Err(VerifyError::Unavailable));
        assert_eq!(began.elapsed(), TICK);

        let retry = events.connect().await;
        assert_eq!(retry.at - began, TICK + secs(5));
        // Only the first attempt is worth waiting for.
        assert_down(&session).await;
        serve_and_check(&session, &mut events, retry, 2).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_connection_is_replaced_and_cannot_end_its_successor() {
    for outcome in [Outcome::Return(Disconnect::Transient), Outcome::Panic] {
        let (session, mut events, first) = connected().await;
        let lost_at = Instant::now();
        first.end(outcome);
        events.quiet_for(TICK).await;
        assert_down(&session).await;

        let retry = events.connect().await;
        assert_eq!(retry.at - lost_at, secs(5));
        let second = serve_and_check(&session, &mut events, retry, 2).await;

        // A late fault of the first connection has nowhere to go.
        let late = Outcome::Return(Disconnect::Revoked);
        assert!(first.0.send(late).is_err());
        events.quiet_for(LIMIT).await;
        assert_eq!(tag(&session).await, Ok(2));
        assert!(!second.is_dropped());
    }
}

#[tokio::test(start_paused = true)]
async fn an_unusable_session_is_wiped_before_the_next_login() {
    for (fault, full) in [
        (Disconnect::Revoked, false),
        (Disconnect::WrongAccount, true),
    ] {
        for published in [false, true] {
            let (session, mut events) = disconnected(fault, published).await;
            let wipe = events.forget().await;
            assert_eq!(wipe.full, full, "{fault:?}, published: {published}");
            if published {
                assert_down(&session).await;
            }

            // The backoff only starts once the wipe is done.
            events.quiet_for(secs(3)).await;
            let wiped_at = Instant::now();
            answer(wipe.reply, Outcome::Return(Ok(())));
            let retry = events.connect().await;
            assert_eq!(retry.at - wiped_at, secs(5));
            serve_and_check(&session, &mut events, retry, 2).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn other_faults_keep_the_stored_session() {
    for fault in [
        Disconnect::Transient,
        Disconnect::FloodWait(secs(1)),
        Disconnect::Migrate(2),
    ] {
        for published in [false, true] {
            let (_session, mut events) = disconnected(fault, published).await;
            let lost_at = Instant::now();
            // connect() rejects a wipe in between.
            let retry = events.connect().await;
            assert_eq!(
                retry.at - lost_at,
                secs(5),
                "{fault:?}, published: {published}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_or_stuck_wipe_does_not_prevent_reconnecting() {
    for (outcome, wipe_time) in [
        (
            Some(Outcome::Return(Err(VerifyError::Unavailable))),
            Duration::ZERO,
        ),
        (Some(Outcome::Panic), Duration::ZERO),
        (None, secs(10)),
    ] {
        let (session, mut events) = disconnected(Disconnect::Revoked, true).await;
        let wipe = events.forget().await;
        let began = Instant::now();
        // Without an answer the wipe hangs until the session gives up on it.
        if let Some(outcome) = outcome {
            answer(wipe.reply, outcome);
        }
        let retry = events.connect().await;
        assert_eq!(retry.at - began, wipe_time + secs(5));
        serve_and_check(&session, &mut events, retry, 2).await;
    }
}

#[tokio::test(start_paused = true)]
async fn stop_waits_for_a_wipe_that_finishes_in_time() {
    let (session, mut events) = disconnected(Disconnect::Revoked, true).await;
    let wipe = events.forget().await;
    let began = Instant::now();
    tokio::join!(stop(&session), async {
        events.quiet_for(secs(2)).await;
        answer(wipe.reply, Outcome::Return(Ok(())));
    });
    assert_eq!(began.elapsed(), secs(2));
    assert_stopped(&session, &mut events).await;
}

#[tokio::test(start_paused = true)]
async fn stop_gives_up_after_five_seconds_while_the_wipe_keeps_its_ten() {
    let (session, mut events) = disconnected(Disconnect::Revoked, true).await;
    let mut wipe = events.forget().await;
    let began = Instant::now();
    stop(&session).await;
    assert_eq!(began.elapsed(), secs(5));
    assert_down(&session).await;

    assert!(!wipe.reply.is_closed(), "stop() cut the wipe short");
    timeout(LIMIT, wipe.reply.closed())
        .await
        .expect("the wipe has no time limit");
    assert_eq!(began.elapsed(), secs(10));
    assert_stopped(&session, &mut events).await;
}

#[tokio::test(start_paused = true)]
async fn stop_drops_a_pending_attempt_and_releases_waiters() {
    let (session, mut events) = setup();
    session.start();
    let attempt = events.connect().await;
    let (found, ()) = tokio::join!(tag(&session), async {
        events.quiet_for(TICK).await;
        stop(&session).await;
    });
    assert_eq!(found, Err(VerifyError::Unavailable));
    assert_eq!(attempt.at.elapsed(), TICK);
    assert!(attempt.reply.is_closed(), "a late result has nowhere to go");
    assert_stopped(&session, &mut events).await;
}

#[tokio::test(start_paused = true)]
async fn stop_discards_a_connection_that_arrives_with_it() {
    let (session, mut events) = setup();
    session.start();
    // The session task cannot see the connection before stop() is called.
    let link = events.connect().await.serve(1);
    stop(&session).await;
    assert!(link.is_dropped());
    assert_stopped(&session, &mut events).await;
}

#[tokio::test(start_paused = true)]
async fn stop_drops_the_active_connection() {
    let (session, mut events, link) = connected().await;
    let began = Instant::now();
    stop(&session).await;
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert!(link.is_dropped());
    assert_stopped(&session, &mut events).await;
}

#[tokio::test(start_paused = true)]
async fn stop_interrupts_the_backoff_and_can_be_repeated() {
    let (session, mut events) = disconnected(Disconnect::Transient, true).await;
    events.quiet_for(secs(1)).await;
    let began = Instant::now();
    stop(&session).await;
    stop(&session).await;
    assert_eq!(began.elapsed(), Duration::ZERO);
    assert_stopped(&session, &mut events).await;
}

#[tokio::test(start_paused = true)]
async fn the_backoff_doubles_to_five_minutes_and_resets_after_a_healthy_run() {
    let (session, mut events) = setup();
    session.start();
    let mut attempt = events.connect().await;
    for wait in [5, 10, 20, 40, 80, 160, 300, 300] {
        let failed_at = attempt.at;
        answer(attempt.reply, Outcome::Return(Err(Disconnect::Transient)));
        attempt = events.connect().await;
        assert_eq!(attempt.at - failed_at, secs(wait));
    }

    for (run, wait) in [
        (secs(300) - TICK, 300),
        (secs(300), 5),
        (Duration::ZERO, 10),
    ] {
        let link = attempt.serve(1);
        events.quiet_for(run).await;
        let lost_at = Instant::now();
        link.end(Outcome::Return(Disconnect::Transient));
        attempt = events.connect().await;
        assert_eq!(attempt.at - lost_at, secs(wait), "after running {run:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_flood_wait_extends_one_delay_without_changing_the_backoff() {
    let (session, mut events) = setup();
    session.start();
    let mut attempt = events.connect().await;
    // The backoff behind these waits is 5s, 10s, 20s and 40s.
    for (fault, wait) in [
        (Disconnect::FloodWait(secs(30)), 31),
        (Disconnect::Transient, 10),
        (Disconnect::FloodWait(secs(20)), 21),
        (Disconnect::FloodWait(secs(39)), 40),
    ] {
        let failed_at = attempt.at;
        answer(attempt.reply, Outcome::Return(Err(fault)));
        attempt = events.connect().await;
        assert_eq!(attempt.at - failed_at, secs(wait), "{fault:?}");
    }
}

#[test]
fn reconnect_wait_only_honors_flood_waits_of_at_least_the_backoff() {
    for (base, fault, expected) in [
        (10, Disconnect::Transient, 10),
        (10, Disconnect::Revoked, 10),
        (10, Disconnect::WrongAccount, 10),
        (10, Disconnect::Migrate(2), 10),
        (10, Disconnect::FloodWait(secs(9)), 10),
        (10, Disconnect::FloodWait(secs(10)), 11),
        (10, Disconnect::FloodWait(secs(30)), 31),
        // A flood wait is not capped at the longest backoff.
        (300, Disconnect::FloodWait(secs(600)), 601),
    ] {
        assert_eq!(
            reconnect_wait(secs(base), fault),
            secs(expected),
            "base {base}s, {fault:?}"
        );
    }
}
