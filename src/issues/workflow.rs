use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use nostr::hashes::{Hash, sha256};
use oi_kit_providers::decision::DecisionResponse;
use redb::{
    Database, ReadOnlyDatabase, ReadableDatabase, ReadableTable, TableDefinition, TableHandle,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{
    Decision, Item, Request, Route,
    config::{IssueConfig, Project},
    coverage::ComparisonRecord,
    github::{self, Github, git},
    iterations,
    triage::{Triage, route_label},
    worker,
};

const ITERATIONS: TableDefinition<&str, &str> = TableDefinition::new("issue_pr_iterations_v1");
const RECORDS: TableDefinition<&str, &str> = TableDefinition::new("issue_workflow_v1");
const COMPARISONS: TableDefinition<&str, &str> = TableDefinition::new("issue_coverage_v1");
const ANSWERS: TableDefinition<&str, &str> = TableDefinition::new("issue_jev_answers_v1");

#[derive(Default, Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    retry: Option<Retry>,
    fingerprint: String,
    decision: Option<Decision>,
    attempted: Option<String>,
    #[serde(default)]
    last_attempted_mention: Option<u64>,
    #[serde(default)]
    last_attempted_label: Option<u64>,
    /// Closed Fiach PRs replaced by later trusted retries, oldest first.
    #[serde(default)]
    previous_prs: Vec<String>,
    #[serde(default)]
    last_acknowledged_mention: Option<u64>,
    pr: Option<String>,
    pending: Option<Publication>,
}
impl Record {
    /// Whether the request carries a mention or label that no attempt has used yet.
    fn fresh_request(&self, request: Request) -> bool {
        let newer = |id: Option<u64>, last: Option<u64>| {
            id.is_some_and(|id| last.is_none_or(|last| id > last))
        };
        newer(request.mention, self.last_attempted_mention)
            || newer(request.label, self.last_attempted_label)
    }
    fn blocks_attempt(&self, attempt_key: &str, request: Request) -> bool {
        self.attempted.as_deref() == Some(attempt_key)
            || (request.is_some() && !self.fresh_request(request))
    }
    fn consume(&mut self, attempt_key: String, request: Request) {
        self.attempted = Some(attempt_key);
        self.last_attempted_mention = request.mention.or(self.last_attempted_mention);
        self.last_attempted_label = request.label.or(self.last_attempted_label);
    }
}
#[derive(Serialize, Deserialize)]
struct Retry {
    fingerprint: String,
    failures: u32,
    not_before: u64,
    #[serde(default)]
    permanent: bool,
}
impl Retry {
    fn blocks(&self, fingerprint: &str, now: u64) -> bool {
        self.fingerprint == fingerprint && (self.permanent || now < self.not_before)
    }
}

#[derive(Serialize, Deserialize)]
struct Publication {
    branch: String,
    commit: String,
    base_branch: String,
    base_sha: String,
    issue_key: String,
    summary: String,
    // Old journals lack host-enforced path policy and cannot authorize publication.
    #[serde(default)]
    area_policy: Option<String>,
    #[serde(default)]
    fix_kind: super::FixKind,
    #[serde(default)]
    validation_command: Option<Vec<String>>,
}
pub(super) struct Store(Database);
impl Store {
    fn open(path: &Path) -> Result<Self> {
        let db = Database::create(path)?;
        let tx = db.begin_write()?;
        {
            tx.open_table(RECORDS)?;
            tx.open_table(ITERATIONS)?;
            tx.open_table(ANSWERS)?;
            tx.open_table(COMPARISONS)?;
        }
        tx.commit()?;
        Ok(Self(db))
    }
    pub(super) fn iteration(&self, key: &str) -> Result<Option<iterations::State>> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(ITERATIONS)?;
        table
            .get(key)?
            .map(|v| serde_json::from_str(v.value()).map_err(Into::into))
            .transpose()
    }

    pub(super) fn save_iteration(&self, key: &str, state: &iterations::State) -> Result<()> {
        let value = serde_json::to_string(state)?;
        let tx = self.0.begin_write()?;
        {
            tx.open_table(ITERATIONS)?.insert(key, value.as_str())?;
        }
        tx.commit()?;
        Ok(())
    }

    fn get(&self, key: &str) -> Result<Record> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(RECORDS)?;
        let value = table.get(key)?;
        value
            .map(|v| serde_json::from_str(v.value()).map_err(Into::into))
            .unwrap_or_else(|| Ok(Record::default()))
    }
    fn put(&self, key: &str, record: &Record) -> Result<()> {
        let value = serde_json::to_string(record)?;
        let tx = self.0.begin_write()?;
        {
            tx.open_table(RECORDS)?.insert(key, value.as_str())?;
        }
        tx.commit()?;
        Ok(())
    }
    pub(super) fn save_comparison(&self, record: &ComparisonRecord) -> Result<()> {
        let key = format!(
            "{}#{}/{}/{:?}",
            record.repo, record.issue, record.candidate, record.stage
        );
        let value = serde_json::to_string(record)?;
        let tx = self.0.begin_write()?;
        {
            let mut table = tx.open_table(COMPARISONS)?;
            if table.get(key.as_str())?.is_some_and(|v| v.value() == value) {
                return Ok(());
            }
            table.insert(key.as_str(), value.as_str())?;
        }
        tx.commit()?;
        Ok(())
    }
    pub(super) fn answer(&self, key: &str) -> Result<Option<DecisionResponse>> {
        let tx = self.0.begin_read()?;
        let table = tx.open_table(ANSWERS)?;
        table
            .get(key)?
            .map(|v| serde_json::from_str(v.value()).map_err(Into::into))
            .transpose()
    }
    pub(super) fn save_answer(&self, key: &str, answer: &DecisionResponse) -> Result<()> {
        let value = serde_json::to_string(answer)?;
        let tx = self.0.begin_write()?;
        {
            tx.open_table(ANSWERS)?.insert(key, value.as_str())?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Read an offline state database without creating files or contacting providers.
pub fn inspect_coverage(path: &Path, repo: &str, issue: u64, candidate: Option<u64>) -> Result<()> {
    ensure!(super::config::valid_repo(repo), "Invalid repository");
    let db = ReadOnlyDatabase::open(path)
        .context("Open issue state for read-only inspection; stop its writer or use a consistent offline snapshot")?;
    let tx = db.begin_read()?;
    let records = tx.open_table(RECORDS)?;
    let key = format!("{repo}#{issue}");
    let decision = records
        .get(key.as_str())?
        .map(|v| serde_json::from_str::<Record>(v.value()))
        .transpose()?
        .and_then(|r| r.decision);
    let mut comparisons = Vec::new();
    if tx
        .list_tables()?
        .any(|table| table.name() == "issue_coverage_v1")
    {
        let table = tx.open_table(COMPARISONS)?;
        let prefix = format!("{key}/");
        for row in table.range(prefix.as_str()..)? {
            let (key, value) = row?;
            if !key.value().starts_with(&prefix) {
                break;
            }
            let record: ComparisonRecord = serde_json::from_str(value.value())?;
            if candidate.is_none_or(|id| id == record.candidate) {
                comparisons.push(record);
            }
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "repo": repo, "issue": issue, "decision": decision, "comparisons": comparisons
        }))?
    );
    Ok(())
}

pub async fn run(
    config: IssueConfig,
    watch: bool,
    only: Option<u64>,
    cancel: CancellationToken,
) -> Result<()> {
    run_with_reviews(config, watch, only, cancel, None).await
}

pub async fn run_with_reviews(
    config: IssueConfig,
    watch: bool,
    only: Option<u64>,
    cancel: CancellationToken,
    reviews: Option<crate::daemon::GeneratedReviewQueue>,
) -> Result<()> {
    config.validate()?;
    if only.is_some() {
        ensure!(
            config.repos.len() == 1,
            "--issue requires exactly one configured repository"
        );
    }
    tracing::info!(
        repos = ?config.repos.iter().map(|project| &project.repo).collect::<Vec<_>>(),
        interval_secs = config.interval_secs,
        publish = config.publish,
        auto_fix = config.auto_fix,
        worker_configured = config.worker.is_some(),
        watch,
        issue = ?only,
        "Starting issue workflow"
    );
    tokio::fs::create_dir_all(&config.scratch_dir).await?;
    // redb's exclusive file lock also prevents concurrent issue publishers using this state file.
    let store = Store::open(&config.state_path)?;
    let github = loop {
        let Some(result) = cancel.run_until_cancelled(Github::new()).await else {
            return Ok(());
        };
        match result {
            Ok(github) => break github,
            Err(error) if watch && !github::rate_limit_wait().is_zero() => {
                tracing::warn!(error = %format!("{error:#}"), "Waiting for GitHub quota before starting issue workflow");
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(github::rate_limit_wait()) => {}
                }
            }
            Err(error) => return Err(error),
        }
    };
    let mut cursors: HashMap<String, u64> = HashMap::new();
    loop {
        let started = std::time::Instant::now();
        tracing::info!("Starting issue polling cycle");
        let mut failures = 0;
        for project in &config.repos {
            if !github::rate_limit_wait().is_zero()
                || !crate::jev::cooldown_wait(&config.jev_base_url).is_zero()
            {
                failures = failures.max(1);
                break;
            }
            tracing::info!(repo = %project.repo, "Collecting issue and PR inventory");
            let Some(result) = cancel
                .run_until_cancelled(github.inventory(&project.repo))
                .await
            else {
                return Ok(());
            };
            let inventory = match result {
                Ok(items) => items,
                Err(error) => {
                    tracing::error!(repo = %project.repo, error = %format!("{error:#}"), "Issue inventory failed");
                    failures += 1;
                    continue;
                }
            };
            let cursor = cursors.get(&project.repo).copied().unwrap_or(0);
            let targets = inventory
                .iter()
                .filter(|i| i.open && !i.is_pr && only.is_none_or(|n| n == i.number));
            let targets: Vec<_> = targets
                .clone()
                .filter(|i| i.number > cursor)
                .chain(targets.filter(|i| i.number <= cursor))
                .collect();
            tracing::info!(
                repo = %project.repo,
                inventory_items = inventory.len(),
                eligible_issues = targets.len(),
                max_items = config.max_items,
                "Issue inventory collected"
            );
            let mut processed = 0;
            let mut cached_or_closed = 0;
            for item in targets {
                if !github::rate_limit_wait().is_zero()
                    || !crate::jev::cooldown_wait(&config.jev_base_url).is_zero()
                {
                    failures = failures.max(1);
                    break;
                }
                if cancel.is_cancelled() {
                    return Ok(());
                }
                let worked = match process(
                    &config,
                    project,
                    item.number,
                    &inventory,
                    &Runtime {
                        github: &github,
                        store: &store,
                        cancel: &cancel,
                        reviews: reviews.as_ref(),
                    },
                )
                .await
                {
                    Ok(worked) => worked,
                    Err(error) => {
                        tracing::error!(repo = %project.repo, issue = item.number, error = %format!("{error:#}"), "Issue workflow failed; no fix authorized");
                        failures += 1;
                        true
                    }
                };
                if cancel.is_cancelled() {
                    return Ok(());
                }
                cursors.insert(project.repo.clone(), item.number);
                if worked {
                    processed += 1;
                } else {
                    cached_or_closed += 1;
                }
                if processed >= config.max_items {
                    break;
                }
            }
            tracing::info!(repo = %project.repo, processed, cached_or_closed, "Issue repository pass complete");
        }
        tracing::info!(
            failures,
            elapsed_secs = started.elapsed().as_secs(),
            "Issue polling cycle complete"
        );
        if !watch {
            ensure!(failures == 0, "{failures} issue workflow operations failed");
            return Ok(());
        }
        let jev_cooldown = crate::jev::cooldown_wait(&config.jev_base_url);
        let cooldown = github::rate_limit_wait().max(jev_cooldown);
        let wait = if cooldown.is_zero() {
            Duration::from_secs(config.interval_secs)
        } else {
            cooldown
        };
        tracing::info!(
            interval_secs = wait.as_secs(),
            rate_limited = !github::rate_limit_wait().is_zero(),
            jev_cooldown_secs = jev_cooldown.as_secs(),
            "Waiting for next issue poll"
        );
        tokio::select! { _ = cancel.cancelled() => return Ok(()), _ = tokio::time::sleep(wait) => {} }
    }
}

struct Runtime<'a> {
    github: &'a Github,
    store: &'a Store,
    cancel: &'a CancellationToken,
    reviews: Option<&'a crate::daemon::GeneratedReviewQueue>,
}

async fn process(
    config: &IssueConfig,
    project: &Project,
    number: u64,
    inventory: &[Item],
    runtime: &Runtime<'_>,
) -> Result<bool> {
    let (github, store, cancel) = (runtime.github, runtime.store, runtime.cancel);
    let key = format!("{}#{number}", project.repo);
    let iteration_worked = iterations::process(
        config,
        project,
        number,
        github,
        store,
        cancel,
        runtime.reviews,
    )
    .await?;
    let request = github.issue_request(project, number, config).await?;
    let trigger = request.mention;
    if config.trigger_mention.is_some() && !request.is_some() {
        return Ok(iteration_worked);
    }
    let mut record = store.get(&key)?;
    if config.publish
        && let Some(pending) = &record.pending
    {
        // Publication was journaled before pushing. Never blindly create a second PR.
        if let Some((url, _)) = github.branch_pr(&project.repo, &pending.branch).await? {
            record.pr = Some(url);
        } else if config.auto_fix && config.worker.is_some() {
            ensure!(
                pending.area_policy.as_deref() == Some(digest(&project.areas)?.as_str()),
                "Pending fix was not verified under the current area policy; maintainer intervention required"
            );
            let reference = github::api(
                &format!("repos/{}/git/ref/heads/{}", project.repo, pending.branch),
                "GET",
                None,
            )
            .await?;
            ensure!(
                reference["object"]["sha"] == pending.commit,
                "Pending branch is absent or changed; maintainer intervention required"
            );
            let fresh = github.issue(&project.repo, number).await?;
            ensure!(
                github.issue_request(project, number, config).await? == request,
                "Issue mention authorization changed; withholding publication"
            );
            ensure!(
                fresh.open && content_key(&fresh)? == pending.issue_key,
                "Issue changed since interrupted publication"
            );
            let current_base = github::api(
                &format!("repos/{}/commits/{}", project.repo, pending.base_branch),
                "GET",
                None,
            )
            .await?;
            ensure!(
                current_base["sha"] == pending.base_sha,
                "Default branch changed since interrupted publication"
            );
            let Some(inventory) = cancel
                .run_until_cancelled(github.inventory(&project.repo))
                .await
            else {
                return Ok(iteration_worked);
            };
            let inventory = inventory?;
            let mut recheck = Triage::new(
                config.max_jev_cost_usd,
                &config.jev_base_url,
                store,
                &project.repo,
                &config.coverage,
            )?;
            let Some(decision) = cancel
                .run_until_cancelled(recheck.classify(project, &fresh, &inventory, github))
                .await
            else {
                return Ok(iteration_worked);
            };
            ensure!(
                decision?.ready_for_execution(),
                "Issue no longer eligible for interrupted publication"
            );
            record.pr = Some(
                github
                    .open_pr(
                        &project.repo,
                        &pending.branch,
                        &pending.base_branch,
                        number,
                        &pending.summary,
                    )
                    .await?,
            );
        }
        if let (Some(url), Some(pending)) = (&record.pr, &record.pending) {
            track_publication(store, &key, project, number, url, pending, &github.login)?;
            record.pending = None;
            store.put(&key, &record)?;
        }
    }
    let Some(issue) = cancel
        .run_until_cancelled(github.issue(&project.repo, number))
        .await
    else {
        return Ok(iteration_worked);
    };
    let issue = issue?;
    if !issue.open || issue.is_pr {
        return Ok(iteration_worked);
    }
    // Acknowledgment is independent of triage caching and coding authorization.
    // Retry failed reactions even when work is cached, without granting a new attempt.
    if config.publish
        && let Some(comment) = trigger
        && record
            .last_acknowledged_mention
            .is_none_or(|last| comment > last)
    {
        match github
            .acknowledge_issue_trigger(&project.repo, comment)
            .await
        {
            Ok(()) => {
                record.last_acknowledged_mention = Some(comment);
                store.put(&key, &record)?;
            }
            Err(error) => {
                tracing::warn!(repo = %project.repo, issue = number, comment, error = %error, "Failed to acknowledge accepted issue mention");
            }
        }
    }
    let fingerprint = digest(&(
        fingerprint(project, &issue, inventory, config.publish, config.auto_fix)?,
        trigger,
        &config.trigger_mention,
        &config.allowed_mention_users,
        &config.worker,
        &config.coverage,
        config.max_jev_cost_usd,
        &config.jev_base_url,
        super::triage::CACHE_VERSION,
        crate::jev::MODEL,
        "trusted-request-dispatch-v2",
    ))?;
    // Fold label requests in separately so issues without one keep their cached fingerprint.
    let fingerprint = match request.label {
        Some(id) => digest(&(fingerprint, "ready-label", id))?,
        None => fingerprint,
    };
    if record.fingerprint == fingerprint {
        return Ok(iteration_worked);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    if let Some(retry) = &record.retry
        && retry.blocks(&fingerprint, now)
    {
        tracing::info!(repo = %project.repo, issue = number, retry_at = retry.not_before, permanent = retry.permanent, "Issue retry deferred");
        return Ok(iteration_worked);
    }
    tracing::info!(repo = %project.repo, issue = number, "Triaging issue");
    let mut triage = Triage::new(
        config.max_jev_cost_usd,
        &config.jev_base_url,
        store,
        &project.repo,
        &config.coverage,
    )?;
    // Cancel only read-only evidence work. Publication and worker cleanup keep
    // their existing journal/cleanup paths rather than being dropped mid-write.
    let Some(result) = cancel
        .run_until_cancelled(triage.classify(project, &issue, inventory, github))
        .await
    else {
        return Ok(iteration_worked);
    };
    let mut decision = match result {
        Ok(decision) => decision,
        Err(error) if request.is_some() => {
            tracing::warn!(repo = %project.repo, issue = number, %error, "Triage failed; handing trusted request to investigation worker");
            Decision {
                fix_kind: super::FixKind::Investigation,
                route: Route::NeedsReview,
                auto_fix_eligible: false,
                area_uncertain: true,
                labels: vec![route_label(project, &Route::NeedsReview).to_owned()],
                matches: vec![],
                related: vec![],
                unresolved: vec![],
                guidance: None,
                explanation: "Triage could not complete. Investigate the requested issue and report concrete findings or missing information.".into(),
            }
        }
        Err(error) => {
            let failures = record
                .retry
                .as_ref()
                .filter(|r| r.fingerprint == fingerprint)
                .map_or(1, |r| r.failures.saturating_add(1));
            let delay = (60_u64 * (1_u64 << failures.saturating_sub(1).min(6))).min(3600);
            let failed_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            record.retry = Some(Retry {
                fingerprint,
                failures,
                not_before: failed_at + delay,
                permanent: crate::request_diagnostics::permanent_rejection(&error),
            });
            store.put(&key, &record)?;
            return Err(error);
        }
    };
    record.retry = None;
    // Persist model judgments before any side effect. The fingerprint is committed only after marking succeeds.
    record.decision = Some(decision.clone());
    store.put(&key, &record)?;
    // A new trusted request replaces a closed Fiach PR. An open PR is revised
    // through PR fix commands instead, never replaced.
    if config.publish
        && config.auto_fix
        && config.worker.is_some()
        && record.pending.is_none()
        && record.fresh_request(request)
        && let Some(url) = record.pr.clone()
        && !github.pr_open(&project.repo, &url).await?
    {
        tracing::info!(repo = %project.repo, issue = number, previous_pr = %url, "Trusted request replaces closed Fiach PR");
        record.previous_prs.push(url);
        record.pr = None;
        store.put(&key, &record)?;
    }
    if config.publish
        && config.auto_fix
        && (request.is_some() || decision.ready_for_execution())
        && record.pr.is_none()
        && record.pending.is_none()
    {
        let attempt_key = match request {
            Request {
                mention: Some(id),
                label: None,
            } => digest(&("mention", id))?,
            Request { label: Some(_), .. } => digest(&("request", request))?,
            Request { mention: None, .. } => {
                digest(&(content_key(&issue)?, super::triage::CACHE_VERSION))?
            }
        };
        if record.blocks_attempt(&attempt_key, request) {
            let explanation = format!(
                "A fix was already attempted for this issue content. A maintainer must inspect the previous run before another attempt.{}",
                retry_hint(config, project)
            );
            reroute(project, &mut decision, Route::NeedsReview, &explanation);
            decision.guidance = Some(explanation);
        } else if let Some(worker_config) = &config.worker {
            ensure!(
                github.issue_request(project, number, config).await? == request,
                "Issue mention authorization changed; withholding execution"
            );
            record.consume(attempt_key, request);
            store.put(&key, &record)?;
            let fix_kind = decision.fix_kind;
            match worker::fix(
                worker_config,
                &issue,
                project,
                &decision,
                request.is_some(),
                &config.scratch_dir,
                cancel,
            )
            .await
            {
                Ok(fix) if fix.report.status != "candidate" => {
                    let route = if fix.report.status == "needs_info" {
                        Route::NeedsInfo
                    } else if fix.report.status == "needs_decision" {
                        Route::NeedsDecision
                    } else {
                        Route::NeedsReview
                    };
                    reroute(project, &mut decision, route, &fix.report.summary);
                    decision.guidance = Some(fix.report.summary.clone());
                }
                Ok(fix) => {
                    let fresh = github.issue(&project.repo, number).await?;
                    ensure!(
                        github.issue_request(project, number, config).await? == request,
                        "Issue mention authorization changed; withholding publication"
                    );
                    ensure!(
                        fresh.open && content_key(&fresh)? == content_key(&issue)?,
                        "Issue changed during fix; withholding publication"
                    );
                    let Some(inventory) = cancel
                        .run_until_cancelled(github.inventory(&project.repo))
                        .await
                    else {
                        return Ok(iteration_worked);
                    };
                    let inventory = inventory?;
                    let mut recheck = Triage::new(
                        config.max_jev_cost_usd,
                        &config.jev_base_url,
                        store,
                        &project.repo,
                        &config.coverage,
                    )?;
                    let Some(result) = cancel
                        .run_until_cancelled(recheck.classify(project, &fresh, &inventory, github))
                        .await
                    else {
                        return Ok(iteration_worked);
                    };
                    decision = result?;
                    if decision.ready_for_execution() {
                        ensure!(
                            decision.fix_kind == fix_kind,
                            "Validation policy changed during fix; withholding publication"
                        );
                        decision
                            .labels
                            .retain(|label| !project.areas.iter().any(|a| &a.label == label));
                        decision.labels.extend(fix.area_labels.clone());
                        let base = git(
                            fix.checkout.path(),
                            &["ls-remote", "origin", &format!("refs/heads/{}", fix.branch)],
                        )
                        .await?;
                        ensure!(
                            base.split_whitespace().next() == Some(&fix.base),
                            "Default branch changed; withholding stale fix"
                        );
                        let branch = super::issue_branch(number, record.previous_prs.len());
                        if let Some((url, _)) = github.branch_pr(&project.repo, &branch).await? {
                            record.pr = Some(url);
                        } else {
                            git(fix.checkout.path(), &["add", "--all"]).await?;
                            git(
                                fix.checkout.path(),
                                &[
                                    "-c",
                                    "user.name=Fiach",
                                    "-c",
                                    "user.email=fiach@localhost",
                                    "-c",
                                    "commit.gpgsign=false",
                                    "commit",
                                    "-m",
                                    &format!("Address issue #{number}"),
                                ],
                            )
                            .await?;
                            let commit = git(fix.checkout.path(), &["rev-parse", "HEAD"])
                                .await?
                                .trim()
                                .to_owned();
                            let summary = match fix_kind {
                                super::FixKind::Bug => "The isolated coding agent prepared this patch. The host ran the same regression command against the original code with the new test (failed) and the complete patch (passed). An independent verifier approved the fix. Full evidence is retained in the local issue artifacts.",
                                _ => "The isolated coding agent prepared this maintenance patch. The host ran the validation command successfully on the patched tree. An independent verifier approved the changes. No failing baseline is required for this validation policy. Full evidence is retained in the local issue artifacts.",
                            }.to_owned();
                            record.pending = Some(Publication {
                                branch: branch.clone(),
                                commit: commit.clone(),
                                base_branch: fix.branch.clone(),
                                base_sha: fix.base.clone(),
                                issue_key: content_key(&issue)?,
                                summary: summary.clone(),
                                area_policy: Some(digest(&project.areas)?),
                                fix_kind,
                                validation_command: Some(fix.report.reproduction.clone()),
                            });
                            store.put(&key, &record)?;
                            // Empty expected value makes publication create-only; never overwrite anyone's branch.
                            git(
                                fix.checkout.path(),
                                &[
                                    "push",
                                    &format!("--force-with-lease=refs/heads/{branch}:"),
                                    "origin",
                                    &format!("{commit}:refs/heads/{branch}"),
                                ],
                            )
                            .await?;
                            record.pr = Some(
                                github
                                    .open_pr(&project.repo, &branch, &fix.branch, number, &summary)
                                    .await?,
                            );
                            if let (Some(url), Some(pending)) = (&record.pr, &record.pending) {
                                track_publication(
                                    store,
                                    &key,
                                    project,
                                    number,
                                    url,
                                    pending,
                                    &github.login,
                                )?;
                            }
                            record.pending = None;
                            store.put(&key, &record)?;
                        }
                        reroute(
                            project,
                            &mut decision,
                            Route::Addressed,
                            "A verified draft fix is ready for maintainer review.",
                        );
                    }
                    // Keep reviewable host artifacts independently of temporary workspaces.
                    let artifacts = config
                        .state_path
                        .with_extension("artifacts")
                        .join(project.repo.replace('/', "_"))
                        .join(number.to_string());
                    tokio::fs::create_dir_all(&artifacts).await?;
                    tokio::fs::write(artifacts.join("patch.diff"), &fix.patch).await?;
                    tokio::fs::write(
                        artifacts.join("report.json"),
                        serde_json::to_vec_pretty(&fix.report)?,
                    )
                    .await?;
                }
                Err(error) => {
                    tracing::warn!(repo = %project.repo, issue = number, %error, "Automatic fix stopped");
                    reroute(
                        project,
                        &mut decision,
                        Route::NeedsReview,
                        "The automatic investigation or independent verification did not complete successfully. A maintainer must inspect the worker results.",
                    );
                }
            }
        }
    }
    if request.is_some() && record.pr.is_none() && record.pending.is_none() {
        let mut blockers = Vec::new();
        if !config.auto_fix {
            blockers.push("automatic fixes are disabled (enable issues.auto_fix)");
        }
        if config.worker.is_none() {
            blockers.push("no coding worker is configured (configure issues.worker)");
        }
        if !blockers.is_empty() {
            decision
                .labels
                .push(project.labels.execution_blocked.clone());
            decision.guidance = Some(format!(
                "Execution blocked: {}. A host operator must update and reload the configuration. Fiach will reconsider this request on the next poll after that change; unchanged polls do not retry or repeat this comment. A new trusted request also triggers reconsideration, but does not bypass these requirements. The {} label authorizes execution only when an allowlisted user applies it.",
                blockers.join("; "),
                project.labels.ready
            ));
        } else if decision.guidance.is_none() && !decision.ready_for_execution() {
            decision.guidance = Some(decision.explanation.clone());
        }
    }
    if record.pending.is_some() && (!config.auto_fix || config.worker.is_none()) {
        reroute(
            project,
            &mut decision,
            Route::NeedsReview,
            "Pending fix publication is paused because automatic fixes or the worker are disabled.",
        );
    }
    if let Some(url) = &record.pr {
        let open = github.pr_open(&project.repo, url).await?;
        let explanation = if open && config.iterations.is_some() {
            "A Fiach draft PR already exists for this issue. An allowlisted user can request a verified revision with an @bot fix comment on that PR, using the configured bot username.".to_owned()
        } else if open {
            "A Fiach draft PR already exists for this issue. Further changes require maintainer review.".to_owned()
        } else {
            format!(
                "The previous Fiach PR is no longer open. A maintainer must decide how to proceed.{}",
                retry_hint(config, project)
            )
        };
        reroute(
            project,
            &mut decision,
            if open {
                Route::Addressed
            } else {
                Route::NeedsReview
            },
            &explanation,
        );
        if !open {
            decision.guidance = Some(explanation);
        }
    }
    let mut candidates = decision.matches.clone();
    candidates.extend(&decision.related);
    if let Some(number) = record
        .pr
        .as_deref()
        .and_then(|url| url.rsplit('/').next()?.parse::<u64>().ok())
    {
        candidates.push(number);
    }
    let linked = if candidates.is_empty() {
        HashSet::new()
    } else {
        github
            .linked_work(&project.repo, &issue, &candidates)
            .await?
    };
    let body = render_comment(&decision, record.pr.as_deref(), &linked);
    if config.publish {
        let fresh = github.issue(&project.repo, number).await?;
        ensure!(
            github.issue_request(project, number, config).await? == request,
            "Issue mention authorization changed; withholding marking"
        );
        ensure!(
            fresh.open && content_key(&fresh)? == content_key(&issue)?,
            "Issue changed before marking"
        );
        github
            .mark(project, number, &decision.labels, body.as_deref())
            .await?;
    }
    println!(
        "{}",
        serde_json::to_string(
            &serde_json::json!({"repo":project.repo,"issue":number,"published":config.publish,"decision":decision,"pr":record.pr})
        )?
    );
    record.fingerprint = fingerprint;
    record.decision = Some(decision);
    store.put(&key, &record)?;
    tracing::info!(
        repo = %project.repo,
        issue = number,
        route = ?record.decision.as_ref().map(|decision| &decision.route),
        published = config.publish,
        "Issue triage complete"
    );
    Ok(true)
}

fn track_publication(
    store: &Store,
    key: &str,
    project: &Project,
    issue: u64,
    url: &str,
    pending: &Publication,
    author: &str,
) -> Result<()> {
    // Old journals lack validation commands; never infer ownership from branch names alone.
    let Some(command) = &pending.validation_command else {
        return Ok(());
    };
    let prefix = format!("https://github.com/{}/pull/", project.repo);
    let number = url
        .strip_prefix(&prefix)
        .context("Unexpected generated PR URL")?
        .parse::<u64>()
        .context("Invalid generated PR number")?;
    // A retry PR replaces the iteration state of the closed PR it supersedes.
    if store.iteration(key)?.is_none_or(|state| state.pr != number) {
        let state = iterations::State::new(
            number,
            issue,
            &pending.branch,
            &pending.base_branch,
            &pending.commit,
            author,
            (pending.fix_kind, command.clone()),
        );
        store.save_iteration(key, &state)?;
    }
    Ok(())
}

fn retry_hint(config: &IssueConfig, project: &Project) -> String {
    if config.trigger_mention.is_none() {
        return String::new();
    }
    format!(
        " To request a new attempt, an allowlisted user can re-apply the `{}` label or post a new mention of the bot.",
        project.labels.ready
    )
}

fn reroute(project: &Project, decision: &mut Decision, route: Route, explanation: &str) {
    decision
        .labels
        .retain(|l| l != route_label(project, &decision.route));
    decision
        .labels
        .push(route_label(project, &route).to_owned());
    decision.route = route;
    decision.auto_fix_eligible = false;
    decision.explanation = explanation.to_owned();
    decision.guidance = None;
}
fn render_comment(
    decision: &Decision,
    draft_pr: Option<&str>,
    linked: &HashSet<u64>,
) -> Option<String> {
    let matches: Vec<_> = decision
        .matches
        .iter()
        .copied()
        .filter(|n| !linked.contains(n))
        .collect();
    let related: Vec<_> = decision
        .related
        .iter()
        .copied()
        .filter(|n| !linked.contains(n))
        .collect();
    let mut parts = Vec::new();
    if let Some(guidance) = &decision.guidance {
        if !guidance.trim().is_empty() {
            parts.push(guidance.clone());
        }
    } else if decision.route == Route::NeedsInfo || !matches.is_empty() {
        parts.push(decision.explanation.clone());
    }
    if !matches.is_empty() {
        parts.push(format!("Matching work: {}.", links(&matches)));
    }
    if !related.is_empty() {
        parts.push(format!("Related work: {}.", links(&related)));
    }
    if let Some(url) = draft_pr
        && !url
            .rsplit('/')
            .next()
            .and_then(|n| n.parse::<u64>().ok())
            .is_some_and(|n| linked.contains(&n))
    {
        parts.push(format!("Draft PR: {url}"));
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn links(numbers: &[u64]) -> String {
    numbers
        .iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}
pub(super) fn digest(value: &impl Serialize) -> Result<String> {
    Ok(sha256::Hash::hash(&serde_json::to_vec(value)?).to_string())
}
fn content_key(issue: &Item) -> Result<String> {
    digest(&(
        issue.number,
        &issue.title,
        &issue.body,
        &issue.comments,
        issue.open,
    ))
}
fn fingerprint(
    project: &Project,
    issue: &Item,
    inventory: &[Item],
    publish: bool,
    auto_fix: bool,
) -> Result<String> {
    // Bot labels/comments change issue updated_at. Exclude that timestamp to avoid self-trigger loops.
    // PR update timestamps detect new commits, even on PRs without a linked issue.
    let candidates: Vec<_> = inventory
        .iter()
        .filter(|i| i.number != issue.number && (!i.is_pr || i.open))
        .map(|i| {
            (
                i.number,
                &i.title,
                &i.body,
                i.open,
                i.is_pr,
                &i.comments,
                if i.is_pr { i.updated_at.as_str() } else { "" },
            )
        })
        .collect();
    digest(&(project, content_key(issue)?, candidates, publish, auto_fix))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_attempt_allows_a_fresh_trusted_command_but_not_replay() {
        let record = super::Record {
            attempted: Some("failed-attempt".into()),
            last_attempted_mention: Some(100),
            ..Default::default()
        };
        let mention = |id| Request {
            mention: Some(id),
            label: None,
        };
        let none = Request::default();
        assert!(record.blocks_attempt("failed-attempt", none));
        assert!(record.blocks_attempt("changed-content", mention(100)));
        assert!(record.blocks_attempt("older-command", mention(99)));
        assert!(!record.blocks_attempt("new-command", mention(101)));
        assert!(!record.blocks_attempt("changed-content", none));
    }

    #[test]
    fn reapplied_ready_label_authorizes_exactly_one_retry() {
        let mut record = super::Record {
            attempted: Some("old".into()),
            last_attempted_mention: Some(100),
            pr: Some("https://github.com/o/r/pull/5".into()),
            ..Default::default()
        };
        // An old mention alone cannot replay; a new label event can.
        let stale = Request {
            mention: Some(100),
            label: None,
        };
        assert!(!record.fresh_request(stale));
        let relabeled = Request {
            mention: Some(100),
            label: Some(7),
        };
        assert!(record.fresh_request(relabeled));
        assert!(!record.blocks_attempt("label-key", relabeled));
        record.consume("label-key".into(), relabeled);
        assert_eq!(record.last_attempted_label, Some(7));
        assert_eq!(record.last_attempted_mention, Some(100));
        assert!(!record.fresh_request(relabeled));
        assert!(record.blocks_attempt("other-key", relabeled));
        // Re-applying the label again creates a newer event.
        assert!(record.fresh_request(Request {
            mention: Some(100),
            label: Some(8),
        }));
        // Records written before label requests existed still deserialize.
        let legacy: super::Record =
            serde_json::from_value(serde_json::json!({"fingerprint": "f", "decision": null, "attempted": null, "pr": null, "pending": null}))
                .unwrap();
        assert!(legacy.previous_prs.is_empty() && legacy.last_attempted_label.is_none());
    }

    #[test]
    fn rejected_request_waits_for_changed_evidence_and_legacy_retries_expire() {
        let mut retry: super::Retry = serde_json::from_value(serde_json::json!({
            "fingerprint": "a", "failures": 1, "not_before": 100
        }))
        .unwrap();
        assert!(retry.blocks("a", 99));
        assert!(!retry.blocks("a", 100));
        retry.permanent = true;
        let retry: super::Retry =
            serde_json::from_slice(&serde_json::to_vec(&retry).unwrap()).unwrap();
        assert!(retry.blocks("a", u64::MAX));
        assert!(!retry.blocks("b", 0));
    }

    fn item() -> Item {
        Item {
            number: 1,
            title: "bug".into(),
            body: "repro".into(),
            open: true,
            is_pr: false,
            updated_at: "a".into(),
            comments: vec![],
        }
    }
    fn project() -> Project {
        Project {
            repo: "owner/repo".into(),
            areas: vec![],
            labels: Default::default(),
        }
    }
    #[test]
    fn comments_only_link_confirmed_work() {
        let mut decision = Decision {
            fix_kind: super::super::FixKind::Bug,
            route: Route::NeedsDecision,
            auto_fix_eligible: false,
            area_uncertain: false,
            labels: vec![],
            matches: vec![],
            related: vec![],
            unresolved: vec![1666, 2479],
            guidance: None,
            explanation: "Coverage comparisons remain unresolved.".into(),
        };
        assert_eq!(render_comment(&decision, None, &HashSet::new()), None);
        decision.route = Route::Ready;
        assert_eq!(render_comment(&decision, None, &HashSet::new()), None);
        decision.route = Route::NeedsInfo;
        decision.explanation = "Please provide reproduction steps.".into();
        assert_eq!(
            render_comment(&decision, None, &HashSet::new()).as_deref(),
            Some("Please provide reproduction steps.")
        );
        decision.route = Route::NeedsDecision;
        decision.guidance = Some("Should negative amounts be rejected or clamped to zero?".into());
        assert_eq!(
            render_comment(&decision, None, &HashSet::new()),
            decision.guidance
        );
        reroute(
            &project(),
            &mut decision,
            Route::NeedsDecision,
            "Coverage comparisons remain unresolved.",
        );
        assert!(decision.guidance.is_none());
        decision.related.push(42);
        assert_eq!(
            render_comment(&decision, None, &HashSet::new()).as_deref(),
            Some("Related work: #42.")
        );
        decision.related.clear();
        decision.matches.push(1834);
        decision.related.push(42);
        assert_eq!(
            render_comment(&decision, Some("https://example.com/pr"), &HashSet::new()).unwrap(),
            "Coverage comparisons remain unresolved.\n\nMatching work: #1834.\n\nRelated work: #42.\n\nDraft PR: https://example.com/pr"
        );
        assert_eq!(
            render_comment(&decision, None, &HashSet::from([1834, 42])),
            None
        );
        assert_eq!(
            render_comment(&decision, None, &HashSet::from([1834])).as_deref(),
            Some("Related work: #42.")
        );
        assert_eq!(
            render_comment(
                &decision,
                Some("https://github.com/owner/repo/pull/1834"),
                &HashSet::from([1834, 42])
            ),
            None
        );
        decision.guidance = Some("A specific question still needs an answer.".into());
        assert_eq!(
            render_comment(&decision, None, &HashSet::from([1834, 42])),
            decision.guidance
        );
        let saved = serde_json::to_value(&decision).unwrap();
        assert_eq!(saved["unresolved"], serde_json::json!([1666, 2479]));
        let mut legacy = saved;
        legacy.as_object_mut().unwrap().remove("unresolved");
        assert!(
            serde_json::from_value::<Decision>(legacy)
                .unwrap()
                .unresolved
                .is_empty()
        );
    }

    #[test]
    fn bot_updates_do_not_loop_but_new_unlinked_prs_invalidate_triage() {
        let mut issue = item();
        let old = fingerprint(&project(), &issue, &[], true, true).unwrap();
        issue.updated_at = "b".into();
        assert_eq!(
            old,
            fingerprint(&project(), &issue, &[], true, true).unwrap()
        );
        let mut pr = item();
        pr.number = 2;
        pr.is_pr = true;
        assert_ne!(
            old,
            fingerprint(&project(), &issue, &[pr], true, true).unwrap()
        );
        issue.comments.push("maintainer: intended behavior".into());
        assert_ne!(
            old,
            fingerprint(&project(), &issue, &[], true, true).unwrap()
        );
    }
    #[test]
    fn publication_journal_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.redb");
        let mut record = Record {
            attempted: Some("issue-content".into()),
            ..Default::default()
        };
        record.pending = Some(Publication {
            branch: "fiach/issue-1".into(),
            commit: "abc".into(),
            base_branch: "main".into(),
            base_sha: "base".into(),
            issue_key: "issue-content".into(),
            summary: "fix".into(),
            area_policy: None,
            fix_kind: super::super::FixKind::Bug,
            validation_command: None,
        });
        {
            let store = Store::open(&path).unwrap();
            store.put("owner/repo#1", &record).unwrap();
        }
        let record = Store::open(&path).unwrap().get("owner/repo#1").unwrap();
        assert_eq!(record.pending.unwrap().commit, "abc");
        assert_eq!(record.attempted.as_deref(), Some("issue-content"));
    }
}
