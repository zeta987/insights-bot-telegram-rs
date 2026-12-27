//! Go internal/models/chathistories/chat_histories.go, private_forwarded.go and recap_reuse.go.
mod support;

use insights_bot_telegram_rs::db::{
    codec,
    models::TokenUsage,
    recap_logs::{self, RecapMetadata},
};
use support::persistence::for_each_database;

#[tokio::test]
async fn group_preserves_snapshot_range_and_reuse_count_while_private_sets_only_language() {
    for_each_database(async |_fixture,db| {
        let metadata=RecapMetadata {
            language:"zh-TW",first_message_id:4_000_000_000,last_message_id:5_000_000_000,
            reused_recap_count:3,created_at:Some(1_650_123_456_789),
        };
        let id=recap_logs::create_group_recap_at(&db,42,"in","out",TokenUsage {prompt_tokens: 3, completion_tokens: 4, total_tokens: 7},"mx",metadata).await.unwrap();
        let result=sqlx::query(
            "SELECT language,CAST(first_message_id AS TEXT),CAST(last_message_id AS TEXT),CAST(reused_recap_count AS TEXT),CAST(created_at AS TEXT),CAST(updated_at AS TEXT) FROM log_chat_histories_recaps WHERE CAST(id AS TEXT)=$1"
        ).bind(id).fetch_one(&db.pool).await.unwrap();
        assert_eq!(codec::text_at(&result,0).unwrap(),"zh-TW");
        assert_eq!(codec::i64_at(&result,1).unwrap(),4_000_000_000);
        assert_eq!(codec::i64_at(&result,2).unwrap(),5_000_000_000);
        assert_eq!(codec::i64_at(&result,3).unwrap(),3);
        assert_eq!(codec::i64_at(&result,4).unwrap(),1_650_123_456_789);
        assert!(codec::i64_at(&result,5).unwrap()>1_650_123_456_789);

        recap_logs::create_private_forwarded_recap_in(&db,43,"in","out",TokenUsage {prompt_tokens: 3, completion_tokens: 4, total_tokens: 7},"zh-CN").await.unwrap();
        let language:String=sqlx::query_scalar("SELECT language FROM log_chat_histories_recaps WHERE chat_id=43 AND first_message_id=0 AND last_message_id=0 AND reused_recap_count=0 AND model_name=''").fetch_one(&db.pool).await.unwrap();
        assert_eq!(language,"zh-CN");
    }).await;
}
