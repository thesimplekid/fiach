use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use anyhow::{Context, Result};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

const PR_STATE: TableDefinition<&str, &str> = TableDefinition::new("pr_state");
const COMMIT_STATE: TableDefinition<&str, &str> = TableDefinition::new("commit_state");
const BUZZ_QUESTION_STATE: TableDefinition<&str, &str> =
    TableDefinition::new("buzz_question_state");
const BUZZ_QUESTION_CURSOR: TableDefinition<&str, i64> =
    TableDefinition::new("buzz_question_cursor");
const DISCLOSURE_STATE: TableDefinition<&str, &str> = TableDefinition::new("disclosure_state");
const FINDING_LEDGER: TableDefinition<&str, &str> = TableDefinition::new("finding_ledger");
const SCHEMA_VERSION: TableDefinition<&str, u64> = TableDefinition::new("schema_version");
const CURRENT_SCHEMA_VERSION: u64 = 3;
const BUZZ_QUESTION_CURSOR_KEY: &str = "review_questions";
pub const DEFAULT_REVIEW_KIND: &str = "default";

static OPEN_DATABASES: OnceLock<Mutex<HashMap<PathBuf, Weak<Database>>>> = OnceLock::new();

fn database_registry_key(db_path: &Path) -> Result<PathBuf> {
    if db_path.exists() {
        return std::fs::canonicalize(db_path)
            .with_context(|| format!("Failed to resolve database path {}", db_path.display()));
    }

    let parent = db_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = db_path.file_name().with_context(|| {
        format!(
            "Database path must include a file name: {}",
            db_path.display()
        )
    })?;
    Ok(std::fs::canonicalize(parent)
        .with_context(|| format!("Failed to resolve database directory {}", parent.display()))?
        .join(file_name))
}

fn open_database(db_path: &Path) -> Result<Arc<Database>> {
    let key = database_registry_key(db_path)?;
    let databases = OPEN_DATABASES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut databases = databases
        .lock()
        .map_err(|_| anyhow::anyhow!("State database registry lock poisoned"))?;

    if let Some(database) = databases.get(&key).and_then(Weak::upgrade) {
        return Ok(database);
    }

    let database = Arc::new(
        Database::create(db_path)
            .with_context(|| format!("Failed to open state database at {}", db_path.display()))?,
    );
    databases.retain(|_, database| database.strong_count() > 0);
    databases.insert(key, Arc::downgrade(&database));
    Ok(database)
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct ArtifactPaths {
    #[serde(default)]
    pub markdown: Option<PathBuf>,
    #[serde(default)]
    pub structured_json: Option<PathBuf>,
    #[serde(default)]
    pub policy_json: Option<PathBuf>,
    #[serde(default)]
    pub sandbox_log: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewStatus {
    Queued,
    #[serde(rename = "in_progress", alias = "in-progress")]
    InProgress,
    Skipped,
    Failed,
    None,
    Rejected,
    Unverified,
    AlreadyReported,
    Confirmed,
    MarkdownOnly,
}

impl ReviewStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::InProgress => "in_progress",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::None => "none",
            Self::Rejected => "rejected",
            Self::Unverified => "unverified",
            Self::AlreadyReported => "already-reported",
            Self::Confirmed => "confirmed",
            Self::MarkdownOnly => "markdown-only",
        }
    }
}

impl std::fmt::Display for ReviewStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReviewStatus {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "queued" => Ok(Self::Queued),
            "in_progress" | "in-progress" => Ok(Self::InProgress),
            "skipped" => Ok(Self::Skipped),
            "failed" => Ok(Self::Failed),
            "none" => Ok(Self::None),
            "rejected" => Ok(Self::Rejected),
            "unverified" => Ok(Self::Unverified),
            "already-reported" => Ok(Self::AlreadyReported),
            "confirmed" => Ok(Self::Confirmed),
            "markdown-only" => Ok(Self::MarkdownOnly),
            other => anyhow::bail!("unknown review status: {other}"),
        }
    }
}

impl PartialEq<&str> for ReviewStatus {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// Why a review attempt failed, for operators and retry accounting.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// The model provider failed while it was believed healthy, or rejected
    /// the job for auth or quota reasons.
    Provider,
    /// The provider circuit was open: the failure says nothing about the
    /// review, so it does not use up a whole-review retry.
    ProviderUnavailable,
    /// The review itself failed (timeouts, incomplete lanes, finalization).
    Review,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::Review => "review",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ReviewRecord {
    #[serde(default)]
    pub repository: String,
    #[serde(default)]
    pub pr_number: u64,
    #[serde(default = "default_review_kind")]
    pub review_kind: String,
    pub commit_hash: String,
    pub model: String,
    pub timestamp: i64, // Unix timestamp of when the review completed
    pub findings_count: u32,
    pub status: ReviewStatus,
    pub severity: String,
    pub pr_classification: String,
    #[serde(default)]
    pub duration_secs: u64,
    #[serde(default)]
    pub input_tokens: u64,
    /// Input tokens agent sessions reported as served from the provider's prompt cache.
    #[serde(default)]
    pub cached_input_tokens: u64,
    /// Times an agent session summarized its history to stay within the context window.
    #[serde(default)]
    pub compactions: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub report_url: Option<String>,
    #[serde(default)]
    pub is_rereview: bool,
    #[serde(default)]
    pub time_reviewed: Option<String>,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub artifacts: ArtifactPaths,
    #[serde(default)]
    pub disclosure_url: Option<String>,
    #[serde(default)]
    pub buzz_thread: Option<BuzzThreadState>,
    #[serde(default)]
    pub failure_stage: Option<String>,
    #[serde(default)]
    pub review_retry_version: u8,
    /// Earliest time a failed review may be retried. Older records leave it
    /// unset, and their retries derive from `timestamp`. Unset with
    /// `needs_intervention` once whole-review retries are exhausted.
    #[serde(default)]
    pub retry_not_before: Option<i64>,
    /// Timestamp of the newest trigger mention a completed review has answered.
    /// Non-completed records carry the previous value forward, so a mention
    /// stays pending across failed attempts and new pushes until a review
    /// completes. Read it through [`ReviewRecord::answered_mention_ts`].
    #[serde(default)]
    pub answered_mention_ts: Option<i64>,
    #[serde(default)]
    pub failure_class: Option<FailureClass>,
    /// Set when the daemon will not recover on its own: whole-review retries
    /// are exhausted or the provider rejected the job (auth, quota).
    #[serde(default)]
    pub needs_intervention: bool,
}

impl ReviewRecord {
    /// The `retry_count` the next attempt at this commit gets. A failure while
    /// the provider was unavailable does not use up a retry.
    pub fn next_retry_count(&self) -> u32 {
        if self.failure_class == Some(FailureClass::ProviderUnavailable) {
            self.retry_count
        } else {
            self.retry_count.saturating_add(1)
        }
    }

    /// When a failed or interrupted record may next be retried.
    fn retry_due_at(&self, key: &str) -> i64 {
        self.retry_not_before.unwrap_or_else(|| {
            self.timestamp.saturating_add(
                review_retry_delay_secs(self.retry_count) as i64 + retry_jitter(key, 60) as i64,
            )
        })
    }

    /// Classifies a failed attempt and schedules its whole-review retry.
    /// `fatal` marks provider rejections (auth, quota) that need an operator.
    pub fn schedule_failure(&mut self, class: FailureClass, fatal: bool, max_review_retries: u32) {
        self.status = ReviewStatus::Failed;
        self.failure_class = Some(class);
        let exhausted = self.next_retry_count() > max_review_retries;
        self.needs_intervention = fatal || exhausted;
        self.retry_not_before = if self.needs_intervention {
            None
        } else if class == FailureClass::ProviderUnavailable {
            // The scheduler holds dispatch until the circuit closes.
            Some(self.timestamp)
        } else {
            let key = pr_state_key(&self.repository, self.pr_number, &self.review_kind);
            Some(self.timestamp.saturating_add(
                review_retry_delay_secs(self.retry_count) as i64 + retry_jitter(&key, 60) as i64,
            ))
        };
    }
}

impl ReviewStatus {
    /// Whether this status records a review that ran to completion.
    pub fn is_completed(self) -> bool {
        !matches!(
            self,
            Self::Queued | Self::InProgress | Self::Skipped | Self::Failed
        )
    }
}

impl ReviewRecord {
    /// Newest trigger-mention timestamp a completed review has answered.
    /// Completed records written before this was tracked fall back to their
    /// completion time, matching the previous attempt-based behavior.
    pub fn answered_mention_ts(&self) -> Option<i64> {
        let fallback = self.status.is_completed().then_some(self.timestamp);
        self.answered_mention_ts.or(fallback)
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
pub struct BuzzThreadState {
    pub channel_id: String,
    pub root_event_id: String,
    #[serde(default)]
    pub published_finding_keys: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct BuzzQuestionReceipt {
    pub question_event_id: String,
    pub answer_event_id: Option<String>,
    pub timestamp: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DisclosureStatus {
    Publishing,
    Published,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
struct DisclosureRecord {
    status: DisclosureStatus,
    #[serde(default)]
    url: Option<String>,
    updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisclosureClaim {
    Publish { recovering: bool },
    Published(Option<String>),
}

/// Compatibility name retained while callers migrate to the domain-oriented record.
pub type ReviewMetadata = ReviewRecord;

fn default_review_kind() -> String {
    DEFAULT_REVIEW_KIND.to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDecision {
    Skip,
    FirstReview,
    ReReview,
    RetryFailed,
}

struct ShouldReviewInput<'a> {
    db_path: &'a Path,
    repo: &'a str,
    pr: u64,
    current_hash: &'a str,
    review_kind: &'a str,
    force: bool,
    stale_after_secs: u64,
    max_failed_retries: Option<u32>,
}

fn pr_state_key(repo: &str, pr: u64, review_kind: &str) -> String {
    if review_kind == DEFAULT_REVIEW_KIND {
        format!("{}_{}", repo, pr)
    } else {
        format!("{repo}|{pr}|{review_kind}")
    }
}

fn commit_state_key(repo: &str, commit_hash: &str, review_kind: &str) -> String {
    if review_kind == DEFAULT_REVIEW_KIND {
        format!("{}_{}", repo, commit_hash)
    } else {
        format!("{repo}|{commit_hash}|{review_kind}")
    }
}

fn finding_ledger_key(repo: &str, pr: u64) -> String {
    format!("{}:{repo}|{pr}", repo.len())
}

/// The serialized findings ledger for one PR.
pub fn get_finding_ledger(db_path: &Path, repo: &str, pr: u64) -> Result<Option<String>> {
    if !db_path.exists() {
        return Ok(None);
    }
    with_retries(|| {
        let database = open_database(db_path).context("Failed to open state database")?;
        let read = database.begin_read()?;
        let table = match read.open_table(FINDING_LEDGER) {
            Ok(table) => table,
            Err(_) => return Ok(None),
        };
        Ok(table
            .get(finding_ledger_key(repo, pr).as_str())?
            .map(|value| value.value().to_string()))
    })
}

/// Replaces one PR's findings ledger with `update`'s result inside a single
/// write transaction.
pub fn update_finding_ledger<T>(
    db_path: &Path,
    repo: &str,
    pr: u64,
    mut update: impl FnMut(Option<&str>) -> Result<(String, T)>,
) -> Result<T> {
    with_retries(|| {
        let database = open_database(db_path).context("Failed to open state database")?;
        let write = database.begin_write()?;
        let result = {
            let mut table = write.open_table(FINDING_LEDGER)?;
            let key = finding_ledger_key(repo, pr);
            let current = table
                .get(key.as_str())?
                .map(|value| value.value().to_string());
            let (ledger, result) = update(current.as_deref())?;
            table.insert(key.as_str(), ledger.as_str())?;
            result
        };
        write.commit()?;
        Ok(result)
    })
}

pub(crate) fn disclosure_state_key(
    repo: &str,
    pr: u64,
    commit_hash: &str,
    review_kind: &str,
    scope: &str,
) -> String {
    [repo, &pr.to_string(), commit_hash, review_kind, scope]
        .into_iter()
        .map(|part| format!("{}:{part}", part.len()))
        .collect::<Vec<_>>()
        .join("|")
}

pub fn begin_disclosure(
    db_path: &Path,
    repo: &str,
    pr: u64,
    commit_hash: &str,
    review_kind: &str,
    scope: &str,
) -> Result<DisclosureClaim> {
    with_retries(|| {
        let database = open_database(db_path).context("Failed to open state database")?;
        let write = database.begin_write()?;
        let key = disclosure_state_key(repo, pr, commit_hash, review_kind, scope);
        let claim = {
            let mut table = write.open_table(DISCLOSURE_STATE)?;
            let existing = table
                .get(key.as_str())?
                .map(|value| serde_json::from_str::<DisclosureRecord>(value.value()))
                .transpose()?;
            match existing {
                Some(record) if record.status == DisclosureStatus::Published => {
                    DisclosureClaim::Published(record.url)
                }
                Some(_) => DisclosureClaim::Publish { recovering: true },
                None => {
                    let record = DisclosureRecord {
                        status: DisclosureStatus::Publishing,
                        url: None,
                        updated_at: time::OffsetDateTime::now_utc().unix_timestamp(),
                    };
                    let json = serde_json::to_string(&record)?;
                    table.insert(key.as_str(), json.as_str())?;
                    DisclosureClaim::Publish { recovering: false }
                }
            }
        };
        write.commit()?;
        Ok(claim)
    })
}

pub fn finish_disclosure(
    db_path: &Path,
    repo: &str,
    pr: u64,
    commit_hash: &str,
    review_kind: &str,
    scope: &str,
    url: Option<&str>,
) -> Result<()> {
    with_retries(|| {
        let database = open_database(db_path).context("Failed to open state database")?;
        let write = database.begin_write()?;
        {
            let key = disclosure_state_key(repo, pr, commit_hash, review_kind, scope);
            let record = DisclosureRecord {
                status: DisclosureStatus::Published,
                url: url.map(str::to_string),
                updated_at: time::OffsetDateTime::now_utc().unix_timestamp(),
            };
            let json = serde_json::to_string(&record)?;
            let mut table = write.open_table(DISCLOSURE_STATE)?;
            table.insert(key.as_str(), json.as_str())?;
        }
        write.commit()?;
        Ok(())
    })
}

fn parse_pr_state_key(key: &str) -> Option<(String, u64)> {
    if let Some((repo, rest)) = key.split_once('|')
        && let Some((pr_str, _review_kind)) = rest.split_once('|')
        && let Ok(pr) = pr_str.parse::<u64>()
    {
        return Some((repo.to_string(), pr));
    }

    if let Some((repo, pr_str)) = key.rsplit_once('_')
        && let Ok(pr) = pr_str.parse::<u64>()
    {
        return Some((repo.to_string(), pr));
    }

    None
}

fn with_retries<T, F>(mut action: F) -> Result<T>
where
    F: FnMut() -> Result<T>,
{
    let max_retries = 5;
    let mut delay = std::time::Duration::from_millis(50);

    for attempt in 0..max_retries {
        match action() {
            Ok(result) => return Ok(result),
            Err(e) => {
                if attempt == max_retries - 1 {
                    return Err(e).context("Max retries reached for database operation");
                }
                tracing::debug!(
                    "Database operation failed (attempt {}): {}. Retrying in {:?}...",
                    attempt + 1,
                    e,
                    delay
                );
                std::thread::sleep(delay);
                delay *= 2;
            }
        }
    }
    unreachable!()
}

/// Checks if a PR needs to be reviewed based on the stored commit hash.
/// Returns `ReviewDecision::FirstReview` if not reviewed before,
/// `ReviewDecision::ReReview` if reviewed on an older commit,
/// and `ReviewDecision::Skip` if it can be skipped.
pub fn should_review(
    db_path: &Path,
    repo: &str,
    pr: u64,
    current_hash: &str,
    review_kind: &str,
    force: bool,
    stale_after_secs: u64,
) -> Result<ReviewDecision> {
    should_review_inner(ShouldReviewInput {
        db_path,
        repo,
        pr,
        current_hash,
        review_kind,
        force,
        stale_after_secs,
        max_failed_retries: None,
    })
}

/// Checks if a PR needs review, bounding same-commit failed-review retries.
/// Whole-review attempts are separate from model/session retries. Delay starts
/// at five minutes, doubles after each failure, and caps at six hours.
pub fn review_retry_delay_secs(retries: u32) -> u64 {
    300_u64
        .saturating_mul(1_u64 << retries.min(16))
        .min(6 * 60 * 60)
}

fn retry_jitter(key: &str, window: u64) -> u64 {
    // Stable across processes and Rust versions, unlike RandomState.
    key.bytes().fold(0_u64, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(u64::from(byte))
    }) % window
}

fn migrate_review_retry(db_path: &Path, repo: &str, pr: u64, review_kind: &str) -> Result<()> {
    if !db_path.exists() {
        return Ok(());
    }
    with_retries(|| {
        let db = open_database(db_path)?;
        let write = db.begin_write()?;
        {
            let mut table = write.open_table(PR_STATE)?;
            let key = pr_state_key(repo, pr, review_kind);
            let previous = table
                .get(key.as_str())?
                .and_then(|value| serde_json::from_str::<ReviewMetadata>(value.value()).ok());
            if let Some(mut record) = previous
                && record.status == ReviewStatus::Failed
                && record.review_retry_version == 0
            {
                record.review_retry_version = 1;
                record.retry_count = 0;
                record.retry_not_before = Some(
                    time::OffsetDateTime::now_utc()
                        .unix_timestamp()
                        .saturating_add(300 + retry_jitter(&key, 3600) as i64),
                );
                // Preserve the attempt timestamp so fresh trusted mentions still
                // bypass this staggered migration delay.
                let json = serde_json::to_string(&record)?;
                table.insert(key.as_str(), json.as_str())?;
            }
        }
        write.commit()?;
        Ok(())
    })
}

pub fn should_review_with_retry_limit(
    db_path: &Path,
    repo: &str,
    pr: u64,
    current_hash: &str,
    review_kind: &str,
    stale_after_secs: u64,
    max_failed_retries: u32,
) -> Result<ReviewDecision> {
    migrate_review_retry(db_path, repo, pr, review_kind)?;
    should_review_inner(ShouldReviewInput {
        db_path,
        repo,
        pr,
        current_hash,
        review_kind,
        force: false,
        stale_after_secs,
        max_failed_retries: Some(max_failed_retries),
    })
}

fn should_review_inner(input: ShouldReviewInput<'_>) -> Result<ReviewDecision> {
    let ShouldReviewInput {
        db_path,
        repo,
        pr,
        current_hash,
        review_kind,
        force,
        stale_after_secs,
        max_failed_retries,
    } = input;

    if force {
        tracing::debug!("Force flag set, bypassing state check");
        return Ok(ReviewDecision::FirstReview);
    }

    if !db_path.exists() {
        tracing::debug!(
            "Database does not exist at {}, proceeding with review",
            db_path.display()
        );
        return Ok(ReviewDecision::FirstReview);
    }

    with_retries(|| {
        let db = open_database(db_path).context("Failed to open redb database")?;

        let read_txn = db.begin_read()?;
        let table = match read_txn.open_table(PR_STATE) {
            Ok(t) => t,
            Err(_) => {
                // Table doesn't exist yet, so no reviews have been recorded
                return Ok(ReviewDecision::FirstReview);
            }
        };

        let key = pr_state_key(repo, pr, review_kind);
        if let Some(value) = table.get(key.as_str())? {
            let json_str = value.value();
            match serde_json::from_str::<ReviewMetadata>(json_str) {
                Ok(metadata) => {
                    if metadata.status == "in_progress" {
                        let now = time::OffsetDateTime::now_utc().unix_timestamp();
                        let age_secs = now.saturating_sub(metadata.timestamp);
                        if age_secs as u64 > stale_after_secs {
                            tracing::warn!(
                                repo,
                                pr,
                                age_secs,
                                stale_after_secs,
                                "Found stale in_progress lock, checking retry eligibility"
                            );
                            // Fall through to commit hash check for newer commits.
                        } else {
                            tracing::debug!(repo, pr, "PR review is already in progress, skipping");
                            return Ok(ReviewDecision::Skip);
                        }
                    }
                    if metadata.commit_hash == current_hash {
                        if metadata.status == "failed" || metadata.status == "in_progress" {
                            if let Some(limit) = max_failed_retries {
                                let now = time::OffsetDateTime::now_utc().unix_timestamp();
                                let next_retry = metadata.retry_due_at(&key);
                                if metadata.needs_intervention
                                    || metadata.next_retry_count() > limit
                                    || now < next_retry
                                {
                                    tracing::debug!(
                                        repo,
                                        pr,
                                        retries = metadata.retry_count,
                                        limit,
                                        next_retry,
                                        "Whole-review retry deferred or exhausted"
                                    );
                                    return Ok(ReviewDecision::Skip);
                                }
                            }
                            tracing::info!(
                                repo = %repo,
                                pr = pr,
                                commit = %current_hash,
                                review_kind = %review_kind,
                                retries = metadata.retry_count,
                                "Retrying failed or interrupted review at the same commit"
                            );
                            return Ok(ReviewDecision::RetryFailed);
                        }

                        tracing::debug!(
                            commit = %current_hash,
                            model = %metadata.model,
                            findings = metadata.findings_count,
                            "PR has already been reviewed at this commit"
                        );
                        return Ok(ReviewDecision::Skip);
                    } else {
                        tracing::debug!(
                            old_commit = %metadata.commit_hash,
                            new_commit = %current_hash,
                            "New commit detected, proceeding with review"
                        );
                        return Ok(ReviewDecision::ReReview);
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to deserialize review metadata for {}, proceeding with review: {}",
                        key,
                        e
                    );
                    return Ok(ReviewDecision::FirstReview);
                }
            }
        }

        Ok(ReviewDecision::FirstReview)
    })
}

/// Only a completed review answers a trigger mention. Any other record keeps
/// the previous answered mention, so pending mentions survive failed attempts
/// and new pushes; a completed record never moves it backwards.
fn carry_answered_mention(metadata: &mut ReviewMetadata, previous: &ReviewMetadata) {
    let previous = previous.answered_mention_ts();
    metadata.answered_mention_ts = if metadata.status.is_completed() {
        metadata.answered_mention_ts().max(previous)
    } else {
        previous
    };
}

/// Records the completed review metadata in the database.
pub fn mark_reviewed(db_path: &Path, repo: &str, pr: u64, metadata: &ReviewMetadata) -> Result<()> {
    with_retries(|| {
        let db = open_database(db_path).context("Failed to open or create redb database")?;

        let write_txn = db.begin_write()?;
        {
            let mut pr_table = write_txn.open_table(PR_STATE)?;
            let pr_key = pr_state_key(repo, pr, &metadata.review_kind);
            let mut metadata = metadata.clone();
            let previous = pr_table
                .get(pr_key.as_str())?
                .and_then(|value| serde_json::from_str::<ReviewMetadata>(value.value()).ok());
            if let Some(previous) = previous {
                if metadata.buzz_thread.is_none() {
                    metadata.buzz_thread = previous.buzz_thread.clone();
                }
                carry_answered_mention(&mut metadata, &previous);
            }
            let json_str =
                serde_json::to_string(&metadata).context("Failed to serialize ReviewMetadata")?;
            pr_table.insert(pr_key.as_str(), json_str.as_str())?;

            let mut commit_table = write_txn.open_table(COMMIT_STATE)?;
            let commit_key = commit_state_key(repo, &metadata.commit_hash, &metadata.review_kind);
            commit_table.insert(commit_key.as_str(), json_str.as_str())?;
        }
        write_txn.commit()?;

        tracing::debug!("Successfully recorded review metadata in database");
        Ok(())
    })
}

/// Locks a PR for review by marking it as in_progress.
/// Returns true if the lock was acquired, false if it's already in progress by another process.
pub fn lock_for_review(
    db_path: &Path,
    repo: &str,
    pr: u64,
    commit_hash: &str,
    review_kind: &str,
    stale_after_secs: u64,
) -> Result<bool> {
    if !db_path.exists() {
        // Proceed and let open_database create it.
    }

    with_retries(|| {
        let db = open_database(db_path).context("Failed to open or create redb database")?;
        let write_txn = db.begin_write()?;

        {
            let mut pr_table = write_txn.open_table(PR_STATE)?;
            let key = pr_state_key(repo, pr, review_kind);

            if let Some(value) = pr_table.get(key.as_str())? {
                let json_str = value.value();
                #[allow(clippy::collapsible_if)]
                if let Ok(metadata) = serde_json::from_str::<ReviewMetadata>(json_str) {
                    if metadata.status == "in_progress" {
                        let now = time::OffsetDateTime::now_utc().unix_timestamp();
                        let age_secs = now - metadata.timestamp;
                        if age_secs as u64 <= stale_after_secs {
                            return Ok(false);
                        } else {
                            tracing::warn!(
                                repo,
                                pr,
                                age_secs,
                                stale_after_secs,
                                "Overwriting stale in_progress lock"
                            );
                        }
                    }
                }
            }

            let mut metadata = ReviewMetadata {
                repository: repo.to_string(),
                pr_number: pr,
                review_kind: review_kind.to_string(),
                commit_hash: commit_hash.to_string(),
                model: "daemon".to_string(),
                timestamp: time::OffsetDateTime::now_utc().unix_timestamp(),
                findings_count: 0,
                status: ReviewStatus::InProgress,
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
                is_rereview: false,
                time_reviewed: Some(
                    time::OffsetDateTime::now_utc()
                        .format(&time::format_description::well_known::Rfc3339)
                        .unwrap_or_default(),
                ),
                retry_count: 0,
                artifacts: ArtifactPaths::default(),
                disclosure_url: None,
                buzz_thread: None,
                failure_stage: None,
                review_retry_version: 1,
                retry_not_before: None,
                failure_class: None,
                needs_intervention: false,
                answered_mention_ts: None,
            };

            if let Some(value) = pr_table.get(key.as_str())? {
                let json_str = value.value();
                if let Ok(previous) = serde_json::from_str::<ReviewMetadata>(json_str) {
                    carry_answered_mention(&mut metadata, &previous);
                    metadata.buzz_thread = previous.buzz_thread.clone();
                    if previous.commit_hash == commit_hash
                        && (previous.status == "failed" || previous.status == "in_progress")
                    {
                        metadata.retry_count = previous.next_retry_count();
                    }
                }
            }

            let json_str =
                serde_json::to_string(&metadata).context("Failed to serialize ReviewMetadata")?;
            pr_table.insert(key.as_str(), json_str.as_str())?;
        }

        write_txn.commit()?;
        Ok(true)
    })
}

/// Retrieves review metadata for a specific commit hash.
pub fn get_pr_review(
    db_path: &Path,
    repo: &str,
    pr: u64,
    review_kind: &str,
) -> Result<Option<ReviewMetadata>> {
    if !db_path.exists() {
        return Ok(None);
    }

    with_retries(|| {
        let db = open_database(db_path).context("Failed to open redb database")?;
        let read_txn = db.begin_read()?;

        let table = match read_txn.open_table(PR_STATE) {
            Ok(t) => t,
            Err(_) => return Ok(None),
        };

        let key = pr_state_key(repo, pr, review_kind);
        if let Some(value) = table.get(key.as_str())? {
            let json_str = value.value();
            let metadata: ReviewMetadata = serde_json::from_str(json_str)?;
            Ok(Some(metadata))
        } else {
            Ok(None)
        }
    })
}

pub fn get_commit_review(
    db_path: &Path,
    repo: &str,
    commit_hash: &str,
    review_kind: &str,
) -> Result<Option<ReviewMetadata>> {
    if !db_path.exists() {
        return Ok(None);
    }

    with_retries(|| {
        let db = open_database(db_path).context("Failed to open redb database")?;
        let read_txn = db.begin_read()?;

        let table = match read_txn.open_table(COMMIT_STATE) {
            Ok(t) => t,
            Err(_) => return Ok(None),
        };

        let key = commit_state_key(repo, commit_hash, review_kind);
        if let Some(value) = table.get(key.as_str())? {
            let json_str = value.value();
            let metadata: ReviewMetadata = serde_json::from_str(json_str)?;
            Ok(Some(metadata))
        } else {
            Ok(None)
        }
    })
}

/// Retrieves all reviewed PRs from the database.
pub fn list_reviews(db_path: &Path) -> Result<Vec<(String, u64, ReviewMetadata)>> {
    if !db_path.exists() {
        return Ok(Vec::new());
    }

    with_retries(|| {
        let db = open_database(db_path).context("Failed to open redb database")?;
        let read_txn = db.begin_read()?;

        let table = match read_txn.open_table(PR_STATE) {
            Ok(t) => t,
            Err(_) => return Ok(Vec::new()),
        };

        let mut reviews = Vec::new();
        for item in table.iter()? {
            let (key_guard, value_guard) = item?;
            let key = key_guard.value();

            if let Some((repo, pr)) = parse_pr_state_key(key) {
                let json_str = value_guard.value();
                if let Ok(metadata) = serde_json::from_str::<ReviewMetadata>(json_str) {
                    reviews.push((repo, pr, metadata));
                }
            }
        }

        // Sort by timestamp descending (newest first)
        reviews.sort_by_key(|b| std::cmp::Reverse(b.2.timestamp));

        Ok(reviews)
    })
}

pub fn find_review_by_buzz_thread(
    db_path: &Path,
    channel_id: &str,
    root_event_id: &str,
) -> Result<Option<ReviewMetadata>> {
    Ok(list_reviews(db_path)?
        .into_iter()
        .find_map(|(_, _, metadata)| match metadata.buzz_thread.as_ref() {
            Some(thread)
                if thread.channel_id == channel_id
                    && thread.root_event_id.eq_ignore_ascii_case(root_event_id) =>
            {
                Some(metadata)
            }
            _ => None,
        }))
}

pub fn get_or_initialize_buzz_question_cursor(db_path: &Path, now: i64) -> Result<i64> {
    with_retries(|| {
        let db = open_database(db_path).context("Failed to open redb database")?;
        let write = db.begin_write()?;
        let cursor = {
            let mut table = write.open_table(BUZZ_QUESTION_CURSOR)?;
            let existing = table
                .get(BUZZ_QUESTION_CURSOR_KEY)?
                .map(|value| value.value());
            match existing {
                Some(value) => value,
                None => {
                    table.insert(BUZZ_QUESTION_CURSOR_KEY, now)?;
                    now
                }
            }
        };
        write.commit()?;
        Ok(cursor)
    })
}

pub fn buzz_question_processed(db_path: &Path, event_id: &str) -> Result<bool> {
    if !db_path.exists() {
        return Ok(false);
    }

    with_retries(|| {
        let db = open_database(db_path).context("Failed to open redb database")?;
        let read = db.begin_read()?;
        let table = match read.open_table(BUZZ_QUESTION_STATE) {
            Ok(table) => table,
            Err(_) => return Ok(false),
        };
        Ok(table.get(event_id)?.is_some())
    })
}

pub fn record_buzz_question(
    db_path: &Path,
    event_id: &str,
    timestamp: i64,
    answer_event_id: Option<&str>,
) -> Result<()> {
    with_retries(|| {
        let db = open_database(db_path).context("Failed to open redb database")?;
        let write = db.begin_write()?;
        {
            let receipt = BuzzQuestionReceipt {
                question_event_id: event_id.to_string(),
                answer_event_id: answer_event_id.map(str::to_string),
                timestamp,
            };
            let json = serde_json::to_string(&receipt)?;
            let mut questions = write.open_table(BUZZ_QUESTION_STATE)?;
            questions.insert(event_id, json.as_str())?;

            let mut cursors = write.open_table(BUZZ_QUESTION_CURSOR)?;
            let current = cursors
                .get(BUZZ_QUESTION_CURSOR_KEY)?
                .map(|value| value.value())
                .unwrap_or(timestamp);
            cursors.insert(BUZZ_QUESTION_CURSOR_KEY, current.max(timestamp))?;
        }
        write.commit()?;
        Ok(())
    })
}

#[derive(Clone)]
pub struct RedbStateStore {
    database: Arc<Database>,
    db_path: PathBuf,
}

impl RedbStateStore {
    pub fn open(db_path: impl Into<PathBuf>, reports_dir: Option<&Path>) -> Result<Self> {
        let db_path = db_path.into();
        let existed = db_path.exists();
        let database = open_database(&db_path)?;
        let store = Self { database, db_path };
        store.migrate_if_needed(existed, reports_dir)?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.db_path
    }

    fn migrate_if_needed(&self, existed: bool, reports_dir: Option<&Path>) -> Result<()> {
        let current_version = {
            let read = self.database.begin_read()?;
            match read.open_table(SCHEMA_VERSION) {
                Ok(table) => table.get("schema")?.map(|value| value.value()),
                Err(_) => None,
            }
        };
        if current_version == Some(CURRENT_SCHEMA_VERSION) {
            return Ok(());
        }
        if let Some(version) = current_version
            && version > CURRENT_SCHEMA_VERSION
        {
            anyhow::bail!(
                "State database schema {version} is newer than supported schema {CURRENT_SCHEMA_VERSION}"
            );
        }

        if existed {
            let backup = migration_backup_path(&self.db_path);
            std::fs::copy(&self.db_path, &backup).with_context(|| {
                format!(
                    "Failed to back up state database to {} before migration",
                    backup.display()
                )
            })?;
        }

        let write = self.database.begin_write()?;
        migrate_table(&write, PR_STATE, reports_dir, true)?;
        migrate_table(&write, COMMIT_STATE, reports_dir, false)?;
        {
            let mut schema = write.open_table(SCHEMA_VERSION)?;
            schema.insert("schema", CURRENT_SCHEMA_VERSION)?;
        }
        write
            .commit()
            .context("Failed to commit state database migration")
    }

    pub async fn get(
        &self,
        repository: &str,
        pr_number: u64,
        review_kind: &str,
    ) -> Result<Option<ReviewRecord>> {
        let database = Arc::clone(&self.database);
        let key = pr_state_key(repository, pr_number, review_kind);
        tokio::task::spawn_blocking(move || read_record(&database, PR_STATE, &key))
            .await
            .context("State read task failed")?
    }

    pub async fn list(&self) -> Result<Vec<ReviewRecord>> {
        let database = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let read = database.begin_read()?;
            let table = match read.open_table(PR_STATE) {
                Ok(table) => table,
                Err(_) => return Ok(Vec::new()),
            };
            let mut records = Vec::new();
            for item in table.iter()? {
                let (_, value) = item?;
                records.push(serde_json::from_str::<ReviewRecord>(value.value())?);
            }
            records.sort_by_key(|record| std::cmp::Reverse(record.timestamp));
            Ok(records)
        })
        .await
        .context("State list task failed")?
    }

    pub async fn recover_interrupted(&self) -> Result<usize> {
        let database = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let write = database.begin_write()?;
            let mut recovered = Vec::new();
            {
                let mut table = write.open_table(PR_STATE)?;
                for item in table.iter()? {
                    let (key, value) = item?;
                    let mut record: ReviewRecord = serde_json::from_str(value.value())?;
                    if record.status == ReviewStatus::InProgress {
                        record.status = ReviewStatus::Failed;
                        record.failure_stage = Some("daemon-restarted".to_string());
                        record.timestamp = time::OffsetDateTime::now_utc().unix_timestamp();
                        recovered.push((key.value().to_string(), serde_json::to_string(&record)?));
                    }
                }
                for (key, value) in &recovered {
                    table.insert(key.as_str(), value.as_str())?;
                }
            }
            write.commit()?;
            Ok(recovered.len())
        })
        .await
        .context("State recovery task failed")?
    }

    pub async fn try_claim(&self, mut record: ReviewRecord, stale_after_secs: u64) -> Result<bool> {
        let database = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let write = database.begin_write()?;
            let key = pr_state_key(&record.repository, record.pr_number, &record.review_kind);
            {
                let mut table = write.open_table(PR_STATE)?;
                if let Some(value) = table.get(key.as_str())? {
                    let previous: ReviewRecord = serde_json::from_str(value.value())?;
                    record.buzz_thread = previous.buzz_thread.clone();
                    if previous.status == ReviewStatus::InProgress {
                        let age = time::OffsetDateTime::now_utc()
                            .unix_timestamp()
                            .saturating_sub(previous.timestamp)
                            as u64;
                        if age <= stale_after_secs {
                            return Ok(false);
                        }
                    }
                    if previous.commit_hash == record.commit_hash
                        && matches!(
                            previous.status,
                            ReviewStatus::Failed | ReviewStatus::InProgress
                        )
                    {
                        record.retry_count = previous.next_retry_count();
                    }
                }
                record.status = ReviewStatus::InProgress;
                record.timestamp = time::OffsetDateTime::now_utc().unix_timestamp();
                let json = serde_json::to_string(&record)?;
                table.insert(key.as_str(), json.as_str())?;
            }
            write.commit()?;
            Ok(true)
        })
        .await
        .context("State claim task failed")?
    }

    pub async fn complete(&self, record: ReviewRecord) -> Result<()> {
        self.write_terminal(record).await
    }

    pub async fn fail(&self, mut record: ReviewRecord, stage: &str) -> Result<()> {
        record.status = ReviewStatus::Failed;
        record.failure_stage = Some(stage.to_string());
        self.write_terminal(record).await
    }

    async fn write_terminal(&self, mut record: ReviewRecord) -> Result<()> {
        let database = Arc::clone(&self.database);
        tokio::task::spawn_blocking(move || {
            let write = database.begin_write()?;
            {
                let mut prs = write.open_table(PR_STATE)?;
                let key = pr_state_key(&record.repository, record.pr_number, &record.review_kind);
                if record.buzz_thread.is_none() {
                    record.buzz_thread = prs
                        .get(key.as_str())?
                        .and_then(|value| serde_json::from_str::<ReviewRecord>(value.value()).ok())
                        .and_then(|previous| previous.buzz_thread);
                }
                let json = serde_json::to_string(&record)?;
                prs.insert(key.as_str(), json.as_str())?;
                let mut commits = write.open_table(COMMIT_STATE)?;
                let key =
                    commit_state_key(&record.repository, &record.commit_hash, &record.review_kind);
                commits.insert(key.as_str(), json.as_str())?;
            }
            write.commit()?;
            Ok(())
        })
        .await
        .context("State write task failed")?
    }
}

fn migration_backup_path(path: &Path) -> PathBuf {
    let mut backup = path.as_os_str().to_os_string();
    backup.push(".v1.backup");
    PathBuf::from(backup)
}

fn read_record(
    database: &Database,
    table: TableDefinition<&str, &str>,
    key: &str,
) -> Result<Option<ReviewRecord>> {
    let read = database.begin_read()?;
    let table = match read.open_table(table) {
        Ok(table) => table,
        Err(_) => return Ok(None),
    };
    Ok(table
        .get(key)?
        .map(|value| serde_json::from_str(value.value()))
        .transpose()?)
}

fn migrate_table(
    write: &redb::WriteTransaction,
    definition: TableDefinition<&str, &str>,
    reports_dir: Option<&Path>,
    pr_table: bool,
) -> Result<()> {
    let mut table = write.open_table(definition)?;
    let mut migrated = Vec::new();
    for item in table.iter()? {
        let (key, value) = item?;
        let mut record: ReviewRecord = serde_json::from_str(value.value())
            .with_context(|| format!("Failed to migrate state record {}", key.value()))?;
        if pr_table && let Some((repository, pr_number)) = parse_pr_state_key(key.value()) {
            record.repository = repository;
            record.pr_number = pr_number;
        }
        if record.artifacts.markdown.is_none()
            && let Some(root) = reports_dir
        {
            record.artifacts = discover_legacy_artifacts(root, &record);
        }
        migrated.push((key.value().to_string(), serde_json::to_string(&record)?));
    }
    for (key, value) in migrated {
        table.insert(key.as_str(), value.as_str())?;
    }
    Ok(())
}

fn discover_legacy_artifacts(root: &Path, record: &ReviewRecord) -> ArtifactPaths {
    let mut paths = ArtifactPaths::default();
    let repo = record.repository.replace('/', "_");
    let hash = record.commit_hash.chars().take(7).collect::<String>();
    let legacy_stem = if record.review_kind == DEFAULT_REVIEW_KIND {
        format!("{repo}_PR{}_{}_report", record.pr_number, hash)
    } else {
        format!(
            "{repo}_PR{}_{}_{}_report",
            record.pr_number, hash, record.review_kind
        )
    };
    let run_prefix = format!("{repo}_PR{}_{}", record.pr_number, record.review_kind);
    for candidate in walk_files(root) {
        let name = candidate
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let in_matching_run = candidate
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(&run_prefix));
        if name == format!("{legacy_stem}.md") || (in_matching_run && name == "report.md") {
            paths.markdown = Some(to_absolute(candidate));
        } else if name == format!("{legacy_stem}.json")
            || (in_matching_run && name == "report.json")
        {
            paths.structured_json = Some(to_absolute(candidate));
        } else if name == format!("{legacy_stem}.policy.json")
            || (in_matching_run && name == "report.policy.json")
        {
            paths.policy_json = Some(to_absolute(candidate));
        } else if in_matching_run && name == "nspawn.log" {
            paths.sandbox_log = Some(to_absolute(candidate));
        }
    }
    paths
}

fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut pending = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(path) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

fn to_absolute(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir().map_or(path.clone(), |directory| directory.join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STALE_AFTER_SECS: u64 = 2_400;

    fn metadata(commit_hash: &str, status: &str, retry_count: u32) -> ReviewMetadata {
        metadata_with_timestamp(
            commit_hash,
            status,
            retry_count,
            time::OffsetDateTime::now_utc().unix_timestamp(),
        )
    }

    fn metadata_with_timestamp(
        commit_hash: &str,
        status: &str,
        retry_count: u32,
        timestamp: i64,
    ) -> ReviewMetadata {
        ReviewMetadata {
            repository: "owner/repo".to_string(),
            pr_number: 42,
            review_kind: "security".to_string(),
            commit_hash: commit_hash.to_string(),
            model: "test".to_string(),
            timestamp,
            findings_count: 0,
            status: status.parse().unwrap_or(ReviewStatus::Failed),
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
            is_rereview: false,
            time_reviewed: None,
            retry_count,
            artifacts: ArtifactPaths::default(),
            disclosure_url: None,
            buzz_thread: None,
            failure_stage: None,
            review_retry_version: 1,
            retry_not_before: None,
            failure_class: None,
            needs_intervention: false,
            answered_mention_ts: None,
        }
    }

    #[test]
    fn whole_review_backoff_is_increasing_capped_and_durable() {
        assert_eq!(review_retry_delay_secs(0), 300);
        assert_eq!(review_retry_delay_secs(1), 600);
        assert_eq!(review_retry_delay_secs(2), 1200);
        assert_eq!(review_retry_delay_secs(u32::MAX), 21600);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry.redb");
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let check = |hash: &str| {
            should_review_with_retry_limit(
                &path,
                "owner/repo",
                42,
                hash,
                "security",
                STALE_AFTER_SECS,
                5,
            )
            .unwrap()
        };
        mark_reviewed(
            &path,
            "owner/repo",
            42,
            &metadata_with_timestamp("head", "failed", 0, now),
        )
        .unwrap();
        assert_eq!(check("head"), ReviewDecision::Skip);
        assert_eq!(check("new-head"), ReviewDecision::ReReview);
        // Each API call reopens the database; scheduling survives that restart.
        assert_eq!(check("head"), ReviewDecision::Skip);
        mark_reviewed(
            &path,
            "owner/repo",
            42,
            &metadata_with_timestamp("head", "failed", 0, now - 360),
        )
        .unwrap();
        assert_eq!(check("head"), ReviewDecision::RetryFailed);
        mark_reviewed(
            &path,
            "owner/repo",
            42,
            &metadata_with_timestamp("head", "failed", 1, now - 360),
        )
        .unwrap();
        assert_eq!(check("head"), ReviewDecision::Skip);
    }

    #[test]
    fn legacy_failed_reviews_get_one_durable_staggered_migration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.redb");
        let mut old = metadata_with_timestamp("head", "failed", 100, 100);
        old.review_retry_version = 0;
        mark_reviewed(&path, "owner/repo", 42, &old).unwrap();
        let check = || {
            should_review_with_retry_limit(
                &path,
                "owner/repo",
                42,
                "head",
                "security",
                STALE_AFTER_SECS,
                5,
            )
            .unwrap()
        };
        assert_eq!(check(), ReviewDecision::Skip);
        let migrated = get_pr_review(&path, "owner/repo", 42, "security")
            .unwrap()
            .unwrap();
        assert_eq!(migrated.timestamp, 100);
        assert_eq!(migrated.retry_count, 0);
        assert_eq!(migrated.review_retry_version, 1);
        assert!(
            migrated.retry_not_before.unwrap() > time::OffsetDateTime::now_utc().unix_timestamp()
        );
        assert_eq!(check(), ReviewDecision::Skip);
        assert_eq!(
            get_pr_review(&path, "owner/repo", 42, "security")
                .unwrap()
                .unwrap()
                .retry_not_before,
            migrated.retry_not_before
        );
        assert_ne!(
            retry_jitter("owner/repo|1", 3600),
            retry_jitter("owner/repo|2", 3600)
        );
    }

    #[test]
    fn default_review_kind_uses_legacy_keys() {
        assert_eq!(
            pr_state_key("owner/repo", 42, DEFAULT_REVIEW_KIND),
            "owner/repo_42"
        );
        assert_eq!(
            commit_state_key("owner/repo", "abcdef", DEFAULT_REVIEW_KIND),
            "owner/repo_abcdef"
        );
    }

    #[test]
    fn relative_database_path_uses_current_directory_registry_key() {
        assert_eq!(
            database_registry_key(Path::new("state.redb")).unwrap(),
            std::env::current_dir().unwrap().join("state.redb")
        );
    }

    #[test]
    fn persona_review_kind_uses_scoped_keys() {
        assert_eq!(
            pr_state_key("owner/repo", 42, "security"),
            "owner/repo|42|security"
        );
        assert_eq!(
            commit_state_key("owner/repo", "abcdef", "security"),
            "owner/repo|abcdef|security"
        );
    }

    #[test]
    fn list_key_parser_reads_legacy_and_scoped_pr_keys() {
        assert_eq!(
            parse_pr_state_key("owner/repo_42"),
            Some(("owner/repo".to_string(), 42))
        );
        assert_eq!(
            parse_pr_state_key("owner/repo|42|security"),
            Some(("owner/repo".to_string(), 42))
        );
    }

    #[test]
    fn failed_review_retries_until_limit() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let repo = "owner/repo";
        let pr = 42;
        let commit = "abcdef";
        let review_kind = "security";

        mark_reviewed(
            &db_path,
            repo,
            pr,
            &metadata_with_timestamp(commit, "failed", 2, 0),
        )
        .unwrap();

        assert_eq!(
            should_review_with_retry_limit(
                &db_path,
                repo,
                pr,
                commit,
                review_kind,
                STALE_AFTER_SECS,
                3
            )
            .unwrap(),
            ReviewDecision::RetryFailed
        );
        assert_eq!(
            should_review_with_retry_limit(
                &db_path,
                repo,
                pr,
                commit,
                review_kind,
                STALE_AFTER_SECS,
                2
            )
            .unwrap(),
            ReviewDecision::Skip
        );
    }

    #[test]
    fn exhausted_review_requires_a_new_commit_or_explicit_trigger() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let repo = "owner/repo";
        let pr = 42;
        let commit = "abcdef";
        let review_kind = "security";

        mark_reviewed(
            &db_path,
            repo,
            pr,
            &metadata_with_timestamp(commit, "failed", 3, 0),
        )
        .unwrap();

        assert_eq!(
            should_review_with_retry_limit(
                &db_path,
                repo,
                pr,
                commit,
                review_kind,
                STALE_AFTER_SECS,
                3
            )
            .unwrap(),
            ReviewDecision::Skip
        );
    }

    #[test]
    fn stale_in_progress_review_retries_same_commit() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let repo = "owner/repo";
        let pr = 42;
        let commit = "abcdef";
        let review_kind = "security";

        mark_reviewed(
            &db_path,
            repo,
            pr,
            &metadata_with_timestamp(commit, "in_progress", 0, 0),
        )
        .unwrap();

        assert_eq!(
            should_review_with_retry_limit(
                &db_path,
                repo,
                pr,
                commit,
                review_kind,
                STALE_AFTER_SECS,
                3
            )
            .unwrap(),
            ReviewDecision::RetryFailed
        );
    }

    #[test]
    fn stale_in_progress_review_obeys_retry_backoff() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let check = |commit| {
            should_review_with_retry_limit(
                &db_path,
                "owner/repo",
                42,
                commit,
                "security",
                STALE_AFTER_SECS,
                5,
            )
            .unwrap()
        };

        // A crashed fourth retry is stale before its 80-minute backoff expires.
        // Exercise both the computed deadline and an explicitly stored deadline.
        for explicit_deadline in [false, true] {
            let mut crashed = metadata_with_timestamp(
                "head",
                "in_progress",
                4,
                now - STALE_AFTER_SECS as i64 - 60,
            );
            if explicit_deadline {
                // Ensure the stored deadline takes precedence over the fallback.
                crashed.timestamp = now - 10_000;
                crashed.retry_not_before = Some(now + 600);
            }
            mark_reviewed(&db_path, "owner/repo", 42, &crashed).unwrap();
            assert_eq!(check("head"), ReviewDecision::Skip);
            assert_eq!(check("head"), ReviewDecision::Skip);
            assert_eq!(check("new-head"), ReviewDecision::ReReview);

            // Advance the persisted schedule without sleeping.
            if explicit_deadline {
                crashed.retry_not_before = Some(now - 60);
            } else {
                crashed.timestamp = now - 10_000;
            }
            mark_reviewed(&db_path, "owner/repo", 42, &crashed).unwrap();
            assert_eq!(check("head"), ReviewDecision::RetryFailed);

            crashed.retry_count = 5;
            mark_reviewed(&db_path, "owner/repo", 42, &crashed).unwrap();
            assert_eq!(check("head"), ReviewDecision::Skip);
        }
    }

    #[test]
    fn fresh_in_progress_review_skips_same_commit() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let repo = "owner/repo";
        let pr = 42;
        let commit = "abcdef";
        let review_kind = "security";

        mark_reviewed(&db_path, repo, pr, &metadata(commit, "in_progress", 0)).unwrap();

        assert_eq!(
            should_review_with_retry_limit(
                &db_path,
                repo,
                pr,
                commit,
                review_kind,
                STALE_AFTER_SECS,
                3
            )
            .unwrap(),
            ReviewDecision::Skip
        );
    }

    #[test]
    fn in_progress_claim_holds_until_stale_after_elapses() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let repo = "owner/repo";
        let pr = 42;
        let commit = "abcdef";
        let review_kind = "security";
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let stale_after = STALE_AFTER_SECS as i64;

        let live = metadata_with_timestamp(commit, "in_progress", 0, now - stale_after + 60);
        mark_reviewed(&db_path, repo, pr, &live).unwrap();
        assert_eq!(
            should_review_with_retry_limit(
                &db_path,
                repo,
                pr,
                commit,
                review_kind,
                STALE_AFTER_SECS,
                3
            )
            .unwrap(),
            ReviewDecision::Skip
        );
        // A newer commit must not take over a claim that may still be running.
        assert!(
            !lock_for_review(&db_path, repo, pr, "newer", review_kind, STALE_AFTER_SECS).unwrap()
        );

        let abandoned = metadata_with_timestamp(commit, "in_progress", 0, now - stale_after - 60);
        mark_reviewed(&db_path, repo, pr, &abandoned).unwrap();
        assert_eq!(
            should_review_with_retry_limit(
                &db_path,
                repo,
                pr,
                commit,
                review_kind,
                STALE_AFTER_SECS,
                3
            )
            .unwrap(),
            ReviewDecision::RetryFailed
        );
        assert!(
            lock_for_review(&db_path, repo, pr, "newer", review_kind, STALE_AFTER_SECS).unwrap()
        );
    }

    #[test]
    fn rereview_preserves_buzz_thread_delivery_state() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let repo = "owner/repo";
        let pr = 42;
        let review_kind = "security";
        let mut first = metadata("old-commit", "confirmed", 0);
        first.buzz_thread = Some(BuzzThreadState {
            channel_id: "private".to_string(),
            root_event_id: "root-event".to_string(),
            published_finding_keys: vec!["finding-key".to_string()],
        });
        mark_reviewed(&db_path, repo, pr, &first).unwrap();

        assert!(
            lock_for_review(
                &db_path,
                repo,
                pr,
                "new-commit",
                review_kind,
                STALE_AFTER_SECS
            )
            .unwrap()
        );
        let locked = get_pr_review(&db_path, repo, pr, review_kind)
            .unwrap()
            .unwrap();
        assert_eq!(locked.buzz_thread, first.buzz_thread);

        let completed = metadata("new-commit", "confirmed", 0);
        mark_reviewed(&db_path, repo, pr, &completed).unwrap();
        let stored = get_pr_review(&db_path, repo, pr, review_kind)
            .unwrap()
            .unwrap();
        assert_eq!(stored.buzz_thread, first.buzz_thread);
    }

    #[test]
    fn buzz_thread_lookup_is_scoped_to_channel_and_root() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let mut review = metadata("commit", "confirmed", 0);
        review.buzz_thread = Some(BuzzThreadState {
            channel_id: "private".to_string(),
            root_event_id: "ABCDEF".to_string(),
            published_finding_keys: Vec::new(),
        });
        mark_reviewed(&db_path, "owner/repo", 42, &review).unwrap();

        let found = find_review_by_buzz_thread(&db_path, "private", "abcdef")
            .unwrap()
            .unwrap();
        assert_eq!(found.repository, "owner/repo");
        assert!(
            find_review_by_buzz_thread(&db_path, "public", "abcdef")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn buzz_question_receipts_deduplicate_and_advance_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");

        assert_eq!(
            get_or_initialize_buzz_question_cursor(&db_path, 100).unwrap(),
            100
        );
        assert!(!buzz_question_processed(&db_path, "question").unwrap());

        record_buzz_question(&db_path, "question", 120, Some("answer")).unwrap();

        assert!(buzz_question_processed(&db_path, "question").unwrap());
        assert_eq!(
            get_or_initialize_buzz_question_cursor(&db_path, 200).unwrap(),
            120
        );
    }

    #[test]
    fn retry_lock_increments_failed_review_retry_count() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let repo = "owner/repo";
        let pr = 42;
        let commit = "abcdef";
        let review_kind = "security";

        mark_reviewed(&db_path, repo, pr, &metadata(commit, "failed", 0)).unwrap();

        assert!(
            lock_for_review(&db_path, repo, pr, commit, review_kind, STALE_AFTER_SECS).unwrap()
        );

        let locked = get_pr_review(&db_path, repo, pr, review_kind)
            .unwrap()
            .unwrap();
        assert_eq!(locked.status, "in_progress");
        assert_eq!(locked.retry_count, 1);
    }

    #[test]
    fn retry_lock_increments_stale_in_progress_retry_count() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let repo = "owner/repo";
        let pr = 42;
        let commit = "abcdef";
        let review_kind = "security";

        mark_reviewed(
            &db_path,
            repo,
            pr,
            &metadata_with_timestamp(commit, "in_progress", 1, 0),
        )
        .unwrap();

        assert!(
            lock_for_review(&db_path, repo, pr, commit, review_kind, STALE_AFTER_SECS).unwrap()
        );

        let locked = get_pr_review(&db_path, repo, pr, review_kind)
            .unwrap()
            .unwrap();
        assert_eq!(locked.status, "in_progress");
        assert_eq!(locked.retry_count, 2);
    }

    #[test]
    fn provider_unavailable_failures_do_not_use_up_review_retries() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let (repo, pr, commit, kind) = ("owner/repo", 42, "abcdef", "security");
        let limit = 2;
        let check = || {
            should_review_with_retry_limit(
                &db_path,
                repo,
                pr,
                commit,
                kind,
                STALE_AFTER_SECS,
                limit,
            )
            .unwrap()
        };

        // The last allowed retry failed while the provider was unavailable.
        let mut failed = metadata(commit, "failed", limit);
        failed.schedule_failure(FailureClass::ProviderUnavailable, false, limit);
        assert_eq!(
            failed.failure_class,
            Some(FailureClass::ProviderUnavailable)
        );
        assert!(!failed.needs_intervention);
        assert_eq!(failed.retry_not_before, Some(failed.timestamp));
        assert_eq!(failed.next_retry_count(), limit);
        mark_reviewed(&db_path, repo, pr, &failed).unwrap();
        assert_eq!(check(), ReviewDecision::RetryFailed);

        assert!(lock_for_review(&db_path, repo, pr, commit, kind, STALE_AFTER_SECS).unwrap());
        let locked = get_pr_review(&db_path, repo, pr, kind).unwrap().unwrap();
        assert_eq!(
            locked.retry_count, limit,
            "the unavailable attempt is not counted"
        );
        assert_eq!(locked.failure_class, None);

        // The same attempt failing for a review reason exhausts the budget.
        let mut failed = metadata(commit, "failed", limit);
        failed.schedule_failure(FailureClass::Review, false, limit);
        assert!(failed.needs_intervention);
        assert_eq!(failed.retry_not_before, None);
        mark_reviewed(&db_path, repo, pr, &failed).unwrap();
        assert_eq!(check(), ReviewDecision::Skip);
    }

    #[test]
    fn fatal_failures_wait_for_intervention_even_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let mut fatal = metadata("abcdef", "failed", 0);
        fatal.schedule_failure(FailureClass::Provider, true, 5);
        mark_reviewed(&db_path, "owner/repo", 42, &fatal).unwrap();
        assert_eq!(
            should_review_with_retry_limit(
                &db_path,
                "owner/repo",
                42,
                "abcdef",
                "security",
                STALE_AFTER_SECS,
                5,
            )
            .unwrap(),
            ReviewDecision::Skip
        );
        assert_eq!(
            should_review_with_retry_limit(
                &db_path,
                "owner/repo",
                42,
                "new-commit",
                "security",
                STALE_AFTER_SECS,
                5,
            )
            .unwrap(),
            ReviewDecision::ReReview
        );
    }

    #[test]
    fn scheduled_failures_back_off_and_flag_fatal_errors() {
        let mut failed = metadata("abcdef", "failed", 1);
        failed.schedule_failure(FailureClass::Provider, false, 5);
        assert_eq!(failed.status, ReviewStatus::Failed);
        assert!(!failed.needs_intervention);
        let delay = failed.retry_not_before.unwrap() - failed.timestamp;
        assert!((600..660).contains(&delay), "{delay}");

        // Auth or quota failures require an operator and have no automatic retry.
        let mut fatal = metadata("abcdef", "failed", 0);
        fatal.schedule_failure(FailureClass::Provider, true, 5);
        assert!(fatal.needs_intervention);
        assert!(fatal.retry_not_before.is_none());

        // Records written before classification keep the old accounting.
        let legacy: ReviewRecord = serde_json::from_value(serde_json::json!({
            "commit_hash": "abcdef",
            "model": "m",
            "timestamp": 0,
            "findings_count": 0,
            "status": "failed",
            "severity": "none",
            "pr_classification": "none",
            "retry_count": 3
        }))
        .unwrap();
        assert_eq!(legacy.failure_class, None);
        assert!(!legacy.needs_intervention);
        assert_eq!(legacy.next_retry_count(), 4);
    }

    #[test]
    fn legacy_state_operations_share_database_with_open_store() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let _store = RedbStateStore::open(&db_path, None).unwrap();
        let record = metadata("abcdef", "confirmed", 0);

        mark_reviewed(&db_path, "owner/repo", 42, &record).unwrap();

        assert_eq!(
            should_review(
                &db_path,
                "owner/repo",
                42,
                "abcdef",
                "security",
                false,
                STALE_AFTER_SECS
            )
            .unwrap(),
            ReviewDecision::Skip
        );
        assert_eq!(list_reviews(&db_path).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn atomic_competing_claims_have_one_winner() {
        let temp = tempfile::tempdir().unwrap();
        let store = RedbStateStore::open(temp.path().join("state.redb"), None).unwrap();
        let mut record = metadata("abc123", "queued", 0);
        record.repository = "owner/repo".to_string();
        record.pr_number = 7;

        let (first, second) = tokio::join!(
            store.try_claim(record.clone(), STALE_AFTER_SECS),
            store.try_claim(record, STALE_AFTER_SECS)
        );
        assert_ne!(first.unwrap(), second.unwrap());
        assert_eq!(
            store
                .get("owner/repo", 7, "security")
                .await
                .unwrap()
                .unwrap()
                .status,
            ReviewStatus::InProgress
        );
    }

    #[tokio::test]
    async fn startup_recovery_marks_interrupted_reviews_failed() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let store = RedbStateStore::open(&db_path, None).unwrap();
        let interrupted = metadata("interrupted", "in_progress", 1);
        let completed = metadata("completed", "confirmed", 0);
        mark_reviewed(&db_path, "owner/repo", 42, &interrupted).unwrap();
        mark_reviewed(&db_path, "owner/other", 7, &completed).unwrap();

        assert_eq!(store.recover_interrupted().await.unwrap(), 1);
        let recovered = store
            .get("owner/repo", 42, "security")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.status, ReviewStatus::Failed);
        assert_eq!(recovered.failure_stage.as_deref(), Some("daemon-restarted"));
        assert_eq!(
            store
                .get("owner/other", 7, "security")
                .await
                .unwrap()
                .unwrap()
                .status,
            ReviewStatus::Confirmed
        );
    }

    #[test]
    fn disclosure_journal_reuses_published_receipts() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let target = ("owner/repo", 42, "abcdef", "security", "pr-comment");

        assert_eq!(
            begin_disclosure(&db_path, target.0, target.1, target.2, target.3, target.4,).unwrap(),
            DisclosureClaim::Publish { recovering: false }
        );
        assert_eq!(
            begin_disclosure(&db_path, target.0, target.1, target.2, target.3, target.4,).unwrap(),
            DisclosureClaim::Publish { recovering: true }
        );

        finish_disclosure(
            &db_path,
            target.0,
            target.1,
            target.2,
            target.3,
            target.4,
            Some("https://github.com/owner/repo/pull/42#pullrequestreview-1"),
        )
        .unwrap();
        assert_eq!(
            begin_disclosure(&db_path, target.0, target.1, target.2, target.3, target.4,).unwrap(),
            DisclosureClaim::Published(Some(
                "https://github.com/owner/repo/pull/42#pullrequestreview-1".to_string()
            ))
        );
    }

    #[test]
    fn disclosure_keys_are_unambiguous() {
        assert_ne!(
            disclosure_state_key("a|b", 1, "c", "d", "e"),
            disclosure_state_key("a", 1, "b|c", "d", "e")
        );
    }

    #[test]
    fn migration_backs_up_and_discovers_legacy_report() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.redb");
        let reports = temp.path().join("reports");
        std::fs::create_dir(&reports).unwrap();
        let report = reports.join("owner_repo_PR42_abc1234_security_report.md");
        std::fs::write(&report, "report").unwrap();
        let legacy = metadata("abc1234", "confirmed", 0);
        mark_reviewed(&db_path, "owner/repo", 42, &legacy).unwrap();

        let store = RedbStateStore::open(&db_path, Some(&reports)).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let migrated = runtime
            .block_on(store.get("owner/repo", 42, "security"))
            .unwrap()
            .unwrap();

        assert_eq!(migrated.repository, "owner/repo");
        assert_eq!(migrated.pr_number, 42);
        assert_eq!(migrated.artifacts.markdown, Some(report));
        assert!(migration_backup_path(&db_path).exists());
    }
}
