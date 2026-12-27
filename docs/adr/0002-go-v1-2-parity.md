# 0002 — Telegram parity with Go v1.2.0

Accepted for implementation. This decision supersedes [ADR 0001](0001-go-parity-adjudication.md)
for work against Go `91184ab4773e1590b38fc306e952f373da90c6eb`.
The [progress record](../parity/go-v1.2-progress.md) tracks actual delivery
and verification. Acceptance of this ADR does not certify a cutover.

## Scope and evidence

Preserve Telegram behavior, data and privacy across a switch to Rust and a
switch back to Go. Compare the pinned Go source and tests first, then the
relevant API documentation, the migration plan and its ledger, this ADR and
the [deviation register](../parity/go-parity-deviations.md), then older Rust
documents. Check the pinned tree even if the local Go checkout has advanced.
Record contrary evidence before reversing a decision.

Slack and Discord are out of scope. With `SMR=off`, keep the existing
`smr/summarization/feedback/react` callback for old buttons. Omit web
summarization and its promotion in welcome messages and help. For ADD-08,
extend the separation of chat data and tool instructions to individual
messages and link titles. For LANG-07 and LANG-08, the owner chose to
remove the duplicate `/language` command and keep group language selection
in `/configure_recap`. The register gives the acceptance criteria for these
exceptions.

## Decisions

| ID | Contract and rationale |
| --- | --- |
| D1 | Extend the existing Rust port incrementally. Its earlier Telegram coverage is reusable. Leave Go and unrelated platforms untouched. |
| D2 | Compare requests, state and results against the final Go source and tests at the pin. Follow the approved exceptions in the deviation register, including the removal of the standalone language panel. |
| D3 | Use Go's PostgreSQL schema directly. `ent/schema/chathistories.go` declares a UUID primary key. Remove the Rust-only `kind`, `from_id`, `from_full_name`, `from_username` and `media_url` fields from the bootstrap schema. No data converter is required. |
| D4 | Reject the old Rust integer `chat_histories.id` with a stable startup error before DDL. That format was never deployed. Do not rewrite an existing database. |
| D5 | Preserve Go writes. Any additions must be nullable or have defaults. Never rename or remove existing Go columns or add uniqueness constraints. Verify all shared tables, types, constraints and schema resolution before DDL. Reject split schemas and require explicit permission to initialize an empty database. |
| D6 | Require PostgreSQL in production. SQLite requires explicit local or test configuration. If configured PostgreSQL is unreachable, exit. Do not create a database on a connection error or redirect writes to an empty file. |
| D7 | Own webhook and polling listeners. Keep raw update JSON before typed decoding so unknown fields survive. Use native custom emoji IDs. Bind before registration, include edited messages and leave the webhook registered at shutdown to protect a replacement listener. |
| D8 | Move long generation out of the per-chat update queue. Manage tasks as an awaitable set so edits and callbacks can proceed. Recheck delivery authorization and stored state before sending or writing. Stop intake and job producers, drain work or cancel it at the deadline, then close the database. |
| D9 | Read model SSE with `reqwest`. Keep `async-openai` request types where useful. Disable automatic retries and redirects on the model client to prevent repeated billable POSTs. Apply deadlines per call without a client-wide total timeout. |
| D10 | Store and transmit only `en`, `zh-TW` and `zh-CN` in PostgreSQL, Redis and callbacks. Accept legacy configuration aliases `zh-Hans` and `zh-Hant` only when reading `INSIGHTS_LANG`. Normalize Telegram sender language hints separately per Go's `pkg/i18n/languages.go`. |
| D10a | Use the language row in both `/configure_recap` layouts. Opening settings requires bot and caller administrator permissions under the existing anonymous-admin rules. Accept group language changes only from `panel=configure` and retain callback permission, chat and ownership checks. Retired or unknown language panels get an invalid-action alert without edits or writes. A reader's private translation switch does not change group settings. |
| D11 | Use low-level `grammers-mtsender` and `grammers-tl-types`. Wrap every API request, including `initConnection` and login, in `InvokeWithoutUpdates` to avoid competing with Bot API updates. Protocol ping and acknowledgment traffic is exempt. Exclude high-level login and `SenderPool`. Keep Rust session state separate from Go. |
| D12 | Restrict ADR 0001 and its original exceptions to Go `02aee8c`. The review below and the current register replace their authority. Old tests asserting no callback answer or integer keys must follow D3–D4 and the new callback contract. |

## Review of ADR 0001

Paths in this table refer to the pinned Go tree unless marked Rust.
The recap handler directory is `internal/bots/telegram/handlers/recap/`.

| Old item | Ruling for v1.2.0 |
| --- | --- |
| 1. Error edits | Replace. `pkg/bots/tgbot/handler.go` honors markup and parse mode and suppresses unchanged edits. In `callback_query.go`, preserve the HTML menu and buttons on application errors. Unreadable configuration actions trigger only an alert. Answer each callback once, including before long generation. Invalid language buttons must never overwrite the public recap. |
| 2. Queue errors | Retain propagation on enable and rate changes. Show the corresponding localized menu failure under item 1. Keep log-and-continue behavior for seeding and worker rescheduling. See `callback_query.go`, `internal/models/tgchats/feature_flags.go` and `internal/services/autorecap/autorecap.go`. |
| 3. Command menu | Retire the exception. `internal/bots/telegram/telegram.go` starts `SyncCommandMenu` asynchronously. Follow `pkg/bots/tgbot/command_menu.go` for the default English and `zh` Traditional Chinese menus, visibility, ordering and plain descriptions. Failure is nonfatal. |
| 4. Legacy publishing client | Keep it removed. The manual path uses `internal/services/recapdelivery` for Rich Message delivery and fallback. |
| 5. Unused command limiter | Keep it removed. Follow the per-chat manual limit and the separate automatic delivery limiter. Adding another gate would change accepted commands. |
| 6. Startup | Revise the ordering claim. `internal/services/health/health.go` binds port 7069 and pauses one second. `cmd/insights-bot/main.go` invokes auto recap before Telegram. Do not infer worker readiness from the old dispatcher-first description. |
| 7. Readiness | Keep the composite HTTP 200/503 response for the three in-scope components. Exclude checks for services absent from this port. See `internal/services/health/health.go`. |
| 8. Shutdown | Replace the database-before-poller order with D8. Keep signal handling and bounded HTTP shutdown. An active worker must retain database access until it stops. |
| 9. Redis cache | Retain the explicit limitation for the current Rust connection manager. Go wires the switch in `internal/datastore/rueidis.go`. See the register for the extent of test coverage. |
| 10. Awaitable tests | Keep deterministic completion handles. Rust's `tests/autorecap_runtime_tests.rs` exercises preparation and dispatch. This seam gives no exemption from testing immediate startup scheduling or draining tasks. |
| 11. Defensive checks | Retain early Bot API URL and Redis port validation and the HTTP status fallback for missing Telegram error codes. The register evaluates each separately. |
| 12. Publication | Keep work local. No push, PR, tag, release or production switch is authorized by this migration. |

## Acceptance

Exercise both Rust-initialized and Go-initialized PostgreSQL, explicit SQLite
and disposable Redis. In an isolated rehearsal, alternate Go → Rust → Go →
Rust with synthetic writes and edits. Compare schema, row identity, times,
duplicates, tombstones, relationships, translations, remaining Redis TTLs
and due schedules after each handoff. Never run both processes against the
same token or Redis concurrently. A production switch remains an owner action.

## Update safety at the handoff

- Go drops pending updates when switching to polling in `pkg/bots/tgbot/tgbot.go`. Preserve edits and departures with `drop_pending_updates=false`. Remove a registered webhook only on entry to polling. Stop leaves it intact. A fresh secret header supplements the webhook path. Preserve raw fields alongside typed updates. Treat missing message IDs and dates as inaccessible.
- Acknowledge a webhook or advance the polling offset after routing an action or registering its generation job. Advance only through a contiguous completed prefix. Stop intake, finish accepted routes and drain tracked work before closing SQL. A route may still be waiting for a long message summary. Duplicate message rows remain valid. As in Go, an update whose handler panicked is acknowledged and lost.
- Go's generic malformed-wire edit can destroy a recap. Only edit a positively identified configuration keyboard. A direct language button, a recap or an ambiguous message gets an alert. Acknowledge every nonempty callback ID once, including old votes and no-op routes.
- Capture the original feature UUID and revalidate it under the cleanup lock before persisting. Check destination mode and original subscription identity after rate limiting. Departures revoke pending grants for that requester. Rejoining cannot revive the previous grant. Manual private recaps do not require an automatic subscription. Only observed events can revoke a grant. An HTTP request already in flight cannot be recalled.

### Webhook retries

The listener coalesces requests by update ID. The queued route owns the
receipt so a disconnected HTTP client cannot abandon the work. A dropped
receipt tells every waiter to retry. Successful IDs expire after 24 hours
or eviction from the 16,384-entry completion queue. Active routes do not
compete for this space. Process restart, eviction, and side effects before
a failed receipt still require reconciliation. The polling offset and its
in-memory set of completed successors are independent of this cache.

An unsubscribe can succeed in some steps before a later SQL operation fails.
Remember completed capture decisions and attempted public failure notices
separately by update ID. Remember callback answer attempts by query ID
digest. Each set belongs to the bot instance and has the same 24-hour and
16,384-entry bounds as the webhook completion queue. Polling and webhooks
use these records only to skip duplicate effects. Authorization, the
durable withdrawal intent and SQL recovery still run on retry. Restart or
eviction can permit another attempt. An ambiguous Telegram failure can
leave the user without a notice.

A later full withdrawal can complete an older request. Replaying that
request after a new subscription must leave the new subscription and its
controls intact. Check the active group's result before announcing
success. On a scoped retry, confirm that the old grants are gone under
the group lock. Keep retrying an incomplete or unreadable result. If a
new grant remains, finish the old intent without announcing that the
member has unsubscribed. Still acknowledge the callback.

## Late membership updates and the first scheduled recap

A controlled Telegram upgrade produced a new-group settings row before a
basic-group row for the same synthetic title. The timestamps alone do not
establish request order. Replaying a late membership event reproduced the
stale row locally.

Acquire both chat locks in numeric order during migration. Move the flag,
delivery settings and history together in one SQL transaction. A unique key conflict
must leave both original UUIDs and policies intact and must not copy private
history into a group with a different audience. Block pending work on both
IDs and withhold the success notice. A routine administrator event cannot
resolve a conflict. After the transaction commits, attempt all three transfers
for subscribers, language variants and logs. Any failure requires redelivery.
Only remaining source rows move on retry. Postpone eligible incoming messages
while a retryable transfer is pending. An addressed unsubscribe may finish a
withdrawal that the upgrade itself awaits. Forwarded commands and commands
for a different bot retain the capture gate. Suppress late joins on
the retired ID. No existing destination record is automatically discarded.

The in-process retirement and conflict markers are not durable. An unresolved
pair must be investigated before restarting or switching binaries. Check the
original and destination flag, options, subscriber and history rows in a
backup before deciding which group owns the data. Retrying a successful
migration within the same process is a no-op.

An enable action schedules four recaps a day without creating options, as
Go does. Go's worker can dereference absent options. On its first authorized
read, the Rust worker creates defaults under the chat access guard. It does
not create an options row for a removed or disabled group.

### Destination member event before migration

A second controlled upgrade reproduced the opposite order. The destination
received a member event first and wrote a new English flag. The original
Traditional Chinese row survived, but the subsequent migration could not
use its destination ID. Never guess an identity from a title or merge records
just because one looks like a default.

For a previously unseen supergroup, register a cancellable first-join job
and return to routing immediately. Allow five seconds for a corresponding
migration or departure to cancel the welcome. Check access and persisted
membership again under the group lock before initialization. A basic-group
join is immediate. For a new supergroup with a Redis store, remember the
welcome in the access journal and use the existing English fallback. This
leaves the SQL settings slot free for an upgrade arriving after five seconds.
The welcome flag follows the journal lifetime. A completed departure resets
it. An actual settings conflict still requires reconciliation.

## Edit visibility and recovery

Go 91184ab treats an empty history body as a permanent tombstone. Reading
the window and assigning its millisecond timestamp share the same process
lock as inserts, edits, quote updates, migration and tombstones. The lock
ends before any preview, model call or Redis request. A group log keeps
the read timestamp even if the model finishes much later. An omitted ID
inside the range suppresses the reusable range. An existing detailed log
written before an edit remains dated at its original read.

A recap that has read its window finishes and is sent, even if a covered
message is edited meanwhile. This is Go's behavior and the owner's decision
of 2026-12-26. The port first cancelled such a recap without a reply, and an
automatic recap was lost until its next slot. The saved log keeps the read
time, so the SQL edit check prevents its reuse. Permission changes still
stop a running recap. Background media work names one message and is still
revoked by an edit of it.

Check retained originals and reply copies before external processing and
again before inserting. Refuse to restore a cleared or ambiguous quote.
Preserve legitimate unedited physical duplicates. When neither store
confirms that it holds a copy, retry a failed provisional write without
submitting the message to a preview service or model. Keep the two stores'
outcomes independent. A late basic-group edit after a successful transfer
clears only carried originals and ambiguous quotes in the destination.
A separate new message with that number remains intact.

The Go private sorted set stays wire compatible. Replace members using
caller-supplied JSON, their first score and the original expiry. At zero
remaining milliseconds expire immediately. Closed and reopened sessions
cannot inherit in-flight appends, even when cancellation arrived through a
different group.

### Redelivery

Telegram retains incoming updates for at most 24 hours and supplies a
sequential update ID, with a possible reset after at least a week of
inactivity ([Bot API](https://core.telegram.org/bots/api#getting-updates)).
Use the edit date first and the update ID as the same-second tie breaker.
An additive Redis receipt under `rs/edit/v1/{chat_id}/{message_id}`
contains the edit date, update ID, pending flag and removal flag. Completed
receipts can also include the local confirmation time in `applied_at_ms`.
It never contains message text or an actor name. Applied receipts expire
after 48 hours, allowing a second day for local queueing. The SQL tombstone
itself remains permanent. This is not a replay guarantee for arbitrary
archived updates outside Telegram's delivery window.

Reserve the receipt before modifying held data. A matching pending
redelivery can finish a failed write. Successful and older duplicates do
not supersede a newer edit. An unconfirmed write must not advance the
polling offset or acknowledge the webhook. Pending receipts do not expire
automatically. Check unresolved writes before switching to Go, which does
not understand Rust-only receipts. Do not switch while unconfirmed data,
unprocessed edits or pending receipts could expose an old body. Loss of
Redis state, multiple active consumers and already issued requests are
outside this single-consumer guarantee.

An edit that precedes its original delivery in an enabled group or an
active private session reserves the same receipt without creating an SQL
row or a batch member. Check that receipt before previewing the late
original. While polling is retrying a failed item, retain the IDs of
successfully processed successors until the offset catches up. This avoids
repeating an already successful callback on each retry in the same process.

Record a reverse lookup under `rs/moved/v1/{from_chat_id}` alongside
Go's unmodified migration marker in one Redis transaction. Both expire
after 30 days. Validate the forward marker and its source again before
redirecting an old-group edit. A dangling or contradictory lookup never
authorizes a write. Carried rows consult the original chat's edit receipts.
An unresolved old edit can be retried after restarting Rust and cannot
release a separate failure affecting the new group's same-numbered row.
A pre-existing Go-only migration marker has no reverse lookup.

A reply can be the only retained copy of a forwarded message. Compare its
bare text using the attribution on the incoming original. Under the insert
lock, recheck both the source of the retained copy and its exact body.
An original, ambiguous copy or tombstone cannot gain a new attribution.
Apply the same comparison to a second nested reply. If the parent arrives
while a reply is being prepared, check the parent's attribution and bare
body again before insertion. Reconstruct short inline text links locally
with their UTF-16 ranges and destinations. A matching label alone cannot
establish that an edited link still has the same target. Never fetch a
preview or call a model to revalidate a retained body.

For an incoming Telegram `text_link`, preserve the spelling supplied on
the wire when the typed message, text or caption, entity position, UTF-16
range and parsed URL agree. A normalized trailing slash can move an input
from 299 to 300 characters and cause an extra summary request. Use the
wire value only in the rendered history. Keep typed data for identity,
authorization and any external preview. Reject raw overrides containing
credentials, control characters, whitespace or backslashes. Without
matching wire data the typed adapter retains its normalized URL. A stored
quote from an earlier Rust build may match the full typed rendering.

### An incomplete transfer

Go logs a failed migration marker write and transfers history anyway.
After a restart this can leave prior text visible in the new group even
when the old group's edit is pending or still in transit. In production,
check for conflicting policy rows, write the marker pair and verify its
source and cutoff before transferring data. After an uncertain write,
successful verification is sufficient. Without verification, retain the
source and request redelivery. The repository-only entry point without a
Redis store still moves synthetic data directly.

A SQL failure after writing both Redis keys is also retryable. A reverse
mapping alone cannot override SQL rows that remain at the source. After
rollback, an edit may still correct the source before a migration retry.
The policy and history transaction never spans a Redis or Telegram request.
Neither failure sends a success notification. An actual policy conflict
requires reconciliation instead of an unbounded Telegram retry loop.

## Model transport and private content

Use the locked reqwest 0.12.24 client for a single SSE POST. Explicitly
disable redirects and automatic retries. The reusable client has no
overall timeout. A normal model attempt currently has a ten-minute
operation deadline. Shorter enclosing deadlines still apply. Require a
finish reason on each contiguous choice even at a clean EOF. Refuse a
missing choice, an out-of-range index, or a response beyond the resource
limits. As in Go, any nonempty finish reason completes an answer and only
`length` marks a truncated one. An unknown role, an empty tool type, a
timestamp beyond 32 bits and null usage counters are accepted as well. The parser accepts
10,000 consecutive non-data lines, 256 choice or tool slots per vector,
8 MiB per SSE line and 64 MiB across the received stream. A completed
event ends consumption at the DONE marker. Transport retries are separate
from explicit model fallback and the five-attempt detailed slice policy.

For the model endpoint, keep the scheme and authority only, including
an explicit default port. Use HTTP for a bare host as in Go. Reject
malformed HTTP(S) scheme separators and empty or credential-bearing
authorities before URL normalization. This avoids treating the scheme
itself as an unintended host. No model credential is part of a URL.
Only use the configured key in the authorization header.

The gateway uses the final user message to enable tools. Send chat-derived
input in its own earlier user message, including link-title and single-message
preprocessing. Only the application's final instruction may opt into web
checks. Preserve the current-year context even when web checks are off.
Checkers can propose inclusive line ranges to delete. They cannot supply
replacement detailed text. After cleanup, reject blank, truncated, fenced
or code-like detailed output. Never use a second generation to fix a
nonempty invalid overview. Let the configured checker attempt repair.

Complete model request and response bodies for selected operations require
explicit verbose logging. This includes detailed generation, line cleanup
and overview repair. Merges and translation apply the same rule when
enabled. Never log authorization headers. Suppress rejected model samples
and checker explanations by default despite Go's unconditional warnings.
Upstream errors keep at most 4,096 UTF-8 bytes for an explicit private
lookup. Normal display, debug, trace and log paths expose only local error
categories and HTTP status. Keep verbose logging off for live users.

The renderer splits Rich Markdown on UTF-8 byte boundaries and uses a
30,000-byte cap. Plain messages retain the 4,096 UTF-16-unit limit. Keep
unresolved virtual references separate from delivered URLs for translation.
Old votes remain operable. New public recaps have no reaction keyboard.
A subscriber copy has one localized unsubscribe button.

### An intact citation at a fold boundary

When the detailed fold starts with a link but only a few bytes remain in
the current message, the two-cut-length scan in Go rich_recap.go cannot
see the end of the link. A probe of the original Go packer split the
clickable target in all 23 cases with 4–26 bytes remaining. The same
cases failed on the first Rust port. If a protected link fits a full fold,
place it intact in the next message and retain any useful prefix. Avoid
stranding a list marker or heading by itself. Continue splitting when
a single span exceeds the entire budget. All other packing limits remain
unchanged.

## Deletion checks and the original snapshot

An optional Telegram check may exclude rows from the current recap. Keep
the stored histories intact. The accepted input already excludes tombstones
and any content withheld by the edit journal. A failed optional check cannot
restore those rows or supersede the mandatory migration and receipt checks.
Apply the result by row index so that a migrated row and a newer message with
the same number can have different outcomes. Keep the original snapshot time.
Never apply a late or partial result.

Use one absolute deadline per check, including connection readiness, marker
lookup, cache and RPC work. Stop a manual check after 15 seconds and an
automatic check after 30. Check the clock again before retrying an RPC
and before accepting its answer. For a basic group, only use the bot's
answer for the requested chat. For a supergroup, resolve a cached hash at
most once after rejection or a completely empty result. A channel marked
as minimal or forbidden cannot establish access, even if another entry
for the same ID follows it.

Reject application IDs outside the positive signed 32-bit range. The wire
field is an int, and narrowing a larger host integer would give Telegram
a different ID. An unusable application credential disables verification
without preventing ordinary Bot API operation.

## Reusing manual recaps

Use Go's eligibility query, including the edit anti-join and its inclusive
millisecond comparison. Apply the 50-candidate cap before filtering IDs
omitted from this window. An ineligible recap must never enter the prompt.
Sort eligible records by last message ID and snapshot time, both descending.
Both endpoints refer to the leftmost matching physical row. Count the
overlap in rows. Keep gaps in their original order and give newly summarized
rows fresh virtual reference numbers in the same space as old citations.

A manual request always rechecks complete coverage through a merge. Check
the input budget before summarizing gaps and after inserting the new part.
Only a successful merge writes a new group log, with the original snapshot
time and a positive reuse count. A positive count excludes that log from
all later candidate lists. If reuse fails, regenerate from the same verified
window and account for the fresh result separately. Recheck access before
subsequent model calls, persistence and delivery.

### Missing originals with a stored reply

A reply does not put the quoted text into either model prompt. Its own
edit timestamp must stay unchanged when only its copy of a parent changes.
Consequently a missing parent cannot invalidate an older candidate via the
SQL edit check alone. In a synthetic case an older recap carried the prior
text, the original row was absent, and an edit during the merge led to a
stale Telegram send. This demonstrates a guard failure with a seeded
record. It does not establish that normal generation created that record.

For manual reuse, also observe actual reply targets missing inside the
window's bounds. Unrelated gaps are ignored. Consult the existing
edit receipts in the same batch as the originals, including the previous
group when a verified migration exists. Pending, removed or undated edits
block overlapping candidates while the receipt exists. Record the local
application time only after the retained copies have been repaired. A
candidate must lie after both the Telegram edit second and the millisecond
of local confirmation. A legacy receipt missing the latter blocks only the
affected quote range. Preserve the original logs, the reply's timestamp
and the range of a fresh complete snapshot.

Completed Rust receipts expire after 48 hours. The longest manual window
is 24 hours. Pending receipts have no expiry. A missing key and a failed
lookup are different. Loss of the Redis data, an invalid future timestamp
or a hand-edited historical log can defeat these additional checks. Go
does not inspect the Rust edit journal. The new optional timestamp must
not be sent to an older experimental Rust reader that rejects unknown
fields. The supported switch back is to Go.

### Containment in the verified time window

Check the time window in SQL before selecting the first 50 records. The
original Go query can pick a wider recap with old live rows sharing a
numeric ID after a supergroup upgrade. It can also use a log produced
from new messages while an earlier manual verification is pending.
Both cases sent or selected synthetic content outside the intended
window before the fix.

Reject a candidate covering any nonempty row older than the earliest
verified message. Older tombstones still use the normal inclusive edit
check. Require the candidate's snapshot to be strictly earlier than the
current read. Disable reuse when there is no positive snapshot. The
ordering assumes the active writer stamps the read on the same clock
as the historical updates. A later commit of an earlier read can still
be valid because its contents came from that earlier snapshot and the
edit and omission checks still apply. Do not run two active writers.

## Multilingual public recaps

Translate the cleaned overview and the detailed parts with unexpanded
reference markers. Use two concurrent futures. Both remain children of
the original generation. Share a four-request-per-second limiter across
translation and checking only. The limiter and the public-access check
precede each HTTP deadline. Generate with the strict JSON schema and
verify with the independent check model. The checker receives the source,
normalized draft and ordered issue list. Never expose an unchecked draft.
Retain failed traces in canonical language order. Keep valid bounded
numeric markers in error diagnostics and omit arbitrary marker bodies.

Only the public group version is prepared in multiple languages. Keep
manual private, forwarded and subscriber copies in one language. Before
each translation request and the storage transaction, check that the
original group lease still permits public delivery. Do not fall back to
a public message on loss of access. Check each subscriber's original
subscription independently. Preserve the public-first order.

### Part alignment and storage

Reserve space for the button using a 64-byte callback placeholder when
allocating independent part tokens. The allowed ASCII alphabet needs no
additional HTML escaping. The default language fixes the number of parts.
When necessary, shorten a translation with an ellipsis or split it into
distinct parts. Keep the full default-language fallback if alignment or
storage fails. Commit all variant sets before posting the first button.
Compatibility is measured after gzip decompression and JSON decoding.

When a multi-part recap contains several complete detail blocks, keep each
translated block on its original page. Compare the page's heading and list
structure and its Telegram citations before storage. Compare markers per
item even if a translation adds an uncited heading or wraps a list item.
When both sides use bullets, keep the uncited positions even if the two
lists have different lengths. Discarding those positions can shift a
source link to a different claim. Preserve the pinned prose-to-list case.
For one long consecutive list, try common whole-item cuts across all
languages while preserving the default page count. Require each assigned
list page to fit without truncation.
Exclude a mismatched translation from the button cycle. If none remain,
send the default language without buttons.

The pinned Go packer can break a clickable link at a tight boundary,
strand an escape, or publish a part with no visible content. Isolated
probes reproduced these cases. Protect links and inline spans while
searching for cuts. Keep extended grapheme clusters intact where a unit
fits the available budget. Translated text that cannot fit a single
protected span may be shortened before that span. Never create a duplicate
part to fill a missing slot. The rich and plain splitters borrow their
remaining input and inspect bounded prefixes. This avoids repeatedly
copying a large unsplit suffix.

### Private language switching

Resolve the direct callback before the ordinary Redis actions. Permit a
group member to use a matching stored token without requiring an admin
lookup. A missing target or mismatched chat cannot be served. A malformed
ephemeral ID cannot be downgraded to an ordinary request. Acquire the
chat guard and look up the variant within five seconds. Keep the same
guard during the single private Telegram operation, limited to eight
seconds including the response. After releasing the guard, attempt one
callback answer. Never substitute a public edit, plaintext send or retry
for an ambiguous result. The initial replacement uses only the callback
ID. Later taps use the ephemeral message ID and Telegram's nonzero
receiver, falling back to the clicking member when the receiver is absent.

The SDK and raw Telegram clients do not follow redirects or repeat a
request that was sent. A connection that never opened carried nothing, so
it is tried up to two more times within the same limit. A two-origin test demonstrated that an HTTP
redirect could relay a private POST to another endpoint. Accept at most
4 MiB for one raw message result or acknowledgment and reject an HTTP
failure even if its envelope claims success. Polling keeps its separate
75-second request limit. The existing Go schema associates a translation
with a group and token. It cannot retroactively revoke one already
delivered recap when a source message is changed later.

## Optional media descriptions

Read the Go-compatible media keys only within the current chat. A nested
message for a different chat is not a valid local quote. Matching a
previously stored body is mandatory before accepting a replay or a
retained quote. Include cached labels in that comparison, but never fetch
an old link again. New inline labels participate in the ordinary 300
character threshold. Reuse already fetched link previews and the first
caption summary unless new inline labels change the input. An attachment
marker alone does not trigger another summary.

Use Telegram's configured endpoint for both file metadata and downloads.
Keep its path prefix and reject redirects and invalid relative file paths.
Limit metadata to 4 MiB. Bound downloads by actual bytes and allow at most
60 seconds for a file including its metadata. File errors keep the operation,
HTTP status or transport category without the token-bearing URL or
untrusted response text. Modern thumbnails work for every media subtype.

Enforce the 16,777,216 pixel limit both before decoding and after scaling
and padding. A malformed or over-budget image cannot be sent as an
unchecked original. A large valid opaque photograph can be sent unchanged.
For a native GIF, inspect the first image rectangle as Go does. Check the
logical screen, frame bounds, palette indices and end of the first frame's
image data. Use the local palette when present. Preserve Go's transparent
padding through a declared transparency index beyond a short palette.
An offset alone must never convert an animation to a still. The direct
`gif` dependency uses the version already locked for `image`. Its indexed
decoder preserves the rectangle and lets us reject unknown color indices.
This is a first-frame decision. Later frames are not decoded by the bot.
A failed video sticker thumbnail leaves a valid video description alone.
Limit review to four turns, four rendering attempts per turn, eight in
total and 32 MiB of additional images per review. This bounds repeated
transmission of old renderings in the next request. Charge failed archive
reads against the total inflated size as well as the per-part cap. Keep
shared-string ranges and bound output while appending spreadsheet cells.

Only a confirmed group insert or a retained, edited original can initiate
media work. Check the chat lease, edit receipt, migration boundary and
physical source version before using the source. Hold the lease during
publication. Re-check the UUID, chat, message ID, send time, update time
and exact nonempty text in the SQL statement. Only text changes. Keep
quote copies and timestamps intact. Track up to 100 additional matching
replayed UUIDs per in-flight original. A different attachment, sender or
set of entities never inherits a pending description. Overflow keeps a
placeholder.

The two workers share a nonblocking 100-entry queue. Replacing a job
does not restart its three-minute budget. Ordered, chat-scoped file locks
coalesce simultaneous work. Close admission, cancel jobs, join workers
and wait for the two bounded blocking decoder slots before closing SQL.
An in-flight remote request cannot be recalled. A Redis write or SQL
commit already sent when the deadline expires has an uncertain result.
Never retry it blindly, and never use late cache success as permission
to write a stale history row.

## MTProto alongside webhook and polling

Use one grammers-mtsender 0.12.0 sender and a bounded command channel per
connection. The application sends all methods through the same
[InvokeWithoutUpdates](https://core.telegram.org/method/invokeWithoutUpdates)
function, including the layer and initialization chain, authorization
probe, import and identity check. Validate the bot flag and full numeric
identity. Never register an update handler or use the high-level login.
The only possible remote addresses come from the SDK's known DC list.
Follow an indicated login migration only to a known DC, once per DC.
A transport 404 means that the authorization key is unknown. Treat
ordinary RPC 404, other unrecognized errors and an unrelated 406 such
as CHANNEL_PRIVATE independently of session revocation.

The test uses the production Full transport and encrypted sender, a
synthetic key and an independent gotd 0.115.0 loopback peer. The server
checks the complete nesting before dispatch and checks every entry of
a container. This proves the application envelopes. It does not exercise
a fresh remote key exchange or prove that Telegram delivers every update.

| Class | Role | Evidence |
| --- | --- | --- |
| InvokeWithoutUpdates | Surrounds all business requests without registering for updates. | The original twelve requests covered two initializations, four self checks, one synthetic login, a channel lookup, channel messages and three basic-message requests. AUDIT-07 adds five wrapped requests for ordinary errors, recovery and revocation. |
| msg_container | Batches frames. Each child is checked separately. | Ten containers in the initial acceptance run. |
| msgs_ack | Acknowledges received protocol message IDs without requesting account data. | Ten acknowledgments. |
| ping_delay_disconnect | Keeps the transport alive. It has no application query. | One SDK-generated ping across a 62-second interval and another API request afterwards. |
| get_future_salts | Refreshes transport parameters without an application query. | Allowed and decoded by the peer. The initial run did not emit one. |
| Key establishment | The SDK's built-in authentication exchange establishes a connection key without subscribing to updates. | Separate from the bot login. The local peer starts with a known synthetic key. |

Each check uses one published connection for every batch and the original
caller deadline. A transient disconnect fails open. After the first result
or the initial 20 seconds, an unavailable connection does not delay a new
call. Reconnect after five seconds, doubling to five minutes, or wait for a
longer server-requested flood interval plus one second. A five-minute run
resets backoff. Stop intake first, then signal the verifier before draining
the remaining tasks. Do not include this optional verifier in readiness.

### Session isolation and recovery

Keep the Go session opaque to Rust. Use the independent key
`mtproto/bot/{bot_id}/rust_session_v1` for the Rust session. Bind a
fresh owner UUID to every publication. The Go-compatible channel hash
remains a decimal field and a signed decimal value. Place a non-secret
generation marker in `mtproto/rust/epoch/{H}`, where the braces
are literal and H is the entire channel hash-map key. The shared map
and this marker are in the same Redis cluster slot. Do not expire them.
Never infer the current epoch from an absent marker on a restored session.

Ordinary revocation removes only the matching Rust session. A confirmed
wrong account replaces the Rust session with a credential-free pending
record carrying both channel generations. Only a matching old generation
can remove the shared map. Advance the marker after deletion, then retire
only the matching pending record. Startup resumes interrupted cleanup
before attempting another login. A replay that sees the already-advanced
marker does not change the map. Reject any unrelated epoch. A stale handle
cannot read or repopulate another generation's cache. A handoff still
requires a single writer, drained requests and consistent Redis state.

Suppress raw SDK events and spans even when a nested target explicitly
enables verbose tracing. The application emits fixed MTProto events with
safe classifications. Never print an underlying RPC, credential, returned
message body, access hash or session payload.

## First differential review

### Forwarded-message lifetime

A usable private batch requires the literal active control value. A batch
without that control cannot authorize generation. On standalone Redis,
check types before mutation, require a positive control lifetime before
adding a member and refresh the batch and control together in one script.
The keys retain Go's original names and values. Co-locate both keys on the
same authoritative Redis service. The key names are not a Redis Cluster
hash-tag pair. A cross-slot failure must not trigger independent writes.
Do not grant access to a stale batch when collection starts again. The
legacy implementation could leave a permanent sorted set after interruption
between its first write and expiration. An inactive cancellation still
returns false. This does not authorize an old batch. Test both memory and
Redis and exercise an actual failed edit followed by a new batch.

### Input ordering and cancellation

Use the chat ID for ordinary updates. An upgrade reserves both the source
and destination in arrival order, including the idle side of a pending
migration. Reserve neither for unrelated chats. This prevents the transfer
from overtaking a previously accepted capture or departure. It cannot
reorder messages that Telegram has not yet delivered.

When stopping intake, signal the media workers immediately. A publisher
waiting for Redis may hold the chat read guard needed by an accepted edit.
The dispatcher still drains the routes. Join workers and blocking decoders
before closing the database. The verifier and background-job limits still
apply independently.

### Diagnostic and time boundaries

The Bot API error structure retains its description for internal parsing.
Display and debug output may expose a fixed, recognized status string or
the API code. They never copy arbitrary proxy text or previously delivered
messages into logs. Tests check the complete fallback error chain and a
failed forwarded send containing a synthetic private marker.

A failed language switch has one additional second for error localization.
If SQL remains unavailable, use the English translation of the same error
key and acknowledge privately. This leaves the successful language path
unchanged. Invalid time shifts that put local time or the next scheduled
day outside the supported date range fall back to UTC, as in the prompt
builder. A valid fixed offset keeps the original Go slot selection.

### Automatic recovery without replacing existing deadlines

Keep the original startup reseed and the original sorted-set encoding.
After a due pop, a transient access or initial-options failure must not
permanently stop automatic recaps. Recheck eligibility under the settings
guard. A blocked or disabled group gets no new work. An unresolved lookup
can schedule another check in 60 seconds, never an unverified generation.
Only insert the retry when there is no newer score for this group. Redis
unavailability is still an error. A process crash after a destructive
pop still requires reconciliation.

After a failed next-slot write or failed retry insertion, arm the existing
idle repair pass. It inserts missing members only and never reruns the
current generation. At delivery time a subscriber refresh error excludes
private recipients. Public delivery still checks the source and both mode
snapshots.

The Redis due check and minimum pop run together. Go timecapsule v2.2.0
performs an additional removal after the pop, which can erase an intervening
schedule update. Do not issue this redundant removal. Explicit cancellation
remains separate.

### Rechecking private access

An existing, unexpired start token or private duration keyboard is a route
to a source group, not evidence of current membership. Retain the Go wire
format and the two start namespaces. Before responding in a private chat,
match the recipient to the human actor and confirm that actor's group
membership with [getChatMember](https://core.telegram.org/bots/api#getchatmember).
A positive response for a different user does not authorize the request.
A restricted user must still be a [current member](https://core.telegram.org/bots/api#chatmemberrestricted).
An error, unrecognized response or five-second timeout gives no access.
Keep the original same-group addressed start route. A different group must
not redeem the source group's private link.

Register the requester before checking Telegram. The network call holds
no chat lock. An observed departure invalidates the request before a slow
affirmative result can authorize disclosure, write a subscription or start
a private generation. This is independent of an automatic subscription.
It does not recall messages already transmitted. A private, authorized
manual recap still requires no automatic subscription.

Repeat the membership lookup after preparing a private group recap, before
the first send. Hold no access lock during either lookup. Each send still
requires the original requester lease. A missing or inconclusive answer
withholds the private recap.

This safety exception applies to Go's unbound private entry points and
to withdrawal of delivery permission under D8. The tests for allowed paths
now include the additional membership lookup. They retain the original
business effects and their order. The one-row repository operation remains
available for compatibility. After an observed departure or a successful
unsubscribe, leaving an additional physical row active would violate
revocation. Those handlers must revoke the logical subscription, including
every equivalent physical row, while preserving other users and chats.

### Interrupted withdrawals and carried edits

Under the same single-writer rule as edit receipts, Rust stores a per-chat
record at `rs/access/v1/{chat_id}`. This needs no change to the shared
PostgreSQL schema. The runtime reloads it before granting access in a new
process. An unreadable record cannot authorize delivery. It holds no text,
names, tokens or Telegram session data.

An ordinary departure revokes requester leases. A departure or explicit
unsubscribe withdraws all matching subscription rows and blocks that
recipient until SQL succeeds. A late basic-group departure checks the
verified transfer and only removes subscriptions up to the migration
cutoff in the destination. Other recipients can finish an ongoing recap.
Completed withdrawal IDs prevent a lost webhook response from revoking a
new subscription. Keep these IDs for the same two-day window used by edit
receipts. This covers the [Telegram update retention interval](https://core.telegram.org/bots/api#getting-updates)
and does not establish ordering for arbitrary replays of exported data.

For a verified unsubscribe button, retain a short-lived intent in the
actor's journal. It binds the update ID and button hashes to a source group
and the original subscription UUIDs without storing the group title.
A retry can use that evidence after the button payload expires. If the
initial intent cannot be recorded, signal failure and request redelivery.
Check the outstanding withdrawal IDs for the actor before
releasing a hold. A limited withdrawal of transferred rows cannot release a
different outstanding withdrawal. Older actor-only holds have no proof of
scope. Keep them blocked until a full withdrawal can resolve them.

When a private unsubscribe intent precedes a group upgrade, transferring
newer subscriptions cannot expand the set of grants it may revoke.
Intersect the saved actor-specific UUIDs with the transfer record, or
apply both the saved set and the legacy time cutoff. A button first used
after an upgrade can include verified, already-transferred grants.

An older intent with no recorded UUID set cannot authorize a fresh
deletion. Unavailable storage still requires redelivery. If storage is
readable and the scope is permanently unknown, answer with a failure
alert and acknowledge the update. Retain the hold and intent. This lets
polling reach a later explicit withdrawal. Only verified completion in
each affected group permits silent cleanup of the old intent.

Use the group's routing key and the sender's private key for group
subscription commands, including a potential single-argument `/start`
continuation. This lets an earlier subscription finish its confirmation
and insert before a later private unsubscribe snapshots the grant.
Command and membership checks still apply. Migration reserves both group
keys first. The guarantee covers listener admission order.

If the reverse migration lookup fails, or an unmapped source has no
verifiable local grant, consider at most 16 distinct candidate groups
of that actor within two seconds. Require a unique matching forward
marker. It can preserve
candidate UUIDs but cannot authorize a delete. On retry, verify the
transfer or the two-way migration marker before acting. An unreadable
transfer record can later prove membership of a UUID created in the same
second as the migration but after the marker's millisecond cutoff.
Defer the cutoff decision until the record is readable. Conflicting
evidence or an incomplete search must never broaden the grant set.
If only a forward marker survives, preserve the private intent and
report failure while a frozen grant still exists outside the source.
A legitimately empty subscription without migration evidence retains
the usual acknowledgment. Validate the eligible UUIDs again before
committing a scoped deletion. A restored grant rolls back the transaction.

The new journal fields are optional when reading older records. Older Rust
builds reject unknown fields. Before reverting to an older Rust binary,
check the records for compatibility while both consumers are stopped.
Go ignores this private namespace. Reconcile pending work before rollback.

For bot removal, record `Cleaning` before attempting the six independent
SQL operations. Even a failure in the first step must allow the other five
to run. A rejoin cannot authorize reads before recovery. Compare event
dates, using the update ID for same-second ordering. A confirmed removal
has already erased the owned data. Its duplicate protection and a confirmed
active transition expire after two days. A ban blocks delivery without
pruning. Bans and incomplete work have no automatic expiration. Failed
events retain their webhook or polling redelivery requirement.

If a ban follows an unverified departure during a journal read failure,
compare the original departure version against the restored record before
resuming cleanup. The ban can advance the event boundary without making a
stale departure newer than an acknowledged rejoin.

Persist the cleanup reservation before deleting rows. Keep the original
departure date and update ID across a rejoin. Under both chat locks, reject
an upgrade known to predate the destination's last departure. This prevents
a retry after a partial transfer from restoring old subscriptions or logs.
Do not erase the remaining source rows or announce a successful upgrade.
An older Redis record may lack this boundary. A same-second comparison
needs both update IDs.

For a known transfer, take the destination write guard before reading the
source receipt. The same guard excludes an in-progress history read and
each guarded write or send. A failed receipt read or reservation hides the
old copy from later windows. Keep the message ID, cutoff and edit version
at the destination until the receipt and tombstone are confirmed. Never
replace a newer edit with an older retry or remove the post-transfer row.
The supplemental record can survive a fault isolated to the receipt key.
It shares the same Redis server. If Redis cannot record the withdrawal,
attempt the applicable SQL cleanup only for verified ownership. A crash
before either store records the change cannot be repaired from these data
alone. Reconcile unacknowledged updates before resuming either consumer.

### Uncertain access record writes

The [Redis multiplexed client](https://docs.rs/redis/1.5.0/redis/aio/struct.MultiplexedConnection.html)
can finish a request after the caller stops waiting for the response.
A single chat writer cannot infer failure from a missing acknowledgment.
Compare the entire expected canonical value and replace or delete it in a
single operation. A missing key differs from a stored empty string.
Reread after an error. Accept the proposed value only if it was actually
stored. When the original record remains, retain the stricter local block
and require redelivery. A conflicting or unreadable result invalidates
current grants and requires a fresh read. During recovery, reconcile a
pending departure with completed event IDs. An older promotion cannot
override a newly observed ban, even if the first read failed. This
comparison does not distinguish two byte-identical records. It assumes
exclusive writers and no external restoration during service.

## Second differential review

### Ordering subscriptions and withdrawals

Store the update ID of each actor's latest completed withdrawal in the
source chat's access record for two days. A subscription command or private
start must have a later update ID. This rejects a redelivered grant as well
as one that arrives for the first time after the withdrawal. The start
route still requires current membership. Never skip a withdrawal because of
a later grant. The worst result of a late withdrawal is a lost subscription,
not a message to a former member. Calls without an update ID keep the
original Go behavior because they carry no ordering evidence.

Before moving a basic group's rows, record the exact subscription UUIDs in
the source record for 30 days. A late departure or old button removes only
those rows for that actor. Creation times cannot separate them from a new
subscription, since Telegram dates the upgrade in whole seconds. Migrations
without this record fall back to the cutoff. If the source record cannot be
read, block the actor in the destination and wait for redelivery. Do not
complete the withdrawal or guess which rows were moved. The record also
names the destination, so an unavailable reverse marker cannot postpone the
withdrawal. A member can leave the new group before its upgrade notice
arrives. Delete that member's source rows before the transfer. Copy the IDs
of withdrawals completed by then to the destination. Their redelivery must
not revoke a subscription that was renewed before the upgrade.

### Private collection boundaries

Record the date, update ID and message ID of the latest start or cancel.
Apply a boundary only if it follows the previous one. Reject captures and
edits from before an active start before any preview or model request. Mark
the boundary pending before changing the batch, because Redis can commit
without a reply. Revoke current leases first. Pending work blocks collection
and generation until the same command is retried or a later one succeeds.
A held copy without an active control permits local repair only.

### Versions of unresolved edits

An exclusion keeps the highest unresolved edit time and update ID. An older
edit cannot replace the stored text or release a later version. A completed
receipt releases its own version, which recovers from a lost final reply.
If the ordinary receipt cannot be reserved, retain the version without text
in the access record so that a restart still withholds the old copy.

A destination window also consults the source group's state. An edit
addressed to the old group can fail before it identifies the destination.
It then leaves a pending source receipt, and the window excludes that
source ID. The IDs are tracked apart from the new group's own messages. The
window holds the destination lock while taking the source lock for reading. This is the numeric order used by migrations because a supergroup ID
is lower than a basic group ID.

### Interrupted membership and migration work

A newer ban or join does not discard an unfinished cleanup. Check a basic
group's retirement before completing its join event. Mark both chats before
any retryable migration check so that a deferred welcome cannot create
destination settings. Distinguish such an attempt from contradictory group
settings. Clear an attempt when the event ends because the bot has already
been removed, including after an earlier failure. Otherwise a later
invitation would stay blocked. Contradictory settings remain blocked until
an actual transfer. Carry the version of an unresolved edit with its row,
so a completed receipt can release it after the upgrade.

### Expired records and dormant chats

A finished access record expires in Redis after two days while the process
still holds it. A missing record is a conflict only if the expected one had
unresolved work. Otherwise write the new record against the empty state.
Treating expiry as a conflict made the first later withdrawal fail publicly
and cancelled the group's running recap.

Dropping dormant chats from memory must keep a private session that is still
waiting for a preview. Its closed channel would discard the message.

### Returning after a ban

A ban keeps the group's settings but discards a capsule that comes due. Go
keeps its queue entry and resumes after a new invitation. When the bot
returns, add the next slot only if recaps are enabled and none is queued.
Do this before recording the active membership. A storage failure then
keeps the ban and requests the same update again.

### Startup schedules and unresolved access

Recheck enablement and rate under the settings guard when startup seeds a
chat. If the rate changed after enumeration, only fill a missing slot. A
failed access read can schedule another eligibility check in 60 seconds. A
confirmed withdrawal cannot. Neither case authorizes a delivery.

Go seeds from PostgreSQL alone. Here one unreadable access record at startup
left its group without a slot until the next restart. The first idle poll
therefore looks once for enabled chats without a slot.

## Client defaults and unreadable Redis records

Two live failures came from library defaults, not from ported code. The
Rust Telegram, Redis and HTTP crates are stricter than their Go
counterparts. Compare defaults whenever a client is replaced.

Set the Redis limits explicitly to those of Go's rueidis client. A reply
that is merely late must not look like a failure, because Redis still runs
the command. For the automatic recap queue that would remove a due slot
without anyone learning which chat it belonged to.

Repeat only plain reads, and only after the connection dropped. A late or
lost reply to any other command stays uncertain and is handled by its
caller.

Go stores a group message without Redis. Rust first checks the edit and
access records, so an unreadable record leaves no safe decision. Ask
Telegram to deliver the message again instead of acknowledging and losing
it. Do this only for groups with recaps enabled. No other chat may hold up
the polling offset. Commands in the same message wait for that delivery.
A record that stays malformed postpones the message until it expires, as
it already does for edits.

An edit waits for its postponed original, because it has no row to change.
A removal does not wait. It must stop the original from reaching a preview
or a model. After one message has waited for Redis in vain, the others of
enabled groups are postponed for a second without trying again.

Accepted limits. While polling, a postponed message holds the offset, so at
most the next 100 updates are visible until Redis returns. Edits still wait
for Redis one by one. The list of postponed messages is kept in memory. If
the bot restarts and an edit then arrives before its original, neither text
is stored. Over webhook the original text is readable between its own
redelivery and that of its edit.

A failed queue poll is uncertain. After the next successful poll, add the
next slot for every enabled and accessible chat that has none. This keeps
existing times and pending retries. The missed recap itself is not sent.
If a record is still unreadable, look again after 60 seconds.
Go can still read the queue, because the member format is unchanged.

## Membership before private automatic recaps

A subscription is a request, not proof of access. Telegram may omit the
service message about someone leaving a large group, and neither version
requests `chat_member` updates. Ask `getChatMember` right before each
private automatic recap, as manual private recaps already do.

Send only to a present member. Left, banned and restricted people outside
the group are former members. Ask a second time while holding the chat's
write lock, so that someone who has just come back keeps the subscription.
Then delete that one row by its UUID. Send nothing even if the deletion
fails.

Any other answer proves nothing. Skip this recap and keep the subscription.
A bot that cannot read the member list therefore sends no private recaps.
The scheduled check has no five-second limit of its own, because that would
cancel the connection retries that the delivery itself relies on.
