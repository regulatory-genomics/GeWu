//! Shared wire protocol for the GeWu server (`gewu-server serve`) and its
//! clients (the `gewu-client` crate, or any program speaking the protocol
//! directly).
//!
//! Every message in both directions is a single JSON object. On the TCP
//! transport messages are newline-delimited (one JSON object per line); on
//! WebSocket each message is one text frame containing one JSON object.
//!
//! # Client → Server
//!
//! ```json
//! {"id": "1", "op": "ask", "prompt": "List the rust files", "session_id": "optional", "agent": "build"}
//! {"id": "2", "op": "interrupt"}
//! {"id": "3", "op": "list_tools"}
//! {"id": "4", "op": "list_agents"}
//! {"id": "5", "op": "ping"}
//! ```
//!
//! `id` is a client-chosen correlation ID (any JSON value) echoed on every
//! reply. `session_id` and `agent` are optional and only honored when the
//! connection's session is first created (by the first request that needs
//! one); later requests reuse the session — a later request with a
//! *different* `session_id`/`agent` is rejected.
//!
//! When the server was started with a token (`gewu-server serve --token …`),
//! a connection must authenticate before any other operation:
//!
//! ```json
//! {"id": "0", "op": "auth", "token": "secret"}
//! ```
//!
//! # Server → Client
//!
//! ```json
//! {"type": "ready", "id": "1", "request_id": "c3f1...", "session_id": "s1", "agent": "build"}
//! {"type": "event", "id": "1", "request_id": "c3f1...", "event": {"type": "content_delta", "delta": "Hello"}}
//! {"type": "event", "id": "1", "request_id": "c3f1...", "event": {"type": "tool_start", "tool": "bash", "input": "{...}"}}
//! {"type": "result", "id": "1", "request_id": "c3f1...", "session_id": "s1", "response": "Done."}
//! {"type": "interrupted", "id": "1", "request_id": "c3f1..."}
//! {"type": "steered", "id": "7", "session_id": "s", "text": "focus on tests"}
//! {"type": "error", "id": "1", "error": "an ask is already in progress"}
//! {"type": "pong", "id": "5"}
//! {"type": "tools", "id": "3", "tools": ["read_file", "bash", "..."]}
//! {"type": "agents", "id": "4", "agents": ["build", "explore", "general"]}
//! {"type": "auth", "id": "0", "ok": true}
//! ```
//!
//! `event` payloads are serialized [`AgentEvent`]s (tagged with `"type"`:
//! `content_delta`, `reasoning_delta`, `tool_start`, `tool_progress`,
//! `tool_finish`, `usage`, `finish`, `error`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod content_v2;
pub mod expert;
pub mod expert_source;
pub mod expert_v2;
pub mod plugin;
pub mod release;
pub mod workflow;

pub use release::{
    Artifact, ExecutableHint, GeWuCompatibility, MarketplaceIndex, MarketplaceSignature, ProbeSpec,
    Provenance, Release, ReleaseSelectionError, Revocation, RuntimeManifest, RuntimePlan,
    RuntimeProvider, RuntimeRef, SignedMarketplaceIndex, SystemRequirements, Target,
};

pub use gewu_core::question::{Question, QuestionOption};
pub use gewu_core::types::ExecutionLink;
pub use gewu_core::types::{
    AgentEvent, ContentPart, FunctionCall, Message, TokenUsage, ToolCall, summarize_tool_input,
};
pub use gewu_core::types::{BashJobStatus, BashJobSummary};
pub use gewu_core::types::{TaskReceipt, TaskReport, TaskReportPage, TaskRequest, TaskStatus};

/// Operations a client can request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Task(TaskAction),
    Expert(expert::ExpertAction),
    Workflow(workflow::WorkflowAction),
    BashDetach {
        invocation_id: String,
    },
    Observe(Observation),
    ListBashJobs,
    Plugin(plugin::HostAction),
    RevertChat {
        turn: Option<usize>,
        undo: bool,
    },
    /// Run an agent turn with the given prompt; events stream back.
    Ask {
        prompt: String,
        /// Declared tool allowlist, bound on the session's first ask.
        ///
        /// Built-in profiles expose a fixed tool set; this lets a harness
        /// running one of them ask for a strict subset. Names the profile
        /// cannot offer are reported back through `list_tools` rather than
        /// silently ignored, and a bound session rejects a different list.
        tools: Option<Vec<String>>,
    },
    /// Answer a pending `question` tool call. `answers` holds one label list
    /// per question, in the order the questions were asked.
    QuestionReply {
        request_id: String,
        answers: Vec<Vec<String>>,
    },
    /// Dismiss a pending `question` tool call without answering it.
    QuestionReject {
        request_id: String,
    },
    /// Attach to a session, restoring its live turn if one is running.
    SubscribeSession,
    /// Interrupt the currently running `ask` on this connection, if any.
    Interrupt,
    /// Inject a user message into the currently running `ask` (steering).
    /// The message joins the conversation at the next round boundary; it
    /// fails when no ask is running on the session.
    Steer {
        text: String,
    },
    AdmitPrompt {
        input_id: String,
        text: String,
        delivery: PromptDelivery,
    },
    /// List the tool names available to the agent.
    ListTools,
    /// Explicitly change the active profile without replacing the conversation.
    SwitchAgent {
        agent: String,
    },
    /// List visible files and directories directly within a working-directory path.
    ListFiles {
        path: String,
    },
    /// Read a bounded text file within the working directory.
    ReadFile {
        path: String,
    },
    /// Write a base64-encoded file into the working-directory root. The
    /// path must be a bare file name; existing files are overwritten.
    WriteFile {
        path: String,
        content_base64: String,
    },
    /// Store a base64-encoded file in the session's attachment store (a
    /// server-owned directory outside any workspace). Attached asks
    /// reference the stored file by name.
    UploadAttachment {
        name: String,
        content_base64: String,
    },
    /// List the available agent profiles (build/explore/general).
    ListAgents,
    /// List the model selectors available for [`Op::SwitchModel`].
    ListModels,
    /// Switch the connection session's LLM model without replacing the
    /// conversation. `model` is a catalog selector (`endpoint/model`).
    SwitchModel {
        model: String,
    },
    /// Change the connection session's reasoning effort. `None` selects the
    /// model's configured default; [`PROVIDER_DEFAULT_EFFORT`] leaves the
    /// choice to the provider.
    SwitchReasoningEffort {
        effort: Option<String>,
    },
    /// Switch the session's active filesystem workspace root.
    SwitchWorkspace {
        workspace: String,
    },
    /// Browse direct child directories on the GeWu server host.
    BrowseWorkspace {
        path: String,
    },
    /// Add and select a server-host directory for the current session.
    AddWorkspace {
        path: String,
    },
    /// Record a server-host directory for the workspace picker without
    /// creating or switching a session.
    RememberWorkspace {
        path: String,
    },
    /// Close a workspace: keep it out of the offered list until it is
    /// re-opened. The workspace id is carried in [`ClientRequest::workspace`].
    ForgetWorkspace,
    /// Offer a closed workspace again. The workspace id is carried in
    /// [`ClientRequest::workspace`].
    RestoreWorkspace,
    /// List persisted conversation sessions, newest first.
    ListSessions,
    /// Load one persisted session's messages. The session id is carried in
    /// [`ClientRequest::session_id`].
    GetSession,
    GetSessionPage,
    /// Delete one persisted session's messages. The session id is carried in
    /// [`ClientRequest::session_id`].
    DeleteSession,
    ForkSession,
    /// Release a session's running work (its turn, owned child tasks and
    /// managed commands) without deleting its stored history. The session id
    /// is carried in [`ClientRequest::session_id`].
    CloseSession,
    RenameSession {
        name: String,
    },
    RenameWorkspace {
        name: String,
    },
    /// Report the model and provider the server was started with.
    Info,
    /// Report the current session's context usage (estimated tokens vs the
    /// agent's context limit). Creates the session when `session_id` is set.
    Usage,
    /// Liveness check.
    Ping,
    /// Authenticate the connection with the server's shared token. Required
    /// before any other operation when the server runs with `--token`.
    Auth {
        token: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptDelivery {
    Steer,
    Queue,
}

impl PromptDelivery {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::Queue => "queue",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TaskAction {
    /// Observe an owned child without activating or interrupting it.
    Subscribe {
        task_id: String,
    },
    Submit {
        input_id: String,
        request: TaskRequest,
    },
    Status {
        task_id: String,
        input_id: Option<String>,
    },
    ReadReport {
        task_id: String,
        report_id: String,
        #[serde(default)]
        cursor: usize,
        #[serde(default = "task_page_size")]
        limit: usize,
    },
    Wait {
        receipt: TaskReceipt,
        timeout_ms: u64,
    },
    Cancel {
        task_id: String,
    },
}

fn task_page_size() -> usize {
    16384
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "result", rename_all = "snake_case")]
pub enum TaskReply {
    Receipt(TaskReceipt),
    Status(TaskStatus),
    Report(TaskReport),
    Page(TaskReportPage),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Observation {
    ResourceUse {
        invocation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    Subagents {
        cursor: Option<i64>,
    },
    Subagent {
        child_session_id: String,
        cursor: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upper_bound: Option<i64>,
    },
    Bash {
        job_id: String,
        #[serde(default)]
        stderr: bool,
        #[serde(default)]
        cursor: usize,
        #[serde(default)]
        stop: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BashDetachResult {
    pub invocation_id: String,
    pub job_id: Option<String>,
    pub outcome: String,
    pub status: BashJobStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentSummary {
    pub session_id: String,
    pub profile: String,
    pub model: Option<String>,
    /// Short human label from the spawning request; empty for legacy rows.
    #[serde(default)]
    pub title: String,
}

/// Owner-scoped child view metadata; absent from ordinary session snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildSnapshot {
    pub owner_session_id: String,
    pub profile: String,
    pub available: bool,
    pub status: Option<TaskStatus>,
    pub period_id: String,
    /// Inclusive committed row boundary, excluding the current period's frames.
    pub history_upper: i64,
    /// Row IDs parallel to the public `messages` array.
    pub message_ids: Vec<i64>,
    pub next_cursor: Option<i64>,
}

/// One file attached to an [`Op::Ask`].
///
/// An attachment carries either inline base64 `data` (small screenshots and
/// PDFs, sent as model-visible media) or a workspace-relative `path` (files
/// already uploaded to the workspace; oversized or non-inlineable files are
/// passed to the agent as a path reference it can `read_file`). Exactly one
/// of the two must be set.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AskAttachment {
    /// Display name (e.g. the original file name).
    pub name: String,
    /// MIME type, e.g. `image/png` or `application/pdf`.
    pub mime_type: String,
    /// Inline base64-encoded file body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// Workspace-relative path of an already-uploaded file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// How a selectable agent profile is supplied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProfileSourceKind {
    Builtin,
    Config,
    Expert,
}

/// One selectable agent profile row in a `list_agents` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub id: String,
    pub label: String,
    pub source_kind: ProfileSourceKind,
    #[serde(default)]
    pub base: String,
    pub reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub selectable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The active profile identity carried by snapshots and switch acknowledgements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileIdentity {
    pub agent: String,
    pub source_kind: ProfileSourceKind,
    #[serde(default)]
    pub base: String,
    pub reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration_digest: Option<String>,
}

/// A request sent by a client, or received by the server.
///
/// Construct requests with the associated functions (`ask`, `interrupt`, ...)
/// and the builder-style `with_session` / `with_agent`, then serialize with
/// [`ClientRequest::to_line`] (TCP) or `serde_json::to_string` (WebSocket).
#[derive(Debug, Clone, PartialEq)]
pub struct ClientRequest {
    /// Client-assigned correlation ID echoed on every reply.
    pub id: Value,
    /// The requested operation.
    pub op: Op,
    /// Optional session ID, honored when the connection session is created.
    pub session_id: Option<String>,
    pub before_id: Option<i64>,
    pub page_limit: Option<u32>,
    /// Optional agent profile name, honored when the connection session is
    /// created (defaults to `build`).
    pub agent: Option<String>,
    /// Optional workspace id, honored only when the connection creates a new
    /// session. Existing sessions keep their persisted workspace.
    pub workspace: Option<String>,
    /// Files attached to an [`Op::Ask`]; empty for every other operation.
    pub attachments: Vec<AskAttachment>,
    /// Expected profile revision. Valid for `ask`, `switch_agent` and
    /// `switch_workspace`; other operations reject it.
    pub expected_profile_revision: Option<u64>,
    /// Skill/tool/data bindings for an explicit `switch_agent`.
    pub profile_bindings: Option<expert::ExpertBindings>,
    /// Runtime environment for an explicit `switch_agent`. The outer option
    /// distinguishes absent (`None`) from an explicit null (`Some(None)`).
    pub profile_environment: Option<Option<expert::ExpertEnvironment>>,
    /// Builtin execution mode used when selecting an Expert.
    pub profile_base: Option<String>,
}

/// Serialize in the protocol's wire format, e.g.
/// `{"id":1,"op":"ask","prompt":"hi","session_id":"s","agent":"build"}`.
impl Serialize for ClientRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let extra = self.session_id.is_some() as usize
            + if matches!(self.op, Op::RevertChat { .. }) {
                2
            } else {
                0
            }
            + (matches!(
                self.op,
                Op::SwitchAgent { .. }
                    | Op::SwitchModel { .. }
                    | Op::SwitchReasoningEffort { .. }
                    | Op::SwitchWorkspace { .. }
                    | Op::BrowseWorkspace { .. }
                    | Op::AddWorkspace { .. }
                    | Op::RememberWorkspace { .. }
                    | Op::ForgetWorkspace
                    | Op::RestoreWorkspace
                    | Op::RenameSession { .. }
                    | Op::RenameWorkspace { .. }
            )) as usize
            + self.agent.is_some() as usize
            + self.workspace.is_some() as usize
            + (!self.attachments.is_empty()) as usize
            + 3 * matches!(self.op, Op::AdmitPrompt { .. }) as usize
            + matches!(
                self.op,
                Op::Ask { .. }
                    | Op::Workflow(_)
                    | Op::Expert(_)
                    | Op::BashDetach { .. }
                    | Op::Plugin(_)
                    | Op::Observe(_)
                    | Op::Auth { .. }
                    | Op::Steer { .. }
                    | Op::ListFiles { .. }
                    | Op::ReadFile { .. }
                    | Op::WriteFile { .. }
                    | Op::UploadAttachment { .. }
            ) as usize
            + if matches!(
                self.op,
                Op::QuestionReply { .. } | Op::QuestionReject { .. }
            ) {
                2
            } else {
                0
            }
            + self.expected_profile_revision.is_some() as usize
            + self.profile_bindings.is_some() as usize
            + self.profile_environment.is_some() as usize
            + self.profile_base.is_some() as usize;
        let mut map = serializer.serialize_map(Some(2 + extra))?;
        map.serialize_entry("id", &self.id)?;
        match &self.op {
            Op::Expert(action) => {
                map.serialize_entry("op", "expert")?;
                map.serialize_entry("expert", action)?;
            }
            Op::Workflow(action) => {
                map.serialize_entry("op", "workflow")?;
                map.serialize_entry("workflow", action)?;
            }
            Op::BashDetach { invocation_id } => {
                map.serialize_entry("op", "bash_detach")?;
                map.serialize_entry("invocation_id", invocation_id)?;
            }
            Op::Observe(query) => {
                map.serialize_entry("op", "observe")?;
                map.serialize_entry("query", query)?;
            }
            Op::Task(action) => {
                map.serialize_entry("op", "task")?;
                map.serialize_entry("task", action)?;
            }
            Op::ListBashJobs => map.serialize_entry("op", "list_bash_jobs")?,
            Op::Plugin(action) => {
                map.serialize_entry("op", "plugin")?;
                map.serialize_entry("plugin", action)?;
            }
            Op::RevertChat { turn, undo } => {
                map.serialize_entry("op", "revert_chat")?;
                map.serialize_entry("turn", turn)?;
                map.serialize_entry("undo", undo)?;
            }
            Op::SwitchAgent { agent } => {
                map.serialize_entry("op", "switch_agent")?;
                map.serialize_entry("target_agent", agent)?;
            }
            Op::SwitchModel { model } => {
                map.serialize_entry("op", "switch_model")?;
                map.serialize_entry("model", model)?;
            }
            Op::SwitchReasoningEffort { effort } => {
                map.serialize_entry("op", "switch_reasoning_effort")?;
                map.serialize_entry("effort", effort)?;
            }
            Op::SwitchWorkspace { workspace } => {
                map.serialize_entry("op", "switch_workspace")?;
                map.serialize_entry("workspace", workspace)?;
            }
            Op::RenameSession { name } | Op::RenameWorkspace { name } => {
                map.serialize_entry(
                    "op",
                    if matches!(self.op, Op::RenameSession { .. }) {
                        "rename_session"
                    } else {
                        "rename_workspace"
                    },
                )?;
                map.serialize_entry("name", name)?;
            }
            Op::BrowseWorkspace { path } => {
                map.serialize_entry("op", "browse_workspace")?;
                map.serialize_entry("path", path)?;
            }
            Op::AddWorkspace { path } => {
                map.serialize_entry("op", "add_workspace")?;
                map.serialize_entry("path", path)?;
            }
            Op::RememberWorkspace { path } => {
                map.serialize_entry("op", "remember_workspace")?;
                map.serialize_entry("path", path)?;
            }
            Op::ForgetWorkspace => map.serialize_entry("op", "forget_workspace")?,
            Op::RestoreWorkspace => map.serialize_entry("op", "restore_workspace")?,
            Op::Ask { prompt, tools } => {
                map.serialize_entry("op", "ask")?;
                map.serialize_entry("prompt", prompt)?;
                if let Some(tools) = tools {
                    map.serialize_entry("tools", tools)?;
                }
                if !self.attachments.is_empty() {
                    map.serialize_entry("attachments", &self.attachments)?;
                }
            }
            Op::QuestionReply {
                request_id,
                answers,
            } => {
                map.serialize_entry("op", "question_reply")?;
                map.serialize_entry("request_id", request_id)?;
                map.serialize_entry("answers", answers)?;
            }
            Op::QuestionReject { request_id } => {
                map.serialize_entry("op", "question_reject")?;
                map.serialize_entry("request_id", request_id)?;
            }
            Op::Auth { token } => {
                map.serialize_entry("op", "auth")?;
                map.serialize_entry("token", token)?;
            }
            Op::ListFiles { path } => {
                map.serialize_entry("op", "list_files")?;
                map.serialize_entry("path", path)?;
            }
            Op::ReadFile { path } => {
                map.serialize_entry("op", "read_file")?;
                map.serialize_entry("path", path)?;
            }
            Op::WriteFile {
                path,
                content_base64,
            } => {
                map.serialize_entry("op", "write_file")?;
                map.serialize_entry("path", path)?;
                map.serialize_entry("content_base64", content_base64)?;
            }
            Op::UploadAttachment {
                name,
                content_base64,
            } => {
                map.serialize_entry("op", "upload_attachment")?;
                map.serialize_entry("name", name)?;
                map.serialize_entry("content_base64", content_base64)?;
            }
            Op::Interrupt => map.serialize_entry("op", "interrupt")?,
            Op::Steer { text } => {
                map.serialize_entry("op", "steer")?;
                map.serialize_entry("text", text)?;
            }
            Op::AdmitPrompt {
                input_id,
                text,
                delivery,
            } => {
                map.serialize_entry("op", "admit_prompt")?;
                map.serialize_entry("input_id", input_id)?;
                map.serialize_entry("text", text)?;
                map.serialize_entry("delivery", delivery)?;
            }
            Op::SubscribeSession => map.serialize_entry("op", "subscribe_session")?,
            Op::ListTools => map.serialize_entry("op", "list_tools")?,
            Op::ListAgents => map.serialize_entry("op", "list_agents")?,
            Op::ListModels => map.serialize_entry("op", "list_models")?,
            Op::ListSessions => map.serialize_entry("op", "list_sessions")?,
            Op::GetSession => map.serialize_entry("op", "get_session")?,
            Op::GetSessionPage => map.serialize_entry("op", "get_session_page")?,
            Op::DeleteSession => map.serialize_entry("op", "delete_session")?,
            Op::ForkSession => map.serialize_entry("op", "fork_session")?,
            Op::CloseSession => map.serialize_entry("op", "close_session")?,
            Op::Info => map.serialize_entry("op", "info")?,
            Op::Usage => map.serialize_entry("op", "usage")?,
            Op::Ping => map.serialize_entry("op", "ping")?,
        }
        if let Some(session_id) = &self.session_id {
            map.serialize_entry("session_id", session_id)?;
        }
        if let Some(before_id) = self.before_id {
            map.serialize_entry("before_id", &before_id)?;
        }
        if let Some(page_limit) = self.page_limit {
            map.serialize_entry("limit", &page_limit)?;
        }
        if let Some(agent) = &self.agent {
            map.serialize_entry("agent", agent)?;
        }
        if let Some(workspace) = &self.workspace {
            map.serialize_entry("workspace", workspace)?;
        }
        if let Some(revision) = self.expected_profile_revision {
            map.serialize_entry("expected_profile_revision", &revision)?;
        }
        if let Some(bindings) = &self.profile_bindings {
            map.serialize_entry("bindings", bindings)?;
        }
        if let Some(environment) = &self.profile_environment {
            map.serialize_entry("environment", environment)?;
        }
        if let Some(base) = &self.profile_base {
            map.serialize_entry("profile_base", base)?;
        }
        map.end()
    }
}

impl ClientRequest {
    pub fn task(id: impl Into<Value>, owner: &str, action: TaskAction) -> Self {
        Self::simple(id, Op::Task(action)).with_session(owner)
    }
    pub fn workflow(id: impl Into<Value>, action: workflow::WorkflowAction) -> Self {
        Self::simple(id, Op::Workflow(action))
    }

    pub fn expert(id: impl Into<Value>, action: expert::ExpertAction) -> Self {
        Self::simple(id, Op::Expert(action))
    }
    pub fn detach_bash(id: impl Into<Value>, owner: &str, invocation_id: &str) -> Self {
        Self::simple(
            id,
            Op::BashDetach {
                invocation_id: invocation_id.into(),
            },
        )
        .with_session(owner)
    }
    pub fn observe(id: impl Into<Value>, owner: &str, query: Observation) -> Self {
        Self::simple(id, Op::Observe(query)).with_session(owner)
    }
    pub fn list_bash_jobs(id: impl Into<Value>, owner: &str) -> Self {
        Self::simple(id, Op::ListBashJobs).with_session(owner)
    }
    pub fn revert_chat(id: impl Into<Value>, turn: Option<usize>, undo: bool) -> Self {
        Self::simple(id, Op::RevertChat { turn, undo })
    }
    pub fn switch_agent(id: impl Into<Value>, agent: impl Into<String>) -> Self {
        Self::simple(
            id,
            Op::SwitchAgent {
                agent: agent.into(),
            },
        )
    }
    /// Build a `switch_model` request (a configured `endpoint/model` selector).
    pub fn switch_model(id: impl Into<Value>, model: impl Into<String>) -> Self {
        Self::simple(
            id,
            Op::SwitchModel {
                model: model.into(),
            },
        )
    }
    /// Build a `switch_reasoning_effort` request. `None` selects the model's
    /// configured default effort; [`PROVIDER_DEFAULT_EFFORT`] leaves the
    /// choice to the provider.
    pub fn switch_reasoning_effort(id: impl Into<Value>, effort: Option<String>) -> Self {
        Self::simple(id, Op::SwitchReasoningEffort { effort })
    }
    pub fn switch_workspace(id: impl Into<Value>, workspace: impl Into<String>) -> Self {
        Self::simple(
            id,
            Op::SwitchWorkspace {
                workspace: workspace.into(),
            },
        )
    }
    pub fn browse_workspace(id: impl Into<Value>, path: impl Into<String>) -> Self {
        Self::simple(id, Op::BrowseWorkspace { path: path.into() })
    }
    pub fn add_workspace(id: impl Into<Value>, path: impl Into<String>) -> Self {
        Self::simple(id, Op::AddWorkspace { path: path.into() })
    }
    pub fn remember_workspace(id: impl Into<Value>, path: impl Into<String>) -> Self {
        Self::simple(id, Op::RememberWorkspace { path: path.into() })
    }
    /// Close a workspace so the picker stops offering it.
    pub fn forget_workspace(id: impl Into<Value>, workspace: impl Into<String>) -> Self {
        Self::simple(id, Op::ForgetWorkspace).with_workspace(workspace)
    }
    /// Offer a closed workspace again.
    pub fn restore_workspace(id: impl Into<Value>, workspace: impl Into<String>) -> Self {
        Self::simple(id, Op::RestoreWorkspace).with_workspace(workspace)
    }
    /// Build an `ask` request.
    pub fn ask(id: impl Into<Value>, prompt: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            op: Op::Ask {
                prompt: prompt.into(),
                tools: None,
            },
            session_id: None,
            before_id: None,
            page_limit: None,
            agent: None,
            workspace: None,
            attachments: Vec::new(),
            expected_profile_revision: None,
            profile_bindings: None,
            profile_environment: None,
            profile_base: None,
        }
    }

    /// Build an `ask` that binds a declared tool allowlist to the session.
    ///
    /// The list is applied when the session is created (built-in profiles
    /// otherwise expose their full set) and a later ask that requests a
    /// different list for the same session is rejected.
    pub fn with_tools(mut self, tools: Vec<String>) -> Self {
        if let Op::Ask { tools: slot, .. } = &mut self.op {
            *slot = Some(tools);
        }
        self
    }

    /// Build an `ask` request with file attachments.
    pub fn ask_with_attachments(
        id: impl Into<Value>,
        prompt: impl Into<String>,
        attachments: Vec<AskAttachment>,
    ) -> Self {
        let mut request = Self::ask(id, prompt);
        request.attachments = attachments;
        request
    }

    /// Build a `question_reply` request. `answers` holds one label list per
    /// question, in ask order; an empty list means "Unanswered".
    pub fn question_reply(
        id: impl Into<Value>,
        request_id: impl Into<String>,
        answers: Vec<Vec<String>>,
    ) -> Self {
        Self::simple(
            id,
            Op::QuestionReply {
                request_id: request_id.into(),
                answers,
            },
        )
    }

    /// Build a `question_reject` request (dismiss the pending form).
    pub fn question_reject(id: impl Into<Value>, request_id: impl Into<String>) -> Self {
        Self::simple(
            id,
            Op::QuestionReject {
                request_id: request_id.into(),
            },
        )
    }

    /// Attach an explicit session id (honored when the connection session is
    /// first created, e.g. to resume a previous conversation).
    pub fn with_session(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Attach an explicit agent profile name (honored when the connection
    /// session is first created; defaults to `build`).
    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    /// Attach a workspace id for creation of a new session.
    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    /// Attach the caller's expected profile revision (Ask/SwitchAgent/SwitchWorkspace).
    pub fn with_expected_profile_revision(mut self, revision: u64) -> Self {
        self.expected_profile_revision = Some(revision);
        self
    }

    /// Attach exact Expert bindings to an explicit switch.
    pub fn with_profile_bindings(mut self, bindings: expert::ExpertBindings) -> Self {
        self.profile_bindings = Some(bindings);
        self
    }

    /// Attach an explicit environment override (outer None = absent, inner None = clear).
    pub fn with_profile_environment(
        mut self,
        environment: Option<expert::ExpertEnvironment>,
    ) -> Self {
        self.profile_environment = Some(environment);
        self
    }

    pub fn with_profile_base(mut self, base: impl Into<String>) -> Self {
        self.profile_base = Some(base.into());
        self
    }

    /// Build an `interrupt` request.
    pub fn interrupt(id: impl Into<Value>) -> Self {
        Self::simple(id, Op::Interrupt)
    }

    /// Build a `steer` request: inject `text` into the running ask.
    pub fn steer(id: impl Into<Value>, text: impl Into<String>) -> Self {
        Self::simple(id, Op::Steer { text: text.into() })
    }

    pub fn admit_prompt(
        id: impl Into<Value>,
        session_id: impl Into<String>,
        input_id: impl Into<String>,
        text: impl Into<String>,
        delivery: PromptDelivery,
    ) -> Self {
        Self::simple(
            id,
            Op::AdmitPrompt {
                input_id: input_id.into(),
                text: text.into(),
                delivery,
            },
        )
        .with_session(session_id)
    }

    pub fn subscribe_session(id: impl Into<Value>, session_id: impl Into<String>) -> Self {
        Self::simple(id, Op::SubscribeSession).with_session(session_id)
    }

    /// Build a `list_tools` request.
    pub fn list_tools(id: impl Into<Value>) -> Self {
        Self::simple(id, Op::ListTools)
    }

    pub fn list_files(id: impl Into<Value>, path: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            op: Op::ListFiles { path: path.into() },
            session_id: None,
            before_id: None,
            page_limit: None,
            agent: None,
            workspace: None,
            attachments: Vec::new(),
            expected_profile_revision: None,
            profile_bindings: None,
            profile_environment: None,
            profile_base: None,
        }
    }

    pub fn read_file(id: impl Into<Value>, path: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            op: Op::ReadFile { path: path.into() },
            session_id: None,
            before_id: None,
            page_limit: None,
            agent: None,
            workspace: None,
            attachments: Vec::new(),
            expected_profile_revision: None,
            profile_bindings: None,
            profile_environment: None,
            profile_base: None,
        }
    }

    /// Build a `write_file` request: `content_base64` is the base64-encoded
    /// file body; `path` must be a bare file name inside the working
    /// directory root.
    pub fn write_file(
        id: impl Into<Value>,
        path: impl Into<String>,
        content_base64: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            op: Op::WriteFile {
                path: path.into(),
                content_base64: content_base64.into(),
            },
            session_id: None,
            before_id: None,
            page_limit: None,
            agent: None,
            workspace: None,
            attachments: Vec::new(),
            expected_profile_revision: None,
            profile_bindings: None,
            profile_environment: None,
            profile_base: None,
        }
    }

    /// Build an `upload_attachment` request: `content_base64` is the
    /// base64-encoded file body stored in the session's attachment store.
    pub fn upload_attachment(
        id: impl Into<Value>,
        name: impl Into<String>,
        content_base64: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            op: Op::UploadAttachment {
                name: name.into(),
                content_base64: content_base64.into(),
            },
            session_id: None,
            before_id: None,
            page_limit: None,
            agent: None,
            workspace: None,
            attachments: Vec::new(),
            expected_profile_revision: None,
            profile_bindings: None,
            profile_environment: None,
            profile_base: None,
        }
    }

    /// Build a `list_agents` request.
    pub fn list_agents(id: impl Into<Value>) -> Self {
        Self::simple(id, Op::ListAgents)
    }

    /// Build a `list_models` request (the switchable model catalog).
    pub fn list_models(id: impl Into<Value>) -> Self {
        Self::simple(id, Op::ListModels)
    }

    /// Build a `list_sessions` request.
    pub fn list_sessions(id: impl Into<Value>) -> Self {
        Self::simple(id, Op::ListSessions)
    }

    /// Build a `get_session` request for one stored session.
    /// Build a `get_session` request (one stored conversation).
    pub fn get_session(id: impl Into<Value>, session_id: impl Into<String>) -> Self {
        Self::simple(id, Op::GetSession).with_session(session_id)
    }

    pub fn get_session_page(
        id: impl Into<Value>,
        session_id: impl Into<String>,
        before_id: Option<i64>,
        limit: u32,
    ) -> Self {
        let mut request = Self::simple(id, Op::GetSessionPage).with_session(session_id);
        request.before_id = before_id;
        request.page_limit = Some(limit);
        request
    }

    /// Build a `delete_session` request (remove a stored conversation). The
    /// session id is carried in `session_id`, as with `get_session`.
    pub fn delete_session(id: impl Into<Value>, session_id: impl Into<String>) -> Self {
        Self::simple(id, Op::DeleteSession).with_session(session_id)
    }

    pub fn fork_session(id: impl Into<Value>, session_id: impl Into<String>) -> Self {
        Self::simple(id, Op::ForkSession).with_session(session_id)
    }

    /// Build a `close_session` request (release running work, keep history).
    /// The session id is carried in `session_id`, as with `get_session`.
    pub fn close_session(id: impl Into<Value>, session_id: impl Into<String>) -> Self {
        Self::simple(id, Op::CloseSession).with_session(session_id)
    }

    /// Build a `ping` request.
    pub fn ping(id: impl Into<Value>) -> Self {
        Self::simple(id, Op::Ping)
    }

    /// Build an `info` request (server model + provider).
    pub fn info(id: impl Into<Value>) -> Self {
        Self::simple(id, Op::Info)
    }

    /// Build a `usage` request (context tokens vs limit). Pass the session id
    /// to have the server create/load that session before measuring.
    pub fn usage(id: impl Into<Value>) -> Self {
        Self::simple(id, Op::Usage)
    }

    /// Build an `auth` request (required before other ops on token-protected
    /// servers).
    pub fn auth(id: impl Into<Value>, token: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            op: Op::Auth {
                token: token.into(),
            },
            session_id: None,
            before_id: None,
            page_limit: None,
            agent: None,
            workspace: None,
            attachments: Vec::new(),
            expected_profile_revision: None,
            profile_bindings: None,
            profile_environment: None,
            profile_base: None,
        }
    }

    fn simple(id: impl Into<Value>, op: Op) -> Self {
        Self {
            id: id.into(),
            op,
            session_id: None,
            before_id: None,
            page_limit: None,
            agent: None,
            workspace: None,
            attachments: Vec::new(),
            expected_profile_revision: None,
            profile_bindings: None,
            profile_environment: None,
            profile_base: None,
        }
    }

    /// Serialize to a single-line JSON string (for the TCP transport). For
    /// WebSocket, `serde_json::to_string` produces the same bytes without a
    /// trailing newline; `to_line` also does not append one.
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| r#"{"id":null,"op":"ping"}"#.to_string())
    }
}

/// Errors raised while parsing or handling a client request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestError {
    /// The line could not be parsed as JSON or did not match the protocol.
    Invalid(String),
    /// The operation itself failed (e.g. unknown agent profile, storage error).
    Failed(String),
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestError::Invalid(msg) => write!(f, "invalid request: {}", msg),
            RequestError::Failed(msg) => write!(f, "{}", msg),
        }
    }
}

impl std::error::Error for RequestError {}

/// Parse a `[["label", ...], ...]` answer payload; `None` when malformed.
fn parse_answers(value: Option<&Value>) -> Option<Vec<Vec<String>>> {
    let outer = value?.as_array()?;
    let mut answers = Vec::with_capacity(outer.len());
    for answer in outer {
        let labels = answer.as_array()?;
        let mut parsed = Vec::with_capacity(labels.len());
        for label in labels {
            parsed.push(label.as_str()?.to_string());
        }
        answers.push(parsed);
    }
    Some(answers)
}

/// Parse the optional `attachments` array of an `ask` request. Each entry
/// must carry a `name`, a `mime_type`, and exactly one of inline `data`
/// (base64) or a workspace-relative `path`.
fn parse_attachments(value: Option<&Value>) -> Result<Vec<AskAttachment>, RequestError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let entries = value
        .as_array()
        .ok_or_else(|| RequestError::Invalid("attachments must be an array".into()))?;
    let mut attachments = Vec::with_capacity(entries.len());
    for entry in entries {
        let obj = entry
            .as_object()
            .ok_or_else(|| RequestError::Invalid("each attachment must be an object".into()))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RequestError::Invalid("attachment requires a 'name' string".into()))?
            .to_string();
        let mime_type = obj
            .get("mime_type")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RequestError::Invalid("attachment requires a 'mime_type' string".into())
            })?
            .to_string();
        let data = obj.get("data").and_then(Value::as_str).map(str::to_string);
        let path = obj.get("path").and_then(Value::as_str).map(str::to_string);
        if data.is_some() == path.is_some() {
            return Err(RequestError::Invalid(
                "attachment requires exactly one of 'data' or 'path'".into(),
            ));
        }
        attachments.push(AskAttachment {
            name,
            mime_type,
            data,
            path,
        });
    }
    Ok(attachments)
}

/// Parses an optional declared tool allowlist.
///
/// Absent means "no restriction" (the profile's full set), so an empty array
/// is rejected: a session with no tools at all has no way to answer, and the
/// difference between "omitted" and "empty" is too easy to get wrong silently.
fn parse_tool_names(value: Option<&Value>) -> Result<Option<Vec<String>>, RequestError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let entries = value
        .as_array()
        .ok_or_else(|| RequestError::Invalid("tools must be an array of names".into()))?;
    if entries.is_empty() {
        return Err(RequestError::Invalid(
            "tools must list at least one tool name".into(),
        ));
    }
    let mut tools = Vec::with_capacity(entries.len());
    for entry in entries {
        let name = entry
            .as_str()
            .ok_or_else(|| RequestError::Invalid("each tool must be a name string".into()))?;
        let name = name.trim();
        if name.is_empty() {
            return Err(RequestError::Invalid("tool names must not be empty".into()));
        }
        if !tools.iter().any(|tool: &String| tool == name) {
            tools.push(name.to_string());
        }
    }
    Ok(Some(tools))
}

/// Parse one client message (a JSON object) into a [`ClientRequest`].
pub fn parse_request(line: &str) -> Result<ClientRequest, RequestError> {
    let value: Value = serde_json::from_str(line)
        .map_err(|e| RequestError::Invalid(format!("not valid JSON: {}", e)))?;

    let obj = value
        .as_object()
        .ok_or_else(|| RequestError::Invalid("expected a JSON object".to_string()))?;

    let id = obj
        .get("id")
        .cloned()
        .ok_or_else(|| RequestError::Invalid("missing required field 'id'".to_string()))?;

    let op_str = obj
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| RequestError::Invalid("missing required field 'op'".to_string()))?;

    let mut attachments: Vec<AskAttachment> = Vec::new();
    let op = match op_str {
        "revert_chat" => {
            let turn = match obj.get("turn") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| {
                            RequestError::Invalid("turn must be a nonnegative integer".into())
                        })?,
                ),
            };
            let undo = match obj.get("undo") {
                None => false,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| RequestError::Invalid("undo must be boolean".into()))?,
            };
            Op::RevertChat { turn, undo }
        }
        "switch_agent" => Op::SwitchAgent {
            agent: obj
                .get("target_agent")
                .and_then(Value::as_str)
                .ok_or_else(|| RequestError::Invalid("switch_agent requires target_agent".into()))?
                .to_string(),
        },
        "switch_model" => Op::SwitchModel {
            model: obj
                .get("model")
                .and_then(Value::as_str)
                .ok_or_else(|| RequestError::Invalid("switch_model requires model".into()))?
                .to_string(),
        },
        "switch_reasoning_effort" => {
            let effort = match obj.get("effort") {
                None | Some(Value::Null) => None,
                Some(Value::String(effort)) => Some(effort.clone()),
                Some(_) => {
                    return Err(RequestError::Invalid(
                        "effort must be a string or null".into(),
                    ));
                }
            };
            Op::SwitchReasoningEffort { effort }
        }
        "rename_session" | "rename_workspace" => {
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| RequestError::Invalid("rename requires a name string".into()))?
                .to_string();
            if op_str == "rename_session" {
                if obj.get("session_id").and_then(Value::as_str).is_none() {
                    return Err(RequestError::Invalid(
                        "rename_session requires session_id".into(),
                    ));
                }
                Op::RenameSession { name }
            } else {
                if obj.get("workspace").and_then(Value::as_str).is_none() {
                    return Err(RequestError::Invalid(
                        "rename_workspace requires workspace".into(),
                    ));
                }
                Op::RenameWorkspace { name }
            }
        }
        "switch_workspace" => Op::SwitchWorkspace {
            workspace: obj
                .get("workspace")
                .and_then(Value::as_str)
                .ok_or_else(|| RequestError::Invalid("switch_workspace requires workspace".into()))?
                .to_string(),
        },
        "browse_workspace" => Op::BrowseWorkspace {
            path: obj
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RequestError::Invalid("browse_workspace requires path".into()))?
                .to_string(),
        },
        "add_workspace" => Op::AddWorkspace {
            path: obj
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RequestError::Invalid("add_workspace requires path".into()))?
                .to_string(),
        },
        "remember_workspace" => Op::RememberWorkspace {
            path: obj
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RequestError::Invalid("remember_workspace requires path".into()))?
                .to_string(),
        },
        "forget_workspace" | "restore_workspace" => {
            if obj.get("workspace").and_then(Value::as_str).is_none() {
                return Err(RequestError::Invalid(format!(
                    "{op_str} requires workspace"
                )));
            }
            if op_str == "forget_workspace" {
                Op::ForgetWorkspace
            } else {
                Op::RestoreWorkspace
            }
        }
        "ask" => {
            let prompt = obj
                .get("prompt")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid("op 'ask' requires a 'prompt' string".to_string())
                })?
                .to_string();
            attachments = parse_attachments(obj.get("attachments"))?;
            let tools = parse_tool_names(obj.get("tools"))?;
            Op::Ask { prompt, tools }
        }
        "question_reply" => {
            let request_id = obj
                .get("request_id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid(
                        "op 'question_reply' requires a 'request_id' string".to_string(),
                    )
                })?
                .to_string();
            let answers = parse_answers(obj.get("answers")).ok_or_else(|| {
                RequestError::Invalid(
                    "op 'question_reply' requires 'answers' (an array of string arrays)"
                        .to_string(),
                )
            })?;
            Op::QuestionReply {
                request_id,
                answers,
            }
        }
        "question_reject" => Op::QuestionReject {
            request_id: obj
                .get("request_id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid(
                        "op 'question_reject' requires a 'request_id' string".to_string(),
                    )
                })?
                .to_string(),
        },
        "interrupt" => Op::Interrupt,
        "steer" => Op::Steer {
            text: obj
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid("op 'steer' requires a 'text' string".to_string())
                })?
                .to_string(),
        },
        "admit_prompt" => Op::AdmitPrompt {
            input_id: obj
                .get("input_id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid("op 'admit_prompt' requires an 'input_id' string".into())
                })?
                .into(),
            text: obj
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid("op 'admit_prompt' requires a 'text' string".into())
                })?
                .into(),
            delivery: serde_json::from_value(obj.get("delivery").cloned().unwrap_or_default())
                .map_err(|_| {
                    RequestError::Invalid(
                        "op 'admit_prompt' requires 'delivery' to be 'steer' or 'queue'".into(),
                    )
                })?,
        },
        "bash_detach" => Op::BashDetach {
            invocation_id: obj
                .get("invocation_id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    RequestError::Invalid("bash_detach requires a nonempty invocation_id".into())
                })?
                .into(),
        },
        "observe" => Op::Observe(
            serde_json::from_value(obj.get("query").cloned().unwrap_or_default())
                .map_err(|error| RequestError::Invalid(format!("invalid observation: {error}")))?,
        ),
        "list_bash_jobs" => Op::ListBashJobs,
        "task" => Op::Task(
            serde_json::from_value(obj.get("task").cloned().unwrap_or_default())
                .map_err(|error| RequestError::Invalid(format!("invalid task action: {error}")))?,
        ),
        "expert" => Op::Expert(
            serde_json::from_value(value.get("expert").cloned().unwrap_or_default()).map_err(
                |error| RequestError::Invalid(format!("invalid expert action: {error}")),
            )?,
        ),
        "workflow" => Op::Workflow(
            serde_json::from_value(value.get("workflow").cloned().unwrap_or_default()).map_err(
                |error| RequestError::Invalid(format!("invalid workflow action: {error}")),
            )?,
        ),
        "plugin" => Op::Plugin(
            serde_json::from_value(value.get("plugin").cloned().unwrap_or_default())
                .map_err(|_| RequestError::Invalid("invalid plugin action".into()))?,
        ),
        "list_tools" => Op::ListTools,
        "list_files" | "read_file" => {
            let path = obj
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid(format!("op '{}' requires a 'path' string", op_str))
                })?
                .to_string();
            if op_str == "list_files" {
                Op::ListFiles { path }
            } else {
                Op::ReadFile { path }
            }
        }
        "list_agents" => Op::ListAgents,
        "list_models" => Op::ListModels,
        "write_file" => {
            let path = obj
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid("op 'write_file' requires a 'path' string".to_string())
                })?
                .to_string();
            let content_base64 = obj
                .get("content_base64")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid(
                        "op 'write_file' requires a 'content_base64' string".to_string(),
                    )
                })?
                .to_string();
            Op::WriteFile {
                path,
                content_base64,
            }
        }
        "upload_attachment" => {
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid(
                        "op 'upload_attachment' requires a 'name' string".to_string(),
                    )
                })?
                .to_string();
            let content_base64 = obj
                .get("content_base64")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid(
                        "op 'upload_attachment' requires a 'content_base64' string".to_string(),
                    )
                })?
                .to_string();
            Op::UploadAttachment {
                name,
                content_base64,
            }
        }
        "list_sessions" => Op::ListSessions,
        "get_session" => {
            if obj.get("session_id").and_then(Value::as_str).is_none() {
                return Err(RequestError::Invalid(
                    "op 'get_session' requires a 'session_id' string".to_string(),
                ));
            }
            Op::GetSession
        }
        "get_session_page" => {
            if obj.get("session_id").and_then(Value::as_str).is_none() {
                return Err(RequestError::Invalid(
                    "op 'get_session_page' requires a 'session_id' string".to_string(),
                ));
            }
            Op::GetSessionPage
        }
        "delete_session" => {
            if obj.get("session_id").and_then(Value::as_str).is_none() {
                return Err(RequestError::Invalid(
                    "op 'delete_session' requires a 'session_id' string".to_string(),
                ));
            }
            Op::DeleteSession
        }
        "fork_session" => {
            if obj.get("session_id").and_then(Value::as_str).is_none() {
                return Err(RequestError::Invalid(
                    "op 'fork_session' requires a 'session_id' string".to_string(),
                ));
            }
            Op::ForkSession
        }
        "close_session" => {
            if obj.get("session_id").and_then(Value::as_str).is_none() {
                return Err(RequestError::Invalid(
                    "op 'close_session' requires a 'session_id' string".to_string(),
                ));
            }
            Op::CloseSession
        }
        "subscribe_session" => Op::SubscribeSession,
        "ping" => Op::Ping,
        "info" => Op::Info,
        "usage" => Op::Usage,
        "auth" => {
            let token = obj
                .get("token")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RequestError::Invalid("op 'auth' requires a 'token' string".to_string())
                })?
                .to_string();
            Op::Auth { token }
        }
        other => {
            return Err(RequestError::Invalid(format!("unknown op '{}'", other)));
        }
    };

    let session_id = obj
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let agent = obj.get("agent").and_then(Value::as_str).map(str::to_string);
    let workspace = obj
        .get("workspace")
        .and_then(Value::as_str)
        .map(str::to_string);

    let expected_profile_revision = match obj.get("expected_profile_revision") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| {
                    RequestError::Invalid(
                        "expected_profile_revision must be a nonnegative integer".into(),
                    )
                })?
                .to_owned(),
        ),
    };
    let profile_bindings = match obj.get("bindings") {
        None => None,
        Some(Value::Null) => {
            return Err(RequestError::Invalid(
                "bindings must be an object, not null".into(),
            ));
        }
        Some(value) => Some(
            serde_json::from_value(value.clone())
                .map_err(|error| RequestError::Invalid(format!("invalid bindings: {error}")))?,
        ),
    };
    let profile_environment = match obj.get("environment") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(value) => Some(Some(serde_json::from_value(value.clone()).map_err(
            |error| RequestError::Invalid(format!("invalid environment: {error}")),
        )?)),
    };
    let profile_base = obj
        .get("profile_base")
        .and_then(Value::as_str)
        .map(str::to_string);
    if obj.contains_key("expected_profile_revision")
        && !matches!(
            op,
            Op::Ask { .. } | Op::SwitchAgent { .. } | Op::SwitchWorkspace { .. }
        )
    {
        return Err(RequestError::Invalid(
            "expected_profile_revision is only valid for ask, switch_agent and switch_workspace"
                .into(),
        ));
    }
    if (profile_bindings.is_some() || profile_environment.is_some())
        && !matches!(op, Op::SwitchAgent { .. })
    {
        return Err(RequestError::Invalid(
            "bindings and environment are only valid for switch_agent".into(),
        ));
    }
    if profile_base.is_some() && !matches!(op, Op::SwitchAgent { .. }) {
        return Err(RequestError::Invalid(
            "profile_base is only valid for switch_agent".into(),
        ));
    }

    Ok(ClientRequest {
        id,
        op,
        session_id,
        before_id: obj.get("before_id").and_then(Value::as_i64),
        page_limit: obj
            .get("limit")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        agent,
        workspace,
        attachments,
        expected_profile_revision,
        profile_bindings,
        profile_environment,
        profile_base,
    })
}

/// Extract the client request id from a raw (possibly malformed) message, so
/// error replies can echo it back. Returns `None` when the message is not a
/// JSON object carrying an `id` field.
pub fn extract_id(line: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(line).ok()?;
    value.get("id").cloned()
}

/// Serialize an [`AgentEvent`] as the nested JSON used inside `event` frames.
pub fn agent_event_to_value(event: &AgentEvent) -> Value {
    serde_json::to_value(event).unwrap_or_else(|_| {
        serde_json::json!({
            "type": "error",
            "error": "failed to serialize agent event"
        })
    })
}

/// Summary of one persisted conversation session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    #[serde(default = "default_agent_name")]
    pub agent: String,
    /// Server session id, usable to resume the conversation.
    pub session_id: String,
    /// Number of stored messages.
    pub message_count: i64,
    /// Human-readable time of the most recent message.
    pub updated_at: String,
    /// Numeric activity time; absent on older servers.
    #[serde(default)]
    pub updated_at_ms: Option<i64>,
    /// Optional generated label, separate from message history.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    /// Bounded opening-text label for clients that load transcripts lazily.
    #[serde(default)]
    pub first_prompt: Option<String>,
    /// The session's model selector (`endpoint/model`), when the sending
    /// server tracks it. Lets a client restore the model before the first
    /// session snapshot. Absent/`None` from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The session's explicit reasoning effort; absent means the model's
    /// configured default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Whether stored subagent sessions were spawned by this conversation.
    #[serde(default)]
    pub has_children: bool,
}

fn default_agent_name() -> String {
    "build".into()
}

fn default_workspace_id() -> String {
    "cwd".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
}

/// One configured or runtime filesystem root visible to clients.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceSummary {
    pub id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One direct child directory on the GeWu server host.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub name: String,
    pub path: String,
}

/// One switchable model in the server's catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSummary {
    /// `endpoint/model` selector accepted by `switch_model`.
    pub selector: String,
    /// Human-readable model id shown in UIs.
    pub label: String,
    /// Whether the model accepts runtime reasoning-effort changes.
    #[serde(default)]
    pub supports_reasoning_effort: bool,
    /// The effort the model runs with when no explicit effort is selected.
    /// [`PROVIDER_DEFAULT_EFFORT`] instead leaves the choice to the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

/// Reasoning-effort values exposed by clients. Model support is reported by
/// [`ModelSummary::supports_reasoning_effort`]; the model's configured default
/// remains selectable separately.
pub const REASONING_EFFORTS: &[&str] = &["low", "medium", "high", "max"];

/// Explicit effort value that leaves the choice to the provider: the request
/// carries no effort field. Distinct from `None`, which means the model's
/// configured default (also what older clients send to reset an override).
pub const PROVIDER_DEFAULT_EFFORT: &str = "provider-default";

/// Live progress of one workflow node, as shown in a run's graph.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowNodeState {
    pub id: String,
    /// `ok`, `failed`, `pending`, or `skipped`.
    pub status: String,
    pub done: u32,
    pub failed: u32,
}

/// Live state of a background workflow run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowRunState {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `running`, `completed`, `canceled`, `timed out`, or `failed`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_node: Option<String>,
    pub tasks_done: u32,
    pub tasks_failed: u32,
    pub tasks_attempted: u32,
    pub nodes: Vec<WorkflowNodeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Messages the server sends to the client.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Expert {
        id: Value,
        result: Value,
    },
    Task {
        id: Value,
        result: TaskReply,
    },
    BashCompleted {
        job: BashJobSummary,
    },
    BashDetached {
        id: Value,
        #[serde(flatten)]
        result: BashDetachResult,
    },
    Observation {
        id: Value,
        result: Value,
    },
    BashJobs {
        id: Option<Value>,
        session_id: String,
        jobs: Vec<BashJobSummary>,
    },
    SessionRenamed {
        id: Value,
        session_id: String,
        title: String,
    },
    WorkspaceRenamed {
        id: Value,
        workspace: WorkspaceSummary,
    },
    /// Host-owned metadata, independent of the conversation's execution events.
    SessionTitle {
        session_id: String,
        title: String,
    },
    SessionActivity {
        session_id: String,
        updated_at_ms: i64,
    },
    Workflow {
        id: Value,
        result: Value,
    },
    /// A durable completion notice for a workflow owned by the session.
    WorkflowCompleted {
        session_id: String,
        notification_id: String,
        run_id: String,
        /// `accepted`, `exhausted`, `failed` or `canceled`.
        outcome: String,
        /// Human-readable, safe to show; contains no report body.
        summary: String,
        /// Loop status and round counts, for the UI badge.
        loops: Value,
    },
    Plugin {
        id: Value,
        result: Value,
    },
    /// Consistent reconnect boundary: history before the turn and every
    /// streamed frame through `seq`. Subsequent frames are newer than it.
    SessionSnapshot {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<ChildSnapshot>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        bash_jobs: Vec<BashJobSummary>,
        session_id: String,
        messages: Vec<Message>,
        /// Cursor for fetching messages older than the first entry in
        /// `messages`; absent when no older history is known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history_cursor: Option<i64>,
        frames: Vec<ServerMessage>,
        busy: bool,
        seq: u64,
        /// The session's model selector (`endpoint/model`), when the sending
        /// server tracks it. `None`/absent from older servers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The session's explicit reasoning effort; absent means the model's
        /// configured default, and [`PROVIDER_DEFAULT_EFFORT`] means the
        /// provider's own default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
        /// The active agent profile, when the server tracks one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<ProfileIdentity>,
        /// Why a pinned profile could not be restored. History remains
        /// readable; an explicit recovery switch is required before asking.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_error: Option<expert::ExpertError>,
    },
    /// Authoritative task state, independent of provider text and terminal frames.
    TaskState {
        owner_session_id: String,
        status: TaskStatus,
    },
    AgentSwitched {
        id: Value,
        session_id: String,
        agent: String,
        tools: Vec<String>,
        /// The confirmed profile identity after the switch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<ProfileIdentity>,
        /// True when the switch was accepted during a running turn and
        /// applies when it ends, rather than having taken effect already.
        #[serde(default)]
        pending: bool,
    },
    /// Reply to a `switch_model` request: the session now runs the model.
    ModelSwitched {
        /// Echo of the client request id.
        id: Value,
        /// Session the switch applied to.
        session_id: String,
        /// The session's new model selector.
        model: String,
        /// The new model's display label.
        label: String,
        /// The session's explicit reasoning effort after the switch; absent
        /// means the new model's configured default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
        /// True when the switch was accepted during a running turn and
        /// applies when it ends, rather than having taken effect already.
        #[serde(default)]
        pending: bool,
    },
    /// Reply to a `switch_reasoning_effort` request.
    ReasoningEffortSwitched {
        /// Echo of the client request id.
        id: Value,
        /// Session the switch applied to.
        session_id: String,
        /// The session's explicit effort; `None` means the model default, and
        /// [`PROVIDER_DEFAULT_EFFORT`] means the provider's own default.
        effort: Option<String>,
        /// True when the switch was accepted during a running turn and
        /// applies when it ends, rather than having taken effect already.
        #[serde(default)]
        pending: bool,
    },
    /// Reply after changing the session's active filesystem root.
    WorkspaceSwitched {
        id: Value,
        session_id: String,
        workspace: WorkspaceSummary,
    },
    /// Direct child directories on the GeWu server host.
    Directories {
        id: Value,
        path: String,
        parent: Option<String>,
        entries: Vec<DirectoryEntry>,
    },
    /// A runtime directory was added and selected for a session.
    WorkspaceAdded {
        id: Value,
        session_id: String,
        workspace: WorkspaceSummary,
    },
    /// A directory was recorded for the workspace picker.
    WorkspaceRemembered {
        id: Value,
        workspace: WorkspaceSummary,
    },
    /// A workspace was closed and is no longer offered.
    WorkspaceForgotten {
        id: Value,
        workspace: String,
    },
    /// A closed workspace is offered again.
    WorkspaceRestored {
        id: Value,
        workspace: WorkspaceSummary,
    },
    /// Sent when an `ask` begins; carries the server-assigned request id
    /// and the session handling the request.
    Ready {
        /// Echo of the client request id.
        id: Value,
        /// Server-assigned request id for this `ask`.
        request_id: String,
        /// Session id used for this ask.
        session_id: String,
        /// Agent profile handling the ask.
        agent: String,
    },
    /// A streamed [`AgentEvent`] from the running agent.
    ///
    /// `id` is always `null` here: streamed events come from a background
    /// ask task, not from the request loop, so clients demux them by
    /// connection state (one in-flight ask per connection) rather than by id.
    Event {
        /// Always `null` (see above); present for wire compatibility.
        id: Value,
        /// Server-assigned request id for the running `ask`.
        request_id: String,
        /// The agent event.
        event: Value,
    },
    /// Live progress of a background workflow run, pushed to subscribers of
    /// the session that started it. Unsolicited: it carries no request id.
    WorkflowProgress {
        /// Session that owns the run.
        session_id: String,
        /// The run's current state.
        run: WorkflowRunState,
    },
    /// Final result of a successful `ask`.
    Result {
        /// Always `null` (see [`ServerMessage::Event`]).
        id: Value,
        /// Server-assigned request id for the completed `ask`.
        request_id: String,
        /// Session id handling the conversation.
        session_id: String,
        /// The agent's final response text.
        response: String,
    },
    /// The running `ask` was interrupted, or no ask was running.
    Interrupted {
        /// Echo of the client request id, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<Value>,
        /// Request id of the interrupted ask, when one was running.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// Reply to a `steer` request: the message was queued into the
    /// running ask. The steered message itself also arrives as a `steered`
    /// agent event on the ask's stream.
    Steered {
        /// Echo of the client request id.
        id: Value,
        /// Session the message was injected into.
        session_id: String,
        /// The injected text.
        text: String,
    },
    PromptAdmitted {
        id: Value,
        session_id: String,
        input_id: String,
        admit_order: i64,
        delivery: PromptDelivery,
    },
    /// Reply to a `question_reply`/`question_reject` request.
    QuestionReplied {
        /// Echo of the client request id.
        id: Value,
        /// Session that owns the question.
        session_id: String,
        /// The question request that was settled.
        request_id: String,
        /// Accepted answers; `None` means the user dismissed the question.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<Vec<Vec<String>>>,
    },
    /// An error occurred while handling the request.
    Error {
        /// Echo of the client request id, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<Value>,
        /// Human-readable error description.
        error: String,
        /// Structured diagnostic with a stable code and recovery hint.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<expert::ExpertError>,
    },
    /// Reply to a `ping` request.
    Pong {
        /// Echo of the client request id.
        id: Value,
    },
    /// Reply to an `info` request: the model/provider the server runs.
    Info {
        /// Echo of the client request id.
        id: Value,
        /// Model name (e.g. `gpt-4o`).
        model: String,
        /// Provider name (e.g. `openai`).
        provider: String,
        /// The working directory the server's agent operates in (absolute).
        #[serde(default)]
        working_directory: String,
        /// All configured roots; empty when talking to an older server.
        #[serde(default)]
        workspaces: Vec<WorkspaceSummary>,
        /// The active root for the requested session, or `cwd` when no
        /// session has been attached.
        #[serde(default = "default_workspace_id")]
        active_workspace: String,
        /// Stable identity of the server's session store, minted once per
        /// database; empty when talking to an older server. Clients that
        /// remember per-store state key it by this value.
        #[serde(default)]
        store_id: String,
    },
    /// Reply to a `usage` request: the session's context usage.
    Usage {
        /// Echo of the client request id.
        id: Value,
        /// Tokens the conversation occupies: the provider-reported prompt
        /// size of the last request plus an estimate of everything added
        /// since, or a purely local estimate when nothing was measured yet
        /// (see `measured`). `0` when the connection has no session to
        /// measure.
        used_tokens: u64,
        /// The agent's context window in tokens. `0` when unknown.
        context_limit: u64,
        /// Whether an ask is currently running on this connection. When
        /// `true`, `used_tokens`/`context_limit` are `0` because the agent
        /// lock is held by the running ask and cannot be measured; `0/0`
        /// with `busy: false` instead means no session exists yet.
        #[serde(default)]
        busy: bool,
        /// Provider-reported token accounting accumulated across the
        /// session (cache hits/writes, uncached input, output). `None` when
        /// the provider has not reported any usage yet; defaults to `None`
        /// when decoding frames from older servers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_usage: Option<TokenUsage>,
        /// Whether `used_tokens` is anchored to a provider-reported prompt
        /// size. `false` means a local character-based estimate, which is
        /// also what frames from older servers decode to.
        #[serde(default)]
        measured: bool,
    },
    /// Reply to an `auth` request. When `ok` is `false` the server closes
    /// the connection right after this frame.
    Auth {
        /// Echo of the client request id.
        id: Value,
        /// Whether the token was accepted.
        ok: bool,
    },
    /// Reply to a `list_tools` request.
    Tools {
        /// Echo of the client request id.
        id: Value,
        /// Names of the tools available to the agent.
        tools: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_context: Option<expert::ExecutionContext>,
        /// Declared names the profile could not offer.
        ///
        /// Only present when the session bound a tool allowlist, and never
        /// folded into `tools`: a harness must be able to tell an enforced
        /// restriction from one that silently dropped a name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unavailable: Option<Vec<String>>,
    },
    /// One level of visible working-directory entries.
    Files {
        id: Value,
        path: String,
        entries: Vec<FileEntry>,
    },
    /// Bounded text file contents for the GUI preview.
    FileContent {
        id: Value,
        path: String,
        content: String,
        truncated: bool,
    },
    /// Reply to a `write_file` request: the file was created or overwritten.
    FileWritten {
        /// Echo of the client request id.
        id: Value,
        /// The file name the content was written under.
        path: String,
        /// Number of bytes written.
        bytes: u64,
    },
    /// Reply to an `upload_attachment` request: the file is stored in the
    /// session's attachment store. Asks reference it by name.
    AttachmentStored {
        /// Echo of the client request id.
        id: Value,
        /// The stored file's (sanitized) name.
        name: String,
        /// Absolute path of the stored file (for display; asks reference
        /// the file by name).
        path: String,
        /// Number of bytes stored.
        bytes: u64,
    },
    /// Reply to a `list_agents` request.
    Agents {
        /// Echo of the client request id.
        id: Value,
        /// Available agent profile names. Kept as strings for old clients.
        agents: Vec<String>,
        /// Selectable profiles, including exact references and metadata.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        profiles: Vec<ProfileSummary>,
        /// Present when the server supports profile-aware selection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_selection_version: Option<u32>,
        /// Canonical revision of the session's active profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_revision: Option<u64>,
        /// The session's active profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_profile: Option<ProfileIdentity>,
        /// Opaque cursor when more profile rows are available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_cursor: Option<String>,
    },
    /// Reply to a `list_models` request.
    Models {
        /// Echo of the client request id.
        id: Value,
        /// Switchable models, sorted by selector.
        models: Vec<ModelSummary>,
    },
    /// Reply to a `list_sessions` request.
    Sessions {
        /// Echo of the client request id.
        id: Value,
        /// Stored sessions, newest first.
        sessions: Vec<SessionSummary>,
    },
    Forked {
        id: Value,
        source_session_id: String,
        session: SessionSummary,
    },
    /// Reply to a `get_session` request.
    Session {
        /// Echo of the client request id.
        id: Value,
        /// Session the messages belong to.
        session_id: String,
        /// Stored messages, oldest first.
        messages: Vec<Message>,
    },
    SessionPage {
        id: Value,
        session_id: String,
        messages: Vec<Message>,
        next_cursor: Option<i64>,
    },
    /// Reply to a `delete_session` request: the session's messages were
    /// removed from the store.
    Deleted {
        /// Echo of the client request id.
        id: Value,
        /// Session that was deleted.
        session_id: String,
    },
}

impl ServerMessage {
    /// Serialize to a single-line JSON string (for the TCP transport).
    pub fn to_line(&self) -> String {
        serde_json::to_string(self)
            .unwrap_or_else(|_| r#"{"type":"error","error":"serialization failed"}"#.to_string())
    }

    /// The message's `"type"` tag, e.g. `"event"`, `"result"`, `"error"`.
    pub fn kind(&self) -> &'static str {
        match self {
            ServerMessage::Expert { .. } => "expert",
            ServerMessage::Task { .. } => "task",
            ServerMessage::Workflow { .. } => "workflow",
            ServerMessage::SessionRenamed { .. } => "session_renamed",
            ServerMessage::WorkspaceRenamed { .. } => "workspace_renamed",
            ServerMessage::SessionTitle { .. } => "session_title",
            ServerMessage::SessionActivity { .. } => "session_activity",
            ServerMessage::SessionSnapshot { .. } => "session_snapshot",
            ServerMessage::TaskState { .. } => "task_state",
            ServerMessage::BashDetached { .. } => "bash_detached",
            ServerMessage::BashJobs { .. } => "bash_jobs",
            ServerMessage::BashCompleted { .. } => "bash_completed",
            ServerMessage::AgentSwitched { .. } => "agent_switched",
            ServerMessage::ModelSwitched { .. } => "model_switched",
            ServerMessage::ReasoningEffortSwitched { .. } => "reasoning_effort_switched",
            ServerMessage::WorkspaceSwitched { .. } => "workspace_switched",
            ServerMessage::Directories { .. } => "directories",
            ServerMessage::WorkspaceAdded { .. } => "workspace_added",
            ServerMessage::WorkspaceRemembered { .. } => "workspace_remembered",
            ServerMessage::WorkspaceForgotten { .. } => "workspace_forgotten",
            ServerMessage::WorkspaceRestored { .. } => "workspace_restored",
            ServerMessage::Ready { .. } => "ready",
            ServerMessage::Event { .. } => "event",
            ServerMessage::WorkflowProgress { .. } => "workflow_progress",
            ServerMessage::WorkflowCompleted { .. } => "workflow_completed",
            ServerMessage::Plugin { .. } => "plugin",
            ServerMessage::Observation { .. } => "observation",
            ServerMessage::Result { .. } => "result",
            ServerMessage::Interrupted { .. } => "interrupted",
            ServerMessage::Steered { .. } => "steered",
            ServerMessage::PromptAdmitted { .. } => "prompt_admitted",
            ServerMessage::QuestionReplied { .. } => "question_replied",
            ServerMessage::Error { .. } => "error",
            ServerMessage::Pong { .. } => "pong",
            ServerMessage::Info { .. } => "info",
            ServerMessage::Usage { .. } => "usage",
            ServerMessage::Auth { .. } => "auth",
            ServerMessage::Tools { .. } => "tools",
            ServerMessage::Files { .. } => "files",
            ServerMessage::FileContent { .. } => "file_content",
            ServerMessage::FileWritten { .. } => "file_written",
            ServerMessage::AttachmentStored { .. } => "attachment_stored",
            ServerMessage::Agents { .. } => "agents",
            ServerMessage::Models { .. } => "models",
            ServerMessage::Sessions { .. } => "sessions",
            ServerMessage::Forked { .. } => "forked",
            ServerMessage::Session { .. } => "session",
            ServerMessage::SessionPage { .. } => "session_page",
            ServerMessage::Deleted { .. } => "deleted",
        }
    }

    /// The client correlation id carried by this message, when present.
    ///
    /// Streamed ask frames (`event`, `result`) carry `id: null` because they
    /// are emitted by the background ask task; those return `None` here.
    pub fn correlation_id(&self) -> Option<&Value> {
        match self {
            ServerMessage::Expert { id, .. } => Some(id),
            ServerMessage::Task { id, .. } => Some(id),
            ServerMessage::BashDetached { id, .. } | ServerMessage::Observation { id, .. } => {
                Some(id)
            }
            ServerMessage::BashJobs { id, .. } => id.as_ref(),
            ServerMessage::SessionRenamed { id, .. }
            | ServerMessage::WorkspaceRenamed { id, .. } => Some(id),
            ServerMessage::AgentSwitched { id, .. } => Some(id),
            ServerMessage::ModelSwitched { id, .. } => Some(id),
            ServerMessage::ReasoningEffortSwitched { id, .. } => Some(id),
            ServerMessage::WorkspaceSwitched { id, .. } => Some(id),
            ServerMessage::Directories { id, .. } => Some(id),
            ServerMessage::WorkspaceAdded { id, .. } => Some(id),
            ServerMessage::WorkspaceRemembered { id, .. } => Some(id),
            ServerMessage::WorkspaceForgotten { id, .. }
            | ServerMessage::WorkspaceRestored { id, .. } => Some(id),
            ServerMessage::Ready { id, .. }
            | ServerMessage::Pong { id }
            | ServerMessage::Plugin { id, .. }
            | ServerMessage::Workflow { id, .. }
            | ServerMessage::Info { id, .. }
            | ServerMessage::Usage { id, .. }
            | ServerMessage::Auth { id, .. }
            | ServerMessage::Tools { id, .. }
            | ServerMessage::Files { id, .. }
            | ServerMessage::FileContent { id, .. }
            | ServerMessage::FileWritten { id, .. }
            | ServerMessage::AttachmentStored { id, .. }
            | ServerMessage::Agents { id, .. }
            | ServerMessage::Models { id, .. }
            | ServerMessage::Sessions { id, .. }
            | ServerMessage::Forked { id, .. }
            | ServerMessage::Session { id, .. }
            | ServerMessage::SessionPage { id, .. }
            | ServerMessage::Deleted { id, .. } => Some(id),
            ServerMessage::Interrupted { id, .. } | ServerMessage::Error { id, .. } => id.as_ref(),
            ServerMessage::Steered { id, .. } => Some(id),
            ServerMessage::PromptAdmitted { id, .. } => Some(id),
            ServerMessage::QuestionReplied { id, .. } => Some(id),
            ServerMessage::Event { .. }
            | ServerMessage::BashCompleted { .. }
            | ServerMessage::Result { .. }
            | ServerMessage::SessionTitle { .. }
            | ServerMessage::SessionActivity { .. }
            | ServerMessage::SessionSnapshot { .. }
            | ServerMessage::TaskState { .. }
            | ServerMessage::WorkflowProgress { .. }
            | ServerMessage::WorkflowCompleted { .. } => None,
        }
    }

    /// The terminal-ness of this message for an in-flight `ask`:
    /// `Some(true)` for `result`, `Some(false)` for `error`, and `None` for
    /// messages that do not end an ask (`ready`, `event`, `interrupted`).
    ///
    /// Clients treat `result`/`error` as the end of an ask; `interrupted`
    /// arrives on the interrupt request's own correlation id, so it does not
    /// terminate the ask's event stream by itself.
    pub fn is_ask_terminal(&self) -> Option<bool> {
        match self {
            ServerMessage::Result { .. } => Some(true),
            ServerMessage::Error { .. } => Some(false),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn task_requests_and_typed_reports_round_trip_without_occupying_the_ask_contract() {
        let receipt = TaskReceipt {
            task_id: "child".into(),
            input_id: "input".into(),
            status: "queued".into(),
        };
        let actions = [
            TaskAction::Submit {
                input_id: "input".into(),
                request: TaskRequest {
                    description: "review".into(),
                    prompt: "inspect".into(),
                    subagent_type: "explore".into(),
                    task_id: None,
                },
            },
            TaskAction::Status {
                task_id: "child".into(),
                input_id: Some("input".into()),
            },
            TaskAction::ReadReport {
                task_id: "child".into(),
                report_id: "period".into(),
                cursor: 0,
                limit: 16384,
            },
            TaskAction::Wait {
                receipt: receipt.clone(),
                timeout_ms: 1000,
            },
            TaskAction::Cancel {
                task_id: "child".into(),
            },
        ];
        for action in actions {
            let request = ClientRequest::task(7, "owner", action);
            assert_eq!(parse_request(&request.to_line()).unwrap(), request);
        }
        let reply = ServerMessage::Task {
            id: serde_json::json!(7),
            result: TaskReply::Receipt(receipt),
        };
        assert_eq!(reply.correlation_id(), Some(&serde_json::json!(7)));
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&reply.to_line()).unwrap(),
            reply
        );
    }
    use super::*;

    #[test]
    fn session_metadata_frames_round_trip_without_ending_an_ask() {
        for wire in [
            serde_json::json!({"type":"session_title","session_id":"s","title":"Saved name"}),
            serde_json::json!({"type":"session_activity","session_id":"s","updated_at_ms":123_000}),
        ] {
            let decoded = serde_json::from_value::<ServerMessage>(wire.clone());
            assert!(decoded.is_ok(), "host metadata must decode: {decoded:?}");
            let frame = decoded.unwrap();
            assert_eq!(frame.correlation_id(), None);
            assert_eq!(frame.is_ask_terminal(), None);
            assert_eq!(serde_json::to_value(frame).unwrap(), wire);
        }
    }

    #[test]
    fn chat_revert_requests_round_trip() {
        for (turn, undo) in [(None, false), (Some(2), false), (None, true)] {
            let request = ClientRequest::revert_chat(1, turn, undo);
            assert_eq!(parse_request(&request.to_line()).unwrap(), request);
        }
        assert!(parse_request(r#"{"id":1,"op":"revert_chat","turn":-1}"#).is_err());
    }

    #[test]
    fn question_requests_and_reply_round_trip() {
        let answers = vec![vec!["Postgres".to_string()], vec![]];
        let request = ClientRequest::question_reply(4, "que_1", answers.clone()).with_session("s");
        assert_eq!(parse_request(&request.to_line()).unwrap(), request);
        assert_eq!(
            request.to_line(),
            r#"{"id":4,"op":"question_reply","request_id":"que_1","answers":[["Postgres"],[]],"session_id":"s"}"#
        );

        let reject = ClientRequest::question_reject(5, "que_1");
        assert_eq!(parse_request(&reject.to_line()).unwrap(), reject);
        assert!(parse_request(r#"{"id":1,"op":"question_reply"}"#).is_err());
        assert!(parse_request(r#"{"id":1,"op":"question_reject"}"#).is_err());
        assert!(
            parse_request(r#"{"id":1,"op":"question_reply","request_id":"q","answers":[1]}"#)
                .is_err()
        );

        let reply = ServerMessage::QuestionReplied {
            id: 4.into(),
            session_id: "s".into(),
            request_id: "que_1".into(),
            answers: Some(answers),
        };
        let decoded: ServerMessage = serde_json::from_str(&reply.to_line()).unwrap();
        assert_eq!(decoded, reply);
        assert_eq!(reply.kind(), "question_replied");
        assert_eq!(reply.correlation_id(), Some(&4.into()));

        let dismissed = ServerMessage::QuestionReplied {
            id: 5.into(),
            session_id: "s".into(),
            request_id: "que_1".into(),
            answers: None,
        };
        let decoded: ServerMessage = serde_json::from_str(&dismissed.to_line()).unwrap();
        assert_eq!(decoded, dismissed);
    }

    #[test]
    fn steer_request_and_reply_round_trip() {
        let request = ClientRequest::steer(9, "focus on tests").with_session("s");
        assert_eq!(parse_request(&request.to_line()).unwrap(), request);
        assert!(parse_request(r#"{"id":1,"op":"steer"}"#).is_err());

        let reply = ServerMessage::Steered {
            id: 9.into(),
            session_id: "s".into(),
            text: "focus on tests".into(),
        };
        let decoded: ServerMessage = serde_json::from_str(&reply.to_line()).unwrap();
        assert_eq!(decoded, reply);
        assert_eq!(reply.kind(), "steered");
        assert_eq!(reply.correlation_id(), Some(&9.into()));
        // Steering never terminates the ask it injects into.
        assert_eq!(reply.is_ask_terminal(), None);
    }

    #[test]
    fn admit_prompt_request_and_reply_round_trip() {
        for (delivery, wire_delivery) in [
            (PromptDelivery::Steer, "steer"),
            (PromptDelivery::Queue, "queue"),
        ] {
            assert_eq!(delivery.as_str(), wire_delivery);
            let request = ClientRequest::admit_prompt(9, "s", "input", "focus on tests", delivery);
            let wire = serde_json::json!({
                "id": 9, "op": "admit_prompt", "session_id": "s", "input_id": "input",
                "text": "focus on tests", "delivery": wire_delivery,
            });
            assert_eq!(serde_json::to_value(&request).unwrap(), wire);
            assert_eq!(parse_request(&wire.to_string()).unwrap(), request);

            let reply = ServerMessage::PromptAdmitted {
                id: 9.into(),
                session_id: "s".into(),
                input_id: "input".into(),
                admit_order: 4,
                delivery,
            };
            let wire = serde_json::json!({
                "id": 9, "type": "prompt_admitted", "session_id": "s", "input_id": "input",
                "admit_order": 4, "delivery": wire_delivery,
            });
            assert_eq!(serde_json::to_value(&reply).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<ServerMessage>(wire).unwrap(),
                reply
            );
            assert_eq!(reply.kind(), "prompt_admitted");
            assert_eq!(reply.correlation_id(), Some(&9.into()));
            assert_eq!(reply.is_ask_terminal(), None);
        }
    }

    #[test]
    fn admit_prompt_rejects_missing_or_invalid_payload_fields() {
        let wire = serde_json::json!({
            "id": 9, "op": "admit_prompt", "session_id": "s", "input_id": "input",
            "text": "focus on tests", "delivery": "queue",
        });
        for field in ["input_id", "text", "delivery"] {
            let mut missing = wire.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(parse_request(&missing.to_string()).is_err());

            let mut invalid = wire.clone();
            invalid[field] = 42.into();
            assert!(parse_request(&invalid.to_string()).is_err());
        }
        let mut unknown = wire;
        unknown["delivery"] = "immediate".into();
        assert!(parse_request(&unknown.to_string()).is_err());
    }

    #[test]
    fn workflow_progress_round_trip() {
        let progress = ServerMessage::WorkflowProgress {
            session_id: "s".into(),
            run: WorkflowRunState {
                run_id: "r-1".into(),
                name: Some("docs".into()),
                status: "running".into(),
                current_node: Some("read".into()),
                tasks_done: 1,
                tasks_failed: 0,
                tasks_attempted: 1,
                nodes: vec![
                    WorkflowNodeState {
                        id: "read".into(),
                        status: "ok".into(),
                        done: 1,
                        failed: 0,
                    },
                    WorkflowNodeState {
                        id: "write".into(),
                        status: "pending".into(),
                        done: 0,
                        failed: 0,
                    },
                ],
                error: None,
            },
        };
        assert_eq!(progress.kind(), "workflow_progress");
        assert_eq!(progress.correlation_id(), None);
        assert_eq!(progress.is_ask_terminal(), None);
        let decoded: ServerMessage = serde_json::from_str(&progress.to_line()).unwrap();
        assert_eq!(decoded, progress);
    }

    #[test]
    fn switch_agent_round_trip() {
        let request = ClientRequest::switch_agent(7, "plan");
        assert_eq!(parse_request(&request.to_line()).unwrap(), request);
        assert!(parse_request(r#"{"id":1,"op":"switch_agent"}"#).is_err());
        let reply = ServerMessage::AgentSwitched {
            id: 7.into(),
            session_id: "s".into(),
            agent: "plan".into(),
            tools: vec![],
            profile: None,
            pending: true,
        };
        assert_eq!(reply.kind(), "agent_switched");
        assert_eq!(reply.correlation_id(), Some(&Value::from(7)));
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&reply.to_line()).unwrap(),
            reply
        );
        assert!(reply.to_line().contains("\"pending\":true"));
    }

    #[test]
    fn switch_model_round_trip() {
        let request = ClientRequest::switch_model(7, "west/coding");
        assert_eq!(parse_request(&request.to_line()).unwrap(), request);
        assert_eq!(
            request.to_line(),
            r#"{"id":7,"op":"switch_model","model":"west/coding"}"#
        );
        assert!(parse_request(r#"{"id":1,"op":"switch_model"}"#).is_err());
        let reply = ServerMessage::ModelSwitched {
            id: 7.into(),
            session_id: "s".into(),
            model: "west/coding".into(),
            label: "deepseek-reasoner".into(),
            reasoning_effort: None,
            pending: false,
        };
        assert_eq!(reply.kind(), "model_switched");
        assert_eq!(reply.correlation_id(), Some(&Value::from(7)));
        assert_eq!(reply.is_ask_terminal(), None);
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&reply.to_line()).unwrap(),
            reply
        );
    }

    #[test]
    fn list_models_round_trip() {
        let request = ClientRequest::list_models(3);
        assert_eq!(request.to_line(), r#"{"id":3,"op":"list_models"}"#);
        assert_eq!(parse_request(&request.to_line()).unwrap(), request);
        let reply = ServerMessage::Models {
            id: 3.into(),
            models: vec![ModelSummary {
                selector: "west/coding".into(),
                label: "deepseek-reasoner".into(),
                supports_reasoning_effort: true,
                default_effort: Some("high".into()),
            }],
        };
        assert_eq!(reply.kind(), "models");
        assert_eq!(reply.correlation_id(), Some(&Value::from(3)));
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&reply).unwrap()).unwrap();
        assert_eq!(decoded, reply);
    }

    #[test]
    fn session_snapshot_model_field_is_optional() {
        let legacy = r#"{"type":"session_snapshot","session_id":"s1","messages":[],"frames":[],"busy":false,"seq":0}"#;
        let decoded: ServerMessage = serde_json::from_str(legacy).unwrap();
        match decoded {
            ServerMessage::SessionSnapshot { model, .. } => assert_eq!(model, None),
            other => panic!("expected session_snapshot, got {}", other.kind()),
        }
        let with_model = ServerMessage::SessionSnapshot {
            child: None,
            bash_jobs: Vec::new(),
            session_id: "s1".into(),
            messages: vec![],
            history_cursor: None,
            frames: vec![],
            busy: false,
            seq: 0,
            model: Some("west/coding".into()),
            reasoning_effort: Some("high".into()),
            profile: None,
            profile_error: None,
        };
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&with_model).unwrap()).unwrap();
        assert_eq!(decoded, with_model);
    }

    #[test]
    fn switch_reasoning_effort_round_trip() {
        for effort in [Some("high".to_string()), None] {
            let request = ClientRequest::switch_reasoning_effort(7, effort.clone());
            assert_eq!(parse_request(&request.to_line()).unwrap(), request);
            assert_eq!(request.op, Op::SwitchReasoningEffort { effort });
        }
        assert!(parse_request(r#"{"id":1,"op":"switch_reasoning_effort","effort":4}"#).is_err());
        let reply = ServerMessage::ReasoningEffortSwitched {
            id: 7.into(),
            session_id: "s".into(),
            effort: Some("high".into()),
            pending: true,
        };
        assert_eq!(reply.kind(), "reasoning_effort_switched");
        assert_eq!(reply.correlation_id(), Some(&Value::from(7)));
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&reply.to_line()).unwrap(),
            reply
        );
    }

    #[test]
    fn parses_ask_request() {
        let req = parse_request(r#"{"id": 7, "op": "ask", "prompt": "hi"}"#).unwrap();
        assert_eq!(req.id, Value::Number(7.into()));
        assert_eq!(
            req.op,
            Op::Ask {
                prompt: "hi".to_string(),
                tools: None,
            }
        );
        assert_eq!(req.session_id, None);
        assert_eq!(req.agent, None);
        // A frame without attachments (every client predating the field)
        // parses with an empty list.
        assert_eq!(req.attachments, Vec::new());
    }

    #[test]
    fn ask_declared_tools_round_trip() {
        let request = ClientRequest::ask(7, "run the task")
            .with_tools(vec!["read_file".to_string(), "bash".to_string()]);
        let line = request.to_line();
        assert!(line.contains(r#""tools":["read_file","bash"]"#), "{line}");
        assert_eq!(parse_request(&line).unwrap(), request);

        // Absent means "no restriction"; an empty or malformed list is a
        // client error rather than a silently tool-less session.
        let parsed = parse_request(r#"{"id":1,"op":"ask","prompt":"hi"}"#).unwrap();
        assert!(matches!(parsed.op, Op::Ask { tools: None, .. }));
        assert!(parse_request(r#"{"id":1,"op":"ask","prompt":"hi","tools":[]}"#).is_err());
        assert!(parse_request(r#"{"id":1,"op":"ask","prompt":"hi","tools":"bash"}"#).is_err());
        assert!(parse_request(r#"{"id":1,"op":"ask","prompt":"hi","tools":[7]}"#).is_err());
    }

    #[test]
    fn ask_attachments_round_trip() {
        let request = ClientRequest::ask_with_attachments(
            7,
            "describe this",
            vec![
                AskAttachment {
                    name: "shot.png".into(),
                    mime_type: "image/png".into(),
                    data: Some("aGk=".into()),
                    path: None,
                },
                AskAttachment {
                    name: "paper.pdf".into(),
                    mime_type: "application/pdf".into(),
                    data: None,
                    path: Some("papers/paper.pdf".into()),
                },
            ],
        );
        assert_eq!(parse_request(&request.to_line()).unwrap(), request);

        // The wire line carries the attachments; a text-only ask does not.
        assert!(request.to_line().contains("\"attachments\""));
        assert!(
            !ClientRequest::ask(1, "hi")
                .to_line()
                .contains("attachments")
        );
    }

    #[test]
    fn upload_attachment_round_trip() {
        let request = ClientRequest::upload_attachment(9, "notes.csv", "aGk=");
        assert_eq!(parse_request(&request.to_line()).unwrap(), request);
        let reply = ServerMessage::AttachmentStored {
            id: 9.into(),
            name: "notes.csv".into(),
            path: "/store/sess-1/notes.csv".into(),
            bytes: 2,
        };
        assert_eq!(reply.kind(), "attachment_stored");
        assert_eq!(reply.correlation_id(), Some(&Value::from(9)));
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&reply.to_line()).unwrap(),
            reply
        );
    }

    #[test]
    fn rejects_malformed_ask_attachments() {
        // Both data and path set.
        let both = r#"{"id":1,"op":"ask","prompt":"hi","attachments":[
            {"name":"a.png","mime_type":"image/png","data":"aGk=","path":"a.png"}]}"#;
        assert!(parse_request(both).is_err());
        // Neither set.
        let neither = r#"{"id":1,"op":"ask","prompt":"hi","attachments":[
            {"name":"a.png","mime_type":"image/png"}]}"#;
        assert!(parse_request(neither).is_err());
        // Missing name.
        let unnamed = r#"{"id":1,"op":"ask","prompt":"hi","attachments":[
            {"mime_type":"image/png","data":"aGk="}]}"#;
        assert!(parse_request(unnamed).is_err());
        // Missing mime type.
        let untyped = r#"{"id":1,"op":"ask","prompt":"hi","attachments":[
            {"name":"a.png","data":"aGk="}]}"#;
        assert!(parse_request(untyped).is_err());
        // Not an array.
        assert!(
            parse_request(r#"{"id":1,"op":"ask","prompt":"hi","attachments":"nope"}"#).is_err()
        );
    }

    #[test]
    fn parses_optional_session_and_agent() {
        let req = parse_request(
            r#"{"id": "a", "op": "ask", "prompt": "hi", "session_id": "s1", "agent": "explore"}"#,
        )
        .unwrap();
        assert_eq!(req.session_id.as_deref(), Some("s1"));
        assert_eq!(req.agent.as_deref(), Some("explore"));
    }

    #[test]
    fn parses_simple_ops() {
        for (line, expected) in [
            (r#"{"id": "a", "op": "ping"}"#, Op::Ping),
            (r#"{"id": "a", "op": "interrupt"}"#, Op::Interrupt),
            (r#"{"id": "a", "op": "list_tools"}"#, Op::ListTools),
            (r#"{"id": "a", "op": "list_agents"}"#, Op::ListAgents),
            (r#"{"id": "a", "op": "list_sessions"}"#, Op::ListSessions),
            (r#"{"id": "a", "op": "info"}"#, Op::Info),
            (r#"{"id": "a", "op": "usage"}"#, Op::Usage),
        ] {
            let req = parse_request(line).unwrap();
            assert_eq!(req.op, expected, "failed for {}", line);
        }
    }

    #[test]
    fn parses_and_serializes_get_session() {
        let req = parse_request(r#"{"id": "a", "op": "get_session", "session_id": "s1"}"#).unwrap();
        assert_eq!(req.op, Op::GetSession);
        assert_eq!(req.session_id.as_deref(), Some("s1"));

        let line = ClientRequest::get_session("a", "s1").to_line();
        assert_eq!(line, r#"{"id":"a","op":"get_session","session_id":"s1"}"#);
    }

    #[test]
    fn get_session_requires_a_session_id() {
        let err = parse_request(r#"{"id": 1, "op": "get_session"}"#).unwrap_err();
        assert!(err.to_string().contains("session_id"), "{err}");
    }

    #[test]
    fn parses_and_serializes_delete_session() {
        let req =
            parse_request(r#"{"id": "a", "op": "delete_session", "session_id": "s1"}"#).unwrap();
        assert_eq!(req.op, Op::DeleteSession);
        assert_eq!(req.session_id.as_deref(), Some("s1"));

        let line = ClientRequest::delete_session("a", "s1").to_line();
        assert_eq!(
            line,
            r#"{"id":"a","op":"delete_session","session_id":"s1"}"#
        );
    }

    #[test]
    fn delete_session_requires_a_session_id() {
        let err = parse_request(r#"{"id": 1, "op": "delete_session"}"#).unwrap_err();
        assert!(err.to_string().contains("session_id"), "{err}");
    }

    #[test]
    fn parses_and_serializes_close_session() {
        let req =
            parse_request(r#"{"id": "a", "op": "close_session", "session_id": "s1"}"#).unwrap();
        assert_eq!(req.op, Op::CloseSession);
        assert_eq!(req.session_id.as_deref(), Some("s1"));

        let line = ClientRequest::close_session("a", "s1").to_line();
        assert_eq!(line, r#"{"id":"a","op":"close_session","session_id":"s1"}"#);
    }

    #[test]
    fn close_session_requires_a_session_id() {
        let err = parse_request(r#"{"id": 1, "op": "close_session"}"#).unwrap_err();
        assert!(err.to_string().contains("session_id"), "{err}");
    }

    #[test]
    fn deleted_reply_round_trip() {
        let deleted = ServerMessage::Deleted {
            id: Value::Number(1.into()),
            session_id: "s1".into(),
        };
        assert_eq!(deleted.kind(), "deleted");
        assert!(deleted.correlation_id().is_some());
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&deleted).unwrap()).unwrap();
        assert_eq!(decoded, deleted);
    }

    #[test]
    fn info_request_and_reply_round_trip() {
        assert_eq!(
            ClientRequest::info("a").to_line(),
            r#"{"id":"a","op":"info"}"#
        );

        let info = ServerMessage::Info {
            id: Value::Number(1.into()),
            model: "gpt-4o".into(),
            provider: "openai".into(),
            working_directory: "/tmp/proj".into(),
            workspaces: vec![],
            active_workspace: "cwd".into(),
            store_id: "store-1".into(),
        };
        assert_eq!(info.kind(), "info");
        assert!(info.correlation_id().is_some());
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&info).unwrap()).unwrap();
        assert_eq!(decoded, info);
    }

    #[test]
    fn usage_request_and_reply_round_trip() {
        assert_eq!(
            ClientRequest::usage("a").to_line(),
            r#"{"id":"a","op":"usage"}"#
        );
        assert_eq!(
            ClientRequest::usage("a").with_session("s1").to_line(),
            r#"{"id":"a","op":"usage","session_id":"s1"}"#
        );

        let usage = ServerMessage::Usage {
            id: Value::Number(1.into()),
            used_tokens: 34_000,
            context_limit: 128_000,
            busy: false,
            provider_usage: Some(TokenUsage {
                input_tokens: 1_000,
                cached_tokens: 30_000,
                cache_write_tokens: 3_000,
                output_tokens: 500,
                reasoning_tokens: 120,
            }),
            measured: true,
        };
        assert_eq!(usage.kind(), "usage");
        assert!(usage.correlation_id().is_some());
        let encoded = serde_json::to_string(&usage).unwrap();
        assert!(encoded.contains("provider_usage"), "{encoded}");
        let decoded: ServerMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, usage);

        // `busy`/`provider_usage`/`measured` default when decoding frames
        // from older servers.
        let legacy: ServerMessage =
            serde_json::from_str(r#"{"type":"usage","id":1,"used_tokens":5,"context_limit":6}"#)
                .unwrap();
        match legacy {
            ServerMessage::Usage {
                busy,
                provider_usage,
                measured,
                ..
            } => {
                assert!(!busy);
                assert!(provider_usage.is_none());
                assert!(!measured, "an unmeasured frame decodes as estimate");
            }
            other => panic!("expected usage, got {}", other.kind()),
        }
    }

    #[test]
    fn auth_round_trips() {
        let req = parse_request(r#"{"id": 0, "op": "auth", "token": "secret"}"#).unwrap();
        assert_eq!(
            req.op,
            Op::Auth {
                token: "secret".into()
            }
        );
        assert_eq!(
            ClientRequest::auth(0, "secret").to_line(),
            r#"{"id":0,"op":"auth","token":"secret"}"#
        );

        let err = parse_request(r#"{"id": 1, "op": "auth"}"#).unwrap_err();
        assert!(err.to_string().contains("token"), "{err}");

        let ok = ServerMessage::Auth {
            id: Value::Number(0.into()),
            ok: true,
        };
        assert_eq!(ok.kind(), "auth");
        assert!(ok.correlation_id().is_some());
        assert_eq!(ok.is_ask_terminal(), None);
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&ok).unwrap()).unwrap();
        assert_eq!(decoded, ok);
    }

    #[test]
    fn history_replies_round_trip() {
        let legacy: SessionSummary = serde_json::from_value(serde_json::json!({
            "session_id":"old", "message_count":1, "updated_at":"yesterday"
        }))
        .unwrap();
        assert_eq!(legacy.agent, "build");
        assert_eq!(legacy.updated_at_ms, None);
        assert_eq!(legacy.title, None);
        assert_eq!(legacy.model, None);
        assert_eq!(legacy.reasoning_effort, None);
        assert!(!legacy.has_children);
        let summary = SessionSummary {
            agent: "build".into(),
            session_id: "s1".into(),
            message_count: 3,
            updated_at: "now".into(),
            updated_at_ms: Some(123_000),
            title: Some("Saved name".into()),
            workspace: Some("cwd".into()),
            first_prompt: Some("Opening prompt".into()),
            model: Some("west/coding".into()),
            reasoning_effort: Some("high".into()),
            has_children: true,
        };
        let sessions = ServerMessage::Sessions {
            id: Value::Number(1.into()),
            sessions: vec![summary],
        };
        assert_eq!(sessions.kind(), "sessions");
        assert!(sessions.correlation_id().is_some());
        assert_eq!(sessions.is_ask_terminal(), None);
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&sessions).unwrap()).unwrap();
        assert_eq!(decoded, sessions);

        let session = ServerMessage::Session {
            id: Value::Number(2.into()),
            session_id: "s1".into(),
            messages: vec![Message::User {
                content: vec![ContentPart::Text { text: "hi".into() }],
            }],
        };
        assert_eq!(session.kind(), "session");
        assert!(session.correlation_id().is_some());
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&session).unwrap()).unwrap();
        assert_eq!(decoded, session);
    }

    #[test]
    fn rejects_malformed_requests() {
        assert!(parse_request("not json").is_err());
        assert!(parse_request(r#"["array"]"#).is_err());
        assert!(parse_request(r#"{"op": "ping"}"#).is_err()); // missing id
        assert!(parse_request(r#"{"id": 1}"#).is_err()); // missing op
        assert!(parse_request(r#"{"id": 1, "op": "ask"}"#).is_err()); // missing prompt
        assert!(parse_request(r#"{"id": 1, "op": "nope"}"#).is_err()); // unknown op
    }

    #[test]
    fn error_messages_are_descriptive() {
        let err = parse_request(r#"{"op": "ping"}"#).unwrap_err();
        assert!(err.to_string().contains("id"));
        let err = parse_request(r#"{"id": 1, "op": "ask"}"#).unwrap_err();
        assert!(err.to_string().contains("prompt"));
    }

    #[test]
    fn constructors_produce_wire_format() {
        let line = ClientRequest::ask(7, "hello").to_line();
        assert_eq!(line, r#"{"id":7,"op":"ask","prompt":"hello"}"#);

        let line = ClientRequest::ask("1", "hi")
            .with_session("s1")
            .with_agent("explore")
            .to_line();
        assert_eq!(
            line,
            r#"{"id":"1","op":"ask","prompt":"hi","session_id":"s1","agent":"explore"}"#
        );

        let line = ClientRequest::ping("5").to_line();
        assert_eq!(line, r#"{"id":"5","op":"ping"}"#);

        let line = ClientRequest::interrupt(2).to_line();
        assert_eq!(line, r#"{"id":2,"op":"interrupt"}"#);

        let line = ClientRequest::list_tools("3").to_line();
        assert_eq!(line, r#"{"id":"3","op":"list_tools"}"#);

        let line = ClientRequest::list_agents("4").to_line();
        assert_eq!(line, r#"{"id":"4","op":"list_agents"}"#);

        let line = ClientRequest::write_file("9", "data.bin", "aGk=").to_line();
        assert_eq!(
            line,
            r#"{"id":"9","op":"write_file","path":"data.bin","content_base64":"aGk="}"#
        );
    }

    #[test]
    fn constructed_requests_round_trip_through_parser() {
        for req in [
            ClientRequest::ask(7, "hello"),
            ClientRequest::ask("1", "hi")
                .with_session("s1")
                .with_agent("explore"),
            ClientRequest::ping("5"),
            ClientRequest::interrupt(2),
            ClientRequest::list_tools("3"),
            ClientRequest::list_agents("4"),
            ClientRequest::write_file("9", "data.bin", "aGk="),
        ] {
            let parsed = parse_request(&req.to_line()).unwrap();
            assert_eq!(parsed.id, req.id);
            assert_eq!(parsed.op, req.op);
            assert_eq!(parsed.session_id, req.session_id);
            assert_eq!(parsed.agent, req.agent);
        }
    }

    #[test]
    fn extract_id_works_on_malformed_messages() {
        assert_eq!(
            extract_id(r#"{"id": 9, "op": "nope"}"#),
            Some(Value::Number(9.into()))
        );
        assert_eq!(extract_id("not json"), None);
        assert_eq!(extract_id(r#"{"op": "ping"}"#), None);
        assert_eq!(extract_id(r#"[1,2]"#), None);
    }

    #[test]
    fn serializes_ready_message() {
        let msg = ServerMessage::Ready {
            id: Value::Number(1.into()),
            request_id: "req-1".to_string(),
            session_id: "sess-1".to_string(),
            agent: "build".to_string(),
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], "ready");
        assert_eq!(json["id"], 1);
        assert_eq!(json["request_id"], "req-1");
        assert_eq!(json["session_id"], "sess-1");
        assert_eq!(json["agent"], "build");
    }

    #[test]
    fn serializes_event_message_with_agent_event() {
        let agent_event = AgentEvent::ContentDelta {
            delta: "hi".to_string(),
        };
        let msg = ServerMessage::Event {
            id: Value::Null,
            request_id: "req-1".to_string(),
            event: agent_event_to_value(&agent_event),
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], "event");
        assert_eq!(json["id"], Value::Null);
        assert_eq!(json["event"]["type"], "content_delta");
        assert_eq!(json["event"]["delta"], "hi");
    }

    #[test]
    fn status_event_serializes_and_round_trips() {
        let agent_event = AgentEvent::Status {
            message: "Compacting context…".to_string(),
        };
        let value = agent_event_to_value(&agent_event);
        assert_eq!(value["type"], "status");
        assert_eq!(value["message"], "Compacting context…");

        let decoded: AgentEvent = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, agent_event);
    }

    #[test]
    fn retrying_event_serializes_and_round_trips() {
        let agent_event = AgentEvent::Retrying {
            kind: gewu_core::types::RetryKind::Status(502),
            message: "API error: 502 Bad Gateway: <html>upstream exploded</html>".to_string(),
            attempt: 2,
            delay_secs: 4,
        };
        let value = agent_event_to_value(&agent_event);
        assert_eq!(value["type"], "retrying");
        // The kind serializes as a flat string tag, stable across volatile
        // bodies; the message carries the human-readable detail.
        assert_eq!(value["kind"], "status-502");
        assert_eq!(
            value["message"],
            "API error: 502 Bad Gateway: <html>upstream exploded</html>"
        );
        assert_eq!(value["attempt"], 2);
        assert_eq!(value["delay_secs"], 4);

        let decoded: AgentEvent = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, agent_event);
        assert_eq!(
            serde_json::to_value(AgentEvent::Retrying {
                kind: gewu_core::types::RetryKind::RateLimit,
                message: "slow down".into(),
                attempt: 1,
                delay_secs: 2,
            })
            .unwrap()["kind"],
            "rate-limit"
        );
        // One display source for every frontend: the prefix + live tail.
        assert_eq!(
            AgentEvent::retry_prefix("boom"),
            "LLM request failed: boom; retrying in"
        );
        assert_eq!(
            AgentEvent::retry_message("boom", 2, 4),
            "LLM request failed: boom; retrying in 4s (attempt 2)"
        );
    }

    #[test]
    fn event_messages_round_trip_through_deserialize() {
        let agent_event = AgentEvent::ToolStart {
            invocation_id: None,
            tool: "bash".to_string(),
            input: r#"{"command":"ls"}"#.to_string(),
        };
        let msg = ServerMessage::Event {
            id: Value::Null,
            request_id: "req-1".to_string(),
            event: agent_event_to_value(&agent_event),
        };
        let parsed: ServerMessage = serde_json::from_str(&msg.to_line()).unwrap();
        assert_eq!(parsed, msg);
    }

    #[test]
    fn serializes_tool_events() {
        let agent_event = AgentEvent::ToolStart {
            invocation_id: None,
            tool: "bash".to_string(),
            input: r#"{"command":"ls"}"#.to_string(),
        };
        let json = agent_event_to_value(&agent_event);
        assert_eq!(json["type"], "tool_start");
        assert_eq!(json["tool"], "bash");
    }

    #[test]
    fn serializes_error_message() {
        let msg = ServerMessage::Error {
            id: None,
            error: "boom".to_string(),
            details: None,
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], "error");
        assert_eq!(json["error"], "boom");
        assert!(json.get("id").is_none());

        // And it can be parsed back, including with an id present.
        let parsed: ServerMessage = serde_json::from_str(&msg.to_line()).unwrap();
        assert_eq!(parsed, msg);
        let with_id: ServerMessage =
            serde_json::from_str(r#"{"type":"error","id":7,"error":"boom"}"#).unwrap();
        assert_eq!(
            with_id,
            ServerMessage::Error {
                id: Some(Value::Number(7.into())),
                error: "boom".to_string(),
                details: None
            }
        );
    }

    #[test]
    fn serializes_interrupted_message() {
        let msg = ServerMessage::Interrupted {
            id: Some(Value::String("a".to_string())),
            request_id: Some("req-9".to_string()),
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], "interrupted");
        assert_eq!(json["id"], "a");
        assert_eq!(json["request_id"], "req-9");

        let parsed: ServerMessage = serde_json::from_str(&msg.to_line()).unwrap();
        assert_eq!(parsed, msg);
    }

    #[test]
    fn to_line_produces_single_line_json() {
        let msg = ServerMessage::Pong {
            id: Value::String("x".to_string()),
        };
        let line = msg.to_line();
        assert_eq!(line, r#"{"type":"pong","id":"x"}"#);
        assert!(!line.contains('\n'));

        let parsed: ServerMessage = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, msg);
    }

    #[test]
    fn workspace_switch_request_round_trips() {
        let req = parse_request(
            r#"{"id":"a","op":"switch_workspace","workspace":"frontend","session_id":"s1"}"#,
        )
        .unwrap();
        assert_eq!(
            req.op,
            Op::SwitchWorkspace {
                workspace: "frontend".into()
            }
        );
        assert_eq!(
            ClientRequest::switch_workspace("a", "frontend")
                .with_session("s1")
                .to_line(),
            r#"{"id":"a","op":"switch_workspace","workspace":"frontend","session_id":"s1"}"#
        );
    }

    #[test]
    fn runtime_workspace_requests_round_trip() {
        let browse = parse_request(r#"{"id":"a","op":"browse_workspace","path":"/tmp"}"#).unwrap();
        assert_eq!(
            browse.op,
            Op::BrowseWorkspace {
                path: "/tmp".into()
            }
        );
        assert_eq!(
            ClientRequest::add_workspace("b", "/tmp/project")
                .with_session("s1")
                .to_line(),
            r#"{"id":"b","op":"add_workspace","path":"/tmp/project","session_id":"s1"}"#
        );
        let remember =
            parse_request(r#"{"id":"c","op":"remember_workspace","path":"/tmp/other"}"#).unwrap();
        assert_eq!(
            remember.op,
            Op::RememberWorkspace {
                path: "/tmp/other".into()
            }
        );
        assert_eq!(
            ClientRequest::remember_workspace("c", "/tmp/other").to_line(),
            r#"{"id":"c","op":"remember_workspace","path":"/tmp/other"}"#
        );
        let forget =
            parse_request(r#"{"id":"d","op":"forget_workspace","workspace":"runtime:/tmp"}"#)
                .unwrap();
        assert_eq!(forget.op, Op::ForgetWorkspace);
        assert_eq!(forget.workspace.as_deref(), Some("runtime:/tmp"));
        assert_eq!(
            ClientRequest::forget_workspace("d", "runtime:/tmp").to_line(),
            r#"{"id":"d","op":"forget_workspace","workspace":"runtime:/tmp"}"#
        );
        let restore =
            parse_request(r#"{"id":"e","op":"restore_workspace","workspace":"cwd"}"#).unwrap();
        assert_eq!(restore.op, Op::RestoreWorkspace);
        assert_eq!(
            ClientRequest::restore_workspace("e", "cwd").to_line(),
            r#"{"id":"e","op":"restore_workspace","workspace":"cwd"}"#
        );
        assert!(parse_request(r#"{"id":"f","op":"forget_workspace"}"#).is_err());
    }

    #[test]
    fn workspace_info_is_backward_compatible() {
        let legacy: ServerMessage = serde_json::from_str(
            r#"{"type":"info","id":1,"model":"m","provider":"p","working_directory":"/tmp"}"#,
        )
        .unwrap();
        match legacy {
            ServerMessage::Info {
                workspaces,
                active_workspace,
                ..
            } => {
                assert!(workspaces.is_empty());
                assert_eq!(active_workspace, "cwd");
            }
            other => panic!("expected info, got {}", other.kind()),
        }
    }

    #[test]
    fn info_without_a_store_id_is_backward_compatible() {
        let legacy: ServerMessage = serde_json::from_str(
            r#"{"type":"info","id":1,"model":"m","provider":"p","working_directory":"/tmp"}"#,
        )
        .unwrap();
        match legacy {
            ServerMessage::Info { store_id, .. } => assert!(store_id.is_empty()),
            other => panic!("expected info, got {}", other.kind()),
        }
    }

    #[test]
    fn creation_workspace_round_trips_on_first_ask() {
        let request = ClientRequest::ask("a", "pwd").with_workspace("tachyon");
        assert_eq!(
            request.to_line(),
            r#"{"id":"a","op":"ask","prompt":"pwd","workspace":"tachyon"}"#
        );
        let parsed = parse_request(&request.to_line()).unwrap();
        assert_eq!(parsed.workspace.as_deref(), Some("tachyon"));
    }

    #[test]
    fn workspace_messages_have_kinds_and_ids() {
        let switched = ServerMessage::WorkspaceSwitched {
            id: Value::from(4),
            session_id: "s".into(),
            workspace: WorkspaceSummary {
                id: "frontend".into(),
                path: "/work/frontend".into(),
                name: None,
            },
        };
        assert_eq!(switched.kind(), "workspace_switched");
        assert_eq!(switched.correlation_id(), Some(&Value::from(4)));

        let added = ServerMessage::WorkspaceAdded {
            id: Value::from(5),
            session_id: "s".into(),
            workspace: WorkspaceSummary {
                id: "runtime:/work/other".into(),
                path: "/work/other".into(),
                name: None,
            },
        };
        assert_eq!(added.kind(), "workspace_added");
        assert_eq!(added.correlation_id(), Some(&Value::from(5)));
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&added).unwrap()).unwrap();
        assert_eq!(decoded, added);

        let remembered = ServerMessage::WorkspaceRemembered {
            id: Value::from(7),
            workspace: WorkspaceSummary {
                id: "runtime:/work/other".into(),
                path: "/work/other".into(),
                name: None,
            },
        };
        assert_eq!(remembered.kind(), "workspace_remembered");
        assert_eq!(remembered.correlation_id(), Some(&Value::from(7)));
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&remembered).unwrap()).unwrap();
        assert_eq!(decoded, remembered);

        let forgotten = ServerMessage::WorkspaceForgotten {
            id: Value::from(8),
            workspace: "runtime:/work/other".into(),
        };
        assert_eq!(forgotten.kind(), "workspace_forgotten");
        assert_eq!(forgotten.correlation_id(), Some(&Value::from(8)));
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&forgotten).unwrap()).unwrap();
        assert_eq!(decoded, forgotten);

        let restored = ServerMessage::WorkspaceRestored {
            id: Value::from(9),
            workspace: WorkspaceSummary {
                id: "runtime:/work/other".into(),
                path: "/work/other".into(),
                name: None,
            },
        };
        assert_eq!(restored.kind(), "workspace_restored");
        assert_eq!(restored.correlation_id(), Some(&Value::from(9)));
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&restored).unwrap()).unwrap();
        assert_eq!(decoded, restored);

        let dirs = ServerMessage::Directories {
            id: Value::from(6),
            path: "/work".into(),
            parent: Some("/".into()),
            entries: vec![DirectoryEntry {
                name: "project".into(),
                path: "/work/project".into(),
            }],
        };
        assert_eq!(dirs.kind(), "directories");
        assert_eq!(dirs.correlation_id(), Some(&Value::from(6)));
        let decoded: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&dirs).unwrap()).unwrap();
        assert_eq!(decoded, dirs);
    }

    #[test]
    fn terminal_classification() {
        let ready = ServerMessage::Ready {
            id: Value::Null,
            request_id: "r".to_string(),
            session_id: "s".to_string(),
            agent: "build".to_string(),
        };
        assert_eq!(ready.is_ask_terminal(), None);

        let result = ServerMessage::Result {
            id: Value::Null,
            request_id: "r".to_string(),
            session_id: "s".to_string(),
            response: "done".to_string(),
        };
        assert_eq!(result.is_ask_terminal(), Some(true));

        let error = ServerMessage::Error {
            id: None,
            error: "x".to_string(),
            details: None,
        };
        assert_eq!(error.is_ask_terminal(), Some(false));
    }
}
