use super::listener::{Incoming, Queued};
use futures::FutureExt;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::ControlFlow,
    panic::AssertUnwindSafe,
    sync::{Arc, atomic::Ordering},
};
use tokio::{sync::mpsc, task::JoinSet};

use teloxide::{RequestError, dispatching::UpdateHandler, dptree, prelude::*, types::Me};

use crate::bot::{
    commands::{Command, command_for_message},
    context::AppContext,
    handlers::{
        chat_member, migration::MigrationHandlers, recap::RecapHandlers, recap_forwarded,
        recap_subscription, system::SystemHandlers,
    },
    middleware,
};

fn build_handler() -> UpdateHandler<RequestError> {
    let commands = dptree::entry()
        .filter_map(|command: Option<Command>| command)
        .branch(dptree::case![Command::Start(arguments)].endpoint(SystemHandlers::handle_start))
        .branch(dptree::case![Command::Help].endpoint(SystemHandlers::handle_help))
        .branch(dptree::case![Command::Cancel].endpoint(SystemHandlers::handle_cancel))
        .branch(dptree::case![Command::Recap].endpoint(RecapHandlers::handle_recap))
        .branch(
            dptree::case![Command::ConfigureRecap].endpoint(RecapHandlers::handle_configure_recap),
        )
        .branch(
            dptree::case![Command::RecapForwardedStart]
                .endpoint(recap_forwarded::handle_recap_forwarded_start),
        )
        .branch(dptree::case![Command::RecapForwarded].endpoint(
            |bot: Bot, msg: Message, ctx: Arc<AppContext>| async move {
                let jobs = ctx.jobs.clone();
                drop(jobs.spawn(async move {
                    if recap_forwarded::handle_recap_forwarded(bot, msg, ctx)
                        .await
                        .is_err()
                    {
                        tracing::warn!("forwarded recap failed");
                    }
                }));
                Ok(())
            },
        ))
        .branch(
            dptree::case![Command::SubscribeRecap]
                .endpoint(recap_subscription::handle_subscribe_recap_command),
        )
        .branch(
            dptree::case![Command::UnsubscribeRecap]
                .endpoint(recap_subscription::handle_unsubscribe_recap_command),
        );

    // Go `OnChatMigrationFrom` (`chatmigrate.go:56-68`) fires on the **new
    // supergroup** side, when the service message carries
    // `migrate_from_chat_id`; the old group's own `migrate_to_chat_id`
    // message is never the trigger.
    let migration_filter = dptree::filter(|msg: Message| msg.migrate_from_chat_id().is_some())
        .endpoint(MigrationHandlers::handle_chat_migration);
    let left_member_filter =
        Message::filter_left_chat_member().endpoint(recap_subscription::handle_chat_member_left);

    // The queue already parsed the command. Dispatch still waits for capture.
    let message_handler = Update::filter_message()
        .inspect_async(
            |ctx: Arc<AppContext>, msg: Message, command: Option<Command>, raw: Arc<Value>| async move {
                let unsubscribe = matches!(command, Some(Command::UnsubscribeRecap));
                let id = ctx.update_id;
                let track = unsubscribe && id != 0;
                if track && ctx.unsubscribe.lock().unwrap().captured.contains(id) {
                    return;
                }
                // The upgrade itself can be waiting for this withdrawal to
                // finish. Do not make the command wait for the upgrade.
                if unsubscribe
                    && ctx
                        .access
                        .read_state(msg.chat.id.0)
                        .await
                        .migration_pending()
                {
                    ctx.access
                        .accept_original(msg.chat.id.0, i64::from(msg.id.0));
                } else if !middleware::record_incoming_message(ctx.clone(), msg, raw.get("message")).await {
                    ctx.retry_update.store(true, Ordering::Release);
                    return;
                }
                if track {
                    ctx.unsubscribe.lock().unwrap().captured.remember(id);
                }
            },
        )
        // Telegram will deliver this message again. Its command must wait for
        // that attempt, or it would run twice.
        .filter(|ctx: Arc<AppContext>| !ctx.retry_update.load(Ordering::Acquire))
        // Catch migration events before command dispatch.
        .branch(migration_filter)
        // A departure revokes the logical subscription, including duplicates.
        .branch(left_member_filter)
        // Then try to match commands
        .branch(commands);

    let edited_message_handler = Update::filter_edited_message().inspect_async(
        |ctx: Arc<AppContext>, msg: Message, raw: Arc<Value>| async move {
            let id = ctx.update_id;
            if !middleware::record_ordered_edit(ctx.clone(), msg, id, raw.get("edited_message"))
                .await
            {
                ctx.retry_update.store(true, Ordering::Release);
            }
        },
    );

    let callback_handler =
        Update::filter_callback_query().endpoint(RecapHandlers::handle_callback_with_extras);

    // Go `welcome.go:57-184` OnMyChatMember: the bot's own `left` status
    // triggers the six-step cleanup, and the bot's own `member` status
    // triggers the first-join welcome (best-effort Telegram reply); the
    // handler filters the status itself.
    let my_chat_member_handler =
        Update::filter_my_chat_member().endpoint(chat_member::handle_my_chat_member);

    dptree::entry()
        .branch(message_handler)
        .branch(edited_message_handler)
        .branch(callback_handler)
        .branch(my_chat_member_handler)
}

/// Only for isolated debug runs launched by the owner. An otherwise idle
/// test bot can still receive traffic from unrelated, pre-existing chats.
#[cfg(any(debug_assertions, test))]
fn within_test_scope(raw: &Value, groups: &str, private_user: Option<i64>) -> bool {
    let chat = raw
        .get("message")
        .or_else(|| raw.get("edited_message"))
        .or_else(|| raw.get("my_chat_member"))
        .or_else(|| raw.pointer("/callback_query/message"))
        .and_then(|msg| msg.get("chat"));
    let Some(chat) = chat else { return false };
    let Some(id) = chat["id"].as_i64() else {
        return false;
    };
    match chat["type"].as_str() {
        Some("group" | "supergroup") if id < 0 => groups.split('|').any(|group| {
            (group.starts_with("IB-RS-TEST-") && chat["title"] == group)
                || group.parse::<i64>().ok() == Some(id)
        }),
        Some("private") if id > 0 => private_user == Some(id),
        _ => false,
    }
}

fn queue_keys(incoming: &Incoming, bot_name: &str) -> ([i64; 2], Option<Command>) {
    let raw = &incoming.raw;
    let chat = [
        "message",
        "edited_message",
        "channel_post",
        "my_chat_member",
    ]
    .into_iter()
    .find_map(|key| raw[key]["chat"]["id"].as_i64())
    .or_else(|| raw["callback_query"]["message"]["chat"]["id"].as_i64())
    .or_else(|| raw["callback_query"]["from"]["id"].as_i64())
    .unwrap_or_default();
    // The destination's service message retires the source. Neither its
    // earlier captures nor its queued departures may be overtaken.
    let source = raw
        .pointer("/message/migrate_from_chat_id")
        .and_then(Value::as_i64)
        .filter(|id| *id != 0);
    let teloxide::types::UpdateKind::Message(message) = &incoming.update.kind else {
        return ([chat, source.unwrap_or(chat)], None);
    };
    let command = command_for_message(message, bot_name, raw.get("message"));
    // A group grant can be waiting for its DM when the same member taps a
    // private unsubscribe button. Serialize both on the member's private ID.
    let subscription = match &command {
        Some(Command::SubscribeRecap | Command::UnsubscribeRecap) => true,
        // The handler still verifies the token and group before subscribing.
        Some(Command::Start(arguments)) => {
            !arguments.is_empty() && arguments.split(' ').count() == 1
        }
        _ => false,
    };
    let actor =
        if subscription && chat < 0 && (message.chat.is_group() || message.chat.is_supergroup()) {
            message
                .from
                .as_ref()
                .filter(|user| !recap_subscription::is_group_anonymous_bot(user))
                .and_then(|user| i64::try_from(user.id.0).ok())
                .filter(|id| *id > 0)
        } else {
            None
        };
    ([chat, source.or(actor).unwrap_or(chat)], command)
}

/// One short handler at a time per chat. No worker, channel or queue survives
/// its last update. Separate tracked jobs own long-running model calls.
pub(super) async fn run(bot: Bot, me: Me, ctx: Arc<AppContext>, mut rx: mpsc::Receiver<Queued>) {
    let handler = build_handler();
    #[cfg(debug_assertions)]
    let test_scope = std::env::var_os("IB_LIVE_TEST_GROUPS").map(|groups| {
        let dm = std::env::var("IB_LIVE_TEST_USER")
            .ok()
            .and_then(|v| v.parse().ok());
        (groups.into_string().unwrap_or_default(), dm)
    });
    let mut active = HashMap::<tokio::task::Id, [i64; 2]>::new();
    let mut pending = VecDeque::new();
    let mut running = JoinSet::new();
    let mut closed = false;
    let launch = |Queued { incoming, handled }: Queued, command: Option<Command>| {
        let malformed = if matches!(&incoming.update.kind, teloxide::types::UpdateKind::Error(_)) {
            incoming.raw["callback_query"]["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(|id| {
                    (
                        id.to_owned(),
                        bot.clone(),
                        ctx.i18n.t(
                            crate::config::Locale::En,
                            "system.errors.invalidCallbackAction",
                            &[],
                        ),
                    )
                })
        } else {
            None
        };
        let handler = handler.clone();
        let update_ctx = ctx.for_update_id(incoming.update.id.0);
        let retry = update_ctx.retry_update.clone();
        let deps = dptree::deps![
            bot.clone(),
            me.clone(),
            update_ctx,
            command,
            incoming.raw,
            incoming.update,
            incoming.extras
        ];
        async move {
            if let Some((id, bot, text)) = malformed {
                let _ = bot
                    .answer_callback_query(id)
                    .text(text)
                    .show_alert(true)
                    .await;
                handled.acknowledge();
                return;
            }
            match AssertUnwindSafe(handler.dispatch(deps))
                .catch_unwind()
                .await
            {
                Ok(result) => {
                    if matches!(result, ControlFlow::Break(Err(_))) {
                        tracing::warn!("Telegram handler failed");
                    }
                    // Dropping the receipt produces webhook 503 or leaves
                    // polling at the last contiguous successful offset.
                    if !retry.load(Ordering::Acquire) {
                        handled.acknowledge();
                    }
                }
                // As in Go, lose this update only. A redelivery would crash
                // again and hold up every update behind it.
                Err(_) => {
                    tracing::error!("Telegram handler panicked");
                    handled.acknowledge();
                }
            }
        }
    };
    while !closed || !running.is_empty() {
        tokio::select! {
            incoming = rx.recv(), if !closed && pending.len() + active.len() < 256 => {
                if let Some(incoming) = incoming {
                    #[cfg(debug_assertions)]
                    if let Some((groups, dm)) = &test_scope
                        && !within_test_scope(&incoming.incoming.raw, groups, *dm)
                    {
                        incoming.handled.acknowledge();
                        continue;
                    }
                    let (keys, command) = queue_keys(&incoming.incoming, me.user.username.as_deref().unwrap_or_default());
                    pending.push_back((keys, incoming, command));
                } else {
                    closed = true;
                }
            }
            Some(result) = running.join_next_with_id(), if !running.is_empty() => {
                let id = match result {
                    Ok((id, ())) => id,
                    Err(error) => {
                        tracing::error!("Telegram route stopped before acknowledging its update");
                        error.id()
                    }
                };
                active.remove(&id);
            }
        }

        // A waiting two-chat operation also prevents later work on its
        // idle side from jumping the queue. Unrelated chats can proceed.
        if pending.is_empty() {
            continue;
        }
        let mut reserved: HashSet<_> = active.values().flatten().copied().collect();
        for _ in 0..pending.len() {
            let (keys, item, command) = pending.pop_front().unwrap();
            let blocked = keys.iter().any(|key| reserved.contains(key));
            reserved.extend(keys);
            if blocked {
                pending.push_back((keys, item, command));
            } else {
                let id = running.spawn(launch(item, command)).id();
                active.insert(id, keys);
            }
        }
    }
}

#[cfg(test)]
mod live_isolation_tests {
    use super::{queue_keys, within_test_scope};
    use crate::bot::listener::decode_update;
    use serde_json::json;

    #[test]
    fn only_addressed_group_subscription_commands_reserve_the_actor_queue() {
        let update = |text: &str| {
            let command = text.split(' ').next().unwrap();
            json!({"update_id": 45, "message": {
                "message_id": 12, "date": 1763251210, "text": text,
                "entities": [{"type": "bot_command", "offset": 0, "length": command.len()}],
                "from": {"id": 42, "is_bot": false, "first_name": "Member"},
                "chat": {"id": -123, "type": "group", "title": "Cleanup"}
            }})
        };
        let keys = |raw: serde_json::Value| {
            let incoming = decode_update(&serde_json::to_vec(&raw).unwrap()).unwrap();
            queue_keys(&incoming, "TestBot").0
        };
        assert_eq!(keys(update("/subscribe_recap@TestBot")), [-123, 42]);
        assert_eq!(keys(update("/unsubscribe_recap")), [-123, 42]);
        assert_eq!(keys(update("/subscribe_recap@Other")), [-123, -123]);
        assert_eq!(keys(update("/recap")), [-123, -123]);
        let mut forwarded = update("/subscribe_recap");
        forwarded["message"]["forward_date"] = json!(1763251200);
        assert_eq!(keys(forwarded), [-123, -123]);
        let mut plain = update("/unsubscribe_recap");
        plain["message"]["entities"] = json!([]);
        assert_eq!(keys(plain), [-123, -123]);
        let mut anonymous = update("/subscribe_recap");
        anonymous["message"]["from"] = json!({"id": 1087968824, "is_bot": true,
            "first_name": "Group", "username": "GroupAnonymousBot"});
        assert_eq!(keys(anonymous), [-123, -123]);
        let mut upgrade = update("/unsubscribe_recap");
        upgrade["message"]["migrate_from_chat_id"] = json!(-456);
        assert_eq!(keys(upgrade), [-123, -456]);

        // Queue a possible subscription continuation. The handler must still
        // verify the target, token and source group before granting anything.
        for text in [
            "/start@TestBot",
            "/start@TestBot ",
            "/start@TestBot one two",
            "/start@TestBot  token",
            "/start@Other token",
        ] {
            assert_eq!(keys(update(text)), [-123, -123], "{text}");
        }
        let mut forwarded = update("/start@TestBot token");
        forwarded["message"]["forward_date"] = json!(1763251200);
        assert_eq!(keys(forwarded), [-123, -123]);
        assert_eq!(keys(update("/start@TestBot token")), [-123, 42]);
        assert_eq!(keys(update("/start token")), [-123, 42]);
    }

    #[test]
    fn live_test_scope_rejects_unrelated_messages_before_dispatch() {
        let groups = "IB-RS-TEST-20000101|IB-RS-TEST-20000102";
        let chat = json!({"id": -812,"type":"group","title":"IB-RS-TEST-20000101"});
        for key in ["message", "edited_message", "my_chat_member"] {
            assert!(within_test_scope(&json!({key:{"chat":chat}}), groups, None));
        }
        assert!(within_test_scope(
            &json!({"callback_query":{"message":{"chat":chat}}}),
            groups,
            None
        ));
        assert!(within_test_scope(
            &json!({"message":{"chat":{"type":"supergroup","title":"IB-RS-TEST-20000102","id":-442}}}),
            groups,
            None
        ));
        for raw in [
            json!({"message":{"chat":{"id":-42,"type":"group","title":"IB-RS-TEST-20000101-copy"}}}),
            json!({"edited_message":{"chat":{"id":-42,"type":"group","title":"other"}}}),
            json!({"callback_query":{"from":{"id":17},"message":{"chat":{"id":-44,"type":"group"}}}}),
            json!({"channel_post":{"chat":chat}}),
            json!({"message":{"chat":{"id":18,"type":"private"}}}),
            json!({"my_chat_member":{"chat":{"id":0}}}),
            json!({"callback_query":{"data":"rl:t:en"}}),
        ] {
            assert!(!within_test_scope(&raw, groups, Some(17)));
        }
        let private = json!({"message":{"chat":{"id":17,"type":"private"}}});
        assert!(!within_test_scope(&private, groups, None));
        assert!(within_test_scope(&private, groups, Some(17)));
        assert!(!within_test_scope(
            &json!({"message":{"chat":chat}}),
            "",
            None
        ));
    }
}
