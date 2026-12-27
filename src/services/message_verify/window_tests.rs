use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use super::*;
use crate::db::chat_history::RecapWindow;
use crate::db::models::{
    CHAT_TYPE_GROUP, CHAT_TYPE_SUPERGROUP, FROM_PLATFORM_TELEGRAM, TelegramChatHistory,
};
use crate::redis::recap_state::ChatMigration;

const TEST_CHANNEL_ID: i64 = 1_234_567_890;
const TEST_SUPERGROUP_CHAT_ID: i64 = -1_001_234_567_890;
const TEST_BASIC_GROUP_ID: i64 = 77_001;
const TEST_BASIC_GROUP_CHAT_ID: i64 = -77_001;
const TEST_ACCESS_HASH: AccessHash = AccessHash(99_001);
const TEST_MIGRATED_AT_MS: i64 = 1_700_000_000_000;
const TEST_SNAPSHOT_AT_MS: i64 = 1_700_003_600_000;

#[derive(Default)]
struct RpcState {
    deleted: HashSet<i32>,
    ready_delay: Duration,
    ready_err: Option<VerifyError>,
    rpc_delay: Duration,
    message_errs: VecDeque<Option<VerifyError>>,
    ready_calls: usize,
    get_channels_calls: usize,
    channel_batches: Vec<Vec<i32>>,
    basic_batches: Vec<Vec<i32>>,
}

struct FakeRpc {
    channel_id: i64,
    basic_group_id: i64,
    access_hash: AccessHash,
    state: Mutex<RpcState>,
}

impl FakeRpc {
    fn new(deleted: &[i32]) -> Self {
        Self {
            channel_id: TEST_CHANNEL_ID,
            basic_group_id: TEST_BASIC_GROUP_ID,
            access_hash: TEST_ACCESS_HASH,
            state: Mutex::new(RpcState {
                deleted: deleted.iter().copied().collect(),
                ..RpcState::default()
            }),
        }
    }

    fn set_deleted(&self, deleted: &[i32]) {
        self.state.lock().unwrap().deleted = deleted.iter().copied().collect();
    }

    fn set_ready_delay(&self, delay: Duration) {
        self.state.lock().unwrap().ready_delay = delay;
    }

    fn set_ready_err(&self, err: Option<VerifyError>) {
        self.state.lock().unwrap().ready_err = err;
    }

    fn set_rpc_delay(&self, delay: Duration) {
        self.state.lock().unwrap().rpc_delay = delay;
    }

    fn queue_message_errs(&self, errs: Vec<Option<VerifyError>>) {
        self.state.lock().unwrap().message_errs = errs.into();
    }

    fn ready_calls(&self) -> usize {
        self.state.lock().unwrap().ready_calls
    }

    fn get_channels_calls(&self) -> usize {
        self.state.lock().unwrap().get_channels_calls
    }

    fn channel_batches(&self) -> Vec<Vec<i32>> {
        self.state.lock().unwrap().channel_batches.clone()
    }

    fn basic_batches(&self) -> Vec<Vec<i32>> {
        self.state.lock().unwrap().basic_batches.clone()
    }
}

#[async_trait::async_trait]
impl Rpc for FakeRpc {
    async fn ready(&self) -> Result<(), VerifyError> {
        let (delay, err) = {
            let mut state = self.state.lock().unwrap();
            state.ready_calls += 1;
            (state.ready_delay, state.ready_err)
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if let Some(err) = err {
            return Err(err);
        }
        Ok(())
    }

    async fn get_channels(
        &self,
        channel_id: i64,
        _hash: AccessHash,
    ) -> Result<Vec<ChannelInfo>, VerifyError> {
        {
            let mut state = self.state.lock().unwrap();
            state.get_channels_calls += 1;
        }
        if channel_id != self.channel_id {
            return Err(VerifyError::ChannelInvalid);
        }
        Ok(vec![ChannelInfo::Channel {
            id: self.channel_id,
            min: false,
            hash: Some(self.access_hash),
        }])
    }

    async fn get_channel_messages(
        &self,
        channel_id: i64,
        hash: AccessHash,
        ids: &[i32],
    ) -> Result<MessagePage, VerifyError> {
        let (delay, err, deleted) = {
            let mut state = self.state.lock().unwrap();
            state.channel_batches.push(ids.to_vec());
            let err = state.message_errs.pop_front().flatten();
            (state.rpc_delay, err, state.deleted.clone())
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if let Some(err) = err {
            return Err(err);
        }
        if channel_id != self.channel_id || hash != self.access_hash {
            return Err(VerifyError::ChannelInvalid);
        }
        let observed = ids
            .iter()
            .map(|&id| {
                if deleted.contains(&id) {
                    Observed::Empty { id, peer: None }
                } else {
                    Observed::Message(Peer::Channel(channel_id))
                }
            })
            .collect();
        Ok(MessagePage::Messages(observed))
    }

    async fn get_messages(&self, ids: &[i32]) -> Result<MessagePage, VerifyError> {
        let (delay, err, deleted) = {
            let mut state = self.state.lock().unwrap();
            state.basic_batches.push(ids.to_vec());
            let err = state.message_errs.pop_front().flatten();
            (state.rpc_delay, err, state.deleted.clone())
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if let Some(err) = err {
            return Err(err);
        }
        let observed = ids
            .iter()
            .map(|&id| {
                if deleted.contains(&id) {
                    Observed::Empty { id, peer: None }
                } else {
                    Observed::Message(Peer::Basic(self.basic_group_id))
                }
            })
            .collect();
        Ok(MessagePage::Messages(observed))
    }
}

#[derive(Default)]
struct FakeCache {
    hashes: Mutex<HashMap<i64, AccessHash>>,
}

#[async_trait::async_trait]
impl ChannelCache for FakeCache {
    async fn get(&self, channel_id: i64) -> Result<Option<AccessHash>, VerifyError> {
        Ok(self.hashes.lock().unwrap().get(&channel_id).copied())
    }

    async fn put(&self, channel_id: i64, hash: AccessHash) -> Result<(), VerifyError> {
        self.hashes.lock().unwrap().insert(channel_id, hash);
        Ok(())
    }
}

#[derive(Default)]
struct MigrationState {
    markers: HashMap<i64, (i64, i64)>,
    delay: Duration,
    err: Option<VerifyError>,
    calls: Vec<i64>,
}

#[derive(Default)]
struct FakeMigrations {
    state: Mutex<MigrationState>,
}

impl FakeMigrations {
    fn set(&self, chat_id: i64, from_chat_id: i64, migrated_at_ms: i64) {
        self.state
            .lock()
            .unwrap()
            .markers
            .insert(chat_id, (from_chat_id, migrated_at_ms));
    }

    fn set_err(&self, err: Option<VerifyError>) {
        self.state.lock().unwrap().err = err;
    }

    fn set_delay(&self, delay: Duration) {
        self.state.lock().unwrap().delay = delay;
    }

    fn calls(&self) -> Vec<i64> {
        self.state.lock().unwrap().calls.clone()
    }
}

#[async_trait::async_trait]
impl MigrationLookup for FakeMigrations {
    async fn lookup(&self, chat_id: i64) -> Result<Option<ChatMigration>, VerifyError> {
        let (delay, err, entry) = {
            let mut state = self.state.lock().unwrap();
            state.calls.push(chat_id);
            (state.delay, state.err, state.markers.get(&chat_id).copied())
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if let Some(err) = err {
            return Err(err);
        }
        Ok(entry.map(|(from_chat_id, migrated_at_ms)| ChatMigration {
            from_chat_id,
            migrated_at_ms,
        }))
    }
}

struct FakeWindowVerifier {
    result: Mutex<Result<Vec<usize>, VerifyError>>,
    calls: Mutex<usize>,
}

impl FakeWindowVerifier {
    fn returning(result: Result<Vec<usize>, VerifyError>) -> Self {
        Self {
            result: Mutex::new(result),
            calls: Mutex::new(0),
        }
    }

    fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

#[async_trait::async_trait]
impl MessageVerifier for FakeWindowVerifier {
    async fn excluded(
        &self,
        _chat_id: i64,
        _chat_type: &str,
        _rows: &[TelegramChatHistory],
        _deadline: Instant,
    ) -> Result<Vec<usize>, VerifyError> {
        *self.calls.lock().unwrap() += 1;
        self.result.lock().unwrap().clone()
    }
}

struct TestHarness {
    rpc: Arc<FakeRpc>,
    migrations: Arc<FakeMigrations>,
    verifier: Verifier,
}

impl TestHarness {
    fn new(deleted: &[i32]) -> Self {
        let rpc = Arc::new(FakeRpc::new(deleted));
        let cache = Arc::new(FakeCache::default());
        let migrations = Arc::new(FakeMigrations::default());
        let verifier = Verifier::new(rpc.clone(), cache, migrations.clone());
        Self {
            rpc,
            migrations,
            verifier,
        }
    }
}

fn history_row(
    id: &str,
    chat_id: i64,
    chat_type: &str,
    message_id: i64,
    chatted_at: i64,
    text: &str,
) -> TelegramChatHistory {
    TelegramChatHistory {
        id: id.to_owned(),
        chat_id,
        chat_type: chat_type.to_owned(),
        chat_title: "synthetic-group".to_owned(),
        message_id,
        user_id: 1001,
        username: "tester".to_owned(),
        full_name: "Test User".to_owned(),
        text: text.to_owned(),
        replied_to_message_id: 0,
        replied_to_user_id: 0,
        replied_to_full_name: String::new(),
        replied_to_username: String::new(),
        replied_to_text: String::new(),
        replied_to_chat_type: String::new(),
        chatted_at,
        embedded: false,
        from_platform: FROM_PLATFORM_TELEGRAM,
        created_at: chatted_at,
        updated_at: chatted_at,
    }
}

fn assert_window_eq(actual: &RecapWindow, expected: &RecapWindow) {
    assert_eq!(actual.histories, expected.histories);
    assert_eq!(actual.snapshot_at, expected.snapshot_at);
    assert_eq!(actual.dropped_message_ids, expected.dropped_message_ids);
}

#[tokio::test(start_paused = true)]
async fn verifier_filters_sorts_and_deduplicates_checkable_ids() {
    let harness = TestHarness::new(&[10, 30]);
    let ts = TEST_MIGRATED_AT_MS + 10_000;
    let rows = vec![
        history_row(
            "zero",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            0,
            ts,
            "zero",
        ),
        history_row(
            "neg",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            -5,
            ts,
            "neg",
        ),
        history_row(
            "too-large",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            i64::from(i32::MAX) + 1,
            ts,
            "overflow",
        ),
        history_row(
            "dup-30-a",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            30,
            ts,
            "m30a",
        ),
        history_row(
            "max-i32",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            i64::from(i32::MAX),
            ts,
            "max",
        ),
        history_row(
            "msg-10",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            10,
            ts,
            "m10",
        ),
        history_row(
            "other-chat-10",
            TEST_SUPERGROUP_CHAT_ID + 1,
            CHAT_TYPE_SUPERGROUP,
            10,
            ts,
            "foreign",
        ),
        history_row(
            "dup-30-b",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            30,
            ts,
            "m30b",
        ),
        history_row(
            "msg-20",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            20,
            ts,
            "m20",
        ),
    ];

    let excluded = harness
        .verifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &rows,
            Instant::now() + Duration::from_secs(30),
        )
        .await
        .expect("verification should succeed");

    // Excluded indices must preserve original row order and skip other chats and invalid IDs.
    assert_eq!(excluded, vec![3, 5, 7]);
    assert_eq!(
        harness.rpc.channel_batches(),
        vec![vec![10, 20, 30, i32::MAX]]
    );
    assert_eq!(harness.rpc.ready_calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn verifier_skips_empty_non_group_and_uncheckable_rows_without_calls() {
    let harness = TestHarness::new(&[1, 2]);
    let deadline = Instant::now() + Duration::from_secs(30);
    let ts = TEST_MIGRATED_AT_MS + 10_000;

    // Empty row slice.
    let excluded = harness
        .verifier
        .excluded(TEST_SUPERGROUP_CHAT_ID, CHAT_TYPE_SUPERGROUP, &[], deadline)
        .await
        .unwrap();
    assert!(excluded.is_empty());

    // Private chats, channels, and unrecognized chat types are never verified.
    let sample = vec![history_row(
        "p1",
        TEST_SUPERGROUP_CHAT_ID,
        "private",
        1,
        ts,
        "private-or-channel",
    )];
    for chat_type in ["private", "channel", "unknown"] {
        let excluded = harness
            .verifier
            .excluded(TEST_SUPERGROUP_CHAT_ID, chat_type, &sample, deadline)
            .await
            .unwrap();
        assert!(
            excluded.is_empty(),
            "chat_type {chat_type} should be skipped"
        );
    }

    // Only foreign-chat rows or uncheckable message IDs need no migration or RPC calls.
    let uncheckable = vec![
        history_row(
            "foreign",
            TEST_SUPERGROUP_CHAT_ID + 1,
            CHAT_TYPE_SUPERGROUP,
            1,
            ts,
            "other",
        ),
        history_row(
            "zero",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            0,
            ts,
            "zero",
        ),
        history_row(
            "neg",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            -9,
            ts,
            "neg",
        ),
        history_row(
            "over",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            i64::from(i32::MAX) + 1,
            ts,
            "over",
        ),
    ];
    let excluded = harness
        .verifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &uncheckable,
            deadline,
        )
        .await
        .unwrap();
    assert!(excluded.is_empty());

    assert!(harness.migrations.calls().is_empty());
    assert_eq!(harness.rpc.ready_calls(), 0);
    assert_eq!(harness.rpc.get_channels_calls(), 0);
    assert!(harness.rpc.channel_batches().is_empty());
    assert!(harness.rpc.basic_batches().is_empty());
}

#[tokio::test(start_paused = true)]
async fn disabled_verifier_and_none_keep_window_unchanged() {
    let ts = TEST_MIGRATED_AT_MS + 10_000;
    let rows = vec![
        history_row(
            "r1",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            1,
            ts,
            "one",
        ),
        history_row(
            "r2",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            2,
            ts,
            "two",
        ),
    ];
    let excluded = DisabledVerifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &rows,
            Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();
    assert!(excluded.is_empty());

    let original = RecapWindow {
        histories: rows,
        snapshot_at: TEST_SNAPSHOT_AT_MS,
        dropped_message_ids: vec![9],
    };

    let mut via_disabled = original.clone();
    verify_window(
        Some(&DisabledVerifier),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut via_disabled,
        Duration::from_secs(30),
    )
    .await;
    assert_window_eq(&via_disabled, &original);

    let mut via_none = original.clone();
    verify_window(
        None,
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut via_none,
        Duration::from_secs(30),
    )
    .await;
    assert_window_eq(&via_none, &original);

    // An empty window does not invoke the verifier at all.
    let counting = FakeWindowVerifier::returning(Ok(vec![0]));
    let empty_original = RecapWindow {
        histories: Vec::new(),
        snapshot_at: TEST_SNAPSHOT_AT_MS,
        dropped_message_ids: vec![4],
    };
    let mut empty_window = empty_original.clone();
    verify_window(
        Some(&counting),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut empty_window,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(counting.calls(), 0);
    assert_window_eq(&empty_window, &empty_original);
}

#[tokio::test(start_paused = true)]
async fn verifier_basic_group_excludes_only_checked_chat_and_skips_migration_lookup() {
    let harness = TestHarness::new(&[7]);
    // Basic groups have no upgrade marker, so a failing migration lookup must not affect them.
    harness.migrations.set_err(Some(VerifyError::Unavailable));

    let ts = TEST_MIGRATED_AT_MS + 10_000;
    let other_group_chat_id = TEST_BASIC_GROUP_CHAT_ID - 1;
    let rows = vec![
        history_row(
            "b6",
            TEST_BASIC_GROUP_CHAT_ID,
            CHAT_TYPE_GROUP,
            6,
            ts,
            "six",
        ),
        history_row(
            "b7",
            TEST_BASIC_GROUP_CHAT_ID,
            CHAT_TYPE_GROUP,
            7,
            ts,
            "seven",
        ),
        history_row(
            "b8",
            TEST_BASIC_GROUP_CHAT_ID,
            CHAT_TYPE_GROUP,
            8,
            ts,
            "eight",
        ),
        history_row(
            "other-b7",
            other_group_chat_id,
            CHAT_TYPE_GROUP,
            7,
            ts,
            "other-seven",
        ),
    ];

    let excluded = harness
        .verifier
        .excluded(
            TEST_BASIC_GROUP_CHAT_ID,
            CHAT_TYPE_GROUP,
            &rows,
            Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();

    assert_eq!(excluded, vec![1]);
    assert!(harness.migrations.calls().is_empty());
    assert_eq!(harness.rpc.get_channels_calls(), 0);
    assert_eq!(harness.rpc.basic_batches(), vec![vec![6, 7, 8]]);
}

#[tokio::test(start_paused = true)]
async fn verifier_supergroup_respects_migration_cutoff_and_skips_rpc_when_all_carried_over() {
    let harness = TestHarness::new(&[2, 900, 901]);
    harness.migrations.set(
        TEST_SUPERGROUP_CHAT_ID,
        TEST_BASIC_GROUP_CHAT_ID,
        TEST_MIGRATED_AT_MS,
    );
    let deadline = Instant::now() + Duration::from_secs(30);

    // Rows at or before migrated_at_ms were carried over and must stay unchecked even when
    // sharing message ID 2 with a deleted post-migration row.
    let rows = vec![
        history_row(
            "c-2",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            2,
            TEST_MIGRATED_AT_MS - 60_000,
            "carried-2",
        ),
        history_row(
            "c-900",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            900,
            TEST_MIGRATED_AT_MS - 1,
            "carried-900",
        ),
        history_row(
            "c-901",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            901,
            TEST_MIGRATED_AT_MS,
            "at-cutoff",
        ),
        history_row(
            "p-2",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            2,
            TEST_MIGRATED_AT_MS + 1,
            "post-2",
        ),
        history_row(
            "p-3",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            3,
            TEST_MIGRATED_AT_MS + 60_000,
            "post-3",
        ),
    ];

    let excluded = harness
        .verifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &rows,
            deadline,
        )
        .await
        .unwrap();
    assert_eq!(excluded, vec![3]);
    assert_eq!(harness.rpc.channel_batches(), vec![vec![2, 3]]);

    // When every row is carried over, no channel RPC is issued.
    let only_carried = TestHarness::new(&[900, 901]);
    only_carried.migrations.set(
        TEST_SUPERGROUP_CHAT_ID,
        TEST_BASIC_GROUP_CHAT_ID,
        TEST_MIGRATED_AT_MS,
    );
    let carried_rows = vec![
        history_row(
            "c-900",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            900,
            TEST_MIGRATED_AT_MS - 1,
            "carried-900",
        ),
        history_row(
            "c-901",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            901,
            TEST_MIGRATED_AT_MS,
            "at-cutoff",
        ),
    ];
    let excluded = only_carried
        .verifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &carried_rows,
            deadline,
        )
        .await
        .unwrap();
    assert!(excluded.is_empty());
    assert_eq!(
        only_carried.migrations.calls(),
        vec![TEST_SUPERGROUP_CHAT_ID]
    );
    assert_eq!(only_carried.rpc.get_channels_calls(), 0);
    assert!(only_carried.rpc.channel_batches().is_empty());

    // Without a migration marker, older rows are checked like normal supergroup messages.
    let no_marker = TestHarness::new(&[900]);
    let mixed = vec![
        history_row(
            "old-900",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            900,
            TEST_MIGRATED_AT_MS - 1,
            "old",
        ),
        history_row(
            "new-3",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            3,
            TEST_MIGRATED_AT_MS + 1,
            "new",
        ),
    ];
    let excluded = no_marker
        .verifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &mixed,
            deadline,
        )
        .await
        .unwrap();
    assert_eq!(excluded, vec![0]);
    assert_eq!(no_marker.rpc.channel_batches(), vec![vec![3, 900]]);
}

#[tokio::test(start_paused = true)]
async fn verify_window_excludes_by_row_index_merges_p4_drops_and_can_empty_window() {
    let harness = TestHarness::new(&[3, 5]);
    harness.migrations.set(
        TEST_SUPERGROUP_CHAT_ID,
        TEST_BASIC_GROUP_CHAT_ID,
        TEST_MIGRATED_AT_MS,
    );

    let dup3_a = history_row(
        "dup-3-a",
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        3,
        TEST_MIGRATED_AT_MS + 10,
        "m3-a",
    );
    let dup3_b = history_row(
        "dup-3-b",
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        3,
        TEST_MIGRATED_AT_MS + 20,
        "m3-b",
    );
    let carried5 = history_row(
        "carried-5",
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        5,
        TEST_MIGRATED_AT_MS - 10,
        "carried-5",
    );
    let post5 = history_row(
        "post-5",
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        5,
        TEST_MIGRATED_AT_MS + 30,
        "post-5",
    );
    let foreign5 = history_row(
        "foreign-5",
        TEST_SUPERGROUP_CHAT_ID + 1,
        CHAT_TYPE_SUPERGROUP,
        5,
        TEST_MIGRATED_AT_MS + 40,
        "foreign-5",
    );
    let kept6 = history_row(
        "kept-6",
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        6,
        TEST_MIGRATED_AT_MS + 50,
        "kept-6",
    );

    let mut window = RecapWindow {
        histories: vec![
            dup3_a,
            dup3_b,
            carried5.clone(),
            post5,
            foreign5.clone(),
            kept6.clone(),
        ],
        snapshot_at: TEST_SNAPSHOT_AT_MS,
        // Pre-existing P4 dropped IDs (overlapping with 3, while 5 must be added from post5 alone).
        dropped_message_ids: vec![1, 3, 100],
    };

    verify_window(
        Some(&harness.verifier),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut window,
        Duration::from_secs(30),
    )
    .await;

    assert_eq!(window.histories, vec![carried5, foreign5, kept6]);
    assert_eq!(window.snapshot_at, TEST_SNAPSHOT_AT_MS);
    assert_eq!(window.dropped_message_ids, vec![1, 3, 5, 100]);

    // A no-op verification must keep pre-existing P4 dropped IDs intact.
    let noop = FakeWindowVerifier::returning(Ok(Vec::new()));
    let before_noop = window.clone();
    verify_window(
        Some(&noop),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut window,
        Duration::from_secs(30),
    )
    .await;
    assert_window_eq(&window, &before_noop);

    // Excluding every row empties histories while preserving snapshot_at and merged drops.
    let all_deleted = TestHarness::new(&[10, 20]);
    let mut full_drop = RecapWindow {
        histories: vec![
            history_row(
                "d20",
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                20,
                TEST_MIGRATED_AT_MS + 1,
                "m20",
            ),
            history_row(
                "d10",
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                10,
                TEST_MIGRATED_AT_MS + 2,
                "m10",
            ),
        ],
        snapshot_at: TEST_SNAPSHOT_AT_MS,
        dropped_message_ids: vec![2, 15],
    };
    verify_window(
        Some(&all_deleted.verifier),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut full_drop,
        Duration::from_secs(30),
    )
    .await;
    assert!(full_drop.histories.is_empty());
    assert_eq!(full_drop.snapshot_at, TEST_SNAPSHOT_AT_MS);
    assert_eq!(full_drop.dropped_message_ids, vec![2, 10, 15, 20]);
}

#[tokio::test(start_paused = true)]
async fn verify_window_only_filters_current_window_without_mutating_backing_rows() {
    let harness = TestHarness::new(&[395]);
    let ts = TEST_MIGRATED_AT_MS + 10_000;
    let stored_rows = vec![
        history_row(
            "m394",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            394,
            ts,
            "keep-394",
        ),
        history_row(
            "m395",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            395,
            ts + 1,
            "transient-395",
        ),
        history_row(
            "m396",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            396,
            ts + 2,
            "keep-396",
        ),
    ];

    let mut first = RecapWindow {
        histories: stored_rows.clone(),
        snapshot_at: TEST_SNAPSHOT_AT_MS,
        dropped_message_ids: Vec::new(),
    };
    verify_window(
        Some(&harness.verifier),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut first,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(
        first.histories,
        vec![stored_rows[0].clone(), stored_rows[2].clone()]
    );
    assert_eq!(first.dropped_message_ids, vec![395]);

    // A later recap reads the unchanged rows and asks Telegram again.
    harness.rpc.set_deleted(&[]);
    let mut second = RecapWindow {
        histories: stored_rows.clone(),
        snapshot_at: TEST_SNAPSHOT_AT_MS + 1_000,
        dropped_message_ids: Vec::new(),
    };
    verify_window(
        Some(&harness.verifier),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut second,
        Duration::from_secs(30),
    )
    .await;
    assert_eq!(second.histories, stored_rows);
    assert!(second.dropped_message_ids.is_empty());
    assert_eq!(
        harness.rpc.channel_batches(),
        vec![vec![394, 395, 396], vec![394, 395, 396]]
    );
}

#[tokio::test(start_paused = true)]
async fn verify_window_logs_failure_and_exclusion_without_private_fields() {
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // A parallel test can register either callsite before this thread does.
    let _other = tracing::Dispatch::new(tracing_subscriber::registry());
    let output = Capture::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let harness = TestHarness::new(&[2]);
    harness
        .rpc
        .queue_message_errs(vec![Some(VerifyError::Unavailable), None]);
    let mut rows = managed_rows(2);
    rows[0].text = "private-message-fixture".into();
    rows[1].text = "42:private-token-fixture".into();
    rows[1].replied_to_text = "private-api-hash-fixture".into();
    let original = RecapWindow {
        histories: rows,
        snapshot_at: TEST_SNAPSHOT_AT_MS,
        dropped_message_ids: vec![],
    };
    let mut window = original.clone();
    for failed in [true, false] {
        verify_window(
            Some(&harness.verifier),
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &mut window,
            Duration::from_secs(30),
        )
        .await;
        if failed {
            assert_window_eq(&window, &original);
        }
    }
    assert_eq!(window.histories, original.histories[..1]);
    assert_eq!(window.dropped_message_ids, [2]);
    assert_eq!(harness.rpc.channel_batches(), [vec![1, 2], vec![1, 2]]);
    let logs = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("deletion check failed, keeping the original recap window"));
    assert!(logs.contains("omitting deleted messages from this recap"));
    for secret in [
        "private-message-fixture",
        "private-token-fixture",
        "private-api-hash-fixture",
        &TEST_ACCESS_HASH.0.to_string(),
    ] {
        assert!(!logs.contains(secret), "private verifier field in logs");
    }
}

#[tokio::test(start_paused = true)]
async fn verify_window_and_verifier_fail_open_preserving_original_window() {
    let ts = TEST_MIGRATED_AT_MS + 10_000;
    let base_window = RecapWindow {
        histories: vec![
            history_row(
                "m1",
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                1,
                ts,
                "one",
            ),
            history_row(
                "m2",
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                2,
                ts + 1,
                "two",
            ),
        ],
        snapshot_at: TEST_SNAPSHOT_AT_MS,
        dropped_message_ids: vec![42],
    };

    // Migration lookup errors fail open without querying message batches.
    for marker_err in [VerifyError::Unavailable, VerifyError::InvalidMarker] {
        let harness = TestHarness::new(&[1]);
        harness.migrations.set_err(Some(marker_err));
        let err = harness
            .verifier
            .excluded(
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                &base_window.histories,
                Instant::now() + Duration::from_secs(30),
            )
            .await
            .unwrap_err();
        assert_eq!(err, marker_err);
        let mut window = base_window.clone();
        verify_window(
            Some(&harness.verifier),
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &mut window,
            Duration::from_secs(30),
        )
        .await;
        assert_window_eq(&window, &base_window);
        assert!(harness.rpc.channel_batches().is_empty());
    }

    // ready() failure fails open without querying channels or messages.
    let ready_fail = TestHarness::new(&[1]);
    ready_fail.rpc.set_ready_err(Some(VerifyError::Unavailable));
    let err = ready_fail
        .verifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &base_window.histories,
            Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap_err();
    assert_eq!(err, VerifyError::Unavailable);
    let mut window = base_window.clone();
    verify_window(
        Some(&ready_fail.verifier),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut window,
        Duration::from_secs(30),
    )
    .await;
    assert_window_eq(&window, &base_window);
    assert_eq!(ready_fail.rpc.get_channels_calls(), 0);
    assert!(ready_fail.rpc.channel_batches().is_empty());

    // Partial results from an earlier batch must be discarded when a later batch fails.
    let partial_fail = TestHarness::new(&[1, 120]);
    partial_fail
        .rpc
        .queue_message_errs(vec![None, Some(VerifyError::Unavailable)]);
    let many_rows: Vec<TelegramChatHistory> = (1..=120)
        .map(|id| {
            history_row(
                &format!("row-{id}"),
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                id,
                ts + id,
                "batch-msg",
            )
        })
        .collect();
    let original_many = RecapWindow {
        histories: many_rows,
        snapshot_at: TEST_SNAPSHOT_AT_MS,
        dropped_message_ids: vec![77],
    };
    let mut many_window = original_many.clone();
    verify_window(
        Some(&partial_fail.verifier),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut many_window,
        Duration::from_secs(30),
    )
    .await;
    assert_window_eq(&many_window, &original_many);
    assert_eq!(partial_fail.rpc.channel_batches().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn verifier_single_budget_covers_ready_migration_and_rpc() {
    let ts = TEST_MIGRATED_AT_MS + 10_000;
    let rows = vec![
        history_row(
            "m1",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            1,
            ts,
            "one",
        ),
        history_row(
            "m2",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            2,
            ts + 1,
            "two",
        ),
    ];

    // All three stages fit within the shared 10s budget (3s + 3s + 3s = 9s).
    let within = TestHarness::new(&[2]);
    within.rpc.set_ready_delay(Duration::from_secs(3));
    within.migrations.set_delay(Duration::from_secs(3));
    within.rpc.set_rpc_delay(Duration::from_secs(3));
    let start = Instant::now();
    let excluded = within
        .verifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &rows,
            start + Duration::from_secs(10),
        )
        .await
        .expect("combined 9s should finish within 10s budget");
    assert_eq!(excluded, vec![1]);
    assert_eq!(start.elapsed(), Duration::from_secs(9));

    // Each stage is shorter than 10s alone, but together (4s + 4s + 4s = 12s) they exceed it.
    let cumulative = TestHarness::new(&[2]);
    cumulative.rpc.set_ready_delay(Duration::from_secs(4));
    cumulative.migrations.set_delay(Duration::from_secs(4));
    cumulative.rpc.set_rpc_delay(Duration::from_secs(4));
    let start = Instant::now();
    let err = cumulative
        .verifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &rows,
            start + Duration::from_secs(10),
        )
        .await
        .unwrap_err();
    assert_eq!(err, VerifyError::Deadline);
    assert_eq!(start.elapsed(), Duration::from_secs(10));

    // A shorter deadline cuts off a slow ready() wait.
    let slow_ready = TestHarness::new(&[2]);
    slow_ready.rpc.set_ready_delay(Duration::from_secs(5));
    let start = Instant::now();
    let err = slow_ready
        .verifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &rows,
            start + Duration::from_secs(2),
        )
        .await
        .unwrap_err();
    assert_eq!(err, VerifyError::Deadline);
    assert_eq!(start.elapsed(), Duration::from_secs(2));

    // A shorter deadline cuts off a slow migration marker lookup.
    let slow_marker = TestHarness::new(&[2]);
    slow_marker.migrations.set_delay(Duration::from_secs(5));
    let start = Instant::now();
    let err = slow_marker
        .verifier
        .excluded(
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            &rows,
            start + Duration::from_secs(2),
        )
        .await
        .unwrap_err();
    assert_eq!(err, VerifyError::Deadline);
    assert_eq!(start.elapsed(), Duration::from_secs(2));
}

#[tokio::test(start_paused = true)]
async fn an_expired_caller_budget_keeps_the_accepted_snapshot() {
    let original = RecapWindow {
        histories: vec![history_row(
            "m",
            TEST_SUPERGROUP_CHAT_ID,
            CHAT_TYPE_SUPERGROUP,
            1,
            TEST_MIGRATED_AT_MS + 1,
            "keep",
        )],
        snapshot_at: TEST_SNAPSHOT_AT_MS,
        dropped_message_ids: vec![7],
    };
    let mut window = original.clone();
    let verifier = FakeWindowVerifier::returning(Ok(vec![0]));
    verify_window(
        Some(&verifier),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut window,
        Duration::ZERO,
    )
    .await;
    assert_window_eq(&window, &original);
    assert_eq!(verifier.calls(), 0);

    let slow_marker = TestHarness::new(&[1]);
    slow_marker.migrations.set_delay(Duration::from_secs(9));
    tokio::join!(
        biased;
        verify_window(Some(&slow_marker.verifier), TEST_SUPERGROUP_CHAT_ID, CHAT_TYPE_SUPERGROUP, &mut window, Duration::from_secs(10)),
        tokio::time::advance(Duration::from_secs(11)),
    );
    assert_window_eq(&window, &original);
    assert_eq!(slow_marker.rpc.ready_calls(), 0);
}

#[tokio::test(start_paused = true)]
async fn verify_window_honors_shorter_budget_and_caps_at_thirty_seconds() {
    let ts = TEST_MIGRATED_AT_MS + 10_000;
    let original = RecapWindow {
        histories: vec![
            history_row(
                "m1",
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                1,
                ts,
                "one",
            ),
            history_row(
                "m2",
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                2,
                ts + 1,
                "two",
            ),
        ],
        snapshot_at: TEST_SNAPSHOT_AT_MS,
        dropped_message_ids: vec![88],
    };

    // Shorter caller budget (4s) bounds combined ready + migration + RPC (2s + 2s + 2s).
    let shorter = TestHarness::new(&[2]);
    shorter.rpc.set_ready_delay(Duration::from_secs(2));
    shorter.migrations.set_delay(Duration::from_secs(2));
    shorter.rpc.set_rpc_delay(Duration::from_secs(2));
    let mut window = original.clone();
    let start = Instant::now();
    verify_window(
        Some(&shorter.verifier),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut window,
        Duration::from_secs(4),
    )
    .await;
    assert_eq!(start.elapsed(), Duration::from_secs(4));
    assert_window_eq(&window, &original);

    // Caller budgets longer than 30s are capped at 30s and fail open.
    let capped = TestHarness::new(&[2]);
    capped.rpc.set_rpc_delay(Duration::from_secs(35));
    let mut window = original.clone();
    let start = Instant::now();
    verify_window(
        Some(&capped.verifier),
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &mut window,
        Duration::from_secs(60),
    )
    .await;
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_secs(30) && elapsed < Duration::from_secs(35),
        "expected 30s cap, got {elapsed:?}"
    );
    assert_window_eq(&window, &original);
}

struct WindowConnector(Mutex<VecDeque<session::Active>>);

#[async_trait::async_trait]
impl session::Connector for WindowConnector {
    async fn connect(&self) -> Result<session::Active, session::Disconnect> {
        self.0
            .lock()
            .unwrap()
            .pop_front()
            .ok_or(session::Disconnect::Transient)
    }

    async fn forget(&self, _: bool) -> Result<(), VerifyError> {
        panic!("the mock never reports a revoked session")
    }
}

fn managed_rows(count: i64) -> Vec<TelegramChatHistory> {
    (1..=count)
        .map(|id| {
            history_row(
                &id.to_string(),
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                id,
                TEST_SNAPSHOT_AT_MS,
                "check",
            )
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn managed_verifier_skips_uncheckable_and_carried_rows_before_waiting_for_a_connection() {
    let migrations = Arc::new(FakeMigrations::default());
    migrations.set(
        TEST_SUPERGROUP_CHAT_ID,
        TEST_BASIC_GROUP_CHAT_ID,
        TEST_MIGRATED_AT_MS,
    );
    let rpc = Arc::new(FakeRpc::new(&[1]));
    let connector = Arc::new(WindowConnector(Mutex::new(VecDeque::from([
        session::Active {
            rpc: rpc.clone(),
            driver: Box::pin(std::future::pending()),
        },
    ]))));
    let verifier = Verifier::managed(
        connector.clone(),
        Arc::new(FakeCache::default()),
        migrations.clone(),
    );
    let mut rows = managed_rows(1);
    rows[0].message_id = 0;
    let start = Instant::now();
    let deadline = start + Duration::from_secs(3);
    assert_eq!(
        verifier
            .excluded(
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                &rows,
                deadline
            )
            .await,
        Ok(vec![])
    );
    assert!(migrations.calls().is_empty());

    rows[0].message_id = 1;
    rows[0].chatted_at = TEST_MIGRATED_AT_MS - 1;
    assert_eq!(
        verifier
            .excluded(
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                &rows,
                deadline
            )
            .await,
        Ok(vec![])
    );
    assert_eq!(migrations.calls(), [TEST_SUPERGROUP_CHAT_ID]);
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(connector.0.lock().unwrap().len(), 1);
    assert_eq!(rpc.get_channels_calls(), 0);
    assert!(rpc.channel_batches().is_empty());
    verifier.stop().await;
}

#[tokio::test(start_paused = true)]
async fn managed_verifier_before_start_obeys_deadline_then_filters_on_first_connection() {
    let migrations = Arc::new(FakeMigrations::default());
    migrations.set_delay(Duration::from_secs(1));
    let rpc = Arc::new(FakeRpc::new(&[2]));
    let connector = Arc::new(WindowConnector(Mutex::new(VecDeque::from([
        session::Active {
            rpc: rpc.clone(),
            driver: Box::pin(std::future::pending()),
        },
    ]))));
    let verifier = Verifier::managed(
        connector,
        Arc::new(FakeCache::default()),
        migrations.clone(),
    );
    let rows = managed_rows(2);
    let deadline = Instant::now() + Duration::from_secs(3);
    assert_eq!(
        verifier
            .excluded(
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                &rows,
                deadline
            )
            .await,
        Err(VerifyError::Deadline)
    );
    assert_eq!(Instant::now(), deadline);
    assert!(rpc.channel_batches().is_empty());

    migrations.set_delay(Duration::ZERO);
    let mut check = verifier.excluded(
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &rows,
        Instant::now() + Duration::from_secs(3),
    );
    assert!(futures::poll!(&mut check).is_pending());
    verifier.start();
    assert_eq!(check.await, Ok(vec![1]));
    assert_eq!(rpc.channel_batches(), [vec![1, 2]]);
    verifier.stop().await;
}

#[tokio::test(start_paused = true)]
async fn managed_verifier_keeps_both_batches_on_the_original_connection_even_after_reconnect() {
    use tokio::sync::oneshot;

    let old = Arc::new(FakeRpc::new(&[1]));
    old.set_rpc_delay(Duration::from_secs(1));
    old.queue_message_errs(vec![None, Some(VerifyError::Unavailable)]);
    let new = Arc::new(FakeRpc::new(&[2]));
    let (connected, initial) = oneshot::channel();
    let (disconnect, disconnected) = oneshot::channel::<()>();
    let (published, replaced) = oneshot::channel();
    let connector = Arc::new(WindowConnector(Mutex::new(VecDeque::from([
        session::Active {
            rpc: old.clone(),
            driver: Box::pin(async move {
                connected.send(()).unwrap();
                disconnected.await.unwrap();
                session::Disconnect::Transient
            }),
        },
        session::Active {
            rpc: new.clone(),
            driver: Box::pin(async move {
                published.send(()).unwrap();
                std::future::pending().await
            }),
        },
    ]))));
    let verifier = Verifier::managed(
        connector,
        Arc::new(FakeCache::default()),
        Arc::new(FakeMigrations::default()),
    );
    verifier.start();
    let rows = managed_rows(101);
    let deadline = Instant::now() + Duration::from_secs(30);
    tokio::time::timeout_at(deadline, initial)
        .await
        .unwrap()
        .unwrap();
    let mut check = verifier.excluded(
        TEST_SUPERGROUP_CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        &rows,
        deadline,
    );
    // Leave the first batch suspended while the background session reconnects.
    assert!(futures::poll!(&mut check).is_pending());
    let first = (1..=100).collect::<Vec<i32>>();
    assert_eq!(old.channel_batches(), std::slice::from_ref(&first));
    disconnect.send(()).unwrap();
    tokio::time::timeout_at(deadline, replaced)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(check.await, Err(VerifyError::Unavailable));
    assert_eq!(old.channel_batches(), [first, vec![101]]);
    assert!(new.channel_batches().is_empty());

    // The old second batch failed after publication. A fresh call still uses the replacement.
    assert_eq!(
        verifier
            .excluded(
                TEST_SUPERGROUP_CHAT_ID,
                CHAT_TYPE_SUPERGROUP,
                &rows[..2],
                deadline
            )
            .await,
        Ok(vec![1])
    );
    assert_eq!(new.channel_batches(), [vec![1, 2]]);
    verifier.stop().await;
}
