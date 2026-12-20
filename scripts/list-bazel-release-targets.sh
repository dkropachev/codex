#!/usr/bin/env bash

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${repo_root}"

# Keep this list focused on first-party Rust targets whose compile surface can
# differ when `cfg(not(debug_assertions))` becomes active.
#
# Exclude the experimental `v8-poc` target because it pulls in expensive V8
# build machinery that is unrelated to the release-only Rust regression this
# workflow is meant to catch.
# The normal test job covers the Wine smoke test; omit its downloaded runtime
# and cross-compile from this build-only release sweep.
# The largest native test binaries get separate runners so each shard
# only keeps its own linked outputs and their inputs on disk.
case "${1:-all}" in
  core)
    printf '%s\n' \
      "//codex-rs/core/..." \
      "-//codex-rs/core/tests/remote_env_windows:smoke-test"
    ;;
  tui)
    printf '%s\n' "//codex-rs/tui/..."
    ;;
  app-server)
    printf '%s\n' "//codex-rs/app-server/..."
    ;;
  rest)
    printf '%s\n' \
      "//codex-rs/..." \
      "-//codex-rs/core/..." \
      "-//codex-rs/tui/..." \
      "-//codex-rs/app-server/..." \
      "-//codex-rs/v8-poc:all"
    ;;
  all)
    printf '%s\n' \
      "//codex-rs/..." \
      "-//codex-rs/core/tests/remote_env_windows:smoke-test" \
      "-//codex-rs/v8-poc:all"
    ;;
  *)
    printf 'Unknown release build partition: %s\n' "$1" >&2
    exit 1
    ;;
esac
