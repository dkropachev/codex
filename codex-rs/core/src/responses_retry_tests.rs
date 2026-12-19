use super::ResponsesStreamRequest;
use super::ResponsesStreamRetryState;
use super::handle_response_stream_error;
use super::log_retry;
use super::should_report_first_websocket_retry;
use crate::realtime_history::RealtimeHistoryState;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::session::tests::make_session_and_context_with_auth_and_config_and_rx;
use codex_analytics::CompactionPhase;
use codex_http_client::RetryAfter;
use codex_login::CodexAuth;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::RetryLimitReachedError;
use codex_protocol::error::UnexpectedResponseError;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::EventMsg;
use http::StatusCode;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing_test::internal::MockWriter;

// Debug builds also notify on short reconnects. Exercise the release decision directly.
#[tokio::test(start_paused = true)]
async fn first_websocket_retry_notice_requires_a_long_server_delay() {
    let limit = |status| {
        CodexErr::RetryLimit(RetryLimitReachedError {
            status,
            request_id: None,
        })
    };
    let delay = Duration::from_secs(10);
    let deadline = RetryAfter::from_delay(delay).expect("valid deadline");
    let err = limit(StatusCode::TOO_MANY_REQUESTS);
    assert!(!should_report_first_websocket_retry(&err, delay));
    let err = err.with_retry_after(deadline);
    assert!(should_report_first_websocket_retry(&err, delay));
    for other in [
        limit(StatusCode::SERVICE_UNAVAILABLE),
        CodexErr::QuotaExceeded,
    ] {
        assert!(!should_report_first_websocket_retry(
            &other.with_retry_after(deadline),
            delay
        ));
    }
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(!should_report_first_websocket_retry(
        &err,
        err.retry_delay(/*retry_count*/ 1).expect("server advice")
    ));
}

#[tokio::test]
async fn capacity_retries_back_off_indefinitely_without_consuming_stream_budget() {
    let (session, turn_context) = make_session_and_context().await;
    let step_context = StepContext::for_test(Arc::new(turn_context));
    let mut client_session = session.services.model_client.new_session();
    let mut retry_state = ResponsesStreamRetryState::default();
    tokio::time::pause();

    for seconds in [10, 20, 40, 80, 160, 300, 300, 300] {
        let start = Instant::now();
        let retry = handle_response_stream_error(
            &mut retry_state,
            CodexErr::ServerOverloaded,
            &mut client_session,
            &session,
            &step_context,
            ResponsesStreamRequest::Sampling,
        );
        tokio::pin!(retry);
        assert!(futures::poll!(&mut retry).is_pending());
        tokio::time::advance(Duration::from_secs(seconds - 1)).await;
        assert!(futures::poll!(&mut retry).is_pending());
        retry.await.expect("capacity retry should remain allowed");
        let elapsed = Instant::now() - start;
        let expected = Duration::from_secs(seconds);
        assert!((expected..=expected + Duration::from_millis(/*millis*/ 1)).contains(&elapsed));
    }
    assert_eq!((retry_state.retries, retry_state.capacity_retries), (0, 8));
}

#[tokio::test]
async fn capacity_retry_advice_stays_within_backoff_bounds() {
    let (session, turn_context) = make_session_and_context().await;
    let step_context = StepContext::for_test(Arc::new(turn_context));
    let mut client_session = session.services.model_client.new_session();
    tokio::time::pause();
    for (advised_seconds, expected_seconds) in [(0, 10), (1, 10), (30, 30), (600, 300)] {
        let mut retry_state = ResponsesStreamRetryState::default();
        let start = Instant::now();
        let advice = RetryAfter::from_delay(Duration::from_secs(advised_seconds))
            .expect("valid retry deadline");
        handle_response_stream_error(
            &mut retry_state,
            CodexErr::ServerOverloaded.with_retry_after(advice),
            &mut client_session,
            &session,
            &step_context,
            ResponsesStreamRequest::RemoteCompactionV2(
                codex_analytics::CompactionPhase::StandaloneTurn,
            ),
        )
        .await
        .expect("capacity retry should remain allowed");
        let elapsed = Instant::now() - start;
        // Tokio rounds timer deadlines up to the next millisecond.
        let expected = Duration::from_secs(expected_seconds);
        assert!((expected..=expected + Duration::from_millis(/*millis*/ 1)).contains(&elapsed));
    }
}

#[tokio::test]
async fn post_turn_capacity_retries_stop_without_disabling_websockets() {
    let (session, turn_context, events) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("test"),
        Vec::new(),
        |config| {
            config.model_provider.supports_websockets = true;
            config.model_provider.stream_max_retries = Some(5);
        },
    )
    .await;
    let step_context = StepContext::for_test(turn_context);
    let mut client_session = session.services.model_client.new_session();
    let mut retry_state = ResponsesStreamRetryState::default();
    let request = ResponsesStreamRequest::RemoteCompactionV2(CompactionPhase::PostTurn);
    assert!(session.services.model_client.responses_websocket_enabled());
    tokio::time::pause();

    for _ in 0..2 {
        let start = Instant::now();
        let advice = RetryAfter::from_delay(Duration::from_secs(/*secs*/ 600))
            .expect("valid retry deadline");
        handle_response_stream_error(
            &mut retry_state,
            CodexErr::ServerOverloaded.with_retry_after(advice),
            &mut client_session,
            &session,
            &step_context,
            request,
        )
        .await
        .expect("post-turn capacity retry should be allowed");
        let elapsed = Instant::now() - start;
        let expected = Duration::from_secs(/*secs*/ 300);
        assert!((expected..=expected + Duration::from_millis(/*millis*/ 1)).contains(&elapsed));
    }

    let error = handle_response_stream_error(
        &mut retry_state,
        CodexErr::ServerOverloaded,
        &mut client_session,
        &session,
        &step_context,
        request,
    )
    .await
    .expect_err("post-turn capacity retry limit");
    assert!(matches!(
        error.details(),
        CodexErrorDetails::ServerOverloaded
    ));
    assert!(session.services.model_client.responses_websocket_enabled());
    let mut retry_errors = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let EventMsg::StreamError(error) = event.msg {
            retry_errors.push(error.codex_error_info);
        }
    }
    assert_eq!(
        retry_errors,
        vec![Some(CodexErrorInfo::ServerOverloaded); 2]
    );
}

#[test_case::test_case(ResponsesStreamRequest::Sampling; "sampling")]
#[test_case::test_case(ResponsesStreamRequest::LocalCompaction(CompactionPhase::PreTurn); "local compaction")]
#[tokio::test]
async fn retry_logs_context_without_provider_details(request: ResponsesStreamRequest) {
    let (_session, turn_context) = make_session_and_context().await;
    let buffer: &'static std::sync::Mutex<Vec<u8>> =
        Box::leak(Box::new(std::sync::Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(MockWriter::new(buffer))
        .finish();
    let _subscriber_guard = tracing::subscriber::set_default(subscriber);

    let err = CodexErr::UnexpectedStatus(UnexpectedResponseError {
        status: StatusCode::BAD_GATEWAY,
        body: "private response body".into(),
        user_message: None,
        url: Some("https://provider.test/responses?api_key=private-key".into()),
        cf_ray: None,
        request_id: None,
        identity_authorization_error: None,
        identity_error_code: None,
    });
    log_retry(
        request,
        &turn_context,
        &err,
        /*retries*/ 2,
        /*max_retries*/ 5,
        Duration::from_secs(1),
    );

    let logs = String::from_utf8(
        buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
    )
    .expect("retry log should be valid utf-8");
    assert!(logs.contains(&format!("request={request:?}")));
    assert!(logs.contains(&format!("turn_id={}", turn_context.sub_id)));
    assert!(logs.contains("retries=2"));
    assert!(logs.contains("max_retries=5"));
    assert!(logs.contains("delay=1s"));
    assert!(logs.contains("error_kind=\"unexpected_status\""));
    assert!(logs.contains("http_status_code=502"));
    assert!(!logs.contains("private-key"));
    assert!(!logs.contains("private response body"));
}

/// Time spent reporting a retry must count toward the server's original deadline.
#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "test holds the event-delivery lock to delay notification while virtual time advances"
)]
async fn stream_retry_preserves_deadline_across_delayed_notification() {
    let (mut session, turn_context) = make_session_and_context().await;
    let step_context = StepContext::for_test(Arc::new(turn_context));
    session.realtime_history = Some(Mutex::new(RealtimeHistoryState::default()));
    let mut client_session = session.services.model_client.new_session();
    // The second retry emits a notification even when release builds hide the first.
    let mut retry_state = ResponsesStreamRetryState {
        retries: 1,
        ..Default::default()
    };

    tokio::time::pause();
    let advice = RetryAfter::from_delay(Duration::from_secs(10)).expect("retry deadline");
    tokio::time::advance(Duration::from_secs(4)).await;

    // Hold the event-delivery lock so reporting the error consumes part of the deadline.
    let history_guard = session.realtime_history.as_ref().unwrap().lock().await;
    let retry = handle_response_stream_error(
        &mut retry_state,
        CodexErr::InternalServerError.with_retry_after(advice),
        &mut client_session,
        &session,
        &step_context,
        ResponsesStreamRequest::Sampling,
    );
    tokio::pin!(retry);
    assert!(futures::poll!(&mut retry).is_pending());
    tokio::time::advance(Duration::from_secs(4)).await;
    drop(history_guard);

    assert!(futures::poll!(&mut retry).is_pending());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(futures::poll!(&mut retry).is_pending());
    retry.await.expect("retry should be allowed");
    // Tokio rounds timer deadlines up to the next millisecond.
    let resumed_at = Instant::now();
    assert!(
        (advice.deadline()..=advice.deadline() + Duration::from_millis(1)).contains(&resumed_at),
        "retry resumed at {resumed_at:?}, expected {advice:?}"
    );
}
