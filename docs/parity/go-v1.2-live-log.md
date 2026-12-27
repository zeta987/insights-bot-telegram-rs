# Go 91184ab Telegram verification

Only the isolated test bot and newly created private test groups are in scope.
Times are UTC. A functional pass requires both an observed Telegram result and
independent evidence from the launcher. Setup checks alone do not count.

| Time | Revision | Step | Expected | Observed | Result |
|---|---|---|---|---|---|
| 2026-12-24 18:58–19:01 | fec8b5f + formatting | P0 preflight | Signed-in Web K shell, verified test bot, healthy webhook process, clean stop | Search and new-chat controls visible. Launcher check, start, status and stop exited 0. All three health components up. No chat opened or message sent. | Setup passed |
| 2026-12-24 19:03 | fec8b5f + formatting | Check resumed host access | Identify test bot without changing the tunnel | Launcher check exited 0. No pending updates. | Setup passed |
| 2026-12-24 19:19 | P0 worktree | Post-cleanup build | Start with only the active recap pipeline | Webhook start, all three health flags and stop succeeded. | Setup passed |
| 2026-12-24 19:32 | P1 worktree | Clean launcher containers, start with IB_ALLOW_EMPTY_DATABASE=1 | Initialize isolated empty database and report healthy | Launcher reported healthy, all three checks up and stopped. | Setup passed |
| 2026-12-24 19:54–19:58 | P2 worktree | Create a private group and grant admin | Only the owner and verified test bot, minimal rights | Matched the bot profile username to its member entry. Two members. Only Delete Messages enabled. Promotion changed the group identifier. | Setup passed |
| 2026-12-24 20:06 | P2 scoped debug build | Process the queued join/upgrade, open configuration and enable | Bot shows menu and persists enablement | Web K showed upgrade notice, then welcome and the enabled panel. SQL found a supergroup with recaps enabled. An old basic group row also appeared 625 ms later. | Enablement passed. Recheck ordering in P3. |
| 2026-12-24 20:07–20:10 | P2 scoped debug build | Send a synthetic sample via webhook and edit it. Send an other-bot command, a forwarded configuration command and a captioned test photo | Only the edited text remains. Filtered commands are recorded without actions. | Original initially counted 1. After editing, original 0 and edited 1. SQL counted one row per filtered case. Web K showed the edit, forward indicator and caption with no additional bot response. | Passed |
| 2026-12-24 20:10–20:11 | P2 scoped debug build | Stop webhook, run polling, send then edit a second sample | Webhook remains on shutdown, clears on polling start. Both message and edit are accepted. | Launcher confirmed the two registration states. SQL changed from 1 original / 0 edited to 0 original / 1 edited. Web K displayed edited text. | Passed |
| 2026-12-24 20:11 | P2 scoped debug build | Restart webhook then stop | Registration survives, no queued edits | Healthy after restart. After stop, launcher check still showed the webhook and zero pending. | Passed |
| 2026-12-24 20:36–20:40 | P3 scoped debug build | Change languages via /language and /configure_recap | Each selector marks the chosen language and changes the entire panel | Three-row panel switched English → Traditional → Simplified → English. SQL read en. The eleven-row panel switched English → Simplified → Traditional. SQL read zh-TW with public mode, four per day and pin off. | Passed |
| 2026-12-24 20:38–20:39 | P3 scoped debug build | Expire one synthetic language action, then click it | Alert only | Exact isolated test key matched the synthetic request, positive TTL changed to expired. Telegram showed the English invalid-action alert. Comparing every key caption and selected marker showed no panel change. | Passed |
| 2026-12-24 20:39–20:40 | P3 scoped debug build | Inspect slash menu and /help | Seven commands, different order and localized descriptions | English Telegram client showed features first. Traditional Chinese group help showed basic commands first, no language/subscription or web-summary promotion. | Passed, zh menu verified separately by mock |
| 2026-12-24 20:41 | P3 second private group | Basic-group welcome, change language before promotion | English welcome with link warning, no web summary, owner can select Traditional Chinese | Verified bot and one owner. English welcome warned linking was unavailable. Web K acknowledged the new language. SQL showed one basic-group flag with zh-TW. | Passed |
| 2026-12-24 20:42–20:43 | P3 second private group | Promote with only Delete Messages, triggering upgrade | Preserve original identity and zh-TW, send upgrade notice once | A second English welcome appeared. SQL showed a new en supergroup flag alongside the unchanged old UUID and zh-TW flag. Launcher logs confirmed the migration arrived and was blocked at the settings conflict. The bot was stopped. Both source rows were retained. | Failed, regression test required |

| 2026-12-24 21:00–21:02 | P3 corrected worktree | Create third private group with verified test bot, select Traditional Chinese before promotion, grant Delete Messages only | Keep one settings identity and send one localized upgrade notification | Web K showed two members, the basic-group English welcome and the Traditional Chinese selector. SQL confirmed one basic-group row. After promotion the test bot was marked admin. The only flag had the original UUID, supergroup type and zh-TW. One Traditional Chinese migration notice, no duplicate welcome after the grace period. Launcher stopped. | Passed |

## Usage

P2 used one private group and eight outbound actions counted conservatively (six sends including one forward and one photo, two edits). P3 used five further sends including one in the third group. Three groups and thirteen outbound actions including edits in the first 24 hours. No live model requests or descriptions. The test bot is stopped.

## P4 edit privacy

| UTC | Revision | Step and expected outcome | Observation | Result |
| --- | --- | --- | --- | --- |
| 2026-12-24 22:00–22:01 | P4 worktree | Start the synthetic endpoint for an isolated test | Host policy rejected the launcher command with the endpoint override. Confirmed no process started. Used the normal authorized single-group launcher with no endpoint override. Webhook and health checks passed. | Setup recovered |
| 2026-12-24 22:01–22:05 | P4 worktree | Send a synthetic batch code, edit it and request a one-hour recap with six known messages | One old code before editing. SQL then showed zero old, one new and a newer update timestamp. The delivered Telegram overview and detail included the replacement only. SQL confirmed the same for both model input and persisted output. The old detailed style also included a draft-like introduction. Check cleanup in P5. | Passed |
| 2026-12-24 22:06–22:09 | P4 worktree | Edit the next code while another one-hour generation is active | Telegram showed the edit while the waiting message was still visible. The next SQL read counted zero original, one replacement. The detailed log had been written 10,188 ms before the edit. After the waiting message was removed, only the first recap remained and no incoming message contained the second stale code. SQL still counted two detailed logs. Stop and status confirmed no running test bot. | Passed |

P4 added eleven outbound actions, including two edits. First 24 hours total
through P4: three private groups, 24 outbound actions, two real gateway
recaps and no media descriptions. Only one recap ran at a time.

## P5 model and presentation checks

| UTC | Revision | Action and expected result | Observed | Result |
| --- | --- | --- | --- | --- |
| 2026-12-24 22:56–22:59 | P5 worktree | Enable recaps in the third private test group and send a twelve-part fictional exhibition brief | Web K showed the enabled Traditional Chinese panel. SQL counted twelve unique inputs, 1,696 characters and 4,924 UTF-8 bytes. Only the last input had the synthetic archive code. | Passed |
| 2026-12-24 22:59–23:01 | P5 worktree | Generate a one-hour recap, expand and close each section | The delivered Rich Message had three independently interactive folds and three model-information labels. The final design decision and code survived. The saved detailed output was 3,631 bytes. There were bare numbers but no link targets. | Layout and tail passed. No clickable citation in this response. |
| 2026-12-24 23:01–23:02 | P5 worktree | Restart through the launcher with the automatic test option for the same group | Exactly one automatic recap appeared. The saved detailed output was 3,906 bytes. Twenty-two local links covered all twelve original messages. Clicking the final code's citation brought the correct original into view. No vote keyboard. | Passed |
| 2026-12-24 23:02–23:03 | P5 worktree | Repeat a one-hour manual selection | The second one-hour recap retained all three sections and the final code. SQL and Web K again showed only plain number labels. The first manual and automatic logs had identical inputs, language and model. | Model-dependent citation format |
| 2026-12-24 23:04–23:05 | P5 worktree | Use the automatic window length for a manual selection after restarting normally | The six-hour manual copy had three folds, 21 local citations and no votes. Its detailed output measured 4,059 bytes in SQL. Clicking the tail citation brought the correct original and archive code onscreen. Launcher stop and status confirmed no running bot. | Passed |

The 30,000-byte split was tested with large synthetic Go/Rust cases. The
real model produced shorter recaps. The live tests do not claim a real
30,000-byte Telegram delivery. A controlled SSE case verifies the different
handling of bare numbers, arbitrary external links and virtual references.
There is no heuristic to guess a message ID from a bare number.

P5 added 16 user sends and four real gateway recaps, one at a time. Totals
through P5 are 40 outbound actions, six live recaps, no live media
descriptions and three private groups. Both the first and third groups
now have Traditional Chinese recaps enabled.

## P7 manual recap reuse

| UTC | Revision | Action and expected result | Observed | Result |
| --- | --- | --- | --- | --- |
| 2026-12-24 23:59–2026-12-25 00:00 | First P7 worktree | Ask for a six-hour recap of the previous exhibition discussion. Expect an earlier recap to be reused. | Web K showed a recap with the original code and no reuse line. SQL showed a zero reuse count, and the launcher reported four candidates with zero omitted IDs. An equivalent read-only projection returned 10 before 5. Qualifying the numeric sort restored 5 before 10. The bot was stopped. | Failed. Add mixed-width PostgreSQL regression before changing the query. |
| 2026-12-25 00:09–00:11 | Corrected P7 worktree | Request two successive six-hour recaps. Each should reuse an eligible original log. | Web K showed one reused recap both times, with one and two additional messages respectively. SQL showed two separate rows with reuse count one. The launcher confirmed 17 then 18 messages and one then two uncovered. | Passed |
| 2026-12-25 00:11–00:13 | Corrected P7 worktree | Replace both occurrences of the synthetic archive code and change the fictional design. Regenerate for six hours. | The edited Telegram message matched the replacement. SQL showed one revised original, no old code and zero eligible records out of five original recaps. The new result displayed the new code and design only, without a reuse line. SQL confirmed that both prompt and output contained only the replacement and that reuse count was zero. Launcher also reported zero candidates, then stopped. | Passed |

P7 added four user commands, one edit and four real recaps, all sequential.
Running totals are 45 user actions, ten live recaps, no media descriptions
and three private groups. No rate or verification warnings were observed.

## P8 persisted language switching

| UTC | Revision | Action and expected result | Observed | Result |
| --- | --- | --- | --- | --- |
| 2026-12-25 00:52–00:53 | P8 worktree | Generate a public six-hour recap of the synthetic exhibition discussion. Expect pre-translation and persisted buttons. | The recap count moved from eight to nine. Web K showed the Traditional Chinese original with a translation model line, the current code and a Simplified Chinese button. SQL changed from zero variant sets to one. Its gzip contained all three canonical languages and one twelve-character token. | Passed |
| 2026-12-25 00:53–00:55 | P8 worktree | Cycle Traditional → Simplified → English → Traditional without changing the public recap. | The first switch produced an ephemeral view. Each button led to the requested heading and the correct next language. All variants displayed the new code. The final Traditional detail contained a retained English section. With the bot stopped, a Web K reload removed that section and restored the exact original heading, overview and detail text. | Cycle passed. Transient mixed-language display reproduced. Public view on a second account remains an owner check. |
| 2026-12-25 00:56–00:57 | P8 worktree, fresh process | Use the same button after a restart. | The old token still cycled all three languages. The English detail retained some Chinese text during this cycle. Reloading corrected it, and returning to Traditional restored the original text. The SQL recap count stayed at nine and the one variant record retained its timestamp and 7,711-byte payload. Stop and status confirmed no running test process. | Restart passed. Same Web K display limitation. |

The isolated stored versions measured 5,004, 5,419 and 7,022 UTF-8
bytes for Traditional Chinese, Simplified Chinese and English. Only the
English record contained the English heading seen in the mixed display.
A test with synthetic versions of the same character and byte lengths
compared every outgoing Markdown string over two cycles, including
a reopened database and a fresh context. All payloads matched their
selected language. No public write was attempted. This isolates the
application side of the handoff. The specific downstream component
responsible for transient rendering has not been established.

P8 added one user command and one live recap. Running totals are 46
outbound actions, eleven live recaps, no media descriptions and three
private test groups. Six language taps used the saved variants.

## P9 media understanding

| UTC | Revision | Input and expected observation | Web K and launcher evidence | Result |
| --- | --- | --- | --- | --- |
| 2026-12-25 01:58–02:00 | P9 worktree | Enable media only for the third synthetic group and send a lighthouse poster. | The launcher confirmed the test identity, zero pending updates and healthy webhook. Web K showed a delivered photo. The new SQL photo marker described a lighthouse poster and reproduced the west pier, tour title, gate 7 and 09.00. | Passed |
| 2026-12-25 02:01 | P9 worktree | Send a locally drawn 512 by 512 transparent smiling star as a WebP document. | Web K displayed a 12 KB file. SQL retained its filename and size, with a description of a smiling yellow star. The client did not send a native sticker. | File processing passed. Native sticker unverified. |
| 2026-12-25 02:01–02:02 | P9 worktree | Send an original eight-second looping GIF and a six-second MP4 of a boat with a recorded synthetic reminder. | Web K showed GIF and the six-second video. Their SQL markers were GIF and video 0:06. Both recognized the sailboat and lighthouse. The video description identified the nine o'clock tour and the request for three blue lanterns. | Passed |
| 2026-12-25 02:02–02:03 | P9 worktree | Upload the generated speech-only Opus recording as a document. | Web K displayed the Ogg audio player with 0:05. The stored marker was voice 0:05. The description conveyed both the nine o'clock start and three blue lanterns. It was rendered in the configured description language. | Native voice processing passed |
| 2026-12-25 02:03–02:04 | P9 worktree | Send the synthetic PDF and DOCX. Verify different facts from each file. | Web K showed 709 and 883 bytes. The stored PDF description reported 17 amber lamps and the west gate. The DOCX description reported the blue observation deck, 15:30 opening and 24-person maximum. | Passed |
| 2026-12-25 02:03–02:04 | P9 worktree | Send a synthetic text file of 20,971,521 bytes. Expect only name and size. | Web K showed the uploaded file. SQL contained only the file marker with its name and 20.0 MB. The description count did not increase. | Passed |
| 2026-12-25 02:04–02:06 | P9 worktree | Inspect other Web K routes for sending the original star as a sticker. | The media chooser offered Send Photo or Send as file. Cancelled the preview without posting a copy. The Stickers tab exposed no local upload or creation action. The launcher stopped and reported not running. | No extra send |

The eight original rows all retained equal creation and update times.
The launcher reported seven descriptions and one checker review, with
no fallback or failure events observed. Count eight against the daily
media budget to include the review. Cumulative usage is 54 outbound
user actions, eleven recaps, eight media calls and three test groups.
No frequency, verification or account warning was observed.

Native sticker delivery is `blocked-owner` under MEDIA-05. The normal
document and photo routes plus inspection of the sticker panel yielded
no independent route for a freshly drawn sticker. See the owner queue for
the source references and the separate native-sticker test procedure.

## P10 deletion and webhook coexistence

The encrypted two-connection loopback check, full required-service gate and
independent review preceded any actual MTProto login. All observations use
the third private test group, webhook delivery and the P10 worktree.

| UTC | Revision | Input and expected observation | Web K and launcher evidence | Result |
| --- | --- | --- | --- | --- |
| 2026-12-25 02:53–02:59 | P10 worktree | Without MTProto, send 60 distinct numbered A messages with at least two seconds between them. | Launcher status and verifier event confirmed disabled. All 60 showed delivery in Web K. SQL counted 60 physical rows, 60 distinct message IDs and all 60 distinct sequence numbers. The missing-number query returned no rows. Zero ordering discrepancies, shortest timestamp gap three seconds. Stopped and confirmed not running. | Passed |
| 2026-12-25 02:59 | P10 worktree | Start with MTProto enabled on the same bot. | The launcher confirmed the test identity, zero pending updates and a healthy webhook. The verifier reported a connection without subscribing to updates at 02:59:33 UTC. | Connected |
| 2026-12-25 03:00–03:05 | P10 worktree | With MTProto active, send 60 distinct numbered B messages. | Web K showed all 60 delivered. SQL counted 60 physical rows and 60 distinct message IDs and sequence numbers. No missing or out-of-order numbers. Shortest timestamp gap four seconds. | Passed |
| 2026-12-25 03:05–03:06 | P10 worktree | Add two synthetic control posts. After verifying both exact copies in SQL, delete only the first in Web K for everyone. Start a one-hour recap. | The deleted post disappeared and the positive control stayed. At 03:06:12 the verifier checked 123 messages and omitted exactly the deleted ID. SQL retained both history rows but included only the positive code in the input and output. The range and reuse count were zero. In Web K both expanded sections displayed the positive code. Neither showed the deleted code, location or event. | Passed |
| 2026-12-25 03:09–03:11 | P10 worktree | Keep the same connection open for more than ten minutes, then send 20 additional C messages. | Same process, one connected event and no reconnect or failed verification event before and after the batch. Web K confirmed every delivery. SQL found exactly 20 rows, unique IDs and sequence numbers, with no gaps or reordering. The first timestamp was 613 seconds after connection, the last 703 seconds. | Passed |
| 2026-12-25 03:11–03:12 | P10 worktree | Stop and restart with verification enabled. | Confirmed stopped first, then the correct test bot and zero pending updates. A new process connected at 03:12:01 and all three health checks reported up. Stopped and confirmed not running. | Reconnection passed |

All 140 numbered messages arrived. The browser observed no account or
frequency warning. The restart check proves connection establishment.
Only the controlled loopback test inspected the login request count and
envelopes. No production data or actual session bytes were inspected.
The three extra outbound actions were the two controls and one command.
Cumulative usage is 197 outbound user actions, twelve live recaps,
eight media calls and three test groups.

## P11 user journey

All observations below are from the P11 working tree after the unfiltered
1,357-test gate and isolated image checks. The launcher verified the test
bot and zero pending updates. The direct-message run accepted only the
one author of the 140 synthetic posts. The later group run accepted only
the third private test group. Neither launch used an endpoint override.

| UTC | Action and expected result | Web K and launcher observation | Result |
| --- | --- | --- | --- |
| 2026-12-25 03:43–03:47 | Open the verified test bot, start forwarded collection, submit five new messages and one true forward, then request a recap. | The start response stated two hours. The forwarded bubble had a native forward indicator. Pressing Enter in the composer for the final command instead sent the highlighted start command. Web K displayed another collection confirmation. No recap log was created. | Client autocomplete restarted the batch |
| 2026-12-25 03:47–03:50 | Send five different synthetic notes plus a new native forward of the same numbered post. Click Send on the exact final command. Expect only the new batch. | Web K displayed the correct outgoing command, waiting text, an expandable private summary and completion. The tour code, new meeting point and blue flag from the forwarded message were present. No language button. The sole SQL private recap had language zh-CN, all five new headings, the forward number and final code in its input, no prior heading, and the code in its output. Both range endpoints and reuse count were zero. The bot confirmed cancellation of collection. Stopped and verified stopped. | Passed |
| 2026-12-25 03:50–03:52 | Subscribe and unsubscribe in the enabled Traditional Chinese group. | Web K displayed both confirmations in Traditional Chinese in the verified bot chat. Neither group command remained visible. SQL subscriber count for that group and actor changed from zero to one to zero. | Passed |
| 2026-12-25 03:52–03:54 | Remove only the test bot and re-add the same account, preserving group history. | Web K showed the removal and addition service messages. The earlier post remained visible. SQL before and after removal retained one flag, one option, zero subscriptions, 173 histories, eleven recap logs, three variant sets and two sent rows. No prune event was observed. The launcher did not expose the exact membership status, so this does not establish a Telegram left transition. | Removal and return passed |
| 2026-12-25 03:55–03:57 | Restore the original minimal rights, send a unique ordinary message and check configuration. | Reopened admin rights and verified only Delete Messages among ten permissions. Two member rows were present. The initially stale one-member header refreshed to two on reload. Web K showed the sent post and enabled Traditional Chinese configuration. SQL counted that unique post once, 175 histories including the configuration request, public mode, four runs per day and pinning off. Stop and status confirmed not running. | Passed |

The initial autocomplete action did not send a generation command to the
bot. The retry also demonstrated that the earlier batch was replaced. No
code change was needed. Automated membership tests cover the distinct
left and banned paths. P11 added twenty outbound user actions and one
real model recap. Totals within the first 24 hours are 217 outbound
actions, thirteen live recaps, eight media calls and three retained test
groups. No account warning, rate limit or verification prompt was seen.

## P12 final build

Polling only. The tunnel was not running, so webhook delivery and its 503
redelivery were not exercised on this build. Polling cleared the test bot's
webhook registration. The next webhook start registers it again. Seven
pending updates from outside the allowed chats were dropped by the debug
scope. Before the checks the queue held two past slots. Both moved to 14:00
UTC without a model call because there was no recent history.

The first build is the P12 review 3 worktree on fec8b5f. The second adds
AUDIT-49 and AUDIT-50. Neither launch used an endpoint override.

| UTC | Build | Step and expected result | Web K and launcher observation | Result |
| --- | --- | --- | --- | --- |
| 2026-12-25 10:51-10:52 | first | Send six notes and edit one code. Expect only the new text. | Web K showed `edited`. SQL held the new code in one row and no copy of the old one. The edit record was complete. | Passed |
| 2026-12-25 10:55-10:56 | first | Subscribe, unsubscribe and subscribe again. | The commands disappeared from the group. Four private confirmations were in Traditional Chinese. SQL rows went 1, 0, 1. | Passed |
| 2026-12-25 10:56 | first | AUDIT-45. Expire the access record while a one-hour recap is running, then unsubscribe. | The first attempt succeeded. No failure text appeared in the group. The record was recreated with a 48-hour expiry. The recap arrived ten seconds later. | Passed |
| 2026-12-25 10:56 | first | Read the manual recap. | Both current codes were present and the replaced code was absent from input and output. Folds, model details, references and the language button were present. | Passed |
| 2026-12-25 10:58-10:59 | first | Collect two private notes, cancel, collect five others and recap. | Cancel removed both batch keys. The recap contained the new code only. The interface was Simplified Chinese, following the client language. The condensed paragraph stayed in Traditional Chinese although the request named Simplified Chinese, as Go's does. | Passed, model deviation noted |
| 2026-12-25 11:01 | first | Make the automatic recap due for a group with one subscriber. | The private copy arrived. The group copy failed 5.0 seconds after the last model call with a connection-level error and was not sent again. | Failed, AUDIT-49 |
| 2026-12-25 11:09 | first | Turn on one extra administrator right. | The access record changed to Active with a new update ID. A rights change does send `my_chat_member`. | Confirmed |
| 2026-12-25 11:10-11:12 | first | Choose Remove from group, then add the bot again. | Web K produced `left`. Subscriptions, settings and history were deleted, as in Go. The welcome appeared about five seconds after the return. | Passed |
| 2026-12-25 11:13-11:15 | first | AUDIT-46. Enable recaps, ban the bot from Removed users, let the slot pass, then add it again. | The record was Banned and the due slot was discarded. After the return the queue held the next slot. Settings and language remained and no second welcome appeared. | Passed |
| 2026-12-25 11:21-11:23 | second | AUDIT-50. Subscribe in a new basic group, then promote the bot. Recaps were enabled and queued by SQL and Redis because Web K cannot promote without an upgrade. | One Traditional Chinese upgrade notice. The subscription kept its UUID. The transfer record named it. The new group had its own next slot. | Passed |
| 2026-12-25 11:24 | second | Make the upgraded group's recap due. | The group and the subscriber both received it. The language button replaced the text with Simplified Chinese. | Passed |
| 2026-12-25 11:25 | second | Press the private unsubscribe button after the upgrade. | The button disappeared, a Traditional Chinese confirmation arrived and no row remained. | Passed |

This stage added 34 outbound actions including one edit, four live recaps
and one group. Totals are 251 outbound actions, 17 live recaps, eight media
calls and four retained groups. One intended edit was sent as a new message
because the browser window changed size. No account warning, rate limit or
verification prompt was seen. The bot and its containers are stopped.

### Webhook on the same sources

The tunnel was running. The launcher registered the webhook and all three
health components were up. The scope allowed the two supergroups and the
owner's private chat. The binary came from the shared Cargo target. Its
sources were unchanged since the second build above.

| UTC | Step and expected result | Web K and launcher observation | Result |
| --- | --- | --- | --- |
| 2026-12-25 11:56 | Send one note over webhook. | SQL held one row within seconds. | Passed |
| 2026-12-25 11:57-11:58 | Stop the isolated Redis, then edit the note. Expect Telegram to keep the update. | Telegram reported one pending update and SQL kept the old text. Five seconds after Redis returned the edit was applied and its record was complete. | Passed |
| 2026-12-25 11:58-11:59 | Stop the isolated PostgreSQL and send two notes. Stop the bot and send a third. Then restore both. | Three updates were pending. After the restart SQL held each note once and in order, with none pending. | Passed for unanswered updates |
| 2026-12-25 11:59-12:00 | Press the language button of a recap sent before two restarts. | The recap changed to Simplified Chinese for the viewer. | Passed |
| 2026-12-25 11:59-12:00 | Request a one-hour recap. | It contained the edited code and all three notes from the outages. The replaced code was absent from its input. | Passed |
| 2026-12-25 12:01 | Stop the bot. | The webhook stayed registered with nothing pending. | Passed |

The PostgreSQL row does not show recovery from a long outage. The bot was
stopped about 18 seconds after the database, while it was still waiting up
to 30 seconds for a connection. A group message that waits longer is
acknowledged and lost. Go loses it immediately.

`/health` stayed at 200 while Redis or PostgreSQL was down. Go reports only
whether each component has started, so this matches Go.

This part added six outbound actions including one edit, and one live recap.
Totals are 257 outbound actions, 18 live recaps, eight media calls and four
retained groups. No account warning, rate limit or verification prompt was
seen. The bot and its containers are stopped.

### Redis outage on the corrected build

This build includes AUDIT-51 to AUDIT-54. Webhook delivery, same scope.

| UTC | Step and expected result | Web K and launcher observation | Result |
| --- | --- | --- | --- |
| 2026-12-25 12:38-12:40 | Stop the isolated Redis. Send a note, edit it and send a second note. Keep Redis down for 95 seconds. | The read failed after its full wait. SQL held no row and Telegram reported three pending updates. | Passed |
| 2026-12-25 12:40 | Restore Redis. | Both notes were stored within four seconds, once each. The first held only the edited text. The next recap slot was unchanged. | Passed |

A later change lets a removal pass its postponed original. It has an
automated test and was not repeated live. This part added three outbound
actions including one edit and no recap. Totals are 260 outbound actions,
18 live recaps, eight media calls and four retained groups.

### Membership before private recaps

Polling, one test group, no browser. Two subscriptions were inserted by SQL.
One was the owner, who was in the group. The other was a Telegram service
account outside the group.

| UTC | Step and expected result | Launcher observation | Result |
| --- | --- | --- | --- |
| 2026-12-25 13:07-13:08 | Make the automatic recap due. Expect a private copy only for the member. | Deliveries were recorded for the group and the owner. The log reported that the other subscription was ended, and its row was gone. The owner's row remained. | Passed |

The owner's row was removed afterwards. This part added no outbound action
and one live recap. Totals are 260 outbound actions, 19 live recaps, eight
media calls and four retained groups. Polling cleared the webhook
registration again.

### Silent pin and delivery after an edit

Polling, one retained test group, real model gateway. The control was the
debug build from 2026-12-25 21:07 local time, made before `4dcbecd`. The
corrected build came from `327429b`. The bot received Pin Messages for these
checks only. Web K was opened with `debug=1` to read the `silent` flag of the
pin service message, which one account cannot otherwise see.

| UTC | Step and expected result | Web K and launcher observation | Result |
| --- | --- | --- | --- |
| 2026-12-25 23:49-23:50 | Control. Make the automatic recap due on the earlier build. | The recap was pinned. Its service message had no `silent` flag, so members would have been notified. | Defect confirmed |
| 2026-12-25 23:50-23:51 | Same steps on the corrected build. Expect a silent pin. | The recap was pinned and the service message had `silent` set. The earlier recap was no longer pinned in Web K or SQL. | Passed |
| 2026-12-25 23:51-23:52 | Request a one-hour recap and edit a covered note while the waiting message is visible. Expect delivery. | The window was read at 23:51:58.8, SQL stored the edit at 23:52:02.1 and the recap arrived at 23:52:20. It held the text from before the edit, as Go's does. | Passed |
| 2026-12-25 23:54 | Make the automatic recap due and edit the same note again during generation. | The window was read at 23:54:29.1, SQL stored the edit at 23:54:31.7 and the recap arrived at 23:54:45. It held the first edit, neither the original nor the second edit. Its pin was silent. | Passed |

On 2026-12-24 at 22:06 the same edit during a manual recap cancelled it.

No warning or error was logged. The pin option and the extra right were
turned off again. This part added twelve outbound actions including two
edits, and four live recaps. Totals are 272 outbound actions, 23 live
recaps, eight media calls and four retained groups. The bot and its
containers are stopped. No webhook is registered.

## Model input and media comparison, 2026-12-27

These observations use the dedicated bot and one retained two-member test
group in Telegram Web K. Go is the pinned `91184ab` source. Rust is the
local review worktree above `f464a96`. Both diagnostic builds restricted
intake to this group. Each used its own PostgreSQL 18.6 database and Redis
Stack with Redis 7.4.7. The launcher verified the bot before each start.
The builds recorded fingerprints of selected synthetic inputs and outputs.
They did not log credentials or unrelated chat content.

### Earlier controls

| UTC | Exercise | Observation |
| --- | --- | --- |
| 08:19–08:50 | Switch Rust → Go → Rust in polling mode with a local model fixture | The same group could edit, regenerate, reuse a recap and operate language buttons across both switches. Five manual and two automatic recaps were recorded. |
| 08:51–09:12 | Real models, webhook delivery and MTProto deletion checks | Both builds omitted the withdrawn synthetic message and its old recap. SQL retained the original. Both displayed the seven surviving source links plus the new one. |
| 09:13–09:56 | Delay the first successful webhook response to one marker per build | Each single post arrived twice about 62 seconds apart. Go dispatched and stored two copies. Rust dispatched and stored one. Only the response delay was injected. |
| 09:13–09:56 | Numbered messages and media | Each build stored 60 messages with verification enabled and 20 more after ten minutes. Rust also stored 60 with verification disabled. Each processed seven media samples and retained only metadata for the oversized file. The WebP arrived as a document. |

One initial Rust overview changed a gallery reservation from 14:15 to
14:30. The PDF description and the detailed recap had the correct time.
The two clients had different description text and Go had an extra history
row due to redelivery. No raw model choice was retained for that overview.
Its exact cause cannot be read back from the display.

### Fixed inputs and Telegram follow-up

| UTC | Exercise | Observation |
| --- | --- | --- |
| 10:16 and 10:24 | Both clients submitted four matching overview requests | Numeric time, time in words and two reconstructed histories used the same synthetic author. Each pair matched all three ordered message roles and UTF-8 content digests, model, temperature 0.7, streaming mode and tool count. All eight calls succeeded. The returned model was `gemini-3.5-flash-lite`. Each pair produced different text. Within each client the assembled choice and the final overview had identical digests in all eight calls. |
| 10:17–10:21 | Rust, two new uploads followed by a four-hour recap | The animation description identified a bouncing yellow ball. The video description included the red boat and the sun. The overview and detail gave 14:15. Web K showed seven distinct links. |
| 10:25–10:31 | Go, same files, captions and time window | The animation description also identified a bouncing yellow ball. The video description mentioned a red and white boat in sunlight. The overview and detail gave 14:15. The overview mentioned the two uploads. The detail had three links. The raw detailed choice and the cleaned detail had the same digest. |

The fixed trial sent one request per case without a repair, backup or
Telegram post. One Rust choice already contained the typo `方麵` although
the source used `方面`. Rust preserved that choice. One Go case
retained only fingerprints and a limited set of text indicators. No claim
about its exact rendering of the time is possible. The diagnostic observes
the assembled choice at the client boundary. It cannot distinguish model
sampling from routing or other changes behind the gateway.

At 10:57–10:58 the same Go executable repeated all four fixed requests.
For each pair, SHA-256 of the entire serialized POST body matched the
first Go run. All four model choices differed from the first run, and all
four final overviews retained their respective choices. One repeated
choice mixed `四号` into Traditional Chinese. The same redaction rule
withheld the text of the reconstructed Rust-history case in both Go runs.
The ten inspectable fixed responses out of twelve gave the correct time.
This repeat did not create a Telegram post.

Both Telegram trials started with four identical synthetic descriptions
from previously verified posts. Only the new animation and video were
uploaded again. The manual command was the seventh row. Both databases
recorded seven distinct messages, zero prior recaps reused and no other
group history. Each stored nonempty Traditional Chinese, Simplified Chinese
and English copies. Both visible Traditional Chinese overviews mixed in
Simplified Chinese characters. Each overview preserved its model choice.
The fresh media descriptions differed, so the two recap transcripts also
differed. These calls do not compare answer quality on identical text.

| Source | Media actually sent to the model | Paired comparison |
| --- | --- | --- |
| 480 × 320 GIF, 3.2 s | 28,499-byte H.264 MP4 on both clients | All 40 frames, RGBA pixels and presentation times matched. The 12 differing bytes belonged to creation and modification times in `mvhd`, `tkhd` and `mdhd`. The 27,590-byte media data was identical. The ball reached its low points at 0.8 and 2.4 s. |
| 640 × 360 video, 4 s | 65,497-byte MP4 on both clients | Both payloads matched the original file byte for byte, including all 96 frames and the audio stream. The sun remained visible while the boat moved right. |

Each of the four media requests used the matching system instruction,
media prompt, model and temperature 0.2. There was one successful POST per
file with no thumbnail substitution. The comparison covers the uploaded
streams and locally decoded frames. The provider's internal frame selection
was not visible. Both bots were stopped, with zero pending updates and no
registered webhook. The existing stopped test containers were restored.

### Native GIF file after the first-frame correction

The media picker had delivered the earlier ball as MP4. To exercise the
GIF decoder, the same test group received a synthetic two-frame GIF via
**Document**. The screen was 400 × 300. The first image was an opaque
300 × 260 rectangle at (20, 10), followed by a full-screen second image.

| UTC | Revision | Telegram, client and SQL evidence | Result |
| --- | --- | --- | --- |
| 11:02 | Rust worktree with AUDIT-56 | Web K showed a GIF. The update contained an `image/gif` document. The downloaded file and the model's 6,257-byte GIF matched the original SHA-256. The decoded request contained two frames lasting one second in total. | Passed |
| 11:08 | Go `91184ab` with scoped tracing | Web K showed the second GIF. Go received the same document type, selected the same photo handler and sent the original bytes with the same MIME type and digest. | Passed |

Both clients made a single successful request and stored one new file
description each. Neither used a thumbnail. Both descriptions mentioned
the blue and yellow checkerboard. Neither specified the second frame's
red and green colors. Both histories grew from seven distinct rows to
eight, with zero rows from other groups. No additional recap was requested.
After each trial the launcher stopped the bot and verified zero pending
updates and no webhook. The prior test containers regained their original
names and remained stopped. The two new posts reached the conservative
rolling limit of 300 user actions.
