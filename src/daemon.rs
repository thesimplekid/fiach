use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use futures::future::BoxFuture;
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::disclose::DiscloseConfig;
use crate::execution::{ReviewExecutor, ReviewOutcome};
use crate::finalizer::{FinalizationSpec, ReviewFinalizer};
use crate::forge::{DiscoveryRequest, PullRequestSummary};
use crate::process::{CommandExt as _, LONG_COMMAND_TIMEOUT};
use crate::review::{CompletedReview, ReviewExecution, ReviewParams};
use crate::scheduler::{
    ExecutionFailure, ExecutionStatus, ReviewRequest, ReviewTarget, SchedulerHandle, SubmitError,
};

const VETH_SUBNET_BASE_OCTETS: (u8, u8) = (10, 64);
const VETH_SUBNET_MIN_INDEX: u8 = 1;
const VETH_SUBNET_MAX_INDEX: u8 = 254;
const VETH_DNS_PRIMARY: &str = "1.1.1.1";
const VETH_DNS_SECONDARY: &str = "9.9.9.9";

static ACTIVE_VETH_SUBNETS: OnceLock<Mutex<HashSet<u8>>> = OnceLock::new();

#[derive(Clone)]
pub enum DaemonWork {
    /// Only constructed by the host after a journaled issue PR publication.
    Generated { repo: String, job: ReviewJob },
    Manual {
        repo: String,
        pr_number: u64,
        persona: Option<String>,
    },
    Poll {
        repo: String,
        job: ReviewJob,
        honor_mention_trigger: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReviewOrigin {
    Poll,
    Manual,
    Generated,
}

/// The issue workflow retains its pending request until review state confirms completion.
#[derive(Clone)]
pub struct GeneratedReviewQueue {
    scheduler: SchedulerHandle<DaemonWork>,
    db_path: PathBuf,
    personas: Vec<crate::persona::PersonaSource>,
    use_persona_kind: bool,
}

impl GeneratedReviewQueue {
    pub fn new(params: &DaemonParams, scheduler: SchedulerHandle<DaemonWork>) -> Self {
        Self {
            scheduler,
            db_path: params.db_path.clone(),
            personas: params.personas.clone(),
            use_persona_kind: params.personas.len() > 1 || params.buzz_config.is_some(),
        }
    }

    pub(crate) async fn submit(&self, repo: &str, pr: &PullRequestSummary) -> Result<bool> {
        let jobs = review_jobs(
            &self.personas,
            std::slice::from_ref(pr),
            self.use_persona_kind,
        );
        anyhow::ensure!(
            !jobs.is_empty(),
            "No review personas configured for generated PRs"
        );
        let mut complete = true;
        for job in jobs {
            let reviewed =
                crate::state::get_pr_review(&self.db_path, repo, pr.number, &job.review_kind)?;
            if reviewed.is_some_and(|review| {
                review.commit_hash == pr.head_ref_oid
                    && !matches!(
                        review.status,
                        crate::state::ReviewStatus::Queued
                            | crate::state::ReviewStatus::InProgress
                            | crate::state::ReviewStatus::Failed
                    )
            }) {
                continue;
            }
            complete = false;
            let request = ReviewRequest {
                poll_eligible: None,
                is_retry: false,
                target: job.target(repo),
                payload: DaemonWork::Generated {
                    repo: repo.into(),
                    job,
                },
            };
            match self.scheduler.submit(request).await {
                Ok(_) => {}
                // Leave the durable issue request pending for the next polling pass.
                Err(SubmitError::Full) => return Ok(false),
                Err(SubmitError::Closed) => {
                    anyhow::bail!("Review scheduler closed; generated review remains pending")
                }
            }
        }
        Ok(complete)
    }
}

pub struct DaemonParams {
    pub repos: String,
    pub interval: u64,
    pub provider: String,
    pub model: String,
    pub verifier_provider: Option<String>,
    pub verifier_model: Option<String>,
    pub dedupe_existing_comments: bool,
    pub skill: Option<String>,
    pub personas: Vec<crate::persona::PersonaSource>,
    pub review_lanes: Vec<String>,
    pub review_lane_prompts: HashMap<String, String>,
    /// Optional Jev applicability conditions; unavailable or uncertain means run.
    pub review_lane_conditions: HashMap<String, String>,
    pub max_review_lanes: usize,
    pub max_turns: u32,
    pub context_limit: Option<std::num::NonZeroUsize>,
    pub verifier_context_limit: Option<std::num::NonZeroUsize>,
    pub timeout_mins: u64,
    /// Timeout per lane attempt (any replacement gets the same); None preserves the derived default.
    pub lane_timeout_mins: Option<std::num::NonZeroU64>,
    pub db_path: PathBuf,
    /// In-session provider retries: how often one agent session re-prompts
    /// after a transient model error.
    pub max_retries: u32,
    /// Whole-review retries per commit after a failed attempt. Failures while
    /// the provider circuit is open do not count.
    pub max_review_retries: u32,
    pub retry_delay_secs: u64,
    /// Host-wide breaker for provider outages; pauses dispatch while open.
    pub provider_circuit: crate::broker::CircuitBreaker,
    pub out_dir: Option<PathBuf>,
    pub disclose_config: DiscloseConfig,
    pub buzz_config: Option<crate::config::BuzzConfig>,
    pub verify_findings: bool,
    pub context_groups: std::collections::HashMap<String, crate::config::ContextGroup>,
    pub pr_states: Vec<String>,
    pub skip_prs: Vec<String>,
    pub allowed_author_associations: Vec<String>,
    pub max_workers: usize,
    pub drafts: Option<bool>,
    pub max_cost_usd: Option<f64>,
    pub input_price_per_m: Option<f64>,
    pub output_price_per_m: Option<f64>,
    pub updated_within_days: u32,
    pub filter_by_updated: bool,
    pub trigger_mention: Option<String>,
    pub trigger_review_request: Option<String>,
    pub allowed_mention_users: Vec<String>,
    pub pr_limit: u32,
    pub sandbox_rootfs: Option<PathBuf>,
    pub sandbox_network: Option<String>,
    pub sandbox_extra_args: Option<Vec<String>>,
}

type PullRequest = PullRequestSummary;

#[derive(Clone)]
pub struct ReviewJob {
    pr: PullRequest,
    persona: crate::persona::PersonaSource,
    review_kind: String,
}

impl ReviewJob {
    fn target(&self, repository: &str) -> ReviewTarget {
        ReviewTarget {
            repository: repository.into(),
            pr_number: self.pr.number,
            commit_hash: self.pr.head_ref_oid.clone(),
            review_kind: self.review_kind.clone(),
        }
    }
}

#[derive(Clone, Default)]
struct DiscoveryBatch {
    /// Repositories whose configured PR-state and trigger queries all succeeded.
    /// Only targets in these repositories can be retired as absent from discovery.
    completed_repos: HashSet<String>,
    observed: HashSet<ReviewTarget>,
    requests: Vec<ReviewRequest<DaemonWork>>,
}

impl DiscoveryBatch {
    fn mark_repo_complete(&mut self, repo: &str) {
        self.completed_repos.insert(repo.to_string());
    }

    fn add(
        &mut self,
        repo: &str,
        job: ReviewJob,
        eligibility: Result<crate::state::ReviewDecision, PrProcessStatus>,
    ) {
        let target = job.target(repo);
        self.observed.insert(target.clone());
        if matches!(
            eligibility,
            Err(PrProcessStatus::Skipped) | Ok(crate::state::ReviewDecision::Skip)
        ) {
            return;
        }
        // A transient check error still gets a worker-side check.
        self.requests.push(ReviewRequest {
            poll_eligible: Some(eligibility.is_ok()),
            is_retry: matches!(eligibility, Ok(crate::state::ReviewDecision::RetryFailed)),
            target,
            payload: DaemonWork::Poll {
                repo: repo.into(),
                job,
                honor_mention_trigger: true,
            },
        });
    }
}

#[derive(Default)]
struct PendingPollReviews {
    requests: VecDeque<ReviewRequest<DaemonWork>>,
}

impl PendingPollReviews {
    #[cfg(test)]
    fn refresh(&mut self, discoveries: Vec<ReviewRequest<DaemonWork>>) {
        self.refresh_for_repos(discoveries, None);
    }

    fn refresh_for_repos(
        &mut self,
        discoveries: Vec<ReviewRequest<DaemonWork>>,
        completed_repos: Option<&HashSet<String>>,
    ) {
        let mut order = VecDeque::new();
        let mut latest = HashMap::new();
        for request in discoveries {
            let target = request.target.clone();
            if latest.insert(target.clone(), request).is_none() {
                order.push_back(target);
            }
        }

        // Keep deferred targets ahead of repeat discoveries, using fresh payloads.
        // Drop absent targets only for repositories whose discovery completed.
        let mut refreshed = VecDeque::new();
        for existing in self.requests.drain(..) {
            if let Some(updated) = latest.remove(&existing.target) {
                refreshed.push_back(updated);
            } else if completed_repos
                .is_some_and(|repos| !repos.contains(&existing.target.repository))
            {
                refreshed.push_back(existing);
            }
        }
        for target in order {
            if let Some(request) = latest.remove(&target) {
                refreshed.push_back(request);
            }
        }
        refreshed
            .make_contiguous()
            .sort_by_key(|request| request.is_retry);
        self.requests = refreshed;
    }

    async fn apply_batch(
        &mut self,
        scheduler: &SchedulerHandle<DaemonWork>,
        batch: DiscoveryBatch,
        now: i64,
    ) {
        let completed = batch.completed_repos;
        let fresh_candidates: Vec<_> = batch
            .requests
            .iter()
            .map(|r| (r.target.clone(), r.poll_eligible == Some(true)))
            .collect();
        self.refresh_for_repos(batch.requests, Some(&completed));
        let mut poll = scheduler.poll.lock().await;
        poll.observed
            .retain(|target| !completed.contains(&target.repository));
        poll.observed.extend(batch.observed);
        if !completed.is_empty() {
            poll.refreshed_at = Some(now);
        }
        poll.deferred = self
            .requests
            .iter()
            .map(|r| (r.target.clone(), r.poll_eligible == Some(true)))
            .collect();
        poll.candidates
            .retain(|target, _| !completed.contains(&target.repository));
        for (target, eligible) in fresh_candidates {
            poll.candidates.insert(target, eligible);
        }
        for request in &self.requests {
            poll.candidates
                .insert(request.target.clone(), request.poll_eligible == Some(true));
        }
    }

    async fn submit(
        &mut self,
        scheduler: &SchedulerHandle<DaemonWork>,
        cancel: &CancellationToken,
    ) -> Result<(), SubmitError> {
        while let Some(request) = self.requests.front() {
            let mut poll = scheduler.poll.lock().await;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(SubmitError::Closed),
                result = scheduler.submit(request.clone()) => { result?; }
            }
            poll.deferred.remove(&request.target);
            self.requests.pop_front();
        }
        Ok(())
    }

    async fn run(
        &mut self,
        scheduler: &SchedulerHandle<DaemonWork>,
        cancel: &CancellationToken,
        mut discoveries: tokio::sync::watch::Receiver<DiscoveryBatch>,
    ) -> Result<(), SubmitError> {
        let mut refresh = discoveries.has_changed().unwrap_or(false);
        loop {
            if refresh {
                let batch = discoveries.borrow_and_update().clone();
                self.apply_batch(scheduler, batch, OffsetDateTime::now_utc().unix_timestamp())
                    .await;
                refresh = false;
            }
            match self.submit(scheduler, cancel).await {
                Ok(()) | Err(SubmitError::Full) => {}
                Err(SubmitError::Closed) => return Err(SubmitError::Closed),
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(SubmitError::Closed),
                result = discoveries.changed() => {
                    if result.is_err() {
                        return Ok(());
                    }
                    refresh = true;
                }
                _ = scheduler.capacity_changed(), if !self.requests.is_empty() => {}
            }
        }
    }
}

pub fn manual_request(
    repo: String,
    pr_number: u64,
    persona: Option<String>,
) -> ReviewRequest<DaemonWork> {
    let review_kind = persona
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(
            |value| match crate::persona::PersonaSource::from_str(value) {
                Ok(source) => source.review_kind(),
                Err(never) => match never {},
            },
        )
        .unwrap_or_else(|| crate::state::DEFAULT_REVIEW_KIND.to_string());
    ReviewRequest {
        poll_eligible: None,
        is_retry: false,
        target: ReviewTarget {
            repository: repo.clone(),
            pr_number,
            commit_hash: "pending".to_string(),
            review_kind,
        },
        payload: DaemonWork::Manual {
            repo,
            pr_number,
            persona,
        },
    }
}

pub fn start_review_scheduler(
    params: std::sync::Arc<DaemonParams>,
    cancel_token: CancellationToken,
) -> SchedulerHandle<DaemonWork> {
    let workers = params.max_workers;
    let paused = params.provider_circuit.subscribe();
    let handler = std::sync::Arc::new(
        move |work: DaemonWork,
              cancel: CancellationToken|
              -> BoxFuture<'static, Result<ExecutionStatus>> {
            let params = std::sync::Arc::clone(&params);
            Box::pin(async move {
                let status = match work {
                    DaemonWork::Generated { repo, job } => {
                        // Re-read lifecycle and head before starting a queued generated review.
                        let context = crate::forge::client(&repo)?
                            .adapter()
                            .pr_context(&repo, job.pr.number)
                            .await?;
                        if context["state"].as_str() != Some("OPEN")
                            || context["headRefOid"].as_str() != Some(&job.pr.head_ref_oid)
                        {
                            PrProcessStatus::Skipped
                        } else {
                            process_daemon_job(
                                &params,
                                &repo,
                                &job,
                                cancel,
                                ReviewOrigin::Generated,
                            )
                            .await?
                        }
                    }
                    DaemonWork::Manual {
                        repo,
                        pr_number,
                        persona,
                    } => trigger_manual_review(&params, repo, pr_number, persona, cancel).await?,
                    DaemonWork::Poll {
                        repo,
                        job,
                        honor_mention_trigger,
                    } => {
                        process_daemon_job(
                            &params,
                            &repo,
                            &job,
                            cancel,
                            if honor_mention_trigger {
                                ReviewOrigin::Poll
                            } else {
                                ReviewOrigin::Manual
                            },
                        )
                        .await?
                    }
                };
                Ok(match status {
                    PrProcessStatus::Reviewed => ExecutionStatus::Completed,
                    PrProcessStatus::Skipped => ExecutionStatus::Skipped,
                    PrProcessStatus::Failed(failure) => ExecutionStatus::Failed(failure),
                })
            })
        },
    );
    crate::scheduler::start_gated(workers, cancel_token, handler, Some(paused))
}

/// The providers whose outages should pause review dispatch: the finder's
/// and, when verification runs, the verifier's.
pub fn provider_circuit_providers(
    provider: &str,
    verifier_provider: Option<&str>,
    verify_findings: bool,
) -> Vec<crate::broker::Provider> {
    std::iter::once(provider)
        .chain(verifier_provider.filter(|_| verify_findings))
        .filter_map(crate::broker::Provider::supported)
        .collect()
}

/// Probe each distinct provider/model used by a review, including verifier overrides.
fn provider_probe_targets(
    provider: &str,
    model: &str,
    verifier_provider: Option<&str>,
    verifier_model: Option<&str>,
    verify_findings: bool,
) -> Vec<(String, String)> {
    let mut targets = vec![(provider.to_owned(), model.to_owned())];
    if verify_findings {
        let verifier = (
            verifier_provider.unwrap_or(provider).to_owned(),
            verifier_model.unwrap_or(model).to_owned(),
        );
        if !targets.contains(&verifier) {
            targets.push(verifier);
        }
    }
    targets
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct SandboxReviewExecutor<'a> {
    daemon: &'a DaemonParams,
}

impl ReviewExecutor for SandboxReviewExecutor<'_> {
    fn execute(
        &self,
        spec: crate::execution::ReviewSpec,
        cancel: CancellationToken,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<ReviewOutcome>>> + Send + '_>,
    > {
        Box::pin(async move {
            run_sandboxed_review(self.daemon, &spec.params, cancel)
                .await
                .map(Some)
        })
    }
}

fn is_allowed_author_association(association: &str, allowed: &[String]) -> bool {
    allowed
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(association))
}

async fn fetch_author_associations(repo: &str, numbers: &[u64]) -> Result<HashMap<u64, String>> {
    crate::forge::client(repo)?
        .author_associations(repo, numbers)
        .await
}

async fn populate_author_associations(repo: &str, prs: &mut [PullRequest]) -> Result<()> {
    let numbers: Vec<_> = prs.iter().map(|pr| pr.number).collect();
    let associations = fetch_author_associations(repo, &numbers).await?;

    for pr in prs {
        if let Some(association) = associations.get(&pr.number) {
            pr.author_association.clone_from(association);
        } else {
            tracing::warn!(
                repo = %repo,
                pr = pr.number,
                "Author association was missing from GraphQL response"
            );
            pr.author_association = "UNKNOWN".to_string();
        }
    }

    Ok(())
}

fn is_veth_network(params: &DaemonParams) -> bool {
    params.sandbox_rootfs.is_some() && effective_sandbox_network(params) == "veth"
}

fn effective_sandbox_network(params: &DaemonParams) -> &str {
    params.sandbox_network.as_deref().unwrap_or("veth")
}

fn validate_sandbox_network_capacity(params: &DaemonParams) -> Result<()> {
    if is_veth_network(params) {
        validate_veth_worker_capacity(params.max_workers)?;
    }

    Ok(())
}

fn validate_veth_worker_capacity(max_workers: usize) -> Result<()> {
    if max_workers == 0 || max_workers > usize::from(VETH_SUBNET_MAX_INDEX) {
        anyhow::bail!(
            "sandbox.networkMode = \"veth\" requires max_workers between 1 and {}; got {}",
            VETH_SUBNET_MAX_INDEX,
            max_workers
        );
    }

    Ok(())
}

#[derive(Debug)]
pub(crate) struct SandboxVethReservation {
    index: u8,
}

impl SandboxVethReservation {
    pub(crate) fn reserve(machine_name: &str) -> Result<Self> {
        let active_subnets = ACTIVE_VETH_SUBNETS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut active_subnets = active_subnets
            .lock()
            .map_err(|_| anyhow::anyhow!("sandbox veth subnet allocator mutex was poisoned"))?;

        Ok(Self {
            index: reserve_sandbox_veth_index(machine_name, &mut active_subnets)?,
        })
    }

    pub(crate) fn host_gateway(&self) -> String {
        format!(
            "{}.{}.{}.1",
            VETH_SUBNET_BASE_OCTETS.0, VETH_SUBNET_BASE_OCTETS.1, self.index
        )
    }

    fn host_cidr(&self) -> String {
        format!("{}/30", self.host_gateway())
    }

    pub(crate) fn guest_cidr(&self) -> String {
        format!(
            "{}.{}.{}.2/30",
            VETH_SUBNET_BASE_OCTETS.0, VETH_SUBNET_BASE_OCTETS.1, self.index
        )
    }
}

impl Drop for SandboxVethReservation {
    fn drop(&mut self) {
        if let Some(active_subnets) = ACTIVE_VETH_SUBNETS.get()
            && let Ok(mut active_subnets) = active_subnets.lock()
        {
            active_subnets.remove(&self.index);
        }
    }
}

fn sandbox_veth_start_index(machine_name: &str) -> u8 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    machine_name.hash(&mut hasher);
    VETH_SUBNET_MIN_INDEX
        + (hasher.finish() % u64::from(VETH_SUBNET_MAX_INDEX - VETH_SUBNET_MIN_INDEX + 1)) as u8
}

fn reserve_sandbox_veth_index(machine_name: &str, active_subnets: &mut HashSet<u8>) -> Result<u8> {
    let start = sandbox_veth_start_index(machine_name);

    for offset in 0..=u16::from(VETH_SUBNET_MAX_INDEX - VETH_SUBNET_MIN_INDEX) {
        let index = VETH_SUBNET_MIN_INDEX
            + ((u16::from(start - VETH_SUBNET_MIN_INDEX) + offset)
                % u16::from(VETH_SUBNET_MAX_INDEX - VETH_SUBNET_MIN_INDEX + 1)) as u8;

        if active_subnets.insert(index) {
            return Ok(index);
        }
    }

    anyhow::bail!(
        "No sandbox veth subnets are available in 10.64.{}.0/30 through 10.64.{}.0/30",
        VETH_SUBNET_MIN_INDEX,
        VETH_SUBNET_MAX_INDEX
    );
}

pub(crate) fn sandbox_host_interface_name(machine_name: &str) -> String {
    format!("ve-{machine_name}")
}

fn review_jobs(
    personas: &[crate::persona::PersonaSource],
    prs: &[PullRequest],
    use_persona_kind: bool,
) -> Vec<ReviewJob> {
    prs.iter()
        .flat_map(|pr| {
            personas.iter().map(move |persona| ReviewJob {
                pr: pr.clone(),
                persona: persona.clone(),
                review_kind: if use_persona_kind {
                    persona.review_kind()
                } else {
                    crate::state::DEFAULT_REVIEW_KIND.to_string()
                },
            })
        })
        .collect()
}

fn output_path_for_review(
    out_dir: Option<&Path>,
    repo: &str,
    pr_number: u64,
    commit_hash: &str,
    review_kind: &str,
) -> Option<PathBuf> {
    let safe_repo = repo.replace('/', "_");
    let hash = &commit_hash[..commit_hash.len().min(7)];
    let out_file_name = if review_kind == crate::state::DEFAULT_REVIEW_KIND {
        format!("{}_PR{}_{}_report.md", safe_repo, pr_number, hash)
    } else {
        format!(
            "{}_PR{}_{}_{}_report.md",
            safe_repo, pr_number, hash, review_kind
        )
    };

    out_dir.map(|dir| dir.join(out_file_name))
}

fn pr_search_query_with_trigger(
    state: &str,
    filter_by_updated: bool,
    updated_within_days: u32,
    drafts: Option<bool>,
    trigger_qualifier: Option<(&str, &str)>,
) -> String {
    let mut parts = Vec::new();

    if !state.eq_ignore_ascii_case("all") {
        parts.push(format!("state:{state}"));
    }

    if filter_by_updated {
        let time_ago = OffsetDateTime::now_utc() - time::Duration::days(updated_within_days.into());
        let date = time_ago.date();
        let search_date = format!(
            "{:04}-{:02}-{:02}",
            date.year(),
            u8::from(date.month()),
            date.day()
        );
        parts.push(format!("updated:>={search_date}"));
    }

    if drafts == Some(false) {
        parts.push("draft:false".to_string());
    }

    if let Some((qualifier, user)) = trigger_qualifier {
        parts.push(format!("{qualifier}:{}", user.trim_start_matches('@')));
    }

    parts.join(" ")
}

#[cfg(test)]
fn pr_search_query(
    state: &str,
    filter_by_updated: bool,
    updated_within_days: u32,
    drafts: Option<bool>,
    trigger_mention: Option<&str>,
) -> String {
    pr_search_query_with_trigger(
        state,
        filter_by_updated,
        updated_within_days,
        drafts,
        trigger_mention.map(|user| ("mentions", user)),
    )
}

fn pr_search_queries(
    state: &str,
    filter_by_updated: bool,
    updated_within_days: u32,
    drafts: Option<bool>,
    trigger_mention: Option<&str>,
    trigger_review_request: Option<&str>,
) -> Vec<String> {
    let mut queries = Vec::new();
    if let Some(mention) = trigger_mention {
        queries.push(pr_search_query_with_trigger(
            state,
            filter_by_updated,
            updated_within_days,
            drafts,
            Some(("mentions", mention)),
        ));
    }
    if let Some(reviewer) = trigger_review_request {
        queries.push(pr_search_query_with_trigger(
            state,
            filter_by_updated,
            updated_within_days,
            drafts,
            Some(("user-review-requested", reviewer)),
        ));
    }
    if queries.is_empty() {
        queries.push(pr_search_query_with_trigger(
            state,
            filter_by_updated,
            updated_within_days,
            drafts,
            None,
        ));
    }
    queries
}

fn pr_list_state_arg(state: &str) -> String {
    match state.to_ascii_lowercase().as_str() {
        "open" | "closed" | "merged" | "all" => state.to_ascii_lowercase(),
        _ => "all".to_string(),
    }
}

#[derive(Debug, Deserialize)]
struct MentionAuthor {
    login: String,
}

#[derive(Debug, Deserialize)]
struct MentionSource {
    #[serde(default)]
    id: Option<String>,
    author: Option<MentionAuthor>,
    #[serde(default, rename = "authorAssociation")]
    author_association: String,
    #[serde(default)]
    body: String,
    #[serde(default, rename = "createdAt")]
    created_at: Option<String>,
    #[serde(default, rename = "submittedAt")]
    submitted_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PrMentionDetails {
    author: Option<MentionAuthor>,
    #[serde(default)]
    body: String,
    #[serde(default, rename = "createdAt")]
    created_at: Option<String>,
    #[serde(default)]
    comments: Vec<MentionSource>,
    #[serde(default)]
    reviews: Vec<MentionSource>,
}

async fn fetch_pr_mention_details(repo: &str, pr_number: u64) -> Result<PrMentionDetails> {
    let value = crate::forge::client(repo)?
        .adapter()
        .discussion(repo, pr_number)
        .await?;
    serde_json::from_value(value).context("Failed to parse PR mention details")
}

async fn fetch_pr_review_request_events(
    repo: &str,
    pr_number: u64,
) -> Result<Vec<crate::forge::ReviewRequestEvent>> {
    crate::forge::client(repo)?
        .review_request_events(repo, pr_number)
        .await
}

pub(crate) fn mention_matches(text: &str, username: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let needle = format!("@{}", username.trim_start_matches('@').to_ascii_lowercase());
    let mut search_from = 0;

    while let Some(found) = text[search_from..].find(&needle) {
        let start = search_from + found;
        let end = start + needle.len();
        // Word boundaries so "@fiach-bot" does not match inside "a@fiach-bot"
        // or "@fiach-bot2" (GitHub usernames allow alphanumerics and hyphens).
        let ok_before = text[..start]
            .chars()
            .next_back()
            .map(|ch| !ch.is_ascii_alphanumeric())
            .unwrap_or(true);
        let ok_after = text[end..]
            .chars()
            .next()
            .map(|ch| !ch.is_ascii_alphanumeric() && ch != '-')
            .unwrap_or(true);

        if ok_before && ok_after {
            return true;
        }
        search_from = end;
    }

    false
}

fn is_allowed_mentioner(
    login: &str,
    association: &str,
    allowed_users: &[String],
    allowed_associations: &[String],
) -> bool {
    if allowed_users.is_empty() {
        is_allowed_author_association(association, allowed_associations)
    } else {
        allowed_users
            .iter()
            .any(|user| user.trim_start_matches('@').eq_ignore_ascii_case(login))
    }
}

fn parse_rfc3339_unix(value: &str) -> Option<i64> {
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .ok()
        .map(|timestamp| timestamp.unix_timestamp())
}

#[derive(Debug, PartialEq, Eq)]
struct ValidMention {
    timestamp: i64,
    /// GraphQL node id of the triggering comment or review, used to react to
    /// it directly. None when the mention is in the PR body, where the
    /// PR-level review-start reaction already provides feedback.
    subject_node_id: Option<String>,
}

/// Newest mention of the trigger account by an allowlisted user in the PR
/// body, a comment, or a review body.
fn latest_valid_mention(
    details: &PrMentionDetails,
    pr_author_association: &str,
    mention_user: &str,
    allowed_users: &[String],
    allowed_associations: &[String],
) -> Option<ValidMention> {
    let mut latest: Option<ValidMention> = None;

    let mut consider = |login: Option<&str>,
                        association: &str,
                        body: &str,
                        timestamp: Option<&str>,
                        node_id: Option<&str>| {
        let Some(login) = login else { return };
        let Some(timestamp) = timestamp.and_then(parse_rfc3339_unix) else {
            return;
        };
        if mention_matches(body, mention_user)
            && !crate::issues::is_pr_fix_command(body, mention_user)
            && is_allowed_mentioner(login, association, allowed_users, allowed_associations)
            && latest
                .as_ref()
                .is_none_or(|current| timestamp > current.timestamp)
        {
            latest = Some(ValidMention {
                timestamp,
                subject_node_id: node_id.map(str::to_string),
            });
        }
    };

    consider(
        details.author.as_ref().map(|author| author.login.as_str()),
        pr_author_association,
        &details.body,
        details.created_at.as_deref(),
        None,
    );

    for source in details.comments.iter().chain(details.reviews.iter()) {
        consider(
            source.author.as_ref().map(|author| author.login.as_str()),
            &source.author_association,
            &source.body,
            source
                .created_at
                .as_deref()
                .or(source.submitted_at.as_deref()),
            source.id.as_deref(),
        );
    }

    latest
}

/// Newest active review request for the trigger account by an allowlisted user.
fn latest_valid_review_request(
    events: &[crate::forge::ReviewRequestEvent],
    reviewer_user: &str,
    allowed_users: &[String],
    allowed_associations: &[String],
) -> Option<ValidMention> {
    let target = reviewer_user.trim_start_matches('@');
    let mut latest: Option<ValidMention> = None;

    for event in events {
        if !event.reviewer.eq_ignore_ascii_case(target) {
            continue;
        }
        let Some(timestamp) = parse_rfc3339_unix(&event.created_at) else {
            continue;
        };
        if is_allowed_mentioner(
            &event.requester,
            &event.requester_association,
            allowed_users,
            allowed_associations,
        ) && latest
            .as_ref()
            .is_none_or(|current| timestamp > current.timestamp)
        {
            latest = Some(ValidMention {
                timestamp,
                subject_node_id: None,
            });
        }
    }

    latest
}

fn newest_trigger(a: Option<ValidMention>, b: Option<ValidMention>) -> Option<ValidMention> {
    match (a, b) {
        (Some(first), Some(second)) => Some(if second.timestamp > first.timestamp {
            second
        } else {
            first
        }),
        (Some(first), None) => Some(first),
        (None, Some(second)) => Some(second),
        (None, None) => None,
    }
}

/// Trusted mentions override the automatic backport exclusion. Freshness is
/// checked separately against the recorded review state.
fn should_skip_backport(pr: &PullRequest, mention: Option<&ValidMention>) -> bool {
    mention.is_none()
        && (pr.head_ref_name.starts_with("backport-") || pr.title.starts_with("[Backport"))
}

/// Recorded review state a trigger mention is compared against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MentionState {
    /// Time of the last recorded review attempt, successful or not.
    last_attempt_ts: Option<i64>,
    /// Newest mention a completed review has answered.
    answered_mention_ts: Option<i64>,
}

impl MentionState {
    fn from_record(record: Option<&crate::state::ReviewMetadata>) -> Self {
        Self {
            last_attempt_ts: record.map(|record| record.timestamp),
            answered_mention_ts: record.and_then(crate::state::ReviewMetadata::answered_mention_ts),
        }
    }
}

/// A mention stays pending until a completed review answers it, and carries
/// forward to new heads. At an unchanged head, only a mention newer than the
/// last attempt restarts the review (and resets the retry budget); otherwise
/// failed attempts keep their bounded retries.
fn apply_mention_trigger(
    decision: crate::state::ReviewDecision,
    mention_ts: i64,
    state: MentionState,
) -> crate::state::ReviewDecision {
    use crate::state::ReviewDecision::{ReReview, RetryFailed, Skip};

    let newer_than_attempt = state.last_attempt_ts.is_none_or(|last| mention_ts > last);
    let pending = state
        .answered_mention_ts
        .is_none_or(|answered| mention_ts > answered);

    match decision {
        // Same commit, re-mentioned since the last attempt: review again.
        Skip | RetryFailed if newer_than_attempt => ReReview,
        // New commit, but every mention has already been answered.
        ReReview if !pending => Skip,
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrProcessStatus {
    Reviewed,
    Skipped,
    Failed(ExecutionFailure),
}

pub async fn run_daemon(
    params: std::sync::Arc<DaemonParams>,
    scheduler: SchedulerHandle<DaemonWork>,
    cancel_token: CancellationToken,
) -> Result<()> {
    let repo_list: Vec<String> = params
        .repos
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    if repo_list.is_empty() {
        anyhow::bail!("No repositories specified to monitor");
    }

    for repo in &repo_list {
        crate::forge::client(repo)?;
    }
    validate_sandbox_network_capacity(&params)?;

    let question_listener = params
        .buzz_config
        .as_ref()
        .and_then(|config| {
            config
                .questions
                .as_ref()
                .is_some_and(|questions| questions.enabled)
                .then(|| config.clone())
        })
        .map(|config| {
            let db_path = params.db_path.clone();
            let provider = params.provider.clone();
            let model = params.model.clone();
            let cancel = cancel_token.clone();
            tokio::spawn(async move {
                if let Err(error) =
                    crate::buzz::run_question_listener(config, &db_path, &provider, &model, cancel)
                        .await
                {
                    tracing::error!(error = %error, "Buzz question listener stopped");
                }
            })
        });

    if repo_list
        .iter()
        .chain(params.disclose_config.sync_repo.iter())
        .any(|repo| !repo.starts_with("https://"))
    {
        // Ensure gh is authenticated
        let gh_auth = Command::new("gh")
            .arg("auth")
            .arg("setup-git")
            .output_bounded("configuring Git authentication")
            .await;
        if let Err(e) = gh_auth {
            tracing::warn!("Failed to run gh auth setup-git: {}", e);
        }
    }

    let probe_task = {
        let circuit = params.provider_circuit.clone();
        let targets = provider_probe_targets(
            &params.provider,
            &params.model,
            params.verifier_provider.as_deref(),
            params.verifier_model.as_deref(),
            params.verify_findings,
        );
        let cancel = cancel_token.child_token();
        tokio::spawn(async move {
            circuit
                .run_probes(cancel, || async {
                    for (provider, model) in &targets {
                        crate::review::probe_provider(provider, model).await?;
                    }
                    Ok(())
                })
                .await;
        })
    };
    let _probe_guard = AbortOnDrop(probe_task);

    let sleep_duration = Duration::from_secs(params.interval);
    let (discovery_sender, discoveries) = tokio::sync::watch::channel(DiscoveryBatch::default());
    let submitter_cancel = cancel_token.child_token();
    let _submitter_guard = submitter_cancel.clone().drop_guard();
    let submitter = tokio::spawn(async move {
        let result = PendingPollReviews::default()
            .run(&scheduler, &submitter_cancel, discoveries)
            .await;
        scheduler.poll.lock().await.deferred.clear();
        result
    });

    loop {
        if cancel_token.is_cancelled() {
            tracing::info!("Daemon shutting down");
            break;
        }

        tracing::debug!("Starting polling cycle");
        let mut discoveries = DiscoveryBatch::default();

        for repo in &repo_list {
            if cancel_token.is_cancelled() {
                break;
            }

            tracing::debug!(repo = %repo, "Checking for open PRs");

            let forge = crate::forge::client(repo)?;
            let mut repo_complete = !params.pr_states.is_empty();
            for state in &params.pr_states {
                if cancel_token.is_cancelled() {
                    repo_complete = false;
                    break;
                }

                let search_queries = pr_search_queries(
                    state,
                    params.filter_by_updated,
                    params.updated_within_days,
                    params.drafts,
                    params.trigger_mention.as_deref(),
                    params.trigger_review_request.as_deref(),
                );

                let list_state = pr_list_state_arg(state);
                let mut prs = Vec::new();
                let mut seen_prs = HashSet::new();
                let mut any_succeeded = false;
                let mut all_queries_succeeded = true;
                for search_query in &search_queries {
                    match forge
                        .adapter()
                        .discover(DiscoveryRequest {
                            repository: repo,
                            state: &list_state,
                            search: search_query,
                            limit: params.pr_limit,
                        })
                        .await
                    {
                        Ok(discovered) => {
                            any_succeeded = true;
                            for pr in discovered {
                                if seen_prs.insert(pr.number) {
                                    prs.push(pr);
                                }
                            }
                        }
                        Err(error) => {
                            all_queries_succeeded = false;
                            tracing::error!(repo = %repo, state = %state, error = %error, "Failed to discover PRs");
                        }
                    }
                }
                if !all_queries_succeeded {
                    repo_complete = false;
                }
                if !any_succeeded {
                    continue;
                }

                if let Err(e) = populate_author_associations(repo, &mut prs).await {
                    repo_complete = false;
                    tracing::error!(
                        repo = %repo,
                        state = %state,
                        error = %e,
                        "Failed to fetch PR author associations"
                    );
                    continue;
                }

                tracing::info!("Found {} recent {} PRs for {}", prs.len(), state, repo);

                let jobs = review_jobs(
                    &params.personas,
                    &prs,
                    params.personas.len() > 1 || params.buzz_config.is_some(),
                );
                tracing::info!(
                    repo = %repo,
                    state = %state,
                    max_workers = params.max_workers,
                    personas = params.personas.len(),
                    "Collecting discovered review jobs"
                );
                for job in jobs {
                    if cancel_token.is_cancelled() {
                        repo_complete = false;
                        break;
                    }
                    let eligibility =
                        check_eligibility(&params, repo, &job, ReviewOrigin::Poll).await;
                    discoveries.add(repo, job, eligibility.map(|(decision, _)| decision));
                }
            }
            if repo_complete && !cancel_token.is_cancelled() {
                discoveries.mark_repo_complete(repo);
            }
        }

        if cancel_token.is_cancelled() {
            break;
        }

        if discovery_sender.send(discoveries).is_err() {
            return Ok(());
        }
        tracing::debug!(
            interval_secs = params.interval,
            "Discovery complete, waiting for the next poll"
        );
        tokio::select! {
            _ = tokio::time::sleep(sleep_duration) => {}
            _ = cancel_token.cancelled() => {}
            _ = discovery_sender.closed() => return Ok(()),
        }
    }

    drop(discovery_sender);
    let _ = submitter.await;

    if let Some(listener) = question_listener {
        let _ = listener.await;
    }

    Ok(())
}

fn claim_stale_after_secs(params: &DaemonParams) -> u64 {
    crate::review::claim_stale_after_secs(
        params.timeout_mins,
        params.verify_findings,
        params.dedupe_existing_comments,
    )
}

fn mark_skipped_if_needed(params: &DaemonParams, repo: &str, job: &ReviewJob) {
    #[allow(clippy::collapsible_if)]
    if let Ok(decision) = crate::state::should_review(
        &params.db_path,
        repo,
        job.pr.number,
        &job.pr.head_ref_oid,
        &job.review_kind,
        false,
        claim_stale_after_secs(params),
    ) {
        if decision != crate::state::ReviewDecision::Skip {
            let meta = crate::state::ReviewMetadata {
                repository: repo.to_string(),
                pr_number: job.pr.number,
                review_kind: job.review_kind.clone(),
                commit_hash: job.pr.head_ref_oid.clone(),
                model: "daemon".to_string(),
                timestamp: time::OffsetDateTime::now_utc().unix_timestamp(),
                findings_count: 0,
                status: crate::state::ReviewStatus::Skipped,
                severity: "none".to_string(),
                pr_classification: "none".to_string(),
                duration_secs: 0,
                input_tokens: 0,
                cached_input_tokens: 0,
                compactions: 0,
                output_tokens: 0,
                total_tokens: 0,
                cost_usd: Some(0.0),
                report_url: None,
                is_rereview: decision == crate::state::ReviewDecision::ReReview,
                time_reviewed: Some(
                    time::OffsetDateTime::now_utc()
                        .format(&time::format_description::well_known::Rfc3339)
                        .unwrap_or_default(),
                ),
                retry_count: 0,
                artifacts: crate::state::ArtifactPaths::default(),
                disclosure_url: None,
                buzz_thread: None,
                failure_stage: None,
                review_retry_version: 1,
                retry_not_before: None,
                failure_class: None,
                needs_intervention: false,
                answered_mention_ts: None,
            };
            let _ = crate::state::mark_reviewed(&params.db_path, repo, job.pr.number, &meta);
        }
    }
}

async fn check_eligibility(
    params: &DaemonParams,
    repo: &str,
    job: &ReviewJob,
    origin: ReviewOrigin,
) -> Result<(crate::state::ReviewDecision, Option<ValidMention>), PrProcessStatus> {
    let pr = &job.pr;
    let skip = params
        .skip_prs
        .iter()
        .any(|s| s == &pr.number.to_string() || s == &format!("{}#{}", repo, pr.number));

    if skip {
        tracing::info!(
            repo = %repo,
            pr = pr.number,
            review_kind = %job.review_kind,
            "Skipping PR as requested"
        );
        mark_skipped_if_needed(params, repo, job);
        return Err(PrProcessStatus::Skipped);
    }

    let mention_user = if origin == ReviewOrigin::Poll {
        params.trigger_mention.as_deref()
    } else {
        None
    };
    let review_request_user = if origin == ReviewOrigin::Poll {
        params.trigger_review_request.as_deref()
    } else {
        None
    };
    let has_trigger = mention_user.is_some() || review_request_user.is_some();

    // In trigger mode (mention or review request), the mentioner or requester
    // carries the trust, so the PR author gate only applies when no trigger is
    // in effect. This lets a maintainer summon a review on e.g. a first-time
    // contributor's PR.
    if origin != ReviewOrigin::Generated
        && !has_trigger
        && !is_allowed_author_association(
            &pr.author_association,
            &params.allowed_author_associations,
        )
    {
        tracing::info!(
            repo = %repo,
            pr = pr.number,
            author_association = %pr.author_association,
            allowed = ?params.allowed_author_associations,
            "Skipping PR because author association is not allowed"
        );
        return Err(PrProcessStatus::Skipped);
    }

    let mention_trigger = if let Some(mention_user) = mention_user {
        let details = match fetch_pr_mention_details(repo, pr.number).await {
            Ok(details) => details,
            Err(e) => {
                tracing::error!(
                    repo = %repo,
                    pr = pr.number,
                    error = %e,
                    "Failed to fetch PR mention details"
                );
                return Err(PrProcessStatus::Failed(ExecutionFailure::classify(
                    "discovery",
                    &e,
                )));
            }
        };

        latest_valid_mention(
            &details,
            &pr.author_association,
            mention_user,
            &params.allowed_mention_users,
            &params.allowed_author_associations,
        )
    } else {
        None
    };

    let review_request_trigger = if let Some(review_request_user) = review_request_user {
        let events = match fetch_pr_review_request_events(repo, pr.number).await {
            Ok(events) => events,
            Err(e) => {
                tracing::error!(
                    repo = %repo,
                    pr = pr.number,
                    error = %e,
                    "Failed to fetch PR review request events"
                );
                return Err(PrProcessStatus::Failed(ExecutionFailure::classify(
                    "discovery",
                    &e,
                )));
            }
        };

        latest_valid_review_request(
            &events,
            review_request_user,
            &params.allowed_mention_users,
            &params.allowed_author_associations,
        )
    } else {
        None
    };

    let mention = newest_trigger(mention_trigger, review_request_trigger);
    if has_trigger && mention.is_none() {
        tracing::info!(
            repo = %repo,
            pr = pr.number,
            mention_user = ?mention_user,
            review_request_user = ?review_request_user,
            "Skipping PR because no allowlisted user has triggered a review"
        );
        return Err(PrProcessStatus::Skipped);
    }
    if origin != ReviewOrigin::Generated && should_skip_backport(pr, mention.as_ref()) {
        tracing::info!(
            repo = %repo,
            pr = pr.number,
            review_kind = %job.review_kind,
            "Skipping backport PR"
        );
        mark_skipped_if_needed(params, repo, job);
        return Err(PrProcessStatus::Skipped);
    }

    let mention_ts = mention.as_ref().map(|mention| mention.timestamp);

    let review_decision = crate::state::should_review_with_retry_limit(
        &params.db_path,
        repo,
        pr.number,
        &pr.head_ref_oid,
        &job.review_kind,
        claim_stale_after_secs(params),
        params.max_review_retries,
    );

    let review_decision = match review_decision {
        Ok(decision) => {
            if origin == ReviewOrigin::Manual
                && decision != crate::state::ReviewDecision::FirstReview
            {
                // Explicit operator requests reset retries; the atomic claim
                // below still protects a live in-progress review.
                Ok(crate::state::ReviewDecision::ReReview)
            } else if let Some(mention_ts) = mention_ts {
                let record =
                    crate::state::get_pr_review(&params.db_path, repo, pr.number, &job.review_kind)
                        .ok()
                        .flatten();
                let state = MentionState::from_record(record.as_ref());
                let effective = apply_mention_trigger(decision, mention_ts, state);
                if effective != decision {
                    tracing::info!(
                        repo = %repo,
                        pr = pr.number,
                        review_kind = %job.review_kind,
                        original = ?decision,
                        effective = ?effective,
                        "Mention trigger adjusted review decision"
                    );
                }
                Ok(effective)
            } else {
                Ok(decision)
            }
        }
        Err(e) => Err(e),
    };

    match review_decision {
        Ok(crate::state::ReviewDecision::Skip) => Err(PrProcessStatus::Skipped),
        Ok(decision) => Ok((decision, mention)),
        Err(e) => {
            tracing::error!(
                "Failed to check review state for PR {} in {}: {}",
                pr.number,
                repo,
                e
            );
            Err(PrProcessStatus::Failed(ExecutionFailure::classify(
                "state", &e,
            )))
        }
    }
}

async fn process_daemon_job(
    params: &DaemonParams,
    repo: &str,
    job: &ReviewJob,
    cancel_token: CancellationToken,
    origin: ReviewOrigin,
) -> Result<PrProcessStatus> {
    if cancel_token.is_cancelled() {
        return Ok(PrProcessStatus::Skipped);
    }

    crate::scheduler::record_claim(None).await;
    match check_eligibility(params, repo, job, origin).await {
        Err(status) => Ok(status),
        Ok((decision, mention)) => {
            let pr = &job.pr;
            let mention_ts = mention.as_ref().map(|mention| mention.timestamp);
            let retry_count_for_attempt = if decision == crate::state::ReviewDecision::RetryFailed {
                crate::state::get_pr_review(&params.db_path, repo, pr.number, &job.review_kind)
                    .ok()
                    .flatten()
                    .map(|m| m.next_retry_count())
                    .unwrap_or(1)
            } else {
                0
            };
            let is_rereview = matches!(decision, crate::state::ReviewDecision::ReReview);

            match crate::state::lock_for_review(
                &params.db_path,
                repo,
                pr.number,
                &pr.head_ref_oid,
                &job.review_kind,
                claim_stale_after_secs(params),
            ) {
                Ok(true) => {
                    tracing::debug!(
                        repo = %repo,
                        pr = pr.number,
                        review_kind = %job.review_kind,
                        "Successfully locked PR for review"
                    );
                }
                Ok(false) => {
                    tracing::info!(
                        repo = %repo,
                        pr = pr.number,
                        review_kind = %job.review_kind,
                        "PR review is currently locked by another process, skipping"
                    );
                    return Ok(PrProcessStatus::Skipped);
                }
                Err(e) => {
                    tracing::error!("Failed to lock PR {} in {}: {}", pr.number, repo, e);
                    return Ok(PrProcessStatus::Failed(ExecutionFailure::classify(
                        "state", &e,
                    )));
                }
            }

            crate::scheduler::record_claim(Some(job.target(repo))).await;
            match decision {
                crate::state::ReviewDecision::RetryFailed => {
                    tracing::info!(
                        repo = %repo,
                        pr = pr.number,
                        commit = %pr.head_ref_oid,
                        review_kind = %job.review_kind,
                        "Retrying previously failed PR review"
                    );
                }
                _ => {
                    tracing::info!(
                        repo = %repo,
                        pr = pr.number,
                        commit = %pr.head_ref_oid,
                        review_kind = %job.review_kind,
                        "New PR or commit needs review"
                    );
                }
            }

            // Acknowledge the triggering comment so the mentioner can see the
            // review is starting. Mentions in the PR body have no node id and
            // are covered by the PR-level review-start reaction instead.
            if let Some(node_id) = mention
                .as_ref()
                .and_then(|mention| mention.subject_node_id.as_deref())
                && let Some(reaction) = params.disclose_config.reactions.review_start.as_deref()
                && let Err(error) = crate::disclose::post_mention_reaction(node_id, reaction).await
            {
                tracing::warn!(
                    repo = %repo,
                    pr = pr.number,
                    error = %error,
                    "Failed to react to trigger mention comment"
                );
            }

            let output_path = output_path_for_review(
                params.out_dir.as_deref(),
                repo,
                pr.number,
                &pr.head_ref_oid,
                &job.review_kind,
            );

            let review_params = ReviewParams {
                repo: repo.to_string(),
                pr_number: pr.number,
                provider: params.provider.clone(),
                model: params.model.clone(),
                verifier_provider: params.verifier_provider.clone(),
                verifier_model: params.verifier_model.clone(),
                dedupe_existing_comments: params.dedupe_existing_comments,
                output: output_path,
                skill: params.skill.clone(),
                persona: job.persona.clone(),
                review_lanes: params.review_lanes.clone(),
                review_lane_prompts: params.review_lane_prompts.clone(),
                review_lane_conditions: params.review_lane_conditions.clone(),
                max_review_lanes: params.max_review_lanes,
                max_turns: params.max_turns,
                context_limit: params.context_limit,
                verifier_context_limit: params.verifier_context_limit,
                timeout_mins: params.timeout_mins,
                lane_timeout_mins: params.lane_timeout_mins,
                db_path: params.db_path.clone(),
                review_kind: job.review_kind.clone(),
                force: false,
                max_retries: params.max_retries,
                retry_delay_secs: params.retry_delay_secs,
                disclose_config: params.disclose_config.clone(),
                buzz_config: params.buzz_config.clone(),
                verify_findings: params.verify_findings,
                context_groups: params.context_groups.clone(),
                max_cost_usd: params.max_cost_usd,
                input_price_per_m: params.input_price_per_m,
                output_price_per_m: params.output_price_per_m,
                is_rereview,
                trigger_mention_node_id: mention
                    .as_ref()
                    .and_then(|mention| mention.subject_node_id.clone()),
                execution: ReviewExecution {
                    skip_state_check: true,
                    persist_side_effects: false,
                    result_json: None,
                    staged_review: None,
                },
            };
            let finalization = FinalizationSpec::from(&review_params);

            if let Some(reaction) = review_params
                .disclose_config
                .reactions
                .review_start
                .as_deref()
                && let Err(error) = crate::disclose::post_pr_reaction(
                    &review_params.repo,
                    review_params.pr_number,
                    reaction,
                )
                .await
            {
                tracing::warn!(error = %error, "Failed to post review-start reaction");
            }

            let execution_result = if params.sandbox_rootfs.is_some() {
                SandboxReviewExecutor { daemon: params }
                    .execute(
                        crate::execution::ReviewSpec {
                            params: review_params,
                        },
                        cancel_token.clone(),
                    )
                    .await
            } else {
                crate::execution::LocalReviewExecutor
                    .execute(
                        crate::execution::ReviewSpec {
                            params: review_params,
                        },
                        cancel_token.clone(),
                    )
                    .await
            };

            let local = params.sandbox_rootfs.is_none();
            let outcome = if let Err(e) = execution_result {
                let fatal = !crate::review::is_nonfatal_review_completion_error(&e)
                    && crate::review::is_fatal_provider_error(&e);
                let mut failure = ExecutionFailure::classify("execution", &e);
                if fatal {
                    failure.class = crate::state::FailureClass::Provider;
                } else if local && failure.class == crate::state::FailureClass::Provider {
                    // Local reviews call the provider in-process without the
                    // broker, so the breaker sees whole failed attempts.
                    params
                        .provider_circuit
                        .record_failure("review_attempt_failed");
                }
                if !fatal && params.provider_circuit.is_open() {
                    failure = failure.provider_unavailable();
                }
                let mut meta = crate::state::ReviewMetadata {
                    repository: repo.to_string(),
                    pr_number: pr.number,
                    review_kind: job.review_kind.clone(),
                    commit_hash: pr.head_ref_oid.clone(),
                    model: "daemon".to_string(),
                    timestamp: time::OffsetDateTime::now_utc().unix_timestamp(),
                    findings_count: 0,
                    status: crate::state::ReviewStatus::Failed,
                    severity: "none".to_string(),
                    pr_classification: "none".to_string(),
                    duration_secs: 0,
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    compactions: 0,
                    output_tokens: 0,
                    total_tokens: 0,
                    cost_usd: Some(0.0),
                    report_url: None,
                    is_rereview,
                    time_reviewed: Some(
                        time::OffsetDateTime::now_utc()
                            .format(&time::format_description::well_known::Rfc3339)
                            .unwrap_or_default(),
                    ),
                    retry_count: retry_count_for_attempt,
                    artifacts: crate::state::ArtifactPaths::default(),
                    disclosure_url: None,
                    buzz_thread: None,
                    failure_stage: Some("execution".to_string()),
                    review_retry_version: 1,
                    retry_not_before: None,
                    failure_class: None,
                    needs_intervention: false,
                    answered_mention_ts: None,
                };
                meta.schedule_failure(failure.class, fatal, params.max_review_retries);
                let failure = failure.scheduled(&meta);
                let _ = crate::state::mark_reviewed(&params.db_path, repo, pr.number, &meta);

                if cancel_token.is_cancelled() {
                    return Err(e);
                }
                tracing::error!(
                    repo = %repo,
                    pr = pr.number,
                    class = failure.class.as_str(),
                    reason = %failure.reason,
                    retry_count = meta.retry_count,
                    needs_intervention = meta.needs_intervention,
                    retry_not_before = ?meta.retry_not_before,
                    error = %e,
                    "Failed to review PR"
                );
                if fatal {
                    tracing::error!("Fatal error encountered, stopping daemon");
                    return Err(e);
                }
                return Ok(PrProcessStatus::Failed(failure));
            } else {
                execution_result?
            };
            if local && outcome.is_some() {
                params.provider_circuit.record_success();
            }

            let Some(mut outcome) = outcome else {
                return Ok(PrProcessStatus::Skipped);
            };
            // A completed review answers the mention that triggered it.
            // Persisting this through a failed finalization is harmless:
            // state only keeps it for completed records.
            outcome.completed.metadata.answered_mention_ts = mention_ts;
            let mut failed_finalization = outcome.completed.metadata.clone();
            if let Err(error) = ReviewFinalizer
                .finalize(&finalization, outcome, cancel_token.clone())
                .await
            {
                failed_finalization.failure_stage = Some("finalization".to_string());
                failed_finalization.retry_count = retry_count_for_attempt;
                failed_finalization.timestamp = time::OffsetDateTime::now_utc().unix_timestamp();
                failed_finalization.schedule_failure(
                    crate::state::FailureClass::Review,
                    false,
                    params.max_review_retries,
                );
                let _ = crate::state::mark_reviewed(
                    &params.db_path,
                    repo,
                    pr.number,
                    &failed_finalization,
                );
                tracing::error!(
                    repo = %repo,
                    pr = pr.number,
                    retry_count = failed_finalization.retry_count,
                    needs_intervention = failed_finalization.needs_intervention,
                    error = %error,
                    "Review finalization failed"
                );
                return Ok(PrProcessStatus::Failed(
                    ExecutionFailure::classify("finalization", &error)
                        .scheduled(&failed_finalization),
                ));
            }

            Ok(PrProcessStatus::Reviewed)
        }
    }
}

async fn trigger_manual_review(
    params: &DaemonParams,
    repo: String,
    pr_number: u64,
    persona_filter: Option<String>,
    cancel_token: CancellationToken,
) -> Result<PrProcessStatus> {
    tracing::info!(repo = %repo, pr = pr_number, "Fetching manual PR details");

    let context = crate::forge::client(&repo)?
        .adapter()
        .pr_context(&repo, pr_number)
        .await?;

    #[derive(Deserialize)]
    struct PrDetails {
        #[serde(rename = "headRefOid")]
        head_ref_oid: String,
        #[serde(rename = "headRefName")]
        head_ref_name: String,
        title: String,
    }

    let pr_details: PrDetails =
        serde_json::from_value(context).context("Failed to parse PR details")?;
    let mut associations = fetch_author_associations(&repo, &[pr_number]).await?;
    let author_association = associations
        .remove(&pr_number)
        .with_context(|| format!("Failed to fetch author association for PR #{pr_number}"))?;

    let selected_personas = if let Some(filter) = persona_filter {
        let requested = filter.trim();
        let personas: Vec<_> = params
            .personas
            .iter()
            .filter(|persona| {
                persona.review_kind() == requested || persona.to_string() == requested
            })
            .cloned()
            .collect();

        if personas.is_empty() {
            anyhow::bail!("No configured persona matches '{}'", requested);
        }
        personas
    } else {
        params.personas.clone()
    };

    let jobs = review_jobs(
        &selected_personas,
        &[PullRequest {
            number: pr_number,
            head_ref_oid: pr_details.head_ref_oid,
            head_ref_name: pr_details.head_ref_name,
            author_association,
            title: pr_details.title,
        }],
        params.personas.len() > 1 || params.buzz_config.is_some(),
    );

    // Manual triggers are deliberate, so they bypass the mention gate.
    let mut outcome = PrProcessStatus::Skipped;
    for job in jobs {
        let status = process_daemon_job(
            params,
            &repo,
            &job,
            cancel_token.clone(),
            ReviewOrigin::Manual,
        )
        .await?;
        if !matches!(outcome, PrProcessStatus::Failed(_)) && status != PrProcessStatus::Skipped {
            outcome = status;
        }
    }

    Ok(outcome)
}

async fn wait_for_link(interface: &str) -> Result<()> {
    for _ in 1..=100 {
        let output = Command::new("ip")
            .args(["link", "show", "dev", interface])
            .output_bounded("inspecting a sandbox veth interface")
            .await
            .with_context(|| format!("Failed to inspect sandbox veth interface {interface}"))?;

        if output.status.success() {
            return Ok(());
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    anyhow::bail!("Timed out waiting for sandbox veth interface {interface}");
}

async fn run_ip_command(args: &[&str]) -> Result<()> {
    let output = Command::new("ip")
        .args(args)
        .output_bounded("configuring sandbox networking")
        .await
        .with_context(|| format!("Failed to run ip {}", args.join(" ")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("ip {} failed: {}", args.join(" "), stderr.trim());
    }

    Ok(())
}

pub(crate) async fn configure_sandbox_veth_host(
    machine_name: &str,
    network: &SandboxVethReservation,
) -> Result<()> {
    let interface = sandbox_host_interface_name(machine_name);
    let host_cidr = network.host_cidr();

    wait_for_link(&interface).await?;
    run_ip_command(&["addr", "replace", &host_cidr, "dev", &interface]).await?;
    run_ip_command(&["link", "set", "dev", &interface, "up"]).await?;

    Ok(())
}

/// Passes a secret into the container by name only. `systemd-nspawn --setenv=NAME`
/// copies the value from its own environment, so the secret never appears in the
/// command line, which any local user can read from `/proc/<pid>/cmdline`.
pub(crate) fn forward_sandbox_secret(cmd: &mut Command, name: &str, value: &str) {
    cmd.env(name, value);
    cmd.arg(format!("--setenv={name}"));
}

async fn run_sandboxed_review(
    params: &DaemonParams,
    review_params: &ReviewParams,
    cancel_token: CancellationToken,
) -> Result<ReviewOutcome> {
    let rootfs = params
        .sandbox_rootfs
        .as_ref()
        .context("Sandbox rootfs is required for sandboxed review execution")?;
    let network_mode = effective_sandbox_network(params);

    if !rootfs.exists() || !rootfs.is_dir() {
        anyhow::bail!(
            "Sandbox rootfs does not exist or is not a directory: {}",
            rootfs.display()
        );
    }

    #[allow(clippy::collapsible_if)]
    if !matches!(network_mode, "bridge" | "veth" | "private" | "host") {
        anyhow::bail!(
            "Invalid sandbox network mode: {}. Must be host, bridge, private, or veth.",
            network_mode
        );
    }

    let run_dir = sandbox_run_dir(
        params.out_dir.as_deref(),
        &review_params.repo,
        review_params.pr_number,
        &review_params.review_kind,
    )?;
    tokio::fs::create_dir_all(&run_dir).await.with_context(|| {
        format!(
            "Failed to create sandbox run directory at {}",
            run_dir.display()
        )
    })?;
    let report_path = run_dir.join("report.md");
    let result_json = run_dir.join("result.json");
    let nspawn_log = run_dir.join("nspawn.log");
    let runtime_rootfs = prepare_runtime_rootfs(rootfs, &run_dir).await?;
    let _runtime_rootfs_guard = RuntimeRootfsGuard::new(runtime_rootfs.clone());
    let sandbox_home = "/tmp";
    let sandbox_xdg_state_home = "/tmp/.local/state";

    for dir in [
        sandbox_xdg_state_home,
        "/tmp/.local/state/goose",
        "/tmp/.local/state/goose/logs",
        "/root/.local/state",
        "/root/.local/state/goose",
        "/root/.local/state/goose/logs",
    ] {
        let path = runtime_rootfs.join(dir.trim_start_matches('/'));
        tokio::fs::create_dir_all(&path).await.with_context(|| {
            format!(
                "Failed to create sandbox runtime directory at {}",
                path.display()
            )
        })?;
    }

    let mut cmd = Command::new("systemd-nspawn");
    let machine_name = sandbox_machine_name_for_run(
        &review_params.repo,
        review_params.pr_number,
        &review_params.review_kind,
    );
    let veth_network = if network_mode == "veth" {
        Some(SandboxVethReservation::reserve(&machine_name)?)
    } else {
        None
    };
    cmd.arg(format!("--machine={machine_name}"));
    cmd.arg(format!("--directory={}", runtime_rootfs.display()));
    // --private-users=no: DynamicUser provides a transient UID without subuid/subgid
    // mappings, so nspawn's default --private-users=pick fails.
    // --keep-unit: prevent nspawn from registering a new transient scope with systemd,
    // which requires privileges a service unit doesn't have.
    cmd.arg("--private-users=no");
    cmd.arg("--keep-unit");
    cmd.arg("--settings=no");
    cmd.arg("--register=no");
    cmd.arg("--no-new-privileges=yes");
    // Set PATH inside the sandbox so the child fiach process can find git, gh, etc.
    // in /bin (populated by the Nix-built rootfs's pathsToLink = [ "/bin" ... ]).
    cmd.arg("--setenv=PATH=/bin");
    cmd.arg(format!("--setenv=HOME={}", sandbox_home));
    cmd.arg(format!(
        "--setenv=XDG_STATE_HOME={}",
        sandbox_xdg_state_home
    ));
    cmd.arg(format!(
        "--bind={}:{}",
        run_dir.display(),
        "/sandbox-output"
    ));

    if let Some(network) = &veth_network {
        cmd.arg(format!(
            "--setenv=FIACH_SANDBOX_HOST_GATEWAY={}",
            network.host_gateway()
        ));
        cmd.arg(format!(
            "--setenv=FIACH_SANDBOX_GUEST_CIDR={}",
            network.guest_cidr()
        ));
        cmd.arg(format!(
            "--setenv=FIACH_SANDBOX_DNS_PRIMARY={}",
            VETH_DNS_PRIMARY
        ));
        cmd.arg(format!(
            "--setenv=FIACH_SANDBOX_DNS_SECONDARY={}",
            VETH_DNS_SECONDARY
        ));
    }

    // Bind mount /nix/store read-only so the Nix-built rootfs symlinks resolve correctly
    let nix_store = std::path::Path::new("/nix/store");
    if nix_store.exists() {
        cmd.arg("--bind-ro=/nix/store");
    }

    // The host stages the checkout and PR inputs, so the sandbox needs no
    // GitHub credentials. It gets a planted token instead: any request that
    // carries it to the model broker quarantines the review.
    let staging = stage_sandbox_review(review_params, &runtime_rootfs).await?;
    let github_canary = crate::broker::github_canary();
    plant_github_canary(&runtime_rootfs, &github_canary).await?;
    forward_sandbox_secret(&mut cmd, "GITHUB_TOKEN", &github_canary);
    cmd.arg(format!("--setenv=GH_CONFIG_DIR={SANDBOX_GH_CONFIG_DIR}"));
    let broker = start_review_broker(
        review_params,
        &broker_state_dir(&run_dir),
        &github_canary,
        &params.provider_circuit,
    )
    .await?;
    if let Some(broker) = &broker {
        cmd.arg(broker.nspawn_bind_arg());
    }
    if let Ok(val) = std::env::var("RUST_LOG") {
        cmd.arg(format!("--setenv=RUST_LOG={}", val));
    }

    // Default the sandbox CA bundle path so git/gh can verify TLS even when
    // the parent service does not export Nix certificate environment vars.
    let ssl_cert_file = std::env::var("SSL_CERT_FILE")
        .unwrap_or_else(|_| "/etc/ssl/certs/ca-bundle.crt".to_string());
    let nix_ssl_cert_file =
        std::env::var("NIX_SSL_CERT_FILE").unwrap_or_else(|_| ssl_cert_file.clone());
    cmd.arg(format!("--setenv=SSL_CERT_FILE={}", ssl_cert_file));
    cmd.arg(format!("--setenv=NIX_SSL_CERT_FILE={}", nix_ssl_cert_file));

    // Network mode.  "bridge" attaches to the host's br-nspawn network.
    // "veth" requires the entrypoint script inside the
    // container to configure host0 -- which needs CAP_NET_ADMIN inside the
    // container's net namespace.  "host" shares the host network and needs
    // no extra capabilities.  "private" gives loopback only.
    match network_mode {
        "bridge" => {
            cmd.arg("--network-bridge=br-nspawn");
            cmd.arg("--capability=CAP_NET_ADMIN"); // Required for dhcpcd to set IP/routes
        }
        "veth" => {
            cmd.arg("--network-veth");
            cmd.arg("--capability=CAP_NET_ADMIN");
        }
        "private" => {
            cmd.arg("--private-network");
        }
        "host" => {}
        other => anyhow::bail!("Unsupported sandbox network mode: {other}"),
    }

    if let Some(extra_args) = &params.sandbox_extra_args {
        for arg in extra_args {
            cmd.arg(arg);
        }
    }

    // Command to run inside the sandbox.  The entrypoint script (provided by
    // the Nix module) configures the container's network interface for veth
    // mode, then execs `/bin/fiach` with the supplied arguments.
    cmd.arg("/bin/fiach-sandbox-entrypoint");
    if broker.is_some() {
        cmd.args(crate::broker::SandboxBroker::bridge_args());
        cmd.arg("/bin/fiach");
    }
    cmd.arg("review");
    cmd.arg("--repo").arg(&review_params.repo);
    cmd.arg("--pr").arg(review_params.pr_number.to_string());
    cmd.arg("--provider").arg(&review_params.provider);
    cmd.arg("--model").arg(&review_params.model);
    if let Some(provider) = &review_params.verifier_provider {
        cmd.arg("--verifier-provider").arg(provider);
    }
    if let Some(model) = &review_params.verifier_model {
        cmd.arg("--verifier-model").arg(model);
    }
    cmd.arg("--dedupe-existing-comments")
        .arg(review_params.dedupe_existing_comments.to_string());

    let _ = &review_params.output;
    cmd.arg("--output").arg("/sandbox-output/report.md");
    if let Some(skill) = &review_params.skill {
        cmd.arg("--with-skill").arg(skill);
    }
    cmd.arg("--persona").arg(review_params.persona.to_string());
    if !review_params.review_lanes.is_empty() {
        cmd.arg("--review-lanes")
            .arg(review_params.review_lanes.join(","));
    }
    if !review_params.review_lane_prompts.is_empty() {
        cmd.arg("--review-lane-prompts-json").arg(
            serde_json::to_string(&review_params.review_lane_prompts)
                .context("Failed to serialize review lane prompts for sandbox child")?,
        );
    }
    if !review_params.review_lane_conditions.is_empty() {
        cmd.arg("--review-lane-conditions-json").arg(
            serde_json::to_string(&review_params.review_lane_conditions)
                .context("Failed to serialize review lane conditions for sandbox child")?,
        );
    }
    cmd.arg("--max-review-lanes")
        .arg(review_params.max_review_lanes.to_string());
    cmd.arg("--review-kind").arg(&review_params.review_kind);
    cmd.arg("--max-turns")
        .arg(review_params.max_turns.to_string());
    if let Some(limit) = review_params.context_limit {
        cmd.arg("--context-limit").arg(limit.to_string());
    }
    if let Some(limit) = review_params.verifier_context_limit {
        cmd.arg("--verifier-context-limit").arg(limit.to_string());
    }
    cmd.arg("--timeout-mins")
        .arg(review_params.timeout_mins.to_string());
    if let Some(minutes) = review_params.lane_timeout_mins {
        cmd.arg("--lane-timeout-mins").arg(minutes.to_string());
    }
    cmd.arg("--db-path").arg(&review_params.db_path);
    cmd.arg("--sandbox-child");
    cmd.arg("--staged-review").arg(SANDBOX_STAGED_REVIEW);
    cmd.arg("--result-json").arg("/sandbox-output/result.json");

    if review_params.force {
        cmd.arg("--force");
    }

    cmd.arg("--max-retries")
        .arg(review_params.max_retries.to_string());
    cmd.arg("--retry-delay-secs")
        .arg(review_params.retry_delay_secs.to_string());
    cmd.arg("--report-mode")
        .arg(review_params.disclose_config.mode.to_string());
    cmd.arg("--verify-findings")
        .arg(review_params.verify_findings.to_string());

    if let Some(sync) = &review_params.disclose_config.sync_repo {
        cmd.arg("--sync-repo").arg(sync);
    }
    if review_params.disclose_config.notify_on_empty {
        cmd.arg("--notify-on-empty").arg("true");
    }
    if let Some(cost) = review_params.max_cost_usd {
        cmd.arg("--max-cost").arg(cost.to_string());
    }
    if let Some(p) = review_params.input_price_per_m {
        cmd.arg("--input-price").arg(p.to_string());
    }
    if let Some(p) = review_params.output_price_per_m {
        cmd.arg("--output-price").arg(p.to_string());
    }

    tracing::info!(
        repo = %review_params.repo,
        pr = %review_params.pr_number,
        rootfs = %runtime_rootfs.display(),
        machine = %machine_name,
        veth_subnet = veth_network.as_ref().map(|network| network.index),
        log = %nspawn_log.display(),
        network = network_mode,
        broker_log = broker.as_ref().map(|broker| broker.log_path().display().to_string()),
        "Launching sandboxed review"
    );

    let log_file = std::fs::File::create(&nspawn_log)
        .with_context(|| format!("Failed to create sandbox log at {}", nspawn_log.display()))?;
    cmd.stdout(Stdio::from(
        log_file
            .try_clone()
            .context("Failed to clone sandbox log file")?,
    ));
    cmd.stderr(Stdio::from(log_file));

    cmd.kill_on_drop(true);
    let mut child = cmd.spawn().context("Failed to spawn systemd-nspawn")?;

    if let Some(network) = &veth_network
        && let Err(error) = configure_sandbox_veth_host(&machine_name, network).await
    {
        let _ = child.kill().await;
        anyhow::bail!(
            "Failed to configure sandbox veth host link for machine {} using subnet 10.64.{}.0/30: {}",
            machine_name,
            network.index,
            error
        );
    }

    let timeout_duration = std::time::Duration::from_secs(crate::review::hard_timeout_secs(
        review_params.timeout_mins,
        review_params.verify_findings,
        review_params.dedupe_existing_comments,
    ));

    let run: Result<()> = tokio::select! {
        status_res = tokio::time::timeout(timeout_duration, child.wait()) => {
            match status_res {
                Ok(Ok(status)) if status.success() => Ok(()),
                Ok(Ok(status)) => {
                    let log_tail = tail_file(&nspawn_log, 40)
                        .unwrap_or_else(|e| format!("failed to read sandbox log: {e}"));
                    Err(anyhow::anyhow!(
                        "Sandboxed review failed with status: {}; log: {}; recent output:\n{}",
                        status,
                        nspawn_log.display(),
                        log_tail
                    ))
                }
                Ok(Err(e)) => Err(anyhow::anyhow!("Sandboxed review child wait error: {}", e)),
                Err(_) => {
                    tracing::warn!(
                        repo = %review_params.repo,
                        pr = review_params.pr_number,
                        timeout_secs = timeout_duration.as_secs(),
                        "Sandboxed review exceeded hard timeout, killing process"
                    );
                    let _ = child.kill().await;
                    Err(anyhow::anyhow!("Sandboxed review timed out"))
                }
            }
        }
        _ = cancel_token.cancelled() => {
            tracing::info!("Cancellation requested, killing sandbox...");
            let _ = child.kill().await;
            Err(anyhow::anyhow!("Sandboxed review cancelled"))
        }
    };
    // A quarantined job fails even if the child succeeded, so none of its
    // artifacts are disclosed.
    if let Some(broker) = broker {
        broker.finish().await?;
    }
    run?;

    let mut completed = read_completed_review(&result_json)?;
    // The child reports what it reviewed; hold it to what the host staged.
    anyhow::ensure!(
        completed.metadata.commit_hash == staging.staged.commit_hash,
        "Sandboxed review reported commit {} but the host staged {}",
        completed.metadata.commit_hash,
        staging.staged.commit_hash
    );
    let structured_path = crate::review::structured_artifact_path_for_report(&report_path);
    let policy_path = crate::review::disclosure_policy_path_for_report(&report_path);
    completed.report_path.clone_from(&report_path);
    completed.metadata.artifacts = crate::state::ArtifactPaths {
        markdown: Some(report_path),
        structured_json: Some(structured_path),
        policy_json: Some(policy_path),
        sandbox_log: Some(nspawn_log.clone()),
    };
    let outcome = ReviewOutcome::load(
        completed,
        crate::execution::ExecutionDiagnostics {
            sandbox_log: Some(nspawn_log),
            executor: "sandbox".to_string(),
        },
    )?;
    let staged = &staging.staged.pr_context;
    let reported = &outcome.policy.pr_context;
    anyhow::ensure!(
        reported.head_commit == staged.head_commit && reported.base_commit == staged.base_commit,
        "Sandboxed review disclosure policy does not match the staged PR commits"
    );
    drop(staging);
    Ok(outcome)
}

/// Where the staged review inputs appear inside the sandbox.
const SANDBOX_STAGED_REVIEW: &str = "/fiach-input/review.json";
const SANDBOX_GH_CONFIG_DIR: &str = "/fiach-input/gh";

/// A workspace the host cloned into the sandbox rootfs, kept alive until the
/// review finishes.
struct StagedSandboxReview {
    _workspace: crate::workspace::PreparedWorkspace,
    staged: crate::workspace::StagedReview,
}

/// Clones the PR and fetches everything the child would otherwise read from
/// GitHub into the runtime rootfs. Staging lives under `/review`, not `/tmp`,
/// so it is not hidden by a tmpfs the container may mount there.
async fn stage_sandbox_review(
    review_params: &ReviewParams,
    runtime_rootfs: &Path,
) -> Result<StagedSandboxReview> {
    let context_group = review_params.context_groups.get(&review_params.repo);
    let workspace = crate::workspace::prepare(
        &review_params.repo,
        review_params.pr_number,
        Some(&runtime_rootfs.join("review")),
        context_group,
    )
    .await?;
    let pr_details = if review_params.skill.is_none() {
        crate::workspace::fetch_pr_details(&review_params.repo, review_params.pr_number)
            .await
            .inspect_err(|error| {
                tracing::warn!(error = %error, "Could not stage PR details for skill discovery")
            })
            .ok()
    } else {
        None
    };
    let existing_comments = if review_params.dedupe_existing_comments
        && workspace.pr_context.comments_allowed()
    {
        crate::review::fetch_existing_pr_comments(&review_params.repo, review_params.pr_number)
                .await
                .inspect_err(|error| {
                    tracing::warn!(error = %error, "Could not stage PR discussion for deduplication")
                })
                .ok()
    } else {
        None
    };
    let relative = workspace
        .path
        .strip_prefix(runtime_rootfs)
        .context("Staged workspace is outside the sandbox rootfs")?;
    let staged = crate::workspace::StagedReview {
        workspace: Path::new("/").join(relative),
        commit_hash: workspace.commit_hash.clone(),
        base_commit: workspace.base_commit.clone(),
        pr_context: workspace.pr_context.clone(),
        pr_details,
        existing_comments,
        prior_findings: crate::ledger::prior_findings_for_review(
            &review_params.db_path,
            crate::forge::client(&review_params.repo)?.adapter(),
            &review_params.repo,
            review_params.pr_number,
            &review_params.review_kind,
        )
        .await,
    };
    let input = sandbox_host_path(runtime_rootfs, SANDBOX_STAGED_REVIEW);
    if let Some(parent) = input.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&input, serde_json::to_vec(&staged)?)
        .await
        .with_context(|| format!("Failed to write staged review {}", input.display()))?;
    Ok(StagedSandboxReview {
        _workspace: workspace,
        staged,
    })
}

/// Writes a `gh` config whose token is a canary, so an agent that goes
/// looking for GitHub credentials finds one the broker recognizes.
async fn plant_github_canary(runtime_rootfs: &Path, canary: &str) -> Result<()> {
    let dir = sandbox_host_path(runtime_rootfs, SANDBOX_GH_CONFIG_DIR);
    tokio::fs::create_dir_all(&dir).await?;
    let hosts = GH_HOSTS_TEMPLATE.replace("{token}", canary);
    tokio::fs::write(dir.join("hosts.yml"), hosts)
        .await
        .context("Failed to plant sandbox gh config")
}

const GH_HOSTS_TEMPLATE: &str = r#"github.com:
    oauth_token: {token}
    user: fiach-review
    git_protocol: https
"#;

fn sandbox_host_path(runtime_rootfs: &Path, sandbox_path: &str) -> PathBuf {
    runtime_rootfs.join(sandbox_path.trim_start_matches('/'))
}

/// Host-only broker state next to the sandbox run directory. The run
/// directory itself is writable by the sandbox, so the broker's sockets and
/// request log live outside it.
fn broker_state_dir(run_dir: &Path) -> PathBuf {
    let mut dir = run_dir.as_os_str().to_owned();
    dir.push(".broker");
    PathBuf::from(dir)
}

/// Starts the model broker for a sandboxed review with routes for the finder
/// and verifier models, and Jev when a TypeSafe key is configured. Returns
/// `None` when no model the review uses has a broker route.
async fn start_review_broker(
    review_params: &ReviewParams,
    state_dir: &Path,
    github_canary: &str,
    provider_circuit: &crate::broker::CircuitBreaker,
) -> Result<Option<crate::broker::SandboxBroker>> {
    use crate::broker::{Canary, Credential, Pricing, Provider, SandboxBroker, routes_for};

    let mut models = vec![(
        review_params.provider.as_str(),
        review_params.model.as_str(),
        review_params.input_price_per_m,
        review_params.output_price_per_m,
    )];
    if review_params.verify_findings {
        models.push((
            review_params
                .verifier_provider
                .as_deref()
                .unwrap_or(&review_params.provider),
            review_params
                .verifier_model
                .as_deref()
                .unwrap_or(&review_params.model),
            None,
            None,
        ));
    }
    let mut uses = Vec::new();
    for (provider_name, model, input, output) in models {
        let Some(provider) = Provider::supported(provider_name) else {
            continue;
        };
        let (input, output) =
            crate::review::resolve_price_overrides(provider_name, model, input, output).await;
        let pricing = input
            .zip(output)
            .map(|(input_per_m, output_per_m)| Pricing {
                input_per_m,
                output_per_m,
            });
        uses.push((provider, model.to_owned(), pricing));
    }
    if std::env::var("TYPESAFE_API_KEY").is_ok_and(|key| !key.trim().is_empty()) {
        uses.push((
            Provider::TypeSafe,
            crate::jev::MODEL.to_owned(),
            Some(Pricing {
                input_per_m: crate::jev::INPUT_PRICE_PER_MILLION,
                output_per_m: 0.0,
            }),
        ));
    }
    if uses.is_empty() {
        return Ok(None);
    }
    SandboxBroker::start(
        state_dir,
        routes_for(uses)?,
        review_params.max_cost_usd,
        vec![Canary {
            label: "planted GitHub token".to_owned(),
            value: Credential::new(github_canary),
        }],
        Some(provider_circuit.clone()),
    )
    .await
    .map(Some)
}

struct RuntimeRootfsGuard {
    path: PathBuf,
}

impl RuntimeRootfsGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for RuntimeRootfsGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            tracing::debug!(path = %self.path.display(), "Removing sandbox runtime rootfs");
            if let Err(error) = std::fs::remove_dir_all(&self.path) {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %error,
                    "Failed to remove sandbox runtime rootfs"
                );
            }
        }
    }
}

async fn prepare_runtime_rootfs(source_rootfs: &Path, run_dir: &Path) -> Result<PathBuf> {
    let runtime_rootfs = run_dir.join("rootfs");

    if runtime_rootfs.exists() {
        tokio::fs::remove_dir_all(&runtime_rootfs)
            .await
            .with_context(|| {
                format!(
                    "Failed to remove stale sandbox runtime rootfs at {}",
                    runtime_rootfs.display()
                )
            })?;
    }

    tracing::debug!(
        source = %source_rootfs.display(),
        destination = %runtime_rootfs.display(),
        "Materializing writable sandbox rootfs"
    );

    let output = Command::new("cp")
        .args(["-a"])
        .arg(source_rootfs)
        .arg(&runtime_rootfs)
        .output_with_timeout("materializing the sandbox rootfs", LONG_COMMAND_TIMEOUT)
        .await
        .context("Failed to spawn rootfs copy command")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to copy sandbox rootfs: {stderr}");
    }

    for dir in ["tmp", "run", "var/tmp"] {
        let path = runtime_rootfs.join(dir);
        tokio::fs::create_dir_all(&path).await.with_context(|| {
            format!(
                "Failed to create runtime rootfs directory at {}",
                path.display()
            )
        })?;
    }

    Ok(runtime_rootfs)
}

fn sandbox_run_dir(
    base_out_dir: Option<&Path>,
    repo: &str,
    pr_number: u64,
    review_kind: &str,
) -> Result<PathBuf> {
    let base_dir = match base_out_dir {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir()
            .context("Failed to get current working directory")?
            .join("reports"),
    };
    let safe_repo = repo.replace('/', "_");
    let run_name = if review_kind == crate::state::DEFAULT_REVIEW_KIND {
        format!("{}_PR{}", safe_repo, pr_number)
    } else {
        format!("{}_PR{}_{}", safe_repo, pr_number, review_kind)
    };
    Ok(base_dir.join("runs").join(run_name))
}

fn sandbox_machine_name_for_run(repo: &str, pr_number: u64, review_kind: &str) -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
        ^ u128::from(std::process::id());

    sandbox_machine_name((repo, pr_number, review_kind, nonce))
}

/// Leave room for nspawn's `ve-` prefix within Linux's 15-byte interface limit.
pub(crate) fn sandbox_machine_name(seed: impl Hash) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    seed.hash(&mut hasher);

    format!("fiach-{}", base36_suffix(hasher.finish(), 6))
}

fn base36_suffix(mut value: u64, width: usize) -> String {
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut chars = vec!['0'; width];

    for index in (0..width).rev() {
        chars[index] = ALPHABET[(value % 36) as usize] as char;
        value /= 36;
    }

    chars.into_iter().collect()
}

fn read_completed_review(path: &Path) -> Result<CompletedReview> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("Failed to read sandbox result JSON at {}", path.display()))?;
    serde_json::from_slice(&bytes).context("Failed to parse sandbox result JSON")
}

fn tail_file(path: &Path, max_lines: usize) -> Result<String> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("Failed to open log file at {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut lines = VecDeque::with_capacity(max_lines);

    for line in reader.lines() {
        let line =
            line.with_context(|| format!("Failed to read log file at {}", path.display()))?;
        if max_lines == 0 {
            continue;
        }
        if lines.len() == max_lines {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    if lines.is_empty() {
        Ok("<sandbox log was empty>".to_string())
    } else {
        Ok(lines.into_iter().collect::<Vec<_>>().join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_probes_cover_verifier_overrides_and_deduplicate() {
        let finder = ("openrouter".to_owned(), "finder".to_owned());
        assert_eq!(
            provider_probe_targets("openrouter", "finder", None, None, true),
            vec![finder.clone()]
        );
        assert_eq!(
            provider_probe_targets(
                "openrouter",
                "finder",
                Some("openai"),
                Some("verifier"),
                false
            ),
            vec![finder.clone()]
        );
        assert_eq!(
            provider_probe_targets(
                "openrouter",
                "finder",
                Some("openai"),
                Some("verifier"),
                true
            ),
            vec![finder.clone(), ("openai".into(), "verifier".into())]
        );
        assert_eq!(
            provider_probe_targets("openrouter", "finder", None, Some("verifier"), true),
            vec![finder.clone(), ("openrouter".into(), "verifier".into())]
        );
        assert_eq!(
            provider_probe_targets("openrouter", "finder", Some("openai"), None, true),
            vec![finder, ("openai".into(), "finder".into())]
        );
    }

    fn poll_request(pr: u64) -> ReviewRequest<DaemonWork> {
        let repo = if pr <= 11 {
            "owner/first"
        } else {
            "owner/second"
        }
        .to_string();
        let job = ReviewJob {
            pr: PullRequest {
                number: pr,
                head_ref_oid: format!("head-{pr}"),
                head_ref_name: "feature".to_string(),
                author_association: "MEMBER".to_string(),
                title: format!("PR {pr}"),
            },
            persona: crate::persona::PersonaSource::BuiltinSecurity,
            review_kind: "security".to_string(),
        };
        ReviewRequest {
            poll_eligible: None,
            is_retry: false,
            target: ReviewTarget {
                repository: repo.clone(),
                pr_number: pr,
                commit_hash: job.pr.head_ref_oid.clone(),
                review_kind: job.review_kind.clone(),
            },
            payload: DaemonWork::Poll {
                repo,
                job,
                honor_mention_trigger: true,
            },
        }
    }

    #[test]
    fn discovery_keeps_rejected_heads_visible_without_queueing_them() {
        let mut batch = DiscoveryBatch::default();
        let mut add = |pr, decision| {
            let DaemonWork::Poll { repo, job, .. } = poll_request(pr).payload else {
                unreachable!()
            };
            batch.add(&repo, job, decision);
        };
        add(1, Err(PrProcessStatus::Skipped));
        add(
            2,
            Err(PrProcessStatus::Failed(ExecutionFailure::classify(
                "discovery",
                &anyhow::anyhow!("timeout"),
            ))),
        );
        add(3, Ok(crate::state::ReviewDecision::RetryFailed));
        assert_eq!(batch.observed.len(), 3);
        assert_eq!(batch.requests.len(), 2);
        assert_eq!(batch.requests[0].target.pr_number, 2);
        assert_eq!(batch.requests[0].poll_eligible, Some(false));
        assert_eq!(batch.requests[1].poll_eligible, Some(true));
        assert!(batch.requests[1].is_retry);
    }

    #[tokio::test]
    async fn generated_review_requests_survive_queue_recreation_and_track_each_commit() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("reviews.redb");
        let calls = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let done = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let handler = {
            let calls = calls.clone();
            let done = done.clone();
            let db_path = db_path.clone();
            std::sync::Arc::new(
                move |work: DaemonWork,
                      _: CancellationToken|
                      -> BoxFuture<'static, Result<ExecutionStatus>> {
                    let (calls, done, db_path) = (calls.clone(), done.clone(), db_path.clone());
                    Box::pin(async move {
                        let DaemonWork::Generated { repo, job } = work else {
                            anyhow::bail!("Expected generated review");
                        };
                        calls.lock().await.push(job.pr.head_ref_oid.clone());
                        let metadata = serde_json::from_value(serde_json::json!({
                            "repository": repo, "pr_number": job.pr.number, "review_kind": job.review_kind,
                            "commit_hash": job.pr.head_ref_oid, "model": "test", "timestamp": 1,
                            "findings_count": 0, "status": "none", "severity": "none", "pr_classification": "bug",
                            "duration_secs": 0, "input_tokens": 0, "output_tokens": 0, "total_tokens": 0
                        }))?;
                        crate::state::mark_reviewed(&db_path, &repo, job.pr.number, &metadata)?;
                        done.add_permits(1);
                        Ok(ExecutionStatus::Completed)
                    })
                },
            )
        };
        let cancel = CancellationToken::new();
        let scheduler = crate::scheduler::start(1, cancel.clone(), handler);
        let queue = GeneratedReviewQueue {
            scheduler,
            db_path,
            personas: vec![crate::persona::PersonaSource::BuiltinSecurity],
            use_persona_kind: false,
        };
        let mut pr = PullRequestSummary {
            number: 9,
            head_ref_oid: "first".into(),
            head_ref_name: "fiach/issue-1".into(),
            author_association: String::new(),
            title: "Issue fix".into(),
        };
        assert!(!queue.submit("owner/repo", &pr).await.unwrap());
        tokio::time::timeout(Duration::from_secs(10), done.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        // Recreating the dispatcher consults durable review state, not an in-memory receipt.
        let restarted = queue.clone();
        assert!(restarted.submit("owner/repo", &pr).await.unwrap());
        pr.head_ref_oid = "second".into();
        assert!(!restarted.submit("owner/repo", &pr).await.unwrap());
        tokio::time::timeout(Duration::from_secs(10), done.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        assert!(restarted.submit("owner/repo", &pr).await.unwrap());
        assert_eq!(*calls.lock().await, vec!["first", "second"]);
        cancel.cancel();
    }

    #[test]
    fn pending_polls_refresh_payloads_and_remove_stale_targets() {
        let mut pending = PendingPollReviews::default();
        pending.refresh(vec![poll_request(2), poll_request(3), poll_request(4)]);
        let mut updated = poll_request(2);
        if let DaemonWork::Poll { job, .. } = &mut updated.payload {
            job.pr.title = "Updated title".to_string();
        }
        let mut new_head = poll_request(4);
        new_head.target.commit_hash = "new-head".to_string();
        if let DaemonWork::Poll { job, .. } = &mut new_head.payload {
            job.pr.head_ref_oid = "new-head".to_string();
        }
        let mut other_persona = poll_request(2);
        other_persona.target.review_kind = "other-persona".to_string();
        if let DaemonWork::Poll { job, .. } = &mut other_persona.payload {
            job.review_kind = "other-persona".to_string();
        }
        pending.refresh(vec![
            poll_request(1),
            updated.clone(),
            new_head.clone(),
            updated,
            other_persona.clone(),
        ]);

        let targets: Vec<_> = pending.requests.iter().map(|r| r.target.clone()).collect();
        assert_eq!(
            targets,
            vec![
                poll_request(2).target,
                poll_request(1).target,
                new_head.target,
                other_persona.target,
            ]
        );
        let DaemonWork::Poll { job, .. } = &pending.requests[0].payload else {
            panic!("expected poll work");
        };
        assert_eq!(job.pr.title, "Updated title");
    }

    #[tokio::test]
    async fn full_queue_resumes_deferred_polls_before_repeating_skipped_prs() {
        let cancel = CancellationToken::new();
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let (processed, mut received) = tokio::sync::mpsc::unbounded_channel();
        let handler = {
            let gate = gate.clone();
            std::sync::Arc::new(move |work: DaemonWork, _: CancellationToken| {
                let gate = gate.clone();
                let processed = processed.clone();
                Box::pin(async move {
                    gate.acquire().await.unwrap().forget();
                    let DaemonWork::Poll { job, .. } = work else {
                        panic!("expected poll work");
                    };
                    processed.send(job.pr.number).unwrap();
                    Ok(ExecutionStatus::Skipped)
                }) as BoxFuture<'static, Result<ExecutionStatus>>
            })
        };
        let scheduler = crate::scheduler::start(1, cancel.clone(), handler);
        let mut pending = PendingPollReviews::default();
        pending.refresh((1..=22).map(poll_request).collect());
        assert_eq!(
            pending.submit(&scheduler, &cancel).await,
            Err(SubmitError::Full)
        );
        // One running job plus the scheduler's sixteen queue slots.
        assert_eq!(pending.requests.front().unwrap().target.pr_number, 18);
        gate.add_permits(17);
        tokio::time::timeout(Duration::from_secs(5), async {
            for expected in 1..=17 {
                assert_eq!(received.recv().await.unwrap(), expected);
            }
            while scheduler.stats().await.skipped != 17 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        pending.refresh((1..=22).map(poll_request).collect());
        assert_eq!(
            pending.submit(&scheduler, &cancel).await,
            Err(SubmitError::Full)
        );
        gate.add_permits(17);
        tokio::time::timeout(Duration::from_secs(5), async {
            for expected in (18..=22).chain(1..=12) {
                assert_eq!(received.recv().await.unwrap(), expected);
            }
            while scheduler.stats().await.skipped != 34 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(pending.submit(&scheduler, &cancel).await, Ok(()));
        assert!(pending.requests.is_empty());
        gate.add_permits(5);
        tokio::time::timeout(Duration::from_secs(5), async {
            for expected in 13..=17 {
                assert_eq!(received.recv().await.unwrap(), expected);
            }
        })
        .await
        .unwrap();
        cancel.cancel();
    }

    #[tokio::test]
    async fn poll_submitter_refills_without_another_discovery() {
        let cancel = CancellationToken::new();
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let (processed, mut received) = tokio::sync::mpsc::unbounded_channel();
        let handler = {
            let gate = gate.clone();
            std::sync::Arc::new(move |work: DaemonWork, _: CancellationToken| {
                let gate = gate.clone();
                let processed = processed.clone();
                Box::pin(async move {
                    gate.acquire().await.unwrap().forget();
                    let DaemonWork::Poll { job, .. } = work else {
                        panic!("expected poll work");
                    };
                    processed.send(job.pr.number).unwrap();
                    Ok(ExecutionStatus::Skipped)
                }) as BoxFuture<'static, Result<ExecutionStatus>>
            })
        };
        let scheduler = crate::scheduler::start(1, cancel.clone(), handler);
        let (discovered, discoveries) = tokio::sync::watch::channel(DiscoveryBatch::default());
        let submitter = {
            let scheduler = scheduler.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                PendingPollReviews::default()
                    .run(&scheduler, &cancel, discoveries)
                    .await
            })
        };

        let batch = |range: std::ops::RangeInclusive<u64>| {
            let requests: Vec<_> = range
                .map(poll_request)
                .map(|mut r| {
                    r.poll_eligible = Some(true);
                    r
                })
                .collect();
            DiscoveryBatch {
                completed_repos: requests
                    .iter()
                    .map(|r| r.target.repository.clone())
                    .collect(),
                observed: requests.iter().map(|r| r.target.clone()).collect(),
                requests,
            }
        };
        discovered.send(batch(1..=22)).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while scheduler.stats().await.queued != 16 {
                tokio::task::yield_now().await;
            }
            let (poll, jobs) = scheduler.backlog().await;
            assert_eq!(poll.deferred.len(), 5);
            assert_eq!(jobs.len(), 17);
            assert!(
                jobs.iter().all(|job| job.poll_eligible == Some(true)
                    && !poll.deferred.contains_key(&job.target))
            );
            assert_eq!(poll.candidates.len(), 22);
            // Free one worker at a time. All 22 must run from this one discovery,
            // even though the scheduler can initially accept only 17.
            for expected in 1..=22 {
                gate.add_permits(1);
                assert_eq!(received.recv().await.unwrap(), expected);
            }
            while scheduler.stats().await.skipped != 22 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(scheduler.stats().await.total, 22);

        // New discoveries still wake an idle submitter, and cancellation stops
        // it promptly even when the scheduler is full again.
        discovered.send(batch(23..=44)).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while scheduler.stats().await.queued != 16 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), submitter)
                .await
                .unwrap()
                .unwrap(),
            Err(SubmitError::Closed)
        );
    }

    #[tokio::test]
    async fn pending_polls_stop_on_cancellation_or_closed_scheduler() {
        let cancel = CancellationToken::new();
        let handler = std::sync::Arc::new(|_: DaemonWork, _: CancellationToken| {
            Box::pin(async { Ok(ExecutionStatus::Skipped) })
                as BoxFuture<'static, Result<ExecutionStatus>>
        });
        let scheduler = crate::scheduler::start(1, cancel.clone(), handler);
        let mut pending = PendingPollReviews::default();
        pending.refresh(vec![poll_request(1)]);
        cancel.cancel();
        assert_eq!(
            pending.submit(&scheduler, &cancel).await,
            Err(SubmitError::Closed)
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while scheduler.stats().await.accepting {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            pending.submit(&scheduler, &CancellationToken::new()).await,
            Err(SubmitError::Closed)
        );
        assert_eq!(pending.requests.len(), 1);
        assert_eq!(scheduler.stats().await.total, 0);
    }

    #[tokio::test]
    async fn failed_discovery_preserves_backlog_and_freshness_per_repo() {
        let cancel = CancellationToken::new();
        let (pause_tx, pause_rx) = tokio::sync::watch::channel(true);
        let handler = std::sync::Arc::new(|_: DaemonWork, _: CancellationToken| {
            Box::pin(async { Ok(ExecutionStatus::Skipped) })
                as BoxFuture<'static, Result<ExecutionStatus>>
        });
        let scheduler = crate::scheduler::start_gated(1, cancel.clone(), handler, Some(pause_rx));
        let mut pending = PendingPollReviews::default();

        // PRs 1..=11 belong to "owner/first", PRs 12..=20 belong to "owner/second".
        let make_req = |pr: u64| {
            let mut req = poll_request(pr);
            req.poll_eligible = Some(true);
            req
        };
        let initial_requests: Vec<_> = (1..=20).map(make_req).collect();
        let initial_batch = DiscoveryBatch {
            completed_repos: HashSet::from(["owner/first".to_string(), "owner/second".to_string()]),
            observed: initial_requests.iter().map(|r| r.target.clone()).collect(),
            requests: initial_requests,
        };
        pending.apply_batch(&scheduler, initial_batch, 100).await;
        // Scheduler capacity is 16 while paused, so PRs 1..=16 are queued and 17..=20 stay deferred.
        assert_eq!(
            pending.submit(&scheduler, &cancel).await,
            Err(SubmitError::Full)
        );
        let (poll, _) = scheduler.backlog().await;
        assert_eq!(poll.refreshed_at, Some(100));
        assert_eq!(poll.deferred.len(), 4);
        assert_eq!(poll.candidates.len(), 20);

        // Total failure: no repository completed discovery -> preserve everything and keep refreshed_at.
        pending
            .apply_batch(&scheduler, DiscoveryBatch::default(), 200)
            .await;
        let (poll, _) = scheduler.backlog().await;
        assert_eq!(poll.refreshed_at, Some(100));
        assert_eq!(poll.deferred.len(), 4);
        assert_eq!(poll.candidates.len(), 20);
        assert_eq!(poll.observed.len(), 20);

        // Partial failure: "owner/first" succeeds with only PR 1 remaining,
        // while "owner/second" fails discovery -> retire owner/first PRs 2..=11,
        // preserve all owner/second queued + deferred + observed entries, and advance refreshed_at.
        let pr1 = make_req(1);
        let partial_batch = DiscoveryBatch {
            completed_repos: HashSet::from(["owner/first".to_string()]),
            observed: HashSet::from([pr1.target.clone()]),
            requests: vec![pr1.clone()],
        };
        pending.apply_batch(&scheduler, partial_batch, 300).await;
        let (poll, _) = scheduler.backlog().await;
        assert_eq!(poll.refreshed_at, Some(300));
        // owner/first: only PR 1 remains in observed and candidates.
        assert!(poll.observed.contains(&pr1.target));
        assert!(!poll.observed.contains(&poll_request(2).target));
        assert!(poll.candidates.contains_key(&pr1.target));
        assert!(!poll.candidates.contains_key(&poll_request(2).target));
        // owner/second: queued (12..=16) and deferred (17..=20) are all preserved.
        for pr in 12..=20 {
            let target = poll_request(pr).target;
            assert!(poll.observed.contains(&target), "observed missing PR {pr}");
            assert!(
                poll.candidates.contains_key(&target),
                "candidates missing PR {pr}"
            );
        }
        for pr in 17..=20 {
            assert!(
                poll.deferred.contains_key(&poll_request(pr).target),
                "deferred missing PR {pr}"
            );
        }

        drop(pause_tx);
        cancel.cancel();
    }

    #[test]
    fn runtime_rootfs_guard_removes_materialized_root() {
        let temp = tempfile::tempdir().unwrap();
        let runtime_rootfs = temp.path().join("rootfs");
        std::fs::create_dir(&runtime_rootfs).unwrap();

        {
            let _guard = RuntimeRootfsGuard::new(runtime_rootfs.clone());
            assert!(runtime_rootfs.exists());
        }

        assert!(!runtime_rootfs.exists());
    }

    #[test]
    fn author_association_filter_is_case_insensitive() {
        let allowed = vec!["COLLABORATOR".to_string(), "MEMBER".to_string()];

        assert!(is_allowed_author_association("collaborator", &allowed));
        assert!(is_allowed_author_association("MEMBER", &allowed));
        assert!(!is_allowed_author_association("FIRST_TIMER", &allowed));
    }

    #[test]
    fn review_jobs_can_preserve_a_lone_security_persona_kind() {
        let prs = vec![PullRequest {
            number: 7,
            head_ref_oid: "head".to_string(),
            head_ref_name: "security-fix".to_string(),
            author_association: "MEMBER".to_string(),
            title: "Harden token validation".to_string(),
        }];

        let jobs = review_jobs(
            &[crate::persona::PersonaSource::BuiltinSecurity],
            &prs,
            true,
        );

        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].review_kind, "security");
    }

    #[test]
    fn sandbox_machine_name_is_short_and_veth_safe() {
        let name = sandbox_machine_name(("owner/repo", 42, "security", 123_u128));
        let host_interface_name = sandbox_host_interface_name(&name);

        assert!(name.starts_with("fiach-"));
        assert_eq!(name.len(), 12);
        assert_eq!(host_interface_name.len(), 15);
        assert!(
            name.chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        );
    }

    #[test]
    fn sandbox_machine_name_varies_by_nonce() {
        assert_ne!(
            sandbox_machine_name(("owner/repo", 42, "security", 123_u128)),
            sandbox_machine_name(("owner/repo", 42, "security", 124_u128))
        );
    }

    #[test]
    fn sandbox_veth_start_index_is_stable_and_in_pool() {
        let first = sandbox_veth_start_index("fiach-test01");
        let second = sandbox_veth_start_index("fiach-test01");

        assert_eq!(first, second);
        assert!((VETH_SUBNET_MIN_INDEX..=VETH_SUBNET_MAX_INDEX).contains(&first));
    }

    #[test]
    fn sandbox_veth_index_probes_to_avoid_active_collision() {
        let machine_name = "fiach-collide";
        let first = sandbox_veth_start_index(machine_name);
        let mut active = HashSet::from([first]);

        let second = reserve_sandbox_veth_index(machine_name, &mut active).unwrap();

        assert_ne!(first, second);
        assert!(active.contains(&first));
        assert!(active.contains(&second));
        assert!((VETH_SUBNET_MIN_INDEX..=VETH_SUBNET_MAX_INDEX).contains(&second));
    }

    #[test]
    fn sandbox_veth_reservation_formats_host_and_guest_addresses() {
        let reservation = SandboxVethReservation { index: 42 };

        assert_eq!(reservation.host_gateway(), "10.64.42.1");
        assert_eq!(reservation.host_cidr(), "10.64.42.1/30");
        assert_eq!(reservation.guest_cidr(), "10.64.42.2/30");
    }

    #[test]
    fn sandbox_veth_index_reports_pool_exhaustion() {
        let mut active: HashSet<u8> = (VETH_SUBNET_MIN_INDEX..=VETH_SUBNET_MAX_INDEX).collect();

        let error = reserve_sandbox_veth_index("fiach-full", &mut active).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("No sandbox veth subnets are available")
        );
    }

    #[test]
    fn sandbox_veth_worker_capacity_rejects_unbounded_or_too_large() {
        assert!(validate_veth_worker_capacity(1).is_ok());
        assert!(validate_veth_worker_capacity(254).is_ok());
        assert!(validate_veth_worker_capacity(0).is_err());
        assert!(validate_veth_worker_capacity(255).is_err());
    }

    #[test]
    fn tail_file_returns_recent_lines() {
        let temp = tempfile::tempdir().unwrap();
        let log_path = temp.path().join("nspawn.log");
        std::fs::write(&log_path, "one\ntwo\nthree\nfour\n").unwrap();

        assert_eq!(tail_file(&log_path, 2).unwrap(), "three\nfour");
    }

    #[test]
    fn pr_search_query_can_omit_updated_filter() {
        assert_eq!(
            pr_search_query("open", false, 120, None, None),
            "state:open"
        );
        assert_eq!(
            pr_search_query("open", false, 120, Some(true), None),
            "state:open"
        );
        assert_eq!(
            pr_search_query("open", false, 120, Some(false), None),
            "state:open draft:false"
        );
    }

    #[test]
    fn pr_search_query_includes_updated_filter_when_configured() {
        let query = pr_search_query("open", true, 120, Some(false), None);

        assert!(query.starts_with("state:open updated:>="));
        assert!(query.ends_with(" draft:false"));
    }

    #[test]
    fn pr_search_query_omits_state_filter_for_all() {
        assert_eq!(pr_search_query("all", false, 120, None, None), "");
        assert_eq!(pr_search_query("all", false, 120, Some(true), None), "");
        assert_eq!(
            pr_search_query("all", false, 120, Some(false), None),
            "draft:false"
        );
    }

    fn mention_source(
        login: &str,
        association: &str,
        body: &str,
        created_at: &str,
    ) -> MentionSource {
        MentionSource {
            id: Some(format!("IC_{login}")),
            author: Some(MentionAuthor {
                login: login.to_string(),
            }),
            author_association: association.to_string(),
            body: body.to_string(),
            created_at: Some(created_at.to_string()),
            submitted_at: None,
        }
    }

    #[test]
    fn fix_commands_do_not_start_a_parallel_review_of_the_old_head() {
        let details: PrMentionDetails = serde_json::from_value(serde_json::json!({
            "body": "", "comments": [{
                "id": "IC_1", "author": {"login": "maintainer"}, "authorAssociation": "MEMBER",
                "body": "@fiach-bot fix", "createdAt": "2026-01-01T00:00:00Z"
            }], "reviews": []
        }))
        .unwrap();
        assert!(
            latest_valid_mention(&details, "NONE", "fiach-bot", &["maintainer".into()], &[])
                .is_none()
        );
    }

    #[test]
    fn mention_matches_respects_word_boundaries() {
        assert!(mention_matches("please review @fiach-bot", "fiach-bot"));
        assert!(mention_matches("@FIACH-BOT take a look", "fiach-bot"));
        assert!(mention_matches("@fiach-bot, thanks", "@fiach-bot"));
        assert!(!mention_matches("mail me at a@fiach-bot", "fiach-bot"));
        assert!(!mention_matches("@fiach-bot2 is someone else", "fiach-bot"));
        assert!(!mention_matches("@fiach-botanic", "fiach-bot"));
        assert!(!mention_matches("no mention here", "fiach-bot"));
    }

    #[test]
    fn mentioner_allowlist_prefers_explicit_users_over_associations() {
        let users = vec!["Lead-Maintainer".to_string()];
        let associations = vec!["MEMBER".to_string()];

        assert!(is_allowed_mentioner(
            "lead-maintainer",
            "NONE",
            &users,
            &associations
        ));
        assert!(!is_allowed_mentioner(
            "drive-by",
            "MEMBER",
            &users,
            &associations
        ));
        assert!(is_allowed_mentioner("anyone", "member", &[], &associations));
        assert!(!is_allowed_mentioner("anyone", "NONE", &[], &associations));
    }

    #[test]
    fn latest_valid_mention_uses_newest_allowlisted_mention() {
        let details = PrMentionDetails {
            author: Some(MentionAuthor {
                login: "new-contributor".to_string(),
            }),
            body: "cc @fiach-bot".to_string(),
            created_at: Some("2026-01-01T00:00:00Z".to_string()),
            comments: vec![
                mention_source(
                    "drive-by",
                    "NONE",
                    "@fiach-bot review",
                    "2026-01-03T00:00:00Z",
                ),
                mention_source(
                    "maintainer",
                    "MEMBER",
                    "@fiach-bot review",
                    "2026-01-02T00:00:00Z",
                ),
            ],
            reviews: vec![],
        };
        let associations = vec!["MEMBER".to_string()];

        // PR author (NONE) and drive-by commenter are not allowlisted; only the
        // maintainer's mention counts, and it carries the comment node id.
        let mention =
            latest_valid_mention(&details, "NONE", "fiach-bot", &[], &associations).unwrap();
        assert_eq!(
            Some(mention.timestamp),
            parse_rfc3339_unix("2026-01-02T00:00:00Z")
        );
        assert_eq!(mention.subject_node_id.as_deref(), Some("IC_maintainer"));

        let none = latest_valid_mention(&details, "NONE", "other-bot", &[], &associations);
        assert_eq!(none, None);
    }

    #[test]
    fn latest_valid_mention_in_pr_body_has_no_node_id() {
        let details = PrMentionDetails {
            author: Some(MentionAuthor {
                login: "maintainer".to_string(),
            }),
            body: "cc @fiach-bot".to_string(),
            created_at: Some("2026-01-01T00:00:00Z".to_string()),
            comments: vec![],
            reviews: vec![],
        };
        let associations = vec!["MEMBER".to_string()];

        let mention =
            latest_valid_mention(&details, "MEMBER", "fiach-bot", &[], &associations).unwrap();
        assert_eq!(mention.subject_node_id, None);
    }

    #[test]
    fn trusted_mentions_override_backport_exclusion() {
        let mention = ValidMention {
            timestamp: 200,
            subject_node_id: Some("IC_maintainer".to_string()),
        };
        for (branch, title, backport) in [
            ("feature", "Fix issue", false),
            ("backport-2482-to-v0.17.x", "Fix issue", true),
            ("feature", "[Backport v0.17.x] Fix issue", true),
            (
                "backport-2482-to-v0.17.x",
                "[Backport v0.17.x] Fix issue",
                true,
            ),
        ] {
            let pr = PullRequest {
                number: 2496,
                head_ref_oid: "head".to_string(),
                head_ref_name: branch.to_string(),
                author_association: "MEMBER".to_string(),
                title: title.to_string(),
            };
            assert_eq!(should_skip_backport(&pr, None), backport);
            assert!(!should_skip_backport(&pr, Some(&mention)));
        }
    }

    #[test]
    fn mention_trigger_is_one_shot() {
        use crate::state::ReviewDecision::*;

        let completed_at = |ts| MentionState {
            last_attempt_ts: Some(ts),
            answered_mention_ts: Some(ts),
        };
        // Never reviewed: any valid mention triggers.
        assert_eq!(
            apply_mention_trigger(FirstReview, 100, MentionState::default()),
            FirstReview
        );
        // Re-mentioned after a completed same-commit review: run again.
        assert_eq!(
            apply_mention_trigger(Skip, 200, completed_at(100)),
            ReReview
        );
        // Stale mention on an already-reviewed commit: stay skipped.
        assert_eq!(apply_mention_trigger(Skip, 100, completed_at(200)), Skip);
        // New commit but no fresh mention: do not auto re-review.
        assert_eq!(
            apply_mention_trigger(ReReview, 100, completed_at(200)),
            Skip
        );
        // New commit and fresh mention: review.
        assert_eq!(
            apply_mention_trigger(ReReview, 300, completed_at(200)),
            ReReview
        );
    }

    #[test]
    fn failed_attempts_keep_mentions_pending() {
        use crate::state::ReviewDecision::*;

        // Mention at 150 answered by nothing yet; last attempt failed at 200.
        let failed = MentionState {
            last_attempt_ts: Some(200),
            answered_mention_ts: Some(50),
        };
        // A mention newer than the failed attempt resets the retry budget.
        assert_eq!(apply_mention_trigger(RetryFailed, 300, failed), ReReview);
        assert_eq!(apply_mention_trigger(Skip, 300, failed), ReReview);
        // Same head without a new mention: bounded retries still apply.
        assert_eq!(apply_mention_trigger(RetryFailed, 150, failed), RetryFailed);
        assert_eq!(apply_mention_trigger(Skip, 150, failed), Skip);
        // New head: the unanswered mention carries forward.
        assert_eq!(apply_mention_trigger(ReReview, 150, failed), ReReview);
        // Never completed at all: still pending on a new head.
        let never_completed = MentionState {
            last_attempt_ts: Some(200),
            answered_mention_ts: None,
        };
        assert_eq!(
            apply_mention_trigger(ReReview, 150, never_completed),
            ReReview
        );
    }

    fn mention_record(
        commit: &str,
        status: crate::state::ReviewStatus,
        timestamp: i64,
        answered_mention_ts: Option<i64>,
    ) -> crate::state::ReviewMetadata {
        let mut record: crate::state::ReviewMetadata = serde_json::from_value(serde_json::json!({
            "repository": "owner/repo", "pr_number": 42, "commit_hash": commit, "model": "test",
            "timestamp": timestamp, "findings_count": 0, "status": status.as_str(),
            "severity": "none", "pr_classification": "none", "review_retry_version": 1
        }))
        .unwrap();
        record.answered_mention_ts = answered_mention_ts;
        record
    }

    fn mention_decision(
        db_path: &std::path::Path,
        commit: &str,
        mention_ts: i64,
    ) -> crate::state::ReviewDecision {
        let decision = crate::state::should_review_with_retry_limit(
            db_path,
            "owner/repo",
            42,
            commit,
            crate::state::DEFAULT_REVIEW_KIND,
            2_400,
            0,
        )
        .unwrap();
        let record = crate::state::get_pr_review(
            db_path,
            "owner/repo",
            42,
            crate::state::DEFAULT_REVIEW_KIND,
        )
        .unwrap();
        apply_mention_trigger(
            decision,
            mention_ts,
            MentionState::from_record(record.as_ref()),
        )
    }

    #[test]
    fn mention_survives_failure_until_a_review_completes() {
        use crate::state::{ReviewDecision::*, ReviewStatus};

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("reviews.redb");
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let mention_ts = now - 1_000;

        // A completed review at `a` answered an older mention.
        let done = mention_record("a", ReviewStatus::None, now - 5_000, Some(now - 6_000));
        crate::state::mark_reviewed(&db, "owner/repo", 42, &done).unwrap();
        // A new mention, then a failed attempt at the same head.
        let failed = mention_record("a", ReviewStatus::Failed, now - 900, None);
        crate::state::mark_reviewed(&db, "owner/repo", 42, &failed).unwrap();
        let stored =
            crate::state::get_pr_review(&db, "owner/repo", 42, crate::state::DEFAULT_REVIEW_KIND)
                .unwrap()
                .unwrap();
        // The failure carried the previously answered mention forward.
        assert_eq!(stored.answered_mention_ts(), Some(now - 6_000));

        // Same head with the retry budget exhausted (limit 0): skip, no loop.
        assert_eq!(mention_decision(&db, "a", mention_ts), Skip);
        // Same head, re-mentioned after the failure: retry.
        assert_eq!(mention_decision(&db, "a", now - 100), ReReview);
        // New push after the failure: the pending mention reviews the new head.
        assert_eq!(mention_decision(&db, "b", mention_ts), ReReview);

        // A claim on the new head must not consume the mention either.
        assert!(
            crate::state::lock_for_review(
                &db,
                "owner/repo",
                42,
                "b",
                crate::state::DEFAULT_REVIEW_KIND,
                2_400
            )
            .unwrap()
        );
        let claimed =
            crate::state::get_pr_review(&db, "owner/repo", 42, crate::state::DEFAULT_REVIEW_KIND)
                .unwrap()
                .unwrap();
        assert_eq!(claimed.answered_mention_ts(), Some(now - 6_000));

        // The review at `b` completes and answers the mention.
        let done = mention_record("b", ReviewStatus::None, now - 10, Some(mention_ts));
        crate::state::mark_reviewed(&db, "owner/repo", 42, &done).unwrap();
        // Another push without a new mention: skip.
        assert_eq!(mention_decision(&db, "c", mention_ts), Skip);
    }

    #[test]
    fn legacy_completed_records_answer_mentions_up_to_completion() {
        use crate::state::ReviewStatus;

        let completed = mention_record("a", ReviewStatus::Confirmed, 500, None);
        assert_eq!(completed.answered_mention_ts(), Some(500));
        let failed = mention_record("a", ReviewStatus::Failed, 500, None);
        assert_eq!(failed.answered_mention_ts(), None);
    }

    #[test]
    fn pr_search_query_includes_trigger_mention() {
        assert_eq!(
            pr_search_query("open", false, 120, None, Some("fiach-bot")),
            "state:open mentions:fiach-bot"
        );
    }

    #[test]
    fn pr_search_query_strips_leading_at_from_trigger_mention() {
        assert_eq!(
            pr_search_query("all", false, 120, None, Some("@fiach-bot")),
            "mentions:fiach-bot"
        );
    }

    #[test]
    fn pr_search_queries_supports_mention_review_request_and_both() {
        assert_eq!(
            pr_search_queries("open", false, 120, None, None, None),
            vec!["state:open"]
        );
        assert_eq!(
            pr_search_queries("open", false, 120, None, None, Some("@fiach-bot")),
            vec!["state:open user-review-requested:fiach-bot"]
        );
        assert_eq!(
            pr_search_queries(
                "open",
                false,
                120,
                Some(false),
                Some("fiach-bot"),
                Some("fiach-bot")
            ),
            vec![
                "state:open draft:false mentions:fiach-bot",
                "state:open draft:false user-review-requested:fiach-bot",
            ]
        );
    }

    #[test]
    fn latest_valid_review_request_respects_allowlist_and_picks_newest() {
        let events = vec![
            crate::forge::ReviewRequestEvent {
                requester: "outsider".to_string(),
                requester_association: "NONE".to_string(),
                reviewer: "fiach-bot".to_string(),
                created_at: "2026-01-04T00:00:00Z".to_string(),
            },
            crate::forge::ReviewRequestEvent {
                requester: "maintainer".to_string(),
                requester_association: "COLLABORATOR".to_string(),
                reviewer: "other-bot".to_string(),
                created_at: "2026-01-03T00:00:00Z".to_string(),
            },
            crate::forge::ReviewRequestEvent {
                requester: "maintainer".to_string(),
                requester_association: "COLLABORATOR".to_string(),
                reviewer: "fiach-bot".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
            },
            crate::forge::ReviewRequestEvent {
                requester: "owner".to_string(),
                requester_association: "OWNER".to_string(),
                reviewer: "FIACH-BOT".to_string(),
                created_at: "2026-01-02T00:00:00Z".to_string(),
            },
        ];
        let associations = vec!["COLLABORATOR".to_string(), "OWNER".to_string()];

        let trigger =
            latest_valid_review_request(&events, "@fiach-bot", &[], &associations).unwrap();
        assert_eq!(
            Some(trigger.timestamp),
            parse_rfc3339_unix("2026-01-02T00:00:00Z")
        );
        assert_eq!(trigger.subject_node_id, None);

        // Explicit user allowlist takes precedence over associations.
        let trigger = latest_valid_review_request(
            &events,
            "fiach-bot",
            &["maintainer".to_string()],
            &associations,
        )
        .unwrap();
        assert_eq!(
            Some(trigger.timestamp),
            parse_rfc3339_unix("2026-01-01T00:00:00Z")
        );
    }

    #[test]
    fn newest_trigger_prefers_later_timestamp() {
        let older = ValidMention {
            timestamp: 100,
            subject_node_id: Some("IC_1".to_string()),
        };
        let newer = ValidMention {
            timestamp: 200,
            subject_node_id: None,
        };
        assert_eq!(
            newest_trigger(
                Some(ValidMention {
                    timestamp: older.timestamp,
                    subject_node_id: older.subject_node_id.clone(),
                }),
                Some(ValidMention {
                    timestamp: newer.timestamp,
                    subject_node_id: newer.subject_node_id.clone(),
                }),
            ),
            Some(newer)
        );
        assert_eq!(
            newest_trigger(
                Some(ValidMention {
                    timestamp: 200,
                    subject_node_id: Some("IC_1".to_string()),
                }),
                Some(ValidMention {
                    timestamp: 200,
                    subject_node_id: None,
                }),
            ),
            Some(ValidMention {
                timestamp: 200,
                subject_node_id: Some("IC_1".to_string()),
            })
        );
    }

    #[test]
    fn pr_list_state_arg_supports_documented_states() {
        assert_eq!(pr_list_state_arg("open"), "open");
        assert_eq!(pr_list_state_arg("closed"), "closed");
        assert_eq!(pr_list_state_arg("merged"), "merged");
        assert_eq!(pr_list_state_arg("all"), "all");
        assert_eq!(pr_list_state_arg("unexpected"), "all");
    }

    #[test]
    fn sandbox_paths_map_into_the_runtime_rootfs() {
        let rootfs = Path::new("/var/lib/fiach/reports/runs/r_PR1/rootfs");
        assert_eq!(
            sandbox_host_path(rootfs, SANDBOX_STAGED_REVIEW),
            rootfs.join("fiach-input/review.json")
        );
        assert_eq!(
            sandbox_host_path(rootfs, SANDBOX_GH_CONFIG_DIR),
            rootfs.join("fiach-input/gh")
        );
    }

    #[tokio::test]
    async fn planted_gh_config_carries_only_the_canary() {
        let rootfs = tempfile::tempdir().unwrap();
        let canary = crate::broker::github_canary();
        plant_github_canary(rootfs.path(), &canary).await.unwrap();
        let hosts =
            std::fs::read_to_string(rootfs.path().join("fiach-input/gh/hosts.yml")).unwrap();
        assert!(hosts.contains(&format!("oauth_token: {canary}")));
        assert!(canary.starts_with("ghp_"));
        assert_ne!(canary, crate::broker::github_canary());
    }

    #[test]
    fn broker_state_stays_outside_the_sandbox_run_directory() {
        let run_dir = Path::new("/var/lib/fiach/reports/runs/owner_repo.v2_PR7");
        let state = broker_state_dir(run_dir);
        assert_eq!(
            state,
            Path::new("/var/lib/fiach/reports/runs/owner_repo.v2_PR7.broker")
        );
        assert!(!state.starts_with(run_dir));
    }

    #[test]
    fn sandbox_secrets_are_forwarded_by_name_not_on_command_line() {
        let mut cmd = Command::new("systemd-nspawn");
        forward_sandbox_secret(&mut cmd, "OPENROUTER_API_KEY", "sk-secret");

        let args: Vec<_> = cmd.as_std().get_args().collect();
        assert_eq!(args, ["--setenv=OPENROUTER_API_KEY"]);
        assert!(
            cmd.as_std()
                .get_envs()
                .any(|(key, value)| key == "OPENROUTER_API_KEY"
                    && value == Some(std::ffi::OsStr::new("sk-secret")))
        );
    }
}
