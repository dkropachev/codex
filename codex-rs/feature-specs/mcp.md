# MCP

## Summary

MCP lets Codex connect to external Model Context Protocol servers, expose their tools and resources,
and handle server elicitation. It is user-facing because MCP servers affect available tools,
approval prompts, model-visible tool definitions, and client status surfaces.

## Behavior

Configured MCP servers are started, monitored, and exposed to model turns according to their
configuration and runtime status. MCP tools and resources must be discoverable, bounded, and routed
through the same approval and sandbox-aware tool machinery as built-in tools.

MCP server status is visible through app-server and TUI surfaces. Server failures should be reported
without dropping unrelated servers. MCP elicitation lets a server request structured user input, and
clients must preserve the request schema and user response semantics.

## Entry Points

- [codex-rs/codex-mcp/src/connection_manager.rs](../codex-mcp/src/connection_manager.rs)
- [codex-rs/codex-mcp/src/runtime.rs](../codex-mcp/src/runtime.rs)
- [codex-rs/core/src/mcp.rs](../core/src/mcp.rs)
- [codex-rs/core/src/session/mcp.rs](../core/src/session/mcp.rs)
- [codex-rs/core/src/mcp_tool_call.rs](../core/src/mcp_tool_call.rs)
- [codex-rs/core/src/mcp_tool_exposure.rs](../core/src/mcp_tool_exposure.rs)
- [codex-rs/app-server-protocol/src/protocol/v2/mcp.rs](../app-server-protocol/src/protocol/v2/mcp.rs)
- [codex-rs/app-server/src/request_processors/mcp_processor.rs](../app-server/src/request_processors/mcp_processor.rs)
- [codex-rs/cli/src/mcp_cmd.rs](../cli/src/mcp_cmd.rs)

## Subfeatures

### MCP Server Connections

#### Entry Points

- [codex-rs/codex-mcp/src/connection_manager.rs](../codex-mcp/src/connection_manager.rs)
- [codex-rs/codex-mcp/src/runtime.rs](../codex-mcp/src/runtime.rs)
- [codex-rs/core/src/session/mcp.rs](../core/src/session/mcp.rs)
- [codex-rs/app-server/src/mcp_refresh.rs](../app-server/src/mcp_refresh.rs)

#### Invariants

- One failing server does not hide status for unrelated servers.
- Server status refreshes do not mutate tool-call history.
- Server startup errors are visible to clients.

### MCP Tools And Resources

#### Entry Points

- [codex-rs/core/src/mcp_tool_call.rs](../core/src/mcp_tool_call.rs)
- [codex-rs/core/src/mcp_tool_exposure.rs](../core/src/mcp_tool_exposure.rs)
- [codex-rs/core/src/tools/handlers/mcp.rs](../core/src/tools/handlers/mcp.rs)
- [codex-rs/core/src/tools/handlers/mcp_resource.rs](../core/src/tools/handlers/mcp_resource.rs)
- [codex-rs/app-server/src/request_processors/mcp_processor.rs](../app-server/src/request_processors/mcp_processor.rs)

#### Invariants

- MCP tool definitions are bounded before they enter model-visible context.
- MCP tool calls preserve server/tool identity through approval, execution, and result reporting.
- MCP resources and resource templates are listed and read through explicit resource APIs.

### MCP Elicitation

#### Entry Points

- [codex-rs/codex-mcp/src/elicitation.rs](../codex-mcp/src/elicitation.rs)
- [codex-rs/codex-mcp/src/auth_elicitation.rs](../codex-mcp/src/auth_elicitation.rs)
- [codex-rs/app-server/src/request_processors/mcp_processor.rs](../app-server/src/request_processors/mcp_processor.rs)
- [codex-rs/tui/src/bottom_pane/mcp_server_elicitation.rs](../tui/src/bottom_pane/mcp_server_elicitation.rs)

#### Invariants

- Elicitation requests preserve the server-provided schema.
- User responses are associated with the elicitation request they answer.
- Authentication elicitation does not expose sensitive values in status displays.

## Invariants

- MCP server failures are isolated by server.
- MCP tools/resources enter model context only through bounded exposure paths.
- MCP tool calls preserve server and tool identity throughout execution.
- Elicitation requests and responses are correlated explicitly.

## Test Places

### agent-e2e (agent behavior under core integration tests)

#### Description

Agent coverage should exercise MCP tool metadata, tool exposure, resource and file behavior, hook
interaction, and model-turn routing through MCP clients.

#### Test cases

- MCP client tool-call behavior is covered part 1: codex-rs/core/tests/suite/rmcp_client.rs:local_stdio_server_uses_runtime_fallback_cwd_when_config_omits_cwd,remote_stdio_env_var_source_does_not_copy_local_env,stdio_image_responses_are_sanitized_for_text_only_model,stdio_image_responses_preserve_original_detail_metadata,stdio_image_responses_round_trip,stdio_mcp_parallel_tool_calls_default_false_runs_serially,stdio_mcp_parallel_tool_calls_opt_in_runs_concurrently,stdio_mcp_read_only_tool_calls_run_concurrently_without_server_opt_in
- MCP client tool-call behavior is covered part 2: codex-rs/core/tests/suite/rmcp_client.rs:openai_form_capability_is_advertised_to_mcp_servers,openai_form_capability_is_not_advertised_by_default,shutdown_cancels_startup_prewarm_waiting_for_mcp_startup,stdio_image_responses_resize_large_image,stdio_mcp_tool_call_includes_sandbox_state_meta,stdio_server_propagates_explicit_local_env_var_source,stdio_server_propagates_whitelisted_env_vars,stdio_server_round_trip,stdio_server_uses_configured_cwd_before_runtime_fallback,streamable_http_tool_call_round_trip,streamable_http_with_oauth_round_trip
- MCP hook interaction is covered: codex-rs/core/tests/suite/hooks_mcp.rs:post_tool_use_records_mcp_tool_payload_and_context_with_legacy_prefixed_names,post_tool_use_records_mcp_tool_payload_and_context_with_non_prefixed_names,pre_tool_use_blocks_mcp_tool_before_execution_with_legacy_prefixed_names,pre_tool_use_blocks_mcp_tool_before_execution_with_non_prefixed_names,pre_tool_use_rewrites_mcp_tool_before_execution
- OpenAI file MCP behavior is covered: codex-rs/core/tests/suite/openai_file_mcp.rs:codex_apps_file_params_omit_fields_absent_from_tool_schema,codex_apps_file_params_pass_uploaded_file_to_post_tool_use_hook
- MCP turn metadata is covered: codex-rs/core/tests/suite/mcp_turn_metadata.rs:apps_prompt_with_auto_review_routes_actual_mcp_approval_to_guardian,approved_mcp_tool_call_metadata_records_prior_user_input_request,mcp_tool_call_metadata_uses_captured_step_after_request_user_input
- Large incremental exec updates preserve escaped payloads and history prefixes in bounded items: codex-rs/core/tests/suite/incremental_tool_item_budget_tests.rs:incremental_exec_refresh_splits_large_updates_without_rewriting_history

### app-server-api (app-server API behavior)

#### Description

App-server coverage should exercise MCP tool APIs, resource APIs, server status, and elicitation
request/response behavior.

#### Test cases

- MCP resource API behavior is covered: codex-rs/app-server/tests/suite/v2/mcp_resource.rs:local_executor_does_not_expose_cloud_skills,mcp_resource_read_preserves_protocol_errors,mcp_resource_read_returns_contents_and_declines_elicitation_without_thread,mcp_resource_read_returns_error_for_unknown_thread,mcp_resource_read_returns_resource_contents,missing_cloud_provider_does_not_expose_skills_namespace
- MCP elicitation API behavior is covered: codex-rs/app-server/tests/suite/v2/mcp_server_elicitation.rs:mcp_server_form_elicitation_round_trip,mcp_server_openai_form_elicitation_round_trip,openai_form_capability_follows_the_turn_starting_connection
- MCP server status API behavior is covered: codex-rs/app-server/tests/suite/v2/mcp_server_status.rs:mcp_server_status_list_keeps_tools_for_sanitized_name_collisions,mcp_server_status_list_returns_raw_server_and_tool_names,mcp_server_status_list_tools_and_auth_only_skips_slow_inventory_calls,mcp_server_status_list_uses_thread_project_local_config
- MCP tool API behavior is covered: codex-rs/app-server/tests/suite/v2/mcp_tool.rs:mcp_server_tool_call_forwards_url_elicitation,mcp_server_tool_call_returns_error_for_unknown_thread,mcp_server_tool_call_returns_tool_result,mcp_server_tool_call_round_trips_elicitation,mcp_tool_call_completion_notification_contains_truncated_large_result

### cli (main CLI command behavior)

#### Description

CLI coverage should exercise MCP server configuration commands.

#### Test cases

- Disabling local OAuth storage skips login and logout while preserving the issuer-bound callback URL in the server configuration: codex-rs/cli/tests/mcp__add_remove.rs:disabled_oauth_store_skips_local_login_and_reports_skipped_logout
- MCP add/remove and issuer-bound OAuth callback persistence across concurrent config edits are covered: codex-rs/cli/tests/mcp__add_remove.rs:add_and_login_discover_oauth_through_configured_http_proxy,add_and_remove_server_updates_global_config,add_cant_add_command_and_url,add_persists_issuer_bound_callback_before_starting_oauth,add_rejects_blank_client_credentials_before_saving,add_streamable_http_rejects_removed_flag,add_streamable_http_with_custom_env_var,add_streamable_http_with_oauth_options,add_streamable_http_without_manual_token,add_with_env_preserves_key_order_and_values,npm_server_names_round_trip_through_cli,profile_mcp_reports_legacy_profile_migration
- MCP list/get CLI behavior is covered: codex-rs/cli/tests/mcp__list.rs:api_key_auth_exposes_api_curated_plugin_mcp_servers,get_disabled_server_shows_single_line,get_reports_removal_scope_for_profile_servers,list_and_get_redact_http_headers_helper,list_and_get_render_expected_output,list_discovers_local_oauth_server_through_environment_proxy,list_reports_unknown_auth_status_when_oauth_discovery_is_rate_limited,list_shows_empty_state,list_with_macos_proxy_resolution_does_not_panic

### tui-e2e (full terminal TUI behavior)

#### Description

Full TUI coverage should exercise MCP startup-warning interaction and elicitation form submission
flows in a live terminal session.

#### Test cases

- MCP startup-warning interaction works in live TUI: codex-rs/tui/tests/suite/mcp__live.rs:mcp_startup_warning_interaction_works_in_live_tui
- MCP elicitation form submission works in live TUI: codex-rs/tui/tests/suite/mcp__live.rs:mcp_elicitation_form_submission_works_in_live_tui

### tui-component (focused TUI component behavior)
- MCP startup warning rendering and interaction state are covered part 1: codex-rs/tui/src/chatwidget/tests/mcp_startup.rs:app_server_mcp_startup_after_lag_can_settle_without_starting_updates,app_server_mcp_startup_completed_failure_does_not_carry_into_the_next_round,app_server_mcp_startup_failure_renders_warning_history,app_server_mcp_startup_lag_reports_only_explicit_cancellations,app_server_mcp_startup_lag_settles_startup_and_tracks_new_starts,app_server_mcp_startup_late_failure_does_not_reopen_the_next_round,app_server_mcp_startup_next_reported_start_reactivates_progress,app_server_mcp_startup_reports_cancellation_after_lag
- MCP startup warning rendering and interaction state are covered part 2: codex-rs/tui/src/chatwidget/tests/mcp_startup.rs:app_server_mcp_startup_reports_failure_after_lag,inline_review_submits_during_mcp_startup,mcp_apps_readiness_retries_an_in_flight_installed_mention_lookup,mcp_startup_complete_does_not_clear_running_task,mcp_startup_complete_preserves_review_status,mcp_startup_dedupes_same_round_duplicate_failure_warning,mcp_startup_failure_restores_running_status_header,mcp_startup_header_booting_snapshot
- MCP startup warning rendering and interaction state are covered part 3: codex-rs/tui/src/chatwidget/tests/mcp_startup.rs:mcp_startup_ignores_status_for_other_thread,mcp_startup_updates_preserve_streaming_status_suppression,mcp_startup_warning_identity_survives_resume_and_task_switch,pending_mcp_startup_dispatches_queued_slash_commands,pending_mcp_startup_does_not_block_queued_follow_up,pending_mcp_startup_does_not_drain_follow_up_before_review_starts,pending_mcp_startup_does_not_reject_queued_compaction,pending_mcp_startup_does_not_unblock_external_review
- MCP startup warning rendering and interaction state are covered part 4: codex-rs/tui/src/chatwidget/tests/mcp_startup.rs:pending_mcp_startup_does_not_unblock_foreground_compaction,pending_mcp_startup_does_not_unblock_foreground_shell,reported_mcp_startup_rechecks_an_identical_failure_after_lag,review_and_fork_during_mcp_startup_preserve_drafts_when_foreground_work_is_pending,review_opens_during_mcp_startup,turn_start_preserves_active_mcp_startup_header,turn_start_replaces_idle_completed_mcp_startup_header

#### Description

Focused TUI coverage should exercise MCP startup warning rendering, startup warning interaction
state, and elicitation form rendering and response state.

#### Test cases

- MCP elicitation form parsing and approval metadata are covered: codex-rs/tui/src/bottom_pane/mcp_server_elicitation.rs:empty_object_schema_uses_approval_actions,empty_tool_approval_schema_uses_approval_actions,parses_boolean_form_request,plugin_tool_suggestion_meta_without_install_url_is_parsed_into_request_payload,tool_approval_display_params_prefer_explicit_display_order,tool_suggestion_meta_is_parsed_into_request_payload
- MCP elicitation response and queue state are covered: codex-rs/tui/src/bottom_pane/mcp_server_elicitation.rs:ctrl_c_cancels_elicitation,empty_tool_approval_schema_always_allow_sets_persist_meta,empty_tool_approval_schema_session_choice_sets_persist_meta,horizontal_list_keys_move_between_select_fields,queues_requests_fifo,resolved_request_dismisses_overlay_without_emitting_events,submit_sends_accept_with_typed_content,switching_fields_clears_length_validation_flash,text_fields_inherit_composer_chord_context_and_submit_binding
- MCP elicitation form rendering is covered: codex-rs/tui/src/bottom_pane/mcp_server_elicitation.rs:approval_form_tool_approval_snapshot,approval_form_tool_approval_with_param_summary_snapshot,approval_form_tool_approval_with_persist_options_snapshot,boolean_form_snapshot,message_only_form_snapshot,message_only_form_with_persist_options_snapshot

### login-auth (auth and login behavior)

#### Description

MCP auth elicitation is MCP-server interaction state, not Codex login, logout, token refresh,
credential selection, or cached auth behavior.

#### Status

Not covered

### rmcp-client (MCP client transport and resource behavior)

#### Description

MCP client coverage should exercise lower-level resource and streamable HTTP client behavior used
by the MCP feature.

#### Test cases

- RMCP process cleanup behavior is covered: codex-rs/rmcp-client/tests/mcp__process_group_cleanup.rs:drop_kills_wrapper_process_group,shutdown_kills_initialized_stdio_server_with_in_flight_operation
- RMCP process cleanup preserves configured relative executable resolution: codex-rs/rmcp-client/tests/mcp__process_group_cleanup.rs:drop_kills_wrapper_process_group
- RMCP resource behavior is covered: codex-rs/rmcp-client/tests/mcp__resources.rs:rmcp_client_can_list_and_read_resources,rmcp_client_preserves_each_resource_error
- RMCP streamable HTTP OAuth startup behavior is covered: codex-rs/rmcp-client/tests/streamable_http_oauth_startup.rs:oauth_startup_child,persisted_credentials_auth_status_child,refreshes_expired_persisted_token_before_initialize,reports_auth_status_for_persisted_credentials
- RMCP streamable HTTP remote behavior, including nonblocking executor status probes, is covered: codex-rs/rmcp-client/tests/mcp__streamable_http_remote.rs:streamable_http_discovery_timeout_unblocks_remote_executor,streamable_http_handshake_timeout_unblocks_remote_executor,streamable_http_remote_client_round_trips_through_exec_server
- Tool listing failures retain the HTTP status for startup diagnostics: codex-rs/rmcp-client/tests/mcp__streamable_http_recovery.rs:failed_tools_list_preserves_http_status_for_startup
- RMCP streamable HTTP recovery behavior is covered: codex-rs/rmcp-client/tests/mcp__streamable_http_recovery.rs:streamable_http_401_challenge_is_a_tool_error_without_replay,streamable_http_401_does_not_trigger_recovery,streamable_http_403_finds_bearer_challenge_in_later_header_value,streamable_http_403_scope_challenge_returns_insufficient_scope,streamable_http_404_recovery_only_retries_once,streamable_http_404_session_expiry_recovers_and_retries_once,streamable_http_initialize_retries_json_rpc_transient_status,streamable_http_initialize_retries_remote_no_response_error,streamable_http_initialize_retries_transient_http_status,streamable_http_non_session_failure_does_not_trigger_recovery,streamable_http_retries_initialized_notification_status,streamable_http_session_recovery_retries_initialize_failure,streamable_http_tools_list_retries_json_rpc_transient_status,streamable_http_tools_list_retries_transient_http_status

### codex-api (Codex API client and protocol behavior)

#### Description

MCP does not change lower-level Codex API client or protocol behavior in the codex-api crate.

#### Status

Not covered

### exec-cli (codex exec CLI behavior)

#### Description

Exec CLI coverage should exercise non-interactive execution behavior when required MCP servers
cannot start.

#### Test cases

- Required MCP server exec failure behavior is covered: codex-rs/exec/tests/suite/mcp__required_exit.rs:exits_non_zero_when_required_mcp_server_fails_to_initialize
- Failed discovery falls back to initialization and reports the initialization status once: codex-rs/exec/tests/suite/mcp__required_exit.rs:failed_discovery_reports_the_initialize_status_once
- Optional HTTP server failures, startup grace, and explicit log filters are covered: codex-rs/exec/tests/suite/mcp__required_exit.rs:explicit_rust_log_preserves_http_mcp_worker_diagnostics,optional_http_mcp_failure_is_reported_once_without_endpoint_credentials,optional_http_mcp_pending_at_grace_is_reported

### otel (telemetry and export behavior)

#### Description

MCP does not currently define telemetry, metric, or export contract changes.

#### Status

Not covered

### exec-server (exec-server service boundary behavior)

#### Description

MCP does not change exec-server process, filesystem, HTTP, relay, or WebSocket behavior.

#### Status

Not covered

## Test Generation Notes

Generate tests for server startup success/failure, status refresh, tool exposure bounds, tool-call
identity preservation, resource listing and reading, elicitation request/response correlation,
sensitive-value masking, and CLI server management.
