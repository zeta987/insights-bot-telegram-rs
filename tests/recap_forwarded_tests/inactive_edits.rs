use super::*;
use tokio::{sync::Notify, time::timeout};

const LINK: &str = "https://example.invalid/private-edit";

async fn held_private_edit(
    server: &MockServer,
    db: Database,
    previews: Arc<dyn LinkPreviewer>,
) -> (Arc<AppContext>, Arc<InMemoryRecapStateStore>, Message) {
    Mock::given(path("/v1/chat/completions"))
        .respond_with(support::sse::response(completion_response(
            "detail-model",
            "Summarized edit",
            4,
            1,
        )))
        .mount(server)
        .await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let mut ctx = command_context(server, db, state.clone()).await;
    let processor = DynMessagePreprocessor::new(
        previews,
        Arc::new(OpenAiSummarizer::new(Arc::new(ctx.openai.clone()))),
    );
    Arc::get_mut(&mut ctx).unwrap().message_preprocessor = Some(Arc::new(processor));
    plant_forwarded_batch(state.as_ref(), 1).await;
    let original = forwarded_history(1);
    let edit = serde_json::from_value(serde_json::json!({
        "message_id": original.message_id, "date": original.chatted_at / 1000,
        "edit_date": original.chatted_at / 1000 + 60,
        "from": {"id": USER_ID, "is_bot": false, "first_name": "Ada"},
        "chat": {"id": USER_ID, "type": "private", "first_name": "Ada"},
        "text": format!("{LINK} {}", "corrected ".repeat(35).trim_end()),
        "entities": [{"type":"url", "offset": 0, "length": LINK.len()}]
    }))
    .unwrap();
    (ctx, state, edit)
}

#[tokio::test]
async fn active_private_edit_still_previews_and_summarizes_the_held_message() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let previews = Arc::new(Previews(AtomicUsize::new(0)));
    let (ctx, state, edit) = held_private_edit(
        &server,
        fixture.bootstrap_database().await,
        previews.clone(),
    )
    .await;
    record_edited_message(ctx, edit).await;
    assert_eq!(previews.0.load(Ordering::SeqCst), 1);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/v1/chat/completions");
    assert!(
        request_body(&requests[0])["messages"]
            .to_string()
            .contains("corrected")
    );
    let batch = state.forwarded_batch(USER_ID).await.unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&batch[0]).unwrap()["text"],
        "Summarized edit"
    );
}

#[tokio::test]
async fn expired_control_allows_local_edit_cleanup_but_no_preview_or_model() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let previews = Arc::new(Previews(AtomicUsize::new(0)));
    let (ctx, state, edit) = held_private_edit(
        &server,
        fixture.bootstrap_database().await,
        previews.clone(),
    )
    .await;
    state.expire_key_now(&keys::forwarded_control_key(USER_ID));
    assert!(!state.forwarded_active(USER_ID).await.unwrap());
    let orphan = state.forwarded_batch(USER_ID).await.unwrap();
    assert_eq!(orphan.len(), 1);
    assert!(orphan[0].contains("forwarded message 1"));

    let corrected = edit.text().unwrap().to_owned();
    record_edited_message(ctx, edit).await;
    assert!(!state.forwarded_active(USER_ID).await.unwrap());
    let batch = state.forwarded_batch(USER_ID).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        (previews.0.load(Ordering::SeqCst), requests.len()),
        (0, 0),
        "an orphaned member permits local cleanup only"
    );
    assert!(batch.len() <= 1);
    if let Some(member) = batch.first() {
        let entry: Value = serde_json::from_str(member).unwrap();
        assert_eq!(entry["message_id"], forwarded_history(1).message_id);
        assert_eq!(entry["text"], corrected);
    }
}

#[derive(Default)]
struct PausedPreview {
    entered: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl LinkPreviewer for PausedPreview {
    async fn preview(&self, url: &str, _: Duration) -> anyhow::Result<PreviewMeta> {
        assert_eq!(url, LINK);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(PreviewMeta {
            // Both a long title and the edited body would invoke a model.
            title: "Long preview title ".repeat(15),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn group_cancel_during_private_edit_preview_blocks_models_and_replacement_batch_writes() {
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "result": {"user": bot_me().user, "status": "member"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result(701, "ok")))
        .expect(2)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let preview = Arc::new(PausedPreview::default());
    let (ctx, state, edit) =
        held_private_edit(&server, fixture.bootstrap_database().await, preview.clone()).await;
    let task = tokio::spawn(record_edited_message(ctx.clone(), edit));
    timeout(Duration::from_secs(5), preview.entered.notified())
        .await
        .expect("a held edit in an active session reaches the previewer");
    let bot = ctx.config.telegram.bot();
    timeout(Duration::from_secs(5), async {
        SystemHandlers::handle_cancel(
            bot.clone(),
            group_command("/cancel@TestBot"),
            bot_me(),
            ctx.clone(),
        )
        .await
        .unwrap();
        assert!(!state.forwarded_active(USER_ID).await.unwrap());
        assert!(state.forwarded_batch(USER_ID).await.unwrap().is_empty());
        handle_recap_forwarded_start(bot, private_command("/recap_forwarded_start"), ctx)
            .await
            .unwrap();
    })
    .await
    .expect("cancel and restart must not wait for private link previews");
    assert!(state.forwarded_active(USER_ID).await.unwrap());
    // Reuse the numeric ID to expose a late replacement that checks only
    // the current active flag and message ID instead of session identity.
    let mut fresh = forwarded_history(1);
    fresh.text = "New session copy".into();
    let member = serde_json::to_string(&fresh).unwrap();
    state
        .append_forwarded(USER_ID, fresh.chatted_at, &member)
        .await
        .unwrap();
    let expected = [member];
    assert_eq!(state.forwarded_batch(USER_ID).await.unwrap(), expected);
    preview.release.notify_one();
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .all(|request| request.url.path() != "/v1/chat/completions"),
        "the canceled edit must not send its title or message to a model"
    );
    assert_eq!(state.forwarded_batch(USER_ID).await.unwrap(), expected);
}
