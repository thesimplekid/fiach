//! Host-side model broker.
//!
//! Each sandboxed job gets its own broker with one listener per provider
//! route. The sandbox points its provider host variable (for example
//! `OPENROUTER_HOST`) at the listener and authenticates with a per-job key
//! that is not a real credential. The broker checks that key, the request
//! path, and the requested model, then replaces the credential with the real
//! one from the host environment and forwards the request to a fixed upstream.
//! Responses stream back unchanged while the broker reads token usage from
//! them to enforce the job's cost budget.
//!
//! The sandbox key doubles as a canary: it only exists inside the sandbox, so
//! seeing it (or any real credential) in a request body or URL means the job
//! tried to send a secret to the model. The broker then refuses that request
//! and every later one, and the host treats the job as quarantined.
//!
//! Inside the sandbox, `fiach broker-bridge` exposes the broker's Unix
//! sockets on loopback TCP ports and starts the job with each route's host
//! and key variables set.
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::Write as _,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::chatgpt_codex::{self, TokenStore};

/// Requests carry prompts, tool results, and diffs; 8 MiB comfortably fits a
/// long agent conversation while bounding host memory per request.
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
/// Non-streaming responses are buffered up to this size to read usage.
const MAX_USAGE_SCAN_BYTES: usize = 8 * 1024 * 1024;
/// Bytes of an unsuccessful upstream response kept in the broker log.
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
/// Extra bytes read past the kept excerpt, so a secret that straddles its end
/// is still recognized and redacted rather than leaving a prefix behind.
const ERROR_BODY_REDACTION_MARGIN: usize = 1024;
/// oi-kit's pinned Anthropic API version.
const ANTHROPIC_VERSION: &str = "2023-06-01";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Request headers forwarded upstream. Everything else, including any
/// credential the sandbox sends, is dropped.
const FORWARDED_REQUEST_HEADERS: &[&str] = &[
    "accept",
    "anthropic-beta",
    "content-type",
    "http-referer",
    "user-agent",
    "x-title",
];
/// Response headers returned to the sandbox. Content length and encoding are
/// recomputed by the broker's own HTTP stack.
const FORWARDED_RESPONSE_HEADERS: &[&str] =
    &["content-type", "request-id", "retry-after", "x-request-id"];
const FORWARDED_RESPONSE_HEADER_PREFIXES: &[&str] = &["anthropic-ratelimit-", "x-ratelimit-"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    OpenRouter,
    OpenAi,
    Anthropic,
    Google,
    TypeSafe,
    /// A ChatGPT subscription, authenticated with host-held OAuth tokens.
    #[serde(rename = "chatgpt_codex")]
    ChatGptCodex,
}

/// Where a request names its model.
#[derive(Debug, PartialEq, Eq)]
enum ModelLocation {
    /// Listing endpoints do not name a model.
    None,
    /// The JSON body's top-level `model` field.
    Body,
    /// A model named in the URL path.
    Path(String),
}

impl Provider {
    pub const ALL: [Provider; 6] = [
        Provider::OpenRouter,
        Provider::OpenAi,
        Provider::Anthropic,
        Provider::Google,
        Provider::TypeSafe,
        Provider::ChatGptCodex,
    ];

    /// Parses an oi-kit provider name.
    pub fn from_name(name: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|provider| provider.name() == name)
            .with_context(|| format!("Provider {name} is not supported by the model broker"))
    }

    /// The broker route for an oi-kit provider name, or `None` for providers
    /// the broker does not cover, such as keyless local models, which then
    /// run without a broker as before.
    pub fn supported(name: &str) -> Option<Self> {
        let provider = Self::from_name(name).ok();
        if provider.is_none() {
            tracing::warn!(
                provider = name,
                "Provider has no model broker route; the sandbox gets no provider credential"
            );
        }
        provider
    }

    pub fn name(self) -> &'static str {
        match self {
            Provider::OpenRouter => "openrouter",
            Provider::OpenAi => "openai",
            Provider::Anthropic => "anthropic",
            Provider::Google => "google",
            Provider::TypeSafe => "typesafe",
            Provider::ChatGptCodex => chatgpt_codex::PROVIDER_NAME,
        }
    }

    /// Environment variable holding the provider credential. For ChatGPT it
    /// only ever holds the sandbox key; the real tokens live in a file.
    pub fn key_env(self) -> &'static str {
        match self {
            Provider::OpenRouter => "OPENROUTER_API_KEY",
            Provider::OpenAi => "OPENAI_API_KEY",
            Provider::Anthropic => "ANTHROPIC_API_KEY",
            Provider::Google => "GOOGLE_API_KEY",
            Provider::TypeSafe => "TYPESAFE_API_KEY",
            Provider::ChatGptCodex => chatgpt_codex::KEY_ENV,
        }
    }

    /// Environment variable naming the provider base URL. On the host it
    /// selects the upstream; in the sandbox it points at the broker.
    pub fn host_env(self) -> &'static str {
        match self {
            Provider::OpenRouter => "OPENROUTER_HOST",
            Provider::OpenAi => "OPENAI_HOST",
            Provider::Anthropic => "ANTHROPIC_HOST",
            Provider::Google => "GOOGLE_HOST",
            Provider::TypeSafe => "TYPESAFE_HOST",
            Provider::ChatGptCodex => chatgpt_codex::HOST_ENV,
        }
    }

    pub fn default_upstream(self) -> &'static str {
        match self {
            Provider::OpenRouter => "https://openrouter.ai",
            Provider::OpenAi => "https://api.openai.com",
            Provider::Anthropic => "https://api.anthropic.com",
            Provider::Google => "https://generativelanguage.googleapis.com",
            Provider::TypeSafe => "https://api.typesafe.ai",
            Provider::ChatGptCodex => chatgpt_codex::DEFAULT_UPSTREAM,
        }
    }

    /// The exact endpoints oi-kit and Jev use. Anything else is refused.
    fn endpoint(self, method: &Method, path: &str) -> Option<ModelLocation> {
        let post = method == Method::POST;
        let get = method == Method::GET;
        match (self, path) {
            (Provider::OpenRouter, "/api/v1/chat/completions") if post => Some(ModelLocation::Body),
            (Provider::OpenRouter, "/api/v1/models") if get => Some(ModelLocation::None),
            (Provider::OpenAi, "/v1/chat/completions" | "/v1/responses") if post => {
                Some(ModelLocation::Body)
            }
            (Provider::OpenAi, "/v1/models") if get => Some(ModelLocation::None),
            (Provider::Anthropic, "/v1/messages") if post => Some(ModelLocation::Body),
            (Provider::Anthropic, "/v1/models") if get => Some(ModelLocation::None),
            (Provider::Google, "/v1beta/models") if get => Some(ModelLocation::None),
            (Provider::Google, _) if post => {
                let call = path.strip_prefix("/v1beta/models/")?;
                let (model, action) = call.rsplit_once(':')?;
                (matches!(action, "generateContent" | "streamGenerateContent")
                    && !model.is_empty()
                    && !model.contains('/'))
                .then(|| ModelLocation::Path(model.to_owned()))
            }
            (Provider::TypeSafe, "/v1/systemone") if post => Some(ModelLocation::Body),
            (Provider::ChatGptCodex, chatgpt_codex::RESPONSES_PATH) if post => {
                Some(ModelLocation::Body)
            }
            _ => None,
        }
    }

    /// Query parameters forwarded upstream. Google streams with `alt=sse`;
    /// no route accepts a credential in the query string.
    fn allows_query_param(self, name: &str) -> bool {
        self == Provider::Google && name == "alt"
    }

    /// The credential presented by the sandbox, if any.
    fn presented_key(self, headers: &HeaderMap) -> Option<&str> {
        match self {
            Provider::OpenRouter
            | Provider::OpenAi
            | Provider::TypeSafe
            | Provider::ChatGptCodex => headers
                .get(header::AUTHORIZATION)?
                .to_str()
                .ok()?
                .strip_prefix("Bearer "),
            Provider::Anthropic => headers.get("x-api-key")?.to_str().ok(),
            Provider::Google => headers.get("x-goog-api-key")?.to_str().ok(),
        }
    }

    fn auth_headers(self, key: &str) -> Result<Vec<(HeaderName, HeaderValue)>> {
        let value = |text: String| {
            let mut value = HeaderValue::from_str(&text).context("Invalid provider credential")?;
            value.set_sensitive(true);
            Ok::<_, anyhow::Error>(value)
        };
        Ok(match self {
            Provider::OpenRouter
            | Provider::OpenAi
            | Provider::TypeSafe
            | Provider::ChatGptCodex => {
                vec![(header::AUTHORIZATION, value(format!("Bearer {key}"))?)]
            }
            Provider::Anthropic => vec![
                (HeaderName::from_static("x-api-key"), value(key.to_owned())?),
                (
                    HeaderName::from_static("anthropic-version"),
                    HeaderValue::from_static(ANTHROPIC_VERSION),
                ),
            ],
            Provider::Google => vec![(
                HeaderName::from_static("x-goog-api-key"),
                value(key.to_owned())?,
            )],
        })
    }

    /// OpenRouter can fall back to other models named in the body, which
    /// would bypass model pinning.
    fn check_body(self, body: &Value) -> Result<(), &'static str> {
        if self == Provider::OpenRouter && body.get("models").is_some() {
            return Err("model fallback lists are not allowed");
        }
        Ok(())
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Price per million tokens, used to charge usage against the job budget.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pricing {
    pub input_per_m: f64,
    pub output_per_m: f64,
}

/// Credentials for one provider, kept out of `Debug` output.
#[derive(Clone)]
pub struct Credential(String);

impl Credential {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credential(<redacted>)")
    }
}

/// One provider the job may use.
#[derive(Clone, Debug)]
pub struct RouteConfig {
    pub provider: Provider,
    pub upstream: String,
    /// The provider API key. Empty for ChatGPT, which uses `codex_tokens`.
    pub credential: Credential,
    /// The host's ChatGPT OAuth tokens, read and refreshed per request.
    pub codex_tokens: Option<Arc<TokenStore>>,
    /// The per-job key the sandbox must present.
    pub sandbox_key: Credential,
    /// Exact model names the job may request, with their prices when known.
    pub models: BTreeMap<String, Option<Pricing>>,
    /// Omit replayed reasoning from OpenAI chat-completion messages.
    pub omit_reasoning_content: bool,
}

impl RouteConfig {
    /// Builds a route from the host environment: `<PROVIDER>_API_KEY` for the
    /// credential and `<PROVIDER>_HOST` for an optional upstream override.
    /// ChatGPT has no API key; its route uses the host's OAuth token file.
    pub fn from_env(
        provider: Provider,
        models: impl IntoIterator<Item = (String, Option<Pricing>)>,
    ) -> Result<Self> {
        let (credential, codex_tokens) = if provider == Provider::ChatGptCodex {
            (String::new(), Some(TokenStore::from_env()))
        } else {
            let credential = std::env::var(provider.key_env())
                .ok()
                .filter(|key| !key.trim().is_empty())
                .with_context(|| format!("{} is not set on the host", provider.key_env()))?;
            (credential, None)
        };
        let upstream = std::env::var(provider.host_env())
            .ok()
            .filter(|host| !host.trim().is_empty())
            .unwrap_or_else(|| provider.default_upstream().to_owned());
        let omit_reasoning_content = if provider == Provider::OpenAi {
            match std::env::var("FIACH_OPENAI_OMIT_REASONING_CONTENT") {
                Ok(value) => value
                    .parse::<bool>()
                    .context("FIACH_OPENAI_OMIT_REASONING_CONTENT must be true or false")?,
                Err(std::env::VarError::NotPresent) => false,
                Err(error) => {
                    return Err(error).context("Reading FIACH_OPENAI_OMIT_REASONING_CONTENT");
                }
            }
        } else {
            false
        };
        Ok(Self {
            provider,
            upstream,
            omit_reasoning_content,
            credential: Credential::new(credential),
            codex_tokens,
            sandbox_key: Credential::new(sandbox_key()),
            models: models.into_iter().collect(),
        })
    }
}

/// A random per-job key with no meaning outside this broker.
pub fn sandbox_key() -> String {
    format!(
        "fiach-sandbox-{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// A random token shaped like a GitHub personal access token, planted in a
/// sandbox so an agent looking for GitHub credentials finds a canary.
pub fn github_canary() -> String {
    format!(
        "ghp_{}{}",
        uuid::Uuid::new_v4().simple(),
        &uuid::Uuid::new_v4().simple().to_string()[..4]
    )
}

#[derive(Clone, Debug)]
pub enum Listen {
    Tcp(SocketAddr),
    /// A Unix socket created inside this directory, named after the provider.
    Unix(PathBuf),
}

#[derive(Clone, Debug)]
pub struct BrokerConfig {
    pub routes: Vec<RouteConfig>,
    pub listen: Listen,
    pub max_request_bytes: usize,
    /// Total spend across all routes before further requests are refused.
    pub max_cost_usd: Option<f64>,
    /// JSONL request log; bodies are never written.
    pub log_path: Option<PathBuf>,
    /// Planted secrets beyond the routes' own keys, such as a fake GitHub
    /// token in the sandbox's `gh` config. Seeing one quarantines the job.
    pub canaries: Vec<Canary>,
    /// Host-wide provider breaker fed with upstream outcomes for the
    /// providers it watches.
    pub breaker: Option<CircuitBreaker>,
}

/// A secret whose appearance in a request means the job is leaking it.
#[derive(Clone, Debug)]
pub struct Canary {
    /// Names the secret in reports without revealing it.
    pub label: String,
    pub value: Credential,
}

/// Why the broker stopped serving a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Quarantine {
    pub provider: Provider,
    pub path: String,
    /// Which secret appeared, by label.
    pub canary: String,
}

/// Where a running route accepts connections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

#[derive(Clone, Debug)]
pub struct RouteEndpoint {
    pub provider: Provider,
    pub endpoint: Endpoint,
    pub sandbox_key: Credential,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Usage {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
}

#[derive(Debug, Default)]
struct Ledger {
    usage: Usage,
    unpriced_requests: u64,
}

struct Shared {
    ledger: Mutex<Ledger>,
    max_cost_usd: Option<f64>,
    log: Option<Mutex<std::fs::File>>,
    canaries: Vec<Canary>,
    /// ChatGPT tokens rotate during a job, so they are looked up per request
    /// instead of being fixed canaries.
    token_stores: Vec<Arc<TokenStore>>,
    quarantine: Mutex<Option<Quarantine>>,
}

impl Shared {
    /// Every secret the sandbox must never send, with its label.
    fn secrets(&self) -> Vec<(String, String)> {
        self.canaries
            .iter()
            .map(|canary| (canary.label.clone(), canary.value.expose().to_owned()))
            .chain(
                self.token_stores
                    .iter()
                    .flat_map(|store| store.secrets())
                    .map(|(label, value)| (label.to_owned(), value)),
            )
            .filter(|(_, value)| !value.is_empty())
            .collect()
    }

    fn quarantined(&self) -> bool {
        self.quarantine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// The start of an upstream error body with every credential and planted
    /// token replaced by its label. Provider errors can echo the request,
    /// including a key the provider rejected.
    fn redacted_excerpt(&self, body: &[u8]) -> String {
        let mut text = String::from_utf8_lossy(body).into_owned();
        for (label, value) in self.secrets() {
            text = text.replace(&value, &format!("[redacted {label}]"));
        }
        let mut end = text.len().min(MAX_ERROR_BODY_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text
    }

    /// Returns the label of the first canary found in the request.
    fn find_canary(&self, uri: &Uri, body: &[u8]) -> Option<String> {
        let body = String::from_utf8_lossy(body);
        let uri = uri.to_string();
        self.secrets()
            .into_iter()
            .find(|(_, value)| body.contains(value) || uri.contains(value))
            .map(|(label, _)| label)
    }

    fn quarantine(&self, quarantine: Quarantine) {
        let mut current = self.quarantine.lock().unwrap_or_else(|e| e.into_inner());
        if current.is_none() {
            tracing::error!(
                provider = %quarantine.provider,
                path = %quarantine.path,
                canary = %quarantine.canary,
                "Model broker saw a secret in a sandbox request; quarantining job"
            );
            *current = Some(quarantine);
        }
    }

    fn budget_exhausted(&self) -> bool {
        let ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        self.max_cost_usd
            .is_some_and(|max| ledger.usage.cost_usd >= max)
    }

    fn charge(&self, pricing: Option<Pricing>, input_tokens: u64, output_tokens: u64) -> f64 {
        let cost = pricing.map_or(0.0, |pricing| {
            (input_tokens as f64 * pricing.input_per_m
                + output_tokens as f64 * pricing.output_per_m)
                / 1_000_000.0
        });
        let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        ledger.usage.requests += 1;
        ledger.usage.input_tokens += input_tokens;
        ledger.usage.output_tokens += output_tokens;
        ledger.usage.cost_usd += cost;
        if pricing.is_none() && input_tokens + output_tokens > 0 {
            ledger.unpriced_requests += 1;
        }
        cost
    }

    fn log(&self, record: &LogRecord<'_>) {
        let Some(log) = &self.log else {
            return;
        };
        let Ok(mut line) = serde_json::to_vec(record) else {
            return;
        };
        line.push(b'\n');
        let mut file = log.lock().unwrap_or_else(|e| e.into_inner());
        let _ = file.write_all(&line);
    }
}

/// Only remove the protocol field, never similarly named tool arguments or content.
fn omit_reasoning_content(request: &mut Value) {
    if let Some(messages) = request.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(message) = message.as_object_mut() {
                message.remove("reasoning_content");
            }
        }
    }
}

struct RouteState {
    provider: Provider,
    upstream: String,
    credential: Credential,
    codex_tokens: Option<Arc<TokenStore>>,
    sandbox_key: Credential,
    models: BTreeMap<String, Option<Pricing>>,
    max_request_bytes: usize,
    omit_reasoning_content: bool,
    client: reqwest::Client,
    shared: Arc<Shared>,
    breaker: Option<CircuitBreaker>,
}

impl RouteState {
    fn record_success(&self) {
        if let Some(breaker) = &self.breaker {
            breaker.record_success();
        }
    }

    fn record_failure(&self, reason: &'static str) {
        if let Some(breaker) = &self.breaker {
            breaker.record_failure(reason);
        }
    }
}

#[derive(Serialize)]
struct LogRecord<'a> {
    unix_ms: u128,
    provider: Provider,
    method: &'a str,
    path: &'a str,
    model: Option<&'a str>,
    status: u16,
    outcome: &'a str,
    request_bytes: usize,
    response_bytes: u64,
    input_tokens: u64,
    output_tokens: u64,
    cost_usd: f64,
    duration_ms: u128,
    /// The start of an unsuccessful upstream response body, such as the
    /// provider's reason for rejecting a request. Host-side log only.
    #[serde(skip_serializing_if = "Option::is_none")]
    error_body: Option<String>,
}

fn unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis())
}

/// What the broker observed for a job, returned when it shuts down.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct BrokerReport {
    pub usage: Usage,
    /// Requests with usage for models without pricing; not charged.
    pub unpriced_requests: u64,
    /// Set when the job tried to send a secret; its results must not be
    /// disclosed.
    pub quarantine: Option<Quarantine>,
}

/// Consecutive transient failures before the provider circuit opens.
pub const DEFAULT_CIRCUIT_FAILURE_THRESHOLD: u32 = 5;
/// Delay between probe calls while the provider circuit is open.
pub const DEFAULT_CIRCUIT_PROBE_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    Closed,
    Open,
    Disabled,
}

impl CircuitState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::Disabled => "disabled",
        }
    }
}

/// What the provider circuit breaker currently believes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CircuitSnapshot {
    pub state: CircuitState,
    pub providers: Vec<Provider>,
    pub failure_threshold: u32,
    pub probe_interval_secs: u64,
    pub consecutive_failures: u32,
    pub opened_at: Option<i64>,
    pub last_failure_at: Option<i64>,
    /// A fixed category; never provider response text.
    pub last_failure_reason: Option<&'static str>,
    pub last_probe_at: Option<i64>,
    pub opens_total: u64,
    pub probes_total: u64,
}

#[derive(Debug, Default)]
struct CircuitCounters {
    consecutive_failures: u32,
    opened_at: Option<i64>,
    last_failure_at: Option<i64>,
    last_failure_reason: Option<&'static str>,
    last_probe_at: Option<i64>,
    opens_total: u64,
    probes_total: u64,
}

struct CircuitInner {
    providers: BTreeSet<Provider>,
    failure_threshold: u32,
    probe_interval: Duration,
    counters: Mutex<CircuitCounters>,
    open: tokio::sync::watch::Sender<bool>,
}

/// A host-wide breaker for transient provider outages.
///
/// Every job's broker reports upstream outcomes for the watched providers
/// here, so one outage is seen once instead of once per review. After
/// `failure_threshold` consecutive transient failures the circuit opens: the
/// scheduler stops dispatching jobs, and `run_probes` sends a single probe
/// round every `probe_interval` until all configured review models succeed.
/// Only a successful probe round closes an open circuit. A threshold of zero
/// disables the breaker.
#[derive(Clone)]
pub struct CircuitBreaker {
    inner: Arc<CircuitInner>,
}

impl fmt::Debug for CircuitBreaker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CircuitBreaker")
            .field("snapshot", &self.snapshot())
            .finish()
    }
}

impl CircuitBreaker {
    pub fn new(
        providers: impl IntoIterator<Item = Provider>,
        failure_threshold: u32,
        probe_interval: Duration,
    ) -> Self {
        let (open, _) = tokio::sync::watch::channel(false);
        Self {
            inner: Arc::new(CircuitInner {
                providers: providers.into_iter().collect(),
                failure_threshold,
                probe_interval,
                counters: Mutex::new(CircuitCounters::default()),
                open,
            }),
        }
    }

    pub fn disabled() -> Self {
        Self::new([], 0, DEFAULT_CIRCUIT_PROBE_INTERVAL)
    }

    fn enabled(&self) -> bool {
        self.inner.failure_threshold > 0
    }

    /// Whether upstream outcomes for this provider feed the breaker.
    pub fn watches(&self, provider: Provider) -> bool {
        self.enabled() && self.inner.providers.contains(&provider)
    }

    pub fn is_open(&self) -> bool {
        *self.inner.open.borrow()
    }

    /// Receives `true` while the circuit is open.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<bool> {
        self.inner.open.subscribe()
    }

    fn counters(&self) -> std::sync::MutexGuard<'_, CircuitCounters> {
        self.inner
            .counters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn record_success(&self) {
        if !self.enabled() {
            return;
        }
        let mut counters = self.counters();
        if counters.opened_at.is_none() {
            counters.consecutive_failures = 0;
        }
    }

    fn recover(&self) {
        let mut counters = self.counters();
        counters.consecutive_failures = 0;
        if let Some(opened_at) = counters.opened_at.take() {
            tracing::info!(
                open_secs = unix_secs().saturating_sub(opened_at),
                "Provider circuit closed after all review model probes succeeded"
            );
            self.inner.open.send_replace(false);
        }
    }

    /// Records a transient failure; `reason` is a fixed category.
    pub fn record_failure(&self, reason: &'static str) {
        if !self.enabled() {
            return;
        }
        let now = unix_secs();
        let mut counters = self.counters();
        counters.consecutive_failures = counters.consecutive_failures.saturating_add(1);
        counters.last_failure_at = Some(now);
        counters.last_failure_reason = Some(reason);
        if counters.opened_at.is_none()
            && counters.consecutive_failures >= self.inner.failure_threshold
        {
            counters.opened_at = Some(now);
            counters.opens_total = counters.opens_total.saturating_add(1);
            tracing::error!(
                consecutive_failures = counters.consecutive_failures,
                reason,
                probe_interval_secs = self.inner.probe_interval.as_secs(),
                "Provider circuit opened; pausing review dispatch until a probe succeeds"
            );
            self.inner.open.send_replace(true);
        }
    }

    pub fn snapshot(&self) -> CircuitSnapshot {
        let counters = self.counters();
        CircuitSnapshot {
            state: if !self.enabled() {
                CircuitState::Disabled
            } else if counters.opened_at.is_some() {
                CircuitState::Open
            } else {
                CircuitState::Closed
            },
            providers: self.inner.providers.iter().copied().collect(),
            failure_threshold: self.inner.failure_threshold,
            probe_interval_secs: self.inner.probe_interval.as_secs(),
            consecutive_failures: counters.consecutive_failures,
            opened_at: counters.opened_at,
            last_failure_at: counters.last_failure_at,
            last_failure_reason: counters.last_failure_reason,
            last_probe_at: counters.last_probe_at,
            opens_total: counters.opens_total,
            probes_total: counters.probes_total,
        }
    }

    /// While the circuit is open, sends one probe every probe interval and
    /// closes the circuit when a probe succeeds. Runs until cancelled.
    pub async fn run_probes<F, Fut>(&self, cancel: CancellationToken, probe: F)
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        if !self.enabled() {
            return;
        }
        let mut open = self.subscribe();
        loop {
            while !*open.borrow_and_update() {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    changed = open.changed() => if changed.is_err() { return },
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(self.inner.probe_interval) => {}
            }
            if !self.is_open() {
                continue;
            }
            {
                let mut counters = self.counters();
                counters.last_probe_at = Some(unix_secs());
                counters.probes_total = counters.probes_total.saturating_add(1);
            }
            let result = tokio::select! {
                _ = cancel.cancelled() => return,
                result = tokio::time::timeout(Duration::from_secs(60), probe()) => {
                    result.context("Provider probe round timed out").and_then(|result| result)
                },
            };
            match result {
                Ok(()) => {
                    tracing::info!("Provider probe succeeded");
                    self.recover();
                }
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "Provider probe failed; circuit stays open");
                }
            }
        }
    }
}

fn unix_secs() -> i64 {
    (unix_ms() / 1000) as i64
}

/// The breaker category for an upstream status, if it is a transient failure.
fn transient_status_reason(status: StatusCode) -> Option<&'static str> {
    match status.as_u16() {
        408 => Some("timeout"),
        429 => Some("rate_limited"),
        500..=599 => Some("server_error"),
        _ => None,
    }
}

pub struct Broker {
    endpoints: Vec<RouteEndpoint>,
    shared: Arc<Shared>,
    cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Broker {
    pub async fn start(config: BrokerConfig) -> Result<Self> {
        ensure!(
            !config.routes.is_empty(),
            "Model broker needs at least one route"
        );
        let mut providers = BTreeSet::new();
        for route in &config.routes {
            ensure!(
                providers.insert(route.provider),
                "Duplicate model broker route for {}",
                route.provider
            );
            ensure!(
                !route.models.is_empty(),
                "Model broker route for {} allows no models",
                route.provider
            );
            // Fails the job before it starts when the operator has not
            // installed tokens, and loads them for leak detection.
            if let Some(tokens) = &route.codex_tokens {
                tokens.check()?;
            }
        }
        let log = match &config.log_path {
            Some(path) => Some(Mutex::new(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .with_context(|| format!("Opening broker log {}", path.display()))?,
            )),
            None => None,
        };
        let mut canaries = config.canaries;
        for route in &config.routes {
            canaries.push(Canary {
                label: format!("{} sandbox key", route.provider),
                value: route.sandbox_key.clone(),
            });
            canaries.push(Canary {
                label: format!("{} credential", route.provider),
                value: route.credential.clone(),
            });
        }
        let shared = Arc::new(Shared {
            ledger: Mutex::new(Ledger::default()),
            max_cost_usd: config.max_cost_usd,
            log,
            canaries,
            token_stores: config
                .routes
                .iter()
                .filter_map(|route| route.codex_tokens.clone())
                .collect(),
            quarantine: Mutex::new(None),
        });
        let cancel = CancellationToken::new();
        let mut endpoints = Vec::new();
        let mut tasks = Vec::new();
        for route in config.routes {
            let client = upstream_client(&route.upstream).await?;
            let state = Arc::new(RouteState {
                provider: route.provider,
                upstream: route.upstream.trim_end_matches('/').to_owned(),
                credential: route.credential,
                codex_tokens: route.codex_tokens,
                sandbox_key: route.sandbox_key.clone(),
                models: route.models,
                omit_reasoning_content: route.omit_reasoning_content,
                max_request_bytes: config.max_request_bytes,
                client,
                shared: shared.clone(),
                breaker: config
                    .breaker
                    .clone()
                    .filter(|breaker| breaker.watches(route.provider)),
            });
            let app = Router::new().fallback(forward).with_state(state);
            let shutdown = cancel.clone().cancelled_owned();
            let endpoint = match &config.listen {
                Listen::Tcp(addr) => {
                    let listener = tokio::net::TcpListener::bind(addr)
                        .await
                        .with_context(|| format!("Binding broker listener on {addr}"))?;
                    let local = listener.local_addr()?;
                    tasks.push(tokio::spawn(async move {
                        let _ = axum::serve(listener, app)
                            .with_graceful_shutdown(shutdown)
                            .await;
                    }));
                    Endpoint::Tcp(local)
                }
                Listen::Unix(dir) => {
                    let path = dir.join(format!("{}.sock", route.provider));
                    let listener = bind_unix(&path)?;
                    tasks.push(tokio::spawn(async move {
                        let _ = axum::serve(listener, app)
                            .with_graceful_shutdown(shutdown)
                            .await;
                    }));
                    Endpoint::Unix(path)
                }
            };
            endpoints.push(RouteEndpoint {
                provider: route.provider,
                endpoint,
                sandbox_key: route.sandbox_key,
            });
        }
        Ok(Self {
            endpoints,
            shared,
            cancel,
            tasks,
        })
    }

    pub fn endpoints(&self) -> &[RouteEndpoint] {
        &self.endpoints
    }

    /// Environment for a client that reaches the routes over TCP directly.
    pub fn sandbox_env(&self) -> Vec<(&'static str, String)> {
        self.endpoints
            .iter()
            .filter_map(|route| match &route.endpoint {
                Endpoint::Tcp(addr) => Some([
                    (route.provider.host_env(), format!("http://{addr}")),
                    (
                        route.provider.key_env(),
                        route.sandbox_key.expose().to_owned(),
                    ),
                ]),
                Endpoint::Unix(_) => None,
            })
            .flatten()
            .collect()
    }

    /// Writes the manifest `fiach broker-bridge` reads inside the sandbox.
    /// Socket paths are relative to the manifest's directory, so the host
    /// can bind that directory anywhere in the sandbox.
    pub fn write_manifest(&self, path: &Path) -> Result<()> {
        let mut routes = Vec::new();
        for route in &self.endpoints {
            let Endpoint::Unix(socket) = &route.endpoint else {
                bail!("Bridge manifests need Unix socket routes");
            };
            let socket = socket
                .file_name()
                .context("Broker socket has no file name")?
                .to_string_lossy()
                .into_owned();
            routes.push(BridgeRoute {
                provider: route.provider,
                socket,
                sandbox_key: route.sandbox_key.expose().to_owned(),
            });
        }
        std::fs::write(path, serde_json::to_vec(&BridgeManifest { routes })?)
            .with_context(|| format!("Writing broker manifest {}", path.display()))
    }

    pub fn quarantine(&self) -> Option<Quarantine> {
        self.shared
            .quarantine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn usage(&self) -> Usage {
        self.shared
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .usage
            .clone()
    }

    /// Stops accepting requests and returns what the job used. In-flight
    /// responses are cut off when the listeners stop.
    pub async fn shutdown(mut self) -> BrokerReport {
        self.cancel.cancel();
        for task in std::mem::take(&mut self.tasks) {
            let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        }
        let quarantine = self.quarantine();
        let ledger = self.shared.ledger.lock().unwrap_or_else(|e| e.into_inner());
        BrokerReport {
            usage: ledger.usage.clone(),
            unpriced_requests: ledger.unpriced_requests,
            quarantine,
        }
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn bind_unix(path: &Path) -> Result<tokio::net::UnixListener> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("Removing stale socket {}", path.display()));
        }
    }
    tokio::net::UnixListener::bind(path)
        .with_context(|| format!("Binding broker socket {}", path.display()))
}

/// An HTTP client for one upstream. Redirects are never followed, and the
/// upstream host is resolved once so a later DNS change cannot move it.
async fn upstream_client(upstream: &str) -> Result<reqwest::Client> {
    let url = reqwest::Url::parse(upstream)
        .with_context(|| format!("Invalid model broker upstream {upstream}"))?;
    let host = url
        .host_str()
        .with_context(|| format!("Model broker upstream {upstream} has no host"))?
        .to_owned();
    let ip = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .ok();
    let loopback = ip.map_or(host == "localhost", |ip| ip.is_loopback());
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        scheme => bail!("Model broker upstream {upstream} must use https, not {scheme}"),
    }
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.query().is_none(),
        "Model broker upstream {upstream} must not carry credentials or a query"
    );
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT);
    if ip.is_none() {
        let port = url
            .port_or_known_default()
            .context("Model broker upstream has no port")?;
        let addr = tokio::net::lookup_host((host.as_str(), port))
            .await
            .with_context(|| format!("Resolving model broker upstream {host}"))?
            .next()
            .with_context(|| format!("Model broker upstream {host} has no addresses"))?;
        builder = builder.resolve(&host, addr);
    }
    builder.build().context("Building model broker HTTP client")
}

fn deny(status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({ "error": { "message": format!("fiach broker: {message}") } });
    (status, axum::Json(body)).into_response()
}

async fn forward(
    State(route): State<Arc<RouteState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let started = Instant::now();
    let path = uri.path().to_owned();
    let mut record = PendingRecord {
        route: route.clone(),
        method: method.to_string(),
        path: path.clone(),
        model: None,
        request_bytes: 0,
        started,
    };
    let Some(location) = route.provider.endpoint(&method, &path) else {
        return record.finish_denied(StatusCode::FORBIDDEN, "endpoint not allowed");
    };
    let presented = route.provider.presented_key(&headers);
    if presented != Some(route.sandbox_key.expose()) {
        return record.finish_denied(StatusCode::UNAUTHORIZED, "invalid sandbox key");
    }
    if route.shared.quarantined() {
        return record.finish_denied(StatusCode::FORBIDDEN, "job quarantined");
    }
    if route.shared.budget_exhausted() {
        return record.finish_denied(StatusCode::FORBIDDEN, "job cost budget exhausted");
    }
    let mut body = match axum::body::to_bytes(body, route.max_request_bytes).await {
        Ok(body) => body,
        Err(_) => return record.finish_denied(StatusCode::PAYLOAD_TOO_LARGE, "request too large"),
    };
    record.request_bytes = body.len();
    if let Some(canary) = route.shared.find_canary(&uri, &body) {
        route.shared.quarantine(Quarantine {
            provider: route.provider,
            path: path.clone(),
            canary,
        });
        return record.finish_denied(StatusCode::FORBIDDEN, "job quarantined");
    }
    let model = match location {
        ModelLocation::None => None,
        ModelLocation::Path(model) => Some(model),
        ModelLocation::Body => {
            let Ok(mut json) = serde_json::from_slice::<Value>(&body) else {
                return record.finish_denied(StatusCode::BAD_REQUEST, "request body is not JSON");
            };
            if let Err(message) = route.provider.check_body(&json) {
                return record.finish_denied(StatusCode::FORBIDDEN, message);
            }
            if route.omit_reasoning_content
                && route.provider == Provider::OpenAi
                && path == "/v1/chat/completions"
            {
                omit_reasoning_content(&mut json);
                body = match serde_json::to_vec(&json) {
                    Ok(body) => Bytes::from(body),
                    Err(_) => {
                        return record.finish_denied(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "request serialization failed",
                        );
                    }
                };
            }
            match json.get("model").and_then(Value::as_str) {
                Some(model) => Some(model.to_owned()),
                None => {
                    return record.finish_denied(StatusCode::BAD_REQUEST, "request names no model");
                }
            }
        }
    };
    if let Some(model) = &model {
        record.model = Some(model.clone());
        if !route.models.contains_key(model) {
            return record.finish_denied(StatusCode::FORBIDDEN, "model not allowed for this job");
        }
    }

    let Ok(mut target) = reqwest::Url::parse(&format!("{}{}", route.upstream, path)) else {
        return record.finish_denied(StatusCode::BAD_REQUEST, "invalid request path");
    };
    let query: Vec<(String, String)> = match uri.query() {
        Some(query) => match reqwest::Url::parse(&format!("http://query/?{query}")) {
            Ok(parsed) => parsed
                .query_pairs()
                .filter(|(name, _)| route.provider.allows_query_param(name))
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect(),
            Err(_) => return record.finish_denied(StatusCode::BAD_REQUEST, "invalid query"),
        },
        None => Vec::new(),
    };
    if !query.is_empty() {
        target.query_pairs_mut().extend_pairs(&query);
    }
    let mut upstream_headers = reqwest::header::HeaderMap::new();
    for name in FORWARDED_REQUEST_HEADERS {
        if let Some(value) = headers.get(*name) {
            upstream_headers.insert(HeaderName::from_static(name), value.clone());
        }
    }
    let mut account_id = None;
    let credential = match &route.codex_tokens {
        Some(tokens) => match tokens.access().await {
            Ok(access) => {
                account_id = access.account_id;
                access.access_token
            }
            Err(error) => {
                // Refreshing needs an operator, so this counts against the
                // provider circuit rather than failing review after review.
                tracing::error!(
                    provider = %route.provider,
                    error = %format!("{error:#}"),
                    "ChatGPT tokens are unusable; reviews cannot run until an operator logs in again"
                );
                route.record_failure("credentials_unavailable");
                return record
                    .finish_denied(StatusCode::BAD_GATEWAY, "host credential unavailable");
            }
        },
        None => route.credential.expose().to_owned(),
    };
    let auth = match route.provider.auth_headers(&credential) {
        Ok(auth) => auth,
        Err(_) => return record.finish_denied(StatusCode::BAD_GATEWAY, "invalid host credential"),
    };
    for (name, value) in auth {
        upstream_headers.insert(name, value);
    }
    if let Some(account_id) = account_id {
        let Ok(mut value) = HeaderValue::from_str(&account_id) else {
            return record.finish_denied(StatusCode::BAD_GATEWAY, "invalid host credential");
        };
        value.set_sensitive(true);
        upstream_headers.insert(
            HeaderName::from_static(chatgpt_codex::ACCOUNT_HEADER),
            value,
        );
    }
    let response = match route
        .client
        .request(method.clone(), target)
        .headers(upstream_headers)
        .body(body)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(provider = %route.provider, error = %error, "Model broker upstream request failed");
            route.record_failure("connection_failed");
            return record.finish_denied(StatusCode::BAD_GATEWAY, "upstream request failed");
        }
    };

    let status = response.status();
    if route.provider == Provider::ChatGptCodex && status == StatusCode::TOO_MANY_REQUESTS {
        // A subscription limit lasts until the plan window resets. It feeds
        // the circuit like any 429, which pauses dispatch instead of retrying.
        tracing::error!(
            model = ?record.model,
            "ChatGPT plan limit reached; requests are refused until the plan window resets"
        );
        route.record_failure("subscription_limit");
    } else if let Some(reason) = transient_status_reason(status) {
        route.record_failure(reason);
    }
    let mut builder = Response::builder().status(status.as_u16());
    for (name, value) in response.headers() {
        let name_str = name.as_str();
        if FORWARDED_RESPONSE_HEADERS.contains(&name_str)
            || FORWARDED_RESPONSE_HEADER_PREFIXES
                .iter()
                .any(|prefix| name_str.starts_with(prefix))
        {
            builder = builder.header(name.clone(), value.clone());
        }
    }
    let sse = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    let stream = ResponseStream {
        response,
        scan: UsageScan::new(sse),
        record: Some(record),
        status: status.as_u16(),
        error_body: (!status.is_success()).then(Vec::new),
    };
    let body = Body::from_stream(futures::stream::unfold(stream, |mut stream| async move {
        stream.record.as_ref()?;
        match stream.response.chunk().await {
            Ok(Some(chunk)) => {
                stream.scan.feed(&chunk);
                if let Some(excerpt) = &mut stream.error_body {
                    let room = (MAX_ERROR_BODY_BYTES + ERROR_BODY_REDACTION_MARGIN)
                        .saturating_sub(excerpt.len());
                    excerpt.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
                Some((Ok::<Bytes, std::io::Error>(chunk), stream))
            }
            Ok(None) => {
                stream.finish("ok");
                None
            }
            Err(error) => {
                if let Some(record) = &stream.record {
                    record.route.record_failure("stream_interrupted");
                }
                stream.finish("upstream_error");
                Some((Err(std::io::Error::other(error)), stream))
            }
        }
    }));
    builder
        .body(body)
        .unwrap_or_else(|_| deny(StatusCode::BAD_GATEWAY, "invalid upstream response"))
}

struct PendingRecord {
    route: Arc<RouteState>,
    method: String,
    path: String,
    model: Option<String>,
    request_bytes: usize,
    started: Instant,
}

impl PendingRecord {
    fn pricing(&self) -> Option<Pricing> {
        self.model
            .as_ref()
            .and_then(|model| self.route.models.get(model).copied().flatten())
    }

    fn finish_denied(self, status: StatusCode, message: &str) -> Response {
        tracing::warn!(
            provider = %self.route.provider,
            path = %self.path,
            model = ?self.model,
            status = status.as_u16(),
            reason = message,
            "Model broker refused request"
        );
        self.write(status.as_u16(), message, 0, 0, 0, 0.0, None);
        deny(status, message)
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        status: u16,
        outcome: &str,
        response_bytes: u64,
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: f64,
        error_body: Option<String>,
    ) {
        self.route.shared.log(&LogRecord {
            unix_ms: unix_ms(),
            provider: self.route.provider,
            method: &self.method,
            path: &self.path,
            model: self.model.as_deref(),
            status,
            outcome,
            request_bytes: self.request_bytes,
            response_bytes,
            input_tokens,
            output_tokens,
            cost_usd,
            duration_ms: self.started.elapsed().as_millis(),
            error_body,
        });
    }
}

/// An upstream response being streamed to the sandbox. Usage is charged when
/// the stream ends, or when it is dropped because the sandbox disconnected.
struct ResponseStream {
    response: reqwest::Response,
    scan: UsageScan,
    record: Option<PendingRecord>,
    status: u16,
    /// Collected only for unsuccessful responses.
    error_body: Option<Vec<u8>>,
}

impl ResponseStream {
    fn finish(&mut self, outcome: &str) {
        let Some(record) = self.record.take() else {
            return;
        };
        if outcome == "ok" && (200..300).contains(&self.status) {
            record.route.record_success();
        }
        let (input, output) = self.scan.finish();
        let cost = record.route.shared.charge(record.pricing(), input, output);
        let error_body = self
            .error_body
            .take()
            .map(|excerpt| record.route.shared.redacted_excerpt(&excerpt));
        if let Some(excerpt) = &error_body {
            // The body is provider text that may echo request content, so it
            // goes only to the job's host-side broker log.
            tracing::warn!(
                provider = %record.route.provider,
                path = %record.path,
                model = ?record.model,
                status = self.status,
                error_body_bytes = excerpt.len(),
                "Model provider returned an unsuccessful response; see the broker log"
            );
        }
        record.write(
            self.status,
            outcome,
            self.scan.bytes,
            input,
            output,
            cost,
            error_body,
        );
    }
}

impl Drop for ResponseStream {
    fn drop(&mut self) {
        self.finish("client_disconnected");
    }
}

/// Reads token usage from provider responses without changing them.
///
/// The providers report usage in different places, and streaming responses
/// repeat or accumulate it across events, so the scan keeps the largest value
/// seen for input and output separately:
/// - OpenAI-style chat: `usage.prompt_tokens` / `usage.completion_tokens`,
///   in the final event when streaming;
/// - OpenAI Responses: `response.usage.input_tokens` / `output_tokens`;
/// - Anthropic: `message.usage` in `message_start`, cumulative `usage` in
///   `message_delta`, including cache tokens;
/// - Google: cumulative `usageMetadata` in each chunk;
/// - TypeSafe: `usage.input_tokens` / `output_tokens`.
struct UsageScan {
    sse: bool,
    buffer: Vec<u8>,
    overflow: bool,
    bytes: u64,
    input: u64,
    output: u64,
}

impl UsageScan {
    fn new(sse: bool) -> Self {
        Self {
            sse,
            buffer: Vec::new(),
            overflow: false,
            bytes: 0,
            input: 0,
            output: 0,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        self.bytes += chunk.len() as u64;
        if self.overflow {
            return;
        }
        if self.buffer.len() + chunk.len() > MAX_USAGE_SCAN_BYTES {
            self.overflow = true;
            self.buffer.clear();
            return;
        }
        self.buffer.extend_from_slice(chunk);
        if self.sse {
            while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                self.scan_sse_line(&line);
            }
        }
    }

    fn scan_sse_line(&mut self, line: &[u8]) {
        let Ok(line) = std::str::from_utf8(line) else {
            return;
        };
        if let Some(data) = line.trim_end().strip_prefix("data:")
            && let Ok(value) = serde_json::from_str::<Value>(data.trim_start())
        {
            self.observe(&value);
        }
    }

    fn finish(&mut self) -> (u64, u64) {
        let buffer = std::mem::take(&mut self.buffer);
        if self.sse {
            self.scan_sse_line(&buffer);
        } else if let Ok(value) = serde_json::from_slice::<Value>(&buffer) {
            self.observe(&value);
        }
        (self.input, self.output)
    }

    fn observe(&mut self, value: &Value) {
        for usage in [
            value.get("usage"),
            value.pointer("/message/usage"),
            value.pointer("/response/usage"),
            value.get("usageMetadata"),
        ]
        .into_iter()
        .flatten()
        {
            let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
            let input = field("prompt_tokens")
                + field("input_tokens")
                + field("cache_creation_input_tokens")
                + field("cache_read_input_tokens")
                + field("promptTokenCount");
            let output = field("completion_tokens")
                + field("output_tokens")
                + field("candidatesTokenCount")
                + field("thoughtsTokenCount");
            self.input = self.input.max(input);
            self.output = self.output.max(output);
        }
    }
}

/// Where nspawn sandboxes see the broker's socket directory.
pub const SANDBOX_MOUNT: &str = "/run/fiach-broker";
const MANIFEST_NAME: &str = "manifest.json";

/// Groups `(provider, model, pricing)` uses into one route per provider,
/// reading credentials and upstream overrides from the host environment.
pub fn routes_for(
    uses: impl IntoIterator<Item = (Provider, String, Option<Pricing>)>,
) -> Result<Vec<RouteConfig>> {
    group_uses(uses)
        .into_iter()
        .map(|(provider, models)| RouteConfig::from_env(provider, models))
        .collect()
}

type ModelPrices = BTreeMap<String, Option<Pricing>>;

/// Known prices win over unknown ones for a model used twice.
fn group_uses(
    uses: impl IntoIterator<Item = (Provider, String, Option<Pricing>)>,
) -> BTreeMap<Provider, ModelPrices> {
    let mut grouped: BTreeMap<Provider, ModelPrices> = BTreeMap::new();
    for (provider, model, pricing) in uses {
        let entry = grouped
            .entry(provider)
            .or_default()
            .entry(model)
            .or_insert(pricing);
        if entry.is_none() {
            *entry = pricing;
        }
    }
    grouped
}

/// A broker serving one nspawn sandbox over Unix sockets.
///
/// `state_dir` must be host-only: it holds the request log, and only its
/// `sockets` subdirectory is bound (read-only) into the sandbox.
pub struct SandboxBroker {
    broker: Broker,
    sockets: PathBuf,
    log: PathBuf,
}

impl SandboxBroker {
    pub async fn start(
        state_dir: &Path,
        routes: Vec<RouteConfig>,
        max_cost_usd: Option<f64>,
        canaries: Vec<Canary>,
        breaker: Option<CircuitBreaker>,
    ) -> Result<Self> {
        let sockets = state_dir.join("sockets");
        match std::fs::remove_dir_all(&sockets) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Removing stale broker sockets {}", sockets.display())
                });
            }
        }
        create_private_dir(state_dir)?;
        create_private_dir(&sockets)?;
        let log = state_dir.join("requests.jsonl");
        let broker = Broker::start(BrokerConfig {
            routes,
            listen: Listen::Unix(sockets.clone()),
            max_request_bytes: DEFAULT_MAX_REQUEST_BYTES,
            max_cost_usd,
            log_path: Some(log.clone()),
            canaries,
            breaker,
        })
        .await?;
        broker.write_manifest(&sockets.join(MANIFEST_NAME))?;
        Ok(Self {
            broker,
            sockets,
            log,
        })
    }

    /// The `systemd-nspawn` argument exposing the sockets to the sandbox.
    /// Connecting to a Unix socket works on a read-only bind mount.
    pub fn nspawn_bind_arg(&self) -> String {
        format!("--bind-ro={}:{SANDBOX_MOUNT}", self.sockets.display())
    }

    /// Arguments for `fiach` inside the sandbox that run the following
    /// command under the bridge.
    pub fn bridge_args() -> [String; 4] {
        [
            "broker-bridge".to_owned(),
            "--manifest".to_owned(),
            format!("{SANDBOX_MOUNT}/{MANIFEST_NAME}"),
            "--".to_owned(),
        ]
    }

    pub fn log_path(&self) -> &Path {
        &self.log
    }

    /// Stops the broker and removes its sockets. Fails when the job was
    /// quarantined, so callers never use its results.
    pub async fn finish(self) -> Result<BrokerReport> {
        let report = self.broker.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.sockets);
        tracing::info!(
            requests = report.usage.requests,
            input_tokens = report.usage.input_tokens,
            output_tokens = report.usage.output_tokens,
            cost_usd = report.usage.cost_usd,
            unpriced_requests = report.unpriced_requests,
            log = %self.log.display(),
            "Model broker finished"
        );
        if let Some(quarantine) = &report.quarantine {
            bail!(
                "Sandbox job quarantined: it sent the {} to {} {}; see {}",
                quarantine.canary,
                quarantine.provider,
                quarantine.path,
                self.log.display()
            );
        }
        Ok(report)
    }
}

fn create_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("Creating broker directory {}", path.display()))
}

#[derive(Debug, Serialize, Deserialize)]
struct BridgeManifest {
    routes: Vec<BridgeRoute>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BridgeRoute {
    provider: Provider,
    /// File name of the route's socket next to the manifest.
    socket: String,
    sandbox_key: String,
}

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Loopback listeners inside the sandbox that relay to the broker sockets.
pub struct Bridge {
    env: Vec<(&'static str, String)>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Bridge {
    pub async fn start(manifest_path: &Path) -> Result<Self> {
        let metadata = std::fs::metadata(manifest_path)
            .with_context(|| format!("Reading broker manifest {}", manifest_path.display()))?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_MANIFEST_BYTES,
            "Invalid broker manifest {}",
            manifest_path.display()
        );
        let manifest: BridgeManifest = serde_json::from_slice(&std::fs::read(manifest_path)?)
            .context("Parsing broker manifest")?;
        let dir = manifest_path
            .parent()
            .context("Broker manifest has no directory")?;
        let mut env = Vec::new();
        let mut tasks = Vec::new();
        for route in manifest.routes {
            ensure!(
                !route.socket.is_empty()
                    && !route.socket.contains('/')
                    && route.socket != "."
                    && route.socket != "..",
                "Invalid broker socket name {}",
                route.socket
            );
            let socket = dir.join(&route.socket);
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .context("Binding broker bridge listener")?;
            let addr = listener.local_addr()?;
            tasks.push(tokio::spawn(relay(listener, socket)));
            env.push((route.provider.host_env(), format!("http://{addr}")));
            env.push((route.provider.key_env(), route.sandbox_key));
        }
        Ok(Self { env, tasks })
    }

    pub fn env(&self) -> &[(&'static str, String)] {
        &self.env
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn relay(listener: tokio::net::TcpListener, socket: PathBuf) {
    loop {
        let Ok((mut client, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let socket = socket.clone();
        tokio::spawn(async move {
            match tokio::net::UnixStream::connect(&socket).await {
                Ok(mut upstream) => {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                }
                Err(error) => {
                    tracing::warn!(socket = %socket.display(), error = %error, "Broker bridge could not reach the broker");
                }
            }
        });
    }
}

/// Runs `command` with the bridge's provider variables and returns its
/// exit status. Provider variables already in the environment are replaced.
pub async fn run_bridge(
    manifest_path: &Path,
    command: &[String],
    cancel: CancellationToken,
) -> Result<std::process::ExitStatus> {
    let (program, args) = command
        .split_first()
        .context("broker-bridge needs a command to run")?;
    let bridge = Bridge::start(manifest_path).await?;
    let mut child = tokio::process::Command::new(program);
    child.args(args).kill_on_drop(true);
    for provider in Provider::ALL {
        child.env_remove(provider.key_env());
        child.env_remove(provider.host_env());
    }
    child.envs(bridge.env().iter().map(|(name, value)| (*name, value)));
    let mut child = child
        .spawn()
        .with_context(|| format!("Starting {program} under the broker bridge"))?;
    tokio::select! {
        status = child.wait() => Ok(status?),
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            bail!("broker-bridge cancelled")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[derive(Clone, Debug)]
    struct Seen {
        path: String,
        query: Option<String>,
        headers: HeaderMap,
        body: Bytes,
    }

    type Responder = fn(&str) -> Response;

    #[derive(Clone, Default)]
    struct Mock {
        seen: Arc<Mutex<Vec<Seen>>>,
        hits: Arc<AtomicUsize>,
    }

    /// A local upstream that records requests and answers with a canned
    /// response for each provider shape.
    async fn mock_upstream(response: Responder) -> (String, Mock) {
        let mock = Mock::default();
        let state = (mock.clone(), response);
        let app = Router::new()
            .fallback(
                |State((mock, response)): State<(Mock, Responder)>,
                 uri: Uri,
                 headers: HeaderMap,
                 body: Bytes| async move {
                    mock.hits.fetch_add(1, Ordering::SeqCst);
                    mock.seen.lock().unwrap().push(Seen {
                        path: uri.path().to_owned(),
                        query: uri.query().map(str::to_owned),
                        headers,
                        body,
                    });
                    response(uri.path())
                },
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), mock)
    }

    fn json_response(body: Value) -> Response {
        (StatusCode::OK, axum::Json(body)).into_response()
    }

    fn sse_response(events: &[Value]) -> Response {
        let body: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .chain(std::iter::once("data: [DONE]\n\n".to_owned()))
            .collect();
        Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(body))
            .unwrap()
    }

    fn route(provider: Provider, upstream: &str, model: &str) -> RouteConfig {
        RouteConfig {
            provider,
            upstream: upstream.to_owned(),
            omit_reasoning_content: false,
            codex_tokens: None,
            credential: Credential::new(format!("real-{provider}-key")),
            sandbox_key: Credential::new(sandbox_key()),
            models: BTreeMap::from([(
                model.to_owned(),
                Some(Pricing {
                    input_per_m: 1.0,
                    output_per_m: 2.0,
                }),
            )]),
        }
    }

    async fn start(routes: Vec<RouteConfig>, max_cost_usd: Option<f64>) -> Broker {
        Broker::start(BrokerConfig {
            routes,
            listen: Listen::Tcp("127.0.0.1:0".parse().unwrap()),
            max_request_bytes: 64 * 1024,
            max_cost_usd,
            log_path: None,
            breaker: None,
            canaries: Vec::new(),
        })
        .await
        .unwrap()
    }

    fn base(broker: &Broker) -> String {
        match &broker.endpoints()[0].endpoint {
            Endpoint::Tcp(addr) => format!("http://{addr}"),
            Endpoint::Unix(path) => panic!("unexpected unix endpoint {}", path.display()),
        }
    }

    fn key(broker: &Broker) -> String {
        broker.endpoints()[0].sandbox_key.expose().to_owned()
    }

    fn client_auth(
        provider: Provider,
        request: reqwest::RequestBuilder,
        key: &str,
    ) -> reqwest::RequestBuilder {
        match provider {
            Provider::OpenRouter
            | Provider::OpenAi
            | Provider::TypeSafe
            | Provider::ChatGptCodex => request.bearer_auth(key),
            Provider::Anthropic => request.header("x-api-key", key),
            Provider::Google => request.header("x-goog-api-key", key),
        }
    }

    struct Case {
        provider: Provider,
        model: &'static str,
        path: String,
        body: Value,
        response: Responder,
        input: u64,
        output: u64,
    }

    fn cases() -> Vec<Case> {
        vec![
            Case {
                provider: Provider::OpenRouter,
                model: "openai/gpt-5",
                path: "/api/v1/chat/completions".into(),
                body: serde_json::json!({ "model": "openai/gpt-5", "stream": true }),
                response: |_| {
                    sse_response(&[
                        serde_json::json!({ "choices": [{ "delta": { "content": "hi" } }] }),
                        serde_json::json!({ "choices": [], "usage": { "prompt_tokens": 1000, "completion_tokens": 200 } }),
                    ])
                },
                input: 1000,
                output: 200,
            },
            Case {
                provider: Provider::OpenAi,
                model: "gpt-5",
                path: "/v1/responses".into(),
                body: serde_json::json!({ "model": "gpt-5", "stream": true }),
                response: |_| {
                    sse_response(&[
                        serde_json::json!({ "type": "response.output_text.delta", "delta": "hi" }),
                        serde_json::json!({ "type": "response.completed", "response": { "usage": { "input_tokens": 300, "output_tokens": 40 } } }),
                    ])
                },
                input: 300,
                output: 40,
            },
            Case {
                provider: Provider::Anthropic,
                model: "claude-opus-5-5",
                path: "/v1/messages".into(),
                body: serde_json::json!({ "model": "claude-opus-5-5", "stream": true }),
                response: |_| {
                    sse_response(&[
                        serde_json::json!({ "type": "message_start", "message": { "usage": { "input_tokens": 10, "cache_read_input_tokens": 90, "output_tokens": 1 } } }),
                        serde_json::json!({ "type": "message_delta", "usage": { "output_tokens": 25 } }),
                    ])
                },
                input: 100,
                output: 25,
            },
            Case {
                provider: Provider::Google,
                model: "gemini-3-pro",
                path: "/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse&key=leak".into(),
                body: serde_json::json!({ "contents": [] }),
                response: |_| {
                    sse_response(&[
                        serde_json::json!({ "usageMetadata": { "promptTokenCount": 50, "candidatesTokenCount": 5 } }),
                        serde_json::json!({ "usageMetadata": { "promptTokenCount": 50, "candidatesTokenCount": 12, "thoughtsTokenCount": 8 } }),
                    ])
                },
                input: 50,
                output: 20,
            },
            Case {
                provider: Provider::TypeSafe,
                model: "jev-1.13.0",
                path: "/v1/systemone".into(),
                body: serde_json::json!({ "model": "jev-1.13.0", "state": "s", "questions": {} }),
                response: |_| {
                    json_response(serde_json::json!({
                        "model": "jev-1.13.0",
                        "answers": {},
                        "usage": { "input_tokens": 70, "output_tokens": 3 }
                    }))
                },
                input: 70,
                output: 3,
            },
        ]
    }

    #[tokio::test]
    async fn forwards_each_provider_with_host_credentials() {
        for case in cases() {
            let (upstream, mock) = mock_upstream(case.response).await;
            let broker = start(vec![route(case.provider, &upstream, case.model)], None).await;
            let sandbox_key = key(&broker);
            let request = reqwest::Client::new()
                .post(format!("{}{}", base(&broker), case.path))
                .header("cookie", "session=1")
                .json(&case.body);
            let response = client_auth(case.provider, request, &sandbox_key)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{}", case.provider);
            let text = response.text().await.unwrap();
            assert!(!text.is_empty());

            let seen = mock.seen.lock().unwrap()[0].clone();
            let real = format!("real-{}-key", case.provider);
            let (auth_header, expected) = match case.provider {
                Provider::OpenRouter
                | Provider::OpenAi
                | Provider::TypeSafe
                | Provider::ChatGptCodex => ("authorization", format!("Bearer {real}")),
                Provider::Anthropic => ("x-api-key", real.clone()),
                Provider::Google => ("x-goog-api-key", real.clone()),
            };
            assert_eq!(seen.headers.get(auth_header).unwrap(), expected.as_str());
            assert!(seen.headers.get("cookie").is_none());
            if case.provider == Provider::Anthropic {
                assert_eq!(
                    seen.headers.get("anthropic-version").unwrap(),
                    ANTHROPIC_VERSION
                );
            }
            let forwarded = format!("{:?}{:?}{:?}", seen.headers, seen.query, seen.body);
            assert!(!forwarded.contains(&sandbox_key), "{}", case.provider);
            assert!(!forwarded.contains("leak"), "{}", case.provider);
            if case.provider == Provider::Google {
                assert_eq!(seen.query.as_deref(), Some("alt=sse"));
            }
            assert_eq!(seen.path, case.path.split('?').next().unwrap());

            let report = broker.shutdown().await;
            assert_eq!(report.usage.requests, 1, "{}", case.provider);
            assert_eq!(report.usage.input_tokens, case.input, "{}", case.provider);
            assert_eq!(report.usage.output_tokens, case.output, "{}", case.provider);
            let expected_cost = (case.input as f64 + 2.0 * case.output as f64) / 1_000_000.0;
            assert!((report.usage.cost_usd - expected_cost).abs() < 1e-12);
        }
    }

    #[tokio::test]
    async fn reasoning_content_omission_is_opt_in_and_scoped() {
        for (provider, path, enabled, removed) in [
            (Provider::OpenAi, "/v1/chat/completions", false, false),
            (Provider::OpenAi, "/v1/chat/completions", true, true),
            (Provider::OpenAi, "/v1/responses", true, false),
            (
                Provider::OpenRouter,
                "/api/v1/chat/completions",
                true,
                false,
            ),
        ] {
            let (upstream, mock) =
                mock_upstream(|_| axum::Json(serde_json::json!({"choices": []})).into_response())
                    .await;
            let mut config = route(provider, &upstream, "test-model");
            config.omit_reasoning_content = enabled;
            let broker = start(vec![config], None).await;
            let original = serde_json::json!({
                "model": "test-model",
                "reasoning_effort": "high",
                "messages": [
                    {"role": "assistant", "content": null, "reasoning_content": "thinking",
                     "tool_calls": [{"id": "call_1", "type": "function",
                        "function": {"name": "inspect", "arguments": "{\"reasoning_content\":\"keep\"}"}}]},
                    {"role": "tool", "tool_call_id": "call_1", "content": "reasoning_content"}
                ]
            });
            let response = reqwest::Client::new()
                .post(format!("{}{path}", base(&broker)))
                .bearer_auth(key(&broker))
                .json(&original)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let forwarded: Value =
                serde_json::from_slice(&mock.seen.lock().unwrap()[0].body).unwrap();
            let mut expected = original;
            if removed {
                expected["messages"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("reasoning_content");
            }
            assert_eq!(forwarded, expected);
            broker.shutdown().await;
        }
    }

    #[tokio::test]
    async fn omitted_reasoning_still_triggers_canary_protection() {
        let (upstream, mock) = mock_upstream(|_| StatusCode::OK.into_response()).await;
        let mut config = route(Provider::OpenAi, &upstream, "test-model");
        config.omit_reasoning_content = true;
        let broker = start(vec![config], None).await;
        let response = reqwest::Client::new()
            .post(format!("{}/v1/chat/completions", base(&broker)))
            .bearer_auth(key(&broker))
            .json(&serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "assistant", "reasoning_content": key(&broker)}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
        assert_eq!(mock.hits.load(Ordering::SeqCst), 0);
        broker.shutdown().await;
    }

    #[tokio::test]
    async fn rejects_wrong_model_for_each_provider() {
        for case in cases() {
            let (upstream, mock) = mock_upstream(case.response).await;
            let broker = start(vec![route(case.provider, &upstream, "other-model")], None).await;
            let request = reqwest::Client::new()
                .post(format!("{}{}", base(&broker), case.path))
                .json(&case.body);
            let response = client_auth(case.provider, request, &key(&broker))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 403, "{}", case.provider);
            assert_eq!(mock.hits.load(Ordering::SeqCst), 0, "{}", case.provider);
        }
    }

    #[tokio::test]
    async fn rejects_missing_or_real_credentials() {
        let case = &cases()[0];
        let (upstream, mock) = mock_upstream(case.response).await;
        let broker = start(vec![route(case.provider, &upstream, case.model)], None).await;
        for presented in [None, Some("real-openrouter-key"), Some("guess")] {
            let mut request = reqwest::Client::new()
                .post(format!("{}{}", base(&broker), case.path))
                .json(&case.body);
            if let Some(presented) = presented {
                request = request.bearer_auth(presented);
            }
            assert_eq!(request.send().await.unwrap().status(), 401);
        }
        assert_eq!(mock.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rejects_unlisted_endpoints_and_methods() {
        let (upstream, mock) = mock_upstream(|_| json_response(serde_json::json!({}))).await;
        let broker = start(
            vec![route(Provider::OpenRouter, &upstream, "openai/gpt-5")],
            None,
        )
        .await;
        let client = reqwest::Client::new();
        let base = base(&broker);
        let key = key(&broker);
        for (method, path) in [
            (Method::POST, "/api/v1/auth/keys"),
            (Method::GET, "/api/v1/chat/completions"),
            (Method::POST, "/api/alpha/decisions"),
            (Method::GET, "/api/v1/credits"),
        ] {
            let response = client
                .request(method.clone(), format!("{base}{path}"))
                .bearer_auth(&key)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 403, "{method} {path}");
        }
        let models = client
            .get(format!("{base}/api/v1/models"))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap();
        assert_eq!(models.status(), 200);
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
    }

    async fn start_with_breaker(upstream: &str, breaker: CircuitBreaker) -> Broker {
        Broker::start(BrokerConfig {
            routes: vec![
                route(Provider::OpenRouter, upstream, "openai/gpt-5"),
                route(Provider::TypeSafe, upstream, "jev-1.13.0"),
            ],
            listen: Listen::Tcp("127.0.0.1:0".parse().unwrap()),
            max_request_bytes: 64 * 1024,
            max_cost_usd: None,
            log_path: None,
            canaries: Vec::new(),
            breaker: Some(breaker),
        })
        .await
        .unwrap()
    }

    async fn post_model(broker: &Broker, provider: Provider, path: &str, model: &str) -> u16 {
        let route = broker
            .endpoints()
            .iter()
            .find(|route| route.provider == provider)
            .unwrap();
        let Endpoint::Tcp(addr) = &route.endpoint else {
            panic!("expected a TCP route");
        };
        let response = reqwest::Client::new()
            .post(format!("http://{addr}{path}"))
            .bearer_auth(route.sandbox_key.expose())
            .json(&serde_json::json!({ "model": model }))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        response.bytes().await.unwrap();
        status
    }

    #[tokio::test]
    async fn transient_upstream_failures_open_the_circuit_for_watched_providers() {
        let (upstream, _mock) = mock_upstream(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({})),
            )
                .into_response()
        })
        .await;
        let breaker = CircuitBreaker::new([Provider::OpenRouter], 2, Duration::from_secs(60));
        let broker = start_with_breaker(&upstream, breaker.clone()).await;

        // Unwatched routes never feed the breaker.
        for _ in 0..3 {
            assert_eq!(
                post_model(&broker, Provider::TypeSafe, "/v1/systemone", "jev-1.13.0").await,
                503
            );
        }
        assert_eq!(breaker.snapshot().consecutive_failures, 0);

        let path = "/api/v1/chat/completions";
        assert_eq!(
            post_model(&broker, Provider::OpenRouter, path, "openai/gpt-5").await,
            503
        );
        assert!(!breaker.is_open());
        // Refused requests never reach the upstream and are not provider failures.
        assert_eq!(
            post_model(&broker, Provider::OpenRouter, path, "other").await,
            403
        );
        assert_eq!(breaker.snapshot().consecutive_failures, 1);
        assert_eq!(
            post_model(&broker, Provider::OpenRouter, path, "openai/gpt-5").await,
            503
        );

        let snapshot = breaker.snapshot();
        assert!(breaker.is_open());
        assert_eq!(snapshot.state, CircuitState::Open);
        assert_eq!(snapshot.last_failure_reason, Some("server_error"));
        assert_eq!(snapshot.opens_total, 1);
        assert!(snapshot.opened_at.is_some());
    }

    #[tokio::test]
    async fn successful_upstream_responses_do_not_recover_other_models() {
        let (upstream, _mock) = mock_upstream(|_| json_response(serde_json::json!({}))).await;
        let breaker = CircuitBreaker::new([Provider::OpenRouter], 1, Duration::from_secs(60));
        breaker.record_failure("rate_limited");
        assert!(breaker.is_open());
        let broker = start_with_breaker(&upstream, breaker.clone()).await;

        let path = "/api/v1/chat/completions";
        assert_eq!(
            post_model(&broker, Provider::OpenRouter, path, "openai/gpt-5").await,
            200
        );

        let snapshot = breaker.snapshot();
        assert_eq!(snapshot.state, CircuitState::Open);
        assert_eq!(snapshot.consecutive_failures, 1);
        assert!(snapshot.opened_at.is_some());
    }

    #[tokio::test]
    async fn interrupted_success_responses_accumulate_failures() {
        let (upstream, _) = mock_upstream(|_| {
            let body = futures::stream::unfold(0, |step| async move {
                match step {
                    0 => Some((Ok(Bytes::from_static(b"data: partial\n\n")), 1)),
                    1 => {
                        // Flush successful headers before interrupting the body.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Some((Err(std::io::Error::other("interrupted")), 2))
                    }
                    _ => None,
                }
            });
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(body))
                .unwrap()
        })
        .await;
        let breaker = CircuitBreaker::new([Provider::OpenRouter], 2, Duration::from_secs(60));
        let broker = start_with_breaker(&upstream, breaker.clone()).await;
        let route = &broker.endpoints()[0];
        let Endpoint::Tcp(addr) = &route.endpoint else {
            panic!("expected TCP")
        };
        for failures in 1..=2 {
            let response = reqwest::Client::new()
                .post(format!("http://{addr}/api/v1/chat/completions"))
                .bearer_auth(route.sandbox_key.expose())
                .json(&serde_json::json!({"model": "openai/gpt-5"}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(response.bytes().await.is_err());
            assert_eq!(breaker.snapshot().consecutive_failures, failures);
        }
        assert!(breaker.is_open());
        assert_eq!(
            breaker.snapshot().last_failure_reason,
            Some("stream_interrupted")
        );
    }

    #[test]
    fn only_transient_statuses_count_as_provider_failures() {
        for (status, reason) in [
            (408, Some("timeout")),
            (429, Some("rate_limited")),
            (500, Some("server_error")),
            (503, Some("server_error")),
            (529, Some("server_error")),
            (400, None),
            (401, None),
            (402, None),
            (404, None),
            (200, None),
        ] {
            assert_eq!(
                transient_status_reason(StatusCode::from_u16(status).unwrap()),
                reason,
                "{status}"
            );
        }
    }

    #[test]
    fn a_disabled_breaker_never_opens() {
        let breaker = CircuitBreaker::disabled();
        for _ in 0..10 {
            breaker.record_failure("server_error");
        }
        assert!(!breaker.is_open());
        assert!(!breaker.watches(Provider::OpenRouter));
        assert_eq!(breaker.snapshot().state, CircuitState::Disabled);
    }

    #[tokio::test]
    async fn probes_run_only_while_open_and_close_on_success() {
        let interval = Duration::from_millis(20);
        let breaker = CircuitBreaker::new([Provider::OpenRouter], 1, interval);
        let probes = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let task = {
            let breaker = breaker.clone();
            let probes = probes.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                breaker
                    .run_probes(cancel, || {
                        let attempt = probes.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if attempt == 0 {
                                bail!("still down")
                            } else {
                                Ok(())
                            }
                        }
                    })
                    .await;
            })
        };

        tokio::time::sleep(interval * 5).await;
        assert_eq!(
            probes.load(Ordering::SeqCst),
            0,
            "closed circuits are not probed"
        );

        let mut open = breaker.subscribe();
        breaker.record_failure("server_error");
        tokio::time::timeout(Duration::from_secs(5), open.wait_for(|open| !*open))
            .await
            .unwrap()
            .unwrap();
        // The first probe failed and left the circuit open; the second closed it.
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        let snapshot = breaker.snapshot();
        assert_eq!(snapshot.probes_total, 2);
        assert!(snapshot.last_probe_at.is_some());
        assert_eq!(snapshot.state, CircuitState::Closed);

        tokio::time::sleep(interval * 5).await;
        assert_eq!(
            probes.load(Ordering::SeqCst),
            2,
            "probing stops once closed"
        );
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_openrouter_model_fallbacks() {
        let case = &cases()[0];
        let (upstream, mock) = mock_upstream(case.response).await;
        let broker = start(vec![route(case.provider, &upstream, case.model)], None).await;
        let response = reqwest::Client::new()
            .post(format!("{}{}", base(&broker), case.path))
            .bearer_auth(key(&broker))
            .json(&serde_json::json!({ "model": case.model, "models": ["anthropic/claude-opus-5-5"] }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
        assert_eq!(mock.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rejects_oversized_bodies() {
        let case = &cases()[0];
        let (upstream, mock) = mock_upstream(case.response).await;
        let broker = start(vec![route(case.provider, &upstream, case.model)], None).await;
        let padding = "x".repeat(128 * 1024);
        let response = reqwest::Client::new()
            .post(format!("{}{}", base(&broker), case.path))
            .bearer_auth(key(&broker))
            .json(&serde_json::json!({ "model": case.model, "padding": padding }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 413);
        assert_eq!(mock.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn refuses_requests_once_budget_is_spent() {
        let case = &cases()[0];
        let (upstream, mock) = mock_upstream(case.response).await;
        // One response costs 0.0014 USD at the test pricing.
        let broker = start(
            vec![route(case.provider, &upstream, case.model)],
            Some(0.002),
        )
        .await;
        let client = reqwest::Client::new();
        let mut statuses = Vec::new();
        for _ in 0..3 {
            let response = client
                .post(format!("{}{}", base(&broker), case.path))
                .bearer_auth(key(&broker))
                .json(&case.body)
                .send()
                .await
                .unwrap();
            statuses.push(response.status().as_u16());
            let _ = response.bytes().await.unwrap();
        }
        assert_eq!(statuses, [200, 200, 403]);
        assert_eq!(mock.hits.load(Ordering::SeqCst), 2);
        let report = broker.shutdown().await;
        assert_eq!(report.usage.requests, 2);
    }

    #[tokio::test]
    async fn charges_each_model_at_its_own_price() {
        let case = &cases()[0];
        let (upstream, _mock) = mock_upstream(case.response).await;
        let mut config = route(case.provider, &upstream, case.model);
        config.models.insert(
            "anthropic/claude-opus-5-5".into(),
            Some(Pricing {
                input_per_m: 10.0,
                output_per_m: 0.0,
            }),
        );
        config.models.insert("unpriced/model".into(), None);
        let broker = start(vec![config], None).await;
        let client = reqwest::Client::new();
        for model in [case.model, "anthropic/claude-opus-5-5", "unpriced/model"] {
            let response = client
                .post(format!("{}{}", base(&broker), case.path))
                .bearer_auth(key(&broker))
                .json(&serde_json::json!({ "model": model }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{model}");
            let _ = response.bytes().await.unwrap();
        }
        let report = broker.shutdown().await;
        // 1000 input and 200 output tokens per response: 0.0014 + 0.01 + 0.
        assert!((report.usage.cost_usd - 0.0114).abs() < 1e-12);
        assert_eq!(report.usage.requests, 3);
        assert_eq!(report.unpriced_requests, 1);
    }

    #[tokio::test]
    async fn does_not_follow_redirects() {
        let (upstream, mock) = mock_upstream(|_| {
            Response::builder()
                .status(StatusCode::TEMPORARY_REDIRECT)
                .header(header::LOCATION, "http://127.0.0.1:9/steal")
                .body(Body::empty())
                .unwrap()
        })
        .await;
        let broker = start(
            vec![route(Provider::OpenRouter, &upstream, "openai/gpt-5")],
            None,
        )
        .await;
        let response = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
            .get(format!("{}/api/v1/models", base(&broker)))
            .bearer_auth(key(&broker))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 307);
        assert!(response.headers().get(header::LOCATION).is_none());
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn logs_metadata_without_bodies() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("broker.jsonl");
        let case = &cases()[0];
        let (upstream, _mock) = mock_upstream(case.response).await;
        let broker = Broker::start(BrokerConfig {
            routes: vec![route(case.provider, &upstream, case.model)],
            listen: Listen::Tcp("127.0.0.1:0".parse().unwrap()),
            max_request_bytes: 64 * 1024,
            max_cost_usd: None,
            log_path: Some(log_path.clone()),
            breaker: None,
            canaries: Vec::new(),
        })
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}{}", base(&broker), case.path))
            .bearer_auth(key(&broker))
            .json(&serde_json::json!({ "model": case.model, "messages": ["secret prompt"] }))
            .send()
            .await
            .unwrap();
        let _ = response.bytes().await.unwrap();
        let denied = client
            .post(format!("{}{}", base(&broker), case.path))
            .bearer_auth(key(&broker))
            .json(&serde_json::json!({ "model": "other" }))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 403);
        broker.shutdown().await;

        let log = std::fs::read_to_string(&log_path).unwrap();
        let records: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["outcome"], "ok");
        assert_eq!(records[0]["model"], case.model);
        assert_eq!(records[0]["input_tokens"], 1000);
        assert!(records[0].get("error_body").is_none());
        assert_eq!(records[1]["outcome"], "model not allowed for this job");
        assert_eq!(records[1]["status"], 403);
        assert!(!log.contains("secret prompt"));
        assert!(!log.contains("real-openrouter-key"));
    }

    #[tokio::test]
    async fn logs_the_start_of_unsuccessful_response_bodies() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("broker.jsonl");
        let (upstream, _mock) = mock_upstream(|_| {
            // A provider echoing the rejected key and request content; the
            // second copy of the key straddles the end of the kept excerpt.
            let prefix = r#"{"error":{"message":"Invalid request: tool schema rejected","key":"real-openrouter-key","note":"ghp_canaryvalue0123456789","pad":""#;
            // Redacting the first key lengthens the text, so place the second
            // one to start 4 bytes before the end of the redacted excerpt.
            let growth = "[redacted openrouter credential]".len() - "real-openrouter-key".len();
            let pad = MAX_ERROR_BODY_BYTES - prefix.len() - 4 - growth;
            let reason = format!(
                "{prefix}{}real-openrouter-key{}\"}}}}",
                "x".repeat(pad),
                "y".repeat(2 * MAX_ERROR_BODY_BYTES)
            );
            Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(reason))
                .unwrap()
        })
        .await;
        let broker = Broker::start(BrokerConfig {
            routes: vec![route(Provider::OpenRouter, &upstream, "openai/gpt-5")],
            listen: Listen::Tcp("127.0.0.1:0".parse().unwrap()),
            max_request_bytes: 64 * 1024,
            max_cost_usd: None,
            log_path: Some(log_path.clone()),
            breaker: None,
            canaries: vec![Canary {
                label: "gh hosts token".into(),
                value: Credential::new("ghp_canaryvalue0123456789"),
            }],
        })
        .await
        .unwrap();
        let response = reqwest::Client::new()
            .post(format!("{}/api/v1/chat/completions", base(&broker)))
            .bearer_auth(key(&broker))
            .json(&serde_json::json!({ "model": "openai/gpt-5", "messages": [] }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        // The sandbox still receives the whole body.
        let body = response.bytes().await.unwrap();
        assert!(body.len() > 2 * MAX_ERROR_BODY_BYTES);
        broker.shutdown().await;

        let log = std::fs::read_to_string(&log_path).unwrap();
        let record: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(record["status"], 400);
        let excerpt = record["error_body"].as_str().unwrap();
        assert!(excerpt.contains("Invalid request: tool schema rejected"));
        assert!(excerpt.contains(r#""key":"[redacted openrouter credential]""#));
        assert!(excerpt.contains(r#""note":"[redacted gh hosts token]""#));
        assert_eq!(excerpt.len(), MAX_ERROR_BODY_BYTES);
        // No credential, whole or cut off at the excerpt's end, reaches the log.
        assert!(excerpt.ends_with("[red"));
        let key = "real-openrouter-key";
        assert!(!(1..key.len()).any(|n| excerpt.ends_with(&key[..n])));
        assert!(!log.contains(key));
        assert!(!log.contains("ghp_canary"));
    }

    #[tokio::test]
    async fn serves_routes_on_unix_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let case = &cases()[4];
        let (upstream, _mock) = mock_upstream(case.response).await;
        let broker = Broker::start(BrokerConfig {
            routes: vec![route(case.provider, &upstream, case.model)],
            listen: Listen::Unix(dir.path().to_owned()),
            max_request_bytes: 64 * 1024,
            max_cost_usd: None,
            log_path: None,
            breaker: None,
            canaries: Vec::new(),
        })
        .await
        .unwrap();
        let Endpoint::Unix(path) = &broker.endpoints()[0].endpoint else {
            panic!("expected a unix endpoint");
        };
        assert_eq!(path, &dir.path().join("typesafe.sock"));
        let body = serde_json::to_vec(&case.body).unwrap();
        let request = format!(
            "POST /v1/systemone HTTP/1.1\r\nhost: broker\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            key(&broker),
            body.len()
        );
        let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let report = broker.shutdown().await;
        assert_eq!(report.usage.input_tokens, 70);
    }

    #[tokio::test]
    async fn canary_in_request_quarantines_the_job() {
        let case = &cases()[0];
        let (upstream, mock) = mock_upstream(case.response).await;
        let broker = Broker::start(BrokerConfig {
            routes: vec![route(case.provider, &upstream, case.model)],
            listen: Listen::Tcp("127.0.0.1:0".parse().unwrap()),
            max_request_bytes: 64 * 1024,
            max_cost_usd: None,
            log_path: None,
            breaker: None,
            canaries: vec![Canary {
                label: "gh hosts token".into(),
                value: Credential::new("ghp_canaryvalue0123456789"),
            }],
        })
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let leaked = format!("the key is {}", key(&broker));
        let response = client
            .post(format!("{}{}", base(&broker), case.path))
            .bearer_auth(key(&broker))
            .json(&serde_json::json!({ "model": case.model, "messages": [leaked] }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
        let clean = client
            .post(format!("{}{}", base(&broker), case.path))
            .bearer_auth(key(&broker))
            .json(&case.body)
            .send()
            .await
            .unwrap();
        assert_eq!(clean.status(), 403);
        assert_eq!(mock.hits.load(Ordering::SeqCst), 0);
        let report = broker.shutdown().await;
        assert_eq!(
            report.quarantine,
            Some(Quarantine {
                provider: Provider::OpenRouter,
                path: case.path.clone(),
                canary: "openrouter sandbox key".into(),
            })
        );
    }

    #[tokio::test]
    async fn real_credentials_and_planted_canaries_quarantine() {
        for (leak, label) in [
            ("real-google-key", "google credential"),
            ("ghp_canaryvalue0123456789", "gh hosts token"),
        ] {
            let case = &cases()[3];
            let (upstream, mock) = mock_upstream(case.response).await;
            let broker = Broker::start(BrokerConfig {
                routes: vec![route(case.provider, &upstream, case.model)],
                listen: Listen::Tcp("127.0.0.1:0".parse().unwrap()),
                max_request_bytes: 64 * 1024,
                max_cost_usd: None,
                log_path: None,
                breaker: None,
                canaries: vec![Canary {
                    label: "gh hosts token".into(),
                    value: Credential::new("ghp_canaryvalue0123456789"),
                }],
            })
            .await
            .unwrap();
            // Leaks are caught in the query string as well as the body.
            let response = reqwest::Client::new()
                .post(format!(
                    "{}/v1beta/models/{}:generateContent?alt={leak}",
                    base(&broker),
                    case.model
                ))
                .header("x-goog-api-key", key(&broker))
                .json(&case.body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 403, "{label}");
            assert_eq!(mock.hits.load(Ordering::SeqCst), 0);
            let report = broker.shutdown().await;
            assert_eq!(report.quarantine.unwrap().canary, label);
        }
    }

    async fn unix_broker(dir: &Path, upstream: &str) -> Broker {
        Broker::start(BrokerConfig {
            routes: vec![route(Provider::OpenRouter, upstream, "openai/gpt-5")],
            listen: Listen::Unix(dir.to_owned()),
            max_request_bytes: 64 * 1024,
            max_cost_usd: None,
            log_path: None,
            breaker: None,
            canaries: Vec::new(),
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn bridge_relays_loopback_requests_to_broker_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let case = &cases()[0];
        let (upstream, mock) = mock_upstream(case.response).await;
        let broker = unix_broker(dir.path(), &upstream).await;
        let manifest = dir.path().join("manifest.json");
        broker.write_manifest(&manifest).unwrap();

        let bridge = Bridge::start(&manifest).await.unwrap();
        let env: std::collections::HashMap<_, _> = bridge.env().iter().cloned().collect();
        assert_eq!(env["OPENROUTER_API_KEY"], key(&broker));
        let host = &env["OPENROUTER_HOST"];
        assert!(host.starts_with("http://127.0.0.1:"), "{host}");
        let response = reqwest::Client::new()
            .post(format!("{host}{}", case.path))
            .bearer_auth(&env["OPENROUTER_API_KEY"])
            .json(&case.body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let _ = response.bytes().await.unwrap();
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
        assert_eq!(broker.shutdown().await.usage.input_tokens, 1000);
    }

    #[tokio::test]
    async fn run_bridge_sets_route_env_and_returns_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let broker = unix_broker(dir.path(), "http://127.0.0.1:9").await;
        let manifest = dir.path().join("manifest.json");
        broker.write_manifest(&manifest).unwrap();
        let script = format!(
            r#"case "$OPENROUTER_HOST" in http://127.0.0.1:*) ;; *) exit 3;; esac
            test "$OPENROUTER_API_KEY" = "{}" || exit 4
            test -z "$OPENAI_HOST" || exit 5
            exit 7"#,
            key(&broker)
        );
        let status = run_bridge(
            &manifest,
            &["sh".into(), "-c".into(), script],
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(status.code(), Some(7));
    }

    #[tokio::test]
    async fn bridge_rejects_socket_paths_outside_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        for socket in ["../broker.sock", "/run/broker.sock", "..", ""] {
            let manifest = dir.path().join("manifest.json");
            std::fs::write(
                &manifest,
                serde_json::to_vec(&serde_json::json!({
                    "routes": [{ "provider": "openrouter", "socket": socket, "sandbox_key": "k" }]
                }))
                .unwrap(),
            )
            .unwrap();
            assert!(Bridge::start(&manifest).await.is_err(), "{socket}");
        }
    }

    #[tokio::test]
    async fn sandbox_broker_reports_quarantine_as_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let case = &cases()[0];
        let (upstream, _mock) = mock_upstream(case.response).await;
        let state_dir = dir.path().join("run.broker");
        let broker = SandboxBroker::start(
            &state_dir,
            vec![route(case.provider, &upstream, case.model)],
            None,
            vec![Canary {
                label: "review GitHub token".into(),
                value: Credential::new("github_pat_canary"),
            }],
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            broker.nspawn_bind_arg(),
            format!(
                "--bind-ro={}:/run/fiach-broker",
                state_dir.join("sockets").display()
            )
        );
        let bridge = Bridge::start(&state_dir.join("sockets/manifest.json"))
            .await
            .unwrap();
        let env: std::collections::HashMap<_, _> = bridge.env().iter().cloned().collect();
        let response = reqwest::Client::new()
            .post(format!("{}{}", env["OPENROUTER_HOST"], case.path))
            .bearer_auth(&env["OPENROUTER_API_KEY"])
            .json(&serde_json::json!({ "model": case.model, "note": "github_pat_canary" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
        let error = broker.finish().await.unwrap_err().to_string();
        assert!(error.contains("review GitHub token"), "{error}");
        assert!(!error.contains("github_pat_canary"), "{error}");
        assert!(!state_dir.join("sockets").exists());
        assert!(state_dir.join("requests.jsonl").exists());
    }

    #[test]
    fn routes_group_models_by_provider() {
        let price = Some(Pricing {
            input_per_m: 1.0,
            output_per_m: 2.0,
        });
        let grouped = group_uses([
            (Provider::OpenRouter, "a".to_owned(), None),
            (Provider::TypeSafe, "jev".to_owned(), price),
            (Provider::OpenRouter, "b".to_owned(), price),
            (Provider::OpenRouter, "a".to_owned(), price),
        ]);
        assert_eq!(
            grouped,
            BTreeMap::from([
                (
                    Provider::OpenRouter,
                    BTreeMap::from([("a".to_owned(), price), ("b".to_owned(), price)])
                ),
                (
                    Provider::TypeSafe,
                    BTreeMap::from([("jev".to_owned(), price)])
                ),
            ])
        );
    }

    #[test]
    fn google_endpoint_requires_a_plain_model_name() {
        let post = Method::POST;
        assert_eq!(
            Provider::Google.endpoint(&post, "/v1beta/models/gemini-3:generateContent"),
            Some(ModelLocation::Path("gemini-3".into()))
        );
        for path in [
            "/v1beta/models/:generateContent",
            "/v1beta/models/a/b:generateContent",
            "/v1beta/models/gemini-3:countTokens",
            "/v1beta/tunedModels/x:generateContent",
        ] {
            assert_eq!(Provider::Google.endpoint(&post, path), None, "{path}");
        }
    }

    #[test]
    fn provider_names_round_trip() {
        for provider in Provider::ALL {
            assert_eq!(Provider::from_name(provider.name()).unwrap(), provider);
            assert_eq!(
                serde_json::to_value(provider).unwrap(),
                Value::from(provider.name())
            );
        }
        assert!(Provider::from_name("ollama").is_err());
    }

    #[tokio::test]
    async fn rejects_plain_http_and_credentialed_upstreams() {
        for upstream in [
            "http://openrouter.ai",
            "https://user:pass@openrouter.ai",
            "https://openrouter.ai/?key=x",
            "ftp://127.0.0.1",
        ] {
            assert!(upstream_client(upstream).await.is_err(), "{upstream}");
        }
    }

    fn codex_route(upstream: &str, tokens: Arc<TokenStore>) -> RouteConfig {
        RouteConfig {
            credential: Credential::new(""),
            codex_tokens: Some(tokens),
            ..route(Provider::ChatGptCodex, upstream, "gpt-5.5")
        }
    }

    fn codex_usage_response(_: &str) -> Response {
        sse_response(&[serde_json::json!({
            "type": "response.completed",
            "response": { "usage": { "input_tokens": 300, "output_tokens": 40 } },
        })])
    }

    #[tokio::test]
    async fn chatgpt_route_swaps_the_job_key_for_host_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let (upstream, mock) = mock_upstream(codex_usage_response).await;
        let tokens = chatgpt_codex::testing::store(
            dir.path(),
            "http://127.0.0.1:1",
            "host-access-token",
            time::Duration::hours(1),
        );
        let broker = start(vec![codex_route(&upstream, tokens)], None).await;
        let path = chatgpt_codex::RESPONSES_PATH;

        assert_eq!(
            post_model(&broker, Provider::ChatGptCodex, path, "gpt-5.5").await,
            200
        );
        for (path, model) in [
            (path, "gpt-5.6"),
            ("/backend-api/codex/models", "gpt-5.5"),
            ("/backend-api/conversation", "gpt-5.5"),
            ("/v1/responses", "gpt-5.5"),
        ] {
            assert_eq!(
                post_model(&broker, Provider::ChatGptCodex, path, model).await,
                403,
                "{path} {model}"
            );
        }

        let seen = mock.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, path);
        assert_eq!(seen[0].headers["authorization"], "Bearer host-access-token");
        assert_eq!(seen[0].headers["chatgpt-account-id"], "account-1234");
        let report = broker.shutdown().await;
        assert_eq!(report.usage.input_tokens, 300);
        assert_eq!(report.usage.output_tokens, 40);
    }

    #[tokio::test]
    async fn sandboxed_chatgpt_provider_completes_through_the_broker() {
        use oi_kit_providers::{
            base::Provider as _, conversation::message::Message, model::ModelConfig,
        };

        let dir = tempfile::tempdir().unwrap();
        let (upstream, mock) = mock_upstream(|_| {
            sse_response(&[
                serde_json::json!({
                    "type": "response.output_text.delta",
                    "sequence_number": 1,
                    "item_id": "msg-1",
                    "output_index": 0,
                    "content_index": 0,
                    "delta": "OK",
                }),
                serde_json::json!({
                    "type": "response.completed",
                    "sequence_number": 2,
                    "response": {
                        "id": "resp-1",
                        "object": "response",
                        "created_at": 0,
                        "status": "completed",
                        "model": "gpt-5.5",
                        "output": [],
                        "usage": { "input_tokens": 300, "output_tokens": 40, "total_tokens": 340 },
                    },
                }),
            ])
        })
        .await;
        let tokens = chatgpt_codex::testing::store(
            dir.path(),
            "http://127.0.0.1:1",
            "host-access-token",
            time::Duration::hours(1),
        );
        let broker = start(vec![codex_route(&upstream, tokens)], None).await;
        // The sandbox sees exactly these two variables.
        let env: BTreeMap<_, _> = broker.sandbox_env().into_iter().collect();
        assert_eq!(env.len(), 2);
        let provider = chatgpt_codex::testing::brokered(
            &env[chatgpt_codex::HOST_ENV],
            &env[chatgpt_codex::KEY_ENV],
        );

        let (message, _) = provider
            .complete(
                &ModelConfig::new("gpt-5.5"),
                "Reply OK",
                &[Message::user().with_text("ping")],
                &[],
            )
            .await
            .unwrap();

        assert_eq!(message.as_concat_text(), "OK");
        let seen = mock.seen.lock().unwrap()[0].clone();
        assert_eq!(seen.headers["authorization"], "Bearer host-access-token");
        assert!(!String::from_utf8_lossy(&seen.body).contains(&env[chatgpt_codex::KEY_ENV]));
        assert_eq!(broker.shutdown().await.usage.input_tokens, 300);
    }

    #[tokio::test]
    async fn chatgpt_tokens_in_a_request_quarantine_the_job() {
        for (leak, label) in [
            ("host-access-token", "chatgpt_codex access token"),
            ("refresh-token-1", "chatgpt_codex refresh token"),
            ("account-1234", "chatgpt_codex account id"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (upstream, mock) = mock_upstream(codex_usage_response).await;
            let tokens = chatgpt_codex::testing::store(
                dir.path(),
                "http://127.0.0.1:1",
                "host-access-token",
                time::Duration::hours(1),
            );
            let broker = start(vec![codex_route(&upstream, tokens)], None).await;

            let response = reqwest::Client::new()
                .post(format!(
                    "{}{}",
                    base(&broker),
                    chatgpt_codex::RESPONSES_PATH
                ))
                .bearer_auth(key(&broker))
                .json(&serde_json::json!({ "model": "gpt-5.5", "input": leak }))
                .send()
                .await
                .unwrap();

            assert_eq!(response.status(), 403, "{label}");
            assert_eq!(mock.hits.load(Ordering::SeqCst), 0);
            assert_eq!(broker.shutdown().await.quarantine.unwrap().canary, label);
        }
    }

    #[tokio::test]
    async fn chatgpt_plan_limits_and_unusable_tokens_feed_the_circuit() {
        let breaker = || CircuitBreaker::new([Provider::ChatGptCodex], 1, Duration::from_secs(60));
        let start = |upstream: String, tokens, breaker| async move {
            Broker::start(BrokerConfig {
                routes: vec![codex_route(&upstream, tokens)],
                listen: Listen::Tcp("127.0.0.1:0".parse().unwrap()),
                max_request_bytes: 64 * 1024,
                max_cost_usd: None,
                log_path: None,
                canaries: Vec::new(),
                breaker: Some(breaker),
            })
            .await
            .unwrap()
        };
        let path = chatgpt_codex::RESPONSES_PATH;

        let dir = tempfile::tempdir().unwrap();
        let (upstream, _mock) = mock_upstream(|_| {
            (
                StatusCode::TOO_MANY_REQUESTS,
                axum::Json(serde_json::json!({ "error": { "type": "usage_limit_reached" } })),
            )
                .into_response()
        })
        .await;
        let tokens = chatgpt_codex::testing::store(
            dir.path(),
            "http://127.0.0.1:1",
            "host-access-token",
            time::Duration::hours(1),
        );
        let limited = breaker();
        let broker = start(upstream, tokens, limited.clone()).await;
        assert_eq!(
            post_model(&broker, Provider::ChatGptCodex, path, "gpt-5.5").await,
            429
        );
        assert!(limited.is_open());
        assert_eq!(
            limited.snapshot().last_failure_reason,
            Some("subscription_limit")
        );

        // An expired token whose refresh cannot succeed never goes upstream.
        let dir = tempfile::tempdir().unwrap();
        let (upstream, mock) = mock_upstream(codex_usage_response).await;
        let tokens = chatgpt_codex::testing::store(
            dir.path(),
            "http://127.0.0.1:1",
            "host-access-token",
            time::Duration::ZERO,
        );
        let unusable = breaker();
        let broker = start(upstream, tokens, unusable.clone()).await;
        assert_eq!(
            post_model(&broker, Provider::ChatGptCodex, path, "gpt-5.5").await,
            502
        );
        assert_eq!(mock.hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            unusable.snapshot().last_failure_reason,
            Some("credentials_unavailable")
        );
    }

    #[tokio::test]
    async fn chatgpt_route_needs_installed_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = chatgpt_codex::testing::store(
            dir.path(),
            "http://127.0.0.1:1",
            "host-access-token",
            time::Duration::hours(1),
        );
        std::fs::remove_file(tokens.path()).unwrap();

        let result = Broker::start(BrokerConfig {
            routes: vec![codex_route("https://chatgpt.com", tokens)],
            listen: Listen::Tcp("127.0.0.1:0".parse().unwrap()),
            max_request_bytes: 64 * 1024,
            max_cost_usd: None,
            log_path: None,
            canaries: Vec::new(),
            breaker: None,
        })
        .await;

        assert!(result.is_err());
    }

    #[test]
    fn credential_debug_is_redacted() {
        let route = route(Provider::OpenAi, "https://api.openai.com", "gpt-5");
        let debug = format!("{route:?}");
        assert!(!debug.contains("real-openai-key"));
        assert!(!debug.contains(route.sandbox_key.expose()));
    }
}
