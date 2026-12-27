//! Go 91184ab message middleware, ported from
//! `internal/bots/telegram/middlewares/record_messsages.go` and
//! `internal/bots/telegram/middlewares/sync_with_edit_messages.go`.
//!
//! Go runs every middleware synchronously with a no-op `next`, then dispatches
//! the update independently after the middleware loop. The router therefore
//! awaits these taps before its migration and command branches. An early
//! return, disabled chat, or storage failure skips only persistence and never
//! suppresses the later Telegram dispatch.
//!
//! # Logging
//!
//! Go logs `err.Error()` and a debug line carrying the chat identifier and the
//! message text. Every line below is a fixed string instead: no chat or user
//! identifier, no name, no message text, no URL, no serialized payload, and no
//! formatted error reaches the log.

use std::sync::Arc;

use tokio::sync::watch;
use tracing::warn;

use crate::{
    bot::{
        access::{AccessState, ChatAccess, EditVersion},
        context::AppContext,
        handlers::recap_manual::to_go_json,
    },
    db::{Database, chat_history, feature_flags},
    redis::recap_state::{CarriedEdit, EditStamp, RecapStateStore},
    services::message_capture::{
        CapturedMessage, DynMessagePreprocessor, MediaDraft, captured_message_with_wire,
        private_forwarded_replay_entry,
    },
};

/// Telegram's wire spellings for the chat types Go's `RecordMessage` accepts.
const CHAT_TYPE_GROUP: &str = "group";
const CHAT_TYPE_SUPERGROUP: &str = "supergroup";
const CHAT_TYPE_PRIVATE: &str = "private";

/// Go's `RecordMessage`, entered from the router with the typed update.
///
/// `false` asks for redelivery when access could not be restored or a
/// pending migration may still move the group's capture policy.
pub async fn record_message(ctx: Arc<AppContext>, msg: teloxide::types::Message) -> bool {
    record_incoming_message(ctx, msg, None).await
}

pub(crate) async fn record_incoming_message(
    ctx: Arc<AppContext>,
    msg: teloxide::types::Message,
    wire: Option<&serde_json::Value>,
) -> bool {
    let sender_user_id = msg.from.as_ref().map(|user| user.id.0 as i64);
    let captured = captured_message_with_wire(&msg, wire);
    let (chat, id) = (captured.chat.id, captured.message_id);

    let started = std::time::Instant::now();
    let decided = capture(
        &ctx.db,
        ctx.recap_state.as_deref(),
        ctx.message_preprocessor.as_deref(),
        &captured,
        sender_user_id,
        Some(&ctx),
    )
    .await;
    if decided {
        ctx.access.accept_original(chat, id);
    } else {
        ctx.access.postpone_original(chat, id, started.elapsed());
    }
    decided
}

/// Direct, typed entry point for transports without the surrounding update.
pub async fn record_edited_message(ctx: Arc<AppContext>, msg: teloxide::types::Message) {
    let _ = record_ordered_edit(ctx, msg, 0, None).await;
}

/// Only complete the update receipt after both shared stores are safe to read.
/// Telegram may send an older edit (or an identical retry) after a newer one.
pub(crate) async fn record_ordered_edit(
    ctx: Arc<AppContext>,
    msg: teloxide::types::Message,
    update_id: u32,
    wire: Option<&serde_json::Value>,
) -> bool {
    let captured = captured_message_with_wire(&msg, wire);
    if !captured.is_recordable() {
        return true;
    }
    let removed = provisional(ctx.message_preprocessor.as_deref(), &captured).is_empty();
    // The original has no row yet. Finishing its correction first would make
    // the redelivered original look outdated, and neither text would be
    // stored. A removal must win at once, so that nothing processes the body.
    if !removed
        && ctx
            .access
            .awaits_original(captured.chat.id, captured.message_id)
    {
        return false;
    }
    let mut edit = Edit {
        db: &ctx.db,
        batch: None,
        state: ctx.recap_state.as_deref(),
        access: Some(&ctx.access),
        message: &captured,
        sender: msg.from.as_ref().map(|user| user.id.0 as i64),
        version: (
            msg.edit_date().map_or(0, |time| time.timestamp()),
            update_id,
        ),
    };
    let (chat, id, version) = (captured.chat.id, captured.message_id, edit.version);
    let mut stamp = EditStamp {
        edited_at: version.0,
        applied_at_ms: None,
        update_id,
        pending: true,
        removed,
    };
    let mut guard = ctx.access.write(chat).await;
    if captured.chat.kind == CHAT_TYPE_PRIVATE {
        if !guard.accepts_batch_message(captured.date, id, update_id) {
            return true;
        }
        edit.batch = Some(guard.watch_batch());
    }
    // A later edit still awaits its own redelivery. An earlier one must not
    // replace the stored text or release that exclusion.
    if update_id != 0 && guard.unresolved_edit(id).is_some_and(|held| version < held) {
        return true;
    }
    // The one short route per source chat serializes redeliveries. A retired
    // source is handled against the carried rows at the destination instead.
    if let Some(state) = edit.state {
        let known = guard.migrated_to();
        let moved = if captured.chat.kind == CHAT_TYPE_GROUP && known.is_none() {
            match state.moved_to(chat).await {
                Ok(moved) => moved,
                Err(_) => {
                    // The destination cannot be named here. A text-free
                    // reservation still withholds the copy it carried.
                    withhold_edit(&mut guard, state, chat, id, stamp).await;
                    warn!("failed to verify the original group of an edit");
                    return false;
                }
            }
        } else {
            known
        };
        if let Some((destination, cutoff)) = moved {
            // Both migration queues are serialized at intake. Never wait
            // for the destination lock with the source lock held.
            drop(guard);
            let mut target = ctx.access.write(destination).await;
            // A mapping can precede the SQL commit. A late membership
            // update may have recreated a flag but no original or quote.
            let held = if known.is_some() {
                Ok(None)
            } else {
                chat_history::retained_text(&ctx.db, chat, id, 0).await
            };
            if !matches!(held, Ok(Some(_))) {
                let repair = CarriedEdit {
                    cutoff,
                    edited_at: if stamp.edited_at > 0 {
                        stamp.edited_at
                    } else {
                        captured.date
                    },
                    update_id,
                };
                let success = edit
                    .repair_carried(&mut target, destination, repair, stamp, held.is_ok())
                    .await;
                drop(target);
                if !success {
                    warn!("carried edit requires redelivery");
                    return false;
                }
                let mut source = ctx.access.write(chat).await;
                return source.settle_edit(edit.state, chat, id, version).await;
            }
            drop(target);
            guard = ctx.access.write(chat).await;
        }
        let prior = match state.edit_stamps(chat, &[id]).await {
            Ok(stamps) => stamps.into_iter().next().flatten(),
            Err(_) => {
                guard.changing_message(id, version);
                guard.hold_edit(state, chat, id, stamp).await;
                warn!("failed to check edit ordering");
                return false;
            }
        };
        if let Some(previous) = prior {
            let seen = (previous.edited_at, previous.update_id);
            let incoming = (stamp.edited_at, stamp.update_id);
            if incoming < seen || (incoming == seen && !previous.pending) {
                // The final write may have succeeded without its reply. A
                // completed receipt is proof that its own text was stored.
                return previous.pending || guard.settle_edit(edit.state, chat, id, seen).await;
            }
            stamp.removed |= previous.removed;
        } else {
            // An edit can arrive before the original update. Remember its
            // version for enabled sources even if there is no body to edit.
            // Do not store metadata for inactive sources without a copy.
            match edit.eligible_source().await {
                Ok(true) => {}
                Ok(false) => return guard.settle_edit(edit.state, chat, id, version).await,
                Err(_) => {
                    // The last version may still be readable. Reserve a
                    // pending receipt and try the actual storage operation.
                    warn!("could not confirm whether an edited message was held");
                }
            }
        }
        guard.changing_message(id, version);
        if state.put_edit_stamp(chat, id, stamp).await.is_err() {
            guard.hold_edit(state, chat, id, stamp).await;
            warn!("failed to reserve edit receipt");
            return false;
        }
    } else {
        guard.changing_message(id, version);
    }
    // Reserve the existing position while the replacement is being
    // composed. A failed storage operation drops only this reservation.
    let reservation = ctx.media.as_ref().and_then(|queue| queue.pause(chat, id));
    drop(guard);
    let outcome = edit
        .sync(ctx.message_preprocessor.as_deref(), stamp.removed)
        .await;
    let Some(outcome) = outcome else { return false };
    if let Some(state) = edit.state {
        stamp.pending = false;
        stamp.removed = outcome.removed;
        stamp.applied_at_ms = Some(crate::db::codec::now_unix_millis());
        let committed = state.put_edit_stamp(chat, id, stamp).await.is_ok();
        let mut guard = ctx.access.write(chat).await;
        if !committed {
            guard.changing_message(id, version);
            warn!("failed to commit edit receipt");
            return false;
        }
        if !guard.settle_edit(edit.state, chat, id, version).await {
            warn!("failed to release a completed edit");
            return false;
        }
    }
    if let Some(queue) = ctx.media.as_ref()
        && let Some((text, draft, since)) = outcome.pending
        && matches!(
            captured.chat.kind.as_str(),
            CHAT_TYPE_GROUP | CHAT_TYPE_SUPERGROUP
        )
        && !stamp.pending
        && !stamp.removed
        && let Ok(lease) = ctx.access.begin(&ctx.db, chat).await
        && let Ok(_guard) = lease.read().await
    {
        // Updating just a reply is insufficient proof to send the original
        // file to Telegram or a model.
        match chat_history::media_rows(&ctx.db, chat, id, since, &text).await {
            Ok(rows) => queue.enqueue(lease, rows, draft, since, Some(stamp), reservation),
            Err(_) => warn!("could not verify source rows for media enrichment"),
        }
    }
    true
}

/// Hide an edited message whose current group is unknown. Do not replace the
/// receipt of a later or completed version.
async fn withhold_edit(
    guard: &mut AccessState,
    state: &dyn RecapStateStore,
    chat: i64,
    id: i64,
    mut stamp: EditStamp,
) {
    let version = (stamp.edited_at, stamp.update_id);
    let prior = state.edit_stamps(chat, &[id]).await;
    if let Ok(stamps) = &prior
        && let Some(Some(previous)) = stamps.first()
    {
        let seen = (previous.edited_at, previous.update_id);
        if version < seen || (version == seen && !previous.pending) {
            return;
        }
        stamp.removed |= previous.removed;
    }
    guard.changing_message(id, version);
    if prior.is_err() || state.put_edit_stamp(chat, id, stamp).await.is_err() {
        guard.hold_edit(state, chat, id, stamp).await;
    }
}

/// The transport-free half of Go's `RecordMessage`.
///
/// `sender_user_id` is `None` when Telegram sent no `from`, which is Go's
/// `message.From == nil`. Go dereferences it unconditionally on the private
/// path; a nil `from` is skipped here rather than panicking the process.
pub async fn record_captured_message(
    db: &Database,
    recap_state: Option<&Arc<dyn RecapStateStore>>,
    preprocessor: Option<&DynMessagePreprocessor>,
    message: &CapturedMessage,
    sender_user_id: Option<i64>,
) {
    capture(
        db,
        recap_state.map(Arc::as_ref),
        preprocessor,
        message,
        sender_user_id,
        None,
    )
    .await;
}

async fn capture(
    db: &Database,
    state: Option<&dyn RecapStateStore>,
    preprocessor: Option<&DynMessagePreprocessor>,
    message: &CapturedMessage,
    sender_user_id: Option<i64>,
    ctx: Option<&AppContext>,
) -> bool {
    let access = ctx.map(|ctx| &ctx.access);
    if !message.is_recordable() {
        return true;
    }
    let group = matches!(
        message.chat.kind.as_str(),
        CHAT_TYPE_GROUP | CHAT_TYPE_SUPERGROUP
    );
    if let Some(access) = access {
        // One message has just waited for Redis. Do not let every message of
        // the same batch wait as well, since they delay all other chats.
        if group && access.redis_just_failed() && recaps_enabled(db, message).await {
            return false;
        }
        let guard = access.read_state(message.chat.id).await;
        if !guard.accepts_original(message.message_id) {
            // Before the SQL commit the destination may have no flag yet.
            // Only a retryable attempt can change this decision. Departures
            // and upgrade service messages are not recordable and pass above.
            let pending = guard.migration_pending() && !guard.is_removed();
            if pending && message.chat.kind == CHAT_TYPE_SUPERGROUP {
                return false;
            }
            let unread = guard.restore_failed;
            drop(guard);
            return !((unread || pending) && group && recaps_enabled(db, message).await);
        }
    }
    match message.chat.kind.as_str() {
        _ if group => record_group_message(db, state, preprocessor, message, ctx).await,
        CHAT_TYPE_PRIVATE => {
            record_private_message(state, preprocessor, message, sender_user_id, ctx).await;
            true
        }
        // Go's `lo.Contains` gate drops every other chat type, channels
        // included, before it reads the feature flag.
        _ => true,
    }
}

async fn recaps_enabled(db: &Database, message: &CapturedMessage) -> bool {
    matches!(
        feature_flags::has_recap_enabled(db, message.chat.id, &message.chat.title).await,
        Ok(true)
    )
}

/// Go's group branch: the feature flag, then `SaveOneTelegramChatHistory`.
/// Storage and model failures are logged and dropped, exactly as in Go.
async fn record_group_message(
    db: &Database,
    state: Option<&dyn RecapStateStore>,
    preprocessor: Option<&DynMessagePreprocessor>,
    message: &CapturedMessage,
    ctx: Option<&AppContext>,
) -> bool {
    let access = ctx.map(|ctx| &ctx.access);
    match feature_flags::has_recap_enabled(db, message.chat.id, &message.chat.title).await {
        Ok(true) => {}
        Ok(false) => return true,
        Err(_) => {
            warn!("failed to read the chat histories recap feature flag");
            return true;
        }
    }

    let Some(preprocessor) = preprocessor else {
        warn!("message preprocessing is not configured; skipping chat history persistence");
        return true;
    };

    let mut withheld_quote = false;
    if let Some(state) = state
        && access.is_some()
    {
        let mut ids = vec![message.message_id];
        if let Some(reply) = message.reply_to_message.as_deref() {
            ids.push(reply.message_id);
        }
        let Ok(stamps) = state.edit_stamps(message.chat.id, &ids).await else {
            warn!("failed to verify the versions of the incoming message");
            return false;
        };
        if stamps.first().is_some_and(Option::is_some) {
            return true;
        }
        withheld_quote = stamps.get(1).is_some_and(Option::is_some);
    }
    let since = migration_cutoff(message, state).await;
    let boundary = if message.date.saturating_mul(1000) > since {
        since
    } else {
        0
    };
    let Ok(retained) =
        chat_history::retained_for_capture(db, message.chat.id, message.message_id, boundary).await
    else {
        warn!("failed to check the retained chat message");
        return true;
    };
    let mut quote_prefix = String::new();
    let quote = if let Some(reply) = message.reply_to_message.as_deref() {
        if withheld_quote {
            Some(chat_history::RetainedText::default())
        } else if let Some(access) = access
            && !access
                .read_state(message.chat.id)
                .await
                .message_visible(reply.message_id)
        {
            Some(chat_history::RetainedText::default())
        } else {
            let Ok(quote) =
                chat_history::retained_for_capture(db, message.chat.id, reply.message_id, 0).await
            else {
                warn!("failed to check the retained quote");
                return true;
            };
            if quote.is_some() {
                quote_prefix = reply.forward_prefix();
            }
            quote
        }
    } else {
        None
    };
    let quote = quote.as_ref().map(|held| held.quote_body(&quote_prefix));
    let queue = ctx.and_then(|ctx| ctx.media.as_ref());
    let lease = if let Some(access) = access
        && queue.is_some()
        && message.has_media_source()
    {
        let Ok(lease) = access.begin(db, message.chat.id).await else {
            return true;
        };
        Some(lease)
    } else {
        None
    };
    let prefix = message.forward_prefix();
    let history = retained.as_ref().map(|held| held.history_text(&prefix));
    let (captured, draft) = match preprocessor
        .capture_with_existing(message, history.as_deref(), quote)
        .await
    {
        Ok(Some(captured)) => captured,
        // Go returns early on an empty extraction without storing anything.
        Ok(None) => return true,
        Err(_) => {
            warn!("failed to preprocess a group message; skipping chat history persistence");
            return true;
        }
    };

    let save = chat_history::save_capture_if_current(
        db,
        &captured,
        since,
        retained.as_ref(),
        &prefix,
        quote,
        &quote_prefix,
    );
    // A concurrent completion cannot take its publication guard between
    // the duplicate insert and attachment of the exact new UUID.
    if let (Some(queue), Some(access), Some(_)) = (queue, access, retained.as_ref())
        && message.has_media_source()
    {
        let guard = access.write(message.chat.id).await;
        if !guard.accepts_original(message.message_id) {
            return !guard.restore_failed && !guard.migration_pending();
        }
        match save.await {
            Ok(Some(row)) => queue.attach_replay(row, message),
            Ok(None) => {}
            Err(_) => warn!("failed to persist a repeated media message"),
        }
        return true;
    }
    let _guard = if let Some(access) = access {
        let guard = if let Some(lease) = &lease {
            let Ok(guard) = lease.read().await else {
                return true;
            };
            guard
        } else {
            access.read_state(message.chat.id).await
        };
        if !guard.accepts_original(message.message_id) {
            return !guard.restore_failed && !guard.migration_pending();
        }
        Some(guard)
    } else {
        None
    };
    match save.await {
        Ok(Some(row)) => {
            if let (Some(queue), Some(lease), Some(draft)) = (queue, lease, draft) {
                queue.enqueue(lease, vec![row], draft, since, None, None);
            }
        }
        Ok(None) => {}
        Err(_) => warn!("failed to persist a chat history row"),
    }
    true
}

async fn while_collecting<T>(
    batch: Option<&watch::Receiver<()>>,
    work: impl Future<Output = T>,
) -> Option<T> {
    let Some(mut batch) = batch.cloned() else {
        return Some(work.await);
    };
    tokio::select! {
        biased;
        _ = batch.changed() => None,
        output = work => Some(output),
    }
}

/// Go's private branch: `SaveOneTelegramPrivateForwardedReplayChatHistory`.
async fn record_private_message(
    recap_state: Option<&dyn RecapStateStore>,
    preprocessor: Option<&DynMessagePreprocessor>,
    message: &CapturedMessage,
    sender_user_id: Option<i64>,
    ctx: Option<&AppContext>,
) {
    let Some(sender_user_id) = sender_user_id else {
        return;
    };
    let Some(recap_state) = recap_state else {
        return;
    };

    let session = if let Some(ctx) = ctx {
        let mut guard = ctx.access.write(sender_user_id).await;
        // A delayed or repeated message belongs to an earlier collection.
        // Reject it before any preview or model request.
        if !guard.accepts_original(message.message_id)
            || !guard.accepts_batch_message(message.date, message.message_id, ctx.update_id)
        {
            return;
        }
        Some(guard.watch_batch())
    } else {
        None
    };
    match recap_state.forwarded_active(sender_user_id).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(_) => {
            warn!("failed to read the forwarded replay session state");
            return;
        }
    }

    if session.is_some()
        && !matches!(
            recap_state.edit_stamps(sender_user_id,&[message.message_id]).await,
            Ok(stamps) if stamps.first()==Some(&None)
        )
    {
        return;
    }
    let Some(preprocessor) = preprocessor else {
        warn!("message preprocessing is not configured; skipping forwarded replay capture");
        return;
    };

    // Go calls the guarded `extractTextFromMessage` here, the same entry point
    // the group path uses, so the both-empty guard applies.
    let Some(result) = while_collecting(
        session.as_ref(),
        preprocessor.extract_text_guarded(Some(message)),
    )
    .await
    else {
        return;
    };
    let text = match result {
        Ok(text) => text,
        Err(_) => {
            warn!("failed to preprocess a private message; skipping forwarded replay capture");
            return;
        }
    };
    if text.is_empty() {
        return;
    }

    let entry = private_forwarded_replay_entry(message, &text);
    // A group /cancel may run on a different queue during preprocessing.
    // The original session must still be active when its append is admitted.
    let _guard = if let (Some(ctx), Some(session)) = (ctx, session) {
        let guard = ctx.access.read_state(sender_user_id).await;
        if session.has_changed().is_err()
            || !guard.accepts_original(message.message_id)
            || !matches!(recap_state.forwarded_active(sender_user_id).await, Ok(true))
        {
            return;
        }
        Some(guard)
    } else {
        None
    };
    let Ok(json) = to_go_json(&entry) else {
        warn!("failed to serialize a forwarded replay entry");
        return;
    };

    // `append_forwarded` already refreshes both session TTLs, which is Go's
    // pair of `EXPIRE` calls after the `ZADD`.
    if recap_state
        .append_forwarded(sender_user_id, entry.chatted_at, &json)
        .await
        .is_err()
    {
        warn!("failed to append a forwarded replay entry");
    }
}

async fn migration_cutoff(message: &CapturedMessage, state: Option<&dyn RecapStateStore>) -> i64 {
    if message.chat.kind != CHAT_TYPE_SUPERGROUP {
        return 0;
    }
    let Some(state) = state else { return 0 };
    match state.migration(message.chat.id).await {
        Ok(Some(marker)) => marker.migrated_at_ms,
        Ok(None) => 0,
        Err(_) => {
            warn!("failed to read the migration marker; editing all matching rows");
            0
        }
    }
}

/// The transport-independent entry point for an edit without a live dispatcher.
pub async fn record_captured_edited_message(
    db: &Database,
    recap_state: Option<&Arc<dyn RecapStateStore>>,
    preprocessor: Option<&DynMessagePreprocessor>,
    message: &CapturedMessage,
    sender_user_id: Option<i64>,
) {
    Edit {
        db,
        batch: None,
        state: recap_state.map(Arc::as_ref),
        access: None,
        message,
        sender: sender_user_id,
        version: (0, 0),
    }
    .sync(preprocessor, false)
    .await;
}

struct Edit<'a> {
    db: &'a Database,
    batch: Option<watch::Receiver<()>>,
    state: Option<&'a dyn RecapStateStore>,
    access: Option<&'a ChatAccess>,
    message: &'a CapturedMessage,
    sender: Option<i64>,
    version: EditVersion,
}

#[derive(Default)]
struct Writes {
    // None means a failed or unattempted write, not a confirmed absence.
    batch: Option<bool>,
    history: Option<bool>,
}

impl Writes {
    fn completed(&self) -> bool {
        self.history.is_some() && self.batch.is_some()
    }
}

fn provisional(processor: Option<&DynMessagePreprocessor>, message: &CapturedMessage) -> String {
    processor.map_or_else(
        || message.provisional_text(),
        |p| p.provisional_text(message),
    )
}

#[derive(Default)]
struct Applied {
    removed: bool,
    pending: Option<(String, MediaDraft, i64)>,
}

impl Edit<'_> {
    /// The destination write guard covers the ordering check, withdrawal,
    /// SQL tombstone and completed receipt. A later reader gets a window with
    /// the old body excluded.
    async fn repair_carried(
        &self,
        target: &mut AccessState,
        destination: i64,
        repair: CarriedEdit,
        mut stamp: EditStamp,
        owner_verified: bool,
    ) -> bool {
        let Some(store) = self.state else {
            return false;
        };
        let (source, id) = (self.message.chat.id, self.message.message_id);
        let incoming = (repair.edited_at, repair.update_id);
        if target
            .journal
            .carried
            .get(&id)
            .is_some_and(|pending| incoming < (pending.edited_at, pending.update_id))
        {
            return true;
        }
        let previous = store.edit_stamps(source, &[id]).await;
        if let Ok(stamps) = &previous
            && let Some(Some(prior)) = stamps.first()
            && ((stamp.edited_at, stamp.update_id) < (prior.edited_at, prior.update_id)
                || (stamp.edited_at, stamp.update_id) == (prior.edited_at, prior.update_id)
                    && !prior.pending)
        {
            if !prior.pending && target.journal.carried.contains_key(&id) {
                return self.release_carried(target, destination).await;
            }
            if !prior.pending {
                // The corrected text can move with its row before a lost
                // receipt reply is redelivered to the old group.
                target.confirmed_carried(id, incoming.max((prior.edited_at, prior.update_id)));
            }
            return true;
        }
        stamp.removed = true;
        target.changing_carried(id, repair.cutoff, incoming);
        if !owner_verified
            || previous.is_err()
            || store.put_edit_stamp(source, id, stamp).await.is_err()
        {
            // If ordering or the ordinary reservation failed, preserve the
            // withdrawal separately. It contains no message or actor data.
            target.journal.carried.insert(id, repair);
            if target.persist(self.state, destination).await.is_err() && owner_verified {
                // Redis can be entirely unavailable. Only confirmed carried
                // ownership permits erasing SQL without a durable receipt.
                let _ = chat_history::clear_carried(self.db, destination, id, repair.cutoff).await;
            }
            return false;
        }
        if chat_history::clear_carried(self.db, destination, id, repair.cutoff)
            .await
            .is_err()
        {
            return false;
        }
        stamp.pending = false;
        stamp.applied_at_ms = Some(crate::db::codec::now_unix_millis());
        if store.put_edit_stamp(source, id, stamp).await.is_err() {
            return false;
        }
        self.release_carried(target, destination).await
    }

    async fn release_carried(&self, target: &mut AccessState, destination: i64) -> bool {
        let id = self.message.message_id;
        if let Some(edit) = target.journal.carried.remove(&id)
            && target.persist(self.state, destination).await.is_err()
        {
            target.journal.carried.insert(id, edit);
            return false;
        }
        target.confirmed_carried(id, (i64::MAX, u32::MAX));
        true
    }

    async fn eligible_source(&self) -> anyhow::Result<bool> {
        let msg = self.message;
        if msg.chat.kind == CHAT_TYPE_PRIVATE {
            let (Some(state), Some(user)) = (self.state, self.sender) else {
                return Ok(false);
            };
            if state.forwarded_active(user).await? {
                return Ok(true);
            }
            // A control key can expire while a batch still exists.
            return Ok(state.forwarded_batch(user).await?.iter().any(|json| {
                serde_json::from_str::<serde_json::Value>(json)
                    .is_ok_and(|v| v["message_id"].as_i64() == Some(msg.message_id))
            }));
        }
        if chat_history::retained_text(self.db, msg.chat.id, msg.message_id, 0)
            .await?
            .is_some()
        {
            return Ok(true);
        }
        feature_flags::has_recap_enabled(self.db, msg.chat.id, &msg.chat.title).await
    }

    async fn sync(
        &self,
        preprocessor: Option<&DynMessagePreprocessor>,
        removed: bool,
    ) -> Option<Applied> {
        if !self.message.is_recordable() {
            return Some(Applied::default());
        }
        let provisional = if removed {
            String::new()
        } else {
            provisional(preprocessor, self.message)
        };
        let since = migration_cutoff(self.message, self.state).await;
        let mut writes = self.store(&provisional, since, Writes::default()).await;
        if provisional.is_empty() {
            return writes.completed().then_some(Applied {
                removed: true,
                pending: None,
            });
        }
        // Go would enrich on an inconclusive storage error. Do not disclose
        // the edit to an external service without a confirmed retained copy.
        if writes.history != Some(true) && writes.batch != Some(true) {
            if !writes.completed() {
                writes = self.store(&provisional, since, writes).await;
            }
            return writes.completed().then_some(Applied::default());
        }
        // A held orphan permits local repair only. The inactive session no
        // longer authorizes previews or model calls with this private text.
        if self.message.chat.kind == CHAT_TYPE_PRIVATE {
            let active = match (self.state, self.sender) {
                (Some(store), Some(user)) => matches!(store.forwarded_active(user).await, Ok(true)),
                _ => false,
            };
            if !active {
                return writes.completed().then_some(Applied::default());
            }
        }

        // Neither the access lock nor the database write lock spans network
        // enrichment. A failed composition erases both copies.
        let (composed, draft) = if let Some(processor) = preprocessor {
            match while_collecting(self.batch.as_ref(), processor.compose(self.message)).await {
                None => return writes.completed().then_some(Applied::default()),
                Some(Ok(result)) => result,
                Some(Err(_)) => {
                    warn!("failed to compose the edited message; removing stored copies");
                    (String::new(), None)
                }
            }
        } else {
            (provisional.clone(), None)
        };
        if composed != provisional {
            self.invalidate().await;
            writes = Writes::default();
        }
        if !writes.completed() {
            writes = self.store(&composed, since, writes).await;
        }
        if !writes.completed() {
            return None;
        }
        let pending = draft
            .filter(|_| writes.history == Some(true))
            .map(|draft| (self.message.history_text(&composed), draft, since));
        Some(Applied {
            removed: composed.is_empty(),
            pending,
        })
    }

    async fn invalidate(&self) {
        if let Some(access) = self.access {
            let mut guard = access.write(self.message.chat.id).await;
            if self
                .batch
                .as_ref()
                .is_none_or(|batch| batch.has_changed().is_ok())
            {
                guard.changing_message(self.message.message_id, self.version);
            }
        }
    }

    async fn store(&self, raw: &str, since: i64, mut writes: Writes) -> Writes {
        let msg = self.message;
        let mut lease = if let Some(access) = self.access {
            let guard = access.write(msg.chat.id).await;
            if self
                .batch
                .as_ref()
                .is_some_and(|batch| batch.has_changed().is_err())
            {
                return Writes {
                    batch: Some(false),
                    history: Some(false),
                };
            }
            // A delayed update from a retired basic group must never change
            // an unrelated post-upgrade message that shares the numeric ID.
            if let Some((destination, cutoff)) = guard.migrated_to() {
                drop(guard);
                let mut target = access.write(destination).await;
                target.changing_carried(msg.message_id, cutoff, self.version);
                let cleared =
                    chat_history::clear_carried(self.db, destination, msg.message_id, cutoff)
                        .await
                        .is_ok();
                if cleared {
                    target.confirmed_carried(msg.message_id, (i64::MAX, u32::MAX));
                } else {
                    warn!("failed to clear a carried chat message");
                }
                return Writes {
                    batch: Some(false),
                    history: cleared.then_some(false),
                };
            }
            Some(guard)
        } else {
            None
        };
        if writes.batch.is_none() {
            writes.batch = self.replace_batch(raw).await.ok();
            if writes.batch.is_none() {
                warn!("failed to update an edited private replay entry");
            }
        }
        if writes.history.is_none() {
            writes.history = chat_history::store_edited(
                self.db,
                msg.chat.id,
                msg.message_id,
                &msg.history_text(raw),
                raw,
                since,
            )
            .await
            .ok();
            if writes.history.is_none() {
                warn!("failed to update an edited chat history row");
            }
        }
        // A failed write cannot expose an old row to a later generation.
        // The private consumer reads Redis, while groups use SQL.
        let confirmed = if msg.chat.kind == CHAT_TYPE_PRIVATE {
            writes.batch.is_some()
        } else {
            writes.history.is_some()
        };
        if confirmed && let Some(lease) = lease.as_mut() {
            lease.confirmed_message(msg.message_id, self.version);
        }
        writes
    }

    async fn replace_batch(&self, raw: &str) -> anyhow::Result<bool> {
        let (Some(state), Some(user)) = (self.state, self.sender) else {
            return Ok(false);
        };
        if self.message.chat.kind != CHAT_TYPE_PRIVATE {
            return Ok(false);
        }
        let json = self
            .message
            .private_replay(raw)
            .as_ref()
            .map(to_go_json)
            .transpose()?
            .unwrap_or_default();
        state
            .replace_forwarded(user, self.message.message_id, &json)
            .await
    }
}
