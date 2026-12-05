#![cfg(test)]

//! Validates the sparse channel envelope written by new voice calls.

use super::RealtimeItem;
use super::RealtimeItemContent;
use super::SessionInputReason;
use pretty_assertions::assert_eq;

#[test]
fn frame_roundtrips_and_requires_a_voice_payload() {
    let frame = serde_json::json!({
        "id": "speech",
        "realtime_session_id": "voice",
        "observed_at_ms": 1050,
        "type": "frame",
        "channels": { "voice_transcript": { "role": "assistant", "text": "hello" } },
    });
    let item = serde_json::from_value::<RealtimeItem>(frame.clone()).unwrap();
    assert_eq!(serde_json::to_value(item).unwrap(), frame);
    let mut empty = frame;
    empty["channels"] = serde_json::json!({});
    assert!(serde_json::from_value::<RealtimeItem>(empty).is_err());
}

#[test]
fn saved_session_end_input_from_released_rollouts_remains_readable() {
    let legacy = serde_json::json!({
        "id": "saved-input",
        "realtime_session_id": "voice",
        "type": "session_end_input_saved",
        "source_event_ids": ["speech"],
        "input_item_id": "input",
        "input": "hello",
    });
    let item = serde_json::from_value::<RealtimeItem>(legacy).unwrap();
    assert_eq!(
        item,
        RealtimeItem {
            id: "saved-input".into(),
            realtime_session_id: "voice".into(),
            observed_at_ms: None,
            content: RealtimeItemContent::SessionInputSaved {
                reason: SessionInputReason::SessionEnd,
                source_event_ids: vec!["speech".into()],
                input_item_id: "input".into(),
                input: "hello".into(),
            },
        }
    );
    let current = serde_json::to_value(&item).unwrap();
    assert_eq!(
        serde_json::from_value::<RealtimeItem>(current).unwrap(),
        item
    );
}
