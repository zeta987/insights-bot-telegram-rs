//! Behavior of the deletion checker, ported from the Go tests at 91184ab.
//!
//! Everything goes through `deleted_ids` with one synthetic fake that plays both
//! Telegram and the access hash cache. Time is paused, so no test really waits.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use super::super::*;
use super::deleted_ids;

const CHANNEL: i64 = 1_234_567_890;
const SUPERGROUP: i64 = -1_001_234_567_890;
const BASIC_PEER: i64 = 4_242;
const BASIC_GROUP: i64 = -BASIC_PEER;
const BUDGET: Duration = Duration::from_secs(30);

/// What a bot sends to resolve a channel it has no hash for.
const ZERO_HASH: AccessHash = AccessHash(0);
/// The hash the fake resolves to.
const HASH: AccessHash = AccessHash(8_675_309);
/// Rejected with `ChannelInvalid`.
const STALE: AccessHash = AccessHash(99);
/// Accepted, but every message comes back empty, as if access was lost.
const BLIND: AccessHash = AccessHash(77);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    CacheGet,
    CachePut,
    Resolve,
    Messages,
}

#[derive(Clone, Default)]
struct Calls {
    /// Channel ID and hash of every `get_channels` call.
    resolved: Vec<(i64, AccessHash)>,
    /// Hash of every `get_channel_messages` call.
    hashes: Vec<AccessHash>,
    /// IDs of every message request, in channels and basic groups alike.
    batches: Vec<Vec<i32>>,
}

impl Calls {
    fn batch_sizes(&self) -> Vec<usize> {
        self.batches.iter().map(Vec::len).collect()
    }
}

/// Errors for consecutive requests; `None`, or an empty queue, answers normally.
type Script = Mutex<VecDeque<Option<VerifyError>>>;

fn script<const N: usize>(errors: [Option<VerifyError>; N]) -> Script {
    Mutex::new(errors.into())
}

#[derive(Default)]
struct Fake {
    deleted: Vec<i32>,
    /// Replaces the generated answer of every message request.
    page: Option<MessagePage>,
    /// Replaces the answer of `get_channels`.
    channels: Option<Vec<ChannelInfo>>,
    resolve_errors: Script,
    message_errors: Script,
    /// How long every RPC takes.
    latency: Duration,
    /// The stage that never answers.
    hang: Option<Stage>,
    cache_fails: bool,
    cached: Mutex<Option<AccessHash>>,
    calls: Mutex<Calls>,
}

impl Fake {
    fn cold(deleted: &[i32]) -> Self {
        Self {
            deleted: deleted.to_vec(),
            ..Self::default()
        }
    }

    fn warm(hash: AccessHash, deleted: &[i32]) -> Self {
        Self {
            cached: Mutex::new(Some(hash)),
            ..Self::cold(deleted)
        }
    }

    fn calls(&self) -> Calls {
        self.calls.lock().unwrap().clone()
    }

    fn cached(&self) -> Option<AccessHash> {
        *self.cached.lock().unwrap()
    }

    async fn hang_at(&self, stage: Stage) {
        if self.hang == Some(stage) {
            std::future::pending::<()>().await;
        }
    }

    async fn respond(&self, stage: Stage, errors: &Script) -> Result<(), VerifyError> {
        self.hang_at(stage).await;
        if !self.latency.is_zero() {
            tokio::time::sleep(self.latency).await;
        }

        let error = errors.lock().unwrap().pop_front().flatten();
        error.map_or(Ok(()), Err)
    }

    fn answer(&self, ids: &[i32], peer: Peer, blind: bool) -> MessagePage {
        self.page.clone().unwrap_or_else(|| {
            let observe = |&id: &i32| {
                if blind || self.deleted.contains(&id) {
                    empty(id)
                } else {
                    Observed::Message(peer)
                }
            };
            MessagePage::Messages(ids.iter().map(observe).collect())
        })
    }
}

#[async_trait::async_trait]
impl Rpc for Fake {
    async fn ready(&self) -> Result<(), VerifyError> {
        panic!("the upper layer owns every call to ready");
    }

    async fn get_channels(
        &self,
        channel_id: i64,
        hash: AccessHash,
    ) -> Result<Vec<ChannelInfo>, VerifyError> {
        self.calls.lock().unwrap().resolved.push((channel_id, hash));
        self.respond(Stage::Resolve, &self.resolve_errors).await?;

        Ok(self
            .channels
            .clone()
            .unwrap_or_else(|| vec![channel(CHANNEL, false, Some(HASH))]))
    }

    async fn get_channel_messages(
        &self,
        channel_id: i64,
        hash: AccessHash,
        ids: &[i32],
    ) -> Result<MessagePage, VerifyError> {
        {
            let mut calls = self.calls.lock().unwrap();
            calls.hashes.push(hash);
            calls.batches.push(ids.to_vec());
        }
        self.respond(Stage::Messages, &self.message_errors).await?;

        if channel_id != CHANNEL || (hash != HASH && hash != BLIND) {
            return Err(VerifyError::ChannelInvalid);
        }
        Ok(self.answer(ids, Peer::Channel(CHANNEL), hash == BLIND))
    }

    async fn get_messages(&self, ids: &[i32]) -> Result<MessagePage, VerifyError> {
        self.calls.lock().unwrap().batches.push(ids.to_vec());
        self.respond(Stage::Messages, &self.message_errors).await?;

        Ok(self.answer(ids, Peer::Basic(BASIC_PEER), false))
    }
}

#[async_trait::async_trait]
impl ChannelCache for Fake {
    async fn get(&self, channel_id: i64) -> Result<Option<AccessHash>, VerifyError> {
        assert_eq!(channel_id, CHANNEL);
        self.hang_at(Stage::CacheGet).await;
        if self.cache_fails {
            return Err(VerifyError::Unavailable);
        }
        Ok(self.cached())
    }

    async fn put(&self, channel_id: i64, hash: AccessHash) -> Result<(), VerifyError> {
        assert_eq!(channel_id, CHANNEL);
        self.hang_at(Stage::CachePut).await;
        if self.cache_fails {
            return Err(VerifyError::Unavailable);
        }
        *self.cached.lock().unwrap() = Some(hash);
        Ok(())
    }
}

fn empty(id: i32) -> Observed {
    Observed::Empty { id, peer: None }
}

fn empty_in(id: i32, peer: Peer) -> Observed {
    Observed::Empty {
        id,
        peer: Some(peer),
    }
}

fn channel(id: i64, min: bool, hash: Option<AccessHash>) -> ChannelInfo {
    ChannelInfo::Channel { id, min, hash }
}

fn ids(last: i32) -> Vec<i32> {
    (1..=last).collect()
}

async fn check_chat(
    fake: &Fake,
    chat_id: i64,
    chat_type: &str,
    ids: &[i32],
) -> Result<HashSet<i32>, VerifyError> {
    deleted_ids(fake, fake, chat_id, chat_type, ids, Instant::now() + BUDGET).await
}

async fn check(fake: &Fake, ids: &[i32]) -> Result<HashSet<i32>, VerifyError> {
    check_chat(fake, SUPERGROUP, "supergroup", ids).await
}

// Classification and peers.

#[tokio::test(start_paused = true)]
async fn only_a_requested_empty_of_this_chat_counts_as_deleted() {
    let same = Peer::Channel(CHANNEL);
    let cases = [
        (
            "messages and service messages are present",
            vec![
                Observed::Message(same),
                empty(2),
                Observed::Service(same),
                empty_in(4, same),
            ],
            HashSet::from([2, 4]),
        ),
        (
            "IDs missing from the answer are present",
            vec![empty(2)],
            HashSet::from([2]),
        ),
        (
            "unrequested and repeated empties add nothing",
            vec![empty(9), empty(1), empty(1), Observed::Message(same)],
            HashSet::from([1]),
        ),
        (
            "empties naming another peer are ignored",
            vec![
                empty_in(1, Peer::Channel(CHANNEL + 1)),
                empty_in(2, Peer::Basic(CHANNEL)),
                empty_in(3, Peer::Unknown),
                empty(4),
            ],
            HashSet::from([4]),
        ),
        (
            "unknown constructors are present",
            vec![Observed::Other, empty(2)],
            HashSet::from([2]),
        ),
    ];

    for (name, page, deleted) in cases {
        let fake = Fake {
            page: Some(MessagePage::Messages(page)),
            ..Fake::cold(&[])
        };
        assert_eq!(check(&fake, &ids(4)).await, Ok(deleted), "{name}");
    }

    let fake = Fake {
        page: Some(MessagePage::NotModified),
        ..Fake::cold(&[])
    };
    assert_eq!(check(&fake, &ids(4)).await, Ok(HashSet::new()));
}

#[tokio::test(start_paused = true)]
async fn a_present_message_of_another_peer_fails_the_whole_answer() {
    for (chat_id, chat_type, foreign) in [
        (
            SUPERGROUP,
            "supergroup",
            Observed::Message(Peer::Channel(CHANNEL + 1)),
        ),
        (
            SUPERGROUP,
            "supergroup",
            Observed::Service(Peer::Basic(CHANNEL)),
        ),
        (
            SUPERGROUP,
            "supergroup",
            Observed::Message(Peer::User(CHANNEL)),
        ),
        (SUPERGROUP, "supergroup", Observed::Message(Peer::Unknown)),
        (
            BASIC_GROUP,
            "group",
            Observed::Message(Peer::Basic(BASIC_PEER + 1)),
        ),
        (
            BASIC_GROUP,
            "group",
            Observed::Service(Peer::Channel(BASIC_PEER)),
        ),
    ] {
        let fake = Fake {
            page: Some(MessagePage::Messages(vec![empty(1), foreign.clone()])),
            ..Fake::cold(&[])
        };
        assert_eq!(
            check_chat(&fake, chat_id, chat_type, &[1, 2]).await,
            Err(VerifyError::WrongPeer),
            "{foreign:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn chat_ids_that_do_not_fit_the_chat_type_ask_nothing() {
    let not_supergroups = [0, 42, BASIC_GROUP, -1_000_000_000_000];
    let not_basic_groups = [0, 42, SUPERGROUP, -1_000_000_000_000, i64::MIN];
    let cases = not_supergroups
        .map(|chat_id| (chat_id, "supergroup"))
        .into_iter()
        .chain(not_basic_groups.map(|chat_id| (chat_id, "group")));

    for (chat_id, chat_type) in cases {
        let fake = Fake::cold(&[1]);
        assert_eq!(
            check_chat(&fake, chat_id, chat_type, &[1]).await,
            Err(VerifyError::InvalidPeer),
            "{chat_type} {chat_id}"
        );
        assert!(fake.calls().resolved.is_empty());
        assert!(fake.calls().batches.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn other_chat_types_are_never_checked() {
    for chat_type in ["private", "channel", "unknown"] {
        let fake = Fake::cold(&[1]);
        assert_eq!(
            check_chat(&fake, SUPERGROUP, chat_type, &[1]).await,
            Ok(HashSet::new()),
            "{chat_type}"
        );
        assert!(fake.calls().resolved.is_empty());
        assert!(fake.calls().batches.is_empty());
    }
}

// Batches.

#[tokio::test(start_paused = true)]
async fn ids_are_asked_about_in_batches_of_one_hundred() {
    for (chat_id, chat_type) in [(SUPERGROUP, "supergroup"), (BASIC_GROUP, "group")] {
        let fake = Fake::cold(&[5, 150, 250]);
        assert_eq!(
            check_chat(&fake, chat_id, chat_type, &ids(250)).await,
            Ok(HashSet::from([5, 150, 250])),
            "{chat_type}"
        );

        let calls = fake.calls();
        assert_eq!(calls.batch_sizes(), [100, 100, 50], "{chat_type}");
        assert_eq!(calls.batches.concat(), ids(250), "{chat_type}");

        if chat_type == "supergroup" {
            assert_eq!(calls.resolved, [(CHANNEL, ZERO_HASH)]);
            assert_eq!(calls.hashes, [HASH; 3]);
            assert_eq!(fake.cached(), Some(HASH));
        } else {
            assert!(calls.resolved.is_empty(), "basic groups need no hash");
            assert!(calls.hashes.is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_batch_discards_the_earlier_ones() {
    for (chat_id, chat_type) in [(SUPERGROUP, "supergroup"), (BASIC_GROUP, "group")] {
        let fake = Fake {
            message_errors: script([None, Some(VerifyError::Unavailable)]),
            ..Fake::warm(HASH, &[1, 150])
        };
        assert_eq!(
            check_chat(&fake, chat_id, chat_type, &ids(250)).await,
            Err(VerifyError::Unavailable),
            "{chat_type}"
        );

        let calls = fake.calls();
        assert_eq!(calls.batch_sizes(), [100, 100], "{chat_type}");
        assert!(
            calls.resolved.is_empty(),
            "only CHANNEL_INVALID resolves again"
        );
    }
}

// Access hashes.

#[tokio::test(start_paused = true)]
async fn only_a_full_channel_yields_an_access_hash() {
    let full = channel(CHANNEL, false, Some(HASH));
    let other = channel(CHANNEL + 1, false, Some(STALE));

    let fake = Fake {
        channels: Some(vec![
            ChannelInfo::Other,
            ChannelInfo::Forbidden(CHANNEL + 1),
            other.clone(),
            full,
        ]),
        ..Fake::cold(&[2])
    };
    assert_eq!(check(&fake, &[1, 2]).await, Ok(HashSet::from([2])));
    assert_eq!(fake.calls().hashes, [HASH]);

    for unusable in [
        vec![],
        vec![other],
        vec![ChannelInfo::Other],
        vec![ChannelInfo::Forbidden(CHANNEL)],
        vec![
            ChannelInfo::Forbidden(CHANNEL),
            channel(CHANNEL, false, Some(HASH)),
        ],
        vec![
            channel(CHANNEL, true, Some(STALE)),
            channel(CHANNEL, false, Some(HASH)),
        ],
        vec![
            channel(CHANNEL, false, None),
            channel(CHANNEL, false, Some(HASH)),
        ],
        vec![channel(CHANNEL, true, Some(HASH))],
        vec![channel(CHANNEL, false, None)],
    ] {
        let fake = Fake {
            channels: Some(unusable.clone()),
            ..Fake::cold(&[2])
        };
        // The contract does not name the variant, so only the failure is pinned.
        assert!(check(&fake, &[1, 2]).await.is_err(), "{unusable:?}");
        assert!(fake.calls().batches.is_empty(), "{unusable:?}");
        assert_eq!(fake.cached(), None, "{unusable:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_rejected_cached_hash_is_resolved_again() {
    let fake = Fake::warm(STALE, &[2]);
    assert_eq!(check(&fake, &ids(3)).await, Ok(HashSet::from([2])));

    let calls = fake.calls();
    assert_eq!(calls.resolved, [(CHANNEL, ZERO_HASH)]);
    assert_eq!(calls.hashes, [STALE, HASH]);
    assert_eq!(fake.cached(), Some(HASH));

    // A rejection halfway asks about every ID again, even if the hash is the same.
    let fake = Fake {
        message_errors: script([None, Some(VerifyError::ChannelInvalid)]),
        ..Fake::warm(HASH, &[1, 150])
    };
    assert_eq!(check(&fake, &ids(150)).await, Ok(HashSet::from([1, 150])));
    assert_eq!(fake.calls().resolved.len(), 1);
    assert_eq!(fake.calls().batch_sizes(), [100, 50, 100, 50]);
}

#[tokio::test(start_paused = true)]
async fn a_hash_is_resolved_at_most_once_per_check() {
    // Cached: the second rejection is final. Cold: the first one is.
    for (fake, hashes) in [
        (
            Fake {
                message_errors: script([None, Some(VerifyError::ChannelInvalid)]),
                ..Fake::warm(STALE, &[])
            },
            vec![STALE, HASH],
        ),
        (
            Fake {
                message_errors: script([Some(VerifyError::ChannelInvalid)]),
                ..Fake::cold(&[])
            },
            vec![HASH],
        ),
    ] {
        assert_eq!(
            check(&fake, &[1, 2]).await,
            Err(VerifyError::ChannelInvalid)
        );
        assert_eq!(fake.calls().resolved.len(), 1);
        assert_eq!(fake.calls().hashes, hashes);
    }
}

#[tokio::test(start_paused = true)]
async fn an_all_empty_answer_confirms_only_a_cached_hash() {
    for (name, fake, deleted, hashes) in [
        (
            "a fresh hash is trusted",
            Fake::cold(&[1, 2]),
            vec![1, 2],
            vec![HASH],
        ),
        (
            "a confirmed hash keeps the answer",
            Fake::warm(HASH, &[1, 2]),
            vec![1, 2],
            vec![HASH],
        ),
        (
            "a changed hash asks again",
            Fake::warm(BLIND, &[2]),
            vec![2],
            vec![BLIND, HASH],
        ),
        (
            "the second answer is final",
            Fake::warm(BLIND, &[1, 2]),
            vec![1, 2],
            vec![BLIND, HASH],
        ),
    ] {
        assert_eq!(
            check(&fake, &[1, 2]).await,
            Ok(deleted.into_iter().collect()),
            "{name}"
        );
        assert_eq!(fake.calls().resolved, [(CHANNEL, ZERO_HASH)], "{name}");
        assert_eq!(fake.calls().hashes, hashes, "{name}");
    }

    let lost = Fake {
        channels: Some(vec![ChannelInfo::Forbidden(CHANNEL)]),
        ..Fake::warm(HASH, &[1, 2])
    };
    assert!(check(&lost, &[1, 2]).await.is_err(), "lost access fails");
}

#[tokio::test(start_paused = true)]
async fn all_empty_is_judged_over_every_batch_by_distinct_id() {
    let first_batch_empty = Fake::warm(HASH, &ids(100));
    assert_eq!(
        check(&first_batch_empty, &ids(150)).await,
        Ok(ids(100).into_iter().collect())
    );
    assert!(first_batch_empty.calls().resolved.is_empty());

    let repeated = Fake {
        page: Some(MessagePage::Messages(vec![empty(1), empty(1)])),
        ..Fake::warm(HASH, &[])
    };
    assert_eq!(check(&repeated, &[1, 2]).await, Ok(HashSet::from([1])));
    assert!(repeated.calls().resolved.is_empty());

    let all_empty = Fake::warm(HASH, &ids(150));
    assert_eq!(
        check(&all_empty, &ids(150)).await,
        Ok(ids(150).into_iter().collect())
    );
    assert_eq!(all_empty.calls().resolved.len(), 1);
    assert_eq!(all_empty.calls().batch_sizes(), [100, 50]);
}

#[tokio::test(start_paused = true)]
async fn a_failing_cache_is_skipped() {
    let fake = Fake {
        cache_fails: true,
        ..Fake::warm(STALE, &[1, 2])
    };
    assert_eq!(check(&fake, &[1, 2]).await, Ok(HashSet::from([1, 2])));
    // The hash was just resolved, so the all-empty answer is not confirmed.
    assert_eq!(fake.calls().resolved.len(), 1);
    assert_eq!(fake.calls().hashes, [HASH]);
}

// FLOOD_WAIT and the deadline.

fn flood(wait: Duration) -> Option<VerifyError> {
    Some(VerifyError::FloodWait(wait))
}

#[tokio::test(start_paused = true)]
async fn a_flood_wait_must_end_strictly_before_the_deadline() {
    let tick = Duration::from_millis(1);
    for (wait, fits) in [
        (BUDGET - tick, true),
        (BUDGET, false),
        (BUDGET + tick, false),
    ] {
        let fake = Fake {
            resolve_errors: script([flood(wait)]),
            ..Fake::cold(&[2])
        };
        let started = Instant::now();
        let result = check(&fake, &[1, 2]).await;

        if fits {
            assert_eq!(result, Ok(HashSet::from([2])), "{wait:?}");
            assert_eq!(started.elapsed(), wait);
            assert_eq!(fake.calls().resolved.len(), 2);
        } else {
            assert_eq!(result, Err(VerifyError::FloodWait(wait)));
            assert_eq!(started.elapsed(), Duration::ZERO, "fails without waiting");
            assert_eq!(fake.calls().resolved.len(), 1);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn every_request_is_retried_at_most_three_times() {
    let second = Duration::from_secs(1);

    // Three waits each for the hash and for both batches: the count starts over.
    let fake = Fake {
        resolve_errors: script([flood(second), flood(second), flood(second)]),
        message_errors: script([
            flood(second),
            flood(second),
            flood(second),
            None,
            flood(second),
            flood(second),
            flood(second),
        ]),
        ..Fake::cold(&[2])
    };
    let started = Instant::now();
    assert_eq!(check(&fake, &ids(150)).await, Ok(HashSet::from([2])));
    assert_eq!(started.elapsed(), 9 * second);
    assert_eq!(fake.calls().resolved.len(), 4);
    assert_eq!(
        fake.calls().batch_sizes(),
        [100, 100, 100, 100, 50, 50, 50, 50]
    );

    let fake = Fake {
        message_errors: script([flood(second), flood(second), flood(second), flood(second)]),
        ..Fake::cold(&[2])
    };
    let started = Instant::now();
    assert_eq!(
        check(&fake, &[1, 2]).await,
        Err(VerifyError::FloodWait(second))
    );
    assert_eq!(started.elapsed(), 3 * second, "no wait after the last try");
    assert_eq!(fake.calls().batches.len(), 4);
}

#[tokio::test(start_paused = true)]
async fn all_requests_share_one_deadline() {
    let latency = Duration::from_secs(8);

    // The hash and two batches take 24s, so the third batch cannot finish.
    let fake = Fake {
        latency,
        ..Fake::cold(&[1])
    };
    let started = Instant::now();
    assert_eq!(check(&fake, &ids(250)).await, Err(VerifyError::Deadline));
    assert_eq!(started.elapsed(), BUDGET);
    assert_eq!(fake.calls().batches.len(), 3);

    // 14s are left after the hash and the first try, and a wait of 14s is too long.
    let wait = BUDGET - 2 * latency;
    let fake = Fake {
        latency,
        message_errors: script([flood(wait)]),
        ..Fake::cold(&[1])
    };
    let started = Instant::now();
    assert_eq!(
        check(&fake, &[1, 2]).await,
        Err(VerifyError::FloodWait(wait))
    );
    assert_eq!(started.elapsed(), 2 * latency);
}

#[tokio::test(start_paused = true)]
async fn late_wakeup_never_retries_or_accepts_deletions() {
    let second = Duration::from_secs(1);
    for should_retry in [true, false] {
        let fake = if should_retry {
            Fake {
                message_errors: script([flood(9 * second)]),
                ..Fake::cold(&[1])
            }
        } else {
            Fake {
                latency: 9 * second,
                ..Fake::cold(&[1])
            }
        };
        let deadline = Instant::now() + 10 * second;
        let (result, ()) = tokio::join!(
            biased;
            deleted_ids(&fake, &fake, BASIC_GROUP, "group", &[1], deadline),
            tokio::time::advance(11 * second),
        );
        assert_eq!(fake.calls().batches.len(), 1);
        assert_eq!(result, Err(VerifyError::Deadline));
    }
}

#[tokio::test(start_paused = true)]
async fn nothing_outlives_the_deadline() {
    for stage in [
        Stage::CacheGet,
        Stage::CachePut,
        Stage::Resolve,
        Stage::Messages,
    ] {
        let fake = Fake {
            hang: Some(stage),
            ..Fake::cold(&[1])
        };
        let started = Instant::now();
        assert_eq!(
            check(&fake, &[1, 2]).await,
            Err(VerifyError::Deadline),
            "{stage:?}"
        );
        assert_eq!(started.elapsed(), BUDGET, "{stage:?}");
    }
}

// Concurrency.

#[tokio::test(start_paused = true)]
async fn concurrent_checks_agree_whatever_the_cache_holds() {
    const CALLERS: u64 = 32;

    for cached in [None, Some(HASH), Some(STALE)] {
        let fake = Arc::new(Fake {
            cached: Mutex::new(cached),
            latency: Duration::from_millis(2),
            ..Fake::cold(&[5, 77, 150])
        });

        // Odd callers check the basic group. Staggered starts let some callers
        // read the cache before it is refreshed and others after.
        let tasks: Vec<_> = (0..CALLERS)
            .map(|caller| {
                let fake = Arc::clone(&fake);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(caller / 2)).await;
                    if caller % 2 == 0 {
                        check(&fake, &ids(150)).await
                    } else {
                        check_chat(&fake, BASIC_GROUP, "group", &ids(150)).await
                    }
                })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap(), Ok(HashSet::from([5, 77, 150])));
        }

        let calls = fake.calls();
        assert_eq!(fake.cached(), Some(HASH));
        // How many callers resolve the hash is left open, as in Go.
        assert_eq!(calls.resolved.is_empty(), cached == Some(HASH));
        assert_eq!(calls.hashes.contains(&STALE), cached == Some(STALE));
    }
}
