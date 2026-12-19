# Account Pool

## Summary

Account pools let a user configure multiple Codex-capable ChatGPT accounts and use them as one
logical account. Codex smooths quota load across eligible pool members while preserving prompt-cache
locality for each conversation or session. Account choice is pinned for each model operation, and
failover happens only at safe retry boundaries when the expected limit wait outweighs the cache cost.

## Behavior

Account-pool behavior is defined by configuration, member selection, cache-aware switching, usage
refresh, request routing, WebSocket identity, CLI maintenance, and status reporting.

### Goals And Non-Goals

Goals:

- Group multiple named ChatGPT accounts into a single logical pool account.
- Route model requests through a configured default pool when account pooling is enabled.
- Support predictable member selection policies:
  - `drain`: use the first available member until it is unavailable or exhausted.
  - `load_balance`: choose healthy members for cold affinities and preserve cache locality for warm
    or hot affinities unless another member is materially healthier.
- Retry eligible usage-limit failures with the next available member before surfacing the error.
- Keep account-pool state inspectable through CLI and app-server account APIs.
- Preserve normal Codex auth behavior when account pooling is disabled.

Non-goals:

- Combining quota across accounts at the provider. A pool is client-side routing, not a server-side
  entitlement merge.
- Pooling API-key, Bedrock, local, or OSS provider accounts.
- Sharing tokens between accounts.
- Automatically creating or logging in pool member accounts.
- Hiding selected-member diagnostics from clients. A logical pool account still exposes which
  physical member was used.

### Terminology

- Pool: named logical account configured in `config.toml`.
- Member: named account stored under `CODEX_HOME/accounts/<account-id>/auth.json`.
- Default pool: pool used by ordinary Codex requests when pooling is enabled.
- Usage bucket: usage class used for member selection and exhaustion tracking. Current buckets are
  `regular` and `spark`.
- Affinity key: cache-locality key derived from the existing `ModelClient::prompt_cache_key()`.
- Assignment: process-local mapping from pool id, usage bucket, and affinity key to the selected
  member and recent cache metadata.
- Operation: one pinned ModelClient action, such as streaming, realtime setup, WebSocket prewarm,
  compaction, or memory summarization.

### Configuration

Account pools are disabled by default. They are enabled only by explicit `[account_pool]`
configuration.

```toml
[account_pool]
enabled = true
default_pool = "codex-pro"

[account_pool.pools.codex-pro]
provider = "openai"
accounts = ["work-pro", "personal-pro"]
policy = "load_balance"
auto_consume_resets = false
auto_consume_credits = false
fallback_priority = "resets_first" # or "credits_first"
```

Config fields:

- `account_pool.enabled`: required to activate the feature. `false` or absent means Codex uses the
  normal single-account auth path.
- `account_pool.default_pool`: optional when exactly one pool is configured. It must reference an
  existing pool when present.
- `account_pool.pools.<pool-id>.provider`: must be `openai` for the initial feature.
- `account_pool.pools.<pool-id>.accounts`: ordered member account ids. Empty ids, path separators,
  and parent-directory components are invalid. Order is significant for `drain` and tie-breaking.
- `account_pool.pools.<pool-id>.policy`: `drain` or `load_balance`.
- `auto_consume_resets` and `auto_consume_credits`: default to `false`. Availability is visible
  regardless of permission. These are routing permissions; backend charging can race usage data.
- `fallback_priority`: `resets_first` (default) or `credits_first`. Disabled or unavailable resources
  are skipped.

Codex fails config loading with an actionable error when enabled pool config has no pools, a missing
default pool reference, a non-OpenAI provider, an empty member list, or an unsafe member id.

### Account Storage

Pool members use the existing named-account storage layout:

```text
CODEX_HOME/
  accounts/
    work-pro/
      auth.json
    personal-pro/
      auth.json
```

Pool members must use managed ChatGPT auth. Missing credentials or non-ChatGPT auth do not
invalidate the whole pool; that member is unavailable and selection continues with the next eligible
member. Member-level errors are surfaced in pool status. Pool member auth uses the configured
credential store mode and resolved keyring backend, matching the default account.

### Selection Semantics

Common rules:

- Normal model requests use the `regular` bucket.
- Models or request paths that consume a distinct Spark limit use the `spark` bucket.
- Selection is keyed by pool id, usage bucket, and affinity key. Different conversations, sessions,
  and buckets can keep separate assignments.
- Selection prefers included quota across eligible members before either fallback resource.
- Known exhausted capacity is distinct from unknown usage. Known credit-dependent members are
  skipped when credit consumption is disabled; unavailable usage retains best-effort cached routing.
- Missing credentials or unsupported credentials make a member unavailable for selection and record a
  member-level status error.
- Selecting a member for a model operation stores or updates the assignment for that selection key.
- Account choice is pinned for the entire ModelClient operation. Codex must not switch accounts
  mid-stream, during realtime setup, during WebSocket prewarm, or after compaction or memory
  summarization starts.
- Cached auth reads are non-mutating: startup checks, provider capability checks, account display,
  rate-limit reads, and other cached status reads must not activate a pool member or switch the
  current assignment.
- Ties preserve configured member order.
- If the pool has no permitted capacity, model setup returns `no permitted pool capacity` without
  falling back to another authentication path.

`drain` selects the first configured member that is available and not exhausted for the request
bucket and resource tier. Within a tier, configured order is preserved.

`load_balance` uses fresh usage data and cache heat to choose an available member:

- Cold affinities prefer the healthiest remaining included usage. In fallback tiers they prefer
  more resets or the larger numeric credit balance; unlimited credits rank first and hidden balances
  remain distinct from zero. Exact balance strings are preserved for display.
- Warm affinities keep the assigned member unless it is exhausted, unavailable, or materially worse
  than another member.
- Hot affinities strongly prefer the assigned member and rebalance only when the assigned member is
  exhausted, unavailable, or significantly worse.
- Warm and hot affinity is preserved within an eligible fallback tier, while included quota and
  configured fallback priority take precedence over that affinity.

Cache heat is derived from the latest known cached-token state for the affinity:

- Cold: cached input tokens are below 1,000 and cached ratio is below 20%.
- Warm: cache is present but not hot.
- Hot: cached input tokens are at least 10,000 or cached ratio is at least 50%.

### Usage Refresh

For both policies, Codex refreshes usage snapshots before auth selection when cached usage is
missing or stale. Usage refresh waits at most five seconds for parallel member tasks, including
credential lookup. Timed-out credential refreshes finish in the background to preserve OAuth
rotation and grant-exclusion semantics. Member selection also bounds credential refresh waits and
uses cached credentials on timeout. The refresh is metadata
for choosing or rebalancing an assignment; it must not switch accounts by itself.

Usage refresh should:

- Fetch all pool members in parallel when possible.
- Use each member's own auth token and account id header.
- Query the ChatGPT Codex usage endpoint for the configured backend base URL.
- Compute remaining percentage from the most constrained available window.
- Track separate remaining values and backend usage permission for `regular` and `spark` buckets,
  credit state, reset count, and spending restrictions.
- Bound persisted or in-memory status to small scalar values and short error strings.

Usage refresh must not:

- Persist access tokens outside each member's existing auth storage.
- Log bearer tokens, refresh tokens, or raw auth payloads.
- Block selection indefinitely when one member's usage endpoint hangs or fails.
- Switch the current assignment by itself.

Automatic refresh attempts are throttled to once per minute per pool. Failed refresh attempts count
toward this throttle so an unavailable usage endpoint does not cause repeated refreshes on every auth
selection. Manual refresh entry points may refresh all members and report partial failures, but
manual refresh also does not switch an assignment by itself.

### Request Routing

When account pooling is enabled and a default pool exists:

- Model requests use pool auth instead of default single-account auth.
- Request auth and request headers are derived from the same selected member.
- WebSocket prewarm and the normal request attempt each pin one selected member for that operation.
- Unauthorized recovery and token refresh refresh the credential owner captured by the request,
  even when another member has since become active. Guarded refresh skips credentials that have
  already changed and leaves pool selection unchanged.
- Non-model calls that require the same ChatGPT backend auth use the same auth manager path unless
  they explicitly need the default account.

When account pooling is disabled, no account-pool path affects auth selection, status reporting, or
token refresh.

### Exhaustion And Retry

The selected member may switch on retry only when all of these are true:

- A model request fails before visible assistant output starts.
- The failure is `usage_limit_reached`.
- One or more rate-limit windows in the error are fully exhausted (`used_percent >= 100`).
- The longest estimated wait from all exhausted windows exceeds the cache-cost threshold.
- Another member is available for the same bucket.

`usage_limit_reached` may arrive as an HTTP failure or as a successful stream/WebSocket response
that later reports `response.failed` before assistant output starts. Both forms are eligible for the
same failover rules when they carry a fully exhausted rate-limit window.

Codex evaluates every exhausted window reported by the error, not only named or currently known
window sizes. If `resets_at` is present, Codex uses it to estimate wait time. If it is missing,
Codex uses a bounded estimate from `window_minutes`.

Cache-cost thresholds:

- Cold cache: switch immediately.
- Warm cache: switch when the estimated wait is at least 2 minutes.
- Hot cache: switch when the estimated wait is at least 10 minutes.

The pool must not switch for:

- `usage_not_included`.
- Any usage error after visible or durable assistant output has started.
- Account status reads, rate-limit reads, cached auth/status inspection, or agent/subagent startup.
- Load-balance refresh results by themselves.

Recovery first tries remaining included quota, then enabled fallback resources in configured order.
A reset requires a supported model usage-limit error before visible output; polling and status reads
never redeem resets. Same-account reset recovery does not require the cache-switch threshold.
Accounts selected for their reset availability may still spend enabled credits before producing the
error required for redemption, even with `resets_first`.

Redemption is serialized per credential home across pool references. Under that guard Codex rechecks
usage, retains a stable idempotency key for at most two uncertain POST attempts, and refreshes usage
afterward. Definitive ineffective resets are suppressed until usage confirms recovery. Each turn
attempts reset recovery at most once per member, so stale or ineffective recovery cannot loop.
Exhaustion is cleared only when refreshed usage confirms included capacity.

Exhaustion and redemption state are process-local and may reset across Codex process restarts.

### WebSocket Identity

Responses WebSocket connections are opened with auth headers for the selected account. A live
connection may be reused only while the selected auth identity matches the identity used to open the
connection. If a permitted account-pool failover changes the selected account, the WebSocket session
must drop incremental request state and reconnect with the new account headers.

### CLI Surface

The CLI supports account-pool inspection and maintenance:

- `codex account list`: list default, named, and configured logical pool accounts.
- `codex account limits`: show Codex usage limits for default, named, and pool member accounts.
- `codex account refresh --pool <pool-id>`: refresh token and usage snapshots for all members in a
  pool.
- `codex login status`: report ChatGPT login when the default pool has a usable member without
  activating or switching the selected member.
- `codex login --account <account-id>`: allow logging in a named member account.
- `codex logout --account <account-id>`: allow logging out a named member account.

Pool member accounts should not be duplicated in account list output as ordinary named accounts when
they are already represented by a configured pool.

#### Live Usage In Account Listings

`codex account list` includes live usage beneath each default, pool-member, and standalone account.
Human output shows plan, precise credit balance, primary and secondary quota windows with reset
times, additional model quotas, spending limits and reached-limit reasons, ordinary usage permission,
and available limit-reset credits. Unknown values, unavailable data, unlimited credits, hidden balances,
false permission, and zero balances remain distinguishable.

`codex account list --json` adds a `usage` object to account records and nested pool-member records.
Its fields are `status`, `error`, `rateLimits`, `ordinaryUsageAllowed`, and
`rateLimitResetCreditCount`. Optional values are explicit JSON nulls. Balance strings retain their
precision. Usage status is `available`, `unavailable`, or `error`; lookup failures do not fail the
overall listing or expose raw backend error bodies.

Each distinct credential home is loaded and queried once, concurrently, with a ten-second
asynchronous deadline covering both credential hydration and the usage request. Repeated pool
members reuse the same result. Output preserves default, pool, member, and standalone ordering.
The deadline does not preempt synchronous credential-store or filesystem operations.

Named entries use their own per-home ephemeral credentials first, followed by the configured
persistent store. Explicit ephemeral-only storage has no persistent fallback. `CODEX_ACCESS_TOKEN`
does not replace named credentials for classification or usage. The default entry retains existing
environment-token precedence, including visibility when only an environment credential exists.
Named `credentialStatus` and `authMode` therefore reflect the named home under an environment
override. All supported authentication modes, File/Keyring/Auto/Ephemeral stores, keyring backends,
and authentication routes remain supported. Credentials without usage-backend support retain their
credential status with usage unavailable.

Listing is a passive usage read: it does not select or switch a pool member, consume reset credits,
or opt into Reserve. Credential-loading and usage errors remain isolated to their account; known
credentials retain their status when the usage request fails or times out. If authentication itself
times out before metadata is available, the entry reports invalid credentials and a usage timeout.

### App-Server And TUI Surface

`account/read` returns a logical pool account when a pool is active:

```json
{
  "account": {
    "type": "chatgptPool",
    "id": "codex-pro",
    "activeAccountId": "work-pro",
    "members": [
      {
        "id": "work-pro",
        "email": "work@example.com",
        "planType": "pro",
        "active": true,
        "unavailableReason": null,
        "regularRemaining": 82,
        "sparkRemaining": 100,
        "credits": {"hasCredits": true, "unlimited": false, "balance": "12.3400"},
        "rateLimitResetCreditCount": 3,
        "lastError": null
      }
    ]
  },
  "requiresOpenaiAuth": true
}
```

Fields:

- `activeAccountId`: selected member id, or `null` before any member is selected.
- `members[].active`: true for the active member.
- `members[].unavailableReason`: current reason this member cannot be selected, when known.
- `members[].regularRemaining` and `members[].sparkRemaining`: latest known remaining usage
  percentages, or `null` when unknown.
- `members[].credits`: nullable credit snapshot, with exact nullable balance, availability, and
  unlimited state. A missing snapshot is unknown; a null balance is hidden.
- `members[].rateLimitResetCreditCount`: available on-demand resets, or `null` when unknown.
- `members[].lastError`: latest member-level refresh or auth error.

`account/updated` notifies auth mode and plan type changes. It does not carry full pool member
state; clients should use `account/read` for detailed pool display.

`account/rateLimits/read` returns the backward-compatible primary rate-limit snapshot and may return
`rateLimitsByLimitId` keyed by metered `limit_id`, for example `codex`. This read must not switch the
active pool member.

`account/rateLimits/updated` carries sparse rolling rate-limit updates. Clients should merge
available values into the latest known rate-limit state or refetch. Nullable metadata in an update
does not clear previously observed metadata.

The TUI presents a pool as one ChatGPT account with pool metadata. It displays the active member when
known and falls back to the first usable member for display only when no active member exists. Member
count, unavailable count, remaining usage, and member errors are diagnostic status data and must not
imply account switching.

### Telemetry, Logging, Security, And Compatibility

Logging should be enough to diagnose routing without exposing credentials:

- Pool id.
- Selected member id.
- Selection policy.
- Request bucket.
- Exhaustion reason.
- Usage refresh success or failure counts.

Do not log access tokens, refresh tokens, raw auth JSON, or full usage endpoint bodies when they may
contain account metadata beyond the bounded fields needed for diagnostics.

Member ids are local config identifiers and must be validated before being used as path components.
A pool must not let config escape `CODEX_HOME/accounts`. Each member's auth remains isolated in its
own account directory, and pool status must not expose tokens or raw account payloads.

Existing single-account users see no behavior change. Existing named-account auth files remain
compatible. Sessions created with account pools resume without requiring historical selected-member
state. If account-pool config is removed, Codex returns to default auth behavior.

## Entry Points

- [codex-rs/config/src/config_toml.rs](../config/src/config_toml.rs)
- [codex-rs/core/src/config/mod.rs](../core/src/config/mod.rs)
- [codex-rs/login/src/auth/account_pool.rs](../login/src/auth/account_pool.rs)
- [codex-rs/login/src/auth/manager.rs](../login/src/auth/manager.rs)
- [codex-rs/core/src/session/turn.rs](../core/src/session/turn.rs)
- [codex-rs/core/src/client.rs](../core/src/client.rs)
- [codex-rs/app-server-protocol/src/protocol/v2/account.rs](../app-server-protocol/src/protocol/v2/account.rs)
- [codex-rs/app-server/src/request_processors/account_processor.rs](../app-server/src/request_processors/account_processor.rs)
- [codex-rs/tui/src/app_server_session.rs](../tui/src/app_server_session.rs)
- [codex-rs/tui/src/app/background_requests.rs](../tui/src/app/background_requests.rs)
- [codex-rs/tui/src/app/event_dispatch.rs](../tui/src/app/event_dispatch.rs)
- [codex-rs/cli/src/account_list.rs](../cli/src/account_list.rs)
- [codex-rs/cli/src/account_list_usage.rs](../cli/src/account_list_usage.rs)
- [codex-rs/login/src/auth/manager/stored_auth.rs](../login/src/auth/manager/stored_auth.rs)
- [codex-rs/cli/src/account_refresh.rs](../cli/src/account_refresh.rs)
- [codex-rs/cli/src/account_usage.rs](../cli/src/account_usage.rs)
- [codex-rs/cli/src/login.rs](../cli/src/login.rs)

## Subfeatures

### Configuration And Account Storage

#### Entry Points

- [codex-rs/config/src/config_toml.rs](../config/src/config_toml.rs)
- [codex-rs/core/src/config/mod.rs](../core/src/config/mod.rs)
- [codex-rs/login/src/auth/manager.rs](../login/src/auth/manager.rs)

#### Invariants

- Account pools are opt-in and only apply when enabled config references a valid pool.
- Pool member ids are validated before they are used as account storage path components.
- Member credentials remain isolated in their named account directories.

### Account Selection And Failover

#### Entry Points

- [codex-rs/login/src/auth/account_pool.rs](../login/src/auth/account_pool.rs)
- [codex-rs/core/src/session/turn.rs](../core/src/session/turn.rs)
- [codex-rs/core/src/client.rs](../core/src/client.rs)
- [codex-rs/codex-api/src/sse/responses.rs](../codex-api/src/sse/responses.rs)
- [codex-rs/codex-api/src/endpoint/responses_websocket.rs](../codex-api/src/endpoint/responses_websocket.rs)

#### Invariants

- Mutating model operations select and pin a pool member according to the configured policy.
- Cached account/status reads do not activate or switch pool members.
- `load_balance` stores assignments separately by usage bucket and affinity key.
- Warm and hot affinities keep their assigned member while the cache benefit outweighs the quota
  benefit of switching.
- Allowed generic usage-limit failover retries with another member for the same bucket before
  visible assistant output starts.
- Disallowed usage errors surface without retrying another member.
- WebSocket request state is dropped and reconnected when a permitted failover changes account
  identity.

### Usage Refresh

#### Entry Points

- [codex-rs/login/src/auth/account_pool.rs](../login/src/auth/account_pool.rs)
- [codex-rs/app-server/src/request_processors/account_processor.rs](../app-server/src/request_processors/account_processor.rs)
- [codex-rs/cli/src/account_refresh.rs](../cli/src/account_refresh.rs)

#### Invariants

- Automatic refresh is throttled per pool.
- Refresh metadata can influence selection but does not switch assignments by itself.
- Manual refresh reports partial failures without switching assignments by itself.
- Refresh status is bounded and excludes tokens or raw auth payloads.

### Account Status And CLI

#### Entry Points

- [codex-rs/app-server-protocol/src/protocol/v2/account.rs](../app-server-protocol/src/protocol/v2/account.rs)
- [codex-rs/app-server/src/request_processors/account_processor.rs](../app-server/src/request_processors/account_processor.rs)
- [codex-rs/tui/src/app_server_session.rs](../tui/src/app_server_session.rs)
- [codex-rs/tui/src/app/background_requests.rs](../tui/src/app/background_requests.rs)
- [codex-rs/tui/src/app/event_dispatch.rs](../tui/src/app/event_dispatch.rs)
- [codex-rs/cli/src/account_list.rs](../cli/src/account_list.rs)
- [codex-rs/cli/src/account_usage.rs](../cli/src/account_usage.rs)
- [codex-rs/cli/src/login.rs](../cli/src/login.rs)

#### Invariants

- Pool status includes active member, member availability, remaining usage, and member errors when
  known.
- Rate-limit status reads and updates do not select or switch pool members.
- CLI account commands show configured pools and member diagnostics without duplicating pool members
  as ordinary named accounts.
- CLI login status reflects usable default-pool credentials without activating a member.

## Invariants

- Account pools are used only for configured ChatGPT-backed account IDs.
- Pool selection is tracked per pool id, usage bucket, and affinity key.
- Account choice is pinned for each ModelClient operation.
- `load_balance` prefers healthiest remaining quota for cold affinities and preserves warm or hot
  cache locality unless another member is materially healthier.
- Account switching is limited to fully exhausted `usage_limit_reached` windows before visible
  assistant output starts, and only when the estimated wait exceeds cache cost.
- `usage_not_included` surfaces without retrying another member.
- Non-mutating auth/status reads do not activate or switch pool members.
- Usage refresh data can influence selection but does not switch assignments by itself.
- WebSocket sessions reconnect when permitted failover changes the selected account identity.

## Test Places

### agent-e2e (agent behavior under core integration tests)

#### Description

Agent coverage should exercise mutating model requests selecting a pool member, cache-aware reuse,
generic usage-limit failover, and disallowed retry cases after visible output or unsupported usage
errors.

#### Test cases

- Regular usage-limit failover retries with next member: codex-rs/core/tests/suite/account_pool__routing.rs:account_pool_retries_regular_usage_limit_with_next_member
- Spark usage-limit failover retries with next member: codex-rs/core/tests/suite/account_pool__routing.rs:account_pool_retries_spark_usage_limit_with_next_member
- Short-window usage limits retry when wait exceeds cache cost: codex-rs/core/tests/suite/account_pool__routing.rs:account_pool_retries_short_usage_limit_when_wait_exceeds_cache_cost
- Streamed usage-limit failover retries with next member: codex-rs/core/tests/suite/account_pool__routing.rs:account_pool_retries_stream_usage_limit_with_next_member
- Hot cache prevents short-wait failover: codex-rs/core/tests/suite/account_pool__routing.rs:account_pool_keeps_hot_cache_for_short_wait_usage_limit
- WebSocket failover reconnects with next member: codex-rs/core/tests/suite/account_pool__routing.rs:account_pool_websocket_failover_reconnects_with_next_member
- Background compaction preserves its auth owner after HTTP fallback, replays same-account routing state, clears it on account changes, and isolates foreground turns: codex-rs/core/tests/suite/account_pool__routing.rs:account_pool_background_compaction_preserves_routing_owner
- Realtime sideband setup retains the thread's account assignment when the default affinity selects another account: codex-rs/core/tests/suite/account_pool__routing.rs:realtime_sideband_preserves_the_thread_account_pool_assignment
- Usage-not-included errors do not retry with next member: codex-rs/core/tests/suite/account_pool__routing.rs:account_pool_does_not_retry_usage_not_included_with_next_member
- Usage errors after visible output do not retry with next member: codex-rs/core/tests/suite/account_pool__routing.rs:account_pool_does_not_retry_usage_error_after_visible_output
- Usage-limit errors without account pool surface original error: codex-rs/core/tests/suite/account_pool__routing.rs:usage_limit_without_account_pool_surfaces_original_error
- Model routing uses the account pool selected by the routed model candidate: codex-rs/core/tests/suite/account_pool__routing.rs:model_router_uses_the_selected_account_pool
- Recovery prefers included quota and honors reset/credit priority and permissions: codex-rs/core/tests/suite/account_pool__resources.rs:account_pool_resource_recovery
- Exhausted pools with disabled fallbacks never use other authentication: codex-rs/core/tests/suite/account_pool__resources.rs:no_permitted_capacity_does_not_use_other_authentication
- Independently authenticated providers bypass unavailable pools: codex-rs/core/tests/suite/account_pool__resources.rs:independent_provider_ignores_unavailable_pool
- Hot-cache recovery can reset the same account without switching: codex-rs/core/tests/suite/account_pool__resources.rs:hot_cache_can_reset_same_account_below_switch_threshold
- Visible output and unsupported usage errors prevent automatic reset consumption: codex-rs/core/tests/suite/account_pool__resources.rs:automatic_resets_respect_output_safety
- Ineffective recovery stays bounded when refreshed usage reports success: codex-rs/core/tests/suite/account_pool__resources.rs:ineffective_model_recovery_is_bounded_even_when_usage_reports_success
- Later turns reuse uncertain reset request IDs within the retry budget: codex-rs/core/tests/suite/account_pool__recovery_retry.rs:uncertain_reset_can_retry_on_a_later_turn
- An uncertain reset does not displace the next recovery candidate: codex-rs/core/tests/suite/account_pool__recovery_retry.rs:uncertain_reset_does_not_displace_the_next_recovery_candidate

### app-server-api (app-server API behavior)

#### Description

App-server coverage should exercise pool status reads, active member reporting, unavailable member
reporting, rate-limit status reads, and non-mutating status refresh behavior.

#### Test cases

- Account read reports active members: codex-rs/app-server/tests/suite/v2/account_pool__app_server_account.rs:get_account_with_chatgpt_pool
- Account read reports unavailable members: codex-rs/app-server/tests/suite/v2/account_pool__app_server_account.rs:get_account_with_chatgpt_pool_reports_unavailable_members
- Rate-limit status reads are non-mutating: codex-rs/app-server/tests/suite/v2/account_pool__app_server_account.rs:get_account_rate_limits_read_does_not_activate_chatgpt_pool_member
- Token usage status reads are non-mutating and omit thread usage without an active thread: codex-rs/app-server/tests/suite/v2/account_pool__app_server_account.rs:get_account_token_usage_read_does_not_activate_chatgpt_pool_member

### cli (main CLI command behavior)

#### Description

CLI coverage should exercise account-pool account listing and account command behavior visible from
the main Codex command surface.

#### Test cases

- Account list displays account-pool members and credential state: codex-rs/cli/tests/account_pool__account.rs:account_list_human_groups_pool_members_and_statuses,account_list_human_marks_invalid_pool_members,account_list_json_includes_pool_metadata_and_memberships
- Account list fetches once per home concurrently with exact account identity and stable ordering: codex-rs/cli/tests/account_pool__account/list_usage_tests.rs:account_list_fetches_concurrently_once_per_home_with_own_auth_in_stable_order
- Account list distinguishes hidden, missing, unlimited and zero credit balances: codex-rs/cli/tests/account_pool__account/list_usage_tests.rs:account_list_distinguishes_credit_states_and_unknown_limits
- Account list isolates backend failures, malformed responses and authentication or usage timeouts: codex-rs/cli/tests/account_pool__account/list_usage_tests.rs:account_list_retains_credentials_when_usage_fails_or_times_out
- Account list preserves default environment overrides while named entries retain their own credentials and balances: codex-rs/cli/tests/account_pool__account/list_usage_auth_tests.rs:account_list_keeps_environment_default_and_named_home_identity
- Account limits displays account-pool member status: codex-rs/cli/tests/account_pool__account.rs:account_limits_groups_pool_members_and_reports_missing_invalid_in_config_order
- Login status recognizes usable default-pool credentials: codex-rs/cli/tests/account_pool__account.rs:login_status_uses_configured_account_pool_auth
- Account refresh reports account-pool member outcomes: codex-rs/cli/tests/account_pool__account.rs:account_refresh_pool_reports_all_missing_credentials,account_refresh_pool_reports_partial_success,account_refresh_pool_reports_blocked_member_and_succeeds_when_another_member_refreshes,account_refresh_pool_fails_when_all_members_are_blocked,account_refresh_pool_fails_when_stale_credentials_cannot_refresh,account_refresh_pool_reports_missing_pool
- Named account logout preserves default Bedrock credentials and provider configuration: codex-rs/cli/tests/login.rs:logout_named_account_preserves_default_bedrock_auth_and_config

### tui-e2e (full terminal TUI behavior)

#### Description

Live TUI coverage should exercise the embedded app-server to status-card path for configured
account pools.

#### Test cases

- Status command renders account-pool metadata in a live terminal session: codex-rs/tui/tests/suite/account_pool__live.rs:account_pool_status_renders_in_live_tui

### tui-component (focused TUI component behavior)

#### Description

Focused TUI coverage should exercise pool metadata rendering, display fallback when no active member
is set, and sparse rate-limit update merging.

#### Test cases

- Pool status rendering shows active member and unavailable member metadata: codex-rs/tui/src/status/account_pool__status_tests.rs:status_snapshot_shows_chatgpt_pool_active_member,status_snapshot_shows_chatgpt_pool_unavailable_members
- Pool status rendering shows fallback active-member display: codex-rs/tui/src/status/account_pool__status_tests.rs:status_snapshot_shows_chatgpt_pool_without_active_member
- Pool account-read responses map active and fallback member metadata for status display: codex-rs/tui/src/account_pool__app_server_session.rs:account_ui_state_from_response_preserves_chatgpt_pool_details,account_ui_state_from_response_uses_pool_member_metadata_without_active_assignment
- Sparse rate-limit update merging preserves existing status metadata: codex-rs/tui/src/chatwidget/tests/account_pool__status_and_layout.rs:rolling_rate_limit_snapshot_preserves_prior_individual_limit

### login-auth (auth and login behavior)

#### Description

Auth coverage should exercise token refresh, cached auth, per-affinity assignment, and cache-aware
load balancing for account-pool members.

#### Test cases

- Active member token refresh preserves selected ChatGPT pool member semantics alongside other credential modes: codex-rs/login/tests/suite/account_pool__auth_refresh.rs:refresh_token_uses_active_account_pool_member
- Configured keyring backend loads ChatGPT pool member credentials without selecting other credential modes: codex-rs/login/tests/suite/account_pool__selection.rs:configured_keyring_backend_loads_pool_member_auth
- Cached auth reads do not activate or switch pool members: codex-rs/login/tests/suite/account_pool__selection.rs:cached_auth_read_does_not_activate_or_switch_pool_members
- Cold load-balance selection chooses healthiest fresh remaining quota: codex-rs/login/tests/suite/account_pool__selection.rs:cold_load_balance_selection_chooses_healthiest_remaining_quota
- Cold load-balance selection accounts for existing active affinities: codex-rs/login/tests/suite/account_pool__selection.rs:cold_load_balance_selection_penalizes_existing_affinity_assignments
- Cold load-balance selection accounts for unknown usage: codex-rs/login/tests/suite/account_pool__selection.rs:cold_load_balance_selection_penalizes_unknown_usage
- Hot affinity keeps the assigned account: codex-rs/login/tests/suite/account_pool__selection.rs:hot_affinity_keeps_assigned_account
- Warm affinity rebalances when another member is materially healthier: codex-rs/login/tests/suite/account_pool__selection.rs:warm_affinity_rebalances_when_another_member_is_materially_healthier
- Assignments are separate by affinity key and usage bucket: codex-rs/login/tests/suite/account_pool__selection.rs:assignments_are_separate_by_affinity_key_and_usage_bucket
- Compaction treats existing affinity as a cold cache boundary: codex-rs/login/tests/suite/account_pool__selection.rs:compaction_context_treats_existing_affinity_as_cold_boundary

### rmcp-client (MCP client transport and resource behavior)

#### Description

Account-pool behavior does not change MCP client transport, resources, OAuth startup, or recovery
behavior.

#### Status

Not covered

### codex-api (Codex API client and protocol behavior)

#### Description

Account identity selection is owned by login and core auth handling; the Codex API client transports
requests with the auth headers it is given.

#### Status

Not covered

### exec-cli (codex exec CLI behavior)

#### Description

Exec isolation ignores user runtime settings while preserving account-pool metadata needed to load
named credentials from `CODEX_HOME/accounts`.

#### Test cases

- Exec can select a Spark account route after regular quota is exhausted: codex-rs/exec/tests/suite/account_pool__ignore_user_config.rs:exec_tries_spark_route_when_regular_quota_is_exhausted
- Ignoring user config preserves account-pool authentication and explicit API-key precedence: codex-rs/exec/tests/suite/account_pool__ignore_user_config.rs:exec_ignore_user_config_prefers_codex_api_key_over_account_pool,exec_ignore_user_config_preserves_account_pool_auth

### otel (telemetry and export behavior)

#### Description

Account-pool behavior does not currently define telemetry, metric, or export contract changes.

#### Status

Not covered

### exec-server (exec-server service boundary behavior)

#### Description

Account-pool behavior does not change exec-server process, filesystem, HTTP, relay, or WebSocket
boundaries.

#### Status

Not covered

## Test Generation Notes

Generate tests for these behaviors:

- Initial `drain` selection chooses the first usable member and marks it active.
- Cold `load_balance` selection chooses the highest fresh remaining usage for an affinity.
- Warm and hot `load_balance` selections keep the assigned member while cache cost outweighs quota
  benefit.
- Warm `load_balance` selection rebalances when another member has materially healthier quota.
- Assignments are independent by pool id, usage bucket, and affinity key.
- Cached auth reads return a usable auth without setting `activeAccountId`.
- CLI login status reports usable default-pool auth without activating a pool member.
- Account listing uses each named home's credentials even when a global access token is present,
  while retaining the default environment account and reusing shared pool-member usage results.
- Account listing preserves precise nullable usage fields and isolates asynchronous authentication
  and usage timeouts without failing the listing.
- Each ModelClient operation selects auth once and pins that account for the operation.
- Starting a new agent/subagent does not switch account unless a request hits an allowed failover
  boundary.
- Streamed `response.failed` usage-limit errors before visible output can retry with the next
  account.
- Exhausted 15-minute, 60-minute, 300-minute, and weekly usage-limit windows can retry with the next
  account when wait exceeds cache cost.
- Multiple exhausted usage-limit windows use the longest relevant wait.
- Hot cache prevents short-wait failover.
- `usage_not_included` surfaces to the user and does not retry with the next account.
- Usage errors after visible assistant output do not retry with the next account.
- Failed automatic usage refresh is throttled; repeated auth selections inside one minute do not
  repeatedly call the usage endpoint.
- A permitted WebSocket failover reconnects with the new account identity instead of reusing an old
  account connection.
- TUI/app-server `account/read` for a pool includes `chatgptPool`, `activeAccountId`, members,
  active flags, unavailable reasons, remaining usage, nullable `credits` and
  `rateLimitResetCreditCount`, and last error. Credit balances preserve exact strings and distinguish
  unknown, hidden, zero, and unlimited values. TUI pool status shows compact per-member resources.
- TUI/app-server `account/rateLimits/read` and `account/rateLimits/updated` update status display
  without selecting or switching accounts.

### Reset and credit awareness coverage

- Permission and priority combinations, numeric credit ordering, fallback affinity, and included
  quota preference: `login/src/auth/account_pool/capacity_tests.rs`.
- Concurrent credential-home recovery, uncertain redemption IDs, ineffective resets, and partial
  usage refresh failures: `login/src/auth/account_pool/recovery_tests.rs`.
- Agent fallback ordering, same-account reset retry below the cache threshold, disabled consumption,
  exhausted-pool errors, and visible-output safety: `core/tests/suite/account_pool__resources.rs`.
- WebSocket reconnect into credit capacity: `account_pool_websocket_failover_reconnects_with_next_member`.
- Legacy app-server member payloads and exact nullable balances:
  `app-server-protocol/src/protocol/v2/account_pool_tests.rs`.

Implementation can be reviewed in three stages: usage/status visibility (including the mechanical
usage/test extraction and wire schemas), configuration/selection, then automatic reset recovery and
agent integration coverage.
