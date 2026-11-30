//! Fresh children preserve the measured cost of always-retained uploaded recordings.

use super::audio_duration_store::TestAudioDurationStore;
use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_protocol::AgentPath;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::turn_input::InjectedResponseItem;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_child_inherits_measured_always_retained_audio() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = test_codex()
        .with_image_store(Arc::new(TestAudioDurationStore::default()))
        .with_config(|config| {
            config
                .features
                .enable(Feature::FileBackedToolAudio)
                .unwrap();
            config
                .features
                .enable(Feature::RetainClientToolOutputs)
                .unwrap();
        })
        .with_model_info_override("gpt-5.5", |model| {
            model.input_modalities.push(InputModality::Audio);
            model.truncation_policy =
                codex_protocol::openai_models::TruncationPolicyConfig::tokens(/*limit*/ 200);
        })
        .build_with_auto_env(&server)
        .await?;
    let wav = super::audio_truncation::pcm_wav_data_url(/*sample_count*/ 4_000);
    let recording: InjectedResponseItem = serde_json::from_value(json!({
        "item": {"type":"function_call_output", "name":"recording", "call_id":null,
            "output":[{"type":"input_audio", "audio_url":wav}]},
        "retention":"always",
    }))?;
    test.codex
        .inject_response_items_with_retention(vec![recording])
        .await?;
    let parent_mock = responses::mount_sse_once(&server, responses::sse_completed("heard")).await;
    test.submit_text_turn("Listen to the retained recording.")
        .await?;
    let child = test
        .thread_manager
        .start_thread(StartThreadOptions {
            session_source: Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: test.session_configured.thread_id,
                depth: 1,
                agent_path: Some(
                    AgentPath::root()
                        .join("listener")
                        .expect("valid child path"),
                ),
                agent_nickname: None,
                agent_role: None,
            })),
            ..test.start_thread_options().await
        })
        .await?
        .thread;
    let child_mock =
        responses::mount_sse_once(&server, responses::sse_completed("inherited")).await;
    child
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Listen to the inherited recording.".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&child, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    let requests = [parent_mock.single_request(), child_mock.single_request()];
    child.shutdown_and_wait().await?;
    test.codex.shutdown_and_wait().await?;
    for request in requests {
        let outputs: Vec<_> = request
            .input()
            .into_iter()
            .filter(|item| item["name"] == "recording")
            .map(|item| item["output"].clone())
            .collect();
        assert_eq!(
            outputs,
            vec![json!([{"type":"input_audio", "file_id":"file_tool_audio"}])]
        );
    }
    Ok(())
}
