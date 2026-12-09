# AGENTS.md — fiach

High-signal constraints and instructions for AI agents working in this repository.

## Architecture & Layout

- **Pre-stage then delegate**: The app isolates work in a temp dir using host-side forge adapters *before* giving control to an agent session. This prevents wasting agent turns on git operations.
- **Own agent loop on oi-kit**: `src/review/agent_loop.rs` assembles every session (lanes, coordinator, verifier, issue worker) from `oi-kit-agent` operations. Tools are host-side `HostTools` called in-process; none are resolved from Goose extension configuration, and Goose's `Agent`/`StateMachineServices` runtime is not used.
- **Host-driven review lanes**: `src/review/lanes.rs` runs each selected lane as an inspection-only child session (bounded concurrency, one deadline per attempt, one replacement only after a session error or empty result). The coordinator receives completed lane results and only synthesizes and submits.
- **Structured reporting first**: The coordinator submits candidates through the host `ReportingClient` tools (`submit_finding` / `submit_no_findings`). Markdown is rendered by the host from structured data.
- **Separate verifier session**: Candidate findings are adjudicated in a second agent session. The verifier submits one `submit_verdict` per finding; structured verdicts are authoritative for metadata and disclosure.
- **Host-only disclosure**: Models never post to a forge. `src/disclose.rs` applies deterministic policy checks before any forge side effect.
- `src/main.rs`: Entrypoint, clap CLI parsing, tracing init.
- `src/daemon.rs`: Polling loop, PR discovery via GitHub CLI or Forgejo REST, deduplication.
- `src/review.rs`: Runs lanes, the coordinator, verifier, and duplicate-suppression continuation; reporting tools, artifact rendering, retries, and token/cost accounting.
- `src/review/agent_loop.rs`: In-memory agent session (`AgentLoop`), host tools, turn limit, stop condition, empty-response handling, compaction, and provider-error retry classification.
- `src/reporting.rs`: Structured finding/verdict schemas, validation, Markdown rendering, diff-anchor parsing, and disclosure policy helpers.
- `src/forge.rs`, `src/github.rs`, `src/forgejo.rs`: Forge selection and host adapters. Bare `owner/name` means GitHub; an HTTPS repository URL means Forgejo.
- `src/workspace.rs`: Uses forge adapters to clone repo/PR to a temp dir and records PR lifecycle/base/default-branch context.
- `src/disclose.rs`: Report modes (`local`, `pr-comment`, `sync-pr`) and centralized forge review/sync disclosure.
- `src/state.rs`: Uses `redb` to track reviewed commit hashes.
- `src/ledger.rs`: Per-PR findings ledger shared by all review kinds. The verifier rechecks open findings with `submit_prior_finding_status`; the host resolves an entry only with inspection evidence, and withdraws one (incorrect when reported) only when `git diff` also shows its cited files unchanged since the report. Maintainer thread replies reach the recheck as untrusted claims; and `review_verdicts` turns open findings into request-changes/approve review events. Inline comments carry a hidden `fiach-finding:<id>` marker so resolutions are answered in their thread (GitHub only).
- `src/repo_guidance.rs`: Reads the reviewed repository's rule docs and `.agents/skills`/`.claude/skills` from the PR base commit (never the head), loads review skills with their linked Markdown docs, and writes `.fiach-repo-guidance.md` for lanes, coordinator, and verifier.
- `src/broker.rs`: Per-job host model broker. Sandboxes get per-job keys and reach providers through it; real provider credentials never enter a sandbox. Also holds the host-wide provider `CircuitBreaker` that every job's broker feeds; while open, the scheduler pauses dispatch and the daemon probes the provider.
- `src/chatgpt_codex.rs`: ChatGPT subscription provider (`chatgpt_codex`). `TokenStore` is the only owner and refresher of the host OAuth token file; `CodexProvider` replaces Goose's provider so a sandbox can reach the broker with only its per-job key. Create providers with `chatgpt_codex::create_provider`, not Goose's `create`.
- `flake.nix`: Package, dev shell, and NixOS module. The module can configure finder and verifier provider/model settings.
- `.agents/skills/`: Domain skills (e.g., `cashu`).

## Repository Workflow

- Before repository operations, determine whether the workspace is Jujutsu-backed (`.jj/` or `jj root`) or plain Git.
- This repo is JJ-backed. Prefer JJ-native commands (`jj status`, `jj diff`, `jj describe`, etc.) for local work.
- `jj status`/`jj diff` may need to snapshot into `.git/objects`; request escalation if sandboxing makes `.git` read-only.

## Reporting & Disclosure Rules

- Finder pass:
  - Submit candidate findings with `submit_finding`.
  - Submit a no-finding result with `submit_no_findings`.
  - Do not rely on Markdown frontmatter as the source of truth.
- Verifier pass:
  - Runs only when structured candidates exist and `verify_findings` is enabled.
  - Uses `verifier_provider` / `verifier_model` when set, otherwise falls back to finder `provider` / `model`.
  - Must submit one `submit_verdict` per candidate.
  - Verified disclosure requires command transcript evidence.
  - The verifier is inspection-only (no developer shell). The host records its inspect calls in `verifier_inspections`, and disclosure requires an inspection of a file the finding cites.
- PR comments are allowed only for open PRs with confirmed, PR-introduced, verifier-approved findings.
- Merged or closed PRs must not receive inline or top-level PR comments.
- Invalid inline anchors are downgraded into the review summary; they must not block other valid comments.
- Sandbox child reviews write artifacts only. Host daemon performs DB persistence and disclosure after validating sandbox output.
- Sandbox child reviews get no forge or provider credentials. The host stages the checkout and PR inputs (`workspace::StagedReview`) and brokers model calls (`src/broker.rs`).

## Dependencies & Overrides (CRITICAL)

- **DO NOT** casually change dependency pins or overrides in `Cargo.toml` / `Cargo.lock`; `oi-kit`, `goose`, and RMCP versions are sensitive. All `oi-kit` and `goose` crates (`goose`, `oi-kit-providers`, `oi-kit-agent`, `oi-kit-context-management`) share one git rev, and `flake.nix` pins its vendored hash.
- **Upstream to track — context-window discovery**: the pinned `oi-kit-providers` OpenAI provider reads only `meta.n_ctx` from `/v1/models`, so models that advertise `context_window` (e.g. Maple's `ergo`) fall back to 128,000 tokens and need `context_limit` set by hand (fiach issue #71). The fix is [aaif-goose/goose#13850](https://github.com/aaif-goose/goose/pull/13850) (issue #13849). When bumping the `oi-kit` rev, check whether it has merged; once the pin includes it, confirm discovery works without `context_limit`, keep the setting as an override only, and update the README's "Context window and compaction" section and this note.
- **Upstream to track — `oi-kit` vs `goose` split**: `oi-kit-agent`, `oi-kit-providers`, and `oi-kit-context-management` are already used directly under their `oi-kit-*` names, while `goose` is still required for `goose::agents::platform_extensions::{PlatformExtension, developer::DeveloperClient}`, `ToolCallContext`, `goose::providers::create`, `goose::providers::chatgpt_codex::reasoning_levels_for_model`, `goose::model_config::model_config_from_user_config`, and `goose::config::paths::Paths` (plus Goose CLI/paths like `goose configure`, `GOOSE_*` env vars, `~/.config/goose`, and `.local/state/goose/logs`). When bumping the `oi-kit` rev, check whether upstream has extracted or renamed any of those remaining `goose` APIs, crates, or paths into `oi-kit` so Fiach can migrate and drop the `goose` dependency if no longer needed.

## Development Setup

- Requires **Rust 1.98.1** stable (provided via Nix shell `nix develop`).
- Requires `gh` CLI to be authenticated (`gh auth login`).
- Requires `.env` or service environment containing `GITHUB_TOKEN` and the selected provider API key (`OPENROUTER_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or `GOOGLE_API_KEY`).

## Coding Conventions

- **Error Handling**: Use `anyhow::Result` everywhere. No custom error enums. Use `.context("...")` and `bail!("...")`. **Never** use `unwrap()` or `expect()` outside of tests. Non-fatal failures use `let _ = expr;`.
- **Async & Subprocesses**: Use Tokio. Use `tokio::process::Command` (not `std::process::Command`).
- **Logging**: Use `tracing` macros (`info!`, `warn!`, `error!`). **Prefer structured fields** over formatted strings: `info!(repo = %repo, "Starting");` (use `%` for Display, `?` for Debug).
- **Imports**: Group into 3 sections separated by blank lines: 1) `std`, 2) external, 3) `crate::`/`super::`. Use one `use` per crate with nested paths.
- **String Templates**: Use `const &str` with raw strings (`r#"..."#`) for large prompts. Fill placeholders using `str::replace("{key}", &value)`. Do not use `format!` for prompt templates.
- **Structured Data**: Prefer typed structs and `serde` validation for findings, verdicts, PR metadata, and disclosure policy. Avoid ad hoc string parsing for new reporting behavior.
- **Testing**: Tests live at the bottom of the source files in `#[cfg(test)] mod tests`. Some modules lack unit tests due to heavy `gh` CLI / OpenRouter dependencies. Test both success and error paths.

## Commands

- **Build**: `nix develop -c cargo build`
- **Format Rust**: `nix develop -c cargo fmt` (No `rustfmt.toml`, uses defaults)
- **Format Nix**: `nix develop -c nixpkgs-fmt flake.nix`
- **Lint**: `nix develop -c cargo clippy --all-targets -- -D warnings`
- **Test**: `nix develop -c cargo nextest run` (Nix shell provides `nextest`)
- **Check flake**: `nix flake show --no-write-lock-file`
