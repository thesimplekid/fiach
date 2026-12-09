//! ChatGPT subscription access through the `chatgpt_codex` provider.
//!
//! Goose's own `chatgpt_codex` provider reads the OAuth token file itself and
//! always calls `chatgpt.com`, so it cannot run in a sandbox without the
//! tokens. Fiach therefore splits it in two:
//!
//! - [`TokenStore`] owns the token file on the host. It is the only place
//!   that refreshes, one refresh at a time, and it writes rotated tokens back
//!   before anyone uses them. It never starts an interactive login.
//! - [`CodexProvider`] builds the same requests as Goose and sends them
//!   either to the job's model broker (inside a sandbox, with the per-job
//!   key) or straight to ChatGPT with tokens from the store (on the host).
use std::{
    collections::BTreeMap,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use futures::{Stream, StreamExt};
use goose::providers::chatgpt_codex::reasoning_levels_for_model;
use oi_kit_providers::{
    base::{MessageStream, Provider},
    conversation::message::{Message, MessageContent},
    errors::ProviderError,
    formats::openai_responses::{
        is_encrypted_reasoning_error, reasoning_input_item, responses_api_to_streaming_message,
        strip_reasoning_items,
    },
    http_status::handle_status,
    model::ModelConfig,
    thinking::ThinkingEffort,
};
use rmcp::model::{ContentBlock, Role, Tool};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// The Goose provider name.
pub const PROVIDER_NAME: &str = "chatgpt_codex";
/// Host-only path of the OAuth token file. Defaults to Goose's own cache.
pub const TOKEN_FILE_ENV: &str = "FIACH_CHATGPT_CODEX_TOKEN_FILE";
/// Base URL override; inside a sandbox it points at the model broker.
pub const HOST_ENV: &str = "CHATGPT_CODEX_HOST";
/// The per-job broker key. Only ever set inside a sandbox.
pub const KEY_ENV: &str = "CHATGPT_CODEX_API_KEY";
pub const DEFAULT_UPSTREAM: &str = "https://chatgpt.com";
pub const RESPONSES_PATH: &str = "/backend-api/codex/responses";
pub const ACCOUNT_HEADER: &str = "chatgpt-account-id";

const REASONING_EFFORT_ENV: &str = "CHATGPT_CODEX_REASONING_EFFORT";
/// Goose's OAuth client, so tokens from `goose configure` can be refreshed.
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const ISSUER: &str = "https://auth.openai.com";
/// A token this close to expiry is refreshed before use, so a request that
/// starts now is not rejected midway through a long job.
const REFRESH_MARGIN: time::Duration = time::Duration::minutes(5);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(600);

/// The token file, in the format Goose writes.
#[derive(Clone, Serialize, Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: String,
    #[serde(default)]
    id_token: Option<String>,
    /// RFC 3339.
    expires_at: String,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(flatten)]
    other: BTreeMap<String, Value>,
}

impl Tokens {
    fn needs_refresh(&self) -> bool {
        OffsetDateTime::parse(&self.expires_at, &Rfc3339).map_or(true, |expires| {
            expires <= OffsetDateTime::now_utc() + REFRESH_MARGIN
        })
    }
}

#[derive(Deserialize)]
struct RefreshResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

/// What one upstream request needs. Kept out of `Debug` output.
#[derive(Clone)]
pub struct Access {
    pub access_token: String,
    pub account_id: Option<String>,
}

/// The host's ChatGPT OAuth tokens.
pub struct TokenStore {
    path: PathBuf,
    issuer: String,
    /// Serializes load-refresh-save, so concurrent jobs never spend the same
    /// refresh token twice.
    refresh: tokio::sync::Mutex<()>,
    /// The tokens last read, for recognizing them in sandbox requests.
    seen: Mutex<Option<Tokens>>,
}

impl std::fmt::Debug for TokenStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

static STORES: LazyLock<Mutex<BTreeMap<PathBuf, Arc<TokenStore>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

impl TokenStore {
    /// The store for the configured token file. Every caller in this process
    /// gets the same store for the same file.
    pub fn from_env() -> Arc<Self> {
        let path = std::env::var_os(TOKEN_FILE_ENV)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                goose::config::paths::Paths::in_config_dir("chatgpt_codex/tokens.json")
            });
        Self::shared(path, ISSUER)
    }

    fn shared(path: PathBuf, issuer: &str) -> Arc<Self> {
        STORES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(path.clone())
            .or_insert_with(|| {
                Arc::new(Self {
                    path,
                    issuer: issuer.trim_end_matches('/').to_owned(),
                    refresh: tokio::sync::Mutex::new(()),
                    seen: Mutex::new(None),
                })
            })
            .clone()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Checks that the token file is present and well formed.
    pub fn check(&self) -> Result<()> {
        self.load().map(|_| ())
    }

    fn load(&self) -> Result<Tokens> {
        let contents = std::fs::read(&self.path).with_context(|| {
            format!(
                "Reading ChatGPT tokens from {}; log in with `goose configure` and install the token file, or set {TOKEN_FILE_ENV}",
                self.path.display()
            )
        })?;
        let tokens: Tokens = serde_json::from_slice(&contents)
            .with_context(|| format!("Parsing ChatGPT tokens in {}", self.path.display()))?;
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(tokens.clone());
        Ok(tokens)
    }

    /// Replaces the token file atomically, readable by its owner only.
    fn save(&self, tokens: &Tokens) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt as _;

        let mut temp = self.path.clone().into_os_string();
        temp.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
        let temp = PathBuf::from(temp);
        let written = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(&serde_json::to_vec(tokens)?)?;
            file.sync_all()?;
            std::fs::rename(&temp, &self.path)?;
            Ok::<_, anyhow::Error>(())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        written.with_context(|| format!("Writing ChatGPT tokens to {}", self.path.display()))?;
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(tokens.clone());
        Ok(())
    }

    /// A usable access token, refreshed first when it is about to expire.
    /// The file is read every time, so tokens installed or refreshed by
    /// another process are picked up.
    pub async fn access(&self) -> Result<Access> {
        let _guard = self.refresh.lock().await;
        let mut tokens = self.load()?;
        if tokens.needs_refresh() {
            tokens = self.refreshed(tokens).await?;
        }
        Ok(Access {
            access_token: tokens.access_token,
            account_id: tokens.account_id,
        })
    }

    async fn refreshed(&self, mut tokens: Tokens) -> Result<Tokens> {
        let mut form = reqwest::Url::parse("http://form/").context("Building refresh request")?;
        form.query_pairs_mut()
            .append_pair("grant_type", "refresh_token")
            .append_pair("refresh_token", &tokens.refresh_token)
            .append_pair("client_id", CLIENT_ID);
        let response = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REFRESH_TIMEOUT)
            .build()
            .context("Building ChatGPT token refresh client")?
            .post(format!("{}/oauth/token", self.issuer))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form.query().unwrap_or_default().to_owned())
            .send()
            .await
            .context("ChatGPT token refresh request failed")?;
        let status = response.status();
        if !status.is_success() {
            // The body can describe the rejected token; keep only its code.
            let code = response
                .json::<Value>()
                .await
                .ok()
                .and_then(|body| {
                    let error = body.get("error")?;
                    error
                        .as_str()
                        .or_else(|| error.get("code")?.as_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "unknown".to_owned());
            bail!(
                "ChatGPT token refresh was rejected ({status}, {code}); log in again with `goose configure` and reinstall {}",
                self.path.display()
            );
        }
        let refreshed: RefreshResponse = response
            .json()
            .await
            .context("Parsing ChatGPT token refresh response")?;
        tokens.access_token = refreshed.access_token;
        if let Some(refresh_token) = refreshed.refresh_token {
            tokens.refresh_token = refresh_token;
        }
        if refreshed.id_token.is_some() {
            tokens.id_token = refreshed.id_token;
        }
        let expires = OffsetDateTime::now_utc()
            + time::Duration::seconds(refreshed.expires_in.unwrap_or(3600));
        tokens.expires_at = expires
            .format(&Rfc3339)
            .context("Formatting ChatGPT token expiry")?;
        // The old refresh token is spent now, so the new one must reach disk.
        self.save(&tokens)?;
        tracing::info!(path = %self.path.display(), "Refreshed ChatGPT tokens");
        Ok(tokens)
    }

    /// The secrets last read from the token file, with labels for reports.
    pub fn secrets(&self) -> Vec<(&'static str, String)> {
        let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tokens) = seen.as_ref() else {
            return Vec::new();
        };
        [
            ("chatgpt_codex access token", Some(&tokens.access_token)),
            ("chatgpt_codex refresh token", Some(&tokens.refresh_token)),
            ("chatgpt_codex id token", tokens.id_token.as_ref()),
            ("chatgpt_codex account id", tokens.account_id.as_ref()),
        ]
        .into_iter()
        .filter_map(|(label, value)| Some((label, value?.clone())))
        .filter(|(_, value)| !value.is_empty())
        .collect()
    }
}

/// Creates a provider by Goose name. `chatgpt_codex` gets fiach's own client,
/// so the token file has a single owner; everything else is Goose's.
pub async fn create_provider(name: &str) -> Result<Arc<dyn Provider>> {
    if name == PROVIDER_NAME {
        return Ok(Arc::new(CodexProvider::from_env()?));
    }
    goose::providers::create(name, Vec::new()).await
}

enum Auth {
    /// Inside a sandbox: the broker swaps this key for the real token.
    Broker(String),
    Host(Arc<TokenStore>),
}

pub struct CodexProvider {
    base: String,
    auth: Auth,
    client: reqwest::Client,
}

impl CodexProvider {
    pub fn from_env() -> Result<Self> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let base = var(HOST_ENV).unwrap_or_else(|| DEFAULT_UPSTREAM.to_owned());
        let auth = match var(KEY_ENV) {
            Some(key) => Auth::Broker(key),
            None => {
                let store = TokenStore::from_env();
                store.check()?;
                Auth::Host(store)
            }
        };
        Self::new(base, auth)
    }

    fn new(base: String, auth: Auth) -> Result<Self> {
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            auth,
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT)
                .build()
                .context("Building ChatGPT Codex HTTP client")?,
        })
    }

    async fn post(&self, payload: &Value) -> Result<reqwest::Response, ProviderError> {
        let mut request = self
            .client
            .post(format!("{}{RESPONSES_PATH}", self.base))
            .header(reqwest::header::ACCEPT, "text/event-stream");
        request = match &self.auth {
            Auth::Broker(key) => request.bearer_auth(key),
            Auth::Host(store) => {
                let access = store
                    .access()
                    .await
                    .map_err(|error| ProviderError::Authentication(format!("{error:#}")))?;
                let request = request.bearer_auth(access.access_token);
                match access.account_id {
                    Some(account_id) => request.header(ACCOUNT_HEADER, account_id),
                    None => request,
                }
            }
        };
        let response = request
            .json(payload)
            .send()
            .await
            .map_err(|error| ProviderError::RequestFailed(error.to_string()))?;
        handle_status(response).await
    }
}

#[async_trait::async_trait]
impl Provider for CodexProvider {
    fn get_name(&self) -> &str {
        PROVIDER_NAME
    }

    async fn stream(
        &self,
        model_config: &ModelConfig,
        system: &str,
        messages: &[Message],
        tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let mut payload = codex_request(model_config, system, messages, tools)
            .map_err(|error| ProviderError::ExecutionError(error.to_string()))?;
        let response = match self.post(&payload).await {
            Err(ProviderError::RequestFailed(message))
                if is_encrypted_reasoning_error(&message) =>
            {
                tracing::warn!("ChatGPT rejected replayed reasoning; retrying once without it");
                strip_reasoning_items(&mut payload);
                self.post(&payload).await
            }
            other => other,
        }?;
        let messages = responses_api_to_streaming_message(sse_lines(response)).map(|item| {
            item.map_err(|error| {
                error
                    .downcast::<ProviderError>()
                    .unwrap_or_else(ProviderError::stream_decode_error)
            })
        });
        Ok(Box::pin(messages))
    }
}

/// Splits a streaming response into lines, as the Responses parser expects.
fn sse_lines(
    response: reqwest::Response,
) -> impl Stream<Item = Result<String>> + Unpin + Send + 'static {
    let state = (response, Vec::<u8>::new(), false);
    Box::pin(futures::stream::unfold(
        state,
        |(mut response, mut buffer, mut ended)| async move {
            loop {
                if let Some(end) = buffer.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = buffer.drain(..=end).collect();
                    let line = String::from_utf8_lossy(&line[..end])
                        .trim_end_matches('\r')
                        .to_owned();
                    return Some((Ok(line), (response, buffer, ended)));
                }
                if ended {
                    if buffer.is_empty() {
                        return None;
                    }
                    let line = String::from_utf8_lossy(&std::mem::take(&mut buffer)).into_owned();
                    return Some((Ok(line), (response, buffer, ended)));
                }
                match response.chunk().await {
                    Ok(Some(chunk)) => buffer.extend_from_slice(&chunk),
                    Ok(None) => ended = true,
                    Err(error) => {
                        buffer.clear();
                        return Some((Err(error.into()), (response, buffer, true)));
                    }
                }
            }
        },
    ))
}

/// From `gpt-6.2` on, the system prompt travels as a developer message.
fn uses_developer_prompt(model: &str) -> bool {
    let Some(version) = model.strip_prefix("gpt-") else {
        return false;
    };
    let version = version.split('-').next().unwrap_or_default();
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    matches!(
        (major.parse::<u32>(), minor.parse::<u32>()),
        (Ok(major), Ok(minor)) if (major, minor) >= (6, 2)
    )
}

fn reasoning_effort(model_config: &ModelConfig) -> String {
    let levels = reasoning_levels_for_model(&model_config.model_name);
    let pick = |preferred: &[&str]| {
        preferred
            .iter()
            .find(|level| levels.contains(level))
            .map(|level| (*level).to_owned())
    };
    let chosen = match model_config.thinking_effort() {
        Some(ThinkingEffort::Off) => pick(&["none", "low"]),
        Some(ThinkingEffort::Low) => pick(&["low", "medium", "high", "xhigh"]),
        Some(ThinkingEffort::Medium) => pick(&["medium", "high", "low", "xhigh"]),
        Some(ThinkingEffort::High) => pick(&["high", "medium", "xhigh", "low"]),
        Some(ThinkingEffort::Max) => pick(&["xhigh", "high", "medium", "low"]),
        None => std::env::var(REASONING_EFFORT_ENV)
            .ok()
            .filter(|effort| levels.contains(&effort.as_str())),
    };
    chosen.unwrap_or_else(|| "medium".to_owned())
}

/// Builds the request Goose's `chatgpt_codex` provider sends. Images in tool
/// results are left out; reviews do not produce any.
fn codex_request(
    model_config: &ModelConfig,
    system: &str,
    messages: &[Message],
    tools: &[Tool],
) -> Result<Value> {
    let model = &model_config.model_name;
    let mut input = Vec::new();
    let developer_prompt = uses_developer_prompt(model);
    if developer_prompt && !system.is_empty() {
        input.push(json!({
            "role": "developer",
            "content": [{ "type": "input_text", "text": system }],
        }));
    }
    for message in messages {
        let (role, text_type) = match message.role {
            Role::User => ("user", "input_text"),
            Role::Assistant => ("assistant", "output_text"),
        };
        let mut content: Vec<Value> = Vec::new();
        let flush = |input: &mut Vec<Value>, content: &mut Vec<Value>| {
            if !content.is_empty() {
                input.push(json!({ "role": role, "content": std::mem::take(content) }));
            }
        };
        for part in &message.content {
            match part {
                MessageContent::Text(text) if !text.text.is_empty() => {
                    content.push(json!({ "type": text_type, "text": text.text }));
                }
                MessageContent::Image(image) => content.push(json!({
                    "type": "input_image",
                    "image_url": format!("data:{};base64,{}", image.mime_type, image.data),
                })),
                MessageContent::Thinking(thinking) if message.role == Role::Assistant => {
                    input.extend(reasoning_input_item(message, thinking, model));
                }
                MessageContent::ToolRequest(request) => {
                    flush(&mut input, &mut content);
                    if let Ok(call) = &request.tool_call {
                        let arguments = match call.arguments.as_ref() {
                            Some(arguments) => serde_json::to_string(arguments)?,
                            None => "{}".to_owned(),
                        };
                        input.push(json!({
                            "type": "function_call",
                            "call_id": request.id,
                            "name": call.name,
                            "arguments": arguments,
                        }));
                    }
                }
                MessageContent::ToolResponse(response) => {
                    flush(&mut input, &mut content);
                    match &response.tool_result {
                        Ok(result) => {
                            let output: Vec<Value> = result
                                .content
                                .iter()
                                .filter_map(|block| match block {
                                    ContentBlock::Text(text) => {
                                        Some(json!({ "type": "input_text", "text": text.text }))
                                    }
                                    _ => None,
                                })
                                .collect();
                            if !output.is_empty() {
                                input.push(json!({
                                    "type": "function_call_output",
                                    "call_id": response.id,
                                    "output": output,
                                }));
                            }
                        }
                        Err(error) => input.push(json!({
                            "type": "function_call_output",
                            "call_id": response.id,
                            "output": format!("Error: {}", error.message),
                        })),
                    }
                }
                _ => {}
            }
        }
        flush(&mut input, &mut content);
    }

    let mut payload = json!({
        "model": model,
        "input": input,
        "store": false,
        "stream": true,
        "include": ["reasoning.encrypted_content"],
        "reasoning": { "effort": reasoning_effort(model_config) },
    });
    if !developer_prompt {
        payload["instructions"] = json!(system);
    }
    if !tools.is_empty() {
        let tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                })
            })
            .collect();
        payload["tools"] = json!(tools);
        payload["tool_choice"] = json!("auto");
        payload["parallel_tool_calls"] = json!(true);
    }
    Ok(payload)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// Writes a token file and returns its store, refreshing against `issuer`.
    pub(crate) fn store(
        dir: &Path,
        issuer: &str,
        access_token: &str,
        expires_in: time::Duration,
    ) -> Arc<TokenStore> {
        let path = dir.join("tokens.json");
        let expires_at = (OffsetDateTime::now_utc() + expires_in)
            .format(&Rfc3339)
            .unwrap();
        std::fs::write(
            &path,
            json!({
                "access_token": access_token,
                "refresh_token": "refresh-token-1",
                "id_token": null,
                "expires_at": expires_at,
                "account_id": "account-1234",
            })
            .to_string(),
        )
        .unwrap();
        TokenStore::shared(path, issuer)
    }

    /// The provider as it runs inside a sandbox, holding only the job key.
    pub(crate) fn brokered(base: &str, key: &str) -> CodexProvider {
        CodexProvider::new(base.to_owned(), Auth::Broker(key.to_owned())).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::{Router, extract::State, routing::post};

    use super::*;

    /// A token endpoint that rotates the refresh token on every use and
    /// rejects one that was already spent.
    async fn issuer() -> (String, Arc<AtomicUsize>) {
        let refreshes = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/oauth/token",
                post(
                    |State(refreshes): State<Arc<AtomicUsize>>, body: String| async move {
                        let used = refreshes.load(Ordering::SeqCst);
                        let expected = format!("refresh_token=refresh-token-{}", used + 1);
                        if !body.contains(&expected)
                            || !body.contains("grant_type=refresh_token")
                            || !body.contains(&format!("client_id={CLIENT_ID}"))
                        {
                            return (
                                axum::http::StatusCode::BAD_REQUEST,
                                axum::Json(json!({ "error": { "code": "refresh_token_reused" } })),
                            );
                        }
                        let now = refreshes.fetch_add(1, Ordering::SeqCst) + 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({
                                "access_token": format!("access-token-{}", now + 1),
                                "refresh_token": format!("refresh-token-{}", now + 1),
                                "expires_in": 3600,
                            })),
                        )
                    },
                ),
            )
            .with_state(refreshes.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), refreshes)
    }

    #[tokio::test]
    async fn a_fresh_token_is_used_without_refreshing() {
        let dir = tempfile::tempdir().unwrap();
        let (issuer, refreshes) = issuer().await;
        let store = testing::store(
            dir.path(),
            &issuer,
            "access-token-1",
            time::Duration::hours(1),
        );

        let access = store.access().await.unwrap();

        assert_eq!(access.access_token, "access-token-1");
        assert_eq!(access.account_id.as_deref(), Some("account-1234"));
        assert_eq!(refreshes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn concurrent_callers_refresh_once_and_the_rotation_is_persisted() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let (issuer, refreshes) = issuer().await;
        let store = testing::store(dir.path(), &issuer, "access-token-1", time::Duration::ZERO);

        let results =
            futures::future::join_all((0..8).map(|_| async { store.access().await })).await;

        for access in results {
            assert_eq!(access.unwrap().access_token, "access-token-2");
        }
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        let saved: Value = serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap();
        assert_eq!(saved["refresh_token"], "refresh-token-2");
        assert_eq!(saved["account_id"], "account-1234");
        let mode = std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // A restarted daemon reads the rotated tokens from disk.
        STORES.lock().unwrap().remove(store.path());
        let restarted = TokenStore::shared(store.path().to_owned(), &issuer);
        assert_eq!(
            restarted.access().await.unwrap().access_token,
            "access-token-2"
        );
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_rejected_refresh_keeps_the_token_file_and_asks_for_a_login() {
        let dir = tempfile::tempdir().unwrap();
        let (issuer, _) = issuer().await;
        let store = testing::store(dir.path(), &issuer, "access-token-1", time::Duration::ZERO);
        let mut tokens = store.load().unwrap();
        tokens.refresh_token = "spent".to_owned();
        store.save(&tokens).unwrap();

        let error = format!("{:#}", store.access().await.err().unwrap());

        assert!(error.contains("refresh_token_reused"), "{error}");
        assert!(error.contains("goose configure"), "{error}");
        assert!(!error.contains("spent"), "{error}");
        assert_eq!(store.load().unwrap().access_token, "access-token-1");
    }

    #[test]
    fn a_missing_token_file_is_reported_with_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::shared(dir.path().join("tokens.json"), ISSUER);

        let error = format!("{:#}", store.check().unwrap_err());

        assert!(error.contains("tokens.json"), "{error}");
        assert!(store.secrets().is_empty());
    }

    #[test]
    fn requests_match_the_codex_backend_shape() {
        let call = rmcp::model::CallToolRequestParams::new("read_file")
            .with_arguments(rmcp::object!({ "path": "src/lib.rs" }));
        let messages = [
            Message::user().with_text("Review this"),
            Message::assistant()
                .with_text("Reading")
                .with_tool_request("call-1", Ok(call)),
            Message::user().with_tool_response(
                "call-1",
                Ok(rmcp::model::CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text("fn main() {}"),
                ])),
            ),
        ];
        let tool = Tool::new(
            "read_file",
            "Read a file",
            rmcp::object!({ "type": "object" }),
        );

        let payload = codex_request(
            &ModelConfig::new("gpt-5.5"),
            "Be strict",
            &messages,
            &[tool],
        )
        .unwrap();

        assert_eq!(payload["model"], "gpt-5.5");
        assert_eq!(payload["instructions"], "Be strict");
        assert_eq!(payload["store"], false);
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["reasoning"]["effort"], "medium");
        assert_eq!(payload["tools"][0]["name"], "read_file");
        let input = payload["input"].as_array().unwrap();
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["arguments"], r#"{"path":"src/lib.rs"}"#);
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["output"][0]["text"], "fn main() {}");
    }

    #[test]
    fn newer_models_take_the_system_prompt_as_a_developer_message() {
        let payload = codex_request(&ModelConfig::new("gpt-6.2"), "Be strict", &[], &[]).unwrap();

        assert!(payload.get("instructions").is_none());
        assert_eq!(payload["input"][0]["role"], "developer");
        assert!(payload.get("tools").is_none());
    }

    #[tokio::test]
    async fn a_brokered_provider_sends_only_the_job_key() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                RESPONSES_PATH,
                post(
                    |State(seen): State<Arc<Mutex<Vec<axum::http::HeaderMap>>>>,
                     headers: axum::http::HeaderMap| async move {
                        seen.lock().unwrap().push(headers);
                        let events = [
                            json!({
                                "type": "response.output_text.delta",
                                "sequence_number": 1,
                                "item_id": "msg-1",
                                "output_index": 0,
                                "content_index": 0,
                                "delta": "OK",
                            }),
                            json!({
                                "type": "response.completed",
                                "sequence_number": 2,
                                "response": {
                                    "id": "resp-1",
                                    "object": "response",
                                    "created_at": 0,
                                    "status": "completed",
                                    "model": "gpt-5.5",
                                    "output": [],
                                    "usage": {
                                        "input_tokens": 3,
                                        "output_tokens": 1,
                                        "total_tokens": 4,
                                    },
                                },
                            }),
                        ];
                        let body: String = events
                            .iter()
                            .map(|event| format!("data: {event}\n\n"))
                            .collect();
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            body,
                        )
                    },
                ),
            )
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let provider =
            CodexProvider::new(format!("http://{addr}"), Auth::Broker("job-key".into())).unwrap();

        let (message, usage) = provider
            .complete(
                &ModelConfig::new("gpt-5.5"),
                "Reply OK",
                &[Message::user().with_text("ping")],
                &[],
            )
            .await
            .unwrap();

        assert_eq!(message.as_concat_text(), "OK");
        assert_eq!(usage.usage.input_tokens, Some(3));
        let headers = seen.lock().unwrap().remove(0);
        assert_eq!(headers["authorization"], "Bearer job-key");
        assert!(headers.get(ACCOUNT_HEADER).is_none());
    }
}
