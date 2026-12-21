//! Async Rust client for the GeWu server (`gewu-server serve`).
//!
//! [`Client`] connects over TCP (newline-delimited JSON, default port 8421)
//! or WebSocket (default port 8420), sends prompts, and yields the agent's
//! streamed events as they happen.
//!
//! # Example
//!
//! ```no_run
//! use gewu_client::Client;
//!
//! # async fn demo() -> gewu_client::Result<()> {
//! let client = Client::tcp("127.0.0.1", 8421).await?;
//!
//! let mut ask = client.ask("List the Rust files in src/").send().await?;
//! while let Some(frame) = ask.next_frame().await {
//!     match frame? {
//!         gewu_protocol::ServerMessage::Event { event, .. } => {
//!             if let Ok(gewu_protocol::AgentEvent::ContentDelta { delta }) =
//!                 serde_json::from_value::<gewu_protocol::AgentEvent>(event)
//!             {
//!                 print!("{delta}");
//!             }
//!         }
//!         _ => {}
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! One `ask` runs at a time per connection; send
//! [`Client::interrupt`](Client::interrupt) to cancel the running one.
//! Prompts on the same connection share a conversation; pass an explicit
//! `session_id` (from a previous run, via [`AskBuilder::session_id`]) to
//! resume one.

mod connection;
mod inner;
pub mod session;
mod stream;

pub use gewu_protocol::summarize_tool_input;
pub use session::{Block, Phase, QuestionState, SessionModel};
pub use stream::AskStream;

use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

use gewu_protocol::{
    AskAttachment, ClientRequest, DirectoryEntry, FileEntry, Message, ServerMessage,
    SessionSummary, TokenUsage, WorkspaceSummary,
};
use inner::Command;

/// Alias for a [`Result`](std::result::Result) with this crate's error type.
pub type Result<T> = std::result::Result<T, Error>;

/// Model and provider the server was started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    /// Model name, e.g. `gpt-4o`.
    pub model: String,
    /// Provider name, e.g. `openai`.
    pub provider: String,
    /// The working directory the server's agent operates in (absolute).
    pub working_directory: String,
    pub workspaces: Vec<WorkspaceSummary>,
    pub active_workspace: String,
    /// Stable identity of the server's session store; empty on older servers.
    pub store_id: String,
}

/// The session's context usage against the agent's context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Tokens the conversation occupies: the provider-reported prompt size
    /// of the last request plus an estimate of everything added since, or a
    /// local estimate when nothing was measured yet (see [`Usage::measured`]);
    /// `0` when the server has no session to measure.
    pub used_tokens: u64,
    /// The agent's context window in tokens; `0` when unknown.
    pub context_limit: u64,
    /// Whether an ask is currently running on the connection. When `true`,
    /// the numeric fields are `0` because the running ask holds the agent
    /// lock; query again once it finishes. `0/0` with `busy: false` means
    /// the connection has no session yet.
    pub busy: bool,
    /// Provider-reported token accounting accumulated across the session
    /// (uncached input, cache hits, cache writes, output). `None` until the
    /// provider reports usage; from it, `TokenUsage::cache_hit_rate_percent`
    /// gives the session cache-hit rate.
    pub provider_usage: Option<TokenUsage>,
    /// Whether `used_tokens` is anchored to a provider-reported prompt size.
    /// `false` means a local character-based estimate.
    pub measured: bool,
}

/// Errors produced by the client.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    /// The transport failed (connect error, IO error, WebSocket error).
    #[error("connection error: {0}")]
    Connection(String),
    /// The server reported an error for this request.
    #[error("server error: {0}")]
    Server(String),
    /// The server sent an unexpected frame.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// An ask is already running on this connection; interrupt it first.
    #[error("an ask is already in progress; interrupt it first")]
    Busy,
    /// The server rejected the authentication token.
    #[error("authentication failed: {0}")]
    Auth(String),
    /// The ask was aborted by [`Client::interrupt`](Client::interrupt); the
    /// server does not send a terminal frame for it, so the ask's stream
    /// ends with this error instead.
    #[error("the ask was interrupted")]
    Interrupted,
}

/// Handle to a running connection actor. Cloning is cheap; all clones share
/// one connection, and the connection closes when all handles are dropped or
/// [`Client::close`] completes.
/// One profile-aware `list_agents` reply.
#[derive(Debug, Clone)]
pub struct AgentProfileList {
    pub profiles: Vec<gewu_protocol::ProfileSummary>,
    pub profile_revision: Option<u64>,
    pub active_profile: Option<gewu_protocol::ProfileIdentity>,
}

#[derive(Clone)]
pub struct Client {
    commands: mpsc::Sender<Command>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
}

/// Builder for an [`ask`](Client::ask) with optional session/agent fields.
#[must_use = "call `.send().await` on the builder to start the ask"]
pub struct AskBuilder<'a> {
    client: &'a Client,
    prompt: String,
    session_id: Option<String>,
    agent: Option<String>,
    workspace: Option<String>,
    attachments: Vec<AskAttachment>,
}

impl Client {
    /// Task control uses ordinary correlated requests, never the active ask slot.
    pub async fn task(
        &self,
        owner: &str,
        action: gewu_protocol::TaskAction,
    ) -> Result<gewu_protocol::TaskReply> {
        match self
            .request(ClientRequest::task(
                self.next_correlation_id(),
                owner,
                action,
            ))
            .await?
        {
            ServerMessage::Task { result, .. } => Ok(result),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "task")),
        }
    }

    /// Admit one input. Reuse input_id with the identical payload after a lost reply.
    pub async fn submit_task(
        &self,
        owner: &str,
        input_id: &str,
        request: gewu_protocol::TaskRequest,
    ) -> Result<gewu_protocol::TaskReceipt> {
        match self
            .task(
                owner,
                gewu_protocol::TaskAction::Submit {
                    input_id: input_id.into(),
                    request,
                },
            )
            .await?
        {
            gewu_protocol::TaskReply::Receipt(receipt) if receipt.input_id == input_id => {
                Ok(receipt)
            }
            _ => Err(Error::Protocol("expected this task input's receipt".into())),
        }
    }

    /// Wait only for the period covering this input. Timeout/drop does not cancel it.
    pub async fn wait_task(
        &self,
        owner: &str,
        receipt: &gewu_protocol::TaskReceipt,
        timeout_ms: u64,
    ) -> Result<gewu_protocol::TaskReport> {
        match self
            .task(
                owner,
                gewu_protocol::TaskAction::Wait {
                    receipt: receipt.clone(),
                    timeout_ms,
                },
            )
            .await?
        {
            gewu_protocol::TaskReply::Report(report)
                if report.owner_session_id == owner
                    && report.task_id == receipt.task_id
                    && report.input_ids.contains(&receipt.input_id) =>
            {
                Ok(report)
            }
            _ => Err(Error::Protocol(
                "report does not cover this task input".into(),
            )),
        }
    }

    pub async fn task_status(
        &self,
        owner: &str,
        task_id: &str,
        input_id: Option<String>,
    ) -> Result<gewu_protocol::TaskStatus> {
        match self
            .task(
                owner,
                gewu_protocol::TaskAction::Status {
                    task_id: task_id.into(),
                    input_id,
                },
            )
            .await?
        {
            gewu_protocol::TaskReply::Status(status) if status.task_id == task_id => Ok(status),
            _ => Err(Error::Protocol("expected this task's status".into())),
        }
    }

    pub async fn cancel_task(
        &self,
        owner: &str,
        task_id: &str,
    ) -> Result<gewu_protocol::TaskStatus> {
        match self
            .task(
                owner,
                gewu_protocol::TaskAction::Cancel {
                    task_id: task_id.into(),
                },
            )
            .await?
        {
            gewu_protocol::TaskReply::Status(status) if status.task_id == task_id => Ok(status),
            _ => Err(Error::Protocol(
                "expected this task's cancellation status".into(),
            )),
        }
    }

    pub async fn read_task_report(
        &self,
        owner: &str,
        task_id: &str,
        report_id: &str,
        cursor: usize,
        limit: usize,
    ) -> Result<gewu_protocol::TaskReportPage> {
        match self
            .task(
                owner,
                gewu_protocol::TaskAction::ReadReport {
                    task_id: task_id.into(),
                    report_id: report_id.into(),
                    cursor,
                    limit,
                },
            )
            .await?
        {
            gewu_protocol::TaskReply::Page(page)
                if page.report.task_id == task_id && page.report.report_id == report_id =>
            {
                Ok(page)
            }
            _ => Err(Error::Protocol("expected this task's report page".into())),
        }
    }

    pub async fn detach_bash(
        &self,
        owner: &str,
        invocation_id: &str,
    ) -> Result<gewu_protocol::BashDetachResult> {
        let request = ClientRequest::detach_bash(self.next_correlation_id(), owner, invocation_id);
        match self.request(request).await? {
            ServerMessage::BashDetached { result, .. } if result.invocation_id == invocation_id => {
                Ok(result)
            }
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "bash_detached")),
        }
    }

    pub async fn observe(
        &self,
        owner: &str,
        query: gewu_protocol::Observation,
    ) -> Result<serde_json::Value> {
        let request = ClientRequest::observe(self.next_correlation_id(), owner, query);
        match self.request(request).await? {
            ServerMessage::Observation { result, .. } => Ok(result),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "observation")),
        }
    }

    pub async fn list_bash_jobs(&self, owner: &str) -> Result<Vec<gewu_protocol::BashJobSummary>> {
        let request = ClientRequest::list_bash_jobs(self.next_correlation_id(), owner);
        match self.request(request).await? {
            ServerMessage::BashJobs {
                session_id, jobs, ..
            } if session_id == owner => Ok(jobs),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "bash_jobs")),
        }
    }
    pub async fn expert(
        &self,
        workspace: impl Into<String>,
        action: gewu_protocol::expert::ExpertAction,
    ) -> Result<serde_json::Value> {
        match self
            .request(
                ClientRequest::expert(self.next_correlation_id(), action).with_workspace(workspace),
            )
            .await?
        {
            ServerMessage::Expert { result, .. } => Ok(result),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "expert")),
        }
    }

    pub async fn workflow(
        &self,
        workspace: impl Into<String>,
        action: gewu_protocol::workflow::WorkflowAction,
    ) -> Result<serde_json::Value> {
        match self
            .request(
                ClientRequest::workflow(self.next_correlation_id(), action)
                    .with_workspace(workspace),
            )
            .await?
        {
            ServerMessage::Workflow { result, .. } => Ok(result),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "workflow")),
        }
    }

    /// Observe this session across turn boundaries until the connection closes.
    pub async fn watch_session(&self, session_id: impl Into<String>) -> Result<AskStream> {
        let request = ClientRequest::subscribe_session(self.next_correlation_id(), session_id);
        self.watch(request).await
    }

    /// Observe one owned child on a dedicated connection; never replaces a parent watch.
    pub async fn watch_task(&self, owner: &str, task_id: &str) -> Result<AskStream> {
        self.watch(ClientRequest::task(
            self.next_correlation_id(),
            owner,
            gewu_protocol::TaskAction::Subscribe {
                task_id: task_id.into(),
            },
        ))
        .await
    }

    async fn watch(&self, request: ClientRequest) -> Result<AskStream> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::Subscribe {
                request,
                stream: tx,
            })
            .await
            .map_err(|_| Error::Connection("connection closed".into()))?;
        Ok(AskStream::new(rx.await.map_err(|_| {
            Error::Connection("connection closed".into())
        })??))
    }
    /// Restore a session's current transcript and attach to its active turn.
    pub async fn subscribe_session(&self, session_id: impl Into<String>) -> Result<AskStream> {
        let request = ClientRequest::subscribe_session(self.next_correlation_id(), session_id);
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::Ask {
                request,
                stream: tx,
            })
            .await
            .map_err(|_| Error::Connection("connection closed".into()))?;
        Ok(AskStream::new(rx.await.map_err(|_| {
            Error::Connection("connection closed".into())
        })??))
    }
    pub async fn revert_chat(
        &self,
        turn: Option<usize>,
        undo: bool,
    ) -> Result<(String, Vec<Message>)> {
        match self
            .request(ClientRequest::revert_chat(
                self.next_correlation_id(),
                turn,
                undo,
            ))
            .await?
        {
            ServerMessage::Session {
                session_id,
                messages,
                ..
            } => Ok((session_id, messages)),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "session")),
        }
    }
    /// Switch profiles on a session, retaining its stored history. The flag
    /// is true when a running turn deferred the switch to its end; `tools`
    /// then still describes the profile in force until that point.
    pub async fn switch_agent(
        &self,
        agent: impl Into<String>,
    ) -> Result<(String, Vec<String>, bool)> {
        let (id, tools, pending, _) = self.switch_agent_at(agent, None).await?;
        Ok((id, tools, pending))
    }

    /// Switch profiles, optionally fencing the session's expected revision.
    pub async fn switch_agent_at(
        &self,
        agent: impl Into<String>,
        expected_revision: Option<u64>,
    ) -> Result<(
        String,
        Vec<String>,
        bool,
        Option<gewu_protocol::ProfileIdentity>,
    )> {
        self.switch_agent_at_with_base(agent, expected_revision, None)
            .await
    }

    pub async fn switch_agent_at_with_base(
        &self,
        agent: impl Into<String>,
        expected_revision: Option<u64>,
        base: Option<String>,
    ) -> Result<(
        String,
        Vec<String>,
        bool,
        Option<gewu_protocol::ProfileIdentity>,
    )> {
        let mut request = ClientRequest::switch_agent(self.next_correlation_id(), agent);
        if let Some(revision) = expected_revision {
            request = request.with_expected_profile_revision(revision);
        }
        if let Some(base) = base {
            request = request.with_profile_base(base);
        }
        match self.request(request).await? {
            ServerMessage::AgentSwitched {
                session_id,
                tools,
                pending,
                profile,
                ..
            } => Ok((session_id, tools, pending, profile)),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "agent_switched")),
        }
    }

    /// Installed/selectable profiles with the session's active identity and revision.
    pub async fn list_profiles(&self, session_id: Option<&str>) -> Result<AgentProfileList> {
        let mut request = ClientRequest::list_agents(self.next_correlation_id());
        if let Some(session_id) = session_id {
            request = request.with_session(session_id);
        }
        match self.request(request).await? {
            ServerMessage::Agents {
                profiles,
                profile_revision,
                active_profile,
                ..
            } => Ok(AgentProfileList {
                profiles,
                profile_revision,
                active_profile,
            }),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "agents")),
        }
    }
    /// Every switchable model as `endpoint/model` selectors with display labels.
    pub async fn list_models(&self) -> Result<Vec<gewu_protocol::ModelSummary>> {
        let request = ClientRequest::list_models(self.next_correlation_id());
        match self.request(request).await? {
            ServerMessage::Models { models, .. } => Ok(models),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "models")),
        }
    }
    /// Switch the LLM model on a session, retaining its stored history.
    /// Returns the session id, the new model's display label, the session's
    /// explicit reasoning effort after the switch, and whether a running
    /// turn deferred the switch to its end.
    pub async fn switch_model(
        &self,
        model: impl Into<String>,
    ) -> Result<(String, String, Option<String>, bool)> {
        let request = ClientRequest::switch_model(self.next_correlation_id(), model);
        match self.request(request).await? {
            ServerMessage::ModelSwitched {
                session_id,
                label,
                reasoning_effort,
                pending,
                ..
            } => Ok((session_id, label, reasoning_effort, pending)),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "model_switched")),
        }
    }
    /// Change the explicit reasoning effort on a session. `None` selects the
    /// model's configured default; passing
    /// [`gewu_protocol::PROVIDER_DEFAULT_EFFORT`] lets the provider choose.
    /// Returns the session id, the effort the server applied, and whether a
    /// running turn deferred the switch to its end.
    pub async fn switch_reasoning_effort(
        &self,
        effort: Option<&str>,
    ) -> Result<(String, Option<String>, bool)> {
        let request = ClientRequest::switch_reasoning_effort(
            self.next_correlation_id(),
            effort.map(str::to_string),
        );
        match self.request(request).await? {
            ServerMessage::ReasoningEffortSwitched {
                session_id,
                effort,
                pending,
                ..
            } => Ok((session_id, effort, pending)),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "reasoning_effort_switched")),
        }
    }
    /// Connect over TCP (newline-delimited JSON; the server listens on
    /// port 8421 by default).
    pub async fn tcp(host: &str, port: u16) -> Result<Self> {
        Self::tcp_with_token(host, port, None).await
    }

    /// Connect over TCP, authenticating with `token` when the server runs
    /// with `--token`.
    pub async fn tcp_with_token(host: &str, port: u16, token: Option<&str>) -> Result<Self> {
        let conn = connection::Connection::tcp(&format!("{host}:{port}")).await?;
        let conn = authenticate(conn, token).await?;
        Ok(Self::spawn(conn))
    }

    /// Connect over WebSocket (`ws://` or `wss://`; the server listens on
    /// port 8420 by default).
    pub async fn websocket(url: &str) -> Result<Self> {
        Self::websocket_with_token(url, None).await
    }

    /// Connect over WebSocket, authenticating with `token` when the server
    /// runs with `--token`.
    pub async fn websocket_with_token(url: &str, token: Option<&str>) -> Result<Self> {
        let conn = connection::Connection::websocket(url).await?;
        let conn = authenticate(conn, token).await?;
        Ok(Self::spawn(conn))
    }

    fn spawn(conn: connection::Connection) -> Self {
        let (tx, rx) = mpsc::channel::<Command>(64);
        tokio::spawn(inner::run(inner::Inner::new(conn, rx)));
        Self {
            commands: tx,
            next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        }
    }

    fn next_correlation_id(&self) -> serde_json::Value {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        serde_json::Value::Number(id.into())
    }

    /// Begin an ask. The returned builder is completed with
    /// [`AskBuilder::send`], which returns an [`AskStream`] yielding the
    /// agent's frames until the ask completes (terminal `result`) or fails
    /// (terminal `error`).
    ///
    /// Only one ask may run per connection at a time; starting another
    /// returns [`Error::Busy`] until it completes or
    /// [`interrupt`](Client::interrupt) is called.
    pub fn ask(&self, prompt: impl Into<String>) -> AskBuilder<'_> {
        AskBuilder {
            client: self,
            prompt: prompt.into(),
            session_id: None,
            agent: None,
            workspace: None,
            attachments: Vec::new(),
        }
    }

    /// Interrupt the running ask, if any. Resolves once the server has
    /// aborted it; the aborted ask's own stream ends with
    /// [`Error::Interrupted`] (the `interrupted` frame is delivered on this
    /// interrupt's correlation id), and the connection accepts a new ask.
    pub async fn interrupt(&self) -> Result<()> {
        let request = ClientRequest::interrupt(self.next_correlation_id());
        self.request(request).await.map(|_| ())
    }

    /// Stop a session without attaching a transcript or changing this connection's view.
    pub async fn interrupt_session(&self, session_id: &str) -> Result<()> {
        match self
            .request(ClientRequest::interrupt(self.next_correlation_id()).with_session(session_id))
            .await?
        {
            ServerMessage::Interrupted { .. } => Ok(()),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "interrupted")),
        }
    }

    /// Release a session's running work (its turn, owned child tasks and
    /// managed commands) without deleting its stored history, so a later view
    /// can reopen it and delegate again.
    pub async fn close_session(&self, session_id: &str) -> Result<()> {
        match self
            .request(ClientRequest::close_session(
                self.next_correlation_id(),
                session_id,
            ))
            .await?
        {
            ServerMessage::Interrupted { .. } => Ok(()),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "interrupted")),
        }
    }

    /// Inject a steering message into this connection's running ask.
    ///
    /// The message joins the conversation at the agent's next round
    /// boundary and also arrives as a `steered` agent event on the ask's
    /// stream. Fails when no ask is running.
    pub async fn steer(&self, text: impl Into<String>) -> Result<()> {
        let request = ClientRequest::steer(self.next_correlation_id(), text);
        match self.request(request).await? {
            ServerMessage::Steered { .. } => Ok(()),
            other => Err(unexpected(other, "steered")),
        }
    }

    /// Answer a pending `question` tool call. `answers` holds one label list
    /// per question, in ask order; an empty list means "Unanswered".
    pub async fn reply_question(
        &self,
        request_id: impl Into<String>,
        answers: Vec<Vec<String>>,
    ) -> Result<()> {
        let request =
            ClientRequest::question_reply(self.next_correlation_id(), request_id, answers);
        match self.request(request).await? {
            ServerMessage::QuestionReplied { .. } => Ok(()),
            other => Err(unexpected(other, "question_replied")),
        }
    }

    /// Dismiss a pending `question` tool call without answering it.
    pub async fn reject_question(&self, request_id: impl Into<String>) -> Result<()> {
        let request = ClientRequest::question_reject(self.next_correlation_id(), request_id);
        match self.request(request).await? {
            ServerMessage::QuestionReplied { .. } => Ok(()),
            other => Err(unexpected(other, "question_replied")),
        }
    }

    /// List the tool names available to this connection's agent.
    pub async fn list_tools(&self) -> Result<Vec<String>> {
        let request = ClientRequest::list_tools(self.next_correlation_id());
        match self.request(request).await? {
            ServerMessage::Tools { tools, .. } => Ok(tools),
            other => Err(unexpected(other, "tools")),
        }
    }

    pub async fn plugin(
        &self,
        workspace: String,
        action: gewu_protocol::plugin::HostAction,
    ) -> Result<serde_json::Value> {
        let request = ClientRequest {
            id: self.next_correlation_id().into(),
            op: gewu_protocol::Op::Plugin(action),
            session_id: None,
            before_id: None,
            page_limit: None,
            agent: None,
            workspace: Some(workspace),
            attachments: Vec::new(),
            expected_profile_revision: None,
            profile_bindings: None,
            profile_environment: None,
            profile_base: None,
        };
        match self.request(request).await? {
            ServerMessage::Plugin { result, .. } => Ok(result),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "plugin")),
        }
    }

    pub async fn list_files(&self, path: impl Into<String>) -> Result<Vec<FileEntry>> {
        let path = path.into();
        let request = ClientRequest::list_files(self.next_correlation_id(), path.clone());
        match self.request(request).await? {
            ServerMessage::Files { entries, .. } => Ok(entries),
            other => Err(unexpected(other, "files")),
        }
    }

    pub async fn read_file(&self, path: impl Into<String>) -> Result<(String, bool)> {
        let path = path.into();
        let request = ClientRequest::read_file(self.next_correlation_id(), path);
        match self.request(request).await? {
            ServerMessage::FileContent {
                content, truncated, ..
            } => Ok((content, truncated)),
            other => Err(unexpected(other, "file_content")),
        }
    }

    /// Write (create or overwrite) a file in the server's working-directory
    /// root. `path` must be a bare file name; returns the name used and the
    /// number of bytes written.
    pub async fn write_file(&self, path: impl Into<String>, bytes: &[u8]) -> Result<(String, u64)> {
        use base64::Engine as _;
        let content_base64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        let request = ClientRequest::write_file(self.next_correlation_id(), path, content_base64);
        match self.request(request).await? {
            ServerMessage::FileWritten { path, bytes, .. } => Ok((path, bytes)),
            other => Err(unexpected(other, "file_written")),
        }
    }

    /// Store a file in the session's attachment store (outside every
    /// workspace); asks reference the returned name.
    pub async fn upload_attachment(
        &self,
        name: impl Into<String>,
        bytes: &[u8],
    ) -> Result<(String, String)> {
        use base64::Engine as _;
        let content_base64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        let request =
            ClientRequest::upload_attachment(self.next_correlation_id(), name, content_base64);
        match self.request(request).await? {
            ServerMessage::AttachmentStored { name, path, .. } => Ok((name, path)),
            other => Err(unexpected(other, "attachment_stored")),
        }
    }

    /// List the available agent profiles (build/explore/general).
    pub async fn list_agents(&self) -> Result<Vec<String>> {
        let request = ClientRequest::list_agents(self.next_correlation_id());
        match self.request(request).await? {
            ServerMessage::Agents { agents, .. } => Ok(agents),
            other => Err(unexpected(other, "agents")),
        }
    }

    /// Save a display name without changing the session's history or identity.
    pub async fn rename_session(&self, session_id: &str, name: String) -> Result<String> {
        let mut request = ClientRequest::get_session(self.next_correlation_id(), session_id);
        request.op = gewu_protocol::Op::RenameSession { name };
        match self.request(request).await? {
            ServerMessage::SessionRenamed { title, .. } => Ok(title),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "session_renamed")),
        }
    }

    pub async fn rename_workspace(
        &self,
        workspace: &str,
        name: String,
    ) -> Result<WorkspaceSummary> {
        let mut request = ClientRequest::list_sessions(self.next_correlation_id());
        request.op = gewu_protocol::Op::RenameWorkspace { name };
        request.workspace = Some(workspace.into());
        match self.request(request).await? {
            ServerMessage::WorkspaceRenamed { workspace, .. } => Ok(workspace),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "workspace_renamed")),
        }
    }

    /// List persisted conversation sessions, newest first.
    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        let request = ClientRequest::list_sessions(self.next_correlation_id());
        match self.request(request).await? {
            ServerMessage::Sessions { sessions, .. } => Ok(sessions),
            other => Err(unexpected(other, "sessions")),
        }
    }

    pub async fn fork_session(&self, session_id: &str) -> Result<SessionSummary> {
        let request = ClientRequest::fork_session(self.next_correlation_id(), session_id);
        match self.request(request).await? {
            ServerMessage::Forked { session, .. } => Ok(session),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "forked")),
        }
    }

    /// Load one persisted session's messages, oldest first.
    pub async fn get_session(&self, session_id: impl Into<String>) -> Result<Vec<Message>> {
        let request = ClientRequest::get_session(self.next_correlation_id(), session_id);
        match self.request(request).await? {
            ServerMessage::Session { messages, .. } => Ok(messages),
            other => Err(unexpected(other, "session")),
        }
    }

    pub async fn get_session_page(
        &self,
        session_id: impl Into<String>,
        before_id: Option<i64>,
        limit: u32,
    ) -> Result<(Vec<Message>, Option<i64>)> {
        let request = ClientRequest::get_session_page(
            self.next_correlation_id(),
            session_id,
            before_id,
            limit,
        );
        match self.request(request).await? {
            ServerMessage::SessionPage {
                messages,
                next_cursor,
                ..
            } => Ok((messages, next_cursor)),
            other => Err(unexpected(other, "session_page")),
        }
    }

    /// Delete a persisted session's messages from the store.
    pub async fn delete_session(&self, session_id: impl Into<String>) -> Result<()> {
        let request = ClientRequest::delete_session(self.next_correlation_id(), session_id);
        match self.request(request).await? {
            ServerMessage::Deleted { .. } => Ok(()),
            other => Err(unexpected(other, "deleted")),
        }
    }

    /// Liveness check.
    pub async fn ping(&self) -> Result<()> {
        let request = ClientRequest::ping(self.next_correlation_id());
        self.request(request).await.map(|_| ())
    }

    /// The model, provider, and workspace catalog the server runs with.
    pub async fn info(&self) -> Result<ServerInfo> {
        let request = ClientRequest::info(self.next_correlation_id());
        self.info_request(request).await
    }

    /// Query server/session metadata for a particular persisted session.
    pub async fn info_for_session(&self, session_id: &str) -> Result<ServerInfo> {
        let request = ClientRequest::info(self.next_correlation_id()).with_session(session_id);
        self.info_request(request).await
    }

    async fn info_request(&self, request: ClientRequest) -> Result<ServerInfo> {
        match self.request(request).await? {
            ServerMessage::Info {
                model,
                provider,
                working_directory,
                workspaces,
                active_workspace,
                store_id,
                ..
            } => Ok(ServerInfo {
                model,
                provider,
                working_directory,
                workspaces,
                active_workspace,
                store_id,
            }),
            other => Err(unexpected(other, "info")),
        }
    }

    /// Switch the active filesystem root on an idle session.
    pub async fn switch_workspace(
        &self,
        workspace: impl Into<String>,
    ) -> Result<(String, WorkspaceSummary)> {
        let request = ClientRequest::switch_workspace(self.next_correlation_id(), workspace);
        match self.request(request).await? {
            ServerMessage::WorkspaceSwitched {
                session_id,
                workspace,
                ..
            } => Ok((session_id, workspace)),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "workspace_switched")),
        }
    }

    /// Browse direct directories on the GeWu server host.
    pub async fn browse_workspace(
        &self,
        path: impl Into<String>,
    ) -> Result<(String, Option<String>, Vec<DirectoryEntry>)> {
        let request = ClientRequest::browse_workspace(self.next_correlation_id(), path);
        match self.request(request).await? {
            ServerMessage::Directories {
                path,
                parent,
                entries,
                ..
            } => Ok((path, parent, entries)),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "directories")),
        }
    }

    /// Add and select a server-host directory for this session.
    pub async fn add_workspace(
        &self,
        path: impl Into<String>,
    ) -> Result<(String, WorkspaceSummary)> {
        let request = ClientRequest::add_workspace(self.next_correlation_id(), path);
        match self.request(request).await? {
            ServerMessage::WorkspaceAdded {
                session_id,
                workspace,
                ..
            } => Ok((session_id, workspace)),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "workspace_added")),
        }
    }

    /// Record a directory for future workspace pickers without touching any
    /// session.
    pub async fn remember_workspace(&self, path: impl Into<String>) -> Result<WorkspaceSummary> {
        let request = ClientRequest::remember_workspace(self.next_correlation_id(), path);
        match self.request(request).await? {
            ServerMessage::WorkspaceRemembered { workspace, .. } => Ok(workspace),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "workspace_remembered")),
        }
    }

    /// Close a workspace so it is no longer offered in the picker.
    pub async fn forget_workspace(&self, workspace: impl Into<String>) -> Result<String> {
        let request = ClientRequest::forget_workspace(self.next_correlation_id(), workspace);
        match self.request(request).await? {
            ServerMessage::WorkspaceForgotten { workspace, .. } => Ok(workspace),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "workspace_forgotten")),
        }
    }

    /// Offer a closed workspace again.
    pub async fn restore_workspace(
        &self,
        workspace: impl Into<String>,
    ) -> Result<WorkspaceSummary> {
        let request = ClientRequest::restore_workspace(self.next_correlation_id(), workspace);
        match self.request(request).await? {
            ServerMessage::WorkspaceRestored { workspace, .. } => Ok(workspace),
            ServerMessage::Error { error, .. } => Err(Error::Server(error)),
            other => Err(unexpected(other, "workspace_restored")),
        }
    }

    /// The session's context usage against the agent's context window.
    ///
    /// Pass the session id to have the server create/load that session before
    /// measuring (so a resumed conversation reports real numbers). While an
    /// ask is streaming the reply carries zeros with `busy: true` — query
    /// when idle, or check [`Usage::busy`].
    pub async fn usage(&self, session_id: Option<&str>) -> Result<Usage> {
        let mut request = ClientRequest::usage(self.next_correlation_id());
        if let Some(session_id) = session_id {
            request = request.with_session(session_id);
        }
        match self.request(request).await? {
            ServerMessage::Usage {
                used_tokens,
                context_limit,
                busy,
                provider_usage,
                measured,
                ..
            } => Ok(Usage {
                used_tokens,
                context_limit,
                busy,
                provider_usage,
                measured,
            }),
            other => Err(unexpected(other, "usage")),
        }
    }

    /// The session id handling this connection's conversation, once known
    /// (i.e. after an ask has started). Persist it to resume the same
    /// conversation later via [`AskBuilder::session_id`].
    pub async fn session_id(&self) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::GetSession { reply: tx })
            .await
            .ok()?;
        rx.await.ok().flatten()
    }

    /// Whether the connection actor has stopped — e.g. the upstream server
    /// restarted or the socket dropped. Calls on a closed client fail with
    /// [`Error::Connection`]; drop the handle and reconnect.
    pub fn is_closed(&self) -> bool {
        self.commands.is_closed()
    }

    /// Close the connection, detaching from any server-owned turn. Other `Client`
    /// clones become unusable too; in-flight calls fail with
    /// [`Error::Connection`].
    pub async fn close(&self) {
        let (tx, rx) = oneshot::channel();
        if self
            .commands
            .send(Command::Close { ack: tx })
            .await
            .is_err()
        {
            return; // already closed
        }
        let _ = rx.await;
    }

    /// Send a request and await its single reply frame.
    async fn request(&self, request: ClientRequest) -> Result<ServerMessage> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::Request { request, reply: tx })
            .await
            .map_err(|_| Error::Connection("client is closed".to_string()))?;
        rx.await
            .map_err(|_| Error::Connection("connection actor stopped".to_string()))?
    }
}

impl AskBuilder<'_> {
    /// Resume a specific session (honored when the connection's session is
    /// first created; otherwise the existing session keeps being used).
    pub fn session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Use a specific agent profile (honored when the connection's session
    /// is first created; defaults to the server's `build`).
    pub fn agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    /// Use a workspace when this ask creates the connection's session.
    pub fn workspace(mut self, workspace: impl Into<String>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    /// Attach files to this ask (inline base64 or workspace paths). The
    /// server resolves them into model-visible media parts.
    pub fn attachments(mut self, attachments: Vec<AskAttachment>) -> Self {
        self.attachments = attachments;
        self
    }

    /// Start the ask and return its event stream.
    pub async fn send(self) -> Result<AskStream> {
        let request = ClientRequest::ask(self.client.next_correlation_id(), self.prompt);
        let request = ClientRequest {
            session_id: self.session_id,
            agent: self.agent,
            workspace: self.workspace,
            attachments: self.attachments,
            ..request
        };
        let (tx, rx) = oneshot::channel();
        self.client
            .commands
            .send(Command::Ask {
                request,
                stream: tx,
            })
            .await
            .map_err(|_| Error::Connection("client is closed".to_string()))?;
        let handle = rx
            .await
            .map_err(|_| Error::Connection("connection actor stopped".to_string()))??;
        Ok(AskStream::new(handle))
    }
}

fn unexpected(msg: ServerMessage, expected: &str) -> Error {
    Error::Protocol(format!(
        "expected '{}' reply, got '{}'",
        expected,
        msg.kind()
    ))
}

/// Perform the `auth` handshake on a fresh connection, when a token is set.
///
/// No-op when `token` is `None` (servers without `--token` accept any first
/// request). Consumes and returns the connection so it can be handed to the
/// connection actor only after authentication succeeded.
async fn authenticate(
    mut conn: connection::Connection,
    token: Option<&str>,
) -> Result<connection::Connection> {
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return Ok(conn);
    };
    let request = ClientRequest::auth(0u64, token);
    conn.send(&request.to_line()).await?;
    loop {
        match conn.next_message().await {
            Some(Ok(line)) => match serde_json::from_str::<ServerMessage>(&line) {
                Ok(ServerMessage::Auth { ok: true, .. }) => return Ok(conn),
                Ok(ServerMessage::Auth { .. }) => {
                    return Err(Error::Auth("the server rejected the token".to_string()));
                }
                // Unrelated frames before the auth reply are ignored.
                Ok(_) => continue,
                Err(_) => continue,
            },
            Some(Err(e)) => return Err(e),
            None => {
                return Err(Error::Connection(
                    "connection closed during authentication".to_string(),
                ));
            }
        }
    }
}
