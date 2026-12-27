//! Telegram may not report that someone left a large group. Go keeps sending
//! them private recaps. Rust asks before each private delivery.

use super::*;
use insights_bot_telegram_rs::db::models::TelegramChatRecapsOptions;
use serde_json::{Value, json};

const CHAT: i64 = -1_001_477_000;
const MEMBER: i64 = 71;
const LEFT: i64 = 72;
const KICKED: i64 = 73;
const OUTSIDE: i64 = 74;
const RESTRICTED: i64 = 75;
const UNKNOWN: i64 = 76;
const RETURNED: i64 = 77;
const UNCONFIRMED: i64 = 78;

/// The answer to lookup number `nth` (from zero) about `user`.
fn answer(user: i64, nth: usize) -> ResponseTemplate {
    let person = json!({"id": user, "is_bot": false, "first_name": "Subscriber"});
    let restricted = |is_member: bool| {
        json!({
            "status": "restricted", "user": person, "until_date": 0, "is_member": is_member,
            "can_send_messages": false, "can_send_audios": false, "can_send_documents": false,
            "can_send_photos": false, "can_send_videos": false, "can_send_video_notes": false,
            "can_send_voice_notes": false, "can_send_other_messages": false,
            "can_add_web_page_previews": false, "can_change_info": false,
            "can_invite_users": false, "can_pin_messages": false, "can_manage_topics": false,
            "can_send_polls": false
        })
    };
    let member = json!({"status": "member", "user": person});
    let left = json!({"status": "left", "user": person});
    let unreadable = ResponseTemplate::new(400).set_body_json(json!({
        "ok": false, "error_code": 400,
        "description": "Bad Request: member list is inaccessible"
    }));
    let result = match user {
        LEFT => left,
        KICKED => json!({"status": "kicked", "user": person, "until_date": 0}),
        OUTSIDE => restricted(false),
        RESTRICTED => restricted(true),
        UNKNOWN => return unreadable,
        // They came back between the lookup and the removal.
        RETURNED if nth == 0 => left,
        UNCONFIRMED if nth == 0 => left,
        UNCONFIRMED => return unreadable,
        _ => member,
    };
    ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": result}))
}

/// How long the last lookup before a removal takes.
const SECOND_LOOKUP: Duration = Duration::from_millis(600);

/// Send one automatic recap. Returns the private recipients, the remaining
/// subscriptions and whether the chat was locked during each second lookup.
async fn deliver(subscribers: &[i64], setup: &str) -> (Vec<i64>, Vec<i64>, Vec<bool>) {
    let server = MockServer::start().await;
    mount_get_chat(&server, CHAT, "Audience").await;
    let lookups = std::sync::Mutex::new(BTreeMap::<i64, usize>::new());
    let (asked_again, mut second_lookups) = tokio::sync::mpsc::unbounded_channel();
    Mock::given(path(format!("/telegram/bot{BOT_TOKEN}/GetChatMember")))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["chat_id"], CHAT);
            let user = body["user_id"].as_i64().unwrap();
            let mut lookups = lookups.lock().unwrap();
            let nth = lookups.entry(user).or_default();
            *nth += 1;
            if *nth == 2 {
                let _ = asked_again.send(());
                return answer(user, 1).set_delay(SECOND_LOOKUP);
            }
            answer(user, *nth - 1)
        })
        .mount(&server)
        .await;
    Mock::given(path(format!("/telegram/bot{BOT_TOKEN}/sendRichMessage")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true,
            "result": {
                "message_id": 501, "date": 1_710_000_501,
                "chat": {"id": MEMBER, "type": "private", "first_name": "Subscriber"},
                "text": "delivered"
            }
        })))
        .mount(&server)
        .await;
    mount_openai_response(&server, "detail-model", "detail-model", "## Topic\n- Item").await;
    mount_openai_response(&server, "condensed-model", "condensed-model", "Condensed").await;

    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&db, CHAT, "supergroup", "Audience")
        .await
        .unwrap();
    recap_options::find_one_or_create(&db, CHAT).await.unwrap();
    recap_options::set_send_mode(&db, CHAT, AutoRecapSendMode::OnlyPrivateSubscriptions)
        .await
        .unwrap();
    for &user in subscribers {
        subscribers::subscribe(&db, CHAT, user).await.unwrap();
    }
    insert_auto_recap_histories(&db, CHAT, "Audience", 6).await;
    if !setup.is_empty() {
        sqlx::query(setup).execute(&db.pool).await.unwrap();
    }
    let options: TelegramChatRecapsOptions =
        recap_options::find_one(&db, CHAT).await.unwrap().unwrap();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = wired_runtime_context(&server, db.clone(), state.clone()).await;
    let rows = subscribers::list(&db, CHAT).await.unwrap();
    // A subscription command needs this lock too. If it could run now, it
    // would find the old row, change nothing and then lose it.
    let locked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let watcher = tokio::spawn({
        let (access, locked) = (ctx.access.clone(), locked.clone());
        async move {
            while second_lookups.recv().await.is_some() {
                let attempt = tokio::time::timeout(SECOND_LOOKUP / 3, access.write(CHAT));
                let blocked = attempt.await.is_err();
                locked.lock().unwrap().push(blocked);
            }
        }
    });
    generate_and_deliver_auto_recap(ctx, state, CHAT, options, rows)
        .await
        .unwrap();

    let mut recipients: Vec<i64> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path().ends_with("/sendRichMessage"))
        .map(|request| {
            url::form_urlencoded::parse(&request.body)
                .find(|(name, _)| name == "chat_id")
                .unwrap()
                .1
                .parse()
                .unwrap()
        })
        .collect();
    recipients.sort_unstable();
    let mut remaining: Vec<i64> = subscribers::list(&db, CHAT)
        .await
        .unwrap()
        .iter()
        .map(|row| row.user_id)
        .collect();
    remaining.sort_unstable();
    db.pool.close().await;
    watcher.abort();
    let locked = locked.lock().unwrap().clone();
    (recipients, remaining, locked)
}

#[tokio::test]
async fn only_current_members_receive_a_private_automatic_recap() {
    let everyone = [
        MEMBER,
        LEFT,
        KICKED,
        OUTSIDE,
        RESTRICTED,
        UNKNOWN,
        RETURNED,
        UNCONFIRMED,
    ];

    let (recipients, remaining, locked) = deliver(&everyone, "").await;

    assert_eq!(recipients, [MEMBER, RESTRICTED, RETURNED]);
    // An unanswered lookup withholds this recap but proves no departure.
    assert_eq!(
        remaining,
        [MEMBER, RESTRICTED, UNKNOWN, RETURNED, UNCONFIRMED]
    );
    assert_eq!(locked, [true; 5], "ask again only while holding the lock");
}

#[tokio::test]
async fn a_former_member_gets_nothing_even_if_the_subscription_cannot_be_removed() {
    let (recipients, remaining, _) = deliver(
        &[LEFT, MEMBER],
        "CREATE TRIGGER keep_subscriptions
         BEFORE DELETE ON telegram_chat_auto_recaps_subscribers
         BEGIN SELECT RAISE(ABORT, 'removal unavailable'); END",
    )
    .await;

    assert_eq!(recipients, [MEMBER]);
    assert_eq!(remaining, [MEMBER, LEFT]);
}
