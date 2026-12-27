CREATE TABLE IF NOT EXISTS chat_histories (
    id TEXT NOT NULL PRIMARY KEY,
    chat_id INTEGER NOT NULL DEFAULT 0,
    chat_title TEXT NOT NULL DEFAULT '',
    chat_type TEXT NOT NULL DEFAULT '',
    message_id INTEGER NOT NULL DEFAULT 0,
    user_id INTEGER NOT NULL DEFAULT 0,
    username TEXT NOT NULL DEFAULT '',
    full_name TEXT NOT NULL DEFAULT '',
    text TEXT NOT NULL DEFAULT '',
    replied_to_message_id INTEGER NOT NULL DEFAULT 0,
    replied_to_user_id INTEGER NOT NULL DEFAULT 0,
    replied_to_full_name TEXT NOT NULL DEFAULT '',
    replied_to_username TEXT NOT NULL DEFAULT '',
    replied_to_text TEXT NOT NULL DEFAULT '',
    replied_to_chat_type TEXT NOT NULL DEFAULT '',
    chatted_at INTEGER NOT NULL,
    embedded INTEGER NOT NULL DEFAULT 0,
    from_platform INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS feedback_chat_histories_recaps_reactions (
    id TEXT NOT NULL PRIMARY KEY,
    chat_id INTEGER NOT NULL DEFAULT 0,
    log_id TEXT NOT NULL,
    user_id INTEGER NOT NULL DEFAULT 0,
    "type" TEXT NOT NULL DEFAULT 'none' CHECK ("type" IN ('none', 'up_vote', 'down_vote', 'lmao')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS feedback_summarizations_reactions (
    id TEXT NOT NULL PRIMARY KEY,
    chat_id INTEGER NOT NULL DEFAULT 0,
    log_id TEXT NOT NULL,
    user_id INTEGER NOT NULL DEFAULT 0,
    "type" TEXT NOT NULL DEFAULT 'none' CHECK ("type" IN ('none', 'up_vote', 'down_vote', 'lmao')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS log_chat_histories_recaps (
    id TEXT NOT NULL PRIMARY KEY,
    chat_id INTEGER NOT NULL DEFAULT 0,
    recap_inputs TEXT NOT NULL DEFAULT '',
    recap_outputs TEXT NOT NULL DEFAULT '',
    from_platform INTEGER NOT NULL DEFAULT 0,
    prompt_token_usage INTEGER NOT NULL DEFAULT 0,
    completion_token_usage INTEGER NOT NULL DEFAULT 0,
    total_token_usage INTEGER NOT NULL DEFAULT 0,
    recap_type INTEGER NOT NULL DEFAULT 0,
    model_name TEXT NOT NULL DEFAULT '',
    language TEXT NOT NULL DEFAULT '',
    first_message_id INTEGER NOT NULL DEFAULT 0,
    last_message_id INTEGER NOT NULL DEFAULT 0,
    reused_recap_count INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS metric_open_ai_chat_completion_token_usages (
    id TEXT NOT NULL PRIMARY KEY,
    prompt_operation TEXT NOT NULL DEFAULT '',
    prompt_character_length INTEGER NOT NULL DEFAULT 0,
    prompt_token_usage INTEGER NOT NULL DEFAULT 0,
    completion_character_length INTEGER NOT NULL DEFAULT 0,
    completion_token_usage INTEGER NOT NULL DEFAULT 0,
    total_token_usage INTEGER NOT NULL DEFAULT 0,
    model_name TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS recap_language_variants (
    id TEXT NOT NULL PRIMARY KEY,
    token TEXT NOT NULL UNIQUE,
    chat_id INTEGER NOT NULL,
    default_language TEXT NOT NULL,
    variants_gzip BLOB NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sent_messages (
    id TEXT NOT NULL PRIMARY KEY,
    chat_id INTEGER NOT NULL DEFAULT 0,
    message_id INTEGER NOT NULL DEFAULT 0,
    text TEXT NOT NULL DEFAULT '',
    is_pinned INTEGER NOT NULL DEFAULT 0,
    from_platform INTEGER NOT NULL DEFAULT 0,
    message_type INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS telegram_chat_auto_recaps_subscribers (
    id TEXT NOT NULL PRIMARY KEY,
    chat_id INTEGER NOT NULL DEFAULT 0,
    user_id INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS telegram_chat_feature_flags (
    id TEXT NOT NULL PRIMARY KEY,
    chat_id INTEGER NOT NULL UNIQUE,
    chat_type TEXT NOT NULL,
    chat_title TEXT NOT NULL DEFAULT '',
    feature_chat_histories_recap INTEGER NOT NULL DEFAULT 0,
    feature_language TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS telegram_chat_recaps_options (
    id TEXT NOT NULL PRIMARY KEY,
    chat_id INTEGER NOT NULL UNIQUE,
    auto_recap_send_mode INTEGER NOT NULL DEFAULT 0,
    manual_recap_rate_per_seconds INTEGER NOT NULL DEFAULT 0,
    auto_recap_rates_per_day INTEGER NOT NULL DEFAULT 0,
    pin_auto_recap_message INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS recaplanguagevariants_chat_id ON recap_language_variants (chat_id);
