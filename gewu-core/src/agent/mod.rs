//! Agent implementation for the GeWu framework.
//!
//! The [`Agent`] is the core runtime that orchestrates conversation flow,
//! tool execution, and context management. It follows a loop-based model
//! where it processes user input, calls the LLM, handles tool executions,
//! and continues until a final response is generated.
//!
//! # Agent Loop
//!
//! The [`ask`](Agent::ask) method implements the main agent loop:
//!
//! 1. **System prompt setup**: If no conversation history exists, add system prompt
//! 2. **Add user message**: Add the user's input to history
//! 3. **Compaction check**: If history exceeds token limit, summarize older messages
//! 4. **LLM request**: Send conversation to LLM with available tools
//! 5. **Stream response**: Yield content/reasoning deltas as they arrive
//! 6. **Tool execution**: For each tool call, execute the tool and add result to history
//! 7. **Repeat**: Continue from step 3 until LLM produces a final response
//!
//! # Doom Loop Detection
//!
//! To prevent infinite loops of identical tool calls, the agent tracks the
//! last 3 tool calls. If the same tool is called 3 times in a row with
//! identical arguments, execution is stopped with an error.
//!
//! # Example
//!
//! ```ignore
//! use gewu_core::Agent;
//! use gewu_providers::OpenAIProvider;
//!
//! let provider = OpenAIProvider::new(&api_key, "gpt-4");
//! let agent = Agent::builder()
//!     .llm(Arc::new(provider))
//!     .with_tools(vec![...])
//!     .system_prompt("You are a helpful assistant.")
//!     .build()?;
//! ```

mod compaction;
mod reminder;
pub use reminder::Reminder;
mod execution;
mod media;
mod policy;
mod steering;
mod tool_batch;
mod tools;

pub use compaction::CompactionError;
pub use media::extract_media_parts;
pub use policy::ToolPolicy;
pub use steering::{BackgroundJob, BackgroundNotification, IdleAction, InboxMessage, Steering};
pub use tools::execute_tool_with_panic_recovery;

use crate::filesystem::FilesystemScope;
use crate::middleware::TruncationService;
use crate::traits::{LlmProvider, Memory, ProviderRequestContext, RequestLog, Tool, ToolRegistry};
use crate::types::{
    AgentEvent, ContentPart, ContinuationState, Message, ProcessEnvironment, ProviderEvent,
    SessionState, StreamInterruption, StreamPhase, TokenUsage, ToolContext, ToolResult,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{info, trace, warn};
use uuid::Uuid;

use self::execution::{
    AggregatedResponse, DoomLoopDetector, LlmResponseAggregator, TurnDisposition,
    attach_inference_context, classify_turn, merge_continuation, prepare_provider_messages,
};
use self::tool_batch::{ToolBatch, ToolExecution};

const CONTINUATION_PROMPT: &str = "Your previous response was interrupted by the provider \
after partial output. Continue the same response from where it stopped. Do not repeat text \
already produced, and do not re-run tools that already succeeded.";

/// Keeps the text/reasoning that arrived before a stream was interrupted.
/// Partial tool calls are deliberately dropped: they were never executed,
/// and recording them without matching tool results would make the
/// transcript invalid for strict providers.
async fn persist_interrupted_partial(memory: &mut dyn Memory, partial: &AggregatedResponse) {
    if partial.content.is_empty() && partial.reasoning.is_empty() {
        return;
    }
    memory
        .add_message(Message::Assistant {
            replay: partial.replay.clone(),
            content: (!partial.content.is_empty()).then(|| partial.content.clone()),
            reasoning: (!partial.reasoning.is_empty()).then(|| partial.reasoning.clone()),
            tool_calls: None,
        })
        .await;
}

/// Session-state key the context meter's anchor is persisted under.
const PROMPT_MEASUREMENT_KEY: &str = "gewu.session.prompt_measurement";

/// Provider-reported size of one request's prompt, used as the anchor for
/// the context meter.
///
/// The meter reports this prompt size plus a local estimate of everything
/// appended to memory after it. `message_count` is the length of
/// [`Memory::messages`] at the moment the request was sent, so the estimate
/// covers exactly the messages the provider has not measured yet. The
/// anchor is persisted per session: a restarted process can keep reporting
/// a measured figure as long as the history prefix it was taken over is
/// still intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptMeasurement {
    /// Provider-reported accounting for that single request.
    pub usage: TokenUsage,
    /// `Memory::messages().len()` when the request was sent.
    pub message_count: usize,
    /// Estimated tokens of the application inference context attached to
    /// that request. The provider's prompt count already includes it, so
    /// compaction subtracts it before adding the snapshot of the request
    /// about to be sent.
    #[serde(default)]
    pub inference_tokens: usize,
}

/// The main runtime that orchestrates conversation flow, tool execution, and context management.
///
/// The `Agent` follows a loop-based model where it processes user input, calls the LLM,
/// handles tool executions, and continues until a final response is generated.
///
/// Use [`Agent::builder()`] to create an `AgentBuilder` for constructing `Agent` instances.
pub struct Agent {
    /// The LLM provider used for generating responses.
    llm: Arc<dyn LlmProvider>,
    /// Available tools the agent can call.
    tools: Arc<Vec<Arc<dyn Tool>>>,
    /// System prompt used to configure agent behavior.
    system_prompt: String,
    /// Maximum number of conversation turns before forcing a final response.
    max_turns: Option<usize>,
    /// Memory store for conversation history.
    pub memory: Box<dyn Memory>,
    /// Maximum context window size in tokens.
    pub context_limit: usize,
    /// Service for truncating long tool outputs.
    truncation: TruncationService,
    /// Unique session identifier.
    session_id: String,
    /// Optional request log; when set, every LLM request is recorded by the
    /// provider's `stream_response` (see [`crate::traits::RequestLog`]).
    log: Option<RequestLog>,
    /// Provider-reported token usage accumulated across the whole session
    /// (every completed LLM request, including compaction requests).
    provider_usage: TokenUsage,
    /// Provider-reported size of the most recent request: the context
    /// meter's anchor. `None` until a provider reports usage, or after
    /// history is rewritten (compaction, revert), which invalidates the
    /// measured prefix.
    last_request: Option<PromptMeasurement>,
    reminder: Reminder,
    /// Tools that stay advertised but must not execute in this mode.
    tool_policy: ToolPolicy,
    /// Per-session key/value state shared with tools on every [`ToolContext`].
    session_state: SessionState,
    /// Session-selected filesystem root, when supplied by the host.
    working_directory: Option<PathBuf>,
    filesystem_scope: Option<Arc<FilesystemScope>>,
    process_environment: Option<Arc<ProcessEnvironment>>,
    /// Optional per-request context projection (application-owned).
    inference_context: Option<Arc<dyn crate::traits::InferenceContextSource>>,
    tool_abort: Option<Arc<std::sync::atomic::AtomicBool>>,
    active_batch: Option<ToolBatch>,
}

/// Builder for constructing `Agent` instances.
pub struct AgentBuilder {
    /// The LLM provider (required).
    llm: Option<Arc<dyn LlmProvider>>,
    /// Available tools (defaults to empty).
    tools: Arc<Vec<Arc<dyn Tool>>>,
    /// System prompt (defaults to empty).
    system_prompt: String,
    reminder: Reminder,
    /// Advertised tools that must not execute (defaults to allow-all).
    tool_policy: ToolPolicy,
    /// Maximum turns limit (optional).
    max_turns: Option<usize>,
    /// Memory store (defaults to in-memory Vec).
    memory: Option<Box<dyn Memory>>,
    /// Context limit in tokens (defaults to 128,000).
    context_limit: usize,
    /// Request log for recording LLM requests (optional).
    log: Option<RequestLog>,
    /// Per-session tool state (defaults to a fresh in-memory store).
    session_state: Option<SessionState>,
    /// Session id surfaced to tools via [`ToolContext`]; defaults to a fresh
    /// UUID.
    session_id: Option<String>,
    /// Filesystem root handed to path-sensitive tools.
    working_directory: Option<PathBuf>,
    filesystem_scope: Option<Arc<FilesystemScope>>,
    process_environment: Option<Arc<ProcessEnvironment>>,
    /// Optional per-request context projection (application-owned).
    inference_context: Option<Arc<dyn crate::traits::InferenceContextSource>>,
}

/// Extracts a readable message from a panic payload.
///
/// This function handles different types of panic payloads and converts them
/// to human-readable strings for error reporting.
///
/// # Arguments
///
/// * `panic_payload` - The raw panic payload from a caught panic
///
/// # Returns
///
/// A string describing the panic cause
pub fn extract_panic_message(panic_payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = panic_payload.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = panic_payload.downcast_ref::<String>() {
        s.clone()
    } else if let Some(e) = panic_payload.downcast_ref::<Box<dyn Error + Send + 'static>>() {
        e.to_string()
    } else {
        "Unknown panic cause".to_string()
    }
}

impl Default for AgentBuilder {
    fn default() -> Self {
        AgentBuilder {
            llm: None,
            tools: Arc::new(Vec::new()),
            system_prompt: String::new(),
            reminder: Reminder::default(),
            tool_policy: ToolPolicy::allow_all(),
            max_turns: None,
            memory: None,
            context_limit: 256_000,
            log: None,
            session_state: None,
            session_id: None,
            working_directory: None,
            filesystem_scope: None,
            process_environment: None,
            inference_context: None,
        }
    }
}

/// A fully prepared replacement execution profile.
///
/// Unlike [`Agent::set_profile`], this also replaces the filesystem scope,
/// process environment, working directory and truncation service together.
pub struct ExecutionProfile {
    pub system_prompt: String,
    pub tools: Vec<Arc<dyn Tool>>,
    pub reminder: Reminder,
    pub tool_policy: ToolPolicy,
    pub working_directory: Option<PathBuf>,
    pub filesystem_scope: Option<Arc<FilesystemScope>>,
    pub process_environment: Option<Arc<ProcessEnvironment>>,
    pub truncation: TruncationService,
}

impl Agent {
    /// Change behavior while retaining memory and all other runtime state.
    /// The caller must ensure the agent is idle.
    pub fn set_profile(
        &mut self,
        system_prompt: String,
        tools: Vec<Arc<dyn Tool>>,
        reminder: Reminder,
        tool_policy: ToolPolicy,
    ) {
        self.system_prompt = system_prompt;
        self.tools = Arc::new(tools);
        self.reminder = reminder;
        self.tool_policy = tool_policy;
        // The measured prompt carried the old system prompt and tool
        // schemas; re-anchor on the next request under the new profile.
        self.last_request = None;
    }

    /// Confine this agent to `scope` and its process launcher, replacing any
    /// previous sandbox. The launcher must belong to `scope`.
    /// The caller must ensure the agent is idle.
    pub fn set_filesystem_environment(
        &mut self,
        scope: Arc<FilesystemScope>,
        process: Option<Arc<ProcessEnvironment>>,
    ) -> Result<()> {
        if let Some(environment) = &process {
            anyhow::ensure!(
                environment.filesystem_scope_id == scope.id(),
                "Process environment must match the installed filesystem scope"
            );
        }
        let working_directory = self
            .working_directory
            .clone()
            .context("Scoped agents require an explicit working directory")?;
        self.truncation = TruncationService::new()
            .with_dir(working_directory.join(".gewu-truncation"))
            .with_filesystem_scope(scope.clone());
        self.filesystem_scope = Some(scope);
        self.process_environment = process;
        Ok(())
    }

    /// Replace the complete execution profile (prompt, tools, reminder,
    /// policy, working directory, filesystem/process scope and truncation).
    /// Memory, model, token usage and the question broker are preserved.
    /// The caller must ensure the agent is idle.
    pub fn install_profile(&mut self, profile: ExecutionProfile) -> Result<()> {
        if let Some(environment) = &profile.process_environment {
            anyhow::ensure!(
                profile.filesystem_scope.as_ref().map(|scope| scope.id())
                    == Some(environment.filesystem_scope_id),
                "Process environment must match the installed filesystem scope"
            );
        }
        if profile.filesystem_scope.is_some() {
            anyhow::ensure!(
                profile.working_directory.is_some(),
                "Scoped profiles require an explicit working directory"
            );
        }
        self.system_prompt = profile.system_prompt;
        self.tools = Arc::new(profile.tools);
        self.reminder = profile.reminder;
        self.tool_policy = profile.tool_policy;
        self.working_directory = profile.working_directory;
        self.filesystem_scope = profile.filesystem_scope;
        self.process_environment = profile.process_environment;
        self.truncation = profile.truncation;
        // A new scope can reuse the same virtual paths for different bytes.
        Ok(())
    }

    /// Swap the LLM provider while retaining memory and all other runtime
    /// state. The caller must ensure the agent is idle.
    pub fn set_llm(&mut self, llm: Arc<dyn LlmProvider>) {
        self.llm = llm;
    }

    /// Swap the catalog at a turn boundary without resetting its prompt or reminder.
    pub fn replace_tools(&mut self, tools: Arc<Vec<Arc<dyn Tool>>>) -> Arc<Vec<Arc<dyn Tool>>> {
        std::mem::replace(&mut self.tools, tools)
    }

    /// Shares a host-owned cooperative stop flag with subsequent tool calls.
    /// Set while idle; the host must keep polling the turn to drain active tools.
    pub fn set_tool_abort(&mut self, abort: Arc<std::sync::atomic::AtomicBool>) {
        self.tool_abort = Some(abort);
    }

    /// Bind a source to this agent only; spawned agents must bind their own.
    pub fn set_inference_context(
        &mut self,
        source: Option<Arc<dyn crate::traits::InferenceContextSource>>,
    ) {
        self.inference_context = source;
    }

    /// Changes the filesystem root used by subsequent tool calls.
    /// The caller must ensure the agent is idle.
    pub fn set_working_directory(&mut self, working_directory: impl Into<PathBuf>) {
        self.working_directory = Some(working_directory.into());
    }

    /// The current mode reminder state (for persistence).
    pub fn reminder(&self) -> &Reminder {
        &self.reminder
    }

    /// Replace the mode reminder state (restored from persistence).
    pub fn set_reminder(&mut self, reminder: Reminder) {
        self.reminder = reminder;
    }

    /// The execution policy applied to the advertised tools.
    pub fn tool_policy(&self) -> &ToolPolicy {
        &self.tool_policy
    }

    /// Replace the tool execution policy. The caller must ensure the agent
    /// is idle.
    pub fn set_tool_policy(&mut self, tool_policy: ToolPolicy) {
        self.tool_policy = tool_policy;
    }
    /// Creates a new `AgentBuilder` for constructing `Agent` instances.
    pub fn builder() -> AgentBuilder {
        AgentBuilder::default()
    }

    /// Resets the agent to its initial state.
    ///
    /// Clears all conversation history and re-adds the system prompt if one was configured.
    pub async fn reset(&mut self) {
        self.memory.clear().await;
        if !self.system_prompt.is_empty() {
            self.memory
                .add_message(Message::System {
                    content: self.system_prompt.clone(),
                })
                .await;
        }
    }

    /// Processes a user message with a fresh inbox and returns a stream of agent events.
    ///
    /// This method implements the main agent loop:
    ///
    /// 1. **System prompt setup**: If no conversation history exists, add system prompt
    /// 2. **Add user message**: Add the user's input to history
    /// 3. **Compaction check**: If history exceeds token limit, summarize older messages
    /// 4. **LLM request**: Send conversation to LLM with available tools
    /// 5. **Stream response**: Yield content/reasoning deltas as they arrive
    /// 6. **Tool execution**: Execute all requested tool calls concurrently and add each result to history
    /// 7. **Repeat**: Continue from step 3 until LLM produces a final response
    ///
    /// # Arguments
    ///
    /// * `user_message` - The user's input message
    ///
    /// # Returns
    ///
    /// A stream of [`AgentEvent`] items representing the agent's progress and response
    ///
    /// # Doom Loop Detection
    ///
    /// If the same tool is called 3 times in a row with identical arguments,
    /// execution is stopped with an error to prevent infinite loops.
    pub fn ask<'a>(
        &'a mut self,
        user_message: &'a str,
    ) -> impl Stream<Item = Result<AgentEvent>> + 'a {
        self.ask_with_inbox(user_message, Steering::new())
    }

    pub fn ask_with_inbox<'a>(
        &'a mut self,
        user_message: &'a str,
        inbox: Steering,
    ) -> impl Stream<Item = Result<AgentEvent>> + 'a {
        self.ask_parts_with_inbox(user_message, Vec::new(), inbox)
    }

    /// Run an agent turn with a prompt plus attached media parts (inline
    /// images or PDFs). The parts join the prompt text in one user message;
    /// `media` may be non-empty while `user_message` is empty.
    pub fn ask_parts_with_inbox<'a>(
        &'a mut self,
        user_message: &'a str,
        media: Vec<ContentPart>,
        inbox: Steering,
    ) -> impl Stream<Item = Result<AgentEvent>> + 'a {
        self.run_parts(Some(user_message), media, inbox)
    }

    pub fn resume(&mut self) -> impl Stream<Item = Result<AgentEvent>> + '_ {
        self.resume_with_inbox(Steering::new())
    }

    pub fn resume_with_inbox(
        &mut self,
        inbox: Steering,
    ) -> impl Stream<Item = Result<AgentEvent>> + '_ {
        self.run(None, inbox)
    }

    fn run<'a>(
        &'a mut self,
        user_message: Option<&'a str>,
        inbox: Steering,
    ) -> impl Stream<Item = Result<AgentEvent>> + 'a {
        self.run_parts(user_message, Vec::new(), inbox)
    }

    fn run_parts<'a>(
        &'a mut self,
        user_message: Option<&'a str>,
        media: Vec<ContentPart>,
        inbox: Steering,
    ) -> impl Stream<Item = Result<AgentEvent>> + 'a {
        async_stream::try_stream! {
            if self.max_turns == Some(0) {
                yield AgentEvent::Error { error: "Max turns reached without final answer.".to_string() };
                return;
            }
            if self.memory.messages().is_empty() && !self.system_prompt.is_empty() {
                self.memory.add_message(Message::System { content: self.system_prompt.clone() }).await;
            }

            // Messages steered while the agent was idle join the transcript
            // ahead of this run's own prompt, preserving send order.
            let mut initial_events = self.ingest_steered(&inbox).await?;
            initial_events.extend(self.ingest_durable(&inbox, "steer", i64::MAX).await?);
            if initial_events.is_empty() && user_message.is_none() && media.is_empty() {
                initial_events = self.ingest_durable(&inbox, "queue", 1).await?;
            }
            for event in initial_events {
                yield event;
            }

            if user_message.is_some() || !media.is_empty() {
                self.reminder.on_user_turn();
                // A due mode reminder becomes part of the message before it is
                // stored, so it is durable and every request in this turn — and
                // later turns — still carries it instead of only the first
                // provider call.
                let mut content = Vec::with_capacity(media.len() + 1);
                if let Some(text) = user_message.filter(|text| !text.is_empty()) {
                    content.push(ContentPart::Text {
                        text: text.to_string(),
                    });
                }
                content.extend(media);
                let mut message = Message::User { content };
                self.reminder.apply_to(&mut message);
                self.memory.add_message(message).await;
            }

            let mut turn = 0;
            let mut doom_loop = DoomLoopDetector::new(3);

            // Provider retry backoff is reported through this channel and
            // surfaced as `AgentEvent::Retrying`, so a rate-limit wait shows
            // up in the UI instead of looking like a silent hang.
            let (status_tx, mut status_rx) =
                mpsc::unbounded_channel::<crate::traits::RetryNotice>();
            self.llm.set_status_sink(Some(Arc::new(move |notice| {
                let _ = status_tx.send(notice);
            })));

            loop {
                if self.max_turns.is_some_and(|max| turn >= max) {
                    yield AgentEvent::Error { error: "Max turns reached without final answer.".to_string() };
                    break;
                }
                // Inject messages steered mid-run before the context
                // estimate so they count toward compaction. This point is
                // the only safe spot: all tool results of the previous
                // round are in history, so a user message never lands
                // between an assistant turn and its tool results.
                for event in self.ingest_steered(&inbox).await? {
                    yield event;
                }

                if turn != 0 {
                    for event in self.ingest_durable(&inbox, "steer", i64::MAX).await? {
                        yield event;
                    }
                }
                turn += 1;

                let mut snapshot = crate::traits::InferenceContext::default();
                if let Some(source) = &self.inference_context {
                    match source.inference_context().await {
                        Ok(current) => snapshot = current,
                        Err(error) => {
                            yield AgentEvent::Status {
                                message: format!("application context unavailable: {error}"),
                            };
                        }
                    }
                }
                // Prefer the provider-reported prompt size of the previous
                // request over the local estimate: it already accounts for
                // media, the system prompt and tool schemas.
                let context_tokens = self
                    .context_usage_for_compaction(snapshot.text.len().div_ceil(4));
                let compacting = crate::compaction::is_overflow(context_tokens, self.context_limit);
                if compacting {
                    yield AgentEvent::Status { message: "Compacting context…".into() };
                }
                if self.compact_with_estimate(context_tokens).await? {
                    info!("History compacted.");
                    let summary = match self.memory.messages().last() {
                        Some(Message::Compaction { summary, .. }) => summary.clone(),
                        _ => String::new(),
                    };
                    yield AgentEvent::Compacted { summary };
                } else if compacting {
                    // A skipped attempt must not leave the busy indicator stale.
                    yield self.usage_event();
                }

                // Boundary for the context meter: the provider measures
                // exactly this prefix. Anything appended later (this
                // turn's output, tool results) is reported as an estimate.
                let memory_len_at_request = self.memory.messages().len();
                let request_inference_tokens = snapshot.text.len().div_ceil(4);
                let mut messages =
                    prepare_provider_messages(self.memory.messages(), &self.system_prompt);
                // One snapshot per request. It is transient: it never enters
                // memory, and its metadata is pinned to every tool call the
                // request produces so an action cannot drift to newer state.
                let request_scoped_context = !snapshot.text.trim().is_empty();
                let inference_metadata = snapshot.metadata;
                if request_scoped_context {
                    attach_inference_context(&mut messages, &snapshot.text);
                }
                trace!("LLM request messages: {:?}", messages);
                let tools_clone = self.tools.clone();

                // Interleave provider retry notices with the awaited stream
                // setup. The channel closes only when the sink is replaced
                // or the ask ends; `status_open` prevents a closed channel
                // from busy-looping the select.
                let mut status_open = true;
                let mut partial: Option<AggregatedResponse> = None;
                let mut continuation_attempted = false;
                let finish_reason: Option<String>;
                let aggregated;
                loop {
                    let mut attempt_messages = messages.clone();
                    if let Some(prefix) = &partial {
                        let content = (!prefix.content.is_empty()).then(|| prefix.content.clone());
                        let reasoning =
                            (!prefix.reasoning.is_empty()).then(|| prefix.reasoning.clone());
                        attempt_messages.push(Message::Assistant {
                            replay: prefix.replay.clone(),
                            content,
                            reasoning,
                            tool_calls: None,
                        });
                        attempt_messages.push(Message::User {
                            content: vec![ContentPart::Text {
                                text: CONTINUATION_PROMPT.to_string(),
                            }],
                        });
                    }

                    let session_id = self.session_id.clone();
                    let mut request_context = ProviderRequestContext::for_session(&session_id);
                    request_context.request_scoped_context = request_scoped_context;
                    let stream_fut = self.llm.stream_response_with_context(
                        &attempt_messages,
                        tools_clone.as_slice(),
                        self.log.as_ref(),
                        &request_context,
                    );
                    tokio::pin!(stream_fut);
                    let stream_result: Option<Result<_, _>> = loop {
                        tokio::select! {
                            result = &mut stream_fut => break Some(result),
                            notice = status_rx.recv(), if status_open => {
                                match notice {
                                    Some(notice) => {
                                        yield AgentEvent::Retrying {
                                            kind: notice.kind,
                                            message: notice.message,
                                            attempt: notice.attempt,
                                            delay_secs: notice.delay.as_secs(),
                                        };
                                    }
                                    None => status_open = false,
                                }
                            }
                        }
                    };
                    let mut stream = match stream_result
                        .expect("select loop only exits by breaking with a result")
                    {
                        Ok(stream) => stream,
                        Err(error) => {
                            let had_partial = partial.is_some();
                            if let Some(prefix) = partial.take() {
                                persist_interrupted_partial(&mut *self.memory, &prefix).await;
                            }
                            if let Some(mut interruption) = error
                                .downcast_ref::<StreamInterruption>()
                                .cloned()
                            {
                                if had_partial {
                                    interruption.continuation = ContinuationState::Exhausted;
                                }
                                Err::<(), anyhow::Error>(anyhow::Error::new(interruption))?;
                                unreachable!();
                            }
                            Err::<(), anyhow::Error>(anyhow::anyhow!(error))?;
                            unreachable!();
                        }
                    };

                    let mut attempt_aggregator = LlmResponseAggregator::new();
                    let mut attempt_finish_reason: Option<String> = None;
                    let mut interrupted: Option<Box<dyn Error + Send + Sync>> = None;
                    // Retry backoff also fires while the stream is being polled:
                    // the Responses/Anthropic streams are lazy (the HTTP request
                    // runs on first poll), and mid-stream restarts sleep inside
                    // the stream too. Keep draining the status channel alongside
                    // the events, so a retry wait shows up in the UI instead of
                    // looking like a silent hang. The loop tracks the stream
                    // only: the channel outlives the ask (the sink is replaced
                    // by the next ask), so it never signals closure here.
                    let mut stream_open = true;
                    while stream_open {
                        let event_result = tokio::select! {
                            event_result = stream.next(), if stream_open => match event_result {
                                Some(event_result) => event_result,
                                None => {
                                    stream_open = false;
                                    continue;
                                }
                            },
                            notice = status_rx.recv(), if status_open => {
                                match notice {
                                    Some(notice) => {
                                        yield AgentEvent::Retrying {
                                            kind: notice.kind,
                                            message: notice.message,
                                            attempt: notice.attempt,
                                            delay_secs: notice.delay.as_secs(),
                                        };
                                        continue;
                                    }
                                    None => {
                                        status_open = false;
                                        continue;
                                    }
                                }
                            }
                        };
                        let event = match event_result {
                            Ok(event) => event,
                            Err(error) => {
                                interrupted = Some(error);
                                break;
                            }
                        };
                        match &event {
                            ProviderEvent::Finish { reason } => {
                                attempt_finish_reason = reason.clone()
                            }
                            ProviderEvent::Usage { usage } => {
                                self.provider_usage.add(usage);
                                // Anchor the context meter to this prompt and
                                // persist it. The writes borrow only the state
                                // handle: the provider stream still holds a
                                // borrow of `self.llm` for the whole turn.
                                let measurement = PromptMeasurement {
                                    usage: *usage,
                                    message_count: memory_len_at_request,
                                    inference_tokens: request_inference_tokens,
                                };
                                self.last_request = Some(measurement);
                                let session_state = self.session_state.clone();
                                let session_id = self.session_id.clone();
                                if let Err(error) = session_state
                                    .write(
                                        &session_id,
                                        PROMPT_MEASUREMENT_KEY,
                                        &Some(measurement),
                                    )
                                    .await
                                {
                                    warn!("Failed to persist the context measurement: {error}");
                                }
                            }
                            _ => {}
                        }
                        if let Some(agent_event) = attempt_aggregator.process_event(event) {
                            yield agent_event;
                        }
                    }
                    drop(stream);

                    let parts = attempt_aggregator.take_parts();
                    let combined = merge_continuation(partial.take(), parts);
                    if let Some(error) = interrupted {
                        if let Some(mut interruption) =
                            error.downcast_ref::<StreamInterruption>().cloned()
                        {
                            let tool_partial = combined.saw_tool_call
                                || !combined.tool_calls.is_empty();
                            if interruption.phase == StreamPhase::AfterOutput
                                && !tool_partial
                                && !continuation_attempted
                            {
                                continuation_attempted = true;
                                yield AgentEvent::Status {
                                    message: "Provider stream interrupted after partial output; \
                                              continuing the response once."
                                        .to_string(),
                                };
                                partial = Some(combined);
                                continue;
                            }
                            interruption.continuation = if tool_partial {
                                ContinuationState::Unsupported
                            } else if continuation_attempted {
                                ContinuationState::Exhausted
                            } else {
                                ContinuationState::NotAttempted
                            };
                            if tool_partial {
                                interruption.retryable = false;
                            }
                            persist_interrupted_partial(&mut *self.memory, &combined).await;
                            Err::<(), anyhow::Error>(anyhow::Error::new(interruption))?;
                            unreachable!();
                        }
                        persist_interrupted_partial(&mut *self.memory, &combined).await;
                        Err::<(), anyhow::Error>(anyhow::anyhow!(error))?;
                        unreachable!();
                    }
                    finish_reason = attempt_finish_reason;
                    aggregated = combined;
                    break;
                }
                let content = aggregated.content;
                let reasoning = aggregated.reasoning;
                let tool_calls = aggregated.tool_calls;
                let replay = aggregated.replay;

                // Reasoning models spend thinking tokens from the same
                // `max_tokens` budget; when it runs out the turn can end with
                // no text and no tool calls, which looks like a silent hang
                // in the UI. Surface the truncation instead of hiding it.
                if matches!(
                    finish_reason.as_deref(),
                    Some("max_tokens") | Some("length")
                ) {
                    warn!("LLM turn ended truncated (stop_reason: max_tokens)");
                    yield AgentEvent::Error {
                        error: "the model hit its output token limit (max_tokens); this reply \
                                may be truncated or empty — raise `max_tokens` in the config file"
                            .to_string(),
                    };
                }

                self.memory.add_message(Message::Assistant {
                    replay,
                    content: if content.is_empty() { None } else { Some(content.clone()) },
                    reasoning: if reasoning.is_empty() { None } else { Some(reasoning) },
                    tool_calls: if tool_calls.is_empty() { None } else { Some(tool_calls.clone()) },
                }).await;

                let steering_pending = tool_calls.is_empty()
                    && (inbox.is_pending()
                        || (self.max_turns.is_none_or(|max| turn < max)
                            && !self.lookup_durable(&inbox, "steer", 1).await?.is_empty()));
                let turn_disposition = classify_turn(&tool_calls, steering_pending);
                if turn_disposition != TurnDisposition::Tools {
                    // A steer arriving while the model streams its final
                    // answer must still be answered in this run: continue
                    // instead of finishing. `max_turns` still bounds this.
                    if turn_disposition == TurnDisposition::Steered {
                        continue;
                    }
                    // Report the running context estimate at the turn boundary
                    // (frontends update the usage gauge from these events).
                    yield self.usage_event();
                    yield AgentEvent::Finish { response: content };
                    break;
                }

                info!("Agent requested {} tool calls", tool_calls.len());
                let batch = self.active_batch.insert(ToolBatch::new(tool_calls));
                {
                    let events = batch.run(&mut *self.memory, &mut doom_loop, ToolExecution {
                        tools: &self.tools,
                        policy: &self.tool_policy,
                        session_id: &self.session_id,
                        session_state: &self.session_state,
                        abort: self.tool_abort.as_ref(),
                        truncation: &self.truncation,
                        inbox: &inbox,
                        working_directory: self.working_directory.as_deref(),
                        metadata: &inference_metadata,
                        filesystem_scope: self.filesystem_scope.as_ref(),
                        process_environment: self.process_environment.as_ref(),
                    });
                    futures::pin_mut!(events);
                    while let Some(event) = events.next().await {
                        yield event;
                    }
                }
                let stopped = batch.stopped();
                self.active_batch = None;
                if stopped { return; }

                // Report usage AFTER the tool results are in history: the
                // next LLM request will carry them, and emitting before would
                // under-report the context by the tool output size.
                yield self.usage_event();
            }
        }
    }

    /// Repairs original call slots after the ask future is dropped.
    pub async fn repair_interrupted_tools(&mut self) -> bool {
        let Some(batch) = self
            .active_batch
            .take()
            .or_else(|| ToolBatch::restore(self.memory.messages()))
        else {
            return false;
        };
        batch.repair(&mut *self.memory).await;
        true
    }

    /// The conversation's context-window usage, and whether it is anchored
    /// to a provider-reported prompt size.
    ///
    /// With an anchor the figure is the measured prompt plus a local
    /// estimate of the messages appended since that request. Without one it
    /// is the same local estimate compaction acts on. The anchor lags by at
    /// most one request: the provider can only report a prompt it has seen.
    pub fn context_usage(&self) -> (usize, bool) {
        let messages = self.memory.messages();
        match &self.last_request {
            Some(measurement) if measurement.message_count <= messages.len() => {
                let delta =
                    crate::compaction::active_context(&messages[measurement.message_count..])
                        .estimate_tokens();
                let measured = usize::try_from(measurement.usage.prompt_tokens())
                    .unwrap_or(usize::MAX)
                    .saturating_add(delta);
                (measured, true)
            }
            _ => (
                crate::compaction::active_context(messages).estimate_tokens(),
                false,
            ),
        }
    }

    /// The figure compaction acts on: the provider-measured prompt of the
    /// last request (minus the inference context then attached) plus the
    /// estimate of everything appended since and the inference context of
    /// the request about to be sent. Without a measurement it is the local
    /// estimate plus that inference context.
    ///
    /// Unlike [`Agent::context_usage`], this includes the system prompt and
    /// tool schemas the provider bills for, so compaction can fire earlier
    /// than the meter suggests.
    pub(crate) fn context_usage_for_compaction(&self, inference_tokens: usize) -> usize {
        let messages = self.memory.messages();
        match &self.last_request {
            Some(measurement) if measurement.message_count <= messages.len() => {
                let delta =
                    crate::compaction::active_context(&messages[measurement.message_count..])
                        .estimate_tokens();
                usize::try_from(measurement.usage.prompt_tokens())
                    .unwrap_or(usize::MAX)
                    .saturating_sub(measurement.inference_tokens)
                    .saturating_add(delta)
                    .saturating_add(inference_tokens)
            }
            _ => crate::compaction::active_context(messages)
                .estimate_tokens()
                .saturating_add(inference_tokens),
        }
    }

    /// Builds the context-usage event from [`Agent::context_usage`] plus the
    /// provider-reported token accounting for the whole session.
    fn usage_event(&self) -> AgentEvent {
        let (used_tokens, measured) = self.context_usage();
        AgentEvent::Usage {
            used_tokens: used_tokens as u64,
            context_limit: self.context_limit as u64,
            provider: Some(self.provider_usage),
            measured,
        }
    }

    /// Restores the context meter's anchor persisted by a previous process.
    ///
    /// The anchor names a prefix of the restored history. A stored boundary
    /// past the end of that history means the conversation was compacted or
    /// reverted after the measurement; the anchor is then discarded and the
    /// meter falls back to the local estimate.
    pub async fn restore_prompt_measurement(&mut self) {
        match self
            .session_state
            .read::<Option<PromptMeasurement>>(&self.session_id, PROMPT_MEASUREMENT_KEY)
            .await
        {
            Ok(Some(Some(measurement)))
                if measurement.message_count <= self.memory.messages().len() =>
            {
                self.last_request = Some(measurement);
            }
            Ok(_) => {}
            Err(error) => warn!("Failed to restore the context measurement: {error}"),
        }
    }

    /// Drops the context meter's anchor: the history it measured was
    /// rewritten (compaction, revert), so the measured prefix is gone.
    pub async fn forget_prompt_measurement(&mut self) {
        self.last_request = None;
        if let Err(error) = self
            .session_state
            .write(
                &self.session_id,
                PROMPT_MEASUREMENT_KEY,
                &Option::<PromptMeasurement>::None,
            )
            .await
        {
            warn!("Failed to clear the context measurement: {error}");
        }
    }

    /// Provider-reported token usage accumulated across the whole session
    /// (every completed LLM request, including compaction requests). All
    /// zeros until the provider reports usage.
    pub fn provider_usage(&self) -> TokenUsage {
        self.provider_usage
    }

    /// The per-session state store backing this agent's tools.
    pub fn session_state(&self) -> &SessionState {
        &self.session_state
    }

    /// Drains queued steering messages into conversation history as user
    /// messages, applying the same reminder treatment as an ordinary prompt.
    async fn ingest_steered(&mut self, inbox: &Steering) -> Result<Vec<AgentEvent>> {
        let messages = inbox.drain_messages();
        let mut events = Vec::new();
        // Steered user messages advance the cadence once per drain; a due
        // reminder attaches to the last of them before it is stored.
        let last_user = messages.iter().rposition(|message| {
            matches!(
                message,
                InboxMessage::User(_) | InboxMessage::Tracked { user: true, .. }
            )
        });
        if last_user.is_some() {
            self.reminder.on_user_turn();
        }
        for (index, message) in messages.into_iter().enumerate() {
            match message {
                InboxMessage::User(text) => {
                    let mut user = Message::User {
                        content: vec![ContentPart::Text { text: text.clone() }],
                    };
                    if Some(index) == last_user {
                        self.reminder.apply_to(&mut user);
                    }
                    self.memory.add_message(user).await;
                    events.push(AgentEvent::Steered { text });
                }
                InboxMessage::Background(notification) => {
                    let message = notification.text();
                    self.memory
                        .add_message(Message::User {
                            content: vec![ContentPart::Text {
                                text: message.clone(),
                            }],
                        })
                        .await;
                    events.push(AgentEvent::Steered { text: message });
                }
                InboxMessage::Tracked { id, text, user } => {
                    let mut message = Message::User {
                        content: vec![ContentPart::Text { text: text.clone() }],
                    };
                    if user && Some(index) == last_user {
                        self.reminder.apply_to(&mut message);
                    }
                    self.memory
                        .try_add_message(message)
                        .await
                        .map_err(|error| {
                            inbox.pause();
                            anyhow::anyhow!(
                                "input_delivery_failed: {}",
                                crate::redaction::redact_text(&error.to_string())
                            )
                        })?;
                    inbox.acknowledge_delivery(id.clone());
                    events.push(AgentEvent::DeliveryConsumed { id });
                    events.push(AgentEvent::Steered { text });
                }
            }
        }
        Ok(events)
    }

    async fn lookup_durable(
        &self,
        inbox: &Steering,
        delivery: &str,
        limit: i64,
    ) -> Result<Vec<(String, String)>> {
        if !inbox.durable_ready() {
            return Ok(Vec::new());
        }
        let prompts = self
            .memory
            .pending_prompts(delivery, limit)
            .await
            .map_err(|error| Self::durable_delivery_failed(inbox, error))?;
        Ok(if inbox.durable_ready() {
            prompts
        } else {
            Vec::new()
        })
    }

    async fn ingest_durable(
        &mut self,
        inbox: &Steering,
        delivery: &str,
        limit: i64,
    ) -> Result<Vec<AgentEvent>> {
        let mut events = Vec::new();
        for (id, text) in self.lookup_durable(inbox, delivery, limit).await? {
            if !inbox.begin_durable_promotion() {
                break;
            }
            let mut reminder = self.reminder.clone();
            reminder.on_user_turn();
            let mut message = Message::User {
                content: vec![ContentPart::Text { text: text.clone() }],
            };
            reminder.apply_to(&mut message);
            if self
                .memory
                .promote_prompt(&id, message)
                .await
                .map_err(|error| Self::durable_delivery_failed(inbox, error))?
            {
                self.reminder = reminder;
                events.push(AgentEvent::Steered { text });
            }
        }
        Ok(events)
    }

    fn durable_delivery_failed(inbox: &Steering, error: anyhow::Error) -> anyhow::Error {
        inbox.pause();
        anyhow::anyhow!(
            "input_delivery_failed: {}",
            crate::redaction::redact_text(&error.to_string())
        )
    }

    /// The tools this agent can call.
    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    /// The installed system prompt.
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// The installed filesystem scope, when the profile is confined.
    pub fn filesystem_scope(&self) -> Option<&Arc<FilesystemScope>> {
        self.filesystem_scope.as_ref()
    }

    /// The installed process environment, when the profile has one.
    pub fn process_environment(&self) -> Option<&Arc<ProcessEnvironment>> {
        self.process_environment.as_ref()
    }

    /// The truncation service used for oversized tool output.
    pub fn truncation(&self) -> &TruncationService {
        &self.truncation
    }

    /// Extracts an immutable template from this agent for spawning clones.
    ///
    /// The template captures everything that does not change per
    /// conversation — provider, tools, prompts, limits — so new agents can
    /// be created by supplying only the per-session pieces (memory, session
    /// id, reminder) via [`AgentTemplate::spawn`]. This avoids rebuilding
    /// tool registries when repeatedly spawning the same profile.
    pub fn template(&self) -> AgentTemplate {
        AgentTemplate {
            llm: Arc::clone(&self.llm),
            tools: Arc::clone(&self.tools),
            system_prompt: self.system_prompt.clone(),
            tool_policy: self.tool_policy.clone(),
            max_turns: self.max_turns,
            context_limit: self.context_limit,
            truncation: self.truncation.clone(),
            log: self.log.clone(),
            session_state: self.session_state.clone(),
            working_directory: self.working_directory.clone(),
            filesystem_scope: self.filesystem_scope.clone(),
            process_environment: self.process_environment.clone(),
        }
    }
}

/// Immutable, cloneable agent configuration extracted via
/// [`Agent::template`].
///
/// A template holds everything that is shared across conversations; the
/// per-session state (memory, session id, reminder, usage counter) is
/// supplied fresh on [`AgentTemplate::spawn`].
#[derive(Clone)]
pub struct AgentTemplate {
    llm: Arc<dyn LlmProvider>,
    tools: Arc<Vec<Arc<dyn Tool>>>,
    system_prompt: String,
    tool_policy: ToolPolicy,
    max_turns: Option<usize>,
    context_limit: usize,
    truncation: TruncationService,
    log: Option<RequestLog>,
    session_state: SessionState,
    working_directory: Option<PathBuf>,
    filesystem_scope: Option<Arc<FilesystemScope>>,
    process_environment: Option<Arc<ProcessEnvironment>>,
}

impl AgentTemplate {
    /// The tools spawned agents can call.
    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    /// The system prompt spawned agents run with.
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Replaces the LLM provider used by spawned agents.
    pub fn with_llm(mut self, llm: Arc<dyn LlmProvider>) -> Self {
        self.llm = llm;
        self
    }

    /// Replaces the tool set of spawned agents.
    pub fn with_tools(mut self, tools: Vec<Arc<dyn Tool>>) -> Self {
        self.tools = Arc::new(tools);
        self
    }

    /// Replaces the system prompt of spawned agents.
    pub fn with_system_prompt(mut self, system_prompt: impl Into<String>) -> Self {
        self.system_prompt = system_prompt.into();
        self
    }

    /// Replaces the tool execution policy of spawned agents.
    pub fn with_tool_policy(mut self, tool_policy: ToolPolicy) -> Self {
        self.tool_policy = tool_policy;
        self
    }

    /// The tool execution policy spawned agents run with.
    pub fn tool_policy(&self) -> &ToolPolicy {
        &self.tool_policy
    }

    /// Replaces the context limit of spawned agents.
    pub fn with_context_limit(mut self, context_limit: usize) -> Self {
        self.context_limit = context_limit;
        self
    }

    /// Replaces the per-session state store of spawned agents.
    pub fn with_session_state(mut self, session_state: SessionState) -> Self {
        self.session_state = session_state;
        self
    }

    /// Creates a new agent from this template with the given per-session
    /// state. The usage counter starts at zero and the reminder is supplied
    /// by the caller (fresh sessions pass [`Reminder::default`]).
    pub fn spawn(
        self,
        session_id: impl Into<String>,
        memory: Box<dyn Memory>,
        reminder: Reminder,
    ) -> Agent {
        Agent {
            llm: self.llm,
            tools: self.tools,
            system_prompt: self.system_prompt,
            tool_policy: self.tool_policy,
            max_turns: self.max_turns,
            memory,
            context_limit: self.context_limit,
            truncation: self.truncation,
            session_id: session_id.into(),
            log: self.log,
            session_state: self.session_state,
            provider_usage: TokenUsage::default(),
            last_request: None,
            reminder,
            working_directory: self.working_directory,
            filesystem_scope: self.filesystem_scope,
            process_environment: self.process_environment,
            inference_context: None,
            tool_abort: None,
            active_batch: None,
        }
    }
}

#[async_trait]
impl ToolRegistry for Agent {
    async fn execute(
        &self,
        name: &str,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
        self.tool_policy
            .check(name)
            .map_err(|reason| -> Box<dyn Error + Send + Sync> { reason.into() })?;
        let tool = self.tools.iter().find(|t| t.name() == name);
        let mut context = ctx.clone();
        if self.filesystem_scope.is_some() {
            context.filesystem_scope = self.filesystem_scope.clone();
            context.working_directory = self.working_directory.clone();
            // A caller-supplied launcher cannot bypass this agent's scope.
            context.process_environment = self.process_environment.clone();
        }
        match tool {
            Some(t) => t.execute(args, &context).await,
            None => Err(format!("Tool not found: {}", name).into()),
        }
    }

    fn list_tools(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.name().to_string()).collect()
    }
}

impl AgentBuilder {
    /// Sets the LLM provider for the agent.
    ///
    /// This is a required field - the builder will fail if no LLM provider is set.
    pub fn llm(mut self, llm: Arc<dyn LlmProvider>) -> Self {
        self.llm = Some(llm);
        self
    }

    /// Sets the tools available to the agent.
    ///
    /// Tools are the functions the agent can call during conversation.
    pub fn with_tools(mut self, tools: Vec<Arc<dyn Tool>>) -> Self {
        self.tools = Arc::new(tools);
        self
    }

    /// Sets the system prompt for the agent.
    ///
    /// The system prompt is used to configure agent behavior and is typically
    /// the first message in the conversation.
    pub fn system_prompt(mut self, prompt: &str) -> Self {
        self.system_prompt = prompt.to_string();
        self
    }

    /// Configure mode reminders for a newly created agent.
    pub fn with_reminder(mut self, reminder: Reminder) -> Self {
        self.reminder = reminder;
        self
    }

    /// Configure which advertised tools may not execute.
    ///
    /// Denied tools stay in the tool list — so request prefixes remain stable
    /// across modes — but calls to them fail with the policy's message.
    /// Defaults to [`ToolPolicy::allow_all`].
    pub fn with_tool_policy(mut self, tool_policy: ToolPolicy) -> Self {
        self.tool_policy = tool_policy;
        self
    }

    /// Sets the maximum number of conversation turns.
    ///
    /// A turn consists of a user message, LLM response, and any tool executions.
    /// If set, the agent will force a final response after this many turns.
    pub fn max_turns(mut self, max_turns: Option<usize>) -> Self {
        self.max_turns = max_turns;
        self
    }

    /// Sets the context limit in tokens.
    ///
    /// This determines when the agent should compact or prune conversation history.
    /// Defaults to 128,000 tokens.
    pub fn context_limit(mut self, limit: usize) -> Self {
        self.context_limit = limit;
        self
    }

    /// Sets the memory store for conversation history.
    ///
    /// Defaults to an in-memory `Vec<Message>` if not specified.
    pub fn memory(mut self, memory: Box<dyn Memory>) -> Self {
        self.memory = Some(memory);
        self
    }

    /// Supplies a bounded work-state projection for every model request.
    ///
    /// The text is transient (never stored in memory) and its metadata is
    /// copied into the tool contexts of the same request, so a decision can be
    /// pinned to the snapshot it saw.
    pub fn with_inference_context(
        mut self,
        source: Arc<dyn crate::traits::InferenceContextSource>,
    ) -> Self {
        self.inference_context = Some(source);
        self
    }

    /// Sets the request log used to record every LLM request.
    ///
    /// When set, each request sent to the LLM provider is recorded as one JSONL
    /// line: `{"timestamp": "...", "request": {...wire request...}}`. The log
    /// handle can be shared with other agents (`RequestLog` is an `Arc`).
    pub fn with_log(mut self, log: RequestLog) -> Self {
        self.log = Some(log);
        self
    }

    /// Sets the per-session state store handed to tools on every
    /// [`ToolContext`]. Defaults to a fresh in-memory store.
    pub fn with_session_state(mut self, session_state: SessionState) -> Self {
        self.session_state = Some(session_state);
        self
    }

    /// Sets the session id surfaced to tools via [`ToolContext`].
    ///
    /// When the agent backs a durable conversation, this should be the same
    /// id the memory store is keyed by, so tools observe the real
    /// conversation identity. Defaults to a fresh UUID.
    pub fn session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Sets the filesystem root handed to path-sensitive tools.
    pub fn working_directory(mut self, working_directory: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(working_directory.into());
        self
    }

    /// Bind immutable host authority; changing cwd or metadata cannot widen it.
    pub fn with_filesystem_scope(mut self, scope: Arc<FilesystemScope>) -> Self {
        self.filesystem_scope = Some(scope);
        self
    }

    pub fn with_process_environment(mut self, environment: Arc<ProcessEnvironment>) -> Self {
        self.process_environment = Some(environment);
        self
    }

    /// Builds the `Agent` instance.
    ///
    /// # Errors
    ///
    /// Returns an error if no LLM provider was set.
    pub fn build(self) -> Result<Agent> {
        let llm = self.llm.context("LLM provider is required")?;
        if let Some(environment) = &self.process_environment {
            anyhow::ensure!(
                self.filesystem_scope.as_ref().map(|scope| scope.id())
                    == Some(environment.filesystem_scope_id),
                "Process environment must match the agent filesystem scope"
            );
        }

        let tools = Arc::new((*self.tools).clone());
        // A confined `read_file`/`grep` can only reach spooled output inside
        // its working directory; a process-cwd path is otherwise unreachable.
        let mut truncation = self
            .working_directory
            .as_ref()
            .map_or_else(TruncationService::new, |dir| {
                TruncationService::new().with_dir(dir.join(".gewu-truncation"))
            });
        if let Some(scope) = &self.filesystem_scope {
            anyhow::ensure!(
                self.working_directory.is_some(),
                "Scoped agents require an explicit working directory"
            );
            truncation = truncation.with_filesystem_scope(scope.clone());
        }

        let agent = Agent {
            llm,
            tools,
            system_prompt: self.system_prompt.clone(),
            max_turns: self.max_turns,
            memory: self.memory.unwrap_or_else(|| Box::new(Vec::new())),
            context_limit: self.context_limit,
            truncation,
            session_id: self
                .session_id
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            log: self.log,
            provider_usage: TokenUsage::default(),
            last_request: None,
            reminder: self.reminder,
            tool_policy: self.tool_policy,
            session_state: self.session_state.unwrap_or_else(SessionState::in_memory),
            working_directory: self.working_directory,
            filesystem_scope: self.filesystem_scope,
            process_environment: self.process_environment,
            inference_context: self.inference_context,
            tool_abort: None,
            active_batch: None,
        };
        Ok(agent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ProviderEvent;
    use futures::stream::BoxStream;
    use serde_json::Value;
    use std::io::Write;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Records written bytes in a shared buffer for assertions.
    #[derive(Clone, Default)]
    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl SharedBuffer {
        /// Returns a shareable request-log handle over this buffer.
        fn handle(&self) -> RequestLog {
            Arc::new(Mutex::new(Box::new(self.clone())))
        }

        fn contents(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A writer that always fails, for best-effort logging tests.
    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("write failed"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("flush failed"))
        }
    }

    /// Builds a canned wire request and streams canned responses.
    struct MockProvider {
        responses: Vec<Vec<ProviderEvent>>,
        call: AtomicUsize,
        /// When set, the error text reported through the registered status
        /// sink on every `send`, simulating provider-side retry reporting.
        status_message: Option<String>,
        /// When set, the error text reported through the registered status
        /// sink by the returned *stream* before its first event, simulating
        /// a lazy request or a mid-stream restart reporting a retry wait.
        stream_status: Option<String>,
        status_sink: std::sync::Mutex<Option<crate::traits::StatusSink>>,
        /// When set, the stream yields one event then a mid-stream error.
        fail_stream: bool,
        /// Per-attempt terminal stream interruption, appended after the
        /// response's normal events.
        interruptions: std::sync::Mutex<Vec<Option<StreamInterruption>>>,
        /// Every request `build` produced, for wire-shape assertions.
        captured_requests: std::sync::Mutex<Vec<Value>>,
    }

    impl MockProvider {
        fn new(responses: Vec<Vec<ProviderEvent>>) -> Self {
            Self {
                responses,
                call: AtomicUsize::new(0),
                status_message: None,
                stream_status: None,
                status_sink: std::sync::Mutex::new(None),
                fail_stream: false,
                interruptions: std::sync::Mutex::new(Vec::new()),
                captured_requests: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn with_interruptions(mut self, interruptions: Vec<Option<StreamInterruption>>) -> Self {
            self.interruptions = std::sync::Mutex::new(interruptions);
            self
        }

        fn single_content(delta: &str) -> Self {
            Self::new(vec![vec![
                ProviderEvent::ContentDelta {
                    delta: delta.to_string(),
                },
                ProviderEvent::Finish { reason: None },
            ]])
        }

        /// Content response preceded by a retry notice sent through the
        /// registered sink (as a retrying provider would report).
        fn content_with_status(delta: &str, error: &str) -> Self {
            let mut provider = Self::single_content(delta);
            provider.status_message = Some(error.to_string());
            provider
        }

        /// Content response whose *stream* reports a retry notice through
        /// the registered sink before its first event — how the lazy
        /// Responses/Anthropic streams surface a retrying request.
        fn content_with_stream_status(delta: &str, error: &str) -> Self {
            let mut provider = Self::single_content(delta);
            provider.stream_status = Some(error.to_string());
            provider
        }
    }

    /// Base64 PNG carrying only an IHDR chunk: enough for header-based
    /// dimension parsing, small enough to embed in assertions.
    fn png_base64(width: u32, height: u32) -> String {
        use base64::Engine as _;
        let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// The retry notice a mock provider reports: first attempt, fixed 4s
    /// wait, carrying `message` as the failure text.
    fn mock_notice(message: &str) -> crate::traits::RetryNotice {
        crate::traits::RetryNotice {
            kind: crate::types::RetryKind::Status(502),
            message: message.to_string(),
            attempt: 1,
            delay: std::time::Duration::from_secs(4),
        }
    }

    #[async_trait]
    impl LlmProvider for MockProvider {
        fn build(
            &self,
            messages: &[Message],
            tools: &[Arc<dyn Tool>],
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            // Record the full built request so tests can assert on what the
            // wire would have carried.
            self.captured_requests
                .lock()
                .unwrap()
                .push(serde_json::json!({
                    "model": "mock",
                    "messages": messages,
                    "tools": tools.len(),
                }));
            Ok(serde_json::json!({
                "model": "mock",
                "messages": messages.len(),
                "tools": tools.len(),
            }))
        }

        fn set_status_sink(&self, sink: Option<crate::traits::StatusSink>) {
            *self.status_sink.lock().unwrap() = sink;
        }

        async fn send<'a>(
            &'a self,
            _request: Value,
        ) -> Result<
            BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
            Box<dyn Error + Send + Sync>,
        > {
            if let Some(message) = &self.status_message {
                // Snapshot the sink (no guard across await) and report it
                // while the send is still pending, as a real provider does
                // during backoff waits: the notice is sent, then the future
                // stays pending, so the agent's select observes it.
                let sink = self.status_sink.lock().unwrap().clone();
                if let Some(sink) = sink {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    sink(mock_notice(message));
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
            let index = self.call.fetch_add(1, Ordering::SeqCst);
            if self.fail_stream {
                // One event, then a mid-stream failure (e.g. a dropped
                // connection): exercises the response log's error path.
                let events: Vec<Result<ProviderEvent, Box<dyn Error + Send + Sync>>> = vec![
                    Ok(ProviderEvent::ContentDelta {
                        delta: "partial".to_string(),
                    }),
                    Err("stream dropped".into()),
                ];
                return Ok(Box::pin(futures::stream::iter(events)));
            }
            let events = self.responses.get(index).cloned().unwrap_or_default();
            let interruption = self
                .interruptions
                .lock()
                .unwrap()
                .get(index)
                .cloned()
                .flatten();
            let mut items: Vec<Result<ProviderEvent, Box<dyn Error + Send + Sync>>> =
                events.into_iter().map(Ok).collect();
            if let Some(interruption) = interruption {
                items.push(Err(Box::new(interruption)));
            }
            let mut stream = futures::stream::iter(items).boxed();
            if let Some(message) = &self.stream_status {
                // Report the notice from inside the stream, as a provider
                // whose request/retry happens on first poll would: the sink
                // fires while the consumer waits for the first event.
                let sink = self.status_sink.lock().unwrap().clone();
                let message = message.clone();
                let prefix = futures::stream::once(async move {
                    if let Some(sink) = sink {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        sink(mock_notice(&message));
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                // The prefix only performs the sink call: it contributes
                // no events.
                .filter_map(|()| futures::future::ready(None));
                stream = prefix.chain(stream).boxed();
            }
            Ok(stream)
        }

        async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
            Ok(Vec::new())
        }
    }

    fn parse_log_entries(log: &str) -> Vec<serde_json::Value> {
        log.lines()
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str(line).expect("log line must be valid JSON"))
            .collect()
    }

    /// Wraps a `Vec<Message>` and records each message at `add_message` time,
    /// so tests can assert what a persistence backend actually received.
    #[derive(Default)]
    struct RecordingMemory {
        messages: Vec<Message>,
        added: Arc<Mutex<Vec<Message>>>,
    }

    #[async_trait]
    impl Memory for RecordingMemory {
        fn messages(&self) -> &[Message] {
            &self.messages
        }

        async fn add_message(&mut self, message: Message) {
            self.added.lock().unwrap().push(message.clone());
            self.messages.push(message);
        }

        async fn clear(&mut self) {
            self.messages.clear();
        }

        async fn replace(&mut self, messages: Vec<Message>) {
            self.messages = messages;
        }
    }

    #[test]
    fn truncated_output_spools_inside_the_agent_working_directory() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("gewu-truncation-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let agent = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("ok")))
            .working_directory(&dir)
            .build()?;
        let result = agent.truncation.truncate(&"x".repeat(60 * 1024));
        let path = result.output_path.expect("large output must be spooled");
        assert!(path.starts_with(&dir), "{}", path.display());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn reminders_are_applied_before_messages_are_stored() -> Result<()> {
        let added = Arc::new(Mutex::new(Vec::new()));
        let memory = RecordingMemory {
            messages: Vec::new(),
            added: added.clone(),
        };
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("ok")))
            .with_reminder(Reminder::switch("FULL MODE REMINDER", None))
            .memory(Box::new(memory))
            .build()?;
        for event in agent.ask("hello").collect::<Vec<_>>().await {
            event?;
        }
        let added = added.lock().unwrap();
        let user = added
            .iter()
            .find_map(|message| match message {
                Message::User { content } => Some(content),
                _ => None,
            })
            .expect("the user message must be stored");
        assert!(
            user.iter().any(|part| matches!(
                part,
                ContentPart::Reminder { text } if text == "FULL MODE REMINDER"
            )),
            "the backend stored an undecorated user message: {user:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn attachments_join_the_user_message() -> Result<()> {
        let added = Arc::new(Mutex::new(Vec::new()));
        let memory = RecordingMemory {
            messages: Vec::new(),
            added: added.clone(),
        };
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("ok")))
            .memory(Box::new(memory))
            .build()?;
        let media = vec![
            ContentPart::Image {
                data: "aGk=".into(),
                mime_type: "image/png".into(),
            },
            ContentPart::File {
                data: "aGk=".into(),
                mime_type: "application/pdf".into(),
            },
        ];
        for event in agent
            .ask_parts_with_inbox("describe this", media.clone(), Steering::new())
            .collect::<Vec<_>>()
            .await
        {
            event?;
        }
        let added = added.lock().unwrap();
        let user = added
            .iter()
            .find_map(|message| match message {
                Message::User { content } => Some(content),
                _ => None,
            })
            .expect("the user message must be stored");
        assert_eq!(
            user,
            &vec![
                ContentPart::Text {
                    text: "describe this".into()
                },
                media[0].clone(),
                media[1].clone(),
            ],
            "the prompt text must precede the media parts: {user:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn attachments_without_prompt_still_start_a_turn() -> Result<()> {
        let added = Arc::new(Mutex::new(Vec::new()));
        let memory = RecordingMemory {
            messages: Vec::new(),
            added: added.clone(),
        };
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("ok")))
            .memory(Box::new(memory))
            .build()?;
        for event in agent
            .ask_parts_with_inbox(
                "",
                vec![ContentPart::Image {
                    data: "aGk=".into(),
                    mime_type: "image/png".into(),
                }],
                Steering::new(),
            )
            .collect::<Vec<_>>()
            .await
        {
            event?;
        }
        let added = added.lock().unwrap();
        let user = added
            .iter()
            .find_map(|message| match message {
                Message::User { content } => Some(content),
                _ => None,
            })
            .expect("the user message must be stored");
        assert_eq!(user.len(), 1, "no empty text part is stored: {user:?}");
        assert!(matches!(&user[0], ContentPart::Image { .. }));
        Ok(())
    }

    #[tokio::test]
    async fn reminders_persist_in_history_across_requests() -> Result<()> {
        let response = vec![
            ProviderEvent::ContentDelta { delta: "ok".into() },
            ProviderEvent::Finish { reason: None },
        ];
        let provider = Arc::new(MockProvider::new(vec![response; 25]));
        let mut agent = Agent::builder()
            .llm(provider.clone())
            .with_reminder(Reminder::switch(
                "FULL MODE REMINDER",
                Some("SPARSE MODE REMINDER".into()),
            ))
            .build()?;
        for turn in 1..=25 {
            for event in agent.ask("hello").collect::<Vec<_>>().await {
                event?;
            }
            let requests = provider.captured_requests.lock().unwrap();
            let request = serde_json::to_string(requests.last().unwrap())?;
            // Reminders live in history: the switch reminder from turn 1 is
            // visible in every later request, and due heartbeats accumulate.
            let fulls = request.matches("FULL MODE REMINDER").count();
            let sparses = request.matches("SPARSE MODE REMINDER").count();
            assert_eq!(fulls, 1 + usize::from(turn % 25 == 0), "turn {turn}");
            assert_eq!(sparses, turn / 5 - turn / 25, "turn {turn}");
        }
        // And they are part of stored memory, not just the wire request.
        let memory = serde_json::to_string(agent.memory.messages())?;
        assert!(memory.contains("FULL MODE REMINDER"));
        assert!(memory.contains("SPARSE MODE REMINDER"));
        agent.set_profile(
            String::new(),
            Vec::new(),
            Reminder::default(),
            ToolPolicy::allow_all(),
        );
        Ok(())
    }

    /// The plan-mode regression: a reminder applied to history must still be
    /// visible in later LLM rounds of the same turn, not only the first.
    #[tokio::test]
    async fn reminder_survives_tool_rounds_within_one_turn() -> Result<()> {
        let tool_call = vec![
            ProviderEvent::ToolCallStart {
                id: "call_1".to_string(),
                name: "missing_tool".to_string(),
            },
            ProviderEvent::ToolCallDelta {
                id: "call_1".to_string(),
                delta: "{}".to_string(),
            },
            ProviderEvent::Finish {
                reason: Some("tool_calls".to_string()),
            },
        ];
        let final_response = vec![
            ProviderEvent::ContentDelta {
                delta: "done".into(),
            },
            ProviderEvent::Finish { reason: None },
        ];
        let provider = Arc::new(MockProvider::new(vec![tool_call, final_response]));
        let mut agent = Agent::builder()
            .llm(provider.clone())
            .with_reminder(Reminder::switch("FULL MODE REMINDER", None))
            .build()?;
        for event in agent.ask("hello").collect::<Vec<_>>().await {
            event?;
        }
        let requests = provider.captured_requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "one tool round plus the final response");
        for (round, request) in requests.iter().enumerate() {
            let request = serde_json::to_string(request)?;
            assert!(
                request.contains("FULL MODE REMINDER"),
                "round {round} lost the reminder"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_with_log_records_turn_requests() -> Result<()> {
        let buffer = SharedBuffer::default();
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("hi")))
            .with_log(buffer.handle())
            .build()?;

        let events = agent.ask("hello world").collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()));
        assert!(
            events
                .iter()
                .any(|e| matches!(e.as_ref().unwrap(), AgentEvent::Finish { .. }))
        );

        let entries = parse_log_entries(&buffer.contents());
        assert_eq!(entries.len(), 2, "request line + response line");
        assert_eq!(entries[0]["request"]["model"], "mock");
        assert!(entries[0]["timestamp"].is_string());
        let messages = entries[0]["request"]["messages"].as_u64().unwrap();
        assert_eq!(messages, 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_provider_retry_surfaces_as_retrying_event() -> Result<()> {
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::content_with_status(
                "hi",
                "rate limited",
            )))
            .build()?;

        let events = agent.ask("hello").collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()));

        let retrying = events.iter().find_map(|e| match e.as_ref().unwrap() {
            AgentEvent::Retrying {
                kind,
                message,
                attempt,
                delay_secs,
            } => Some((kind.clone(), message.clone(), *attempt, *delay_secs)),
            _ => None,
        });
        assert_eq!(
            retrying,
            Some((
                crate::types::RetryKind::Status(502),
                "rate limited".to_string(),
                1,
                4
            )),
            "provider retry must surface as an AgentEvent::Retrying"
        );
        // The notice precedes the streamed content (it is emitted during
        // stream setup, before the response stream is consumed).
        let retrying_pos = events
            .iter()
            .position(|e| matches!(e.as_ref().unwrap(), AgentEvent::Retrying { .. }))
            .unwrap();
        let content_pos = events
            .iter()
            .position(|e| matches!(e.as_ref().unwrap(), AgentEvent::ContentDelta { .. }))
            .unwrap();
        assert!(retrying_pos < content_pos);
        Ok(())
    }

    #[tokio::test]
    async fn test_stream_phase_retry_surfaces_as_retrying_event() -> Result<()> {
        // The Responses/Anthropic streams are lazy: their HTTP request (and
        // any retry wait) runs while the event stream is polled, not while
        // `stream_response` is awaited. The notice must still surface.
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::content_with_stream_status(
                "hi",
                "502 Bad Gateway",
            )))
            .build()?;

        let events = agent.ask("hello").collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()));

        let retrying_pos = events
            .iter()
            .position(|e| {
                matches!(
                    e.as_ref().unwrap(),
                    AgentEvent::Retrying { message, .. } if message == "502 Bad Gateway"
                )
            })
            .expect("a stream-phase retry must surface as AgentEvent::Retrying");
        let content_pos = events
            .iter()
            .position(|e| matches!(e.as_ref().unwrap(), AgentEvent::ContentDelta { .. }))
            .unwrap();
        assert!(retrying_pos < content_pos);
        Ok(())
    }

    #[tokio::test]
    async fn profile_switch_after_compaction_uses_current_prompt_and_reminder() -> Result<()> {
        let response = vec![
            ProviderEvent::ContentDelta {
                delta: "summary or answer".into(),
            },
            ProviderEvent::Finish {
                reason: Some("stop".into()),
            },
        ];
        let provider = Arc::new(MockProvider::new(vec![response; 3]));
        let mut agent = Agent::builder()
            .llm(provider.clone())
            .context_limit(20_100)
            .system_prompt("old profile")
            .build()?;
        let original = Message::User {
            content: vec![ContentPart::Text {
                text: "x".repeat(40_400),
            }],
        };
        agent.memory.add_message(original.clone()).await;
        {
            let events = agent.ask("continue");
            futures::pin_mut!(events);
            while let Some(event) = events.next().await {
                event?;
            }
        }
        assert!(
            agent
                .memory
                .messages()
                .iter()
                .any(|m| matches!(m, Message::Compaction { .. }))
        );
        let stored = agent.memory.messages().to_vec();
        agent.set_profile(
            "new profile".into(),
            vec![],
            Reminder::switch("NEW MODE REMINDER", None),
            ToolPolicy::allow_all(),
        );
        {
            let events = agent.ask("next step");
            futures::pin_mut!(events);
            while let Some(event) = events.next().await {
                event?;
            }
        }
        assert_eq!(&agent.memory.messages()[..stored.len()], stored);
        assert!(agent.memory.messages().contains(&original));
        let requests = provider.captured_requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "one summary, two normal requests");
        let final_request = &requests[2]["messages"];
        assert_eq!(final_request[0]["content"], "new profile");
        let serialized = serde_json::to_string(final_request)?;
        assert!(serialized.contains("NEW MODE REMINDER"));
        assert!(serialized.contains("<conversation-checkpoint>"));
        assert!(!serialized.contains("xxxx"));
        Ok(())
    }

    #[tokio::test]
    async fn repeated_compaction_preserves_transcript_and_folds_prior_context() -> Result<()> {
        let summary = || {
            vec![
                ProviderEvent::ContentDelta {
                    delta: "summary".into(),
                },
                ProviderEvent::Finish { reason: None },
            ]
        };
        let provider = Arc::new(MockProvider::new(vec![summary(), summary()]));
        let mut agent = Agent::builder()
            .llm(provider.clone())
            .context_limit(20_100)
            .build()?;
        let old = Message::User {
            content: vec![ContentPart::Text {
                text: "x".repeat(40_400),
            }],
        };
        agent.memory.add_message(old.clone()).await;
        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "prior tail".into(),
                }],
            })
            .await;
        assert!(agent.compact_if_needed().await?);
        assert!(
            !agent.compact_if_needed().await?,
            "archived history must not trigger another compaction"
        );
        agent.memory.add_message(old.clone()).await;
        assert!(agent.compact_if_needed().await?);
        assert_eq!(agent.memory.messages().len(), 5);
        assert_eq!(agent.memory.messages()[0], old);
        let requests = provider.captured_requests.lock().unwrap();
        let second = serde_json::to_string(&requests[1])?;
        assert!(second.contains("<prior-summary>"));
        assert!(second.contains("prior tail"));
        let context = crate::compaction::active_context(agent.memory.messages()).to_messages();
        assert_eq!(context.len(), 1);
        assert!(!serde_json::to_string(&context)?.contains("xxxx"));
        Ok(())
    }

    #[tokio::test]
    async fn empty_summary_does_not_add_a_checkpoint() -> Result<()> {
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("")))
            .context_limit(20_100)
            .build()?;
        let old = Message::User {
            content: vec![ContentPart::Text {
                text: "x".repeat(40_400),
            }],
        };
        agent.memory.add_message(old.clone()).await;
        assert!(agent.compact_if_needed().await.is_err());
        assert_eq!(agent.memory.messages(), &[old]);
        Ok(())
    }

    #[tokio::test]
    async fn test_with_log_records_compaction_requests() -> Result<()> {
        let buffer = SharedBuffer::default();
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("summary")))
            .context_limit(20_100)
            .with_log(buffer.handle())
            .build()?;

        // The reserved buffer is clamped to half the window, so
        // usable = 20_100 - 10_050 = 10_050 tokens; the history below is
        // ~10_150 tokens and overflows. The last message fits the kept tail
        // (8k tokens), so the big first message becomes the summarized head.
        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "x".repeat(40_400),
                }],
            })
            .await;
        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "continue".to_string(),
                }],
            })
            .await;

        let compacted = agent.compact_if_needed().await?;
        assert!(compacted);

        let entries = parse_log_entries(&buffer.contents());
        assert_eq!(
            entries.len(),
            2,
            "compaction logs its request and response too"
        );
        assert_eq!(entries[0]["request"]["model"], "mock");
        assert_eq!(entries[1]["response"]["outcome"], "ok");

        // Stored originals survive; only model context collapses.
        assert_eq!(
            agent.memory.messages().len(),
            3,
            "originals plus checkpoint"
        );
        let messages = crate::compaction::active_context(agent.memory.messages()).to_messages();
        assert_eq!(messages.len(), 1, "model receives only the checkpoint");
        let text = match &messages[0] {
            Message::User { content } => match &content[0] {
                ContentPart::Text { text } => text.clone(),
                _ => panic!("expected text checkpoint"),
            },
            _ => panic!("expected user checkpoint message"),
        };
        assert!(text.contains("<conversation-checkpoint>"), "{text}");
        assert!(text.contains("summary"), "{text}");
        assert!(text.contains("[User]: continue"), "{text}");
        assert!(
            !text.contains("xxxx"),
            "the summarized head must not appear in the checkpoint"
        );
        Ok(())
    }

    #[tokio::test]
    async fn compaction_truncates_tool_outputs_in_the_summary_view() -> Result<()> {
        let provider = Arc::new(MockProvider::single_content("summary"));
        let mut agent = Agent::builder()
            .llm(provider.clone())
            .context_limit(20_100)
            .build()?;

        // A huge tool output in old history: the summarizer must see it
        // truncated, not verbatim.
        agent
            .memory
            .add_message(Message::Tool {
                execution_link: None,
                invocation_id: None,
                tool_call_id: "c1".into(),
                tool_name: Some("read_file".into()),
                content: "y".repeat(80_000),
                media: vec![],
            })
            .await;
        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "continue".to_string(),
                }],
            })
            .await;

        assert!(agent.compact_if_needed().await?);

        // The summary request's transcript carries the truncated form.
        let requests = provider.captured_requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "one summary request");
        let serialized = serde_json::to_string(&requests[0])?;
        assert!(
            serialized.contains("[Tool result]:"),
            "summary input uses the transcript format: {serialized}"
        );
        assert!(
            serialized.contains("[truncated]"),
            "summary input must mark truncation"
        );
        let shown = serialized.matches("yyyy").count();
        assert!(
            shown < 3_000,
            "summary input must cap tool output at ~2k chars, saw {shown} y's"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_with_log_records_response_timing_and_usage() -> Result<()> {
        let buffer = SharedBuffer::default();
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::new(vec![vec![
                ProviderEvent::ContentDelta {
                    delta: "hi".to_string(),
                },
                ProviderEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: 100,
                        cached_tokens: 700,
                        cache_write_tokens: 0,
                        output_tokens: 20,
                        reasoning_tokens: 5,
                    },
                },
                ProviderEvent::Finish { reason: None },
            ]])))
            .with_log(buffer.handle())
            .build()?;

        let events = agent.ask("hello").collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()));

        let entries = parse_log_entries(&buffer.contents());
        assert_eq!(entries.len(), 2, "one request line + one response line");
        let id = entries[0]["id"].as_str().unwrap();
        assert_eq!(entries[1]["id"].as_str().unwrap(), id, "correlated by id");

        let response = &entries[1]["response"];
        assert_eq!(response["outcome"], "ok");
        assert!(response["ttft_ms"].is_u64());
        assert!(response["total_ms"].is_u64());
        assert_eq!(response["events"], 3);
        let usage = &response["usage"];
        assert_eq!(usage["cached_tokens"], 700);
        assert_eq!(usage["reasoning_tokens"], 5);
        assert_eq!(usage["output_tokens"], 20);
        Ok(())
    }

    #[tokio::test]
    async fn context_usage_anchors_on_the_provider_prompt_and_estimates_the_delta() -> Result<()> {
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::new(vec![vec![
                ProviderEvent::ContentDelta {
                    delta: "hello world, this is the reply text".to_string(),
                },
                ProviderEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: 100,
                        cached_tokens: 700,
                        output_tokens: 20,
                        ..TokenUsage::default()
                    },
                },
                ProviderEvent::Finish { reason: None },
            ]])))
            .build()?;

        // No provider report yet: the meter is a local estimate.
        assert_eq!(agent.context_usage(), (0, false));

        let events = agent.ask("hello").collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()));

        // Measured: the reported prompt plus an estimate of everything the
        // request did not see (here, the assistant reply appended after it).
        let messages = agent.memory.messages();
        assert_eq!(messages.len(), 2, "user prompt + assistant reply");
        let delta = crate::compaction::active_context(&messages[1..]).estimate_tokens();
        assert_eq!(agent.context_usage(), (800 + delta, true));

        // The usage event carries the same figure and the measured flag.
        let last = events
            .into_iter()
            .filter_map(|event| match event.ok()? {
                AgentEvent::Usage {
                    used_tokens,
                    measured,
                    ..
                } => Some((used_tokens, measured)),
                _ => None,
            })
            .next_back()
            .expect("a usage event");
        assert_eq!(last, ((800 + delta) as u64, true));
        Ok(())
    }

    #[tokio::test]
    async fn prompt_measurement_survives_a_restart() -> Result<()> {
        let state = SessionState::in_memory();
        let mut first = Agent::builder()
            .llm(Arc::new(MockProvider::new(vec![vec![
                ProviderEvent::ContentDelta {
                    delta: "reply".to_string(),
                },
                ProviderEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: 100,
                        cached_tokens: 700,
                        ..TokenUsage::default()
                    },
                },
                ProviderEvent::Finish { reason: None },
            ]])))
            .session_id("meter-persist")
            .with_session_state(state.clone())
            .build()?;
        let events = first.ask("hello").collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()));
        assert_eq!(first.memory.messages().len(), 2);

        // A fresh process: same session, same store, history reloaded with
        // the measured prefix. The anchor is restored, so the meter keeps
        // reporting a measured figure instead of falling back to an estimate.
        let mut resumed = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("unused")))
            .session_id("meter-persist")
            .with_session_state(state.clone())
            .memory(Box::new(vec![Message::User {
                content: vec![ContentPart::Text {
                    text: "hello".into(),
                }],
            }]))
            .build()?;
        resumed.restore_prompt_measurement().await;
        assert_eq!(resumed.context_usage(), (800, true));

        // Clearing the anchor is durable too: the next process must not
        // resurrect a measurement whose history was rewritten.
        resumed.forget_prompt_measurement().await;
        let mut after = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("unused")))
            .session_id("meter-persist")
            .with_session_state(state)
            .memory(Box::new(vec![Message::User {
                content: vec![ContentPart::Text {
                    text: "hello".into(),
                }],
            }]))
            .build()?;
        after.restore_prompt_measurement().await;
        assert!(!after.context_usage().1);

        // An anchor naming a prefix the restored history no longer has is
        // discarded (history was compacted or reverted after the request).
        let stale = SessionState::in_memory();
        stale
            .write::<Option<PromptMeasurement>>(
                "meter-stale",
                PROMPT_MEASUREMENT_KEY,
                &Some(PromptMeasurement {
                    usage: TokenUsage {
                        input_tokens: 500,
                        ..TokenUsage::default()
                    },
                    message_count: 5,
                    inference_tokens: 0,
                }),
            )
            .await?;
        let mut truncated = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("unused")))
            .session_id("meter-stale")
            .with_session_state(stale)
            .build()?;
        truncated.restore_prompt_measurement().await;
        assert_eq!(truncated.context_usage(), (0, false));
        Ok(())
    }

    #[tokio::test]
    async fn compaction_invalidates_the_measured_anchor() -> Result<()> {
        let provider = MockProvider::new(vec![vec![
            ProviderEvent::ContentDelta {
                delta: "summary".to_string(),
            },
            ProviderEvent::Finish { reason: None },
        ]]);
        let mut agent = Agent::builder()
            .llm(Arc::new(provider))
            .context_limit(20_100)
            .build()?;
        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "x".repeat(40_400),
                }],
            })
            .await;
        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "recent tail".into(),
                }],
            })
            .await;
        agent.last_request = Some(PromptMeasurement {
            usage: TokenUsage {
                input_tokens: 20_000,
                ..TokenUsage::default()
            },
            message_count: 2,
            inference_tokens: 0,
        });

        assert!(agent.compact_if_needed().await?);
        assert!(
            !agent.context_usage().1,
            "the compacted history cannot reuse the pre-compaction anchor"
        );
        Ok(())
    }

    /// A compaction fired by an attachment must not swallow the attachment:
    /// the model has to receive the image the request was about.
    #[tokio::test]
    async fn an_attached_image_survives_compaction() -> Result<()> {
        let summary = vec![
            ProviderEvent::ContentDelta {
                delta: "summary".into(),
            },
            ProviderEvent::Finish { reason: None },
        ];
        let answer = vec![
            ProviderEvent::ContentDelta {
                delta: "answer".into(),
            },
            ProviderEvent::Finish { reason: None },
        ];
        let provider = Arc::new(MockProvider::new(vec![summary, answer]));
        let mut agent = Agent::builder()
            .llm(provider.clone())
            .context_limit(20_100)
            .build()?;
        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "x".repeat(40_400),
                }],
            })
            .await;
        let image = png_base64(1024, 768);
        agent
            .memory
            .add_message(Message::User {
                content: vec![
                    ContentPart::Text {
                        text: "what is in this picture?".into(),
                    },
                    ContentPart::Image {
                        data: image.clone(),
                        mime_type: "image/png".into(),
                    },
                ],
            })
            .await;

        for event in agent.ask("and now?").collect::<Vec<_>>().await {
            event?;
        }

        assert!(
            agent.memory.messages().iter().any(|message| matches!(
                message,
                Message::Compaction { media, .. } if !media.is_empty()
            )),
            "the checkpoint must carry the attachment"
        );
        let requests = provider.captured_requests.lock().unwrap();
        let summary_request = serde_json::to_string(&requests[0])?;
        assert!(
            !summary_request.contains(&image),
            "the summarizer keeps the payload out of its own request"
        );
        let request = serde_json::to_string(requests.last().unwrap())?;
        assert!(request.contains("<conversation-checkpoint>"));
        assert!(
            request.contains(&image),
            "the attachment must survive into the compacted request"
        );
        Ok(())
    }

    /// The measured prompt size decides the trigger: a 2 MB base64 image
    /// makes the local estimate claim overflow long before the provider sees
    /// a large request.
    #[tokio::test]
    async fn a_measured_prompt_size_prevents_a_false_compaction() -> Result<()> {
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("unused")))
            .context_limit(256_000)
            .build()?;
        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Image {
                    data: "A".repeat(2 * 1024 * 1024),
                    mime_type: "image/jpeg".into(),
                }],
            })
            .await;
        let estimated = agent.context_usage_for_compaction(0);
        assert!(
            estimated < 5_000,
            "media is not charged by base64 length, got {estimated}"
        );
        assert!(
            crate::compaction::estimate_tokens(&"A".repeat(2 * 1024 * 1024)) > 256_000,
            "the old length-based figure is what used to overflow the window"
        );

        agent.last_request = Some(PromptMeasurement {
            usage: TokenUsage {
                input_tokens: 3_000,
                ..TokenUsage::default()
            },
            message_count: 1,
            inference_tokens: 200,
        });
        assert_eq!(agent.context_usage_for_compaction(300), 3_100);
        assert!(!agent.compact_if_needed().await?);
        Ok(())
    }

    #[tokio::test]
    async fn test_with_log_records_stream_error_outcome() -> Result<()> {
        let buffer = SharedBuffer::default();
        let mut provider = MockProvider::new(Vec::new());
        provider.fail_stream = true;
        let mut agent = Agent::builder()
            .llm(Arc::new(provider))
            .with_log(buffer.handle())
            .build()?;

        let events = agent.ask("hello").collect::<Vec<_>>().await;
        assert!(events.iter().any(|e| e.is_err()), "stream error surfaces");

        let entries = parse_log_entries(&buffer.contents());
        assert_eq!(entries.len(), 2);
        let response = &entries[1]["response"];
        assert_eq!(response["outcome"], "error");
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("stream dropped")
        );
        assert_eq!(response["events"], 1, "the event before the error");
        assert!(response["ttft_ms"].is_u64());
        Ok(())
    }

    #[tokio::test]
    async fn test_log_write_failure_does_not_break_the_turn() -> Result<()> {
        let log: RequestLog = Arc::new(Mutex::new(Box::new(FailingWriter)));
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("hi")))
            .with_log(log)
            .build()?;

        let events = agent.ask("hello").collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()));
        assert!(
            events
                .iter()
                .any(|e| matches!(e.as_ref().unwrap(), AgentEvent::Finish { .. }))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_without_log_agent_still_works() -> Result<()> {
        let mut agent = Agent::builder()
            .llm(Arc::new(MockProvider::single_content("hi")))
            .build()?;

        let events = agent.ask("hello").collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()));
        assert!(
            events
                .iter()
                .any(|e| matches!(e.as_ref().unwrap(), AgentEvent::Finish { .. }))
        );
        Ok(())
    }

    /// A reasoning model that exhausts the output budget on thinking ends the
    /// turn with no content and `stop_reason: "max_tokens"`. The agent must
    /// surface a truncation warning instead of finishing silently with an
    /// empty response.
    #[tokio::test]
    async fn test_max_tokens_finish_surfaces_a_truncation_warning() -> Result<()> {
        let provider = MockProvider::new(vec![vec![
            ProviderEvent::ReasoningDelta {
                delta: "thinking...".to_string(),
            },
            ProviderEvent::Finish {
                reason: Some("max_tokens".to_string()),
            },
        ]]);
        let mut agent = Agent::builder().llm(Arc::new(provider)).build()?;

        let events = agent.ask("hello").collect::<Vec<_>>().await;
        let events: Vec<AgentEvent> = events
            .into_iter()
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("stream yields no errors");

        let warning_position = events
            .iter()
            .position(|e| matches!(e, AgentEvent::Error { error } if error.contains("max_tokens")))
            .expect("a truncation warning must be yielded");
        let finish_position = events
            .iter()
            .position(|e| matches!(e, AgentEvent::Finish { response } if response.is_empty()))
            .expect("the ask still finishes (with an empty response)");
        assert!(
            warning_position < finish_position,
            "the warning must precede the terminal finish"
        );
        Ok(())
    }

    /// A normal completion (`stop_reason: "end_turn"`) must not trigger the
    /// truncation warning.
    #[tokio::test]
    async fn test_normal_finish_does_not_warn() -> Result<()> {
        let provider = MockProvider::new(vec![vec![
            ProviderEvent::ContentDelta {
                delta: "pong".to_string(),
            },
            ProviderEvent::Finish {
                reason: Some("end_turn".to_string()),
            },
        ]]);
        let mut agent = Agent::builder().llm(Arc::new(provider)).build()?;

        let events = agent.ask("hello").collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()));
        assert!(!events.iter().any(|e| matches!(
            e.as_ref().unwrap(),
            AgentEvent::Error { error } if error.contains("max_tokens")
        )));
        Ok(())
    }

    /// The detector must fire ON the threshold-th consecutive identical call,
    /// not one call after it (docs: "3 identical calls stops execution").
    #[test]
    fn test_doom_loop_fires_on_threshold_call() {
        let mut detector = super::execution::DoomLoopDetector::new(3);
        assert!(
            detector.check("read_file", r#"{"path":"a"}"#).is_none(),
            "first call must not trigger"
        );
        detector.record("read_file".into(), r#"{"path":"a"}"#.into());
        assert!(
            detector.check("read_file", r#"{"path":"a"}"#).is_none(),
            "second call must not trigger"
        );
        detector.record("read_file".into(), r#"{"path":"a"}"#.into());
        assert!(
            detector.check("read_file", r#"{"path":"a"}"#).is_some(),
            "third identical call must trigger"
        );
    }

    /// An interrupted streak (different call in between) must not count
    /// toward the threshold.
    #[test]
    fn test_doom_loop_requires_consecutive_calls() {
        let mut detector = super::execution::DoomLoopDetector::new(3);
        for _ in 0..3 {
            detector.record("a_tool".into(), "{}".into());
            detector.record("b_tool".into(), "{}".into());
        }
        assert!(detector.check("a_tool", "{}").is_none());
    }

    /// A doom loop must stop the run on the third identical call and close
    /// out every announced tool call with a ToolFinish, so the UI never shows
    /// a tool card that never completes.
    #[tokio::test]
    async fn test_doom_loop_stops_run_and_finishes_announced_calls() -> Result<()> {
        let tool_call_response = || {
            vec![
                ProviderEvent::ToolCallStart {
                    id: "call_1".to_string(),
                    name: "missing_tool".to_string(),
                },
                ProviderEvent::ToolCallDelta {
                    id: "call_1".to_string(),
                    delta: "{}".to_string(),
                },
                ProviderEvent::Finish {
                    reason: Some("tool_calls".to_string()),
                },
            ]
        };
        // More copies than the threshold: the first hit escalates, then the
        // next unchanged repetition stops the run.
        let provider = MockProvider::new(vec![
            tool_call_response(),
            tool_call_response(),
            tool_call_response(),
            tool_call_response(),
            tool_call_response(),
        ]);
        let mut agent = Agent::builder().llm(Arc::new(provider)).build()?;

        let events = agent.ask("loop please").collect::<Vec<_>>().await;
        let events: Vec<&AgentEvent> = events.iter().map(|e| e.as_ref().unwrap()).collect();

        assert!(
            events.iter().any(
                |e| matches!(e, AgentEvent::Error { error } if error.contains("Doom loop detected"))
            ),
            "doom loop error must be surfaced: {events:?}"
        );

        let starts = events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolStart { .. }))
            .count();
        let finishes = events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolFinish { .. }))
            .count();
        assert_eq!(
            starts + 1,
            finishes,
            "every announced ToolStart must receive a ToolFinish, plus the escalation response"
        );
        assert_eq!(starts, 2);
        Ok(())
    }

    /// A tool that appends a value to a per-session list in session state,
    /// for asserting that tool contexts carry the agent's session state.
    struct StateProbeTool;

    #[async_trait]
    impl Tool for StateProbeTool {
        fn name(&self) -> &str {
            "state_probe"
        }

        fn description(&self) -> &str {
            "appends to session state"
        }

        fn schema(&self) -> schemars::schema::RootSchema {
            schemars::schema_for!(serde_json::Value)
        }

        async fn execute(
            &self,
            args: Value,
            ctx: &ToolContext,
        ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
            let mut items: Vec<String> = ctx
                .session_state
                .read(&ctx.session_id, "probe")
                .await
                .map_err(|e| -> Box<dyn Error + Send + Sync> { e.to_string().into() })?
                .unwrap_or_default();
            items.push(args["value"].as_str().unwrap_or("").to_string());
            ctx.session_state
                .write(&ctx.session_id, "probe", &items)
                .await
                .map_err(|e| -> Box<dyn Error + Send + Sync> { e.to_string().into() })?;
            Ok(ToolResult::new("state_probe", format!("{items:?}")))
        }
    }

    /// Tool contexts must carry the agent's session state (so stateless
    /// tools persist per session), and templates must spawn clones that
    /// share that state handle while keeping per-session memory fresh.
    #[tokio::test]
    async fn tool_contexts_carry_session_state_across_spawns() -> Result<()> {
        let provider = MockProvider::new(vec![
            vec![
                ProviderEvent::ToolCallStart {
                    id: "call_1".to_string(),
                    name: "state_probe".to_string(),
                },
                ProviderEvent::ToolCallDelta {
                    id: "call_1".to_string(),
                    delta: r#"{"value":"one"}"#.to_string(),
                },
                ProviderEvent::Finish {
                    reason: Some("tool_calls".to_string()),
                },
            ],
            vec![
                ProviderEvent::ContentDelta {
                    delta: "done".to_string(),
                },
                ProviderEvent::Finish {
                    reason: Some("end_turn".to_string()),
                },
            ],
        ]);
        let mut agent = Agent::builder()
            .llm(Arc::new(provider))
            .with_tools(vec![Arc::new(StateProbeTool)])
            .session_id("sess-1")
            .build()?;

        let events = agent.ask("probe please").collect::<Vec<_>>().await;
        assert!(events.iter().all(|e| e.is_ok()), "{events:?}");

        // The tool wrote through the injected context.
        let items: Vec<String> = agent
            .session_state()
            .read("sess-1", "probe")
            .await?
            .expect("tool must have written session state");
        assert_eq!(items, vec!["one".to_string()]);

        // A spawn sharing the state handle and session id sees the state.
        let template = agent.template();
        let clone = template
            .clone()
            .spawn("sess-1", Box::new(Vec::new()), Reminder::default());
        let items: Vec<String> = clone
            .session_state()
            .read("sess-1", "probe")
            .await?
            .expect("spawned clone shares the state store");
        assert_eq!(items, vec!["one".to_string()]);

        // A spawn into a different session sees nothing.
        let fresh = template.spawn("sess-2", Box::new(Vec::new()), Reminder::default());
        assert_eq!(
            fresh
                .session_state()
                .read::<Vec<String>>("sess-2", "probe")
                .await?,
            None
        );
        Ok(())
    }

    /// A tool can stay advertised (stable request prefix) while the agent's
    /// policy refuses to execute it.
    #[tokio::test]
    async fn tool_policy_refuses_execution_without_hiding_the_tool() -> Result<()> {
        let provider = MockProvider::new(vec![
            vec![
                ProviderEvent::ToolCallStart {
                    id: "call_1".to_string(),
                    name: "state_probe".to_string(),
                },
                ProviderEvent::ToolCallDelta {
                    id: "call_1".to_string(),
                    delta: r#"{"value":"one"}"#.to_string(),
                },
                ProviderEvent::Finish {
                    reason: Some("tool_calls".to_string()),
                },
            ],
            vec![
                ProviderEvent::ContentDelta {
                    delta: "done".to_string(),
                },
                ProviderEvent::Finish {
                    reason: Some("end_turn".to_string()),
                },
            ],
        ]);
        let mut agent = Agent::builder()
            .llm(Arc::new(provider))
            .with_tools(vec![Arc::new(StateProbeTool)])
            .session_id("sess-1")
            .with_tool_policy(ToolPolicy::deny(["state_probe"], "read-only mode"))
            .build()?;

        assert!(agent.list_tools().iter().any(|name| name == "state_probe"));

        let ctx = ToolContext::new("sess-1", "msg");
        let error = ToolRegistry::execute(
            &agent,
            "state_probe",
            serde_json::json!({"value": "one"}),
            &ctx,
        )
        .await
        .expect_err("the policy must refuse the call");
        assert!(error.to_string().contains("read-only mode"), "{error}");

        let events = agent.ask("probe please").collect::<Vec<_>>().await;
        assert!(
            events.iter().any(|event| matches!(
                event,
                Ok(AgentEvent::Error { error }) if error.contains("read-only mode")
            )),
            "{events:?}"
        );
        assert!(
            agent.memory.messages().iter().any(|message| matches!(
                message,
                Message::Tool { content, .. } if content.contains("Error: read-only mode")
            )),
            "the model must see the refusal"
        );
        assert_eq!(
            agent
                .session_state()
                .read::<Vec<String>>("sess-1", "probe")
                .await?,
            None,
            "the refused tool must not run"
        );
        Ok(())
    }

    /// A long-running tool reporting through the context's progress sink
    /// must surface `ToolProgress` events on the ask stream, between the
    /// call's `ToolStart` and `ToolFinish`.
    struct ProgressProbeTool;

    #[async_trait]
    impl Tool for ProgressProbeTool {
        fn name(&self) -> &str {
            "progress_probe"
        }

        fn description(&self) -> &str {
            "reports progress"
        }

        fn schema(&self) -> schemars::schema::RootSchema {
            schemars::schema_for!(serde_json::Value)
        }

        async fn execute(
            &self,
            _args: Value,
            ctx: &ToolContext,
        ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
            ctx.report_progress("halfway there");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            ctx.report_progress("almost done");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(ToolResult::new("progress_probe", "ok"))
        }
    }

    #[tokio::test]
    async fn tool_progress_events_reach_the_ask_stream() -> Result<()> {
        let provider = MockProvider::new(vec![
            vec![
                ProviderEvent::ToolCallStart {
                    id: "call_1".to_string(),
                    name: "progress_probe".to_string(),
                },
                ProviderEvent::ToolCallDelta {
                    id: "call_1".to_string(),
                    delta: "{}".to_string(),
                },
                ProviderEvent::Finish {
                    reason: Some("tool_calls".to_string()),
                },
            ],
            vec![
                ProviderEvent::ContentDelta {
                    delta: "done".to_string(),
                },
                ProviderEvent::Finish {
                    reason: Some("end_turn".to_string()),
                },
            ],
        ]);
        let mut agent = Agent::builder()
            .llm(Arc::new(provider))
            .with_tools(vec![Arc::new(ProgressProbeTool)])
            .build()?;

        let events = agent.ask("probe").collect::<Vec<_>>().await;
        let events: Vec<&AgentEvent> = events.iter().map(|e| e.as_ref().unwrap()).collect();

        let start = events
            .iter()
            .position(
                |e| matches!(e, AgentEvent::ToolStart { tool, .. } if tool == "progress_probe"),
            )
            .expect("tool must start");
        let finish = events
            .iter()
            .position(
                |e| matches!(e, AgentEvent::ToolFinish { tool, .. } if tool == "progress_probe"),
            )
            .expect("tool must finish");
        let AgentEvent::ToolStart {
            invocation_id: Some(id),
            ..
        } = events[start]
        else {
            panic!("tool start must identify the invocation");
        };
        assert_ne!(id, "call_1");
        assert!(
            matches!(events[finish], AgentEvent::ToolFinish { invocation_id: Some(other), .. } if other == id)
        );
        assert!(
            agent
                .memory
                .messages()
                .iter()
                .any(|m| matches!(m, Message::Tool {
            invocation_id: Some(other), tool_call_id, ..
        } if other == id && tool_call_id == "call_1"))
        );
        let progress: Vec<&str> = events[start + 1..finish]
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolProgress {
                    tool,
                    message,
                    invocation_id,
                } if tool == "progress_probe" => {
                    assert_eq!(invocation_id.as_ref(), Some(id));
                    Some(message.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(progress, vec!["halfway there", "almost done"]);
        Ok(())
    }

    #[tokio::test]
    async fn host_abort_flag_reaches_the_agents_tool_context() -> Result<()> {
        struct AbortProbe;
        #[async_trait]
        impl Tool for AbortProbe {
            fn name(&self) -> &str {
                "abort_probe"
            }
            fn description(&self) -> &str {
                "checks cooperative cancellation"
            }
            fn schema(&self) -> schemars::schema::RootSchema {
                schemars::schema_for!(Value)
            }
            async fn execute(
                &self,
                _: Value,
                ctx: &ToolContext,
            ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
                Ok(ToolResult::new(self.name(), ctx.is_aborted().to_string()))
            }
        }
        let provider = MockProvider::new(vec![
            vec![
                ProviderEvent::ToolCallStart {
                    id: "c".into(),
                    name: "abort_probe".into(),
                },
                ProviderEvent::ToolCallDelta {
                    id: "c".into(),
                    delta: "{}".into(),
                },
                ProviderEvent::Finish {
                    reason: Some("tool_calls".into()),
                },
            ],
            vec![ProviderEvent::Finish { reason: None }],
        ]);
        let mut agent = Agent::builder()
            .llm(Arc::new(provider))
            .with_tools(vec![Arc::new(AbortProbe)])
            .build()?;
        agent.set_tool_abort(Arc::new(std::sync::atomic::AtomicBool::new(true)));
        let events = agent.ask("probe").collect::<Vec<_>>().await;
        assert!(events.iter().any(
            |event| matches!(event, Ok(AgentEvent::ToolFinish { output, .. }) if output == "true")
        ));
        Ok(())
    }

    fn post_output_interruption() -> StreamInterruption {
        StreamInterruption::new(
            StreamPhase::AfterOutput,
            crate::types::StreamCause::ConnectionReset,
            true,
            true,
            ContinuationState::NotAttempted,
            "connection reset by peer",
        )
    }

    #[tokio::test]
    async fn interrupted_text_response_continues_once_and_merges() -> Result<()> {
        let provider = Arc::new(
            MockProvider::new(vec![
                vec![ProviderEvent::ContentDelta {
                    delta: "Hello ".into(),
                }],
                vec![
                    ProviderEvent::ContentDelta {
                        delta: "world".into(),
                    },
                    ProviderEvent::Finish { reason: None },
                ],
            ])
            .with_interruptions(vec![Some(post_output_interruption()), None]),
        );
        let mut agent = Agent::builder().llm(provider.clone()).build()?;
        let events = agent.ask("hi").collect::<Vec<_>>().await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        let finish = events.iter().rev().find_map(|event| match event {
            Ok(AgentEvent::Finish { response }) => Some(response.clone()),
            _ => None,
        });
        assert_eq!(finish.as_deref(), Some("Hello world"));
        assert_eq!(provider.call.load(Ordering::SeqCst), 2);
        let last = agent
            .memory
            .messages()
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Assistant { content, .. } => content.clone(),
                _ => None,
            });
        assert_eq!(last.as_deref(), Some("Hello world"));
        let requests = provider.captured_requests.lock().unwrap();
        let continuation = serde_json::to_string(&requests[1]["messages"]).unwrap();
        assert!(
            continuation.contains("interrupted by the provider"),
            "{continuation}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn continuation_does_not_rerun_completed_tools() -> Result<()> {
        struct CountingTool(Arc<AtomicUsize>);
        #[async_trait]
        impl Tool for CountingTool {
            fn name(&self) -> &str {
                "count"
            }
            fn description(&self) -> &str {
                "counts invocations"
            }
            fn schema(&self) -> schemars::schema::RootSchema {
                schemars::schema_for!(Value)
            }
            async fn execute(
                &self,
                _: Value,
                _: &ToolContext,
            ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(ToolResult::new(self.name(), "ok"))
            }
        }
        let invocations = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(
            MockProvider::new(vec![
                vec![
                    ProviderEvent::ToolCallStart {
                        id: "call-1".into(),
                        name: "count".into(),
                    },
                    ProviderEvent::ToolCallDelta {
                        id: "call-1".into(),
                        delta: "{}".into(),
                    },
                    ProviderEvent::Finish {
                        reason: Some("tool_calls".into()),
                    },
                ],
                vec![ProviderEvent::ContentDelta {
                    delta: "Final ".into(),
                }],
                vec![
                    ProviderEvent::ContentDelta {
                        delta: "answer".into(),
                    },
                    ProviderEvent::Finish { reason: None },
                ],
            ])
            .with_interruptions(vec![None, Some(post_output_interruption()), None]),
        );
        let mut agent = Agent::builder()
            .llm(provider.clone())
            .with_tools(vec![Arc::new(CountingTool(invocations.clone()))])
            .build()?;
        let events = agent.ask("go").collect::<Vec<_>>().await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        let finish = events.iter().rev().find_map(|event| match event {
            Ok(AgentEvent::Finish { response }) => Some(response.clone()),
            _ => None,
        });
        assert_eq!(finish.as_deref(), Some("Final answer"));
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert_eq!(provider.call.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[tokio::test]
    async fn partial_tool_call_is_not_continued_or_executed() -> Result<()> {
        struct CountingTool(Arc<AtomicUsize>);
        #[async_trait]
        impl Tool for CountingTool {
            fn name(&self) -> &str {
                "count"
            }
            fn description(&self) -> &str {
                "counts invocations"
            }
            fn schema(&self) -> schemars::schema::RootSchema {
                schemars::schema_for!(Value)
            }
            async fn execute(
                &self,
                _: Value,
                _: &ToolContext,
            ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(ToolResult::new(self.name(), "ok"))
            }
        }
        let invocations = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(
            MockProvider::new(vec![vec![
                ProviderEvent::ContentDelta {
                    delta: "working".into(),
                },
                ProviderEvent::ToolCallStart {
                    id: "call-1".into(),
                    name: "count".into(),
                },
                ProviderEvent::ToolCallDelta {
                    id: "call-1".into(),
                    delta: "{}".into(),
                },
            ]])
            .with_interruptions(vec![Some(post_output_interruption())]),
        );
        let mut agent = Agent::builder()
            .llm(provider.clone())
            .with_tools(vec![Arc::new(CountingTool(invocations.clone()))])
            .build()?;
        let events = agent.ask("go").collect::<Vec<_>>().await;
        let error = events
            .iter()
            .find_map(|event| event.as_ref().err())
            .expect("must fail without continuing");
        let interruption = error
            .downcast_ref::<StreamInterruption>()
            .expect("typed interruption");
        assert_eq!(interruption.continuation, ContinuationState::Unsupported);
        assert!(!interruption.retryable);
        assert_eq!(provider.call.load(Ordering::SeqCst), 1);
        assert_eq!(invocations.load(Ordering::SeqCst), 0);
        assert!(agent.memory.messages().iter().any(|message| matches!(
            message,
            Message::Assistant {
                content: Some(content),
                tool_calls: None,
                ..
            } if content == "working"
        )));
        Ok(())
    }

    #[tokio::test]
    async fn continuation_budget_is_bounded_and_partial_is_kept() -> Result<()> {
        let provider = Arc::new(
            MockProvider::new(vec![
                vec![ProviderEvent::ContentDelta { delta: "a".into() }],
                vec![ProviderEvent::ContentDelta { delta: "b".into() }],
            ])
            .with_interruptions(vec![
                Some(post_output_interruption()),
                Some(post_output_interruption()),
            ]),
        );
        let mut agent = Agent::builder().llm(provider.clone()).build()?;
        let events = agent.ask("go").collect::<Vec<_>>().await;
        let error = events
            .iter()
            .find_map(|event| event.as_ref().err())
            .expect("second interruption exhausts the budget");
        let interruption = error
            .downcast_ref::<StreamInterruption>()
            .expect("typed interruption");
        assert_eq!(interruption.continuation, ContinuationState::Exhausted);
        assert_eq!(provider.call.load(Ordering::SeqCst), 2);
        let last = agent
            .memory
            .messages()
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Assistant { content, .. } => content.clone(),
                _ => None,
            });
        assert_eq!(last.as_deref(), Some("ab"));
        Ok(())
    }
}
