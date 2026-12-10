use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

use super::*;
use crate::{
    scheduler::{JobSnapshot, JobStatus, PollBacklog, ReviewTarget},
    state::{FailureClass, ReviewRecord, ReviewStatus},
};

const ALL_PHASES: &[&str] = &[
    "cancelled",
    "candidate",
    "completed",
    "eligible_waiting",
    "failed",
    "finished",
    "markdown_only",
    "needs_intervention",
    "recorded",
    "retired",
    "retry_cooldown",
    "running",
    "skipped",
    "unverified",
];

const ALL_SOURCES: &[&str] = &["history", "poll", "scheduler"];

#[derive(Default, Deserialize)]
pub(super) struct BacklogQuery {
    offset: Option<usize>,
    limit: Option<usize>,
    /// Optional comma-separated phase filter (e.g. `eligible_waiting,running`).
    phase: Option<String>,
    /// Optional comma-separated source filter (`poll`, `scheduler`, `history`).
    source: Option<String>,
    /// Optional exact repository target filter.
    repository: Option<String>,
    /// Optional filter matching `in_latest_discovery`.
    in_latest_discovery: Option<bool>,
}

#[derive(Default)]
struct Filter {
    phases: Option<HashSet<&'static str>>,
    sources: Option<HashSet<&'static str>>,
    repository: Option<String>,
    in_latest_discovery: Option<bool>,
}

impl Filter {
    fn from_query(query: &BacklogQuery) -> std::result::Result<Self, String> {
        Ok(Self {
            phases: parse_csv_filter(query.phase.as_deref(), ALL_PHASES, "phase")?,
            sources: parse_csv_filter(query.source.as_deref(), ALL_SOURCES, "source")?,
            repository: query
                .repository
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            in_latest_discovery: query.in_latest_discovery,
        })
    }

    fn matches(&self, row: &Row) -> bool {
        if let Some(phases) = &self.phases
            && !phases.contains(row.phase)
        {
            return false;
        }
        if let Some(sources) = &self.sources
            && !sources.contains(row.source)
        {
            return false;
        }
        if let Some(repository) = &self.repository
            && row.target.repository != *repository
        {
            return false;
        }
        if let Some(expected) = self.in_latest_discovery
            && row.in_latest_discovery != Some(expected)
        {
            return false;
        }
        true
    }
}

fn parse_csv_filter(
    value: Option<&str>,
    allowed: &[&'static str],
    field: &str,
) -> std::result::Result<Option<HashSet<&'static str>>, String> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let mut selected = HashSet::new();
    for part in raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let matched = allowed
            .iter()
            .copied()
            .find(|candidate| *candidate == part)
            .ok_or_else(|| {
                format!(
                    "unknown {field} filter '{part}'; expected one of: {}",
                    allowed.join(", ")
                )
            })?;
        selected.insert(matched);
    }
    Ok((!selected.is_empty()).then_some(selected))
}

#[derive(Serialize)]
struct Snapshot {
    snapshot_at: i64,
    discovery_at: Option<i64>,
    total: usize,
    next_offset: Option<usize>,
    items: Vec<Row>,
}

#[derive(Serialize)]
struct Row {
    #[serde(flatten)]
    target: ReviewTarget,
    in_latest_discovery: Option<bool>,
    source: &'static str,
    phase: &'static str,
    job_id: Option<String>,
    job_status: Option<JobStatus>,
    queued_at: Option<i64>,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    failure_stage: Option<&'static str>,
    failure_reason: Option<&'static str>,
    record: Option<Record>,
}

/// Project only observer-safe fields from the durable record.
#[derive(Serialize)]
struct Record {
    status: ReviewStatus,
    timestamp: i64,
    retry_count: u32,
    retry_not_before: Option<i64>,
    needs_intervention: bool,
    failure_class: Option<FailureClass>,
    failure_stage: Option<&'static str>,
}

fn stage(value: Option<&str>) -> Option<&'static str> {
    value.map(|s| match s {
        "discovery" => "discovery",
        "state" => "state",
        "finder" => "finder",
        "execution" => "execution",
        "finalization" => "finalization",
        "daemon-restarted" => "daemon-restarted",
        _ => "unknown",
    })
}

fn reason(value: Option<&str>) -> Option<&'static str> {
    value.map(|s| match s {
        "provider_failure" => "provider_failure",
        "timeout" => "timeout",
        "incomplete_lanes" => "incomplete_lanes",
        "provider_unavailable" => "provider_unavailable",
        "cancelled" => "cancelled",
        _ => "unknown",
    })
}

impl Row {
    fn new(target: ReviewTarget) -> Self {
        Self {
            target,
            in_latest_discovery: None,
            source: "history",
            phase: "recorded",
            job_id: None,
            job_status: None,
            queued_at: None,
            started_at: None,
            finished_at: None,
            failure_stage: None,
            failure_reason: None,
            record: None,
        }
    }
}

fn record_phase(record: &ReviewRecord, now: i64) -> &'static str {
    match record.status {
        ReviewStatus::Failed if record.needs_intervention => "needs_intervention",
        ReviewStatus::Failed if record.retry_not_before.is_some_and(|at| at > now) => {
            "retry_cooldown"
        }
        ReviewStatus::Failed => "failed",
        ReviewStatus::Queued | ReviewStatus::InProgress => "recorded",
        ReviewStatus::Skipped => "skipped",
        ReviewStatus::Unverified => "unverified",
        ReviewStatus::MarkdownOnly => "markdown_only",
        _ => "completed",
    }
}

fn build_rows(
    reviews: &[ReviewRecord],
    poll: &PollBacklog,
    mut jobs: Vec<JobSnapshot>,
    now: i64,
) -> Vec<Row> {
    let mut rows = BTreeMap::new();
    for review in reviews {
        let target = ReviewTarget {
            repository: review.repository.clone(),
            pr_number: review.pr_number,
            commit_hash: review.commit_hash.clone(),
            review_kind: review.review_kind.clone(),
        };
        let mut row = Row::new(target.clone());
        row.phase = record_phase(review, now);
        row.record = Some(Record {
            status: review.status,
            timestamp: review.timestamp,
            retry_count: review.retry_count,
            retry_not_before: review.retry_not_before,
            needs_intervention: review.needs_intervention,
            failure_class: review.failure_class,
            failure_stage: stage(review.failure_stage.as_deref()),
        });
        rows.insert(target, row);
    }
    for (target, eligible) in &poll.deferred {
        let row = rows
            .entry(target.clone())
            .or_insert_with(|| Row::new(target.clone()));
        row.source = "poll";
        row.phase = if *eligible {
            "eligible_waiting"
        } else {
            "candidate"
        };
    }
    // The monotonic suffix breaks ties between attempts admitted in the same second.
    jobs.sort_by_key(|job| {
        (
            match job.status {
                JobStatus::Running if job.claimed_target.is_some() => 3,
                JobStatus::Running => 2,
                JobStatus::Queued => 1,
                _ => 0,
            },
            job.job_id
                .rsplit('-')
                .next()
                .and_then(|s| u64::from_str_radix(s, 16).ok()),
        )
    });
    for job in jobs.into_iter().rev() {
        let claimed = job.claimed_target.is_some();
        let target = job.claimed_target.unwrap_or(job.target);
        let row = rows
            .entry(target.clone())
            .or_insert_with(|| Row::new(target));
        if row.job_id.is_some() || (row.source == "poll" && job.status.terminal()) {
            continue;
        }
        row.job_id = Some(job.job_id);
        row.job_status = Some(job.status);
        row.queued_at = Some(job.queued_at);
        row.started_at = job.started_at;
        row.finished_at = job.finished_at;
        row.failure_stage = stage(job.failure.as_ref().map(|f| f.stage.as_str()));
        row.failure_reason = reason(job.failure.as_ref().map(|f| f.reason.as_str()));
        match job.status {
            JobStatus::Queued | JobStatus::Running => {
                row.source = "scheduler";
                row.phase = if claimed {
                    "running"
                } else if job.poll_eligible.is_some() && !poll.candidates.contains_key(&row.target)
                {
                    "retired"
                } else if job.status == JobStatus::Queued
                    && job.poll_eligible.is_some()
                    && poll.candidates.get(&row.target) == Some(&true)
                {
                    "eligible_waiting"
                } else {
                    "candidate"
                };
            }
            JobStatus::Failed
                if row.record.as_ref().is_none_or(|r| {
                    r.timestamp < job.queued_at
                        || (r.status != ReviewStatus::Failed
                            && Some(r.timestamp) <= job.finished_at)
                }) =>
            {
                row.phase = "failed";
            }
            _ if row.record.is_none() => {
                row.phase = match job.status {
                    JobStatus::Skipped => "skipped",
                    JobStatus::Cancelled => "cancelled",
                    JobStatus::Failed => "failed",
                    _ => "finished",
                };
            }
            _ => {}
        }
    }
    rows.into_values()
        .map(|mut row| {
            row.in_latest_discovery = poll
                .refreshed_at
                .map(|_| poll.observed.contains(&row.target));
            row
        })
        .collect()
}

fn snapshot(
    reviews: &[ReviewRecord],
    poll: &PollBacklog,
    jobs: Vec<JobSnapshot>,
    now: i64,
    offset: usize,
    limit: usize,
    filter: &Filter,
) -> Snapshot {
    let rows: Vec<_> = build_rows(reviews, poll, jobs, now)
        .into_iter()
        .filter(|row| filter.matches(row))
        .collect();
    let total = rows.len();
    let end = offset.saturating_add(limit);
    Snapshot {
        snapshot_at: now,
        discovery_at: poll.refreshed_at,
        total,
        next_offset: (end < total).then_some(end),
        items: rows.into_iter().skip(offset).take(limit).collect(),
    }
}

pub(super) fn render_metrics(
    reviews: &[ReviewRecord],
    poll: &PollBacklog,
    jobs: Vec<JobSnapshot>,
    now: i64,
) -> String {
    let mut counts: BTreeMap<&'static str, usize> =
        ALL_PHASES.iter().map(|phase| (*phase, 0usize)).collect();
    for row in build_rows(reviews, poll, jobs, now) {
        *counts.entry(row.phase).or_default() += 1;
    }

    let mut output = String::from(
        "# HELP fiach_review_backlog Current deduplicated PR review backlog items by lifecycle phase.\n\
         # TYPE fiach_review_backlog gauge\n",
    );
    for (phase, value) in counts {
        let _ = writeln!(output, "fiach_review_backlog{{phase=\"{phase}\"}} {value}");
    }
    output.push_str(
        "# HELP fiach_poll_last_discovery_timestamp_seconds Unix timestamp of the latest completed PR discovery batch (0 before the first completed batch).\n\
         # TYPE fiach_poll_last_discovery_timestamp_seconds gauge\n",
    );
    let _ = writeln!(
        output,
        "fiach_poll_last_discovery_timestamp_seconds {}",
        poll.refreshed_at.unwrap_or(0).max(0) as u64
    );
    output
}

pub(super) async fn get_backlog(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<BacklogQuery>,
) -> axum::response::Response {
    if !request_authorized(&headers, state.server_token.as_deref()) {
        return unauthorized_response();
    }
    let limit = query.limit.unwrap_or(100);
    if !(1..=500).contains(&limit) {
        return (StatusCode::BAD_REQUEST, "limit must be between 1 and 500").into_response();
    }
    let filter = match Filter::from_query(&query) {
        Ok(filter) => filter,
        Err(message) => return (StatusCode::BAD_REQUEST, message).into_response(),
    };
    match state.state_store.list().await {
        Ok(records) => {
            let (poll, jobs) = state.scheduler.backlog().await;
            Json(snapshot(
                &records,
                &poll,
                jobs,
                unix_now(),
                query.offset.unwrap_or(0),
                limit,
                &filter,
            ))
            .into_response()
        }
        Err(error) => {
            tracing::error!(%error, "Could not read review backlog");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Review state is unavailable",
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(status: ReviewStatus) -> ReviewRecord {
        serde_json::from_value(serde_json::json!({
            "repository":"acme/repo", "pr_number":7, "commit_hash":"old",
            "review_kind":"security", "model":"secret-model", "timestamp":5,
            "findings_count":0, "status":status, "severity":"none", "pr_classification":"none",
            "failure_stage":"raw credential text", "retry_count":1, "retry_not_before":100
        }))
        .unwrap()
    }

    fn target(head: &str) -> ReviewTarget {
        ReviewTarget {
            repository: "acme/repo".into(),
            pr_number: 7,
            commit_hash: head.into(),
            review_kind: "security".into(),
        }
    }

    fn job(status: JobStatus) -> JobSnapshot {
        JobSnapshot {
            job_id: "a-1".into(),
            status,
            target: target("old"),
            poll_eligible: Some(true),
            claimed_target: None,
            queued_at: 6,
            started_at: None,
            finished_at: None,
            error: Some("raw credential text".into()),
            failure: None,
        }
    }

    #[test]
    fn reports_one_row_through_admission_claim_outcome_and_restart() {
        let old = target("old");
        let mut poll = PollBacklog::default();
        poll.observed.insert(old.clone());
        poll.candidates.insert(old.clone(), true);
        poll.deferred.insert(old.clone(), true);
        poll.refreshed_at = Some(7);
        let page = |poll: PollBacklog, jobs, status| {
            snapshot(&[record(status)], &poll, jobs, 10, 0, 3, &Filter::default())
        };
        let deferred = page(poll.clone(), vec![], ReviewStatus::Failed);
        assert_eq!(deferred.items[0].source, "poll");
        assert_eq!(deferred.items[0].phase, "eligible_waiting");
        let queued = page(
            poll.clone(),
            vec![job(JobStatus::Queued)],
            ReviewStatus::Failed,
        );
        assert_eq!(queued.total, 1);
        assert_eq!(queued.items[0].source, "scheduler");
        assert_eq!(queued.items[0].phase, "eligible_waiting");
        poll.deferred.clear();
        let mut checking = job(JobStatus::Running);
        checking.poll_eligible = None;
        assert_eq!(
            page(poll.clone(), vec![checking.clone()], ReviewStatus::Failed).items[0].phase,
            "candidate"
        );
        checking.claimed_target = Some(old);
        checking.target = target("pending");
        let running = page(poll.clone(), vec![checking], ReviewStatus::InProgress);
        assert_eq!(running.total, 1);
        assert_eq!(running.items[0].phase, "running");

        for (status, phase) in [
            (ReviewStatus::Unverified, "unverified"),
            (ReviewStatus::Confirmed, "completed"),
        ] {
            let finished = page(poll.clone(), vec![job(JobStatus::Completed)], status);
            assert_eq!(finished.items[0].phase, phase);
            assert_eq!(finished.items[0].source, "history");
        }
        for status in [ReviewStatus::InProgress, ReviewStatus::Queued] {
            let restart = page(PollBacklog::default(), vec![], status);
            assert_eq!(restart.items[0].phase, "recorded");
            assert!(restart.discovery_at.is_none());
            assert!(restart.items[0].job_id.is_none());
        }
    }

    #[test]
    fn separates_new_heads_and_retry_history_and_bounds_pages() {
        let new = target("new");
        let mut poll = PollBacklog {
            refreshed_at: Some(10),
            ..Default::default()
        };
        poll.observed.insert(new.clone());
        poll.candidates.insert(new.clone(), true);
        poll.deferred.insert(new, true);
        let page =
            |offset, record| snapshot(&[record], &poll, vec![], 10, offset, 1, &Filter::default());
        let first = page(0, record(ReviewStatus::Failed));
        assert_eq!(first.next_offset, Some(1));
        assert_eq!(first.items[0].target.commit_hash, "new");
        assert_eq!(first.items[0].in_latest_discovery, Some(true));
        let second = page(1, record(ReviewStatus::Failed));
        assert_eq!(second.next_offset, None);
        assert_eq!(second.items[0].phase, "retry_cooldown");
        assert_eq!(second.items[0].in_latest_discovery, Some(false));
        assert!(
            !serde_json::to_string(&second)
                .unwrap()
                .contains("raw credential")
        );
        let mut failed = record(ReviewStatus::Failed);
        failed.needs_intervention = true;
        assert_eq!(page(1, failed).items[0].phase, "needs_intervention");
        let retired = snapshot(
            &[],
            &poll,
            vec![job(JobStatus::Queued)],
            10,
            0,
            2,
            &Filter::default(),
        );
        assert_eq!(retired.items[1].phase, "retired");
    }

    #[test]
    fn filters_backlog_by_phase_source_repository_and_discovery() {
        let mut other_repo = target("h2");
        other_repo.repository = "beta/repo".into();
        other_repo.pr_number = 9;
        let new = target("new");
        let mut poll = PollBacklog {
            refreshed_at: Some(42),
            ..Default::default()
        };
        poll.observed.insert(new.clone());
        poll.candidates.insert(new.clone(), true);
        poll.deferred.insert(new.clone(), true);
        poll.observed.insert(other_repo.clone());
        poll.candidates.insert(other_repo.clone(), true);

        let mut queued_other = job(JobStatus::Queued);
        queued_other.job_id = "b-2".into();
        queued_other.target = other_repo.clone();
        let records = vec![record(ReviewStatus::Failed)];

        let waiting_filter = Filter::from_query(&BacklogQuery {
            phase: Some("eligible_waiting,running".into()),
            ..Default::default()
        })
        .unwrap();
        let waiting = snapshot(
            &records,
            &poll,
            vec![queued_other.clone()],
            10,
            0,
            1,
            &waiting_filter,
        );
        assert_eq!(waiting.total, 2);
        assert_eq!(waiting.next_offset, Some(1));
        assert_eq!(waiting.items[0].target, new);

        let repo_and_source = Filter::from_query(&BacklogQuery {
            source: Some("scheduler".into()),
            repository: Some("beta/repo".into()),
            in_latest_discovery: Some(true),
            ..Default::default()
        })
        .unwrap();
        let filtered = snapshot(
            &records,
            &poll,
            vec![queued_other],
            10,
            0,
            10,
            &repo_and_source,
        );
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.items[0].target, other_repo);
        assert_eq!(filtered.items[0].source, "scheduler");

        let history_only = Filter::from_query(&BacklogQuery {
            in_latest_discovery: Some(false),
            ..Default::default()
        })
        .unwrap();
        let stale = snapshot(&records, &poll, vec![], 10, 0, 10, &history_only);
        assert_eq!(stale.total, 1);
        assert_eq!(stale.items[0].phase, "retry_cooldown");

        assert!(
            Filter::from_query(&BacklogQuery {
                phase: Some("bogus_phase".into()),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            Filter::from_query(&BacklogQuery {
                source: Some("bogus_source".into()),
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn sanitizes_failure_reason_and_renders_backlog_prometheus_metrics() {
        let mut deferred_target = target("deferred");
        deferred_target.pr_number = 8;
        let queued_target = target("queued");
        let mut poll = PollBacklog {
            refreshed_at: Some(1_700_000_123),
            ..Default::default()
        };
        poll.observed.insert(deferred_target.clone());
        poll.candidates.insert(deferred_target.clone(), true);
        poll.deferred.insert(deferred_target, true);
        poll.observed.insert(queued_target.clone());
        poll.candidates.insert(queued_target.clone(), true);

        let mut queued_job = job(JobStatus::Queued);
        queued_job.job_id = "c-1".into();
        queued_job.target = queued_target;

        let mut failed_job = job(JobStatus::Failed);
        failed_job.job_id = "c-2".into();
        failed_job.target = target("failed-head");
        failed_job.finished_at = Some(9);
        failed_job.failure = Some(crate::scheduler::ExecutionFailure {
            stage: "finder".into(),
            reason: "timeout".into(),
            class: FailureClass::Review,
            needs_intervention: false,
            retry_not_before: None,
        });

        let mut secret_failed_job = job(JobStatus::Failed);
        secret_failed_job.job_id = "c-3".into();
        secret_failed_job.target = target("secret-head");
        secret_failed_job.finished_at = Some(9);
        secret_failed_job.failure = Some(crate::scheduler::ExecutionFailure {
            stage: "raw-secret-stage".into(),
            reason: "Bearer super-secret-token".into(),
            class: FailureClass::Provider,
            needs_intervention: true,
            retry_not_before: None,
        });

        let records = vec![record(ReviewStatus::Failed)];
        let snap = snapshot(
            &records,
            &poll,
            vec![
                queued_job.clone(),
                failed_job.clone(),
                secret_failed_job.clone(),
            ],
            10,
            0,
            10,
            &Filter::default(),
        );
        let serialized = serde_json::to_string(&snap).unwrap();
        assert!(!serialized.contains("super-secret-token"));
        assert!(!serialized.contains("raw-secret-stage"));
        let failed_row = snap
            .items
            .iter()
            .find(|row| row.target.commit_hash == "failed-head")
            .unwrap();
        assert_eq!(failed_row.failure_stage, Some("finder"));
        assert_eq!(failed_row.failure_reason, Some("timeout"));
        let secret_row = snap
            .items
            .iter()
            .find(|row| row.target.commit_hash == "secret-head")
            .unwrap();
        assert_eq!(secret_row.failure_stage, Some("unknown"));
        assert_eq!(secret_row.failure_reason, Some("unknown"));

        let metrics = render_metrics(
            &records,
            &poll,
            vec![queued_job, failed_job, secret_failed_job],
            10,
        );
        assert!(metrics.contains("fiach_review_backlog{phase=\"eligible_waiting\"} 2"));
        assert!(metrics.contains("fiach_review_backlog{phase=\"retry_cooldown\"} 1"));
        assert!(metrics.contains("fiach_review_backlog{phase=\"failed\"} 2"));
        assert!(metrics.contains("fiach_review_backlog{phase=\"running\"} 0"));
        assert!(metrics.contains("fiach_poll_last_discovery_timestamp_seconds 1700000123"));

        let initial_metrics = render_metrics(&[], &PollBacklog::default(), vec![], 10);
        assert!(initial_metrics.contains("fiach_poll_last_discovery_timestamp_seconds 0"));
    }

    #[tokio::test]
    async fn backlog_requires_server_token_and_enforces_page_size() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let scheduler = crate::scheduler::start(
            1,
            cancel.clone(),
            Arc::new(|_, _| Box::pin(async { Ok(crate::scheduler::ExecutionStatus::Skipped) })),
        );
        let state = AppState {
            state_store: Arc::new(RedbStateStore::open(dir.path().join("db"), None).unwrap()),
            scheduler,
            provider_circuit: crate::broker::CircuitBreaker::disabled(),
            server_token: Some("observer".into()),
        };
        let get = |headers, query| get_backlog(State(state.clone()), headers, Query(query));
        assert_eq!(
            get(HeaderMap::new(), BacklogQuery::default())
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer observer".parse().unwrap());
        assert_eq!(
            get(headers.clone(), BacklogQuery::default()).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            get(
                headers.clone(),
                BacklogQuery {
                    limit: Some(501),
                    ..Default::default()
                }
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get(
                headers,
                BacklogQuery {
                    phase: Some("not_a_phase".into()),
                    ..Default::default()
                }
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
        cancel.cancel();
    }
}
