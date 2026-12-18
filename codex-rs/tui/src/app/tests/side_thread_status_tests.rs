use super::App;
use super::SideParentStatus;
use super::SideThreadState;
use super::agent_message_delta_notification;
use super::exec_approval_request;
use super::make_test_app;
use super::request_user_input_request;
use super::turn_completed_notification;
use super::turn_started_notification;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use crate::legacy_core::config::PermissionProfileSnapshot;
use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::RequestId as AppServerRequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::TurnStatus;
use codex_config::types::ApprovalsReviewer;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use color_eyre::eyre::Result;
use insta::assert_snapshot;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn side_fork_config_is_ephemeral_and_appends_developer_guardrails() {
    let app = make_test_app().await;
    let original_approval_policy = app.config.permissions.approval_policy.value();
    let original_permission_profile = app.config.permissions.effective_permission_profile();

    let mut fork_config = app.side_fork_config();
    crate::app_server_session::SideChatStorage::Temporary.configure_fork(&mut fork_config);

    assert!(fork_config.ephemeral);
    assert_eq!(
        fork_config.permissions.approval_policy.value(),
        original_approval_policy
    );
    assert_eq!(
        fork_config.permissions.effective_permission_profile(),
        original_permission_profile
    );
    let developer_instructions = fork_config
        .developer_instructions
        .as_deref()
        .expect("side developer instructions");
    assert!(
        developer_instructions.contains("You are in a side conversation, not the main thread.")
    );
    assert!(
        developer_instructions
            .contains("inherited fork history is provided only as reference context")
    );
    assert!(
        developer_instructions.contains(
            "Only instructions submitted after the side-conversation boundary are active"
        )
    );
    assert!(developer_instructions.contains("Do not continue, execute, or complete any task"));
    assert!(
        developer_instructions
            .contains("External tools may be available according to this thread's current")
    );
    assert!(
        developer_instructions
            .contains("Any MCP or external tool calls or outputs visible in the inherited")
    );
    assert!(developer_instructions.contains("non-mutating inspection"));
    assert!(developer_instructions.contains("Do not modify files"));
    assert!(developer_instructions.contains("Do not request escalated permissions"));
    assert!(app.transcript_cells.is_empty());
}

#[tokio::test]
async fn side_fork_config_inherits_parent_thread_runtime_settings() {
    let mut app = make_test_app().await;
    app.config.model = Some("persisted-default-model".to_string());
    app.config.model_reasoning_effort = Some(ReasoningEffortConfig::Low);

    let parent_service_tier = ServiceTier::Fast.request_value();
    let parent_permission_profile = PermissionProfile::workspace_write();
    app.chat_widget.set_model("parent-thread-model");
    app.chat_widget
        .set_reasoning_effort(Some(ReasoningEffortConfig::High));
    app.chat_widget
        .set_service_tier(Some(parent_service_tier.to_string()));
    app.chat_widget
        .set_approval_policy(AskForApproval::OnRequest);
    app.chat_widget
        .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::legacy(
            parent_permission_profile.clone(),
        ))
        .expect("test permission profile should be accepted");
    app.chat_widget
        .set_approvals_reviewer(ApprovalsReviewer::AutoReview);

    let fork_config = app.side_fork_config();

    assert_eq!(
        (
            fork_config.model.as_deref(),
            fork_config.model_reasoning_effort,
            fork_config.service_tier.as_deref(),
            fork_config.permissions.approval_policy.value(),
            fork_config.permissions.permission_profile(),
            fork_config.approvals_reviewer,
        ),
        (
            Some("parent-thread-model"),
            Some(ReasoningEffortConfig::High),
            Some(parent_service_tier),
            AskForApproval::OnRequest.to_core(),
            &parent_permission_profile,
            ApprovalsReviewer::AutoReview,
        )
    );
}

#[tokio::test]
async fn side_start_block_message_allows_replacing_open_side_conversation() {
    let mut app = make_test_app().await;
    assert_eq!(
        app.side_start_block_message(),
        Some("'/side' is unavailable until the main thread is ready.")
    );

    app.primary_thread_id = Some(ThreadId::new());
    assert_eq!(app.side_start_block_message(), None);

    let parent_thread_id = ThreadId::new();
    let side_thread_id = ThreadId::new();
    app.threads
        .side_threads
        .insert(side_thread_id, SideThreadState::new(parent_thread_id));

    app.active_thread_id = Some(parent_thread_id);
    assert_eq!(app.side_start_block_message(), None);

    app.active_thread_id = Some(side_thread_id);
    assert_eq!(
        app.side_start_block_message(),
        Some(
            "A side conversation is already open. Press ctrl + c to return before starting another."
        )
    );

    app.threads.side_threads.remove(&side_thread_id);
    assert_eq!(app.side_start_block_message(), None);
}

#[tokio::test]
async fn side_parent_status_tracks_parent_turn_lifecycle() -> Result<()> {
    let mut app = make_test_app().await;
    let parent_thread_id = ThreadId::new();
    let side_thread_id = ThreadId::new();
    app.primary_thread_id = Some(parent_thread_id);
    app.active_thread_id = Some(side_thread_id);
    app.threads
        .side_threads
        .insert(side_thread_id, SideThreadState::new(parent_thread_id));

    app.enqueue_thread_notification(
        parent_thread_id,
        turn_completed_notification(parent_thread_id, "turn-1", TurnStatus::Completed),
    )
    .await?;
    assert_eq!(
        app.threads
            .side_threads
            .get(&side_thread_id)
            .and_then(|state| state.parent_status),
        Some(SideParentStatus::Finished)
    );

    app.enqueue_thread_notification(
        parent_thread_id,
        turn_started_notification(parent_thread_id, "turn-2"),
    )
    .await?;
    assert_eq!(
        app.threads
            .side_threads
            .get(&side_thread_id)
            .and_then(|state| state.parent_status),
        None
    );

    app.enqueue_thread_notification(
        parent_thread_id,
        turn_completed_notification(parent_thread_id, "turn-2", TurnStatus::Failed),
    )
    .await?;
    assert_eq!(
        app.threads
            .side_threads
            .get(&side_thread_id)
            .and_then(|state| state.parent_status),
        Some(SideParentStatus::Failed)
    );

    Ok(())
}

#[tokio::test]
async fn side_parent_status_prioritizes_input_over_approval() -> Result<()> {
    let mut app = make_test_app().await;
    let parent_thread_id = ThreadId::new();
    let side_thread_id = ThreadId::new();
    app.primary_thread_id = Some(parent_thread_id);
    app.active_thread_id = Some(side_thread_id);
    app.threads
        .side_threads
        .insert(side_thread_id, SideThreadState::new(parent_thread_id));

    app.enqueue_thread_request(
        parent_thread_id,
        exec_approval_request(
            parent_thread_id,
            "turn-approval",
            "call-approval",
            /*approval_id*/ None,
        ),
    )
    .await?;
    assert_eq!(
        app.threads
            .side_threads
            .get(&side_thread_id)
            .and_then(|state| state.parent_status),
        Some(SideParentStatus::NeedsApproval)
    );

    app.enqueue_thread_request(
        parent_thread_id,
        request_user_input_request(parent_thread_id, "turn-input", "call-input"),
    )
    .await?;
    assert_eq!(
        app.threads
            .side_threads
            .get(&side_thread_id)
            .and_then(|state| state.parent_status),
        Some(SideParentStatus::NeedsInput)
    );

    app.enqueue_thread_notification(
        parent_thread_id,
        ServerNotification::ServerRequestResolved(
            codex_app_server_protocol::ServerRequestResolvedNotification {
                thread_id: parent_thread_id.to_string(),
                request_id: AppServerRequestId::Integer(2),
            },
        ),
    )
    .await?;
    assert_eq!(
        app.threads
            .side_threads
            .get(&side_thread_id)
            .and_then(|state| state.parent_status),
        Some(SideParentStatus::NeedsApproval)
    );

    app.enqueue_thread_notification(
        parent_thread_id,
        ServerNotification::ServerRequestResolved(
            codex_app_server_protocol::ServerRequestResolvedNotification {
                thread_id: parent_thread_id.to_string(),
                request_id: AppServerRequestId::Integer(1),
            },
        ),
    )
    .await?;
    assert_eq!(
        app.threads
            .side_threads
            .get(&side_thread_id)
            .and_then(|state| state.parent_status),
        None
    );

    app.enqueue_thread_request(
        parent_thread_id,
        request_user_input_request(parent_thread_id, "turn-eviction", "input-eviction"),
    )
    .await?;
    let chunk = "x".repeat(4 * 1024);
    app.enqueue_thread_notification(
        parent_thread_id,
        agent_message_delta_notification(
            parent_thread_id,
            "turn-eviction",
            "item-eviction",
            &chunk,
        ),
    )
    .await?;
    app.enqueue_thread_request(
        parent_thread_id,
        exec_approval_request(
            parent_thread_id,
            "turn-eviction",
            "approval-eviction",
            /*approval_id*/ None,
        ),
    )
    .await?;

    let side_footer = |app: &App| {
        render_bottom_popup(&app.chat_widget, /*width*/ 120)
            .lines()
            .find_map(|line| {
                line.find("Side from main thread")
                    .map(|start| line[start..].trim().to_string())
            })
            .expect("side conversation footer should be rendered")
    };
    assert_eq!(
        app.threads
            .side_threads
            .get(&side_thread_id)
            .and_then(|state| state.parent_status),
        Some(SideParentStatus::NeedsInput)
    );
    let input_footer = side_footer(&app);

    for _ in 0..64 {
        app.enqueue_thread_notification(
            parent_thread_id,
            agent_message_delta_notification(
                parent_thread_id,
                "turn-eviction",
                "item-eviction",
                &chunk,
            ),
        )
        .await?;
    }
    assert_eq!(
        app.threads
            .side_threads
            .get(&side_thread_id)
            .and_then(|state| state.parent_status),
        Some(SideParentStatus::NeedsApproval)
    );
    let approval_footer = side_footer(&app);
    assert!(
        app.threads
            .thread_event_channels
            .get(&parent_thread_id)
            .expect("parent thread channel should exist")
            .store
            .lock()
            .await
            .has_pending_thread_approvals()
    );

    app.enqueue_thread_notification(
        parent_thread_id,
        agent_message_delta_notification(
            parent_thread_id,
            "turn-eviction",
            "item-eviction",
            &chunk,
        ),
    )
    .await?;
    assert_eq!(
        app.threads
            .side_threads
            .get(&side_thread_id)
            .and_then(|state| state.parent_status),
        None
    );
    let cleared_footer = side_footer(&app);
    assert!(
        !app.threads
            .thread_event_channels
            .get(&parent_thread_id)
            .expect("parent thread channel should exist")
            .store
            .lock()
            .await
            .has_pending_thread_approvals()
    );
    assert_snapshot!(
        format!("{input_footer}\n{approval_footer}\n{cleared_footer}"),
        @"
    Side from main thread · main needs input · ⌃/ to switch · ⌃c to close
    Side from main thread · main needs approval · ⌃/ to switch · ⌃c to close
    Side from main thread · ⌃/ to switch · ⌃c to close
    "
    );

    Ok(())
}
