use super::*;
use crate::config::Constrained;
use crate::session::SessionSettingsUpdate;
use crate::session::step_settings::StepSettingsUpdate;
use crate::session::tests::make_session_and_context;
use crate::session::tests::make_session_and_context_with_rx;
use crate::session::tests::submit_steer_only;
use crate::session::thread_settings;
use crate::session::turn_context::TurnContext;
use crate::state::TaskKind;
use crate::tasks::SessionTask;
use crate::tasks::SessionTaskResult;
use codex_features::Feature;
use codex_protocol::AgentPath;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::Settings;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::turn_input::AppServerClientInfo;
type SubmittedTurnInput = codex_protocol::turn_input::TurnInput<ResolvedUserInput>;
use codex_user_input::ResolvedUserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use core_test_support::test_codex::local_selections;
use pretty_assertions::assert_eq;
use test_case::test_case;
use tokio::time::sleep;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Copy)]
struct NeverEndingTask {
    kind: TaskKind,
    listen_to_cancellation_token: bool,
}

#[derive(Clone, Copy)]
enum CompetingStart {
    Shell,
    Workflow,
}

impl SessionTask for NeverEndingTask {
    fn kind(&self) -> TaskKind {
        self.kind
    }

    fn span_name(&self) -> &'static str {
        "session_task.turn_input_test"
    }

    async fn run(
        self: Arc<Self>,
        _session: Arc<Session>,
        _ctx: Arc<TurnContext>,
        _input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> SessionTaskResult {
        if self.listen_to_cancellation_token {
            cancellation_token.cancelled().await;
            return Ok(None);
        }
        loop {
            sleep(std::time::Duration::from_secs(60)).await;
        }
    }
}

fn user_message(text: &str) -> ResponseItem {
    ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

async fn submit_start_only(
    session: &Arc<Session>,
    input: SubmittedTurnInput,
) -> TurnInputSubmission {
    handle(
        session,
        TurnInputRequest::new(input),
        TurnInputMode::StartIfIdle,
        "test-submission".to_string(),
    )
    .await
    .expect("start-only submission should be valid")
}

#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "simulate an in-flight realtime append while checking input admission"
)]
async fn steering_does_not_wait_for_realtime_history() {
    let (mut session, turn_context) = make_session_and_context().await;
    session.realtime_history = Some(tokio::sync::Mutex::new(Default::default()));
    let session = Arc::new(session);
    let turn_context = Arc::new(turn_context);
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: true,
            },
        )
        .await;

    let history = session
        .realtime_history
        .as_ref()
        .expect("realtime history")
        .lock()
        .await;
    for mode in [
        TurnInputMode::StartOrSteer,
        TurnInputMode::Steer {
            expected_turn_id: turn_context.sub_id.clone(),
        },
    ] {
        let submission = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            handle(
                &session,
                TurnInputRequest::user_input(vec![ResolvedUserInput::text(
                    "steer without waiting for persistence".to_string(),
                )]),
                mode,
                "steer-submission".to_string(),
            ),
        )
        .await
        .expect("steering must not wait for the realtime recorder")
        .expect("steering should succeed");
        assert_eq!(
            submission,
            TurnInputSubmission::Steered {
                root_turn_id: turn_context.sub_id.clone(),
                turn_id: turn_context.sub_id.clone()
            }
        );
    }
    drop(history);
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn accepted_input_applies_thread_settings() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let config = session.get_config().await;
    handle(
        &session,
        TurnInputRequest::user_input(vec![ResolvedUserInput::text("hello".to_string())])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_selections(config.cwd.clone()).into_requests()),
                approval_policy: Some(config.permissions.approval_policy.value()),
                approvals_reviewer: Some(codex_config::types::ApprovalsReviewer::AutoReview),
                permission_profile: Some(config.permissions.effective_permission_profile()),
                summary: config.model_reasoning_summary,
                personality: config.personality,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: turn_context.model_info().slug.clone(),
                        reasoning_effort: config.model_reasoning_effort.clone(),
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        TurnInputMode::StartOrSteer,
        "sub-1".to_string(),
    )
    .await
    .expect("submit user turn");

    let state = session.state.lock().await;
    assert_eq!(
        state.session_configuration.step_settings.approvals_reviewer,
        codex_config::types::ApprovalsReviewer::AutoReview
    );
    assert!(
        session.mcp_refresh.is_pending(),
        "server elicitation authority changes must refresh MCP state"
    );
}

#[tokio::test]
async fn start_only_rejects_active_turn_without_injecting() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: true,
            },
        )
        .await;

    let input = SubmittedTurnInput::ResponseItem(user_message("synthetic idle input"));
    let submission = submit_start_only(&session, input).await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NotIdle,
        },
        submission
    );
    assert_eq!(
        Vec::<InputQueueEntry>::new(),
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn rejected_user_idle_start_does_not_apply_app_server_client_info() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: true,
            },
        )
        .await;

    let submission = handle(
        &session,
        TurnInputRequest::user_input(vec![ResolvedUserInput::text(
            "must not mutate active turn".to_string(),
        )])
        .with_app_server_client_info(AppServerClientInfo {
            name: Some("rejected-client".to_string()),
            version: Some("9.9.9".to_string()),
            mcp_elicitations_auto_deny: true,
        }),
        TurnInputMode::StartUserIfIdle,
        "rejected-client-info".to_string(),
    )
    .await
    .expect("busy idle-only start should return typed rejection");
    assert_eq!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NotIdle,
        }
    );
    let client_state = {
        let state = session.state.lock().await;
        (
            state.session_configuration.app_server_client_name.clone(),
            state
                .session_configuration
                .app_server_client_version
                .clone(),
            session.services.mcp_runtime.elicitations_auto_deny(),
        )
    };
    assert_eq!(client_state, (None, None, false));

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn saved_message_wake_checks_the_last_started_turn_during_admission() {
    let (session, _, _rx) = make_session_and_context_with_rx().await;
    *session.active_turn.lock().await = Some(ActiveTurn::default());
    for (last_started, reason) in [
        ("original", NotSubmittedReason::NotIdle),
        ("successor", NotSubmittedReason::Superseded),
    ] {
        session.state.lock().await.last_started_turn_id = Some(last_started.into());
        let result = handle(
            &session,
            TurnInputRequest::user_input(vec![]),
            TurnInputMode::ContinueIfIdle {
                expected_previous_turn_id: "original".into(),
            },
            "wake".into(),
        )
        .await
        .unwrap();
        assert_eq!(result, TurnInputSubmission::NotSubmitted { reason });
    }
}

#[tokio::test]
async fn recovery_rejects_active_turn_without_injecting_or_applying_settings() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    let original_approval_policy = session
        .get_config()
        .await
        .permissions
        .approval_policy
        .value();
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: true,
            },
        )
        .await;

    let submission = handle_recovery(
        &session,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            ..Default::default()
        },
        TurnStartOptions::default(),
        "recovered-turn".to_string(),
    )
    .await
    .expect("recovery should return a typed rejection");

    assert_eq!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NotIdle,
        }
    );
    assert_eq!(
        session
            .get_config()
            .await
            .permissions
            .approval_policy
            .value(),
        original_approval_policy
    );
    assert_eq!(
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0,
        Vec::<InputQueueEntry>::new()
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn start_only_rejects_current_plan_before_validating_settings() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let default_mode = session.collaboration_mode().await;
    {
        let mut state = session.state.lock().await;
        let settings = Arc::make_mut(&mut state.session_configuration.step_settings);
        settings.collaboration_mode.mode = ModeKind::Plan;
        settings.approval_policy = Constrained::allow_only(AskForApproval::OnRequest);
    }
    let desired_settings = session.thread_settings_snapshot().await;
    let invalid_override = ThreadSettingsOverrides {
        collaboration_mode: Some(default_mode.clone()),
        approval_policy: Some(AskForApproval::Never),
        ..Default::default()
    };

    // Current Plan takes precedence even when the request would leave Plan or
    // fail settings validation. Nothing has been reserved or applied yet.
    let submission = handle(
        &session,
        TurnInputRequest::new(SubmittedTurnInput::ResponseItem(user_message(
            "synthetic idle input",
        )))
        .with_thread_settings(invalid_override.clone()),
        TurnInputMode::StartIfIdle,
        "automatic-plan-submission".to_string(),
    )
    .await
    .expect("current Plan must reject before settings validation");
    assert_eq!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PlanMode,
        }
    );
    assert_eq!(session.thread_settings_snapshot().await, desired_settings);
    assert!(session.active_turn.lock().await.is_none());

    session
        .update_settings(SessionSettingsUpdate {
            step_settings: StepSettingsUpdate {
                collaboration_mode: Some(default_mode),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .expect("explicit settings may leave Plan mode");
    let desired_settings = session.thread_settings_snapshot().await;
    let result = handle(
        &session,
        TurnInputRequest::new(SubmittedTurnInput::ResponseItem(user_message(
            "invalid automatic input",
        )))
        .with_thread_settings(invalid_override),
        TurnInputMode::StartIfIdle,
        "invalid-automatic-submission".to_string(),
    )
    .await;
    let error = result.expect_err("invalid automatic settings must be rejected");
    assert!(matches!(
        error.details(),
        CodexErrorDetails::InvalidRequest(_)
    ));
    assert_eq!(session.thread_settings_snapshot().await, desired_settings);
    assert!(session.active_turn.lock().await.is_none());
    assert_eq!(
        Vec::<InputQueueEntry>::new(),
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0
    );
}

#[tokio::test]
async fn prepared_user_updates_merge_with_settings_at_turn_start() {
    for (requested, intervening) in [
        (
            ThreadSettingsOverrides {
                effort: Some(Some(ReasoningEffort::High)),
                ..Default::default()
            },
            ThreadSettingsOverrides {
                model: Some("gpt-5.2".to_string()),
                ..Default::default()
            },
        ),
        (
            ThreadSettingsOverrides {
                model: Some("gpt-5.2".to_string()),
                ..Default::default()
            },
            ThreadSettingsOverrides {
                effort: Some(Some(ReasoningEffort::High)),
                ..Default::default()
            },
        ),
    ] {
        let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
        let initial = CollaborationMode {
            mode: ModeKind::Default,
            settings: Settings {
                model: "gpt-5.4".to_string(),
                reasoning_effort: Some(ReasoningEffort::Low),
                developer_instructions: None,
            },
        };
        session
            .update_settings(thread_settings::prepare_update(
                ThreadSettingsOverrides {
                    collaboration_mode: Some(initial.clone()),
                    ..Default::default()
                },
                &session.services.selected_capability_roots,
            ))
            .await
            .expect("set initial model and effort");
        let prepared =
            PreparedTurnInputSettings::prepare(&session, requested, TurnStartOptions::default())
                .await
                .expect("prepare partial protocol update");
        session
            .update_settings(thread_settings::prepare_update(
                intervening,
                &session.services.selected_capability_roots,
            ))
            .await
            .expect("commit intervening settings");

        let turn_context = prepared
            .apply_started(
                &session,
                "sparse-user-start".to_string(),
                TurnStartKind::User,
            )
            .await
            .expect("apply prepared settings")
            .expect("user start is permitted");
        let expected = initial.with_updates(
            Some("gpt-5.2".to_string()),
            Some(Some(ReasoningEffort::High)),
            /*developer_instructions*/ None,
        );
        assert_eq!(session.collaboration_mode().await, expected);
        assert_eq!(turn_context.collaboration_mode(), expected);
        assert_eq!(
            turn_context.initial_settings.selected_collaboration_mode(),
            &expected
        );
        assert!(Arc::ptr_eq(
            &turn_context.initial_settings.model_info,
            turn_context.model_info(),
        ));
    }
}

#[tokio::test]
async fn automatic_admission_uses_current_candidate_after_plan_preview() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let default_mode = session.collaboration_mode().await;
    let mut plan_mode = default_mode.clone();
    plan_mode.mode = ModeKind::Plan;
    session
        .update_settings(thread_settings::prepare_update(
            ThreadSettingsOverrides {
                collaboration_mode: Some(plan_mode),
                ..Default::default()
            },
            &session.services.selected_capability_roots,
        ))
        .await
        .expect("enter Plan after the initial admission check");
    let prepared = PreparedTurnInputSettings::prepare(
        &session,
        ThreadSettingsOverrides {
            effort: Some(Some(ReasoningEffort::High)),
            ..Default::default()
        },
        TurnStartOptions::default(),
    )
    .await
    .expect("validate the patch while the preview is Plan");
    session
        .update_settings(thread_settings::prepare_update(
            ThreadSettingsOverrides {
                collaboration_mode: Some(default_mode.clone()),
                ..Default::default()
            },
            &session.services.selected_capability_roots,
        ))
        .await
        .expect("leave Plan before atomic admission");

    let turn_context = prepared
        .apply_started(
            &session,
            "automatic-after-plan-preview".to_string(),
            TurnStartKind::Automatic,
        )
        .await
        .expect("automatic admission should succeed")
        .expect("current and proposed modes are both Default");
    let expected = default_mode.with_updates(
        /*model*/ None,
        Some(Some(ReasoningEffort::High)),
        /*developer_instructions*/ None,
    );
    assert_eq!(session.collaboration_mode().await, expected);
    assert_eq!(turn_context.collaboration_mode(), expected);
    assert_eq!(
        turn_context.initial_settings.selected_collaboration_mode(),
        &expected
    );
}

#[tokio::test]
async fn automatic_admission_rechecks_plan_mode_without_committing_sparse_settings() {
    struct ConfigRecorder(Arc<std::sync::Mutex<Vec<(AskForApproval, ApprovalsReviewer)>>>);

    impl codex_extension_api::ConfigContributor<crate::config::Config> for ConfigRecorder {
        fn on_config_changed(
            &self,
            _session_store: &codex_extension_api::ExtensionData,
            _thread_store: &codex_extension_api::ExtensionData,
            _previous_config: &crate::config::Config,
            new_config: &crate::config::Config,
        ) {
            self.0.lock().expect("config records lock").push((
                new_config.permissions.approval_policy.value(),
                new_config.approvals_reviewer,
            ));
        }
    }

    let (mut session, _turn_context, rx) = make_session_and_context_with_rx().await;
    let records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut extensions =
        codex_extension_api::ExtensionRegistryBuilder::<crate::config::Config>::new();
    extensions.config_contributor(Arc::new(ConfigRecorder(Arc::clone(&records))));
    Arc::get_mut(&mut session)
        .expect("unique test session")
        .services
        .extensions = Arc::new(extensions.build());
    {
        let mut state = session.state.lock().await;
        let settings = Arc::make_mut(&mut state.session_configuration.step_settings);
        settings.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        settings.approvals_reviewer = ApprovalsReviewer::User;
    }
    let original_environments = session.services.turn_environments.selections();
    let workspace = tempfile::tempdir().expect("create proposed workspace");
    let proposed_environments = local_selections(
        AbsolutePathBuf::try_from(workspace.path()).expect("absolute workspace path"),
    );
    assert_ne!(original_environments, proposed_environments.environments);
    let default_mode = session.collaboration_mode().await;
    let overrides = ThreadSettingsOverrides {
        model: Some("automatic-model-must-not-be-applied".to_string()),
        service_tier: Some(Some(ServiceTier::Fast.request_value().to_string())),
        environments: Some(proposed_environments.clone().into_requests()),
        approval_policy: Some(AskForApproval::Never),
        approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
        ..Default::default()
    };
    let default_override = ThreadSettingsOverrides {
        collaboration_mode: Some(default_mode.clone()),
        ..overrides.clone()
    };
    let prepared = PreparedTurnInputSettings::prepare(
        &session,
        overrides.clone(),
        TurnStartOptions::default(),
    )
    .await
    .expect("sparse settings should preview successfully");
    let prepared_default =
        PreparedTurnInputSettings::prepare(&session, default_override, TurnStartOptions::default())
            .await
            .expect("Default replacement should preview successfully");

    // Another settings writer changes the effective mode after preview. The
    // sparse patch must not commit in Plan, and a full Default replacement
    // must not let automatic work escape the now-current Plan configuration.
    let mut collaboration_mode = default_mode;
    collaboration_mode.mode = ModeKind::Plan;
    session
        .update_settings(SessionSettingsUpdate {
            step_settings: StepSettingsUpdate {
                collaboration_mode: Some(collaboration_mode),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .expect("Plan mode should be allowed for explicit settings updates");
    let desired_settings = session.thread_settings_snapshot().await;
    records.lock().expect("config records lock").clear();
    // Keep the existing refresh worker from consuming invalidation while the
    // rejection and its positive control inspect MCP's dirty state.
    let _mcp_refresh = session
        .mcp_refresh
        .acquire("test")
        .await
        .expect("acquire MCP refresh gate");
    session.mcp_refresh.take_pending();
    assert!(!session.mcp_refresh.is_pending());

    for (submission_id, prepared) in [
        ("automatic-after-preview", prepared),
        ("automatic-default-after-preview", prepared_default),
    ] {
        let outcome = prepared
            .apply_started(
                &session,
                submission_id.to_string(),
                TurnStartKind::Automatic,
            )
            .await
            .expect("automatic admission should return a typed rejection");
        assert!(outcome.is_none());
        assert_eq!(session.thread_settings_snapshot().await, desired_settings);
        assert!(session.active_turn.lock().await.is_none());
        assert_eq!(
            session.services.turn_environments.selections(),
            original_environments
        );
        assert!(!session.mcp_refresh.is_pending());
        assert_eq!(*records.lock().expect("config records lock"), Vec::new());
        while let Ok(event) = rx.try_recv() {
            assert_ne!(event.id, submission_id);
        }
    }

    assert_eq!(
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0,
        Vec::<InputQueueEntry>::new()
    );

    // The rejected candidate is valid and would have real runtime effects if
    // accepted by an ordinary settings update.
    session
        .update_settings(thread_settings::prepare_update(
            overrides,
            &session.services.selected_capability_roots,
        ))
        .await
        .expect("explicit settings update accepts the same patch");
    assert_eq!(
        session.configured_environment_selections().await,
        proposed_environments.environments
    );
    assert!(session.mcp_refresh.is_pending());
    assert_eq!(
        *records.lock().expect("config records lock"),
        vec![(AskForApproval::Never, ApprovalsReviewer::AutoReview)]
    );
}

#[test_case(TurnStartKind::User; "ordinary constructor")]
#[test_case(TurnStartKind::Automatic; "conditional constructor")]
#[tokio::test]
async fn admission_revalidates_constraints_before_committing(kind: TurnStartKind) {
    let (session, _turn_context, rx) = make_session_and_context_with_rx().await;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).approval_policy =
            Constrained::allow_any(AskForApproval::OnRequest);
    }
    let prepared = PreparedTurnInputSettings::prepare(
        &session,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            service_tier: Some(Some(ServiceTier::Fast.request_value().to_string())),
            ..Default::default()
        },
        TurnStartOptions::default(),
    )
    .await
    .expect("approval-policy edit should initially be valid");

    let approval_policy = Constrained::allow_only(AskForApproval::OnRequest);
    let expected_message = CodexErr::InvalidRequest(
        approval_policy
            .can_set(&AskForApproval::Never)
            .expect_err("new constraint must reject the prepared edit")
            .to_string(),
    )
    .to_string();
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).approval_policy =
            approval_policy;
    }
    let desired_settings = session.thread_settings_snapshot().await;
    let submission_id = "constraints-after-preview";
    let result = prepared
        .apply_started(&session, submission_id.to_string(), kind)
        .await;
    let Err(error) = result else {
        panic!("commit-time constraint failure must return InvalidRequest");
    };
    let CodexErrorDetails::InvalidRequest(message) = error.details() else {
        panic!("unexpected commit-time error: {error}");
    };
    assert_eq!(message, &expected_message);
    let errors: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|event| event.id == submission_id)
        .map(|event| match event.msg {
            EventMsg::Error(error) => error,
            other => panic!("unexpected rejected-turn event: {other:?}"),
        })
        .collect();
    assert_eq!(
        errors,
        vec![ErrorEvent {
            misalignment: None,
            message: expected_message,
            codex_error_info: Some(CodexErrorInfo::BadRequest),
        }]
    );
    assert_eq!(session.thread_settings_snapshot().await, desired_settings);
    assert!(session.active_turn.lock().await.is_none());
    assert_eq!(
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0,
        Vec::<InputQueueEntry>::new()
    );
}

#[tokio::test]
async fn start_only_accepts_user_input_in_plan_mode() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let mut collaboration_mode = session.collaboration_mode().await;
    collaboration_mode.mode = ModeKind::Plan;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).collaboration_mode =
            collaboration_mode;
        state.merge_connector_selection(["calendar".to_string()]);
    }

    let submission = submit_start_only(
        &session,
        SubmittedTurnInput::UserInput {
            content: vec![ResolvedUserInput::text("queued user input".to_string())],
            client_id: Some("queued-user-message".to_string()),
        },
    )
    .await;
    assert!(matches!(submission, TurnInputSubmission::Started { .. }));
    assert!(
        session
            .state
            .lock()
            .await
            .get_connector_selection()
            .is_empty()
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn start_or_steer_clears_connector_selection_when_starting() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    session
        .state
        .lock()
        .await
        .merge_connector_selection(["calendar".to_string()]);

    let submission = handle(
        &session,
        TurnInputRequest::user_input(vec![ResolvedUserInput::text("new user turn".to_string())]),
        TurnInputMode::StartOrSteer,
        "new-user-turn".to_string(),
    )
    .await
    .expect("user turn should start");
    assert!(matches!(submission, TurnInputSubmission::Started { .. }));
    assert!(
        session
            .state
            .lock()
            .await
            .get_connector_selection()
            .is_empty()
    );

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn start_only_rejects_empty_user_input_in_plan_mode() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let mut collaboration_mode = session.collaboration_mode().await;
    collaboration_mode.mode = ModeKind::Plan;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings).collaboration_mode =
            collaboration_mode;
    }

    let submission = submit_start_only(
        &session,
        SubmittedTurnInput::UserInput {
            content: Vec::new(),
            client_id: Some("empty-queued-user-message".to_string()),
        },
    )
    .await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PlanMode,
        },
        submission
    );
    assert!(session.active_turn.lock().await.is_none());
}

#[tokio::test]
async fn start_only_rejects_pending_trigger_turn_without_injecting() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    {
        let mut state = session.state.lock().await;
        Arc::make_mut(&mut state.session_configuration.step_settings)
            .collaboration_mode
            .mode = ModeKind::Plan;
    }
    session
        .input_queue
        .enqueue_mailbox_communication(
            InterAgentCommunication::new(
                AgentPath::root(),
                AgentPath::root(),
                Vec::new(),
                "pending trigger".to_string(),
                /*trigger_turn*/ true,
            )
            .into(),
            Default::default(),
        )
        .await;

    let submission = submit_start_only(
        &session,
        SubmittedTurnInput::ResponseItem(user_message("synthetic idle input")),
    )
    .await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::PendingTriggerTurn,
        },
        submission
    );
    assert!(session.active_turn.lock().await.is_none());
    assert!(session.input_queue.has_trigger_turn_mailbox_items().await);
    assert_eq!(session.collaboration_mode().await.mode, ModeKind::Plan);
}

/// Queue-only agent mail respects stop, Plan mode, and inherited child configuration.
#[test_case(SessionSource::Exec, true, ModeKind::Default; "interrupted_root")]
#[test_case(SessionSource::Exec, false, ModeKind::Plan; "plan_root")]
#[test_case(SessionSource::SubAgent(SubAgentSource::Review), false, ModeKind::Default; "inherited_child_flag")]
#[tokio::test]
async fn agent_message_wake_reservation_preserves_existing_boundaries(
    source: SessionSource,
    interrupted: bool,
    mode: ModeKind,
) {
    let (mut session, _turn_context) = make_session_and_context().await;
    session
        .features
        .enable(Feature::WakeOnAgentMessages)
        .expect("enable agent-message wakes");
    {
        let mut state = session.state.lock().await;
        state.session_configuration.session_source = source;
        Arc::make_mut(&mut state.session_configuration.step_settings)
            .collaboration_mode
            .mode = mode;
    }
    if interrupted {
        session.mark_interrupted();
    }
    let communication = InterAgentCommunication::new(
        AgentPath::try_from("/root/worker").expect("valid worker path"),
        AgentPath::root(),
        Vec::new(),
        "late worker update".to_string(),
        /*trigger_turn*/ false,
    );
    session
        .input_queue
        .enqueue_mailbox_communication(communication.clone().into(), Default::default())
        .await;

    assert!(session.reserve_pending_work_turn().await.is_none());
    assert!(session.active_turn.lock().await.is_none());
    assert_eq!(
        session.input_queue.drain_mailbox_input_items().await.0,
        vec![TurnInput::InterAgentCommunication(communication.into())]
    );
}

#[tokio::test]
async fn steer_only_requires_active_turn() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let submission = submit_steer_only(
        &session,
        vec![ResolvedUserInput::text("steer".to_string())],
        "missing-turn-id",
    )
    .await;

    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NoActiveTurn,
        },
        submission
    );
}

#[tokio::test]
async fn realtime_input_cannot_replace_idle_turn_reservation() {
    let (session, _turn_context, rx) = make_session_and_context_with_rx().await;
    let reserved_turn_state = idle_turn::reserve(&session)
        .await
        .expect("idle turn should be reserved");

    timeout(
        std::time::Duration::from_secs(5),
        session.route_realtime_text_input(
            "realtime input during reservation".to_string(),
            /*media_call_id*/ None,
        ),
    )
    .await
    .expect("realtime routing should reject reservation promptly")
    .expect("realtime routing should not be draining");

    let reservation_state = {
        let active_turn = session.active_turn.lock().await;
        let active_turn = active_turn
            .as_ref()
            .expect("realtime input must preserve reservation");
        (
            active_turn.task.is_none(),
            Arc::ptr_eq(&active_turn.turn_state, &reserved_turn_state),
        )
    };
    assert_eq!(reservation_state, (true, true));
    let event = timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("realtime rejection event should arrive promptly")
        .expect("realtime rejection event");
    let EventMsg::Error(error) = event.msg else {
        panic!("expected realtime rejection error, got: {event:?}");
    };
    assert_eq!(error.message, "failed to submit turn input: NotIdle");
    assert_eq!(error.codex_error_info, Some(CodexErrorInfo::BadRequest));

    idle_turn::clear(&session, &reserved_turn_state).await;
    assert!(session.active_turn.lock().await.is_none());
}

#[tokio::test]
async fn explicit_user_turn_can_reserve_with_trigger_mail_pending() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let communication = InterAgentCommunication::new(
        AgentPath::try_from("/root/worker").expect("valid agent path"),
        AgentPath::root(),
        Vec::new(),
        "mail for the user turn".to_string(),
        /*trigger_turn*/ true,
    );
    session
        .input_queue
        .enqueue_mailbox_communication(communication.into(), Default::default())
        .await;

    let reservation = idle_turn::reserve_for_user_turn(&session)
        .await
        .expect("explicit user turn should accept pending trigger mail");
    assert!(session.input_queue.has_trigger_turn_mailbox_items().await);
    idle_turn::clear(&session, &reservation).await;
}

#[tokio::test]
async fn compact_task_keeps_trigger_mail_arriving_after_reservation() {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    idle_turn::reserve(&session)
        .await
        .expect("idle compact turn should reserve the thread");
    let communication = InterAgentCommunication::new(
        AgentPath::try_from("/root/worker").expect("valid agent path"),
        AgentPath::root(),
        Vec::new(),
        "mail after compact reservation".to_string(),
        /*trigger_turn*/ true,
    );
    session
        .input_queue
        .enqueue_mailbox_communication(communication.into(), Default::default())
        .await;
    let turn_context = session
        .new_turn_with_default_settings("compact-turn".to_string(), Default::default())
        .await;
    session
        .start_task(
            turn_context,
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Compact,
                listen_to_cancellation_token: false,
            },
        )
        .await;

    assert!(session.input_queue.has_trigger_turn_mailbox_items().await);
    session.abort_all_tasks(TurnAbortReason::Replaced).await;
}

#[tokio::test]
async fn shell_command_cannot_replace_idle_turn_reservation() {
    let (session, _turn_context, rx) = make_session_and_context_with_rx().await;
    let reserved_turn_state = idle_turn::reserve(&session)
        .await
        .expect("idle turn should be reserved");

    crate::session::handlers::run_user_shell_command(
        &session,
        "shell-turn".to_string(),
        "echo must-not-run".to_string(),
        /*timeout_ms*/ Some(1_000),
    )
    .await;

    let reservation_state = {
        let active_turn = session.active_turn.lock().await;
        let active_turn = active_turn
            .as_ref()
            .expect("shell command must preserve reservation");
        (
            active_turn.task.is_none(),
            Arc::ptr_eq(&active_turn.turn_state, &reserved_turn_state),
        )
    };
    assert_eq!(reservation_state, (true, true));
    let event = timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("shell rejection event should arrive promptly")
        .expect("shell rejection event");
    let EventMsg::Error(error) = event.msg else {
        panic!("expected shell rejection error, got: {event:?}");
    };
    assert_eq!(
        error,
        ErrorEvent {
            misalignment: None,
            message: "Cannot run a shell command while a turn is starting.".to_string(),
            codex_error_info: Some(CodexErrorInfo::BadRequest),
        }
    );

    idle_turn::clear(&session, &reserved_turn_state).await;
    assert!(session.active_turn.lock().await.is_none());
}

#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "hold active-turn lock to order both competing mutex waiters"
)]
async fn realtime_start_cannot_replace_reservation_acquired_after_idle_observation() {
    let (session, _turn_context, rx) = make_session_and_context_with_rx().await;
    let active_turn_guard = session.active_turn.lock().await;
    let realtime = session.route_realtime_text_input(
        "stale realtime start".to_string(),
        /*media_call_id*/ None,
    );
    tokio::pin!(realtime);
    assert!(matches!(
        futures::poll!(&mut realtime),
        std::task::Poll::Pending
    ));
    let reservation = idle_turn::reserve(&session);
    tokio::pin!(reservation);
    assert!(matches!(
        futures::poll!(&mut reservation),
        std::task::Poll::Pending
    ));
    // Tokio mutex waiters are FIFO: realtime observes idle first, then the
    // competing reservation wins before realtime can reacquire for its start.
    drop(active_turn_guard);
    let (realtime_result, reservation_result) = timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(realtime, reservation)
    })
    .await
    .expect("both ordered contenders should resolve promptly");
    realtime_result.expect("realtime routing should not be draining");
    let reserved_turn_state =
        reservation_result.expect("idle turn should be reserved after realtime observed idle");
    let reservation_state = {
        let active_turn = session.active_turn.lock().await;
        let active_turn = active_turn
            .as_ref()
            .expect("stale realtime start must preserve newer reservation");
        (
            active_turn.task.is_none(),
            Arc::ptr_eq(&active_turn.turn_state, &reserved_turn_state),
        )
    };
    assert_eq!(reservation_state, (true, true));
    let event = timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("stale realtime rejection should arrive promptly")
        .expect("stale realtime rejection event");
    let EventMsg::Error(error) = event.msg else {
        panic!("expected stale realtime rejection error, got: {event:?}");
    };
    assert_eq!(error.message, "failed to submit turn input: NotIdle");

    idle_turn::clear(&session, &reserved_turn_state).await;
    assert!(session.active_turn.lock().await.is_none());
}

#[test_case(CompetingStart::Shell; "shell_command")]
#[test_case(CompetingStart::Workflow; "workflow_command")]
#[tokio::test]
async fn realtime_start_is_serialized_with_other_start_paths(competing_start: CompetingStart) {
    let (session, _turn_context, _rx) = make_session_and_context_with_rx().await;
    let turn_start_guard = session.acquire_turn_start_lock().await;
    let realtime = session.route_realtime_text_input(
        "serialized realtime start".to_string(),
        /*media_call_id*/ None,
    );
    tokio::pin!(realtime);
    assert!(matches!(
        futures::poll!(&mut realtime),
        std::task::Poll::Pending
    ));
    let competing_start = async {
        match competing_start {
            CompetingStart::Shell => {
                crate::session::handlers::run_user_shell_command(
                    &session,
                    "competing-turn".to_string(),
                    "echo serialized".to_string(),
                    /*timeout_ms*/ Some(1_000),
                )
                .await;
            }
            CompetingStart::Workflow => {
                crate::session::handlers::run_workflow_command(
                    &session,
                    "competing-turn".to_string(),
                    std::path::PathBuf::from("unused"),
                    serde_json::Value::Null,
                )
                .await;
            }
        }
    };
    tokio::pin!(competing_start);
    assert!(matches!(
        futures::poll!(&mut competing_start),
        std::task::Poll::Pending
    ));
    drop(turn_start_guard);

    timeout(std::time::Duration::from_secs(5), async {
        let (realtime_result, ()) = tokio::join!(realtime, competing_start);
        realtime_result.expect("realtime routing should not be draining");
    })
    .await
    .expect("serialized starts should resolve promptly");

    let active_turn_id = session
        .active_turn
        .lock()
        .await
        .as_ref()
        .and_then(|active_turn| active_turn.task.as_ref())
        .map(|task| task.turn_context.sub_id.clone());
    assert!(active_turn_id.is_some_and(|turn_id| turn_id != "competing-turn"));

    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn steer_only_enforces_expected_turn_id() {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    turn_context
        .turn_metadata_state
        .set_turn_trigger("composer".to_string());
    session
        .spawn_task(
            Arc::clone(&turn_context),
            vec![TurnInput::UserInput {
                metadata: Default::default(),
                content: vec![ResolvedUserInput::text("hello".to_string())],
                client_id: None,
            }],
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: false,
            },
        )
        .await;

    let submission = submit_steer_only(
        &session,
        vec![ResolvedUserInput::text("steer".to_string())],
        "different-turn-id",
    )
    .await;
    assert_eq!(
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::ExpectedTurnMismatch {
                expected: "different-turn-id".to_string(),
                actual: turn_context.sub_id.clone(),
            },
        },
        submission
    );

    let output: ResponseItem = serde_json::from_value(serde_json::json!({
        "type": "function_call_output",
        "name": "send_message_to_thread",
        "output": "delegated work",
    }))
    .expect("valid standalone output");

    let request = TurnInputRequest::new(SubmittedTurnInput::ResponseItem(output)).on_start(
        TurnStartOptions {
            turn_trigger: Some("automation_cron_scheduled".to_string()),
            ..Default::default()
        },
    );
    let submission = handle(
        &session,
        request,
        TurnInputMode::StartOrSteer,
        "test-submission".to_string(),
    )
    .await
    .expect("standalone output should steer the active turn");

    assert_eq!(
        submission,
        TurnInputSubmission::Steered {
            root_turn_id: turn_context.sub_id.clone(),
            turn_id: turn_context.sub_id.clone()
        }
    );
    assert_eq!(
        turn_context
            .turn_metadata_state
            .current_turn_trigger()
            .as_deref(),
        Some("composer")
    );
    let turn_state = session
        .input_queue
        .turn_state_for_sub_id(&session.active_turn, &turn_context.sub_id)
        .await
        .expect("active turn state");
    assert_eq!(
        session
            .input_queue
            .subscribe_activity(Some(turn_state.as_ref()))
            .await
            .1,
        Some(crate::session::input_queue::InputQueueActivity::Steer)
    );
}

#[tokio::test]
async fn rejects_non_regular_turns() {
    for (task_kind, turn_kind) in [
        (TaskKind::Review, NonSteerableTurnKind::Review),
        (TaskKind::Compact, NonSteerableTurnKind::Compact),
    ] {
        let (session, incoming_turn_context, _rx) = make_session_and_context_with_rx().await;
        incoming_turn_context
            .turn_metadata_state
            .set_root_turn_id("incoming-root".to_string());
        let turn_context = session
            .new_turn_with_default_settings("turn".to_string(), Default::default())
            .await;
        turn_context
            .turn_metadata_state
            .set_root_turn_id("active-root".to_string());
        session
            .spawn_task(
                Arc::clone(&turn_context),
                vec![TurnInput::UserInput {
                    metadata: Default::default(),
                    content: vec![ResolvedUserInput::text("hello".to_string())],
                    client_id: None,
                }],
                NeverEndingTask {
                    kind: task_kind,
                    listen_to_cancellation_token: true,
                },
            )
            .await;

        let steer_input = vec![ResolvedUserInput::text("steer".to_string())];
        let steer_submission = submit_steer_only(&session, steer_input.clone(), "turn").await;
        assert_eq!(
            TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::ActiveTurnNotSteerable { turn_kind },
            },
            steer_submission
        );
        let start_or_steer_submission = handle(
            &session,
            TurnInputRequest::user_input(steer_input),
            TurnInputMode::StartOrSteer,
            "test-submission".to_string(),
        )
        .await
        .expect("start-or-steer submission should be valid");
        assert_eq!(
            TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::ActiveTurnNotSteerable { turn_kind },
            },
            start_or_steer_submission
        );
        assert_eq!(
            turn_context.turn_metadata_state.root_turn_id().as_deref(),
            Some("active-root")
        );

        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }
}

#[test_case("automation_heartbeat_scheduled", None, UserInputOrigin::User; "human")]
#[test_case("composer", Some("automation_heartbeat_scheduled"), UserInputOrigin::Heartbeat; "scheduled")]
#[tokio::test]
async fn steer_preserves_request_origin(
    active_trigger: &str,
    request_trigger: Option<&str>,
    origin: UserInputOrigin,
) {
    let (session, turn_context, _rx) = make_session_and_context_with_rx().await;
    turn_context
        .turn_metadata_state
        .set_turn_trigger(active_trigger.to_owned());
    session
        .spawn_task(
            Arc::clone(&turn_context),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: false,
            },
        )
        .await;
    let content = vec![ResolvedUserInput::text(
        "Create the worktree now.".to_owned(),
    )];
    handle(
        &session,
        TurnInputRequest::user_input(content.clone()).on_start(TurnStartOptions {
            turn_trigger: request_trigger.map(str::to_owned),
            ..Default::default()
        }),
        TurnInputMode::Steer {
            expected_turn_id: turn_context.sub_id.clone(),
        },
        "steer-submission".to_owned(),
    )
    .await
    .unwrap();
    let pending = session
        .input_queue
        .get_pending_input(&session.active_turn)
        .await
        .0
        .into_iter()
        .map(|entry| entry.input)
        .collect::<Vec<_>>();
    assert_eq!(
        pending,
        vec![TurnInput::UserInput {
            content,
            client_id: None,
            metadata: crate::session::UserInputMetadata {
                acceptance_order: Some(0),
                origin,
                native_realtime_origin: NativeRealtimeOrigin::Typed,
                ..Default::default()
            },
        }]
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

/// Request metadata can never claim someone else's voice session or make an unbound voice handoff typed.
#[test]
fn native_realtime_origin_is_derived_from_host_admission() {
    let mut request = TurnInputRequest::user_input(Vec::new());
    request.user_input_extension_data.insert(
        "native_realtime_origin".to_owned(),
        serde_json::json!({"kind": "voice", "media_call_id": "forged"}),
    );
    assert_eq!(
        user_input_metadata(&mut request, /*realtime_admission*/ None).native_realtime_origin,
        NativeRealtimeOrigin::Typed,
    );
    request.start.turn_trigger = Some("realtime".to_owned());
    assert_eq!(
        user_input_metadata(&mut request, /*realtime_admission*/ None).native_realtime_origin,
        NativeRealtimeOrigin::Ambiguous,
    );
    for media_call_id in [Some("invalid/session_a"), None] {
        assert_eq!(
            user_input_metadata(
                &mut request,
                Some(RealtimeAdmission {
                    handoff_id: None,
                    media_call_id,
                })
            )
            .native_realtime_origin,
            NativeRealtimeOrigin::Ambiguous,
        );
    }
}

#[test]
fn native_realtime_origin_is_not_restored_from_queued_input() {
    let metadata = UserInputMetadata {
        native_realtime_origin: NativeRealtimeOrigin::Voice {
            media_call_id: "rtc_original".into(),
        },
        ..Default::default()
    };
    let mut queued = serde_json::to_value(metadata).unwrap();
    assert!(!queued.to_string().contains("rtc_original"));
    queued["native_realtime_origin"] =
        serde_json::json!({"kind":"voice", "media_call_id":"rtc_forged"});
    let restored: UserInputMetadata = serde_json::from_value(queued).unwrap();
    assert_eq!(
        restored.native_realtime_origin,
        NativeRealtimeOrigin::Ambiguous
    );
}

#[test]
fn dictation_metadata_is_captured_per_input_and_removed_from_responses() {
    use std::collections::HashMap;

    let mut request = TurnInputRequest::user_input(Vec::new())
        .with_responses_metadata(Some(HashMap::from([
            ("source".to_owned(), "codex".to_owned()),
            ("codex_app_used_dictation".to_owned(), "true".to_owned()),
        ])))
        .with_responses_metadata_patch(Some(HashMap::from([(
            "codex_app_used_dictation".to_owned(),
            "false".to_owned(),
        )])));
    assert_eq!(
        user_input_metadata(&mut request, /*realtime_admission*/ None).used_dictation,
        Some(false)
    );
    assert_eq!(
        request.responsesapi_client_metadata.replacement,
        Some(HashMap::from([("source".to_owned(), "codex".to_owned())]))
    );
    assert_eq!(
        request.responsesapi_client_metadata.patch,
        Some(HashMap::new())
    );
}

#[tokio::test]
async fn scored_prompt_keeps_its_submission_item_id() {
    let (session, turn, events) = make_session_and_context_with_rx().await;
    session
        .spawn_task(
            Arc::clone(&turn),
            Vec::new(),
            NeverEndingTask {
                kind: TaskKind::Regular,
                listen_to_cancellation_token: false,
            },
        )
        .await;
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    // A legacy steer can present the same UI client ID as an admitted steer.
    for id in [Some(first), None, Some(second)] {
        let mut request = TurnInputRequest::new(SubmittedTurnInput::UserInput {
            content: vec![ResolvedUserInput::text("identical input".into())],
            client_id: Some("same-client-id".into()),
        });
        request.user_item_uuid = id;
        handle(
            &session,
            request,
            TurnInputMode::Steer {
                expected_turn_id: turn.sub_id.clone(),
            },
            Uuid::now_v7().to_string(),
        )
        .await
        .unwrap();
    }
    let (pending, _) = session
        .input_queue
        .get_pending_input(&session.active_turn)
        .await;
    for input in pending {
        let TurnInput::UserInput {
            content,
            client_id,
            metadata,
        } = input.input
        else {
            panic!("expected admitted user input");
        };
        session
            .record_user_prompt_and_emit_turn_item(
                &turn,
                turn.model_info(),
                &content,
                client_id,
                metadata,
                codex_thread_store::PersistContext::Standard,
            )
            .await
            .expect("record user input");
    }
    let history = session.clone_history().await;
    let ids: Vec<_> = history
        .raw_items()
        .filter_map(|item| {
            if let ResponseItem::Message { role, id, .. } = item
                && role == "user"
            {
                id.as_ref().map(ToString::to_string)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], format!("msg_input_{first}"));
    assert!(!ids[1].starts_with("msg_input_"));
    assert_eq!(ids[2], format!("msg_input_{second}"));
    let ui_ids = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event.msg {
            codex_protocol::protocol::EventMsg::ItemCompleted(event) => {
                let item = codex_app_server_protocol::ThreadItemPayload::from(event.item);
                if let codex_app_server_protocol::ThreadItemPayload::UserMessage {
                    id,
                    client_id,
                    ..
                } = item
                {
                    assert_eq!(client_id.as_deref(), Some("same-client-id"));
                    return Some(id);
                }
                None
            }
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ui_ids.len(), 3);
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}
