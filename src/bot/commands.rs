use std::sync::LazyLock;

use regex::Regex;
use scraper::Html;
use serde_json::Value;
use teloxide::{
    Bot,
    payloads::SetMyCommandsSetters,
    requests::Requester,
    types::{BotCommand, Message, MessageEntityKind},
    utils::command::BotCommands,
};
use tracing::warn;

use crate::{bot::handlers::recap_manual::escape_html, config::Locale, i18n::I18n};

// Register commands in /help order. The descriptions are translation keys
// shared by the HTML help reply and both plain-text Telegram menus.
#[derive(BotCommands, Clone, Debug)]
#[command(
    rename_rule = "snake_case",
    description = "Available commands",
    separator = " "
)]
pub enum Command {
    #[command(description = "system.commands.groups.basic.commands.help.help")]
    Help,
    #[command(description = "system.commands.groups.basic.commands.cancel.help")]
    Cancel,
    #[command(description = "system.commands.groups.basic.commands.start.help")]
    Start(String),
    #[command(description = "commands.groups.recap.commands.recap.help")]
    Recap,
    #[command(description = "commands.groups.recap.commands.configureRecap.help")]
    ConfigureRecap,
    #[command(description = "commands.groups.recap.commands.recapForwardedStart.help")]
    RecapForwardedStart,
    #[command(description = "commands.groups.recap.commands.recapForwarded.help")]
    RecapForwarded,
    #[command(hide)]
    SubscribeRecap,
    #[command(hide)]
    UnsubscribeRecap,
}

fn command_groups(i18n: &I18n, locale: Locale) -> (Vec<BotCommand>, Vec<BotCommand>) {
    let mut basic = Vec::new();
    let mut recap = Vec::new();
    // BotCommands leaves hidden variants out and includes the slash in each name.
    for entry in Command::bot_commands() {
        let group = if entry.description.starts_with("system.") {
            &mut basic
        } else {
            &mut recap
        };
        let help = i18n.t(locale, &entry.description, &[]);
        group.push(BotCommand::new(entry.command.trim_start_matches('/'), help));
    }
    (basic, recap)
}

pub(crate) fn build_help_message(i18n: &I18n, locale: Locale, bot_username: &str) -> String {
    let (basic, recap) = command_groups(i18n, locale);
    let mut blocks = Vec::new();
    for (key, commands) in [
        ("system.commands.groups.basic.name", basic),
        ("commands.groups.recap.name", recap),
    ] {
        if commands.is_empty() {
            continue;
        }
        let mut lines = Vec::new();
        let name = i18n.t(locale, key, &[]);
        if !name.is_empty() {
            lines.push(format!("<b>{}</b>\n", escape_html(&name)));
        }
        for entry in commands {
            let mut line = format!("/{}@{bot_username}", entry.command);
            if !entry.description.is_empty() {
                line.push_str(" - ");
                line.push_str(&entry.description);
            }
            lines.push(line);
        }
        blocks.push(lines.join("\n"));
    }
    i18n.t(
        locale,
        "system.commands.groups.basic.commands.help.message",
        &[("Commands", &blocks.join("\n\n"))],
    )
}

fn plain_command_description(help: &str) -> String {
    static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new("<[^>]*>").unwrap());
    // Go strips tags before decoding entities, preserving an escaped <link>.
    let stripped = TAGS.replace_all(help, "");
    let fragment = Html::parse_fragment(&stripped);
    let text = fragment.root_element().text().collect::<String>();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Telegram accepts two-letter language codes, so both Chinese scripts
/// share the Traditional Chinese menu. A failed request leaves the other
/// language and startup unaffected.
pub async fn sync_command_menu(bot: &Bot, i18n: &I18n) {
    for (code, locale) in [("", Locale::En), ("zh", Locale::ZhHant)] {
        let (mut basic, mut commands) = command_groups(i18n, locale);
        basic.sort_by_key(|entry| match entry.command.as_str() {
            "start" => 0,
            "help" => 1,
            _ => 2,
        });
        commands.extend(basic);
        commands.retain_mut(|entry| {
            entry.description = plain_command_description(&entry.description)
                .chars()
                .take(256)
                .collect();
            !entry.description.is_empty()
        });
        if commands.is_empty() {
            continue;
        }
        let mut request = bot.set_my_commands(commands);
        if !code.is_empty() {
            request = request.language_code(code);
        }
        if let Err(error) = request.await {
            warn!(
                language_code = code,
                ?error,
                "failed to set the command menu"
            );
        }
    }
}

/// Dispatch only commands typed in this chat. Recording runs before this gate.
#[must_use]
pub fn command_for_message(
    message: &Message,
    bot_name: &str,
    raw_message: Option<&Value>,
) -> Option<Command> {
    let token = command_token(message)?;
    if message.forward_origin().is_some()
        || message.is_automatic_forward()
        || raw_message.is_some_and(legacy_forward)
    {
        return None;
    }

    // Go's CommandArguments skips exactly one separator after the entity.
    let mut tail = message.text()?[token.len()..].chars();
    tail.next();
    command_from_parts(token, tail.as_str(), bot_name)
}

pub(crate) fn command_token(message: &Message) -> Option<&str> {
    let entity = message.entities()?.first()?;
    if entity.offset != 0 || !matches!(entity.kind, MessageEntityKind::BotCommand) {
        return None;
    }
    // Telegram's command and username alphabet is ASCII, so a valid token
    // spans the same number of UTF-16 units and UTF-8 bytes.
    let token = message.text()?.get(..entity.length)?;
    (token.is_ascii() && !token.contains(char::is_whitespace)).then_some(token)
}

// teloxide drops these pre-Bot API 7.0 fields during deserialization.
fn legacy_forward(raw: &Value) -> bool {
    raw["forward_date"].as_i64().is_some_and(|date| date != 0)
        || !raw["forward_from"].is_null()
        || !raw["forward_from_chat"].is_null()
        || raw["forward_sender_name"]
            .as_str()
            .is_some_and(|name| !name.is_empty())
}

/// Parse plain command text. Incoming updates must use `command_for_message`
/// so that captions, non-command entities and forwards cannot invoke handlers.
#[must_use]
pub fn parse_go_command(text: &str, bot_name: &str) -> Option<Command> {
    let (token, arguments) = text.split_once(' ').unwrap_or((text, ""));
    command_from_parts(token, arguments, bot_name)
}

fn command_from_parts(token: &str, arguments: &str, bot_name: &str) -> Option<Command> {
    let command = match token.split_once('@') {
        Some((_, target)) if !bot_name.is_empty() && !target.eq_ignore_ascii_case(bot_name) => {
            return None;
        }
        Some((command, _)) => command,
        None => token,
    };
    match Command::parse(command, bot_name).ok()? {
        Command::Start(_) => Some(Command::Start(arguments.to_owned())),
        other => Some(other),
    }
}
