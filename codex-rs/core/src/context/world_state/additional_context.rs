//! Renders client input as standalone items. WorldState tracks their fingerprints and history IDs.

use super::PreviousSectionState;
use super::SectionTransition;
use super::WorldStateHash;
use super::WorldStateSection;
use super::WorldStateSnapshot;
use super::WorldStateUpdate;
use crate::context::ContextualUserFragment;
use crate::context_manager::MAX_MODEL_CONTEXT_ITEM_TOKENS;
use codex_history::ResponseItemEnvelope;
use codex_otel::ADDITIONAL_CONTEXT_COUNT_METRIC;
use codex_otel::ADDITIONAL_CONTEXT_VALUE_BYTES_BUCKETS;
use codex_otel::ADDITIONAL_CONTEXT_VALUE_BYTES_METRIC;
use codex_otel::SessionTelemetry;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::AdditionalContextKind;
use codex_thread_context_ids::ThreadContextIds;
use codex_utils_string::serialized_json_bytes;
use codex_utils_string::truncate_json_string;
use serde::Deserialize;
use sha1::Digest;
use sha1::Sha1;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;

// A text token can consume a single byte. Bound the serialized item and reserve
// space for the item ID and history attribution added after diffing.
const MAX_UNSTAMPED_ITEM_BYTES: usize = MAX_MODEL_CONTEXT_ITEM_TOKENS - 512;
const MAX_SOURCE_LABEL_BYTES: usize = 512;
const MAX_DERIVED_TOOL_NAME_CHARS: usize = 128;

/// A delivered client submission replaces the active sources. Extension inputs only update their own keys.
pub(crate) struct AdditionalContextState {
    items: Vec<(String, ResponseItem)>,
    ids: ThreadContextIds,
    extend: bool,
}

type Snapshot = BTreeMap<String, (WorldStateHash, ResponseItemId)>;

impl AdditionalContextState {
    pub(crate) fn new(
        entries: &BTreeMap<String, AdditionalContextEntry>,
        tool_outputs: bool,
        telemetry: &SessionTelemetry,
        ids: &ThreadContextIds,
    ) -> Self {
        let items = entries
            .iter()
            .map(|(key, entry)| {
                let (value, item) = render_bounded_entry(key, entry, tool_outputs);
                Self::record_metrics(entry, value.len(), value.as_ref() != entry.value, telemetry);
                (key.clone(), item)
            })
            .collect();
        Self {
            items,
            ids: ids.clone(),
            extend: false,
        }
    }

    pub(crate) fn extending(mut self) -> Self {
        self.extend = true;
        self
    }

    pub(crate) fn matches_user_text(text: &str) -> bool {
        text.trim()
            .strip_prefix("<external_")
            .and_then(|rest| rest.split_once('>'))
            .is_some_and(|(key, rest)| rest.ends_with(&format!("</external_{key}>")))
    }

    fn record_metrics(
        entry: &AdditionalContextEntry,
        bounded_bytes: usize,
        truncated: bool,
        telemetry: &SessionTelemetry,
    ) {
        let kind = match entry.kind {
            AdditionalContextKind::Untrusted => "untrusted",
            AdditionalContextKind::Application => "application",
        };
        let truncated = truncated.to_string();
        let mut tags = vec![("kind", kind), ("truncated", truncated.as_str())];
        if let Some(name) = entry.name.as_deref() {
            tags.push(("name", name));
        }
        telemetry.counter(ADDITIONAL_CONTEXT_COUNT_METRIC, /*inc*/ 1, &tags);
        for (stage, bytes) in [("before", entry.value.len()), ("after", bounded_bytes)] {
            let mut size_tags = tags.clone();
            size_tags.push(("stage", stage));
            telemetry.histogram_with_boundaries(
                ADDITIONAL_CONTEXT_VALUE_BYTES_METRIC,
                i64::try_from(bytes).unwrap_or(i64::MAX),
                ADDITIONAL_CONTEXT_VALUE_BYTES_BUCKETS.as_slice(),
                &size_tags,
            );
        }
    }
}

impl WorldStateSection for AdditionalContextState {
    const ID: &'static str = "additional_context";
    type Snapshot = Snapshot;

    fn should_persist(&self) -> bool {
        !self.items.is_empty()
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> SectionTransition<Self::Snapshot> {
        let previous = match previous {
            PreviousSectionState::Known(previous) => Some(previous),
            PreviousSectionState::Absent | PreviousSectionState::Unknown => None,
        };
        let mut snapshot = previous
            .filter(|_| self.extend)
            .cloned()
            .unwrap_or_default();
        let mut updates = Vec::new();
        for (key, item) in &self.items {
            let hash = WorldStateHash::from_json(&serde_json::json!(item));
            if let Some((old_hash, id)) = previous.and_then(|entries| entries.get(key))
                && *old_hash == hash
            {
                snapshot.insert(key.clone(), (hash, id.clone()));
                continue;
            }
            let Some(prefix) = item.id_prefix() else {
                unreachable!("additional context has an item ID")
            };
            let id = self.ids.next_item(prefix);
            let mut item = item.clone();
            item.set_id(Some(id.clone()));
            updates.push(WorldStateUpdate::item(item));
            snapshot.insert(key.clone(), (hash, id));
        }
        (Some(snapshot), updates)
    }
}

impl WorldStateSnapshot {
    /// Steps have no new client submission. Carry the delivered section forward unchanged.
    pub(crate) fn retain_input_context(&mut self, previous: &Self) {
        if let Some(context) = previous.section(AdditionalContextState::ID) {
            self.insert_section(AdditionalContextState::ID, context.clone());
        }
    }
}

/// Full active envelopes from live history, including tool outputs shortened for the prompt.
#[derive(Default)]
pub(crate) struct ActiveInputContext<'a>(HashMap<ResponseItemId, &'a ResponseItemEnvelope>);

impl<'a> ActiveInputContext<'a> {
    pub(crate) fn from_history(history: &'a crate::context_manager::ContextManager) -> Self {
        let Some(context) = history
            .world_state_baseline()
            .and_then(|baseline| baseline.section(AdditionalContextState::ID))
            .and_then(|section| Snapshot::deserialize(section).ok())
        else {
            return Self::default();
        };
        let mut active: std::collections::HashSet<_> =
            context.into_values().map(|(_, id)| id).collect();
        Self(
            history
                .annotated_items()
                .iter()
                .filter_map(|item| {
                    let id = item.id()?;
                    active.take(id).map(|id| (id, item))
                })
                .collect(),
        )
    }

    pub(crate) fn contains(&self, item: &ResponseItemEnvelope) -> bool {
        item.id().is_some_and(|id| self.0.contains_key(id))
    }

    pub(crate) fn retain(
        &self,
        items: &[ResponseItemEnvelope],
        selected: &mut BTreeMap<usize, ResponseItemEnvelope>,
    ) {
        if self.0.is_empty() {
            return;
        }
        for (index, item) in items.iter().enumerate() {
            if let Some(&original) = item.id().and_then(|id| self.0.get(id)) {
                selected.insert(index, original.clone());
            }
        }
    }
}

struct AdditionalContextMessage<'a> {
    kind: AdditionalContextKind,
    key: &'a str,
    value: &'a str,
}

impl ContextualUserFragment for AdditionalContextMessage<'_> {
    fn role(&self) -> &'static str {
        match self.kind {
            AdditionalContextKind::Untrusted => "user",
            AdditionalContextKind::Application => "developer",
        }
    }

    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind(format!("additional_content.{}", self.key))
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("", "")
    }

    fn body(&self) -> ContentItem {
        let Self { kind, key, value } = self;
        input_text(match kind {
            AdditionalContextKind::Untrusted => format!("<external_{key}>{value}</external_{key}>"),
            AdditionalContextKind::Application => format!("<{key}>{value}</{key}>"),
        })
    }
}

#[expect(
    clippy::expect_used,
    reason = "additional context items always serialize"
)]
fn render_bounded_entry<'a>(
    key: &str,
    entry: &'a AdditionalContextEntry,
    tool_outputs: bool,
) -> (Cow<'a, str>, ResponseItem) {
    // Keep the original key in the snapshot. Only the rendered label is bounded.
    let hashed_label = || Cow::Owned(format!("context_{:x}", Sha1::digest(key.as_bytes())));
    let mut label = if key.len() <= MAX_SOURCE_LABEL_BYTES {
        Cow::Borrowed(key)
    } else {
        hashed_label()
    };
    let name = (entry.kind == AdditionalContextKind::Untrusted && tool_outputs).then(|| {
        entry
            .name
            .clone()
            .unwrap_or_else(|| tool_name_from_key(key))
    });
    let render = |label: &str, value: &str| match &name {
        Some(name) => ResponseItem::FunctionCallOutput {
            id: None,
            call_id: None,
            name: Some(name.clone()),
            namespace: Some("agent".to_owned()),
            output: FunctionCallOutputPayload::from_text(value.to_string()),
            internal_chat_message_metadata_passthrough: None,
        },
        None => ContextualUserFragment::into(AdditionalContextMessage {
            kind: entry.kind,
            key: label,
            value,
        }),
    };
    // The value is serialized as one JSON string within a fixed envelope.
    let marker = "…tokens truncated…";
    let fit = |label: &str| {
        let envelope_bytes = serialized_json_bytes(&render(label, "")).expect("empty context item");
        let budget = MAX_UNSTAMPED_ITEM_BYTES.checked_sub(envelope_bytes)?;
        let value = truncate_json_string(&entry.value, budget, marker);
        (matches!(value, Cow::Borrowed(_)) || (budget >= marker.len() && value != marker))
            .then_some(value)
    };
    let value = fit(&label).unwrap_or_else(|| {
        // Shorten the label when the marker and some of the value cannot fit together.
        label = hashed_label();
        fit(&label).expect("bounded context envelope")
    });
    let item = render(&label, &value);
    (value, item)
}

fn tool_name_from_key(key: &str) -> String {
    let derived: String = key
        .chars()
        .map(|ch| if ch == ' ' { '_' } else { ch })
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
        .take(MAX_DERIVED_TOOL_NAME_CHARS)
        .collect();
    if derived.is_empty() {
        "untrusted_content".to_owned()
    } else {
        derived
    }
}

#[cfg(test)]
#[path = "additional_context_tests.rs"]
mod tests;
