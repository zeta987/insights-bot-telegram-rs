//! Recap state storage: the [`RecapStateStore`] abstraction, its production
//! Redis backend, and a deterministic in-memory double.
//!
//! Forwarded edits match Go 91184ab. Session changes also run atomically so
//! private text cannot be published without its expiration.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, anyhow, ensure};
use async_trait::async_trait;
use redis::IntoConnectionInfo;
use serde::{Deserialize, Serialize};

use crate::{
    config::RedisConfig,
    redis::keys::{self, StartContextDomain},
};

/// Millisecond time source, so expiry can be driven deterministically in tests.
pub trait Clock: Send + Sync {
    /// Milliseconds since the Unix epoch.
    fn now_ms(&self) -> i64;
}

/// Delete-later members plus a Redis `DEL` failure that occurred afterwards.
///
/// Go attempts Telegram deletions even when the Redis key deletion failed, and
/// only reports that failure after iterating every member.
pub struct DeleteLaterDrain {
    pub messages: Vec<(i64, i32)>,
    pub delete_error: Option<anyhow::Error>,
}

/// Wall-clock time source used in production.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// Manually advanced clock for expiry-boundary tests.
#[derive(Debug)]
pub struct TestClock {
    now_ms: AtomicI64,
}

impl TestClock {
    /// A clock frozen at `start_ms`.
    pub fn new(start_ms: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(start_ms),
        }
    }

    /// Move time forward by `delta_ms`.
    pub fn advance_ms(&self, delta_ms: i64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

/// A basic group's message IDs remain ambiguous at the exact migration second.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChatMigration {
    pub from_chat_id: i64,
    pub migrated_at_ms: i64,
}

impl ChatMigration {
    pub fn carried_over(&self, chatted_at_ms: i64) -> bool {
        chatted_at_ms <= self.migrated_at_ms
    }

    fn decode(json: &str) -> Result<Self> {
        ensure!(
            json.trim_start().starts_with('{'),
            "invalid chat migration marker"
        );
        serde_json::from_str(json).map_err(|_| anyhow!("invalid chat migration marker"))
    }

    fn validate(&self, to_chat_id: i64) -> Result<()> {
        ensure!(
            self.from_chat_id < 0
                && to_chat_id < 0
                && self.from_chat_id != to_chat_id
                && self.migrated_at_ms > 0,
            "invalid group migration"
        );
        Ok(())
    }
}

// Never use the reverse index alone to select rows in another chat.
async fn verify_move(
    store: &dyn RecapStateStore,
    from_chat_id: i64,
    target: &str,
) -> Result<(i64, i64)> {
    let to_chat_id = target
        .parse::<i64>()
        .map_err(|_| anyhow!("invalid migration destination"))?;
    ensure!(
        to_chat_id < 0 && to_chat_id != from_chat_id && target == to_chat_id.to_string(),
        "invalid migration destination"
    );
    let marker = store
        .migration(to_chat_id)
        .await?
        .ok_or_else(|| anyhow!("missing destination migration marker"))?;
    ensure!(
        marker.from_chat_id == from_chat_id,
        "inconsistent migration source"
    );
    marker.validate(to_chat_id)?;
    Ok((to_chat_id, marker.migrated_at_ms))
}

/// Only event ordering and completion state may survive a restart here.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditStamp {
    pub edited_at: i64,
    /// Local completion time, after repairing every retained copy. Older
    /// receipts lack this evidence and preserve their original JSON shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_at_ms: Option<i64>,
    pub update_id: u32,
    pub pending: bool,
    pub removed: bool,
}

impl EditStamp {
    fn decode(json: &str) -> Result<Self> {
        // Serde can also read positional arrays as structs. Require the named
        // fields so a malformed record cannot silently change edit semantics.
        if !json.trim_start().starts_with('{') {
            return Err(anyhow!("invalid edit metadata"));
        }
        serde_json::from_str(json).map_err(|_| anyhow!("invalid edit metadata"))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MembershipStatus {
    Active,
    Cleaning,
    Removed,
    Banned,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipStamp {
    pub date: i64,
    pub update_id: u32,
    pub status: MembershipStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CarriedEdit {
    pub cutoff: i64,
    pub edited_at: i64,
    pub update_id: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionOrder {
    pub update_id: u32,
    pub expires_at: i64,
}

/// Bind redelivery to the verified destination, button and original grants.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingUnsubscribe {
    pub chat_id: i64,
    pub wire: String,
    pub expires_at: i64,
    /// None lacks evidence. An empty set confirms there were no matching rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_ids: Option<BTreeSet<String>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferredSubscriptions {
    pub to_chat_id: i64,
    pub migrated_at_ms: i64,
    pub row_ids: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardedBoundary {
    pub date: i64,
    pub update_id: u32,
    pub message_id: i64,
    pub active: bool,
    pub pending: bool,
}

/// Per-chat access state. No message bodies or actor names belong here.
#[derive(Default, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessJournal {
    pub membership: Option<MembershipStamp>,
    pub withdrawals: BTreeSet<i64>,
    pub carried: BTreeMap<i64, CarriedEdit>,
    /// A lost acknowledgment must not revoke a new grant. Retain only
    /// the update ID and its expiration after the SQL withdrawal succeeds.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub completed: BTreeMap<u32, i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subscriptions: BTreeMap<i64, SubscriptionOrder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<TransferredSubscriptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forwarded: Option<ForwardedBoundary>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub edits: BTreeMap<i64, EditStamp>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unsubscribe_callbacks: BTreeMap<u32, PendingUnsubscribe>,
    /// An actor can have multiple outstanding withdrawals of different scope.
    /// Older journals identify the actor only.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub withdrawal_updates: BTreeMap<i64, BTreeSet<u32>>,
    /// A first welcome need not create a settings row before a late migration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub welcomed: bool,
    /// The last accepted left update, independent of later bans or rejoins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub departure: Option<(i64, u32)>,
}

impl AccessJournal {
    pub(crate) fn hold_withdrawal(&mut self, actor: i64, update_id: u32) {
        // A legacy actor-only hold has unknown scope. A new, narrower
        // operation must not become the only event required to release it.
        let first = self.withdrawals.insert(actor);
        if update_id != 0 && (first || self.withdrawal_updates.contains_key(&actor)) {
            self.withdrawal_updates
                .entry(actor)
                .or_default()
                .insert(update_id);
        }
    }

    fn encode(&self) -> Result<Option<String>> {
        if self == &Self::default() {
            return Ok(None);
        }
        let valid_row_ids = |ids: &BTreeSet<String>| {
            ids.iter()
                .all(|id| uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == *id))
        };
        ensure!(
            self.membership.is_none_or(|stamp| stamp.date > 0)
                && self.departure.is_none_or(|(date, _)| date > 0)
                && self.withdrawals.iter().all(|&actor| actor > 0)
                && self.withdrawal_updates.iter().all(|(actor, updates)| {
                    self.withdrawals.contains(actor) && !updates.is_empty() && !updates.contains(&0)
                })
                && self
                    .completed
                    .iter()
                    .all(|(&id, &until)| id != 0 && until > 0)
                && self
                    .carried
                    .iter()
                    .all(|(&id, edit)| id > 0 && edit.cutoff > 0 && edit.edited_at > 0)
                && self.subscriptions.iter().all(|(&actor, order)| {
                    actor > 0 && order.update_id > 0 && order.expires_at > 0
                })
                && self.transfer.as_ref().is_none_or(|transfer| {
                    transfer.to_chat_id < 0
                        && transfer.migrated_at_ms > 0
                        && valid_row_ids(&transfer.row_ids)
                })
                && self.forwarded.is_none_or(|event| {
                    event.date > 0 && event.update_id > 0 && event.message_id > 0
                })
                && self.edits.iter().all(|(&id, edit)| {
                    id > 0 && edit.pending && edit.applied_at_ms.is_none() && edit.edited_at >= 0
                })
                && self.unsubscribe_callbacks.iter().all(|(&id, callback)| {
                    let Some((route, action)) = keys::decode_callback_wire(&callback.wire) else {
                        return false;
                    };
                    id != 0
                        && callback.chat_id < 0
                        && callback.expires_at > 0
                        && callback.row_ids.as_ref().is_none_or(valid_row_ids)
                        && route == keys::callback_route_hash(keys::ROUTE_UNSUBSCRIBE_RECAP)
                        && action.len() == keys::CALLBACK_ROUTE_HASH_HEX_LEN
                        && action
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                }),
            "invalid access journal"
        );
        serde_json::to_string(self)
            .map(Some)
            .map_err(|_| anyhow!("invalid access journal"))
    }

    fn decode(raw: &str) -> Result<Self> {
        let journal: Self =
            serde_json::from_str(raw).map_err(|_| anyhow!("invalid access journal"))?;
        // This versioned key has a single Rust writer and sorted collections.
        // Reject positional arrays, duplicate IDs and omitted fields that
        // serde would otherwise normalize into a different access record.
        ensure!(
            journal.encode()?.as_deref() == Some(raw),
            "invalid access journal"
        );
        Ok(journal)
    }

    /// Storage may drop this record on its own. Nothing in it is unresolved.
    pub(crate) fn can_expire(&self) -> bool {
        self.ttl_seconds().is_some()
    }

    fn ttl_seconds(&self) -> Option<i64> {
        // Never expire an unresolved operation with an unrelated event.
        if !self.withdrawals.is_empty()
            || !self.carried.is_empty()
            || !self.edits.is_empty()
            || self.forwarded.is_some_and(|event| event.pending)
            || self.membership.is_some_and(|stamp| {
                matches!(
                    stamp.status,
                    MembershipStatus::Cleaning | MembershipStatus::Banned
                )
            })
        {
            None
        } else if self.transfer.is_some() {
            Some(keys::CHAT_MIGRATION_TTL_SECONDS)
        } else {
            Some(keys::MEMBERSHIP_TTL_SECONDS)
        }
    }
}

/// Recap state persisted outside the process for the lifetime of a session.
#[async_trait]
pub trait RecapStateStore: Send + Sync {
    /// Store a callback payload and return its `<route-hash>;<action-hash>`
    /// wire value.
    async fn put_callback(&self, route: &str, payload_json: &str) -> Result<String>;

    /// Read a stored callback payload without consuming it or extending its
    /// lifetime.
    async fn get_callback(&self, route: &str, action_hash: &str) -> Result<Option<String>>;

    /// Apply Go's non-atomic `GET`, `TTL`, `SET EX` command limiter for
    /// public manual recaps.
    async fn check_manual_recap_rate(
        &self,
        chat_id: i64,
        rate: i64,
        per_seconds: i64,
    ) -> Result<ManualRecapRateResult>;

    /// Store a `/start` deep-link context under `domain`.
    async fn put_start_context(
        &self,
        domain: StartContextDomain,
        token: &str,
        json: &str,
    ) -> Result<()>;

    /// Read a `/start` deep-link context without consuming it.
    async fn get_start_context(
        &self,
        domain: StartContextDomain,
        token: &str,
    ) -> Result<Option<String>>;

    /// Whether a forwarded-replay session is currently open for `user_id`.
    async fn forwarded_active(&self, user_id: i64) -> Result<bool>;

    /// Open a forwarded-replay session, discarding any previous batch.
    async fn start_forwarded(&self, user_id: i64) -> Result<()>;

    /// Append and refresh both deadlines only while the session is active.
    async fn append_forwarded(&self, user_id: i64, score_ms: i64, json: &str) -> Result<()>;

    /// The forwarded batch in replay order.
    async fn forwarded_batch(&self, user_id: i64) -> Result<Vec<String>>;

    /// Replace all held copies at the first score. Empty JSON removes the copies.
    async fn replace_forwarded(
        &self,
        _user_id: i64,
        _message_id: i64,
        _json: &str,
    ) -> Result<bool> {
        Err(anyhow!("forwarded batch editing is unavailable"))
    }

    /// Read the destination's marker, distinguishing absence from corruption.
    async fn migration(&self, _chat_id: i64) -> Result<Option<ChatMigration>> {
        Err(anyhow!("chat migration markers are unavailable"))
    }

    /// Record an upgrade or refresh the marker when it is redelivered.
    async fn put_migration(&self, _chat_id: i64, _marker: ChatMigration) -> Result<()> {
        Err(anyhow!("chat migration markers are unavailable"))
    }

    /// Resolve a late basic-group edit to the destination and its verified cutoff.
    async fn moved_to(&self, _from_chat_id: i64) -> Result<Option<(i64, i64)>> {
        Err(anyhow!("reverse chat migration lookup is unavailable"))
    }

    /// Preserve input order, including duplicates and missing records.
    async fn edit_stamps(
        &self,
        _chat_id: i64,
        _message_ids: &[i64],
    ) -> Result<Vec<Option<EditStamp>>> {
        Err(anyhow!("edit metadata is unavailable"))
    }

    /// The caller serializes updates per chat and decides which version wins.
    async fn put_edit_stamp(
        &self,
        _chat_id: i64,
        _message_id: i64,
        _stamp: EditStamp,
    ) -> Result<()> {
        Err(anyhow!("edit metadata is unavailable"))
    }

    /// Missing records are empty. Storage failures must never grant access.
    async fn access_journal(&self, _chat_id: i64) -> Result<AccessJournal> {
        Err(anyhow!("access journal is unavailable"))
    }

    /// Compare the complete record at commit time. A delayed request can
    /// reach Redis after the caller has released its per-chat write lock.
    async fn replace_access_journal(
        &self,
        _chat_id: i64,
        _expected: &AccessJournal,
        _next: &AccessJournal,
    ) -> Result<()> {
        Err(anyhow!("access journal is unavailable"))
    }

    /// Cancel an open session. Reports whether a session was actually open.
    async fn cancel_forwarded(&self, user_id: i64) -> Result<bool>;

    /// Remember a message to delete once the session finishes.
    async fn push_delete_later(&self, user_id: i64, chat_id: i64, message_id: i32) -> Result<()>;

    /// Clear the delete-later list and return its well-formed members.
    async fn drain_delete_later(&self, user_id: i64) -> Result<Vec<(i64, i32)>>;

    /// Return members even when clearing their Redis key failed afterwards.
    async fn drain_delete_later_for_delivery(&self, user_id: i64) -> Result<DeleteLaterDrain> {
        Ok(DeleteLaterDrain {
            messages: self.drain_delete_later(user_id).await?,
            delete_error: None,
        })
    }

    /// Add or rescore one deterministic automatic-recap queue member.
    async fn auto_recap_zadd(&self, _member: &str, _score_ms: i64) -> Result<()> {
        Err(anyhow!("automatic recap queue is unavailable"))
    }

    /// Restore a failed capsule only if no newer schedule exists.
    async fn auto_recap_zadd_nx(&self, _member: &str, _score_ms: i64) -> Result<()> {
        Err(anyhow!("automatic recap queue is unavailable"))
    }

    /// Consume a due member exactly once, before the caller decodes it.
    async fn auto_recap_zpop_due(&self, _now_ms: i64) -> Result<Option<String>> {
        Err(anyhow!("automatic recap queue is unavailable"))
    }

    /// Explicit cancellation only. A second removal after a pop can cancel
    /// a new schedule for the same deterministic member.
    async fn auto_recap_zrem(&self, _member: &str) -> Result<()> {
        Err(anyhow!("automatic recap queue is unavailable"))
    }
}

/// Result of Go's manual-recap command rate check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManualRecapRateResult {
    pub counted_rate: i64,
    pub ttl_seconds: i64,
    pub allowed: bool,
}

// ---------------------------------------------------------------------------
// Callback routing
// ---------------------------------------------------------------------------

/// Outcome of mapping an inline-button wire value back to a handler.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CallbackResolution {
    /// The wire value was not exactly two semicolon-delimited segments.
    Malformed,
    /// The route hash matches none of the registered literals.
    UnknownRoute,
    /// The route is registered but no handler is bound to it.
    MissingHandler {
        /// The registered route literal.
        route: &'static str,
    },
    /// A bound handler should run.
    ///
    /// `payload_json` is empty when the stored payload has already expired: Go
    /// still dispatches, letting the handler decide how to react.
    Dispatch {
        /// The registered route literal.
        route: &'static str,
        /// The action hash carried by the wire value.
        action_hash: String,
        /// The stored payload, or empty when it expired.
        payload_json: String,
    },
}

/// The set of callback routes that currently have a handler bound.
#[derive(Clone, Debug, Default)]
pub struct CallbackRouteRegistry {
    bound: BTreeSet<&'static str>,
}

impl CallbackRouteRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// A registry with every registered literal bound.
    pub fn with_all_registered_routes() -> Self {
        Self {
            bound: keys::REGISTERED_CALLBACK_ROUTES.into_iter().collect(),
        }
    }

    /// Bind a handler to a registered route literal.
    ///
    /// Binding an unregistered literal is a programming error rather than a
    /// runtime condition, because the literal is part of the Telegram wire
    /// format.
    pub fn bind(&mut self, route: &str) -> Result<&'static str> {
        let literal = keys::REGISTERED_CALLBACK_ROUTES
            .into_iter()
            .find(|registered| *registered == route)
            .ok_or_else(|| anyhow!("callback route is not registered"))?;
        self.bound.insert(literal);
        Ok(literal)
    }

    /// Whether `route` has a handler bound.
    pub fn is_bound(&self, route: &str) -> bool {
        self.bound.contains(route)
    }

    /// Map an inline-button wire value onto a handler decision.
    pub async fn resolve<S>(&self, store: &S, wire: &str) -> Result<CallbackResolution>
    where
        S: RecapStateStore + ?Sized,
    {
        let Some((route_hash, action_hash)) = keys::decode_callback_wire(wire) else {
            return Ok(CallbackResolution::Malformed);
        };
        let Some(route) = keys::resolve_callback_route(route_hash) else {
            return Ok(CallbackResolution::UnknownRoute);
        };
        if !self.is_bound(route) {
            return Ok(CallbackResolution::MissingHandler { route });
        }
        let payload_json = store
            .get_callback(route, action_hash)
            .await?
            .unwrap_or_default();
        Ok(CallbackResolution::Dispatch {
            route,
            action_hash: action_hash.to_owned(),
            payload_json,
        })
    }
}

// ---------------------------------------------------------------------------
// In-memory double
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Value {
    Str(String),
    /// Member to score, matching `ZADD` upsert semantics.
    ZSet(HashMap<String, i64>),
    List(VecDeque<String>),
}

#[derive(Debug)]
struct Entry {
    value: Value,
    expires_at_ms: i64,
}

fn auto_recap_members(entries: &mut HashMap<String, Entry>) -> Result<&mut HashMap<String, i64>> {
    let entry = entries
        .entry(keys::AUTO_RECAP_QUEUE_KEY.to_owned())
        .or_insert_with(|| Entry {
            value: Value::ZSet(HashMap::new()),
            expires_at_ms: i64::MAX,
        });
    let Value::ZSet(members) = &mut entry.value else {
        return Err(anyhow!("recap Redis ZADD failed (TypeError)"));
    };
    entry.expires_at_ms = i64::MAX;
    Ok(members)
}

/// In-memory [`RecapStateStore`] with Redis-equivalent ordering and TTL rules.
///
/// Expiry is evaluated as `now >= expires_at`, so a key set with a 86,400-second
/// TTL is already gone at exactly 86,400,000 milliseconds.
pub struct InMemoryRecapStateStore {
    clock: Arc<dyn Clock>,
    state: Mutex<HashMap<String, Entry>>,
}

impl InMemoryRecapStateStore {
    /// A store driven by `clock`.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            state: Mutex::new(HashMap::new()),
        }
    }

    fn locked(&self) -> (i64, std::sync::MutexGuard<'_, HashMap<String, Entry>>) {
        let now = self.clock.now_ms();
        let mut guard = self
            .state
            .lock()
            .expect("recap state mutex is never poisoned");
        guard.retain(|_, entry| now < entry.expires_at_ms);
        (now, guard)
    }

    /// Every live key, sorted.
    pub fn keys(&self) -> Vec<String> {
        let (_, guard) = self.locked();
        let mut keys: Vec<String> = guard.keys().cloned().collect();
        keys.sort();
        keys
    }

    /// The live string stored at `key`.
    pub fn raw_string(&self, key: &str) -> Option<String> {
        let (_, guard) = self.locked();
        match guard.get(key) {
            Some(Entry {
                value: Value::Str(value),
                ..
            }) => Some(value.clone()),
            _ => None,
        }
    }

    /// `SET key value EX ttl_seconds`, bypassing the trait.
    ///
    /// The seam exists so tests can plant a value the production code never
    /// writes, such as a forwarded control key holding something other than `1`.
    pub fn set_raw_string(&self, key: &str, value: &str, ttl_seconds: i64) {
        let (now, mut guard) = self.locked();
        // Like Redis, reject an expiry that cannot fit in Unix milliseconds.
        if ttl_seconds
            .checked_mul(1_000)
            .and_then(|ms| now.checked_add(ms))
            .is_none()
        {
            tracing::warn!("invalid cache lifetime");
            return;
        }
        set_string(&mut guard, now, key, value, ttl_seconds);
    }

    /// The live sorted set at `key`, ordered by ascending score then member.
    pub fn raw_zset(&self, key: &str) -> Option<Vec<(i64, String)>> {
        let (_, guard) = self.locked();
        match guard.get(key) {
            Some(Entry {
                value: Value::ZSet(members),
                ..
            }) => {
                let mut ordered: Vec<(i64, String)> = members
                    .iter()
                    .map(|(member, score)| (*score, member.clone()))
                    .collect();
                ordered.sort();
                Some(ordered)
            }
            _ => None,
        }
    }

    /// The live list at `key`, head first.
    pub fn raw_list(&self, key: &str) -> Option<Vec<String>> {
        let (_, guard) = self.locked();
        match guard.get(key) {
            Some(Entry {
                value: Value::List(members),
                ..
            }) => Some(members.iter().cloned().collect()),
            _ => None,
        }
    }

    /// Milliseconds left before `key` expires.
    pub fn ttl_ms(&self, key: &str) -> Option<i64> {
        let (now, guard) = self.locked();
        guard.get(key).map(|entry| entry.expires_at_ms - now)
    }

    /// Force `key` to expire immediately, simulating a lost key.
    pub fn expire_key_now(&self, key: &str) {
        let (now, mut guard) = self.locked();
        if let Some(entry) = guard.get_mut(key) {
            entry.expires_at_ms = now;
        }
    }

    /// `LPUSH` an unvalidated delete-later member, simulating foreign writers.
    pub fn push_raw_delete_later_member(&self, user_id: i64, raw: &str) {
        let (now, mut guard) = self.locked();
        push_list_front(
            &mut guard,
            now,
            &keys::delete_later_key(user_id),
            raw,
            keys::DELETE_LATER_TTL_SECONDS,
        );
    }
}

fn ttl_deadline(now_ms: i64, ttl_seconds: i64) -> i64 {
    now_ms + ttl_seconds * 1_000
}

fn set_string(
    state: &mut HashMap<String, Entry>,
    now_ms: i64,
    key: &str,
    value: &str,
    ttl_seconds: i64,
) {
    state.insert(
        key.to_owned(),
        Entry {
            value: Value::Str(value.to_owned()),
            expires_at_ms: ttl_deadline(now_ms, ttl_seconds),
        },
    );
}

fn push_list_front(
    state: &mut HashMap<String, Entry>,
    now_ms: i64,
    key: &str,
    member: &str,
    ttl_seconds: i64,
) {
    let entry = state.entry(key.to_owned()).or_insert_with(|| Entry {
        value: Value::List(VecDeque::new()),
        expires_at_ms: ttl_deadline(now_ms, ttl_seconds),
    });
    if let Value::List(members) = &mut entry.value {
        members.push_front(member.to_owned());
    }
    // `EXPIRE` is issued after the push, so the deadline is always refreshed.
    entry.expires_at_ms = ttl_deadline(now_ms, ttl_seconds);
}

/// Whether Go would record this message for later deletion at all.
///
/// A zero actor, chat, or message identifier makes the pair unusable, and Go
/// returns before touching Redis.
fn is_pushable_delete_later(user_id: i64, chat_id: i64, message_id: i32) -> bool {
    user_id != 0 && chat_id != 0 && message_id != 0
}

fn forwarded_session_active(
    state: &HashMap<String, Entry>,
    control: &str,
    batch: &str,
) -> Result<bool> {
    if state
        .get(batch)
        .is_some_and(|entry| !matches!(entry.value, Value::ZSet(_)))
    {
        return Err(anyhow!("recap Redis forwarded batch has the wrong type"));
    }
    match state.get(control).map(|entry| &entry.value) {
        None => Ok(false),
        Some(Value::Str(value)) => Ok(value == keys::FORWARDED_CONTROL_ACTIVE_VALUE),
        Some(_) => Err(anyhow!("recap Redis forwarded control has the wrong type")),
    }
}

#[async_trait]
impl RecapStateStore for InMemoryRecapStateStore {
    async fn put_callback(&self, route: &str, payload_json: &str) -> Result<String> {
        let action_hash = keys::callback_action_hash(payload_json);
        let key = keys::callback_payload_key(route, &action_hash);
        let (now, mut guard) = self.locked();
        set_string(
            &mut guard,
            now,
            &key,
            payload_json,
            keys::CALLBACK_PAYLOAD_TTL_SECONDS,
        );
        Ok(keys::callback_wire_value(route, payload_json))
    }

    async fn get_callback(&self, route: &str, action_hash: &str) -> Result<Option<String>> {
        Ok(self.raw_string(&keys::callback_payload_key(route, action_hash)))
    }

    async fn check_manual_recap_rate(
        &self,
        chat_id: i64,
        rate: i64,
        per_seconds: i64,
    ) -> Result<ManualRecapRateResult> {
        if per_seconds <= 0 {
            return Ok(ManualRecapRateResult {
                counted_rate: 0,
                ttl_seconds: 0,
                allowed: true,
            });
        }

        let key = keys::manual_recap_rate_key(chat_id);
        let (now, mut guard) = self.locked();
        let (mut counted_rate, ttl_seconds) = match guard.get(&key) {
            Some(Entry {
                value: Value::Str(value),
                expires_at_ms,
            }) => (
                value
                    .parse::<i64>()
                    .map_err(|_| anyhow!("recap Redis GET failed (TypeError)"))?,
                (*expires_at_ms - now) / 1_000,
            ),
            _ => (0, -2),
        };
        if counted_rate >= rate {
            return Ok(ManualRecapRateResult {
                counted_rate,
                ttl_seconds,
                allowed: false,
            });
        }

        counted_rate += 1;
        set_string(
            &mut guard,
            now,
            &key,
            &counted_rate.to_string(),
            per_seconds,
        );
        Ok(ManualRecapRateResult {
            counted_rate,
            ttl_seconds,
            allowed: true,
        })
    }

    async fn put_start_context(
        &self,
        domain: StartContextDomain,
        token: &str,
        json: &str,
    ) -> Result<()> {
        let key = domain.key(token);
        let (now, mut guard) = self.locked();
        set_string(&mut guard, now, &key, json, keys::START_CONTEXT_TTL_SECONDS);
        Ok(())
    }

    async fn get_start_context(
        &self,
        domain: StartContextDomain,
        token: &str,
    ) -> Result<Option<String>> {
        Ok(self.raw_string(&domain.key(token)))
    }

    async fn forwarded_active(&self, user_id: i64) -> Result<bool> {
        // Go reads the control key and compares it to the literal `1`; a key
        // holding anything else is not an ongoing session.
        Ok(self
            .raw_string(&keys::forwarded_control_key(user_id))
            .as_deref()
            == Some(keys::FORWARDED_CONTROL_ACTIVE_VALUE))
    }

    async fn start_forwarded(&self, user_id: i64) -> Result<()> {
        let control = keys::forwarded_control_key(user_id);
        let batch = keys::forwarded_batch_key(user_id);
        let (now, mut guard) = self.locked();
        forwarded_session_active(&guard, &control, &batch)?;
        guard.remove(&batch);
        set_string(
            &mut guard,
            now,
            &control,
            keys::FORWARDED_CONTROL_ACTIVE_VALUE,
            keys::FORWARDED_SESSION_TTL_SECONDS,
        );
        Ok(())
    }

    async fn append_forwarded(&self, user_id: i64, score_ms: i64, json: &str) -> Result<()> {
        let control = keys::forwarded_control_key(user_id);
        let batch = keys::forwarded_batch_key(user_id);
        let (now, mut guard) = self.locked();
        if !forwarded_session_active(&guard, &control, &batch)? {
            return Ok(());
        }
        let deadline = ttl_deadline(now, keys::FORWARDED_SESSION_TTL_SECONDS);
        let entry = guard.entry(batch).or_insert_with(|| Entry {
            value: Value::ZSet(HashMap::new()),
            expires_at_ms: deadline,
        });
        if let Value::ZSet(members) = &mut entry.value {
            members.insert(json.to_owned(), score_ms);
        }
        entry.expires_at_ms = deadline;
        guard
            .get_mut(&control)
            .expect("active control")
            .expires_at_ms = deadline;
        Ok(())
    }

    async fn forwarded_batch(&self, user_id: i64) -> Result<Vec<String>> {
        let Some(scored) = self.raw_zset(&keys::forwarded_batch_key(user_id)) else {
            return Ok(Vec::new());
        };
        // `ZREVRANGE 0 -1` yields descending score, then descending member for
        // ties; the caller reverses that back into replay order.
        let mut descending: Vec<String> =
            scored.into_iter().rev().map(|(_, member)| member).collect();
        descending.reverse();
        Ok(descending)
    }

    async fn replace_forwarded(&self, user_id: i64, message_id: i64, json: &str) -> Result<bool> {
        let key = keys::forwarded_batch_key(user_id);
        let (_, mut guard) = self.locked();
        let Some(entry) = guard.get_mut(&key) else {
            return Ok(false);
        };
        let Value::ZSet(members) = &mut entry.value else {
            return Err(anyhow!("recap Redis forwarded batch has the wrong type"));
        };
        let mut first_score: Option<i64> = None;
        members.retain(|member, score| {
            // Match the numeric JSON field like Lua's cjson, never a string ID.
            let matches = serde_json::from_str::<serde_json::Value>(member)
                .is_ok_and(|value| value["message_id"].as_f64() == Some(message_id as f64));
            if matches {
                first_score = Some(first_score.map_or(*score, |first| first.min(*score)));
            }
            !matches
        });
        let Some(score) = first_score else {
            return Ok(false);
        };
        if !json.is_empty() {
            members.insert(json.to_owned(), score);
        } else if members.is_empty() {
            guard.remove(&key);
        }
        Ok(true)
    }

    async fn migration(&self, chat_id: i64) -> Result<Option<ChatMigration>> {
        let (_, guard) = self.locked();
        match guard
            .get(&keys::chat_migration_key(chat_id))
            .map(|e| &e.value)
        {
            None => Ok(None),
            Some(Value::Str(json)) => ChatMigration::decode(json).map(Some),
            Some(_) => Err(anyhow!("recap Redis migration marker has the wrong type")),
        }
    }

    async fn put_migration(&self, chat_id: i64, marker: ChatMigration) -> Result<()> {
        marker.validate(chat_id)?;
        let (now, mut guard) = self.locked();
        set_string(
            &mut guard,
            now,
            &keys::chat_migration_key(chat_id),
            &serde_json::to_string(&marker)?,
            keys::CHAT_MIGRATION_TTL_SECONDS,
        );
        set_string(
            &mut guard,
            now,
            &keys::moved_to_key(marker.from_chat_id),
            &chat_id.to_string(),
            keys::CHAT_MIGRATION_TTL_SECONDS,
        );
        Ok(())
    }

    async fn moved_to(&self, from_chat_id: i64) -> Result<Option<(i64, i64)>> {
        let target = {
            let (_, guard) = self.locked();
            match guard
                .get(&keys::moved_to_key(from_chat_id))
                .map(|entry| &entry.value)
            {
                None => return Ok(None),
                Some(Value::Str(value)) => value.clone(),
                Some(_) => return Err(anyhow!("migration destination has the wrong type")),
            }
        };
        verify_move(self, from_chat_id, &target).await.map(Some)
    }

    async fn edit_stamps(
        &self,
        chat_id: i64,
        message_ids: &[i64],
    ) -> Result<Vec<Option<EditStamp>>> {
        let (_, guard) = self.locked();
        message_ids
            .iter()
            .map(|&id| {
                match guard
                    .get(&keys::edit_stamp_key(chat_id, id))
                    .map(|entry| &entry.value)
                {
                    None => Ok(None),
                    Some(Value::Str(json)) => EditStamp::decode(json).map(Some),
                    Some(_) => Err(anyhow!("recap Redis edit metadata has the wrong type")),
                }
            })
            .collect()
    }

    async fn put_edit_stamp(&self, chat_id: i64, message_id: i64, stamp: EditStamp) -> Result<()> {
        let (now, mut guard) = self.locked();
        guard.insert(
            keys::edit_stamp_key(chat_id, message_id),
            Entry {
                value: Value::Str(serde_json::to_string(&stamp)?),
                expires_at_ms: if stamp.pending {
                    i64::MAX
                } else {
                    ttl_deadline(now, keys::APPLIED_EDIT_TTL_SECONDS)
                },
            },
        );
        Ok(())
    }

    async fn access_journal(&self, chat_id: i64) -> Result<AccessJournal> {
        let (_, guard) = self.locked();
        match guard
            .get(&keys::access_journal_key(chat_id))
            .map(|entry| &entry.value)
        {
            None => Ok(AccessJournal::default()),
            Some(Value::Str(raw)) => AccessJournal::decode(raw),
            Some(_) => Err(anyhow!("invalid access journal")),
        }
    }

    async fn replace_access_journal(
        &self,
        chat_id: i64,
        expected: &AccessJournal,
        next: &AccessJournal,
    ) -> Result<()> {
        let key = keys::access_journal_key(chat_id);
        let expected = expected.encode()?;
        let value = next.encode()?;
        let (now, mut guard) = self.locked();
        let current = match guard.get(&key).map(|entry| &entry.value) {
            None => None,
            Some(Value::Str(raw)) => Some(raw.as_str()),
            Some(_) => return Err(anyhow!("invalid access journal")),
        };
        ensure!(current == expected.as_deref(), "access journal changed");
        if let Some(raw) = value {
            guard.insert(
                key,
                Entry {
                    value: Value::Str(raw),
                    expires_at_ms: next
                        .ttl_seconds()
                        .map_or(i64::MAX, |ttl| ttl_deadline(now, ttl)),
                },
            );
        } else {
            guard.remove(&key);
        }
        Ok(())
    }

    async fn cancel_forwarded(&self, user_id: i64) -> Result<bool> {
        let control = keys::forwarded_control_key(user_id);
        let batch = keys::forwarded_batch_key(user_id);
        let (_, mut guard) = self.locked();
        if !forwarded_session_active(&guard, &control, &batch)? {
            // Go gates the cancel command on an ongoing session, so an orphan
            // batch is left in place.
            return Ok(false);
        }
        guard.remove(&batch);
        guard.remove(&control);
        Ok(true)
    }

    async fn push_delete_later(&self, user_id: i64, chat_id: i64, message_id: i32) -> Result<()> {
        if !is_pushable_delete_later(user_id, chat_id, message_id) {
            return Ok(());
        }
        let (now, mut guard) = self.locked();
        push_list_front(
            &mut guard,
            now,
            &keys::delete_later_key(user_id),
            &keys::delete_later_member(chat_id, message_id),
            keys::DELETE_LATER_TTL_SECONDS,
        );
        Ok(())
    }

    async fn drain_delete_later(&self, user_id: i64) -> Result<Vec<(i64, i32)>> {
        let (_, mut guard) = self.locked();
        // Redis state is cleared before any Telegram deletion is attempted, so a
        // redelivery can never retry the same messages.
        let removed = guard.remove(&keys::delete_later_key(user_id));
        let Some(Entry {
            value: Value::List(members),
            ..
        }) = removed
        else {
            return Ok(Vec::new());
        };
        Ok(members
            .iter()
            .filter_map(|raw| keys::parse_delete_later_member(raw))
            .collect())
    }

    async fn auto_recap_zadd(&self, member: &str, score_ms: i64) -> Result<()> {
        let (_, mut guard) = self.locked();
        auto_recap_members(&mut guard)?.insert(member.to_owned(), score_ms);
        Ok(())
    }

    async fn auto_recap_zadd_nx(&self, member: &str, score_ms: i64) -> Result<()> {
        let (_, mut guard) = self.locked();
        auto_recap_members(&mut guard)?
            .entry(member.to_owned())
            .or_insert(score_ms);
        Ok(())
    }

    async fn auto_recap_zpop_due(&self, now_ms: i64) -> Result<Option<String>> {
        let (_, mut guard) = self.locked();
        let Some(Entry {
            value: Value::ZSet(members),
            ..
        }) = guard.get_mut(keys::AUTO_RECAP_QUEUE_KEY)
        else {
            return Ok(None);
        };

        if !members.values().any(|score| (0..=now_ms).contains(score)) {
            return Ok(None);
        }
        let Some((member, score)) = members
            .iter()
            .map(|(member, score)| (member.clone(), *score))
            .min_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)))
        else {
            return Ok(None);
        };
        members.remove(&member);
        if score > now_ms {
            members.insert(member, score);
            return Ok(None);
        }
        Ok(Some(member))
    }

    async fn auto_recap_zrem(&self, member: &str) -> Result<()> {
        let (_, mut guard) = self.locked();
        if let Some(Entry {
            value: Value::ZSet(members),
            ..
        }) = guard.get_mut(keys::AUTO_RECAP_QUEUE_KEY)
        {
            members.remove(member);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Redis backend
// ---------------------------------------------------------------------------

// Canonical records are never empty strings. Only the argument sentinel
// means absence. An empty string stored in Redis must fail the comparison.
const REPLACE_ACCESS_JOURNAL: &str = r"
local expected = ARGV[1]
if expected == '' then
    expected = false
end
if redis.call('GET', KEYS[1]) ~= expected then
    return 0
end
if ARGV[2] == '' then
    redis.call('DEL', KEYS[1])
elseif ARGV[3] then
    redis.call('SET', KEYS[1], ARGV[2], 'EX', ARGV[3])
else
    redis.call('SET', KEYS[1], ARGV[2])
end
return 1
";

// Keep Go's two keys. On standalone Redis GET and ZCARD validate their types
// before any write. A new session must never adopt an orphaned batch.
const START_FORWARDED: &str = r"
redis.call('GET', KEYS[1])
redis.call('ZCARD', KEYS[2])
redis.call('DEL', KEYS[2])
return redis.call('SET', KEYS[1], ARGV[1], 'EX', ARGV[2])
";

const APPEND_FORWARDED: &str = r"
local control = redis.call('GET', KEYS[1])
redis.call('ZCARD', KEYS[2])
if control ~= ARGV[1] or redis.call('PTTL', KEYS[1]) <= 0 then
    return 0
end
-- A Lua error does not roll back ZADD. Check write permissions up front
-- on Redis versions with per-command script ACL enforcement.
if redis.acl_check_cmd and
   (not redis.acl_check_cmd('EXPIRE', KEYS[1], ARGV[2]) or
    not redis.acl_check_cmd('EXPIRE', KEYS[2], ARGV[2])) then
    return redis.error_reply('forwarded expiration denied')
end
redis.call('ZADD', KEYS[2], ARGV[3], ARGV[4])
-- Redis freezes time for the script, so both expirations are identical.
redis.call('EXPIRE', KEYS[2], ARGV[2])
redis.call('EXPIRE', KEYS[1], ARGV[2])
return 1
";

const CANCEL_FORWARDED: &str = r"
local control = redis.call('GET', KEYS[1])
redis.call('ZCARD', KEYS[2])
if control ~= ARGV[1] then
    return 0
end
return redis.call('DEL', KEYS[1], KEYS[2])
";

// Go 91184ab private_forwarded.go. Decode only to find the message ID.
// Re-encoding the replacement in Lua would round large chat and actor IDs.
const REPLACE_FORWARDED: &str = r"
local ttl = redis.call('PTTL', KEYS[1])
local members = redis.call('ZRANGE', KEYS[1], 0, -1, 'WITHSCORES')
local messageID = tonumber(ARGV[1])
local score = nil
for i = 1, #members, 2 do
    local ok, decoded = pcall(cjson.decode, members[i])
    if ok and type(decoded) == 'table' and decoded.message_id == messageID then
        score = score or members[i + 1]
        redis.call('ZREM', KEYS[1], members[i])
    end
end
if score == nil then
    return 0
end
if ARGV[2] ~= '' then
    redis.call('ZADD', KEYS[1], score, ARGV[2])
    -- Removing a sole member drops its key. Never make a zero-PTTL copy persistent.
    if ttl >= 0 then
        redis.call('PEXPIRE', KEYS[1], ttl)
    end
end
return 1
";

/// Production [`RecapStateStore`] backed by a real Redis server.
#[derive(Clone)]
pub struct RedisRecapStateStore {
    manager: ::redis::aio::ConnectionManager,
}

/// Convert a Redis failure into a redacted error.
///
/// Only the operation name and the error kind survive: the raw error can quote
/// the connection address, credentials, or the stored payload, none of which may
/// reach a log line.
fn redacted(operation: &'static str, error: &::redis::RedisError) -> anyhow::Error {
    anyhow!("recap Redis {operation} failed ({:?})", error.kind())
}

/// Build driver connection details from typed configuration fields.
///
/// Only the scheme, host, and port are ever formatted into a string. The
/// database index and the credentials are attached afterwards as structured
/// settings, so a password-bearing URL is never constructed and cannot leak
/// through a stray format, a `Debug` print, or a driver error.
fn connection_info(config: &RedisConfig) -> Result<redis::ConnectionInfo> {
    let scheme = if config.tls_enabled {
        "rediss"
    } else {
        "redis"
    };
    let info = format!("{scheme}://{}:{}", config.host, config.port)
        .into_connection_info()
        .map_err(|error| redacted("address parsing", &error))?;
    let mut settings = redis::RedisConnectionInfo::default().set_db(i64::from(config.database));
    if let Some(username) = &config.username {
        settings = settings.set_username(username);
    }
    if let Some(password) = &config.password {
        settings = settings.set_password(password);
    }
    Ok(info.set_redis_settings(settings))
}

/// The limits of Go's rueidis client. The driver's own defaults of one second
/// and half a second abandon commands that a briefly busy server still runs.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

impl RedisRecapStateStore {
    /// Connect using `config`.
    ///
    /// Neither the address nor the credentials appear in any log line or error
    /// message; failures are reduced to an operation name and an error kind by
    /// [`redacted`].
    pub async fn connect(config: &RedisConfig) -> Result<Self> {
        let client = ::redis::Client::open(connection_info(config)?)
            .map_err(|error| redacted("client setup", &error))?;
        let limits = ::redis::aio::ConnectionManagerConfig::new()
            .set_connection_timeout(Some(CONNECTION_TIMEOUT))
            .set_response_timeout(Some(RESPONSE_TIMEOUT));
        let manager = ::redis::aio::ConnectionManager::new_with_config(client, limits)
            .await
            .map_err(|error| redacted("connection", &error))?;
        Ok(Self { manager })
    }

    pub(super) fn connection(&self) -> ::redis::aio::ConnectionManager {
        self.manager.clone()
    }

    /// Run reads, repeating them once after the connection dropped, as rueidis
    /// does. The second attempt waits for the manager's new connection. Never
    /// use this for a command that changes data, since it may already have run.
    async fn read<T: ::redis::FromRedisValue>(
        &self,
        reads: &::redis::Pipeline,
    ) -> ::redis::RedisResult<T> {
        match reads.query_async(&mut self.connection()).await {
            Err(error) if error.is_connection_dropped() => {
                reads.query_async(&mut self.connection()).await
            }
            result => result,
        }
    }

    /// The raw string stored at `key`, for integration assertions.
    pub async fn raw_string(&self, key: &str) -> Result<Option<String>> {
        let (value,) = self
            .read(::redis::pipe().get(key))
            .await
            .map_err(|error| redacted("GET", &error))?;
        Ok(value)
    }

    /// Remaining TTL of `key` in seconds, or `None` when it has none.
    pub async fn ttl_seconds(&self, key: &str) -> Result<Option<i64>> {
        let mut connection = self.connection();
        let ttl: i64 = ::redis::cmd("TTL")
            .arg(key)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("TTL", &error))?;
        Ok((ttl >= 0).then_some(ttl))
    }

    /// Delete `keys`, used to keep integration runs non-destructive.
    pub async fn delete_keys(&self, keys: &[String]) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut connection = self.connection();
        let mut command = ::redis::cmd("DEL");
        for key in keys {
            command.arg(key);
        }
        let _: i64 = command
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("DEL", &error))?;
        Ok(())
    }

    pub(super) async fn set_with_ttl(
        &self,
        key: &str,
        value: &str,
        ttl_seconds: i64,
    ) -> Result<()> {
        let mut connection = self.connection();
        let _: () = ::redis::cmd("SET")
            .arg(key)
            .arg(value)
            .arg("EX")
            .arg(ttl_seconds)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("SET", &error))?;
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let mut connection = self.connection();
        let _: i64 = ::redis::cmd("DEL")
            .arg(key)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("DEL", &error))?;
        Ok(())
    }

    async fn expire(&self, key: &str, ttl_seconds: i64) -> Result<()> {
        let mut connection = self.connection();
        let _: i64 = ::redis::cmd("EXPIRE")
            .arg(key)
            .arg(ttl_seconds)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("EXPIRE", &error))?;
        Ok(())
    }

    async fn drain_delete_later_status(&self, user_id: i64) -> Result<DeleteLaterDrain> {
        let key = keys::delete_later_key(user_id);
        let mut connection = self.connection();
        let members: Vec<String> = ::redis::cmd("LRANGE")
            .arg(&key)
            .arg(0_i64)
            .arg(-1_i64)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("LRANGE", &error))?;
        if members.is_empty() {
            return Ok(DeleteLaterDrain {
                messages: Vec::new(),
                delete_error: None,
            });
        }
        let delete_error = self.delete(&key).await.err();
        Ok(DeleteLaterDrain {
            messages: members
                .iter()
                .filter_map(|raw| keys::parse_delete_later_member(raw))
                .collect(),
            delete_error,
        })
    }
}

#[async_trait]
impl RecapStateStore for RedisRecapStateStore {
    async fn put_callback(&self, route: &str, payload_json: &str) -> Result<String> {
        let action_hash = keys::callback_action_hash(payload_json);
        self.set_with_ttl(
            &keys::callback_payload_key(route, &action_hash),
            payload_json,
            keys::CALLBACK_PAYLOAD_TTL_SECONDS,
        )
        .await?;
        Ok(keys::callback_wire_value(route, payload_json))
    }

    async fn get_callback(&self, route: &str, action_hash: &str) -> Result<Option<String>> {
        self.raw_string(&keys::callback_payload_key(route, action_hash))
            .await
    }

    async fn check_manual_recap_rate(
        &self,
        chat_id: i64,
        rate: i64,
        per_seconds: i64,
    ) -> Result<ManualRecapRateResult> {
        if per_seconds <= 0 {
            return Ok(ManualRecapRateResult {
                counted_rate: 0,
                ttl_seconds: 0,
                allowed: true,
            });
        }

        let key = keys::manual_recap_rate_key(chat_id);
        let mut connection = self.connection();
        let counted: Option<String> = ::redis::cmd("GET")
            .arg(&key)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("GET", &error))?;
        let mut counted_rate = counted
            .as_deref()
            .unwrap_or("0")
            .parse::<i64>()
            .map_err(|_| anyhow!("recap Redis GET failed (TypeError)"))?;
        let ttl_seconds: i64 = ::redis::cmd("TTL")
            .arg(&key)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("TTL", &error))?;
        if counted_rate >= rate {
            return Ok(ManualRecapRateResult {
                counted_rate,
                ttl_seconds,
                allowed: false,
            });
        }

        counted_rate += 1;
        let _: () = ::redis::cmd("SET")
            .arg(&key)
            .arg(counted_rate)
            .arg("EX")
            .arg(per_seconds)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("SET", &error))?;
        Ok(ManualRecapRateResult {
            counted_rate,
            ttl_seconds,
            allowed: true,
        })
    }

    async fn put_start_context(
        &self,
        domain: StartContextDomain,
        token: &str,
        json: &str,
    ) -> Result<()> {
        self.set_with_ttl(&domain.key(token), json, keys::START_CONTEXT_TTL_SECONDS)
            .await
    }

    async fn get_start_context(
        &self,
        domain: StartContextDomain,
        token: &str,
    ) -> Result<Option<String>> {
        self.raw_string(&domain.key(token)).await
    }

    async fn forwarded_active(&self, user_id: i64) -> Result<bool> {
        // `GET` and compare, not `EXISTS`: only the literal `1` opens a session.
        Ok(self
            .raw_string(&keys::forwarded_control_key(user_id))
            .await?
            == Some(keys::FORWARDED_CONTROL_ACTIVE_VALUE.to_owned()))
    }

    async fn start_forwarded(&self, user_id: i64) -> Result<()> {
        let mut connection = self.connection();
        ::redis::cmd("EVAL")
            .arg(START_FORWARDED)
            .arg(2)
            .arg(keys::forwarded_control_key(user_id))
            .arg(keys::forwarded_batch_key(user_id))
            .arg(keys::FORWARDED_CONTROL_ACTIVE_VALUE)
            .arg(keys::FORWARDED_SESSION_TTL_SECONDS)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("start forwarded session", &error))
    }

    async fn append_forwarded(&self, user_id: i64, score_ms: i64, json: &str) -> Result<()> {
        let mut connection = self.connection();
        let _: i64 = ::redis::cmd("EVAL")
            .arg(APPEND_FORWARDED)
            .arg(2)
            .arg(keys::forwarded_control_key(user_id))
            .arg(keys::forwarded_batch_key(user_id))
            .arg(keys::FORWARDED_CONTROL_ACTIVE_VALUE)
            .arg(keys::FORWARDED_SESSION_TTL_SECONDS)
            .arg(score_ms)
            .arg(json)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("append forwarded member", &error))?;
        Ok(())
    }

    async fn forwarded_batch(&self, user_id: i64) -> Result<Vec<String>> {
        let mut connection = self.connection();
        let mut members: Vec<String> = ::redis::cmd("ZREVRANGE")
            .arg(keys::forwarded_batch_key(user_id))
            .arg(0_i64)
            .arg(-1_i64)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("ZREVRANGE", &error))?;
        members.reverse();
        Ok(members)
    }

    async fn replace_forwarded(&self, user_id: i64, message_id: i64, json: &str) -> Result<bool> {
        let mut connection = self.connection();
        let replaced: i64 = ::redis::cmd("EVAL")
            .arg(REPLACE_FORWARDED)
            .arg(1)
            .arg(keys::forwarded_batch_key(user_id))
            .arg(message_id)
            .arg(json)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("forwarded batch edit", &error))?;
        Ok(replaced > 0)
    }

    async fn migration(&self, chat_id: i64) -> Result<Option<ChatMigration>> {
        self.raw_string(&keys::chat_migration_key(chat_id))
            .await?
            .as_deref()
            .map(ChatMigration::decode)
            .transpose()
    }

    async fn put_migration(&self, chat_id: i64, marker: ChatMigration) -> Result<()> {
        marker.validate(chat_id)?;
        let mut connection = self.connection();
        let _: ((), ()) = ::redis::pipe()
            .atomic()
            .cmd("SET")
            .arg(keys::chat_migration_key(chat_id))
            .arg(serde_json::to_string(&marker)?)
            .arg("EX")
            .arg(keys::CHAT_MIGRATION_TTL_SECONDS)
            .cmd("SET")
            .arg(keys::moved_to_key(marker.from_chat_id))
            .arg(chat_id)
            .arg("EX")
            .arg(keys::CHAT_MIGRATION_TTL_SECONDS)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("record group migration", &error))?;
        Ok(())
    }

    async fn moved_to(&self, from_chat_id: i64) -> Result<Option<(i64, i64)>> {
        let Some(target) = self.raw_string(&keys::moved_to_key(from_chat_id)).await? else {
            return Ok(None);
        };
        verify_move(self, from_chat_id, &target).await.map(Some)
    }

    async fn edit_stamps(
        &self,
        chat_id: i64,
        message_ids: &[i64],
    ) -> Result<Vec<Option<EditStamp>>> {
        let mut stamps = Vec::with_capacity(message_ids.len());
        // GET surfaces wrong-type errors that MGET would turn into missing
        // values. An empty slice issues no commands.
        for chunk in message_ids.chunks(256) {
            let mut pipe = ::redis::pipe();
            for &id in chunk {
                pipe.cmd("GET").arg(keys::edit_stamp_key(chat_id, id));
            }
            let values: Vec<Option<String>> = self
                .read(&pipe)
                .await
                .map_err(|error| redacted("read edit metadata", &error))?;
            for value in values {
                stamps.push(value.as_deref().map(EditStamp::decode).transpose()?);
            }
        }
        Ok(stamps)
    }

    async fn put_edit_stamp(&self, chat_id: i64, message_id: i64, stamp: EditStamp) -> Result<()> {
        let mut command = ::redis::cmd("SET");
        command
            .arg(keys::edit_stamp_key(chat_id, message_id))
            .arg(serde_json::to_string(&stamp)?);
        // A plain SET also clears a previous applied stamp's expiry.
        if !stamp.pending {
            command.arg("EX").arg(keys::APPLIED_EDIT_TTL_SECONDS);
        }
        let mut connection = self.connection();
        command
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("write edit metadata", &error))
    }

    async fn access_journal(&self, chat_id: i64) -> Result<AccessJournal> {
        match self.raw_string(&keys::access_journal_key(chat_id)).await? {
            None => Ok(AccessJournal::default()),
            Some(raw) => AccessJournal::decode(&raw),
        }
    }

    async fn replace_access_journal(
        &self,
        chat_id: i64,
        expected: &AccessJournal,
        next: &AccessJournal,
    ) -> Result<()> {
        let mut command = ::redis::cmd("EVAL");
        command
            .arg(REPLACE_ACCESS_JOURNAL)
            .arg(1)
            .arg(keys::access_journal_key(chat_id))
            .arg(expected.encode()?.unwrap_or_default())
            .arg(next.encode()?.unwrap_or_default());
        if let Some(ttl) = next.ttl_seconds() {
            command.arg(ttl);
        }
        let written: i64 = command
            .query_async(&mut self.connection())
            .await
            .map_err(|error| redacted("replace access journal", &error))?;
        ensure!(written == 1, "access journal changed");
        Ok(())
    }

    async fn cancel_forwarded(&self, user_id: i64) -> Result<bool> {
        let mut connection = self.connection();
        let deleted: i64 = ::redis::cmd("EVAL")
            .arg(CANCEL_FORWARDED)
            .arg(2)
            .arg(keys::forwarded_control_key(user_id))
            .arg(keys::forwarded_batch_key(user_id))
            .arg(keys::FORWARDED_CONTROL_ACTIVE_VALUE)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("cancel forwarded session", &error))?;
        Ok(deleted > 0)
    }

    async fn push_delete_later(&self, user_id: i64, chat_id: i64, message_id: i32) -> Result<()> {
        if !is_pushable_delete_later(user_id, chat_id, message_id) {
            return Ok(());
        }
        let key = keys::delete_later_key(user_id);
        let mut connection = self.connection();
        let _: i64 = ::redis::cmd("LPUSH")
            .arg(&key)
            .arg(keys::delete_later_member(chat_id, message_id))
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("LPUSH", &error))?;
        self.expire(&key, keys::DELETE_LATER_TTL_SECONDS).await
    }

    async fn drain_delete_later(&self, user_id: i64) -> Result<Vec<(i64, i32)>> {
        let drained = self.drain_delete_later_status(user_id).await?;
        if let Some(delete_error) = drained.delete_error {
            return Err(delete_error);
        }
        Ok(drained.messages)
    }

    async fn drain_delete_later_for_delivery(&self, user_id: i64) -> Result<DeleteLaterDrain> {
        self.drain_delete_later_status(user_id).await
    }

    async fn auto_recap_zadd(&self, member: &str, score_ms: i64) -> Result<()> {
        let mut connection = self.connection();
        let _: i64 = ::redis::cmd("ZADD")
            .arg(keys::AUTO_RECAP_QUEUE_KEY)
            .arg(score_ms)
            .arg(member)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("ZADD", &error))?;
        Ok(())
    }

    async fn auto_recap_zadd_nx(&self, member: &str, score_ms: i64) -> Result<()> {
        let mut connection = self.connection();
        let _: i64 = ::redis::cmd("ZADD")
            .arg(keys::AUTO_RECAP_QUEUE_KEY)
            .arg("NX")
            .arg(score_ms)
            .arg(member)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("ZADD NX", &error))?;
        Ok(())
    }

    async fn auto_recap_zpop_due(&self, now_ms: i64) -> Result<Option<String>> {
        let mut connection = self.connection();
        // Keep the due check and destructive pop together. Another worker
        // cannot replace the score between them, so no restoration is needed.
        ::redis::cmd("EVAL")
            .arg(
                "if redis.call('ZCOUNT', KEYS[1], 0, ARGV[1]) == 0 then return false end
                  return redis.call('ZPOPMIN', KEYS[1], 1)[1]",
            )
            .arg(1)
            .arg(keys::AUTO_RECAP_QUEUE_KEY)
            .arg(now_ms)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("pop due automatic recap", &error))
    }

    async fn auto_recap_zrem(&self, member: &str) -> Result<()> {
        let mut connection = self.connection();
        let _: i64 = ::redis::cmd("ZREM")
            .arg(keys::AUTO_RECAP_QUEUE_KEY)
            .arg(member)
            .query_async(&mut connection)
            .await
            .map_err(|error| redacted("ZREM", &error))?;
        Ok(())
    }
}
