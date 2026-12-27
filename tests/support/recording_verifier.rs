//! Observe which window each real command sends for deletion checks.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use insights_bot_telegram_rs::{
    bot::context::AppContext,
    db::models::TelegramChatHistory,
    services::message_verify::{MessageVerifier, VerifyError},
};
use tokio::time::Instant;

struct Call {
    chat_id: i64,
    chat_type: String,
    ids: Vec<i64>,
    called: Instant,
    deadline: Instant,
}

pub struct RecordingVerifier {
    installed: Instant,
    excluded: Option<Vec<usize>>,
    calls: Mutex<Vec<Call>>,
}

impl RecordingVerifier {
    /// None simulates an unavailable verifier, not an empty deletion set.
    pub fn install(ctx: &mut Arc<AppContext>, excluded: Option<Vec<usize>>) -> Arc<Self> {
        let verifier = Arc::new(Self {
            installed: Instant::now(),
            excluded,
            calls: Mutex::default(),
        });
        Arc::get_mut(ctx).unwrap().verifier = Some(verifier.clone());
        verifier
    }

    pub fn assert_once(&self, chat_id: i64, chat_type: &str, count: i64, seconds: u64) {
        let calls = self.calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            1,
            "check the window once, before any filtering"
        );
        let call = &calls[0];
        assert_eq!(call.chat_id, chat_id);
        assert_eq!(call.chat_type, chat_type);
        assert_eq!(call.ids, (1..=count).collect::<Vec<_>>());
        let budget = Duration::from_secs(seconds);
        assert!(
            (self.installed + budget..=call.called + budget).contains(&call.deadline),
            "incorrect verification budget, expected {seconds} seconds"
        );
    }

    pub fn assert_unused(&self) {
        assert!(self.calls.lock().unwrap().is_empty());
    }
}

#[async_trait::async_trait]
impl MessageVerifier for RecordingVerifier {
    async fn excluded(
        &self,
        chat_id: i64,
        chat_type: &str,
        rows: &[TelegramChatHistory],
        deadline: Instant,
    ) -> Result<Vec<usize>, VerifyError> {
        self.calls.lock().unwrap().push(Call {
            chat_id,
            chat_type: chat_type.into(),
            ids: rows.iter().map(|row| row.message_id).collect(),
            called: Instant::now(),
            deadline,
        });
        self.excluded.clone().ok_or(VerifyError::Unavailable)
    }
}
