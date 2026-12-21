//! Core traits for the GeWu agent framework.
//!
//! This module defines the fundamental traits that must be implemented to
//! extend GeWu with custom tools, LLM providers, and memory backends:
//!
//! - [`Tool`] - Implement to create custom tools that the agent can call
//! - [`LlmProvider`] - Implement to add support for different LLM backends
//! - [`ToolRegistry`] - Implement to provide a collection of tools to the agent
//! - [`Memory`] - Implement to add custom conversation history storage
//! - [`HistoryStore`] - Implement to serve stored conversation history to
//!   history views, snapshots, and pagination
//! - [`SessionStore`] - Implement to list, fork, delete, revert, and admit
//!   prompts for stored sessions
//! - [`MemoryFactory`] - Implement to create per-session [`Memory`] values
//! - [`SessionBackend`] - Combines the three storage traits behind one handle
//! - [`SessionStateStore`] - Implement to persist per-session tool state
//!
//! # Example: Implementing a Custom Tool
//!
//! ```ignore
//! use async_trait::async_trait;
//! use gewu_core::traits::Tool;
//! use gewu_core::types::{ToolResult, ToolContext};
//! use schemars::JsonSchema;
//! use serde::Deserialize;
//!
//! #[derive(JsonSchema, Deserialize)]
//! struct MyParams {
//!     input: String,
//! }
//!
//! struct MyTool;
//!
//! #[async_trait]
//! impl Tool for MyTool {
//!     fn name(&self) -> &str { "my_tool" }
//!
//!     fn description(&self) -> &str { "A description of what my tool does" }
//!
//!     fn schema() -> schemars::schema::RootSchema {
//!         schemars::schema_for!(MyParams)
//!     }
//!
//!     async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
//!         let params: MyParams = serde_json::from_value(args)?;
//!         Ok(ToolResult::new("my_tool", format!("result: {}", params.input)))
//!     }
//! }
//! ```

pub use crate::session_state::SessionStateStore;
use crate::types::{
    ContentPart, Message, ProviderEvent, SessionSummary, StoredMessage, TokenUsage, ToolContext,
    ToolResult,
};
use async_trait::async_trait;
use chrono::Utc;
use futures::StreamExt;
use futures::stream::BoxStream;
use schemars::schema::RootSchema;
use std::error::Error;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::warn;
use uuid::Uuid;

/// Defines a tool that the agent can call during execution.
///
/// The `Tool` trait is the core extension point for GeWu. Implement this trait
/// to create custom tools that the agent can invoke via the LLM.
///
/// # Example
///
/// ```
/// use async_trait::async_trait;
/// use std::error::Error;
/// use gewu_core::traits::Tool;
/// use gewu_core::types::{ToolResult, ToolContext};
/// use schemars::schema::RootSchema;
/// use schemars::JsonSchema;
/// use serde::Deserialize;
///
/// #[derive(JsonSchema, Deserialize)]
/// struct MyParams {
///     input: String,
/// }
///
/// struct MyTool;
///
/// #[async_trait]
/// impl Tool for MyTool {
///     fn name(&self) -> &str { "my_tool" }
///     fn description(&self) -> &str { "A description of what my tool does" }
///     fn schema(&self) -> RootSchema { schemars::schema_for!(MyParams) }
///     async fn execute(&self, args: serde_json::Value, _ctx: &ToolContext) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
///         let params: MyParams = serde_json::from_value(args)?;
///         Ok(ToolResult::new("my_tool", format!("result: {}", params.input)))
///     }
/// }
/// ```
#[async_trait]
pub trait Tool: Send + Sync {
    /// Returns the unique name of this tool.
    ///
    /// This name is used by the LLM to request this tool and must be
    /// unique among all tools registered with the agent.
    fn name(&self) -> &str;

    /// Returns a description of what this tool does.
    ///
    /// The description is passed to the LLM so it can decide when to
    /// call this tool based on user requests.
    fn description(&self) -> &str;

    /// Returns the JSON schema for this tool's parameters.
    ///
    /// The schema is used by the LLM to generate valid arguments
    /// when calling this tool.
    fn schema(&self) -> RootSchema;

    /// Initializes the tool (optional).
    ///
    /// Called once before the tool is first used. Override to perform
    /// setup such as opening connections or loading resources.
    async fn init(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        Ok(())
    }

    /// Executes the tool with the given arguments.
    ///
    /// # Arguments
    ///
    /// * `args` - JSON value containing the tool arguments (validated against the schema)
    /// * `ctx` - Execution context containing session ID, message ID, and abort signal
    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>>;
}

/// A bounded description of the work state an application wants the model to
/// see for the next request.
///
/// The host treats this as untrusted display data: it may be stale, it is not
/// an instruction, and it is never written into conversation memory. Tools
/// receive `metadata` unchanged so an application can pin a decision to the
/// snapshot it was derived from.
#[derive(Debug, Clone, Default)]
pub struct InferenceContext {
    /// Short human/agent-readable state, already bounded by the provider.
    pub text: String,
    /// Opaque values copied verbatim into every `ToolContext` of the request.
    pub metadata: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Supplies one [`InferenceContext`] per model request.
///
/// Implementations must be cheap and non-blocking for long: the agent calls
/// this before every new inference. Transport retries of that inference reuse
/// its snapshot so that the reference a tool receives is the one the model saw.
#[async_trait::async_trait]
pub trait InferenceContextSource: Send + Sync {
    async fn inference_context(
        &self,
    ) -> Result<InferenceContext, Box<dyn std::error::Error + Send + Sync>>;
}

/// Provides access to a collection of tools for execution.
///
/// The `ToolRegistry` trait is implemented by types that manage multiple tools,
/// such as the `Agent` itself. This abstraction allows tools to be loaded
/// dynamically and executed through a unified interface.
#[async_trait]
pub trait ToolRegistry: Send + Sync {
    /// Executes a tool by name with the given arguments.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the tool to execute
    /// * `args` - JSON arguments to pass to the tool
    /// * `ctx` - Execution context
    async fn execute(
        &self,
        name: &str,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>>;

    /// Returns a list of all available tool names.
    fn list_tools(&self) -> Vec<String>;
}

/// Shareable handle to a request-log writer.
///
/// The writer is wrapped in `Arc<Mutex<...>>` so `LlmProvider::stream_response`
/// can take `&self` and one handle can be shared across agents.
pub type RequestLog = Arc<Mutex<Box<dyn Write + Send + Sync>>>;

/// A provider-side retry wait: one request attempt failed and the request
/// will restart after `delay`.
///
/// Providers report these through [`StatusSink`]; the agent layer forwards
/// them to frontends as [`crate::types::AgentEvent::Retrying`] so a backoff
/// wait is visible instead of looking like a silent hang. Frontends collapse
/// retries of one [`kind`](crate::types::RetryKind) into a single updating surface.
#[derive(Debug, Clone)]
pub struct RetryNotice {
    /// The stable failure identity, separate from [`Self::message`]: gateways
    /// embed per-request details in error bodies, so identity must not be
    /// derived from the text.
    pub kind: crate::types::RetryKind,
    /// The full human-readable failure description (the provider error's
    /// Display form).
    pub message: String,
    /// 1-based count of the attempt that just failed.
    pub attempt: u32,
    /// How long the retry layer waits before restarting.
    pub delay: std::time::Duration,
}

/// Extracts the stable retry identity from a provider error.
///
/// Implemented by the provider error enums; the defaulted method keeps the
/// generic retry loops usable with any error type.
pub trait RetryClassify {
    fn retry_kind(&self) -> crate::types::RetryKind {
        crate::types::RetryKind::Other
    }

    /// The underlying stream failure category, when one exists.
    fn stream_cause(&self) -> crate::types::StreamCause {
        crate::types::StreamCause::Other
    }
}

impl RetryClassify for String {}

// The generic retry loops are also exercised with boxed and plain-string
// test errors; both classify as [`crate::types::RetryKind::Other`].
impl<T: RetryClassify + ?Sized> RetryClassify for Box<T> {
    fn retry_kind(&self) -> crate::types::RetryKind {
        (**self).retry_kind()
    }

    fn stream_cause(&self) -> crate::types::StreamCause {
        (**self).stream_cause()
    }
}
impl RetryClassify for dyn std::error::Error + Send + Sync {}

/// Callback for transient provider status updates (retry backoff).
///
/// Providers invoke it whenever a request attempt fails and will be retried;
/// the agent layer forwards these to frontends as
/// [`crate::types::AgentEvent::Retrying`].
pub type StatusSink = std::sync::Arc<dyn Fn(RetryNotice) + Send + Sync>;

/// Timing summary of one finished LLM response, for the wire log.
struct ResponseTiming {
    /// `"ok"` when the stream ended normally, `"error"` on a stream error.
    outcome: &'static str,
    /// Send → first event. `None` when no event arrived.
    ttft_ms: Option<u64>,
    /// Send → stream end (or stream error).
    total_ms: u64,
    /// Provider events consumed.
    events: usize,
    /// Error message when `outcome` is `"error"`.
    error: Option<String>,
    /// Provider-reported usage, when the terminal chunk carried one.
    usage: Option<TokenUsage>,
}

/// Records one wire request as a JSONL line. Generic across providers.
///
/// Best-effort: write failures emit a warning and never fail the request.
fn log_wire_request(log: &RequestLog, id: &str, request: &serde_json::Value) {
    let entry = serde_json::json!({
        "id": id,
        "timestamp": Utc::now().to_rfc3339(),
        "request": request,
    });
    if let Ok(mut writer) = log.lock()
        && let Err(e) = writeln!(writer, "{entry}").and_then(|()| writer.flush())
    {
        warn!("Failed to write LLM request log: {}", e);
    }
}

/// Records one finished LLM response's timing summary as a JSONL line.
///
/// Paired with its request line via `id`. Best-effort, like
/// [`log_wire_request`]: write failures warn and never fail the turn.
fn log_wire_response(log: &RequestLog, id: &str, timing: ResponseTiming) {
    let entry = serde_json::json!({
        "id": id,
        "timestamp": Utc::now().to_rfc3339(),
        "response": {
            "ttft_ms": timing.ttft_ms,
            "total_ms": timing.total_ms,
            "events": timing.events,
            "outcome": timing.outcome,
            "error": timing.error,
            "usage": timing.usage,
        },
    });
    if let Ok(mut writer) = log.lock()
        && let Err(e) = writeln!(writer, "{entry}").and_then(|()| writer.flush())
    {
        warn!("Failed to write LLM response log: {}", e);
    }
}

/// Wraps a provider stream so its timing and usage are recorded when the
/// stream finishes.
///
/// `started` should be captured before the request is sent, so TTFT covers
/// the full silent window (connection + provider think time). Events pass
/// through unchanged and in order; the summary line is written after the
/// last event (or the error). Errors still propagate to the consumer
/// exactly as before.
fn record_response_timing<'a>(
    log: &RequestLog,
    id: String,
    started: Instant,
    stream: BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
) -> BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>> {
    let log = log.clone();
    let wrapped = async_stream::stream! {
        let mut ttft_ms: Option<u64> = None;
        let mut events = 0usize;
        let mut usage: Option<TokenUsage> = None;
        let mut stream = Box::pin(stream);
        loop {
            match stream.as_mut().next().await {
                Some(Ok(event)) => {
                    if ttft_ms.is_none() {
                        ttft_ms = Some(started.elapsed().as_millis() as u64);
                    }
                    events += 1;
                    // Usage rides on the terminal chunk; peek it for the
                    // summary and pass the event through untouched.
                    if let ProviderEvent::Usage { usage: reported } = &event {
                        usage = Some(*reported);
                    }
                    yield Ok(event);
                }
                Some(Err(e)) => {
                    log_wire_response(&log, &id, ResponseTiming {
                        outcome: "error",
                        ttft_ms,
                        total_ms: started.elapsed().as_millis() as u64,
                        events,
                        error: Some(e.to_string()),
                        usage,
                    });
                    yield Err(e);
                    break;
                }
                None => {
                    log_wire_response(&log, &id, ResponseTiming {
                        outcome: "ok",
                        ttft_ms,
                        total_ms: started.elapsed().as_millis() as u64,
                        events,
                        error: None,
                        usage,
                    });
                    break;
                }
            }
        }
    };
    Box::pin(wrapped)
}

/// Per-request hints that are not part of the conversation, such as a
/// prompt-cache key.
///
/// The agent builds one for each model request. Providers with explicit
/// prompt-cache controls read it; providers without them ignore it.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProviderRequestContext<'a> {
    /// Stable identifier of the conversation the request belongs to.
    /// Providers derive an opaque prompt-cache routing key from it rather
    /// than sending the session id verbatim.
    pub session_id: Option<&'a str>,
    /// Whether reusable prompt prefixes may be marked for provider caching.
    /// One-off requests (session titles, compaction summaries) leave this off
    /// because their prompt will not be sent again.
    pub prompt_cache: bool,
    /// Whether the request carries request-scoped context injected into a
    /// message outside stored history (for example live application state).
    /// Such text can differ between requests, so providers leave message-tail
    /// cache breakpoints off while keeping static-prefix caching.
    pub request_scoped_context: bool,
}

impl<'a> ProviderRequestContext<'a> {
    /// Context for a cacheable request from `session_id`.
    pub fn for_session(session_id: &'a str) -> Self {
        Self {
            session_id: Some(session_id),
            prompt_cache: true,
            request_scoped_context: false,
        }
    }
}

/// Provides access to a language model for generating responses.
///
/// The `LlmProvider` trait abstracts over different LLM backends (OpenAI, Anthropic, etc.).
/// Implement this trait to add support for new LLM providers.
///
/// Message building and message sending are isolated: `build` converts core
/// messages and tools into the provider's wire request, and `send` delivers it.
/// `stream_response` is generic across providers: it builds the request, logs
/// it when a request log is supplied, then sends it. Per-request hints that are
/// not part of the conversation arrive through [`ProviderRequestContext`].
#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Initializes the provider (optional).
    ///
    /// Called once before the provider is first used. Override to perform
    /// setup such as validating credentials or checking API availability.
    async fn init(&mut self) -> Result<(), Box<dyn Error + Send + Sync>>
    where
        Self: Sized,
    {
        Ok(())
    }

    /// Builds the provider-specific wire request from core messages and tools.
    ///
    /// The returned JSON value is the exact request body sent to the
    /// provider's API, and what gets recorded when a request log is supplied.
    fn build(
        &self,
        messages: &[Message],
        tools: &[Arc<dyn Tool>],
    ) -> Result<serde_json::Value, Box<dyn Error + Send + Sync>>;

    /// Builds the wire request with per-request provider hints.
    ///
    /// Defaults to [`Self::build`]; providers with explicit prompt-cache
    /// controls override this to attach them when `context.prompt_cache` is set.
    fn build_with_context(
        &self,
        messages: &[Message],
        tools: &[Arc<dyn Tool>],
        context: &ProviderRequestContext<'_>,
    ) -> Result<serde_json::Value, Box<dyn Error + Send + Sync>> {
        let _ = context;
        self.build(messages, tools)
    }

    /// Sends a built wire request and streams the provider's response.
    async fn send<'a>(
        &'a self,
        request: serde_json::Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    >;

    /// Streams a response from the LLM: build -> log -> send.
    ///
    /// # Arguments
    ///
    /// * `messages` - The conversation history to send to the LLM
    /// * `tools` - Available tools the LLM can call
    /// * `log` - Optional request log; when supplied, the built wire request
    ///   is recorded as one JSONL line before sending, and a timing/usage
    ///   summary line is recorded when the response stream finishes. The two
    ///   lines share an `id` for correlation.
    ///
    /// # Returns
    ///
    /// A stream of provider events representing the LLM's response
    async fn stream_response<'a>(
        &'a self,
        messages: &[Message],
        tools: &[Arc<dyn Tool>],
        log: Option<&RequestLog>,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        self.stream_response_with_context(messages, tools, log, &ProviderRequestContext::default())
            .await
    }

    /// Like [`Self::stream_response`], with per-request provider hints.
    async fn stream_response_with_context<'a>(
        &'a self,
        messages: &[Message],
        tools: &[Arc<dyn Tool>],
        log: Option<&RequestLog>,
        context: &ProviderRequestContext<'_>,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        let request = self.build_with_context(messages, tools, context)?;
        let request_id = Uuid::new_v4().to_string();
        if let Some(log) = log {
            log_wire_request(log, &request_id, &request);
        }
        // The clock starts before `send` so TTFT includes connection
        // establishment, TLS, and the provider's think time — the whole
        // silent window a user experiences, not just body streaming.
        let started = Instant::now();
        let stream = self.send(request).await?;
        Ok(match log {
            Some(log) => record_response_timing(log, request_id, started, stream),
            None => stream,
        })
    }

    /// Registers a sink for transient status messages (e.g. retry backoff).
    ///
    /// Called by the agent layer before streaming. Providers with retry
    /// loops report each failed attempt through it; the default does
    /// nothing (useful for test doubles).
    fn set_status_sink(&self, _sink: Option<StatusSink>) {}

    /// Lists available models for this provider.
    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>>;
}

/// Stores and manages conversation history.
///
/// The `Memory` trait abstracts over different storage backends for
/// conversation history. Implement this trait to add custom storage
/// solutions such as databases or persistent storage.
#[async_trait]
pub trait Memory: Send + Sync {
    /// Initializes the memory store (optional).
    async fn init(&mut self) -> Result<(), Box<dyn Error + Send + Sync>>
    where
        Self: Sized,
    {
        Ok(())
    }

    /// Returns a slice of all messages in the conversation history.
    fn messages(&self) -> &[Message];

    /// Adds a message to the conversation history.
    async fn add_message(&mut self, message: Message);

    /// Checked append for deliveries that must not be acknowledged on failure.
    /// Persistent backends must override this to report durable write errors.
    async fn try_add_message(&mut self, message: Message) -> anyhow::Result<()> {
        let len = self.messages().len();
        self.add_message(message.clone()).await;
        anyhow::ensure!(
            self.messages().len() == len + 1 && self.messages().last() == Some(&message),
            "memory did not append the message"
        );
        Ok(())
    }

    async fn pending_prompts(
        &self,
        _delivery: &str,
        _limit: i64,
    ) -> anyhow::Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }

    async fn promote_prompt(&mut self, _input_id: &str, _message: Message) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// Persist a completed checkpoint before activating its context boundary.
    /// Backends that can fail writes must override this and propagate errors.
    async fn add_checkpoint(
        &mut self,
        summary: String,
        recent: String,
        media: Vec<ContentPart>,
    ) -> anyhow::Result<()> {
        self.add_message(Message::Compaction {
            summary,
            recent,
            media,
        })
        .await;
        Ok(())
    }

    /// Clears all messages from the conversation history.
    async fn clear(&mut self);

    /// Replaces all messages with a new set of messages.
    async fn replace(&mut self, messages: Vec<Message>);
}

/// Serves stored conversation history to readers other than the agent.
///
/// The [`Memory`] trait is per-session and agent-facing: it holds the model's
/// live history and inbox state. `HistoryStore` is the read model behind
/// history views, snapshots, subagent observation, and paging. Implement it
/// alongside a custom [`Memory`] so those readers do not depend on a
/// particular database.
///
/// Implementations must return messages oldest-first and assign each row a
/// monotonically increasing `id`, which cursors and [`Self::high_water`] rely on.
#[async_trait]
pub trait HistoryStore: Send + Sync {
    /// Loads the full transcript for a session, oldest message first.
    async fn load(&self, session_id: &str) -> anyhow::Result<Vec<StoredMessage>>;

    /// Loads one page of the transcript, oldest message first.
    ///
    /// `before_id` continues into older messages (from a previous page's
    /// cursor); `None` starts at the newest message. Returns the page and the
    /// cursor for the next older page, or `None` when the transcript is
    /// exhausted by size budget or by reaching the oldest message.
    async fn page(
        &self,
        session_id: &str,
        before_id: Option<i64>,
        limit: u32,
    ) -> anyhow::Result<(Vec<StoredMessage>, Option<i64>)>;

    /// Returns the highest stored message id for a session, or `0` when the
    /// session has no stored messages.
    async fn high_water(&self, session_id: &str) -> anyhow::Result<i64>;
}

/// Creates the per-session [`Memory`] used by the agent runtime.
///
/// A backend implements this so sessions can be opened without the caller
/// knowing which store holds their transcript and inbox.
#[async_trait]
pub trait MemoryFactory: Send + Sync {
    /// Opens the memory for `session_id`, loading any stored history.
    async fn open(&self, session_id: &str) -> anyhow::Result<Box<dyn Memory>>;
}

/// Session-level operations behind the history and conversation controls.
///
/// Unlike [`Memory`], these are not bound to a live agent: they span sessions
/// and are used by client-facing operations such as listing, deleting,
/// forking, reverting, and admitting durable prompts.
#[async_trait]
pub trait SessionStore: Send + Sync {
    /// Lists stored conversation sessions, newest first.
    async fn list(&self) -> anyhow::Result<Vec<SessionSummary>>;

    /// Deletes a session's transcript and session metadata.
    /// Returns how many stored messages were removed.
    async fn delete(&self, session_id: &str) -> anyhow::Result<u64>;

    /// Copies `source` into a new session `target` under `title`.
    async fn fork(&self, source: &str, target: &str, title: &str) -> anyhow::Result<()>;

    /// Durably admits a prompt into the session's inbox.
    /// Returns the admission order/id; re-admitting the same `input_id` with
    /// the same text and delivery returns the same order.
    async fn admit_prompt(
        &self,
        session_id: &str,
        input_id: &str,
        text: &str,
        delivery: &str,
    ) -> anyhow::Result<i64>;

    /// Returns up to `limit` not-yet-promoted prompts queued for `delivery`
    /// (`"steer"` or `"queue"`) as `(input_id, text)` pairs, oldest first.
    async fn pending_prompts(
        &self,
        session_id: &str,
        delivery: &str,
        limit: i64,
    ) -> anyhow::Result<Vec<(String, String)>>;

    /// Reverts to the zero-based user turn, or restores the last staged revert.
    ///
    /// Returns the retained messages and, on undo, the reminder snapshotted
    /// with them. An error downcasting to [`crate::types::TurnGone`] means the
    /// requested turn no longer exists in stored history.
    async fn revert(
        &self,
        session_id: &str,
        turn: Option<usize>,
        undo: bool,
        reminder: Option<&crate::agent::Reminder>,
    ) -> anyhow::Result<(Vec<Message>, Option<crate::agent::Reminder>)>;

    /// Commits a staged revert so it can no longer be undone.
    async fn commit_revert(&self, session_id: &str) -> anyhow::Result<()>;
}

/// Complete storage backend: agent memory, history reads, and session operations.
///
/// Implemented automatically for any type implementing [`MemoryFactory`],
/// [`HistoryStore`], and [`SessionStore`]. Hold it as `Arc<dyn SessionBackend>`
/// so the server can swap storage implementations wholesale.
pub trait SessionBackend: MemoryFactory + HistoryStore + SessionStore {}
impl<T> SessionBackend for T where T: MemoryFactory + HistoryStore + SessionStore {}

/// In-memory implementation of `Memory` using a `Vec<Message>`.
#[async_trait]
impl Memory for Vec<Message> {
    async fn init(&mut self) -> Result<(), Box<dyn Error + Send + Sync>>
    where
        Self: Sized,
    {
        Ok(())
    }

    fn messages(&self) -> &[Message] {
        self
    }

    async fn add_message(&mut self, message: Message) {
        self.push(message);
    }

    async fn clear(&mut self) {
        self.clear();
    }

    async fn replace(&mut self, messages: Vec<Message>) {
        *self = messages;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ContextProbe {
        seen: Mutex<Option<(Option<String>, bool, bool)>>,
    }

    #[async_trait]
    impl LlmProvider for ContextProbe {
        fn build(
            &self,
            _messages: &[Message],
            _tools: &[Arc<dyn Tool>],
        ) -> Result<serde_json::Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({"kind": "plain"}))
        }

        fn build_with_context(
            &self,
            _messages: &[Message],
            _tools: &[Arc<dyn Tool>],
            context: &ProviderRequestContext<'_>,
        ) -> Result<serde_json::Value, Box<dyn Error + Send + Sync>> {
            *self.seen.lock().unwrap() = Some((
                context.session_id.map(str::to_string),
                context.prompt_cache,
                context.request_scoped_context,
            ));
            Ok(serde_json::json!({"kind": "contextual"}))
        }

        async fn send<'a>(
            &'a self,
            request: serde_json::Value,
        ) -> Result<
            BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
            Box<dyn Error + Send + Sync>,
        > {
            assert_eq!(request["kind"], "contextual");
            Ok(
                futures::stream::empty::<Result<ProviderEvent, Box<dyn Error + Send + Sync>>>()
                    .boxed(),
            )
        }

        async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn stream_response_with_context_forwards_hints_to_build() {
        let provider = ContextProbe {
            seen: Mutex::new(None),
        };
        let messages: Vec<Message> = Vec::new();
        let tools: Vec<Arc<dyn Tool>> = Vec::new();
        let context = ProviderRequestContext {
            request_scoped_context: true,
            ..ProviderRequestContext::for_session("session-1")
        };

        let mut stream = provider
            .stream_response_with_context(&messages, &tools, None, &context)
            .await
            .unwrap();
        assert!(stream.next().await.is_none());
        assert_eq!(
            *provider.seen.lock().unwrap(),
            Some((Some("session-1".to_string()), true, true))
        );

        let _ = provider
            .stream_response(&messages, &tools, None)
            .await
            .unwrap();
        assert_eq!(*provider.seen.lock().unwrap(), Some((None, false, false)));
    }
}
