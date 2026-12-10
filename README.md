# Fiach

> **Main repository:** `ssh://git@git.cashu.dev/thesimplekid/fiach.git`. The GitHub repository is just a mirror.

**Fiach** (Irish for *Hunter* or *Seeker*) is an autonomous, AI-powered PR reviewer built in Rust on [oi-kit](https://github.com/aaif-goose/goose).

It acts as a background daemon that monitors configured GitHub repositories, checks out active Pull Requests, and uses an LLM (OpenRouter by default, or OpenAI, Anthropic, or Google directly) to review the code against a fully customizable **Persona**. If the agent finds actionable issues (like security vulnerabilities or code quality violations), `fiach` can automatically report them by commenting on the PR or opening a dedicated disclosure PR on a centralized tracking repository.

---

## Issue automation

Fiach also supports project-area labeling, duplicate checks across issues and open PRs,
and independently verified draft bug-fix PRs. See [the issue workflow guide](ISSUES.md)
and [example configuration](example.issues.toml). With trusted mentions and
`issues.iterations` enabled, allowlisted users can comment `@fiach-bot fix` on a
generated PR to request a verified revision; the daemon reviews each published
revision. Nothing is merged or closed.

## 🚀 Features

- **Custom Personas:** Define exactly what the agent should look for using a Markdown file. Use different personas for security audits, general PR code review, code quality checks, or architecture reviews.
- **Reporting Modes:**
  - `local` (Default): Saves the generated report to disk.
  - `pr-comment`: Posts the report directly as a comment on the target PR.
  - `sync-pr`: Clones a designated disclosure repository (e.g., `owner/security-audits`) and opens a new Pull Request containing the findings.
- **Smart Daemon:** Automatically polls for open PRs that have been active in the **last 4 months (120 days)**.
- **Configuration File:** Uses `fiach.toml` for easy setup of `daemon`, `review`, and additional repository contexts. Copy `example.fiach.toml` to `fiach.toml` to get started.
- **Skip PRs:** Ability to skip specific PRs by number or `repo#number` format.
- **Mention Trigger:** Set `trigger_mention` (or `--trigger-mention`) to a username so the daemon only reviews PRs where that account has been @-mentioned (e.g. commenting `@fiach-bot`), instead of every open PR. Each mention triggers one review — mention again to re-review. A mention stays pending until a review completes: if the review fails, it keeps its bounded retries at that commit and, if the author pushes again, the review runs at the new head without another mention. Only mentions from `allowed_mention_users` count (or, when unset, from commenters matching `allowed_author_associations`), and a trusted mention also lets the review run on PRs from authors outside the allowlist, so a maintainer can summon the bot on a new contributor's PR. A trusted mention also overrides the automatic backport exclusion; backports without a trusted mention remain excluded, and explicit `skip_prs` entries still take precedence. When the review starts, the triggering comment receives the `review_start_reaction` (default 👀) so the mentioner knows the bot saw it, and when it finishes with nothing actionable (no findings, all findings rejected by the verifier, or already reported) the 👀 is replaced with the `no_findings_reaction` (default 👍).
- **Review-Request Trigger:** Set `trigger_review_request` (or `--trigger-review-request`, NixOS `triggerReviewRequest`) to a username so the daemon reviews PRs where that account is requested as a reviewer on GitHub or Forgejo, without needing to comment and `@`-mention the bot. It can be used alone (review-request-only) or alongside `trigger_mention` (either trigger works). It shares `allowed_mention_users` / `allowed_author_associations` authorization, one-shot/re-request semantics, and backport override behavior with mention triggers. Pair with `report_mode = "pr-comment"`, `review_verdicts = true`, and `notify_on_empty = true` to approve clean PRs and request changes when findings remain open.
- **Author Allowlist:** Restrict daemon reviews to trusted GitHub author associations before executing any reviewer workspace.
- **Worker Limit:** Run multiple PR reviews concurrently with an optional cap for resource-constrained hosts.
- **Verifier Pass:** Re-check actionable findings against the complete PR diff before any disclosure mode runs.
- **State Tracking:** Uses a lightweight, embedded Rust database (`redb`) to remember which commit hashes have already been reviewed, preventing redundant LLM calls.
- **Repository Guidance:** Reviews follow the reviewed repository's own rules. Fiach reads rule documents (`AGENTS.md`, `CLAUDE.md`, `CONTRIBUTING.md`, `CODE_STYLE.md`, `TESTING.md`, and similar) and agent skills under `.agents/skills` or `.claude/skills` from the PR's base commit, so a PR cannot rewrite the rules its own review applies. Skills about review are loaded with the Markdown documents they link to; other skills are listed. Review lanes, the coordinator, and the verifier read the result from `.fiach-repo-guidance.md` in the checkout.
- **Findings Ledger:** Each PR keeps a ledger of the verified findings Fiach reported. When the PR changes, the verifier rechecks every finding still open at the new head and marks it resolved only when inspection establishes the fix, or withdrawn when inspection shows it was incorrect and the host confirms its cited files have not changed since it was reported. Replies from maintainers (owners, members, collaborators) in a finding's thread are given to the recheck as claims to verify. Reports list earlier findings and their status. With `review_verdicts = true` (or `--review-verdicts true`), PR reviews request changes while any finding is open and approve once none are, and a follow-up review is posted when earlier findings are resolved. On GitHub, each resolved or withdrawn finding also gets a "Resolved in `<sha>`" or "Withdrawn" reply in its inline comment thread (Forgejo's API cannot reply in threads). A forge that refuses a verdict on its own PR gets a comment review instead.
- **Workspace Isolation:** Clones the repository and checks out the PR branch into a temporary directory *before* giving control to the AI agent, saving valuable context window and turns.
- **Per-Review Sandbox Logs:** Sandboxed reviews write `nspawn.log` next to their report artifacts for easier debugging.
- **Interactive Web Server:** The daemon includes a built-in HTTP server to monitor its status, view review history, and manually trigger reviews on-demand without waiting for the next polling cycle.

---

## 🛠 Prerequisites

- **Rust:** `1.98.1` (or use the provided Nix flake: `nix develop`)
- **GitHub CLI (`gh`):** Required for GitHub repositories and issue automation. Forgejo PR reviews use the REST API and Git directly.
- **Git and ripgrep (`rg`):** Required for the fixed finder inspection operations; provided by the Nix shell and sandbox.
- **Environment Variables:**
  - `OPENROUTER_API_KEY`: For default OpenRouter LLM access.
  - `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or `GOOGLE_API_KEY`: Required only when using the matching direct provider.
  - `FIACH_CHATGPT_CODEX_TOKEN_FILE`: Optional path of the ChatGPT OAuth token file for the `chatgpt_codex` provider, which needs no API key. See [ChatGPT subscription provider](#chatgpt-subscription-provider).
  - `TYPESAFE_API_KEY`: Enables optional Jev lane selection and live deduplication. Without it, all configured lanes run and deduplication uses the coordinator fallback.
  - `GITHUB_TOKEN`: Host-only token for GitHub PR discovery and permitted disclosure actions.
  - `FORGEJO_HOST` and `FORGEJO_TOKEN`: For authenticated Forgejo access. The host must match the repository URL (for example, `git.cashu.dev`); the token stays on the host.

### Forgejo PR reviews

Use `owner/name` for GitHub and a full HTTPS repository URL, without a trailing
slash or `.git`, for Forgejo. These targets work in `review --repo`, daemon
`repos`, `context_groups`, and `sync_repo`. A daemon can monitor both forges;
state and report paths distinguish repositories by host.

```sh
fiach review --repo https://git.cashu.dev/thesimplekid/fiach --pr 24
```

Configure `FORGEJO_HOST=git.cashu.dev` and `FORGEJO_TOKEN` in the existing
service environment file or `.env`. Public reads can run without a token;
comments, reviews, reactions, and sync PR creation require one. A configured
token is accepted only for its matching host. Git authentication is supplied
per command and is not stored in the staged checkout. Git does not read
`FORGEJO_TOKEN` itself, so a fixed, ephemeral credential helper reads it from
the command environment. Tokens are not forwarded
to sandbox children.

```nix
services.fiach = {
  enable = true;
  repos = [ "https://git.cashu.dev/thesimplekid/fiach" ];
  forgejoHost = "git.cashu.dev";
  environmentFile = "/run/secrets/fiach.env";
};
```

Forgejo supports PR polling, manual reviews, mention triggers, review-request triggers, discussion
deduplication, reactions, inline reviews, and sync/hybrid disclosure. The same
verifier and open-PR publication checks apply. Forgejo permission checks map
repository owners to `OWNER` and users with write/admin permission to
`COLLABORATOR`; read-only users map to `NONE`. Historical contributor and
organization-member associations are not inferred. Failed permission lookups
map to `UNKNOWN` and do not satisfy the default author allowlist. For mention
triggers, `allowed_mention_users` can explicitly allow named users.

The HTTP review endpoints also accept `repository` instead of the legacy
`owner` and `repo` fields, for example
`{"repository":"https://git.cashu.dev/thesimplekid/fiach","pr":24}`.
The separate `fiach issues` triage/automatic-fix workflow remains GitHub-only.

### Credential Scope

Review lanes and the finder coordinator use a fixed `inspect` tool for reading
files, listing paths, literal text searches, and diffs pinned to the reviewed
commits. They cannot execute shell commands, edit files, run repository scripts,
or delegate; the host runs lanes and chooses every session's tools. Read access is limited to the prepared
workspace, its context repositories, and the host-selected skills directory.
The verifier uses the same `inspect` tool and has no shell either, so reviews
are static: no PR code is built or run. The host records each inspect call the
verifier makes, and a finding is disclosed only when the verifier read,
searched, or diffed a file the finding cites. Verdict transcripts carry
`evidence: inspection`; artifacts from before this change default to
`execution`. Sandbox mode remains the credential boundary for the review
process itself.

The review agent can execute shell commands. In sandbox mode, provider API keys never enter the `systemd-nspawn` container. A per-job model broker on the host listens on Unix sockets bound read-only at `/run/fiach-broker`, and `fiach broker-bridge` inside the container exposes them on loopback ports through `OPENROUTER_HOST`, `OPENAI_HOST`, `ANTHROPIC_HOST`, `GOOGLE_HOST`, `TYPESAFE_HOST`, and `CHATGPT_CODEX_HOST`, with a random per-job key in the matching `*_API_KEY` variable. The broker:

- accepts only the endpoints `oi-kit` and Jev use and only the job's finder, verifier, and Jev models;
- replaces the per-job key with the real credential and forwards to a fixed HTTPS upstream (the host's own `*_HOST` overrides still apply) without following redirects;
- enforces `maxCostUsd` across all routes from the usage in provider responses;
- writes request metadata to `<run dir>.broker/requests.jsonl`. Request bodies and successful response bodies are never logged. For an unsuccessful upstream response, the record also keeps the first 4 KiB of the body as `error_body` (the provider's reason, e.g. for an HTTP 400), with every provider credential, per-job key, and planted token replaced by a label. The excerpt can still contain request content the provider echoed back; it stays in the host-side log and is never sent to the sandbox or a forge;
- quarantines the job when a request contains the per-job key, a real provider credential, or the planted GitHub token described below. A quarantined review fails and is never disclosed.

Issue worker code and verify phases use the same broker with only their phase's model; regression checks get no model access.

#### ChatGPT subscription provider

`provider = "chatgpt_codex"` runs reviews on a ChatGPT Plus/Pro subscription
instead of a metered API key. Models are the ones Goose lists for the provider,
such as `gpt-5.5`.

Setup:

1. On any machine with a browser, log in with the Goose version pinned in
   `Cargo.toml`: `goose configure`, choose ChatGPT Codex. Goose writes
   `~/.config/goose/chatgpt_codex/tokens.json`. Fiach never runs this login
   flow itself.
2. Copy that file to the Fiach host as a secret, owned by the service user with
   mode `0600`. The default location is Goose's own cache
   (`$GOOSE_PATH_ROOT/config/chatgpt_codex/tokens.json`, or
   `~/.config/goose/chatgpt_codex/tokens.json`); set
   `FIACH_CHATGPT_CODEX_TOKEN_FILE` (NixOS: `chatgptCodexTokenFile`) to use
   another path. The file and its directory must be writable and must not be
   in the Nix store: Fiach replaces the file whenever the tokens rotate, so a
   read-only or regenerated copy stops working after the first refresh.
3. Set `provider = "chatgpt_codex"` and a model. No `*_API_KEY` is needed.

How it works:

- The tokens stay on the host. The broker accepts only
  `POST /backend-api/codex/responses` for the job's models, swaps the per-job
  key for the access token, and adds the `chatgpt-account-id` header. Access
  token, refresh token, id token, and account id are all treated like provider
  credentials: a request containing one quarantines the job.
- Only the Fiach daemon refreshes, one refresh at a time, shortly before
  expiry, and it writes the rotated tokens back before using them. Concurrent
  jobs share one token, and a restart picks up the file. Do not run Goose or
  another Fiach daemon against the same file: a second refresher spends the
  refresh token and locks the other out.
- If a refresh is rejected, Fiach keeps the file, logs that an operator must
  log in again, and counts the failure against the provider circuit. Repeat
  steps 1 and 2 to recover.
- Unsandboxed runs (`fiach review --provider chatgpt_codex`) use the same
  token file directly.

Limits:

- **Plan quota.** A subscription is one personal account with far less
  throughput than the API. When the plan limit is reached ChatGPT answers
  HTTP 429 until the plan window resets; these count toward the provider
  circuit (`last_failure_reason: subscription_limit`), which pauses dispatch
  and probes once per interval rather than failing queued reviews. There is no
  fallback to another provider or account.
- **No USD cost accounting.** Responses report token usage, but a subscription
  has no per-token price, so `maxCostUsd` cannot be enforced for this provider.
  Requests are counted and reported as unpriced. Setting `inputPricePerM` and
  `outputPricePerM` makes Fiach budget the finder model against those nominal
  prices.
- **Data handling.** ChatGPT plan data handling differs from the API; plan
  conversations may be used for training unless the account opts out.

For OpenAI-compatible endpoints such as Numes that may reject replayed reasoning,
set `FIACH_OPENAI_OMIT_REASONING_CONTENT=true` on the host, or set
`services.fiach.openaiOmitReasoningContent = true;` in NixOS. The default is
`false`. This removes only the `reasoning_content` field from messages in
brokered `openai` chat-completion requests, including assistant tool calls.
It does not disable reasoning generation or change returned responses.
Direct requests outside the broker, other providers, and the Responses API are
unaffected. Only enable it for endpoints that do not require replayed reasoning.

Sandboxed reviews get no GitHub credentials either. The host clones the PR and its context repositories into the container's rootfs under `/review` and writes `/fiach-input/review.json` with the PR lifecycle and base context, the PR title and body for skill discovery, and the existing PR discussion for deduplication. The child adopts that checkout after checking it is at the staged commit and makes no GitHub calls. The host rejects a result whose commit or disclosure-policy commits differ from what it staged. Deduplication therefore compares against discussion as of the start of the review rather than after verification.

Inside the container, `GITHUB_TOKEN` and `/fiach-input/gh/hosts.yml` (via `GH_CONFIG_DIR`) hold a random token shaped like a GitHub PAT. It grants nothing; the broker treats it as a canary. The host `GITHUB_TOKEN` is never forwarded to the model-controlled process.

Non-sandboxed reviews share the host process environment and do not provide this credential boundary. Use sandbox mode whenever the host token can perform write or disclosure actions.

The sandbox also bootstraps its own runtime environment for service deployments:
- a CA bundle path for `git` and `gh`
- writable Goose state and log directories
- packaged domain skills for environments where the review workspace does not contain `.agents/skills`

Treat provider keys as usable (though not readable) by the agent within the job's model and cost limits. Use least-privilege credentials:
- Scope the host `GITHUB_TOKEN` only to the repositories and disclosure actions `fiach` needs. In sandbox mode it also clones the repositories under review.
- Avoid broad write access, org-wide scopes, or access to unrelated private repositories.
- Use an `OPENROUTER_API_KEY` with the smallest practical billing and account exposure.
- If using a direct provider, apply the same least-privilege and billing limits to `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or `GOOGLE_API_KEY`.
- Do not reuse high-trust personal credentials for the daemon.

You can copy the environment template to get started:
```bash
cp .env.example .env
```

### Issue test maintenance

Issue fixes for test maintenance, including mutation-survivor reports, use the
`test_maintenance` validation policy. Workers can propose test-only patches or
justified mutation exclusions, including scoped `.config/mutants.toml` changes.
The host requires a passing test command on the patched tree and independent
verification before opening a draft PR for maintainer review. No failing baseline
is required. Project area permissions still apply; the verifier must reject
production behavior changes, weakened tests, and unjustified exclusions.

### Development Checks

The repository pins Rust 1.98.1 in `rust-toolchain.toml`; the Nix shell uses the
same version. Run the fast contributor checks with:

```bash
nix develop --command just check
```

Run the package, NixOS module, Rust formatting, Nix formatting, and spelling
checks exposed by the flake with:

```bash
nix flake check --no-write-lock-file -L
```

CI uses the `rith-nix` runner's NixOS-managed Attic substituters and trusted
public keys. All PRs, including forks, can pull from the public
`https://cache.thesimplekid.dev/tsk` cache without credentials.

Successful checks on pushes to `main` also upload their Nix closures: the Rust
job uploads its development environment, and the flake job uploads every check
output for the runner's system, including the package. Cargo's mutable build
directory from `just check` is not uploaded.

Set the repository Actions secret `ATTIC_TOKEN` to an Attic token with pull and
push permissions for the `tsk` cache. Only the upload steps receive it; PR runs
never log in or upload. The upload helper uses temporary Attic configuration and
removes it when finished, without modifying the runner's persistent settings.
Missing credentials or upload failures fail the upload step on `main`.
The Attic client comes from the repository's pinned nixpkgs input.

---

## 📖 Usage Examples

### Provider request diagnostics

At the default `info` log level, provider request spans record the model,
serialized payload bytes, and output-token limit actually sent. Review and issue
stages attach repository and PR/issue context. Jev decision errors explicitly
report `requested_output_tokens="not_sent"`. These diagnostics omit request and
response bodies, credentials, and raw provider error text. Payload bytes include
tools and settings; they are not input token counts. Error categories distinguish
explicit context/output limits and leave ambiguous token-limit errors unspecified.

Fiach treats HTTP 400/422 request rejections as terminal. PR reviews use the
existing fatal-error policy (including stopping the daemon). Issue triage persists
the rejection until its evidence/configuration fingerprint changes; transient
failures retain timed backoff. Screening can still split oversized batches into
smaller requests. Provider-level transport retries remain separate.

### Review cost limits

`max_cost_usd` (CLI: `--max-cost`, NixOS: `maxCostUsd`) limits observed spending
across skill selection, finder lanes, verification, and duplicate suppression.
With verification enabled, discovery can use 70% of this limit; the remaining
30% is reserved for verification. The verifier can also use any unspent discovery
funds. Without verification, discovery can use the full limit.

Provider-reported charges take precedence over token prices, including explicit
price overrides. OpenRouter returns the account charge in
[`usage.cost`](https://openrouter.ai/docs/cookbook/administration/usage-accounting),
which Fiach sums per model call across lanes and sessions. When a call reports no
charge, configured or model token prices are used as a fallback for that call. Logged
costs can therefore include estimates and are not invoice reconciliation.

Limits are checked against observed usage; in-flight requests and parallel lanes
can overshoot before their usage arrives. A reserve improves the chance of
verification completing but cannot guarantee it. Budget-stopped reviews are saved
as **unverified**, with the exhausted phase in the JSON and Markdown artifacts.
They are reported as incomplete and do not trigger disclosure, even when
`notify_on_empty` is enabled.

### Context window and compaction

Each agent session summarizes its history once a model call uses more than 80%
of the model's context window. The window comes from the provider; for a model
the provider does not know, `oi-kit` assumes 128,000 tokens, so a larger model
compacts far too early. Set the real window with `context_limit` (CLI:
`--context-limit`, NixOS: `contextLimit`):

```toml
[daemon]
provider = "openai"
model = "ergo"
context_limit = 262144 # compacts above ~209,700 tokens
# verifier_context_limit = 200000
```

`verifier_context_limit` applies to the verifier session. When it is unset the
verifier uses `context_limit`, unless `verifier_model` names a different model,
in which case the provider's value applies. The same two keys are accepted
under `[review]` and `[issues.worker]`. Goose's `GOOSE_CONTEXT_LIMIT`
environment variable is not read.

### 1. The Autonomous Security Daemon (Sync PR Mode)

This is the primary use case. Run `fiach` as a background daemon that monitors multiple repositories. Out of the box, the daemon searches for **any open PR updated in the last 4 months**. 

When it finds an actionable, verifier-approved finding, it will push a report PR to a centralized repository (`my-org/security-audits`).

```bash
cargo run -- daemon \
  --repos "my-org/core-backend,my-org/frontend-app" \
  --report-mode sync-pr \
  --sync-repo "my-org/security-audits" \
  --interval 300 \
  --provider "openrouter" \
  --model "google/gemini-3.1-pro-preview" \
  --skip-prs "123,my-org/core-backend#456" \
  --allowed-author-associations "COLLABORATOR,CONTRIBUTOR,MEMBER,OWNER" \
  --max-workers 4
```

### 2. Single PR Review (PR Comment Mode)

If you just want to run a one-off review on a specific PR and have the bot comment its findings directly on that PR:

```bash
cargo run -- review \
  --repo "org/repo" \
  --pr 1835 \
  --report-mode pr-comment
```

### 3. General PR Code Review

For a non-security review focused on correctness, regressions, API compatibility, and maintainability:

```bash
cargo run -- review \
  --repo "org/repo" \
  --pr 1835 \
  --persona "builtin:pr-review" \
  --report-mode pr-comment
```

### 4. Local Only (Testing a New Persona)

Testing a new code-quality persona and just want to see the markdown output saved to your current directory:

```bash
cargo run -- review \
  --repo "my-org/repo" \
  --pr 42 \
  --persona "builtin:code-quality" \
  --report-mode local
```

### 5. Interacting with the Daemon Web Server

When running the daemon, an interactive web server starts automatically on port `3000` (configurable via `--port`). This allows you to inspect the daemon's history and trigger reviews on demand.
Set `FIACH_SERVER_TOKEN` to require `Authorization: Bearer <token>` or `X-Fiach-Token: <token>` on review and job endpoints. Liveness, readiness, and aggregate metrics remain unauthenticated on the loopback-only listener.

- **Check health:**
  ```bash
  curl http://localhost:3000/health
  ```
- **Check readiness:** validates both the durable state store and the in-process scheduler.
  ```bash
  curl http://localhost:3000/ready
  ```
- **Read Prometheus metrics:** exposes scheduler jobs, deduplicated backlog counts by lifecycle phase (`fiach_review_backlog{phase="..."}`), last completed discovery timestamp (`fiach_poll_last_discovery_timestamp_seconds`), durable review status counts, and recorded review cost and usage.
  ```bash
  curl http://localhost:3000/metrics
  ```
  Usage totals are sums over the stored review records, like the cost gauge:
  `fiach_recorded_review_tokens{kind="input"|"cached_input"|"output"}`,
  `fiach_recorded_review_compactions`, and
  `fiach_recorded_review_duration_seconds`. Divide by the `fiach_reviews`
  counts for per-review averages. `cached_input` is the part of `input` the
  provider reported as served from its prompt cache; it stays 0 when the
  provider does not report cache usage. For one review, `/reviews` returns the
  same figures as `input_tokens`, `cached_input_tokens`, `output_tokens`,
  `compactions`, and `duration_secs`. Cached tokens and compactions count agent
  sessions (lanes, coordinator, verifier) and read as 0 on records written
  before they were tracked.
- **List all reviewed PRs:**
  ```bash
  curl http://localhost:3000/reviews
  ```
- **Trigger a manual review immediately:**
  ```bash
  curl -X POST -H "Content-Type: application/json" \
       -d '{"owner":"my-org", "repo":"repo", "pr":42}' \
       http://localhost:3000/review
  ```
  The accepted response is process-local job metadata:
  ```json
  {"job_id":"<opaque-id>","status":"queued"}
  ```
  Manual and polled reviews share one FIFO scheduler. Its queue capacity is
  `max(2 × max_workers, 16)`; manual work does not preempt a running review.
- **Inspect a queued or running job:**
  ```bash
  curl http://localhost:3000/jobs/<job_id>
  ```
  Jobs report `queued`, `running`, `completed`, `failed`, `skipped`, or
  `cancelled`, along with their target and timestamps. The newest 1,000
  terminal jobs are retained in memory. Job IDs and statuses do not survive a
  daemon restart; an unknown or evicted ID returns `404`. Durable review claims
  left `in_progress` by a stopped daemon are marked failed during startup so
  normal retry policy can reclaim them immediately.
- **Get JSON metadata for a specific review:**
  ```bash
  curl "http://localhost:3000/review?owner=my-org&repo=repo&pr=42"
  ```
- **Read the Markdown report for a specific review:**
  ```bash
  curl "http://localhost:3000/review/content?owner=my-org&repo=repo&pr=42"
  ```
  Report content is loaded from the authoritative absolute artifact path stored
  with the review record, including reports produced by sandbox workers.

### Review backlog for Grafana

Use `GET /reviews/backlog` for a per-PR table and `/metrics` for Prometheus
aggregates (`fiach_review_backlog{phase="..."}` and
`fiach_poll_last_discovery_timestamp_seconds`). A Grafana JSON data source can
send the server token as a secure Bearer header and read the `items` array.
Optional query parameters narrow results server-side before pagination:
`phase` (comma-separated phases, e.g. `eligible_waiting,running,needs_intervention`),
`source` (comma-separated `poll`, `scheduler`, `history`), `repository` (exact
target), and `in_latest_discovery` (`true` or `false`). Unknown `phase` or
`source` values return `400`. For example, this prints every eligible waiting
PR, including work deferred beyond scheduler capacity:

```bash
offset=0
while [[ $offset != null ]]; do
  page=$(curl -fsS -H "Authorization: Bearer $FIACH_SERVER_TOKEN" \
    "http://localhost:3000/reviews/backlog?phase=eligible_waiting&offset=$offset&limit=100") || exit 1
  jq -r '.items[] | [.repository, .pr_number, .commit_hash, .review_kind, .source] | @tsv' <<< "$page"
  offset=$(jq -r '.next_offset' <<< "$page")
done
```

Each item represents one repository, PR number, head commit and review kind.
`source=poll` means deferred work. `source=scheduler` identifies an admitted
job with an ID, queue/start timestamps, and sanitized `failure_stage` and
`failure_reason` categories when a job fails. Poll work becomes
`eligible_waiting` after the eligibility checks pass. Workers recheck before
claiming the review. `candidate` covers requests awaiting checks, including
manual requests whose head is still `pending`. A manual job can claim several
personas in sequence. `running` starts at the concrete review claim. A checked
job that a later completed poll drops while queued is `retired` until the
scheduler drains it; a failed forge poll for a repository preserves that
repository's previously discovered backlog and does not advance
`discovery_at` if no repository completed discovery.

`source=history` means there is no live job or deferred request for that row.
The nested `record` gives the latest durable outcome for that target, retry
count, earliest retry time, intervention flag and sanitized failure category.
Phases include `retry_cooldown`, `needs_intervention`, `failed`, `completed`,
`unverified`, `markdown_only`, `skipped` and `cancelled`. A terminal job with
no durable result can be `finished`. A durable queued or in-progress record
alone is `recorded`. Only a live claim appears as running after restart.

All timestamps are Unix seconds. `snapshot_at` dates the response.
`discovery_at` dates the last poll batch consumed by the submitter and is null
before the first batch. `in_latest_discovery` indicates whether that exact head
appeared in the batch, subject to configured PR states, filters, limits and
successful forge queries. It can include closed PRs when configured. Older
heads and closed PRs can remain visible through retained jobs or durable
records. The scheduler retains up to 1,000 terminal jobs until restart. The
database retains the latest record per repository/PR/kind until replaced.

Pages are ordered by repository, PR number, head and kind. The default limit is
100 and the maximum is 500. Follow `next_offset` until null. Each page reads
live data; changes between requests can shift offsets. Refresh from offset zero
and key dashboard rows by the four identity fields.

### State database migration

The redb schema is versioned and migrated automatically when the daemon opens
the database. Before a legacy database is migrated, Fiach writes a sibling
`<database>.v1.backup` file. Legacy flat reports and sandbox run artifacts are
recorded when they can be found; missing files leave the corresponding artifact
path empty. Migration uses one database transaction, so a failed migration does
not replace the original records.

---

## 📝 Crafting a Persona

Fiach uses a small coordinator prompt to manage review lanes and structured results. You can configure the daemon to use different personas via the `--persona` flag.

If omitted, it defaults to `--persona builtin:security`. You can also pass `--persona builtin:pr-review`, `--persona builtin:code-quality`, or an absolute path to a custom Markdown file.

To run multiple independent passes for each PR, configure `personas`:

```toml
[daemon]
personas = ["builtin:pr-review", "builtin:security"]
max_workers = 2
```

Each persona gets its own state key and report path, so a successful PR review pass does not suppress the security pass for the same PR/commit. In `sync-pr` mode, non-default personas also get persona-scoped sync branches and report files. `max_workers` applies to the expanded review-job queue: two personas across ten PRs creates twenty review jobs.

A custom persona file can contain these placeholders which are filled at runtime:
- `{repo}` — The target repository.
- `{pr_number}` — The PR being reviewed.
- `{base_branch}` — The base branch the PR is merging into.
- `{report_path}` — The absolute path where Fiach writes the final rendered Markdown report.
- `{skill_hint}` — Instructions for loading optional domain skills.

### Review Lanes

Every review runs the configured persona as a mandatory `persona` lane, even when `review_lanes` is empty. The host runs that lane and passes its result to a coordinator with a small prompt. Additional review lanes provide narrower lenses within the same review, sharing one report and verifier/disclosure flow. The `persona` lane name is reserved; configure its methodology through `persona`, not `review_lane_prompts`.

This differs from `personas`: multiple personas create separate review jobs, state keys, and reports; lanes feed back into the same parent finder, which submits one combined structured result.

Example for a general PR review:

```toml
[daemon]
persona = "builtin:pr-review"
review_lanes = ["correctness", "concurrency", "api-compat", "tests"]
max_review_lanes = 2
```

Example for a security review with a custom domain lane:

```toml
[daemon]
persona = "builtin:security"
review_lanes = ["input-boundaries", "cashu-mint", "state-atomicity"]
max_review_lanes = 2

[daemon.review_lane_prompts]
cashu-mint = """
Focus on Cashu mint correctness:
- quote idempotency
- blinded signature issuance
- keyset transitions
- accounting invariants
Only report concrete PR-introduced issues.
"""
```

Lane names and custom prompt keys are normalized before matching, so `Cashu Mint`, `cashu_mint`, and `cashu-mint` all refer to the same lane. If a lane has no custom prompt, Fiach uses a built-in focus prompt for known lanes such as `security`, `correctness`, `concurrency`, `api-compat`, `tests`, `performance`, and `observability`; unknown lanes get a generic focus prompt.

The built-in `summary` lane produces a neutral structured description of what
the PR changes. It does not make a review decision and is stored separately
from findings. Buzz delivery enables this lane automatically.

The host runs the selected lanes as inspection-only sessions, at most `max_review_lanes` at a time (including the mandatory persona lane and any summary lane). Each lane gets a bounded deadline per attempt and one replacement after a session error or empty result; a lane that hits its deadline, a provider failure, or its turn limit is not replaced. A lane that does not complete leaves the finder incomplete. The coordinator receives the completed lane results, merges candidates describing the same root cause, and submits `submit_finding` or `submit_no_findings`. Lanes return candidate JSON and do not call reporting tools; custom persona files keep their methodology and placeholders, but the appended lane execution contract overrides old instructions to submit findings or write reports.

You can optionally make a specialist lane conditional on the change being relevant:

```nix
services.fiach.reviewLaneConditions."public-wallet-api-ffi" = ''
  Run when the change could require corresponding updates to CDK wallet
  FFI bindings: public wallet APIs, signatures, behavior, shared exported
  types, errors, conversions, or the wallet bindings themselves.
  Consider shared types and re-exports. Skip only clearly unrelated changes.
'';
```

Keep the lane in `reviewLanes`; its existing `reviewLanePrompts` entry defines how
it reviews code once selected. The equivalent TOML setting is
`[daemon.review_lane_conditions]` or `[review.review_lane_conditions]`, with
lane names as keys and applicability conditions as string values.

Lane conditions are **optional**. An empty map preserves existing behavior.
Lanes without conditions always run. Conditions must name configured lanes;
empty conditions, conflicting normalized names, and conditions on the mandatory
`persona`, `summary`, or `pr-summary` lanes are configuration errors.

With `TYPESAFE_API_KEY` available, Fiach evaluates conditions before running lanes
using the same diff base as the review, including incremental rereviews. Jev
returns `run`, `skip`, or `uncertain`. Only `skip` with probability at least 0.98
and confidence at least 0.95 removes a lane. Missing credentials, uncertainty,
API failures, insufficient budget, and empty, binary, oversized, or incomplete
diff context all run the configured lanes. No PR title or description can
authorize skipping a lane by itself. Conditions and diff content are passed as
data to a tool-free classification request.

The selected lanes drive both lane execution and completion tracking. Structured
artifacts include `lane_selection` decisions with conditions, actions, model,
probability, and confidence where available; Markdown distinguishes lanes
selected to run from lanes skipped as irrelevant. A skip is never recorded as a
completed review or a no-findings result. Selection has a thirty-second total
timeout, uses the shared Jev request limits below, and counts against the finder
budget. `dedupe_existing_comments` controls deduplication independently of lane
selection.

After the independent verifier finishes, Fiach fetches current PR discussion and uses TypeSafe Jev to compare verified findings with existing comments. Set `TYPESAFE_API_KEY` in the process environment or NixOS service environment file; review sandboxes reach Jev through the host model broker. Jev decisions take effect immediately, without shadow mode. The integration uses `oi-kit-providers`’s decision API with the direct TypeSafe provider and pins the model to `jev-1.13.0`. The `oi-kit` and `goose` crates are pinned together to upstream commit `12226d47d49606fae384e3e212c68f08ef862454` (`v1.62.0` / `oi-kit` `0.1.0-alpha.16`), which includes decision-provider support. Fiach retains answer validation, caching, cost budgets, and shared provider cooldowns.

Jev compares each finding with batches of up to eight comments using typed choices: same root issue, different issue, or insufficient evidence. Suppression requires a same-issue probability of at least 0.98 and confidence of at least 0.95. A definite non-match requires a different-issue probability of at least 0.95 and confidence of at least 0.90 for every comment. Comment IDs come from the supplied discussion, and the artifact records the matched ID, model, probability, and confidence. These conservative thresholds are policy defaults, not an accuracy guarantee.

Uncertain comparisons, oversized inputs, missing credentials, and service failures fall back to the finder coordinator for the unresolved findings only. That continuation has only reporting tools. Valid Jev decisions survive fallback failures; any remaining unresolved findings stay eligible for publication. Both sandboxed and local execution finish deduplication before returning artifacts for host disclosure.

Lane selection captures the complete diff with three context lines per hunk, up to 80 KiB, plus up to 8 KiB of changed paths. Its serialized Jev request is capped at 96 KiB; deduplication requests retain a 24 KiB cap. These are byte limits, not token counts: Jev separately enforces its 32k-token state-plus-longest-question limit and 64k-token total request limit. API context-limit errors run all configured lanes. Diff-size failures and Git failures have distinct diagnostics, also recorded in lane-selection artifacts. Requests have a ten-second timeout and each Jev phase has a thirty-second total timeout. Inputs are never truncated to force a decision. Reported usage is included in review totals, using the pinned model's [published price](https://docs.typesafe.ai/models) of $0.042 per million input tokens (output is free). Estimated request cost is checked against the remaining budget before sending. Usage from requests that fail without a usable response cannot be accounted for; Fiach does not retry those requests before falling back.

`lane_timeout_mins` in `[review]` or `[daemon]` (CLI: `--lane-timeout-mins`, NixOS: `services.fiach.laneTimeoutMins`) sets a positive timeout in minutes for each lane attempt. A lane that reaches this deadline is not replaced; only a session error or empty result earns one replacement, which receives the same allowance. For example, `timeoutMins = 60; laneTimeoutMins = 20;` allows up to twenty minutes per attempt. The overall finder phase deadline still includes lane selection, queued lanes, any replacement attempt, and coordinator work, so it can cut an attempt short. Unset, the per-attempt timeout remains one quarter of `timeout_mins`, capped at five minutes.

`dedupe_existing_comments = false` disables both Jev and coordinator discussion comparison. The fallback coordinator uses the finder provider/model. Verifier provider/model settings remain independent. `timeout_mins` applies separately to the initial coordinator/lane phase, verifier phase, and fallback duplicate-decision continuation. The sandbox hard limit allows those enabled phases plus five minutes for setup and the bounded Jev phases.

### Buzz Review Threads

Fiach can publish completed reviews to Buzz through the embedded
`buzz-client` and `buzz-sdk` libraries in the trusted host process. General
review personas create a root message in the public channel containing the PR
summary, followed by one direct thread reply for each verifier-approved,
non-duplicate finding. Security personas create a separate thread in the
configured private channel, and only when they have verified findings.
Security content never falls back to the public channel.

```toml
[daemon]
personas = ["builtin:pr-review", "builtin:security"]

[daemon.buzz]
relay_url = "https://buzz.example.com"
public_channel = "00000000-0000-0000-0000-000000000001"
security_channel = "00000000-0000-0000-0000-000000000002"
private_key_env = "FIACH_BUZZ_PRIVATE_KEY"
```

Set `FIACH_BUZZ_PRIVATE_KEY` in the Fiach service environment and ensure that
identity is a member of both channels. `auth_tag_env` may name an environment
variable containing a NIP-OA auth tag when the identity is managed. Buzz
delivery is additive to `report_mode`; a delivery failure is logged without
changing the completed GitHub review result. Re-reviews of the same PR and
persona reuse the original Buzz summary thread. Fiach stores the root event and
delivered finding identities in its review database, then appends only new
findings after later commits.

The daemon can also answer questions about a completed review when its Buzz
identity is tagged inside the corresponding review thread:

```toml
[daemon.buzz.questions]
enabled = true
provider = "openrouter"             # Defaults to daemon.provider
model = "openai/gpt-5-mini"         # Defaults to daemon.model
allowed_pubkeys = []                # Empty allows any channel member
max_question_bytes = 4096
timeout_secs = 120
```

For example, reply in the thread with `@Fiach why was this rated high
severity?`. Fiach requires the cryptographic Buzz `p` tag produced by a real
mention; matching plain text is not sufficient. It uses the same private key
and pubkey that publish summaries and findings, and replies beneath the
question in the same thread while mentioning the asker.

Questions are matched to the persisted thread root and channel before any model
request. Public threads receive only their public review artifact, while
security-thread questions remain scoped to the configured private channel. The
question model receives the persisted structured review evidence without
shell, reporting, or GitHub disclosure tools. Processed event IDs and the relay
cursor are stored in the review database so reconnects do not duplicate
answers. The Buzz identity must have a profile/channel membership that lets
clients resolve its display name into the correct pubkey.

For the NixOS module, enable the dedicated Buzz options:

```nix
services.fiach = {
  enable = true;
  personas = [ "builtin:pr-review" "builtin:security" ];

  buzz = {
    enable = true;
    relayUrl = "https://buzz.example.com";
    publicChannel = "00000000-0000-0000-0000-000000000001";
    securityChannel = "00000000-0000-0000-0000-000000000002";
    questions.enable = true;
  };
};
```

The module writes `[daemon.buzz]` and defaults Buzz-enabled services without an
explicit `personas` list to the general PR-review and security personas. No
Buzz CLI package is required. Put `FIACH_BUZZ_PRIVATE_KEY` (and the optional
auth-tag variable) in `services.fiach.environmentFile`.

### Structured Reporting and Verification

Fiach uses structured reporting as the default review path for all personas. The finder agent does not directly post to GitHub and does not decide disclosure from Markdown frontmatter. Instead, it submits candidates through in-process reporting tools:

- `submit_finding` records one candidate finding.
- `submit_no_findings` records that the finder found no candidates.

When candidate findings exist and `verify_findings = true`, Fiach runs a separate verifier session. The verifier may use the same provider/model as the finder, or a separate model configured with:

```toml
[daemon]
provider = "openrouter"
model = "google/gemini-3.1-pro-preview"
verifier_provider = "openrouter" # optional
verifier_model = "anthropic/claude-sonnet-4" # optional
```

The verifier reviews all candidates in one pass and submits one `submit_verdict` per finding. Structured verdicts are authoritative for metadata and disclosure. Markdown reports are still written for humans, alongside JSON artifacts:

- `report.md`
- `report.structured.json`
- `report.policy.json`

Workspace preparation materializes at most 16 MiB of the aggregate PR patch in
`.pr_diff.txt`, preventing oversized PRs from consuming unbounded host memory.
When that cap is reached the artifact contains a truncation marker; the agent
can inspect omitted changes one file at a time with `safe_diff.sh`.

For `report_mode = "pr-comment"`, Fiach posts a GitHub PR review only when all host-side policy checks pass:

- the PR is still open,
- the verifier confirmed the finding,
- the verifier marked it as introduced by the PR,
- command transcript evidence is present,
- for inspection-only verifiers, the host recorded an inspection of a file the finding cites,
- the comment anchor is valid in the PR diff.

This is the same flow for `builtin:security`, `builtin:pr-review`, and `builtin:code-quality`: persona changes what the finder looks for, while the host-side reporting and disclosure policy stays deterministic. Invalid inline anchors are downgraded into the review summary. Merged or closed PRs never receive PR comments. `report_mode = "sync-pr"` can still publish the local rendered report to the configured sync repository.

*See `personas/security-persona.md` for a complete example of an aggressive, CTF-style vulnerability hunting prompt.*

---

## ❄️ NixOS Deployment

`fiach` comes with a NixOS module for easy deployment as a systemd background service.

In your `flake.nix` or `configuration.nix`:

```nix
{
  inputs.fiach.url = "github:your-org/fiach";

  outputs = { self, nixpkgs, fiach, ... }: {
    nixosConfigurations.my-server = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        fiach.nixosModules.default
        {
          services.fiach = {
            enable = true;
            
            # The repos to poll
            repos = [ "my-org/core-app" "my-org/website" ];
            
            # Polling settings
            interval = 300;
            filterByUpdated = true;
            updatedWithinDays = 120;
            prStates = [ "open" "merged" ];
            prLimit = 1000;
            maxWorkers = 1;
            verifyFindings = true;
            provider = "openrouter";
            
            # The persona to use (defaults to builtin:security if omitted)
            # Use builtin:pr-review for general non-security PR review.
            persona = "builtin:security";

            # Optional focused lanes inside the persona. These feed one combined report.
            reviewLanes = [ "input-boundaries" "cashu-mint" "state-atomicity" ];
            maxReviewLanes = 2;
            reviewLanePrompts.cashu-mint = ''
              Focus on Cashu mint correctness:
              - quote idempotency
              - blinded signature issuance
              - keyset transitions
              - accounting invariants
              Only report concrete PR-introduced issues.
            '';
            
            # Model to use
            model = "openrouter/anthropic/claude-3-7-sonnet";

            # Optional verifier override. Defaults to provider/model above when unset.
            verifierProvider = "openrouter";
            verifierModel = "anthropic/claude-sonnet-4";
            
            # Disclosure Configuration
            reportMode = "sync-pr";
            syncRepo = "my-org/security-audits";
            
            # Environment file containing host-only GITHUB_TOKEN
            # and the selected provider API key.
            # FIACH_SERVER_TOKEN is optional and protects the local web control API.
            environmentFile = "/run/secrets/fiach-env";

            # Optional tracing filter. Use fiach=debug or fiach=trace when debugging.
            logFilter = "fiach=info,goose=warn,oi_kit=warn,rmcp=warn,sacp=warn,reqwest=warn,hyper=warn,oi_kit_providers::http_status=error";

            # Sandbox Isolation (Highly Recommended)
            # Isolates each PR review inside a systemd-nspawn container.
            sandbox = {
              enable = true;
              
              # Network Mode:
              # - "host" (default): Most reliable service-mode option today. Shares the host network stack.
              # - "bridge": Attach each sandbox to an existing br-nspawn bridge.
              # - "veth": Better namespace isolation. Allows outbound public IPv4 internet but drops
              #   traffic to the host, other sandboxes, private/link-local ranges, and IPv6. It does
              #   NOT restrict the sandbox to GitHub/OpenRouter only.
              # - "private": Fully offline.
              networkMode = "veth";
            };
          };
        }
      ];
    };
  };
}
```

### Deploying optional Jev support

1. Update your Fiach flake input to a revision containing Jev support. If the
   input is named `fiach`, run `nix flake update fiach` from your NixOS
   configuration repository after that revision is published to the branch you
   track. An older pin will not recognize `reviewLaneConditions`.

2. Add `TYPESAFE_API_KEY=your-key` to the secret supplying
   `services.fiach.environmentFile`. Keep the key in your secret manager, not in
   a Nix string. For the Beekeeper setup with `fiach-environment.service`, add
   this line to the encrypted `fiach-env.age` source using your normal secret
   editing workflow. The existing assembly script copies it into
   `/run/fiach/environment`; no script change is needed. Review sandboxes
   reach Jev through the host model broker automatically.

3. Add an applicability condition for each lane you want Jev to select. For
   the CDK configuration, add this alongside the existing lane prompts:

   ```nix
   services.fiach = {
     reviewLaneConditions."public-wallet-api-ffi" = ''
       Run when the change could require corresponding updates to CDK wallet
       FFI bindings: public wallet APIs, signatures, behavior, shared exported
       types, errors, conversions, or the wallet bindings themselves.
       Consider shared types and re-exports. Skip only clearly unrelated changes.
     '';
     dedupeExistingComments = true;
   };
   ```

   Keep `public-wallet-api-ffi` in `reviewLanes` and retain its full
   `reviewLanePrompts` entry. Leave `security` without a condition so it always
   runs. The key also enables Jev deduplication when
   `dedupeExistingComments = true`; there is no separate Jev enable switch.
   Finder and verifier provider/model settings stay as configured.

4. Build and activate your NixOS configuration with your usual deployment
   command, for example `sudo nixos-rebuild switch --flake .#my-server` on the
   target host. Replace `my-server` with your configuration name. For the
   runtime credential assembly setup, refresh credentials before restarting
   Fiach:

   ```sh
   sudo systemctl restart fiach-environment.service
   sudo systemctl restart fiach.service
   sudo systemctl status fiach.service
   sudo journalctl -u fiach.service -f
   ```

   If your environment file is supplied directly by a secret manager, omit
   the `fiach-environment.service` command. Restarting Fiach is required for it
   to pick up a changed environment file.

5. Inspect the next eligible review's JSON `lane_selection` field and Markdown
   **Lane Selection** section. A Jev decision records its model, probability,
   and confidence; a fallback records why the lane ran. A lane running does
   not by itself prove Jev was called. Existing reviewed commits are not
   automatically reviewed again just because the configuration changed.
   Deduplication is exercised when verified findings and existing discussion
   are available; matched decisions record the existing comment ID and Jev
   metadata. Decisions take effect immediately, without shadow mode.

To disable Jev entirely, remove `TYPESAFE_API_KEY` from the secret, refresh any
assembled environment file, and restart Fiach. All configured lanes then run,
and existing-comment deduplication uses the coordinator fallback. To disable
only lane selection, remove `reviewLaneConditions`; Jev deduplication remains
available. Setting `dedupeExistingComments = false` disables both Jev and
coordinator deduplication, independently of lane selection.

### Available Configuration Options

The following options are available under `services.fiach`:

| Option | Type | Default | Description |
|---|---|---|---|
| `enable` | boolean | `false` | Enable the Fiach Daemon. |
| `repos` | list of string | *none* | List of repositories to monitor (e.g., `["org/repo"]`). |
| `port` | integer | `3000` | Port for the interactive web server. |
| `interval` | integer | `300` | Polling interval in seconds. |
| `updatedWithinDays` | integer | `120` | Number of days to look back for updated PRs when `filterByUpdated` is enabled. |
| `filterByUpdated` | boolean | `true` | Whether to include the `updated:>=` GitHub search filter when discovering PRs. Set to `false` to query only by PR state and draft setting. |
| `prStates` | list of string | `["open"]` | List of PR states to poll (e.g., `["open"]`, `["open", "merged"]`). |
| `prLimit` | integer | `1000` | Maximum number of PRs to fetch from GitHub per polling cycle. |
| `skipPrs` | list of string | `[]` | PR numbers or repo-qualified PRs to skip. |
| `allowedAuthorAssociations` | list of string | `["COLLABORATOR", "CONTRIBUTOR", "MEMBER", "OWNER"]` | GitHub PR author associations allowed to trigger daemon reviews. |
| `maxWorkers` | integer | `1` | Maximum number of review jobs to run concurrently per polling query. `0` means unlimited. With multiple personas, each PR/persona pair is a review job. |
| `drafts` | boolean | `false` | Whether to include draft PRs. |
| `provider` | string | `"openrouter"` | `oi-kit` provider to use: `"openrouter"`, `"anthropic"`, `"openai"`, `"google"`, or `"chatgpt_codex"`. |
| `model` | string | `"google/gemini-3.1-pro-preview"` | Model to use with the selected provider. |
| `verifierProvider` | string or null | `null` | Provider to use for the verifier pass. Defaults to `provider` when unset. |
| `verifierModel` | string or null | `null` | Model to use for the verifier pass. Defaults to `model` when unset. |
| `environmentFile` | path | *none* | Environment file containing host-only forge tokens (`GITHUB_TOKEN` / `FORGEJO_TOKEN`), the selected provider API key, and optionally `FIACH_SERVER_TOKEN`. |
| `chatgptCodexTokenFile` | string or null | `null` | Writable path of the ChatGPT OAuth token file for `provider = "chatgpt_codex"`. Defaults to Goose's cache under the service home. |
| `forgejoHost` | string or null | `null` | Host authorized to receive `FORGEJO_TOKEN`, e.g. `git.cashu.dev`. |
| `logFilter` | string | `"fiach=info,goose=warn,oi_kit=warn,rmcp=warn,sacp=warn,reqwest=warn,hyper=warn,oi_kit_providers::http_status=error"` | Tracing filter passed to `RUST_LOG` for the daemon and sandboxed review children. |
| `persona` | string | `"builtin:security"` | Single persona source to use (e.g., `"builtin:security"`, `"builtin:pr-review"`, `"builtin:code-quality"`, or an absolute path). |
| `personas` | list of string or null | `null` | Persona sources to run independently for each PR. Takes precedence over `persona`. |
| `reviewLanes` | list of string | `[]` | Focused review lanes the host runs as inspection-only sessions inside each persona review before the coordinator submits one combined structured result. |
| `reviewLanePrompts` | attrset of string | `{}` | Custom prompt text keyed by review lane name. Keys are normalized like `reviewLanes` before matching. |
| `maxReviewLanes` | integer | `3` | Maximum number of review lane subagents to run concurrently inside each review. |
| `withSkill` | string or null | `null` | Optional skill name to instruct the agent to use. |
| `reportMode` | enum (`"local"`, `"pr-comment"`, `"sync-pr"`, `"hybrid"`) | `"local"` | Mode for reporting findings. `hybrid` comments on PR-introduced findings and syncs non-PR security findings. |
| `syncRepo` | string or null | `null` | GitHub repository to sync reports to. Required if `reportMode` is `"sync-pr"`, and for non-PR security findings in `hybrid` mode. |
| `notifyOnEmpty` | boolean | `false` | Whether to create PRs or comments even if no findings were found. |
| `verifyFindings` | boolean | `true` | Run a verifier pass before disclosure when findings are present. |
| `timeoutMins` | integer | `30` | Timeout in minutes for each review session. |
| `contextLimit` | positive integer or null | `null` | Model context window in tokens; sessions compact above 80% of it. Unset: the provider's value, or 128000 for models it does not know. |
| `verifierContextLimit` | positive integer or null | `null` | Verifier context window in tokens. Defaults to `contextLimit` unless `verifierModel` is set. |
| `laneTimeoutMins` | positive integer or null | `null` | Timeout per lane attempt. A lane that times out is not replaced; a replacement after a session error or empty result gets the same allowance. Null preserves the derived default (one quarter of the phase timeout, capped at five minutes). |
| `maxRetries` | integer | `3` | In-session provider retries: how often one agent session re-prompts after a transient model error. Distinct from `maxReviewRetries`. |
| `maxReviewRetries` | unsigned integer | `5` | Whole-review retries per commit after a failed review attempt, with backoff. Failures while the provider circuit is open do not count. |
| `retryDelaySecs` | integer | `10` | Initial delay in seconds before an in-session provider retry; doubles after each retry. |
| `providerFailureThreshold` | unsigned integer | `5` | Consecutive transient provider failures that open the provider circuit and pause review dispatch. `0` disables the breaker. |
| `providerProbeIntervalSecs` | positive integer | `60` | Seconds between probe calls while the provider circuit is open. |
| `maxCostUsd` | float or null | `null` | Maximum observed budget in USD for each review. Cancels finder, verifier, and duplicate-suppression work at the limit. |
| `inputPricePerM` | float or null | `null` | Override input token price per 1M tokens in USD. |
| `outputPricePerM` | float or null | `null` | Override output token price per 1M tokens in USD. |
| `dataDir` | string | `"/var/lib/fiach"` | Directory to store state database and reports. |
| `contextGroups` | attrset | `{}` | Context groups mapped by target repo (contains `repos` list). |
| `sandbox.enable` | boolean | `false` | Enable Sandboxed PR reviews via systemd-nspawn. |
| `sandbox.networkMode`| enum (`"host"`, `"bridge"`, `"private"`, `"veth"`) | `"veth"` | Network mode for the sandbox. `veth` allows only public IPv4 egress through NAT. |
| `sandbox.allowedPrivateEgress` | list of `"address:port"` | `[]` | IPv4 TCP endpoints that `veth` sandboxes may reach despite the private-range filter, such as a LAN Nix cache. |
| `sandbox.extraArgs` | list of string | `[]` | Extra arguments to pass to `systemd-nspawn`. |
| `sandbox.memoryMax` | systemd size | `"8G"` | Aggregate memory limit for the daemon and all sandbox workers. |
| `sandbox.cpuQuota` | systemd percent | `"400%"` | Aggregate CPU quota for the daemon and all sandbox workers. |
| `sandbox.tasksMax` | positive integer | `4096` | Aggregate task limit for the daemon and all sandbox workers. |

Cost limits are enforced from provider-reported usage or configured token prices. Because usage is
reported after a model response, a single in-flight response can overshoot the limit. If neither
provider cost nor model pricing is available, Fiach logs that it cannot enforce the limit; set
`inputPricePerM` and `outputPricePerM` to make enforcement deterministic.

### NixOS Sandbox Network Examples

Default isolated veth networking:

```nix
services.fiach = {
  sandbox = {
    enable = true;
    networkMode = "veth";
  };
};
```

Bridge networking for hosts that already provide a `br-nspawn` bridge:

```nix
services.fiach = {
  sandbox = {
    enable = true;
    networkMode = "bridge";
  };
};
```

When using `bridge`, the host must create and maintain `br-nspawn`, addressing, DHCP or static addressing, forwarding, and NAT. Fiach passes `--network-bridge=br-nspawn` to `systemd-nspawn`; it does not create the bridge from the NixOS module.

### Sandbox Networking Limits

`systemd-nspawn` can isolate the sandbox from the host network namespace, but it does not provide destination allowlisting such as "only GitHub and OpenRouter".

- `sandbox.networkMode = "host"` is an explicit compatibility escape hatch that shares host networking.
- `sandbox.networkMode = "bridge"` attaches each sandbox to an existing `br-nspawn` bridge.
- `sandbox.networkMode = "veth"` is the default. It gives each sandbox its own `10.64.<index>.0/30` veth subnet and configures NixOS NAT for outbound internet access from the `10.64.0.0/16` sandbox pool. An `inet fiach_sandbox` nftables table drops all traffic from `ve-fiach-*` to the host, all forwarded IPv6, and forwarded IPv4 to private, shared, loopback, link-local (including `169.254.169.254`), multicast, documentation, and reserved ranges. Other sandboxes are unreachable because `10.64.0.0/16` is inside `10.0.0.0/8`. `sandbox.allowedPrivateEgress` exempts exact TCP endpoints. The table joins `networking.nftables` when that is enabled; otherwise the `fiach-sandbox-egress` unit loads it, and `fiach.service` stops if the filter is unloaded.
- `sandbox.networkMode = "private"` disables all network access, which also prevents GitHub and OpenRouter access.
- Restricting outbound traffic to specific public destinations requires further host-side rules on the `ve-fiach-*` interfaces, or a proxy-based egress policy.
- IP allowlists can be managed in NixOS firewall configuration, but they are brittle for CDN-backed services.
- If you need domain-level guarantees, use a dedicated proxy or egress gateway; `systemd-nspawn` alone is not sufficient.

`veth` supports concurrent workers by allocating a unique `/30` per active sandbox. Because the allocator uses the `10.64.1.0/30` through `10.64.254.0/30` pool, NixOS deployments using `veth` must set `maxWorkers` between `1` and `254`; `maxWorkers = 0` is rejected for this mode.

### Sandbox Write Scope

In daemon sandbox mode, the sandbox no longer gets write access to the whole `fiach` data directory.

- The sandbox writes only per-review artifacts in a dedicated run directory.
- The sandbox stdout/stderr stream is saved as `reports/runs/<repo>_PR<number>/nspawn.log` by default.
- Review state in `fiach.redb` is recorded by the host daemon after the sandbox exits successfully.
- Disclosure side effects are also performed by the host daemon after it validates the sandbox output.
- GitHub disclosure is journaled before publication and tagged with a hidden stable marker. After an interrupted publication, the host reconciles GitHub history before retrying and reuses an existing review or comment instead of duplicating it.

This reduces the impact of a malicious or prompt-injected agent: it can still produce a bad report, but it cannot directly corrupt the review database from inside the sandbox.

### Domain Skills In Sandbox Mode

`fiach` looks for domain skills in this order:
- `./.agents/skills` in the active review workspace
- `/etc/fiach/skills` packaged into the sandbox rootfs

This lets NixOS/systemd deployments keep using bundled skills such as `rust-security` even when the target PR repository does not contain its own `.agents/skills` directory.

## 🏗 Project Layout

- `src/main.rs`: Clap input parsing and runtime service wiring.
- `src/scheduler.rs`: Bounded FIFO scheduling and process-local job lifecycle.
- `src/execution.rs`: Common local/sandbox executor outcome contract.
- `src/finalizer.rs`: Host-only rendering, disclosure, reactions, and persistence.
- `src/forge.rs`: Forge boundary, repository identities, and adapter selection.
- `src/github.rs`: GitHub `gh` adapter.
- `src/forgejo.rs`: Forgejo REST adapter and ephemeral Git authentication.
- `src/daemon.rs`: Polling and sandbox/nspawn orchestration.
- `src/review.rs`: Finder, verifier, and duplicate-adjudication agent passes.
- `src/server.rs`: Axum-based interactive web server for daemon management and reporting.
- `src/workspace.rs`: Manages cloning the repo and checking out the PR into a temporary directory.
- `src/disclose.rs`: Handles the `ReportMode` logic (commenting or creating Sync PRs).
- `src/state.rs`: Typed, versioned, async redb state adapter.

Review lanes have host-enforced recovery. Each selected lane runs once and
receives at most one replacement after a session error or empty result. A
deadline, provider failure, or turn limit is not retried, since a fresh attempt
would most likely fail the same way and only add wall time. Each attempt is bounded by one quarter of the finder deadline,
capped at 300 seconds. Completed lanes remain available when another lane fails.
A missing, cancelled, or exhausted lane makes the review incomplete and prevents
disclosure; the coordinator does not run.

Finder timeouts and other incomplete finder exits preserve `report.md` and its
structured JSON sibling in the normal report location (the per-run artifact
directory for sandbox reviews). The JSON records the stop reason, elapsed time,
session ID, submitted candidates/summary, and lane states. Bounded raw lane notes
are stored separately from structured findings. These artifacts are explicitly
incomplete: no completed-review result is emitted and neither GitHub nor Buzz
finding disclosure runs. Cleanup of outstanding lanes is bounded and concurrent.

Whole-review retry policy is independent of in-session provider retries:
`--max-retries` (NixOS `maxRetries`) controls how often one agent session
re-prompts after a transient model error, while daemon `--max-review-retries`
(`daemon.max_review_retries` in TOML; NixOS `maxReviewRetries`) defaults to five
whole-review retries after the initial attempt. Failed reviews wait 5, 10, 20, 40, ... minutes,
capped at six hours plus up to 59 seconds of stable jitter. The persisted attempt
count and timestamp determine eligibility across restarts. Exhausted reviews wait
for a fresh trusted mention, a new commit, or an explicit operator-triggered
review; a fresh mention resets the attempt budget. New commits reset retry history
but still obey the existing mention gate when that gate applies; a mention no
completed review has answered still satisfies it. Eligible fresh
work is queued ahead of retries, preserving FIFO within each class.

Each failed review records a failure class: `provider` (the provider failed
while believed healthy, or rejected the job for auth or quota), `review` (the
review itself failed: timeouts, incomplete lanes, finalization), or
`provider_unavailable` (the provider circuit was open). The record also stores
`retry_not_before` and sets `needs_intervention` when whole-review retries are
exhausted or the provider rejected the job (auth, quota); those reviews will not
recover without an operator.

Provider circuit breaker: in sandboxed reviews every model call goes through the host model broker, and
all brokers share one circuit breaker for the finder and verifier providers.
After `provider_failure_threshold` consecutive transient failures (HTTP 408,
429, 5xx, connection errors, or interrupted streams; default 5) the circuit
opens: queued reviews stay queued and no new review starts. While open, the
daemon probes each distinct finder/verifier provider and model every
`provider_probe_interval_secs` (default 60). Each round has a 60-second timeout;
only a fully successful round closes the circuit. Ordinary successful calls
cannot clear another model’s outage. Failures recorded while the circuit is open
are classed `provider_unavailable` and do not use up whole-review retries. There
is no automatic model fallback. Unsandboxed daemon reviews call the provider
in-process, so the breaker counts whole failed review attempts instead of model
calls. Set the threshold to `0` to disable the breaker (CLI:
`--provider-failure-threshold`, `--provider-probe-interval-secs`; NixOS:
`providerFailureThreshold`, `providerProbeIntervalSecs`).

On upgrade, legacy failed records receive a fresh retry budget and a persisted,
staggered delay of 5–65 minutes. Their original attempt timestamp is preserved so
new mentions can override that delay. Repeated restarts do not move this schedule.

`/health` reports process liveness. `/ready` continues to report whether the daemon
can accept work and read its state; review failures do not turn readiness into a
restart trigger. `/health/reviews` (also included as `review_processing` in
`/ready`) reports review processing separately: oldest queued age, recent failure
rate, consecutive failures, last success time, and the last failure's sanitized
stage, reason, class, `needs_intervention`, and `retry_not_before`. It also
reports the provider circuit (`provider_circuit`: state, consecutive failures,
opened and last-probe times, open and probe counts), failed reviews by class,
the number of reviews needing intervention, and the earliest scheduled retry.
It does not describe issue triage, which runs outside the review scheduler.

Processing is degraded after three consecutive failures, a failure rate of at
least 50% over at least five recent attempts, a queued job waiting ten minutes,
or while the provider circuit is open (`provider_circuit_open`).
The recent window is fifteen minutes, bounded to the last 1,000 completed/failed
attempts; skipped and cancelled jobs are excluded. Success resets the consecutive
counter; sustained successes or expiry clear the rolling-rate alert. An idle
installation without recent attempts or queued work is healthy. Health history
is in memory and resets on restart; durable retry scheduling is independent.
The JSON endpoint always returns HTTP 200 with an explicit `degraded` flag.
Monitor that flag or the `fiach_review_processing_*`, `fiach_provider_circuit_*`,
`fiach_failed_reviews{class}`, and `fiach_reviews_needing_intervention` metrics in
`/metrics`, rather than using it as a liveness probe. Failure details use fixed categories, never raw
provider responses or source/model content.
