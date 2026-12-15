use std::sync::Arc;

use codex_protocol::turn_input::NotSubmittedReason;

use super::session::Session;
use crate::state::ActiveTurn;
use crate::state::TurnState;

/// Atomically reserves the active-turn slot, then yields to trigger-turn mail
/// that arrived concurrently with the reservation.
pub(super) async fn reserve(
    session: &Arc<Session>,
) -> Result<Arc<tokio::sync::Mutex<TurnState>>, NotSubmittedReason> {
    reserve_with_precondition(
        session,
        ReservationPrecondition::Any,
        PendingMailPolicy::RejectTriggerTurn,
    )
    .await
}

/// Reserves the idle slot for an explicit user turn, which will consume pending mail.
pub(super) async fn reserve_for_user_turn(
    session: &Arc<Session>,
) -> Result<Arc<tokio::sync::Mutex<TurnState>>, NotSubmittedReason> {
    reserve_with_precondition(
        session,
        ReservationPrecondition::Any,
        PendingMailPolicy::MergeIntoUserTurn,
    )
    .await
}

/// Reserves the idle slot only if no turn has started after `expected_previous_turn_id`.
pub(super) async fn reserve_after(
    session: &Arc<Session>,
    expected_previous_turn_id: &str,
) -> Result<Arc<tokio::sync::Mutex<TurnState>>, NotSubmittedReason> {
    reserve_with_precondition(
        session,
        ReservationPrecondition::PreviousTurn(expected_previous_turn_id),
        PendingMailPolicy::RejectTriggerTurn,
    )
    .await
}

enum ReservationPrecondition<'a> {
    Any,
    PreviousTurn(&'a str),
}

enum PendingMailPolicy {
    RejectTriggerTurn,
    MergeIntoUserTurn,
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "the previous turn check and idle reservation must be atomic"
)]
async fn reserve_with_precondition(
    session: &Arc<Session>,
    precondition: ReservationPrecondition<'_>,
    pending_mail_policy: PendingMailPolicy,
) -> Result<Arc<tokio::sync::Mutex<TurnState>>, NotSubmittedReason> {
    let turn_state = {
        let mut active_turn = session.active_turn.lock().await;
        // Explicit user input may start while the previous turn is finishing
        // its stop hooks. An empty task slot can also be a new reservation,
        // which must remain owned by its caller.
        if matches!(pending_mail_policy, PendingMailPolicy::MergeIntoUserTurn)
            && active_turn
                .as_ref()
                .is_some_and(|turn| turn.finishing_turn_id.is_some())
        {
            *active_turn = None;
        }
        match precondition {
            ReservationPrecondition::Any => {}
            ReservationPrecondition::PreviousTurn(expected_previous_turn_id) => {
                if session.state.lock().await.last_started_turn_id.as_deref()
                    != Some(expected_previous_turn_id)
                {
                    return Err(NotSubmittedReason::Superseded);
                }
            }
        }
        if active_turn.is_some() {
            return Err(NotSubmittedReason::NotIdle);
        }
        let active_turn = active_turn.get_or_insert_with(ActiveTurn::default);
        Arc::clone(&active_turn.turn_state)
    };

    if matches!(pending_mail_policy, PendingMailPolicy::RejectTriggerTurn)
        && session.input_queue.has_trigger_turn_mailbox_items().await
    {
        clear(session, &turn_state).await;
        let session = Arc::clone(session);
        drop(tokio::spawn(async move {
            session.maybe_start_turn_for_pending_work().await;
        }));
        return Err(NotSubmittedReason::PendingTriggerTurn);
    }
    Ok(turn_state)
}

pub(super) async fn clear(
    session: &Session,
    turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
) -> bool {
    let mut active_turn_guard = session.active_turn.lock().await;
    if let Some(active_turn) = active_turn_guard.as_ref()
        && active_turn.task.is_none()
        && Arc::ptr_eq(&active_turn.turn_state, turn_state)
    {
        *active_turn_guard = None;
        true
    } else {
        false
    }
}
