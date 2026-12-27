//! Group recap settings and language selection in one configuration panel.

use std::sync::{Arc, LazyLock};

use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use teloxide::{
    ApiError, RequestError,
    payloads::{EditMessageTextSetters, SendMessageSetters},
    prelude::{Bot, Requester, ResponseResult},
    types::{
        CallbackQuery, ChatMemberStatus, InlineKeyboardButton, InlineKeyboardMarkup, Me, Message,
        ParseMode, ReplyParameters, User,
    },
};
use tracing::error;

use crate::{
    bot::{
        access::AccessState,
        callback_answer::CallbackAnswer,
        context::AppContext,
        handlers::{recap_manual::to_go_json, recap_subscription::is_group_anonymous_bot},
    },
    config::Locale,
    db::{codec, feature_flags, recap_options},
    i18n::I18n,
    redis::{keys, recap_state::RecapStateStore},
    services::autorecap::queue_next_auto_recap,
};

pub const ROUTE_NOP: &str = "nop";
const LANGUAGE_HEADER: &str = "🌐 Language / 語言 / 语言";
const UNAVAILABLE: &str = "commands.groups.recap.commands.configureRecap.errors.unavailable";
const INVALID_ACTION: &str = "system.errors.invalidCallbackAction";

/// Current values rendered by Go's `/configure_recap` keyboard.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConfigureRecapView {
    pub chat_id: i64,
    pub from_id: i64,
    pub recap_enabled: bool,
    pub send_mode: i64,
    pub rates_per_day: i64,
    pub pin_enabled: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct ToggleActionData {
    status: bool,
    #[serde(rename = "chatId")]
    chat_id: i64,
    #[serde(rename = "fromId")]
    from_id: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct AssignModeActionData {
    mode: i64,
    #[serde(rename = "chatId")]
    chat_id: i64,
    #[serde(rename = "fromId")]
    from_id: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct CompleteActionData {
    #[serde(rename = "chatId")]
    chat_id: i64,
    #[serde(rename = "fromId")]
    from_id: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct RatesActionData {
    rates: i64,
    #[serde(rename = "chatId")]
    chat_id: i64,
    #[serde(rename = "fromId")]
    from_id: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct PinActionData {
    status: bool,
    #[serde(rename = "chatId")]
    chat_id: i64,
}

async fn callback<T>(
    state: &(impl RecapStateStore + ?Sized),
    route: &str,
    data: &T,
) -> Result<String>
where
    T: Serialize,
{
    state.put_callback(route, &to_go_json(data)?).await
}

async fn reply(
    bot: &Bot,
    message: &Message,
    text: &str,
    html: bool,
    markup: Option<InlineKeyboardMarkup>,
) -> ResponseResult<()> {
    let mut request = bot
        .send_message(message.chat.id, text)
        .reply_parameters(ReplyParameters::new(message.id));
    if html {
        request = request.parse_mode(ParseMode::Html);
    }
    if let Some(markup) = markup {
        request = request.reply_markup(markup);
    }
    request.await?;
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LanguageActionData {
    language: String,
    chat_id: i64,
    from_id: i64,
    panel: String,
}

fn selected(current: bool, label: &str) -> String {
    if current {
        format!("🔘 {label}")
    } else {
        label.to_owned()
    }
}

fn mode_label(i18n: &I18n, locale: Locale, mode: i64) -> String {
    let key = match mode {
        0 => "modules.telegram.recap.sendModes.publicly",
        1 => "modules.telegram.recap.sendModes.privateSubscriptions",
        _ => "modules.telegram.recap.sendModes.unknownMode",
    };
    i18n.t(locale, key, &[])
}

async fn panel_footer(
    state: &(impl RecapStateStore + ?Sized),
    i18n: &I18n,
    locale: Locale,
    chat_id: i64,
    from_id: i64,
    nop: String,
) -> Result<Vec<Vec<InlineKeyboardButton>>> {
    let mut languages = Vec::new();
    for choice in Locale::ALL {
        let data = LanguageActionData {
            language: choice.code().to_owned(),
            chat_id,
            from_id,
            panel: "configure".to_owned(),
        };
        let wire = callback(state, keys::ROUTE_CONFIGURE_LANGUAGE, &data).await?;
        languages.push(InlineKeyboardButton::callback(
            selected(choice == locale, choice.native_name()),
            wire,
        ));
    }
    let done = callback(
        state,
        keys::ROUTE_CONFIGURE_COMPLETE,
        &CompleteActionData { chat_id, from_id },
    )
    .await?;
    Ok(vec![
        vec![InlineKeyboardButton::callback(LANGUAGE_HEADER, nop)],
        languages,
        vec![InlineKeyboardButton::callback(
            i18n.t(
                locale,
                "commands.groups.recap.commands.configureRecap.menu.done",
                &[],
            ),
            done,
        )],
    ])
}

/// Build the full menu from a single snapshot, storing each action in Go's wire format.
pub async fn build_configure_keyboard(
    state: &(impl RecapStateStore + ?Sized),
    i18n: &I18n,
    locale: Locale,
    view: ConfigureRecapView,
) -> Result<InlineKeyboardMarkup> {
    let ConfigureRecapView {
        chat_id,
        from_id,
        recap_enabled,
        send_mode,
        rates_per_day,
        pin_enabled,
    } = view;
    let nop = state.put_callback(ROUTE_NOP, r#""""#).await?;
    let header = |key| {
        vec![InlineKeyboardButton::callback(
            i18n.t(locale, key, &[]),
            nop.clone(),
        )]
    };
    let enabled = i18n.t(
        locale,
        "commands.groups.recap.commands.configureRecap.menu.enabled",
        &[],
    );
    let disabled = i18n.t(
        locale,
        "commands.groups.recap.commands.configureRecap.menu.disabled",
        &[],
    );
    let switches = [(true, &enabled), (false, &disabled)];
    let mut toggles = Vec::new();
    for (status, label) in switches {
        let wire = callback(
            state,
            keys::ROUTE_CONFIGURE_TOGGLE,
            &ToggleActionData {
                status,
                chat_id,
                from_id,
            },
        )
        .await?;
        toggles.push(InlineKeyboardButton::callback(
            selected(status == recap_enabled, label),
            wire,
        ));
    }
    let mut modes = Vec::new();
    for mode in [0, 1] {
        let wire = callback(
            state,
            keys::ROUTE_CONFIGURE_ASSIGN_MODE,
            &AssignModeActionData {
                mode,
                chat_id,
                from_id,
            },
        )
        .await?;
        modes.push(InlineKeyboardButton::callback(
            selected(mode == send_mode, &mode_label(i18n, locale, mode)),
            wire,
        ));
    }
    let mut rows = vec![
        header("commands.groups.recap.commands.configureRecap.menu.recapHeader"),
        toggles,
        header("commands.groups.recap.commands.configureRecap.menu.deliveryHeader"),
        modes,
    ];
    if recap_enabled {
        let mut rate_row = Vec::new();
        for rates in [2, 3, 4] {
            let wire = callback(
                state,
                keys::ROUTE_CONFIGURE_AUTO_RECAP_RATES_PER_DAY,
                &RatesActionData {
                    rates,
                    chat_id,
                    from_id,
                },
            )
            .await?;
            let label = i18n.t(
                locale,
                "commands.groups.recap.commands.configureRecap.menu.ratesOption",
                &[("Rates", &rates.to_string())],
            );
            rate_row.push(InlineKeyboardButton::callback(
                selected(rates == rates_per_day, &label),
                wire,
            ));
        }
        let mut pins = Vec::new();
        for (status, label) in switches {
            let wire = callback(
                state,
                keys::ROUTE_CONFIGURE_PIN,
                &PinActionData { status, chat_id },
            )
            .await?;
            pins.push(InlineKeyboardButton::callback(
                selected(status == pin_enabled, label),
                wire,
            ));
        }
        rows.extend([
            header("commands.groups.recap.commands.configureRecap.menu.ratesHeader"),
            rate_row,
            header("commands.groups.recap.commands.configureRecap.menu.pinHeader"),
            pins,
        ]);
    }
    rows.extend(panel_footer(state, i18n, locale, chat_id, from_id, nop).await?);
    Ok(InlineKeyboardMarkup::new(rows))
}

fn panel_text(ctx: &AppContext, locale: Locale, status: &str) -> String {
    let mut text = ctx.i18n.t(
        locale,
        "commands.groups.recap.commands.configureRecap.instruction",
        &[],
    );
    if !status.is_empty() {
        text.push_str("\n\n");
        text.push_str(status);
    }
    text
}

async fn render_panel(
    ctx: &AppContext,
    msg: &Message,
    from_id: i64,
    locale: Locale,
    status: &str,
) -> Result<(String, InlineKeyboardMarkup)> {
    let chat_id = msg.chat.id.0;
    let state = ctx
        .recap_state
        .as_deref()
        .context("missing callback store")?;
    let recap_enabled =
        feature_flags::has_recap_enabled(&ctx.db, chat_id, msg.chat.title().unwrap_or_default())
            .await?;
    let options = recap_options::find_one(&ctx.db, chat_id).await?;
    let view = ConfigureRecapView {
        chat_id,
        from_id,
        recap_enabled,
        send_mode: options.as_ref().map_or(0, |o| o.auto_recap_send_mode),
        rates_per_day: options
            .as_ref()
            .map(|o| o.auto_recap_rates_per_day)
            .filter(|rate| *rate != 0)
            .unwrap_or(4),
        pin_enabled: options.is_some_and(|o| o.pin_auto_recap_message),
    };
    let keyboard = build_configure_keyboard(state, &ctx.i18n, locale, view).await?;
    Ok((panel_text(ctx, locale, status), keyboard))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refusal {
    BotNotAdmin,
    GroupsOnly,
    AdminRequired,
    CreatorRequired,
    CheckFailed,
}

impl Refusal {
    fn configure_key(self) -> &'static str {
        match self {
            Self::BotNotAdmin => "commands.groups.recap.commands.configureRecap.errors.botNotAdmin",
            Self::GroupsOnly => "commands.groups.recap.commands.configureRecap.errors.groupsOnly",
            Self::AdminRequired => {
                "commands.groups.recap.commands.configureRecap.errors.adminRequired"
            }
            Self::CreatorRequired => {
                "commands.groups.recap.commands.configureRecap.errors.creatorRequired"
            }
            Self::CheckFailed => "commands.groups.recap.commands.configureRecap.errors.applyFailed",
        }
    }

    fn language_key(self) -> &'static str {
        match self {
            Self::GroupsOnly => "commands.groups.recap.commands.language.groupsOnly",
            Self::AdminRequired => "commands.groups.recap.commands.language.adminsOnly",
            _ => "commands.groups.recap.commands.language.checkFailed",
        }
    }
}

fn is_group(msg: &Message) -> bool {
    msg.chat.is_group() || msg.chat.is_supergroup()
}

fn group_type(msg: &Message) -> &'static str {
    if msg.chat.is_group() {
        "group"
    } else {
        "supergroup"
    }
}

async fn check_bot(bot: &Bot, msg: &Message, me: &Me) -> Result<(), Refusal> {
    match bot.get_chat_member(msg.chat.id, me.id).await {
        Ok(member) if member.status() == ChatMemberStatus::Administrator => Ok(()),
        Ok(_) => Err(Refusal::BotNotAdmin),
        Err(_) => Err(Refusal::CheckFailed),
    }
}

async fn check_actor(
    bot: &Bot,
    msg: &Message,
    actor: &User,
    creator_only: bool,
) -> Result<(), Refusal> {
    if !is_group(msg) {
        return Err(Refusal::GroupsOnly);
    }
    if !creator_only && is_group_anonymous_bot(actor) {
        return Ok(());
    }
    let membership = bot
        .get_chat_member(msg.chat.id, actor.id)
        .await
        .map_err(|_| Refusal::CheckFailed)?;
    if membership.status() == ChatMemberStatus::Owner {
        return Ok(());
    }
    if !creator_only {
        return if membership.status() == ChatMemberStatus::Administrator {
            Ok(())
        } else {
            Err(Refusal::AdminRequired)
        };
    }
    // Go checks creator and administrator separately on creator-only routes.
    // Anonymous administrators can open the menu but cannot act as its creator.
    let admin = bot
        .get_chat_member(msg.chat.id, actor.id)
        .await
        .map_err(|_| Refusal::CheckFailed)?;
    if admin.status() == ChatMemberStatus::Administrator || is_group_anonymous_bot(actor) {
        Err(Refusal::CreatorRequired)
    } else {
        Err(Refusal::AdminRequired)
    }
}

pub async fn handle_configure_recap(
    bot: Bot,
    msg: Message,
    me: Me,
    ctx: Arc<AppContext>,
) -> ResponseResult<()> {
    let locale = ctx.locale_for(&msg.chat, msg.from.as_ref()).await;
    if !is_group(&msg) {
        let text = ctx.i18n.t(
            locale,
            "commands.groups.recap.commands.configureRecap.groupsOnly",
            &[],
        );
        return reply(&bot, &msg, &text, false, None).await;
    }
    let permission = match check_bot(&bot, &msg, &me).await {
        Err(reason) => Err(reason),
        Ok(()) => match msg.from.as_ref() {
            None => Err(Refusal::AdminRequired),
            Some(actor) => check_actor(&bot, &msg, actor, false)
                .await
                .map(|_| actor.id.0 as i64),
        },
    };
    match permission {
        Err(reason) if reason != Refusal::CheckFailed => {
            let text = ctx.i18n.t(locale, reason.configure_key(), &[]);
            return reply(&bot, &msg, &text, true, None).await;
        }
        Ok(from_id) => {
            if let Ok((text, markup)) = render_panel(&ctx, &msg, from_id, locale, "").await {
                return reply(&bot, &msg, &text, true, Some(markup)).await;
            }
        }
        Err(_) => {}
    }
    error!("failed to open recap configuration");
    reply(
        &bot,
        &msg,
        &ctx.i18n.t(locale, UNAVAILABLE, &[]),
        false,
        None,
    )
    .await
}

async fn edit_menu(bot: &Bot, msg: &Message, text: String, markup: InlineKeyboardMarkup) {
    match bot
        .edit_message_text(msg.chat.id, msg.id, text)
        .parse_mode(ParseMode::Html)
        .reply_markup(markup)
        .await
    {
        Ok(_) | Err(RequestError::Api(ApiError::MessageNotModified)) => {}
        Err(_) => error!("failed to edit recap panel"),
    }
}

async fn configure_error(bot: &Bot, msg: &Message, ctx: &AppContext, locale: Locale, key: &str) {
    static HTML: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<[^>]*>").expect("valid HTML pattern"));
    let text = panel_text(ctx, locale, &ctx.i18n.t(locale, key, &[]));
    // Error edits always reuse the original keyboard, so only the displayed
    // text or caption can change.
    let plain = HTML.replace_all(&text, "");
    if msg.text() == Some(plain.as_ref()) || msg.caption() == Some(plain.as_ref()) {
        return;
    }
    let markup = msg.reply_markup().cloned().unwrap_or_default();
    edit_menu(bot, msg, text, markup).await;
}

fn opened_anonymously(msg: &Message) -> bool {
    msg.reply_to_message()
        .and_then(|command| command.from.as_ref())
        .is_some_and(is_group_anonymous_bot)
}

fn shows_language(msg: &Message, ctx: &AppContext, locale: Locale) -> bool {
    let Some(markup) = msg.reply_markup() else {
        return false;
    };
    let [.., languages, done] = markup.inline_keyboard.as_slice() else {
        return false;
    };
    done.len() == 1
        && done[0].text
            == ctx.i18n.t(
                locale,
                "commands.groups.recap.commands.configureRecap.menu.done",
                &[],
            )
        && languages.len() == Locale::ALL.len()
        && languages.iter().zip(Locale::ALL).all(|(button, language)| {
            button.text == selected(language == locale, language.native_name())
        })
}

async fn tap_language(
    bot: &Bot,
    msg: &Message,
    actor: &User,
    data: LanguageActionData,
    ctx: &AppContext,
    locale: Locale,
    answer: &mut CallbackAnswer,
) {
    // A member who taps somebody else's panel must see the permission error.
    if let Err(reason) = check_actor(bot, msg, actor, false).await {
        answer.alert(&ctx.i18n.t(locale, reason.language_key(), &[]));
        return;
    }
    let chat_id = msg.chat.id.0;
    if data.chat_id != chat_id {
        return;
    }
    let from_id = actor.id.0 as i64;
    if data.from_id != from_id && !opened_anonymously(msg) {
        answer.toast(&ctx.i18n.t(
            locale,
            "commands.groups.recap.commands.language.notYourPanel",
            &[],
        ));
        return;
    }
    let Some(target) = Locale::from_canonical(&data.language) else {
        answer.alert(&ctx.i18n.t(locale, INVALID_ACTION, &[]));
        return;
    };
    let args = [("Language", target.native_name())];
    let status = if target == locale {
        answer.toast(&ctx.i18n.t(
            locale,
            "commands.groups.recap.commands.language.unchanged",
            &args,
        ));
        if shows_language(msg, ctx, locale) {
            return;
        }
        String::new()
    } else {
        let result = {
            let guard = ctx.access.write(chat_id).await;
            if guard.is_blocked() {
                answer.alert(&ctx.i18n.t(locale, INVALID_ACTION, &[]));
                return;
            }
            feature_flags::set_language(
                &ctx.db,
                chat_id,
                group_type(msg),
                msg.chat.title().unwrap_or_default(),
                target.code(),
            )
            .await
        };
        if result.is_err() {
            error!("failed to save the group language");
            answer.alert(&ctx.i18n.t(
                locale,
                "commands.groups.recap.commands.language.saveFailed",
                &[],
            ));
            return;
        }
        ctx.invalidate_locale(chat_id).await;
        answer.toast(&ctx.i18n.t(
            target,
            "commands.groups.recap.commands.language.toast",
            &args,
        ));
        ctx.i18n.t(
            target,
            "commands.groups.recap.commands.language.changed",
            &args,
        )
    };
    answer.send().await;
    match render_panel(ctx, msg, from_id, target, &status).await {
        Ok((text, markup)) => edit_menu(bot, msg, text, markup).await,
        Err(_) => error!("failed to redraw recap configuration"),
    }
}

enum Setting {
    Toggle(bool),
    Mode(i64),
    Rates(i64),
    Pin(bool),
    Complete,
    Language(LanguageActionData),
}

struct Tap {
    chat_id: i64,
    from_id: Option<i64>,
    setting: Setting,
}

fn decode_tap(route: &str, payload: &str) -> Option<Tap> {
    let (chat_id, from_id, setting) = match route {
        keys::ROUTE_CONFIGURE_TOGGLE => {
            let data: ToggleActionData = serde_json::from_str(payload).ok()?;
            (
                data.chat_id,
                Some(data.from_id),
                Setting::Toggle(data.status),
            )
        }
        keys::ROUTE_CONFIGURE_ASSIGN_MODE => {
            let data: AssignModeActionData = serde_json::from_str(payload).ok()?;
            (data.chat_id, Some(data.from_id), Setting::Mode(data.mode))
        }
        keys::ROUTE_CONFIGURE_AUTO_RECAP_RATES_PER_DAY => {
            let data: RatesActionData = serde_json::from_str(payload).ok()?;
            (data.chat_id, Some(data.from_id), Setting::Rates(data.rates))
        }
        keys::ROUTE_CONFIGURE_PIN => {
            let data: PinActionData = serde_json::from_str(payload).ok()?;
            (data.chat_id, None, Setting::Pin(data.status))
        }
        keys::ROUTE_CONFIGURE_COMPLETE => {
            let data: CompleteActionData = serde_json::from_str(payload).ok()?;
            (data.chat_id, Some(data.from_id), Setting::Complete)
        }
        keys::ROUTE_CONFIGURE_LANGUAGE => {
            let data: LanguageActionData = serde_json::from_str(payload).ok()?;
            // Older standalone panels used the same route without opening settings.
            if data.panel != "configure" {
                return None;
            }
            (data.chat_id, Some(data.from_id), Setting::Language(data))
        }
        _ => return None,
    };
    Some(Tap {
        chat_id,
        from_id,
        setting,
    })
}

async fn queue_recap(ctx: &AppContext, chat_id: i64, default_rate: i64) -> Result<()> {
    let options = recap_options::find_one(&ctx.db, chat_id).await?;
    let state = ctx
        .recap_state
        .as_deref()
        .context("missing callback store")?;
    queue_next_auto_recap(
        state,
        chat_id,
        options.map_or(default_rate, |option| option.auto_recap_rates_per_day),
        ctx.config.timezone_shift_seconds,
        codec::now_unix_millis(),
    )
    .await?;
    Ok(())
}

async fn apply_setting(
    ctx: &AppContext,
    msg: &Message,
    locale: Locale,
    setting: Setting,
    access: &mut AccessState,
) -> Result<String, &'static str> {
    let chat_id = msg.chat.id.0;
    let title = msg.chat.title().unwrap_or_default();
    let i18n = &ctx.i18n;
    match setting {
        Setting::Toggle(true) => {
            const ERROR: &str = "commands.groups.recap.commands.configureRecap.errors.enableFailed";
            feature_flags::enable_recap(&ctx.db, chat_id, group_type(msg), title)
                .await
                .map_err(|_| ERROR)?;
            queue_recap(ctx, chat_id, 4).await.map_err(|_| ERROR)?;
            Ok(i18n.t(
                locale,
                "commands.groups.recap.commands.configureRecap.status.recapOn",
                &[],
            ))
        }
        Setting::Toggle(false) => {
            feature_flags::disable_recap(&ctx.db, chat_id, group_type(msg), title)
                .await
                .map_err(
                    |_| "commands.groups.recap.commands.configureRecap.errors.disableFailed",
                )?;
            access.invalidate();
            Ok(i18n.t(
                locale,
                "commands.groups.recap.commands.configureRecap.status.recapOff",
                &[],
            ))
        }
        Setting::Mode(mode) => {
            recap_options::set_raw_send_mode(&ctx.db, chat_id, mode)
                .await
                .map_err(|_| "commands.groups.recap.commands.configureRecap.errors.modeFailed")?;
            let key = if mode == 1 {
                "commands.groups.recap.commands.configureRecap.status.modePrivate"
            } else {
                "commands.groups.recap.commands.configureRecap.status.modePublic"
            };
            Ok(i18n.t(locale, key, &[("Mode", &mode_label(i18n, locale, mode))]))
        }
        Setting::Rates(rates) => {
            const ERROR: &str = "commands.groups.recap.commands.configureRecap.errors.ratesFailed";
            recap_options::set_rates_per_day(&ctx.db, chat_id, rates)
                .await
                .map_err(|_| ERROR)?;
            queue_recap(ctx, chat_id, rates).await.map_err(|_| ERROR)?;
            let hours: &[i32] = match rates {
                2 => &[8, 20],
                3 => &[0, 8, 16],
                4 => &[2, 8, 14, 20],
                _ => &[],
            };
            let separator = i18n.t(
                locale,
                "commands.groups.recap.commands.configureRecap.status.timeSeparator",
                &[],
            );
            let times = hours
                .iter()
                .map(|hour| format!("<b>{hour:02}:00</b>"))
                .collect::<Vec<_>>()
                .join(&separator);
            Ok(i18n.t(
                locale,
                "commands.groups.recap.commands.configureRecap.status.rates",
                &[("Rates", &rates.to_string()), ("Times", &times)],
            ))
        }
        Setting::Pin(true) => {
            recap_options::set_pin_enabled(&ctx.db, chat_id)
                .await
                .map_err(
                    |_| "commands.groups.recap.commands.configureRecap.errors.pinEnableFailed",
                )?;
            Ok(i18n.t(
                locale,
                "commands.groups.recap.commands.configureRecap.status.pinOn",
                &[],
            ))
        }
        Setting::Pin(false) => {
            recap_options::set_pin_disabled(&ctx.db, chat_id)
                .await
                .map_err(
                    |_| "commands.groups.recap.commands.configureRecap.errors.pinDisableFailed",
                )?;
            Ok(i18n.t(
                locale,
                "commands.groups.recap.commands.configureRecap.status.pinOff",
                &[],
            ))
        }
        Setting::Complete | Setting::Language(_) => {
            unreachable!("non-mutating panel actions are handled separately")
        }
    }
}

pub(super) async fn handle_panel_callback(
    bot: &Bot,
    query: &CallbackQuery,
    me: Option<&Me>,
    route: &str,
    payload: &str,
    ctx: &AppContext,
    answer: &mut CallbackAnswer,
) {
    let Some(msg) = query
        .message
        .as_ref()
        .and_then(|message| message.regular_message())
    else {
        return;
    };
    let locale = ctx.locale_for(&msg.chat, Some(&query.from)).await;
    let Some(tap) = decode_tap(route, payload) else {
        answer.alert(&ctx.i18n.t(locale, INVALID_ACTION, &[]));
        return;
    };
    if let Setting::Language(data) = tap.setting {
        tap_language(bot, msg, &query.from, data, ctx, locale, answer).await;
        return;
    }
    let from_id = query.from.id.0 as i64;
    if tap.chat_id != msg.chat.id.0
        || (tap.from_id.is_some_and(|id| id != from_id) && !opened_anonymously(msg))
    {
        return;
    }
    if matches!(tap.setting, Setting::Complete) {
        match check_actor(bot, msg, &query.from, false).await {
            Ok(()) => {
                let _ = bot.delete_message(msg.chat.id, msg.id).await;
                if let Some(command) = msg.reply_to_message() {
                    let _ = bot.delete_message(msg.chat.id, command.id).await;
                }
            }
            Err(Refusal::CheckFailed) => {
                answer.alert(&ctx.i18n.t(locale, "system.errors.unexpected", &[]))
            }
            Err(_) => {}
        }
        return;
    }
    let Some(me) = me else {
        error!("missing bot identity for configuration change");
        return;
    };
    let creator_only = !matches!(tap.setting, Setting::Toggle(_));
    let permission = match check_bot(bot, msg, me).await {
        Ok(()) => check_actor(bot, msg, &query.from, creator_only).await,
        Err(reason) => Err(reason),
    };
    if let Err(reason) = permission {
        if reason != Refusal::AdminRequired {
            configure_error(bot, msg, ctx, locale, reason.configure_key()).await;
        }
        return;
    }

    // Permission checks may finish after a migration or removal. Serialize
    // the final check and mutation, then release before any Telegram request.
    let result = {
        let mut access = ctx.access.write(msg.chat.id.0).await;
        if access.is_blocked() {
            answer.alert(&ctx.i18n.t(locale, INVALID_ACTION, &[]));
            return;
        }
        apply_setting(ctx, msg, locale, tap.setting, &mut access).await
    };
    match result {
        Ok(status) => match render_panel(ctx, msg, from_id, locale, &status).await {
            Ok((text, markup)) => edit_menu(bot, msg, text, markup).await,
            Err(_) => {
                error!("failed to redraw recap configuration");
                configure_error(bot, msg, ctx, locale, UNAVAILABLE).await;
            }
        },
        Err(key) => {
            error!(key, "failed to apply recap configuration");
            configure_error(bot, msg, ctx, locale, key).await;
        }
    }
}
