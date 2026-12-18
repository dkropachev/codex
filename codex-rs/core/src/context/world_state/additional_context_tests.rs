use super::*;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateUpdateContent;
use codex_thread_context_ids_test_support::thread_context_ids;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

#[test]
fn shortened_label_keeps_value_when_original_label_leaves_room_only_for_marker() {
    let key = "\u{0001}".repeat(511);
    let entry = AdditionalContextEntry::new("\u{0002}".repeat(5), AdditionalContextKind::Untrusted);
    let (value, item) = render_bounded_entry(&key, &entry, /*tool_outputs*/ false);

    assert_eq!(value, Cow::Borrowed(entry.value.as_str()));
    let label = format!("context_{:x}", Sha1::digest(key.as_bytes()));
    let expected = ContextualUserFragment::into(AdditionalContextMessage {
        kind: AdditionalContextKind::Untrusted,
        key: &label,
        value: &entry.value,
    });
    assert_eq!(item, expected);
}

#[test]
fn input_patch_preserves_other_sections_and_restores_a_shortened_item() {
    let entry = AdditionalContextEntry::new(
        "original context".into(),
        AdditionalContextKind::Application,
    );
    let (_, original) = render_bounded_entry("app", &entry, /*tool_outputs*/ false);
    let section = AdditionalContextState {
        items: vec![("app".into(), original)],
        ids: thread_context_ids(),
        extend: false,
    };
    let initial = json!({"settings": {"mode": "before"}});
    let previous = WorldStateSnapshot::from(initial.as_object().expect("initial snapshot"));
    let (mut updates, patch) = WorldState::render_input_section(section, Some(&previous));
    let patch = patch.expect("input patch");
    assert!(!patch.full);
    assert_eq!(
        patch.state.keys().map(String::as_str).collect::<Vec<_>>(),
        [AdditionalContextState::ID]
    );

    let update = updates.pop().expect("new additional context");
    let WorldStateUpdateContent::Item(item) = update.content else {
        panic!("expected an additional context item");
    };
    let original = ResponseItemEnvelope::new(*item);
    let mut shortened = original.clone();
    let ResponseItem::Message { content, .. } = &mut shortened.item else {
        panic!("expected a developer message");
    };
    content[0] = input_text("<app>shortened</app>".to_owned());
    let mut later = previous;
    let intervening_change = json!({"settings": {"mode": "after"}});
    later.apply_merge_patch(intervening_change.as_object().expect("intervening patch"));
    later.apply_merge_patch(&patch.state);
    assert_eq!(
        later.clone().into_object().get("settings"),
        Some(&json!({"mode": "after"}))
    );

    let mut history = crate::context_manager::ContextManager::default();
    history.replace(vec![original.item.clone()]);
    history.set_world_state_baseline(later);
    let mut retained = BTreeMap::new();
    ActiveInputContext::from_history(&history).retain(&[shortened], &mut retained);
    assert_eq!(retained[&0].item, original.item);

    let Value::Object(active) = &patch.state[AdditionalContextState::ID] else {
        panic!("expected input checkpoint state");
    };
    assert!(active.contains_key("app"));
}
