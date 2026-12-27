CREATE TABLE IF NOT EXISTS chat_histories (
    id UUID NOT NULL PRIMARY KEY,
    chat_id BIGINT NOT NULL DEFAULT 0,
    chat_title TEXT NOT NULL DEFAULT '',
    chat_type TEXT NOT NULL DEFAULT '',
    message_id BIGINT NOT NULL DEFAULT 0,
    user_id BIGINT NOT NULL DEFAULT 0,
    username TEXT NOT NULL DEFAULT '',
    full_name TEXT NOT NULL DEFAULT '',
    text TEXT NOT NULL DEFAULT '',
    replied_to_message_id BIGINT NOT NULL DEFAULT 0,
    replied_to_user_id BIGINT NOT NULL DEFAULT 0,
    replied_to_full_name TEXT NOT NULL DEFAULT '',
    replied_to_username TEXT NOT NULL DEFAULT '',
    replied_to_text TEXT NOT NULL DEFAULT '',
    replied_to_chat_type TEXT NOT NULL DEFAULT '',
    chatted_at BIGINT NOT NULL,
    embedded BOOLEAN NOT NULL DEFAULT false,
    from_platform BIGINT NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS feedback_chat_histories_recaps_reactions (
    id UUID NOT NULL PRIMARY KEY,
    chat_id BIGINT NOT NULL DEFAULT 0,
    log_id UUID NOT NULL,
    user_id BIGINT NOT NULL DEFAULT 0,
    "type" VARCHAR NOT NULL DEFAULT 'none',
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS feedback_summarizations_reactions (
    id UUID NOT NULL PRIMARY KEY,
    chat_id BIGINT NOT NULL DEFAULT 0,
    log_id UUID NOT NULL,
    user_id BIGINT NOT NULL DEFAULT 0,
    "type" VARCHAR NOT NULL DEFAULT 'none',
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS log_chat_histories_recaps (
    id UUID NOT NULL PRIMARY KEY,
    chat_id BIGINT NOT NULL DEFAULT 0,
    recap_inputs TEXT NOT NULL DEFAULT '',
    recap_outputs TEXT NOT NULL DEFAULT '',
    from_platform BIGINT NOT NULL DEFAULT 0,
    prompt_token_usage BIGINT NOT NULL DEFAULT 0,
    completion_token_usage BIGINT NOT NULL DEFAULT 0,
    total_token_usage BIGINT NOT NULL DEFAULT 0,
    recap_type BIGINT NOT NULL DEFAULT 0,
    model_name VARCHAR NOT NULL DEFAULT '',
    language VARCHAR NOT NULL DEFAULT '',
    first_message_id BIGINT NOT NULL DEFAULT 0,
    last_message_id BIGINT NOT NULL DEFAULT 0,
    reused_recap_count BIGINT NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS metric_open_ai_chat_completion_token_usages (
    id UUID NOT NULL PRIMARY KEY,
    prompt_operation TEXT NOT NULL DEFAULT '',
    prompt_character_length BIGINT NOT NULL DEFAULT 0,
    prompt_token_usage BIGINT NOT NULL DEFAULT 0,
    completion_character_length BIGINT NOT NULL DEFAULT 0,
    completion_token_usage BIGINT NOT NULL DEFAULT 0,
    total_token_usage BIGINT NOT NULL DEFAULT 0,
    model_name VARCHAR NOT NULL DEFAULT '',
    created_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS recap_language_variants (
    id UUID NOT NULL PRIMARY KEY,
    token VARCHAR NOT NULL UNIQUE,
    chat_id BIGINT NOT NULL,
    default_language VARCHAR NOT NULL,
    variants_gzip BYTEA NOT NULL,
    created_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS sent_messages (
    id UUID NOT NULL PRIMARY KEY,
    chat_id BIGINT NOT NULL DEFAULT 0,
    message_id BIGINT NOT NULL DEFAULT 0,
    text TEXT NOT NULL DEFAULT '',
    is_pinned BOOLEAN NOT NULL DEFAULT false,
    from_platform BIGINT NOT NULL DEFAULT 0,
    message_type BIGINT NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS telegram_chat_auto_recaps_subscribers (
    id UUID NOT NULL PRIMARY KEY,
    chat_id BIGINT NOT NULL DEFAULT 0,
    user_id BIGINT NOT NULL DEFAULT 0,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS telegram_chat_feature_flags (
    id UUID NOT NULL PRIMARY KEY,
    chat_id BIGINT NOT NULL UNIQUE,
    chat_type TEXT NOT NULL,
    chat_title TEXT NOT NULL DEFAULT '',
    feature_chat_histories_recap BOOLEAN NOT NULL DEFAULT false,
    feature_language TEXT NOT NULL DEFAULT '',
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS telegram_chat_recaps_options (
    id UUID NOT NULL PRIMARY KEY,
    chat_id BIGINT NOT NULL UNIQUE,
    auto_recap_send_mode BIGINT NOT NULL DEFAULT 0,
    manual_recap_rate_per_seconds BIGINT NOT NULL DEFAULT 0,
    auto_recap_rates_per_day BIGINT NOT NULL DEFAULT 0,
    pin_auto_recap_message BOOLEAN NOT NULL DEFAULT false,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS recaplanguagevariants_chat_id ON recap_language_variants (chat_id);
