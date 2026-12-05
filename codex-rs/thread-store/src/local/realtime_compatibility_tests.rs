use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadHistoryMode;
use pretty_assertions::assert_eq;
use tempfile::TempDir;
use uuid::Uuid;

use super::LocalThreadStore;
use super::test_support::test_config;
use super::test_support::write_session_file_with_history_mode;
use crate::ListTimelineParams;

#[tokio::test]
async fn previously_materialized_session_end_receipts_stay_hidden_from_timeline() {
    let home = TempDir::new().unwrap();
    let uuid = Uuid::now_v7();
    let thread_id = codex_protocol::ThreadId::from_string(&uuid.to_string()).unwrap();
    let path = write_session_file_with_history_mode(
        home.path(),
        "2025-01-03T12-00-00",
        uuid,
        ThreadHistoryMode::Paginated,
    )
    .unwrap();
    let config = test_config(home.path());
    let runtime = codex_state::StateRuntime::init(
        config.sqlite.clone(),
        config.default_model_provider_id.clone(),
    )
    .await
    .unwrap();
    let metadata = codex_state::ThreadMetadataBuilder::new(
        thread_id,
        path,
        chrono::Utc::now(),
        SessionSource::Cli,
    )
    .with_history_mode(ThreadHistoryMode::Paginated);
    runtime
        .upsert_thread(&metadata.build(&config.default_model_provider_id))
        .await
        .unwrap();
    let store = LocalThreadStore::new(config, Some(runtime));
    let expected = store
        .list_timeline(ListTimelineParams {
            thread_id,
            cursor: None,
            page_size: 1,
        })
        .await
        .unwrap();
    // Preserve the released projection's discriminator and checkpoint. A serde
    // alias alone cannot keep these already-materialized rows out of SQL paging.
    let receipt = serde_json::json!({
        "id": "saved-input",
        "realtime_session_id": "voice",
        "type": "session_end_input_saved",
        "source_event_ids": [],
        "input_item_id": "input",
        "input": "last words",
    });
    sqlx::query("INSERT INTO thread_realtime_items (thread_id, item_id, rollout_ordinal, created_at_ms, item_type, item_json) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(thread_id.to_string())
        .bind("saved-input")
        .bind(1_i64)
        .bind(1000_i64)
        .bind("session_end_input_saved")
        .bind(receipt.to_string())
        .execute(store.thread_history_db().await.unwrap())
        .await.unwrap();
    let page = store
        .list_timeline(ListTimelineParams {
            thread_id,
            cursor: None,
            page_size: 1,
        })
        .await
        .unwrap();
    assert_eq!(page, expected);
}
