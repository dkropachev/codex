use codex_login::CODEX_ACCESS_TOKEN_ENV_VAR;
use codex_login::CODEX_API_KEY_ENV_VAR;
use codex_login::OPENAI_API_KEY_ENV_VAR;
use core_test_support::responses::ev_completed;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex_exec::test_codex_exec;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

const TEST_CHATGPT_ID_TOKEN: &str = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJlbWFpbCI6InVzZXJAZXhhbXBsZS5jb20iLCJlbWFpbF92ZXJpZmllZCI6dHJ1ZSwiaHR0cHM6Ly9hcGkub3BlbmFpLmNvbS9hdXRoIjp7ImNoYXRncHRfdXNlcl9pZCI6InVzZXItMTIzNDUiLCJ1c2VyX2lkIjoidXNlci0xMjM0NSIsImNoYXRncHRfcGxhbl90eXBlIjoicHJvIiwiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjb3VudC0xMjMifX0.c2ln";
const ACCOUNT_POOL_CONFIG: &str = r#"
model = "ignored-model"

[account_pool]
enabled = true
default_pool = "primary"

[account_pool.pools.primary]
provider = "openai"
policy = "drain"
accounts = ["member"]
"#;

fn account_auth(access_token: &str) -> serde_json::Value {
    json!({
        "auth_mode": "chatgpt",
        "tokens": {
            "id_token": TEST_CHATGPT_ID_TOKEN,
            "access_token": access_token,
            "refresh_token": "pool-refresh-token",
            "account_id": "account-123"
        },
        "last_refresh": "2099-01-01T00:00:00Z"
    })
}

fn write_file_account_auth(
    test: &core_test_support::test_codex_exec::TestCodexExecBuilder,
    access_token: &str,
) -> anyhow::Result<()> {
    std::fs::write(test.home_path().join("config.toml"), ACCOUNT_POOL_CONFIG)?;
    let account_home = test.home_path().join("accounts").join("member");
    std::fs::create_dir_all(&account_home)?;
    std::fs::write(
        account_home.join("auth.json"),
        serde_json::to_string_pretty(&account_auth(access_token))?,
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_ignore_user_config_preserves_account_pool_auth() -> anyhow::Result<()> {
    let test = test_codex_exec();
    let server = start_mock_server().await;
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    write_file_account_auth(&test, "pool-token")?;
    let response_mock = mount_sse_once(&server, sse(vec![ev_completed("request_0")])).await;

    test.cmd_with_server(&server)
        .env_remove(CODEX_API_KEY_ENV_VAR)
        .env_remove(CODEX_ACCESS_TOKEN_ENV_VAR)
        .env_remove(OPENAI_API_KEY_ENV_VAR)
        .arg("--ignore-user-config")
        .arg("--skip-git-repo-check")
        .arg("-C")
        .arg(&repo_root)
        .arg("echo testing account pool auth")
        .assert()
        .success();
    let request = response_mock.single_request();
    assert_eq!(
        request.header("authorization").as_deref(),
        Some("Bearer pool-token")
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_ignore_user_config_prefers_codex_api_key_over_account_pool() -> anyhow::Result<()> {
    let test = test_codex_exec();
    let server = start_mock_server().await;
    let repo_root = codex_utils_cargo_bin::repo_root()?;
    write_file_account_auth(&test, "pool-token")?;
    let response_mock = mount_sse_once(&server, sse(vec![ev_completed("request_0")])).await;

    test.cmd_with_server(&server)
        .env_remove(CODEX_ACCESS_TOKEN_ENV_VAR)
        .env_remove(OPENAI_API_KEY_ENV_VAR)
        .arg("--ignore-user-config")
        .arg("--skip-git-repo-check")
        .arg("-C")
        .arg(&repo_root)
        .arg("echo testing codex api key precedence")
        .assert()
        .success();
    let request = response_mock.single_request();
    assert_eq!(
        request.header("authorization").as_deref(),
        Some("Bearer dummy")
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_tries_spark_route_when_regular_quota_is_exhausted() -> anyhow::Result<()> {
    let model = "gpt-5.3-codex-spark";
    let test = test_codex_exec();
    let server = start_mock_server().await;
    write_file_account_auth(&test, "pool-token")?;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
            "rate_limit": {
                "allowed": false,
                "limit_reached": true,
                "primary_window": {"used_percent": 100}
            },
            "additional_rate_limits": [{
                "metered_feature": "bengalfox",
                "rate_limit": {
                    "allowed": true,
                    "limit_reached": false,
                    "primary_window": {"used_percent": 0}
                }
            }]
        })))
        .expect(1..)
        .mount(&server)
        .await;
    // Stop at workspace discovery so the test can use the default provider
    // without sending a request to its production inference endpoint.
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/accounts/check"))
        .and(header("authorization", "Bearer pool-token"))
        .respond_with(ResponseTemplate::new(/*s*/ 503))
        .expect(1..)
        .mount(&server)
        .await;
    let chatgpt_url = format!("{}/backend-api", server.uri());
    let catalog_path = test.home_path().join("models.json");
    std::fs::write(
        &catalog_path,
        serde_json::to_vec(&json!({"models": [{
            "slug": model,
            "display_name": "Spark",
            "base_instructions": "Test instructions",
            "supported_reasoning_levels": [],
            "shell_type": "disabled",
            "visibility": "list",
            "supported_in_api": true,
            "priority": 0,
            "support_verbosity": false,
            "truncation_policy": {"mode": "tokens", "limit": 10_000},
            "experimental_supported_tools": []
        }]}))?,
    )?;

    test.cmd()
        .env_remove(CODEX_API_KEY_ENV_VAR)
        .env_remove(CODEX_ACCESS_TOKEN_ENV_VAR)
        .env_remove(OPENAI_API_KEY_ENV_VAR)
        .arg("-c")
        .arg(format!(
            "chatgpt_base_url={}",
            serde_json::to_string(&chatgpt_url)?
        ))
        .arg("-c")
        .arg(format!(
            "model_catalog_json={}",
            serde_json::to_string(&catalog_path)?
        ))
        .args(["--model", model, "--skip-git-repo-check", "hello"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "workspace routing discovery failed",
        ));

    server.verify().await;
    Ok(())
}
