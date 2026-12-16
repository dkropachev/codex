use std::sync::Arc;

use codex_features::Feature;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::turn_input::CompactionSource;
use codex_protocol::turn_input::NotSubmittedReason;
use codex_protocol::turn_input::StartIfIdleSubmission;
use tracing::debug;

use super::idle_turn;
use super::session::Session;
use crate::tasks::CompactTask;

#[cfg(test)]
#[path = "standalone_compact_tests.rs"]
mod tests;

pub(super) async fn run(session: &Arc<Session>, submission_id: String) {
    let _turn_start_guard = session.acquire_turn_start_lock().await;
    let local_reset = session.enabled(Feature::TokenBudget);
    // Reject invalid settings before interrupting. Turn construction validates
    // again after teardown, when a Guardian refresh may have landed.
    let admission = if local_reset {
        Ok(())
    } else {
        let state = session.state.lock().await;
        let configuration = &state.session_configuration;
        configuration.validate(&configuration.environments)
    };
    if let Err(error) = admission {
        let message = format!("Cannot start /compact. {error}");
        // Keep the active turn's status and order the notice with turn registration.
        let active = session.active_turn.lock().await;
        let status = session.agent_status.borrow();
        let turn_in_progress = active
            .as_ref()
            .is_some_and(|turn| turn.task.is_some() || matches!(*status, AgentStatus::Running));
        let msg = if turn_in_progress {
            EventMsg::Warning(WarningEvent { message })
        } else {
            drop(status);
            session
                .agent_status
                .send_replace(AgentStatus::Errored(message.clone()));
            EventMsg::Error(ErrorEvent {
                misalignment: None,
                message,
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            })
        };
        session
            .services
            .rollout_thread_trace
            .record_protocol_event(&msg);
        if let Err(error) = session.tx_event.try_send(Event {
            id: submission_id,
            msg,
        }) {
            debug!(%error, "dropping compaction rejection because the event channel is closed");
        }
        return;
    }
    session.abort_all_tasks(TurnAbortReason::Replaced).await;
    let turn_context = if local_reset {
        session
            .new_turn_with_default_settings(submission_id, Default::default())
            .await
    } else {
        let Ok((turn_context, _)) = session
            .new_turn_with_sub_id(submission_id, Default::default(), Default::default())
            .await
        else {
            return;
        };
        turn_context
    };
    session
        .spawn_task(
            turn_context,
            Vec::new(),
            CompactTask::new(CompactionSource::Manual),
        )
        .await;
}

pub(super) async fn run_if_idle(
    session: &Arc<Session>,
    submission_id: String,
    source: CompactionSource,
) -> StartIfIdleSubmission {
    let _turn_start_guard = session.acquire_turn_start_lock().await;
    if session.input_queue.has_trigger_turn_mailbox_items().await {
        return StartIfIdleSubmission::NotSubmitted {
            reason: NotSubmittedReason::PendingTriggerTurn,
        };
    }
    let Some(_admission) = session.services.extensions.admit_turn_start() else {
        return StartIfIdleSubmission::NotSubmitted {
            reason: NotSubmittedReason::ServerDraining,
        };
    };
    if let Err(reason) = idle_turn::reserve(session).await {
        return StartIfIdleSubmission::NotSubmitted { reason };
    }

    session.clear_connector_selection().await;
    let turn_context = session
        .new_turn_with_default_settings(submission_id.clone(), Default::default())
        .await;
    session
        .start_task(
            Arc::clone(&turn_context),
            Vec::new(),
            CompactTask::new(source),
        )
        .await;
    StartIfIdleSubmission::Started {
        turn_id: submission_id,
        root_turn_id: turn_context.root_turn_id(),
    }
}
