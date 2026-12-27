//! A callback is acknowledged once, even if a handler answers before slow work.

use std::sync::LazyLock;

use regex::Regex;
use teloxide::{prelude::*, types::CallbackQuery};
use tracing::warn;

static HTML_BLOCKS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[^>]*>").expect("valid callback HTML pattern"));

pub struct CallbackAnswer {
    bot: Bot,
    id: Option<String>,
    text: String,
    show_alert: bool,
}

impl CallbackAnswer {
    pub fn new(bot: &Bot, query: &CallbackQuery) -> Self {
        Self {
            bot: bot.clone(),
            id: Some(query.id.clone()),
            text: String::new(),
            show_alert: false,
        }
    }

    pub fn toast(&mut self, text: &str) {
        self.text = HTML_BLOCKS
            .replace_all(text, "")
            .trim()
            .chars()
            .take(200)
            .collect();
        self.show_alert = false;
    }

    pub fn alert(&mut self, text: &str) {
        self.toast(text);
        self.show_alert = true;
    }

    pub async fn send(&mut self) {
        // Consume the ID before awaiting the request. A transport failure does
        // not mean Telegram failed to display the first answer.
        let Some(id) = self.id.take() else {
            return;
        };
        if id.is_empty() {
            warn!("cannot answer callback without a query ID");
            return;
        }
        let mut request = self.bot.answer_callback_query(id);
        if !self.text.is_empty() {
            request = request.text(std::mem::take(&mut self.text));
        }
        if self.show_alert {
            request = request.show_alert(true);
        }
        if request.await.is_err() {
            warn!("failed to answer Telegram callback");
        }
    }
}
