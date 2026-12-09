# Issue triage and draft fixes

Fiach can watch GitHub issues, apply project-defined labels, mark duplicate issues
or existing PR coverage, and investigate bugs eligible for automatic fixes.
It never closes issues, merges PRs, or adds closing references to generated PRs.

Copy [example.issues.toml](example.issues.toml), set your repositories and areas,
then run:

```sh
fiach --config issues.toml issues             # one pass
fiach --config issues.toml issues --issue 123 # one issue, one configured repository
fiach --config issues.toml issues --watch     # continuous polling
```

`TYPESAFE_API_KEY` and authenticated `gh` are required. The default `publish = false`
prints JSON decisions and saves state without GitHub writes or coding-agent runs.
Set `publish = true` to apply labels and, when there are actionable details, a
single bot-owned triage comment. Generic maintainer-review and ready statuses are
label-only for autonomous processing; trusted requests also receive execution
blocker feedback. Comments carry confirmed matching/related links, missing-information
requests, concrete worker guidance, or a draft PR link.
Set up `[issues.worker]` to enable coding; without it, eligible issues receive the
ready label but no coding job starts. Trusted requests receive an explanation of
the missing worker. `auto_fix = false` enables classification
and marking without coding jobs. Adding `[issues]` to the regular daemon config
runs one sequential issue worker alongside the existing PR-review scheduler.
Issue jobs currently do not appear in the review web dashboard.

Trusted requests blocked by disabled automation or a missing worker receive the
`execution-blocked` label in addition to their task readiness label. The bot's
single triage comment lists all configuration blockers and asks a host operator
to update and reload the configuration. The next poll reconsiders changed
configuration; unchanged polls preserve the status without repeating comments.
A new trusted request also triggers reconsideration but cannot bypass these
requirements. Once configuration permits execution, the blocked label is removed
and the comment is updated to the worker outcome (or removed when no longer
needed). Configure the label name with `issues.repos.labels.execution_blocked`.

To require a trusted mention before processing an issue, configure:

```toml
[issues]
trigger_mention = "fiach-bot"
allowed_mention_users = ["your-github-login"]
```

These settings also work under `services.fiach.issues` in NixOS and are independent
of the PR-review mention settings. The allowlist must be nonempty when mention
triggering is enabled. GitHub usernames and mentions match case-insensitively.
Only issue **comments** count; issue titles/bodies and author associations do not
grant permission. The host checks GitHub author metadata, not text claiming to
be from a maintainer. Even `--issue` requires a trusted comment in this mode.
Existing trusted comments count when enabling the setting.

Each new trusted mention comment permits one coding attempt. Editing a comment
or adding an untrusted comment does not authorize another attempt. A new trusted
mention dispatches the issue to the coding agent regardless of its readiness
label, triage route, area uncertainty, or unresolved coverage. Triage is supplied
as investigation context; if classification fails, the worker receives an
investigation task instead. The agent can report findings or ask for missing
information. Global `auto_fix`, `publish`, and a configured worker are still
required. Trusted requests do not bypass patch area permissions, verification,
publication eligibility, or existing-PR checks. Removing the mention or revoking its author
blocks further processing and pending publication. Without these settings, the
existing automatic polling behavior is preserved.

An allowlisted user can also request an attempt by applying the
`ready-for-agent` label (`issues.repos.labels.ready`). The host reads the
issue's label events and checks the event actor, so only a new `labeled` event
by an allowlisted user counts; labels applied by Fiach itself or by other users
do not. Each label event, like each mention, permits one coding attempt. To ask
again, remove and re-apply the label. Label requests require the mention
allowlist above.

A new trusted request (mention or label) also replaces a Fiach PR that has been
closed or merged: the closed PR is kept in the issue's history and the new fix
is published on a fresh branch (`fiach/issue-N-r2`, `-r3`, ...). An open Fiach
PR is never replaced; request revisions with a PR fix command on it instead.

The initial pass considers all open issues; subsequent passes reevaluate changed
issue bodies/discussions, changed configuration, and changes to the issue/PR
inventory. `max_items` limits changed issues processed per pass, not evidence:
all inventory pages are collected, closed PRs are discarded, and historical
issues remain available for duplicate checks. Cached issues do not consume the
work limit; polling rotates after a batch so failures cannot monopolize it.
An open PR's update timestamp invalidates earlier decisions even when
it has no linked issue. Bot-authored status comments are excluded from issue
content so the workflow does not trigger itself. One process owns `state_path`;
use the same path across restarts and never run multiple publishers with separate
state files for the same repositories.

Validated Jev responses are saved individually in that database. Comparisons
reuse unchanged evidence across passes and restarts; adding one candidate does
not repeat every older model request. Cache keys include the repository, Jev
endpoint/model, prompts, task kind, comparison stage, and complete evidence.
Triage policy version 11 invalidates whole-issue decisions so unchanged issues
are reconsidered after deployment. Model answers use independent schema versions:
a routing-only change does not discard unchanged comparisons. Changed human
comments (including edits and deletions) invalidate affected comparisons; the
bot's marked status comments do not. Discussions are collected in repository-wide pages, including comments
on closed issues. An incomplete discussion scan stops the pass.

If classification fails or exhausts its budget, completed requests remain
cached. Retrying resumes the missing work with a fresh per-issue budget. A
persistent cooldown starts at 60 seconds and doubles to a maximum of one hour;
changed evidence or configuration can bypass it. The normal polling interval
still applies. A trusted request can instead start an investigation after a
classification failure. An incomplete GitHub inventory scan still stops the pass. Keep the state
database across restarts to retain both progress and retry history.

## Classification and policy

Labels have three independent dimensions: kind, project areas (multiple labels
allowed), and next action. Each area has a description, optional path scopes, and
an `auto_fix` permission. Paths use repository-relative Git glob syntax (`*`
within a directory, `**` across directories). They guide Jev during triage and
are enforced by the host against the actual patch before verification. Every
changed file must match an allowed area, and any matching disabled area wins.
Deletes and both sides of renames are checked. Description-only areas are valid
for triage, but automatic fixes require explicit paths for every area.
Every applicable area must permit automation, at least one area
must match, and no area's applicability may be uncertain before autonomous coding starts.
Trusted requests can start an investigation without those triage conditions;
patch acceptance still requires explicit, permitted area paths.
Readiness is independent of permissions: disabled global or area automation does
not imply an unresolved maintainer choice. `ready-for-agent` means sufficient
context and established direction; it authorizes execution only when an
allowlisted user applies it (see trusted requests above). The stored
`auto_fix_eligible` judgment additionally requires confirmed area applicability,
area permissions, resolved coverage, and a supported worker policy. Launch and
publication also require global `auto_fix`, `publish`, and a configured worker.
A detailed feature request does not by itself establish project intent.

Routine Rust updates with an explicit target and affected tooling are actionable.
Routine test maintenance, including concrete mutation-survivor investigation, is
also actionable: selecting useful tests and assessing equivalent mutations are
engineering work. A survivor is evidence to investigate, not proof of a production
bug. Test maintenance currently uses `fix_kind = "investigation"` and cannot run
automatically. A trusted request can start its investigation, but an investigation
report cannot authorize a candidate patch or publication. The maintenance worker and its
verification rules support only Rust toolchain updates; broader maintenance needs
its own validation policy before patches can be accepted.

Duplicate comparisons use both open/closed issues and open PRs. Fiach compares
each entry in the complete inventory, including its full discussion. Duplicate
questions compare the requested work; PR coverage requires a diff and must address
the entire task. Bug comparisons consider failure conditions and root cause,
Rust updates consider target versions and tooling, and mutation reports consider
specific survivors and requested tests. A PR addressing one survivor is partial
overlap, not coverage of an entire report. Definite partial overlap is reported as related
work. Uncertain coverage blocks automatic execution but does not change a clear
task's `ready-for-agent` classification.
A confirmed duplicate is marked and linked, never closed. An open covering PR
gets `already-being-addressed`. Related-work judgments require both selected
probability and confidence of at least 0.95; shared topics alone are insufficient.
Low-confidence comparisons and oversized PR diffs are recorded internally as
unresolved coverage and never published as related links. Other comparisons
continue; unresolved coverage is retained in the decision's `unresolved` list.
Uncertain or unassigned areas are recorded as `area_uncertain`. Neither changes
task readiness, and both block automatic execution. A confirmed duplicate or
covering PR still overrides readiness. Pagination, command, or Jev
failures stop that attempt instead of interpreting incomplete evidence as permission
to fix. Progress logs identify comparison milestones and candidate PR evidence
fetches.

Screening uses the complete inventory snapshot rather than rereading each
candidate through the issue and comment endpoints. The inventory is still
collected in full on every pass. PR diffs are reused only after checking that the
PR is still open and both its head and base revisions match. Every new inventory,
including checks before fix publication, clears the bounded diff cache;
target-issue reads and publication checks stay fresh.

### Coverage investigation and diagnostics

Every candidate is screened, with explicit references and shared path mentions
prioritized. These hints affect ordering only and never exclude evidence. An uncertain
issue comparison gets one distinct, task-specific investigation of the supplied
evidence. Relevant or uncertain PRs get complete diff evidence, including changed
paths, for their investigation. No partial diff or path summary can authorize a
covering-PR result. Completed uncertain model answers are cached, so unchanged
inputs do not cause repeated paid requests.

`[issues.coverage]` configures resource limits:

```toml
[issues.coverage]
batch_size = 1
max_investigations = 16
max_investigation_cost_usd = 0.05
```

Investigation has both a candidate limit and an additional cost limit, still
subject to the overall `max_jev_cost_usd`. A limit or exhausted investigation
budget records an unresolved comparison and blocks execution without changing a
clear task's readiness. Cached issue investigations consume no new investigation
allowance. PR investigations still require fresh revision checks and count toward
the candidate limit. Increasing limits allows previously blocked work to proceed.
Incomplete screening due to an overall budget or provider failure stops marking;
successful earlier answers survive retries.

Batch sizes from 1 to 8 are supported. Multiple candidate questions share the
target issue while requiring a separate validated answer for each candidate ID.
Batches are bounded at 64 KiB of encoded request data; larger individual
candidates are sent alone, subject to the existing request limit. Provider context
rejections split batches down to single candidates without truncating evidence.
Each answer is cached independently, so changing one candidate or the grouping
size does not invalidate its neighbors. Batch size remains 1 by default until
real comparisons have been evaluated for accuracy. For evaluation, use separate
state files with `publish = false`, identical evidence, and batch sizes 1 and 8;
compare outcomes and scores before enabling batching in production. Sharing a
state file would reuse the first run's answers rather than evaluate both modes.
The test suite checks grouping, completeness, and cache behavior with controlled
model responses; it does not establish live model accuracy.

Inspect structured comparisons without GitHub or provider access:

```sh
fiach issue-coverage --state /path/to/issues.redb --repo cashubtc/cdk --issue 2587
# Add --candidate 2605 to inspect one pair.
```

Use an offline database: stop its writer or inspect a consistent snapshot. The
command opens redb read-only and never creates a missing database. Existing
pre-diagnostics databases show an empty comparison list until reclassification.
Records contain the task kind, stage, evidence fingerprints, selected answer,
full probability distribution, confidence, threshold, policy outcome, cache status
and blocking reason.
Reasons distinguish low confidence, explicit model uncertainty, request/context
limits, unavailable diffs, investigation limits, exhausted budgets, and provider
errors. The latest record per candidate and stage is retained, including partial
failed passes; compare evidence fingerprints when inspecting old stages or
removed candidates. The decision's `unresolved` list identifies its blockers.
Per-issue completion logs include request/cache counts, investigation count,
reason counts by stage observation, unresolved count, and cost.

The issue workflow honors GitHub's rate-limit reset and Retry-After headers. It
stops the pass when quota is exhausted and, in watch mode, waits until requests
are permitted again. Secondary limits without a deadline use increasing backoff.
The wait can be cancelled. One-shot runs report the failure instead of sleeping.
This cooldown applies to issue API calls; the separate PR review poller continues
independently. Inventory is still fetched in full each pass, so this reduces
repeated candidate requests rather than implementing incremental synchronization.

Jev sometimes returns probabilities rounded to hundredths whose total is 0.99
or 1.01. Fiach accepts only drift consistent with half a hundredth per option
when all entries use that precision. For these answers, it subtracts 0.005 from
the selected probability and confidence before applying decision thresholds;
it never scales probabilities upward to force a total of one. Borderline answers
remain uncertain. Missing options, invalid values, and larger or unexplained
discrepancies still stop the attempt with a question-specific diagnostic.

Only the configured managed labels are reconciled. Unrelated human labels remain.
Missing configured labels are created. `needs-decision` is reserved for a concrete
unresolved maintainer choice or conflicting requirements. `needs-info` requests
essential missing information. `needs-review` represents uncertainty about the task
itself (kind, sufficient context, or intended direction), context limits, and
execution/verification failures. Area or coverage uncertainty alone leaves a clear
task ready and sets `auto_fix_eligible = false`.
Its name is configurable with `labels.needs_review`. Operational blocks do not
establish a product decision. `bug` plus `ready-for-agent` indicates actionable
investigation, not an estimate of fix complexity or permission to execute. The bot
edits only a comment bearing its marker **and** authored by the authenticated account. When a re-evaluated issue needs labels only, it
removes its own marked triage comments while preserving human and unrelated bot
comments. Use a dedicated bot account.

## Automatic fixes

The host clones the default branch before starting an isolated oi-kit coding
session. The agent must either explain what information/decision is missing, or
return a patch, separate regression-test paths, and a reproduction command.
For toolchain updates (`fix_kind = "maintenance"`), the host permits only scoped
Rust toolchain, Nix and Cargo lock changes. Existing relevant tests/builds must
pass under the requested toolchain and an independent verifier must approve the
patch; no failing baseline or fabricated regression is required. This policy
must not be used for test maintenance.

For bugs, the host applies the patch to a pristine checkout and rejects protected
paths (hidden top-level paths, Git metadata, agent instructions, and Cargo.lock).

Two fresh containers run the identical regression command: first on the original
code with only regression tests applied (must fail), then on the complete patch
(must pass). A separate oi-kit session inspects the patch and check evidence and
must approve it. A regression requiring tests and production changes in the same
file needs a maintainer for this first version. Additional build/test tools must
be present in the rootfs; unavailable dependencies stop verification.

Before publishing, Fiach checks issue content again, repeats duplicate/PR checks,
and confirms the default branch has not moved. It creates a deterministic
`fiach/issue-N` branch without overwriting existing branches, then opens a draft
PR. Publication is journaled before pushing. After interruption, it reconciles
existing PRs and validates the saved branch, issue, base, and routing before
finishing publication. Recovery may reconcile an existing PR while automation is
disabled, but cannot create a PR unless `auto_fix = true` and a worker is configured.
Paused publication is retained and can resume after re-enabling automation. The
area policy must match the policy under which the patch was checked; old journals
without that evidence or changed policies require maintainer intervention.
A missing or changed pending branch stops for inspection.
Closed prior bot PRs receive `needs-review` and do not trigger another PR.

Failed/interrupted coding attempts are not repeated for unchanged issue content.
A fresh trusted `@fiach-bot fix` command permits a deliberate retry after inspecting
the failure artifacts; the consumed command and older commands cannot be replayed.
Without a mention trigger, changed issue content permits another investigation. Keep the state
file: deleting it loses the attempt history and is not a normal retry mechanism.

The host GitHub credential is never forwarded to issue containers. Coding and
verification containers receive provider keys; regression containers receive no
provider keys. The default `veth` mode uses Fiach's shared subnet allocator and
requires the same host NAT/firewall setup as review sandboxes. `host` networking
is an explicit compatibility option and exposes host-local network services.
No repository code or reproduction command executes on the host.

Jev has a per-pass cost limit; publication rechecks use another pass. Coding has
turn and wall-time limits, not a dollar limit in this version. Set provider-side
spending limits as appropriate. Worker logs, structured reports and transcripts
are retained in `scratch_dir/fiach-artifacts-*`. Each directory includes
`context.json` identifying the issue, phase, base, and validation policy. Failed
workers also retain their checkout (including untracked files) in `workspace/`
and a host failure summary in `failure.txt`; temporary clones and the remaining
rootfs are removed. Retained work is diagnostic evidence, never automatically
reused or published.

Coders submit `submit_candidate` or `submit_blocked`; verifiers submit
`submit_verdict`. Tools validate fields and phase rules immediately, and save an
accepted `report.json` before acknowledging it. Assistant prose is not parsed as
a report. Transcripts are flushed after each message. Transient provider failures
share three transport retries. A session ending without a submission gets at most
two reporting-only continuations, each capped at three turns with the developer
tools removed. Turn exhaustion is logged separately from transport errors.
Host patch policy, regression checks, and independent verification still gate
publication. Successful candidate patches and verification reports are also
stored beside the database under `issues.artifacts/OWNER_REPO/NUMBER/`. These
artifacts can contain repository/issue data; apply your own retention policy.

Older workers parsed only the last assistant text event and could reject valid
JSON split across streamed messages with `Worker finished without a valid
structured JSON result`. The reporting-tool worker no longer uses that parser.
If that exact error persists, check the revision used to build the running worker
binary and deploy a build containing the reporting-tool change (`8e9e2b32`). A
source checkout or a successful HTTP response does not establish which worker
code ran or whether its response stream completed. A valid submitted report is
still only a model claim until the host validation and verifier succeed.

## PR feedback and iteration

Enable the bounded PR workflow alongside trusted issue mentions:

```toml
[issues]
trigger_mention = "fiach-bot"
allowed_mention_users = ["your-github-login"]
# Existing publish, auto_fix, repositories, and worker settings still apply.

[issues.iterations]
max_attempts = 3
```

Run the regular daemon with this configuration for the full cycle:

1. An allowlisted user mentions the bot on an issue.
2. The issue worker prepares and verifies a fix, then opens a draft PR.
3. On the next issue polling pass, the host queues that exact commit for the
   configured PR-review personas.
4. An allowlisted user comments `@fiach-bot fix` on the PR to request a revision.
   Optional instructions can follow the command. The comment must start with the
   mention and the exact word `fix`; quoted commands and incidental mentions do
   not count. PR review bodies and inline comments supply feedback, but commands
   must be top-level PR conversation comments.
5. The worker investigates the conversation plus reviews and inline findings for
   the current head, verifies an incremental patch, and pushes a new commit to the
   same branch. The host queues another review on the next polling pass.

Each fresh trusted command authorizes at most one attempt. Failed or interrupted
attempts count toward `max_attempts`, and both the attempt count and consumed
comment IDs survive restarts. The bot cannot trigger itself, even if its own
account is allowlisted. A `@bot fix` command does not simultaneously trigger a
mention-based review of the old head. Ordinary review mentions still work.

Generated review requests bypass discovery's draft, mention, author-association,
and automatic backport filters because the host already authorized and verified
the generated change. Explicit `skip_prs` entries, normal review retry limits,
personas, verification, and disclosure settings still apply. Configure PR-comment
disclosure if you want findings posted on the PR. Requests remain in issue state
until review state records completion for the exact commit; a full queue or
daemon restart does not lose them. Standalone `fiach issues` can perform fixes,
but leaves reviews pending until the regular daemon runs with the same issue
state file.

Only PRs whose creation was journaled with validation evidence by this version
can be revised. Older PRs are not adopted merely because their branch starts with
`fiach/issue-`. The host checks repository, author, branch, base branch, and head.
Closed, merged, forked, retargeted, or externally changed PRs are not updated.
A concurrent branch change causes the push lease to fail; Fiach never replaces
someone else's commits. An interrupted push is reconciled against its recorded
commit. If it did not land, another trusted command is needed to retry; an
unexpected remote commit requires maintainer intervention.

Existing area and protected-path rules still apply. Bug revisions require a
new or changed regression test that fails on the previous PR head and passes
with the patch. Rust-toolchain revisions retain the maintenance policy.
Previously verified commands are also rerun on the revised tree, and an
independent verifier must approve. Changed issue content, feedback, authorization,
or PR head/base during the attempt blocks publication. General feature work and
unsupported maintenance remain outside the automatic execution policy.

The bot posts a status comment for each handled command. Successful patch and
report artifacts live under
`issues.artifacts/OWNER_REPO/ISSUE/iteration-COMMENT_ID/`; worker logs remain in
the configured scratch directory. Nothing is merged or closed automatically.

## NixOS

```nix
services.fiach = {
  enable = true;
  repos = [ "owner/repo" ];
  sandbox.enable = true;
  sandbox.networkMode = "veth";
  sandbox.extraPackages = [ pkgs.cargo pkgs.rustc pkgs.pkg-config ];
  issues = {
    publish = true;
    auto_fix = true;
    trigger_mention = "fiach-bot";
    allowed_mention_users = [ "your-github-login" ];
    iterations.max_attempts = 3;
    scratch_dir = "/data/rust/tmp/fiach-issues";
    repos = [{
      repo = "owner/repo";
      areas = [{
        label = "area:core";
        description = "Core domain logic";
        paths = [ "src/core/**" ];
        auto_fix = true;
      }];
    }];
  };
};
```

The module supplies the rootfs and provider/model defaults; override them under
`issues.worker`. Include the repository's pinned toolchain and required system
libraries in `sandbox.extraPackages`. Existing provider/GitHub environment-file
configuration applies. Issue workers share the service's resource limits.
