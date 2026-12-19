# Workflow Strategy

## Pull requests

`blocking-ci.yml` runs on one x86_64 Ubuntu 24.04 runner, including for
upstream sync PRs. New commits cancel superseded runs. The `CI required`
job checks blob sizes, Rust formatting, and manifests, then runs Bazel on
GitHub's synthetic merge commit.

Bazel uses the dependency map published for the merge commit's first parent
on `main`. Declared inputs select among Core integration, TUI, protocol, and
app-server-protocol tests. Tests from directly changed Rust packages are
added. Build and CI changes, file additions and deletions, unmapped inputs,
and missing or stale maps run all four suites plus those package tests. Only
root `README.md` and the flat Markdown documentation under `docs/` can skip
Bazel. The run summary records changes, targets, and selection reasons.

## Main pushes

`postmerge-ci.yml` runs a fixed native Linux x86_64 GNU suite for Core, TUI,
both protocol crates, CLI, app-server, exec, exec-server, workflows, and the
Linux sandbox. A separate job publishes the Bazel input map as an Actions
artifact named by the exact commit SHA.

## Pre-release CI

Add `pre-release-ci` to a PR or dispatch the workflow manually. The label
starts a run on the synthetic merge commit and revalidates new commits.
The workflow runs the full native Linux x86_64 Bazel suite for GNU and musl,
Linux Clippy and release-build checks, the hosted workflow runtime and
benchmark smoke, cargo shear, cargo-deny, codespell, repository checks, SDK
tests, and the same native Windows smoke tests used by the tag workflow.
The Linux x86_64 musl package is built, smoke-tested, and uploaded to Actions.
`Pre-release CI results` requires every job to succeed.

Dispatch `prerelease-ci.yml` with `suite=hosted-runtime-batched` or
`suite=hosted-runtime-serial` to run only the hosted Linux workflow tests.
Dispatch both modes on the same ref to compare the `Test hosted workflow
runtime` step and confirm the selected tests pass.

## CI pilot

1. Confirm automatic `pull_request` runs on the fork. Use actual PRs to verify
   downstream selection for a protocol edit, consumer selection for a fixture
   edit, the docs-only skip, and the fallback when no exact map is available.
   Confirm a failing Bazel target fails `CI required`. Check main and
   pre-release run graphs for the intended Linux runners and targets.
2. Dispatch `ci-bazel-benchmark.yml` on representative refs to compare two and four local
   Bazel test slots. Each dispatch runs both configurations against the same
   revision and four PR suites with test-result caching disabled. Compare
   Bazel step durations and test results across several refs, checking for
   cache differences. The regular PR job stays at two slots during the pilot.
   Before the benchmark workflow lands on the default branch, dispatch
   `platform-bazel-tests.yml` twice from the same candidate branch. Use runner
   `ubuntu-24.04`, target `x86_64-unknown-linux-gnu`, suite `pr`, partition
   `all`, `native_linux_only=true`, and `cache_test_results=false`. Use
   `local_test_jobs=2` for one run and `local_test_jobs=4` for the other.
3. Run `python3 .github/scripts/ci_pilot_metrics.py --since YYYY-MM-DD` with
   authenticated `gh`. Compare routine code PR medians against the targets of
   25 runner-minutes and 15 elapsed minutes. The historical medians across
   20 successful runs were 93 and 31 minutes, respectively. The report tracks
   broad fallbacks, cold external forks, and runner time on canceled attempts.
4. After the timing and coverage criteria pass, require the single
   GitHub Actions `CI required` check in the main ruleset. First confirm that
   the check has reported success on a real PR.

## Stable Release Tags

- `fork-rust-release.yml` runs full Bazel `//...` tests on Linux x86_64 and
  ARM64 (GNU and musl) and macOS x86_64 and ARM64, plus Clippy and release-build
  checks, Windows x86_64 and ARM64 sandbox/protocol tests, cargo-deny, codespell,
  repository checks, and SDK tests. These must pass before the unpublished
  release draft is created.
- The Windows hosted-runner suite omits sandbox subprocess tests that need a
  separately provisioned sandbox account and PowerShell module installation.
- Windows smoke tests can also be dispatched manually before a tag.
- Manual package dry-runs and historical backfills retain their package
  validation without running release CI against the default branch.

## Native dependency CI

Dispatch `rust-ci-full.yml` (Cargo voice CI) to build and upload the native
voice SDK and runtime for Cargo. The Windows jobs use the configured runner
group for the repository.

Fork builds download and verify the pinned V8 artifacts published by
`openai/codex`. Dispatch `v8-canary.yml` to validate V8 builds on the fork.

## Fork Rust Releases

`fork-rust-release.yml` owns releases in `dkropachev/codex`. Push a stable
`rust-vX.Y.Z` tag only after the changes have been merged to `main`; do not
create a GitHub Release first. A tag push creates an
unpublished draft, builds and verifies the four supported Unix packages, and
publishes the draft as the latest release only after every package succeeds.
Package compilation starts after tag validation, alongside release checks.
Verified packages pass through workflow artifacts; release creation and asset
uploads wait for the checks, and publication waits for all uploads.
The previous out-of-repository source-only release publisher must therefore be
disabled before the first managed tag is pushed.

If that publisher already created an empty source-only release, remove that
release and recreate its tag at the final merged fork commit before allowing
the fork workflow to run. Do not use `backfill` to convert it: managed releases
must pass through the unpublished-draft path so no partial release is public.

Manual dispatch has two modes:

- `dry-run` builds and smoke-tests all four targets without creating or changing
  a release. Use `rust-v0.149.1` for the initial rehearsal.
- `backfill` adds exact package archives and a checksum manifest to an existing
  published release without uploading an installer or changing its latest
  status. Run the historical tags oldest first: `rust-v0.144.1` through
  `rust-v0.144.6`, then `rust-v0.145.0`, `rust-v0.146.0`, `rust-v0.146.1`,
  `rust-v0.147.0`, `rust-v0.148.0`, `rust-v0.149.0`, and `rust-v0.149.1`.

Existing assets are reused only when GitHub's recorded digest matches the
locally built bytes. A mismatch fails by default; `replace_existing` is an
explicit recovery option. Failed normal releases remain unpublished drafts.
