CREATE TABLE public.chat_histories (
    id uuid NOT NULL,
    chat_id bigint DEFAULT 0 NOT NULL,
    chat_title text DEFAULT ''::text NOT NULL,
    chat_type text DEFAULT ''::text NOT NULL,
    message_id bigint DEFAULT 0 NOT NULL,
    user_id bigint DEFAULT 0 NOT NULL,
    username text DEFAULT ''::text NOT NULL,
    full_name text DEFAULT ''::text NOT NULL,
    text text DEFAULT ''::text NOT NULL,
    replied_to_message_id bigint DEFAULT 0 NOT NULL,
    replied_to_user_id bigint DEFAULT 0 NOT NULL,
    replied_to_full_name text DEFAULT ''::text NOT NULL,
    replied_to_username text DEFAULT ''::text NOT NULL,
    replied_to_text text DEFAULT ''::text NOT NULL,
    replied_to_chat_type text DEFAULT ''::text NOT NULL,
    chatted_at bigint NOT NULL,
    embedded boolean DEFAULT false NOT NULL,
    from_platform bigint DEFAULT 0 NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);
CREATE TABLE public.feedback_chat_histories_recaps_reactions (
    id uuid NOT NULL,
    chat_id bigint DEFAULT 0 NOT NULL,
    log_id uuid NOT NULL,
    user_id bigint DEFAULT 0 NOT NULL,
    type character varying DEFAULT 'none'::character varying NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);
CREATE TABLE public.feedback_summarizations_reactions (
    id uuid NOT NULL,
    chat_id bigint DEFAULT 0 NOT NULL,
    log_id uuid NOT NULL,
    user_id bigint DEFAULT 0 NOT NULL,
    type character varying DEFAULT 'none'::character varying NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);
CREATE TABLE public.log_chat_histories_recaps (
    id uuid NOT NULL,
    chat_id bigint DEFAULT 0 NOT NULL,
    recap_inputs text DEFAULT ''::text NOT NULL,
    recap_outputs text DEFAULT ''::text NOT NULL,
    from_platform bigint DEFAULT 0 NOT NULL,
    prompt_token_usage bigint DEFAULT 0 NOT NULL,
    completion_token_usage bigint DEFAULT 0 NOT NULL,
    total_token_usage bigint DEFAULT 0 NOT NULL,
    recap_type bigint DEFAULT 0 NOT NULL,
    model_name character varying DEFAULT ''::character varying NOT NULL,
    language character varying DEFAULT ''::character varying NOT NULL,
    first_message_id bigint DEFAULT 0 NOT NULL,
    last_message_id bigint DEFAULT 0 NOT NULL,
    reused_recap_count bigint DEFAULT 0 NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);
CREATE TABLE public.log_summarizations (
    id uuid NOT NULL,
    content_url text DEFAULT ''::text NOT NULL,
    content_title text DEFAULT ''::text NOT NULL,
    content_author text DEFAULT ''::text NOT NULL,
    content_text text DEFAULT ''::text NOT NULL,
    content_summarized_outputs text DEFAULT ''::text NOT NULL,
    from_platform bigint DEFAULT 0 NOT NULL,
    prompt_token_usage bigint DEFAULT 0 NOT NULL,
    completion_token_usage bigint DEFAULT 0 NOT NULL,
    total_token_usage bigint DEFAULT 0 NOT NULL,
    model_name character varying DEFAULT ''::character varying NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);
CREATE TABLE public.metric_open_ai_chat_completion_token_usages (
    id uuid NOT NULL,
    prompt_operation text DEFAULT ''::text NOT NULL,
    prompt_character_length bigint DEFAULT 0 NOT NULL,
    prompt_token_usage bigint DEFAULT 0 NOT NULL,
    completion_character_length bigint DEFAULT 0 NOT NULL,
    completion_token_usage bigint DEFAULT 0 NOT NULL,
    total_token_usage bigint DEFAULT 0 NOT NULL,
    model_name character varying DEFAULT ''::character varying NOT NULL,
    created_at bigint NOT NULL
);
CREATE TABLE public.recap_language_variants (
    id uuid NOT NULL,
    token character varying NOT NULL,
    chat_id bigint NOT NULL,
    default_language character varying NOT NULL,
    variants_gzip bytea NOT NULL,
    created_at bigint NOT NULL
);
CREATE TABLE public.sent_messages (
    id uuid NOT NULL,
    chat_id bigint DEFAULT 0 NOT NULL,
    message_id bigint DEFAULT 0 NOT NULL,
    text text DEFAULT ''::text NOT NULL,
    is_pinned boolean DEFAULT false NOT NULL,
    from_platform bigint DEFAULT 0 NOT NULL,
    message_type bigint DEFAULT 0 NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);
CREATE TABLE public.slack_oauth_credentials (
    id uuid NOT NULL,
    team_id text NOT NULL,
    refresh_token text DEFAULT ''::text NOT NULL,
    access_token text NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);
CREATE TABLE public.telegram_chat_auto_recaps_subscribers (
    id uuid NOT NULL,
    chat_id bigint DEFAULT 0 NOT NULL,
    user_id bigint DEFAULT 0 NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);
CREATE TABLE public.telegram_chat_feature_flags (
    id uuid NOT NULL,
    chat_id bigint NOT NULL,
    chat_type text NOT NULL,
    chat_title text DEFAULT ''::text NOT NULL,
    feature_chat_histories_recap boolean DEFAULT false NOT NULL,
    feature_language text DEFAULT ''::text NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);
CREATE TABLE public.telegram_chat_recaps_options (
    id uuid NOT NULL,
    chat_id bigint NOT NULL,
    auto_recap_send_mode bigint DEFAULT 0 NOT NULL,
    manual_recap_rate_per_seconds bigint DEFAULT 0 NOT NULL,
    auto_recap_rates_per_day bigint DEFAULT 0 NOT NULL,
    pin_auto_recap_message boolean DEFAULT false NOT NULL,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL
);
CREATE TABLE public.telegram_chats (
    id bigint NOT NULL,
    type character varying NOT NULL,
    title character varying,
    username character varying,
    is_forum boolean DEFAULT false NOT NULL
);
ALTER TABLE public.telegram_chats ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.telegram_chats_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
ALTER TABLE ONLY public.chat_histories
    ADD CONSTRAINT chat_histories_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.feedback_chat_histories_recaps_reactions
    ADD CONSTRAINT feedback_chat_histories_recaps_reactions_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.feedback_summarizations_reactions
    ADD CONSTRAINT feedback_summarizations_reactions_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.log_chat_histories_recaps
    ADD CONSTRAINT log_chat_histories_recaps_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.log_summarizations
    ADD CONSTRAINT log_summarizations_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.metric_open_ai_chat_completion_token_usages
    ADD CONSTRAINT metric_open_ai_chat_completion_token_usages_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.recap_language_variants
    ADD CONSTRAINT recap_language_variants_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.sent_messages
    ADD CONSTRAINT sent_messages_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.slack_oauth_credentials
    ADD CONSTRAINT slack_oauth_credentials_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.telegram_chat_auto_recaps_subscribers
    ADD CONSTRAINT telegram_chat_auto_recaps_subscribers_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.telegram_chat_feature_flags
    ADD CONSTRAINT telegram_chat_feature_flags_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.telegram_chat_recaps_options
    ADD CONSTRAINT telegram_chat_recaps_options_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.telegram_chats
    ADD CONSTRAINT telegram_chats_pkey PRIMARY KEY (id);
CREATE UNIQUE INDEX recap_language_variants_token_key ON public.recap_language_variants USING btree (token);
CREATE INDEX recaplanguagevariants_chat_id ON public.recap_language_variants USING btree (chat_id);
CREATE UNIQUE INDEX slack_oauth_credentials_team_id_key ON public.slack_oauth_credentials USING btree (team_id);
CREATE UNIQUE INDEX telegram_chat_feature_flags_chat_id_key ON public.telegram_chat_feature_flags USING btree (chat_id);
CREATE UNIQUE INDEX telegram_chat_recaps_options_chat_id_key ON public.telegram_chat_recaps_options USING btree (chat_id);
