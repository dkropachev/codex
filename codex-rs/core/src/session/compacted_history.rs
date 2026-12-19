//! Installs complete or prepared-prefix compacted histories and their durable checkpoints.

use super::*;

/// Normal appends keep this generation; compaction and rollback start a new one.
#[derive(Clone)]
pub(crate) struct CompactionPrefix {
    pub(crate) generation: u64,
    pub(crate) len: usize,
    pub(crate) auth_owner: Option<AuthOwner>,
}

pub(crate) enum CompactedHistoryInstallation<'a> {
    /// Install a local audio-only checkpoint if this exact history is still current.
    AudioBudget {
        snapshot: &'a ContextManager,
        turn_context: &'a TurnContext,
        started_item: &'a TurnItem,
    },
    Complete(
        CompactedHistoryMetadata,
        Option<(&'a CompactionTraceContext, &'a ContextManager)>,
    ),
    Prefix(PrefixCompactionInstallation<'a>),
}

impl From<CompactedHistoryMetadata> for CompactedHistoryInstallation<'_> {
    fn from(metadata: CompactedHistoryMetadata) -> Self {
        Self::Complete(metadata, None)
    }
}

impl Session {
    pub(crate) async fn replace_compacted_history<'a>(
        &self,
        mut items: Vec<ResponseItemEnvelope>,
        reference_context_item: TurnContextItem,
        world_state_baseline: WorldStateSnapshot,
        rejected_audio_file_ids: std::collections::BTreeSet<String>,
        installation: impl Into<CompactedHistoryInstallation<'a>>,
    ) -> bool {
        let installation = installation.into();
        let (compaction_model_hash, trace) = match &installation {
            CompactedHistoryInstallation::Complete(metadata, trace) => {
                (Some(&metadata.compaction_model_hash), *trace)
            }
            CompactedHistoryInstallation::Prefix(prefix) => {
                (Some(&prefix.model_info.comp_hash), None)
            }
            // Audio compaction retains existing encrypted summaries and their producer hashes.
            CompactedHistoryInstallation::AudioBudget { .. } => (None, None),
        };
        if let Some(compaction_model_hash) = compaction_model_hash
            && let Some(checkpoint) = items.iter_mut().rev().find(|envelope| {
                matches!(
                    envelope.item,
                    ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
                )
            })
        {
            checkpoint
                .metadata
                .get_or_insert_default()
                .compaction_model_hash = compaction_model_hash.clone();
        }
        // Wait for accepted updates to finish persisting, then keep later updates from
        // overtaking the current settings snapshot while its checkpoint is written.
        let _settings_guard = thread_settings::acquire_persistence_lock(self).await;
        let observation_clock_floor_ms = match &self.realtime_history {
            Some(history) => history.lock().await.observation_clock.floor_ms(),
            None => None,
        };
        let (compacted_item, world_state_baseline, started_item) = {
            let mut state = self.state.lock().await;
            let complete_replacement =
                matches!(&installation, CompactedHistoryInstallation::Complete(..));
            let replacement = match installation {
                CompactedHistoryInstallation::AudioBudget {
                    snapshot,
                    turn_context,
                    started_item,
                } => {
                    if !state.history.same_audio_input(snapshot) {
                        return false;
                    }
                    let (window_number, window_ids) = state.advance_auto_compact_window();
                    CompactedHistoryReplacement {
                        items,
                        world_state_baseline,
                        metadata: CompactedHistoryMetadata {
                            input_goal_ids: Default::default(),
                            message: String::new(),
                            window_number,
                            window_ids,
                            compaction_response_id: None,
                            compaction_model_hash: None,
                            reviewer_compaction_hash: None,
                        },
                        started_item: Some((turn_context, started_item)),
                    }
                }
                CompactedHistoryInstallation::Complete(metadata, _) => {
                    let mut world_state_baseline = world_state_baseline;
                    if let Some(previous) = state.history.world_state_baseline() {
                        world_state_baseline.retain_input_context(previous);
                    }
                    CompactedHistoryReplacement {
                        items,
                        world_state_baseline,
                        metadata,
                        started_item: None,
                    }
                }
                CompactedHistoryInstallation::Prefix(prefix) => {
                    let Some(replacement) = prefix.assemble_replacement(
                        &mut state,
                        items,
                        world_state_baseline,
                        self.services.model_client.auth_owner(),
                    ) else {
                        return false;
                    };
                    replacement
                }
            };
            let CompactedHistoryReplacement {
                mut items,
                world_state_baseline,
                metadata,
                started_item,
            } = replacement;
            // History assigns sequences on append and on legacy replay. Only newly
            // rendered context in this replacement should receive a prefix ID.
            let fresh = items.iter_mut().filter(|entry| {
                entry
                    .metadata
                    .as_ref()
                    .and_then(|m| m.history_sequence)
                    .is_none()
            });
            self.context_ids
                .assign_prefix_ids(fresh.map(|entry| &mut entry.item));
            for envelope in &mut items {
                self.assign_missing_response_item_id(&mut envelope.item);
            }
            // A new compaction window can introduce a fresh model-instruction prefix.
            // Split it after IDs are present, preserving envelope attribution on every part.
            items = items
                .into_iter()
                .flat_map(|envelope| {
                    crate::context::bound_model_instruction_items(vec![envelope.item])
                        .into_iter()
                        .map(move |item| ResponseItemEnvelope {
                            item,
                            metadata: envelope.metadata.clone(),
                        })
                })
                .collect();
            // Goal edits are published outside the running task. Keep edits accepted after
            // the compaction input snapshot, in their original order, after its replacement.
            if complete_replacement {
                let replacement_goal_ids = crate::context::UserGoalUpdate::message_ids(
                    items.iter().map(|envelope| &envelope.item),
                );
                items.extend(
                    state
                        .history
                        .annotated_items()
                        .iter()
                        .filter(|envelope| {
                            crate::context::UserGoalUpdate::message_text(&envelope.item).is_some()
                                && envelope.item.id().is_some_and(|id| {
                                    !metadata.input_goal_ids.contains(id)
                                        && !replacement_goal_ids.contains(id)
                                })
                        })
                        .cloned(),
                );
            }
            state.history.checkpoint_sampling(&mut items);
            let replacement_history = items.clone();
            state
                .history
                .extend_rejected_audio_file_ids(rejected_audio_file_ids);
            state.replace_annotated_history(
                items,
                Some(reference_context_item.clone()),
                HistoryReplacement::Compaction {
                    reviewer_compaction_hash: metadata.reviewer_compaction_hash,
                },
            );
            state.reasoning_effort_pin = ReasoningEffortPin::Compacted;
            state
                .history
                .set_world_state_baseline(world_state_baseline.clone());
            let resume_metadata = CompactionResumeMetadata {
                observation_clock_floor_ms,
                ..self.compaction_resume_metadata(&state)
            };
            let compacted_item = CompactedItem {
                message: metadata.message,
                replacement_history: Some(replacement_history),
                guardian_history: guardian_checkpoint::guardian_history_checkpoint(&state),
                retained_context: Some(state.history.retained_context().clone()),
                mcp_resource_origins: self.services.mcp_runtime.resource_origin_checkpoint(),
                window_number: Some(metadata.window_number),
                first_window_id: Some(metadata.window_ids.first_window_id),
                previous_window_id: metadata.window_ids.previous_window_id,
                window_id: Some(metadata.window_ids.window_id),
                compaction_response_id: metadata.compaction_response_id,
                latest_token_usage_record: state.latest_token_usage_record.clone(),
                resume_metadata: Some(resume_metadata),
            };
            (compacted_item, world_state_baseline, started_item)
        };

        // Use the replacement captured under the state lock, including goal edits retained
        // by the installer. A later edit or token recomputation cannot change this checkpoint.
        if let Some((trace, input)) = trace
            && let Some(replacement) = &compacted_item.replacement_history
        {
            trace.record_local_install(
                input.raw_items(),
                replacement.iter().map(|entry| &entry.item),
            );
        }

        if let Some((turn_context, item)) = started_item {
            // The prefix is now known to be valid; announce the install before checkpoint I/O.
            self.emit_turn_item_started(turn_context, item).await;
        }
        let world_state_item = WorldStateItem::full(world_state_baseline.into_object());
        let rollout_items = [
            RolloutItem::Compacted(Box::new(compacted_item)),
            RolloutItem::WorldState(world_state_item),
            RolloutItem::TurnContext(reference_context_item),
            // The frozen turn context must not override current settings in persisted metadata.
            RolloutItem::EventMsg(thread_settings::applied_event(self).await),
        ];
        self.persist_rollout_items(&rollout_items).await;
        {
            let mut state = self.state.lock().await;
            state.queue_pending_session_start_source(codex_hooks::SessionStartSource::Compact);
        }
        true
    }
}
