//! Fiach's agent loop, assembled from oi-kit operations.
//!
//! The host owns every tool: they run in this process, see host state directly,
//! and are never resolved from persisted extension configuration. The session
//! lives in memory for one phase; Fiach persists only its own artifacts.

use std::{
    collections::HashSet,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Result, bail};
use goose::{
    agents::{platform_extensions::PlatformExtension, tool_execution::ToolCallContext},
    model_config::model_config_from_user_config,
};
use oi_kit_agent::{
    empty_response::{EMPTY_RESPONSE_MESSAGE, EmptyResponseOperation},
    events::AgentEvent,
    final_output::{
        FINAL_OUTPUT_TOOL_NAME, FinalOutputOperation, FinalOutputSchemaSource, FinalOutputTool,
    },
    inference::{InferenceEffect, InferenceRunner},
    machine::{EffectHandler, MachineSession, SessionLoader, StateMachine, Step},
    operation::{
        ConversationEffect, Emitter, MachineEffect, Operation, OperationResult, applied,
        assistant_turn_count, last_effective_role, messages_since_kickoff, not_applicable, yielded,
    },
    tool::{ToolOperation, ToolProvider},
};
use oi_kit_providers::{
    base::Provider,
    conversation::{
        Conversation, EffectiveRole,
        message::{ErrorContent, Message, MessageContent, MessageErrorKind},
        token_usage::ProviderUsage,
    },
    model::ModelConfig,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, ErrorData, JsonObject, Tool,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{fatal_provider_error, is_fatal_error};

/// Tools served by the host process.
#[async_trait::async_trait]
pub(crate) trait HostTools: Send + Sync {
    fn tools(&self) -> Vec<Tool>;

    /// Guidance appended to the system prompt.
    fn instructions(&self) -> Option<String> {
        None
    }

    async fn call(
        &self,
        name: &str,
        arguments: Option<JsonObject>,
        cancel: CancellationToken,
    ) -> CallToolResult;
}

pub(crate) struct LoopConfig {
    pub provider: Arc<dyn Provider>,
    pub model_config: ModelConfig,
    pub system_prompt: String,
    pub tools: Vec<Arc<dyn HostTools>>,
    /// Model turns allowed per reply.
    pub max_turns: u32,
    /// JSON Schema for structured final output collected via oi-kit's
    /// `FinalOutputOperation`.
    pub final_output_schema: Option<serde_json::Value>,
}

/// Model settings for an agent session. `context_limit` is the context window
/// in tokens that compaction measures against; `None` leaves it to the
/// provider, which falls back to oi-kit's default for models it does not know.
pub(crate) fn session_model_config(
    provider: &str,
    model: &str,
    context_limit: Option<NonZeroUsize>,
) -> Result<ModelConfig> {
    Ok(model_config_from_user_config(provider, model)?
        .with_context_limit(context_limit.map(NonZeroUsize::get)))
}

/// Context window for a verifier session: its own setting, or the finder's
/// when the verifier runs the finder's model.
pub(crate) fn verifier_context_limit(
    verifier_limit: Option<NonZeroUsize>,
    verifier_model: Option<&str>,
    finder_limit: Option<NonZeroUsize>,
) -> Option<NonZeroUsize> {
    verifier_limit.or(if verifier_model.is_none() {
        finder_limit
    } else {
        None
    })
}

/// Provider usage, one entry per model call. Clones share the same log, so
/// several sessions can account into one budget.
#[derive(Clone, Default)]
pub(crate) struct UsageLog {
    calls: Arc<Mutex<Vec<ProviderUsage>>>,
    compactions: Arc<AtomicU64>,
}

impl UsageLog {
    pub fn snapshot(&self) -> Vec<ProviderUsage> {
        lock(&self.calls).clone()
    }

    /// Completed compactions across the sessions sharing this log.
    pub fn compactions(&self) -> u64 {
        self.compactions.load(Ordering::SeqCst)
    }

    fn push(&self, usage: ProviderUsage) {
        lock(&self.calls).push(usage);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ReplyEnd {
    /// The model ended its turn.
    Finished,
    /// The turn limit stopped the reply before another model call.
    TurnLimit,
    /// The provider failed; the error is the last message.
    ProviderError(ErrorContent),
}

/// One in-memory agent session.
pub(crate) struct AgentLoop {
    id: String,
    provider: Arc<dyn Provider>,
    model_config: ModelConfig,
    system_prompt: String,
    tools: Mutex<Vec<Arc<dyn HostTools>>>,
    max_turns: AtomicU32,
    final_output_schema: Mutex<Option<serde_json::Value>>,
    conversation: Mutex<Conversation>,
    usage: UsageLog,
    turn_limit_reached: Arc<AtomicBool>,
    /// Context size of the latest model call; drives proactive compaction.
    context_tokens: Arc<AtomicU64>,
}

impl AgentLoop {
    pub fn new(id: impl Into<String>, config: LoopConfig) -> Self {
        Self {
            id: id.into(),
            provider: config.provider,
            model_config: config.model_config,
            system_prompt: config.system_prompt,
            tools: Mutex::new(config.tools),
            max_turns: AtomicU32::new(config.max_turns),
            final_output_schema: Mutex::new(config.final_output_schema),
            conversation: Mutex::new(Conversation::empty()),
            usage: UsageLog::default(),
            turn_limit_reached: Arc::new(AtomicBool::new(false)),
            context_tokens: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Replaces the tools offered from the next reply on. Earlier tool calls and
    /// results stay in the conversation.
    pub fn set_tools(&self, tools: Vec<Arc<dyn HostTools>>) {
        *lock(&self.tools) = tools;
    }

    /// Replaces the structured final-output schema from the next reply on.
    pub fn set_final_output_schema(&self, schema: Option<serde_json::Value>) {
        *lock(&self.final_output_schema) = schema;
    }

    /// Lowers the per-reply turn budget; it is never raised.
    pub fn limit_turns(&self, limit: u32) {
        self.max_turns.fetch_min(limit, Ordering::SeqCst);
    }

    /// Records usage into a shared log instead of a private one.
    pub fn sharing_usage(mut self, usage: UsageLog) -> Self {
        self.usage = usage;
        self
    }

    /// Provider usage recorded so far, one entry per model call.
    pub fn usage(&self) -> Vec<ProviderUsage> {
        self.usage.snapshot()
    }

    /// Completed compactions recorded in this session's usage log.
    pub fn compactions(&self) -> u64 {
        self.usage.compactions()
    }

    /// Validated JSON string accepted by `FinalOutputOperation` in the latest
    /// turn, if any.
    pub fn final_output(&self) -> Option<String> {
        FinalOutputTool::latest_turn_output(&lock(&self.conversation))
    }

    /// Text of the assistant's final messages, after the last tool result or
    /// user message.
    pub fn final_text(&self) -> String {
        let conversation = lock(&self.conversation);
        let messages = conversation.messages();
        let start = messages
            .iter()
            .rposition(|message| message.role != rmcp::model::Role::Assistant)
            .map_or(0, |index| index + 1);
        messages[start..]
            .iter()
            .filter(|message| message.error_kind().is_none())
            .map(Message::as_concat_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Content-free counts describing how the session ended; safe to log.
    pub fn reply_shape(&self) -> ReplyShape {
        ReplyShape::of(lock(&self.conversation).messages())
    }

    /// The model's last reply rendered for an artifact, keeping at most the
    /// last `max_chars` characters. It is untrusted model output: write it to
    /// artifacts, never to logs.
    pub fn last_reply_transcript(&self, max_chars: usize) -> String {
        let conversation = lock(&self.conversation);
        let rendered = last_reply(conversation.messages())
            .iter()
            .flat_map(|message| message.content.iter())
            .map(render_content)
            .collect::<Vec<_>>()
            .join("\n");
        let total = rendered.chars().count();
        if total <= max_chars {
            return rendered;
        }
        let tail: String = rendered.chars().skip(total - max_chars).collect();
        format!("[truncated {} chars]\n{tail}", total - max_chars)
    }

    /// Sends `message` and runs the loop until the model ends its turn, the turn
    /// limit is reached, the provider fails, or `cancel` fires. `on_message`
    /// sees each message as it is produced.
    pub async fn reply(
        &self,
        message: Message,
        cancel: &CancellationToken,
        mut on_message: impl FnMut(&Message),
    ) -> Result<ReplyEnd> {
        self.drop_trailing_error();
        self.turn_limit_reached.store(false, Ordering::SeqCst);
        on_message(&message);
        lock(&self.conversation).push(message.with_generated_id_if_missing());

        let host_tools = lock(&self.tools).clone();
        let final_output_schema = lock(&self.final_output_schema).clone();
        let tools = host_tools.iter().fold(ToolOperation::new(), |op, tools| {
            op.with_provider(Arc::new(HostToolProvider(tools.clone())))
        });
        let mut known: HashSet<String> = host_tools
            .iter()
            .flat_map(|tools| tools.tools())
            .map(|tool| tool.name.to_string())
            .collect();
        if final_output_schema.is_some() {
            known.insert(FINAL_OUTPUT_TOOL_NAME.to_owned());
        }
        let mut steps: Vec<Step<'_, LoopSession, LoopEffect>> = vec![
            Step::Operation(Arc::new(SystemPrompt(self.system_prompt(&host_tools)))),
            Step::Operation(Arc::new(tools)),
            Step::Operation(Arc::new(UnknownTools(known))),
            Step::Operation(Arc::new(EmptyResponseOperation)),
            Step::Operation(Arc::new(EmptyResponse)),
        ];
        if let Some(schema) = final_output_schema {
            steps.push(Step::Operation(Arc::new(FinalOutputOperation::new(
                Arc::new(StaticFinalOutputSchema(schema)),
                true,
            ))));
        }
        steps.extend([
            Step::Operation(Arc::new(TurnLimit {
                max_turns: self.max_turns.load(Ordering::SeqCst),
                reached: self.turn_limit_reached.clone(),
            })) as Step<'_, LoopSession, LoopEffect>,
            Step::Operation(Arc::new(Compaction {
                provider: self.provider.clone(),
                model_config: self.model_config.clone(),
                context_tokens: self.context_tokens.clone(),
                reactive_attempted: AtomicBool::new(false),
            })),
            Step::Inference(Arc::new(InferenceRunner::new(
                self.provider.clone(),
                self.model_config.clone(),
            ))),
        ]);
        let machine = StateMachine::new(steps, cancel.clone());

        // Deliver events while the machine runs, not only once it finishes.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let result = {
            let emit = Emitter::new(tx, cancel.clone());
            let run = machine.run(self, &self.id, &emit);
            tokio::pin!(run);
            loop {
                tokio::select! {
                    result = &mut run => break result,
                    Some(event) = rx.recv() => {
                        if let AgentEvent::Message(message) = event {
                            on_message(&message);
                        }
                    }
                }
            }
        };
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::Message(message) = event {
                on_message(&message);
            }
        }
        result?;

        let mut conversation = lock(&self.conversation);
        // oi-kit recovery emits a fallback after exhausting empty-response retries.
        // Treat that fallback as a transient failure, not a result.
        if conversation.last().is_some_and(is_empty_response_marker) {
            conversation.pop();
            return Ok(ReplyEnd::ProviderError(ErrorContent {
                kind: MessageErrorKind::Other,
                message: "The model returned an empty response".into(),
            }));
        }
        if let Some(error) = conversation
            .last()
            .and_then(|message| message.content.iter().find_map(MessageContent::as_error))
        {
            return Ok(ReplyEnd::ProviderError(error.clone()));
        }
        Ok(if self.turn_limit_reached.load(Ordering::SeqCst) {
            ReplyEnd::TurnLimit
        } else {
            ReplyEnd::Finished
        })
    }

    fn system_prompt(&self, tools: &[Arc<dyn HostTools>]) -> String {
        std::iter::once(self.system_prompt.clone())
            .chain(tools.iter().filter_map(|tools| tools.instructions()))
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// A failed model call ends the turn. Remove it so a retry continues from
    /// the last good message.
    fn drop_trailing_error(&self) {
        let mut conversation = lock(&self.conversation);
        if conversation
            .last()
            .is_some_and(|message| message.error_kind().is_some())
        {
            conversation.pop();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Clone)]
pub(crate) struct LoopSession {
    id: String,
    conversation: Conversation,
}

impl MachineSession for LoopSession {
    fn id(&self) -> &str {
        &self.id
    }

    fn conversation(&self) -> Option<&Conversation> {
        Some(&self.conversation)
    }
}

pub(crate) enum LoopEffect {
    Conversation(ConversationEffect),
    Usage(ProviderUsage),
    /// Billable usage of a compaction call; it does not measure the context.
    CompactionUsage(ProviderUsage),
}

impl MachineEffect for LoopEffect {
    fn ensure_message_ids(&mut self) {
        if let LoopEffect::Conversation(effect) = self {
            effect.ensure_message_ids();
        }
    }
}

impl From<ConversationEffect> for LoopEffect {
    fn from(effect: ConversationEffect) -> Self {
        LoopEffect::Conversation(effect)
    }
}

impl From<Message> for LoopEffect {
    fn from(message: Message) -> Self {
        LoopEffect::Conversation(ConversationEffect::AppendMessage(message))
    }
}

impl InferenceEffect for LoopEffect {
    fn record_usage(usage: ProviderUsage) -> Self {
        LoopEffect::Usage(usage)
    }
}

#[async_trait::async_trait]
impl SessionLoader<LoopSession> for AgentLoop {
    async fn load(&self, session_id: &str) -> Result<LoopSession> {
        if session_id != self.id {
            bail!("Unknown agent session {session_id}");
        }
        Ok(LoopSession {
            id: self.id.clone(),
            conversation: lock(&self.conversation).clone(),
        })
    }
}

#[async_trait::async_trait]
impl EffectHandler<LoopSession, LoopEffect> for AgentLoop {
    async fn apply_effects(
        &self,
        _session: &LoopSession,
        effects: &mut [LoopEffect],
        _emit: &Emitter,
    ) -> Result<()> {
        for effect in effects.iter_mut() {
            match effect {
                LoopEffect::Usage(usage) => {
                    let tokens = nonnegative(usage.usage.input_tokens)
                        + nonnegative(usage.usage.output_tokens);
                    self.context_tokens.store(tokens, Ordering::SeqCst);
                    self.usage.push(usage.clone());
                }
                LoopEffect::CompactionUsage(usage) => {
                    self.context_tokens.store(0, Ordering::SeqCst);
                    self.usage.compactions.fetch_add(1, Ordering::SeqCst);
                    self.usage.push(usage.clone());
                }
                LoopEffect::Conversation(ConversationEffect::AppendMessage(message)) => {
                    lock(&self.conversation).push(message.clone());
                }
                LoopEffect::Conversation(ConversationEffect::ReplaceConversation(conversation)) => {
                    *lock(&self.conversation) = conversation.clone()
                }
                LoopEffect::Conversation(ConversationEffect::SetMessageVisibility {
                    message_id,
                    user_visible,
                    agent_visible,
                }) => {
                    let mut conversation = lock(&self.conversation);
                    if let Some(message) = conversation
                        .messages_mut()
                        .iter_mut()
                        .find(|message| message.id.as_deref() == Some(message_id.as_str()))
                    {
                        message.metadata.user_visible = *user_visible;
                        message.metadata.agent_visible = *agent_visible;
                    }
                }
                LoopEffect::Conversation(ConversationEffect::SetMessageOperationNote {
                    message_id,
                    operation,
                    key,
                    value,
                }) => {
                    let mut conversation = lock(&self.conversation);
                    if let Some(message) = conversation
                        .messages_mut()
                        .iter_mut()
                        .find(|message| message.id.as_deref() == Some(message_id.as_str()))
                    {
                        message
                            .metadata
                            .set_operation_note(operation, key, value.clone());
                    }
                }
                // Only tool approval patches request metadata, and Fiach
                // approves every host tool.
                LoopEffect::Conversation(ConversationEffect::PatchToolRequestMeta { .. }) => {
                    bail!("Unsupported tool request metadata patch")
                }
            }
        }
        Ok(())
    }
}

struct HostToolProvider(Arc<dyn HostTools>);

#[async_trait::async_trait]
impl ToolProvider<LoopSession> for HostToolProvider {
    async fn tools(&self, _session: &LoopSession) -> Result<Vec<Tool>> {
        Ok(self.0.tools())
    }

    async fn call(
        &self,
        _session: &LoopSession,
        _request_id: &str,
        call: CallToolRequestParams,
        emit: &Emitter,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .0
            .call(&call.name, call.arguments, emit.cancel_token().clone())
            .await)
    }
}

struct SystemPrompt(String);

#[async_trait::async_trait]
impl Operation<LoopSession, LoopEffect> for SystemPrompt {
    fn name(&self) -> &'static str {
        "system_prompt"
    }

    async fn prompt_parts(
        &self,
        _session: &LoopSession,
        _conversation: &Conversation,
    ) -> Result<Vec<(String, String)>> {
        Ok(vec![("fiach".into(), self.0.clone())])
    }
}

/// Answers calls to tools no host service provides, so the model can correct
/// itself instead of the turn stalling on an unanswered request.
struct UnknownTools(HashSet<String>);

#[async_trait::async_trait]
impl Operation<LoopSession, LoopEffect> for UnknownTools {
    fn name(&self) -> &'static str {
        "unknown_tools"
    }

    async fn run(
        &self,
        _session: &LoopSession,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<LoopEffect>> {
        let turn = messages_since_kickoff(conversation)?;
        let answered: HashSet<&str> = turn
            .iter()
            .flat_map(Message::get_tool_response_ids)
            .collect();
        let mut response = Message::user();
        for request in turn
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(MessageContent::as_tool_request)
            .filter(|request| !answered.contains(request.id.as_str()))
        {
            let Ok(call) = &request.tool_call else {
                continue;
            };
            if self.0.contains(call.name.as_ref()) {
                continue;
            }
            response.add_tool_response_with_metadata(
                request.id.clone(),
                Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "Tool {} is not available",
                    call.name
                ))])),
                request.metadata.as_ref(),
            );
        }
        if response.get_tool_response_ids().is_empty() {
            return not_applicable();
        }
        applied([LoopEffect::from(emit.message(response))])
    }
}

struct StaticFinalOutputSchema(serde_json::Value);

impl FinalOutputSchemaSource<LoopSession> for StaticFinalOutputSchema {
    fn json_schema(&self, _session: &LoopSession) -> Option<serde_json::Value> {
        Some(self.0.clone())
    }
}

/// Serves an in-process Goose platform extension, such as the developer tools, as
/// host tools rooted in one working directory.
pub(crate) struct PlatformTools {
    client: Arc<dyn PlatformExtension>,
    tools: Vec<Tool>,
    instructions: Option<String>,
    session_id: String,
    working_dir: PathBuf,
}

impl PlatformTools {
    pub async fn new(
        client: Arc<dyn PlatformExtension>,
        session_id: &str,
        working_dir: PathBuf,
    ) -> Result<Self> {
        let tools = client
            .list_tools(session_id)
            .await
            .map_err(|error| anyhow::anyhow!("Listing tools failed: {error}"))?;
        Ok(Self {
            instructions: client.get_instructions(session_id, &working_dir).await,
            client,
            tools,
            session_id: session_id.to_owned(),
            working_dir,
        })
    }
}

#[async_trait::async_trait]
impl HostTools for PlatformTools {
    fn tools(&self) -> Vec<Tool> {
        self.tools.clone()
    }

    fn instructions(&self) -> Option<String> {
        self.instructions.clone()
    }

    async fn call(
        &self,
        name: &str,
        arguments: Option<JsonObject>,
        cancel: CancellationToken,
    ) -> CallToolResult {
        let context = ToolCallContext::new(
            self.session_id.clone(),
            Some(self.working_dir.clone()),
            None,
        );
        self.client
            .call_tool(&context, name, arguments, cancel)
            .await
            .unwrap_or_else(|error| {
                CallToolResult::error(vec![ContentBlock::text(format!("Tool failed: {error}"))])
            })
    }
}

/// How a session ended, as counts only, so it can be logged without exposing
/// model output or checkout content. It tells a model that answered with only
/// reasoning apart from one whose tool calls the provider could not parse.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReplyShape {
    /// Assistant messages in the session.
    pub assistant_messages: usize,
    /// Tool calls the model made in the session.
    pub tool_calls: usize,
    /// Tool calls the provider adapter could not parse.
    pub malformed_tool_calls: usize,
    /// Tool results that reported an error.
    pub tool_errors: usize,
    /// Content of the model's last reply (see [`last_reply`]).
    pub last_text_chars: usize,
    pub last_thinking_chars: usize,
    pub last_redacted_thinking: usize,
    pub last_tool_calls: usize,
    pub last_errors: usize,
}

impl ReplyShape {
    fn of(messages: &[Message]) -> Self {
        let mut shape = Self::default();
        for message in messages {
            if message.role == rmcp::model::Role::Assistant {
                shape.assistant_messages += 1;
            }
            for content in &message.content {
                match content {
                    MessageContent::ToolRequest(request) => {
                        shape.tool_calls += 1;
                        if request.tool_call.is_err() {
                            shape.malformed_tool_calls += 1;
                        }
                    }
                    MessageContent::ToolResponse(response) => {
                        let failed = response
                            .tool_result
                            .as_ref()
                            .map_or(true, |result| result.is_error == Some(true));
                        if failed {
                            shape.tool_errors += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        for content in last_reply(messages)
            .iter()
            .flat_map(|message| message.content.iter())
        {
            match content {
                MessageContent::Text(text) => shape.last_text_chars += text.text.chars().count(),
                MessageContent::Thinking(thinking) => {
                    shape.last_thinking_chars += thinking.thinking.chars().count();
                }
                MessageContent::RedactedThinking(_) => shape.last_redacted_thinking += 1,
                MessageContent::ToolRequest(_) => shape.last_tool_calls += 1,
                MessageContent::Error(_) => shape.last_errors += 1,
                _ => {}
            }
        }
        shape
    }
}

/// The trailing assistant messages, or the last assistant message when the
/// session ended on a tool result or user message.
fn last_reply(messages: &[Message]) -> &[Message] {
    let is_assistant = |message: &Message| message.role == rmcp::model::Role::Assistant;
    let start = messages
        .iter()
        .rposition(|message| !is_assistant(message))
        .map_or(0, |index| index + 1);
    if start < messages.len() {
        return &messages[start..];
    }
    match messages.iter().rposition(is_assistant) {
        Some(index) => &messages[index..=index],
        None => &[],
    }
}

fn render_content(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => format!("[text]\n{}", text.text),
        MessageContent::Thinking(thinking) => format!("[thinking]\n{}", thinking.thinking),
        MessageContent::RedactedThinking(_) => "[redacted thinking]".into(),
        MessageContent::ToolRequest(request) => match &request.tool_call {
            Ok(call) => format!(
                "[tool call {}] {}",
                call.name,
                call.arguments
                    .as_ref()
                    .and_then(|arguments| serde_json::to_string(arguments).ok())
                    .unwrap_or_default()
            ),
            Err(error) => format!("[malformed tool call] {}", error.message),
        },
        MessageContent::Error(error) => format!("[error {:?}] {}", error.kind, error.message),
        other => other.to_string(),
    }
}

/// Ends the reply when the model's response stayed empty after oi-kit's own
/// retries. Without this, inference would run again immediately.
fn is_empty_response_marker(message: &Message) -> bool {
    message.role == rmcp::model::Role::Assistant
        && !message.metadata.output_token_limit_reached
        && (message.as_concat_text() == EMPTY_RESPONSE_MESSAGE
            || message.content.iter().all(|content| match content {
                MessageContent::Text(text) => text.text.trim().is_empty(),
                MessageContent::Thinking(thinking) => {
                    thinking.thinking.trim().is_empty() && thinking.signature.is_empty()
                }
                _ => false,
            }))
}

struct EmptyResponse;

#[async_trait::async_trait]
impl Operation<LoopSession, LoopEffect> for EmptyResponse {
    fn name(&self) -> &'static str {
        "empty_response"
    }

    async fn run(
        &self,
        _session: &LoopSession,
        conversation: &Conversation,
        _emit: &Emitter,
    ) -> Result<OperationResult<LoopEffect>> {
        if conversation.last().is_some_and(is_empty_response_marker) {
            yielded()
        } else {
            not_applicable()
        }
    }
}

/// Summarizes the conversation before a model call once the previous call used
/// most of the model's context window, or once after a context overflow. The
/// summary replaces the history the model sees; the originals stay recorded.
struct Compaction {
    provider: Arc<dyn Provider>,
    model_config: ModelConfig,
    context_tokens: Arc<AtomicU64>,
    reactive_attempted: AtomicBool,
}

impl Compaction {
    async fn over_threshold(&self) -> bool {
        let tokens = self.context_tokens.load(Ordering::SeqCst);
        if tokens == 0 {
            return false;
        }
        let limit = self
            .provider
            .get_context_limit(
                &self.model_config.model_name,
                self.model_config.context_limit,
            )
            .await;
        limit > 0
            && tokens as f64
                > limit as f64 * oi_kit_context_management::DEFAULT_COMPACTION_THRESHOLD
    }
}

#[async_trait::async_trait]
impl Operation<LoopSession, LoopEffect> for Compaction {
    fn name(&self) -> &'static str {
        "compaction"
    }

    async fn run(
        &self,
        session: &LoopSession,
        conversation: &Conversation,
        _emit: &Emitter,
    ) -> Result<OperationResult<LoopEffect>> {
        let turn = messages_since_kickoff(conversation)?;
        let overflowed = conversation.last().and_then(Message::error_kind)
            == Some(MessageErrorKind::ContextLengthExceeded);
        let conversation = if overflowed {
            // One reactive attempt per reply; a second overflow is final.
            if self.reactive_attempted.swap(true, Ordering::SeqCst) {
                return not_applicable();
            }
            let mut messages = conversation.messages().clone();
            messages.pop();
            Conversation::new_unvalidated(messages)
        } else {
            let awaiting_model = matches!(
                last_effective_role(turn)?,
                EffectiveRole::User | EffectiveRole::Tool
            );
            if !awaiting_model || !self.over_threshold().await {
                return not_applicable();
            }
            conversation.clone()
        };
        tracing::info!(
            session_id = %session.id,
            overflowed,
            context_tokens = self.context_tokens.load(Ordering::SeqCst),
            "Compacting agent conversation"
        );
        let model = oi_kit_context_management::ProviderModel::new(
            self.provider.clone(),
            self.model_config.clone(),
        );
        let visible: Vec<_> = conversation
            .messages()
            .iter()
            .filter(|message| message.is_agent_visible())
            .map(Message::agent_visible_content)
            .collect();
        match oi_kit_context_management::summarize(
            &model,
            None,
            &oi_kit_context_management::Templates::default(),
            &visible,
        )
        .await
        {
            Ok(result) => {
                let mut messages: Vec<_> = conversation
                    .messages()
                    .iter()
                    .cloned()
                    .map(|mut message| {
                        message.metadata = message.metadata.with_agent_invisible();
                        message
                    })
                    .collect();
                messages.push(result.message);
                // Preserve the current task after the summary so inference can continue.
                if let Some(kickoff) = messages_since_kickoff(&conversation)?.first() {
                    let mut prompt = kickoff.clone().agent_only();
                    prompt.id = None;
                    messages.push(prompt);
                }
                applied([
                    LoopEffect::Conversation(ConversationEffect::ReplaceConversation(
                        Conversation::new_unvalidated(messages),
                    )),
                    LoopEffect::CompactionUsage(result.usage),
                ])
            }
            Err(error) => {
                // Continue uncompacted; an overflow then ends the reply as a
                // provider error.
                tracing::warn!(session_id = %session.id, error = %error, "Compaction failed");
                not_applicable()
            }
        }
    }
}

fn nonnegative(tokens: Option<i64>) -> u64 {
    tokens.unwrap_or(0).max(0) as u64
}

/// Stops the reply before a model call once the turn has used its budget.
struct TurnLimit {
    max_turns: u32,
    reached: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl Operation<LoopSession, LoopEffect> for TurnLimit {
    fn name(&self) -> &'static str {
        "turn_limit"
    }

    async fn run(
        &self,
        _session: &LoopSession,
        conversation: &Conversation,
        _emit: &Emitter,
    ) -> Result<OperationResult<LoopEffect>> {
        let turn = messages_since_kickoff(conversation)?;
        let awaiting_model = matches!(
            last_effective_role(turn)?,
            EffectiveRole::User | EffectiveRole::Tool
        );
        if !awaiting_model || assistant_turn_count(turn) < self.max_turns {
            return not_applicable();
        }
        tracing::warn!(max_turns = self.max_turns, "Agent reached the turn limit");
        self.reached.store(true, Ordering::SeqCst);
        yielded()
    }
}

/// Retry budget shared by every reply within one agent phase.
pub(crate) struct LoopRetry {
    phase: &'static str,
    max_retries: u32,
    retries: u32,
    delay_secs: u64,
}

impl LoopRetry {
    pub fn new(phase: &'static str, max_retries: u32, delay_secs: u64) -> Self {
        Self {
            phase,
            max_retries,
            retries: 0,
            delay_secs,
        }
    }

    pub fn retries(&self) -> u32 {
        self.retries
    }

    pub fn exhausted(&self) -> bool {
        self.retries >= self.max_retries
    }

    /// Fails on permanent provider errors and once the budget is spent;
    /// otherwise returns the error for the follow-up prompt.
    pub fn provider_error(&self, error: &ErrorContent) -> Result<anyhow::Error> {
        let failure = anyhow::anyhow!("{}", error.message);
        let permanent = matches!(
            error.kind,
            MessageErrorKind::Authentication
                | MessageErrorKind::CreditsExhausted
                | MessageErrorKind::ContextLengthExceeded
        );
        if permanent || is_fatal_error(&failure) {
            return Err(fatal_provider_error(failure, self.phase));
        }
        if self.exhausted() {
            return Err(failure.context(format!(
                "{} provider failed after {} retries",
                self.phase, self.retries
            )));
        }
        Ok(failure)
    }

    pub async fn backoff(&mut self) {
        tracing::info!(
            phase = self.phase,
            attempt = self.retries + 1,
            max_retries = self.max_retries,
            delay_secs = self.delay_secs,
            "Retrying agent reply"
        );
        tokio::time::sleep(Duration::from_secs(self.delay_secs)).await;
        self.retries += 1;
        self.delay_secs *= 2;
    }
}

/// A provider that replays scripted responses, for driving the loop in tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::{Arc, Mutex};

    use futures::stream;
    use oi_kit_providers::{
        base::{MessageStream, Provider},
        conversation::{
            message::Message,
            token_usage::{ProviderUsage, Usage},
        },
        errors::ProviderError,
        model::ModelConfig,
    };
    use rmcp::model::Tool;

    use super::lock;

    /// Replays one scripted response per model call.
    pub(crate) struct Scripted {
        responses: Mutex<std::collections::VecDeque<Result<Message, ProviderError>>>,
        pub calls: Mutex<Vec<(String, Vec<String>)>>,
        /// Input tokens reported for every call, if any.
        input_tokens: Option<i64>,
    }

    impl Scripted {
        pub fn new(responses: Vec<Result<Message, ProviderError>>) -> Arc<Self> {
            Self::reporting(responses, None)
        }

        pub fn reporting(
            responses: Vec<Result<Message, ProviderError>>,
            input_tokens: Option<i64>,
        ) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
                input_tokens,
            })
        }
    }

    #[async_trait::async_trait]
    impl Provider for Scripted {
        fn get_name(&self) -> &str {
            "scripted"
        }

        async fn stream(
            &self,
            _model_config: &ModelConfig,
            system: &str,
            _messages: &[Message],
            tools: &[Tool],
        ) -> Result<MessageStream, ProviderError> {
            lock(&self.calls).push((
                system.to_owned(),
                tools.iter().map(|tool| tool.name.to_string()).collect(),
            ));
            let next = lock(&self.responses)
                .pop_front()
                .unwrap_or_else(|| Ok(Message::assistant().with_text("done")));
            let message = next?;
            let usage = self.input_tokens.map(|tokens| {
                ProviderUsage::new(
                    "scripted".into(),
                    Usage::new(Some(tokens), Some(10), Some(tokens + 10)),
                )
            });
            Ok(Box::pin(stream::iter([Ok((Some(message), usage))])))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::Scripted, *};

    use oi_kit_providers::conversation::message::MessageContent;
    use oi_kit_providers::errors::ProviderError;
    use rmcp::model::Role;

    struct Echo(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl HostTools for Echo {
        fn tools(&self) -> Vec<Tool> {
            vec![Tool::new(
                "echo",
                "Echo text",
                Arc::new(serde_json::Map::new()),
            )]
        }

        fn instructions(&self) -> Option<String> {
            Some("Use echo.".into())
        }

        async fn call(
            &self,
            name: &str,
            arguments: Option<JsonObject>,
            _cancel: CancellationToken,
        ) -> CallToolResult {
            lock(&self.0).push(format!("{name}:{}", serde_json::json!(arguments)));
            CallToolResult::success(vec![ContentBlock::text("echoed")])
        }
    }

    fn tool_call(id: &str, name: &str) -> Message {
        Message::assistant().with_tool_request(
            id,
            Ok(CallToolRequestParams::new(name.to_owned()).with_arguments(
                serde_json::json!({"text": "hi"})
                    .as_object()
                    .unwrap()
                    .clone(),
            )),
        )
    }

    fn agent(provider: Arc<Scripted>, tools: Arc<Echo>, max_turns: u32) -> AgentLoop {
        AgentLoop::new(
            "test",
            LoopConfig {
                provider,
                model_config: ModelConfig::new("scripted"),
                system_prompt: "Policy.".into(),
                tools: vec![tools],
                max_turns,
                final_output_schema: None,
            },
        )
    }

    fn tool_results(agent: &AgentLoop) -> Vec<String> {
        lock(&agent.conversation)
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(MessageContent::as_tool_response)
            .map(|response| {
                let result = response.tool_result.as_ref().unwrap();
                format!(
                    "{}:{}",
                    result.is_error.unwrap_or(false),
                    result.content[0].as_text().unwrap().text
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn runs_host_tools_until_the_model_finishes() {
        let provider = Scripted::new(vec![
            Ok(tool_call("call-1", "echo")),
            Ok(Message::assistant().with_text("done")),
        ]);
        let tools = Arc::new(Echo(Mutex::new(Vec::new())));
        let agent = agent(provider.clone(), tools.clone(), 10);
        let mut seen = Vec::new();

        let end = agent
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |message| seen.push(message.role.clone()),
            )
            .await
            .unwrap();

        assert_eq!(end, ReplyEnd::Finished);
        assert_eq!(*lock(&tools.0), [r#"echo:{"text":"hi"}"#]);
        assert_eq!(tool_results(&agent), ["false:echoed"]);
        let calls = lock(&provider.calls);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "Policy.\n\nUse echo.");
        assert_eq!(calls[0].1, ["echo"]);
        assert_eq!(
            seen,
            [Role::User, Role::Assistant, Role::User, Role::Assistant]
        );
    }

    #[tokio::test]
    async fn answers_unknown_tools_with_an_error() {
        let provider = Scripted::new(vec![Ok(tool_call("call-1", "shell"))]);
        let tools = Arc::new(Echo(Mutex::new(Vec::new())));
        let agent = agent(provider.clone(), tools.clone(), 10);

        let end = agent
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        assert_eq!(end, ReplyEnd::Finished);
        assert!(lock(&tools.0).is_empty());
        assert_eq!(
            tool_results(&agent),
            ["true:Tool 'shell' was not available in this request. Available tools: [echo]."]
        );
        assert_eq!(lock(&provider.calls).len(), 2);
    }

    #[tokio::test]
    async fn stops_before_a_model_call_past_the_turn_limit() {
        let provider = Scripted::new(vec![
            Ok(tool_call("call-1", "echo")),
            Ok(tool_call("call-2", "echo")),
        ]);
        let tools = Arc::new(Echo(Mutex::new(Vec::new())));
        let agent = agent(provider.clone(), tools, 1);

        let end = agent
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        assert_eq!(end, ReplyEnd::TurnLimit);
        assert_eq!(lock(&provider.calls).len(), 1);
        assert_eq!(tool_results(&agent), ["false:echoed"]);

        // A follow-up starts a new turn with a fresh budget.
        let end = agent
            .reply(
                Message::user().with_text("report"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(end, ReplyEnd::TurnLimit);
        assert_eq!(lock(&provider.calls).len(), 2);
    }

    #[tokio::test]
    async fn reply_shape_counts_what_the_model_left_without_its_content() {
        let malformed = Message::assistant().with_tool_request(
            "call-1",
            Err(ErrorData::invalid_params("unparsable arguments", None)),
        );
        let provider = Scripted::new(vec![
            Ok(malformed),
            Ok(Message::assistant().with_thinking("still considering", "signature")),
        ]);
        let agent = agent(provider, Arc::new(Echo(Mutex::new(Vec::new()))), 10);

        let end = agent
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        assert_eq!(end, ReplyEnd::Finished);
        assert_eq!(agent.final_text(), "");
        assert_eq!(
            agent.reply_shape(),
            ReplyShape {
                assistant_messages: 2,
                tool_calls: 1,
                malformed_tool_calls: 1,
                tool_errors: 1,
                last_thinking_chars: "still considering".len(),
                ..ReplyShape::default()
            }
        );
        assert_eq!(
            agent.last_reply_transcript(1000),
            "[thinking]\nstill considering"
        );
        assert_eq!(
            agent.last_reply_transcript(11),
            "[truncated 17 chars]\nconsidering"
        );
    }

    #[test]
    fn last_reply_falls_back_to_the_last_assistant_message() {
        let messages = [
            Message::user().with_text("go"),
            tool_call("call-1", "echo"),
            Message::user().with_text("tool result"),
        ];
        let reply = last_reply(&messages);
        assert_eq!(reply.len(), 1);
        assert_eq!(
            render_content(&reply[0].content[0]),
            r#"[tool call echo] {"text":"hi"}"#
        );
        assert!(last_reply(&messages[..1]).is_empty());
    }

    #[tokio::test]
    async fn provider_errors_end_the_reply_and_are_dropped_before_a_retry() {
        let provider = Scripted::new(vec![
            Err(ProviderError::RateLimitExceeded {
                details: "slow down".into(),
                retry_delay: None,
            }),
            Ok(Message::assistant().with_text("done")),
        ]);
        let tools = Arc::new(Echo(Mutex::new(Vec::new())));
        let agent = agent(provider.clone(), tools, 10);

        let end = agent
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let ReplyEnd::ProviderError(error) = end else {
            panic!("expected a provider error, got {end:?}");
        };
        let retry = LoopRetry::new("test", 1, 0);
        assert!(retry.provider_error(&error).is_ok());

        let end = agent
            .reply(
                Message::user().with_text("continue"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(end, ReplyEnd::Finished);
        assert!(
            lock(&agent.conversation)
                .iter()
                .all(|message| message.error_kind().is_none())
        );
    }

    #[tokio::test]
    async fn final_output_validates_nudges_and_ends_without_extra_model_call() {
        let valid_call = Message::assistant().with_tool_request(
            "call-2",
            Ok(
                CallToolRequestParams::new(FINAL_OUTPUT_TOOL_NAME).with_arguments(
                    serde_json::json!({"answer": "ok"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            ),
        );
        let invalid_call = Message::assistant().with_tool_request(
            "call-1",
            Ok(CallToolRequestParams::new(FINAL_OUTPUT_TOOL_NAME)
                .with_arguments(serde_json::json!({"wrong": 1}).as_object().unwrap().clone())),
        );
        let provider = Scripted::new(vec![
            Ok(Message::assistant().with_text("plain text first")),
            Ok(invalid_call),
            Ok(valid_call),
            Err(ProviderError::RequestFailed("must not be reached".into())),
        ]);
        let schema = serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["answer"],
            "properties": { "answer": { "type": "string" } }
        });
        let agent = AgentLoop::new(
            "test",
            LoopConfig {
                provider: provider.clone(),
                model_config: ModelConfig::new("scripted"),
                system_prompt: "Policy.".into(),
                tools: Vec::new(),
                max_turns: 10,
                final_output_schema: Some(schema),
            },
        );

        let end = agent
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        assert_eq!(end, ReplyEnd::Finished);
        assert_eq!(lock(&provider.calls).len(), 3);
        assert_eq!(agent.final_output().as_deref(), Some(r#"{"answer":"ok"}"#));
        assert_eq!(agent.final_text(), r#"{"answer":"ok"}"#);
    }

    #[tokio::test]
    async fn swapped_tools_and_lowered_turns_apply_to_later_replies() {
        let provider = Scripted::new(vec![
            Ok(tool_call("call-1", "echo")),
            Ok(Message::assistant().with_text("done")),
            Ok(tool_call("call-2", "echo")),
        ]);
        let tools = Arc::new(Echo(Mutex::new(Vec::new())));
        let agent = agent(provider.clone(), tools.clone(), 10);
        agent
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        agent.set_tools(Vec::new());
        agent.limit_turns(1);
        agent.limit_turns(5);
        let end = agent
            .reply(
                Message::user().with_text("report"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        assert_eq!(end, ReplyEnd::TurnLimit);
        assert_eq!(lock(&tools.0).len(), 1);
        assert_eq!(
            tool_results(&agent),
            [
                "false:echoed",
                "true:Tool 'echo' was not available in this request. Available tools: []."
            ]
        );
        let calls = lock(&provider.calls);
        assert_eq!(calls[2], ("Policy.".to_owned(), Vec::<String>::new()));
    }

    #[tokio::test]
    async fn empty_responses_are_retryable_failures_not_results() {
        // The oi-kit recovery operation retries an empty response three times.
        let blank = || Ok(Message::assistant().with_text("  "));
        let provider = Scripted::new(vec![blank(), Ok(Message::assistant().with_text("result"))]);
        let recovered = agent(provider, Arc::new(Echo(Mutex::new(Vec::new()))), 10);
        let end = recovered
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(end, ReplyEnd::Finished);
        assert_eq!(recovered.final_text(), "result");

        // A response that stays empty is a transient failure, not a result.
        let provider = Scripted::new(vec![
            blank(),
            blank(),
            blank(),
            blank(),
            Ok(Message::assistant().with_text("result")),
        ]);
        let agent = agent(provider, Arc::new(Echo(Mutex::new(Vec::new()))), 10);
        let end = agent
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let ReplyEnd::ProviderError(error) = &end else {
            panic!("expected a provider error, got {end:?}");
        };
        assert!(LoopRetry::new("test", 1, 0).provider_error(error).is_ok());
        assert_eq!(agent.final_text(), "");

        let end = agent
            .reply(
                Message::user().with_text("again"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(end, ReplyEnd::Finished);
        assert_eq!(agent.final_text(), "result");
    }

    fn agent_visible_text(agent: &AgentLoop) -> Vec<String> {
        lock(&agent.conversation)
            .iter()
            .filter(|message| message.is_agent_visible())
            .map(Message::as_concat_text)
            .collect()
    }

    #[tokio::test]
    async fn a_full_context_is_compacted_before_the_next_model_call() {
        let provider = Scripted::reporting(
            vec![
                Ok(tool_call("call-1", "echo")),
                Ok(Message::assistant().with_text("SUMMARY OF EARLIER WORK")),
                Ok(Message::assistant().with_text("done")),
            ],
            Some(10_000_000),
        );
        let tools = Arc::new(Echo(Mutex::new(Vec::new())));
        let agent = agent(provider.clone(), tools.clone(), 10);
        lock(&agent.conversation).push(
            Message::assistant()
                .with_text("ARCHIVED CONTENT MUST NOT BE RESUMMARIZED")
                .with_visibility(true, false),
        );

        let end = agent
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();

        assert_eq!(end, ReplyEnd::Finished);
        assert_eq!(lock(&tools.0).len(), 1);
        assert_eq!(lock(&provider.calls).len(), 3);
        assert!(
            !lock(&provider.calls)[1]
                .0
                .contains("ARCHIVED CONTENT MUST NOT BE RESUMMARIZED")
        );
        let visible = agent_visible_text(&agent).join("\n");
        assert!(visible.contains("SUMMARY OF EARLIER WORK"), "{visible}");
        assert!(visible.contains("go"));
        assert!(!visible.contains("echoed"));
        assert_eq!(agent.final_text(), "done");
        // The compaction call is billed like any other.
        assert_eq!(agent.usage().len(), 3);
        assert_eq!(agent.compactions(), 1);
    }

    /// Model calls made by a two-turn reply whose calls each report
    /// `input_tokens`; a third call is the compaction summary.
    async fn model_calls(input_tokens: i64, context_limit: Option<usize>) -> usize {
        let provider = Scripted::reporting(
            vec![
                Ok(tool_call("call-1", "echo")),
                Ok(Message::assistant().with_text("next")),
                Ok(Message::assistant().with_text("done")),
            ],
            Some(input_tokens),
        );
        let agent = AgentLoop::new(
            "test",
            LoopConfig {
                provider: provider.clone(),
                model_config: ModelConfig::new("scripted").with_context_limit(context_limit),
                system_prompt: "Policy.".into(),
                tools: vec![Arc::new(Echo(Mutex::new(Vec::new())))],
                max_turns: 10,
                final_output_schema: None,
            },
        );
        agent
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        lock(&provider.calls).len()
    }

    #[tokio::test]
    async fn a_configured_context_limit_sets_the_compaction_threshold() {
        // Unset, an unknown model compacts above 80% of oi-kit's 128k default.
        assert_eq!(model_calls(103_000, None).await, 3);
        assert_eq!(model_calls(103_000, Some(262_144)).await, 2);
        assert_eq!(model_calls(215_000, Some(262_144)).await, 3);
    }

    #[test]
    fn verifier_inherits_the_finder_limit_only_for_the_finder_model() {
        let limit = |tokens| NonZeroUsize::new(tokens);
        assert_eq!(verifier_context_limit(None, None, limit(1000)), limit(1000));
        assert_eq!(
            verifier_context_limit(None, Some("other"), limit(1000)),
            None
        );
        assert_eq!(
            verifier_context_limit(limit(500), Some("other"), limit(1000)),
            limit(500)
        );
        assert_eq!(
            verifier_context_limit(limit(500), None, limit(1000)),
            limit(500)
        );
    }

    #[tokio::test]
    async fn a_context_overflow_is_compacted_and_retried_once() {
        let provider = Scripted::new(vec![
            Err(ProviderError::ContextLengthExceeded("too long".into())),
            Ok(Message::assistant().with_text("SUMMARY")),
            Ok(Message::assistant().with_text("done")),
        ]);
        let tools = Arc::new(Echo(Mutex::new(Vec::new())));
        let recovered = agent(provider.clone(), tools, 10);

        let end = recovered
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(end, ReplyEnd::Finished);
        assert_eq!(recovered.final_text(), "done");

        let provider = Scripted::new(vec![
            Err(ProviderError::ContextLengthExceeded("too long".into())),
            Ok(Message::assistant().with_text("SUMMARY")),
            Err(ProviderError::ContextLengthExceeded(
                "still too long".into(),
            )),
        ]);
        let tools = Arc::new(Echo(Mutex::new(Vec::new())));
        let repeated = agent(provider.clone(), tools, 10);
        let end = repeated
            .reply(
                Message::user().with_text("go"),
                &CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        let ReplyEnd::ProviderError(error) = end else {
            panic!("expected a final overflow, got {end:?}");
        };
        assert_eq!(error.kind, MessageErrorKind::ContextLengthExceeded);
        assert_eq!(lock(&provider.calls).len(), 3);
    }

    #[test]
    fn permanent_provider_errors_are_fatal_and_budget_is_bounded() {
        let retry = LoopRetry::new("verifier", 0, 0);
        let auth = ErrorContent {
            kind: MessageErrorKind::Authentication,
            message: "bad key".into(),
        };
        let error = retry.provider_error(&auth).unwrap_err();
        assert!(super::super::is_fatal_provider_error(&error));

        let transient = ErrorContent {
            kind: MessageErrorKind::Other,
            message: "connection reset".into(),
        };
        let error = retry.provider_error(&transient).unwrap_err();
        assert!(!super::super::is_fatal_provider_error(&error));
        assert!(format!("{error:#}").contains("after 0 retries"));
    }
}
