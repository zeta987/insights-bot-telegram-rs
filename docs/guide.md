# Configure and use Insights Bot

[Project overview](../README.md) · [正體中文](guide.zh-TW.md) · [Environment variables](../.env.example)

## Set up a group

1. Give the bot access to ordinary group messages and make it an administrator so it can manage recap settings. If you enable pinning, grant permission to pin messages.
2. Run `/configure_recap` in the group. Group admins can enable or disable recaps and set the group language. Only the group owner can choose where recaps are sent, how many are generated per day and whether they are pinned. Tell members what the bot stores and which model providers may receive their messages.
3. Once there are at least **six eligible messages** in the selected window, run `/recap` and choose 1, 2, 4, 6, 12 or 24 hours. The overview, details and model information appear in collapsible sections.

| Task | Command |
| --- | --- |
| Start the bot or show help | `/start` or `/help` |
| Change the group's language | `/configure_recap` |
| Receive automatic recaps privately | Open a private chat with the bot and send `/start`, then send `/subscribe_recap` in the group. To stop, send `/unsubscribe_recap` in the group. |
| Summarize forwarded messages | In a private chat, send `/recap_forwarded_start`, forward the messages, then send `/recap_forwarded`. The recap follows the sender's language. |
| Discard the current private batch | `/cancel` |

### Automatic delivery

Public mode sends the recap to the group and to eligible private subscribers. Subscriber-only mode sends nothing to the group. Before each private delivery, the bot checks that the recipient is still in the group. If it cannot confirm membership, it skips that message. If the subscriber list cannot be refreshed, private copies may not go out. In public mode, the bot can still post to the group if it has permission.

| Recaps per day | Scheduled hours | History per recap |
| --- | --- | --- |
| 2 | 08:00, 20:00 | 12 hours |
| 3 | 00:00, 08:00, 16:00 | 8 hours |
| 4 (default) | 02:00, 08:00, 14:00, 20:00 | 6 hours |

`TIMEZONE_SHIFT_SECONDS` is a fixed offset from UTC in seconds. The default is `0`. For Taiwan, use `28800`. The offset also determines the current year in prompts. Automatic recaps need at least six eligible messages and process the entire window. Delivery is limited to five sends per second.

For public manual requests, the longer of the group's interval and `HARD_LIMIT_MANUAL_RECAP_RATE_PER_SECONDS` applies. The global interval defaults to zero. Negative or invalid values count as zero.

### Reuse and language buttons

A manual group recap can reuse overlapping parts of earlier recaps from the same group and in the same language, including automatic ones. The bot summarizes any messages not yet covered and asks the model to merge the result, even when previous recaps cover the entire window. If merging fails, it uses the same verified messages to generate a fresh recap. The model section reports reuse and coverage. On large databases, monitor query latency.

For public recaps, a language button cycles through available English, Traditional Chinese and Simplified Chinese versions for the reader who taps it. The group still sees the original. Each tap reads the stored translation for that message part without calling a model. Private and forwarded recaps keep their original language.

Set `CHECK_MODEL` to enable translations. The bot prepares the other two languages in parallel and checks each draft. It omits failed translations and may shorten long ones to keep message parts aligned. If alignment or saving fails, it sends the original without buttons. Rich messages split at 30,000 UTF-8 bytes. Plain text is limited to 4,096 UTF-16 code units per message.

## Configure the service

The [example file](../.env.example) contains commented settings. Supply secrets through the deployment environment. Existing environment variables take precedence over file values. The executable also looks for `.env` in parent directories and beside the executable. Keep test runs separate from real configuration.

### Required settings and storage

| Setting | What to supply |
| --- | --- |
| `TELEGRAM_BOT_TOKEN` | The token for this bot. Run only one consumer for the token. |
| `OPENAI_API_SECRET` | The model API secret. `OPENAI_API_KEY` works only if `OPENAI_API_SECRET` is absent. A blank primary secret prevents startup. |
| `DATABASE_URL` or `DB_CONNECTION_STR` | A `postgres://` or `postgresql://` URL naming an existing PostgreSQL database. A nonblank `DATABASE_URL` takes precedence. Check the value your host injects. |
| `REDIS_HOST`, `REDIS_PORT` | The host defaults to `localhost`. The port is required and must be 1–65535. In a container, specify both explicitly. |

For a new, empty PostgreSQL database, set `IB_ALLOW_EMPTY_DATABASE=1` for the first startup to create tables, then remove it. The bot validates the schema before writing. History IDs must be UUIDs and all required tables must be in one schema. Specify `search_path` at most once with a nonblank value. Unsupported URL options such as `connect_timeout` prevent startup.

For local testing, `SQLITE_PATH` selects a file only when both PostgreSQL settings are unset. There is no default file or automatic fallback on connection failure.

Redis holds the schedule, button actions, forwarded batches, rate limits and access state. `REDIS_DB` defaults to `0`. Set `REDIS_USERNAME` and `REDIS_PASSWORD` as needed. `REDIS_TLS_ENABLED` defaults to off. `REDIS_CLIENT_CACHE_ENABLED` is accepted but does not enable a client cache.

### Telegram and health checks

- `TELEGRAM_BOT_API_ENDPOINT` defaults to `https://api.telegram.org` and also handles file downloads. A path prefix is allowed. Omit the query and fragment. The endpoint must accept direct requests without redirects.
- Leave `TELEGRAM_BOT_WEBHOOK_URL` unset for long polling. For a webhook, supply a public HTTPS base URL without the token, query or fragment. The bot binds locally before registering and appends the token itself. Forward the full path and `X-Telegram-Bot-Api-Secret-Token` header. **Exclude both from proxy logs.**
- `TELEGRAM_BOT_WEBHOOK_PORT` defaults to `7071`. `HEALTH_HTTP_PORT` defaults to `7069`. Choose distinct ports in the range 1–65535. Invalid webhook ports also prevent polling startup.
- `GET /health` returns 503 until Telegram authorization, the schedule poller and automatic recaps have started, then 200. These are startup flags. Check delivery and worker activity separately.

Concurrent copies of a webhook update share one result. The listener remembers up to 16,384 successful update IDs for up to 24 hours. Telegram can retry after a 503 response. Restarting clears this record. Allow time for accepted updates and background jobs to finish during shutdown. The webhook stays registered after shutdown. Starting in polling mode removes it and keeps pending updates.

### Models, prompts and language

`OPENAI_API_HOST` defaults to `https://api.openai.com`. Include `https://` for remote gateways. A bare host uses HTTP. The bot keeps an explicit port, discards paths, queries and fragments, and rejects embedded credentials. The gateway must support streaming at `/v1/chat/completions`. The HTTP client does not follow redirects or automatically replay requests. Application retries and fallback models can incur additional charges.

| Purpose | Primary setting | Default | Fallback list |
| --- | --- | --- | --- |
| Detailed recap | `OPENAI_API_MODEL_NAME` | `gpt-3.5-turbo` | `OPENAI_API_MODEL_NAME_backup` |
| Overview | `SARCASTIC_CONDENSED_MODEL_NAME` | Detailed recap model | `SARCASTIC_CONDENSED_MODEL_NAME_backup` |
| Format checks and translation review | `CHECK_MODEL` | Off | `CHECK_MODEL_backup` |
| Translation | `RECAP_TRANSLATION_MODEL_NAME` | `gemini-3.5-flash-lite` | `RECAP_TRANSLATION_MODEL_NAME_backup` |
| Media | `MEDIA_UNDERSTANDING_MODEL_NAME` | Detailed recap model | `MEDIA_UNDERSTANDING_MODEL_NAME_backup` |

Keep the lowercase `_backup` suffix. Lists default to empty. Models are tried in comma-separated order, skipping duplicates and the primary model. A checker backup requires a primary checker. Translations share a four-request-per-second limit. Each translation attempt allows 90 seconds for generation and ten minutes for checking. Multiple attempts can delay delivery.

- `OPENAI_API_TOKEN_LIMIT` defaults to 4096. Keep `OPENAI_API_CHAT_HISTORIES_RECAP_TOKEN_LIMIT`, the reserve, below that total. The default reserve is 2000.
- `SARCASTIC_CONDENSED_SYSTEM_PROMPT` and `SARCASTIC_CONDENSED_USER_PROMPT` override the built-in overview prompts. Startup validates the user template. It accepts `{{ .ChatHistory }}`, `{{ .Language }}`, `printf` and comments.
- `RECAP_FACT_CHECK_ENABLED` adds a request for web-based fact-checking to the bot's prompts, which requires a gateway that supports it. `CHAT_HISTORIES_RECAP_REUSE_ENABLED` controls whether manual recaps reuse earlier results. Both default to on. Disable them with `0` or `false`, ignoring case and surrounding whitespace. For switches that default to off, use exactly `1` or `true` to enable them.
- `INSIGHTS_LANG` sets the startup locale only. It defaults to `en` and accepts `zh-TW`, `zh-CN`, `zh-Hant` and `zh-Hans`. Group and sender preferences still apply. `LOCALES_DIR` defaults to `./locales` (`/app/locales` in the image). Use `en.yaml`, `zh-TW.yaml` or `zh-CN.yaml` to override individual embedded strings. Invalid override files prevent startup. Files ending in `.yml` are ignored.

## Privacy and retention

### Media processing

`MEDIA_UNDERSTANDING_ENABLED` defaults to off. While it is off, the bot still records captions in groups with recaps enabled but skips media-only messages. When it is on, the bot can download files or thumbnails and look up custom emoji. Media models and their backups may receive images, stickers, emoji, audio, video, GIFs, PDFs or text extracted from documents, along with filename or emoji hints. The checker may receive an image and draft description. The resulting descriptions become part of chat history.

| Limit | Default | Applies to |
| --- | --- | --- |
| `MEDIA_UNDERSTANDING_MAX_FILE_MB` | 10 MiB | Each download, capped at 20 MiB |
| `MEDIA_UNDERSTANDING_MAX_VOICE_SECONDS` | 300 | Voice messages and audio files |
| `MEDIA_UNDERSTANDING_MAX_VIDEO_SECONDS` | 180 | Videos, round video messages and GIFs |

Use positive integers. Invalid or nonpositive values fall back to the defaults. `CHAT_HISTORIES_SUMMARIZATION_LANGUAGE` controls the language of media descriptions and review. It defaults to `Simplified Chinese` independently of the group's recap language.

For GIFs, the first frame's dimensions and pixels determine whether the model receives the animation or a rendered PNG. Uncovered canvas space does not count as transparency. If Telegram supplies MP4, the first request includes the whole video. Verify important details such as times against the original.

Redis caches descriptions per chat for 14 days, or 180 days for stickers, custom emoji and GIFs. Descriptions affected by temporary failures and provisional ones based on thumbnails expire after 30 minutes. Quoted messages and private forwarded batches can use cached descriptions but do not start new media jobs.

### Edits and deletion checks

When a message is edited, the bot updates the stored original and any quoted copies in replies, including those in private forwarded batches. If nothing recordable remains, it clears the stored text. A recap already in progress can still include the earlier text, but the bot will not reuse that recap later.

Optional MTProto verification needs `TELEGRAM_API_ID` (1–2,147,483,647), a nonblank `TELEGRAM_API_HASH`, a bot token starting with a positive numeric ID and `:`, and Redis session storage. Omit either application credential to disable the connection. It runs alongside polling or webhooks.

Only messages that Telegram explicitly reports as empty are omitted from the current recap. Uncertain messages remain. On failure or timeout (15 seconds for manual recaps, 30 for automatic ones), the bot uses the original snapshot. **Deletion checks do not erase stored history.** For 30 days after a group becomes a supergroup, the bot avoids checking older message IDs against the new group.

### Backups and diagnostics

Back up PostgreSQL and Redis together. PostgreSQL stores history, subscriptions, recap logs, delivery records, usage and the rendered translations in `recap_language_variants`. Language buttons depend on those translations. Keep the MTProto session, channel access hashes and their generation marker together in Redis. A missing marker or unresolved account mismatch can disable verification. Protect backups as secrets.

`LOG_LEVEL` defaults to `info`. Logs go to standard output. If `LOG_FILE_PATH` is set, they are also appended to that file. Keep `OPENAI_VERBOSE_PAYLOAD_LOGS` off with real conversations. It can expose prompts, model responses and output that failed checks.

## Build and test in isolation

Use Rust 1.99.1 and the committed lockfile. Run these commands from the repository root.

```powershell
cargo build --locked
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
```

### Selected integration tests

Use PowerShell 7 and Docker with the `postgres:16-alpine` and `redis:7` images. Reserve loopback ports 55432 and 56379. Make sure no other test run is using `ib-port-pg` or `ib-port-redis`. The script configures test credentials, requires both services to be reachable and removes its containers and volumes on `stop`. Run only one test session at a time per pair of containers.

```powershell
function Invoke-FixtureCheck {
    pwsh -NoProfile -File scripts/parity-test.ps1 @args
    if ($LASTEXITCODE -ne 0) { throw "Fixture check failed ($LASTEXITCODE)" }
}

Invoke-FixtureCheck start
try {
    for ($attempt = 1; $attempt -le 30; $attempt++) {
        pwsh -NoProfile -File scripts/parity-test.ps1 inspect
        if ($LASTEXITCODE -eq 0) { break }
        if ($attempt -eq 30) { throw "Services unavailable" }
        Start-Sleep -Seconds 1
    }
    Invoke-FixtureCheck test -Options '--test config_tests --test command_menu_tests --test telegram_listener_tests --test postgres_startup_tests --test redis_history_edits_tests'
} finally {
    Invoke-FixtureCheck stop
}
```

### Container check

You also need the `python:3.13-alpine` image available locally. The script uses an internal network with no published ports, simulated Telegram and model APIs, and a disposable database and Redis instance. It checks webhook authorization, message edits, manual and scheduled recaps, language buttons and restart behavior. It then removes the resources it created.

```powershell
docker build -t ib-port-rust:local .
if ($LASTEXITCODE -ne 0) { throw "Image build failed" }
pwsh -NoProfile -File scripts/parity-container.ps1 -Image ib-port-rust:local
if ($LASTEXITCODE -ne 0) { throw "Container check failed" }
```

Use a dedicated test bot and synthetic messages for live checks. `AUTO_RECAP_TEST_ENABLED=1` with a nonzero `AUTO_RECAP_TEST_CHAT_ID` triggers an **additional** automatic recap on startup. Remove both after the test. Reserve `OPENAI_FORCE_CHECK_MODEL_FAILURE` and `OPENAI_FORCE_CONDENSED_PRIMARY_FAILURE_FOR_TEST` for isolated failure tests.
