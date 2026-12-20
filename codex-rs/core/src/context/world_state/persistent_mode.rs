//! Keeps persistent-mode developer instructions current without repeating unchanged context.
//! Mode changes retire prior instructions; callers provide the resolved instruction template.

use super::PreviousSectionState;
use super::SectionTransition;
use super::WorldStateHash;
use super::WorldStateSection;
use super::WorldStateUpdate;
use crate::context::ContextualUserFragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::input_text;
use codex_protocol::openai_models::PersistentTurnBudget;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::truncate_text;
use codex_utils_string::truncate_middle_with_marker;
use serde::Deserialize;
use serde::Serialize;

// Reserve 200 estimated tokens for the replacement notice, truncation marker, and XML markers.
const MAX_PERSISTENT_MODE_BODY_TOKENS: usize = 9_800;
// Leave room for framing even when JSON escaping expands each byte sixfold.
const MAX_TURN_BUDGET_INSTRUCTIONS_BYTES: usize = 5_000;
const MAX_TURN_BUDGET_DEADLINE_BYTES: usize = 800;
const REPLACEMENT_NOTICE: &str = "These persistent-mode instructions replace all previously provided persistent-mode instructions.";
const REMOVAL_NOTICE: &str =
    "The previously provided persistent-mode instructions no longer apply.";

#[derive(Clone, Debug)]
pub(crate) struct PersistentModeState {
    instructions: String,
}

impl ContextualUserFragment for PersistentModeState {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("persistent_mode.instructions".to_string())
    }

    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<persistent_mode>", "</persistent_mode>")
    }

    fn body(&self) -> ContentItem {
        input_text(format!("\n{}\n", self.instructions))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistentModeSnapshot {
    // Keep an object: JSON null would delete the section and lose its disabled state.
    instructions: Option<WorldStateHash>,
}

impl PersistentModeState {
    pub(crate) fn new(
        enabled: bool,
        instructions_template: &str,
        approval_request_tool: Option<&str>,
        async_message_tool: &str,
    ) -> Self {
        let instructions = if enabled {
            let channel = approval_request_tool
                .map(|tool| format!(" via {tool}"))
                .unwrap_or_default();
            let instructions = instructions_template
                .trim()
                .replace("{{ approval_request_channel }}", &channel)
                .replace("{{ async_message_tool }}", async_message_tool);
            truncate_text(
                &instructions,
                TruncationPolicy::Tokens(MAX_PERSISTENT_MODE_BODY_TOKENS),
            )
        } else {
            String::new()
        };
        Self { instructions }
    }
}

impl WorldStateSection for PersistentModeState {
    const ID: &'static str = "persistent_mode";
    type Snapshot = PersistentModeSnapshot;

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "developer" && Self::matches_text(text)
    }

    fn has_retained_fragment_matcher() -> bool {
        true
    }

    fn matches_retained_fragment(role: &str, text: &str) -> bool {
        Self::matches_legacy_fragment(role, text)
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> SectionTransition<Self::Snapshot> {
        let current = PersistentModeSnapshot {
            instructions: (!self.instructions.is_empty())
                .then(|| WorldStateHash::from_fragment(self)),
        };
        if matches!(previous, PreviousSectionState::Known(previous) if previous == &current) {
            return (None, Vec::new());
        }
        let previous_had_instructions = match previous {
            PreviousSectionState::Absent => false,
            PreviousSectionState::Unknown => true,
            PreviousSectionState::Known(previous) => previous.instructions.is_some(),
        };
        let instructions = match (self.instructions.as_str(), previous_had_instructions) {
            ("", false) => return (Some(current), Vec::new()),
            ("", true) => REMOVAL_NOTICE.to_string(),
            (instructions, true) => format!("{REPLACEMENT_NOTICE}\n\n{instructions}"),
            (instructions, false) => instructions.to_string(),
        };
        (
            Some(current),
            vec![WorldStateUpdate::fragment(Self { instructions })],
        )
    }
}

/// A fresh context needs the full budget. Within a turn only the deadline normally changes.
#[derive(Default)]
pub(crate) enum PersistentTurnBudgetState {
    #[default]
    Inactive,
    Active {
        turn_id: String,
        instructions: String,
        deadline_message: String,
    },
}

#[derive(Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistentTurnBudgetSnapshot {
    instructions: Option<WorldStateHash>,
    // Older snapshots have one hash for the whole message. Send full context on upgrade.
    deadline: Option<WorldStateHash>,
}

impl PersistentTurnBudgetState {
    pub(crate) fn new(turn_id: &str, budget: &PersistentTurnBudget, deadline: &str) -> Self {
        let deadline_message = (budget.deadline_template.len() <= MAX_TURN_BUDGET_DEADLINE_BYTES)
            .then(|| budget.deadline_template.replace("{{ deadline }}", deadline))
            .filter(|message| message.len() <= MAX_TURN_BUDGET_DEADLINE_BYTES)
            // Keep the actual deadline when an oversized template cannot be sent.
            .unwrap_or_else(|| format!("Finish by {deadline}."));
        Self::Active {
            turn_id: turn_id.to_owned(),
            instructions: truncate_middle_with_marker(
                &budget.instructions,
                MAX_TURN_BUDGET_INSTRUCTIONS_BYTES,
                "\n[turn budget instructions truncated]\n",
            ),
            deadline_message,
        }
    }
}

struct PersistentTurnBudgetFragment {
    text: String,
}

impl ContextualUserFragment for PersistentTurnBudgetFragment {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("persistent_mode.turn_budget".into())
    }

    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("", "")
    }

    fn body(&self) -> ContentItem {
        input_text(self.text.clone())
    }
}

impl WorldStateSection for PersistentTurnBudgetState {
    const ID: &'static str = "persistent_turn_budget";
    type Snapshot = PersistentTurnBudgetSnapshot;

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> SectionTransition<Self::Snapshot> {
        let (current, text) = match self {
            Self::Inactive => {
                let current = PersistentTurnBudgetSnapshot::default();
                if matches!(previous, PreviousSectionState::Absent)
                    || matches!(previous, PreviousSectionState::Known(old) if old == &current)
                {
                    return (None, vec![]);
                }
                (
                    current,
                    "The previous reasoning budget and deadline no longer apply.".to_owned(),
                )
            }
            Self::Active {
                turn_id,
                instructions,
                deadline_message,
            } => {
                // Consecutive turns may start within the same clock second.
                let current = PersistentTurnBudgetSnapshot {
                    instructions: Some(WorldStateHash::from_json(&serde_json::json!([
                        turn_id,
                        instructions
                    ]))),
                    deadline: Some(WorldStateHash::from_text(deadline_message)),
                };
                let text = match previous {
                    PreviousSectionState::Known(old) if old == &current => return (None, vec![]),
                    PreviousSectionState::Known(old)
                        if old.instructions == current.instructions =>
                    {
                        format!(
                            "<developer_instructions>{deadline_message} This replaces the previous task deadline.</developer_instructions>"
                        )
                    }
                    _ => format!(
                        "<developer_instructions>{instructions}</developer_instructions>\n\n{deadline_message}"
                    ),
                };
                (current, text)
            }
        };
        (
            Some(current),
            // Keep the budget after the other initial developer messages.
            vec![WorldStateUpdate::item(ContextualUserFragment::into(
                PersistentTurnBudgetFragment { text },
            ))],
        )
    }
}

#[cfg(test)]
#[path = "persistent_mode_tests.rs"]
mod tests;
