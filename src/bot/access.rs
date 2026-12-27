//! Authorize snapshots and deliveries against the current chat membership.
//! Model calls never hold the lock. A revocation waits for requests already
//! admitted, then blocks the next send and any subsequent persistence.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use crate::{
    db::{Database, feature_flags, recap_options, subscribers},
    redis::recap_state::{AccessJournal, EditStamp, MembershipStatus, RecapStateStore},
};

/// Background media work names the message it describes, and an edit revokes
/// it. A recap registers no message. As in Go, an edit does not stop one that
/// has read its window, and the saved read time prevents its reuse.
#[derive(Default)]
struct Coverage {
    message: OnceLock<i64>,
    // A missing reply parent has no original SQL row to timestamp on edit.
    // Track its last unsafe millisecond separately from actual omissions.
    quote_edits: OnceLock<Vec<(i64, i64)>>,
    stale: AtomicBool,
}

/// Telegram's edit time followed by its update ID. Direct calls use zero.
pub(crate) type EditVersion = (i64, u32);

/// A failed attempt blocks both chats until redelivery. Contradictory group
/// settings remain blocked until an actual transfer succeeds.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum MigrationHold {
    #[default]
    None,
    Attempt,
    Conflict,
}

#[derive(Default)]
pub struct AccessState {
    pub(crate) journal: AccessJournal,
    // Keep confirmed storage separate from stricter local withdrawals.
    confirmed: Option<AccessJournal>,
    pub(crate) restore_failed: bool,
    // A failed first read cannot tell whether a withdrawal is a duplicate.
    // Resolve these IDs against the next successful read before granting access.
    unverified_withdrawals: BTreeSet<(i64, u32)>,
    epoch: u64,
    removed: bool,
    migrated: bool,
    moved_to: Option<(i64, i64)>,
    migration: MigrationHold,
    pending_join: Option<tokio::sync::oneshot::Sender<()>>,
    batch: Option<tokio::sync::watch::Sender<()>>,
    requesters: HashMap<i64, Weak<()>>,
    snapshots: Vec<Weak<Coverage>>,
    // An interrupted or failed edit must not make the old text visible to
    // a *new* reader. Unrelated messages remain available. Only the same
    // or a later version can release an entry.
    missing_edits: BTreeMap<i64, EditVersion>,
    // Carried and post-migration originals can share a numeric message ID.
    // Repairing one must not release an unresolved edit of the other.
    missing_carried: HashMap<i64, (i64, EditVersion)>,
}

impl AccessState {
    /// Only the chat's write guard can publish a replacement record.
    pub(crate) async fn persist(
        &mut self,
        store: Option<&dyn RecapStateStore>,
        chat_id: i64,
    ) -> Result<()> {
        ensure!(!self.restore_failed, "cannot replace unread access state");
        if let Some(store) = store {
            let expected = self.confirmed.as_ref().context("unread access state")?;
            if let Err(error) = store
                .replace_access_journal(chat_id, expected, &self.journal)
                .await
            {
                // A lost response may describe a successful write. Verify
                // against the primary before permitting any later change.
                match store.access_journal(chat_id).await {
                    Ok(saved) if saved == self.journal => {}
                    Ok(saved) if &saved == expected => return Err(error),
                    // A completed record expires in storage while this
                    // process still holds it. That is not a conflict.
                    Ok(saved)
                        if saved == AccessJournal::default()
                            && expected.can_expire()
                            && store
                                .replace_access_journal(chat_id, &saved, &self.journal)
                                .await
                                .is_ok() => {}
                    _ => {
                        self.restore_failed = true;
                        self.invalidate();
                        return Err(error);
                    }
                }
            }
            self.confirmed = Some(self.journal.clone());
        }
        Ok(())
    }

    fn restore(&mut self, mut saved: AccessJournal) {
        let previous = self.confirmed.replace(saved.clone());
        self.restore_failed = false;
        for (actor, update) in std::mem::take(&mut self.unverified_withdrawals) {
            if !saved.completed.contains_key(&update) {
                saved.hold_withdrawal(actor, update);
            }
        }
        if previous.as_ref() == Some(&saved) {
            // The pending write never reached Redis. Preserve the local
            // block while the listener awaits redelivery.
            return;
        }
        if let Some(mut local) = self.journal.membership
            && matches!(
                local.status,
                MembershipStatus::Banned | MembershipStatus::Cleaning
            )
            && saved
                .membership
                .is_none_or(|event| (local.date, local.update_id) > (event.date, event.update_id))
        {
            // A later ban can advance the local boundary past a saved rejoin.
            // Only the departure's own version can authorize new cleanup.
            if local.status == MembershipStatus::Cleaning
                && let Some(departure) = self.journal.departure
            {
                if saved
                    .membership
                    .is_none_or(|event| departure > (event.date, event.update_id))
                {
                    saved.departure = Some(departure);
                } else {
                    local.status = MembershipStatus::Banned;
                }
            }
            // A pending cleanup must still finish even on older records
            // that did not preserve the original departure separately.
            if saved
                .membership
                .is_some_and(|event| event.status == MembershipStatus::Cleaning)
            {
                local.status = MembershipStatus::Cleaning;
            }
            saved.membership = Some(local);
        }
        if let Some(event) = saved.membership {
            self.set_removed(event.status != MembershipStatus::Active);
        }
        // A start or cancel observed during the failed read still awaits
        // redelivery. The older record must not reopen its batch.
        if let Some(local) = self.journal.forwarded.filter(|event| event.pending)
            && saved
                .forwarded
                .is_none_or(|event| (local.date, local.update_id) > (event.date, event.update_id))
        {
            saved.forwarded = Some(local);
        }
        for (&id, edit) in &saved.carried {
            self.changing_carried(id, edit.cutoff, (edit.edited_at, edit.update_id));
        }
        for (&id, edit) in &saved.edits {
            self.changing_message(id, (edit.edited_at, edit.update_id));
        }
        self.journal = saved;
    }

    pub(crate) fn hold_withdrawal(&mut self, actor: i64, update_id: u32) {
        self.journal.hold_withdrawal(actor, update_id);
        if self.restore_failed {
            self.unverified_withdrawals.insert((actor, update_id));
        }
    }

    pub(crate) fn membership_confirmed(&self) -> bool {
        self.confirmed
            .as_ref()
            .is_some_and(|saved| saved.membership == self.journal.membership)
    }

    /// A subscription command must follow the actor's last withdrawal. Direct
    /// calls have no update ID and carry no ordering evidence.
    pub(crate) fn can_subscribe(&self, actor: i64, update_id: u32) -> bool {
        !self.is_blocked()
            && !self.journal.withdrawals.contains(&actor)
            && (update_id == 0 || self.last_withdrawal(actor).is_none_or(|id| id < update_id))
    }

    fn last_withdrawal(&self, actor: i64) -> Option<u32> {
        self.journal
            .subscriptions
            .get(&actor)
            .filter(|order| order.expires_at > chrono::Utc::now().timestamp())
            .map(|order| order.update_id)
    }

    pub(crate) fn has_withdrawn(&self, actor: i64) -> bool {
        self.journal.withdrawals.contains(&actor) || self.last_withdrawal(actor).is_some()
    }

    /// Only compare a private message with a private start. A cancel may
    /// have come from a group and have an unrelated message ID.
    pub(crate) fn accepts_batch_message(&self, date: i64, message_id: i64, update_id: u32) -> bool {
        self.journal.forwarded.is_none_or(|event| {
            !event.pending
                && (update_id == 0
                    || ((date, update_id) > (event.date, event.update_id)
                        && (!event.active || date != event.date || message_id > event.message_id)))
        })
    }

    fn register_snapshot(&mut self) -> Arc<Coverage> {
        let watch = Arc::new(Coverage::default());
        self.snapshots.retain(|watch| watch.strong_count() != 0);
        self.snapshots.push(Arc::downgrade(&watch));
        watch
    }

    pub(crate) fn changing_message(&mut self, id: i64, version: EditVersion) {
        let held = self.missing_edits.entry(id).or_insert(version);
        *held = version.max(*held);
        self.invalidate_snapshots(id);
    }

    fn invalidate_snapshots(&mut self, id: i64) {
        self.snapshots.retain(|watch| {
            let Some(watch) = watch.upgrade() else {
                return false;
            };
            if watch.message.get() == Some(&id) {
                watch.stale.store(true, Ordering::Release);
            }
            true
        });
    }

    pub(crate) fn confirmed_message(&mut self, id: i64, version: EditVersion) {
        if self.unresolved_edit(id).is_some_and(|held| held <= version) {
            self.missing_edits.remove(&id);
        }
    }

    pub(crate) fn unresolved_edit(&self, id: i64) -> Option<EditVersion> {
        self.missing_edits.get(&id).copied()
    }

    /// The ordinary receipt could not be reserved. Keep its version, without
    /// any text, so that a restart cannot expose the superseded copy.
    pub(crate) async fn hold_edit(
        &mut self,
        store: &dyn RecapStateStore,
        chat_id: i64,
        id: i64,
        stamp: EditStamp,
    ) {
        let version = |edit: &EditStamp| (edit.edited_at, edit.update_id);
        let held = self.journal.edits.entry(id).or_insert(stamp);
        if version(held) < version(&stamp) {
            *held = stamp;
        }
        // The local exclusion remains if this write also fails.
        if self.persist(Some(store), chat_id).await.is_err() {
            tracing::warn!("could not retain an unresolved edit version");
        }
    }

    /// Release an exclusion once this or a later version is safely stored.
    pub(crate) async fn settle_edit(
        &mut self,
        store: Option<&dyn RecapStateStore>,
        chat_id: i64,
        id: i64,
        version: EditVersion,
    ) -> bool {
        if let Some(held) = self.journal.edits.get(&id).copied()
            && (held.edited_at, held.update_id) <= version
        {
            self.journal.edits.remove(&id);
            if self.persist(store, chat_id).await.is_err() {
                self.journal.edits.insert(id, held);
                return false;
            }
        }
        self.confirmed_message(id, version);
        true
    }

    pub(crate) fn carry_missing_edits(&mut self, source: &mut Self, cutoff: i64) {
        self.missing_carried.extend(
            std::mem::take(&mut source.missing_edits)
                .into_iter()
                .map(|(id, version)| (id, (cutoff, version))),
        );
    }

    pub(crate) fn changing_carried(&mut self, id: i64, cutoff: i64, version: EditVersion) {
        let held = self.missing_carried.entry(id).or_insert((cutoff, version));
        *held = (cutoff, version.max(held.1));
    }

    pub(crate) fn confirmed_carried(&mut self, id: i64, version: EditVersion) {
        if self
            .missing_carried
            .get(&id)
            .is_some_and(|(_, held)| *held <= version)
        {
            self.missing_carried.remove(&id);
        }
    }

    pub(crate) fn message_visible(&self, id: i64) -> bool {
        !self.missing_edits.contains_key(&id)
    }

    pub(crate) fn batch_cleared(&mut self) {
        self.missing_edits.clear();
        self.journal.edits.clear();
    }

    /// A receiver belongs to this one collection. Dropping the sender
    /// interrupts a preview or summary without holding the user lock.
    pub(crate) fn watch_batch(&mut self) -> tokio::sync::watch::Receiver<()> {
        self.batch
            .get_or_insert_with(|| tokio::sync::watch::channel(()).0)
            .subscribe()
    }

    pub(crate) fn accepts_original(&self, id: i64) -> bool {
        !self.is_blocked() && self.message_visible(id)
    }

    pub(crate) fn migrated_to(&self) -> Option<(i64, i64)> {
        self.moved_to
    }

    pub(crate) fn finish_migration(&mut self, destination: i64, cutoff: i64) {
        self.moved_to = Some((destination, cutoff));
        self.mark_migrated();
    }

    pub fn invalidate(&mut self) {
        self.pending_join.take();
        self.batch.take();
        self.epoch = self.epoch.wrapping_add(1);
    }
    /// Remove all in-flight leases for this actor. A later rejoin can only
    /// create a new lease and cannot resurrect an old generation.
    pub fn departed(&mut self, actor_id: i64) {
        self.requesters.remove(&actor_id);
    }

    fn requester(&mut self, actor: i64) -> Arc<()> {
        self.requesters.retain(|_, token| token.strong_count() != 0);
        let token = self.requesters.entry(actor).or_default();
        let lease = token.upgrade().unwrap_or_else(|| Arc::new(()));
        *token = Arc::downgrade(&lease);
        lease
    }

    fn still_present(&self, actor: i64, lease: &Arc<()>) -> bool {
        self.requesters
            .get(&actor)
            .is_some_and(|token| token.ptr_eq(&Arc::downgrade(lease)))
    }

    pub fn is_blocked(&self) -> bool {
        self.restore_failed || self.delivery_revoked()
    }

    /// Distinguish a confirmed revocation from a failed restoration. Only
    /// the latter can schedule a new eligibility check, never a delivery.
    pub(crate) fn delivery_revoked(&self) -> bool {
        self.removed
            || self.migrated
            || self.has_migration_conflict()
            || self.pending_join.is_some()
            || self
                .journal
                .forwarded
                .is_some_and(|boundary| boundary.pending)
    }

    pub fn is_removed(&self) -> bool {
        self.removed
    }

    /// A membership update can precede Telegram's migrate_from service message.
    /// Do not let a default settings row occupy the destination in between.
    pub fn defer_first_join(&mut self) -> Option<(u64, tokio::sync::oneshot::Receiver<()>)> {
        if self.is_blocked() {
            return None;
        }
        let (cancel, rx) = tokio::sync::oneshot::channel();
        self.pending_join = Some(cancel);
        Some((self.epoch, rx))
    }

    pub fn finish_first_join(&mut self, epoch: u64) -> bool {
        self.epoch == epoch && self.pending_join.take().is_some() && !self.is_blocked()
    }

    pub fn has_migration_conflict(&self) -> bool {
        self.migration != MigrationHold::None
    }

    pub(crate) fn migration_pending(&self) -> bool {
        self.migration == MigrationHold::Attempt
    }

    pub(crate) fn begin_migration(&mut self) {
        self.invalidate();
        if self.migration == MigrationHold::None {
            self.migration = MigrationHold::Attempt;
        }
    }

    /// The event is complete without a transfer. No redelivery can clear the
    /// marker of an earlier attempt after this point.
    pub(crate) fn abandon_migration(&mut self) {
        if self.migration == MigrationHold::Attempt {
            self.migration = MigrationHold::None;
        }
    }

    pub fn mark_migration_conflict(&mut self) {
        self.invalidate();
        self.migration = MigrationHold::Conflict;
    }

    pub fn clear_migration_conflict(&mut self) {
        self.migration = MigrationHold::None;
    }

    pub fn is_migrated(&self) -> bool {
        self.migrated
    }
    pub fn mark_migrated(&mut self) {
        self.invalidate();
        self.migrated = true;
        self.removed = true;
    }
    pub fn set_removed(&mut self, removed: bool) {
        if self.migrated {
            return;
        }
        if removed || self.removed != removed {
            self.invalidate();
        }
        self.removed = removed;
    }
}

type AccessMap = HashMap<i64, Arc<RwLock<AccessState>>>;

/// Group messages that Telegram must deliver again, because Redis could not
/// confirm them, and the time of the last read that failed only after a wait.
#[derive(Default)]
struct Postponed {
    messages: HashMap<(i64, i64), Instant>,
    failed_at: Option<Instant>,
}

/// Telegram keeps an undelivered update for this long.
const UPDATE_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
/// Long enough for the rest of a polling batch, short enough that a busy
/// webhook soon tries Redis again.
const REDIS_RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default, Clone)]
pub struct ChatAccess {
    chats: Arc<Mutex<AccessMap>>,
    postponed: Arc<Mutex<Postponed>>,
    store: Option<Arc<dyn RecapStateStore>>,
}

pub type AccessGuard = OwnedRwLockReadGuard<AccessState>;

impl ChatAccess {
    pub(super) fn with_store(&self, store: Option<Arc<dyn RecapStateStore>>) -> Self {
        Self {
            chats: self.chats.clone(),
            postponed: self.postponed.clone(),
            store,
        }
    }

    /// Keep edits of this message back until it has been delivered again.
    pub(crate) fn postpone_original(&self, chat: i64, id: i64, waited: Duration) {
        let mut postponed = self.postponed.lock().expect("postponed messages");
        postponed
            .messages
            .retain(|_, since| since.elapsed() < UPDATE_RETENTION);
        postponed.messages.insert((chat, id), Instant::now());
        if waited >= REDIS_RETRY_INTERVAL {
            postponed.failed_at = Some(Instant::now());
        }
    }

    pub(crate) fn accept_original(&self, chat: i64, id: i64) {
        let mut postponed = self.postponed.lock().expect("postponed messages");
        postponed.messages.remove(&(chat, id));
    }

    pub(crate) fn awaits_original(&self, chat: i64, id: i64) -> bool {
        let postponed = self.postponed.lock().expect("postponed messages");
        postponed
            .messages
            .get(&(chat, id))
            .is_some_and(|since| since.elapsed() < UPDATE_RETENTION)
    }

    /// Whether another message has just waited for Redis in vain.
    pub(crate) fn redis_just_failed(&self) -> bool {
        let postponed = self.postponed.lock().expect("postponed messages");
        postponed
            .failed_at
            .is_some_and(|at| at.elapsed() < REDIS_RETRY_INTERVAL)
    }

    fn entry(&self, id: i64) -> Arc<RwLock<AccessState>> {
        let mut chats = self.chats.lock().expect("chat access map");
        // Keep revoked chats and live leases. Drop dormant active entries
        // without disturbing a lock held or awaited by any operation.
        if chats.len() >= 1024 {
            chats.retain(|_, lock| {
                Arc::strong_count(lock) > 1
                    || !lock.try_read().is_ok_and(|s| {
                        !s.is_blocked()
                            && s.missing_edits.is_empty()
                            && s.snapshots.iter().all(|watch| watch.strong_count() == 0)
                            // Dropping this sender would cancel a private
                            // capture that is still waiting for a preview.
                            && s.batch.as_ref().is_none_or(|b| b.receiver_count() == 0)
                            && s.missing_carried.is_empty()
                            && s.journal.withdrawals.is_empty()
                    })
            });
        }
        chats.entry(id).or_default().clone()
    }

    /// Load a previous writer's incomplete withdrawals before granting any
    /// access. An unavailable or malformed record cannot become an empty one.
    async fn state(&self, id: i64) -> Arc<RwLock<AccessState>> {
        let state = self.entry(id);
        if let Some(store) = self.store.as_deref() {
            {
                let guard = state.read().await;
                if guard.confirmed.is_some() && !guard.restore_failed {
                    return state.clone();
                }
            }
            let mut guard = state.write().await;
            if guard.confirmed.is_none() || guard.restore_failed {
                match store.access_journal(id).await {
                    Ok(journal) => guard.restore(journal),
                    Err(_) => {
                        guard.restore_failed = true;
                        tracing::warn!("could not verify previous access withdrawals");
                    }
                }
            }
        }
        state
    }

    pub async fn write(&self, chat_id: i64) -> OwnedRwLockWriteGuard<AccessState> {
        self.state(chat_id).await.write_owned().await
    }

    pub(crate) async fn read_state(&self, chat_id: i64) -> AccessGuard {
        self.state(chat_id).await.read_owned().await
    }

    /// A deep link proves neither membership nor the lifetime of the chat.
    /// The lookup may be slow. Do not block a departure while waiting for it.
    pub(crate) async fn verify_requester(
        &self,
        chat_id: i64,
        actor: i64,
        check: impl Future<Output = bool>,
    ) -> Option<OwnedRwLockWriteGuard<AccessState>> {
        let state = self.state(chat_id).await;
        let (epoch, lease) = {
            let mut guard = state.write().await;
            if guard.is_blocked() {
                return None;
            }
            (guard.epoch, guard.requester(actor))
        };
        if !check.await {
            return None;
        }
        let guard = state.write_owned().await;
        (guard.epoch == epoch && !guard.is_blocked() && guard.still_present(actor, &lease))
            .then_some(guard)
    }

    pub async fn begin(&self, db: &Database, chat_id: i64) -> Result<RecapAccess> {
        self.issue(db, chat_id, None).await
    }

    pub async fn begin_manual(
        &self,
        db: &Database,
        chat_id: i64,
        actor_id: i64,
    ) -> Result<RecapAccess> {
        self.issue(db, chat_id, Some(actor_id)).await
    }

    async fn issue(&self, db: &Database, chat_id: i64, actor: Option<i64>) -> Result<RecapAccess> {
        let state = self.state(chat_id).await;
        let mut snapshot = state.write().await;
        ensure!(!snapshot.is_blocked(), "bot no longer present");
        let flags = feature_flags::find_one_for_groups(db, chat_id, "")
            .await?
            .filter(|f| f.feature_chat_histories_recap)
            .context("recaps no longer enabled")?;
        let requester = actor.map(|actor| (actor, snapshot.requester(actor)));
        let epoch = snapshot.epoch;
        let coverage = snapshot.register_snapshot();
        drop(snapshot);
        Ok(RecapAccess {
            chats: self.clone(),
            coverage,
            db: db.clone(),
            state,
            chat_id,
            epoch,
            flag_id: Some(flags.id),
            requester,
        })
    }

    pub async fn forwarded(&self, db: &Database, user_id: i64) -> RecapAccess {
        let state = self.state(user_id).await;
        let mut guard = state.write().await;
        let epoch = guard.epoch;
        let coverage = guard.register_snapshot();
        drop(guard);
        RecapAccess {
            chats: self.clone(),
            coverage,
            db: db.clone(),
            state,
            chat_id: user_id,
            epoch,
            flag_id: None,
            requester: None,
        }
    }
}

#[derive(Clone)]
pub struct RecapAccess {
    chats: ChatAccess,
    coverage: Arc<Coverage>,
    db: Database,
    state: Arc<RwLock<AccessState>>,
    chat_id: i64,
    epoch: u64,
    flag_id: Option<String>,
    requester: Option<(i64, Arc<()>)>,
}
impl RecapAccess {
    /// Register the message before releasing the access read guard that proved
    /// its version. A pending edit then knows which media work to revoke.
    pub(crate) fn observe(&self, message_id: i64) -> Result<()> {
        ensure!(
            self.coverage.message.set(message_id).is_ok(),
            "media work already has a message"
        );
        Ok(())
    }

    pub(crate) async fn window(
        &self,
        guard: &AccessGuard,
        before: chrono::Duration,
        store: Option<&dyn crate::redis::recap_state::RecapStateStore>,
        manual_reuse: bool,
    ) -> Result<crate::db::chat_history::RecapWindow> {
        let mut window =
            crate::db::chat_history::find_recap_window(&self.db, self.chat_id, before).await?;
        // Only quoted gaps can refer to absent originals. Never enumerate
        // all numbers between two sparse Telegram message IDs.
        let mut quoted = BTreeSet::new();
        if manual_reuse
            && let (Some(first), Some(last)) = (window.histories.first(), window.histories.last())
        {
            for row in &window.histories {
                let id = row.replied_to_message_id;
                if id > 0
                    && (first.message_id..=last.message_id).contains(&id)
                    && window
                        .histories
                        .binary_search_by_key(&id, |h| h.message_id)
                        .is_err()
                {
                    quoted.insert(id);
                }
            }
        }
        let mut quote_edits = Vec::new();
        let mut excluded: BTreeSet<_> = guard.missing_edits.keys().copied().collect();
        let mut carried: HashMap<_, _> = guard
            .missing_carried
            .iter()
            .map(|(&id, &(cutoff, _))| (id, cutoff))
            .collect();
        if let Some(store) = store {
            let ids: Vec<_> = window
                .histories
                .iter()
                .map(|h| h.message_id)
                .chain(quoted.iter().copied())
                .collect();
            let stamps = store.edit_stamps(self.chat_id, &ids).await?;
            for (id, stamp) in ids.into_iter().zip(stamps) {
                if let Some(stamp) = stamp
                    && quoted.contains(&id)
                {
                    quote_edits.push((id, quote_edit_cutoff(stamp)));
                } else if stamp.is_some_and(|s| s.pending || s.removed) {
                    excluded.insert(id);
                }
            }
            if window.histories.iter().any(|r| r.chat_type == "supergroup")
                && let Some(marker) = store.migration(self.chat_id).await?
            {
                let old_ids: Vec<_> = window
                    .histories
                    .iter()
                    .filter(|r| marker.carried_over(r.chatted_at))
                    .map(|r| r.message_id)
                    .chain(quoted.iter().copied())
                    .collect();
                if !old_ids.is_empty() {
                    // An edit still addressed to the old group may fail before
                    // it can identify this one. Hold its state, then read the
                    // receipts. Both locks follow numeric order, as in a
                    // migration, since a supergroup ID is lower.
                    let source = self.chats.state(marker.from_chat_id).await;
                    let source = source.read().await;
                    ensure!(!source.restore_failed, "previous group edits unavailable");
                    carried.extend(
                        old_ids
                            .iter()
                            .filter(|id| !source.message_visible(**id))
                            .map(|id| (*id, marker.migrated_at_ms)),
                    );
                }
                let stamps = store.edit_stamps(marker.from_chat_id, &old_ids).await?;
                for (id, stamp) in old_ids.into_iter().zip(stamps) {
                    if let Some(stamp) = stamp
                        && quoted.contains(&id)
                    {
                        quote_edits.push((id, quote_edit_cutoff(stamp)));
                    } else if stamp.is_some_and(|s| s.pending || s.removed) {
                        carried.insert(id, marker.migrated_at_ms);
                    }
                }
            }
        }
        if !excluded.is_empty() || !carried.is_empty() {
            window.histories.retain_mut(|row| {
                if excluded.contains(&row.replied_to_message_id)
                    || carried.contains_key(&row.replied_to_message_id)
                {
                    row.replied_to_text.clear();
                }
                !excluded.contains(&row.message_id)
                    && !carried
                        .get(&row.message_id)
                        .is_some_and(|cutoff| row.chatted_at <= *cutoff)
            });
            excluded.extend(carried.into_keys());
            window.dropped_message_ids.extend(excluded);
        }
        if !quote_edits.is_empty() {
            self.coverage
                .quote_edits
                .set(quote_edits)
                .map_err(|_| anyhow::anyhow!("recap already has a snapshot"))?;
        }
        Ok(window)
    }

    pub(crate) fn can_reuse(&self, log: &crate::db::recap_logs::ReusableRecap) -> bool {
        self.coverage.quote_edits.get().is_none_or(|edits| {
            !edits.iter().any(|&(id, cutoff)| {
                (log.first_message_id..=log.last_message_id).contains(&id)
                    && log.created_at <= cutoff
            })
        })
    }

    pub async fn read(&self) -> Result<AccessGuard> {
        let guard = self.state.clone().read_owned().await;
        ensure!(
            !self.coverage.stale.load(Ordering::Acquire),
            "message was edited"
        );
        ensure!(
            !guard.is_blocked() && guard.epoch == self.epoch,
            "recap permission expired"
        );
        if let Some((actor, lease)) = &self.requester {
            ensure!(
                guard.still_present(*actor, lease),
                "requester left the group"
            );
        }
        if let Some(flag_id) = &self.flag_id {
            let current = feature_flags::find_one_for_groups(&self.db, self.chat_id, "").await?;
            ensure!(
                current.is_some_and(|f| f.feature_chat_histories_recap && &f.id == flag_id),
                "recap source changed"
            );
        }
        Ok(guard)
    }

    pub async fn authorize_group(&self) -> Result<AccessGuard> {
        let guard = self.read().await?;
        ensure!(
            self.flag_id.is_some(),
            "private batch has no group destination"
        );
        let options = recap_options::find_one(&self.db, self.chat_id).await?;
        ensure!(
            options.is_none_or(|o| o.auto_recap_send_mode == 0),
            "public posting disabled"
        );
        Ok(guard)
    }

    pub async fn authorize_subscriber(
        &self,
        user_id: i64,
        original_row_id: &str,
    ) -> Result<AccessGuard> {
        let guard = self.read().await?;
        ensure!(
            self.flag_id.is_some()
                && !guard.journal.withdrawals.contains(&user_id)
                && subscribers::list(&self.db, self.chat_id)
                    .await?
                    .iter()
                    .any(|s| s.user_id == user_id && s.id == original_row_id),
            "subscription no longer active"
        );
        Ok(guard)
    }

    pub async fn authorize_manual(
        &self,
        destination_id: i64,
        actor_id: i64,
    ) -> Result<AccessGuard> {
        if self.flag_id.is_some() && destination_id == self.chat_id {
            self.authorize_group().await
        } else {
            ensure!(
                actor_id > 0
                    && actor_id == destination_id
                    && (self.flag_id.is_some() || actor_id == self.chat_id),
                "wrong private recipient"
            );
            self.read().await
        }
    }

    pub fn source_chat_id(&self) -> i64 {
        self.chat_id
    }
}

fn quote_edit_cutoff(stamp: crate::redis::recap_state::EditStamp) -> i64 {
    if stamp.pending || stamp.removed || stamp.edited_at <= 0 {
        return i64::MAX;
    }
    // The edit may have arrived well after its one-second Telegram timestamp.
    // Same-millisecond snapshots can also predate the local commit.
    let Some(applied) = stamp.applied_at_ms.filter(|&t| t > 0) else {
        return i64::MAX;
    };
    applied.max(stamp.edited_at.saturating_mul(1_000).saturating_add(999))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{AccessJournal, AccessState, ChatAccess};

    #[test]
    fn a_legacy_cleanup_survives_a_ban_without_inventing_a_departure_time() {
        use crate::redis::recap_state::{MembershipStamp, MembershipStatus};

        let mut state = AccessState::default();
        state.journal.membership = Some(MembershipStamp {
            date: 30,
            update_id: 3,
            status: MembershipStatus::Banned,
        });
        state.restore(AccessJournal {
            membership: Some(MembershipStamp {
                date: 20,
                update_id: 2,
                status: MembershipStatus::Cleaning,
            }),
            ..Default::default()
        });
        let event = state.journal.membership.unwrap();
        assert_eq!(event.status, MembershipStatus::Cleaning);
        assert_eq!(event.update_id, 3);
        assert!(state.journal.departure.is_none());
        assert!(state.is_blocked());
    }

    #[test]
    fn restoring_withdrawals_keeps_each_unfinished_update_for_the_same_actor() {
        let mut state = AccessState {
            restore_failed: true,
            ..Default::default()
        };
        for update in [10, 11, 12, 12, 13] {
            state.hold_withdrawal(42, update);
        }
        state.hold_withdrawal(43, 14);
        state.hold_withdrawal(44, 0);
        state.hold_withdrawal(45, 15);
        let mut saved = AccessJournal::default();
        saved.withdrawals.extend([42, 45]);
        saved.withdrawal_updates.insert(42, [9].into());
        saved.completed.extend([(13, i64::MAX), (14, i64::MAX)]);
        state.restore(saved);
        assert_eq!(state.journal.withdrawals, [42, 44, 45].into());
        assert_eq!(
            state.journal.withdrawal_updates[&42],
            [9, 10, 11, 12].into()
        );
        assert!(!state.journal.withdrawal_updates.contains_key(&44));
        assert!(!state.journal.withdrawal_updates.contains_key(&45));
        assert!(state.unverified_withdrawals.is_empty());
    }

    /// A read that fails at once costs nothing. Skipping others after it
    /// would let one damaged record hold up every group.
    #[test]
    fn only_a_slow_failure_lets_the_next_messages_skip_redis() {
        let access = ChatAccess::default();
        access.postpone_original(-1, 7, Duration::from_millis(5));
        assert!(access.awaits_original(-1, 7));
        assert!(!access.redis_just_failed());

        access.postpone_original(-1, 8, Duration::from_secs(6));
        assert!(access.redis_just_failed());

        access.accept_original(-1, 7);
        assert!(!access.awaits_original(-1, 7));
        assert!(access.awaits_original(-1, 8));
        assert!(!access.awaits_original(-2, 8));
    }

    #[tokio::test]
    async fn dropping_dormant_chats_keeps_a_private_capture_that_is_still_running() {
        let access = ChatAccess::default();
        let running = access.write(42).await.watch_batch();
        drop(access.write(43).await.watch_batch());
        for chat in 1_000..2_100 {
            drop(access.read_state(chat).await);
        }
        assert!(
            running.has_changed().is_ok(),
            "an active session was closed"
        );
        let chats = access.chats.lock().unwrap();
        assert!(chats.contains_key(&42));
        assert!(!chats.contains_key(&43), "a finished capture is dormant");
        assert!(chats.len() < 1_100);
    }
}
