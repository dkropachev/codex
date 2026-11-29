// Aggregates all former standalone integration tests as modules.
#[path = "account_pool__live.rs"]
mod account_pool_live;
#[cfg(unix)]
#[path = "context_management__handoff_live.rs"]
mod context_management_handoff_live;
#[cfg(unix)]
mod daemon_compatibility;
#[cfg(unix)]
mod directory_trust;
#[cfg(unix)]
mod focus_palette;
mod live_readiness;
#[path = "mcp__live.rs"]
mod mcp_live;
#[path = "plugins__live.rs"]
mod plugins_live;
#[cfg(unix)]
mod provider_defaults;
#[cfg(unix)]
mod reconnect;
mod resize_reflow;
#[cfg(unix)]
mod screen_reader;
#[path = "skills__live.rs"]
mod skills_live;
mod status_indicator;
#[cfg(unix)]
mod statusline_provider;
#[cfg(unix)]
mod thread_title;
#[cfg(unix)]
mod unix_daemon;
mod vt100_history;
mod vt100_live_commit;
#[path = "workflows__mode.rs"]
mod workflow_mode;
#[path = "workflows__slash_autocomplete.rs"]
mod workflow_slash_autocomplete;
#[cfg(unix)]
mod worktree_stack;
