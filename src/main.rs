use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::{EnvFilter, fmt};

use fiach::config::{FiachConfig, MultiString};
use fiach::disclose::ReportMode;
use fiach::execution::ReviewExecutor;
use fiach::{broker, daemon, disclose, persona, review, server, state};

fn parse_report_mode(value: &str) -> Result<ReportMode> {
    ReportMode::from_str(value).map_err(|error| anyhow::anyhow!(error))
}

fn parse_persona_sources(values: Vec<String>) -> Vec<persona::PersonaSource> {
    values
        .into_iter()
        .map(|value| match persona::PersonaSource::from_str(&value) {
            Ok(source) => source,
            Err(never) => match never {},
        })
        .collect()
}

fn resolve_personas(
    cli_persona: Option<String>,
    cfg_persona: Option<MultiString>,
    cfg_personas: Option<MultiString>,
    buzz_enabled: bool,
) -> Vec<persona::PersonaSource> {
    let values = cli_persona
        .map(MultiString::Single)
        .or(cfg_personas)
        .or(cfg_persona)
        .map(|personas| personas.to_vec())
        .unwrap_or_else(|| {
            if buzz_enabled {
                vec![
                    "builtin:pr-review".to_string(),
                    "builtin:security".to_string(),
                ]
            } else {
                vec!["builtin:security".to_string()]
            }
        });

    parse_persona_sources(values)
}

fn resolve_review_lanes(cli_lanes: Option<String>, cfg_lanes: Option<MultiString>) -> Vec<String> {
    cli_lanes
        .map(MultiString::Single)
        .or(cfg_lanes)
        .map(|lanes| lanes.to_vec())
        .unwrap_or_default()
}

fn ensure_summary_lane(lanes: &mut Vec<String>, buzz: Option<&fiach::config::BuzzConfig>) {
    if buzz.is_some()
        && !lanes
            .iter()
            .any(|lane| matches!(lane.trim(), "summary" | "pr-summary"))
    {
        lanes.insert(0, "summary".to_string());
    }
}

fn resolve_review_lane_prompts(
    mut cfg_prompts: HashMap<String, String>,
    json_prompts: Option<String>,
) -> Result<HashMap<String, String>> {
    if let Some(json) = json_prompts {
        let prompts: HashMap<String, String> =
            serde_json::from_str(&json).map_err(|error| anyhow::anyhow!(error))?;
        cfg_prompts.extend(prompts);
    }
    Ok(cfg_prompts)
}

fn review_kind_for(persona: &persona::PersonaSource, use_persona_kind: bool) -> String {
    if use_persona_kind {
        persona.review_kind()
    } else {
        state::DEFAULT_REVIEW_KIND.to_string()
    }
}

fn output_for_persona(
    output: Option<PathBuf>,
    persona: &persona::PersonaSource,
    use_persona_kind: bool,
) -> Option<PathBuf> {
    if !use_persona_kind {
        return output;
    }

    let path = output?;
    let review_kind = persona.review_kind();
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("md");
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("report");
    let file_name = format!("{stem}.{review_kind}.{extension}");
    Some(path.with_file_name(file_name))
}

/// Fiach — Autonomous AI-powered PR reviewer using oi-kit.
#[derive(Parser, Debug)]
#[command(name = "fiach", version, about)]
struct Cli {
    /// Path to a TOML configuration file
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Internal sandbox entrypoint that relays model broker sockets to
    /// loopback ports and runs a command with provider variables set.
    #[command(hide = true)]
    BrokerBridge {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Triage issues and optionally publish labels and verified draft fixes
    Issues {
        /// Poll continuously instead of processing once
        #[arg(long)]
        watch: bool,
        /// Process one issue (requires exactly one configured repository)
        #[arg(long)]
        issue: Option<u64>,
    },
    /// Inspect stored coverage judgments in an offline state database (no API calls)
    IssueCoverage {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        issue: u64,
        #[arg(long)]
        candidate: Option<u64>,
    },
    /// Internal isolated issue worker
    #[command(hide = true)]
    IssueWorker {
        #[arg(long)]
        input: PathBuf,
    },
    /// Run a review for a single PR
    Review {
        /// Repository: owner/name for GitHub or https://host/owner/name for Forgejo
        #[arg(long)]
        repo: String,

        /// PR number to review
        #[arg(long)]
        pr: u64,

        /// Model to use with the selected provider
        #[arg(long)]
        model: Option<String>,

        /// oi-kit provider to use (openrouter, anthropic, openai, google)
        #[arg(long)]
        provider: Option<String>,

        /// Model to use for the verifier pass. Defaults to --model.
        #[arg(long)]
        verifier_model: Option<String>,

        /// Provider to use for the verifier pass. Defaults to --provider.
        #[arg(long)]
        verifier_provider: Option<String>,

        /// Suppress verified findings that existing PR discussion already reported
        #[arg(long)]
        dedupe_existing_comments: Option<bool>,

        /// Path to write the review report. If not provided, defaults to
        /// "./reports/PR{pr_number}_{commit_hash}.md" in the current working directory.
        #[arg(long)]
        output: Option<PathBuf>,

        /// Explicitly instruct the agent to use a specific skill.
        #[arg(long)]
        with_skill: Option<String>,

        /// Path to the persona prompt file or builtin. Can be comma-separated.
        #[arg(long)]
        persona: Option<String>,

        /// Comma-separated review lanes to run as inspection-only oi-kit sessions before the coordinator submits findings
        #[arg(long)]
        review_lanes: Option<String>,

        /// Maximum concurrent lanes, including the mandatory persona and optional summary
        #[arg(long)]
        max_review_lanes: Option<usize>,

        /// Maximum number of turns for the agent (prevents runaway costs)
        #[arg(long)]
        max_turns: Option<u32>,

        /// Context window in tokens that compaction measures against. Defaults to the provider's value.
        #[arg(long)]
        context_limit: Option<std::num::NonZeroUsize>,

        /// Verifier context window in tokens. Defaults to --context-limit unless --verifier-model is set.
        #[arg(long)]
        verifier_context_limit: Option<std::num::NonZeroUsize>,

        /// Timeout in minutes for each review phase (lanes, verifier, duplicate decisions)
        #[arg(long)]
        timeout_mins: Option<u64>,

        /// Timeout in minutes per lane attempt (timed-out lanes are not replaced; phase timeout still applies)
        #[arg(long)]
        lane_timeout_mins: Option<std::num::NonZeroU64>,

        /// Path to the redb state database
        #[arg(long)]
        db_path: Option<PathBuf>,

        /// Force a review even if the commit has already been reviewed
        #[arg(long)]
        force: bool,

        /// In-session provider retries: how often one agent session re-prompts after a transient model error
        #[arg(long)]
        max_retries: Option<u32>,

        /// Initial delay in seconds before an in-session provider retry (doubles each retry)
        #[arg(long)]
        retry_delay_secs: Option<u64>,

        /// Mode for reporting findings
        #[arg(long)]
        report_mode: Option<String>,

        /// Sync repository for SyncPr mode (e.g., kelbie/security-audits)
        #[arg(long)]
        sync_repo: Option<String>,

        /// Notify even if no findings are found
        #[arg(long)]
        notify_on_empty: Option<bool>,

        /// Approve or request changes based on open findings, and post a
        /// follow-up review and thread replies when earlier findings are
        /// resolved
        #[arg(long)]
        review_verdicts: Option<bool>,

        /// GitHub reaction to add when review starts (e.g. eyes, rocket)
        #[arg(long)]
        review_start_reaction: Option<String>,

        /// GitHub reaction to add when review completes with no findings
        #[arg(long)]
        no_findings_reaction: Option<String>,

        /// Run a verifier pass before disclosure when findings are present
        #[arg(long)]
        verify_findings: Option<bool>,

        /// Maximum budget in USD for this review
        #[arg(long)]
        max_cost: Option<f64>,

        /// Fallback input token price per 1M tokens (USD) when costs are unavailable
        #[arg(long)]
        input_price: Option<f64>,

        /// Fallback output token price per 1M tokens (USD) when costs are unavailable
        #[arg(long)]
        output_price: Option<f64>,

        /// Internal: skip DB state checks and persistence for sandbox child reviews
        #[arg(long, hide = true)]
        sandbox_child: bool,

        /// Internal: host-staged workspace and PR inputs for sandbox child reviews
        #[arg(long, hide = true, requires = "sandbox_child")]
        staged_review: Option<PathBuf>,

        /// Internal: JSON map of review lane prompts for sandbox child reviews
        #[arg(long, hide = true)]
        review_lane_prompts_json: Option<String>,

        /// Internal: JSON map of optional lane applicability conditions
        #[arg(long, hide = true)]
        review_lane_conditions_json: Option<String>,

        /// Internal: write structured sandbox review result to JSON
        #[arg(long, hide = true)]
        result_json: Option<PathBuf>,

        /// Internal: persona-scoped state/report identity for sandbox child reviews
        #[arg(long, hide = true)]
        review_kind: Option<String>,
    },
    /// Run as a daemon that polls for open PRs
    Daemon {
        /// Comma-separated GitHub owner/name or Forgejo HTTPS repository URLs
        #[arg(long)]
        repos: Option<String>,

        /// Interval in seconds between polling cycles
        #[arg(long)]
        interval: Option<u64>,

        /// Model to use with the selected provider
        #[arg(long)]
        model: Option<String>,

        /// oi-kit provider to use (openrouter, anthropic, openai, google)
        #[arg(long)]
        provider: Option<String>,

        /// Model to use for the verifier pass. Defaults to --model.
        #[arg(long)]
        verifier_model: Option<String>,

        /// Provider to use for the verifier pass. Defaults to --provider.
        #[arg(long)]
        verifier_provider: Option<String>,

        /// Suppress verified findings that existing PR discussion already reported
        #[arg(long)]
        dedupe_existing_comments: Option<bool>,

        /// Explicitly instruct the agent to use a specific skill.
        #[arg(long)]
        with_skill: Option<String>,

        /// Path to the persona prompt file or builtin. Can be comma-separated.
        #[arg(long)]
        persona: Option<String>,

        /// Comma-separated review lanes to run as inspection-only oi-kit sessions before the coordinator submits findings
        #[arg(long)]
        review_lanes: Option<String>,

        /// Maximum concurrent lanes, including the mandatory persona and optional summary
        #[arg(long)]
        max_review_lanes: Option<usize>,

        /// Maximum number of turns for the agent
        #[arg(long)]
        max_turns: Option<u32>,

        /// Context window in tokens that compaction measures against. Defaults to the provider's value.
        #[arg(long)]
        context_limit: Option<std::num::NonZeroUsize>,

        /// Verifier context window in tokens. Defaults to --context-limit unless --verifier-model is set.
        #[arg(long)]
        verifier_context_limit: Option<std::num::NonZeroUsize>,

        /// Timeout in minutes for each review session
        #[arg(long)]
        timeout_mins: Option<u64>,

        /// Timeout in minutes per lane attempt (timed-out lanes are not replaced; phase timeout still applies)
        #[arg(long)]
        lane_timeout_mins: Option<std::num::NonZeroU64>,

        /// Path to the redb state database
        #[arg(long)]
        db_path: Option<PathBuf>,

        /// In-session provider retries: how often one agent session re-prompts after a transient model error. Distinct from --max-review-retries
        #[arg(long)]
        max_retries: Option<u32>,

        /// Whole-review retries per commit after a failed review attempt, with backoff from five minutes to six hours. Distinct from --max-retries. Failures while the provider circuit is open do not count; a fresh trusted mention resets the limit
        #[arg(long)]
        max_review_retries: Option<u32>,

        /// Initial delay in seconds before an in-session provider retry (doubles each retry)
        #[arg(long)]
        retry_delay_secs: Option<u64>,

        /// Consecutive transient provider failures (429, 408, 5xx, connection errors) that open the provider circuit and pause review dispatch; 0 disables the breaker
        #[arg(long)]
        provider_failure_threshold: Option<u32>,

        /// Seconds between probe calls while the provider circuit is open
        #[arg(long)]
        provider_probe_interval_secs: Option<u64>,

        /// Directory to store reports (defaults to "./reports" in current dir if not provided)
        #[arg(long)]
        out_dir: Option<PathBuf>,

        /// Mode for reporting findings
        #[arg(long)]
        report_mode: Option<String>,

        /// Sync repository for SyncPr mode (e.g., kelbie/security-audits)
        #[arg(long)]
        sync_repo: Option<String>,

        /// Notify even if no findings are found
        #[arg(long)]
        notify_on_empty: Option<bool>,

        /// Approve or request changes based on open findings, and post a
        /// follow-up review and thread replies when earlier findings are
        /// resolved
        #[arg(long)]
        review_verdicts: Option<bool>,

        /// GitHub reaction to add when review starts (e.g. eyes, rocket)
        #[arg(long)]
        review_start_reaction: Option<String>,

        /// GitHub reaction to add when review completes with no findings
        #[arg(long)]
        no_findings_reaction: Option<String>,

        /// Run a verifier pass before disclosure when findings are present
        #[arg(long)]
        verify_findings: Option<bool>,

        /// Maximum budget in USD for each review
        #[arg(long)]
        max_cost: Option<f64>,

        /// State of PRs to review (open, merged, closed, or all)
        #[arg(long)]
        pr_state: Option<String>,

        /// Comma-separated list of PRs to skip (e.g., "123,org/repo#456")
        #[arg(long)]
        skip_prs: Option<String>,

        /// Comma-separated list of GitHub author associations allowed to trigger reviews
        #[arg(long)]
        allowed_author_associations: Option<String>,

        /// Maximum number of PR reviews to run concurrently per polling query. 0 means unlimited.
        #[arg(long)]
        max_workers: Option<usize>,

        /// Whether to include drafts alongside ready PRs. Default is false.
        #[arg(long)]
        drafts: Option<bool>,

        /// Fallback input token price per 1M tokens (USD) when costs are unavailable
        #[arg(long)]
        input_price: Option<f64>,

        /// Fallback output token price per 1M tokens (USD) when costs are unavailable
        #[arg(long)]
        output_price: Option<f64>,

        /// Number of days to look back for updated PRs
        #[arg(long)]
        updated_within_days: Option<u32>,

        /// Whether to add an updated:>= filter to PR discovery
        #[arg(long)]
        filter_by_updated: Option<bool>,

        /// Username whose @-mention triggers a review (e.g. "fiach-bot").
        /// When set, the daemon only picks up PRs where this user is mentioned
        /// (or requested for review when --trigger-review-request is also set).
        #[arg(long)]
        trigger_mention: Option<String>,

        /// Username whose PR review request triggers a review (e.g. "fiach-bot").
        /// When set, the daemon only picks up PRs where this user is requested
        /// as a reviewer (or @-mentioned when --trigger-mention is also set).
        #[arg(long)]
        trigger_review_request: Option<String>,

        /// Comma-separated usernames allowed to trigger reviews by mentioning
        /// or requesting a review from the trigger account. Defaults to users
        /// matching --allowed-author-associations.
        #[arg(long)]
        allowed_mention_users: Option<String>,

        /// Maximum number of matching PRs to discover per repository and state
        #[arg(long)]
        pr_limit: Option<u32>,

        /// Rootfs path for sandboxed execution via systemd-nspawn
        #[arg(long)]
        sandbox_rootfs: Option<PathBuf>,

        /// Network mode for sandbox (e.g. host, bridge, private, veth)
        #[arg(long)]
        sandbox_network: Option<String>,

        /// Extra arguments to pass to systemd-nspawn
        #[arg(long)]
        sandbox_extra_args: Option<Vec<String>>,

        /// Port for the interactive web server (defaults to 3000)
        #[arg(long)]
        port: Option<u16>,
    },
    /// List history of reviewed PRs
    History {
        /// Path to the redb state database
        #[arg(long)]
        db_path: Option<PathBuf>,

        /// Filter by repository (GitHub owner/name or Forgejo HTTPS URL)
        #[arg(long)]
        repo: Option<String>,

        /// Output in JSON format instead of a table
        #[arg(long)]
        json: bool,
    },
}

// oi-kit-providers logs failed provider responses verbatim at warn from http_status, and
// they can echo prompt content. Fiach logs metadata-only request diagnostics.
const DEFAULT_LOG_FILTER: &str = "fiach=info,goose=warn,oi_kit=warn,rmcp=warn,sacp=warn,reqwest=warn,hyper=warn,oi_kit_providers::http_status=error";

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    // The bridge only relays sockets and runs the job; the job loads its own
    // configuration and tracing.
    if let Commands::BrokerBridge { manifest, command } = &cli.command {
        let cancel = CancellationToken::new();
        let signal_cancel = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                signal_cancel.cancel();
            }
        });
        let status = fiach::broker::run_bridge(manifest, command, cancel).await?;
        std::process::exit(status.code().unwrap_or(1));
    }
    // Dependency feature unification enables both built-in Rustls providers.
    // Select one before any TLS client or server configuration is constructed.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    // Load .env file if present (non-fatal if missing)
    let _ = dotenvy::dotenv();

    // Initialize tracing (respects RUST_LOG env var, defaults to info)
    fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER)),
        )
        .with_target(false)
        .with_ansi(false)
        .init();

    fiach::request_diagnostics::install()?;

    // Load config
    let config = FiachConfig::load(cli.config.as_deref())?;

    let cancel_token = CancellationToken::new();
    let cloned_token = cancel_token.clone();

    tokio::spawn(async move {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %error, "Failed to listen for Ctrl-C");
            return;
        }
        tracing::warn!("Ctrl-C received, shutting down...");
        cloned_token.cancel();
    });

    match cli.command {
        // Handled before app initialization.
        Commands::BrokerBridge { .. } => Ok(()),
        Commands::Issues { watch, issue } => {
            let config = FiachConfig::load(cli.config.as_deref())?;
            let issues = config
                .issues
                .ok_or_else(|| anyhow::anyhow!("Missing [issues] configuration"))?;
            fiach::issues::run(issues, watch, issue, cancel_token).await
        }
        Commands::IssueCoverage {
            state,
            repo,
            issue,
            candidate,
        } => fiach::issues::inspect_coverage(&state, &repo, issue, candidate),
        Commands::IssueWorker { input } => fiach::issues::run_child(input, cancel_token).await,
        Commands::Review {
            repo,
            pr,
            model,
            provider,
            verifier_model,
            verifier_provider,
            dedupe_existing_comments,
            output,
            with_skill,
            persona,
            review_lanes,
            max_review_lanes,
            max_turns,
            context_limit,
            verifier_context_limit,
            timeout_mins,
            lane_timeout_mins,
            db_path,
            force,
            max_retries,
            retry_delay_secs,
            report_mode,
            sync_repo,
            notify_on_empty,
            review_verdicts,
            review_start_reaction,
            no_findings_reaction,
            verify_findings,
            max_cost,
            input_price,
            output_price,
            sandbox_child,
            staged_review,
            review_lane_prompts_json,
            review_lane_conditions_json,
            result_json,
            review_kind,
        } => {
            let rev_cfg = config.review.unwrap_or_default();
            let buzz_config = rev_cfg.buzz.clone();

            let model = model
                .or(rev_cfg.model)
                .unwrap_or_else(|| "google/gemini-3.1-pro-preview".to_string());
            let provider = provider
                .or(rev_cfg.provider)
                .unwrap_or_else(|| "openrouter".to_string());
            let verifier_model = verifier_model.or(rev_cfg.verifier_model);
            let verifier_provider = verifier_provider.or(rev_cfg.verifier_provider);
            let dedupe_existing_comments = dedupe_existing_comments
                .or(rev_cfg.dedupe_existing_comments)
                .unwrap_or(true);
            let personas = resolve_personas(
                persona,
                rev_cfg.persona,
                rev_cfg.personas,
                buzz_config.is_some(),
            );
            let mut review_lanes = resolve_review_lanes(review_lanes, rev_cfg.review_lanes);
            ensure_summary_lane(&mut review_lanes, buzz_config.as_ref());
            let review_lane_prompts =
                resolve_review_lane_prompts(rev_cfg.review_lane_prompts, review_lane_prompts_json)?;
            let review_lane_conditions = resolve_review_lane_prompts(
                rev_cfg.review_lane_conditions,
                review_lane_conditions_json,
            )?;
            let max_review_lanes = max_review_lanes.or(rev_cfg.max_review_lanes).unwrap_or(3);
            let use_persona_kind = personas.len() > 1 || buzz_config.is_some();
            let report_mode_str = report_mode
                .or(rev_cfg.report_mode)
                .unwrap_or_else(|| "local".to_string());
            let report_mode = parse_report_mode(&report_mode_str)?;
            let output = output.or(rev_cfg.output);
            let skill = with_skill.or(rev_cfg.with_skill);
            let db_path = db_path
                .or(rev_cfg.db_path)
                .unwrap_or_else(|| PathBuf::from("fiach.redb"));

            tracing::info!(
                repo = %repo,
                pr = pr,
                provider = %provider,
                model = %model,
                output = ?output,
                with_skill = ?skill,
                personas = ?personas,
                review_lanes = ?review_lanes,
                review_lane_prompts = review_lane_prompts.len(),
                max_review_lanes = max_review_lanes,
                "Starting single PR review"
            );

            for persona in personas {
                let params = review::ReviewParams {
                    repo: repo.clone(),
                    pr_number: pr,
                    model: model.clone(),
                    provider: provider.clone(),
                    verifier_model: verifier_model.clone(),
                    verifier_provider: verifier_provider.clone(),
                    dedupe_existing_comments,
                    output: output_for_persona(output.clone(), &persona, use_persona_kind),
                    skill: skill.clone(),
                    persona: persona.clone(),
                    review_lanes: review_lanes.clone(),
                    review_lane_prompts: review_lane_prompts.clone(),
                    review_lane_conditions: review_lane_conditions.clone(),
                    max_review_lanes,
                    max_turns: max_turns.or(rev_cfg.max_turns).unwrap_or(60),
                    context_limit: context_limit.or(rev_cfg.context_limit),
                    verifier_context_limit: verifier_context_limit
                        .or(rev_cfg.verifier_context_limit),
                    timeout_mins: timeout_mins.or(rev_cfg.timeout_mins).unwrap_or(30),
                    lane_timeout_mins: lane_timeout_mins.or(rev_cfg.lane_timeout_mins),
                    db_path: db_path.clone(),
                    review_kind: review_kind
                        .clone()
                        .unwrap_or_else(|| review_kind_for(&persona, use_persona_kind)),
                    force: force || rev_cfg.force.unwrap_or(false),
                    max_retries: max_retries.or(rev_cfg.max_retries).unwrap_or(3),
                    retry_delay_secs: retry_delay_secs.or(rev_cfg.retry_delay_secs).unwrap_or(10),
                    disclose_config: disclose::DiscloseConfig {
                        mode: report_mode.clone(),
                        sync_repo: sync_repo.clone().or(rev_cfg.sync_repo.clone()),
                        notify_on_empty: notify_on_empty
                            .or(rev_cfg.notify_on_empty)
                            .unwrap_or(false),
                        review_verdicts: review_verdicts
                            .or(rev_cfg.review_verdicts)
                            .unwrap_or(false),
                        reactions: disclose::ReactionConfig::with_defaults(
                            review_start_reaction
                                .clone()
                                .or(rev_cfg.review_start_reaction.clone()),
                            no_findings_reaction
                                .clone()
                                .or(rev_cfg.no_findings_reaction.clone()),
                        ),
                    },
                    buzz_config: buzz_config.clone(),
                    verify_findings: verify_findings.or(rev_cfg.verify_findings).unwrap_or(true),
                    context_groups: config.context_groups.clone(),
                    max_cost_usd: max_cost.or(rev_cfg.max_cost_usd),
                    input_price_per_m: input_price.or(rev_cfg.input_price_per_m),
                    output_price_per_m: output_price.or(rev_cfg.output_price_per_m),
                    is_rereview: false,
                    trigger_mention_node_id: None,
                    execution: review::ReviewExecution {
                        skip_state_check: sandbox_child,
                        persist_side_effects: false,
                        result_json: output_for_persona(
                            result_json.clone(),
                            &persona,
                            use_persona_kind,
                        ),
                        staged_review: staged_review.clone(),
                    },
                };

                if sandbox_child {
                    let _ = review::run_review(params, cancel_token.clone()).await?;
                } else {
                    let finalization = fiach::finalizer::FinalizationSpec::from(&params);
                    let executor = fiach::execution::LocalReviewExecutor;
                    if let Some(outcome) = executor
                        .execute(
                            fiach::execution::ReviewSpec { params },
                            cancel_token.clone(),
                        )
                        .await?
                    {
                        fiach::finalizer::ReviewFinalizer
                            .finalize(&finalization, outcome, cancel_token.clone())
                            .await?;
                    }
                }
            }
            Ok(())
        }
        Commands::Daemon {
            repos,
            interval,
            model,
            provider,
            verifier_model,
            verifier_provider,
            dedupe_existing_comments,
            with_skill,
            persona,
            review_lanes,
            max_review_lanes,
            max_turns,
            context_limit,
            verifier_context_limit,
            timeout_mins,
            lane_timeout_mins,
            db_path,
            max_retries,
            max_review_retries,
            retry_delay_secs,
            provider_failure_threshold,
            provider_probe_interval_secs,
            out_dir,
            report_mode,
            sync_repo,
            notify_on_empty,
            review_verdicts,
            review_start_reaction,
            no_findings_reaction,
            verify_findings,
            max_cost,
            pr_state,
            skip_prs,
            allowed_author_associations,
            max_workers,
            drafts,
            input_price,
            output_price,
            updated_within_days,
            filter_by_updated,
            trigger_mention,
            trigger_review_request,
            allowed_mention_users,
            pr_limit,
            sandbox_rootfs,
            sandbox_network,
            sandbox_extra_args,
            port,
        } => {
            let daemon_cfg = config.daemon.unwrap_or_default();
            let _ = fiach::config::RuntimeConfig::resolve_daemon(&daemon_cfg)?;
            let buzz_config = daemon_cfg.buzz.clone();

            let repos_str = repos
                .or_else(|| daemon_cfg.repos.map(|r| r.join(",")))
                .unwrap_or_else(|| "".to_string());
            if repos_str.is_empty() {
                anyhow::bail!(
                    "No repositories specified. Provide them via --repos or config file."
                );
            }

            let model = model
                .or(daemon_cfg.model)
                .unwrap_or_else(|| "google/gemini-3.1-pro-preview".to_string());
            let provider = provider
                .or(daemon_cfg.provider)
                .unwrap_or_else(|| "openrouter".to_string());
            let verifier_model = verifier_model.or(daemon_cfg.verifier_model);
            let verifier_provider = verifier_provider.or(daemon_cfg.verifier_provider);
            let dedupe_existing_comments = dedupe_existing_comments
                .or(daemon_cfg.dedupe_existing_comments)
                .unwrap_or(true);
            let personas = resolve_personas(
                persona,
                daemon_cfg.persona,
                daemon_cfg.personas,
                buzz_config.is_some(),
            );
            let mut review_lanes = resolve_review_lanes(review_lanes, daemon_cfg.review_lanes);
            ensure_summary_lane(&mut review_lanes, buzz_config.as_ref());
            let review_lane_prompts = daemon_cfg.review_lane_prompts;
            let review_lane_conditions = daemon_cfg.review_lane_conditions;
            let max_review_lanes = max_review_lanes
                .or(daemon_cfg.max_review_lanes)
                .unwrap_or(3);
            let report_mode_str = report_mode
                .or(daemon_cfg.report_mode)
                .unwrap_or_else(|| "local".to_string());
            let report_mode = parse_report_mode(&report_mode_str)?;

            let interval_secs = interval.or(daemon_cfg.interval).unwrap_or(300);
            let pr_states = pr_state
                .map(|s| {
                    s.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .or_else(|| daemon_cfg.pr_state.as_ref().map(|ps| ps.to_vec()))
                .unwrap_or_else(|| vec!["open".to_string()]);

            let mut skip_prs_list = daemon_cfg.skip_prs.unwrap_or_default();
            if let Some(s) = skip_prs {
                skip_prs_list.extend(s.split(',').map(|s| s.trim().to_string()));
            }

            let allowed_author_associations = allowed_author_associations
                .map(|s| {
                    s.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                })
                .or(daemon_cfg.allowed_author_associations)
                .unwrap_or_else(|| {
                    vec![
                        "COLLABORATOR".to_string(),
                        "CONTRIBUTOR".to_string(),
                        "MEMBER".to_string(),
                        "OWNER".to_string(),
                    ]
                });
            let max_workers = max_workers.or(daemon_cfg.max_workers).unwrap_or(1);
            let trigger_mention = trigger_mention
                .or(daemon_cfg.trigger_mention)
                .map(|s| s.trim().trim_start_matches('@').to_string())
                .filter(|s| !s.is_empty());
            let trigger_review_request = trigger_review_request
                .or(daemon_cfg.trigger_review_request)
                .map(|s| s.trim().trim_start_matches('@').to_string())
                .filter(|s| !s.is_empty());
            let allowed_mention_users = allowed_mention_users
                .map(|s| {
                    s.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                })
                .or(daemon_cfg.allowed_mention_users)
                .unwrap_or_default();

            let provider_failure_threshold = provider_failure_threshold
                .or(daemon_cfg.provider_failure_threshold)
                .unwrap_or(broker::DEFAULT_CIRCUIT_FAILURE_THRESHOLD);
            let provider_probe_interval = provider_probe_interval_secs
                .or(daemon_cfg.provider_probe_interval_secs)
                .map_or(broker::DEFAULT_CIRCUIT_PROBE_INTERVAL, |secs| {
                    std::time::Duration::from_secs(secs.max(1))
                });
            let verify = verify_findings
                .or(daemon_cfg.verify_findings)
                .unwrap_or(true);
            let provider_circuit = broker::CircuitBreaker::new(
                daemon::provider_circuit_providers(&provider, verifier_provider.as_deref(), verify),
                provider_failure_threshold,
                provider_probe_interval,
            );

            tracing::info!(
                repos = %repos_str,
                interval_secs = interval_secs,
                provider_failure_threshold,
                provider_probe_interval_secs = provider_probe_interval.as_secs(),
                provider = %provider,
                model = %model,
                personas = ?personas,
                review_lanes = ?review_lanes,
                review_lane_prompts = review_lane_prompts.len(),
                max_review_lanes = max_review_lanes,
                pr_states = ?pr_states,
                skip_prs = ?skip_prs_list,
                allowed_author_associations = ?allowed_author_associations,
                max_workers = max_workers,
                trigger_mention = ?trigger_mention,
                trigger_review_request = ?trigger_review_request,
                allowed_mention_users = ?allowed_mention_users,
                "Starting fiach daemon"
            );

            let params = daemon::DaemonParams {
                repos: repos_str,
                interval: interval_secs,
                provider,
                model,
                verifier_provider,
                verifier_model,
                dedupe_existing_comments,
                skill: with_skill.or(daemon_cfg.with_skill),
                personas,
                review_lanes,
                review_lane_prompts,
                review_lane_conditions,
                max_review_lanes,
                max_turns: max_turns.or(daemon_cfg.max_turns).unwrap_or(60),
                context_limit: context_limit.or(daemon_cfg.context_limit),
                verifier_context_limit: verifier_context_limit
                    .or(daemon_cfg.verifier_context_limit),
                timeout_mins: timeout_mins.or(daemon_cfg.timeout_mins).unwrap_or(30),
                lane_timeout_mins: lane_timeout_mins.or(daemon_cfg.lane_timeout_mins),
                db_path: db_path
                    .clone()
                    .or(daemon_cfg.db_path)
                    .unwrap_or_else(|| PathBuf::from("fiach.redb")),
                max_retries: max_retries.or(daemon_cfg.max_retries).unwrap_or(3),
                max_review_retries: max_review_retries
                    .or(daemon_cfg.max_review_retries)
                    .unwrap_or(5),
                retry_delay_secs: retry_delay_secs
                    .or(daemon_cfg.retry_delay_secs)
                    .unwrap_or(10),
                provider_circuit,
                out_dir: out_dir
                    .or(daemon_cfg.out_dir)
                    .or_else(|| Some(PathBuf::from("reports"))),
                disclose_config: disclose::DiscloseConfig {
                    mode: report_mode,
                    sync_repo: sync_repo.or(daemon_cfg.sync_repo),
                    notify_on_empty: notify_on_empty
                        .or(daemon_cfg.notify_on_empty)
                        .unwrap_or(false),
                    review_verdicts: review_verdicts
                        .or(daemon_cfg.review_verdicts)
                        .unwrap_or(false),
                    reactions: disclose::ReactionConfig::with_defaults(
                        review_start_reaction.or(daemon_cfg.review_start_reaction),
                        no_findings_reaction.or(daemon_cfg.no_findings_reaction),
                    ),
                },
                buzz_config,
                verify_findings: verify,
                context_groups: config.context_groups,
                pr_states,
                skip_prs: skip_prs_list,
                allowed_author_associations,
                max_workers,
                drafts: drafts.or(daemon_cfg.drafts).or(Some(false)), // Default to false
                max_cost_usd: max_cost.or(daemon_cfg.max_cost_usd),
                input_price_per_m: input_price.or(daemon_cfg.input_price_per_m),
                output_price_per_m: output_price.or(daemon_cfg.output_price_per_m),
                updated_within_days: updated_within_days
                    .or(daemon_cfg.updated_within_days)
                    .unwrap_or(120),
                filter_by_updated: filter_by_updated
                    .or(daemon_cfg.filter_by_updated)
                    .unwrap_or(true),
                trigger_mention,
                trigger_review_request,
                allowed_mention_users,
                pr_limit: pr_limit.or(daemon_cfg.pr_limit).unwrap_or(1000),
                sandbox_rootfs: sandbox_rootfs.or(daemon_cfg.sandbox_rootfs),
                sandbox_network: sandbox_network.or(daemon_cfg.sandbox_network),
                sandbox_extra_args: sandbox_extra_args.or(daemon_cfg.sandbox_extra_args),
            };

            let port = port.or(daemon_cfg.port).unwrap_or(3000);
            let reports_dir = params
                .out_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("reports"));
            let state_store = std::sync::Arc::new(state::RedbStateStore::open(
                params.db_path.clone(),
                Some(&reports_dir),
            )?);
            let recovered = state_store.recover_interrupted().await?;
            if recovered > 0 {
                tracing::warn!(
                    reviews = recovered,
                    "Recovered reviews interrupted by the previous daemon process"
                );
            }
            let params = std::sync::Arc::new(params);
            let scheduler = daemon::start_review_scheduler(
                std::sync::Arc::clone(&params),
                cancel_token.clone(),
            );
            let app_state = server::AppState {
                state_store,
                scheduler: scheduler.clone(),
                provider_circuit: params.provider_circuit.clone(),
                server_token: std::env::var("FIACH_SERVER_TOKEN")
                    .ok()
                    .filter(|token| !token.trim().is_empty()),
            };

            tokio::spawn(async move {
                if let Err(e) = server::start_server(port, app_state).await {
                    tracing::error!("Web server error: {}", e);
                }
            });

            if let Some(issues) = config.issues {
                issues.validate()?;
                let issue_cancel = cancel_token.clone();
                let issue_reviews = daemon::GeneratedReviewQueue::new(&params, scheduler.clone());
                tokio::select! {
                    result = daemon::run_daemon(params, scheduler, cancel_token.clone()) => {
                        cancel_token.cancel();
                        result
                    }
                    result = fiach::issues::run_with_reviews(issues, true, None, issue_cancel, Some(issue_reviews)) => {
                        cancel_token.cancel();
                        result
                    }
                }
            } else {
                tracing::info!("Issue polling disabled: no [issues] configuration");
                daemon::run_daemon(params, scheduler, cancel_token).await
            }
        }
        Commands::History {
            db_path,
            repo,
            json,
        } => {
            let db_path = db_path.unwrap_or_else(|| PathBuf::from("fiach.redb"));
            let reviews = state::list_reviews(&db_path)?;

            let filtered_reviews: Vec<_> = if let Some(r) = repo {
                reviews
                    .into_iter()
                    .filter(|(repo_name, _, _)| repo_name == &r)
                    .collect()
            } else {
                reviews
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&filtered_reviews)?);
            } else {
                println!(
                    "{:<20} | {:<5} | {:<10} | {:<10} | {:<10} | {:<8} | {:<10} | Cost",
                    "Repository", "PR", "Commit", "Type", "Status", "Findings", "Severity"
                );
                println!(
                    "{:-<20}-+-{:-<5}-+-{:-<10}-+-{:-<10}-+-{:-<10}-+-{:-<8}-+-{:-<10}-+-{:-<7}",
                    "", "", "", "", "", "", "", ""
                );

                for (repo, pr, meta) in filtered_reviews {
                    let cost_str = match meta.cost_usd {
                        Some(c) => format!("${:.3}", c),
                        None => "-".to_string(),
                    };
                    let commit_short = if meta.commit_hash.len() > 7 {
                        &meta.commit_hash[..7]
                    } else {
                        &meta.commit_hash
                    };
                    let type_str = if meta.is_rereview { "Re-Review" } else { "New" };
                    println!(
                        "{:<20} | {:<5} | {:<10} | {:<10} | {:<10} | {:<8} | {:<10} | {}",
                        repo,
                        pr,
                        commit_short,
                        type_str,
                        meta.status,
                        meta.findings_count,
                        meta.severity,
                        cost_str
                    );
                }
            }

            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_bridge_passes_the_job_command_through() {
        let cli = Cli::try_parse_from([
            "fiach",
            "broker-bridge",
            "--manifest",
            "/run/fiach-broker/manifest.json",
            "--",
            "/bin/fiach",
            "review",
            "--sandbox-child",
        ])
        .unwrap();
        let Commands::BrokerBridge { manifest, command } = cli.command else {
            panic!("expected broker-bridge");
        };
        assert_eq!(manifest, PathBuf::from("/run/fiach-broker/manifest.json"));
        assert_eq!(command, ["/bin/fiach", "review", "--sandbox-child"]);
        assert!(Cli::try_parse_from(["fiach", "broker-bridge", "--manifest", "/m"]).is_err());
    }

    #[test]
    fn default_log_filter_drops_raw_provider_responses_only() {
        use std::{
            io::Write,
            sync::{Arc, Mutex},
        };
        struct Writer(Arc<Mutex<Vec<u8>>>);
        impl Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let sink = bytes.clone();
        let subscriber = fmt()
            .with_env_filter(EnvFilter::new(DEFAULT_LOG_FILTER))
            .with_writer(move || Writer(sink.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "oi_kit_providers::http_status", "private-response");
            tracing::error!(target: "oi_kit_providers::http_status", "http-status-error");
            tracing::warn!(target: "oi_kit_providers::api_client", "provider-warning");
            tracing::warn!(target: "goose::agents", "agent-warning");
        });
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(!output.contains("private-response"), "{output}");
        for kept in ["http-status-error", "provider-warning", "agent-warning"] {
            assert!(output.contains(kept), "missing {kept}: {output}");
        }
    }

    #[test]
    fn buzz_defaults_to_public_and_security_personas() {
        let personas = resolve_personas(None, None, None, true);

        assert_eq!(personas.len(), 2);
        assert_eq!(personas[0].review_kind(), "pr-review");
        assert_eq!(personas[1].review_kind(), "security");
    }

    #[test]
    fn buzz_adds_the_structured_summary_lane_once() {
        let config = fiach::config::BuzzConfig {
            relay_url: None,
            public_channel: Some("public".to_string()),
            security_channel: Some("private".to_string()),
            private_key_env: "FIACH_BUZZ_PRIVATE_KEY".to_string(),
            auth_tag_env: None,
            questions: None,
        };
        let mut lanes = vec!["correctness".to_string()];

        ensure_summary_lane(&mut lanes, Some(&config));
        ensure_summary_lane(&mut lanes, Some(&config));

        assert_eq!(lanes, vec!["summary", "correctness"]);
    }
}
