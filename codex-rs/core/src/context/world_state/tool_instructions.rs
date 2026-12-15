//! Bounds new tool catalog and scoped permission text after history IDs and metadata are present.
//! Structured declarations are bounded separately; already retained history is never partitioned.

use crate::context::ContextualUserFragment;
use crate::context::PermissionsInstructions;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::ContentItemNamespace;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;
use codex_utils_string::take_bytes_at_char_boundary;

pub(super) const MAX_ITEM_BYTES: usize = 40_000;
const TEXT_ITEM_BYTES: usize = 4_000;
pub(crate) const TOOL_NAMESPACE_INSTRUCTIONS_KIND: &str = "tools.namespace_instructions";
pub(super) const SCOPED_PERMISSION_KIND: &str = "permissions.scoped_instructions";
const PERMISSION_ITEM_BYTES: usize = 1_000;
// Leave room for framing and ordinary metadata so volatile stamps do not shift payload cuts.
const PERMISSION_PAYLOAD_BYTES: usize = 256;

pub(super) struct ToolInstructions {
    text: String,
    namespace: ContentItemNamespace,
}

impl ToolInstructions {
    pub(super) fn new(text: String, namespace: ContentItemNamespace) -> Self {
        Self { text, namespace }
    }
}

impl ContextualUserFragment for ToolInstructions {
    fn role(&self) -> &'static str {
        "developer"
    }
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind(TOOL_NAMESPACE_INSTRUCTIONS_KIND.to_string())
    }
    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }
    fn type_markers() -> (&'static str, &'static str) {
        ("", "")
    }
    fn content_metadata(&self) -> ContentItemMetadata {
        ContentItemMetadata::tool(Some(self.namespace.clone()))
    }
    fn body(&self) -> ContentItem {
        input_text(self.text.clone())
    }
}

fn serialized_bytes(item: &ResponseItem) -> usize {
    serde_json::to_vec(item).map_or(usize::MAX, |bytes| bytes.len())
}

fn part_item(template: &ResponseItem, text: &str, part: usize, parts: usize) -> ResponseItem {
    let mut item = template.clone();
    if let ResponseItem::Message {
        content,
        internal_chat_message_metadata_passthrough,
        ..
    } = &mut item
    {
        let label = match internal_chat_message_metadata_passthrough
            .as_ref()
            .and_then(|metadata| metadata.content_item_kinds.as_deref())
        {
            Some([kind]) if kind.0 == "tools.incremental_update" => "Tool catalog update",
            Some([kind]) if kind.0 == "tools.removed_definition" => "Tool catalog removal notice",
            Some([kind]) if kind.0 == SCOPED_PERMISSION_KIND => "Scoped permission instructions",
            _ => "Tool namespace instructions",
        };
        let bytes = text.len();
        // Fixed-width counts make sizing independent of the final number of parts.
        let text = format!(
            "{label}, part {part:020}/{parts:020}. Join these {parts:020} consecutive payloads without separators to recover the complete instruction.\nPayload ({bytes:020} UTF-8 bytes):\n{text}"
        );
        let text = if matches!(internal_chat_message_metadata_passthrough.as_ref().and_then(|metadata| metadata.content_item_kinds.as_deref()), Some([kind]) if kind.0 == SCOPED_PERMISSION_KIND)
        {
            // Retained-context matching must recognize every continuation as permission text.
            let (start, end) = PermissionsInstructions::type_markers();
            format!("{start}{text}{end}")
        } else {
            text
        };
        *content = vec![ContentItem::InputText { text }];
    }
    item
}

/// Finalizes fresh typed world-state instructions after stamping and before their first append.
pub(crate) fn bound_world_state_instruction_items(items: Vec<ResponseItem>) -> Vec<ResponseItem> {
    let mut bounded = Vec::new();
    for item in items {
        let ResponseItem::Message {
            role,
            content,
            internal_chat_message_metadata_passthrough: Some(metadata),
            ..
        } = &item
        else {
            bounded.push(item);
            continue;
        };
        let [ContentItem::InputText { text }] = content.as_slice() else {
            bounded.push(item);
            continue;
        };
        let scoped_permissions = matches!(metadata.content_item_kinds.as_deref(), Some([kind]) if kind.0 == SCOPED_PERMISSION_KIND);
        let target_bytes = if scoped_permissions {
            PERMISSION_ITEM_BYTES
        } else {
            TEXT_ITEM_BYTES
        };
        let max_bytes = if scoped_permissions {
            10_000
        } else {
            MAX_ITEM_BYTES
        };
        let supported_kind = matches!(metadata.content_item_kinds.as_deref(), Some([kind]) if matches!(kind.0.as_str(), TOOL_NAMESPACE_INSTRUCTIONS_KIND | "tools.incremental_update" | "tools.removed_definition" | SCOPED_PERMISSION_KIND));
        if role != "developer"
            || !supported_kind
            || text.is_empty()
            || serialized_bytes(&item) <= target_bytes
        {
            bounded.push(item);
            continue;
        }
        let mut template = item.clone();
        if let ResponseItem::Message { content, .. } = &mut template {
            content.clear();
        }
        let largest_character = text
            .chars()
            .max_by_key(|character| match character {
                '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
                character if *character < '\u{20}' => 6,
                character => character.len_utf8(),
            })
            .map(|character| character.to_string())
            .unwrap_or_default();
        let minimum = part_item(
            &template,
            &largest_character,
            /*part*/ 1,
            /*parts*/ 1,
        );
        let minimum_bytes = serialized_bytes(&minimum);
        let limit = if minimum_bytes <= target_bytes {
            target_bytes
        } else if serialized_bytes(&item) <= max_bytes {
            // Preexisting large metadata can exceed the preferred 1K-token text target.
            bounded.push(item);
            continue;
        } else if minimum_bytes <= max_bytes {
            max_bytes
        } else {
            // An independently oversized metadata envelope cannot be repaired by splitting text.
            tracing::warn!(
                minimum_bytes,
                "world-state instruction metadata leaves no room for a continuation"
            );
            bounded.push(item);
            continue;
        };
        let mut remaining = text.as_str();
        let mut payloads = Vec::new();
        while !remaining.is_empty() {
            let mut low = remaining
                .chars()
                .next()
                .map_or(/*default*/ 0, char::len_utf8);
            let mut high = remaining.len().min(limit);
            while low < high {
                let middle = low + (high - low).div_ceil(/*rhs*/ 2);
                let payload = take_bytes_at_char_boundary(remaining, middle);
                if serialized_bytes(&part_item(
                    &template, payload, /*part*/ 1, /*parts*/ 1,
                )) <= limit
                    && (!scoped_permissions
                        || serde_json::to_vec(payload)
                            .is_ok_and(|bytes| bytes.len() <= PERMISSION_PAYLOAD_BYTES))
                {
                    low = middle;
                } else {
                    high = middle - 1;
                }
            }
            let payload = take_bytes_at_char_boundary(remaining, low);
            payloads.push(payload);
            remaining = &remaining[payload.len()..];
        }
        for (index, payload) in payloads.iter().enumerate() {
            let mut part = part_item(&template, payload, index + 1, payloads.len());
            if index != 0 {
                part.set_id(Some(ResponseItemId::with_suffix(
                    "msg",
                    uuid::Uuid::now_v7(),
                )));
            }
            debug_assert!(serialized_bytes(&part) <= limit);
            bounded.push(part);
        }
    }
    bounded
}

#[cfg(test)]
#[path = "tool_instructions_tests.rs"]
mod tests;
