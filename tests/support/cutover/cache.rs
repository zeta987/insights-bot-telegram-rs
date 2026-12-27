//! Exact, redacted Redis comparisons for the isolated DB 14 handoff.

use std::fmt;

use insights_bot_telegram_rs::{
    redis::{
        keys::{self, StartContextDomain},
        media::media_key,
    },
    services::autorecap_queue::{encode_auto_recap_member, next_auto_recap_at_ms},
};
use redis::{Client, ConnectionAddr};
use uuid::Uuid;

const A: i64 = -1_000_000_009_101;
const B: i64 = -1_000_000_009_102;
const MIGRATED: i64 = -1_000_000_009_103;
const SECOND_MOVE: i64 = -1_000_000_009_104;
const OWNER: &str = "rs/cutover/owner";
const CALLBACK: &str =
    r#"{"language":"zh-TW","chatId":-1000000009101,"fromId":701,"panel":"configure"}"#;
const CONTEXT: &str = r#"{"chat_id":-1000000009101,"chat_title":"Port A"}"#;

fn callback_key() -> String {
    keys::callback_payload_key(
        keys::ROUTE_CONFIGURE_LANGUAGE,
        &keys::callback_action_hash(CALLBACK),
    )
}

fn owned_keys() -> Vec<(String, &'static str)> {
    let mut keys = vec![
        (keys::chat_migration_key(MIGRATED), "string"),
        (keys::chat_migration_key(SECOND_MOVE), "string"),
        (keys::moved_to_key(-9104), "string"),
        (keys::edit_stamp_key(A, 101), "string"),
        (keys::AUTO_RECAP_QUEUE_KEY.to_owned(), "zset"),
        (keys::delete_later_key(701), "list"),
        (keys::manual_recap_rate_key(A), "string"),
        (media_key(A, "photo", "port-fixture"), "string"),
        (callback_key(), "string"),
    ];
    for actor in [701, 702] {
        keys.push((keys::forwarded_control_key(actor), "string"));
        keys.push((keys::forwarded_batch_key(actor), "zset"));
    }
    for domain in [
        StartContextDomain::PrivateSubscription,
        StartContextDomain::SubscribeRecap,
    ] {
        keys.push((domain.key(&domain.token(A)), "string"));
    }
    keys
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot(Vec<Entry>);

#[derive(Clone)]
struct Entry {
    key: String,
    kind: String,
    expires: i64,
    remaining: i64,
    // GET, LRANGE, or alternating raw member and score from ZRANGE WITHSCORES.
    values: Vec<Vec<u8>>,
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Redis entry [redacted]")
    }
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        // Remaining time is checked against Redis TIME on each read.
        self.key == other.key
            && self.kind == other.kind
            && self.expires == other.expires
            && self.values == other.values
    }
}
impl Eq for Entry {}

/// No expiry or Drop release. A failed run must retain its ownership marker
/// and data for inspection, including after the last connection closes.
#[derive(Clone)]
pub struct Lease {
    client: Client,
    owner: Uuid,
}

async fn connection(client: &Client) -> redis::aio::MultiplexedConnection {
    let info = client.get_connection_info();
    assert!(matches!(info.addr(), ConnectionAddr::Tcp(host, port)
        if host == "127.0.0.1" && !matches!(*port, 0 | 5432 | 6379)));
    assert_eq!(
        info.redis_settings().db(),
        14,
        "cutover requires dedicated DB 14"
    );
    client
        .get_multiplexed_async_connection()
        .await
        .unwrap_or_else(|_| panic!("isolated cutover Redis unavailable"))
}

pub async fn acquire(client: &Client) -> Option<Lease> {
    let owner = Uuid::new_v4();
    let mut conn = connection(client).await;
    let acquired: i64 = redis::cmd("EVAL")
        .arg("if redis.call('DBSIZE') ~= 0 then return 0 end redis.call('SET', KEYS[1], ARGV[1]) return 1")
        .arg(1)
        .arg(OWNER)
        .arg(owner.as_bytes().as_slice())
        .query_async(&mut conn)
        .await
        .unwrap_or_else(|_| panic!("cutover ownership check failed"));
    (acquired == 1).then(|| Lease {
        client: client.clone(),
        owner,
    })
}

// Check all names and types before reading even one value. DBSIZE plus a
// count of the exact allowlist avoids fetching unrelated names or bytes.
// For cleanup, compare the entire snapshot before issuing any DEL in the
// same script. Natural PTTL drift never authorizes a changed expiration.
const SNAPSHOT: &str = r"
if redis.call('TYPE', KEYS[1]).ok ~= 'string'
    or redis.call('PTTL', KEYS[1]) ~= -1
    or redis.call('GET', KEYS[1]) ~= ARGV[1] then return false end
local present = {}
for i = 2, #KEYS do
    local key = KEYS[i]
    local kind = redis.call('TYPE', key).ok
    if kind ~= 'none' then
        if kind ~= ARGV[i] then return redis.error_reply('unexpected fixture type') end
        present[#present+1] = i
    end
end
if #present + 1 ~= redis.call('DBSIZE') then return redis.error_reply('unexpected fixture keys') end
local pos = #KEYS + 1
local cleanup = ARGV[pos] ~= nil
if cleanup and tonumber(ARGV[pos]) ~= #present then return redis.error_reply('changed key count') end
pos = pos + 1
local time = redis.call('TIME')
local now = tonumber(time[1]) * 1000 + math.floor(tonumber(time[2]) / 1000)
local rows = {}
for _, i in ipairs(present) do
    local key, kind = KEYS[i], ARGV[i]
    local expiry = redis.call('PEXPIRETIME', key)
    local ttl = redis.call('PTTL', key)
    if not ((expiry == -1 and ttl == -1) or
            (ttl > 0 and math.abs(expiry - ttl - now) <= 1000)) then
        return redis.error_reply('invalid fixture expiry')
    end
    local values
    if kind == 'string' then values = {redis.call('GET', key)}
    elseif kind == 'list' then values = redis.call('LRANGE', key, 0, -1)
    elseif kind == 'zset' then values = redis.call('ZRANGE', key, 0, -1, 'WITHSCORES')
    else return redis.error_reply('unsupported fixture type') end
    if cleanup then
        if ARGV[pos] ~= key or tonumber(ARGV[pos+1]) ~= expiry or tonumber(ARGV[pos+2]) ~= #values then
            return redis.error_reply('changed fixture metadata')
        end
        pos = pos + 3
        for _, value in ipairs(values) do
            if ARGV[pos] ~= value then return redis.error_reply('changed fixture value') end
            pos = pos + 1
        end
    else
        rows[#rows+1] = {key, kind, expiry, ttl, values}
    end
end
if cleanup then
    if pos ~= #ARGV + 1 then return redis.error_reply('invalid cleanup arguments') end
    local remove = {KEYS[1]}
    for _, i in ipairs(present) do remove[#remove+1] = KEYS[i] end
    return {redis.call('DEL', unpack(remove)), rows}
end
return {0, rows}
";

async fn inspect(lease: &Lease, cleanup: Option<&Snapshot>) -> Option<Snapshot> {
    let mut connection = connection(&lease.client).await;
    let owned = owned_keys();
    let mut cmd = redis::cmd("EVAL");
    cmd.arg(SNAPSHOT).arg(owned.len() + 1).arg(OWNER);
    for (key, _) in &owned {
        cmd.arg(key);
    }
    cmd.arg(lease.owner.as_bytes().as_slice());
    for (_, kind) in &owned {
        cmd.arg(*kind);
    }
    if let Some(expected) = cleanup {
        cmd.arg(expected.0.len());
        for entry in &expected.0 {
            cmd.arg(&entry.key)
                .arg(entry.expires)
                .arg(entry.values.len());
            for value in &entry.values {
                cmd.arg(value.as_slice());
            }
        }
    }
    type WireEntry = (String, String, i64, i64, Vec<Vec<u8>>);
    let reply: Option<(usize, Vec<WireEntry>)> = cmd
        .query_async(&mut connection)
        .await
        .unwrap_or_else(|_| panic!("Redis cutover snapshot or guarded cleanup rejected"));
    let (deleted, rows) = reply?;
    assert_eq!(deleted, cleanup.map_or(0, |s| s.0.len() + 1));
    Some(Snapshot(
        rows.into_iter()
            .map(|(key, kind, expires, remaining, values)| Entry {
                key,
                kind,
                expires,
                remaining,
                values,
            })
            .collect(),
    ))
}

pub async fn capture(lease: &Lease) -> Snapshot {
    inspect(lease, None).await.expect("cutover ownership lost")
}

pub async fn cleanup(lease: &Lease, expected: &Snapshot) {
    inspect(lease, Some(expected))
        .await
        .expect("cutover ownership lost before cleanup");
}

pub fn assert_empty(s: &Snapshot) {
    assert!(s.0.is_empty(), "cutover database is not empty");
}

/// Use independent connections for the contender and both owner checks.
pub async fn check_exclusion(lease: &Lease) {
    let before = capture(lease).await;
    assert!(
        acquire(&lease.client).await.is_none(),
        "a second owner was admitted"
    );
    let stranger = Lease {
        client: lease.client.clone(),
        owner: Uuid::new_v4(),
    };
    assert!(
        inspect(&stranger, None).await.is_none(),
        "foreign snapshot admitted"
    );
    assert!(
        inspect(&stranger, Some(&before)).await.is_none(),
        "foreign cleanup admitted"
    );
    assert!(
        acquire(&lease.client).await.is_none(),
        "reconnect took ownership"
    );
    assert_preserved(&before, &capture(lease).await);
}

#[test]
fn initial_redis_contract_rejects_permanent_callback_wrong_list_and_changed_content() {
    let now = 1_700_000_000_000;
    let mut sample = Entry {
        key: callback_key(),
        kind: "string".into(),
        values: vec![CALLBACK.as_bytes().to_vec()],
        expires: now + 86_400_000,
        remaining: 86_400_000,
    };
    assert!(initial_value(&sample, CALLBACK, 86_400, now, now));
    sample.expires = -1;
    sample.remaining = -1;
    assert!(!initial_value(&sample, CALLBACK, 86_400, now, now));
    sample.expires = now + 43_200_000;
    sample.remaining = 43_200_000;
    assert!(!initial_value(&sample, CALLBACK, 86_400, now, now));
    sample.expires = now + 86_400_000;
    sample.remaining = 86_400_000;
    sample.values[0].push(b' ');
    assert!(!initial_value(&sample, CALLBACK, 86_400, now, now));
    sample.key = keys::delete_later_key(701);
    sample.kind = "list".into();
    sample.values = vec![keys::delete_later_member(A, 501).into_bytes()];
    let expected = keys::delete_later_member(A, 502);
    assert!(!initial_value(&sample, &expected, 86_400, now, now));
    sample.values = vec![expected.as_bytes().to_vec()];
    assert!(initial_value(&sample, &expected, 86_400, now, now));
    sample.values.push(expected.as_bytes().to_vec());
    assert!(!initial_value(&sample, &expected, 86_400, now, now));
}

fn entry<'a>(s: &'a Snapshot, key: &str) -> &'a Entry {
    s.0.iter()
        .find(|item| item.key == key)
        .expect("required cutover key missing")
}

fn initial_expiry(item: &Entry, ttl_s: i64, first_ms: i64, last_ms: i64) -> bool {
    let ttl_ms = ttl_s * 1000;
    (1..=ttl_ms).contains(&item.remaining)
        && (first_ms - 1000 + ttl_ms..=last_ms + 1000 + ttl_ms).contains(&item.expires)
}

fn initial_value(item: &Entry, value: &str, ttl_s: i64, first_ms: i64, last_ms: i64) -> bool {
    item.values.len() == 1
        && item.values[0] == value.as_bytes()
        && initial_expiry(item, ttl_s, first_ms, last_ms)
}

/// Check the first complete fixture independently of all later equality
/// checks. A missing TTL or an incorrect initial value must not become the
/// accepted baseline simply because it survives the handoff unchanged.
pub fn assert_initial(s: &Snapshot, first_ms: i64, last_ms: i64) {
    assert!(first_ms > 0 && first_ms <= last_ms);
    assert_eq!(s.0.len(), 15);
    let check = |key: String, value: &str, ttl: i64| {
        assert!(
            initial_value(entry(s, &key), value, ttl, first_ms, last_ms),
            "invalid initial Redis contents or deadline"
        );
    };
    check(callback_key(), CALLBACK, 86_400);
    for domain in [
        StartContextDomain::PrivateSubscription,
        StartContextDomain::SubscribeRecap,
    ] {
        check(domain.key(&domain.token(A)), CONTEXT, 86_400);
    }
    check(keys::delete_later_key(701), "-1000000009101;502", 86_400);
    check(keys::manual_recap_rate_key(A), "1", 900);
    check(
        media_key(A, "photo", "port-fixture"),
        "Harbor view",
        14 * 86_400,
    );
    check(
        keys::chat_migration_key(MIGRATED),
        r#"{"from_chat_id":-9103,"migrated_at_ms":1700000000000}"#,
        30 * 86_400,
    );
    check(
        keys::chat_migration_key(SECOND_MOVE),
        r#"{"from_chat_id":-9104,"migrated_at_ms":1700000010000}"#,
        30 * 86_400,
    );
    check(keys::moved_to_key(-9104), "-1000000009104", 30 * 86_400);
    assert_eq!(
        entry(s, &keys::chat_migration_key(SECOND_MOVE)).expires,
        entry(s, &keys::moved_to_key(-9104)).expires
    );

    let stamp_key = keys::edit_stamp_key(A, 101);
    let stamp: serde_json::Value = serde_json::from_slice(&entry(s, &stamp_key).values[0])
        .unwrap_or_else(|_| panic!("invalid edit receipt"));
    let edited = stamp["edited_at"].as_i64().expect("missing edit time");
    let applied = stamp["applied_at_ms"]
        .as_i64()
        .expect("missing application time");
    assert!((first_ms..=last_ms).contains(&applied));
    assert!((first_ms / 1000..=applied / 1000).contains(&edited));
    check(
        stamp_key,
        &format!(
            r#"{{"edited_at":{edited},"applied_at_ms":{applied},"update_id":2001,"pending":false,"removed":false}}"#
        ),
        2 * 86_400,
    );

    assert_batches(s, "A rust batch", Some("B batch"));
    for (actor, message, name, username, text) in [
        (701, 301, "Ada", "ada", "A rust batch"),
        (702, 302, "Bea", "bea", "B batch"),
    ] {
        check(keys::forwarded_control_key(actor), "1", 7_200);
        let batch = entry(s, &keys::forwarded_batch_key(actor));
        assert!(initial_expiry(batch, 7_200, first_ms, last_ms));
        let seconds = std::str::from_utf8(&batch.values[1])
            .ok()
            .and_then(|score| score.parse::<i64>().ok())
            .expect("invalid batch score")
            / 1000;
        // Both peers backdate their synthetic Telegram messages by two minutes.
        assert!((first_ms / 1000 - 120..=last_ms / 1000 - 120).contains(&seconds));
        let sent = seconds * 1000;
        let expected = format!(
            r#"{{"chat_id":{actor},"chat_type":"private","chat_title":"{name}","message_id":{message},"actor_id":0,"actor_username":"{username}","actor_display_name":"{name}","text":"{text}","chatted_at":{sent}}}"#
        );
        assert!(batch.values[0] == expected.as_bytes());
    }

    // Both rates are four per day. The exact startup interval is separately
    // checked by the caller, whose seed may straddle a UTC slot boundary.
    let queue = entry(s, keys::AUTO_RECAP_QUEUE_KEY);
    let score = [first_ms, last_ms]
        .map(|at| next_auto_recap_at_ms(at, 0, 4))
        .into_iter()
        .find(|ms| {
            queue
                .values
                .get(1)
                .is_some_and(|v| *v == ms.to_string().as_bytes())
        })
        .expect("unexpected initial schedule");
    assert_queue_change(s, s, score, score);
}

fn assert_preserved(before: &Snapshot, after: &Snapshot) {
    assert_eq!(before, after, "cutover changed unrelated Redis state");
    for (old, new) in before.0.iter().zip(&after.0) {
        assert!(new.remaining <= old.remaining, "remaining TTL increased");
    }
}

pub fn assert_only_added(before: &Snapshot, after: &Snapshot, added: &[String]) {
    let mut rest = after.clone();
    rest.0.retain(|item| !added.contains(&item.key));
    assert_eq!(
        rest.0.len() + added.len(),
        after.0.len(),
        "missing or duplicate additions"
    );
    assert_preserved(before, &rest);
}

fn check_batch(s: &Snapshot, actor: i64, text: &str) {
    let id = match actor {
        701 => 301,
        702 => 302,
        _ => panic!("unknown cutover actor"),
    };
    let control = entry(s, &keys::forwarded_control_key(actor));
    let batch = entry(s, &keys::forwarded_batch_key(actor));
    assert!(control.values[0] == b"1", "inactive forwarded control");
    for item in [batch, control] {
        assert!((1..=keys::FORWARDED_SESSION_TTL_SECONDS * 1000).contains(&item.remaining));
    }
    assert_eq!(
        batch.values.len(),
        2,
        "expected one forwarded member and score"
    );
    let member: serde_json::Value = serde_json::from_slice(&batch.values[0])
        .unwrap_or_else(|_| panic!("invalid forwarded member JSON"));
    assert!(member["chat_id"] == actor && member["chat_type"] == "private");
    assert!(member["message_id"] == id && member["text"] == text);
    let score = member["chatted_at"]
        .as_i64()
        .expect("missing message timestamp");
    let now = batch.expires - batch.remaining;
    assert!((now - keys::FORWARDED_SESSION_TTL_SECONDS * 1000..=now + 1000).contains(&score));
    assert!(score % 1000 == 0 && batch.values[1] == score.to_string().as_bytes());
}

pub fn assert_batches(s: &Snapshot, a: &str, b: Option<&str>) {
    check_batch(s, 701, a);
    if let Some(text) = b {
        check_batch(s, 702, text);
    } else {
        assert!(
            s.0.iter()
                .all(|item| item.key != keys::forwarded_control_key(702)
                    && item.key != keys::forwarded_batch_key(702))
        );
    }
    let marker = entry(s, &keys::chat_migration_key(MIGRATED));
    assert!((1..=keys::CHAT_MIGRATION_TTL_SECONDS * 1000).contains(&marker.remaining));
    let migration: serde_json::Value = serde_json::from_slice(&marker.values[0])
        .unwrap_or_else(|_| panic!("invalid migration JSON"));
    assert!(
        migration
            == serde_json::json!({"from_chat_id":-9103,"migrated_at_ms":1_700_000_000_000_i64})
    );
}

pub fn assert_batch_edit(before: &Snapshot, after: &Snapshot, actor: i64, expected: &str) {
    check_batch(after, actor, expected);
    let key = keys::forwarded_batch_key(actor);
    let mut wanted = before.clone();
    let batch = wanted
        .0
        .iter_mut()
        .find(|item| item.key == key)
        .expect("missing original batch");
    assert_eq!(batch.values.len(), 2);
    let original = std::str::from_utf8(&batch.values[0]).expect("invalid forwarded encoding");
    let member: serde_json::Value = serde_json::from_str(original)
        .unwrap_or_else(|_| panic!("invalid original forwarded member"));
    let old = member["text"].as_str().expect("missing original text");
    assert!(old != expected, "the edit did not change the text");
    let old_field = format!(r#""text":{}"#, serde_json::json!(old));
    let new_field = format!(r#""text":{}"#, serde_json::json!(expected));
    assert_eq!(original.matches(&old_field).count(), 1);
    batch.values[0] = original.replacen(&old_field, &new_field, 1).into_bytes();
    assert_preserved(&wanted, after);
}

pub fn assert_queue_change(before: &Snapshot, after: &Snapshot, a_ms: i64, b_ms: i64) {
    let queue = keys::AUTO_RECAP_QUEUE_KEY;
    let a = encode_auto_recap_member(A).into_bytes();
    let b = encode_auto_recap_member(B).into_bytes();
    let mut expected = [(a, a_ms), (b, b_ms)];
    expected.sort_by(|x, y| x.1.cmp(&y.1).then_with(|| x.0.cmp(&y.0)));
    let updated = entry(after, queue);
    assert_eq!(updated.expires, -1);
    assert_eq!(updated.values.len(), 4);
    let (pairs, remainder) = updated.values.as_chunks::<2>();
    assert!(remainder.is_empty(), "unpaired updated queue member");
    for (actual, (member, score)) in pairs.iter().zip(&expected) {
        assert!(actual[0] == *member && actual[1] == score.to_string().as_bytes());
    }
    let mut old = before.clone();
    if let Some(previous) = old.0.iter().find(|item| item.key == queue) {
        assert_eq!(previous.expires, -1);
        let (pairs, remainder) = previous.values.as_chunks::<2>();
        assert!(remainder.is_empty(), "unpaired original queue member");
        for pair in pairs {
            assert!(expected.iter().any(|(member, _)| *member == pair[0]));
        }
    }
    old.0.retain(|item| item.key != queue);
    assert_only_added(&old, after, &[queue.to_owned()]);
}
