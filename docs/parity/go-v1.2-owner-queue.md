# Owner-only actions for Go 91184ab

The earlier local commit blocker is historical. The
[progress record](go-v1.2-progress.md#ablation-against-go) lists the
resulting revisions. Verify signatures on the revisions selected for review.

## Second-account observations

The authorized session has only one account. Use an independently controlled
second test account in a private test group when available.

1. As a non-admin, press a configuration control. Expect a private denial and
   unchanged group options. Admin-only changes remain restricted.
2. With the second account observing the same group, switch recap languages
   from the first account. Expect the second account to see only the original
   public recap. Private language results must stay with the requesting user.

No additional account is invited during the automated run.

The P8 single-account test observed ephemeral replacements and exact
outbound payloads. Web K sometimes retained a section of the previous
language during repeated taps. Reloading the same test conversation
restored the stored text, including when the bot was stopped. During the
second-account check, compare the two viewers before refreshing either.
The expected public copy is the original group-language recap throughout.

## Native sticker observation (P9, MEDIA-05, blocked-owner)

The synthetic 512 by 512 transparent WebP was delivered as an ordinary
file. The media uploader offered a photo or a file. The visible sticker
panel offered no local creation action. These observations agree with
the public [Web K upload classification](https://github.com/morethanwords/tweb/blob/e37907d1a27e39f07743571e68fbf13aa803f7c7/src/lib/appManagers/appMessagesManager.ts#L4137-L4245)
and [existing sticker selection](https://github.com/morethanwords/tweb/blob/e37907d1a27e39f07743571e68fbf13aa803f7c7/src/components/emoticonsDropdown/index.ts#L658-L669).
The exact deployed revision was not identified. Reusing an existing
personal sticker, registering a pack or messaging another bot is outside
the authorized synthetic-only test.

Using an owner-approved native test sticker, start the isolated test bot
through the launcher with media enabled. Send the sticker once to the
private test group. Check Web K for a sticker bubble, then check that
the matching test history row starts with a sticker marker and gains a
short relevant label. A file or photo marker does not qualify. Stop the
test bot. No personal sticker was used. The default remains disabled.
Automated tests cover native sticker decoding, animated thumbnails,
review, cancellation, negative caching and same-chat deduplication.

## Exit rule for review rounds

The plan ends after two consecutive review rounds without a material gap.
No round has been clean yet. Most findings concern replayed updates or a
storage failure at a specific moment, which Go does not handle either.
Round 3 also found two defects in ordinary use, AUDIT-45 and AUDIT-46. Both
came from Rust-only protections rather than from missing Go behavior.
Decide whether to require two clean rounds or to replace them with ordinary
use and live checks on the final build.

## Compatibility checks before cutover

A read-only review on 2026-12-25 found no configuration blocker for the
target reviewed then. No setting changed and no secret was displayed.
Repeat these checks if the configuration or network changes.

1. Assess whether silent network loss could leave a dead Redis connection
   open for minutes. Rehearse recovery in isolation.
2. Redis restart with unchanged credentials allows recovery without a bot
   restart. Plan a bot restart if the Redis password changes.
3. Verify that Rust accepts the effective database URL, name and options.
4. Check the intake mode against the polling limits in ADR 0002.

On 2026-12-25 the full gate and container exercise passed with the target
image digests in disposable containers. The release image also accepted a
read-only, schema-only export in isolation with table creation disabled
and left the structure unchanged. Repeat the schema check if Go or the
tables change before the switch.

## Departure from a large group

Private automatic recaps now require current membership (AUDIT-55). A live
check with one member and one service account outside the group passed. A
real departure needs a second account. Have it subscribe in a private test
group, leave, and confirm that the next scheduled recap does not arrive.

Telegram guarantees this lookup only for administrators. If the bot loses
that role in a group that hides its members, every lookup may fail and all
private recaps of the group would stop with only a log warning. Go would
keep sending. Check this once with the test bot.
