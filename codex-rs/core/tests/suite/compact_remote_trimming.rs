//! Checks request-history trimming at the streamed remote compaction boundary.

use super::*;
use codex_history::ResponseItemEnvelope;
use core_test_support::apps_test_server::configure_search_capable_model;
use pretty_assertions::assert_eq;
use test_case::test_case;

fn compact_response() -> String {
    sse(vec![
        json!({
            "type": "response.output_item.done",
            "item": {"type": "compaction", "encrypted_content": "TRIMMING_SUMMARY"},
        }),
        responses::ev_completed("compact"),
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_compact_v2_keeps_short_riff_tool_audio_that_fits_by_duration() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let harness = TestCodexHarness::with_auto_env_builder(
        test_codex()
            .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
            .with_model_info_override("gpt-5.5", |model| {
                model.input_modalities.push(InputModality::Audio);
            })
            .with_config(|config| {
                config.model_context_window = Some(6_000);
                config.base_instructions = Some("Summarize the conversation.".into());
            }),
    )
    .await?;
    // PCM16 with a complete sample payload and a RIFF size four bytes short.
    // The original encoded charge exceeds the context window; the duration fits.
    let mut wav = BASE64_STANDARD
        .decode("UklGRiIAAABXQVZFZm10IBAAAAABAAEAwF0AAIC7AAACABAAZGF0YQIAAAAAAA==")?;
    let data_bytes = 26_400_u32;
    wav[4..8].copy_from_slice(&(32 + data_bytes).to_le_bytes());
    wav[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    wav.resize(44 + data_bytes as usize, /*value*/ 0);
    let audio_url = codex_utils_audio::audio_data_url("audio/wav", &wav);
    let audio = json!([{"type": "input_audio", "audio_url": audio_url}]);
    let call: ResponseItem = serde_json::from_value(json!({
        "type": "function_call", "call_id": "recording", "name": "recording", "arguments": "{}",
    }))?;
    let output = ResponseItemEnvelope {
        item: serde_json::from_value(json!({
            "type": "function_call_output", "call_id": "recording", "output": audio,
        }))?,
        metadata: Some(CodexHarnessMetadata {
            tool_audio_budget_applied: true,
            tool_audio_tokens: Some(codex_utils_output_truncation::approx_token_count(
                &audio_url,
            )),
            ..Default::default()
        }),
    };
    let codex = harness
        .test()
        .thread_manager
        .start_thread(StartThreadOptions {
            initial_history: InitialHistory::Forked(vec![
                RolloutItem::ResponseItem(call.into()),
                RolloutItem::ResponseItem(output),
            ]),
            ..StartThreadOptions::new(harness.test().config.clone())
        })
        .await?
        .thread;
    let mock = mount_sse_once(harness.server(), compact_response()).await;
    codex.submit(Op::Compact).await?;
    wait_for_turn_complete(&codex).await;

    let request = mock.single_request();
    assert_eq!(request.function_call_output("recording")["output"], audio);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_compact_v2_trims_aggregate_audio_before_summarizing() -> Result<()> {
    skip_if_no_network!(Ok(()));
    // The older recording fits by itself in the retained per-item budget.
    let store = Arc::new(TestAudioDurationStore {
        tool_duration_ms: Some(900_000),
        ..Default::default()
    });
    let harness = TestCodexHarness::with_auto_env_builder(
        test_codex()
            .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
            .with_image_store(store)
            .with_model_info_override("gpt-5.5", |model| {
                model.input_modalities.push(InputModality::Audio);
            }),
    )
    .await?;
    let message: ResponseItem = serde_json::from_value(json!({
        "type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "Two recordings"},
            {"type": "input_audio", "file_id": "file_tool_audio"},
            {"type": "input_audio", "file_id": "newer"}
        ]
    }))?;
    let codex = harness
        .test()
        .thread_manager
        .start_thread(StartThreadOptions {
            initial_history: InitialHistory::Forked(vec![RolloutItem::ResponseItem(
                message.into(),
            )]),
            ..StartThreadOptions::new(harness.test().config.clone())
        })
        .await?
        .thread;
    let mock = responses::mount_response_sequence(
        harness.server(),
        vec![
            wiremock::ResponseTemplate::new(404)
                .set_body_string("Invalid input: Unknown `file_id` in input content."),
            responses::sse_response(compact_response()),
            responses::sse_response(sse(vec![responses::ev_completed("after")])),
        ],
    )
    .await;
    codex.submit(Op::Compact).await?;
    wait_for_turn_complete(&codex).await;
    codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "What did you hear?".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_turn_complete(&codex).await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for (index, (request, id)) in requests
        .iter()
        .zip(["newer", "file_tool_audio", "file_tool_audio"])
        .enumerate()
    {
        assert_eq!(
            request.message_input_audio_file_ids("user"),
            [id],
            "request {index}"
        );
        assert!(request.body_contains_text("Two recordings"));
        assert_eq!(
            request.inputs_of_type("compaction_trigger").len(),
            usize::from(index < 2)
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_compact_v2_token_estimate_ignores_message_bookkeeping_and_json_escaping()
-> Result<()> {
    skip_if_no_network!(Ok(()));

    let harness = TestCodexHarness::with_auto_env_builder(
        test_codex().with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing()),
    )
    .await?;
    let escaped_text = "a \"quoted\" line\nand\\path";
    let plain_text = "x".repeat(escaped_text.len());
    let mut estimates = Vec::new();
    for (id, text, metadata) in [
        (
            "msg_1",
            plain_text.as_str(),
            json!({
                "turn_id": "turn-1",
                "create_time": 1,
                "content_item_kinds": ["unknown"],
            }),
        ),
        (
            "msg_019f0000-0000-7000-8000-000000000001",
            escaped_text,
            json!({
                "turn_id": "019f0000-0000-7000-8000-000000000002",
                "create_time": 1_700_000_000.123,
                "content_item_kinds": ["user.text"],
            }),
        ),
    ] {
        let codex = harness
            .test()
            .thread_manager
            .start_thread(StartThreadOptions {
                environments: Some(vec![harness.test().executor_environment().request()]),
                ..StartThreadOptions::new(harness.test().config.clone())
            })
            .await?
            .thread;
        let message = json!({
            "type": "message",
            "id": id,
            "role": "user",
            "content": [{"type": "input_text", "text": text}],
            "internal_chat_message_metadata_passthrough": metadata,
        });
        codex
            .inject_response_items(vec![serde_json::from_value(message.clone())?])
            .await?;
        let mock = mount_sse_once(harness.server(), compact_response()).await;
        codex.submit(Op::Compact).await?;
        wait_for_turn_complete(&codex).await;

        estimates.push(codex.token_usage_info().await.context("token usage")?);
        assert_eq!(
            mock.single_request()
                .input()
                .into_iter()
                .find(|item| item["id"] == id),
            Some(message),
        );
        codex.shutdown_and_wait().await?;
    }

    assert_eq!(estimates[0], estimates[1]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_compact_v2_trims_tool_search_output_to_empty_tools_array() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let call_id = "tool-search-1";
    let tools = json!([{
        "type": "namespace", "name": "codex_app", "description": "Codex app tools.",
        "tools": [{
            "type": "function", "name": "oversized_dynamic_tool", "description": "x".repeat(20_000),
            "parameters": {"type": "object", "properties": {}, "additionalProperties": false},
            "strict": false, "defer_loading": true,
        }],
    }]);
    for (context_window, expected_tools) in [(200_000, &tools), (2_000, &json!([]))] {
        let harness = TestCodexHarness::with_builder(
            test_codex()
                .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
                .with_config(move |config| {
                    configure_search_capable_model(config);
                    config.model_context_window = Some(context_window);
                }),
        )
        .await?;
        let codex = &harness.test().codex;
        let history = [
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "find the tool"}]}),
            json!({"type": "tool_search_call", "call_id": call_id, "execution": "client", "arguments": {"query": "oversized deferred tool"}}),
            json!({"type": "tool_search_output", "call_id": call_id, "status": "completed", "execution": "client", "tools": &tools}),
        ]
        .into_iter()
        .map(serde_json::from_value)
        .collect::<serde_json::Result<Vec<ResponseItem>>>()?;
        codex.inject_response_items(history).await?;
        let mock = mount_sse_once(harness.server(), compact_response()).await;
        codex.submit(Op::Compact).await?;
        wait_for_turn_complete(codex).await;

        let request = mock.single_request();
        assert_eq!(request.path(), "/v1/responses");
        assert_eq!(request.inputs_of_type("compaction_trigger").len(), 1);
        assert!(
            request
                .inputs_of_type("tool_search_call")
                .iter()
                .any(|item| item["call_id"] == call_id)
        );
        let output = request.tool_search_output(call_id);
        assert_eq!(&output["tools"], expected_tools);
        assert_eq!(output["call_id"], call_id);
        assert_eq!(output["status"], "completed");
        assert_eq!(output["execution"], "client");
    }
    Ok(())
}

#[test_case(false; "request_instructions")]
#[test_case(true; "recorded_instructions")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_compact_v2_trim_estimate_uses_session_base_instructions(
    incremental_tools: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let short_instructions = "session base instructions";
    let medium_instructions = format!("{short_instructions} {}", "x".repeat(16_000));
    let long_instructions = format!("{short_instructions} {}", "x".repeat(40_000));
    let trailing_output = "x".repeat(12_000);
    for (instructions, expected_output) in [
        (short_instructions, trailing_output.as_str()),
        (medium_instructions.as_str(), trailing_output.as_str()),
        (
            long_instructions.as_str(),
            CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE,
        ),
    ] {
        let harness = TestCodexHarness::with_builder(
            test_codex()
                .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
                .with_model_info_override("gpt-5.4", move |model| {
                    model.use_responses_lite = incremental_tools;
                })
                .with_config({
                    let instructions = instructions.to_string();
                    move |config| {
                        config.model_context_window = Some(12_000);
                        config.base_instructions = Some(instructions);
                        if incremental_tools {
                            config
                                .features
                                .enable(Feature::IncrementalTools)
                                .expect("enable incremental tools");
                        }
                    }
                }),
        )
        .await?;
        let codex = &harness.test().codex;
        let history = [
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "older user"}]}),
            json!({"type": "function_call", "call_id": "retained", "name": "exec_command", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "retained", "output": "retained output"}),
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "user boundary"}]}),
            json!({"type": "function_call", "call_id": "trailing", "name": "exec_command", "arguments": "{}"}),
            json!({"type": "function_call_output", "call_id": "trailing", "output": &trailing_output}),
        ]
        .into_iter()
        .map(serde_json::from_value)
        .collect::<serde_json::Result<Vec<ResponseItem>>>()?;
        codex.inject_response_items(history).await?;
        let mock = mount_sse_once(harness.server(), compact_response()).await;
        codex.submit(Op::Compact).await?;
        wait_for_turn_complete(codex).await;

        let request = mock.single_request();
        assert_eq!(request.path(), "/v1/responses");
        assert_eq!(request.inputs_of_type("compaction_trigger").len(), 1);
        let mut instruction_text = request.instructions_text();
        if instruction_text.starts_with("Base instructions, part 1.") {
            instruction_text.clear();
            for item in request
                .input()
                .into_iter()
                .skip_while(|item| item["type"] == "additional_tools")
                .take_while(|item| {
                    item["internal_chat_message_metadata_passthrough"]["content_item_kinds"]
                        == json!(["model.base_instructions.part"])
                })
            {
                assert!(serde_json::to_vec(&item)?.len() <= 40_000);
                let text = item["content"][0]["text"]
                    .as_str()
                    .context("base instruction part")?;
                let (_, payload) = text
                    .split_once(" UTF-8 bytes):\n")
                    .context("base instruction payload")?;
                instruction_text.push_str(payload);
            }
        }
        assert_eq!(instruction_text, instructions);
        assert!(request.has_function_call("retained"));
        assert!(request.has_function_call("trailing"));
        assert_eq!(
            request.function_call_output_text("retained").as_deref(),
            Some("retained output")
        );
        assert_eq!(
            request.function_call_output_text("trailing").as_deref(),
            Some(expected_output)
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum RecordedBaseInstructions {
    Missing,
    Configured,
    Empty,
}

#[test_case(RecordedBaseInstructions::Missing; "declarations_without_instructions")]
#[test_case(RecordedBaseInstructions::Configured; "declarations_with_instructions")]
#[test_case(RecordedBaseInstructions::Empty; "declarations_with_empty_instructions")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_compact_v2_injected_tools_preserve_base_instructions(
    recorded_instructions: RecordedBaseInstructions,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let instructions = "Preserve these configured instructions during compaction.";
    let harness = TestCodexHarness::with_auto_env_builder(
        test_codex()
            .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
            .with_model_info_override("gpt-5.4", |model| {
                model.use_responses_lite = true;
            })
            .with_config(move |config| {
                config.base_instructions = Some(instructions.to_string());
                config
                    .features
                    .disable(Feature::IncrementalTools)
                    .expect("disable incremental tools");
            }),
    )
    .await?;
    let codex = &harness.test().codex;
    let tools = json!({
        "type": "additional_tools", "role": "developer",
        "id": "at_00000000-0000-7000-8000-000000000001",
        "tools": [{
            "type": "function", "name": "injected_tool", "description": "Injected tool.",
            "parameters": {"type": "object", "properties": {}, "additionalProperties": false},
            "strict": false,
        }],
    });
    let mut history = vec![
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "compact this history"}]}),
        tools.clone(),
    ];
    let expected_instructions = match recorded_instructions {
        RecordedBaseInstructions::Missing | RecordedBaseInstructions::Configured => instructions,
        RecordedBaseInstructions::Empty => "",
    };
    if !matches!(recorded_instructions, RecordedBaseInstructions::Missing) {
        history.push(json!({
            "type": "message", "role": "developer",
            "content": [{"type": "input_text", "text": expected_instructions}],
            "internal_chat_message_metadata_passthrough": {
                "content_item_kinds": ["model.base_instructions"],
            },
        }));
    }
    codex
        .inject_response_items(
            history
                .into_iter()
                .map(serde_json::from_value)
                .collect::<serde_json::Result<Vec<ResponseItem>>>()?,
        )
        .await?;
    let mock = mount_sse_once(harness.server(), compact_response()).await;
    codex.submit(Op::Compact).await?;
    wait_for_turn_complete(codex).await;

    let request = mock.single_request();
    let base_instructions = request
        .inputs_of_type("message")
        .into_iter()
        .filter(|item| {
            item["internal_chat_message_metadata_passthrough"]["content_item_kinds"]
                .as_array()
                .is_some_and(|kinds| kinds.contains(&json!("model.base_instructions")))
        })
        .map(|item| item["content"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        base_instructions,
        vec![json!([{"type": "input_text", "text": expected_instructions}])]
    );
    assert_eq!(request.inputs_of_type("additional_tools"), vec![tools]);
    assert_eq!(
        request.inputs_of_type("compaction_trigger"),
        vec![json!({"type": "compaction_trigger"})]
    );
    Ok(())
}
