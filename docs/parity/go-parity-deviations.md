# Telegram deviations from Go v1.2.0

The baseline is `91184ab4773e1590b38fc306e952f373da90c6eb`. See [ADR 0002](../adr/0002-go-v1-2-parity.md)
for scope and decisions. Tests below identify the relevant assertions or
the checks still required. See [progress](go-v1.2-progress.md) for run results,
the [test map](go-v1.2-test-map.md) for comparisons with individual Go cases
and the [owner queue](go-v1.2-owner-queue.md) for outstanding observations.

## Retained differences

| Behavior | Reason and Go evidence | Rust checks under `tests/` |
| --- | --- | --- |
| Parse `REDIS_CLIENT_CACHE_ENABLED` without enabling a client cache | Go toggles rueidis caching in `internal/datastore/rueidis.go:39`. The Rust connection manager has no corresponding wiring. Keep accepting the configuration and query Redis directly. | `config_tests.rs::config_accepts_only_true_and_one_for_boolean_switches` covers parsing. `recap_redis_state_tests.rs::redis_backend_matches_the_in_memory_double` covers state operations, without asserting cache behavior. |
| Validate the Telegram API base before startup | `pkg/bots/tgbot/tgbot.go:120` appends a path directly. Reject invalid schemes, missing hosts, queries and fragments early. Trim trailing slashes and preserve proxy path prefixes. | `config_tests.rs::config_rejects_invalid_telegram_api_endpoints`, `config_rejects_telegram_api_endpoints_with_query_or_fragment` and `telegram_endpoint_tests.rs::teloxide_bot_preserves_the_configured_endpoint_path_prefix`. |
| Use the HTTP status when a Telegram error omits `error_code` | `pkg/bots/tgbot/rich_message.go:86` delegates to the Go Bot API client. Preserve useful diagnostics on malformed proxy responses while preferring explicit Telegram codes. | `telegram_rich_message_tests.rs::raw_rich_message_uses_http_status_without_error_code` and `raw_rich_message_preserves_telegram_bad_request_details`. |
| Require a valid `REDIS_PORT` at configuration time | Go's production loader passes through the raw string in `internal/configs/configs.go:392`. Rust rejects missing, zero and malformed ports before connection. | `config_tests.rs::config_rejects_invalid_redis_ports`. |
| Skip invalid UTF-16 entity ranges | `internal/models/chathistories/chat_histories.go:122–194` slices UTF-16 units directly. Reject overflow and out-of-bounds ranges to prevent a panic. Retain replacement-character decoding for in-bounds ranges that split a surrogate pair. | `message_capture_tests.rs::an_entity_that_overflows_its_end_index_is_skipped`, `an_entity_ending_one_past_the_text_is_skipped_while_its_neighbour_survives` and `a_range_that_splits_a_surrogate_pair_decodes_to_replacement_characters`. |
| Limit readiness checks to Telegram and auto recap | The Rust process has no pprof, web summarizer, Slack or Discord services to probe. Go lists these additional checks in `internal/services/health/health.go:51–85`. Rust also permits a health port override. | `lifecycle_tests.rs::health_reports_down_until_all_three_flags_flip_true` and `config_tests.rs::config_rejects_invalid_health_http_ports_but_defaults_when_absent`. |

## Approved scope and safety decisions

- **ADD-03 / P3.** With `SMR=off`, omit web summarization and references to
  `/smr` in all welcome and help text. Go registers the feature in
  `internal/bots/telegram/handlers/summarize/summarize.go`. The port keeps
  old feedback buttons usable. See `recap_manual_tests.rs::vote_keyboard_preserves_the_go_smr_compatibility_route`.
  `locale_contract_tests` checks all three bundles for excluded commands.
  `command_menu_tests` and `recap_subscription_tests` check menu and help output.
- **LANG-07 and LANG-08 / P3.** Go registers the hidden `/language` command
  in `internal/bots/telegram/handlers/recap/recap.go:57` and renders a
  standalone panel in `language.go`. The owner removed this duplicate path.
  Neither `/language` nor its addressed form opens a panel or changes settings.
  Open `/configure_recap` as an administrator while the bot is an administrator.
  Both layouts offer all three languages. Group language callbacks require
  `panel=configure` and still check permissions, chat and panel ownership.
  Retired or unrecognized language buttons only show an invalid-action alert.
  The private translation switch on a recap is independent of this setting.
  See `telegram_listener_tests::removed_language_command_is_inert_in_private_and_group_chats`,
  `language_panel_tests::retired_language_buttons_only_alert_without_mutating_configuration`
  and the configuration cases in the [test map](go-v1.2-test-map.md).
- **ADD-08 / P5.** In Go's `internal/thirdparty/openai/openai.go:798–881`,
  single-message summaries and link titles still allow external text into
  the final user message. Use the three-message design from
  `chatDerivedMessages` on both paths. Only the bot may supply the final
  instruction that controls gateway web tools. The integration test
  `openai_preprocessing_adapter_tests::chat_text_and_link_titles_cannot_enable_gateway_tools`
  checks both request bodies with adversarial trigger text.

## Retired exceptions from the previous baseline

- **Command menu.** Go now runs `SyncCommandMenu`. Match the default and
  `zh` menus in `pkg/bots/tgbot/command_menu_test.go` (LANG-12, PLATFORM-17).
- **Chinese locales.** Go now ships distinct Traditional and Simplified
  bundles. `locale_contract_tests` checks the distinct translations and
  the canonical and sender-language rules from `pkg/i18n/languages.go` and D10.
- **Missing recap options.** Go now uses temporary defaults for absent rows
  after enable and rate changes (`internal/bots/telegram/handlers/recap/callback_query.go:205–214,388–396`).
  Pin updates use `internal/models/tgchats/recaps_options.go:143–183`.
  `recap_configure_tests.rs` checks both the rendered menu and persisted
  settings after toggle, mode, rate and pin actions.
- **Awaitable auto-recap helpers.** These are test instrumentation, with
  coverage in `autorecap_runtime_tests.rs`. No public behavior differs by
  design. The [live record](go-v1.2-live-log.md) covers immediate dispatch.
  `scripts/parity-container.ps1` independently observes the production
  poller, matches the actual returned message ID and checks the next score.
- **Recaps cancelled by an edit.** The owner chose Go's behavior on
  2026-12-26. A running recap is delivered with the text it had read, and
  its log cannot be reused. `same_chat_dispatch_tests`,
  `autorecap_runtime_tests` and `recap_forwarded_tests` cover the three
  kinds. One exception remains. If Redis cannot store or confirm the access
  record during the edit, all current grants of the chat still expire.
- **Unknown finish reasons and roles.** The port refused words outside the
  SDK's list, which would have failed every answer of a gateway that uses
  its own. See `services::openai::stream::tests`.
- **Panicking handlers.** The port asked Telegram for the same update again.
  Go drops it. See
  `telegram_listener_tests::a_message_that_crashes_its_handler_is_not_requested_again`.
- **Silent pinning.** The port omitted `disable_notification`, which was
  never recorded as a difference. Every pinned automatic recap would have
  notified the group. See `autorecap_delivery_tests`.

## Listener and revocation safeguards

The Rust webhook keeps the result of each accepted update in memory for
up to 24 hours, retaining the latest 16,384 completions. Concurrent callers
share the pending result. Go acknowledges enqueueing and has no equivalent
receipt cache. Test both a disconnected client and a slow capture followed
by a repeated selector in `telegram_listener_tests::webhook_replay`.

Private manual recaps repeat the membership check after generation. A missing
departure event can otherwise leave the original grant usable. See
`manual_revocation_tests`. Keyboard edits use fixed diagnostics because a
Telegram decoding error can carry the entire edited message.

[ADR 0002](../adr/0002-go-v1-2-parity.md) records the reasons and limits.

| Behavior | Why it differs | Tests |
| --- | --- | --- |
| Preserve pending updates when switching to polling. Validate the webhook secret and bind before registration. | Avoid losing edits and registering an unusable endpoint. | `telegram_listener_tests` covers both modes, failed bind, request validation, pending updates, replay and malformed callback recovery. |
| Protect ambiguous public messages and acknowledge every callback with an ID. | A generic error edit can erase an existing Go recap. Unknown actions must end the spinner. | `callback_routing_tests`, `recap_manual_tests::dispatcher_malformed_wire_never_overwrites_recaps_or_unknown_messages`, `dispatcher_malformed_wire_on_a_configuration_menu_keeps_the_go_generic_edit`. |
| Recheck flag identity, mode, requester and original subscription at persistence and delivery. | Go can keep the snapshot taken before long generation, outliving a membership or settings change. | `manual_revocation_tests`, `same_chat_dispatch_tests`, `autorecap_runtime_tests` and `startup_seeding_cannot_recreate_options_after_bot_removal`. |

## Migration and scheduling safeguards

| Behavior | Reason | Evidence |
| --- | --- | --- |
| Stop before moving history when feature flags or delivery options collide. Retire the old ID for this process. | Go's independent writes can carry a private conversation into a public destination after a failed settings update. Delayed membership events can recreate the old row. | `chat_migration_tests`, `chat_migration_transaction_tests` and the stale-action tests in `recap_configure_tests`. |
| Create missing options at the first authorized scheduled read. | The Go menu uses temporary defaults but the worker can dereference nil in `internal/models/tgchats/feature_flags.go`. Keep the menu read-only for missing options and avoid losing the schedule. | `autorecap_runtime_tests::first_due_capsule_creates_default_options_and_reschedules_the_enabled_chat` and the revoked-group controls. |

The first welcome for an unrecognized supergroup is delayed by five seconds
to accommodate Telegram delivering a new membership before the corresponding
upgrade event. A migration or departure cancels it. The three
`chat_migration_tests::supergroup_member_*` cases check the observed order,
immediate departure and a normal standalone welcome. With Redis, the
welcome uses the English fallback and records the attempt in the access
journal. This avoids creating a settings conflict with a late upgrade.
Existing settings still take precedence. The policy check runs before
subscription changes or Redis migration markers. An incomplete transfer
of subscribers, variants or recap logs requests redelivery.

An unsuccessful write of the next slot or a retry arms the idle repair
pass. It preserves existing scores. If a subscription refresh fails after
generation, the public target still has its own authorization checks.
See `autorecap_runtime_tests` and its `lost_reply` cases.

When Telegram rejects a pin, Rust stores every delivered part as unpinned.
Go's `pkg/bots/tgbot/tgbot.go` logs the refusal inside `MayMakeRequest`
and returns the earlier parameter error, so it can record a successful
pin. See `autorecap_delivery_tests::pin_failure_persists_every_successful_part_as_false`.

## Additional compatibility checks

- PostgreSQL checks every schema on the effective search path, including
  shadowed names. An off-path archive alone does not prevent startup.
  Bootstrap still requires an empty database and explicit permission.
- A matching quote can precede a named forward. The quote stores bare text.
  Recheck its provenance and content under the history lock before attaching
  the original's attribution. Preserve encoded URLs if decoding would
  introduce a zero byte into a PostgreSQL text field.
- Stream accounting reads the three shared usage counters and ignores
  provider-specific breakdowns. Invalid shared counters still fail.
- Multipart language variants follow the original topic pages and must
  preserve the Telegram citations on each page. Omit an unalignable
  language and keep the remaining button cycle. If none align, send
  the original recap without language buttons.
- For a completed media description, reserve the last ten seconds of the
  original deadline for caption processing and publication. A slow emoji
  lookup can then leave a usable attachment description. The ticket and
  permission checks still apply.

## Edit privacy

| Behavior | Reason and Go evidence | Rust checks |
| --- | --- | --- |
| Exclude a message from later windows while its edit is unconfirmed. | Go has no pending state and can summarize the text from before a failed edit. | `message_middleware_tests::carried_edit`, `message_middleware_tests`. |
| Check stored originals and live quotes before enrichment and before insert. Suppress stale or ambiguous copies. | Go chat_histories.go permits replaying earlier content and history_edits.go can leave a previous quote when an older duplicate is a tombstone. | `history_edit_tests`, `message_middleware_tests` cover repeated messages, reply-only evidence, same-millisecond edits, migration collisions and transaction rollback. |
| Retry the raw provisional write without a model or link request if neither store can confirm a held copy. | Go proceeds on an inconclusive write error even if no copy is known to exist. | Both `edit_unconfirmed_*` tests and the positive held-copy controls in `message_middleware_tests`. |
| Treat a zero Redis PTTL as immediate expiration even for the sole replaced member. | Go private_forwarded.go restores only a strictly positive PTTL. A final millisecond could turn a temporary member into a permanent one. | `redis_zero_pttl_cannot_leave_a_permanent_private_copy` and the real Redis expiration comparison. |
| Preserve edit order across restarts and retain a pending receipt until the write succeeds. | An older nonempty update can otherwise reverse a correction or re-create a private member. Go ignores the additive metadata. See ADR 0002 for the bounded guarantee. | `redis_history_edits_tests`, `telegram_listener_tests` and `recap_forwarded_tests` cover expiry, restarts, SQL failure, retries and session cancellation. |
| Verify the Redis migration pair before committing settings and history together. Retry storage failures without announcing a move. | The independent writes in Go chatmigrate.go can separate a pending edit from its original row and let a delayed edit appear successful after a restart. | `message_middleware_tests::migration_marker_write_failure_*`, `telegram_listener_tests::webhook_retries_a_failed_history_migration_after_an_old_group_edit` and `chat_migration_tests`. |
| Supply missing optional MIME fields only in the SDK's decode copy. | The locked Telegram SDK can decode a valid voice message or attachment as empty. Go accepts an omitted field. | `telegram_listener_tests` checks all five paths, nested replies and raw JSON equality. |

## Model and presentation safeguards

AUDIT-58 keeps uncited list positions when both sides are lists. An
additional or missing bullet can otherwise let a checked translation
move a citation to an unrelated statement. Heading and wrapped-line
changes remain valid. The original Go marker-count check alone cannot
detect this. See the `validate_rejects_a_moved_marker_*` regressions.

| Behavior | Reason | Checks |
| --- | --- | --- |
| Separate link-title and single-message content from the last user instruction. | The two-message preprocessing prompts in Go openai.go could activate gateway tools from quoted chat text. | `openai_preprocessing_adapter_tests::chat_text_and_link_titles_cannot_enable_gateway_tools` and the generation trigger matrix. |
| Enforce bounded SSE parsing and reject malformed origins. | Preserve explicit fallback and avoid repeating a POST, unbounded allocation or sending a key to a repaired hostname. | `services::openai::stream::tests`, `config_tests`, `openai_rich_recap_tests` and the pinned host fixture. |
| Withhold samples and checker reasons in ordinary logs. | Go openai.go and recap_cleanup.go include output samples or model explanations without the verbose switch. Untrusted diagnostic text may contain private data. | `model_logging_tests`, `openai_rich_recap_tests` and the HTTP/SSE error redaction tests. |

The two leading-citation regressions in `rich_recap_composition_tests`
protect a source link that the Go packer can break across two messages.
A same-package probe using the original Go implementation showed the
failure in all 23 tested partial-fold budgets. See ADR 0002, "An intact
citation at a fold boundary".

## Deletion checks

The optional Telegram application ID must fit the positive signed 32-bit
wire field. A larger host integer disables verification instead of being
truncated. See `config_tests` and ADR 0002. A failed deletion check leaves
the already accepted window intact. A migration marker required to prove
edit ownership remains mandatory under the P4 edit safeguards. The
`message_verify` window tests and the pending carried-row tests exercise
the two decisions independently.

## Reuse of a recap covering a missing reply parent

In addition to the SQL edit comparison, observe actual reply references
inside a manual reuse window. This rejects old candidates while an
applicable edit receipt exists. Keep unrelated gaps and subsequent safe
logs eligible. See ADR 0002, `same_chat_dispatch_tests` and the pending,
same-second, later-second and unreferenced controls in
`recap_manual_tests`. Both query and result paths preserve the stored rows.

## Candidate time bounds

The pinned Go query does not exclude older live physical rows that share
a range after a migration, or newer logs created while a reader waits
for verification. Apply both safeguards before the 50-row cap. Reject
an equal-millisecond snapshot as ambiguous. Test with the carried-row
matrix in `recap_candidate_tests`, the paused verifier in
`same_chat_dispatch_tests` and the upper-bound cases in
`recap_generation_tests`. Keep the original Go columns and UUIDs.

For delayed edits of missing reply parents, the Rust-only receipt records
the local confirmation in milliseconds. Older receipts remain readable.
The stricter cutoff and legacy cases are covered by `recap_manual_tests`,
`redis_history_edits_tests` and `chat_migration_tests`. The additional
checks are local to Rust and do not change how the Go binary selects logs.

## Public translation and ephemeral delivery

| Behavior | Reason | Checks |
| --- | --- | --- |
| Protect links, escapes, grapheme clusters and visible content in aligned parts. | A partial link, detached escape or empty part can lose the selected target or the rest of a translated section. See ADR 0002 for shortening behavior. | `rich_recap::alignment`, `rich_recap::golden_language`, `recap_language_button_tests`, `rich_recap_composition_tests`. |
| Suppress arbitrary reference data in errors. | A checker can return an invented marker containing private text. Preserve the original ordered issues only in the verification input. | Translation marker diagnostics, validation fixtures and `model_logging_tests`. |
| Validate callback metadata before dispatch. Keep the chat guard through bounded private delivery. | A malformed ID must not trigger a public edit. A removed and recreated chat must not inherit stale callback data. | `callback_routing_tests` and `telegram_listener_tests`. |
| Reject redirected Telegram requests and unbounded private responses. | A second origin received callback content under normal HTTP redirect handling. An unresponsive sender also delayed acknowledgment and blocked removal. | `telegram_endpoint_tests`, `telegram_rich_message_tests` and the stalled private send and edit cases in `callback_routing_tests`. |

## Optional media understanding

| Behavior | Reason and pinned reference | Checks |
| --- | --- | --- |
| Reuse resolved links and unchanged summaries during background updates. Ignore foreign reply chat IDs. | Go's second composition in `media_enricher.go` can contact a preview or model again. A nested message must not read another group's cache. | `message_capture_tests`, `media_runtime_tests`, `media_race_tests`. |
| Use the configured Telegram endpoint for metadata and files, ignore redirects, accept current thumbnail fields and keep only redacted diagnostics. | The pinned Go SDK hard-codes the public download URL and uses legacy thumbnail names. A proxy must not disclose a token to another host. | `media::source::tests`, `media::part::tests`, `media::golden`. |
| Reject invalid and oversized images before model delivery, including the padded output. Charge failed Office extractions and cap expanded document output. | Unlike the raw retry in `media_enricher.go`, a rejected input cannot fall back to the unchecked bytes. Failed reads and repeated spreadsheet references still consume resources. | `media::render::tests`, `media::document::tests`, `media::describe::tests`, `media::golden`. |
| Bound additional reviewer renderings and check access after rate limiting. | Four turns of tool calls can retain arbitrarily many intermediate images without per-turn, total and byte limits. | `openai::media::tests` for repeated requests, cancellation, logging and the Go tool fixtures. |
| Enrich only identified physical versions. Bound replay tracking and cancel stale work before publishing. | Go updates all matching live IDs. The shared UUID schema allows identical IDs, edited copies, tombstones and carried rows. A visible quote alone is insufficient authority to fetch a file. | `media_race_tests`, `media_persistence_tests`, `media::queue::tests` and `media::decoder::tests`. |

## MTProto transport

| Behavior | Reason | Checks |
| --- | --- | --- |
| Use a separate versioned session, plus a Rust channel epoch and recoverable cleanup. | gotd and grammers use different session formats. After a partial wrong-account cleanup an old connection must not clear or replace the current cache. Shared hash fields stay unchanged. | `mtproto_storage_tests`, `message_verify::wire::classification_tests`. |
| Suppress raw grammers events at every level. Keep application-owned diagnostics instead. | SDK errors may format entire objects into a string before the subscriber sees them. Filtering only structured fields is insufficient. | `telemetry::tests`, secret-exclusion and identity tests in the wire module. |
| Use the published low-level sender per connection and bounded calls. | Avoid high-level update subscriptions. Recreate after transport failure and bound open attempts at 90 seconds. The initial wait settles on first failure before cleanup, so recaps can continue. | `message_verify::session::tests`, `window_tests`, `encrypted_loopback_enforces_all_wrappers_through_idle_ping_and_reconnect`. |

## Differential review safeguards

| Item | Difference and reason | Checks |
| --- | --- | --- |
| AUDIT-18 | Require an active private batch before adding or generating. Atomically refresh both Go lifetimes. Never inherit orphaned private messages on restart of a collection. Go performs separate writes and can leave an unbounded member. | `redis_history_edits_tests`, `recap_forwarded_tests`, `cutover_tests`. |
| AUDIT-19 | Preserve structured error fields for classification while suppressing arbitrary proxy text and earlier sent bodies in normal diagnostic formatting. | `telegram_rich_message_tests`, `recap_delivery_tests`, `recap_forwarded_tests`. |
| AUDIT-20 | Order upgrades across both chat IDs. Independent scheduling in the pinned dispatcher can lose an accepted capture or carry a departed subscriber into a new group. | `telegram_listener_tests::migration_order`. |
| AUDIT-21 | Notify media workers as intake closes so an accepted edit cannot wait for a blocked cache write through the entire ticket deadline. | `media_race_tests`, `telegram_listener_tests`. |
| AUDIT-23 | Bound localization of a language-switch error after the variant deadline, preserving one private alert. The Go context can start another untimed query. | `callback_routing_tests::deadline`. |
| AUDIT-24 | Use UTC when a fixed offset overflows the scheduling calendar. Valid offsets keep the exact Go slots. | `autorecap_queue_tests`, `config_tests`. |
| AUDIT-22 | Retry an unresolved first scheduling check after 60 seconds without authorizing generation or overwriting a newer member. | `autorecap_runtime_tests::recovery`, `recap_redis_state_tests`. |
| AUDIT-25 | Atomic due check and pop without a later ZREM. Go's second removal can lose an intervening schedule. | `autorecap_worker_tests`, `autorecap_queue_tests`, container delivery exercise. |
| AUDIT-14 | Revalidate current group membership before using unbound private start tokens or old private time selectors. A matching private recipient alone cannot establish that the user still belongs to the source group. | `manual_revocation_tests::old_private_selector`, `recap_subscription_tests::start_membership`, `recap_manual_tests`. |
| AUDIT-15 | Departure and both unsubscribe handlers withdraw all matching rows. Suppress a pending recipient even when deletion failed. Respect the migration cutoff for late original-group departures. | `autorecap_runtime_tests::revocation`, `recap_subscription_tests`, `telegram_listener_tests::cleanup`. |
| AUDIT-16 | Attempt all six bot-left cleanup steps as in Go. Retry incomplete cleanup and block reads across a rejoin or restart. Distinguish a new departure from a late duplicate before deleting current data. | `chat_member_tests`, `telegram_listener_tests::cleanup`, `recap_redis_state_tests::access`. |
| AUDIT-17 | Lock the destination before reading the original edit receipt. When that read or reservation fails, record the pending carried ID and cutoff independently. A same-numbered new message stays intact. | `message_middleware_tests::carried_edit`, `chat_migration_tests`. |
| AUDIT-26 | Protect a newer access decision against delayed writes. Preserve newly observed withdrawals while the previous Redis record is unavailable. Verify a write with an uncertain response before granting access. | `message_middleware_tests::access_recovery`, `recap_redis_state_tests::access`. |
| AUDIT-27 | Reject a subscription command or start that precedes the actor's last withdrawal. Go accepts any redelivered grant. | `telegram_listener_tests::cleanup`, `recap_redis_state_tests::access`. |
| AUDIT-28 | Revoke moved subscriptions by UUID. Keep an independent subscription in the new group even if both share a timestamp. | `autorecap_runtime_tests::revocation`, `db::subscribers::tests`. |
| AUDIT-29 | Order private starts, cancels, captures and edits by date and update ID. Go resets the batch on every start and accepts late messages. | `telegram_listener_tests::forwarded_order`. |
| AUDIT-30 | Repair a held private copy locally after its session closes, without a preview or model request. | `recap_forwarded_tests::inactive_edits`. |
| AUDIT-31 | Revoke a running private recap before the cancel or restart reaches Redis. | `recap_forwarded_tests::session_recovery`. |
| AUDIT-32 | Withhold carried text when the reverse migration lookup fails, without affecting a new message with the same number. | `message_middleware_tests::carried_edit`. |
| AUDIT-33 | Order unresolved edits by version and recover from a lost final receipt reply. | `message_middleware_tests::receipt_recovery`. |
| AUDIT-34 | Keep an unfinished departure cleanup across a newer ban and an unreadable record. | `telegram_listener_tests::cleanup`, `chat_member_tests::recovery`. |
| AUDIT-35 | Cancel a deferred destination welcome before a migration waits for a retry. | `chat_migration_tests`. |
| AUDIT-36 | Do not replace a newer rate or deadline with a value cached at startup. Go seeds before its listener starts. | `autorecap_runtime_tests`. |
| AUDIT-37 | Schedule another eligibility check when the access record cannot be read. | `autorecap_runtime_tests::recovery`. |
| AUDIT-38 | Check a basic group's transfer before completing its join event. | `chat_member_tests::recovery`. |
| AUDIT-39 | Bound error localization for every invalid language button. | `callback_routing_tests::deadline`. |
| AUDIT-40 | Clear an upgrade attempt when the bot has already been removed, including after a failed first attempt. Contradictory settings stay blocked. | `chat_migration_tests`. |
| AUDIT-41 | Do not carry the subscription of a member who left the new group before the upgrade notice arrived. Go has no such order check. | `telegram_listener_tests::migration_order`. |
| AUDIT-42 | Use the source transfer record to find the destination of a withdrawal when the reverse marker is unavailable. | `autorecap_runtime_tests::revocation`. |
| AUDIT-43 | Keep an active private capture when dormant chats are dropped from memory. Go has no equivalent limit. | `bot::access::tests`. |
| AUDIT-44 | Release a corrected message after an upgrade if only its final receipt reply was lost. | `message_middleware_tests::receipt_recovery`. |
| AUDIT-45 | Treat the expiry of a completed access record as normal, not as a conflict. | `telegram_listener_tests::cleanup`, `telegram_listener_tests::forwarded_order`. |
| AUDIT-46 | Resume a missing schedule when a banned bot is invited again. Go keeps the schedule throughout the ban. | `autorecap_runtime_tests::recovery`. |
| AUDIT-48 | Do not apply a withdrawal completed in the old group again after its actor renewed the subscription and the group was upgraded. | `telegram_listener_tests::migration_order`. |
| AUDIT-49 | Try a Telegram connection that never opened up to two more times within the same 17-second limit. A request that was sent is never repeated. Go waits up to 30 seconds for one connection. Teloxide gives up after five. | `config::tests`, live automatic recap. |
| AUDIT-50 | Schedule the upgraded group. The queued slot names the retired ID. Go resumes only after a restart or a settings change. | `chat_migration_tests`, live upgrade. |
| AUDIT-51 | Allow Redis five seconds to connect and ten to reply, as rueidis does. The driver defaults are one second and half a second. | `recap_redis_state_tests` through a delaying proxy. |
| AUDIT-52 | Repeat a plain read once after its connection dropped, as rueidis does for read-only commands. Never repeat a command that changes data. | `recap_redis_state_tests` through a dropping proxy. |
| AUDIT-53 | Postpone a message of an enabled group while its edit or access record cannot be read. Its command and later corrections wait for the redelivery. A removal does not wait. Go stores the message without Redis. | `telegram_listener_tests::redis_outage`. |
| AUDIT-54 | After a failed queue poll, give enabled chats without a slot their next one. A due slot can be removed while its reply is lost. Go loses it as well. The same check runs once after startup, because an unreadable access record skips a chat that Go would seed from PostgreSQL. | `autorecap_runtime_tests::lost_reply`. |
| AUDIT-55 | Confirm with Telegram that a subscriber is still in the group before each private automatic recap. End the subscription of a former member. Go sends without checking, although Telegram may not report every departure. | `autorecap_runtime_tests::membership`, live automatic recap. |
| AUDIT-59 | Go acknowledges delivery immediately. Rust retries interrupted withdrawals. Keep separate, bounded records of completed capture and attempted replies so a retry can finish the withdrawal without flooding the chat. | `telegram_listener_tests::cleanup::webhook_unsubscribe_retry_*`, listener expiry and capacity tests. |
| AUDIT-60 | A completed request or a retry that preserves a newer subscription must not announce a new withdrawal or remove its controls. A new, valid full request still gets the usual confirmation when there is nothing to revoke. | `telegram_listener_tests::cleanup::full_unsubscribe_finishes_an_older_*`, `webhook_scoped_button_retry_preserves_renewal_silently`. |
| AUDIT-62 | Preserve the original button's physical grant scope across an upgrade. A newly transferred subscription is not evidence of consent to revoke that subscription. | `telegram_listener_tests::cleanup::webhook_pre_upgrade_button_*`. |
| AUDIT-63 | Keep unreadable storage retryable, but return an alert for readable legacy holds with no recoverable grant scope. This preserves existing data without blocking later polling updates. | `telegram_listener_tests::cleanup::full_unsubscribe_finishes_an_older_button_without_endangering_a_new_grant`, `legacy_button_needs_completion_in_the_migrated_group_to_clear_its_intent`. |
| AUDIT-64 | Serialize group subscription commands with private actions of the same sender. A private tap must wait for a subscription still sending its confirmation before SQL insert. | `bot::router::live_isolation_tests`, `telegram_listener_tests::cleanup::polling_private_unsubscribe_waits_for_an_inflight_group_grant`. |
| AUDIT-65 | During an initial lookup failure, a uniquely matching forward marker can identify candidate grants. Only verified transfer evidence can authorize the destination operation. | `telegram_listener_tests::cleanup::webhook_legacy_button_*`, `webhook_pre_upgrade_button_*`. |
| AUDIT-66 | Go may leave only a forward migration marker. Avoid telling the member that a still-active subscription was removed. Recheck selected grants inside the SQL transaction so a partial deletion cannot commit. | `webhook_unmapped_button_checks_only_its_actors_frozen_ids_across_databases`, `webhook_pre_upgrade_button_requires_both_original_and_transferred_ids_go_only`, `db::subscribers::tests::batched_revoke_*`. |
| AUDIT-47 | Keep a cancel or start observed while the access record was unreadable. An older record cannot reopen its batch after recovery. | `telegram_listener_tests::forwarded_order`. |
