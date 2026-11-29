//! Scoped permissions remain lossless and bounded at the outgoing request boundary.

use anyhow::Result;
use codex_core::config::Constrained;
use codex_features::Feature;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_permission_requests_bound_saved_command_prefixes() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let prefix = format!("permission-bound-{}", "quoted \"é".repeat(/*n*/ 2_000));
    let saved_prefix = prefix.clone();
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_config(move |config| {
            config
                .features
                .enable(Feature::PerEnvironmentContext)
                .unwrap();
            config.features.enable(Feature::ContentItemKinds).unwrap();
            config.include_permissions_instructions = true;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config
                .permissions
                .set_permission_profile(PermissionProfile::read_only())
                .unwrap();
            let rules = config.codex_home.join("rules");
            std::fs::create_dir_all(&rules).unwrap();
            std::fs::write(
                rules.join("bounded.rules"),
                format!(
                    "prefix_rule(pattern=[{}], decision=\"allow\")",
                    serde_json::to_string(&saved_prefix).unwrap()
                ),
            )
            .unwrap();
        })
        .build_with_auto_env(&server)
        .await?;
    let mock = responses::mount_sse_once(&server, responses::sse_completed("done")).await;
    test.submit_text_turn("Describe the selected environment's permissions.")
        .await?;
    let request = mock.single_request();
    test.codex.shutdown_and_wait().await?;
    let items: Vec<_> = request
        .input()
        .into_iter()
        .filter(|item| {
            item["internal_chat_message_metadata_passthrough"]["content_item_kinds"]
                == serde_json::json!(["permissions.scoped_instructions"])
        })
        .collect();
    assert!(items.len() > 1);
    let mut restored = String::new();
    for item in items {
        assert!(serde_json::to_vec(&item)?.len() <= 1_000);
        let text = item["content"][0]["text"].as_str().unwrap();
        let payload = text.split_once(" UTF-8 bytes):\n").unwrap().1;
        restored.push_str(payload.strip_suffix("</permissions instructions>").unwrap());
    }
    let rendered_prefix = codex_protocol::models::format_allow_prefixes(vec![vec![prefix]])
        .expect("saved prefix text");
    assert_eq!(restored.matches(&rendered_prefix).count(), 1);
    Ok(())
}
